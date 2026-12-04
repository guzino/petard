// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live terminal sessions (#293).
//!
//! An agent `terminal` command runs as a session: stdin stays connected and the process
//! outlives the tool call that started it. A command that stops on an input prompt returns
//! `waiting_for_input` instead of blocking until its timeout. The agent answers with
//! `terminal_input`. Password, passphrase, host-key and destructive prompts are left to a
//! person, who answers them over HTTP. Input a person sends is never recorded.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

/// Where a session's input goes: the command's stdin pipe, or its pseudo-terminal.
pub type Input = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;
use tokio::sync::watch;

pub const INPUT_TOOL_NAME: &str = "terminal_input";
/// Output must be quiet this long before a trailing prompt counts as waiting for input.
pub const PROMPT_IDLE: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(100);
/// Transcript kept per session; the oldest output is dropped past it.
const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;
/// Output since the last input returned to the agent.
const MAX_RESULT_CHARS: usize = 32_000;
/// Finished sessions kept per project.
const MAX_FINISHED: usize = 20;
const MAX_INPUT_CHARS: usize = 4_000;
/// How long to keep reading output after the process exits.
const READER_GRACE: Duration = Duration::from_secs(2);

pub fn input_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": INPUT_TOOL_NAME,
            "description": "Answer a terminal command that is waiting for input (a `terminal` result with waiting_for_input). Sends one line to the command's stdin and returns the output that follows, until the command exits or waits again. Password, passphrase, host-key and destructive confirmation prompts are refused with needs_human: a person answers those in the Terminal tab.",
            "parameters": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "session_id from the waiting terminal result"
                    },
                    "input": {
                        "type": "string",
                        "description": "One line answering the current prompt; a newline is added. Omit it to keep waiting when the output only paused."
                    },
                    "close_stdin": {
                        "type": "boolean",
                        "description": "Close stdin after sending (end of input)"
                    }
                },
                "required": ["session_id"]
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
    In,
}

impl Stream {
    fn as_str(self) -> &'static str {
        match self {
            Self::Out => "stdout",
            Self::Err => "stderr",
            Self::In => "input",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: i32,
    pub timed_out: bool,
    pub stopped: bool,
}

struct Chunk {
    seq: u64,
    stream: Stream,
    text: String,
}

#[derive(Default)]
struct Transcript {
    chunks: VecDeque<Chunk>,
    bytes: usize,
    next_seq: u64,
    /// Output arrived since the session started or input was last sent.
    last_output: Option<Instant>,
    /// Input was sent and no output has followed it yet.
    answered: bool,
}

impl Transcript {
    fn push(&mut self, stream: Stream, text: String) -> u64 {
        if stream != Stream::In {
            self.last_output = Some(Instant::now());
            self.answered = false;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.bytes += text.len();
        self.chunks.push_back(Chunk { seq, stream, text });
        while self.bytes > MAX_TRANSCRIPT_BYTES && self.chunks.len() > 1 {
            if let Some(old) = self.chunks.pop_front() {
                self.bytes -= old.text.len();
            }
        }
        seq
    }

    /// Output text (input excluded) of the chunks from `since` on.
    #[cfg(test)]
    fn output_since(&self, since: u64) -> String {
        self.chunks
            .iter()
            .filter(|c| c.seq >= since && c.stream != Stream::In)
            .map(|c| c.text.as_str())
            .collect()
    }

    /// The last few lines of output.
    fn tail(&self) -> String {
        let mut tail = String::new();
        for chunk in self.chunks.iter().rev().filter(|c| c.stream != Stream::In) {
            tail.insert_str(0, &chunk.text);
            if tail.len() >= 1024 {
                break;
            }
        }
        tail
    }
}

pub struct Session {
    pub id: String,
    project: PathBuf,
    command: String,
    cwd: String,
    started_unix_ms: u64,
    group: Option<u32>,
    stdin: tokio::sync::Mutex<Option<Input>>,
    transcript: Mutex<Transcript>,
    /// Scrubbed from everything served. Starts with the spawn's tokens; a person's
    /// answer to a secret prompt joins it, so an echo of it never reaches the agent.
    secrets: Mutex<Vec<String>>,
    /// Lines sent to stdin, by anyone.
    inputs: AtomicU64,
    exit: watch::Sender<Option<Exit>>,
    stop_requested: AtomicBool,
    readers_open: AtomicUsize,
    /// The project's prompt policy, shared with the store so a change applies to running
    /// sessions. Unset until the session joins a store.
    policy: std::sync::OnceLock<Arc<RwLock<Policy>>>,
    /// The pseudo-terminal the command runs in (unix), unset for a piped one.
    #[cfg(unix)]
    pty: std::sync::OnceLock<crate::terminal::pty::PtyMaster>,
}

impl Session {
    pub(crate) fn new(
        id: String,
        project: &Path,
        command: String,
        cwd: String,
        group: Option<u32>,
        stdin: Option<Input>,
        secrets: Vec<String>,
    ) -> Self {
        let started_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            id,
            project: project.to_path_buf(),
            command,
            cwd,
            started_unix_ms,
            group,
            stdin: tokio::sync::Mutex::new(stdin),
            transcript: Mutex::new(Transcript::default()),
            secrets: Mutex::new(secrets),
            inputs: AtomicU64::new(0),
            exit: watch::channel(None).0,
            stop_requested: AtomicBool::new(false),
            readers_open: AtomicUsize::new(0),
            policy: std::sync::OnceLock::new(),
            #[cfg(unix)]
            pty: std::sync::OnceLock::new(),
        }
    }

    /// Marks the session as running in `pty`: its echo state tells a secret prompt, and
    /// end of input is Ctrl+D.
    #[cfg(unix)]
    pub(crate) fn set_pty(&self, pty: crate::terminal::pty::PtyMaster) {
        let _ = self.pty.set(pty);
    }

    fn is_pty(&self) -> bool {
        #[cfg(unix)]
        return self.pty.get().is_some();
        #[cfg(not(unix))]
        return false;
    }

    /// The command turned echo off in line mode, as `getpass` and `read -s` do: it is
    /// reading a secret, whatever the prompt says.
    fn reading_secret(&self) -> bool {
        #[cfg(unix)]
        return self.pty.get().is_some_and(|p| p.reading_secret());
        #[cfg(not(unix))]
        return false;
    }

    /// Why this prompt must be answered by a person: the built-in rules, then the project's.
    pub(crate) fn needs_human(&self, context: &str) -> Option<&'static str> {
        if self.reading_secret() {
            return Some("secret");
        }
        match self.policy.get() {
            Some(policy) => policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .check(context),
            None => needs_human(context),
        }
    }

    fn transcript(&self) -> std::sync::MutexGuard<'_, Transcript> {
        self.transcript.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn push(&self, stream: Stream, text: String) {
        if !text.is_empty() {
            self.transcript().push(stream, text);
        }
    }

    pub(crate) fn reader_started(&self) {
        self.readers_open.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn reader_finished(&self) {
        self.readers_open.fetch_sub(1, Ordering::SeqCst);
    }

    pub(crate) fn finish(&self, mut exit: Exit) {
        exit.stopped = self.stop_requested.load(Ordering::SeqCst);
        self.exit.send_replace(Some(exit));
    }

    pub fn exit_status(&self) -> Option<Exit> {
        *self.exit.borrow()
    }

    /// Kills the command's process tree.
    pub fn stop(&self) {
        if self.exit_status().is_some() {
            return;
        }
        self.stop_requested.store(true, Ordering::SeqCst);
        crate::terminal::kill_process_group(self.group);
    }

    pub(crate) fn next_seq(&self) -> u64 {
        self.transcript().next_seq
    }

    /// Input was sent (by a person or the agent) at or after `since`. Output alone does
    /// not count: a background job's line is not an answer.
    /// Lines a person sent to stdin so far (the agent's do not count). Output alone never
    /// moves it, and a trim of the transcript cannot lose it.
    pub(crate) fn inputs(&self) -> u64 {
        self.inputs.load(Ordering::SeqCst)
    }

    /// Scrubs `secret` from everything this session serves from now on. Answers shorter
    /// than 4 characters (`y`, `no`) are left alone: they would blank ordinary words.
    pub(crate) fn add_secret(&self, secret: &str) {
        let secret = secret.trim();
        if secret.chars().count() < 4 {
            return;
        }
        let mut all = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        if !all.iter().any(|s| s == secret) {
            all.push(secret.to_string());
            all.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    /// A person's input is a secret when they marked it hidden or the prompt asks for one.
    pub(crate) fn human_input_is_secret(&self, marked: bool) -> bool {
        marked || self.reading_secret() || needs_human(&self.prompt_context()) == Some("secret")
    }

    fn scrub(&self, text: &str) -> String {
        let secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut out = text.to_string();
        for secret in &secrets {
            out = crate::mount::strip_secret(&out, Some(secret));
        }
        out
    }

    /// Every chunk's text, scrubbed. Secrets are matched in the joined transcript, so one
    /// split between two reader chunks is still caught: the chunk where it starts shows
    /// the marker, and the rest of it is dropped from the next.
    fn scrubbed_chunks(&self, t: &Transcript) -> Vec<String> {
        let secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let joined: String = t.chunks.iter().map(|c| c.text.as_str()).collect();
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for secret in secrets.iter().filter(|s| !s.is_empty()) {
            ranges.extend(
                joined
                    .match_indices(secret.as_str())
                    .map(|(i, m)| i..i + m.len()),
            );
        }
        ranges.sort_by_key(|r| r.start);
        let mut out = Vec::with_capacity(t.chunks.len());
        let mut at = 0;
        for chunk in &t.chunks {
            let (start, end) = (at, at + chunk.text.len());
            at = end;
            let mut text = String::with_capacity(chunk.text.len());
            let mut pos = start;
            for r in ranges.iter().filter(|r| r.start < end && r.end > start) {
                if r.start > pos {
                    text.push_str(&joined[pos..r.start]);
                }
                if r.start >= start && r.start >= pos {
                    text.push_str("[REDACTED]");
                }
                pos = pos.max(r.end.min(end));
            }
            if pos < end {
                text.push_str(&joined[pos..end]);
            }
            // URL credentials and anything else the per-text scrub covers.
            out.push(self.scrub(&text));
        }
        out
    }

    /// Output from `since` on, scrubbed and capped from the front. Scrubbed over the whole
    /// transcript, so the tail of a secret that started before `since` stays hidden.
    pub(crate) fn output_since(&self, since: u64) -> (String, bool) {
        let text: String = {
            let t = self.transcript();
            let texts = self.scrubbed_chunks(&t);
            t.chunks
                .iter()
                .zip(texts)
                .filter(|(c, _)| c.seq >= since && c.stream != Stream::In)
                .map(|(_, text)| text)
                .collect()
        };
        let count = text.chars().count();
        if count > MAX_RESULT_CHARS {
            (text.chars().skip(count - MAX_RESULT_CHARS).collect(), true)
        } else {
            (text, false)
        }
    }

    /// The prompt the command is waiting on: running, quiet for [`PROMPT_IDLE`], and the
    /// output ends in a line that reads as a prompt.
    pub fn waiting_prompt(&self) -> Option<String> {
        if self.exit_status().is_some() {
            return None;
        }
        let (quiet, tail) = {
            let t = self.transcript();
            if t.answered {
                return None;
            }
            (t.last_output?.elapsed() >= PROMPT_IDLE, t.tail())
        };
        if !quiet {
            return None;
        }
        prompt_line(&tail).map(|line| self.scrub(&line))
    }

    /// Lines before the prompt, for the policy check (a host-key question spans several).
    fn prompt_context(&self) -> String {
        let tail = self.transcript().tail();
        let lines: Vec<&str> = tail.lines().collect();
        lines[lines.len().saturating_sub(4)..].join("\n")
    }

    /// Writes `input` to stdin; a newline is added. Records the input in the transcript
    /// only when `record` (an agent's input; a person's is never kept).
    pub async fn send_input(&self, input: &str, record: bool, close: bool) -> anyhow::Result<()> {
        if self.exit_status().is_some() {
            anyhow::bail!("the command has already exited");
        }
        // A person's answer to a secret prompt is scrubbed from all output, the terminal's
        // echo included. Checked before writing: the command may turn echo back on after.
        if !record && self.human_input_is_secret(false) {
            self.add_secret(input);
        }
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("stdin is closed"))?;
        // Only a person's line answers a "Needs you" prompt.
        if !record {
            self.inputs.fetch_add(1, Ordering::SeqCst);
        }
        let mut line = input.to_string();
        if !line.ends_with('\n') {
            line.push('\n');
        }
        if !input.is_empty() || !close {
            pipe.write_all(line.as_bytes()).await?;
        }
        if close && self.is_pty() {
            // A terminal has no stdin to close: Ctrl+D at the start of a line ends input.
            pipe.write_all(b"\x04").await?;
        }
        pipe.flush().await?;
        {
            let mut t = self.transcript();
            t.answered = true;
            if record {
                // A terminal echoes what the agent typed; a pipe shows nothing.
                if !self.is_pty() {
                    t.push(Stream::In, line);
                }
            } else {
                t.push(Stream::In, "[input provided by user]\n".into());
            }
        }
        if close {
            *stdin = None;
        }
        Ok(())
    }

    /// Waits until output past `since` arrives or the command exits.
    pub async fn wait_for_more(&self, since: u64) {
        let mut rx = self.exit.subscribe();
        loop {
            let more = {
                let t = self.transcript();
                t.chunks
                    .iter()
                    .any(|c| c.seq >= since && c.stream != Stream::In)
            };
            if more || rx.borrow_and_update().is_some() {
                return;
            }
            tokio::select! {
                _ = rx.changed() => {}
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }

    /// Waits until the command exits or stops on a prompt.
    pub async fn settle(&self) -> Settled {
        let mut rx = self.exit.subscribe();
        loop {
            let exited = *rx.borrow_and_update();
            if let Some(exit) = exited {
                // Let the readers collect what the process wrote last.
                let deadline = Instant::now() + READER_GRACE;
                while self.readers_open.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                return Settled::Exited(exit);
            }
            if let Some(prompt) = self.waiting_prompt() {
                return Settled::Prompt(prompt);
            }
            tokio::select! {
                _ = rx.changed() => {}
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }

    fn summary(&self) -> Value {
        let exit = self.exit_status();
        let prompt = self.waiting_prompt();
        let needs_human = prompt
            .as_ref()
            .and_then(|_| self.needs_human(&self.prompt_context()));
        let last_output_ms = self
            .transcript()
            .last_output
            .map(|t| t.elapsed().as_millis() as u64);
        json!({
            "id": self.id,
            "command": self.scrub(&self.command),
            "cwd": self.cwd,
            "started_unix_ms": self.started_unix_ms,
            "running": exit.is_none(),
            "exit_code": exit.map(|e| e.code),
            "timed_out": exit.is_some_and(|e| e.timed_out),
            "stopped": exit.is_some_and(|e| e.stopped),
            "waiting_for_input": prompt.is_some(),
            "prompt": prompt,
            "needs_human": needs_human,
            "last_output_ms_ago": last_output_ms,
        })
    }

    /// The summary plus the transcript chunks from `since` on.
    pub(crate) fn detail(&self, since: u64) -> Value {
        let mut out = self.summary();
        let t = self.transcript();
        let first = t.chunks.front().map_or(t.next_seq, |c| c.seq);
        let texts = self.scrubbed_chunks(&t);
        let chunks: Vec<Value> = t
            .chunks
            .iter()
            .zip(texts)
            .filter(|(c, _)| c.seq >= since)
            .map(|(c, text)| json!({ "seq": c.seq, "stream": c.stream.as_str(), "text": text }))
            .collect();
        out["chunks"] = json!(chunks);
        out["next_seq"] = json!(t.next_seq);
        // Chunks from `since` were dropped to keep the transcript under its cap.
        out["truncated"] = json!(since < first);
        out
    }
}

pub enum Settled {
    Exited(Exit),
    Prompt(String),
}

/// The last line of `tail` when it reads as an input prompt: not newline-terminated and
/// ending like `Name: `, `Continue? `, `[y/N]` or `> `.
pub fn prompt_line(tail: &str) -> Option<String> {
    if tail.ends_with('\n') || tail.ends_with('\r') {
        return None;
    }
    let line = tail.rsplit(['\n', '\r']).next()?.trim();
    if line.is_empty() || line.chars().count() > 200 {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    let choice = ["[y/n]", "(y/n)", "[yes/no]", "(yes/no", "[y/n/", "(y/n/"]
        .iter()
        .any(|m| lower.contains(m));
    if choice {
        return Some(line.to_string());
    }
    // A stalled progress bar is not a prompt: answering it would type ahead into the
    // next real one, past its policy check.
    let progress = ["==", "##", "[=", "[#", "\u{2588}", "\u{2593}", "\u{2592}"]
        .iter()
        .any(|m| line.contains(m))
        || ends_with_counter(line)
        // A percentage at the end (`[ 40%]`), not one inside a question.
        || line.chars().rev().take(6).any(|c| c == '%');
    let ends = line.ends_with([':', '?', '>', '#', '$', ']', ')']);
    (ends && !progress).then(|| line.to_string())
}

/// `(3/9)` or `[3/9]` at the end of a line: a step counter.
fn ends_with_counter(line: &str) -> bool {
    let Some(inner) = line
        .strip_suffix(')')
        .and_then(|l| l.rsplit_once('(').map(|(_, i)| i))
        .or_else(|| {
            line.strip_suffix(']')
                .and_then(|l| l.rsplit_once('[').map(|(_, i)| i))
        })
    else {
        return false;
    };
    let digits = |s: &str| !s.trim().is_empty() && s.trim().chars().all(|c| c.is_ascii_digit());
    inner
        .split_once('/')
        .is_some_and(|(a, b)| digits(a) && digits(b))
}

/// A project's own prompt rules (#293), on top of [`needs_human`]. They only add prompts
/// that need a person: secrets, host keys and destructive confirmations always do.
///
/// Set by a person through `POST /terminal/policy` (never an agent tool). The host keeps it
/// in memory only: any file in the sandbox is one the agent's shell can rewrite. The
/// desktop app keeps the person's copy and sends it again when the host reports none set
/// (after a restart).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    /// Every prompt needs a person: the agent answers none.
    pub all_prompts: bool,
    /// A prompt that mentions one of these (case-insensitive) needs a person.
    pub phrases: Vec<String>,
}

/// Most project phrases kept, and their longest length in characters.
pub const MAX_POLICY_PHRASES: usize = 50;
pub const MAX_POLICY_PHRASE_CHARS: usize = 200;

impl Policy {
    pub fn check(&self, context: &str) -> Option<&'static str> {
        if let Some(reason) = needs_human(context) {
            return Some(reason);
        }
        if self.all_prompts {
            return Some("project_policy");
        }
        let lower = context.to_lowercase();
        self.phrases
            .iter()
            .any(|p| lower.contains(p.as_str()))
            .then_some("project_rule")
    }

    /// Reads a policy from a request body: phrases trimmed, lowercased, de-duplicated, empty
    /// ones dropped.
    pub fn from_body(body: &Value) -> Result<Self, String> {
        let obj = body.as_object().ok_or("JSON object required")?;
        let all_prompts = match obj.get("all_prompts") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("all_prompts must be true or false".into()),
        };
        let mut phrases: Vec<String> = Vec::new();
        match obj.get("phrases") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let p = item.as_str().ok_or("phrases must be strings")?;
                    let p = p.trim().to_lowercase();
                    if p.chars().count() > MAX_POLICY_PHRASE_CHARS {
                        return Err(format!(
                            "a phrase is longer than {MAX_POLICY_PHRASE_CHARS} characters"
                        ));
                    }
                    if !p.is_empty() && !phrases.contains(&p) {
                        phrases.push(p);
                    }
                }
            }
            Some(_) => return Err("phrases must be a list of strings".into()),
        }
        if phrases.len() > MAX_POLICY_PHRASES {
            return Err(format!("at most {MAX_POLICY_PHRASES} phrases"));
        }
        Ok(Self {
            all_prompts,
            phrases,
        })
    }
}

/// Why a prompt must be answered by a person, or `None` when the agent may answer it.
pub fn needs_human(context: &str) -> Option<&'static str> {
    let lower = context.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&[
        "authenticity of host",
        "fingerprint",
        "continue connecting",
        "host key",
    ]) {
        Some("host_key")
    } else if has(&[
        "password",
        "passphrase",
        "passcode",
        "pin:",
        "enter pin",
        "api key",
        "access key",
        "private key",
        "token",
        "secret",
        "otp",
        "one-time",
        "verification code",
        "2fa",
    ]) {
        Some("secret")
    } else if has(&[
        "are you sure",
        "delete",
        "remove",
        "overwrite",
        "destroy",
        "drop ",
        "erase",
        "wipe",
        "force",
        "cannot be undone",
        "irreversible",
        "permanently",
    ]) {
        Some("destructive")
    } else {
        None
    }
}

/// A project's policy, shared by its sessions so a change reaches running ones.
type SharedPolicy = Arc<RwLock<Policy>>;

/// Every terminal session the host started, scoped by project.
#[derive(Default)]
pub struct Store {
    sessions: Mutex<Vec<Arc<Session>>>,
    next: AtomicU64,
    /// Each project's prompt policy, and whether a person set it in this host run.
    policies: Mutex<std::collections::HashMap<PathBuf, (SharedPolicy, bool)>>,
}

impl Store {
    pub fn next_id(&self) -> String {
        format!("t{}", self.next.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The project's prompt policy, shared by its sessions.
    pub fn policy(&self, project: &Path) -> Arc<RwLock<Policy>> {
        let mut all = self.policies.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            &all.entry(project.to_path_buf())
                .or_insert_with(|| (Arc::new(RwLock::new(Policy::default())), false))
                .0,
        )
    }

    /// Whether a person set the project's policy in this host run. Until then only the
    /// built-in rules apply.
    pub fn policy_set(&self, project: &Path) -> bool {
        let all = self.policies.lock().unwrap_or_else(|e| e.into_inner());
        all.get(project).is_some_and(|(_, set)| *set)
    }

    /// Applies the project's policy to its sessions, running ones included.
    pub fn set_policy(&self, project: &Path, policy: Policy) {
        let shared = self.policy(project);
        *shared.write().unwrap_or_else(|e| e.into_inner()) = policy;
        let mut all = self.policies.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = all.get_mut(project) {
            entry.1 = true;
        }
    }

    /// Adds `session`, dropping the project's oldest finished sessions past the limit.
    pub fn insert(&self, session: Arc<Session>) {
        let _ = session.policy.set(self.policy(&session.project));
        let mut all = self.sessions();
        let project = session.project.clone();
        all.push(session);
        let finished: Vec<String> = all
            .iter()
            .filter(|s| s.project == project && s.exit_status().is_some())
            .map(|s| s.id.clone())
            .collect();
        let excess = finished.len().saturating_sub(MAX_FINISHED);
        let drop: Vec<&String> = finished.iter().take(excess).collect();
        all.retain(|s| !drop.contains(&&s.id));
    }

    pub fn get(&self, project: &Path, id: &str) -> Option<Arc<Session>> {
        self.sessions()
            .iter()
            .find(|s| s.id == id && s.project == project)
            .cloned()
    }

    pub fn list(&self, project: &Path) -> Vec<Value> {
        self.sessions()
            .iter()
            .filter(|s| s.project == project)
            .map(|s| s.summary())
            .collect()
    }
}

fn policy_json(store: &Store, project: &Path) -> Value {
    let policy = store.policy(project);
    let policy = policy.read().unwrap_or_else(|e| e.into_inner());
    json!({
        "ok": true,
        "all_prompts": policy.all_prompts,
        "phrases": policy.phrases,
        "set": store.policy_set(project),
        "always": ["secret", "host_key", "destructive"],
    })
}

/// The JSON for a command that stopped on a prompt.
pub(crate) fn waiting_json(session: &Session, prompt: &str, since: u64) -> Value {
    let (output, truncated) = session.output_since(since);
    let human = session.needs_human(&session.prompt_context());
    json!({
        "ok": true,
        "waiting_for_input": true,
        "session_id": session.id,
        "prompt": prompt,
        "needs_human": human,
        "output": output,
        "output_truncated": truncated,
        "command": session.scrub(&session.command),
        "cwd": session.cwd,
        "note": match human {
            Some(_) => "This prompt needs a person: they answer it in the Terminal tab. Tell them what it asks and wait.",
            None => "The command is still running. Answer with terminal_input {session_id, input} (one line per prompt), or call it with no input to keep waiting if this is not a prompt.",
        },
    })
}

/// The `terminal_input` tool.
pub async fn run_input_tool(store: &Store, project: &Path, args: &Value) -> anyhow::Result<Value> {
    let id = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("session_id required"))?;
    let input = args.get("input").and_then(Value::as_str);
    let close = args
        .get("close_stdin")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(input) = input {
        if input.chars().count() > MAX_INPUT_CHARS {
            anyhow::bail!("input is too long (max {MAX_INPUT_CHARS} characters)");
        }
        // One line answers one prompt: a newline would type ahead into the next one,
        // past its policy check.
        if input.contains(['\n', '\r']) {
            anyhow::bail!("input must be a single line; answer each prompt with its own call");
        }
    }
    let session = store
        .get(project, id)
        .ok_or_else(|| anyhow::anyhow!("no terminal session {id} in this project"))?;
    if let Some(exit) = session.exit_status() {
        anyhow::bail!(
            "terminal session {id} has already exited (exit code {})",
            exit.code
        );
    }
    let since = session.next_seq();
    let mut guard = StopOnDrop::new(Arc::clone(&session));
    if input.is_none() && !close {
        // No input: keep waiting (a quiet progress bar read as a prompt).
        session.wait_for_more(since).await;
    } else {
        // Input goes only to a prompt the command is waiting on, after its policy check.
        let Some(prompt) = session.waiting_prompt() else {
            guard.disarm();
            anyhow::bail!(
                "terminal session {id} is not waiting on a prompt; call terminal_input with no input to keep waiting"
            );
        };
        if let Some(reason) =
            session.needs_human(&format!("{}\n{prompt}", session.prompt_context()))
        {
            guard.disarm();
            return Ok(json!({
                "ok": false,
                "needs_human": reason,
                "session_id": id,
                "prompt": prompt,
                "error": "this prompt needs a person: they answer it in the Terminal tab. Tell them what it asks and wait.",
            }));
        }
        session.send_input(input.unwrap_or(""), true, close).await?;
    }
    let settled = session.settle().await;
    guard.disarm();
    Ok(match settled {
        Settled::Prompt(prompt) => waiting_json(&session, &prompt, since),
        Settled::Exited(exit) => {
            let (output, truncated) = session.output_since(since);
            json!({
                "ok": exit.code == 0 && !exit.timed_out && !exit.stopped,
                "session_id": id,
                "exit_code": exit.code,
                "timed_out": exit.timed_out,
                "stopped": exit.stopped,
                "output": output,
                "output_truncated": truncated,
            })
        }
    })
}

/// Stops the session when the tool call waiting on it is dropped (a stopped turn), unless
/// disarmed because the call returned with the session waiting for input.
pub(crate) struct StopOnDrop(Option<Arc<Session>>);

impl StopOnDrop {
    pub(crate) fn new(session: Arc<Session>) -> Self {
        Self(Some(session))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.stop();
        }
    }
}

pub fn is_route(path: &str) -> bool {
    path == "/terminal/sessions" || path.starts_with("/terminal/sessions/") || path == POLICY_ROUTE
}

const POLICY_ROUTE: &str = "/terminal/policy";

/// `GET /terminal/sessions`, `GET /terminal/sessions/<id>?since=<seq>`,
/// `POST /terminal/sessions/<id>/input` (`{"input", "close_stdin"}`, from a person: not
/// policy-checked and not recorded) and `POST /terminal/sessions/<id>/stop`.
pub async fn handle(
    state: &Arc<tokio::sync::Mutex<crate::HostState>>,
    method: &str,
    path: &str,
    query: &str,
    body: &Value,
) -> (u16, Value) {
    let (store, root, project_id) = {
        let st = state.lock().await;
        let root = crate::workspace_fs::require_project_root(st.project.as_ref());
        let id = st.project.as_ref().map(|p| p.id.clone());
        (Arc::clone(&st.terminal_sessions), root, id)
    };
    let root = match root {
        Ok(root) => root,
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };
    if path == POLICY_ROUTE {
        // A person's setting: this route is HTTP-only, never an agent tool.
        return match method {
            "GET" => (200, policy_json(&store, &root)),
            "POST" => {
                // Named by the sender, so a save from a view of another project (the app
                // switched meanwhile) cannot land here.
                match body.get("project_id").and_then(Value::as_str) {
                    None => return (400, json!({ "ok": false, "error": "project_id required" })),
                    Some(id) if Some(id) != project_id.as_deref() => {
                        return (
                            409,
                            json!({ "ok": false, "error": "the sandbox has another project open" }),
                        )
                    }
                    Some(_) => {}
                }
                match Policy::from_body(body) {
                    Ok(policy) => {
                        store.set_policy(&root, policy);
                        (200, policy_json(&store, &root))
                    }
                    Err(e) => (400, json!({ "ok": false, "error": e })),
                }
            }
            _ => (405, json!({ "ok": false, "error": "method not allowed" })),
        };
    }
    let rest = path
        .strip_prefix("/terminal/sessions")
        .unwrap_or("")
        .trim_start_matches('/');
    let (id, action) = match rest.split_once('/') {
        Some((id, action)) => (id, action),
        None => (rest, ""),
    };
    if id.is_empty() {
        return match method {
            "GET" => (
                200,
                json!({
                    "ok": true,
                    "sessions": store.list(&root),
                    "policy_set": store.policy_set(&root),
                }),
            ),
            _ => (405, json!({ "ok": false, "error": "method not allowed" })),
        };
    }
    let Some(session) = store.get(&root, id) else {
        return (
            404,
            json!({ "ok": false, "error": format!("no terminal session {id}") }),
        );
    };
    match (method, action) {
        ("GET", "") => {
            let since = crate::query_param(query, "since")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let mut out = session.detail(since);
            out["ok"] = json!(true);
            (200, out)
        }
        ("POST", "input") => {
            let input = body.get("input").and_then(Value::as_str).unwrap_or("");
            let close = body
                .get("close_stdin")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if input.chars().count() > MAX_INPUT_CHARS {
                return (400, json!({ "ok": false, "error": "input is too long" }));
            }
            let marked = body.get("secret").and_then(Value::as_bool) == Some(true);
            if session.human_input_is_secret(marked) {
                session.add_secret(input);
            }
            match session.send_input(input, false, close).await {
                Ok(()) => (200, json!({ "ok": true })),
                Err(e) => (409, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("POST", "stop") => {
            session.stop();
            (200, json!({ "ok": true }))
        }
        _ => (
            404,
            json!({ "ok": false, "error": "unknown terminal session route" }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_are_trailing_lines_that_ask() {
        assert_eq!(prompt_line("Name? ").as_deref(), Some("Name?"));
        assert_eq!(
            prompt_line("building\nContinue [y/N] ").as_deref(),
            Some("Continue [y/N]")
        );
        assert_eq!(prompt_line("Password: ").as_deref(), Some("Password:"));
        assert_eq!(prompt_line(">>> ").as_deref(), Some(">>>"));
        assert_eq!(prompt_line("Name?\n"), None, "a finished line is output");
        assert_eq!(prompt_line("compiling 3 of 9"), None);
        // Progress output that stalls is not a prompt.
        assert_eq!(prompt_line("Downloading [===   ]"), None);
        assert_eq!(prompt_line("Downloading [===   ] 40%"), None);
        assert_eq!(prompt_line("Fetching objects..."), None);
        assert_eq!(prompt_line("progress: ####------>"), None);
        assert_eq!(prompt_line("(3/9)"), None);
        assert_eq!(prompt_line("Building [3/9]"), None);
        assert_eq!(prompt_line("Fetching [ 40%]"), None);
        // Real prompts that end in ] or ), or mention a percentage.
        for p in [
            "package name: (foo)",
            "Install location [/usr/local]",
            "Select a mode (1-3)",
            "Disk is 95% full, continue anyway?",
        ] {
            assert_eq!(prompt_line(&format!("{p} ")).as_deref(), Some(p));
        }
        assert_eq!(prompt_line("Continue...?").as_deref(), Some("Continue...?"));
        assert_eq!(
            prompt_line("Overwrite? [y/N] ").as_deref(),
            Some("Overwrite? [y/N]")
        );
        assert_eq!(prompt_line(""), None);
    }

    #[test]
    fn sensitive_prompts_need_a_person() {
        assert_eq!(
            needs_human("Enter passphrase for key '/root/.ssh/id':"),
            Some("secret")
        );
        assert_eq!(needs_human("[sudo] password for dev:"), Some("secret"));
        assert_eq!(
            needs_human(
                "The authenticity of host 'gh (1.2.3.4)' can't be established.\n\
                 Are you sure you want to continue connecting (yes/no)?"
            ),
            Some("host_key")
        );
        assert_eq!(needs_human("Delete 14 files? [y/N]"), Some("destructive"));
        assert_eq!(needs_human("Are you sure? (y/n)"), Some("destructive"));
        assert_eq!(needs_human("Enter API key:"), Some("secret"));
        assert_eq!(needs_human("Enter PIN"), Some("secret"));
        assert_eq!(needs_human("Project name:"), None);
        assert_eq!(needs_human("Proceed with install? [Y/n]"), None);
    }

    /// A person's answer to a secret prompt is scrubbed if the program echoes it.
    #[test]
    fn an_echoed_secret_answer_is_scrubbed() {
        let s = Session::new(
            "t1".into(),
            Path::new("/p"),
            "login".into(),
            "/p".into(),
            None,
            None,
            vec![],
        );
        assert!(!s.human_input_is_secret(false));
        assert!(s.human_input_is_secret(true));
        s.push(Stream::Out, "Password: ".into());
        assert!(
            s.human_input_is_secret(false),
            "the prompt asks for a secret"
        );
        s.add_secret("hunter2");
        s.add_secret("y");
        s.push(Stream::Out, "done hunter2 y\n".into());
        let (out, _) = s.output_since(0);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains(" y"), "short answers are kept: {out}");
        assert!(!s.detail(0).to_string().contains("hunter2"));

        // Split between two reader chunks: still caught, marked once.
        let s2 = Session::new(
            "t2".into(),
            Path::new("/p"),
            "login".into(),
            "/p".into(),
            None,
            None,
            vec![],
        );
        s2.add_secret("hunter2");
        s2.push(Stream::Out, "again hun".into());
        s2.push(Stream::Out, "ter2 ok\n".into());
        let detail = s2.detail(0);
        let shown: String = detail["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap())
            .collect();
        assert_eq!(shown, "again [REDACTED] ok\n");
        assert_eq!(detail["chunks"][1]["text"], " ok\n");
        // Reading from the second chunk on still hides the secret's tail.
        assert_eq!(s2.output_since(1).0, " ok\n");
    }

    #[test]
    fn the_transcript_keeps_its_cap_and_sequence() {
        let mut t = Transcript::default();
        t.push(Stream::Out, "a".repeat(MAX_TRANSCRIPT_BYTES));
        let second = t.push(Stream::Err, "b".into());
        assert_eq!(second, 1);
        assert_eq!(t.chunks.len(), 1, "the oldest chunk went past the cap");
        assert_eq!(t.output_since(0), "b");
        t.push(Stream::In, "x\n".into());
        assert_eq!(t.output_since(0), "b", "input is not output");
        assert!(!t.answered, "pushing input alone does not set answered");
    }

    /// A project's rules only add prompts that need a person; the built-in ones stay.
    #[test]
    fn project_policy_adds_prompts_that_need_a_person() {
        let none = Policy::default();
        assert_eq!(none.check("Proceed with install? [Y/n]"), None);
        assert_eq!(none.check("Password:"), Some("secret"));

        let rules = Policy::from_body(&json!({
            "phrases": ["  Publish ", "publish", "", "migrate the DATABASE"],
        }))
        .unwrap();
        assert_eq!(rules.phrases, vec!["publish", "migrate the database"]);
        assert_eq!(rules.check("Publish to npm? [y/N]"), Some("project_rule"));
        assert_eq!(
            rules.check("Migrate the database now?"),
            Some("project_rule")
        );
        assert_eq!(rules.check("Proceed? [Y/n]"), None);
        assert_eq!(
            rules.check("Delete it? [y/N]"),
            Some("destructive"),
            "built-in first"
        );

        let all = Policy::from_body(&json!({ "all_prompts": true })).unwrap();
        assert_eq!(all.check("Proceed? [Y/n]"), Some("project_policy"));
        assert_eq!(all.check("Enter passphrase:"), Some("secret"));

        for bad in [
            json!([]),
            json!({ "all_prompts": "yes" }),
            json!({ "phrases": "publish" }),
            json!({ "phrases": [1] }),
            json!({ "phrases": ["x".repeat(MAX_POLICY_PHRASE_CHARS + 1)] }),
            json!({ "phrases": (0..=MAX_POLICY_PHRASES).map(|i| format!("p{i}")).collect::<Vec<_>>() }),
        ] {
            assert!(Policy::from_body(&bad).is_err(), "{bad}");
        }
    }

    /// A policy applies to the project's running sessions at once and never reaches
    /// another project. It lives in memory only: nothing in the project tree can set it,
    /// and a new store (a host restart) starts unset, at the built-in rules.
    #[test]
    fn a_set_policy_reaches_running_sessions_and_stays_out_of_the_sandbox() {
        let (a, b) = (Path::new("/p/a"), Path::new("/p/b"));
        let store = Store::default();
        let session = |project: &Path| {
            let s = Arc::new(Session::new(
                store.next_id(),
                project,
                "npm publish".into(),
                project.display().to_string(),
                None,
                None,
                vec![],
            ));
            store.insert(Arc::clone(&s));
            s
        };
        let running = session(a);
        let other = session(b);
        let ask = "Publish 1.2.0 to the registry? [y/N]";
        assert_eq!(running.needs_human(ask), None);
        assert!(!store.policy_set(a));

        let policy = Policy::from_body(&json!({ "phrases": ["publish"] })).unwrap();
        store.set_policy(a, policy.clone());
        assert!(store.policy_set(a));
        assert!(!store.policy_set(b));
        assert_eq!(
            running.needs_human(ask),
            Some("project_rule"),
            "applies live"
        );
        assert_eq!(other.needs_human(ask), None, "per project");

        let restarted = Store::default();
        assert!(!restarted.policy_set(a), "the app sends it again");
        assert_eq!(*restarted.policy(a).read().unwrap(), Policy::default());
    }

    #[test]
    fn the_store_scopes_sessions_by_project_and_prunes_finished_ones() {
        let store = Store::default();
        let a = Path::new("/p/a");
        for _ in 0..(MAX_FINISHED + 3) {
            let s = Arc::new(Session::new(
                store.next_id(),
                a,
                "true".into(),
                "/p/a".into(),
                None,
                None,
                vec![],
            ));
            s.finish(Exit {
                code: 0,
                timed_out: false,
                stopped: false,
            });
            store.insert(s);
        }
        let live = Arc::new(Session::new(
            store.next_id(),
            a,
            "sleep".into(),
            "/p/a".into(),
            None,
            None,
            vec![],
        ));
        store.insert(Arc::clone(&live));
        assert_eq!(store.list(a).len(), MAX_FINISHED + 1);
        assert!(store.get(a, "t1").is_none(), "oldest finished dropped");
        assert!(store.get(a, &live.id).is_some());
        assert!(store.get(Path::new("/p/b"), &live.id).is_none());
        assert!(store.list(Path::new("/p/b")).is_empty());
    }
}
