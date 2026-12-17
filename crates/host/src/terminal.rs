// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host-local `terminal` tool: a shell in the sandbox VM.
//!
//! The command string is passed to the platform shell with no allowlist. The tool can be
//! left unassigned in Facts; this module does not add a mutation gate.
//!
//! A single PATH `git fetch`, `pull`, `clone`, `ls-remote`, or `submodule` invocation in a
//! GitHub project is exec'd directly with a one-command credential helper that git asks
//! only for `https://github.com` and `https://www.github.com` (#979, #1014): the person's
//! read-only GitHub token goes to GitHub and nowhere else, whatever URL, remote name,
//! `insteadOf` rewrite, submodule URL or redirect the command reaches. The helper checks the
//! host git passes it again and refuses while a TLS or proxy setting is in effect (see
//! [`crate::mount::ScopedCredential`]). There is no askpass, and the token is in no
//! environment variable or argument. A path to another git, `--exec-path`, a shell line
//! that only mentions those words, or a chained command (`sh -c`, `;`, `&&`) does not get
//! the helper. A direct `git push` is refused before it runs (petard-host's `terminal`
//! dispatch): Petard holds no write credential. The process clears fsmonitor and the hooks
//! path, and resets the credential helper list after every other `-c`. Every child gets
//! only the environment [`crate::sandbox_env`] allows (toolchain variables, no secret,
//! no Petard configuration: #772), and tool output is scrubbed.

use crate::env_source::EnvSource;
use crate::terminal_session::{Exit, Session, Settled, StopOnDrop, Store, Stream};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

pub const TOOL_NAME: &str = "terminal";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_COMMAND_CHARS: usize = 8_000;
const MAX_OUTPUT_CHARS: usize = 32_000;

pub fn tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Run a shell command in the sandbox VM and return stdout, stderr, and the exit code. Working directory defaults to the project root. Use it when you need a terminal. There is no command allowlist. A single git fetch, pull, clone, ls-remote, or submodule command of a GitHub repository uses the person's read-only GitHub token, when they added one. Nothing here can push: `git push` is refused, and changes leave the sandbox only through the person's Export of an approved revision. Stdin stays open: a command that stops on an input prompt returns waiting_for_input with a session_id, and you answer it with terminal_input. Redirect stdin (`< /dev/null`) for a command that should read nothing.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to run, for example `ls -la` or `echo hello`"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory. Relative paths start at the project root. Defaults to the project root."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Seconds before the command is stopped (default 120, max 600)"
                    }
                },
                "required": ["command"]
            }
        }
    })
}

/// Runs one command. With `sessions`, it runs as a live session (#293): stdin stays open,
/// and a command that stops on an input prompt returns `waiting_for_input` while it keeps
/// running. Without (a sweep), stdin is closed and the call waits for the exit.
pub async fn run_tool(
    project_root: &Path,
    args: &Value,
    auth: Option<&crate::mount::CloneAuth>,
    sessions: Option<&Arc<Store>>,
) -> Result<Value> {
    run_tool_with_env(project_root, args, auth, sessions, &EnvSource::process()).await
}

/// `run_tool` with the environment it reads and the child inherits taken from `env`.
async fn run_tool_with_env(
    project_root: &Path,
    args: &Value,
    auth: Option<&crate::mount::CloneAuth>,
    sessions: Option<&Arc<Store>>,
    env: &EnvSource,
) -> Result<Value> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("command required"))?;
    if command.chars().count() > MAX_COMMAND_CHARS {
        bail!("command is too long (max {MAX_COMMAND_CHARS} characters)");
    }
    let cwd = resolve_cwd(project_root, args.get("cwd").and_then(Value::as_str))?;
    let limit = timeout_from(args)?;
    let network = git_network_invocation(command);
    // Scoped to GitHub at the git level (#1014): git offers it to no other host.
    let credential = match (network.as_ref(), auth) {
        (Some(_), Some(auth)) => Some(
            crate::mount::ScopedCredential::start(auth, "https", &GITHUB_CREDENTIAL_HOSTS)
                .inspect_err(|_| tracing::warn!("git credential helper was not created"))?,
        ),
        _ => None,
    };

    let mut cmd = match network.as_ref() {
        Some(git) => {
            let mut argv = git.argv.clone();
            if let Some(credential) = &credential {
                // After the lockdown, so after every `-c` the command gave.
                argv.splice(git.config_end..git.config_end, credential.config_args());
            }
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GCM_INTERACTIVE", "Never");
            cmd
        }
        None => shell(command),
    };
    // A live session runs in a pseudo-terminal where there is one, so interactive programs
    // behave as they do for a person: prompts, `getpass`, line editing.
    #[cfg(unix)]
    let pty = match sessions {
        Some(_) => Some(pty::open()?),
        None => None,
    };
    #[cfg(unix)]
    let pty_master = match pty {
        Some((master, slave)) => {
            cmd.stdin(std::process::Stdio::from(slave.try_clone()?))
                .stdout(std::process::Stdio::from(slave.try_clone()?))
                .stderr(std::process::Stdio::from(slave));
            pty::controlling_terminal(&mut cmd);
            Some(master)
        }
        None => None,
    };
    #[cfg(not(unix))]
    let pty_master: Option<std::convert::Infallible> = None;
    if pty_master.is_none() {
        let stdin = if sessions.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        };
        cmd.stdin(stdin)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Its own process group, so a timeout can stop everything the command started.
        // (A terminal session is its own session leader instead.)
        #[cfg(unix)]
        cmd.process_group(0);
    }
    cmd.current_dir(&cwd).kill_on_drop(true);
    // Only what a sandbox command may see: no host token, model key or other secret (#772).
    cmd.env_clear()
        .envs(crate::sandbox_env::for_agent_command(env.vars()));
    // Cargo builds land in the project's own `target/`, as they do for the structured
    // build / test tools, so a binary built here is the one `run_binary` and the debugger
    // see. Colour and CARGO_HOME stay as inherited: a terminal is for a person to read.
    //
    // A cwd inside a different cargo workspace nested in the project (`tools/foo` with its
    // own `[workspace]`) is not pinned, so the two do not share one target dir; petard-host's
    // own target dir settings are still dropped, so it builds in its default `target/`. This
    // is decided from the cwd at spawn: `cd tools/foo && cargo build` from the project root
    // still gets the project's target dir.
    if crate::toolchain::in_other_cargo_workspace(project_root, &cwd) {
        cmd.env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR");
    } else {
        crate::toolchain::pin_cargo_target_dir(&mut cmd, project_root);
    }
    // The environment set above is the sandbox's: no GIT_ASKPASS, GIT_CONFIG_* or token.
    let ask = credential;
    if let Some(dir) = crate::toolchain::tool_tmpdir(project_root) {
        if std::fs::create_dir_all(&dir).is_ok() {
            cmd.env("TMPDIR", &dir);
        }
    }

    let started = Instant::now();
    // The OS reason goes in the message itself: callers show only the top line, and
    // "spawn terminal command" alone hid an `Operation not permitted` from the sandbox.
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawn terminal command in {}: {e}", cwd.display()))?;
    // The command holds the terminal's other end now: the parent's copies must close, or
    // reading the terminal never ends.
    drop(cmd);
    let group = child.id();
    let secrets = secrets_to_scrub(auth, env);
    let session = sessions.map(|store| {
        #[cfg(unix)]
        let input: Option<crate::terminal_session::Input> = match &pty_master {
            Some(master) => Some(Box::new(master.clone())),
            None => child.stdin.take().map(|s| Box::new(s) as _),
        };
        #[cfg(not(unix))]
        let input: Option<crate::terminal_session::Input> =
            child.stdin.take().map(|s| Box::new(s) as _);
        let session = Arc::new(Session::new(
            store.next_id(),
            project_root,
            command.to_string(),
            cwd.display().to_string(),
            group,
            input,
            secrets.clone(),
        ));
        #[cfg(unix)]
        if let Some(master) = &pty_master {
            session.set_pty(master.clone());
        }
        store.insert(Arc::clone(&session));
        session
    });
    let tee = |stream| {
        session.as_ref().map(|s| {
            s.reader_started();
            (Arc::clone(s), stream)
        })
    };
    let stdout_sink = Captured::default();
    let stderr_sink = Captured::default();
    // A terminal has one output stream: stdout and stderr both arrive as stdout.
    #[cfg(unix)]
    let stdout_task = match &pty_master {
        Some(master) => tokio::spawn(read_pipe(
            Some(master.clone()),
            stdout_sink.clone(),
            tee(Stream::Out),
        )),
        None => tokio::spawn(read_pipe(
            child.stdout.take(),
            stdout_sink.clone(),
            tee(Stream::Out),
        )),
    };
    #[cfg(not(unix))]
    let stdout_task = tokio::spawn(read_pipe(
        child.stdout.take(),
        stdout_sink.clone(),
        tee(Stream::Out),
    ));
    let stderr_task = tokio::spawn(read_pipe(
        child.stderr.take(),
        stderr_sink.clone(),
        tee(Stream::Err),
    ));

    let mut stopped = false;
    let (code, timed_out) = match &session {
        None => {
            let out = wait_child(child, limit, group).await?;
            drop(ask);
            out
        }
        Some(session) => {
            // The process outlives this call when it stops on a prompt, so a task owns it.
            let waiter = Arc::clone(session);
            tokio::spawn(async move {
                let (code, timed_out) = wait_child(child, limit, group).await.unwrap_or((1, false));
                drop(ask);
                waiter.finish(Exit {
                    code,
                    timed_out,
                    stopped: false,
                });
            });
            let mut guard = StopOnDrop::new(Arc::clone(session));
            match session.settle().await {
                Settled::Prompt(prompt) => {
                    guard.disarm();
                    return Ok(crate::terminal_session::waiting_json(session, &prompt, 0));
                }
                Settled::Exited(exit) => {
                    stopped = exit.stopped;
                    (exit.code, exit.timed_out)
                }
            }
        }
    };
    // Processes the command left running inherit its stdout/stderr and keep them open, so
    // the readers can wait forever for end-of-file. Stop collecting after a short grace.
    let output_held_open = !drain_readers(stdout_task, stderr_task, OUTPUT_GRACE).await;
    let (stdout, stdout_byte_cap) = stdout_sink.take();
    let (stderr, stderr_byte_cap) = stderr_sink.take();
    let (stdout, stdout_truncated) = finish_output(stdout, stdout_byte_cap, &secrets);
    let (stderr, stderr_truncated) = finish_output(stderr, stderr_byte_cap, &secrets);
    let command = scrub_secrets(command, &secrets);
    let mut notes = Vec::new();
    if timed_out {
        notes.push(format!(
            "terminal command timed out after {}s; its process group was killed{}",
            limit.as_secs(),
            if session.is_some() {
                " (if it was reading stdin without a prompt, redirect it from /dev/null)"
            } else {
                ""
            }
        ));
    }
    if stopped {
        notes.push("terminal command was stopped from the Terminal tab".to_owned());
    }
    if output_held_open {
        notes.push(OUTPUT_HELD_OPEN_NOTE.to_owned());
    }
    let stderr = append_notes(stderr, &notes);

    let mut out = json!({
        "ok": code == 0 && !timed_out && !stopped,
        "command": command,
        "cwd": cwd.display().to_string(),
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
        "timed_out": timed_out,
        "output_held_open": output_held_open,
        "duration_ms": started.elapsed().as_millis() as u64,
    });
    if let Some(session) = &session {
        out["session_id"] = json!(session.id);
    }
    Ok(out)
}

/// Waits for the command, killing its process group at `limit`. Returns the exit code and
/// whether it timed out.
async fn wait_child(
    mut child: tokio::process::Child,
    limit: Duration,
    group: Option<u32>,
) -> Result<(i32, bool)> {
    match timeout(limit, child.wait()).await {
        Ok(status) => {
            let status = status.context("wait terminal command")?;
            Ok((status.code().unwrap_or(1), false))
        }
        Err(_) => {
            kill_process_group(group);
            child.start_kill().ok();
            let _ = child.wait().await;
            Ok((-1, true))
        }
    }
}

/// How long to keep reading output after the command's shell has exited.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

const OUTPUT_HELD_OPEN_NOTE: &str = "a process started by this command still held stdout/stderr \
after the command finished, so output collection stopped; redirect a background process's \
output (for example `cmd > out.log 2>&1 &`) to keep it running quietly";

fn append_notes(stderr: String, notes: &[String]) -> String {
    let mut out = stderr;
    for note in notes {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(note);
    }
    out
}

/// Waits up to `grace` for both readers to reach end-of-file. Returns false, after
/// stopping them, when some process still holds a pipe open.
async fn drain_readers(
    stdout: tokio::task::JoinHandle<()>,
    stderr: tokio::task::JoinHandle<()>,
    grace: Duration,
) -> bool {
    let stdout_abort = stdout.abort_handle();
    let stderr_abort = stderr.abort_handle();
    let finished = timeout(grace, async {
        let _ = stdout.await;
        let _ = stderr.await;
    })
    .await
    .is_ok();
    if !finished {
        stdout_abort.abort();
        stderr_abort.abort();
    }
    finished
}

/// SIGKILL to the command's process group (it was spawned as the group leader), so
/// background jobs and build children do not outlive a timeout.
#[cfg(unix)]
pub(crate) fn kill_process_group(group: Option<u32>) {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    if let Some(id) = group.and_then(|id| i32::try_from(id).ok()) {
        let _ = killpg(Pid::from_raw(id), Signal::SIGKILL);
    }
}

/// Windows has no process groups: `taskkill /T /F` ends the command's whole process tree
/// (cmd.exe and what it started), so a child such as `ping` cannot keep the pipes open.
#[cfg(windows)]
pub(crate) fn kill_process_group(group: Option<u32>) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if let Some(pid) = group {
        // Full path: a bare name would also search the app's own directory first.
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let taskkill = std::path::Path::new(&root)
            .join("System32")
            .join("taskkill.exe");
        let _ = std::process::Command::new(taskkill)
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn kill_process_group(_group: Option<u32>) {}

/// One PATH git network command. Credential helpers, includes, fsmonitor, and
/// the hooks path are already overridden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitNetwork {
    pub argv: Vec<String>,
    pub subcommand: String,
    /// Where `argv`'s global options end (after the lockdown `-c`s, before the
    /// subcommand): a credential helper goes here, after every other `-c`.
    pub config_end: usize,
}

/// The hosts the read token is offered to: GitHub's own git host only (#1014).
pub(crate) const GITHUB_CREDENTIAL_HOSTS: [&str; 2] = ["github.com", "www.github.com"];

/// `Some` only when `command` is a single PATH `git` of fetch, pull, push,
/// clone, ls-remote, or submodule. A different program path, `--exec-path`,
/// shell syntax, or a non-network git command is `None`.
pub(crate) fn git_network_invocation(command: &str) -> Option<GitNetwork> {
    let words = shell_words(command)?;
    let program = words.first()?;
    if !is_path_git(program) {
        return None;
    }
    let mut argv = vec!["git".to_string()];
    let mut index = 1usize;
    let mut subcommand = None;
    let mut subcommand_at = None;
    while index < words.len() {
        let arg = &words[index];
        if is_exec_path(arg) {
            return None;
        }
        let class = if subcommand.is_none() {
            classify_global(arg)
        } else {
            classify_config_override(arg)
        };
        match class {
            Some(GlobalOpt::Keep) => {
                argv.push(arg.clone());
                index += 1;
            }
            Some(GlobalOpt::Drop) => {
                index += 1;
            }
            Some(GlobalOpt::Pair { drop_unsafe }) => {
                let value = words.get(index + 1)?;
                if is_exec_path(value) {
                    return None;
                }
                let drop_it = drop_unsafe && config_is_unsafe(value);
                if !drop_it {
                    argv.push(arg.clone());
                    argv.push(value.clone());
                }
                index += 2;
            }
            None => {
                if subcommand.is_none() {
                    subcommand_at = Some(argv.len());
                    subcommand = Some(arg.clone());
                }
                argv.push(arg.clone());
                index += 1;
            }
        }
    }
    let subcommand = subcommand?;
    if !matches!(
        subcommand.as_str(),
        "fetch" | "pull" | "push" | "clone" | "ls-remote" | "submodule"
    ) {
        return None;
    }
    let at = subcommand_at?;
    let mut locked = Vec::new();
    push_lockdown(&mut locked);
    let config_end = at + locked.len();
    argv.splice(at..at, locked);
    Some(GitNetwork {
        argv,
        subcommand,
        config_end,
    })
}

fn is_path_git(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') || program.contains(':') {
        return false;
    }
    program.eq_ignore_ascii_case("git") || program.eq_ignore_ascii_case("git.exe")
}

fn is_exec_path(arg: &str) -> bool {
    arg == "--exec-path" || arg.starts_with("--exec-path=")
}

fn push_lockdown(argv: &mut Vec<String>) {
    argv.push("-c".to_string());
    argv.push("core.fsmonitor=false".to_string());
    argv.push("-c".to_string());
    argv.push(format!("core.hooksPath={}", locked_hooks_path()));
    argv.push("-c".to_string());
    argv.push("credential.helper=".to_string());
}

fn locked_hooks_path() -> String {
    let dir = std::env::temp_dir().join(format!("petard-no-hooks-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir.to_string_lossy().replace('\\', "/")
}

enum GlobalOpt {
    Keep,
    Drop,
    Pair { drop_unsafe: bool },
}

fn classify_config_override(arg: &str) -> Option<GlobalOpt> {
    if arg == "-c" || arg == "--config-env" {
        return Some(GlobalOpt::Pair { drop_unsafe: true });
    }
    if let Some(spec) = arg.strip_prefix("--config-env=") {
        return Some(if config_is_unsafe(spec) {
            GlobalOpt::Drop
        } else {
            GlobalOpt::Keep
        });
    }
    None
}

fn classify_global(arg: &str) -> Option<GlobalOpt> {
    if arg == "-c" || arg == "--config-env" {
        return Some(GlobalOpt::Pair { drop_unsafe: true });
    }
    if arg == "-C" {
        return Some(GlobalOpt::Pair { drop_unsafe: false });
    }
    if let Some(spec) = arg.strip_prefix("--config-env=") {
        return Some(if config_is_unsafe(spec) {
            GlobalOpt::Drop
        } else {
            GlobalOpt::Keep
        });
    }
    const WITH_VALUE: [&str; 5] = [
        "--git-dir",
        "--work-tree",
        "--namespace",
        "--super-prefix",
        "--list-cmds",
    ];
    for name in WITH_VALUE {
        if arg == name {
            return Some(GlobalOpt::Pair { drop_unsafe: false });
        }
        if arg.starts_with(name) && arg[name.len()..].starts_with('=') {
            return Some(GlobalOpt::Keep);
        }
    }
    if arg.starts_with('-') {
        return Some(GlobalOpt::Keep);
    }
    None
}

/// Config that can store a credential or start a helper process.
fn config_is_unsafe(spec: &str) -> bool {
    let key = spec.split_once('=').map(|(key, _)| key).unwrap_or(spec);
    let key = key.trim().to_ascii_lowercase();
    if key.starts_with("credential.") && key.ends_with(".helper") {
        return true;
    }
    if key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path")) {
        return true;
    }
    key == "core.fsmonitor" || key == "core.hookspath"
}

/// Split one simple command. Shell operators, expansions, and globs are rejected
/// so the caller execs git itself instead of handing a secret to a shell.
fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        if let Some(mark) = quote {
            if ch == mark {
                quote = None;
            } else {
                current.push(ch);
                in_word = true;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_word = true;
            }
            ch if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '&' | '|' | ';' | '<' | '>' | '(' | ')' | '`' | '$' | '*' | '?' | '[' | '{' | '#'
            | '\\' | '~' => return None,
            _ => {
                current.push(ch);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(current);
    }
    Some(words)
}

fn secrets_to_scrub(auth: Option<&crate::mount::CloneAuth>, env: &EnvSource) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(auth) = auth {
        let token = auth.token.trim();
        if !token.is_empty() {
            secrets.push(token.to_string());
        }
    }
    for key in ["GITHUB_TOKEN", "GH_TOKEN", "PETARD_GITHUB_TOKEN"] {
        if let Some(value) = env.var(key) {
            let value = value.trim().to_string();
            if !value.is_empty() && !secrets.iter().any(|existing| existing == &value) {
                secrets.push(value);
            }
        }
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
}

fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        out = crate::mount::strip_secret(&out, Some(secret));
    }
    out
}

fn finish_output(text: String, byte_capped: bool, secrets: &[String]) -> (String, bool) {
    let text = scrub_secrets(&text, secrets);
    if text.chars().count() > MAX_OUTPUT_CHARS {
        (text.chars().take(MAX_OUTPUT_CHARS).collect(), true)
    } else {
        (text, byte_capped)
    }
}

fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

fn resolve_cwd(project_root: &Path, cwd: Option<&str>) -> Result<PathBuf> {
    let path = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        None => project_root.to_path_buf(),
        Some(raw) => {
            let candidate = Path::new(raw);
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                project_root.join(candidate)
            }
        }
    };
    if !path.is_dir() {
        bail!("cwd is not a directory: {}", path.display());
    }
    Ok(path)
}

fn timeout_from(args: &Value) -> Result<Duration> {
    match args.get("timeout_secs") {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT),
        Some(v) => {
            let secs = v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("timeout_secs must be a positive integer"))?;
            if secs > MAX_TIMEOUT.as_secs() {
                bail!("timeout_secs must be at most {}", MAX_TIMEOUT.as_secs());
            }
            Ok(Duration::from_secs(secs))
        }
    }
}

/// Output a reader has collected so far. Shared so it survives the reader being stopped
/// while a leftover process still holds the pipe open.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<(Vec<u8>, bool)>>);

impl Captured {
    /// Appends a chunk up to `hard_cap` bytes, recording truncation past it.
    fn push(&self, chunk: &[u8], hard_cap: usize) {
        let Ok(mut guard) = self.0.lock() else {
            return;
        };
        let (buf, truncated) = &mut *guard;
        let room = hard_cap.saturating_sub(buf.len());
        if chunk.len() > room {
            *truncated = true;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }

    fn take(&self) -> (String, bool) {
        let Ok(mut guard) = self.0.lock() else {
            return (String::new(), false);
        };
        let (buf, truncated) = std::mem::take(&mut *guard);
        (String::from_utf8_lossy(&buf).into_owned(), truncated)
    }
}

/// Marks a session's reader finished however the reader ends, aborted included.
struct ReaderDone(Arc<Session>);

impl Drop for ReaderDone {
    fn drop(&mut self) {
        self.0.reader_finished();
    }
}

/// The longest valid UTF-8 prefix of `pending`, removed from it; a split character waits
/// for the next chunk.
fn take_utf8(pending: &mut Vec<u8>) -> String {
    let valid = match std::str::from_utf8(pending) {
        Ok(_) => pending.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => pending.len(),
    };
    let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
    pending.drain(..valid);
    text
}

/// Pseudo-terminals for live sessions (#293).
#[cfg(unix)]
pub(crate) mod pty {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{ready, Context, Poll};
    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    /// The host's end of a session's terminal: read for output, write for input.
    #[derive(Clone)]
    pub(crate) struct PtyMaster(Arc<AsyncFd<OwnedFd>>);

    /// Opens a terminal 200 columns wide (fewer wrapped lines in the transcript). Output
    /// keeps plain `\n` line ends. Returns the master, non-blocking, and the command's end.
    pub(crate) fn open() -> anyhow::Result<(PtyMaster, OwnedFd)> {
        use nix::fcntl::OFlag;
        use nix::sys::stat::Mode;
        use nix::sys::termios::{tcgetattr, tcsetattr, OutputFlags, SetArg};
        use std::os::fd::{FromRawFd, IntoRawFd};
        // Neither end may leak into a command: another session's terminal would let it
        // type into a prompt only a person may answer. Both ends are opened close-on-exec,
        // so no fork in between (another project's turn, a git job) can inherit them. The
        // command gets its end as stdin/stdout/stderr, which exec keeps.
        let ptm = nix::pty::posix_openpt(
            OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        )?;
        nix::pty::grantpt(&ptm)?;
        nix::pty::unlockpt(&ptm)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let name = nix::pty::ptsname_r(&ptm)?;
        // SAFETY: ptsname's static buffer is copied into a String at once; the host calls
        // ptsname nowhere else.
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let name = unsafe { nix::pty::ptsname(&ptm)? };
        // SAFETY: the PtyMaster is consumed; the fd is owned by exactly one OwnedFd.
        let master = unsafe { OwnedFd::from_raw_fd(ptm.into_raw_fd()) };
        let slave = nix::fcntl::open(
            name.as_str(),
            OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        // SAFETY: `open` just returned this fd and nothing else owns it.
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        let size = nix::libc::winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer.
        if unsafe { nix::libc::ioctl(slave.as_raw_fd(), nix::libc::TIOCSWINSZ as _, &size) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut modes = tcgetattr(&slave)?;
        modes.output_flags.remove(OutputFlags::ONLCR);
        tcsetattr(&slave, SetArg::TCSANOW, &modes)?;
        Ok((PtyMaster(Arc::new(AsyncFd::new(master)?)), slave))
    }

    /// Makes the command a session leader with the terminal (its stdin) as its controlling
    /// terminal, so `/dev/tty` prompts reach it. Its process group is then its own pid,
    /// which a stop or timeout kills (SIGKILL). SIGHUP is ignored: the shell's exit would
    /// otherwise hang up the background jobs it started (`server > log 2>&1 &`), which a
    /// pipe never did.
    pub(crate) fn controlling_terminal(cmd: &mut tokio::process::Command) {
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if nix::libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if nix::libc::signal(nix::libc::SIGHUP, nix::libc::SIG_IGN) == nix::libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    impl PtyMaster {
        /// Echo is off in line mode: what `getpass`, `ssh` and `read -s` set to read a
        /// secret. (A full-screen program turns off line mode as well.)
        pub(crate) fn reading_secret(&self) -> bool {
            use nix::sys::termios::{tcgetattr, LocalFlags};
            tcgetattr(self.0.get_ref()).is_ok_and(|t| {
                !t.local_flags.contains(LocalFlags::ECHO)
                    && t.local_flags.contains(LocalFlags::ICANON)
            })
        }
    }

    impl AsyncRead for PtyMaster {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            loop {
                let mut guard = ready!(self.0.poll_read_ready(cx))?;
                let unfilled = buf.initialize_unfilled();
                match guard.try_io(|fd| {
                    nix::unistd::read(fd.get_ref().as_raw_fd(), unfilled)
                        .map_err(std::io::Error::from)
                }) {
                    Ok(Ok(n)) => {
                        buf.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    // Every process holding the command's end has exited: end of output.
                    Ok(Err(e)) if e.raw_os_error() == Some(nix::libc::EIO) => {
                        return Poll::Ready(Ok(()))
                    }
                    Ok(Err(e)) => return Poll::Ready(Err(e)),
                    Err(_would_block) => continue,
                }
            }
        }
    }

    impl AsyncWrite for PtyMaster {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            loop {
                let mut guard = ready!(self.0.poll_write_ready(cx))?;
                match guard.try_io(|fd| {
                    nix::unistd::write(fd.get_ref(), buf).map_err(std::io::Error::from)
                }) {
                    Ok(result) => return Poll::Ready(result),
                    Err(_would_block) => continue,
                }
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

async fn read_pipe<R>(pipe: Option<R>, sink: Captured, tee: Option<(Arc<Session>, Stream)>)
where
    R: AsyncReadExt + Unpin,
{
    let _done = tee.as_ref().map(|(s, _)| ReaderDone(Arc::clone(s)));
    let Some(mut pipe) = pipe else {
        return;
    };
    let mut pending = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    // Keep a few kilobytes past the byte cap so a token split by that cut is still whole
    // when finish_output scrubs, before the character limit is applied.
    let hard_cap = MAX_OUTPUT_CHARS * 4 + 4 * 1024;
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                sink.push(&chunk[..n], hard_cap);
                if let Some((session, stream)) = &tee {
                    pending.extend_from_slice(&chunk[..n]);
                    session.push(*stream, take_utf8(&mut pending));
                }
            }
        }
    }
    if let Some((session, stream)) = &tee {
        session.push(*stream, String::from_utf8_lossy(&pending).into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #293: a command that stops on a prompt returns waiting_for_input and keeps running;
    /// terminal_input answers it. A password prompt is left to a person, whose input is
    /// not recorded.
    #[tokio::test]
    async fn a_prompt_waits_for_input_and_sensitive_ones_wait_for_a_person() {
        use crate::terminal_session::run_input_tool;
        let dir = scratch_dir("prompt");
        let store = Arc::new(Store::default());
        let run = |command: &'static str| {
            let (dir, store) = (dir.clone(), Arc::clone(&store));
            async move {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    run_tool(&dir, &json!({ "command": command }), None, Some(&store)),
                )
                .await
                .expect("terminal tool hung on a prompt")
                .unwrap()
            }
        };
        #[cfg(windows)]
        let (ask_name, ask_password) = (
            "set /p PETARD_T293=Name? & call echo got %PETARD_T293%",
            "set /p PETARD_T293P=Password: & call echo done",
        );
        #[cfg(not(windows))]
        let (ask_name, ask_password) = (
            r#"printf 'Name? '; read x; echo "got $x""#,
            "printf 'Password: '; read x; echo done",
        );

        let out = run(ask_name).await;
        assert_eq!(out["waiting_for_input"], true, "{out}");
        assert_eq!(out["prompt"], "Name?", "{out}");
        assert_eq!(out["needs_human"], Value::Null, "{out}");
        let id = out["session_id"].as_str().unwrap().to_string();
        let answered = tokio::time::timeout(
            Duration::from_secs(20),
            run_input_tool(
                &store,
                &dir,
                &json!({ "session_id": id, "input": "petard" }),
            ),
        )
        .await
        .expect("terminal_input hung")
        .unwrap();
        assert_eq!(answered["exit_code"], 0, "{answered}");
        assert!(
            answered["output"].as_str().unwrap().contains("got petard"),
            "{answered}"
        );
        assert_eq!(store.list(&dir)[0]["running"], false);
        assert_eq!(
            store.get(&dir, &id).unwrap().inputs(),
            0,
            "the agent's input is not a person's answer"
        );

        let out = run(ask_password).await;
        assert_eq!(out["needs_human"], "secret", "{out}");
        let id = out["session_id"].as_str().unwrap().to_string();
        let refused = run_input_tool(&store, &dir, &json!({ "session_id": id, "input": "x" }))
            .await
            .unwrap();
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["needs_human"], "secret", "{refused}");
        // A person answers it; the transcript keeps a marker, never the input.
        let session = store.get(&dir, &id).unwrap();
        session.send_input("hunter2", false, false).await.unwrap();
        assert_eq!(session.inputs(), 1, "a person's answer counts");
        let settled = tokio::time::timeout(Duration::from_secs(20), session.settle())
            .await
            .expect("the answered command hung");
        assert!(matches!(settled, Settled::Exited(e) if e.code == 0));
        let detail = session.detail(0).to_string();
        assert!(!detail.contains("hunter2"), "{detail}");
        assert!(detail.contains("[input provided by user]"), "{detail}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #293: a live session runs in a terminal. Programs see a tty, stderr arrives with
    /// stdout, echo-off input reads as a secret whatever the prompt says, the agent's
    /// answer shows once (the echo), and end of input is Ctrl+D.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_session_runs_in_a_terminal() {
        use crate::terminal_session::run_input_tool;
        let dir = scratch_dir("pty");
        let store = Arc::new(Store::default());
        let run = |command: &'static str| {
            let (dir, store) = (dir.clone(), Arc::clone(&store));
            async move {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    run_tool(&dir, &json!({ "command": command }), None, Some(&store)),
                )
                .await
                .expect("terminal hung")
                .unwrap()
            }
        };

        let out = run("[ -t 0 ] && echo tty-in; [ -t 1 ] && echo tty-out; echo oops >&2").await;
        assert_eq!(out["exit_code"], 0, "{out}");
        let stdout = out["stdout"].as_str().unwrap();
        for want in ["tty-in", "tty-out", "oops"] {
            assert!(stdout.contains(want), "{want}: {out}");
        }
        assert!(!stdout.contains('\r'), "plain line ends: {out:?}");

        // A neutral prompt with echo off is a secret: the agent may not answer it.
        let out = run("printf 'Value: '; stty -echo; read x; stty echo; echo; echo got $x").await;
        assert_eq!(out["waiting_for_input"], true, "{out}");
        assert_eq!(out["needs_human"], "secret", "{out}");
        let id = out["session_id"].as_str().unwrap().to_string();
        let refused = run_input_tool(&store, &dir, &json!({ "session_id": id, "input": "x" }))
            .await
            .unwrap();
        assert_eq!(refused["needs_human"], "secret", "{refused}");
        let session = store.get(&dir, &id).unwrap();
        assert!(session.human_input_is_secret(false));
        session.send_input("hunter22", false, false).await.unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(20), session.settle())
            .await
            .expect("the answered command hung");
        assert!(matches!(settled, Settled::Exited(e) if e.code == 0));
        let detail = session.detail(0).to_string();
        assert!(!detail.contains("hunter22"), "{detail}");

        // An ordinary prompt: the agent's answer is echoed once, not also recorded.
        let out = run("printf 'Name? '; read x; echo got $x").await;
        assert_eq!(out["needs_human"], Value::Null, "{out}");
        let id = out["session_id"].as_str().unwrap().to_string();
        let answered = run_input_tool(
            &store,
            &dir,
            &json!({ "session_id": id, "input": "petard" }),
        )
        .await
        .unwrap();
        assert_eq!(answered["exit_code"], 0, "{answered}");
        let shown: String = store.get(&dir, &id).unwrap().detail(0)["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap())
            .collect();
        assert_eq!(shown.matches("petard").count(), 2, "echo + got: {shown:?}");

        // close_stdin ends input with Ctrl+D.
        let out = run("printf 'Lines: '; cat; echo done").await;
        let id = out["session_id"].as_str().unwrap().to_string();
        let ended = run_input_tool(
            &store,
            &dir,
            &json!({ "session_id": id, "input": "last", "close_stdin": true }),
        )
        .await
        .unwrap();
        assert_eq!(ended["exit_code"], 0, "{ended}");
        assert!(
            ended["output"].as_str().unwrap().contains("done"),
            "{ended}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #408 review: a command holds only its own terminal (no other session's, so it
    /// cannot type into a prompt left to a person), a background job outlives the shell,
    /// and a program that leaves line mode is not taken for a secret prompt.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_terminal_session_holds_only_its_own_terminal() {
        let dir = scratch_dir("pty-fds");
        let store = Arc::new(Store::default());
        let run = |command: String| {
            let (dir, store) = (dir.clone(), Arc::clone(&store));
            async move {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    run_tool(&dir, &json!({ "command": command }), None, Some(&store)),
                )
                .await
                .expect("terminal hung")
                .unwrap()
            }
        };
        // Another session waits on a password prompt.
        let waiting = run("printf 'Password: '; read x; echo got=$x".into()).await;
        assert_eq!(waiting["needs_human"], "secret", "{waiting}");
        // `/proc/self/fd` names each descriptor's file on Linux only; macOS has no /proc
        // and its `/dev/fd` shows no targets (#790).
        if cfg!(target_os = "linux") {
            let fds = run("ls -l /proc/self/fd".into()).await;
            let listing = fds["stdout"].as_str().unwrap();
            assert!(
                !listing.contains("ptmx"),
                "no terminal's host end: {listing}"
            );
            assert_eq!(
                listing.matches("/dev/pts/").count(),
                3,
                "only stdin, stdout and stderr: {listing}"
            );
        }

        // A background job keeps running after the shell exits.
        let pidfile = dir.join("job.pid");
        let out = run(format!(
            "sleep 30 >/dev/null 2>&1 & echo $! > {}; echo started",
            pidfile.display()
        ))
        .await;
        assert_eq!(out["exit_code"], 0, "{out}");
        assert_eq!(out["output_held_open"], false, "{out}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .unwrap()
            .success();
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid])
            .status();
        assert!(alive, "the background job was hung up");

        // Raw mode without echo (a key press) is not a secret prompt.
        let raw = run(
            "printf 'Choice: '; stty -icanon -echo; dd bs=1 count=1 2>/dev/null; stty sane".into(),
        )
        .await;
        assert_eq!(raw["waiting_for_input"], true, "{raw}");
        assert_eq!(raw["needs_human"], Value::Null, "{raw}");
        for id in [&waiting["session_id"], &raw["session_id"]] {
            store.get(&dir, id.as_str().unwrap()).unwrap().stop();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Input reaches only the prompt the command waits on: no typing ahead into a later
    /// prompt, nothing while it runs, and a dropped call stops the command.
    #[tokio::test]
    async fn terminal_input_answers_one_prompt_and_stops_with_its_turn() {
        use crate::terminal_session::run_input_tool;
        let dir = scratch_dir("typeahead");
        let store = Arc::new(Store::default());
        #[cfg(windows)]
        let command = "set /p PETARD_T293A=Name? & ping -n 30 127.0.0.1 > nul";
        #[cfg(not(windows))]
        let command = "printf 'Name? '; read a; sleep 30";
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run_tool(&dir, &json!({ "command": command }), None, Some(&store)),
        )
        .await
        .expect("hung")
        .unwrap();
        let id = out["session_id"].as_str().unwrap().to_string();
        let ahead = run_input_tool(
            &store,
            &dir,
            &json!({ "session_id": id, "input": "proj\ny" }),
        )
        .await;
        assert!(ahead.is_err(), "a newline would type ahead: {ahead:?}");

        // A person answers; the command runs on, not at a prompt, so agent input is refused.
        let session = store.get(&dir, &id).unwrap();
        session.send_input("proj", false, false).await.unwrap();
        let running = tokio::time::timeout(
            Duration::from_secs(3),
            run_input_tool(&store, &dir, &json!({ "session_id": id, "input": "y" })),
        )
        .await;
        assert!(
            matches!(running, Ok(Err(_))),
            "input while running but not at a prompt: {running:?}"
        );
        assert!(session.exit_status().is_none(), "still running");

        // A call waiting on it (no input: keep waiting) is dropped, as by a stopped turn.
        let args = json!({ "session_id": id });
        let call = run_input_tool(&store, &dir, &args);
        assert!(tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .is_err());
        let settled = tokio::time::timeout(Duration::from_secs(10), session.settle())
            .await
            .expect("the dropped call left its command running");
        assert!(
            matches!(settled, Settled::Exited(e) if e.stopped),
            "stopped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sweep path: stdin closed, no session.
    async fn run_plain(
        root: &Path,
        args: &Value,
        auth: Option<&crate::mount::CloneAuth>,
    ) -> Result<Value> {
        run_tool(root, args, auth, None).await
    }

    /// The sweep path with the env the command reads and inherits taken from `env`.
    async fn run_env(
        env: &EnvSource,
        root: &Path,
        args: &Value,
        auth: Option<&crate::mount::CloneAuth>,
    ) -> Result<Value> {
        run_tool_with_env(root, args, auth, None, env).await
    }
    use serde_json::{json, Value};
    use std::path::Path;

    #[cfg(windows)]
    const PATH_SEP: char = ';';
    #[cfg(not(windows))]
    const PATH_SEP: char = ':';

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("petard-terminal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn captured_output_keeps_bytes_up_to_the_cap() {
        let sink = Captured::default();
        sink.push(b"hello ", 8);
        sink.push(b"world", 8);
        assert_eq!(sink.take(), ("hello wo".to_owned(), true));
    }

    /// A background job inherits stdout; the tool must return once the shell exits
    /// instead of waiting for that job to close the pipe.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_job_holding_stdout_does_not_hang_the_tool() {
        let dir = scratch_dir("bg");
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run_plain(&dir, &json!({ "command": "echo before; sleep 30 &" }), None),
        )
        .await
        .expect("terminal tool hung on a background job")
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(started.elapsed() < Duration::from_secs(10), "{out}");
        assert_eq!(out["exit_code"], 0, "{out}");
        assert_eq!(out["output_held_open"], true, "{out}");
        assert!(out["stdout"].as_str().unwrap().contains("before"), "{out}");
        assert!(
            out["stderr"]
                .as_str()
                .unwrap()
                .contains("held stdout/stderr"),
            "{out}"
        );
    }

    /// Windows: a timeout ends the whole tree, so `ping` cannot hold the pipes open.
    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_tree_on_windows() {
        let dir = scratch_dir("timeout-win");
        let started = Instant::now();
        let out = run_plain(
            &dir,
            &json!({ "command": "ping -n 30 127.0.0.1", "timeout_secs": 1 }),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["timed_out"], true, "{out}");
        assert_eq!(out["output_held_open"], false, "ping died with cmd: {out}");
        assert!(started.elapsed() < Duration::from_secs(8), "{out}");
    }

    /// On timeout every process the command started is killed, so nothing keeps
    /// running (or holding the pipes) after the tool returns.
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = scratch_dir("timeout");
        let command = "(sleep 3; echo alive > survivor.txt) & sleep 60";
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run_plain(
                &dir,
                &json!({ "command": command, "timeout_secs": 1 }),
                None,
            ),
        )
        .await
        .expect("terminal tool hung after its timeout")
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "{out}");
        assert_eq!(out["timed_out"], true, "{out}");
        assert!(
            out["stderr"]
                .as_str()
                .unwrap()
                .contains("process group was killed"),
            "{out}"
        );
        tokio::time::sleep(Duration::from_secs(4)).await;
        let survived = dir.join("survivor.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "background job outlived the timeout");
    }

    #[tokio::test]
    async fn command_runs_and_stdout_comes_back() {
        let dir = std::env::temp_dir().join(format!("petard-terminal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = run_plain(&dir, &json!({ "command": "echo petard-terminal-ok" }), None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["exit_code"], 0);
        assert!(
            out["stdout"]
                .as_str()
                .unwrap_or("")
                .contains("petard-terminal-ok"),
            "{out}"
        );
        assert_eq!(out["timed_out"], false);
    }

    #[tokio::test]
    async fn cargo_target_dir_is_the_projects_own_but_colour_is_inherited() {
        let dir = scratch_dir("cargo-env");
        let env = EnvSource::overlay(&[
            ("CARGO_TARGET_DIR", Some("/elsewhere/target")),
            ("CARGO_BUILD_TARGET_DIR", Some("/elsewhere/build")),
            ("CARGO_TERM_COLOR", Some("always")),
        ]);
        #[cfg(windows)]
        let command = "echo [%CARGO_TARGET_DIR%][%CARGO_BUILD_TARGET_DIR%][%CARGO_TERM_COLOR%]";
        #[cfg(not(windows))]
        let command = "echo \"[${CARGO_TARGET_DIR-%CARGO_TARGET_DIR%}][$CARGO_BUILD_TARGET_DIR][$CARGO_TERM_COLOR]\"";
        let out = run_env(&env, &dir, &json!({ "command": command }), None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out["exit_code"], 0, "{out}");
        // cmd echoes an unset variable's name back; the sh command mimics that.
        let expected = format!(
            "[%CARGO_TARGET_DIR%][{}][always]",
            dir.join("target").display()
        );
        assert_eq!(
            out["stdout"].as_str().unwrap_or("").trim(),
            expected,
            "{out}"
        );
    }

    /// #772: `terminal env` shows no secret petard-host was started with, and keeps the
    /// variables builds need.
    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_env_holds_no_secret_and_keeps_path() {
        let dir = scratch_dir("secret-env");
        let secrets = [
            ("PETARD_HOST_TOKEN", "host-token-772"),
            ("PETARD_MODEL_API_KEY", "model-key-772"),
            ("OPENAI_API_KEY", "openai-key-772"),
            ("XAI_API_KEY", "xai-key-772"),
            ("OPENROUTER_API_KEY", "openrouter-key-772"),
            ("GEMINI_API_KEY", "gemini-key-772"),
            ("GOOGLE_API_KEY", "google-key-772"),
            ("GITHUB_TOKEN", "github-token-772"),
            ("PETARD_GITHUB_APP_PRIVATE_KEY", "app-key-772"),
            ("CARGO_REGISTRY_TOKEN", "crates-token-772"),
            ("DEPLOY_SECRET", "deploy-secret-772"),
            ("DB_PASSWORD", "db-password-772"),
            ("SCCACHE_REDIS", "redis://:redis-772@cache:6379"),
            (
                "SCCACHE_AZURE_CONNECTION_STRING",
                "DefaultEndpointsProtocol=https;AccountKey=azure-772",
            ),
            ("GIT_SSH_COMMAND", "sshpass -p ssh-772 ssh"),
            ("GIT_CONFIG_VALUE_0", "Authorization: bearer git-772"),
            ("PIP_INDEX_URL", "https://u:pip-772@idx/simple"),
            ("HTTPS_PROXY", "http://user:proxy-772@proxy:3128"),
            ("ALL_PROXY", "user:allproxy-772@proxy:3128"),
        ];
        let mut vars: Vec<(&str, Option<&str>)> =
            secrets.iter().map(|(k, v)| (*k, Some(*v))).collect();
        vars.extend([
            ("HOME", Some("/home/petard")),
            ("LANG", Some("C.UTF-8")),
            ("CARGO_HOME", Some("/workspace/.cargo")),
            ("RUSTUP_HOME", Some("/usr/local/rustup")),
            ("PETARD_HOST_URL", Some("http://127.0.0.1:7420")),
        ]);
        let env = EnvSource::overlay(&vars);
        let out = run_env(&env, &dir, &json!({ "command": "env" }), None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out["exit_code"], 0, "{out}");
        let stdout = out["stdout"].as_str().unwrap_or("");
        for (name, value) in secrets {
            assert!(
                !stdout.contains(value)
                    && !stdout.lines().any(|l| l.starts_with(&format!("{name}="))),
                "{name} reached the terminal: {stdout}"
            );
        }
        assert!(!stdout.contains("PETARD_HOST_URL="), "{stdout}");
        let path = format!("PATH={}", std::env::var("PATH").unwrap_or_default());
        assert!(stdout.lines().any(|l| l == path), "PATH missing: {stdout}");
        for kept in [
            "HOME=/home/petard",
            "LANG=C.UTF-8",
            "CARGO_HOME=/workspace/.cargo",
            "RUSTUP_HOME=/usr/local/rustup",
        ] {
            assert!(
                stdout.lines().any(|l| l == kept),
                "{kept} missing: {stdout}"
            );
        }
    }

    /// #663: a cwd in another cargo workspace nested in the project gets no target dir
    /// from petard-host, so cargo uses that workspace's own `target/`.
    #[tokio::test]
    async fn nested_cargo_workspace_keeps_its_own_target_dir() {
        let dir = scratch_dir("cargo-nested");
        let nested = dir.join("tools").join("foo");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("Cargo.toml"), "[workspace]\n").unwrap();
        let env = EnvSource::overlay(&[
            ("CARGO_TARGET_DIR", Some("/elsewhere/target")),
            ("CARGO_BUILD_TARGET_DIR", Some("/elsewhere/build")),
        ]);
        #[cfg(windows)]
        let command = "echo [%CARGO_TARGET_DIR%][%CARGO_BUILD_TARGET_DIR%]";
        #[cfg(not(windows))]
        let command = "echo \"[${CARGO_TARGET_DIR-%CARGO_TARGET_DIR%}][${CARGO_BUILD_TARGET_DIR-%CARGO_BUILD_TARGET_DIR%}]\"";
        let out = run_env(
            &env,
            &dir,
            &json!({ "command": command, "cwd": "tools/foo" }),
            None,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out["exit_code"], 0, "{out}");
        assert_eq!(
            out["stdout"].as_str().unwrap_or("").trim(),
            "[%CARGO_TARGET_DIR%][%CARGO_BUILD_TARGET_DIR%]",
            "{out}"
        );
    }

    #[test]
    fn registered_without_a_gate_and_can_be_unassigned() {
        assert!(crate::provider::is_host_local_tool(TOOL_NAME));
        assert!(!crate::provider::is_parallel_safe_tool(TOOL_NAME));
        let schemas = crate::provider::host_local_tool_schemas();
        assert!(schemas
            .iter()
            .any(|t| { t.pointer("/function/name").and_then(|v| v.as_str()) == Some(TOOL_NAME) }));

        let cls = crate::run_control::classify(TOOL_NAME);
        assert_eq!(
            (cls.class, cls.checkpoint, cls.intrusive),
            ("terminal", false, false)
        );

        let cat = crate::facts::tools::catalog(None, &[], &[]);
        let entry = cat.iter().find(|e| e.name == TOOL_NAME).unwrap();
        assert!(entry.toggleable);
        assert!(!entry.mutation_gated);
        assert!(entry.attached);

        let detached = crate::facts::tools::catalog(None, &[TOOL_NAME.to_string()], &[]);
        let off = detached.iter().find(|e| e.name == TOOL_NAME).unwrap();
        assert!(!off.attached);
    }

    #[test]
    fn only_a_single_git_network_command_gets_auth() {
        let fetch = git_network_invocation("git fetch origin main").unwrap();
        assert_eq!(fetch.subcommand, "fetch");
        assert_eq!(fetch.argv, argv(&["git"], &["fetch", "origin", "main"]));
        assert_lockdown_shape(&lockdown());

        let pull = git_network_invocation("git -C proj pull --ff-only").unwrap();
        assert_eq!(pull.subcommand, "pull");
        assert_eq!(
            pull.argv,
            argv(&["git", "-C", "proj"], &["pull", "--ff-only"])
        );

        assert_eq!(
            git_network_invocation("git push origin HEAD")
                .unwrap()
                .subcommand,
            "push"
        );
        assert_eq!(
            git_network_invocation("git clone https://github.com/a/b.git")
                .unwrap()
                .subcommand,
            "clone"
        );
        assert_eq!(
            git_network_invocation("git ls-remote origin")
                .unwrap()
                .subcommand,
            "ls-remote"
        );
        let submodule = git_network_invocation("git submodule update --init").unwrap();
        assert_eq!(submodule.subcommand, "submodule");
        assert_eq!(
            submodule.argv,
            argv(&["git"], &["submodule", "update", "--init"])
        );
        let exe = git_network_invocation("git.exe fetch origin").unwrap();
        assert_eq!(exe.argv[0], "git");
        assert_eq!(exe.subcommand, "fetch");

        let stripped =
            git_network_invocation("git -c credential.helper=store fetch origin").unwrap();
        assert_eq!(stripped.argv, argv(&["git"], &["fetch", "origin"]));
        assert!(stripped.argv.iter().all(|arg| !arg.contains("=store")));
        let url_helper = git_network_invocation(
            "git -c credential.https://github.com.helper=store fetch origin",
        )
        .unwrap();
        assert!(url_helper
            .argv
            .iter()
            .all(|arg| !arg.contains("github.com.helper")));
        let included =
            git_network_invocation("git -c include.path=/tmp/inc.gitconfig fetch origin").unwrap();
        assert!(included
            .argv
            .iter()
            .all(|arg| !arg.to_ascii_lowercase().contains("include.path")));
        let include_if = git_network_invocation(
            "git -c includeIf.gitdir:/tmp.path=/tmp/inc.gitconfig fetch origin",
        )
        .unwrap();
        assert!(include_if
            .argv
            .iter()
            .all(|arg| !arg.to_ascii_lowercase().contains("includeif.")));
        let fsm = git_network_invocation("git -c core.fsmonitor=/tmp/fsm.sh fetch origin").unwrap();
        assert!(fsm.argv.iter().all(|arg| !arg.contains("fsm.sh")));
        assert!(fsm.argv.iter().any(|arg| arg == "core.fsmonitor=false"));
        let hooks =
            git_network_invocation("git -c core.hooksPath=/tmp/hooks fetch origin").unwrap();
        assert!(hooks.argv.iter().all(|arg| !arg.contains("/tmp/hooks")));
        let trailing =
            git_network_invocation("git fetch origin -c credential.helper=store").unwrap();
        assert_eq!(trailing.argv, argv(&["git"], &["fetch", "origin"]));

        let kept = git_network_invocation("git -c user.name=Ada fetch origin").unwrap();
        assert_eq!(
            kept.argv,
            argv(&["git", "-c", "user.name=Ada"], &["fetch", "origin"])
        );

        for command in [
            "echo git fetch",
            "rg \"git fetch\"",
            "rg \"git fetch\" .",
            "git status && echo pull",
            "git fetch origin main && git log --oneline -n 5 origin/main",
            "python -c 'print(\"git fetch\")'",
            "git status --short",
            "git log -1",
            "echo git",
            "ls",
            "grep fetch README",
            "cat .git/config",
            "/tmp/project/git fetch origin",
            "./git fetch origin",
            "git --exec-path=/tmp/evil fetch origin",
            "git --exec-path /tmp/evil fetch origin",
        ] {
            assert!(
                git_network_invocation(command).is_none(),
                "expected no git auth for a command that is not a single PATH git"
            );
        }
    }

    fn lockdown() -> Vec<String> {
        let sample = git_network_invocation("git fetch").unwrap();
        sample.argv[1..sample.argv.len() - 1].to_vec()
    }

    fn argv(head: &[&str], command: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = head.iter().map(|part| (*part).to_string()).collect();
        out.extend(lockdown());
        out.extend(command.iter().map(|part| (*part).to_string()));
        out
    }

    fn assert_lockdown_shape(args: &[String]) {
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "core.fsmonitor=false"));
        assert!(args.windows(2).any(|pair| {
            pair[0] == "-c"
                && pair[1].contains("petard-no-hooks")
                && pair[1].starts_with("core.hooksPath=")
        }));
        assert_eq!(args[args.len() - 2], "-c");
        assert_eq!(args[args.len() - 1], "credential.helper=");
    }

    #[test]
    fn scrub_happens_before_the_output_cap() {
        let secret = "ghp_boundary_token_value_0123456789";
        let mut text = "a".repeat(MAX_OUTPUT_CHARS - 8);
        text.push_str(secret);
        text.push_str(&"b".repeat(100));
        let (out, truncated) = finish_output(text, false, &[secret.to_string()]);
        assert!(truncated, "output over the cap should be marked truncated");
        assert!(!out.contains(secret), "token leaked");
        assert!(!out.contains("ghp_boun"), "token prefix leaked");
    }

    #[tokio::test]
    async fn git_auth_reaches_only_a_real_git_process_and_is_scrubbed() {
        let dir = std::env::temp_dir().join(format!("petard-terminal-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("git-invocation.log");
        install_fake_git(&dir, &log_path);
        // The fake git goes first on the PATH, and a GitHub token sits in the env the
        // command would inherit. Both live in an overlay: the process env is shared with
        // every other test thread and must not change (#536).
        let secret = "ghp_terminal_must_not_leak";
        let sentinel = "ghp_env_must_not_inherit";
        let env = EnvSource::overlay(&[
            ("PATH", Some(&path_with_first(&dir))),
            ("GITHUB_TOKEN", Some(sentinel)),
            ("GH_TOKEN", None),
            ("PETARD_GITHUB_TOKEN", None),
        ]);
        let auth = crate::mount::CloneAuth {
            username: "x-access-token".into(),
            token: secret.into(),
        };

        clear_log(&log_path);
        let fetched = run_env(
            &env,
            &dir,
            &json!({ "command": "git fetch origin" }),
            Some(&auth),
        )
        .await
        .unwrap();
        assert_eq!(fetched["exit_code"], 0, "fake git should exit 0");
        assert_pass(&log_text(&log_path), secret, false);
        assert_github_env_absent(&log_text(&log_path));
        assert_helper_scoped(&log_text(&log_path), secret);
        assert_no_helper(&log_text(&log_path));
        assert_result_clean(&fetched, secret, sentinel);

        clear_log(&log_path);
        let stored = run_env(
            &env,
            &dir,
            &json!({ "command": "git -c credential.helper=store fetch origin" }),
            Some(&auth),
        )
        .await
        .unwrap();
        assert_eq!(stored["exit_code"], 0, "fake git should exit 0");
        assert_pass(&log_text(&log_path), secret, false);
        assert_github_env_absent(&log_text(&log_path));
        assert_helper_scoped(&log_text(&log_path), secret);
        assert_no_helper(&log_text(&log_path));
        assert_result_clean(&stored, secret, sentinel);

        for command in [
            "echo git fetch",
            "git status && echo pull",
            "rg \"git fetch\" .",
        ] {
            clear_log(&log_path);
            let out = run_env(&env, &dir, &json!({ "command": command }), Some(&auth))
                .await
                .unwrap();
            assert_pass(&log_text(&log_path), secret, false);
            let log = log_text(&log_path);
            assert_marker_empty(&log, "GH");
            assert_marker_empty(&log, "ASK");
            assert!(
                !log.contains("credential.https://github.com.helper"),
                "{log}"
            );
            assert_result_clean(&out, secret, sentinel);
        }

        clear_log(&log_path);
        #[cfg(windows)]
        let echo_env = "echo %GITHUB_TOKEN%";
        #[cfg(not(windows))]
        let echo_env = "echo \"$GITHUB_TOKEN\"";
        let echoed = run_env(&env, &dir, &json!({ "command": echo_env }), Some(&auth))
            .await
            .unwrap();
        assert_result_clean(&echoed, secret, sentinel);

        clear_log(&log_path);
        let watched = run_env(
            &env,
            &dir,
            &json!({ "command": "git -c core.fsmonitor=/tmp/fsm.sh -c credential.https://github.com.helper=store -c include.path=/tmp/inc.gitconfig fetch origin" }),
            Some(&auth),
        )
        .await
        .unwrap();
        assert_eq!(watched["exit_code"], 0, "fake git should exit 0");
        assert_pass(&log_text(&log_path), secret, false);
        assert_helper_scoped(&log_text(&log_path), secret);
        assert_no_helper(&log_text(&log_path));
        assert_result_clean(&watched, secret, sentinel);

        let path_git = format!(
            "{} fetch origin",
            dir.join(if cfg!(windows) { "git.exe" } else { "git" })
                .display()
        );
        for command in [
            "git --exec-path=/tmp/evil fetch origin".to_string(),
            path_git,
        ] {
            clear_log(&log_path);
            let out = run_env(&env, &dir, &json!({ "command": command }), Some(&auth))
                .await
                .unwrap();
            let log = log_text(&log_path);
            assert!(
                log.lines().any(|line| line.starts_with("ARGS=")),
                "the other git did not run"
            );
            assert_pass(&log, secret, false);
            assert_marker_empty(&log, "ASK");
            assert!(
                !log.contains("credential.https://github.com.helper"),
                "{log}"
            );
            assert_result_clean(&out, secret, sentinel);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The process PATH with `dir` in front, for a child's environment only.
    fn path_with_first(dir: &Path) -> String {
        let prefix = dir.display().to_string();
        match std::env::var("PATH") {
            Ok(old) if !old.is_empty() => format!("{prefix}{PATH_SEP}{old}"),
            _ => prefix,
        }
    }

    fn install_fake_git(dir: &Path, log_path: &Path) {
        assert_eq!(
            log_path.file_name().and_then(|name| name.to_str()),
            Some("git-invocation.log"),
            "fake git writes a sibling log"
        );
        let source = dir.join("fake-git.rs");
        std::fs::write(&source, FAKE_GIT_RS).unwrap();
        let output = if cfg!(windows) {
            dir.join("git.exe")
        } else {
            dir.join("git")
        };
        let status = std::process::Command::new("rustc")
            .arg(&source)
            .arg("-o")
            .arg(&output)
            .status()
            .expect("rustc");
        assert!(status.success(), "could not build the fake git");
    }

    const FAKE_GIT_RS: &str = r#"
use std::io::Write;

fn main() {
    let exe = std::env::current_exe().unwrap();
    let log = exe.with_file_name("git-invocation.log");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let pass = std::env::var("PETARD_GIT_PASS").unwrap_or_default();
    let gh = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    let ask = std::env::var("GIT_ASKPASS").unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = writeln!(file, "PASS={pass}");
    let _ = writeln!(file, "GH={gh}");
    let _ = writeln!(file, "ASK={ask}");
    let _ = writeln!(file, "ARGS={}", args.join(" "));
}
"#;

    fn clear_log(path: &Path) {
        std::fs::write(path, b"").unwrap();
    }

    fn log_text(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    fn assert_pass(log: &str, secret: &str, expect_present: bool) {
        let expected = format!("PASS={secret}");
        let present = log.lines().any(|line| line == expected);
        assert_eq!(
            present, expect_present,
            "token environment did not match the git invocation"
        );
        assert!(
            !log.contains(secret),
            "the token reached git's arguments or environment"
        );
    }

    fn assert_github_env_absent(log: &str) {
        assert!(
            log.lines().any(|line| line == "GH="),
            "git child should see an empty GitHub token"
        );
    }

    /// The git process got no askpass, and a credential helper scoped to GitHub's hosts
    /// after every other `-c` (#1014).
    fn assert_helper_scoped(log: &str, secret: &str) {
        assert_marker_empty(log, "ASK");
        let line = log
            .lines()
            .find(|line| line.starts_with("ARGS="))
            .unwrap_or("");
        assert!(!line.contains(secret), "token on the command line");
        let scoped = line
            .find("credential.https://github.com.helper=!")
            .expect(line);
        assert!(
            line.contains("credential.https://www.github.com.helper=!"),
            "{line}"
        );
        let reset = line.rfind("credential.helper= ").expect(line);
        assert!(reset < scoped, "the helper must follow the reset: {line}");
        for other in ["include.path", "helper=store", "fsm.sh"] {
            assert!(
                !line[reset..].contains(other),
                "{other} after the reset: {line}"
            );
        }
    }

    fn assert_marker_empty(log: &str, key: &str) {
        let prefix = format!("{key}=");
        for line in log.lines().filter(|line| line.starts_with(&prefix)) {
            assert!(line == prefix, "{key} leaked into a terminal child");
        }
    }

    fn assert_no_helper(log: &str) {
        let line = log
            .lines()
            .find(|line| line.starts_with("ARGS="))
            .unwrap_or("");
        assert!(
            line.contains("credential.helper=") && !line.contains("helper=store"),
            "credential helper was not forced empty"
        );
        assert!(
            !line.to_ascii_lowercase().contains("include.path"),
            "include.path was not stripped"
        );
        assert!(
            line.contains("core.fsmonitor=false") && !line.contains("fsm.sh"),
            "fsmonitor was not disabled"
        );
        assert!(
            line.contains("core.hooksPath=") && !line.contains("/tmp/hooks"),
            "hooks path was not replaced"
        );
    }

    fn assert_result_clean(out: &Value, secret: &str, sentinel: &str) {
        let rendered = out.to_string();
        assert!(!rendered.contains(secret), "token leaked into tool result");
        assert!(
            !rendered.contains(sentinel),
            "github env token leaked into tool result"
        );
    }
}
