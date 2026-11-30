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
/// Width a link chip adds around its label (inner margin, item spacing).
const CHIP_CHROME_W: f32 = 16.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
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
        Some(format!("Thought ({} rounds)", msg.thinking.len()))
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

/// One model round explanation (either explicit tool-round narration or a reasoning summary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundExplanationItem {
    pub round: u32,
    pub text: String,
    pub duration_ms: Option<u64>,
    pub is_thinking: bool,
}

/// Deterministic reveal key for round explanation `idx` of message `msg_key`.
pub fn round_reveal_key(msg_key: &str, idx: usize) -> String {
    format!("{msg_key}:round:{idx}")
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
        out.push((
            seg.round,
            order,
            RoundExplanationItem {
                round: seg.round,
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
        out.push((
            seg.round,
            order,
            RoundExplanationItem {
                round: seg.round,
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
                    for i in 0..latest_idx {
                        let k = round_reveal_key(msg_key, i);
                        if self.user_overrides.get(&k).copied() != Some(true) {
                            self.expanded.remove(&k);
                        }
                    }
                    let latest_k = round_reveal_key(msg_key, latest_idx);
                    self.user_overrides.remove(&latest_k);
                    if turn_in_progress {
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

    pub fn toggle(&mut self, msg_key: &str, idx: usize) {
        let k = round_reveal_key(msg_key, idx);
        let now_open = if self.expanded.contains(&k) {
            self.expanded.remove(&k);
            false
        } else {
            self.expanded.insert(k.clone());
            true
        };
        self.user_overrides.insert(k, now_open);
    }
}

#[derive(Default)]
pub struct RoundExplainOutput {
    pub copied_key: Option<String>,
    pub clicked_links: Vec<DeepLinkToken>,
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
) -> RoundExplainOutput {
    let mut out = RoundExplainOutput::default();
    if rounds.is_empty() {
        return out;
    }

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        for (idx, item) in rounds.iter().enumerate() {
            let rkey = round_reveal_key(msg_key, idx);
            let open = force_expand_all || collapse.is_expanded(msg_key, idx);
            let is_latest_live = turn_in_progress && idx + 1 == rounds.len();
            let round_num = if item.round > 0 {
                item.round
            } else {
                (idx + 1) as u32
            };
            let dur_label = item
                .duration_ms
                .filter(|&ms| ms > 0)
                .map(palette::format_compact_duration);

            if !open {
                // Compact collapsed summary row (`▶ Round N · <snippet> · <dur>`).
                let row_w = ui.available_width().max(80.0);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 28.0), Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if ui.is_rect_visible(rect) {
                    let p = ui.painter();
                    let bg = if resp.hovered() {
                        palette::SURFACE_2
                    } else {
                        palette::SURFACE_1
                    };
                    p.rect_filled(rect, palette::R_CTRL, bg);

                    let cy = rect.center().y;
                    let mut x = rect.left() + 10.0;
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
                    x += 14.0;

                    let round_tag = format!("Round {round_num}");
                    let tag_galley = p.layout_no_wrap(
                        round_tag,
                        FontId::monospace(11.0),
                        if resp.hovered() {
                            palette::VIOLET_TEXT
                        } else {
                            palette::TEXT_SECONDARY
                        },
                    );
                    let tag_w = tag_galley.size().x;
                    p.galley(
                        Pos2::new(x, cy - tag_galley.size().y * 0.5),
                        tag_galley,
                        Color32::WHITE,
                    );
                    x += tag_w + 8.0;

                    // Right-aligned duration.
                    let mut right_x = rect.right() - 10.0;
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

                    // Single-line preview snippet (or quiet reasoning label for collapsed thoughts).
                    let avail = (right_x - x).max(0.0);
                    if avail > 24.0 {
                        let preview = if item.is_thinking {
                            let words = item.text.split_whitespace().count();
                            format!("Reasoning · {words} words")
                        } else {
                            markdown::plain_snippet(&item.text)
                        };
                        let max_chars = ((avail / 6.5) as usize).max(8);
                        let clipped = truncate_chars(&preview, max_chars);
                        let sg = p.layout_no_wrap(
                            clipped,
                            FontId::proportional(11.8),
                            if resp.hovered() {
                                palette::TEXT_PRIMARY
                            } else {
                                palette::TEXT_MUTED
                            },
                        );
                        p.with_clip_rect(Rect::from_min_max(
                            Pos2::new(x, rect.top()),
                            Pos2::new(right_x, rect.bottom()),
                        ))
                        .galley(
                            Pos2::new(x, cy - sg.size().y * 0.5),
                            sg,
                            Color32::WHITE,
                        );
                    }
                }
                if resp.clicked() {
                    collapse.toggle(msg_key, idx);
                }
                continue;
            }

            // Expanded round card: flat `SURFACE_1` container with clickable header + `INSET_BG`
            // recessed body showing the interactive word-chunk reveal.
            let slice = reveal.slice(&rkey, &item.text);
            let mut skip_clicked = false;
            let mut header_clicked = false;

            Frame::NONE
                .fill(palette::SURFACE_1)
                .corner_radius(palette::R_CARD)
                .inner_margin(egui::Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // Header bar
                    let hdr_w = ui.available_width().max(80.0);
                    let (hdr_rect, hdr_resp) =
                        ui.allocate_exact_size(Vec2::new(hdr_w, 30.0), Sense::click());
                    if hdr_resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if hdr_resp.hovered() {
                        ui.painter().rect_filled(
                            hdr_rect,
                            CornerRadius {
                                nw: 10,
                                ne: 10,
                                sw: 0,
                                se: 0,
                            },
                            palette::SURFACE_2,
                        );
                    }
                    if ui.is_rect_visible(hdr_rect) {
                        let p = ui.painter();
                        let cy = hdr_rect.center().y;
                        let mut x = hdr_rect.left() + 11.0;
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

                        let round_tag = format!("Round {round_num}");
                        let tg = p.layout_no_wrap(
                            round_tag,
                            FontId::monospace(11.4),
                            palette::VIOLET_TEXT,
                        );
                        let tw = tg.size().x;
                        p.galley(Pos2::new(x, cy - tg.size().y * 0.5), tg, Color32::WHITE);
                        x += tw + 8.0;

                        if slice.revealing {
                            let badge = p.layout_no_wrap(
                                "Typing".into(),
                                FontId::proportional(10.5),
                                palette::VIOLET_TEXT,
                            );
                            let bw = badge.size().x + 12.0;
                            let bh = 17.0;
                            let br =
                                Rect::from_min_size(Pos2::new(x, cy - bh * 0.5), Vec2::new(bw, bh));
                            p.rect_filled(br, palette::R_CHIP, palette::VIOLET_TINT);
                            p.galley(
                                Pos2::new(br.left() + 6.0, cy - badge.size().y * 0.5),
                                badge,
                                Color32::WHITE,
                            );
                        }

                        // Right side: optional Skip pill + duration
                        let mut right_x = hdr_rect.right() - 10.0;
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
                            right_x -= dw + 8.0;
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
                                    let md_out = markdown::render(
                                        ui,
                                        t,
                                        &rkey,
                                        slice.text,
                                        copied_feedback,
                                        expanded_code,
                                    );
                                    if let Some(ck) = md_out.copied_key {
                                        out.copied_key = Some(ck);
                                    }
                                    out.clicked_links.extend(md_out.clicked_links);

                                    if slice.revealing {
                                        ui.add_space(4.0);
                                        let time_s = ui.input(|i| i.time);
                                        let alpha =
                                            crate::motion::pulse_alpha(time_s, reduce_motion);
                                        let (bar, _) = ui.allocate_exact_size(
                                            Vec2::new(10.0, 4.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            bar,
                                            CornerRadius::same(2),
                                            palette::VIOLET_TEXT.gamma_multiply(alpha),
                                        );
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
    let open = expanded_groups.contains(&group_key) || any_active;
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
                ui.allocate_exact_size(Vec2::new(hdr_w, 33.0), Sense::click());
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
                let mut x = hdr_rect.left() + 12.0;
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
                        Pos2::new(hdr_rect.right() - 12.0, cy),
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
    _t: &Tokens,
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
    let has_detail = step
        .args_preview
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || step
            .output_preview
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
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
                    if is_err {
                        if palette::flat_pill_button(
                            ui,
                            "Console",
                            FontId::proportional(11.0),
                            palette::SURFACE_2,
                            palette::SURFACE_3,
                            palette::TEXT_SECONDARY,
                            palette::TEXT_HEADING,
                            Vec2::new(8.0, 2.0),
                            CornerRadius::same(6),
                        )
                        .on_hover_text("Inspect failed tool output in Console")
                        .clicked()
                        {
                            links.push(TimelineLink::ConsoleOp {
                                op_id: step.op_id.clone().unwrap_or_default(),
                                tool: tool_name.to_string(),
                            });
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

    if open && has_detail {
        ui.horizontal(|ui| {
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
                            ui.label(RichText::new("args").color(palette::TEXT_MUTED).size(10.0));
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
                            ui.label(
                                RichText::new("output")
                                    .color(palette::TEXT_MUTED)
                                    .size(10.0),
                            );
                            ui.add(
                                Label::new(
                                    RichText::new(format_preview(out))
                                        .font(FontId::monospace(11.0))
                                        .color(palette::TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        }
                    });
                });
        });
    }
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
}
