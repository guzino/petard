// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Message stream: flush assistant prose, fill-only user messages, and sticky bottom with a
//! `Jump to latest` pill.
//!
//! The `ScrollArea` spans the full page width (scrollbar flush right) and the messages sit
//! in the centered column inside it.

use super::client::ChatMessage;
use super::layout;
use super::timeline;
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};

/// Fill of user messages (no stroke).
pub const USER_MSG_BG: Color32 = Color32::from_rgb(0x14, 0x19, 0x23);
const TURN_GAP: f32 = 20.0;
const BOTTOM_PAD: f32 = 16.0;
const USER_MAX_FRAC: f32 = 0.82;
const PILL_H: f32 = 28.0;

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
    let out = area.show(ui, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(geom.side_pad);
            ui.vertical(|ui| {
                ui.set_width(geom.col_w);
                ui.spacing_mut().item_spacing.y = 6.0;
                for (i, msg) in messages.iter().enumerate() {
                    ui.add_space(if i == 0 { 12.0 } else { TURN_GAP });
                    message(ui, t, msg, geom.col_w);
                }
                ui.add_space(BOTTOM_PAD);
            });
        });
    });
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

fn message(ui: &mut Ui, t: &Tokens, msg: &ChatMessage, col_w: f32) {
    match msg.role.as_str() {
        "user" => user_message(ui, t, &msg.text, col_w),
        "system" => {
            ui.add(Label::new(RichText::new(&msg.text).color(t.muted).size(12.0)).wrap());
        }
        _ => assistant_message(ui, t, msg),
    }
}

fn user_message(ui: &mut Ui, t: &Tokens, text: &str, col_w: f32) {
    let max_w = (col_w * USER_MAX_FRAC).max(120.0).min(col_w);
    let font = FontId::proportional(13.0);
    let text_w = ui
        .fonts(|f| f.layout(text.to_string(), font.clone(), t.ink, max_w - 24.0))
        .size()
        .x;
    let pill_w = (text_w + 24.0).clamp(48.0, max_w);
    ui.horizontal_top(|ui| {
        ui.add_space((col_w - pill_w).max(0.0));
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
                ui.add(Label::new(RichText::new(text).font(font).color(t.ink)).wrap());
            });
    });
}

fn assistant_message(ui: &mut Ui, t: &Tokens, msg: &ChatMessage) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new("Petard").color(t.purple).strong().size(11.5));
        if let Some(model) = msg.model.as_deref().filter(|m| !m.is_empty()) {
            ui.label(RichText::new(model).color(t.muted).size(11.0));
        }
    });
    timeline::show(ui, t, msg);
    let body = RichText::new(&msg.text).size(13.5);
    let body = if msg.is_placeholder() {
        body.color(t.muted).italics()
    } else {
        body.color(t.ink)
    };
    ui.add(Label::new(body).wrap());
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
}
