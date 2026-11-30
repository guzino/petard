// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Message stream: asymmetric flat layout (fill-only `#141923` user blocks, flush-canvas
//! assistant prose with syntax-tinted Markdown, thinking disclosure, tool-call timeline,
//! gate-resolution audit pills, copy/reuse actions, viewport culling above 100 messages,
//! and sticky bottom with a `Jump to latest` pill).
//!
//! The `ScrollArea` spans the full page width (scrollbar flush right) and the messages sit
//! in the centered column inside it.

#[path = "markdown.rs"]
pub mod markdown;

use super::client::{is_ready_banner, ChatMessage, ChatToolStep, GateResolution};
use super::layout;
use super::reveal::{RevealTracker, REVEAL_REPAINT};
use super::timeline::{self, TimelineLink};
use crate::icons;
use crate::theme::Tokens;
use crate::transport::{PauseBoundary, PauseReason, RunSnapshot, RunState, RunSubstate};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};
use markdown::DeepLinkToken;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

/// Fill of user messages (no stroke).
pub const USER_MSG_BG: Color32 = Color32::from_rgb(0x14, 0x19, 0x23);
/// Transcript length above which viewport culling activates to keep long sessions at 60 fps.
pub const CULL_THRESHOLD: usize = 100;
const DEFAULT_EST_MSG_H: f32 = 72.0;
const CULL_OVERSCAN_PX: f32 = 420.0;
const TURN_GAP: f32 = 20.0;
const BOTTOM_PAD: f32 = 16.0;
const USER_MAX_FRAC: f32 = 0.82;
const PILL_H: f32 = 28.0;
const COPY_FLASH: Duration = Duration::from_millis(1400);

/// Deep link clicked inside markdown prose, a tool-call timeline row, or a gate audit pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDeepLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
    ReviewRev(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecisionTone {
    Approved,
    Rejected,
    Other,
}

#[derive(Debug, Clone)]
pub struct StreamState {
    /// True while the view follows new output.
    pub pin_to_bottom: bool,
    /// Scroll to the end on the next frame (pill click or a fresh send).
    pub jump_requested: bool,
    /// Message count when the user scrolled away, to tell "new output" from plain history.
    pub len_when_unpinned: usize,
    /// Vertical scroll offset seen last frame.
    pub last_offset: f32,
    /// Viewport and content heights seen last frame.
    pub last_viewport_h: f32,
    pub last_content_h: f32,
    /// Index range of messages actually rendered on the most recent frame (useful for culling).
    pub last_rendered_range: Range<usize>,
    /// Cached per-message rendered heights (including leading gap) for viewport culling.
    measured_heights: HashMap<String, f32>,
    /// Expanded thinking disclosure keys (`think:<msg_key>`).
    pub expanded_thinking: HashSet<String>,
    /// Expanded tool-group disclosure keys (`tools:<msg_key>`).
    pub expanded_groups: HashSet<String>,
    /// Expanded individual tool-step keys (`step:<msg_key>:<call_id>`).
    pub expanded_steps: HashSet<String>,
    /// Expanded long code-block keys (`code:<msg_key>:<block_idx>`).
    pub expanded_code: HashSet<String>,
    /// Expanded delegated worker cards (`deleg:<msg_key>:<agent_id>`).
    pub expanded_delegations: HashSet<String>,
    /// Live worker summaries for the currently running turn.
    pub live_agents: Vec<crate::transport::AgentRunSummary>,
    /// Most recent copy-button flash (`(key, when)`).
    pub copied_feedback: Option<(String, Instant)>,
    /// Start instant while `RunSubstate::WaitingModel` is active, for live `"Thinking Ns"`.
    pub waiting_model_since: Option<Instant>,
    /// Host run state for the active turn's status line; `None` when the host is unknown.
    pub live_run: Option<LiveRun>,
    /// True while this turn is still running. A tool-less closer then stays in progress.
    pub turn_continuing: bool,
    /// The running tool step (`id` or name) and when the stream first saw it running.
    running_step: Option<(String, Instant)>,
    /// User message text queued for composer reuse when the user clicks `Reuse`.
    pending_reuse: Option<String>,
    /// Deep links clicked during the current frame, drained by `main.rs`.
    pending_links: Vec<StreamDeepLink>,
    /// Incremental reveal tracker for newly arriving assistant text responses.
    pub reveal: RevealTracker,
}

impl Default for StreamState {
    fn default() -> Self {
        Self {
            pin_to_bottom: true,
            jump_requested: false,
            len_when_unpinned: 0,
            last_offset: 0.0,
            last_viewport_h: 0.0,
            last_content_h: 0.0,
            last_rendered_range: 0..0,
            measured_heights: HashMap::new(),
            expanded_thinking: HashSet::new(),
            expanded_groups: HashSet::new(),
            expanded_steps: HashSet::new(),
            expanded_code: HashSet::new(),
            expanded_delegations: HashSet::new(),
            live_agents: Vec::new(),
            copied_feedback: None,
            waiting_model_since: None,
            live_run: None,
            turn_continuing: false,
            running_step: None,
            pending_reuse: None,
            pending_links: Vec::new(),
            reveal: RevealTracker::default(),
        }
    }
}

impl StreamState {
    pub fn request_jump(&mut self) {
        self.jump_requested = true;
        self.pin_to_bottom = true;
    }

    /// Updates pinning from the scroll view's last geometry.
    pub fn observe(&mut self, offset_y: f32, viewport_h: f32, content_h: f32, msg_count: usize) {
        self.last_offset = offset_y;
        self.last_viewport_h = viewport_h;
        self.last_content_h = content_h;
        let at_bottom = layout::is_at_bottom(offset_y, viewport_h, content_h);
        if self.pin_to_bottom && !at_bottom {
            self.len_when_unpinned = msg_count;
        }
        self.pin_to_bottom = at_bottom;
    }

    /// Offset that shows the end of last frame's content.
    pub fn max_offset(&self) -> f32 {
        (self.last_content_h - self.last_viewport_h).max(0.0)
    }

    pub fn has_new_output(&self, msg_count: usize) -> bool {
        !self.pin_to_bottom && msg_count > self.len_when_unpinned
    }

    /// Syncs the live `"Thinking Ns"` timer with `RunSubstate::WaitingModel`.
    pub fn sync_waiting_model(&mut self, waiting: bool) {
        match (waiting, self.waiting_model_since.is_some()) {
            (true, false) => self.waiting_model_since = Some(Instant::now()),
            (false, true) => self.waiting_model_since = None,
            _ => {}
        }
    }

    /// Copies what the active turn's status line needs from the latest run snapshot.
    pub fn sync_live_run(&mut self, run: Option<&RunSnapshot>) {
        self.live_run = run.map(|r| LiveRun {
            state: r.state,
            substate: r.substate,
            used: r.rounds.used,
            budget: r.rounds.budget,
            nudge: r.rounds.nudge,
            pause: r
                .pause
                .as_ref()
                .filter(|_| matches!(r.state, RunState::Paused | RunState::Pausing))
                .map(|p| LivePause {
                    reason: p.reason,
                    boundary: p.boundary,
                    tool: p.tool.clone().filter(|s| !s.is_empty()),
                    target: p
                        .memory_preview
                        .as_ref()
                        .map(|m| {
                            let addr = if m.addr_hex.is_empty() {
                                format!("0x{:x}", m.addr)
                            } else {
                                m.addr_hex.clone()
                            };
                            format!("{addr} +{} B", m.len)
                        })
                        .or_else(|| {
                            Some(p.summary.split_whitespace().collect::<Vec<_>>().join(" "))
                                .filter(|s| !s.is_empty())
                        }),
                }),
        });
    }

    pub fn take_pending_reuse(&mut self) -> Option<String> {
        self.pending_reuse.take()
    }

    pub fn take_pending_links(&mut self) -> Vec<StreamDeepLink> {
        std::mem::take(&mut self.pending_links)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StreamGeom {
    pub col_w: f32,
    pub side_pad: f32,
}

/// Computes the contiguous message index range overlapping the visible scroll window plus
/// `overscan_px` above and below, returning `(range, top_spacer_px, bottom_spacer_px)`.
pub fn compute_cull_window(
    heights: &[f32],
    scroll_y: f32,
    viewport_h: f32,
    overscan_px: f32,
) -> (Range<usize>, f32, f32) {
    if heights.is_empty() {
        return (0..0, 0.0, 0.0);
    }
    let vp_h = viewport_h.max(200.0);
    let min_y = (scroll_y - overscan_px).max(0.0);
    let max_y = scroll_y + vp_h + overscan_px;

    let mut y = 0.0_f32;
    let mut start = heights.len();
    let mut end = 0usize;
    let mut top_spacer = 0.0_f32;
    let mut bottom_spacer = 0.0_f32;

    for (idx, &h) in heights.iter().enumerate() {
        let item_top = y;
        let item_bot = y + h.max(1.0);
        if item_bot < min_y {
            top_spacer += h.max(1.0);
        } else if item_top <= max_y {
            if start == heights.len() {
                start = idx;
            }
            end = idx + 1;
        } else {
            bottom_spacer += h.max(1.0);
        }
        y = item_bot;
    }

    if start >= end {
        // Fallback: anchor to the last message so the viewport is never blank.
        let last = heights.len() - 1;
        let top: f32 = heights[..last].iter().map(|h| h.max(1.0)).sum();
        return (last..heights.len(), top, 0.0);
    }

    (start..end, top_spacer, bottom_spacer)
}

pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    session_id: &str,
    messages: &[ChatMessage],
    geom: StreamGeom,
    state: &mut StreamState,
) {
    let jump = std::mem::take(&mut state.jump_requested);
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("agents_chat_log", session_id))
        .auto_shrink([false, false])
        .stick_to_bottom(true);
    if jump {
        // Jump without animation to last frame's end: an animated scroll reads back as
        // "not at bottom" and unpins again, and egui does not clamp an oversized offset.
        area = area.vertical_scroll_offset(state.max_offset());
    }
    let last_assistant_idx = messages
        .iter()
        .rposition(|m| m.role != "user" && m.role != "system");

    let reduce_motion = crate::motion::reduce_motion();
    let now = Instant::now();
    state.reveal.prepare_frame(
        session_id,
        messages.iter().enumerate().filter_map(|(i, m)| {
            if is_ready_banner(m) {
                return None;
            }
            let is_asst = m.role != "user" && m.role != "system";
            let last = Some(i) == last_assistant_idx;
            let open_promise = last && state.turn_continuing && is_open_promise(m);
            let in_progress = m.is_placeholder() || open_promise || m.is_steer_segment();
            Some((msg_key(i, m), is_asst, in_progress, m.text.as_str()))
        }),
        now,
        reduce_motion,
    );

    let (render_range, top_spacer, bottom_spacer) = if messages.len() > CULL_THRESHOLD {
        let est_heights: Vec<f32> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let key = msg_key(i, m);
                state
                    .measured_heights
                    .get(&key)
                    .copied()
                    .unwrap_or(DEFAULT_EST_MSG_H + TURN_GAP)
            })
            .collect();
        let total_est: f32 = est_heights.iter().sum();
        let vp_h = if state.last_viewport_h > 1.0 {
            state.last_viewport_h
        } else {
            ui.available_height().max(240.0)
        };
        let scroll_y = if state.pin_to_bottom || jump {
            (total_est - vp_h).max(0.0)
        } else {
            state.last_offset
        };
        compute_cull_window(&est_heights, scroll_y, vp_h, CULL_OVERSCAN_PX)
    } else {
        (0..messages.len(), 0.0, 0.0)
    };
    state.last_rendered_range = render_range.clone();

    let out = area.show(ui, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(geom.side_pad);
            ui.vertical(|ui| {
                ui.set_width(geom.col_w);
                ui.spacing_mut().item_spacing.y = 6.0;
                if top_spacer > 0.0 {
                    ui.add_space(top_spacer);
                }
                let first_shown = messages.iter().position(|m| !is_ready_banner(m));
                for i in render_range.clone() {
                    let msg = &messages[i];
                    if is_ready_banner(msg) {
                        state.measured_heights.insert(msg_key(i, msg), 0.0);
                        continue;
                    }
                    let before_y = ui.cursor().top();
                    ui.add_space(if Some(i) == first_shown {
                        12.0
                    } else {
                        TURN_GAP
                    });
                    let last = Some(i) == last_assistant_idx;
                    // A tool-less "I'll investigate" / "I'll fix" closer is not the end of the
                    // turn while the host is still continuing it.
                    let open_promise = last && state.turn_continuing && is_open_promise(msg);
                    let is_active_assistant = last
                        && (msg.is_placeholder()
                            || open_promise
                            || state.waiting_model_since.is_some());
                    message(ui, t, i, msg, geom.col_w, is_active_assistant, state);
                    let measured = (ui.cursor().top() - before_y).max(16.0);
                    state.measured_heights.insert(msg_key(i, msg), measured);
                }
                if bottom_spacer > 0.0 {
                    ui.add_space(bottom_spacer);
                }
                ui.add_space(BOTTOM_PAD);
            });
        });
    });
    if state.reveal.has_active() {
        ui.ctx().request_repaint_after(REVEAL_REPAINT);
    } else if state.waiting_model_since.is_some() || state.running_step.is_some() {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
    state.observe(
        out.state.offset.y,
        out.inner_rect.height(),
        out.content_size.y,
        messages.len(),
    );
    if !state.pin_to_bottom
        && jump_pill(
            ui,
            t,
            out.inner_rect,
            state.has_new_output(messages.len()) || state.reveal.has_active(),
        )
    {
        state.request_jump();
        ui.ctx().request_repaint();
    }
}

fn msg_key(idx: usize, msg: &ChatMessage) -> String {
    if msg.id > 0 {
        format!("id:{}", msg.id)
    } else {
        format!("idx:{idx}")
    }
}

fn message(
    ui: &mut Ui,
    t: &Tokens,
    idx: usize,
    msg: &ChatMessage,
    col_w: f32,
    is_active_assistant: bool,
    state: &mut StreamState,
) {
    let key = msg_key(idx, msg);
    match msg.role.as_str() {
        "user" => user_message(ui, t, &key, msg, col_w, state),
        "system" => {
            ui.add(Label::new(RichText::new(&msg.text).color(t.muted).size(12.0)).wrap());
        }
        _ => assistant_message(ui, t, &key, msg, is_active_assistant, state),
    }
}

/// `(floor, ceiling)` for a user bubble in a column of `col_w`.
///
/// A minimized window reports a column of 0 or a few points. The 48 pt floor must
/// not sit above that ceiling: `f32::clamp` panics when `min > max`.
fn user_bubble_span(col_w: f32) -> (f32, f32) {
    let col_w = if col_w.is_finite() {
        col_w.max(0.0)
    } else {
        0.0
    };
    let max_w = (col_w * USER_MAX_FRAC).max(120.0).min(col_w);
    let floor = 48.0_f32.min(max_w);
    (floor, max_w)
}

fn user_message(
    ui: &mut Ui,
    t: &Tokens,
    key: &str,
    msg: &ChatMessage,
    col_w: f32,
    state: &mut StreamState,
) {
    let (floor, max_w) = user_bubble_span(col_w);
    let font = FontId::proportional(13.0);
    let text_w = ui
        .fonts(|f| {
            f.layout(
                msg.text.clone(),
                font.clone(),
                t.ink,
                (max_w - 24.0).max(0.0),
            )
        })
        .size()
        .x;
    let badge = user_status_badge(msg, t);
    let badge_w = badge.map_or(0.0, |(label, _)| {
        ui.fonts(|f| {
            f.layout_no_wrap(label.to_string(), FontId::monospace(10.0), t.ink)
                .size()
                .x
        }) + 12.0
    });
    let pill_w = (text_w.max(badge_w) + 24.0).clamp(floor, max_w.max(floor));
    let inner_w = (pill_w - 24.0).max(0.0);
    let left_gap = (col_w - pill_w).max(0.0);

    ui.horizontal_top(|ui| {
        ui.add_space(left_gap);
        Frame::NONE
            .fill(USER_MSG_BG)
            .corner_radius(CornerRadius {
                nw: 10,
                ne: 4,
                sw: 10,
                se: 10,
            })
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                // Stacked, not side by side: the parent row is horizontal, and a pill beside
                // the text would squeeze the text to a few characters per line.
                ui.vertical(|ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 5.0;
                    if let Some((label, color)) = badge {
                        steer_pill(ui, label, color);
                    }
                    ui.add(Label::new(RichText::new(&msg.text).font(font).color(t.ink)).wrap());
                });
            });
    });

    // Quiet right-aligned Copy + Reuse action strip beneath the user message. A fixed-height
    // allocation: `with_layout` here would center the strip in all remaining scroll height.
    let strip_h = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        Vec2::new(col_w, strip_h),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let copy_key = format!("user_copy:{key}");
            let just_copied = state
                .copied_feedback
                .as_ref()
                .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
            if copy_action_button(ui, t, just_copied, t.bg_deep, "Copy prompt") {
                ui.ctx().copy_text(msg.text.clone());
                state.copied_feedback = Some((copy_key, Instant::now()));
            }
            let reuse = ui
                .add(
                    egui::Button::new(RichText::new("Reuse").size(10.5).color(t.muted))
                        .frame(false),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Load prompt into composer");
            if reuse.clicked() {
                state.pending_reuse = Some(msg.text.clone());
            }
        },
    );
}

fn steer_pill(ui: &mut Ui, label: &str, color: Color32) {
    Frame::NONE
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.38)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(label)
                        .font(FontId::monospace(10.0))
                        .color(color),
                )
                .extend(),
            );
        });
}

fn user_status_badge(msg: &ChatMessage, t: &Tokens) -> Option<(&'static str, Color32)> {
    match msg.status.as_deref() {
        Some("steer") => Some(("Steer", t.cyan)),
        Some("steer_undelivered") => Some(("Steer (undelivered)", t.amber)),
        Some("review") => Some(("Review feedback", t.purple)),
        _ => None,
    }
}

/// Formats one host `GateResolution` into a compact 1-line audit pill label + tone.
/// The host only records Mutation Gate resolutions, where F10 (Step) releases the gated
/// write exactly like Approve, so `stepped` reads as `Approved`.
pub fn format_gate_resolution(gr: &GateResolution) -> (String, GateDecisionTone) {
    let raw_decision = gr.decision.as_deref().unwrap_or("resolved");
    let lower = raw_decision.to_ascii_lowercase();
    let (verb, tone) = match lower.as_str() {
        "approve" | "approved" | "step" | "stepped" => ("Approved", GateDecisionTone::Approved),
        "reject" | "rejected" | "deny" | "denied" => ("Rejected", GateDecisionTone::Rejected),
        "resume" | "resumed" => ("Resumed", GateDecisionTone::Approved),
        _ => (raw_decision, GateDecisionTone::Other),
    };

    let mut parts = vec![verb.to_string()];
    if let Some(tool) = gr.tool.as_deref().filter(|s| !s.is_empty()) {
        parts.push(tool.to_string());
    }
    if let Some((addr_str, _)) = parse_gate_addr(gr) {
        if let Some(len) = gr.len.filter(|&n| n > 0) {
            parts.push(format!("{addr_str} ({len}B)"));
        } else {
            parts.push(addr_str);
        }
    } else if let Some(summary) = gr.summary.as_deref().filter(|s| !s.is_empty()) {
        parts.push(summary.to_string());
    }

    (parts.join(" "), tone)
}

fn parse_gate_addr(gr: &GateResolution) -> Option<(String, u64)> {
    let val = gr.addr.as_ref()?;
    if let Some(n) = val.as_u64() {
        return Some((format!("0x{n:x}"), n));
    }
    let s = val.as_str()?.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if let Ok(n) = u64::from_str_radix(hex, 16) {
            return Some((s.to_string(), n));
        }
    }
    None
}

fn render_gate_resolutions(
    ui: &mut Ui,
    t: &Tokens,
    resolutions: &[GateResolution],
    pending_links: &mut Vec<StreamDeepLink>,
) {
    if resolutions.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        for gr in resolutions {
            let (label, tone) = format_gate_resolution(gr);
            let accent = match tone {
                GateDecisionTone::Approved => t.ok,
                GateDecisionTone::Rejected => t.danger,
                GateDecisionTone::Other => t.amber,
            };
            let addr_link = parse_gate_addr(gr);
            let op_link = gr.op_id.as_deref().filter(|s| !s.is_empty());
            let clickable = addr_link.is_some() || op_link.is_some();

            let resp = Frame::NONE
                .fill(accent.gamma_multiply(0.11))
                .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.38)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 3.0, accent);
                        ui.add(
                            Label::new(
                                RichText::new(&label)
                                    .font(FontId::monospace(10.5))
                                    .color(accent),
                            )
                            .sense(if clickable {
                                Sense::click()
                            } else {
                                Sense::hover()
                            }),
                        )
                    })
                    .inner
                })
                .inner;

            if clickable {
                let tip = if addr_link.is_some() {
                    "Inspect gated address in Memory"
                } else {
                    "Reveal gated op in Console"
                };
                let resp = resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tip);
                if resp.clicked() {
                    if let Some((raw, addr)) = addr_link {
                        pending_links.push(StreamDeepLink::MemoryAddr { raw, addr });
                    } else if let Some(op_id) = op_link {
                        pending_links.push(StreamDeepLink::ConsoleOp {
                            op_id: op_id.to_string(),
                            tool: gr.tool.clone().unwrap_or_default(),
                        });
                    }
                }
            }
        }
    });
}

fn assistant_message(
    ui: &mut Ui,
    t: &Tokens,
    key: &str,
    msg: &ChatMessage,
    is_active_assistant: bool,
    state: &mut StreamState,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new("Petard").color(t.purple).strong().size(11.5));
        if let Some(model) = msg.model.as_deref().filter(|m| !m.is_empty()) {
            ui.label(RichText::new(model).color(t.muted).size(11.0));
        }
    });

    let waiting_elapsed = if is_active_assistant {
        state.waiting_model_since.map(|at| at.elapsed())
    } else {
        None
    };

    let tl_links = timeline::show_rich(
        ui,
        t,
        key,
        msg,
        waiting_elapsed,
        &mut state.expanded_thinking,
        &mut state.expanded_groups,
        &mut state.expanded_steps,
    );
    for link in tl_links {
        match link {
            TimelineLink::MemoryAddr { raw, addr } => {
                state
                    .pending_links
                    .push(StreamDeepLink::MemoryAddr { raw, addr });
            }
            TimelineLink::ConsoleOp { op_id, tool } => {
                state
                    .pending_links
                    .push(StreamDeepLink::ConsoleOp { op_id, tool });
            }
        }
    }

    let live_delegations: &[crate::transport::AgentRunSummary] = if !msg.delegations.is_empty() {
        &msg.delegations
    } else if is_active_assistant {
        &state.live_agents
    } else {
        &[]
    };
    if !live_delegations.is_empty() {
        render_delegations(
            ui,
            t,
            key,
            live_delegations,
            &mut state.expanded_delegations,
        );
    }

    render_gate_resolutions(ui, t, &msg.gate_resolutions, &mut state.pending_links);

    // Placeholders and an open promise closer share the live line. A stopped turn, a
    // round cap, or a real answer still takes the markdown path below.
    let in_progress = msg.is_placeholder()
        || (is_active_assistant && state.turn_continuing && is_open_promise(msg));
    if in_progress {
        let live = if is_active_assistant {
            let step_key =
                running_step(msg).map(|s| s.id.clone().unwrap_or_else(|| s.name.clone()));
            if state.running_step.as_ref().map(|(k, _)| k) != step_key.as_ref() {
                state.running_step = step_key.map(|k| (k, Instant::now()));
            }
            let elapsed =
                waiting_elapsed.or_else(|| state.running_step.as_ref().map(|(_, at)| at.elapsed()));
            state
                .live_run
                .as_ref()
                .and_then(|run| live_status_line(run, msg, elapsed))
        } else {
            None
        };
        let text = live.unwrap_or_else(|| placeholder_fallback(&msg.text).to_string());
        ui.add(Label::new(RichText::new(text).size(13.5).color(t.muted).italics()).wrap());
    } else if msg.is_steer_segment() {
        ui.add(Label::new(RichText::new(&msg.text).size(12.0).color(t.muted).italics()).wrap());
    } else {
        let reveal_slice = state.reveal.slice(key, &msg.text);
        let md_out = markdown::render(
            ui,
            t,
            key,
            reveal_slice.text,
            state.copied_feedback.as_ref(),
            &mut state.expanded_code,
        );
        if let Some(copied) = md_out.copied_key {
            state.copied_feedback = Some((copied, Instant::now()));
        }
        for tok in md_out.clicked_links {
            match tok {
                DeepLinkToken::Address { raw, addr } => {
                    state
                        .pending_links
                        .push(StreamDeepLink::MemoryAddr { raw, addr });
                }
                DeepLinkToken::OpId(op_id) => {
                    state.pending_links.push(StreamDeepLink::ConsoleOp {
                        op_id,
                        tool: String::new(),
                    });
                }
                DeepLinkToken::ReviewRev { rev, .. } => {
                    state.pending_links.push(StreamDeepLink::ReviewRev(rev));
                }
            }
        }

        if reveal_slice.revealing {
            // Subtle Obsidian-Neon streaming caret + one-click Skip while revealing.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let time_s = ui.input(|i| i.time);
                let alpha = crate::motion::pulse_alpha(time_s, crate::motion::reduce_motion());
                let (caret_rect, _) = ui.allocate_exact_size(Vec2::new(3.0, 12.0), Sense::hover());
                ui.painter().rect_filled(
                    caret_rect,
                    CornerRadius::same(1),
                    t.cyan.gamma_multiply(alpha),
                );
                let skip = ui
                    .add(
                        egui::Button::new(RichText::new("Skip").size(10.5).color(t.muted))
                            .frame(false),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Show full response immediately");
                if skip.clicked() {
                    state.reveal.finish_key(key);
                    ui.ctx().request_repaint();
                }
            });
        } else {
            // Quiet assistant footer: Copy button + rounds/duration/usage metadata.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let copy_key = format!("asst_copy:{key}");
                let just_copied = state
                    .copied_feedback
                    .as_ref()
                    .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                if copy_action_button(ui, t, just_copied, t.bg_deep, "Copy response") {
                    ui.ctx().copy_text(msg.text.clone());
                    state.copied_feedback = Some((copy_key, Instant::now()));
                }
                if let Some(meta) = assistant_footer_meta(msg) {
                    ui.label(
                        RichText::new(meta)
                            .font(FontId::monospace(10.5))
                            .color(t.muted),
                    );
                }
            });
        }
    }
}

/// Run fields behind the active turn's status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    pub state: RunState,
    pub substate: Option<RunSubstate>,
    pub used: u32,
    pub budget: u32,
    pub nudge: u32,
    /// What the run is paused on; only set while pausing or paused.
    pub pause: Option<LivePause>,
}

/// The pause behind a paused run, reduced to what one status line can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePause {
    pub reason: PauseReason,
    pub boundary: PauseBoundary,
    pub tool: Option<String>,
    /// Gated write target such as `0x1000 +4 B`, else the host's one-line call summary.
    pub target: Option<String>,
}

const STATUS_DETAIL_MAX: usize = 60;

fn running_step(msg: &ChatMessage) -> Option<&ChatToolStep> {
    msg.tool_steps
        .iter()
        .rev()
        .find(|s| s.status.as_deref() == Some("running") && !s.name.is_empty())
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{}...", head.trim_end())
    }
}

/// Tool-less closer that promises more work (`I'll investigate`, `I'll fix`, and the
/// `I will` / `Let me` forms). A second paragraph, a fenced block, or a long writeup is
/// the answer, so it stays on screen.
pub fn promise_closer_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains("```") || trimmed.contains("\n\n") {
        return false;
    }
    if trimmed.chars().count() > 280 {
        return false;
    }
    let line = trimmed
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .replace('\u{2019}', "'");
    let line = line.trim_start_matches(['*', '_', '#', '-', '>', ' ', '"']);
    let lower = line.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("i'll ")
        .or_else(|| lower.strip_prefix("i will "))
        .or_else(|| lower.strip_prefix("let me "));
    let Some(rest) = rest else {
        return false;
    };
    let verb = rest.split_whitespace().next().unwrap_or("");
    let verb = verb.trim_end_matches(['.', ',', '!', ':', ';', '?']);
    matches!(verb, "investigate" | "investigating" | "fix" | "fixing")
}

/// Assistant text that must not read as the end of a turn the host is still running.
fn is_open_promise(msg: &ChatMessage) -> bool {
    if msg.role != "assistant" || !promise_closer_text(&msg.text) {
        return false;
    }
    !matches!(
        msg.status.as_deref(),
        Some("stopped" | "error" | "segment" | "steer" | "steer_undelivered" | "review" | "system")
    )
}

/// Host placeholder text to show when there is no live run state. Host turn shells (including
/// the older `Running model tool loop against control` copy) and a tool-less promise closer
/// read as a neutral `Working...`.
pub fn placeholder_fallback(text: &str) -> &str {
    if text.starts_with("Running model")
        || text.starts_with("Running stub")
        || promise_closer_text(text)
    {
        "Working..."
    } else {
        text
    }
}

/// What the active turn is doing right now, for the line under its timeline, for example
/// `Running exec_test: filter=issue_98... (round 12 / 8 +4, 6s)` or
/// `Waiting for your approval: write_memory 0x1000 +4 B... (round 3 / 8)`. A model wait is
/// shorter: `Waiting...  8, 5s` keeps the round count and elapsed seconds. `elapsed` is how
/// long the current model wait or tool call has run. `None` once the run is no longer in a
/// turn, so the placeholder fallback shows instead.
pub fn live_status_line(
    run: &LiveRun,
    msg: &ChatMessage,
    elapsed: Option<Duration>,
) -> Option<String> {
    let running_tool = || {
        running_step(msg).map(|s| match timeline::step_inline_text(s) {
            Some(detail) => format!("Running {}: {}", s.name, clip(&detail, STATUS_DETAIL_MAX)),
            None => format!("Running {}", s.name),
        })
    };
    let paused = |p: &LivePause| {
        let call = [p.tool.as_deref(), p.target.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let call = clip(&call, STATUS_DETAIL_MAX);
        match (p.reason, p.boundary) {
            (PauseReason::MutationGate, _) if call.is_empty() => {
                "Waiting for your approval".to_string()
            }
            (PauseReason::MutationGate, _) => format!("Waiting for your approval: {call}"),
            (PauseReason::Proposal, _) => "Waiting for your review".to_string(),
            (_, PauseBoundary::RoundEnd) => "Paused at round end".to_string(),
            (_, b) => match p.tool.as_deref() {
                Some(tool) => format!("Paused {} {tool}", b.prefix()),
                None => "Paused".to_string(),
            },
        }
    };
    let activity = match (run.state, run.substate) {
        (RunState::Pausing, _) => "Pausing".to_string(),
        (RunState::Paused, _) => run.pause.as_ref().map_or_else(|| "Paused".into(), paused),
        (RunState::Stopping, _) => "Stopping".to_string(),
        (RunState::Running, Some(RunSubstate::WaitingModel)) => {
            return Some(model_wait_line(run, elapsed));
        }
        (RunState::Running, Some(RunSubstate::WaitingTool)) => {
            running_tool().unwrap_or_else(|| "Running tools".into())
        }
        (RunState::Running, Some(RunSubstate::Interrupting)) => "Interrupting the target".into(),
        (RunState::Running, Some(RunSubstate::Starting)) => "Starting the turn".into(),
        (RunState::Running, _) => running_tool().unwrap_or_else(|| "Working".into()),
        (RunState::Idle | RunState::AwaitingReview | RunState::Error, _) => return None,
    };
    let timed = matches!(run.state, RunState::Running);
    let mut meta = Vec::new();
    match (run.used, run.nudge) {
        (0, _) => {}
        (used, 0) => meta.push(format!("round {used} / {}", run.budget)),
        (used, nudge) => meta.push(format!("round {used} / {} +{nudge}", run.budget)),
    }
    if let Some(secs) = elapsed.map(|d| d.as_secs()).filter(|s| timed && *s >= 1) {
        meta.push(format!("{secs}s"));
    }
    Some(if meta.is_empty() {
        format!("{activity}...")
    } else {
        format!("{activity}... ({})", meta.join(", "))
    })
}

/// Model wait: `Waiting...  8, 5s`. Round count and elapsed seconds stay. The budget,
/// the word "round", and the parentheses do not.
fn model_wait_line(run: &LiveRun, elapsed: Option<Duration>) -> String {
    let mut parts = Vec::new();
    match (run.used, run.nudge) {
        (0, _) => {}
        (used, 0) => parts.push(used.to_string()),
        (used, nudge) => parts.push(format!("{used} +{nudge}")),
    }
    if let Some(secs) = elapsed.map(|d| d.as_secs()).filter(|s| *s >= 1) {
        parts.push(format!("{secs}s"));
    }
    if parts.is_empty() {
        "Waiting...".into()
    } else {
        format!("Waiting...  {}", parts.join(", "))
    }
}

/// Formats optional assistant footer metadata (`rounds`, `duration_ms`, token `usage`).
pub fn assistant_footer_meta(msg: &ChatMessage) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(rounds) = msg.rounds.filter(|&r| r > 0) {
        let noun = if rounds == 1 { "round" } else { "rounds" };
        parts.push(format!("{rounds} {noun}"));
    }
    if let Some(ms) = msg.duration_ms.filter(|&m| m > 0) {
        if ms >= 1000 {
            parts.push(format!("{:.1}s", ms as f32 / 1000.0));
        } else {
            parts.push(format!("{ms} ms"));
        }
    }
    if let Some(u) = msg.usage.filter(|u| u.total_tokens > 0) {
        parts.push(format!("{} tok", u.total_tokens));
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

fn copy_action_button(
    ui: &mut Ui,
    t: &Tokens,
    just_copied: bool,
    bg_fill: Color32,
    tip: &str,
) -> bool {
    let label = if just_copied { "Copied" } else { "Copy" };
    let color = if just_copied { t.ok } else { t.muted };
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let (icon_rect, icon_resp) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::click());
        icons::paint_copy_icon(ui.painter(), icon_rect.center(), color, bg_fill);
        let btn = ui
            .add(egui::Button::new(RichText::new(label).size(10.5).color(color)).frame(false))
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip);
        if btn.clicked() || icon_resp.clicked() {
            clicked = true;
        }
    });
    clicked
}

/// Collapsible obsidian-silk Agent Run Cards for delegated worker agents.
fn render_delegations(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    delegations: &[crate::transport::AgentRunSummary],
    expanded: &mut HashSet<String>,
) {
    for d in delegations {
        let card_key = format!("deleg:{msg_key}:{}", d.agent_id);
        let is_open = expanded.contains(&card_key);
        let dot_color = match d.status.as_str() {
            "running" | "waiting_gate" => t.cyan,
            "completed" => t.ok,
            "failed" => t.danger,
            _ => t.muted,
        };
        let fill = if d.holds_debugger_lease {
            crate::shell::CONTROL_SELECTED_BG
        } else {
            crate::shell::CONTROL_BG
        };
        egui::Frame::NONE
            .fill(fill)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(crate::shell::ISLAND_RADIUS))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let hdr = ui
                    .horizontal(|ui| {
                        let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 3.2, dot_color);
                        ui.label(RichText::new(&d.agent_id).size(11.5).strong().color(t.ink));
                        ui.label(RichText::new(&d.role).size(11.0).color(t.muted));
                        if d.holds_debugger_lease {
                            egui::Frame::NONE
                                .fill(t.purple.gamma_multiply(0.25))
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("DBG").size(9.5).strong().color(t.purple),
                                    );
                                });
                        }
                        if d.rounds_budget > 0 {
                            ui.label(
                                RichText::new(format!("{}/{}", d.rounds_used, d.rounds_budget))
                                    .size(10.5)
                                    .monospace()
                                    .color(t.muted),
                            );
                        }
                        if let Some(tool) = d.active_tool.as_deref() {
                            ui.label(RichText::new(tool).size(10.5).monospace().color(t.cyan));
                        }
                    })
                    .response
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                if hdr.clicked() {
                    if is_open {
                        expanded.remove(&card_key);
                    } else {
                        expanded.insert(card_key.clone());
                    }
                }
                if !d.task_summary.is_empty() && !is_open {
                    ui.add(
                        Label::new(RichText::new(&d.task_summary).size(11.0).color(t.muted))
                            .truncate(),
                    );
                }
                if is_open {
                    ui.add_space(4.0);
                    if !d.task_summary.is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(format!("Task: {}", d.task_summary))
                                    .size(11.0)
                                    .color(t.muted),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(summary) = d.summary.as_deref().filter(|s| !s.is_empty()) {
                        ui.add(Label::new(RichText::new(summary).size(11.5).color(t.ink)).wrap());
                    }
                    if let Some(err) = d.error.as_deref().filter(|s| !s.is_empty()) {
                        ui.add(Label::new(RichText::new(err).size(11.5).color(t.danger)).wrap());
                    }
                    if !d.touched_files.is_empty() || !d.evidence_node_ids.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "files: {} · evidence: {}",
                                d.touched_files.len(),
                                d.evidence_node_ids.len()
                            ))
                            .size(10.5)
                            .monospace()
                            .color(t.muted),
                        );
                    }
                }
            });
        ui.add_space(4.0);
    }
}

/// Floating pill centered above the bottom of the stream; returns true when clicked.
fn jump_pill(ui: &mut Ui, t: &Tokens, stream: Rect, new_output: bool) -> bool {
    let label = if new_output {
        "New output"
    } else {
        "Jump to latest"
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), t.ink);
    let w = galley.size().x + 40.0;
    let rect = Rect::from_center_size(
        egui::pos2(stream.center().x, stream.bottom() - 12.0 - PILL_H * 0.5),
        Vec2::new(w, PILL_H),
    );
    let resp = ui
        .interact(rect, ui.id().with("agents_jump_latest"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let border = if new_output {
        t.cyan.gamma_multiply(0.55)
    } else {
        t.border
    };
    let fill = if resp.hovered() {
        t.bg_elevated.gamma_multiply(1.25)
    } else {
        t.bg_elevated
    };
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(14),
        fill,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    let icon_c = egui::pos2(rect.left() + 16.0, rect.center().y);
    if new_output {
        p.circle_filled(egui::pos2(rect.left() + 8.0, rect.center().y), 2.5, t.cyan);
    }
    icons::paint_scroll_down(p, icon_c, t.ink);
    p.galley(
        egui::pos2(rect.left() + 28.0, rect.center().y - galley.size().y * 0.5),
        galley,
        t.ink,
    );
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::client::{ChatToolStep, ThinkingSegment, TokenUsage};
    use crate::transport::{MemoryPreview, PauseInfo};

    fn live(state: RunState, substate: Option<RunSubstate>, used: u32, nudge: u32) -> LiveRun {
        LiveRun {
            state,
            substate,
            used,
            budget: 8,
            nudge,
            pause: None,
        }
    }

    fn running_placeholder(steps: &[(&str, &str)]) -> ChatMessage {
        let mut msg = ChatMessage::local("assistant", "Running model turn...");
        msg.status = Some("running".into());
        msg.tool_steps = steps
            .iter()
            .map(|(name, status)| ChatToolStep {
                name: (*name).into(),
                status: Some((*status).into()),
                ..Default::default()
            })
            .collect();
        msg
    }

    #[test]
    fn live_status_line_names_the_running_tool_and_round() {
        let msg = running_placeholder(&[("workspace_patch", "ok"), ("exec_test", "running")]);
        let run = |sub, used, nudge| live(RunState::Running, sub, used, nudge);
        let line = |r: &LiveRun, m: &ChatMessage| live_status_line(r, m, None);
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingTool), 12, 4), &msg).as_deref(),
            Some("Running exec_test... (round 12 / 8 +4)")
        );
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingModel), 5, 0), &msg).as_deref(),
            Some("Waiting...  5")
        );
        assert_eq!(
            line(&run(Some(RunSubstate::Starting), 0, 0), &msg).as_deref(),
            Some("Starting the turn...")
        );
        let idle_tools = running_placeholder(&[("exec_test", "ok")]);
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingTool), 3, 0), &idle_tools).as_deref(),
            Some("Running tools... (round 3 / 8)")
        );
        assert_eq!(
            line(&run(None, 3, 0), &idle_tools).as_deref(),
            Some("Working... (round 3 / 8)")
        );
        assert_eq!(
            line(&live(RunState::Paused, None, 2, 0), &msg).as_deref(),
            Some("Paused... (round 2 / 8)")
        );
        for done in [RunState::Idle, RunState::AwaitingReview, RunState::Error] {
            assert_eq!(line(&live(done, None, 9, 1), &msg), None, "{done:?}");
        }
        assert!(line(&run(Some(RunSubstate::WaitingTool), 12, 4), &msg)
            .unwrap()
            .is_ascii());
    }

    #[test]
    fn live_status_line_shows_tool_detail_and_elapsed_time() {
        let mut msg = running_placeholder(&[("exec_test", "running")]);
        msg.tool_steps[0].args_preview = Some(r#"{"filter":"issue_98_lib_"}"#.into());
        let wait = live(RunState::Running, Some(RunSubstate::WaitingTool), 4, 0);
        assert_eq!(
            live_status_line(&wait, &msg, Some(Duration::from_millis(6400))).as_deref(),
            Some(r#"Running exec_test: {"filter":"issue_98_lib_"}... (round 4 / 8, 6s)"#)
        );
        msg.tool_steps[0].summary = Some(format!("cargo test {}", "x".repeat(200)));
        let clipped = live_status_line(&wait, &msg, None).unwrap();
        assert!(clipped.starts_with("Running exec_test: cargo test xxx"));
        assert!(clipped.len() < 110, "{clipped}");

        let model = live(RunState::Running, Some(RunSubstate::WaitingModel), 5, 0);
        assert_eq!(
            live_status_line(&model, &msg, Some(Duration::from_millis(300))).as_deref(),
            Some("Waiting...  5")
        );
        assert_eq!(
            live_status_line(&model, &msg, Some(Duration::from_secs(12))).as_deref(),
            Some("Waiting...  5, 12s")
        );
        let at_cap = live(RunState::Running, Some(RunSubstate::WaitingModel), 8, 0);
        assert_eq!(
            live_status_line(&at_cap, &msg, Some(Duration::from_secs(5))).as_deref(),
            Some("Waiting...  8, 5s")
        );
        let nudged = live(RunState::Running, Some(RunSubstate::WaitingModel), 12, 4);
        assert_eq!(
            live_status_line(&nudged, &msg, Some(Duration::from_secs(6))).as_deref(),
            Some("Waiting...  12 +4, 6s")
        );
        let paused = live(RunState::Paused, None, 5, 0);
        assert_eq!(
            live_status_line(&paused, &msg, Some(Duration::from_secs(40))).as_deref(),
            Some("Paused... (round 5 / 8)")
        );
    }

    #[test]
    fn live_status_line_shows_gate_and_step_pause_context() {
        let msg = running_placeholder(&[("write_memory", "gated")]);
        let mut snap = RunSnapshot {
            state: RunState::Paused,
            pause: Some(PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: None,
                intrusive: true,
                summary: "write 4 bytes".into(),
                args_detail: None,
                memory_preview: Some(MemoryPreview {
                    addr: 0x1000,
                    len: 4,
                    ..Default::default()
                }),
            }),
            ..Default::default()
        };
        snap.rounds.used = 3;
        let mut state = StreamState::default();
        let line = |state: &StreamState| {
            live_status_line(state.live_run.as_ref().unwrap(), &msg, None).unwrap()
        };
        state.sync_live_run(Some(&snap));
        assert_eq!(
            line(&state),
            "Waiting for your approval: write_memory 0x1000 +4 B... (round 3 / 8)"
        );

        let pause = snap.pause.as_mut().unwrap();
        pause.memory_preview = None;
        pause.tool = Some("set_regs".into());
        pause.summary = "  rip =\n 0x401000 ".into();
        state.sync_live_run(Some(&snap));
        assert_eq!(
            line(&state),
            "Waiting for your approval: set_regs rip = 0x401000... (round 3 / 8)"
        );

        let pause = snap.pause.as_mut().unwrap();
        pause.reason = PauseReason::Step;
        pause.boundary = PauseBoundary::Post;
        pause.tool = Some("exec_test".into());
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Paused after exec_test... (round 3 / 8)");

        snap.pause.as_mut().unwrap().boundary = PauseBoundary::RoundEnd;
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Paused at round end... (round 3 / 8)");

        snap.pause.as_mut().unwrap().reason = PauseReason::Proposal;
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Waiting for your review... (round 3 / 8)");

        snap.state = RunState::Running;
        state.sync_live_run(Some(&snap));
        assert_eq!(state.live_run.as_ref().unwrap().pause, None);
    }

    #[test]
    fn placeholder_fallback_hides_host_turn_shells() {
        for old in [
            "Running model turn...",
            "Running stub turn...",
            "Running model tool loop against control\u{2026}",
            "Running stub host turn (launch / get_regs / project)...",
        ] {
            assert_eq!(placeholder_fallback(old), "Working...", "{old}");
        }
        assert_eq!(placeholder_fallback("Sending..."), "Sending...");
        assert_eq!(
            placeholder_fallback("I'll investigate the crash."),
            "Working..."
        );
    }

    #[test]
    fn promise_closer_text_is_the_tool_less_investigate_or_fix_line() {
        assert!(promise_closer_text("I'll investigate the crash."));
        assert!(promise_closer_text("I'll fix the null check in decode."));
        assert!(promise_closer_text("I will investigate the decoder next."));
        assert!(promise_closer_text("Let me fix the clamp."));
        assert!(promise_closer_text("I\u{2019}ll investigate the window."));
        assert!(!promise_closer_text("Fixed the clamp in decode."));
        assert!(!promise_closer_text("I'll summarize the result."));
        assert!(!promise_closer_text(
            "I'll investigate the crash.\n\nThe floor sat above the ceiling."
        ));
        let long = format!("I'll investigate the crash. {}", "x".repeat(280));
        assert!(!promise_closer_text(&long));
        assert!(!promise_closer_text(""));
    }

    fn painted_lines(msg: &ChatMessage, state: &mut StreamState) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let t = Tokens::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 600.0),
                )),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        std::slice::from_ref(msg),
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        state,
                    );
                });
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>();
        }
        texts
    }

    fn has_line(lines: &[String], needle: &str) -> bool {
        lines.iter().any(|s| s.contains(needle))
    }

    #[test]
    fn promise_closer_stays_in_progress_until_the_turn_really_ends() {
        let promise = "I'll investigate the crash.";
        let mut msg = ChatMessage::local("assistant", promise);
        msg.status = Some("final".into());
        msg.tool_steps = vec![ChatToolStep {
            name: "exec_test".into(),
            status: Some("ok".into()),
            ..Default::default()
        }];

        let mut state = StreamState {
            turn_continuing: true,
            ..Default::default()
        };
        let open = painted_lines(&msg, &mut state);
        assert!(has_line(&open, "Working..."), "{open:?}");
        assert!(!has_line(&open, "investigate"), "{open:?}");
        assert!(
            !has_line(&open, "Copy"),
            "no finished footer while continuing"
        );

        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: None,
            ..Default::default()
        };
        snap.rounds.used = 4;
        snap.rounds.budget = 8;
        state.sync_live_run(Some(&snap));
        let live = painted_lines(&msg, &mut state);
        assert!(has_line(&live, "Working... (round 4 / 8)"), "{live:?}");
        assert!(!has_line(&live, "investigate"), "{live:?}");

        state.turn_continuing = false;
        state.sync_live_run(None);
        let capped = painted_lines(&msg, &mut state);
        assert!(has_line(&capped, "investigate"), "{capped:?}");
        assert!(has_line(&capped, "Copy"), "a capped closer is the answer");

        let mut stopped = ChatMessage::local("assistant", "Turn stopped.");
        stopped.status = Some("stopped".into());
        state.turn_continuing = true;
        let stop = painted_lines(&stopped, &mut state);
        assert!(has_line(&stop, "Turn stopped."), "{stop:?}");
        assert!(has_line(&stop, "Copy"), "{stop:?}");

        let mut done = ChatMessage::local("assistant", "Fixed the clamp in decode.");
        done.status = Some("final".into());
        let answer = painted_lines(&done, &mut state);
        assert!(
            has_line(&answer, "Fixed the clamp in decode."),
            "{answer:?}"
        );
        assert!(has_line(&answer, "Copy"), "{answer:?}");
        assert!(!has_line(&answer, "Working..."), "{answer:?}");

        let mut running = ChatMessage::local("assistant", "I'll fix the null check.");
        running.status = Some("continuing".into());
        assert!(running.is_placeholder());
        state.turn_continuing = true;
        let fixing = painted_lines(&running, &mut state);
        assert!(has_line(&fixing, "Working..."), "{fixing:?}");
        assert!(!has_line(&fixing, "null check"), "{fixing:?}");
    }

    #[test]
    fn active_placeholder_shows_live_status_and_falls_back_to_host_text() {
        let msg = running_placeholder(&[("exec_test", "running")]);
        let texts = |state: &mut StreamState| {
            let ctx = egui::Context::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let t = Tokens::default();
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    ..Default::default()
                };
                let out = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            std::slice::from_ref(&msg),
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                });
                texts = out
                    .shapes
                    .iter()
                    .filter_map(|c| match &c.shape {
                        egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
            }
            texts
        };

        let mut state = StreamState::default();
        let host = texts(&mut state);
        assert!(host.iter().any(|s| s == "Working..."), "{host:?}");
        assert!(!host.iter().any(|s| s == &msg.text), "{host:?}");

        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: Some(RunSubstate::WaitingTool),
            ..Default::default()
        };
        snap.rounds.used = 12;
        snap.rounds.budget = 8;
        snap.rounds.nudge = 4;
        state.sync_live_run(Some(&snap));
        let shown = texts(&mut state);
        assert!(
            shown
                .iter()
                .any(|s| s == "Running exec_test... (round 12 / 8 +4)"),
            "{shown:?}"
        );
        assert!(
            !shown.iter().any(|s| s == &msg.text),
            "static text replaced"
        );

        state.sync_live_run(None);
        assert!(texts(&mut state).iter().any(|s| s == "Working..."));
    }

    #[test]
    fn scrolling_up_unpins_and_new_messages_raise_new_output() {
        let mut s = StreamState::default();
        s.observe(500.0, 500.0, 1000.0, 4);
        assert!(s.pin_to_bottom);
        s.observe(100.0, 500.0, 1000.0, 4);
        assert!(!s.pin_to_bottom);
        assert!(!s.has_new_output(4));
        assert!(s.has_new_output(6));
        s.request_jump();
        assert!(s.pin_to_bottom && s.jump_requested);
    }

    fn run_stream(ctx: &egui::Context, msgs: &[ChatMessage], state: &mut StreamState) {
        let t = Tokens::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 300.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show(
                    ui,
                    &t,
                    "s",
                    msgs,
                    StreamGeom {
                        col_w: 760.0,
                        side_pad: 50.0,
                    },
                    state,
                );
            });
        });
    }

    #[test]
    fn stream_stays_pinned_while_messages_append_at_the_bottom() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut msgs: Vec<ChatMessage> = Vec::new();
        for i in 0..30 {
            msgs.push(ChatMessage::local("assistant", &format!("line {i}")));
            run_stream(&ctx, &msgs, &mut state);
            run_stream(&ctx, &msgs, &mut state);
            assert!(state.pin_to_bottom, "unpinned after {i} appends");
        }
        assert!(
            state.last_offset > 0.0,
            "content overflows and follows the tail"
        );
    }

    #[test]
    fn scrolled_up_reader_keeps_offset_and_sees_the_pill() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut msgs: Vec<ChatMessage> = (0..40)
            .map(|i| ChatMessage::local("assistant", &format!("line {i}")))
            .collect();
        for _ in 0..3 {
            run_stream(&ctx, &msgs, &mut state);
        }
        assert!(state.pin_to_bottom);

        let wheel = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 300.0),
            )),
            events: vec![
                egui::Event::PointerMoved(egui::pos2(450.0, 150.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, 600.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut pill_seen = false;
        for raw in [wheel, egui::RawInput::default(), egui::RawInput::default()] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 300.0),
                )),
                ..raw
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        &msgs,
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        &mut state,
                    );
                });
            });
            pill_seen |= format!("{:?}", out.shapes).contains("Jump to latest");
        }
        assert!(!state.pin_to_bottom, "wheel up unpins");
        assert!(pill_seen, "Jump to latest pill is painted");
        // Let the wheel's smooth-scroll animation settle before sampling the reading position.
        for _ in 0..60 {
            run_stream(&ctx, &msgs, &mut state);
        }
        assert!(!state.pin_to_bottom);
        let reading_at = state.last_offset;

        msgs.push(ChatMessage::local("assistant", "fresh output"));
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(
            (state.last_offset - reading_at).abs() < 0.5,
            "offset unchanged"
        );
        assert!(state.has_new_output(msgs.len()));

        state.request_jump();
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(state.pin_to_bottom, "jump returns to the tail");
    }

    #[test]
    fn asymmetric_stream_renders_markdown_thinking_timeline_and_footer_meta() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        state.sync_waiting_model(true);
        assert!(state.waiting_model_since.is_some());
        state.sync_waiting_model(false);
        assert!(state.waiting_model_since.is_none());

        let mut user = ChatMessage::local("user", "Inspect 0x401000");
        user.id = 1;
        user.status = Some("steer".into());

        let mut asst = ChatMessage::local(
            "assistant",
            "## Diagnosis\nPatched **bounds** at `0x401000` (`op-0005`, Rev #2).\n\n```c\nreturn 0;\n```",
        );
        asst.id = 2;
        asst.model = Some("grok-4".into());
        asst.rounds = Some(2);
        asst.duration_ms = Some(1400);
        asst.usage = Some(TokenUsage {
            prompt_tokens: 200,
            completion_tokens: 100,
            total_tokens: 300,
        });
        asst.thinking = vec![ThinkingSegment {
            round: 1,
            text: "checking register state".into(),
            duration_ms: Some(600),
        }];
        asst.tool_steps = vec![ChatToolStep {
            id: Some("c1".into()),
            op_id: Some("op-0005".into()),
            name: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000"}"#.into()),
            status: Some("ok".into()),
            duration_ms: Some(15),
            ..Default::default()
        }];

        assert_eq!(
            assistant_footer_meta(&asst).as_deref(),
            Some("2 rounds | 1.4s | 300 tok")
        );

        let msgs = vec![user, asst];
        run_stream(&ctx, &msgs, &mut state);
        assert!(state.take_pending_links().is_empty());
        assert!(state.take_pending_reuse().is_none());
    }

    fn run_stream_at(
        ctx: &egui::Context,
        size: Vec2,
        col_w: f32,
        msgs: &[ChatMessage],
        state: &mut StreamState,
    ) -> String {
        let t = Tokens::default();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        msgs,
                        StreamGeom {
                            col_w,
                            side_pad: 0.0,
                        },
                        state,
                    );
                });
            },
        );
        format!("{:?}", out.shapes)
    }

    fn galley_rect(out: &egui::FullOutput, text: &str) -> Option<Rect> {
        out.shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Text(ts) if ts.galley.text() == text => {
                Some(Rect::from_min_size(ts.pos, ts.galley.size()))
            }
            _ => None,
        })
    }

    fn run_stream_docked(
        ctx: &egui::Context,
        page_w: f32,
        msgs: &[ChatMessage],
        state: &mut StreamState,
    ) -> (egui::FullOutput, f32) {
        let t = Tokens::default();
        let col_w = layout::column_width(page_w);
        let side_pad = layout::side_pad(page_w);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(page_w, 6000.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ctx, |ui| {
                        show(ui, &t, "s", msgs, StreamGeom { col_w, side_pad }, state);
                    });
            },
        );
        (out, side_pad + col_w)
    }

    #[test]
    fn steer_pill_sits_above_text_that_wraps_across_the_bubble() {
        for (status, pill) in [
            ("steer", "Steer"),
            ("steer_undelivered", "Steer (undelivered)"),
        ] {
            let ctx = egui::Context::default();
            let mut state = StreamState::default();
            let mut m = ChatMessage::local("user", "steer that never lands");
            m.id = 3;
            m.status = Some(status.into());
            let msgs = [m];
            let mut out = None;
            for _ in 0..2 {
                out = Some(run_stream_docked(&ctx, 686.0, &msgs, &mut state).0);
            }
            let out = out.unwrap();
            let pill_r = galley_rect(&out, pill).expect("pill painted");
            let text_r = galley_rect(&out, "steer that never lands").expect("text painted");
            assert!(
                text_r.top() >= pill_r.bottom() + 2.0,
                "{status}: text starts below the pill with a gap"
            );
            assert!(
                text_r.height() < 24.0,
                "{status}: text stays on one line, got {} px",
                text_r.height()
            );
        }
    }

    #[test]
    fn docked_686_stream_never_runs_past_the_column_edge() {
        let mut body: String = (0..40)
            .map(|k| {
                format!(
                    "{}see `g_counter` at 0x4040c0, op-0001 and Rev #9.\n\n",
                    "ab ".repeat(k)
                )
            })
            .collect();
        body.push_str("```c\nint g_counter = 42; /* a fairly long line of C that keeps going past the column */\n```");
        let mut asst = ChatMessage::local("assistant", &body);
        asst.id = 2;
        asst.status = Some("stopped".into());
        let step = |name: &str, status: &str| -> ChatToolStep {
            serde_json::from_value(serde_json::json!({
                "id": name, "op_id": "op-0001", "name": name, "status": status,
                "duration_ms": 12345,
                "args_preview": "{\"addr\":4210880,\"data\":\"2a00000000000000\",\"pid\":36}"
            }))
            .unwrap()
        };
        asst.tool_steps = vec![
            step("write_memory", "running"),
            step("read_memory", "error"),
        ];
        let mut steer = ChatMessage::local("user", "steer that never lands");
        steer.id = 1;
        steer.status = Some("steer_undelivered".into());
        let msgs = [steer, asst];
        for page_w in (600..=760).step_by(8) {
            let ctx = egui::Context::default();
            let mut state = StreamState::default();
            state.expanded_groups.insert("tools:id:2".into());
            let mut res = None;
            for _ in 0..2 {
                res = Some(run_stream_docked(&ctx, page_w as f32, &msgs, &mut state));
            }
            let (out, col_right) = res.unwrap();
            let shapes = format!("{:?}", out.shapes);
            for want in ["Rev #9", "Copy", "stopped", "0x4040c0"] {
                assert!(shapes.contains(want), "{page_w}: {want} painted");
            }
            for c in &out.shapes {
                let r = c.shape.visual_bounding_rect();
                if r.is_positive() && r.left() < col_right {
                    assert!(
                        r.right() <= col_right + 1.0,
                        "{page_w}: shape ends at {} past column edge {col_right}: {:?}",
                        r.right(),
                        c.shape
                    );
                }
            }
        }
    }

    #[test]
    fn host_steer_status_renders_the_steer_pill() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut steer: ChatMessage = serde_json::from_value(serde_json::json!({
            "id": 5, "role": "user", "text": "check rsp first", "status": "steer"
        }))
        .unwrap();
        let shapes = run_stream_at(
            &ctx,
            Vec2::new(900.0, 400.0),
            686.0,
            &[steer.clone()],
            &mut state,
        );
        assert!(shapes.contains("\"Steer\""), "steer pill painted");
        steer.status = Some("steer_undelivered".into());
        let shapes = run_stream_at(&ctx, Vec2::new(900.0, 400.0), 686.0, &[steer], &mut state);
        assert!(shapes.contains("Steer (undelivered)"));
    }

    /// #145: host transcript after two mid-turn steers. The live status line belongs to the
    /// running segment below the steers; the sealed segment above is a quiet note.
    #[test]
    fn live_status_renders_below_mid_turn_steers_not_in_the_sealed_segment() {
        let msgs: Vec<ChatMessage> = serde_json::from_value(serde_json::json!([
            { "id": 1, "role": "user", "text": "inspect", "turn_id": "t-1" },
            {
                "id": 2, "role": "assistant", "text": "Steered; continuing below.",
                "turn_id": "t-1", "status": "segment",
                "tool_steps": [{ "id": "c1", "round": 1, "name": "read_memory", "status": "ok" }]
            },
            { "id": 3, "role": "user", "text": "check rsp first", "turn_id": "t-1", "status": "steer" },
            { "id": 5, "role": "user", "text": "then dump the stack", "turn_id": "t-1", "status": "steer" },
            {
                "id": 6, "role": "assistant", "text": "Running model turn...",
                "turn_id": "t-1", "status": "running",
                "tool_steps": [{ "id": "c3", "round": 3, "name": "exec_test", "status": "running" }]
            }
        ]))
        .unwrap();
        assert!(msgs[1].is_steer_segment() && !msgs[1].is_placeholder());
        assert!(msgs[4].is_placeholder() && !msgs[4].is_steer_segment());

        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: Some(RunSubstate::WaitingTool),
            ..Default::default()
        };
        snap.rounds.used = 3;
        snap.rounds.budget = 8;
        state.sync_live_run(Some(&snap));
        let mut res = None;
        for _ in 0..2 {
            res = Some(run_stream_docked(&ctx, 900.0, &msgs, &mut state));
        }
        let (out, _) = res.unwrap();
        let rect_of = |pred: &dyn Fn(&str) -> bool| {
            out.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if pred(ts.galley.text()) => {
                    Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                }
                _ => None,
            })
        };
        let note = rect_of(&|s| s == "Steered; continuing below.").expect("segment note");
        let steer2 = rect_of(&|s| s == "then dump the stack").expect("second steer");
        let live = rect_of(&|s| s.starts_with("Running exec_test")).expect("live status line");
        assert!(
            note.bottom() <= steer2.top(),
            "sealed segment sits above the steers"
        );
        assert!(
            steer2.bottom() <= live.top(),
            "live work renders below the last steer"
        );
        let shapes = format!("{:?}", out.shapes);
        assert_eq!(
            shapes.matches("Running exec_test").count(),
            1,
            "one live line"
        );
    }

    #[test]
    fn first_user_message_has_no_blank_gap_before_its_actions() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut user = ChatMessage::local("user", "why did it crash?");
        user.id = 1;
        let mut asst = ChatMessage::local("assistant", "SIGSEGV at 0x401000.");
        asst.id = 2;
        let msgs = [user, asst];
        for _ in 0..2 {
            run_stream_at(&ctx, Vec2::new(900.0, 800.0), 686.0, &msgs, &mut state);
        }
        let user_h = state.measured_heights["id:1"];
        assert!(
            user_h < 100.0,
            "first user message block is {user_h} px tall (bubble + actions only)"
        );
    }

    #[test]
    fn inline_deep_link_chips_never_wrap_one_char_per_line() {
        let text = "Applied the bounds fix and recorded it as Rev #9";
        let mut tallest = 0.0_f32;
        for w in (160..=420).step_by(6) {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let mut h = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(w as f32 + 16.0, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        let mut code = HashSet::new();
                        markdown::render(ui, &t, "m", text, None, &mut code);
                        h = ui.cursor().top() - top;
                    });
                },
            );
            tallest = tallest.max(h);
        }
        assert!(
            tallest < 80.0,
            "paragraph grew to {tallest} px at some width"
        );
    }

    #[test]
    fn culls_long_transcript_above_100_messages_to_viewport_window() {
        // Pure math check on 150 items of 100 px each.
        let heights = vec![100.0_f32; 150];
        let (range, top, bot) = compute_cull_window(&heights, 5000.0, 400.0, 200.0);
        assert!(
            range.len() < 20,
            "rendered window should be small: {range:?}"
        );
        assert!(top > 0.0 && bot > 0.0);
        let rendered_h: f32 = heights[range.clone()].iter().sum();
        assert!((top + rendered_h + bot - 15_000.0).abs() < 0.1);

        // Headless stream render with 150 messages culls to a tail window while pinned.
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..150)
            .map(|i| {
                let mut m = ChatMessage::local("assistant", &format!("turn {i}"));
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(
            state.last_rendered_range.len() < 40,
            "expected culled window, rendered {:?}",
            state.last_rendered_range
        );
        assert_eq!(state.last_rendered_range.end, 150);
    }

    #[test]
    fn renders_gate_resolution_audit_pills_for_approved_and_rejected_writes() {
        let approved = GateResolution {
            pause_id: Some(7),
            tool: Some("write_memory".into()),
            decision: Some("approve".into()),
            summary: None,
            addr: Some(serde_json::json!("0x401000")),
            len: Some(4),
            op_id: Some("op-0007".into()),
        };
        let rejected = GateResolution {
            pause_id: Some(8),
            tool: Some("write_memory".into()),
            decision: Some("reject".into()),
            summary: Some("0x402000 out of bounds".into()),
            addr: None,
            len: None,
            op_id: None,
        };
        let (ok_label, ok_tone) = format_gate_resolution(&approved);
        assert_eq!(ok_label, "Approved write_memory 0x401000 (4B)");
        assert_eq!(ok_tone, GateDecisionTone::Approved);

        let (rej_label, rej_tone) = format_gate_resolution(&rejected);
        assert_eq!(rej_label, "Rejected write_memory 0x402000 out of bounds");
        assert_eq!(rej_tone, GateDecisionTone::Rejected);

        // F10 at a Mutation Gate: the host records `stepped`, which is an approval.
        for decision in ["stepped", "approved"] {
            let gr = GateResolution {
                decision: Some(decision.into()),
                addr: Some(serde_json::json!(4210880u64)),
                len: Some(8),
                ..approved.clone()
            };
            assert_eq!(
                format_gate_resolution(&gr),
                (
                    "Approved write_memory 0x4040c0 (8B)".to_string(),
                    GateDecisionTone::Approved
                )
            );
        }

        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut msg = ChatMessage::local("assistant", "Applied approved patch.");
        msg.id = 10;
        msg.gate_resolutions = vec![approved, rejected];
        let msgs = [msg];

        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 400.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        &msgs,
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        &mut state,
                    );
                });
            },
        );
        let shapes = format!("{:?}", out.shapes);
        assert!(shapes.contains("Approved write_memory 0x401000 (4B)"));
        assert!(shapes.contains("Rejected write_memory 0x402000 out of bounds"));
    }

    #[test]
    fn user_bubble_survives_minimized_column() {
        for col_w in [0.0_f32, 16.0, 32.0, 47.0, f32::NAN] {
            let (floor, max_w) = user_bubble_span(col_w);
            assert!(
                floor <= max_w && floor.is_finite() && max_w.is_finite(),
                "col {col_w}: floor {floor} ceiling {max_w}"
            );
        }
        let (floor, max_w) = user_bubble_span(760.0);
        assert!((floor - 48.0).abs() < 1e-3);
        assert!((max_w - 760.0 * USER_MAX_FRAC).abs() < 1e-3);

        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let msg = ChatMessage::local("user", "inspect the minimized window");
        for col_w in [0.0_f32, 16.0, 32.0, 47.0, 760.0] {
            run_stream_at(
                &ctx,
                Vec2::new(col_w.max(1.0), 400.0),
                col_w,
                std::slice::from_ref(&msg),
                &mut state,
            );
        }
    }

    #[test]
    fn assistant_response_reveals_incrementally_and_skip_shows_full_text() {
        if crate::motion::reduce_motion() {
            return;
        }
        let ctx = egui::Context::default();
        let mut state = StreamState::default();

        let mut user = ChatMessage::local("user", "Why did the test fail?");
        user.id = 1;
        let mut placeholder = ChatMessage::local("assistant", "Running model...");
        placeholder.id = 2;
        placeholder.status = Some("running".into());

        // Frame 1: seed session with an in-progress placeholder.
        run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user.clone(), placeholder],
            &mut state,
        );
        assert!(!state.reveal.has_active());

        // Frame 2: host delivers the final response -> starts incremental reveal.
        let mut final_asst = ChatMessage::local(
            "assistant",
            "Root cause identified: the ring buffer index wrapped around without masking the \
             capacity, causing an out-of-bounds read at the tail marker FINAL_SENTINEL_TOKEN.",
        );
        final_asst.id = 2;
        final_asst.status = Some("final".into());
        final_asst.rounds = Some(2);

        let shapes_revealing = run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user.clone(), final_asst.clone()],
            &mut state,
        );
        assert!(state.reveal.has_active());
        assert!(
            shapes_revealing.contains("Skip"),
            "revealing frame should show Skip action"
        );
        assert!(
            !shapes_revealing.contains("FINAL_SENTINEL_TOKEN"),
            "first reveal frame should not dump the entire tail yet"
        );

        // Skipping immediately reveals the full text and restores the completed footer.
        state.reveal.finish_key("id:2");
        let shapes_done = run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user, final_asst],
            &mut state,
        );
        assert!(!state.reveal.has_active());
        assert!(shapes_done.contains("FINAL_SENTINEL_TOKEN"));
        assert!(shapes_done.contains("2 rounds"));
    }
}
