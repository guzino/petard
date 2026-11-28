// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Message stream: asymmetric flat layout (fill-only `#141923` user blocks, flush-canvas
//! assistant prose with markdown-lite, thinking disclosure, tool-call timeline, copy/reuse
//! actions, and sticky bottom with a `Jump to latest` pill).
//!
//! The `ScrollArea` spans the full page width (scrollbar flush right) and the messages sit
//! in the centered column inside it.

#[path = "markdown.rs"]
pub mod markdown;

use super::client::ChatMessage;
use super::layout;
use super::timeline::{self, TimelineLink};
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};
use markdown::DeepLinkToken;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Fill of user messages (no stroke).
pub const USER_MSG_BG: Color32 = Color32::from_rgb(0x14, 0x19, 0x23);
const TURN_GAP: f32 = 20.0;
const BOTTOM_PAD: f32 = 16.0;
const USER_MAX_FRAC: f32 = 0.82;
const PILL_H: f32 = 28.0;
const COPY_FLASH: Duration = Duration::from_millis(1400);

/// Deep link clicked inside markdown prose or a tool-call timeline row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDeepLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
    ReviewRev(u32),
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
    /// Expanded thinking disclosure keys (`think:<msg_key>`).
    pub expanded_thinking: HashSet<String>,
    /// Expanded tool-group disclosure keys (`tools:<msg_key>`).
    pub expanded_groups: HashSet<String>,
    /// Expanded individual tool-step keys (`step:<msg_key>:<call_id>`).
    pub expanded_steps: HashSet<String>,
    /// Most recent copy-button flash (`(key, when)`).
    pub copied_feedback: Option<(String, Instant)>,
    /// Start instant while `RunSubstate::WaitingModel` is active, for live `"Thinking Ns"`.
    pub waiting_model_since: Option<Instant>,
    /// User message text queued for composer reuse when the user clicks `Reuse`.
    pending_reuse: Option<String>,
    /// Deep links clicked during the current frame, drained by `main.rs`.
    pending_links: Vec<StreamDeepLink>,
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
            expanded_thinking: HashSet::new(),
            expanded_groups: HashSet::new(),
            expanded_steps: HashSet::new(),
            copied_feedback: None,
            waiting_model_since: None,
            pending_reuse: None,
            pending_links: Vec::new(),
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
    let out = area.show(ui, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(geom.side_pad);
            ui.vertical(|ui| {
                ui.set_width(geom.col_w);
                ui.spacing_mut().item_spacing.y = 6.0;
                for (i, msg) in messages.iter().enumerate() {
                    ui.add_space(if i == 0 { 12.0 } else { TURN_GAP });
                    let is_active_assistant = Some(i) == last_assistant_idx
                        && (msg.is_placeholder() || state.waiting_model_since.is_some());
                    message(ui, t, i, msg, geom.col_w, is_active_assistant, state);
                }
                ui.add_space(BOTTOM_PAD);
            });
        });
    });
    if state.waiting_model_since.is_some() {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
    state.observe(
        out.state.offset.y,
        out.inner_rect.height(),
        out.content_size.y,
        messages.len(),
    );
    if !state.pin_to_bottom
        && jump_pill(ui, t, out.inner_rect, state.has_new_output(messages.len()))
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

fn user_message(
    ui: &mut Ui,
    t: &Tokens,
    key: &str,
    msg: &ChatMessage,
    col_w: f32,
    state: &mut StreamState,
) {
    let max_w = (col_w * USER_MAX_FRAC).max(120.0).min(col_w);
    let font = FontId::proportional(13.0);
    let text_w = ui
        .fonts(|f| f.layout(msg.text.clone(), font.clone(), t.ink, max_w - 24.0))
        .size()
        .x;
    let pill_w = (text_w + 24.0).clamp(48.0, max_w);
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
                ui.set_max_width(pill_w - 24.0);
                if let Some((badge, color)) = user_status_badge(msg, t) {
                    ui.label(
                        RichText::new(badge)
                            .font(FontId::monospace(10.0))
                            .color(color),
                    );
                }
                ui.add(Label::new(RichText::new(&msg.text).font(font).color(t.ink)).wrap());
            });
    });

    // Quiet right-aligned Copy + Reuse action strip beneath the user message.
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
            .add(egui::Button::new(RichText::new("Reuse").size(10.5).color(t.muted)).frame(false))
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Load prompt into composer");
        if reuse.clicked() {
            state.pending_reuse = Some(msg.text.clone());
        }
    });
}

fn user_status_badge(msg: &ChatMessage, t: &Tokens) -> Option<(&'static str, Color32)> {
    match msg.kind.as_deref() {
        Some("steer") => Some(("Steer", t.cyan)),
        Some("steer_undelivered") => Some(("Steer (undelivered)", t.amber)),
        Some("review") => Some(("Review feedback", t.purple)),
        _ => None,
    }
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

    if msg.is_placeholder() {
        ui.add(Label::new(RichText::new(&msg.text).size(13.5).color(t.muted).italics()).wrap());
    } else {
        let md_out = markdown::render(ui, t, key, &msg.text, state.copied_feedback.as_ref());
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
        user.kind = Some("steer".into());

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
            call_id: Some("c1".into()),
            op_id: Some("op-0005".into()),
            tool: "read_memory".into(),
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
}
