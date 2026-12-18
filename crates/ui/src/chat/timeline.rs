// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Per-turn thinking disclosure and two-level tool-call timeline driven strictly from
//! host `ChatMessage.thinking` and `ChatMessage.tool_steps` (never `BusState.logs`).

use super::client::{ChatMessage, ChatToolStep};
use super::palette;
use super::reveal::RevealTracker;
use super::stream::markdown::{self, DeepLinkToken};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Pos2, Rect, RichText,
    Sense, Ui, Vec2,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

const DETAIL_BG: Color32 = palette::INSET_BG;
const ROW_BG: Color32 = palette::SURFACE_1;
/// Shared height for every collapsible summary row (thought rounds and the tool-call group).
pub const SUMMARY_ROW_H: f32 = 33.0;
/// Shared horizontal inset inside summary rows.
const SUMMARY_PAD_X: f32 = 12.0;
/// Width a link chip adds around its label (inner margin, item spacing).
const CHIP_CHROME_W: f32 = 16.0;

/// A tool call's full output, fetched once from `GET /chat/tool_output?id=` (#982).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FullOutput {
    Loading,
    Text(String),
    Failed(String),
}

/// Full outputs the chat has asked for, by output id, kept in the egui context for one
/// project on one host process (`scope`); `pending` are the ids to fetch next (the chat
/// page starts the fetches).
#[derive(Debug, Default)]
pub struct FullOutputs {
    pub entries: HashMap<String, FullOutput>,
    pub pending: Vec<String>,
    /// The project and host process the entries came from (#1001).
    pub scope: String,
}

/// Keeps the full-output store for `project` on the host process `host_epoch`: another
/// project or a restarted host empties it, so no output is shown for a call it is not.
pub fn scope_full_outputs(ctx: &egui::Context, project: &str, host_epoch: &str) {
    let scope = format!("{project}\u{0}{host_epoch}");
    let store = full_outputs(ctx);
    let Ok(mut g) = store.lock() else {
        return;
    };
    if g.scope != scope {
        g.entries.clear();
        g.pending.clear();
        g.scope = scope;
    }
}

pub type FullOutputStore = std::sync::Arc<std::sync::Mutex<FullOutputs>>;

/// The context's full-output store.
pub fn full_outputs(ctx: &egui::Context) -> FullOutputStore {
    ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<FullOutputStore>(egui::Id::new("chat_full_outputs"))
            .clone()
    })
}

/// Asks for output `id` once (again after a failure).
fn request_full_output(ctx: &egui::Context, id: &str) {
    let store = full_outputs(ctx);
    let Ok(mut g) = store.lock() else {
        return;
    };
    if matches!(
        g.entries.get(id),
        Some(FullOutput::Loading | FullOutput::Text(_))
    ) {
        return;
    }
    g.entries.insert(id.to_string(), FullOutput::Loading);
    g.pending.push(id.to_string());
}

/// An output id as the host makes them (`out-<boot>-<n>`), so it is safe in a query string.
pub fn valid_output_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
}

/// What a tool-call row's right-click menu can do (#270).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRowAction {
    CopyCall,
    CopyArgs,
    CopyOutput,
    RevealInConsole,
    InspectAddress,
    CopyOpId,
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.trim().is_empty())
}

/// The row menu, `None` for a separator. Only actions the step can serve are listed, so the
/// menu reaches what the row's chips leave out when the row is too narrow for them.
fn tool_row_menu_rows(step: &ChatToolStep) -> Vec<Option<(&'static str, ToolRowAction)>> {
    let mut rows = vec![Some(("Copy call", ToolRowAction::CopyCall))];
    if non_empty(step.args_preview.as_deref()).is_some() {
        rows.push(Some(("Copy args", ToolRowAction::CopyArgs)));
    }
    if non_empty(step.output_preview.as_deref()).is_some() {
        rows.push(Some(("Copy output", ToolRowAction::CopyOutput)));
    }
    let op_id = non_empty(step.op_id.as_deref()).is_some();
    let addr = extract_step_addr(step).is_some();
    if op_id || addr {
        rows.push(None);
    }
    if op_id {
        rows.push(Some(("Reveal in Console", ToolRowAction::RevealInConsole)));
    }
    if addr {
        rows.push(Some(("Inspect address", ToolRowAction::InspectAddress)));
    }
    if op_id {
        rows.push(Some(("Copy op id", ToolRowAction::CopyOpId)));
    }
    rows
}

/// Clipboard text for a copy action, as the expanded row shows it (unwrapped JSON, hex
/// addresses). A call is the tool name with its args, then its output.
fn tool_row_copy_text(step: &ChatToolStep, tool: &str, action: ToolRowAction) -> Option<String> {
    let args = non_empty(step.args_preview.as_deref()).map(format_preview);
    let output = non_empty(step.output_preview.as_deref()).map(format_preview);
    match action {
        ToolRowAction::CopyArgs => args,
        ToolRowAction::CopyOutput => output,
        ToolRowAction::CopyOpId => non_empty(step.op_id.as_deref()).map(str::to_string),
        ToolRowAction::CopyCall => {
            let mut call = match args {
                Some(a) => format!("{tool} {a}"),
                None => tool.to_string(),
            };
            if let Some(o) = output {
                call.push_str("\noutput:\n");
                call.push_str(&o);
            }
            Some(call)
        }
        ToolRowAction::RevealInConsole | ToolRowAction::InspectAddress => None,
    }
}

/// Icon-only copy button that shows a check for a moment after copying. Only the button
/// copied from last flashes: one shared slot holds (button id, time).
fn copy_icon_button(ui: &mut Ui, id: egui::Id, tip: &str, text: impl FnOnce() -> String) {
    let slot = egui::Id::new("tool_detail_copy_last");
    let now = ui.input(|i| i.time);
    let last = ui.data(|d| d.get_temp::<(egui::Id, f64)>(slot));
    let flashing = last.is_some_and(|(who, at)| who == id && now - at < 1.2);
    let (icon, color, tip) = if flashing {
        (palette::GlyphIcon::Check, palette::GREEN_TEXT, "Copied")
    } else {
        (palette::GlyphIcon::Copy, palette::TEXT_MUTED, tip)
    };
    if palette::ghost_icon_button(ui, icon, color, tip).clicked() {
        ui.ctx().copy_text(text());
        ui.data_mut(|d| d.insert_temp(slot, (id, now)));
    }
    if flashing {
        ui.ctx().request_repaint_after(Duration::from_millis(200));
    }
}

/// One-line summary of the message's tool calls, or `None` when there are none.
pub fn summary_line(msg: &ChatMessage) -> Option<String> {
    let n = msg.tool_steps.len();
    if n == 0 {
        return None;
    }
    let total_ms: u64 = msg.tool_steps.iter().filter_map(|s| s.duration_ms).sum();
    let noun = if n == 1 { "tool call" } else { "tool calls" };
    Some(if total_ms > 0 {
        format!("{n} {noun} ({total_ms} ms)")
    } else {
        format!("{n} {noun}")
    })
}

/// Formats the thinking disclosure header label for either a live `WaitingModel` timer
/// or completed `ThinkingSegment`s.
pub fn thinking_label(msg: &ChatMessage, waiting_elapsed: Option<Duration>) -> Option<String> {
    if let Some(elapsed) = waiting_elapsed {
        let secs = elapsed.as_secs_f32();
        return Some(if secs >= 1.0 {
            format!("Thinking {:.1}s", secs)
        } else {
            "Thinking...".to_string()
        });
    }
    if msg.thinking.is_empty() {
        return None;
    }
    let total_ms: u64 = msg.thinking.iter().filter_map(|s| s.duration_ms).sum();
    if total_ms > 0 {
        Some(format!("Thought {:.1}s", total_ms as f32 / 1000.0))
    } else if msg.thinking.len() == 1 {
        Some("Thought".to_string())
    } else {
        Some(format!("Thought ({} steps)", msg.thinking.len()))
    }
}

/// Concise human-readable argument preview for a tool row (`.tool-arg`), formatting common
/// JSON payloads cleanly (`path :start-end`, `command`, `package`) while falling back to
/// `step_inline_text`.
pub fn step_display_arg(step: &ChatToolStep) -> Option<String> {
    if let Some(summary) = step.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(summary.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    if let Some(raw) = step
        .args_preview
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
            if let Some(obj) = v.as_object() {
                if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
                    return Some(cmd.split_whitespace().collect::<Vec<_>>().join(" "));
                }
                if let Some(path) = obj.get("path").and_then(Value::as_str) {
                    if let Some(start) = obj.get("start_line").and_then(Value::as_u64) {
                        let end = obj
                            .get("max_lines")
                            .and_then(Value::as_u64)
                            .map(|n| start.saturating_add(n.saturating_sub(1)));
                        return Some(match end {
                            Some(e) => format!("{path} :{start}–{e}"),
                            None => format!("{path} :{start}"),
                        });
                    }
                    if let (Some(old_s), Some(new_s)) = (
                        obj.get("old_string").and_then(Value::as_str),
                        obj.get("new_string").and_then(Value::as_str),
                    ) {
                        let del = old_s.lines().count();
                        let add = new_s.lines().count();
                        return Some(format!("{path} (+{add} -{del})"));
                    }
                    return Some(path.to_string());
                }
                if let Some(pkg) = obj.get("package").and_then(Value::as_str) {
                    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("test");
                    return Some(match obj.get("filter").and_then(Value::as_str) {
                        Some(flt) => format!("cargo {kind} -p {pkg} -- {flt}"),
                        None => format!("cargo {kind} -p {pkg}"),
                    });
                }
            }
        }
    }
    step_inline_text(step)
}

/// One-line inline text for a tool row: the host summary when present, else the args preview
/// flattened to a single line.
pub fn step_inline_text(step: &ChatToolStep) -> Option<String> {
    let src = step
        .summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            step.args_preview
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(format_preview)
        })?;
    Some(src.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Readable form of a host args / output preview. JSON is re-serialized compactly with
/// integer `addr` / `address` values shown as `0x...`, and a raw MCP result envelope
/// (`{"content":[{"text":...}]}`) is unwrapped to its text. Anything else (including a
/// preview the host cut mid-JSON) is returned unchanged.
pub fn format_preview(raw: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(raw.trim()) else {
        return raw.to_string();
    };
    if let Some(text) = mcp_envelope_text(&v) {
        return match serde_json::from_str::<Value>(text.trim()) {
            Ok(mut inner) if inner.is_object() || inner.is_array() => {
                hexify_addrs(&mut inner);
                inner.to_string()
            }
            _ => text,
        };
    }
    hexify_addrs(&mut v);
    v.to_string()
}

fn mcp_envelope_text(v: &Value) -> Option<String> {
    let parts: Vec<&str> = v
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn hexify_addrs(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                match (k.as_str(), val.as_u64()) {
                    ("addr" | "address", Some(n)) => *val = Value::String(format!("0x{n:x}")),
                    _ => hexify_addrs(val),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(hexify_addrs),
        _ => {}
    }
}

/// Status shown for a step. A step the host left `running` / `gated` on a message that has
/// already ended (stopped, final, error) is shown as `stopped`.
pub fn step_display_status<'a>(msg: &ChatMessage, step: &'a ChatToolStep) -> &'a str {
    let status = step.status.as_deref().unwrap_or("ok");
    let ended = msg.status.is_some() && !msg.is_placeholder();
    if ended && matches!(status, "running" | "gated") {
        "stopped"
    } else {
        status
    }
}

/// Extracts the first address from a tool step's summary, args preview, or output preview:
/// `0x...` text (4..=16 hex digits) or a decimal JSON `"addr"` / `"address"` value.
pub fn extract_step_addr(step: &ChatToolStep) -> Option<(String, u64)> {
    for src in [
        step.summary.as_deref(),
        step.args_preview.as_deref(),
        step.output_preview.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(found) = find_first_hex_addr(src).or_else(|| find_json_decimal_addr(src)) {
            return Some(found);
        }
    }
    None
}

/// First `"addr": <u64>` or `"address": <u64>` in `s` (the host sends JSON integers).
fn find_json_decimal_addr(s: &str) -> Option<(String, u64)> {
    for key in ["\"addr\"", "\"address\""] {
        let mut rest = s;
        while let Some(pos) = rest.find(key) {
            let after = rest[pos + key.len()..].trim_start();
            if let Some(value) = after.strip_prefix(':') {
                let digits: String = value
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(n) = digits.parse::<u64>() {
                    if n > 0 {
                        return Some((format!("0x{n:x}"), n));
                    }
                }
            }
            rest = &rest[pos + key.len()..];
        }
    }
    None
}

fn find_first_hex_addr(s: &str) -> Option<(String, u64)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let hex_len = bytes[i + 2..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            if (4..=16).contains(&hex_len) {
                let raw = &s[i..i + 2 + hex_len];
                if let Ok(addr) = u64::from_str_radix(&raw[2..], 16) {
                    return Some((raw.to_string(), addr));
                }
            }
        }
        i += 1;
    }
    None
}

#[allow(dead_code)]
pub fn show(ui: &mut Ui, t: &Tokens, msg: &ChatMessage) {
    if let Some(line) = summary_line(msg) {
        ui.label(RichText::new(line).color(t.muted).size(12.0));
    }
}

/// Renders the inline `▶ Thought 2.1s` header chip next to the model tag.
/// Returns `true` when the user clicks to open the full Thinking Trace modal.
pub fn render_thought_button(
    ui: &mut Ui,
    _msg_key: &str,
    msg: &ChatMessage,
    waiting_elapsed: Option<Duration>,
    _expanded_thinking: &mut HashSet<String>,
) -> bool {
    let Some(label) = thinking_label(msg, waiting_elapsed) else {
        return false;
    };
    let waiting = waiting_elapsed.is_some();
    let (bg, bg_hover, fg, fg_hover) = if waiting {
        (
            palette::VIOLET_TINT,
            palette::VIOLET_TINT_HI,
            palette::VIOLET_TEXT,
            palette::VIOLET_TEXT,
        )
    } else {
        (
            Color32::TRANSPARENT,
            palette::VIOLET_TINT,
            palette::TEXT_MUTED,
            palette::VIOLET_TEXT,
        )
    };
    let resp = palette::flat_icon_pill_button(
        ui,
        Some(palette::GlyphIcon::TriRight),
        &label,
        FontId::proportional(11.5),
        bg,
        bg_hover,
        fg,
        fg_hover,
        Vec2::new(7.0, 2.0),
        palette::R_CHIP,
    )
    .on_hover_text("Open full thinking trace");
    resp.clicked() && !msg.thinking.is_empty()
}

/// One model reasoning/explanation step in the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundExplanationItem {
    pub round: u32,
    pub title: String,
    pub word_count: usize,
    pub text: String,
    pub duration_ms: Option<u64>,
    pub is_thinking: bool,
}

/// Deterministic reveal key for round explanation `idx` of message `msg_key`.
pub fn round_reveal_key(msg_key: &str, idx: usize) -> String {
    format!("{msg_key}:round:{idx}")
}

const MAX_REASONING_TITLE_CHARS: usize = 72;

/// Derives a concise, user-scannable title for a reasoning/explanation block without exposing
/// internal execution round numbers (`Round 1`, `Round 2`, ...).
///
/// Priority order:
/// 1. Explicit semantic heading (`# ...` or standalone/lead-in `**...**`) in the reasoning text.
/// 2. First meaningful topic/sentence after stripping generic filler openers
///    (e.g. `"Okay, here's my take..."`).
/// 3. Concise summary of the tools/files invoked in that step.
/// 4. Clean fallback (`"Reasoning"`).
pub fn derive_reasoning_title(text: &str, round_tools: &[&ChatToolStep]) -> String {
    if let Some(heading) = extract_explicit_heading(text) {
        return truncate_title_words(&heading, MAX_REASONING_TITLE_CHARS);
    }
    if let Some(topic) = extract_first_meaningful_topic(text) {
        return truncate_title_words(&topic, MAX_REASONING_TITLE_CHARS);
    }
    if let Some(tool_sum) = summarize_round_tools(round_tools) {
        return truncate_title_words(&tool_sum, MAX_REASONING_TITLE_CHARS);
    }
    "Reasoning".to_string()
}

/// Convenience helper for deriving a reasoning title for a `ThinkingSegment` using matching
/// `tool_steps` from the same message.
pub fn derive_reasoning_title_for_round(
    round: u32,
    text: &str,
    tool_steps: &[ChatToolStep],
) -> String {
    let tools: Vec<&ChatToolStep> = if round > 0 {
        tool_steps
            .iter()
            .filter(|s| s.round == Some(round))
            .collect()
    } else {
        Vec::new()
    };
    derive_reasoning_title(text, &tools)
}

fn format_word_count(words: usize) -> Option<String> {
    match words {
        0 => None,
        1 => Some("1 word".to_string()),
        n => Some(format!("{n} words")),
    }
}

fn clean_inline_markdown_for_title(raw: &str) -> String {
    let stripped = markdown::plain_snippet(raw);
    stripped
        .trim()
        .trim_end_matches([':', '—', '–', '-'])
        .trim()
        .to_string()
}

fn extract_explicit_heading(text: &str) -> Option<String> {
    let mut inspected = 0usize;
    let mut in_fence = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        inspected += 1;
        if inspected > 3 {
            break;
        }

        // 1. Markdown ATX heading: `# Title`, `## Initial Success & a Quick Fix`, etc.
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        if (1..=4).contains(&hashes) {
            if let Some(rest) = line[hashes..].strip_prefix(' ') {
                let cleaned = clean_inline_markdown_for_title(rest);
                if cleaned.chars().count() >= 3 {
                    return Some(cleaned);
                }
            }
        }

        // 2. Standalone bold heading line: `**Initial Success & a Quick Fix**` (optional `:`).
        if let Some(rest) = line.strip_prefix("**") {
            let trimmed_end = rest.trim_end_matches([':', ' ']);
            if let Some(inner) = trimmed_end.strip_suffix("**") {
                if !inner.contains("**") {
                    let cleaned = clean_inline_markdown_for_title(inner);
                    if cleaned.chars().count() >= 3 && cleaned.chars().count() <= 96 {
                        return Some(cleaned);
                    }
                }
            }
            // Lead-in bold title on first line: `**Fixing top-bar test**: ...` or `**Title** — ...`
            if inspected == 1 {
                if let Some(end) = rest.find("**") {
                    let inner = &rest[..end];
                    let after = rest[end + 2..].trim_start();
                    let title_sep = after.starts_with(':')
                        || after.starts_with("—")
                        || after.starts_with("–")
                        || after.starts_with(" - ");
                    if title_sep && !inner.is_empty() && inner.chars().count() <= 80 {
                        let cleaned = clean_inline_markdown_for_title(inner);
                        if cleaned.chars().count() >= 3 {
                            return Some(cleaned);
                        }
                    }
                }
            }
        }
    }
    None
}

fn extract_first_meaningful_topic(text: &str) -> Option<String> {
    let mut in_fence = false;
    let mut prose_lines = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        // Skip horizontal rules
        if line.len() >= 3 && line.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
            continue;
        }
        let cleaned = line
            .trim_start_matches(['>', '-', '*', '•'])
            .trim()
            .to_string();
        if !cleaned.is_empty() {
            prose_lines.push(markdown::plain_snippet(&cleaned));
        }
        if prose_lines.len() >= 6 {
            break;
        }
    }

    for line in prose_lines {
        for sentence in split_sentences_preserving_paths(&line) {
            if let Some(topic) = strip_filler_openers(sentence) {
                if is_meaningful_topic(&topic) {
                    return Some(capitalize_prose_opener(&topic));
                }
            }
        }
    }
    None
}

/// Splits `s` into sentence-like segments without breaking inside file extensions (`chat/mod.rs`),
/// version numbers (`1.2`), or abbreviations (`e.g.`).
fn split_sentences_preserving_paths(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'.' | b'!' | b'?') {
            let at_end = i + 1 == bytes.len();
            let next_space = i + 1 < bytes.len() && bytes[i + 1].is_ascii_whitespace();
            let prev_ok = i > start && !bytes[i - 1].is_ascii_whitespace();
            // Do not split on ellipsis (`...`) or common abbreviations (`e.g.`, `i.e.`, `etc.`).
            let is_ellipsis = b == b'.'
                && ((i + 1 < bytes.len() && bytes[i + 1] == b'.')
                    || (i > 0 && bytes[i - 1] == b'.'));
            let prefix_lower = s[start..=i].to_ascii_lowercase();
            let is_abbrev = prefix_lower.ends_with("e.g.")
                || prefix_lower.ends_with("i.e.")
                || prefix_lower.ends_with("etc.")
                || prefix_lower.ends_with("vs.");
            if (at_end || next_space) && prev_ok && !is_ellipsis && !is_abbrev {
                let seg = s[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                start = i;
                continue;
            }
        }
        let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn strip_filler_openers(sentence: &str) -> Option<String> {
    const FILLER_PHRASES: &[&str] = &[
        "here's my take",
        "here is my take",
        "here's what i think",
        "here is what i think",
        "here's the plan",
        "here is the plan",
        "here's what happened",
        "here is what happened",
        "let's see",
        "let me see",
        "let me think",
        "let's think",
        "i see",
        "i think",
        "it looks like",
        "it seems like",
        "it seems",
        "looks like",
        "all right",
        "alright",
        "okay",
        "ok",
        "well",
        "hmm",
        "hm",
        "aha",
        "ah",
        "oh",
        "great",
        "nice",
        "good",
        "right",
        "sure",
        "actually",
        "wait",
        "so",
        "now",
        "first",
        "next",
        "then",
    ];
    const INTENT_LEADS: &[&str] = &[
        "i'm going to ",
        "i am going to ",
        "i'll ",
        "i will ",
        "i need to ",
        "i should ",
        "we need to ",
        "we should ",
        "let's ",
        "let me ",
    ];

    let mut cur = sentence.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        let mut stripped = false;
        for phrase in FILLER_PHRASES {
            if let Some(rest) = lower.strip_prefix(phrase) {
                let boundary = rest.is_empty()
                    || rest.starts_with([',', '.', '!', ':', ';', '-', '—', '–', ' ']);
                if boundary {
                    let after = cur[phrase.len()..]
                        .trim_start_matches([' ', ',', '.', '!', ':', ';', '-', '—', '–']);
                    cur = after;
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }

    let lower = cur.to_ascii_lowercase();
    for lead in INTENT_LEADS {
        if lower.starts_with(lead) {
            let candidate = cur[lead.len()..].trim();
            if candidate.split_whitespace().count() >= 2 {
                cur = candidate;
                break;
            }
        }
    }

    let cleaned = cur.trim_end_matches(['.', ':', ',', ';', '—', '–', ' ']);
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn is_meaningful_topic(s: &str) -> bool {
    let words = s.split_whitespace().count();
    s.chars().count() >= 4 && (words >= 2 || s.contains('/') || s.contains('.'))
}

fn capitalize_prose_opener(s: &str) -> String {
    let first_tok = s.split_whitespace().next().unwrap_or("");
    let looks_like_code = first_tok.contains('/')
        || first_tok.contains('_')
        || first_tok.contains('.')
        || first_tok.contains("::");
    if looks_like_code {
        return s.to_string();
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {
            let mut out = String::with_capacity(s.len());
            out.push(c.to_ascii_uppercase());
            out.push_str(chars.as_str());
            out
        }
        _ => s.to_string(),
    }
}

fn truncate_title_words(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    let trimmed = match prefix.rfind(' ') {
        Some(idx) if idx > max_chars / 2 => prefix[..idx].trim_end(),
        _ => prefix.trim_end(),
    };
    format!("{trimmed}…")
}

fn short_tool_path(path: &str) -> String {
    let norm = path.trim().replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    match parts.len() {
        0 => norm,
        1 => parts[0].to_string(),
        n => format!("{}/{}", parts[n - 2], parts[n - 1]),
    }
}

fn extract_step_path(step: &ChatToolStep) -> Option<String> {
    let raw = step.args_preview.as_deref()?;
    let v = serde_json::from_str::<Value>(raw.trim()).ok()?;
    v.as_object()?
        .get("path")
        .and_then(Value::as_str)
        .map(short_tool_path)
}

fn summarize_round_tools(steps: &[&ChatToolStep]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    let mut read_files = Vec::new();
    let mut edit_files = Vec::new();
    let mut other_names = Vec::new();
    let mut test_label: Option<String> = None;
    let mut term_cmd: Option<String> = None;

    for step in steps {
        match step.name.as_str() {
            "workspace_read" => {
                if let Some(p) = extract_step_path(step) {
                    if !read_files.contains(&p) {
                        read_files.push(p);
                    }
                }
            }
            "workspace_patch" | "workspace_write" => {
                if let Some(p) = extract_step_path(step) {
                    if !edit_files.contains(&p) {
                        edit_files.push(p);
                    }
                }
            }
            "exec_test" => {
                if test_label.is_none() {
                    test_label = step_display_arg(step)
                        .map(|a| format!("Running {a}"))
                        .or_else(|| Some("Running tests".to_string()));
                }
            }
            "exec_build" => {
                if !other_names.iter().any(|s| s == "Building project") {
                    other_names.push("Building project".to_string());
                }
            }
            "project" => {
                if !other_names
                    .iter()
                    .any(|s| s == "Projecting review revision")
                {
                    other_names.push("Projecting review revision".to_string());
                }
            }
            "terminal" => {
                if term_cmd.is_none() {
                    if let Some(arg) = step_display_arg(step) {
                        term_cmd = Some(format!("Running {arg}"));
                    }
                }
            }
            name if !name.is_empty() && !other_names.iter().any(|s| s == name) => {
                other_names.push(name.to_string());
            }
            _ => {}
        }
    }

    if !edit_files.is_empty() {
        return Some(format!("Editing {}", edit_files.join(", ")));
    }
    if let Some(lbl) = test_label {
        return Some(lbl);
    }
    if !read_files.is_empty() {
        return Some(format!("Inspecting {}", read_files.join(", ")));
    }
    if let Some(cmd) = term_cmd {
        return Some(cmd);
    }
    if !other_names.is_empty() {
        if other_names.len() == 1
            && (other_names[0].starts_with("Building") || other_names[0].starts_with("Projecting"))
        {
            return Some(other_names[0].clone());
        }
        return Some(format!("Using {}", other_names.join(", ")));
    }
    None
}

/// Collects per-round explanations in round order from `msg.round_explanations` and `msg.thinking`.
///
/// When both an explicit visible round explanation and a reasoning summary exist for the same
/// round number, the visible explanation is preferred inline while the full reasoning stays
/// inspectable in the `Thought` trace modal.
pub fn collect_round_explanations(msg: &ChatMessage) -> Vec<RoundExplanationItem> {
    let mut explicit_rounds: HashSet<u32> = HashSet::new();
    let mut out: Vec<(u32, usize, RoundExplanationItem)> = Vec::new();
    let mut order = 0usize;

    for seg in &msg.round_explanations {
        let trimmed = seg.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        explicit_rounds.insert(seg.round);
        let title = derive_reasoning_title_for_round(seg.round, trimmed, &msg.tool_steps);
        let word_count = trimmed.split_whitespace().count();
        out.push((
            seg.round,
            order,
            RoundExplanationItem {
                round: seg.round,
                title,
                word_count,
                text: trimmed.to_string(),
                duration_ms: seg.duration_ms,
                is_thinking: false,
            },
        ));
        order += 1;
    }

    for seg in &msg.thinking {
        let trimmed = seg.text.trim();
        if trimmed.is_empty() || explicit_rounds.contains(&seg.round) {
            continue;
        }
        let title = derive_reasoning_title_for_round(seg.round, trimmed, &msg.tool_steps);
        let word_count = trimmed.split_whitespace().count();
        out.push((
            seg.round,
            order,
            RoundExplanationItem {
                round: seg.round,
                title,
                word_count,
                text: trimmed.to_string(),
                duration_ms: seg.duration_ms,
                is_thinking: true,
            },
        ));
        order += 1;
    }

    out.sort_by_key(|(round, idx, _)| (*round, *idx));
    out.into_iter().map(|(_, _, item)| item).collect()
}

/// Tracks expand/collapse state for per-round explanations with automatic collapse on new round
/// arrival and on turn finalization, while respecting explicit manual toggles by the user.
/// Body height of the live (latest, still streaming) round card. Fixed so the transcript only
/// grows by one collapsed row per finished round instead of growing and snapping shut.
pub const LIVE_ROUND_BODY_H: f32 = 120.0;
/// Fade at the top of the live window when older lines have scrolled out of view.
const LIVE_ROUND_FADE_H: f32 = 22.0;

/// Renders `body` inside a fixed `LIVE_ROUND_BODY_H` window pinned to its newest content.
fn live_round_window(ui: &mut Ui, key: &str, body: &mut dyn FnMut(&mut Ui)) {
    let out = egui::ScrollArea::vertical()
        .id_salt(("live_round_window", key))
        .max_height(LIVE_ROUND_BODY_H)
        .min_scrolled_height(LIVE_ROUND_BODY_H)
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            body(ui);
        });
    if out.state.offset.y > 0.5 {
        paint_top_fade(ui.painter(), out.inner_rect, palette::INSET_BG);
    }
}

/// Vertical fade from `bg` (opaque) to transparent over the top `LIVE_ROUND_FADE_H` of `rect`.
fn paint_top_fade(painter: &egui::Painter, rect: Rect, bg: Color32) {
    use eframe::egui::epaint::{Mesh, Vertex, WHITE_UV};
    let h = LIVE_ROUND_FADE_H.min(rect.height());
    let clear = Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 0);
    let mut mesh = Mesh::default();
    for (pos, color) in [
        (rect.left_top(), bg),
        (rect.right_top(), bg),
        (Pos2::new(rect.right(), rect.top() + h), clear),
        (Pos2::new(rect.left(), rect.top() + h), clear),
    ] {
        mesh.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

#[derive(Debug, Clone, Default)]
pub struct RoundCollapseState {
    session_id: Option<String>,
    seen_counts: HashMap<String, usize>,
    seen_in_progress: HashMap<String, bool>,
    expanded: HashSet<String>,
    user_overrides: HashMap<String, bool>,
}

impl RoundCollapseState {
    pub fn sync_session(&mut self, session_id: &str) {
        if self.session_id.as_deref() != Some(session_id) {
            self.session_id = Some(session_id.to_string());
            self.seen_counts.clear();
            self.seen_in_progress.clear();
            self.expanded.clear();
            self.user_overrides.clear();
        }
    }

    /// Synchronizes collapse state for one assistant message and returns the index of the
    /// currently active latest round (if the turn is live and has at least one round).
    pub fn sync_message(
        &mut self,
        msg_key: &str,
        round_count: usize,
        turn_in_progress: bool,
        has_final_text: bool,
    ) -> Option<usize> {
        let prev_count = self.seen_counts.get(msg_key).copied();
        let prev_in_progress = self.seen_in_progress.get(msg_key).copied().unwrap_or(false);

        match prev_count {
            None => {
                // First observation: expand only the latest round if the turn is actively running;
                // historical/completed turns start with all intermediate rounds cleanly collapsed.
                if turn_in_progress && round_count > 0 {
                    let latest = round_reveal_key(msg_key, round_count - 1);
                    self.expanded.insert(latest);
                }
            }
            Some(old_count) => {
                if round_count > old_count {
                    // New round(s) arrived: auto-collapse all prior rounds unless manually pinned
                    // open by the user, and expand the newest live round so it reads cleanly.
                    let latest_idx = round_count - 1;
                    let mut pinned = false;
                    for i in 0..latest_idx {
                        let k = round_reveal_key(msg_key, i);
                        if self.user_overrides.get(&k).copied() != Some(true) {
                            self.expanded.remove(&k);
                        } else {
                            pinned = true;
                        }
                    }
                    let latest_k = round_reveal_key(msg_key, latest_idx);
                    self.user_overrides.remove(&latest_k);
                    // Accordion: a round the user opened stays the open one.
                    if turn_in_progress && !pinned {
                        self.expanded.insert(latest_k);
                    } else if has_final_text {
                        self.expanded.remove(&latest_k);
                    }
                } else if prev_in_progress && !turn_in_progress && has_final_text {
                    // Turn just finished with a final answer: collapse all intermediate rounds
                    // unless the user manually pinned one open.
                    for i in 0..round_count {
                        let k = round_reveal_key(msg_key, i);
                        if self.user_overrides.get(&k).copied() != Some(true) {
                            self.expanded.remove(&k);
                        }
                    }
                }
            }
        }

        self.seen_counts.insert(msg_key.to_string(), round_count);
        self.seen_in_progress
            .insert(msg_key.to_string(), turn_in_progress);

        (turn_in_progress && round_count > 0).then(|| round_count - 1)
    }

    pub fn is_expanded(&self, msg_key: &str, idx: usize) -> bool {
        let k = round_reveal_key(msg_key, idx);
        self.expanded.contains(&k)
    }

    /// Opens or closes one round. Accordion: opening a round closes the message's others.
    pub fn toggle(&mut self, msg_key: &str, idx: usize) {
        let k = round_reveal_key(msg_key, idx);
        let now_open = if self.expanded.contains(&k) {
            self.expanded.remove(&k);
            false
        } else {
            let prefix = round_reveal_key(msg_key, 0);
            let prefix = &prefix[..prefix.len() - 1];
            let siblings = |key: &String| key.starts_with(prefix) && *key != k;
            self.expanded.retain(|key| !siblings(key));
            self.user_overrides.retain(|key, _| !siblings(key));
            self.expanded.insert(k.clone());
            true
        };
        self.user_overrides.insert(k, now_open);
    }
}

#[derive(Default)]
pub struct RoundExplainOutput {
    pub copied_key: Option<String>,
    pub copied_toast: Option<String>,
    pub clicked_links: Vec<DeepLinkToken>,
    pub background_links: Vec<DeepLinkToken>,
}

/// Line between two rows of the round accordion: the page well showing through.
const ACCORDION_SEAM: Color32 = palette::WELL_BG;

/// Rounded corners for an accordion row: only the group's outer corners round.
fn accordion_corners(first: bool, last: bool) -> CornerRadius {
    let r = palette::R_CARD.nw;
    CornerRadius {
        nw: if first { r } else { 0 },
        ne: if first { r } else { 0 },
        sw: if last { r } else { 0 },
        se: if last { r } else { 0 },
    }
}

/// Renders per-round explanations with interactive word-chunk typing and auto-collapse of
/// previous rounds whenever a new round arrives.
#[allow(clippy::too_many_arguments)]
pub fn render_round_explanations(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    rounds: &[RoundExplanationItem],
    turn_in_progress: bool,
    force_expand_all: bool,
    collapse: &mut RoundCollapseState,
    reveal: &mut RevealTracker,
    reduce_motion: bool,
    expanded_code: &mut HashSet<String>,
    copied_feedback: Option<&(String, Instant)>,
    file_index: Option<&markdown::WorkspaceFileIndex>,
) -> RoundExplainOutput {
    let mut out = RoundExplainOutput::default();
    if rounds.is_empty() {
        return out;
    }

    // Accordion: one rounded group, rows split by hairline seams, at most one round open.
    let count = rounds.len();
    Frame::NONE
        .fill(ROW_BG)
        .corner_radius(palette::R_CARD)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            for (idx, item) in rounds.iter().enumerate() {
                if idx > 0 {
                    let (seam, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().rect_filled(seam, 0.0, ACCORDION_SEAM);
                }
                let corners = accordion_corners(idx == 0, idx + 1 == count);
                let rkey = round_reveal_key(msg_key, idx);
                let open = force_expand_all || collapse.is_expanded(msg_key, idx);
                let is_latest_live = turn_in_progress && idx + 1 == rounds.len();
                let dur_label = item
                    .duration_ms
                    .filter(|&ms| ms > 0)
                    .map(palette::format_compact_duration);
                let words_label = format_word_count(item.word_count);

                if !open {
                    // Compact collapsed summary row (`▶ <semantic title>  193 words          27.6s`).
                    let row_w = ui.available_width().max(80.0);
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, SUMMARY_ROW_H), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if ui.is_rect_visible(rect) {
                        let p = ui.painter();
                        if resp.hovered() {
                            p.rect_filled(rect, corners, palette::SURFACE_2);
                        }

                        let cy = rect.center().y;
                        let mut x = rect.left() + SUMMARY_PAD_X;
                        palette::paint_glyph_icon(
                            p,
                            Pos2::new(x + 4.0, cy),
                            palette::GlyphIcon::TriRight,
                            if resp.hovered() {
                                palette::VIOLET_TEXT
                            } else {
                                palette::TEXT_MUTED
                            },
                        );
                        x += 15.0;

                        // Right-aligned duration.
                        let mut right_x = rect.right() - SUMMARY_PAD_X;
                        if let Some(dur) = &dur_label {
                            let dg = p.layout_no_wrap(
                                dur.clone(),
                                FontId::monospace(10.8),
                                palette::TEXT_MUTED,
                            );
                            let dw = dg.size().x;
                            p.galley(
                                Pos2::new(right_x - dw, cy - dg.size().y * 0.5),
                                dg,
                                Color32::WHITE,
                            );
                            right_x -= dw + 10.0;
                        }

                        // Subtle muted word count placed right after the title when room allows.
                        let words_galley = words_label.as_ref().map(|w| {
                            p.layout_no_wrap(
                                w.clone(),
                                FontId::proportional(10.8),
                                palette::TEXT_MUTED,
                            )
                        });
                        let words_reserve =
                            words_galley.as_ref().map_or(0.0, |g| g.size().x + 10.0);

                        let avail = (right_x - x).max(0.0);
                        if avail > 24.0 {
                            let show_words = words_galley.is_some() && avail > words_reserve + 64.0;
                            let title_avail = if show_words {
                                (avail - words_reserve).max(40.0)
                            } else {
                                avail
                            };
                            let max_chars = ((title_avail / 6.3) as usize).max(8);
                            let title_txt = truncate_chars(&item.title, max_chars);
                            let tg = p.layout_no_wrap(
                                title_txt,
                                FontId::proportional(12.2),
                                if resp.hovered() {
                                    palette::TEXT_HEADING
                                } else {
                                    palette::TEXT_SECONDARY
                                },
                            );
                            let tw = tg.size().x.min(title_avail);
                            p.with_clip_rect(Rect::from_min_max(
                                Pos2::new(x, rect.top()),
                                Pos2::new((x + title_avail).min(right_x), rect.bottom()),
                            ))
                            .galley(
                                Pos2::new(x, cy - tg.size().y * 0.5),
                                tg,
                                Color32::WHITE,
                            );
                            x += tw + 8.0;

                            if show_words {
                                if let Some(wg) = words_galley {
                                    if x + wg.size().x <= right_x + 1.0 {
                                        p.galley(
                                            Pos2::new(x, cy - wg.size().y * 0.5),
                                            wg,
                                            Color32::WHITE,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if resp.clicked() {
                        collapse.toggle(msg_key, idx);
                    }
                    continue;
                }

                // Expanded step card: flat `SURFACE_1` container with clickable header + `INSET_BG`
                // recessed body showing the interactive word-chunk reveal.
                let slice = reveal.slice(&rkey, &item.text);
                let mut skip_clicked = false;
                let mut header_clicked = false;

                Frame::NONE.inner_margin(egui::Margin::ZERO).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // Header bar (`▼ [dot] <semantic title>  193 words  [Typing]   [Skip] 27.6s`)
                    let hdr_w = ui.available_width().max(80.0);
                    let (hdr_rect, hdr_resp) =
                        ui.allocate_exact_size(Vec2::new(hdr_w, SUMMARY_ROW_H), Sense::click());
                    if hdr_resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if hdr_resp.hovered() {
                        // The body sits under the header, so only the group's top corners round.
                        ui.painter().rect_filled(
                            hdr_rect,
                            CornerRadius {
                                sw: 0,
                                se: 0,
                                ..corners
                            },
                            palette::SURFACE_2,
                        );
                    }
                    if ui.is_rect_visible(hdr_rect) {
                        let p = ui.painter();
                        let cy = hdr_rect.center().y;
                        let mut x = hdr_rect.left() + SUMMARY_PAD_X;
                        palette::paint_glyph_icon(
                            p,
                            Pos2::new(x + 4.0, cy),
                            palette::GlyphIcon::TriDown,
                            palette::VIOLET_TEXT,
                        );
                        x += 15.0;

                        if is_latest_live || slice.revealing {
                            let time_s = ui.input(|i| i.time);
                            let alpha = crate::motion::pulse_alpha(time_s, reduce_motion);
                            let dot_col = if slice.revealing {
                                palette::VIOLET_TEXT
                            } else {
                                palette::AMBER_TEXT
                            };
                            p.circle_filled(
                                Pos2::new(x + 3.0, cy),
                                3.0,
                                dot_col.gamma_multiply(alpha),
                            );
                            x += 12.0;
                        }

                        // Right side: optional Skip pill + right-aligned duration.
                        let mut right_x = hdr_rect.right() - SUMMARY_PAD_X;
                        if let Some(dur) = &dur_label {
                            let dg = p.layout_no_wrap(
                                dur.clone(),
                                FontId::monospace(10.8),
                                palette::TEXT_MUTED,
                            );
                            let dw = dg.size().x;
                            p.galley(
                                Pos2::new(right_x - dw, cy - dg.size().y * 0.5),
                                dg,
                                Color32::WHITE,
                            );
                            right_x -= dw + 10.0;
                        }

                        if slice.revealing {
                            let skip_w = 38.0;
                            let skip_h = 20.0;
                            let skip_rect = Rect::from_min_size(
                                Pos2::new(right_x - skip_w, cy - skip_h * 0.5),
                                Vec2::new(skip_w, skip_h),
                            );
                            let skip_resp = ui.interact(
                                skip_rect,
                                ui.id().with(("round_skip", &rkey)),
                                Sense::click(),
                            );
                            if skip_resp.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            let sbg = if skip_resp.hovered() {
                                palette::SURFACE_3
                            } else {
                                palette::SURFACE_2
                            };
                            let sfg = if skip_resp.hovered() {
                                palette::TEXT_HEADING
                            } else {
                                palette::TEXT_SECONDARY
                            };
                            p.rect_filled(skip_rect, palette::R_CHIP, sbg);
                            let sg =
                                p.layout_no_wrap("Skip".into(), FontId::proportional(10.8), sfg);
                            p.galley(
                                Pos2::new(
                                    skip_rect.center().x - sg.size().x * 0.5,
                                    skip_rect.center().y - sg.size().y * 0.5,
                                ),
                                sg,
                                Color32::WHITE,
                            );
                            if skip_resp.clicked() {
                                skip_clicked = true;
                            }
                            right_x -= skip_w + 8.0;
                        }

                        let typing_badge = if slice.revealing {
                            let g = p.layout_no_wrap(
                                "Typing".into(),
                                FontId::proportional(10.5),
                                palette::VIOLET_TEXT,
                            );
                            let w = g.size().x + 12.0;
                            Some((g, w))
                        } else {
                            None
                        };
                        let words_galley = words_label.as_ref().map(|w| {
                            p.layout_no_wrap(
                                w.clone(),
                                FontId::proportional(10.8),
                                palette::TEXT_MUTED,
                            )
                        });
                        let words_reserve =
                            words_galley.as_ref().map_or(0.0, |g| g.size().x + 10.0);
                        let typing_reserve = typing_badge.as_ref().map_or(0.0, |(_, w)| w + 8.0);

                        let avail = (right_x - x).max(0.0);
                        if avail > 24.0 {
                            let show_words = words_galley.is_some()
                                && avail > words_reserve + typing_reserve + 64.0;
                            let title_avail = (avail
                                - if show_words { words_reserve } else { 0.0 }
                                - typing_reserve)
                                .max(40.0)
                                .min(avail);
                            let max_chars = ((title_avail / 6.3) as usize).max(8);
                            let title_txt = truncate_chars(&item.title, max_chars);
                            let tg = p.layout_no_wrap(
                                title_txt,
                                FontId::proportional(12.2),
                                palette::TEXT_HEADING,
                            );
                            let tw = tg.size().x.min(title_avail);
                            p.with_clip_rect(Rect::from_min_max(
                                Pos2::new(x, hdr_rect.top()),
                                Pos2::new((x + title_avail).min(right_x), hdr_rect.bottom()),
                            ))
                            .galley(
                                Pos2::new(x, cy - tg.size().y * 0.5),
                                tg,
                                Color32::WHITE,
                            );
                            x += tw + 8.0;

                            if show_words {
                                if let Some(wg) = words_galley {
                                    if x + wg.size().x <= right_x + 1.0 {
                                        let ww = wg.size().x;
                                        p.galley(
                                            Pos2::new(x, cy - wg.size().y * 0.5),
                                            wg,
                                            Color32::WHITE,
                                        );
                                        x += ww + 8.0;
                                    }
                                }
                            }

                            if let Some((badge, bw)) = typing_badge {
                                if x + bw <= right_x + 1.0 {
                                    let bh = 17.0;
                                    let br = Rect::from_min_size(
                                        Pos2::new(x, cy - bh * 0.5),
                                        Vec2::new(bw, bh),
                                    );
                                    p.rect_filled(br, palette::R_CHIP, palette::VIOLET_TINT);
                                    p.galley(
                                        Pos2::new(br.left() + 6.0, cy - badge.size().y * 0.5),
                                        badge,
                                        Color32::WHITE,
                                    );
                                }
                            }
                        }
                    }
                    if hdr_resp.clicked() && !skip_clicked {
                        header_clicked = true;
                    }

                    // Recessed `INSET_BG` explanation body
                    Frame::NONE
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(egui::Margin {
                            left: 6,
                            right: 6,
                            top: 0,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            Frame::NONE
                                .fill(palette::INSET_BG)
                                .corner_radius(palette::R_CTRL)
                                .inner_margin(egui::Margin::symmetric(11, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    let mut body = |ui: &mut Ui| {
                                        let md_out = markdown::render_with_index(
                                            ui,
                                            t,
                                            &rkey,
                                            slice.text,
                                            copied_feedback,
                                            expanded_code,
                                            file_index,
                                        );
                                        if let Some(ck) = md_out.copied_key {
                                            out.copied_key = Some(ck);
                                        }
                                        if let Some(toast) = md_out.copied_toast {
                                            out.copied_toast = Some(toast);
                                        }
                                        out.clicked_links.extend(md_out.clicked_links);
                                        out.background_links.extend(md_out.background_links);
                                        // The typing bar always reserves its row so the card
                                        // does not snap shorter the moment the reveal ends.
                                        ui.add_space(4.0);
                                        let (bar, _) = ui.allocate_exact_size(
                                            Vec2::new(10.0, 4.0),
                                            Sense::hover(),
                                        );
                                        if slice.revealing {
                                            let time_s = ui.input(|i| i.time);
                                            let alpha =
                                                crate::motion::pulse_alpha(time_s, reduce_motion);
                                            ui.painter().rect_filled(
                                                bar,
                                                CornerRadius::same(2),
                                                palette::VIOLET_TEXT.gamma_multiply(alpha),
                                            );
                                        }
                                    };
                                    if is_latest_live {
                                        // Live round: a fixed-height window that keeps the newest
                                        // lines pinned at the bottom, so the card never grows
                                        // and shrinks while words stream in.
                                        live_round_window(ui, &rkey, &mut body);
                                    } else {
                                        body(ui);
                                    }
                                });
                        });
                });

                if skip_clicked {
                    reveal.finish_key(&rkey);
                } else if header_clicked {
                    collapse.toggle(msg_key, idx);
                }
            }
        });

    out
}

/// Renders the borderless `SURFACE_1` two-level tool-call timeline for one assistant turn.
/// Returns `(links, open_thinking_popup)`.
#[allow(clippy::too_many_arguments)]
pub fn show_rich_with_header_thought(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    msg: &ChatMessage,
    _waiting_elapsed: Option<Duration>,
    _expanded_thinking: &mut HashSet<String>,
    expanded_groups: &mut HashSet<String>,
    expanded_steps: &mut HashSet<String>,
) -> (Vec<TimelineLink>, bool) {
    let mut links = Vec::new();
    render_tool_group(
        ui,
        t,
        msg_key,
        msg,
        expanded_groups,
        expanded_steps,
        &mut links,
    );
    (links, false)
}

/// Renders collapsible thinking disclosure + two-level tool-call timeline for one assistant turn.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn show_rich(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    msg: &ChatMessage,
    waiting_elapsed: Option<Duration>,
    expanded_thinking: &mut HashSet<String>,
    expanded_groups: &mut HashSet<String>,
    expanded_steps: &mut HashSet<String>,
) -> Vec<TimelineLink> {
    let _ = render_thought_button(ui, msg_key, msg, waiting_elapsed, expanded_thinking);
    show_rich_with_header_thought(
        ui,
        t,
        msg_key,
        msg,
        waiting_elapsed,
        expanded_thinking,
        expanded_groups,
        expanded_steps,
    )
    .0
}

fn render_tool_group(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    msg: &ChatMessage,
    expanded_groups: &mut HashSet<String>,
    expanded_steps: &mut HashSet<String>,
    links: &mut Vec<TimelineLink>,
) {
    if msg.tool_steps.is_empty() {
        return;
    }
    let group_key = format!("tools:{msg_key}");
    let any_active = msg
        .tool_steps
        .iter()
        .any(|s| matches!(step_display_status(msg, s), "running" | "gated"));
    let err_count = msg
        .tool_steps
        .iter()
        .filter(|s| s.status.as_deref() == Some("error"))
        .count();
    // Only the user opens the group: auto-expanding every step while a batch runs grew the
    // live turn by hundreds of points and snapped it shut when the batch finished. The header
    // carries the live state instead (amber count + the running tool's name).
    let open = expanded_groups.contains(&group_key);
    let running_name = msg
        .tool_steps
        .iter()
        .rev()
        .find(|s| matches!(step_display_status(msg, s), "running" | "gated"))
        .map(|s| s.name.clone());
    let total_ms: u64 = msg.tool_steps.iter().filter_map(|s| s.duration_ms).sum();
    let n = msg.tool_steps.len();
    let count_label = if n == 1 {
        "1 tool call".to_string()
    } else {
        format!("{n} tool calls")
    };

    Frame::NONE
        .fill(ROW_BG)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            // Summary header bar (`padding: 8px 12px`, hover `SURFACE_2`).
            let hdr_w = ui.available_width();
            let (hdr_rect, hdr_resp) =
                ui.allocate_exact_size(Vec2::new(hdr_w, SUMMARY_ROW_H), Sense::click());
            if hdr_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                let hdr_round = if open {
                    CornerRadius {
                        nw: 10,
                        ne: 10,
                        sw: 0,
                        se: 0,
                    }
                } else {
                    palette::R_CARD
                };
                ui.painter()
                    .rect_filled(hdr_rect, hdr_round, palette::SURFACE_2);
            }
            if hdr_resp.clicked() {
                if expanded_groups.contains(&group_key) {
                    expanded_groups.remove(&group_key);
                } else {
                    expanded_groups.insert(group_key.clone());
                }
            }
            if ui.is_rect_visible(hdr_rect) {
                let p = ui.painter();
                let cy = hdr_rect.center().y;
                let mut x = hdr_rect.left() + SUMMARY_PAD_X;
                let tri = if open {
                    palette::GlyphIcon::TriDown
                } else {
                    palette::GlyphIcon::TriRight
                };
                palette::paint_glyph_icon(p, Pos2::new(x + 4.0, cy), tri, palette::TEXT_MUTED);
                x += 15.0;
                let count_col = if any_active {
                    palette::AMBER_TEXT
                } else {
                    palette::TEXT_SECONDARY
                };
                let count_galley =
                    p.layout_no_wrap(count_label.clone(), FontId::proportional(12.2), count_col);
                let cw = count_galley.size().x;
                p.galley(
                    Pos2::new(x, cy - count_galley.size().y * 0.5),
                    count_galley,
                    count_col,
                );
                x += cw + 8.0;

                if let Some(name) = running_name.as_deref().filter(|n| !n.is_empty()) {
                    let max_w = (hdr_rect.right() - SUMMARY_PAD_X - 64.0 - x).max(0.0);
                    let ng = p.layout(
                        name.to_string(),
                        FontId::monospace(11.0),
                        palette::TEXT_MUTED,
                        f32::INFINITY,
                    );
                    if ng.size().x <= max_w {
                        let nw = ng.size().x;
                        p.galley(
                            Pos2::new(x, cy - ng.size().y * 0.5),
                            ng,
                            palette::TEXT_MUTED,
                        );
                        x += nw + 8.0;
                    }
                }

                if err_count > 0 {
                    let err_txt = if err_count == 1 {
                        "1 error".to_string()
                    } else {
                        format!("{err_count} errors")
                    };
                    let eg =
                        p.layout_no_wrap(err_txt, FontId::proportional(10.8), palette::ROSE_TEXT);
                    let er = Rect::from_min_size(
                        Pos2::new(x, cy - 9.0),
                        Vec2::new(eg.size().x + 14.0, 18.0),
                    );
                    p.rect_filled(er, palette::R_CHIP, palette::ROSE_TINT);
                    p.galley(
                        Pos2::new(er.left() + 7.0, cy - eg.size().y * 0.5),
                        eg,
                        palette::ROSE_TEXT,
                    );
                }

                if total_ms > 0 {
                    let dur_txt = palette::format_compact_duration(total_ms);
                    p.text(
                        Pos2::new(hdr_rect.right() - SUMMARY_PAD_X, cy),
                        Align2::RIGHT_CENTER,
                        dur_txt,
                        FontId::monospace(11.0),
                        palette::TEXT_MUTED,
                    );
                }
            }

            if open {
                Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 6,
                        right: 6,
                        top: 4,
                        bottom: 6,
                    })
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for (idx, step) in msg.tool_steps.iter().enumerate() {
                                render_tool_step(
                                    ui,
                                    t,
                                    msg_key,
                                    idx,
                                    msg,
                                    step,
                                    expanded_steps,
                                    links,
                                );
                            }
                        });
                    });
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn render_tool_step(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    idx: usize,
    msg: &ChatMessage,
    step: &ChatToolStep,
    expanded_steps: &mut HashSet<String>,
    links: &mut Vec<TimelineLink>,
) {
    let step_key = format!(
        "step:{msg_key}:{}",
        step.id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| idx.to_string())
    );
    let output_ref = step.output_ref.as_deref().filter(|id| valid_output_id(id));
    let has_detail = step
        .args_preview
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || step
            .output_preview
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || output_ref.is_some();
    let mut open_detail = false;
    let open = expanded_steps.contains(&step_key);

    let status = step_display_status(msg, step);
    let dot_color = match status {
        "ok" => palette::GREEN_TEXT,
        "error" => palette::ROSE_TEXT,
        "running" | "gated" => palette::AMBER_TEXT,
        _ => palette::DOT_IDLE,
    };
    let tool_name = if step.name.is_empty() {
        "tool"
    } else {
        step.name.as_str()
    };

    let duration = step.duration_ms.map(palette::format_compact_duration);
    let is_err = status == "error";
    let console_btn_w = if is_err { 62.0 } else { 0.0 };
    let meta_w = {
        let mut w = 10.0 + console_btn_w;
        if let Some(d) = duration.as_deref() {
            w += mono_w(ui, d, 11.0) + 6.0;
        }
        if status != "ok" && !is_err {
            w += mono_w(ui, status, 10.5) + 6.0;
        }
        w
    };

    let row_w = ui.available_width();
    let row_h = 26.0;
    let row_origin = ui.cursor().min;
    let row_rect = Rect::from_min_size(row_origin, Vec2::new(row_w, row_h));
    let bg_shape = ui.painter().add(egui::Shape::Noop);

    let mut row_clicked = false;
    let mut chip_clicked = false;
    let row_resp = ui
        .allocate_ui_with_layout(
            Vec2::new(row_w, row_h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(row_w);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(8.0);
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                palette::paint_status_dot(ui.painter(), dot_rect.center(), 3.5, dot_color);

                let name_resp = ui.add(
                    Label::new(
                        RichText::new(tool_name)
                            .font(FontId::monospace(11.8))
                            .color(palette::TEXT_HEADING),
                    )
                    .sense(if has_detail {
                        Sense::click()
                    } else {
                        Sense::hover()
                    }),
                );
                if name_resp.clicked() {
                    row_clicked = true;
                }

                // Optional clickable deep-link chips (`0x...`, `op-NNNN`) when room permits.
                let chip_fits = |ui: &Ui, label: &str| {
                    ui.available_width() - (mono_w(ui, label, 10.5) + CHIP_CHROME_W) >= meta_w
                };
                if let Some((raw, addr)) =
                    extract_step_addr(step).filter(|(raw, _)| chip_fits(ui, raw))
                {
                    if link_chip(ui, &raw, palette::TEAL_TEXT, "Inspect address in Memory") {
                        links.push(TimelineLink::MemoryAddr { raw, addr });
                        chip_clicked = true;
                    }
                }

                if let Some(op_id) = step
                    .op_id
                    .as_deref()
                    .filter(|s| !s.trim().is_empty() && chip_fits(ui, s))
                {
                    if link_chip(ui, op_id, palette::VIOLET_TEXT, "Reveal op in Console") {
                        links.push(TimelineLink::ConsoleOp {
                            op_id: op_id.to_string(),
                            tool: tool_name.to_string(),
                        });
                        chip_clicked = true;
                    }
                }

                if let Some(inline) = step_display_arg(step) {
                    let w = (ui.available_width() - meta_w).max(0.0);
                    if w > 24.0 {
                        ui.allocate_ui_with_layout(
                            Vec2::new(w, row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                let arg_resp = ui.add(
                                    Label::new(
                                        RichText::new(inline)
                                            .font(FontId::monospace(11.8))
                                            .color(palette::TEXT_MUTED),
                                    )
                                    .truncate()
                                    .sense(if has_detail {
                                        Sense::click()
                                    } else {
                                        Sense::hover()
                                    }),
                                );
                                if arg_resp.clicked() {
                                    row_clicked = true;
                                }
                            },
                        );
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if let Some(d) = duration {
                        ui.label(
                            RichText::new(d)
                                .font(FontId::monospace(11.0))
                                .color(palette::TEXT_MUTED),
                        );
                    }
                    // A failed call: its op in Console when it has one; a host-local call
                    // (no op) opens its own output here instead (#982).
                    let op_id = non_empty(step.op_id.as_deref());
                    if is_err && (op_id.is_some() || has_detail) {
                        let (label, tip) = if op_id.is_some() {
                            ("Console", "Inspect failed tool output in Console")
                        } else {
                            ("Output", "Show this call's output")
                        };
                        if palette::flat_pill_button(
                            ui,
                            label,
                            FontId::proportional(11.0),
                            palette::SURFACE_2,
                            palette::SURFACE_3,
                            palette::TEXT_SECONDARY,
                            palette::TEXT_HEADING,
                            Vec2::new(8.0, 2.0),
                            CornerRadius::same(6),
                        )
                        .on_hover_text(tip)
                        .clicked()
                        {
                            if let Some(op_id) = op_id {
                                links.push(TimelineLink::ConsoleOp {
                                    op_id: op_id.to_string(),
                                    tool: tool_name.to_string(),
                                });
                            } else {
                                open_detail = true;
                            }
                            chip_clicked = true;
                        }
                    } else if status != "ok" {
                        ui.label(
                            RichText::new(status)
                                .font(FontId::monospace(10.5))
                                .color(dot_color),
                        );
                    }
                });
            },
        )
        .response;

    let bg_interact = ui.interact(
        row_rect,
        ui.id().with(("tool_row_bg", msg_key, idx)),
        if has_detail {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hovered = row_resp.hovered() || bg_interact.hovered() || ui.rect_contains_pointer(row_rect);
    if hovered {
        ui.painter().set(
            bg_shape,
            egui::Shape::rect_filled(row_rect, palette::R_CTRL, palette::SURFACE_2),
        );
        if has_detail {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
    }
    if has_detail && !chip_clicked && (row_clicked || bg_interact.clicked()) {
        if open {
            expanded_steps.remove(&step_key);
        } else {
            expanded_steps.insert(step_key.clone());
        }
    }
    if open_detail {
        expanded_steps.insert(step_key.clone());
    }
    // A failed call's output is what the person opens it for: fetch all of it right away.
    // Once: a failure stays shown with its Retry.
    if is_err && expanded_steps.contains(&step_key) {
        if let Some(id) = output_ref {
            let asked = full_outputs(ui.ctx())
                .lock()
                .is_ok_and(|g| g.entries.contains_key(id));
            if !asked {
                request_full_output(ui.ctx(), id);
            }
        }
    }

    let mut menu_region = row_rect;
    if open && has_detail {
        let detail = ui.horizontal(|ui| {
            ui.add_space(22.0);
            Frame::NONE
                .fill(DETAIL_BG)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 8.0).max(40.0));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if let Some(args) = step
                            .args_preview
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            detail_heading(ui, &step_key, "args", "Copy args", || {
                                format_preview(args)
                            });
                            ui.add(
                                Label::new(
                                    RichText::new(format_preview(args))
                                        .font(FontId::monospace(11.0))
                                        .color(palette::CODE_TEXT),
                                )
                                .wrap(),
                            );
                        }
                        if let Some(out) = step
                            .output_preview
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            detail_heading(ui, &step_key, "output", "Copy output", || {
                                format_preview(out)
                            });
                            let full = output_ref.and_then(|id| {
                                full_outputs(ui.ctx())
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.entries.get(id).cloned())
                            });
                            if !matches!(full, Some(FullOutput::Text(_))) {
                                ui.add(
                                    Label::new(
                                        RichText::new(format_preview(out))
                                            .font(FontId::monospace(11.0))
                                            .color(palette::TEXT_SECONDARY),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                        if let Some(id) = output_ref {
                            render_full_output(ui, t, &step_key, id);
                        }
                    });
                });
        });
        menu_region = menu_region.union(detail.response.rect);
    }

    // Right-click anywhere on the row, detail included (#270): copy, and the deep links the chips carry
    // when there is room for them.
    let mut picked = None;
    crate::shell::themed_region_menu(
        ui,
        egui::Id::new(("tool_row_menu", &step_key)),
        menu_region,
        |ui| {
            for row in tool_row_menu_rows(step) {
                match row {
                    Some((label, action)) => {
                        if crate::shell::themed_menu_item(ui, t, crate::shell::MenuItem::new(label))
                        {
                            picked = Some(action);
                        }
                    }
                    None => crate::shell::themed_menu_separator(ui),
                }
            }
            picked.is_some()
        },
    );
    match picked {
        Some(ToolRowAction::RevealInConsole) => {
            if let Some(op_id) = non_empty(step.op_id.as_deref()) {
                links.push(TimelineLink::ConsoleOp {
                    op_id: op_id.to_string(),
                    tool: tool_name.to_string(),
                });
            }
        }
        Some(ToolRowAction::InspectAddress) => {
            if let Some((raw, addr)) = extract_step_addr(step) {
                links.push(TimelineLink::MemoryAddr { raw, addr });
            }
        }
        Some(action) => {
            if let Some(text) = tool_row_copy_text(step, tool_name, action) {
                ui.ctx().copy_text(text);
            }
        }
        None => {}
    }
}

/// A detail section's small label with its copy button beside it.
/// Below a cut output preview: "Show full output", then the output itself (scrolls past
/// 320 pt), or why it could not be fetched with "Retry" (#982).
fn render_full_output(ui: &mut Ui, t: &Tokens, step_key: &str, id: &str) {
    let state = full_outputs(ui.ctx())
        .lock()
        .ok()
        .and_then(|g| g.entries.get(id).cloned());
    match state {
        None => {
            if crate::shell::themed_secondary_button(ui, t, "Show full output", true)
                .on_hover_text("The preview above is cut; fetch the whole output")
                .clicked()
            {
                request_full_output(ui.ctx(), id);
            }
        }
        Some(FullOutput::Loading) => {
            ui.label(
                RichText::new("Loading full output...")
                    .size(11.0)
                    .color(palette::TEXT_MUTED),
            );
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        Some(FullOutput::Text(text)) => {
            let copy = text.clone();
            detail_heading(ui, step_key, "full output", "Copy full output", move || {
                copy
            });
            egui::ScrollArea::vertical()
                .id_salt(("tool_full_output", step_key))
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        Label::new(
                            RichText::new(&text)
                                .font(FontId::monospace(11.0))
                                .color(palette::TEXT_SECONDARY),
                        )
                        .wrap(),
                    );
                });
        }
        Some(FullOutput::Failed(why)) => {
            ui.label(
                RichText::new(format!("Full output not loaded: {why}"))
                    .size(11.0)
                    .color(palette::ROSE_TEXT),
            );
            if crate::shell::themed_secondary_button(ui, t, "Retry", true).clicked() {
                request_full_output(ui.ctx(), id);
            }
        }
    }
}

fn detail_heading(
    ui: &mut Ui,
    step_key: &str,
    label: &str,
    tip: &str,
    text: impl FnOnce() -> String,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.label(RichText::new(label).color(palette::TEXT_MUTED).size(10.0));
        let id = egui::Id::new(("tool_detail_copy", step_key, label));
        copy_icon_button(ui, id, tip, text);
    });
}

fn mono_w(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::monospace(size), Color32::WHITE)
            .size()
            .x
    })
}

fn link_chip(ui: &mut Ui, label: &str, accent: Color32, tip: &str) -> bool {
    let fill = if accent == palette::TEAL_TEXT {
        palette::TEAL_TINT
    } else if accent == palette::VIOLET_TEXT {
        palette::VIOLET_TINT
    } else {
        palette::SURFACE_2
    };
    Frame::NONE
        .fill(fill)
        .corner_radius(palette::R_CHIP)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(label)
                        .font(FontId::monospace(10.5))
                        .color(accent),
                )
                .extend()
                .sense(Sense::click()),
            )
        })
        .inner
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::client::{ChatToolStep, ThinkingSegment};

    #[test]
    fn summary_counts_steps_and_sums_durations() {
        let mut msg = ChatMessage::local("assistant", "ok");
        assert_eq!(summary_line(&msg), None);
        msg.tool_steps = vec![
            ChatToolStep {
                name: "get_regs".into(),
                duration_ms: Some(12),
                ..Default::default()
            },
            ChatToolStep {
                name: "read_memory".into(),
                duration_ms: Some(30),
                ..Default::default()
            },
        ];
        assert_eq!(summary_line(&msg).as_deref(), Some("2 tool calls (42 ms)"));
        msg.tool_steps.truncate(1);
        msg.tool_steps[0].duration_ms = None;
        assert_eq!(summary_line(&msg).as_deref(), Some("1 tool call"));
    }

    #[test]
    fn thinking_label_formats_live_and_completed_durations() {
        let mut msg = ChatMessage::local("assistant", "done");
        assert_eq!(thinking_label(&msg, None), None);
        assert_eq!(
            thinking_label(&msg, Some(Duration::from_millis(2400))).as_deref(),
            Some("Thinking 2.4s")
        );
        msg.thinking = vec![ThinkingSegment {
            round: 1,
            text: "checked loop bounds".into(),
            duration_ms: Some(1500),
        }];
        assert_eq!(thinking_label(&msg, None).as_deref(), Some("Thought 1.5s"));
    }

    #[test]
    fn extracts_memory_addr_from_tool_step() {
        let step = ChatToolStep {
            name: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000","len":16}"#.into()),
            op_id: Some("op-0014".into()),
            ..Default::default()
        };
        assert_eq!(
            extract_step_addr(&step),
            Some(("0x401000".to_string(), 0x401000))
        );
    }

    #[test]
    fn extracts_decimal_json_addr_as_hex_chip() {
        let mut step = ChatToolStep {
            name: "write_memory".into(),
            args_preview: Some(r#"{"addr":4210880,"data":"2a00000000000000","pid":36}"#.into()),
            ..Default::default()
        };
        assert_eq!(
            extract_step_addr(&step),
            Some(("0x4040c0".to_string(), 0x4040c0))
        );
        step.args_preview = Some(r#"{"pid": 36, "address": 4198400}"#.into());
        assert_eq!(
            extract_step_addr(&step),
            Some(("0x401000".to_string(), 0x401000))
        );
        step.args_preview = Some(r#"{"pid":36}"#.into());
        step.output_preview = Some(r#"{"addr":4210880}"#.into());
        assert_eq!(
            extract_step_addr(&step),
            Some(("0x4040c0".to_string(), 0x4040c0))
        );
        step.output_preview = Some(r#"{"len":4210880,"addr":0}"#.into());
        assert_eq!(extract_step_addr(&step), None);
    }

    #[test]
    fn previews_hexify_addrs_and_unwrap_mcp_envelopes() {
        assert_eq!(
            format_preview(r#"{"addr":4210880,"data":"2a","pid":36}"#),
            r#"{"addr":"0x4040c0","data":"2a","pid":36}"#
        );
        assert_eq!(
            format_preview(
                r#"{"content":[{"type":"text","text":"{\"address\":4198400,\"bytes\":\"9090\"}"}],"isError":false}"#
            ),
            r#"{"address":"0x401000","bytes":"9090"}"#
        );
        assert_eq!(
            format_preview(r#"{"content":[{"type":"text","text":"wrote 8 bytes"}]}"#),
            "wrote 8 bytes"
        );
        assert_eq!(
            format_preview(r#"{"addr":4210880,"data":"2a00"#),
            r#"{"addr":4210880,"data":"2a00"#
        );
    }

    fn host_step(status: &str) -> ChatToolStep {
        serde_json::from_value(serde_json::json!({
            "id": "call_1", "op_id": "op-0009", "round": 1, "name": "read_memory",
            "status": status, "duration_ms": 11,
            "args_preview": "{\"addr\": \"0x4040c0\",\n \"len\": 8}",
            "output_preview": "{\"bytes\":\"9090\"}"
        }))
        .unwrap()
    }

    fn rich_frame(
        ctx: &egui::Context,
        msg: &ChatMessage,
        exp_s: &mut HashSet<String>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let t = Tokens::default();
        let mut exp_t = HashSet::new();
        let mut exp_g = HashSet::from(["tools:m1".to_string()]);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(686.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_rich(ui, &t, "m1", msg, None, &mut exp_t, &mut exp_g, exp_s);
            });
        })
    }

    fn text_at(out: &egui::FullOutput, text: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(ts) if ts.galley.text() == text => {
                Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
            }
            _ => None,
        })
    }

    fn click_events(pos: Pos2) -> [Vec<egui::Event>; 2] {
        let ev = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        [
            vec![egui::Event::PointerMoved(pos), ev(true)],
            vec![ev(false)],
        ]
    }

    /// #982 M4: a cut output preview offers "Show full output", which asks for the output
    /// once and then shows it in place of the preview.
    #[test]
    fn a_cut_output_shows_in_full_on_request() {
        let ctx = egui::Context::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.status = Some("final".into());
        let mut step = host_step("ok");
        step.output_ref = Some("out-3".into());
        msg.tool_steps = vec![step];
        let mut exp_s = HashSet::from(["step:m1:call_1".to_string()]);
        rich_frame(&ctx, &msg, &mut exp_s, vec![]);
        let out = rich_frame(&ctx, &msg, &mut exp_s, vec![]);
        let button = text_at(&out, "Show full output").expect("a Show full output button");
        for events in click_events(button) {
            rich_frame(&ctx, &msg, &mut exp_s, events);
        }
        let store = full_outputs(&ctx);
        {
            let mut g = store.lock().unwrap();
            assert_eq!(g.pending, ["out-3"]);
            assert_eq!(g.entries.get("out-3"), Some(&FullOutput::Loading));
            g.pending.clear();
            g.entries.insert(
                "out-3".into(),
                FullOutput::Text("bytes: 9090\nthe tail of a long output".into()),
            );
        }
        let out = rich_frame(&ctx, &msg, &mut exp_s, vec![]);
        let shapes = format!("{:?}", out.shapes);
        assert!(
            shapes.contains("the tail of a long output"),
            "the full text shows"
        );
        assert!(text_at(&out, "Show full output").is_none());
        // A second click elsewhere does not fetch again.
        assert!(store.lock().unwrap().pending.is_empty());
    }

    /// #1001: a fetched output is kept for one project on one host process. Another
    /// project or a restarted host (a new run epoch) empties the store, so a step never
    /// shows text cached for another call.
    #[test]
    fn full_outputs_are_kept_per_project_and_host_process() {
        let ctx = egui::Context::default();
        scope_full_outputs(&ctx, "p1", "e-1");
        let old = || {
            full_outputs(&ctx)
                .lock()
                .unwrap()
                .entries
                .insert("out-1".into(), FullOutput::Text("OLD CALL OUTPUT".into()));
        };
        old();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.status = Some("final".into());
        let mut step = host_step("error");
        step.output_ref = Some("out-1".into());
        msg.tool_steps = vec![step];
        let mut exp_s = HashSet::from(["step:m1:call_1".to_string()]);
        let shows_old = |exp_s: &mut HashSet<String>| {
            rich_frame(&ctx, &msg, exp_s, vec![]);
            let out = rich_frame(&ctx, &msg, exp_s, vec![]);
            format!("{:?}", out.shapes).contains("OLD CALL OUTPUT")
        };
        scope_full_outputs(&ctx, "p1", "e-1");
        assert!(shows_old(&mut exp_s), "the same scope keeps it");
        scope_full_outputs(&ctx, "p1", "e-2");
        assert!(
            !shows_old(&mut exp_s),
            "a restarted host's ids are not the old ones"
        );
        assert_eq!(
            full_outputs(&ctx).lock().unwrap().pending,
            ["out-1"],
            "fetched anew"
        );
        old();
        scope_full_outputs(&ctx, "p2", "e-2");
        assert!(!shows_old(&mut exp_s), "another project");
        assert!(valid_output_id("out-0123456789abcdef-18446744073709551615"));
    }

    /// #982: a failed host-local call has no op in Console; its pill opens its own output.
    #[test]
    fn a_failed_host_local_call_opens_its_output_not_an_empty_console() {
        let ctx = egui::Context::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.status = Some("final".into());
        let mut step = host_step("error");
        step.op_id = None;
        step.name = "exec_build".into();
        step.output_ref = Some("out-4".into());
        msg.tool_steps = vec![step];
        let mut exp_s = HashSet::new();
        rich_frame(&ctx, &msg, &mut exp_s, vec![]);
        let out = rich_frame(&ctx, &msg, &mut exp_s, vec![]);
        assert!(
            text_at(&out, "Console").is_none(),
            "no Console pill without an op"
        );
        let pill = text_at(&out, "Output").expect("an Output pill");
        for events in click_events(pill) {
            rich_frame(&ctx, &msg, &mut exp_s, events);
        }
        assert!(exp_s.contains("step:m1:call_1"), "the row opens");
        assert_eq!(full_outputs(&ctx).lock().unwrap().pending, ["out-4"]);
    }

    /// Pins the catch-all arm of `summarize_round_tools` that #998 folded into its match guard:
    /// unknown tool names are listed once each, in first-seen order, and empty names are skipped.
    #[test]
    fn round_summary_lists_each_other_tool_once_in_first_seen_order() {
        let steps: Vec<ChatToolStep> = ["read_memory", "", "set_breakpoint", "read_memory"]
            .iter()
            .map(|name| serde_json::from_value(serde_json::json!({ "name": name })).unwrap())
            .collect();
        let refs: Vec<&ChatToolStep> = steps.iter().collect();
        assert_eq!(
            summarize_round_tools(&refs).as_deref(),
            Some("Using read_memory, set_breakpoint")
        );
        let blank: Vec<ChatToolStep> = vec![serde_json::from_value(serde_json::json!({})).unwrap()];
        assert_eq!(
            summarize_round_tools(&blank.iter().collect::<Vec<_>>()),
            None
        );
    }

    #[test]
    fn host_shaped_tool_rows_show_name_args_output_and_deep_links() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.status = Some("final".into());
        msg.tool_steps = vec![host_step("ok")];
        assert_eq!(
            step_inline_text(&msg.tool_steps[0]).as_deref(),
            Some("{\"addr\":\"0x4040c0\",\"len\":8}")
        );
        let mut exp_t = HashSet::new();
        let mut exp_g = HashSet::from(["tools:m1".to_string()]);
        let mut exp_s = HashSet::from(["step:m1:call_1".to_string()]);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(686.0, 500.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_rich(ui, &t, "m1", &msg, None, &mut exp_t, &mut exp_g, &mut exp_s);
            });
        });
        let shapes = format!("{:?}", out.shapes);
        for want in [
            "read_memory",
            "0x4040c0",
            "op-0009",
            "output",
            "9090",
            "11 ms",
        ] {
            assert!(shapes.contains(want), "tool row is missing {want}");
        }
        assert!(!shapes.contains("\"tool\""), "no generic `tool` label");
    }

    #[test]
    fn tool_row_menu_lists_what_the_step_can_serve_and_copies_shown_text() {
        let step = host_step("ok");
        let labels: Vec<_> = tool_row_menu_rows(&step)
            .into_iter()
            .map(|r| r.map_or("-", |(l, _)| l))
            .collect();
        assert_eq!(
            labels,
            [
                "Copy call",
                "Copy args",
                "Copy output",
                "-",
                "Reveal in Console",
                "Inspect address",
                "Copy op id"
            ]
        );
        let bare = ChatToolStep {
            name: "list_targets".into(),
            ..Default::default()
        };
        assert_eq!(tool_row_menu_rows(&bare).len(), 1, "only Copy call");
        assert_eq!(
            tool_row_copy_text(&bare, "list_targets", ToolRowAction::CopyCall).as_deref(),
            Some("list_targets")
        );
        let args = tool_row_copy_text(&step, "read_memory", ToolRowAction::CopyArgs).unwrap();
        assert_eq!(args, format_preview(step.args_preview.as_deref().unwrap()));
        let call = tool_row_copy_text(&step, "read_memory", ToolRowAction::CopyCall).unwrap();
        assert!(call.starts_with(&format!("read_memory {args}")), "{call}");
        assert!(call.ends_with("output:\n{\"bytes\":\"9090\"}"), "{call}");
        assert_eq!(
            tool_row_copy_text(&step, "read_memory", ToolRowAction::CopyOpId).as_deref(),
            Some("op-0009")
        );
    }

    #[test]
    fn tool_rows_copy_from_the_detail_and_the_right_click_menu() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.status = Some("final".into());
        let mut second = host_step("ok");
        second.id = Some("call_2".into());
        second.op_id = Some("op-0010".into());
        msg.tool_steps = vec![host_step("ok"), second];
        let mut exp_t = HashSet::new();
        let mut exp_g = HashSet::from(["tools:m1".to_string()]);
        let mut exp_s = HashSet::from(["step:m1:call_1".to_string(), "step:m1:call_2".to_string()]);
        let mut frame = |events: Vec<egui::Event>,
                         exp_s: &mut HashSet<String>|
         -> (egui::FullOutput, Vec<TimelineLink>) {
            let mut links = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(686.0, 500.0))),
                events,
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    links = show_rich(ui, &t, "m1", &msg, None, &mut exp_t, &mut exp_g, exp_s);
                });
            });
            (out, links)
        };
        let copied = |out: &egui::FullOutput| {
            out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
        };
        // Centers of the widgets with this label, top to bottom.
        let widgets = |out: &egui::FullOutput, label: &str| {
            let update = out.platform_output.accesskit_update.as_ref().unwrap();
            let mut at: Vec<Pos2> = update
                .nodes
                .iter()
                .filter(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
                .collect();
            at.sort_by(|a, b| a.y.total_cmp(&b.y));
            at
        };
        let widget = |out: &egui::FullOutput, label: &str| {
            *widgets(out, label)
                .first()
                .unwrap_or_else(|| panic!("no {label}"))
        };
        let press = |pos: Pos2, button: egui::PointerButton| {
            let ev = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            [
                vec![egui::Event::PointerMoved(pos)],
                vec![ev(true)],
                vec![ev(false)],
            ]
        };
        ctx.enable_accesskit();
        let (out, _) = frame(Vec::new(), &mut exp_s);
        assert!(palette::accessible_labels(&out).contains(&"Copy output".to_string()));

        // The detail's copy button copies the pretty output and flashes "Copied".
        let at = widget(&out, "Copy output");
        let mut last = None;
        for events in press(at, egui::PointerButton::Primary) {
            last = Some(frame(events, &mut exp_s).0);
        }
        assert_eq!(
            copied(last.as_ref().unwrap()).as_deref(),
            Some("{\"bytes\":\"9090\"}")
        );
        let (out, _) = frame(Vec::new(), &mut exp_s);
        assert!(palette::accessible_labels(&out).contains(&"Copied".to_string()));

        // Copying from a second row within the flash moves the check there: one flashes.
        let second_copy = widgets(&out, "Copy output")[0];
        for events in press(second_copy, egui::PointerButton::Primary) {
            frame(events, &mut exp_s);
        }
        let (out, _) = frame(Vec::new(), &mut exp_s);
        let flashes = palette::accessible_labels(&out)
            .iter()
            .filter(|l| *l == "Copied")
            .count();
        assert_eq!(flashes, 1, "only the last copy flashes");
        assert_eq!(
            widgets(&out, "Copy output").len(),
            1,
            "row A is back to Copy"
        );
        let copied_at = widgets(&out, "Copied")[0];
        assert!(copied_at.y > widget(&out, "Copy output").y, "row B flashes");

        // Right-click inside an expanded row's detail opens that row's menu too.
        let in_detail = copied_at + Vec2::new(120.0, 14.0);
        for events in press(in_detail, egui::PointerButton::Secondary) {
            frame(events, &mut exp_s);
        }
        frame(Vec::new(), &mut exp_s);
        let (out, _) = frame(Vec::new(), &mut exp_s);
        assert!(
            palette::accessible_labels(&out).contains(&"Copy call".to_string()),
            "detail right-click opens the menu"
        );
        let mut picked = None;
        for events in press(widget(&out, "Copy op id"), egui::PointerButton::Primary) {
            picked = picked.or(copied(&frame(events, &mut exp_s).0));
        }
        assert_eq!(picked.as_deref(), Some("op-0010"), "the detail's own row");

        // Right-click on the row name opens the menu; it does not toggle the row.
        let row = widget(&out, "read_memory");
        for events in press(row, egui::PointerButton::Secondary) {
            frame(events, &mut exp_s);
        }
        frame(Vec::new(), &mut exp_s);
        let (out, _) = frame(Vec::new(), &mut exp_s);
        assert!(
            exp_s.contains("step:m1:call_1"),
            "right-click kept the row open"
        );
        let labels = palette::accessible_labels(&out);
        for want in [
            "Copy call",
            "Reveal in Console",
            "Inspect address",
            "Copy op id",
        ] {
            assert!(
                labels.contains(&want.to_string()),
                "menu misses {want}: {labels:?}"
            );
        }
        let reveal = widget(&out, "Reveal in Console");
        let mut links = Vec::new();
        for events in press(reveal, egui::PointerButton::Primary) {
            links.extend(frame(events, &mut exp_s).1);
        }
        assert_eq!(
            links,
            [TimelineLink::ConsoleOp {
                op_id: "op-0009".into(),
                tool: "read_memory".into()
            }]
        );
        assert!(
            exp_s.contains("step:m1:call_1"),
            "menu click did not toggle the row"
        );
    }

    #[test]
    fn steps_left_running_on_an_ended_message_read_stopped() {
        let step = host_step("running");
        let mut msg = ChatMessage::local("assistant", "Turn stopped.");
        msg.status = Some("stopped".into());
        assert_eq!(step_display_status(&msg, &step), "stopped");
        msg.status = Some("running".into());
        assert_eq!(step_display_status(&msg, &step), "running");
        assert_eq!(step_display_status(&msg, &host_step("ok")), "ok");
    }

    #[test]
    fn headless_timeline_renders_thinking_and_expanded_steps() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.thinking = vec![ThinkingSegment {
            round: 1,
            text: "analyzing crash".into(),
            duration_ms: Some(900),
        }];
        msg.tool_steps = vec![ChatToolStep {
            id: Some("c1".into()),
            op_id: Some("op-0007".into()),
            name: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000"}"#.into()),
            output_preview: Some(r#"{"bytes":"9090"}"#.into()),
            status: Some("ok".into()),
            duration_ms: Some(14),
            ..Default::default()
        }];
        let mut exp_t = HashSet::from(["think:m1".to_string()]);
        let mut exp_g = HashSet::from(["tools:m1".to_string()]);
        let mut exp_s = HashSet::from(["step:m1:c1".to_string()]);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(760.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let links = show_rich(ui, &t, "m1", &msg, None, &mut exp_t, &mut exp_g, &mut exp_s);
                assert!(links.is_empty());
            });
        });
    }

    #[test]
    fn headless_timeline_renders_open_thinking_while_waiting_before_first_segment() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let msg = ChatMessage::local("assistant", "");
        let mut exp_t = HashSet::from(["think:m1".to_string()]);
        let mut exp_g = HashSet::new();
        let mut exp_s = HashSet::new();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(760.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let links = show_rich(
                    ui,
                    &t,
                    "m1",
                    &msg,
                    Some(Duration::from_secs(2)),
                    &mut exp_t,
                    &mut exp_g,
                    &mut exp_s,
                );
                assert!(links.is_empty());
            });
        });
        assert!(exp_t.contains("think:m1"));
    }

    #[test]
    fn derives_semantic_reasoning_titles_without_round_numbers() {
        // Priority 1: explicit markdown heading or standalone bold title.
        assert_eq!(
            derive_reasoning_title(
                "**Initial Success & a Quick Fix**\n\nThe build passed.",
                &[]
            ),
            "Initial Success & a Quick Fix"
        );
        assert_eq!(
            derive_reasoning_title(
                "## Fixing top-bar test failure in `chat/mod.rs`\n\nDetails follow.",
                &[]
            ),
            "Fixing top-bar test failure in chat/mod.rs"
        );

        // Priority 2: strips generic filler openers and preserves file paths.
        assert_eq!(
            derive_reasoning_title(
                "Okay, here's my take: we need to fix the top-bar test failure in `chat/mod.rs`. Then run tests.",
                &[]
            ),
            "Fix the top-bar test failure in chat/mod.rs"
        );

        // Priority 3: falls back to summarizing round tools/files when text is filler-only.
        let tool = ChatToolStep {
            round: Some(2),
            name: "workspace_patch".into(),
            args_preview: Some(r#"{"path":"crates/ui/src/chat/header.rs"}"#.into()),
            ..Default::default()
        };
        assert_eq!(
            derive_reasoning_title("Okay, let's see.", &[&tool]),
            "Editing chat/header.rs"
        );
    }

    #[test]
    fn reasoning_pane_headers_replace_round_n_with_title_words_and_duration() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.thinking = vec![
            ThinkingSegment {
                round: 1,
                text: "**Initial Success & a Quick Fix**\n\nChecked header layout and tests."
                    .into(),
                duration_ms: Some(27_600),
            },
            ThinkingSegment {
                round: 2,
                text: "Okay, here's my take: fixing top-bar test failure in `chat/mod.rs`.".into(),
                duration_ms: Some(4_200),
            },
        ];
        let items = collect_round_explanations(&msg);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Initial Success & a Quick Fix");
        assert_eq!(items[1].title, "Fixing top-bar test failure in chat/mod.rs");

        // Render collapsed + expanded states and confirm zero "Round 1"/"Round 2" labels.
        let mut collapse = RoundCollapseState::default();
        collapse.toggle("m1", 1); // expand second item, keep first collapsed
        let mut reveal = RevealTracker::default();
        let mut expanded_code = HashSet::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 500.0))),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_round_explanations(
                    ui,
                    &t,
                    "m1",
                    &items,
                    false,
                    false,
                    &mut collapse,
                    &mut reveal,
                    true,
                    &mut expanded_code,
                    None,
                    None,
                );
            });
        });
        let painted = format!("{:?}", out.shapes);
        assert!(
            !painted.contains("Round 1"),
            "must not render Round 1: {painted}"
        );
        assert!(
            !painted.contains("Round 2"),
            "must not render Round 2: {painted}"
        );
        assert!(painted.contains("Initial Success & a Quick Fix"));
        assert!(painted.contains("Fixing top-bar test failure in chat/mod.rs"));
        assert!(painted.contains("words"));
        assert!(painted.contains("27.6s"));
        assert!(painted.contains("4.2s"));
    }

    /// Height of the rounds block for one frame with `items`, the last one live and expanded.
    fn live_rounds_height(items: &[RoundExplanationItem]) -> f32 {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut collapse = RoundCollapseState::default();
        collapse.toggle("m1", items.len() - 1);
        let mut reveal = RevealTracker::default();
        let mut expanded_code = HashSet::new();
        let mut h = 0.0;
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 900.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        let _ = render_round_explanations(
                            ui,
                            &t,
                            "m1",
                            items,
                            true,
                            false,
                            &mut collapse,
                            &mut reveal,
                            true,
                            &mut expanded_code,
                            None,
                            None,
                        );
                        h = ui.cursor().top() - top;
                    });
                },
            );
        }
        h
    }

    fn item(round: u32, text: &str) -> RoundExplanationItem {
        RoundExplanationItem {
            round,
            title: format!("Step {round}"),
            word_count: text.split_whitespace().count(),
            text: text.into(),
            duration_ms: None,
            is_thinking: false,
        }
    }

    #[test]
    fn live_round_card_keeps_one_height_while_text_streams_in() {
        let short = live_rounds_height(&[item(1, "Checking the build.")]);
        let long_text = "Reading the transport code and the chat stream to find why the \
            layout jumps while words arrive. "
            .repeat(12);
        let long = live_rounds_height(&[item(1, &long_text)]);
        assert!(
            (short - long).abs() < 0.5,
            "live round card must not grow or shrink with its text: {short} vs {long}"
        );
    }

    #[test]
    fn rounds_open_like_an_accordion_one_at_a_time() {
        let mut c = RoundCollapseState::default();
        c.sync_message("m1", 4, false, true);
        c.toggle("m1", 1);
        c.toggle("m1", 3);
        let open: Vec<usize> = (0..4).filter(|&i| c.is_expanded("m1", i)).collect();
        assert_eq!(open, vec![3], "opening a round closes the others");
        c.toggle("m1", 3);
        assert!(
            (0..4).all(|i| !c.is_expanded("m1", i)),
            "and it closes again"
        );
        c.toggle("m2", 0);
        c.toggle("m1", 2);
        assert!(
            c.is_expanded("m2", 0),
            "another message keeps its own open round"
        );

        // Live: a new round opens on its own unless the user is reading another one.
        let mut live = RoundCollapseState::default();
        live.sync_message("m", 1, true, false);
        live.toggle("m", 0);
        live.toggle("m", 0);
        live.sync_message("m", 2, true, false);
        assert!(live.is_expanded("m", 0) && !live.is_expanded("m", 1));
        assert_eq!(accordion_corners(true, false).sw, 0);
        assert_eq!(accordion_corners(false, true).nw, 0);
    }

    #[test]
    fn finishing_a_round_only_adds_a_collapsed_row() {
        let one = live_rounds_height(&[item(1, &"first round text ".repeat(40))]);
        let two = live_rounds_height(&[
            item(1, &"first round text ".repeat(40)),
            item(2, "second round starts"),
        ]);
        assert!(
            two > one,
            "a new round must not shrink the block: {one} -> {two}"
        );
        assert!(
            two - one <= SUMMARY_ROW_H + 12.0,
            "a new round adds about one collapsed row: {one} -> {two}"
        );
    }
}
