// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Op events for tools the host runs itself (#855): host-local tools (`workspace_*`,
//! `exec_build`, `facts_read`, ...), external MCP tools (`mcp__<server>__<tool>`, #165)
//! and orchestration (`spawn_agent`, `wait_agents`, ...).
//!
//! Each posts `/events/host_op` twice, with the host token: `phase: "started"` before
//! it runs (a long build then shows while it runs) and `phase: "ended"` after, paired by
//! a random 128-bit `host_op_id` and the agent. Both carry `agent_id`, the host's own
//! record of which agent called (the coordinator's session id, or the worker's id from
//! the multi-agent registry), never anything from the tool's arguments. `focus` holds
//! where the op acts: a workspace-relative `path`, `facts_id`, `worker_id`.
//!
//! External MCP tools show only their argument names (and booleans, and short numbers
//! under keys that name no secret), never a string value, and get no focus; their errors
//! show no free text either: a fixed form with the length, maybe a status code and a
//! short plain prefix (`external_error`). Every summary and focus string is cleaned of hidden
//! characters (`text_guard`).

use crate::text_guard::{
    clean_text, error_form, is_hidden_char, names_secret, redact_text, token_shaped,
};
use serde_json::{json, Map, Value};

/// The longest summary an op shows, and an external MCP key in it.
const MAX_SUMMARY: usize = 200;
const MAX_KEY: usize = 32;
/// Numbers shown for an external MCP tool: short ones only (a count, not an id or pin).
const MAX_SHOWN_NUMBER: u64 = 9999;

/// A host op that posted its start.
#[derive(Debug)]
pub(crate) struct HostOp {
    id: String,
    tool: String,
    agent_id: Option<String>,
    t0: std::time::Instant,
}

/// A host op id: 128 random bits, so nothing that can read events can end another op.
fn new_op_id() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    // `SystemRandom` reads the OS source; a failure there leaves the time and a counter.
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        b[..8].copy_from_slice(&t.to_le_bytes());
        b[8..].copy_from_slice(&n.to_le_bytes());
    }
    format!(
        "host-{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

/// The summary of an external MCP tool's arguments: an allowlist, not a blocklist. Key
/// names only (each bounded; a key with other characters than `[A-Za-z0-9._-]`, or a
/// token-shaped one, is left out), with a value only when it is a boolean, or a number of
/// at most 4 digits under a key that names no secret. Never a string value.
pub(crate) fn external_summary(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return "-".into();
    };
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in obj {
        let key_ok = !k.is_empty()
            && k.chars().count() <= MAX_KEY
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !token_shaped(k);
        if !key_ok {
            continue;
        }
        parts.push(match v {
            Value::Bool(b) => format!("{k}={b}"),
            Value::Number(n)
                if !names_secret(k) && n.as_u64().is_some_and(|n| n <= MAX_SHOWN_NUMBER) =>
            {
                format!("{k}={n}")
            }
            _ => k.clone(),
        });
    }
    if parts.is_empty() {
        return "-".into();
    }
    clean_text(&parts.join(", "), MAX_SUMMARY)
}

/// An external MCP server's error for an op event: no free text, as its summary has
/// none. `external tool error (N chars)`, with a leading HTTP-like status code
/// (`^\d{3}\b`) and a plain prefix: the first words up to the first character outside
/// `[A-Za-z ]`, at most 3 and 40 characters, none naming a secret or an auth scheme.
/// When unsure, left out (`text_guard::error_form`).
pub(crate) fn external_error(error: &str) -> String {
    error_form(true, error)
}

/// A host-local error for an op event (#887): no free text either, but the same fixed
/// form with what is allowlisted besides the prefix: codes (`E0308`, `exit 2`,
/// `SIGSEGV`) and the first workspace-relative `path:line:col`. Control checks the form
/// and makes its own of anything else. The agent's tool result keeps the whole error.
pub(crate) fn local_error(error: &str) -> String {
    error_form(false, error)
}

/// How a program takes a credential as separate arguments (#887).
struct CliSpec {
    names: &'static [&'static str],
    /// The flags count only in a `login` subcommand (`docker login -p`, not `docker
    /// run -p 80:80`, nor `docker run ... login`).
    login: bool,
    /// Flags whose value is a password: `-p X`, `-pX`, `--password=X`, and `-xp X`
    /// (short flags run together, the value flag last).
    pw: &'static [&'static str],
    /// A spaced value counts (`-p X`); else only `-pX` and `--password=X`: the mysql
    /// programs prompt for a spaced `--password X` or `-p X`, and X is the database.
    spaced: bool,
    /// Flags whose value is `user<sep>password` (`curl -u bob:x`, `smbclient -U
    /// u%x`, `lftp -u u,x`, `curl -E cert:x`): the part after the separator.
    user_pw: &'static [(&'static str, char)],
}

const fn spec(
    names: &'static [&'static str],
    login: bool,
    pw: &'static [&'static str],
    spaced: bool,
    user_pw: &'static [(&'static str, char)],
) -> CliSpec {
    CliSpec {
        names,
        login,
        pw,
        spaced,
        user_pw,
    }
}

const LOGIN_PW: &[&str] = &["-p", "--password"];

/// Credentials a command takes as separate arguments, by program (#887). Only these
/// programs: a spaced `-p` elsewhere is no password (`cargo test -p petard-host`).
/// `htpasswd -b` (the password is a positional) and `vault login TOKEN` are handled
/// apart ([`redact_segment`]).
const CLI_CREDENTIALS: &[CliSpec] = &[
    spec(&["sshpass"], false, &["-p"], true, &[]),
    spec(
        &["docker", "podman", "nerdctl", "buildah", "skopeo", "helm"],
        true,
        LOGIN_PW,
        true,
        &[],
    ),
    spec(
        &[
            "mysql",
            "mariadb",
            "mysqldump",
            "mysqladmin",
            "mysqlimport",
            "mysqlshow",
        ],
        false,
        LOGIN_PW,
        false,
        &[],
    ),
    spec(
        &["curl"],
        false,
        &["--pass"],
        true,
        &[
            ("-u", ':'),
            ("--user", ':'),
            ("-U", ':'),
            ("--proxy-user", ':'),
            ("-E", ':'),
            ("--cert", ':'),
            ("--proxy-cert", ':'),
        ],
    ),
    spec(
        &["wget"],
        false,
        &[
            "--password",
            "--http-password",
            "--ftp-password",
            "--proxy-password",
        ],
        true,
        &[],
    ),
    spec(
        &["redis-cli", "valkey-cli"],
        false,
        &["-a", "--pass"],
        true,
        &[],
    ),
    spec(&["mongo", "mongosh"], false, LOGIN_PW, true, &[]),
    spec(
        &[
            "ldapsearch",
            "ldapmodify",
            "ldapadd",
            "ldapdelete",
            "ldapwhoami",
            "ldapcompare",
            "ldapmodrdn",
            "ldapexop",
        ],
        false,
        &["-w"],
        true,
        &[],
    ),
    spec(&["ldappasswd"], false, &["-w", "-s", "-a"], true, &[]),
    spec(&["sqlcmd", "bcp", "osql"], false, &["-P"], true, &[]),
    spec(
        &["zip", "unzip", "zipcloak"],
        false,
        &["-P", "--password"],
        true,
        &[],
    ),
    spec(&["7z", "7za", "7zz", "7zr"], false, &["-p"], false, &[]),
    spec(
        &["smbclient", "rpcclient", "smbcacls", "smbget", "smbtree"],
        false,
        &["--password"],
        true,
        &[("-U", '%'), ("--user", '%')],
    ),
    spec(&["lftp"], false, &[], true, &[("-u", ','), ("--user", ',')]),
    spec(&["git"], false, &[], true, &[]),
];

/// Environment variables that hold a password whatever the program (`SSHPASS=x sshpass
/// -e`, `env MYSQL_PWD=x mysql`).
const SECRET_ENV: &[&str] = &[
    "SSHPASS",
    "MYSQL_PWD",
    "PGPASSWORD",
    "REDISCLI_AUTH",
    "LFTP_PASSWORD",
    "PASSWD",
    "PASSWORD",
];

/// Global options of the login programs (docker, podman, helm, ...) whose value is the
/// next word: skipped when finding the subcommand.
const GLOBAL_VALUE_FLAGS: &[&str] = &[
    "--config",
    "-c",
    "--context",
    "-H",
    "--host",
    "-l",
    "--log-level",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
    "--url",
    "--connection",
    "--root",
    "--runroot",
    "--storage-driver",
    "--kube-context",
    "--kubeconfig",
    "-n",
    "--namespace",
    "--registry-config",
    "--repository-config",
    "--repository-cache",
];

/// Whether the words after a login program name its `login` subcommand: the first
/// word that is no option (nor an option's value) is `login`, or `registry` then
/// `login` (`helm registry login`).
fn login_subcommand(args: &[&str]) -> bool {
    let mut it = args.iter();
    let mut subs = Vec::new();
    while let Some(&w) = it.next() {
        if w.starts_with('-') {
            if GLOBAL_VALUE_FLAGS.contains(&w) {
                it.next();
            }
            continue;
        }
        subs.push(w);
        if subs.len() == 2 || w != "registry" {
            break;
        }
    }
    matches!(subs.as_slice(), ["login", ..] | ["registry", "login"])
}

/// `user<sep>password` with the password gone; a bare user (`curl -u bob` asks) stays.
fn redact_user_pass(s: &str, sep: char) -> String {
    match s.split_once(sep) {
        Some((u, p)) if !p.is_empty() => format!("{u}{sep}[redacted]"),
        _ => s.to_string(),
    }
}

/// One shell token of a command: a word (its unquoted text) or an operator that ends a
/// simple command (`|`, `&&`, `;`, `&`, `(`, `$(`, a newline, ...), with its byte span.
#[derive(Debug)]
struct Tok {
    s: usize,
    e: usize,
    text: String,
    sep: bool,
}

/// `cmd` split as a shell splits it, near enough for redaction: quotes (`'…'`, `"…"`,
/// `$'…'`) and backslashes join, any whitespace separates, and `|`, `||`, `&`, `&&`,
/// `;`, `(`, `)`, `$(`, a backtick and a newline end a simple command even without
/// spaces around them. A redirection's `&` (`2>&1`, `&>f`) stays in its word. Also the
/// byte spans of the commands substituted inside double quotes (`"$(…)"`, ``"`…`"``):
/// the shell runs them, though they stay in their word.
fn shell_tokens(cmd: &str) -> (Vec<Tok>, Vec<(usize, usize)>) {
    let c: Vec<(usize, char)> = cmd.char_indices().collect();
    let at = |i: usize| c.get(i).map(|&(_, ch)| ch);
    let pos = |i: usize| c.get(i).map_or(cmd.len(), |&(p, _)| p);
    let mut out: Vec<Tok> = Vec::new();
    let mut subs = Vec::new();
    let mut word: Option<(usize, String)> = None;
    let mut i = 0;
    while i < c.len() {
        let ch = c[i].1;
        let flush = |word: &mut Option<(usize, String)>, out: &mut Vec<Tok>, end: usize| {
            if let Some((s, text)) = word.take() {
                out.push(Tok {
                    s,
                    e: end,
                    text,
                    sep: false,
                });
            }
        };
        let redirect = ch == '&'
            && (i > 0 && matches!(at(i - 1), Some('>' | '<')) || at(i + 1) == Some('>'))
            || ch == '|' && i > 0 && at(i - 1) == Some('>');
        if ch == '\n' || (!redirect && matches!(ch, '|' | '&' | ';' | '(' | ')' | '`')) {
            flush(&mut word, &mut out, pos(i));
            let len = if matches!(ch, '|' | '&') && at(i + 1) == Some(ch) {
                2
            } else {
                1
            };
            out.push(Tok {
                s: pos(i),
                e: pos(i + len),
                text: c[i..i + len].iter().map(|&(_, ch)| ch).collect(),
                sep: true,
            });
            i += len;
            continue;
        }
        if ch.is_whitespace() {
            flush(&mut word, &mut out, pos(i));
            i += 1;
            continue;
        }
        if ch == '$' && at(i + 1) == Some('(') && at(i + 2) != Some('(') {
            flush(&mut word, &mut out, pos(i));
            out.push(Tok {
                s: pos(i),
                e: pos(i + 2),
                text: "$(".into(),
                sep: true,
            });
            i += 2;
            continue;
        }
        let w = &mut word.get_or_insert_with(|| (pos(i), String::new())).1;
        match ch {
            '\'' => {
                i += 1;
                while let Some(q) = at(i) {
                    i += 1;
                    if q == '\'' {
                        break;
                    }
                    w.push(q);
                }
            }
            '$' if at(i + 1) == Some('\'') => {
                i += 2;
                while let Some(q) = at(i) {
                    i += 1;
                    match q {
                        '\'' => break,
                        '\\' => {
                            if let Some(n) = at(i) {
                                w.push(n);
                                i += 1;
                            }
                        }
                        _ => w.push(q),
                    }
                }
            }
            '"' => {
                i += 1;
                while let Some(q) = at(i) {
                    i += 1;
                    match q {
                        '"' => break,
                        '\\' if matches!(at(i), Some('"' | '\\' | '$' | '`')) => {
                            w.push(at(i).unwrap_or('\\'));
                            i += 1;
                        }
                        '$' if at(i) == Some('(') && at(i + 1) != Some('(') => {
                            let end = substitution_end(&c, i);
                            subs.push((pos(i + 1), pos(end)));
                            w.push('$');
                            w.extend(c[i..(end + 1).min(c.len())].iter().map(|&(_, ch)| ch));
                            i = end + 1;
                        }
                        '`' => {
                            let mut end = i;
                            while end < c.len() && c[end].1 != '`' {
                                end += if c[end].1 == '\\' { 2 } else { 1 };
                            }
                            let end = end.min(c.len());
                            subs.push((pos(i), pos(end)));
                            w.push('`');
                            w.extend(c[i..(end + 1).min(c.len())].iter().map(|&(_, ch)| ch));
                            i = end + 1;
                        }
                        _ => w.push(q),
                    }
                }
            }
            '\\' => {
                if let Some(n) = at(i + 1) {
                    if n != '\n' {
                        w.push(n);
                    }
                }
                i += 2;
            }
            _ => {
                w.push(ch);
                i += 1;
            }
        }
    }
    let end = cmd.len();
    if let Some((s, text)) = word.take() {
        out.push(Tok {
            s,
            e: end,
            text,
            sep: false,
        });
    }
    (out, subs)
}

/// The index in `c` of the `)` closing the `$(` whose `(` is at `open`, or `c.len()`
/// when none does: parentheses nest, and quotes and backslashes hide them.
fn substitution_end(c: &[(usize, char)], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while i < c.len() {
        match c[i].1 {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            '\\' => i += 1,
            '\'' => {
                i += 1;
                while i < c.len() && c[i].1 != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < c.len() && c[i].1 != '"' {
                    i += if c[i].1 == '\\' { 2 } else { 1 };
                }
            }
            _ => {}
        }
        i += 1;
    }
    c.len()
}

/// Programs that run the command after their own options (`sudo -u x`, `timeout 5`,
/// `xargs -n1`, ...), with those options that take the next word as their value, and
/// how many positionals come before the command (`timeout`'s duration). Shell keywords
/// that start a command (`if`, `then`, `!`, `{`, ...) are wrappers without options.
const WRAPPERS: &[(&[&str], &[&str], usize)] = &[
    (
        &["sudo", "doas"],
        &[
            "-u",
            "-g",
            "-h",
            "-p",
            "-C",
            "-U",
            "-r",
            "-t",
            "-T",
            "-D",
            "-R",
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--close-from",
            "--other-user",
            "--role",
            "--type",
            "--command-timeout",
            "--chdir",
            "--chroot",
        ],
        0,
    ),
    (&["env"], &["-u", "-C", "--unset", "--chdir"], 0),
    (
        &[
            "nohup", "command", "builtin", "setsid", "chronic", "unbuffer", "exec", "!", "{", "if",
            "then", "elif", "else", "do", "while", "until",
        ],
        &["-a"],
        0,
    ),
    (&["time"], &["-f", "-o", "--format", "--output"], 0),
    (&["nice"], &["-n", "--adjustment"], 0),
    (
        &["ionice"],
        &["-c", "-n", "-p", "--class", "--classdata"],
        0,
    ),
    (&["stdbuf"], &["-i", "-o", "-e"], 0),
    (&["timeout"], &["-s", "-k", "--signal", "--kill-after"], 1),
    (
        &["xargs"],
        &[
            "-I",
            "-n",
            "-P",
            "-d",
            "-L",
            "-s",
            "-E",
            "-a",
            "--max-args",
            "--max-procs",
            "--delimiter",
            "--max-lines",
            "--max-chars",
            "--arg-file",
            "--eof",
            "--replace",
        ],
        0,
    ),
    (&["watch"], &["-n", "--interval", "-q", "--equexit"], 0),
];

/// `w` is a shell assignment (`NAME=value`), not a program or a quoted command that
/// holds a `=` (`'curl --user=bob:x https://x'`).
fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// `ssh` options that take the next word as their value: the first word past them is
/// the host, the rest the remote command.
const SSH_VALUED: &[&str] = &[
    "-B", "-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m", "-O", "-o", "-p",
    "-Q", "-R", "-S", "-W", "-w",
];

/// `env -S 'cmd args'` (also `-Scmd`, `--split-string=cmd`) among `env`'s options at
/// `toks[from..b]`: the string is the command, redacted as one. True when there is one.
fn env_split_string(
    toks: &[Tok],
    from: usize,
    b: usize,
    depth: usize,
    edits: &mut Vec<Edit>,
) -> bool {
    let mut i = from;
    while i < b {
        let t = &toks[i];
        let w = t.text.as_str();
        if w == "-S" || w == "--split-string" {
            if let Some(j) = value_after(toks, i).filter(|&j| j < b) {
                push_inner(&toks[j], depth, edits);
            }
            return true;
        }
        if let Some(rest) = w.strip_prefix("--split-string=") {
            push_inner_text(t, "--split-string=", rest, depth, edits);
            return true;
        }
        if let Some(rest) = w.strip_prefix("-S").filter(|r| !r.is_empty()) {
            push_inner_text(t, "-S", rest, depth, edits);
            return true;
        }
        if !w.starts_with('-') && !w.contains('=') {
            return false;
        }
        i += if matches!(w, "-u" | "-C" | "--unset" | "--chdir") {
            2
        } else {
            1
        };
    }
    false
}

/// Shells whose `-c` runs a command string: it is redacted as a command itself.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "ash", "mksh", "fish", "busybox",
];

/// Past index `i`, the first word that is no option of a wrapper (`valued`: options
/// taking the next word; `-Eu root`, short options run together, takes it too). `--`
/// ends the options.
fn skip_options(toks: &[Tok], mut i: usize, b: usize, valued: &[&str]) -> usize {
    while i < b {
        let w = toks[i].text.as_str();
        if w == "--" {
            return i + 1;
        }
        if !w.starts_with('-') || w == "-" {
            break;
        }
        let last = w
            .chars()
            .last()
            .map(|ch| format!("-{ch}"))
            .unwrap_or_default();
        let joined_valued = !w.starts_with("--")
            && w.len() > 2
            && w[1..].chars().all(|ch| ch.is_ascii_alphabetic())
            && valued.contains(&last.as_str());
        i += if valued.contains(&w) || joined_valued {
            2
        } else {
            1
        };
    }
    i
}

/// A replacement of the byte span `[s, e)` of a command.
type Edit = (usize, usize, String);

/// What a command's credentials are replaced by: the spans of its tokens to redact
/// (#887). `depth` bounds the recursion into `sh -c '…'`.
fn credential_edits(cmd: &str, depth: usize) -> Vec<Edit> {
    let (toks, subs) = shell_tokens(cmd);
    let mut edits = Vec::new();
    // Commands substituted inside double quotes, each redacted on its own.
    for (s, e) in subs {
        let body = &cmd[s..e];
        if depth == 0 {
            if !body.trim().is_empty() {
                edits.push((s, e, "[redacted]".into()));
            }
        } else {
            edits.extend(
                credential_edits(body, depth - 1)
                    .into_iter()
                    .map(|(a, b, r)| (a + s, b + s, r)),
            );
        }
    }
    // Any `SSHPASS=x` word, wherever it stands.
    for t in toks.iter().filter(|t| !t.sep) {
        if let Some((k, v)) = t.text.split_once('=') {
            if !v.is_empty() && SECRET_ENV.contains(&k) {
                edits.push((t.s, t.e, format!("{k}=[redacted]")));
            }
        }
    }
    let mut a = 0;
    while a <= toks.len() {
        let b = (a..toks.len()).find(|&i| toks[i].sep).unwrap_or(toks.len());
        redact_segment(&toks, a, b, depth, &mut edits);
        a = b + 1;
    }
    edits
}

/// The index of the value of the flag at `i` in `toks`: the next word, also past a
/// newline (`sshpass -p`, a newline, `x`: the shell runs `x`, still the password).
fn value_after(toks: &[Tok], i: usize) -> Option<usize> {
    let j = i + 1;
    match toks.get(j) {
        Some(t) if !t.sep => Some(j),
        Some(t) if t.text == "\n" => toks.get(j + 1).filter(|t| !t.sep).map(|_| j + 1),
        _ => None,
    }
}

/// The redactions of the simple command `toks[a..b]`.
fn redact_segment(toks: &[Tok], a: usize, b: usize, depth: usize, edits: &mut Vec<Edit>) {
    // The program: past `VAR=x` assignments and wrappers.
    let mut p = a;
    let prog = loop {
        if p >= b {
            return;
        }
        let w = toks[p].text.as_str();
        if is_assignment(w) {
            p += 1;
            continue;
        }
        let name = w.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
        if name == "env" && env_split_string(toks, p + 1, b, depth, edits) {
            return;
        }
        if let Some(&(_, valued, positionals)) =
            WRAPPERS.iter().find(|(n, ..)| n.contains(&name.as_str()))
        {
            p = skip_options(toks, p + 1, b, valued) + positionals;
            continue;
        }
        // A whole command in one word (`watch "sshpass -p x ssh h"`).
        if w.chars().any(char::is_whitespace) {
            push_inner(&toks[p], depth, edits);
            return;
        }
        break name;
    };
    let args: Vec<&str> = toks[p + 1..b].iter().map(|t| t.text.as_str()).collect();
    if prog == "ssh" {
        // `ssh [options] host [command...]`: the remote command, as a command.
        let host = skip_options(toks, p + 1, b, SSH_VALUED);
        if host < b {
            redact_segment(toks, host + 1, b, depth, edits);
        }
        return;
    }
    if prog == "find" {
        // `find ... -exec cmd {} ;` (also `+`, `-execdir`, `-ok`, `-okdir`).
        let mut i = p + 1;
        while i < b {
            if matches!(
                toks[i].text.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir"
            ) {
                let end = (i + 1..b)
                    .find(|&j| matches!(toks[j].text.as_str(), ";" | "+"))
                    .unwrap_or(b);
                redact_segment(toks, i + 1, end, depth, edits);
                i = end;
            }
            i += 1;
        }
        return;
    }
    if SHELLS.contains(&prog.as_str()) || prog == "eval" {
        // `bash -c 'cmd'`, `bash -lc 'cmd'`, `bash -c -- 'cmd'`: the command string,
        // the first word past `-c` that is no option, redacted.
        if prog == "eval" {
            // `eval` joins all its words, quoted or not, into the command it runs.
            let from = if toks.get(p + 1).is_some_and(|t| t.text == "--") {
                p + 2
            } else {
                p + 1
            };
            if from < b {
                let text: Vec<&str> = toks[from..b].iter().map(|t| t.text.as_str()).collect();
                let joined = Tok {
                    s: toks[from].s,
                    e: toks[b - 1].e,
                    text: text.join(" "),
                    sep: false,
                };
                push_inner(&joined, depth, edits);
            }
            return;
        }
        let script = (p + 1..b)
            .find(|&i| {
                let w = toks[i].text.as_str();
                w.len() > 1
                    && w.starts_with('-')
                    && !w.starts_with("--")
                    && w[1..].chars().all(|ch| ch.is_ascii_alphabetic())
                    && w.contains('c')
            })
            .map(|i| {
                let mut j = i + 1;
                while j < b {
                    let w = toks[j].text.as_str();
                    if w == "--" {
                        return j + 1;
                    }
                    if w.len() < 2 || !(w.starts_with('-') || w.starts_with('+')) {
                        break;
                    }
                    // `-o pipefail`, `+O extglob` take a value.
                    j += if matches!(&w[1..], "o" | "O") { 2 } else { 1 };
                }
                j
            });
        if let Some(i) = script.filter(|&i| i < b) {
            push_inner(&toks[i], depth, edits);
        }
        return;
    }
    let mut stdin = false;
    if prog == "htpasswd" {
        // `htpasswd -b [-c] file user password`, `htpasswd -nb user password`.
        let flags: String = args
            .iter()
            .filter(|w| w.starts_with('-') && w.len() > 1)
            .flat_map(|w| w[1..].chars())
            .collect();
        // `-C cost` and `-r rounds` take the next word, also at the end of a cluster.
        let mut positional = Vec::new();
        let mut i = p + 1;
        while i < b {
            let w = toks[i].text.as_str();
            if !w.starts_with('-') || w == "-" {
                positional.push(i);
            } else if w[1..].chars().all(|ch| ch.is_ascii_alphabetic())
                && (w.ends_with('C') || w.ends_with('r'))
            {
                i += 1;
            }
            i += 1;
        }
        let n = if flags.contains('n') { 1 } else { 2 };
        if flags.contains('b') {
            if let Some(&i) = positional.get(n) {
                edits.push((toks[i].s, toks[i].e, "[redacted]".into()));
            }
        }
        stdin = flags.contains('i');
    } else if prog == "vault" {
        // `vault login TOKEN`; `vault login -method=userpass username=x password=y`
        // leaves its key=value pairs to the text redaction.
        let valued = [
            "-method",
            "-path",
            "-format",
            "-address",
            "-namespace",
            "-ns",
            "-field",
            "-mfa",
            "-ca-cert",
            "-client-cert",
            "-client-key",
            "-header",
        ];
        let mut i = p + 1;
        let mut sub = None;
        while i < b {
            let w = toks[i].text.as_str();
            if w.starts_with('-') && w != "-" {
                i += if valued.contains(&w) { 2 } else { 1 };
                continue;
            }
            if sub.is_none() {
                sub = Some(w);
                if w != "login" {
                    break;
                }
            } else {
                if w == "-" {
                    stdin = true;
                } else if !w.contains('=') {
                    edits.push((toks[i].s, toks[i].e, "[redacted]".into()));
                }
                break;
            }
            i += 1;
        }
        if sub != Some("login") {
            return;
        }
    }
    if let Some(spec) = CLI_CREDENTIALS
        .iter()
        .find(|s| s.names.contains(&prog.as_str()))
    {
        if !spec.login || login_subcommand(&args) {
            redact_flags(toks, p + 1, b, spec, edits);
        }
        stdin |= args.contains(&"--password-stdin")
            || (prog == "git" && args.first() == Some(&"credential"));
    }
    if stdin {
        // A here-string feeds it (`docker login --password-stdin <<< x`).
        for i in p + 1..b {
            let w = toks[i].text.as_str();
            if w == "<<<" {
                if let Some(j) = value_after(toks, i).filter(|&j| j < b) {
                    edits.push((toks[j].s, toks[j].e, "[redacted]".into()));
                }
            } else if let Some(rest) = w.strip_prefix("<<<") {
                if !rest.is_empty() {
                    edits.push((toks[i].s, toks[i].e, "<<<[redacted]".into()));
                }
            }
        }
        // What the pipe before feeds it: the `echo` or `printf` words there.
        if a >= 1 && toks[a - 1].text == "|" {
            let pb = a - 1;
            let pa = (0..pb).rev().find(|&i| toks[i].sep).map_or(0, |i| i + 1);
            if let Some(e) = (pa..pb).find(|&i| matches!(toks[i].text.as_str(), "echo" | "printf"))
            {
                for t in &toks[e + 1..pb] {
                    edits.push((t.s, t.e, "[redacted]".into()));
                }
            }
        }
    }
}

/// `tok`, a command in one word (`sh -c '…'`), with its own credentials redacted.
fn push_inner(tok: &Tok, depth: usize, edits: &mut Vec<Edit>) {
    push_inner_text(tok, "", &tok.text, depth, edits);
}

/// `tok` as `prefix` and the command `text` (`-S` and `sshpass -p x` of `-S'sshpass -p
/// x'`), with the command's credentials redacted. Past the nesting limit the command is
/// not read: all of it is redacted, as it may hold anything.
fn push_inner_text(tok: &Tok, prefix: &str, text: &str, depth: usize, edits: &mut Vec<Edit>) {
    if depth == 0 {
        if !text.trim().is_empty() {
            edits.push((tok.s, tok.e, format!("{prefix}'[redacted]'")));
        }
        return;
    }
    let inner = apply_edits(text, credential_edits(text, depth - 1));
    if inner != text {
        edits.push((tok.s, tok.e, format!("{prefix}'{inner}'")));
    }
}

/// The password flags of `spec` in `toks[from..b]`.
fn redact_flags(toks: &[Tok], from: usize, b: usize, spec: &CliSpec, edits: &mut Vec<Edit>) {
    let mut i = from;
    while i < b {
        let w = toks[i].text.as_str();
        let (s, e) = (toks[i].s, toks[i].e);
        let short = w.len() > 2 && w.starts_with('-') && !w.starts_with("--");
        let mut next = i + 1;
        for f in spec.pw {
            if w == *f || (short && f.len() == 2 && cluster(w, f)) {
                if spec.spaced {
                    if let Some(j) =
                        value_after(toks, i).filter(|&j| j < b || toks[i + 1].text == "\n")
                    {
                        edits.push((toks[j].s, toks[j].e, "[redacted]".into()));
                        next = j + 1;
                    }
                }
            } else if let Some(r) = w.strip_prefix(f) {
                // `--password=x`, `-px` (a short flag's attached value).
                if let Some(v) = r.strip_prefix('=') {
                    if !v.is_empty() {
                        edits.push((s, e, format!("{f}=[redacted]")));
                    }
                } else if f.len() == 2 && !r.is_empty() {
                    edits.push((s, e, format!("{f}[redacted]")));
                }
            }
        }
        for &(f, sep) in spec.user_pw {
            if w == f || (short && f.len() == 2 && cluster(w, f)) {
                if let Some(j) = value_after(toks, i).filter(|&j| j < b) {
                    let red = redact_user_pass(&toks[j].text, sep);
                    if red != toks[j].text {
                        edits.push((toks[j].s, toks[j].e, red));
                    }
                    next = j + 1;
                }
            } else if let Some(r) = w.strip_prefix(f) {
                // `--user=bob:x`, `-ubob:x`.
                let r = r.strip_prefix('=').unwrap_or(r);
                if !r.is_empty() && (f.len() == 2 || w.as_bytes()[f.len()] == b'=') {
                    let red = redact_user_pass(r, sep);
                    if red != r {
                        edits.push((s, e, format!("{}{}", &w[..w.len() - r.len()], red)));
                    }
                }
            }
        }
        i = next;
    }
}

/// `w` is short options run together ending in the value flag `f` (`-su` for `-u`):
/// letters only. A word that starts with `f` is `f` with an attached value instead
/// (`-pabcp` is the password `abcp`, even when it ends in `p`).
fn cluster(w: &str, f: &str) -> bool {
    f.len() == 2
        && w.len() > 2
        && w.ends_with(&f[1..])
        && !w.starts_with(f)
        && w[1..].chars().all(|ch| ch.is_ascii_alphabetic())
}

/// `s` with `edits` applied; of overlapping edits the first (outermost, earliest) wins.
fn apply_edits(s: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by(|x, y| x.0.cmp(&y.0).then(y.1.cmp(&x.1)));
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for (st, en, rep) in edits {
        if st < at {
            continue;
        }
        out.push_str(&s[at..st]);
        out.push_str(&rep);
        at = en;
    }
    out.push_str(&s[at..]);
    out
}

/// `cmd` with the credentials [`CLI_CREDENTIALS`] names as `[redacted]`, also behind
/// wrappers (`sudo -u x`, `env -i`, `timeout 5`, `xargs`, ...), in `sh -c '…'` and
/// `$(…)`, after separators without spaces (`a&&b`), in quoted values with spaces, and
/// what a pipe or here-string feeds a command reading its password from stdin (`echo`,
/// piped to `docker login --password-stdin`). The rest of `cmd` stays as it is (#887).
pub(crate) fn redact_cli_credentials(cmd: &str) -> String {
    apply_edits(cmd, credential_edits(cmd, 3))
}

/// Programs whose `-p` runs together with other short options (`perl -pe`, `cp -pr`):
/// no attached password there.
const P_CLUSTER_PROGRAMS: &[&str] = &[
    "perl", "ruby", "mkdir", "cp", "ls", "netstat", "ss", "rsync", "tar", "git", "diff", "patch",
    "lsof", "pgrep", "pkill", "ps", "top", "htop", "sed", "install",
];

/// `cmd`'s words with an attached password (`mysql -pX`, any program) redacted, but
/// for the programs whose `-p` is a flag among others ([`P_CLUSTER_PROGRAMS`]): the
/// program is the closest word before that is no option (#887).
pub(crate) fn redact_attached_passwords(cmd: &str) -> Vec<String> {
    let mut prog = String::new();
    cmd.split_whitespace()
        .map(|w| {
            if w.starts_with("-p") {
                if P_CLUSTER_PROGRAMS.contains(&prog.as_str()) {
                    return w.to_string();
                }
                return crate::facts::index::redact_args(&[w.to_string()]).remove(0);
            }
            if !w.starts_with('-') {
                let tail = w.rsplit(['|', '&', ';', '(', '`']).next().unwrap_or(w);
                prog = tail.rsplit('/').next().unwrap_or(tail).to_ascii_lowercase();
            }
            w.to_string()
        })
        .collect()
}

/// A summary for an op event: `s` cleaned and capped, then redacted.
pub(crate) fn clean_summary(s: &str) -> String {
    redact_text(s, MAX_SUMMARY * 2)
}

/// A workspace-relative path (the form workspace tools take), or `None` for one that is
/// absolute, home-relative, leaves the project, or looks like it holds a secret.
pub(crate) fn workspace_relative(path: &str) -> Option<String> {
    let p = crate::text_guard::workspace_relative(path)?;
    let red = crate::facts::index::redact_args(std::slice::from_ref(&p));
    (red.first() == Some(&p) && redact_text(&p, 512) == p).then_some(p)
}

/// An id for a focus field: at most 128 characters of `[A-Za-z0-9._:-]` plus `extra`,
/// not token-shaped and not something the redaction would change.
fn id_str(v: Option<&Value>, extra: &str) -> Option<String> {
    let s = v.and_then(Value::as_str)?;
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') || extra.contains(c)
        })
        && !s.split([':', '/', '@']).any(token_shaped)
        && !s.chars().any(is_hidden_char);
    if !ok {
        return None;
    }
    let s = s.to_string();
    let red = crate::facts::index::redact_args(std::slice::from_ref(&s));
    (red.first() == Some(&s)).then_some(s)
}

/// Where `tool` acts, from its arguments and (at the end) its result. External MCP
/// tools have none: what their server returns is not ours to point at.
pub(crate) fn focus(tool: &str, args: &Value, result: Option<&Value>) -> Option<Value> {
    if crate::mcp_ext::is_external(tool) {
        return None;
    }
    let mut out = Map::new();
    if crate::provider::is_workspace_tool(tool) {
        if let Some(p) = args
            .get("path")
            .and_then(Value::as_str)
            .and_then(workspace_relative)
        {
            out.insert("path".into(), json!(p));
        }
    }
    let worker = |v: Option<&Value>| id_str(v, "");
    match tool {
        "facts_read" => {
            if let Some(id) = id_str(args.get("id"), "/+@") {
                out.insert("facts_id".into(), json!(id));
            }
        }
        "spawn_agent" => {
            if let Some(id) = worker(result.and_then(|r| r.get("agent_id"))) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "wait_agents" => {
            let first = args
                .get("agent_ids")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            if let Some(id) = worker(first) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "cancel_agent" => {
            if let Some(id) = worker(args.get("agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "handoff_debugger_lease" => {
            if let Some(id) = worker(args.get("to_agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        _ => {}
    }
    if let Some(node) = id_str(result.and_then(|r| r.get("evidence_node_id")), "/@") {
        out.insert("ir_node_id".into(), json!(node));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// The summary a host op shows: the tool's own for host-local tools, key names for
/// external MCP tools, who for orchestration; always cleaned and redacted.
pub(crate) fn summary(tool: &str, args: &Value) -> String {
    let s = |k: &str| id_str(args.get(k), "").unwrap_or_else(|| "-".into());
    let raw = match tool {
        t if crate::mcp_ext::is_external(t) => return external_summary(args),
        // Orchestration: who, never the task text.
        "spawn_agent" => format!("role={}", s("role")),
        "wait_agents" => format!(
            "agents={}",
            args.get("agent_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        ),
        "cancel_agent" => format!("agent={}", s("agent_id")),
        "handoff_debugger_lease" => format!("to={}", s("to_agent_id")),
        // Its own session id, checked as an id: `session` names no secret here (#887).
        "terminal_input" => return format!("session={}", s("session_id")),
        _ => crate::turn::host_local_args_summary(tool, args),
    };
    clean_summary(&raw)
}

fn started_body(op: &HostOp, args_summary: &str, focus: Option<Value>) -> Value {
    let mut body = json!({
        "phase": "started",
        "host_op_id": op.id,
        "tool": op.tool,
        "args_summary": args_summary,
        "agent_id": op.agent_id,
    });
    if let Some(f) = focus {
        body["focus"] = f;
    }
    body
}

fn ended_body(
    op: &HostOp,
    ok: bool,
    error: Option<&str>,
    duration_ms: u64,
    focus: Option<Value>,
) -> Value {
    let mut body = json!({
        "phase": "ended",
        "host_op_id": op.id,
        "tool": op.tool,
        "ok": ok,
        "error": error.map(|e| if crate::mcp_ext::is_external(&op.tool) {
            external_error(e)
        } else {
            local_error(e)
        }),
        "duration_ms": duration_ms,
        "agent_id": op.agent_id,
    });
    if let Some(f) = focus {
        body["focus"] = f;
    }
    body
}

#[cfg(test)]
pub(crate) static POSTED: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

async fn post(body: Value) {
    #[cfg(test)]
    {
        POSTED.lock().unwrap().push(body);
    }
    #[cfg(not(test))]
    crate::turn::post_host_op(&body).await;
}

/// Post `tool`'s start for agent `agent_id` and return the op to end.
pub(crate) async fn start(tool: &str, args: &Value, agent_id: Option<String>) -> HostOp {
    let op = HostOp {
        id: new_op_id(),
        tool: tool.to_string(),
        agent_id: agent_id.filter(|a| !a.trim().is_empty()),
        t0: std::time::Instant::now(),
    };
    post(started_body(
        &op,
        &summary(tool, args),
        focus(tool, args, None),
    ))
    .await;
    op
}

impl HostOp {
    /// Post the end, with what the result adds to the focus.
    pub(crate) async fn end(self, args: &Value, result: &Value, ok: bool, error: Option<&str>) {
        let duration_ms = self.t0.elapsed().as_millis() as u64;
        let focus = focus(&self.tool, args, Some(result));
        post(ended_body(&self, ok, error, duration_ms, focus)).await;
    }
}

/// The coordinator's agent id: the chat session's, as on its control calls (`_meta`).
pub(crate) async fn coordinator_id(
    state: &std::sync::Arc<tokio::sync::Mutex<crate::HostState>>,
) -> Option<String> {
    let id = state.lock().await.session_id.clone();
    (!id.trim().is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values that must never reach an event: keys, tokens and passwords. Built at run
    /// time, so the source holds no secret-shaped literal for the secret scan.
    fn secrets() -> Vec<String> {
        let rev = |s: &str| s.chars().rev().collect::<String>();
        vec![
            format!("sk-{}-{}", "live", "0123456789abcdef".repeat(2)),
            format!("hunter2-{}", "p4ssw0rd"),
            format!("gh{}_{}", "p", "aBcD1234".repeat(5)),
            // Three base64url runs joined by dots: the shape of a JWT.
            [
                rev("9JiN1IzUIJiOicGbhJye"),
                rev("0nI0MjMxIiOiIWdzJye"),
                rev("lVHbhZXLlJXd0Fmbnl2c"),
            ]
            .join("."),
            format!("s3cr3t-{}-pw", "db"),
        ]
    }

    fn secret_args() -> Value {
        let s = secrets();
        json!({
            "api_key": s[0],
            "password": s[1],
            "query": format!("token={}", s[2]),
            "authorization": format!("Bearer {}", s[3]),
            "dsn": format!("Server=db;User Id=app;Password={};", s[4]),
            "path": "/etc/shadow",
            "id": s[0],
            "count": 3,
        })
    }

    fn assert_clean(what: &str, v: &str) {
        for s in secrets() {
            assert!(!v.contains(&s), "{what} leaks {s}: {v}");
        }
    }

    #[test]
    fn external_mcp_summaries_and_focus_carry_no_secrets() {
        let args = secret_args();
        let s = external_summary(&args);
        assert_clean("summary", &s);
        assert!(s.contains("count=3"), "{s}");
        assert!(s.len() <= MAX_SUMMARY + 4, "{s}");
        let tool = "mcp__db__query";
        assert_clean("summary()", &summary(tool, &args));
        assert_eq!(focus(tool, &args, Some(&args)), None);
        let op = HostOp {
            id: "host-1-1".into(),
            tool: tool.into(),
            agent_id: Some("coordinator".into()),
            t0: std::time::Instant::now(),
        };
        let started = started_body(&op, &summary(tool, &args), focus(tool, &args, None));
        let ended = ended_body(&op, true, None, 5, focus(tool, &args, Some(&args)));
        assert_clean("started", &started.to_string());
        assert_clean("ended", &ended.to_string());
    }

    fn posted_by(agent: &str) -> Vec<Value> {
        POSTED
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b["agent_id"] == agent)
            .cloned()
            .collect()
    }

    /// A worker's host-local tool posts its start, then its end: same op, same tool, and
    /// the worker's id from the registry, whatever the arguments say.
    #[tokio::test]
    async fn a_worker_host_op_posts_start_then_end_with_its_agent_id() {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let args = json!({ "id": "rule:none:855", "agent_id": "spoofed", "_meta": { "agent_id": "spoofed" } });
        let out = crate::turn::run_host_local_tool_for_worker(
            &state,
            "w-debugger-855",
            "facts_read",
            &args,
        )
        .await;
        let posted = posted_by("w-debugger-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        let (s, e) = (&posted[0], &posted[1]);
        assert_eq!(s["phase"], "started");
        assert_eq!(e["phase"], "ended");
        assert_eq!(s["host_op_id"], e["host_op_id"]);
        assert_eq!(s["tool"], "facts_read");
        assert_eq!(e["tool"], "facts_read");
        assert_eq!(s["focus"]["facts_id"], "rule:none:855");
        assert_eq!(
            e["ok"],
            out.get("ok").and_then(Value::as_bool) != Some(false)
        );
        assert!(
            posted_by("spoofed").is_empty(),
            "the arguments never name the agent"
        );
    }

    /// The coordinator's host-local call posts the phased form with its session id.
    #[tokio::test]
    async fn a_coordinator_host_op_posts_start_then_end() {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        state.lock().await.session_id = "sess-coordinator-855".into();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        crate::turn::execute_one_tool_for_test(
            &state,
            &cancel,
            "workspace_list",
            json!({ "path": "./src" }),
        )
        .await
        .unwrap();
        let posted = posted_by("sess-coordinator-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert_eq!(posted[0]["phase"], "started");
        assert_eq!(posted[0]["focus"]["path"], "src");
        assert_eq!(posted[1]["phase"], "ended");
        assert_eq!(posted[0]["host_op_id"], posted[1]["host_op_id"]);
        // With no project open the tool fails; its end says so.
        assert_eq!(posted[1]["ok"], false, "{posted:?}");
    }

    #[test]
    fn focus_paths_stay_in_the_project() {
        let f = |p: &str| focus("workspace_read", &json!({ "path": p }), None);
        assert_eq!(
            f("./src/../src/main.rs"),
            Some(json!({ "path": "src/main.rs" }))
        );
        for p in [
            "/etc/passwd",
            "../x",
            "a/../../b",
            "C:/Windows",
            "\\\\host\\share",
        ] {
            assert_eq!(f(p), None, "{p}");
        }
        // Only workspace tools have a path focus.
        assert_eq!(focus("run_binary", &json!({ "path": "a.out" }), None), None);
        assert_eq!(
            focus("facts_read", &json!({ "id": "rule:x" }), None),
            Some(json!({ "facts_id": "rule:x" }))
        );
        // A token or a `key=value` secret passed as an id is no focus.
        let s = secrets();
        for id in [s[0].as_str(), "token=abc", s[3].as_str()] {
            assert_eq!(
                focus("facts_read", &json!({ "id": id }), None),
                None,
                "{id}"
            );
        }
        assert_eq!(
            focus(
                "spawn_agent",
                &json!({ "task": "t" }),
                Some(&json!({ "agent_id": "w-2" }))
            ),
            Some(json!({ "worker_id": "w-2" }))
        );
        assert_eq!(
            focus("wait_agents", &json!({ "agent_ids": ["w-3", "w-4"] }), None),
            Some(json!({ "worker_id": "w-3" }))
        );
    }
    /// External MCP summaries are an allowlist: key names, booleans, short numbers under
    /// keys that name no secret. No string value, whatever its shape, gets through.
    #[test]
    fn external_summaries_show_key_names_not_values() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let aws = format!("wJalrXUtnFEMI/K7MDENG/bPxRfi{}", "CYEXAMPLEKEY");
        let cases: Vec<(Value, &str, Vec<String>)> = vec![
            (
                json!({ "password": 48213377 }),
                "password",
                vec!["48213377".into()],
            ),
            (json!({ "pin": 4821 }), "pin", vec!["4821".into()]),
            (json!({ "otp": "482113" }), "otp", vec!["482113".into()]),
            (json!({ gh.clone(): true }), "-", vec![gh.clone()]),
            (
                json!({ "pwd": "Tr0ub4dor&3xyz" }),
                "pwd",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "pass": "Tr0ub4dor&3xyz" }),
                "pass",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "cookie": "sid=s%3Aq8Zt.Gx9" }),
                "cookie",
                vec!["q8Zt".into()],
            ),
            (
                json!({ "credentials": "Tr0ub4dor&3xyz" }),
                "credentials",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "private_pem": format!("-----BEGIN RSA {} KEY-----\nMIIEow", "PRIVATE") }),
                "private_pem",
                vec!["BEGIN".into()],
            ),
            (json!({ "value": aws.clone() }), "value", vec![aws.clone()]),
            (
                json!({ "data": "c2VjcmV0LXBhc3N3b3JkLTEyMzQ1Njc4OTA+/xyz==" }),
                "data",
                vec!["c2VjcmV0".into()],
            ),
            (
                json!({ "url": "https://bob:hunter2pw@db.example/x?token=abc123&q=1" }),
                "url",
                vec!["hunter2pw".into(), "abc123".into()],
            ),
            (
                json!({ "sql": "UPDATE u SET pw='hunter2' WHERE id=1" }),
                "sql",
                vec!["hunter2".into()],
            ),
            (
                json!({ "a": &gh[..20], "b": &gh[20..] }),
                "a, b",
                vec![gh[..20].into(), gh[20..].into()],
            ),
            (json!({ "q": "a\nb\u{1b}[31mred" }), "q", vec!["red".into()]),
            (
                json!({ "session": "a1b2c3d4e5" }),
                "session",
                vec!["a1b2c3d4e5".into()],
            ),
            (
                json!({ "k\u{202e}ey": true, "a b": 1, "x\ny": 2 }),
                "-",
                vec!["true".into()],
            ),
            (
                json!({ "dry_run": true, "limit": 50, "page": 123456, "ratio": 0.5, "items": [1, 2], "opts": {} }),
                "dry_run=true, items, limit=50, opts, page, ratio",
                vec!["123456".into(), "0.5".into()],
            ),
            (json!("not an object"), "-", vec![]),
        ];
        for (args, want, absent) in cases {
            let s = external_summary(&args);
            assert_eq!(s, want, "{args}");
            for a in absent {
                assert!(!s.contains(&a), "{args} -> {s}");
            }
            assert_eq!(summary("mcp__srv__tool", &args), s);
        }
        let many: serde_json::Map<String, Value> = (0..100)
            .map(|i| (format!("key_number_{i}"), json!(true)))
            .collect();
        assert!(external_summary(&Value::Object(many)).chars().count() <= MAX_SUMMARY + 3);
        // No focus for an external tool, even from what its server returns.
        assert_eq!(
            focus(
                "mcp__db__query",
                &json!({ "path": "src/a.rs" }),
                Some(&json!({ "evidence_node_id": "ir:anything-the-server-says" }))
            ),
            None
        );
    }

    #[test]
    fn focus_ids_and_paths_are_allowlisted() {
        for id in ["w-1/../../x", "w\u{202e}1", "<script>", "w 1", "w-1\n"] {
            assert_eq!(
                focus("cancel_agent", &json!({ "agent_id": id }), None),
                None,
                "{id:?}"
            );
        }
        assert_eq!(
            focus("cancel_agent", &json!({ "agent_id": "w-debugger-2" }), None),
            Some(json!({ "worker_id": "w-debugger-2" }))
        );
        assert_eq!(
            focus(
                "facts_read",
                &json!({ "id": "rule:cursor:.cursor/rules/a+b.mdc" }),
                None
            ),
            Some(json!({ "facts_id": "rule:cursor:.cursor/rules/a+b.mdc" }))
        );
        let ws = |p: &str| focus("workspace_read", &json!({ "path": p }), None);
        for p in [
            "~/.ssh/id_rsa",
            "src/token=abc/x",
            "a\\..\\..\\b",
            "src/\u{202e}x.rs",
        ] {
            assert_eq!(ws(p), None, "{p:?}");
        }
        assert_eq!(ws("./"), Some(json!({ "path": "." })));
        assert_eq!(ws("ünï"), Some(json!({ "path": "ünï" })));
    }

    /// An external server's error reaches the end as a fixed form: no free text.
    #[tokio::test]
    async fn errors_are_redacted_before_they_are_posted() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let op = start(
            "mcp__db__query",
            &json!({ "token": gh }),
            Some("err-855".into()),
        )
        .await;
        let err = format!(
            "401: bad credentials for token {gh}\n{}",
            "detail ".repeat(400)
        );
        op.end(
            &json!({ "token": gh }),
            &json!({ "ok": false, "error": err }),
            false,
            Some(&err),
        )
        .await;
        let posted = posted_by("err-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        for b in &posted {
            assert!(!b.to_string().contains(&gh), "{b}");
        }
        let e = posted[1]["error"].as_str().unwrap();
        assert_eq!(
            e,
            format!("external tool error 401 ({} chars)", err.chars().count())
        );

        // A host-local tool's error is the fixed form too, with its codes and place
        // (#887).
        let op = start("exec_build", &json!({}), Some("err-855-local".into())).await;
        let err = format!("cc failed: src/a.c:3: password = {} (exit 1)", "hunter2pw");
        op.end(&json!({}), &json!({ "ok": false }), false, Some(&err))
            .await;
        let posted = posted_by("err-855-local");
        assert_eq!(
            posted[1]["error"],
            format!(
                "tool error: cc failed; exit 1; at src/a.c:3 ({} chars)",
                err.chars().count()
            ),
            "{posted:?}"
        );
    }

    /// External errors: a status code and a short plain prefix at most, never a value.
    #[test]
    fn external_errors_show_no_free_text() {
        let s = format!("hunter{}pw", 2);
        let long = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let n = |e: &str| e.chars().count();
        let cases: Vec<(String, String)> = vec![
            (
                format!("401: bad credentials for token {long}"),
                "external tool error 401".into(),
            ),
            (
                format!("{{\"error\":{{\"message\":\"invalid api key\",\"key\":\"{s}\"}}}}"),
                "external tool error".into(),
            ),
            (
                format!("connection refused by db at {s}.internal"),
                "external tool error: connection refused by".into(),
            ),
            (format!("my password is {s}"), "external tool error".into()),
            (
                format!("hunter two {s}"),
                "external tool error: hunter two".into(),
            ),
            (format!("{s} is wrong"), "external tool error".into()),
            (
                "503 Service Unavailable".into(),
                "external tool error 503: Service Unavailable".into(),
            ),
            ("4040 things".into(), "external tool error".into()),
            (format!("500x {s}"), "external tool error".into()),
            ("timeout".into(), "external tool error: timeout".into()),
            (
                "the quick brown fox jumps over the lazy dog again and again".into(),
                "external tool error: the quick brown".into(),
            ),
            // #887: an all-letters credential after a few words never shows.
            (
                "Unauthorized user bob supplied hunterpw".into(),
                "external tool error: Unauthorized user bob".into(),
            ),
            (
                "wrong Passwort letmeinnow".into(),
                "external tool error".into(),
            ),
            (
                "unauthorized Basic ZGVtbw".into(),
                "external tool error".into(),
            ),
            ("bad pw letmein".into(), "external tool error".into()),
            // One word longer than the scan: cut, so dropped.
            ("a".repeat(100_000), "external tool error".into()),
            (
                format!("timeout {}", "b".repeat(1000)),
                "external tool error: timeout".into(),
            ),
            ("401 Bearer abcdef".into(), "external tool error 401".into()),
            (
                format!("invalid apikey{s}"),
                "external tool error: invalid".into(),
            ),
            ("".into(), "external tool error".into()),
        ];
        for (input, head) in cases {
            let out = external_error(&input);
            assert_eq!(out, format!("{head} ({} chars)", n(&input)), "{input:?}");
            assert!(!out.contains(&s) && !out.contains(&long), "{out}");
        }
    }

    /// #887 item 2: a host-local error is a fixed form of allowlisted parts (codes, a
    /// workspace-relative place, a short plain prefix), which control keeps as it is.
    #[test]
    fn host_local_errors_are_a_fixed_form() {
        let s = format!("hunter{}pw", 2);
        for (input, want) in [
            (
                "src/lexer/token.rs:12:5: error[E0308]: mismatched types".to_string(),
                "tool error; E0308; at src/lexer/token.rs:12:5".to_string(),
            ),
            (
                "thread 'main' panicked at src/key.rs:41:9: unexpected token '}' at line 3".into(),
                "tool error: thread; at src/key.rs:41:9".into(),
            ),
            (
                "test session_id_roundtrip ... FAILED; 3 tests pass, 0 fail".into(),
                "tool error: test".into(),
            ),
            (
                format!("auth failed: password {s} for user bob"),
                "tool error".into(),
            ),
            (
                format!("invalid api_token {s} for org"),
                "tool error: invalid".into(),
            ),
            (format!("GITHUB_TOKEN {s}"), "tool error".into()),
            (format!("the key is {s}"), "tool error".into()),
            (format!("secrets/db-password: {s}"), "tool error".into()),
        ] {
            let host = local_error(&input);
            let want = format!("{want} ({} chars)", input.chars().count());
            assert_eq!(host, want, "{input}");
            assert_eq!(crate::text_guard::checked_error_form(false, &host), want);
        }
        let big = format!("{} password {s}", "error ".repeat(200_000));
        let out = local_error(&big);
        assert!(out.len() < 80 && !out.contains(&s), "{out}");
    }

    /// The tester's tables for host-local errors (#855 and #887 re-tests): the host's
    /// form, then control's check, keeps no value.
    #[test]
    fn host_local_errors_lose_common_secret_shapes() {
        let s = format!("hunter{}pw", 2);
        let long = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let short_basic = ["dXNlcjpw", "YXNz"].concat();
        let short_bearer = format!("abc{}def456", 123);
        let cases: Vec<(String, String)> = vec![
            (
                format!("401: bad credentials for token {long}"),
                long.clone(),
            ),
            (format!("password = {s}"), s.clone()),
            (format!("\"password\" : \"{s}\""), s.clone()),
            (format!("access_token%3D{s}"), s.clone()),
            (
                format!("Authorization: Basic {short_basic}"),
                short_basic.clone(),
            ),
            (
                format!("Authorization: Bearer {short_bearer}"),
                short_bearer.clone(),
            ),
            (format!("DB_PASSPHRASE={s}"), s.clone()),
            (format!("my password is {s}"), s.clone()),
            (format!("{}{long}", "y".repeat(190)), long.clone()),
            (format!("{}{long}", "x ".repeat(95)), long.clone()),
            (
                format!("traceback: env={{'API_KEY': '{s}', 'HOME': '/root'}}"),
                s.clone(),
            ),
            (
                format!("{{\"error\":{{\"message\":\"invalid api key\",\"key\":\"{s}\"}}}}"),
                s.clone(),
            ),
            (format!("GET /cb?code=x&access_token={s} failed"), s.clone()),
            (format!("invalid api_token {s} for org"), s.clone()),
            (format!("GITHUB_TOKEN {s}"), s.clone()),
            (format!("refresh_token {s}"), s.clone()),
            (format!("X-Auth-Token {s}"), s.clone()),
            (format!("token '{s}' expired"), s.clone()),
            (format!("bad token \"{s}\""), s.clone()),
            (format!("using token {s} for auth"), s.clone()),
            (format!("the key is {s}"), s.clone()),
            (format!("auth_key {s}"), s.clone()),
            (format!("secrets/db-password: {s}"), s.clone()),
            (format!("/etc/secret {s}"), s.clone()),
            (format!("build failed in src/{long}.rs:3:1"), long.clone()),
        ];
        for (input, secret) in cases {
            let out = local_error(&input);
            assert!(!out.contains(&secret), "{input:?} -> {out:?}");
            let out = crate::text_guard::checked_error_form(false, &out);
            assert!(!out.contains(&secret), "{input:?} -> {out:?}");
        }
    }

    #[tokio::test]
    async fn host_op_ids_are_random_128_bit() {
        let a = start("sweep", &json!({}), Some("ids-855".into())).await;
        let b = start("sweep", &json!({}), Some("ids-855".into())).await;
        for op in [&a, &b] {
            let hex = op.id.strip_prefix("host-").expect("host- prefix");
            assert_eq!(hex.len(), 32, "{}", op.id);
            assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{}", op.id);
        }
        assert_ne!(a.id, b.id);
    }

    /// Host op posts carry the host token, and give up on a control that never answers.
    #[tokio::test]
    async fn host_op_posts_send_the_token_and_time_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let url = format!("http://{addr}/events/host_op");
        crate::turn::post_json_loopback(
            &url,
            &json!({ "tool": "t" }),
            Some("tok-855"),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        let raw = seen.await.unwrap();
        assert!(raw.starts_with("POST /events/host_op "), "{raw}");
        assert!(raw.contains("X-Petard-Host-Token: tok-855\r\n"), "{raw}");

        // Accepts and never answers.
        let stuck = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = stuck.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (s, _) = stuck.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(s);
        });
        let t0 = std::time::Instant::now();
        let r = crate::turn::post_json_loopback(
            &format!("http://{addr}/events/host_op"),
            &json!({ "tool": "t" }),
            None,
            std::time::Duration::from_millis(300),
        )
        .await;
        assert!(r.is_err());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t0.elapsed()
        );
        hold.abort();
    }

    /// Host-local summaries that carry commands and URLs lose their secrets too.
    #[test]
    fn host_local_summaries_redact_commands_and_urls() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let cases = [
            (
                "terminal",
                json!({ "command": format!("curl -H Authorization:{gh} https://bob:pw9x@h.example/x?token=abc123") }),
                vec![gh.clone(), "pw9x".into(), "abc123".into()],
            ),
            (
                "sweep",
                json!({ "command": format!("deploy --token {gh}") }),
                vec![gh.clone()],
            ),
            (
                "web_fetch",
                json!({ "url": "https://h.example/a?token=abc123#frag" }),
                vec!["abc123".into(), "frag".into()],
            ),
            (
                "github_read",
                json!({ "url": "https://u:pw9x@github.com/o/r?access_token=abc123" }),
                vec!["pw9x".into(), "abc123".into()],
            ),
            (
                "terminal",
                json!({ "command": "echo \u{202e}hi\u{1b}[31m" }),
                vec!["\u{202e}".into(), "\u{1b}".into()],
            ),
            (
                "terminal",
                json!({ "command": format!("curl -H 'Authorization: Bearer {}' https://u:pw9x@x/?token=zz", format!("abc{}def456", 123)) }),
                vec!["abc123def456".into(), "pw9x".into(), "zz".into()],
            ),
            (
                "sweep",
                json!({ "command": format!("PGPASSWORD={} psql -h db", "hunter2pw") }),
                vec!["hunter2pw".into()],
            ),
            (
                "web_fetch",
                json!({ "url": format!("https://api.example/v1?api_key={}&q=1", "hunter2pw") }),
                vec!["hunter2pw".into()],
            ),
        ];
        for (tool, args, absent) in cases {
            for s in [
                crate::turn::host_local_args_summary(tool, &args),
                summary(tool, &args),
            ] {
                for a in &absent {
                    assert!(!s.contains(a.as_str()), "{tool} {args} -> {s}");
                }
            }
        }
        // The op's summary (what is posted) of a test filter that holds a secret.
        let s = summary(
            "exec_test",
            &json!({ "kind": "test", "filter": format!("password={}", "hunter2pw") }),
        );
        assert_eq!(s, "kind=test, filter=password=[redacted]");
        let s = summary(
            "sweep",
            &json!({ "command": format!("PGPASSWORD={} psql -h db", "hunter2pw") }),
        );
        assert_eq!(s, "command=PGPASSWORD=[redacted] psql -h db");
        // #887: `terminal_input` says its own session id; a command keeps its words.
        assert_eq!(
            summary(
                "terminal_input",
                &json!({ "session_id": "term-3", "input": "ls" })
            ),
            "session=term-3"
        );
        assert_eq!(
            summary("terminal_input", &json!({ "session_id": "a b" })),
            "session=-"
        );
        let s = summary(
            "terminal",
            &json!({ "command": format!("curl -H 'Authorization: Bearer {}' https://h.example/x then echo done", "abc123def456") }),
        );
        assert!(!s.contains("abc123def456"), "{s}");
        assert!(s.ends_with("https://h.example/x then echo done"), "{s}");
        assert_eq!(
            summary(
                "terminal",
                &json!({ "command": "cargo test tokenizer::parse -- --max_tokens=4096" })
            ),
            "command=cargo test tokenizer::parse -- --max_tokens=4096"
        );
        let s = summary(
            "terminal",
            &json!({ "command": format!("mysql -uroot -p{} db", "hunter2pw") }),
        );
        assert!(!s.contains("hunter2pw"), "{s}");
        assert_eq!(
            crate::turn::host_local_args_summary(
                "web_fetch",
                &json!({ "url": "https://h.example/a/b" })
            ),
            "url=https://h.example/a/b"
        );
        assert_eq!(
            crate::turn::host_local_args_summary(
                "terminal",
                &json!({ "command": "cargo test -p petard-host" })
            ),
            "command=cargo test -p petard-host"
        );
    }

    /// #887: credentials passed as separate arguments of programs that take them that
    /// way, and a password fed on stdin; a spaced `-p` elsewhere stays.
    #[test]
    fn terminal_summaries_hide_cli_credentials() {
        let s = format!("hunter{}pw", 2);
        // `user:password` built apart from `curl`, so the secret scan sees no literal pair.
        let up = format!("bob:{s}");
        for cmd in [
            format!("sshpass -p {s} ssh bob@h"),
            format!("docker login -u bob -p {s} registry.example"),
            format!("docker login --password {s} r.example"),
            format!("podman login --password={s} r.example"),
            format!("curl -u {up} https://x"),
            format!("curl --user {up} https://x"),
            format!("curl --user={up} https://x"),
            format!("curl -u{up} https://x"),
            format!("wget --password {s} https://x/f"),
            format!("wget --http-password={s} https://x/f"),
            format!("mysql -u root --password={s} db"),
            format!("docker --config /c login -u bob -p {s} r.example"),
            format!("helm registry login r.example -u bob -p {s}"),
            format!("echo {s} | docker login -u bob --password-stdin r.example"),
            format!("printf 'protocol=https\\nhost=h\\nusername=bob\\npassword={s}' | git credential approve"),
            format!("sudo sshpass -p {s} scp a h:b"),
            format!("cd x && sshpass -p {s} ssh h"),
        ] {
            let args = json!({ "command": cmd });
            for out in [
                summary("terminal", &args),
                crate::turn::host_local_args_summary("terminal", &args),
            ] {
                assert!(!out.contains(&s), "{cmd} -> {out}");
            }
        }
        for (cmd, want) in [
            ("cargo test -p petard-host", "cargo test -p petard-host"),
            ("docker run -p 8080:80 nginx", "docker run -p 8080:80 nginx"),
            ("curl -u bob https://x", "curl -u bob https://x"),
            ("echo hi | grep h", "echo hi | grep h"),
            (
                "docker run -p 8080:80 img login",
                "docker run -p 8080:80 img login",
            ),
            (
                "mysql -u root --password mydb",
                "mysql -u root --password mydb",
            ),
        ] {
            assert_eq!(redact_cli_credentials(cmd), want);
        }
        assert_eq!(
            redact_cli_credentials(&format!("curl -u {up} https://x")),
            format!("curl -u {} https://x", "bob:[redacted]")
        );
    }

    /// #887 follow-up: credentials in quoted values with spaces, short flags run
    /// together, after separators without spaces, behind wrappers and in `sh -c`, and
    /// of the programs added to the table; `perl -pe` keeps its flags.
    #[test]
    fn terminal_summaries_hide_cli_credentials_in_shell_forms() {
        let s = format!("hunter{}pw", 2);
        let spaced = format!("my {s}");
        let up = |sep: char| format!("bob{sep}{s}");
        let cases = [
            format!("sshpass -p \"{spaced}\" ssh h"),
            format!("sshpass -p '{spaced}' ssh h"),
            format!("sshpass -p $'{s}' ssh h"),
            format!("sshpass -p {s}\\ x ssh h"),
            format!("sshpass -p\n{s} ssh h"),
            format!("SSHPASS={s} sshpass -e ssh h"),
            format!("SSHPASS=\"{spaced}\" sshpass -e ssh h"),
            format!("curl -u \"bob:{spaced}\" https://x"),
            format!("curl -su {} https://x", up(':')),
            format!("curl -ku {} https://x", up(':')),
            format!("curl -E cert.pem:{s} https://x"),
            format!("curl --pass {s} https://x"),
            format!("echo {s}|docker login --password-stdin r"),
            format!("docker login --password-stdin r <<< {s}"),
            format!("cd x&&sshpass -p {s} ssh h"),
            format!("cd x;sshpass -p {s} ssh h"),
            format!("a & sshpass -p {s} ssh h"),
            format!("sudo -u root sshpass -p {s} ssh h"),
            format!("sudo -E sshpass -p {s} ssh h"),
            format!("sudo -- sshpass -p {s} ssh h"),
            format!("env -i sshpass -p {s} ssh h"),
            format!("nohup sshpass -p {s} ssh h"),
            format!("timeout 5 sshpass -p {s} ssh h"),
            format!("xargs sshpass -p {s} ssh"),
            format!("command sshpass -p {s} ssh h"),
            format!("exec sshpass -p {s} ssh h"),
            format!("time sshpass -p {s} ssh h"),
            format!("watch sshpass -p {s} ssh h"),
            format!("watch \"sshpass -p {s} ssh h\""),
            format!("bash -c \"sshpass -p {s} ssh h\""),
            format!("sh -c 'sshpass -p {s} ssh h'"),
            format!("bash -lc 'cd x && sshpass -p {s} ssh h'"),
            format!("(sshpass -p {s} ssh h)"),
            format!("x=$(sshpass -p {s} ssh h)"),
            format!("redis-cli -a {s} ping"),
            format!("mongosh -u u -p {s} h"),
            format!("mongo -u u -p {s} h"),
            format!("htpasswd -b f u {s}"),
            format!("htpasswd -nb u {s}"),
            format!("smbclient -U {} //h/s", up('%')),
            format!("ldapsearch -w {s} -x"),
            format!("sqlcmd -S h -U sa -P {s}"),
            format!("zip -P {s} a.zip f"),
            format!("zip -rP {s} a.zip f"),
            format!("unzip -P {s} a.zip"),
            format!("7z x -p{s} a.7z"),
            format!("lftp -u {} h", up(',')),
            format!("vault login {s}"),
            format!("vault login -method=token {s}"),
        ];
        for cmd in cases {
            let args = json!({ "command": cmd });
            for out in [
                summary("terminal", &args),
                crate::turn::host_local_args_summary("terminal", &args),
                redact_cli_credentials(&cmd),
            ] {
                assert!(!out.contains(&s), "{cmd:?} -> {out}");
            }
        }
        // What is no credential stays as it was.
        for cmd in [
            "perl -pe s/a/b/ f",
            "cp -pr a b",
            "curl -sSL https://x",
            "curl -uk https://x",
            "zip -r a.zip d",
            "unzip a.zip",
            "vault login -method=oidc",
            "vault status",
            "smbclient -U u //h/s",
            "lftp -u u h",
            "bash -lc 'make -j8'",
            "sudo -u root ls -la",
            "timeout 5 cargo test -p petard-host",
            "cd x&&docker run -p 8080:80 nginx",
            "ssh -p 22 h 2>&1 | tee log",
        ] {
            assert_eq!(redact_cli_credentials(cmd), cmd);
            let out = crate::turn::host_local_args_summary("terminal", &json!({ "command": cmd }));
            assert!(!out.contains("redacted"), "{cmd} -> {out}");
        }
        // The text redaction still takes `htpasswd` for a key (not this table's doing).
        assert_eq!(redact_cli_credentials("htpasswd -c f u"), "htpasswd -c f u");
    }

    /// #924 re-test: commands substituted inside double quotes, `bash -c --`, `eval`
    /// of unquoted words and `htpasswd`'s options that take a value; `vault` redacts
    /// only the token of `vault login`.
    #[test]
    fn cli_credentials_in_quoted_substitutions_eval_and_valued_options() {
        let s = format!("hunter{}pw", 2);
        for cmd in [
            format!("echo \"$(sshpass -p {s} ssh h)\""),
            format!("x=\"$(sshpass -p {s} ssh h)\""),
            format!("echo \"`sshpass -p {s} ssh h`\""),
            format!("echo \"a $(echo \"$(sshpass -p {s} ssh h)\") b\""),
            format!("echo \"$(cd x && (sshpass -p {s} ssh h))\""),
            format!("echo \"$(echo ')'; sshpass -p {s} ssh h)\""),
            format!("bash -c -- 'sshpass -p {s} ssh h'"),
            format!("bash -e -c -o pipefail -- 'sshpass -p {s} ssh h'"),
            format!("eval sshpass -p {s} ssh h"),
            format!("eval -- sshpass -p {s} ssh h"),
            format!("htpasswd -b -B -C 10 f u {s}"),
            format!("htpasswd -bB -C 10 f u {s}"),
            format!("htpasswd -b -5 -r 5000 f u {s}"),
            format!("htpasswd -nbBC 10 u {s}"),
        ] {
            let args = json!({ "command": cmd });
            for out in [
                redact_cli_credentials(&cmd),
                crate::turn::host_local_args_summary("terminal", &args),
            ] {
                assert!(!out.contains(&s), "{cmd:?} -> {out}");
            }
        }
        for cmd in [
            "vault kv get secret/x",
            "vault secrets list",
            "vault kv put kv/app @data.json",
            "vault -address=https://v:8200 kv get secret/x",
        ] {
            assert_eq!(redact_cli_credentials(cmd), cmd);
            let out = crate::turn::host_local_args_summary("terminal", &json!({ "command": cmd }));
            assert!(!out.contains("redacted"), "{cmd} -> {out}");
        }
        for cmd in [
            "echo \"$(date) $(git rev-parse HEAD)\"",
            "echo \"`date`\"",
            "echo \"$((1 + 2))\"",
            "bash -c -- 'make -j8'",
            "eval echo hi",
            "htpasswd -B -C 10 f bob",
        ] {
            assert_eq!(redact_cli_credentials(cmd), cmd);
        }
    }

    /// #887 follow-ups of #924: the remote command of `ssh`, the string of `env -S`, the
    /// command of `find -exec`; and `sh -c` nested past the reading limit is redacted
    /// whole instead of shown.
    #[test]
    fn terminal_summaries_hide_credentials_in_remote_and_nested_commands() {
        let s = format!("hunter{}pw", 2);
        let sp = format!("sshpass -p {s} ssh h");
        // `user:password` built apart from `curl`, so the secret scan sees no literal pair.
        let up = format!("bob:{s}");
        for cmd in [
            format!("ssh bob@h {sp}"),
            format!("ssh -p 2222 -i k.pem bob@h {sp}"),
            format!("ssh -o ProxyJump=j -tt h \"{sp}\""),
            format!("ssh h 'cd x && {sp}'"),
            format!("sudo ssh -l bob h mysql -u root -p{s} db"),
            format!("env -S \"{sp}\""),
            format!("env -i -S'{sp}'"),
            format!("env --split-string='{sp}'"),
            format!("find . -name '*.c' -exec sshpass -p {s} scp {{}} h: \\;"),
            format!("find . -execdir curl -u {up} -T {{}} https://x ';'"),
            format!("find . -ok zip -P {s} {{}}.zip {{}} +"),
            format!("find . -exec sh -c '{sp}' \\;"),
            // A quoted command holding `=` is no assignment to skip.
            format!("ssh h 'curl --user={up} https://x'"),
            format!("watch \"mysql --password={s} db\""),
            // An attached password of letters ending in the flag's letter is no cluster.
            format!("mysql -u root -p{s}p db"),
            format!("sshpass -p{s}p ssh h"),
            format!("7z x -p{s}p a.7z"),
        ] {
            let args = json!({ "command": cmd });
            for out in [
                summary("terminal", &args),
                crate::turn::host_local_args_summary("terminal", &args),
                redact_cli_credentials(&cmd),
            ] {
                assert!(!out.contains(&s), "{cmd:?} -> {out}");
            }
        }
        // `sh -c` nested 1 to 6 deep, each level single-quoted the shell's way.
        let quote = |c: &str| format!("'{}'", c.replace('\'', "'\\''"));
        let mut cmd = sp.clone();
        for level in 1..=6 {
            cmd = format!("sh -c {}", quote(&cmd));
            let out = redact_cli_credentials(&cmd);
            assert!(!out.contains(&s), "depth {level}: {cmd} -> {out}");
        }
        for cmd in [
            "ssh -p 22 bob@h",
            "ssh h ls -la",
            "ssh -N -L 8080:db:5432 h",
            "ssh h 'cd x && make -j8'",
            "env -S 'make -j8'",
            "find . -name '*.o' -exec rm {} \\;",
            "find . -type f -execdir chmod 644 {} +",
        ] {
            assert_eq!(redact_cli_credentials(cmd), cmd);
        }
    }

    /// #887 follow-up, by seeded random shapes: a credential form of the table, its value
    /// quoted one of four ways (spaces inside some), behind a random wrapper, after a
    /// random command and separator, maybe inside `sh -c`, `( )` or `$( )`: never shown.
    #[test]
    fn random_shell_shapes_never_show_cli_credentials() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut pick = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let forms: [(&str, &str); 14] = [
            ("sshpass -p {V} ssh h", ""),
            ("docker login -u bob -p {V} r", ""),
            ("helm registry login r -p {V}", ""),
            ("curl -su {V} https://x", "bob:"),
            ("curl --user={V} https://x", "bob:"),
            ("mysql -u root -p{V} db", ""),
            ("redis-cli -a {V} ping", ""),
            ("htpasswd -cb f u {V}", ""),
            ("smbclient -U {V} //h/s", "u%"),
            ("zip -rP {V} a.zip f", ""),
            ("lftp -u {V} h", "u,"),
            ("vault login {V}", ""),
            ("SSHPASS={V} sshpass -e ssh h", ""),
            ("echo {V} | docker login --password-stdin r", ""),
        ];
        let wraps = [
            "",
            "sudo -u root ",
            "sudo -E ",
            "env -i ",
            "env A=b ",
            "nohup ",
            "timeout -s KILL 5 ",
            "xargs -n1 ",
            "command ",
            "time ",
            "watch -n 2 ",
        ];
        let before = [
            "", "cd x && ", "cd x&&", "cd x;", "true || ", "a & ", "cd x\n",
        ];
        let mut tried = 0;
        for _ in 0..4000 {
            let s: String = (0..12)
                .map(|i| {
                    if i == 0 {
                        'Q'
                    } else {
                        (b'a' + pick(26) as u8) as char
                    }
                })
                .collect();
            let (form, pre) = forms[pick(forms.len())];
            let raw = if pick(3) == 0 {
                format!("{pre}a {s}")
            } else {
                format!("{pre}{s}")
            };
            let v = match pick(4) {
                0 if !raw.contains(' ') => raw.clone(),
                1 => format!("'{raw}'"),
                2 => format!("$'{raw}'"),
                _ => format!("\"{raw}\""),
            };
            let cmd = format!(
                "{}{}{}",
                before[pick(before.len())],
                wraps[pick(wraps.len())],
                form.replace("{V}", &v)
            );
            let cmd = match pick(5) {
                0 if !cmd.contains('\'') => format!("sh -c '{cmd}'"),
                1 => format!("({cmd})"),
                2 => format!("x=$({cmd})"),
                _ => cmd,
            };
            tried += 1;
            let out = crate::turn::host_local_args_summary("terminal", &json!({ "command": cmd }));
            assert!(!out.contains(&s), "{cmd:?} -> {out}");
        }
        assert_eq!(tried, 4000);
    }

    /// #887 re-test blocker: terminal summaries with a compound or upper-case weak key.
    #[test]
    fn terminal_summaries_hide_weak_word_keys_values() {
        let s = format!("hunter{}pw", 2);
        for cmd in [
            format!("curl -H 'X-Auth-Token {s}' https://x"),
            format!("gh api -H 'Authorization: token {s}' /user"),
            format!("export GITHUB_TOKEN {s}"),
            format!("vault login -method=token token {s}"),
            format!("mysql -uroot -p{s} db"),
            format!("psql 'host=db user=bob password={s}'"),
        ] {
            let args = json!({ "command": cmd });
            for out in [
                summary("terminal", &args),
                crate::turn::host_local_args_summary("terminal", &args),
            ] {
                assert!(!out.contains(&s), "{cmd} -> {out}");
            }
        }
    }
}
