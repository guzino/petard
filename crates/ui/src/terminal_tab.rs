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
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Session list refresh while the tab shows; the rail dot needs it while hidden too.
const LIST_VISIBLE: Duration = Duration::from_millis(1000);
const LIST_HIDDEN: Duration = Duration::from_millis(2500);
/// Output refresh for the selected running session.
const DETAIL: Duration = Duration::from_millis(400);
/// Output kept per session in the view.
const MAX_VIEW_CHARS: usize = 400_000;

const SURFACE: &str = "/api/host/terminal/sessions";
const HOST: &str = "/terminal/sessions";

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub cwd: String,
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

/// The output the view holds for one session.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub chunks: Vec<Chunk>,
    pub next_seq: u64,
    /// Clear hides the chunks before this sequence number (the host keeps them).
    pub cleared_before: u64,
    /// The host dropped older output past its cap.
    pub truncated: bool,
    /// Fetched after the session ended: nothing more will come.
    pub complete: bool,
}

impl Transcript {
    /// Adds a fetch's chunks (those from `next_seq` on).
    fn merge(&mut self, detail: Detail) {
        if detail.truncated {
            self.truncated = true;
        }
        for chunk in detail.chunks {
            if chunk.seq >= self.next_seq {
                self.chunks.push(chunk);
            }
        }
        self.next_seq = self.next_seq.max(detail.next_seq);
        let mut chars: usize = self.chunks.iter().map(|c| c.text.len()).sum();
        while chars > MAX_VIEW_CHARS && self.chunks.len() > 1 {
            chars -= self.chunks.remove(0).text.len();
            self.truncated = true;
        }
        if !detail.summary.running {
            self.complete = true;
        }
    }

    fn visible(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.iter().filter(|c| c.seq >= self.cleared_before)
    }

    /// The shown output as plain text (ANSI codes removed), for copy.
    pub fn plain_text(&self) -> String {
        self.visible()
            .flat_map(|c| ansi_spans(&c.text))
            .map(|s| s.text)
            .collect()
    }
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
    list_slot: Slot<Result<Vec<SessionSummary>, String>>,
    detail_slot: Slot<(String, Result<Detail, String>)>,
    send_slot: Slot<Result<(), String>>,
    list_inflight: bool,
    detail_inflight: bool,
    listed_at: Option<Instant>,
    detailed_at: Option<Instant>,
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
        if let Some(res) = self.list_slot.lock().ok().and_then(|mut g| g.take()) {
            self.list_inflight = false;
            match res {
                Ok(list) => {
                    self.sessions = list;
                    self.error = None;
                    self.reselect();
                }
                Err(e) => {
                    // Without a project there are no sessions to show.
                    self.sessions.clear();
                    self.error = Some(e);
                }
            }
        }
        if let Some((id, res)) = self.detail_slot.lock().ok().and_then(|mut g| g.take()) {
            self.detail_inflight = false;
            match res {
                Ok(detail) => {
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
                        *s = detail.summary.clone();
                    }
                    self.transcripts.entry(id).or_default().merge(detail);
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(Err(e)) = self.send_slot.lock().ok().and_then(|mut g| g.take()) {
            self.error = Some(e);
        }

        let list_every = if visible { LIST_VISIBLE } else { LIST_HIDDEN };
        if !self.list_inflight && self.listed_at.is_none_or(|t| t.elapsed() >= list_every) {
            self.list_inflight = true;
            self.listed_at = Some(Instant::now());
            spawn(ctx, &self.list_slot, || {
                get("").and_then(|v| {
                    serde_json::from_value(v.get("sessions").cloned().unwrap_or(json!([])))
                        .map_err(|e| e.to_string())
                })
            });
        }
        ctx.request_repaint_after(list_every);

        if !visible {
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        let done = self.transcripts.get(&id).is_some_and(|t| t.complete);
        if done || self.detail_inflight || self.detailed_at.is_some_and(|t| t.elapsed() < DETAIL) {
            if !done {
                ctx.request_repaint_after(DETAIL);
            }
            return;
        }
        self.detail_inflight = true;
        self.detailed_at = Some(Instant::now());
        let since = self.transcripts.get(&id).map_or(0, |t| t.next_seq);
        spawn(ctx, &self.detail_slot, move || {
            let res = get(&format!("/{id}?since={since}"))
                .and_then(|v| serde_json::from_value::<Detail>(v).map_err(|e| e.to_string()));
            (id, res)
        });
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
    fn send(&mut self, ctx: &egui::Context, text: Option<&str>) {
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
            post(&format!("/{id}/input"), json!({ "input": input }))
        });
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

/// A run of text with one style.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub text: String,
    pub color: Option<Color32>,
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

/// Splits `text` into styled spans from its SGR color codes, dropping every other escape
/// sequence and carriage-return overwrites' control bytes.
pub fn ansi_spans(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut cur = Span {
        text: String::new(),
        color: None,
        bold: false,
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            if c == '\r' && chars.peek() != Some(&'\n') {
                continue;
            }
            if c.is_control() && c != '\n' && c != '\t' {
                continue;
            }
            cur.text.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                let mut fin = None;
                for p in chars.by_ref() {
                    if ('@'..='~').contains(&p) {
                        fin = Some(p);
                        break;
                    }
                    params.push(p);
                }
                if fin != Some('m') {
                    continue;
                }
                let (mut color, mut bold) = (cur.color, cur.bold);
                let codes: Vec<u32> = params.split(';').map(|s| s.parse().unwrap_or(0)).collect();
                for code in codes {
                    match code {
                        0 => (color, bold) = (None, false),
                        1 => bold = true,
                        22 => bold = false,
                        39 => color = None,
                        c => {
                            if let Some(col) = ansi_color(c) {
                                color = Some(col);
                            }
                        }
                    }
                }
                if (color, bold) != (cur.color, cur.bold) {
                    let next = Span {
                        text: String::new(),
                        color,
                        bold,
                    };
                    let done = std::mem::replace(&mut cur, next);
                    if !done.text.is_empty() {
                        spans.push(done);
                    }
                }
            }
            // OSC: up to BEL or ST.
            Some(']') => {
                while let Some(p) = chars.next() {
                    if p == '\u{7}' || (p == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if !cur.text.is_empty() {
        spans.push(cur);
    }
    spans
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

/// Case-insensitive match ranges of `needle` in `hay` (byte offsets into `hay`).
pub fn find_ranges(hay: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let lower_hay = hay.to_lowercase();
    let lower_needle = needle.to_lowercase();
    // Lower-casing can change byte lengths; only match where it did not.
    if lower_hay.len() != hay.len() {
        return Vec::new();
    }
    lower_hay
        .match_indices(&lower_needle)
        .map(|(i, m)| i..i + m.len())
        .collect()
}

/// The output as one layout job: stderr in rose, input muted, ANSI colors kept, find
/// matches highlighted. Returns the job and the match count.
fn output_job(t: &Tokens, transcript: &Transcript, find: &str) -> (LayoutJob, usize) {
    let font = FontId::monospace(12.0);
    let mut job = LayoutJob::default();
    let mut matches = 0;
    for chunk in transcript.visible() {
        let base = match chunk.stream.as_str() {
            "stderr" => palette::ROSE_TEXT,
            "input" => palette::TEXT_MUTED,
            _ => palette::CODE_TEXT,
        };
        for span in ansi_spans(&chunk.text) {
            let color = span.color.unwrap_or(base);
            let color = if span.bold {
                color.gamma_multiply(1.15)
            } else {
                color
            };
            let ranges = find_ranges(&span.text, find);
            matches += ranges.len();
            let mut at = 0;
            for r in ranges
                .iter()
                .cloned()
                .chain(std::iter::once(span.text.len()..span.text.len()))
            {
                if r.start > at {
                    job.append(
                        &span.text[at..r.start],
                        0.0,
                        TextFormat::simple(font.clone(), color),
                    );
                }
                if r.end > r.start {
                    let mut fmt = TextFormat::simple(font.clone(), t.ink);
                    fmt.background = palette::AMBER_TINT_HI;
                    job.append(&span.text[r.clone()], 0.0, fmt);
                }
                at = r.end;
            }
        }
    }
    (job, matches)
}

/// Paints a status dot.
fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 14.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.2, color);
}

/// A session's sub-tab label: the command, shortened.
fn tab_label(s: &SessionSummary) -> String {
    let cmd = s.command.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = cmd.chars().take(22).collect();
    if cmd.chars().count() > 22 {
        format!("{short}\u{2026}")
    } else {
        short
    }
}

pub fn show(ui: &mut Ui, t: &Tokens, state: &mut TerminalTabState) {
    if state.sessions.is_empty() {
        ui.add_space(6.0);
        ui.label(
            RichText::new("No terminal sessions yet.")
                .size(13.0)
                .color(t.ink),
        );
        ui.add_space(4.0);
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
        return;
    }

    // Sub-tabs, newest first.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        let mut pick = None;
        for s in state.sessions.iter().rev() {
            let selected = state.selected.as_deref() == Some(s.id.as_str());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                dot(ui, s.status().color());
                let resp = widgets::themed_selectable(ui, t, selected, &tab_label(s), false)
                    .on_hover_text(format!("{}\n{}", s.command, s.status().label()));
                if resp.clicked() {
                    pick = Some(s.id.clone());
                }
            });
        }
        if let Some(id) = pick {
            state.select(&id);
        }
    });
    ui.add_space(8.0);

    let Some(session) = state.selected_session().cloned() else {
        return;
    };
    let status = session.status();
    let ctx = ui.ctx().clone();

    // Header: status, command, and the session's actions.
    ui.horizontal(|ui| {
        dot(ui, status.color());
        ui.label(
            RichText::new(status.label())
                .size(12.0)
                .color(status.color()),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if session.running
                && widgets::themed_button(ui, t, "Stop", ButtonVariant::Danger, true)
                    .on_hover_text("Stop the command and everything it started")
                    .clicked()
            {
                state.stop(&ctx);
            }
            if widgets::themed_ghost_button(ui, t, "Clear", true)
                .on_hover_text("Clear this view (the session keeps its output)")
                .clicked()
            {
                let tr = state.transcripts.entry(session.id.clone()).or_default();
                tr.cleared_before = tr.next_seq;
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
        });
    });
    ui.label(
        RichText::new(format!("$ {}", session.command))
            .font(FontId::monospace(11.5))
            .color(t.muted),
    )
    .on_hover_text(&session.cwd);

    let hovered = ui.ui_contains_pointer();
    if hovered && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
        state.find_open = true;
    }
    let transcript = state
        .transcripts
        .get(&session.id)
        .cloned()
        .unwrap_or_default();
    let find = if state.find_open {
        state.find.as_str()
    } else {
        ""
    };
    let (job, matches) = output_job(t, &transcript, find);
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

    // Output, pinned to the bottom while new output arrives.
    let input_h = if session.running { 74.0 } else { 0.0 };
    let out_h = (ui.available_height() - input_h).max(80.0);
    egui::Frame::NONE
        .fill(palette::INSET_BG)
        .corner_radius(palette::R_CTRL)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::both()
                .id_salt(("terminal_output", &session.id))
                .max_height(out_h - 12.0)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    if transcript.truncated {
                        ui.label(
                            RichText::new("Older output was dropped.")
                                .size(11.0)
                                .color(t.muted),
                        );
                    }
                    if transcript.visible().next().is_none() {
                        ui.label(RichText::new("No output yet.").size(12.0).color(t.muted));
                    } else {
                        ui.add(egui::Label::new(job).selectable(true).extend());
                    }
                });
        });

    if !session.running {
        return;
    }
    ui.add_space(8.0);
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
    ui.add_space(4.0);
    let mut send: Option<Option<&'static str>> = None;
    ui.horizontal(|ui| {
        let hide = state.hide_input || secret;
        let w = (ui.available_width() - 70.0).max(120.0);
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
        if widgets::themed_button(ui, t, "Send", ButtonVariant::Primary, true)
            .on_hover_cursor(CursorIcon::PointingHand)
            .clicked()
        {
            send = Some(None);
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        for (label, input) in session
            .prompt
            .as_deref()
            .map(quick_choices)
            .unwrap_or_default()
        {
            if widgets::themed_secondary_button(ui, t, label, true).clicked() {
                send = Some(Some(input));
            }
        }
        if widgets::themed_secondary_button(ui, t, "Enter", true)
            .on_hover_text("Send an empty line")
            .clicked()
        {
            send = Some(Some(""));
        }
        if !secret {
            widgets::themed_checkbox(ui, t, &mut state.hide_input, "Hide input");
        }
    });
    if let Some(text) = send {
        state.send(&ctx, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn ansi_colors_become_spans_and_other_escapes_vanish() {
        let spans = ansi_spans("ok \u{1b}[31merr\u{1b}[0m done\u{1b}[2K\r\n");
        assert_eq!(
            spans,
            vec![
                Span {
                    text: "ok ".into(),
                    color: None,
                    bold: false
                },
                Span {
                    text: "err".into(),
                    color: Some(palette::ROSE_TEXT),
                    bold: false
                },
                Span {
                    text: " done\n".into(),
                    color: None,
                    bold: false
                },
            ]
        );
        let plain: String = ansi_spans("\u{1b}]0;title\u{7}a\u{1b}[1;32mb\u{1b}[22mc\rd")
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert_eq!(plain, "abcd");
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
                        show(ui, &t, state);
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
            state.transcripts.insert(
                "t2".into(),
                Transcript {
                    chunks: vec![Chunk {
                        seq: 0,
                        stream: "stdout".into(),
                        text: "\u{1b}[32mloading key\u{1b}[0m\nEnter passphrase:".into(),
                    }],
                    next_seq: 1,
                    ..Default::default()
                },
            );
            let texts = texts_at(width, &mut state);
            let has = |want: &str| texts.iter().any(|(s, _)| s.contains(want));
            for want in [
                "cargo build",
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

    #[test]
    fn find_is_case_insensitive() {
        assert_eq!(find_ranges("Error: error", "ERROR"), vec![0..5, 7..12]);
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
        tr.merge(detail(vec![chunk(0, "a"), chunk(1, "b")], 2, true));
        // A refetch that overlaps adds only what is new.
        tr.merge(detail(vec![chunk(1, "b"), chunk(2, "c")], 3, true));
        assert_eq!(tr.plain_text(), "abc");
        tr.cleared_before = tr.next_seq;
        tr.merge(detail(vec![chunk(3, "d")], 4, false));
        assert_eq!(tr.plain_text(), "d");
        assert!(tr.complete);
    }
}
