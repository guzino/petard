// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic Turn-Rail Scrollbar for the Chat timeline.
//!
//! Replaces the plain egui scrollbar with a dedicated 34 pt right-hand rail column featuring:
//! - Top `▲` / Bottom `▼` buttons that step directly between User Prompts
//! - Proportional turn markers (horizontal teal ticks for User turns, vertical left bars for
//!   Assistant turns highlighted violet when a diff/artifact is present)
//! - Semantic right-aligned pips (rose = error, green = passing build/test, pulsing amber = live)
//! - Translucent violet viewport lens + crisp right-edge indicator bar
//! - DPI-correct logical-point click-to-jump (with 0.9s violet turn flash) and drag-to-scrub
//! - Floating 256 pt borderless hover preview card showing turn header, compact badges, and
//!   2-line clamped snippet.

use super::palette;
use crate::motion;
use eframe::egui::{
    self, Area, Color32, CornerRadius, CursorIcon, Id, Order, Pos2, Rect, Sense, Ui, Vec2,
};
use std::time::{Duration, Instant};

/// Width of the dedicated right-hand rail column inside the `#08090D` chat well.
pub const RAIL_COL_W: f32 = 34.0;
const TRACK_REST_W: f32 = 18.0;
const TRACK_HOVER_W: f32 = 21.0;
const STEP_BTN_W: f32 = 20.0;
const STEP_BTN_H: f32 = 18.0;
const MIN_LENS_H: f32 = 24.0;
const DRAG_THRESHOLD_PT: f32 = 3.0;
const PREVIEW_W: f32 = 256.0;
/// Duration of the violet turn-highlight flash after jumping to a turn.
pub const TURN_FLASH_DURATION: Duration = Duration::from_millis(900);

/// Neutral ink for the rail's structure (lens, its edge, turn bars, user ticks). Colour is
/// kept for meaning only: error (rose), pass (green), live (amber), a proposed change (violet).
const RAIL_INK: Color32 = palette::TEXT_SECONDARY;

/// `RAIL_INK` at `alpha` (0..=255).
fn rail_ink(alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(RAIL_INK.r(), RAIL_INK.g(), RAIL_INK.b(), alpha)
}

/// Fill of an assistant turn's bar: violet only when the turn proposed a change.
pub(crate) fn turn_bar_color(active: bool, has_diff: bool) -> Color32 {
    match (has_diff, active) {
        (true, true) => palette::VIOLET_TEXT,
        (true, false) => Color32::from_rgba_unmultiplied(0x7C, 0x4D, 0xFF, 118),
        (false, true) => rail_ink(150),
        (false, false) => rail_ink(44),
    }
}

/// Fill of a user turn's tick.
pub(crate) fn user_tick_color(active: bool) -> Color32 {
    if active {
        palette::TEXT_PRIMARY
    } else {
        rail_ink(110)
    }
}

/// Viewport lens fill and its right-edge indicator. At rest the lens is not drawn (in a short
/// chat it would cover the whole track); hovering the rail shows it, faintly.
pub(crate) fn lens_colors(hovered: bool) -> (Color32, Color32) {
    if hovered {
        (rail_ink(7), rail_ink(48))
    } else {
        (Color32::TRANSPARENT, Color32::TRANSPARENT)
    }
}

/// One turn's semantic metadata mapped onto the rail.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnRailEntry {
    pub msg_idx: usize,
    pub turn_num: usize,
    pub is_user: bool,
    /// Offset from the top of the scrollable timeline content (logical points).
    pub y_start: f32,
    /// Measured or estimated height of this turn (logical points).
    pub height: f32,
    /// Single-line normalized preview text.
    pub snippet: String,
    pub has_diff: bool,
    pub diff_stats: Option<(usize, usize)>,
    pub has_error: bool,
    pub has_pass: bool,
    pub is_live: bool,
}

/// Persistent interaction state for the Semantic Turn Rail.
#[derive(Debug, Clone, Default)]
pub struct TurnRailState {
    pub hovered_idx: Option<usize>,
    pub hovered_y: f32,
    pub dragging: bool,
    drag_start_y: f32,
    drag_start_scroll: f32,
    drag_moved: bool,
    hover_anim: f32,
    /// `(msg_idx, started_at)` for the 0.9s violet turn-flash animation.
    pub flash_turn: Option<(usize, Instant)>,
}

impl TurnRailState {
    pub fn trigger_flash(&mut self, msg_idx: usize) {
        self.flash_turn = Some((msg_idx, Instant::now()));
    }

    /// Returns the fading alpha (`0.0..=0.14`) for the violet highlight on `msg_idx`.
    pub fn flash_alpha(
        &mut self,
        msg_idx: usize,
        ctx: &egui::Context,
        reduced_motion: bool,
    ) -> f32 {
        let Some((target, at)) = self.flash_turn else {
            return 0.0;
        };
        if target != msg_idx {
            return 0.0;
        }
        let elapsed = at.elapsed();
        if elapsed >= TURN_FLASH_DURATION {
            self.flash_turn = None;
            return 0.0;
        }
        if !reduced_motion {
            ctx.request_repaint_after(motion::PULSE_REPAINT);
        }
        let frac = 1.0 - (elapsed.as_secs_f32() / TURN_FLASH_DURATION.as_secs_f32());
        0.14 * frac * frac
    }
}

/// Actions emitted by one frame of the Turn Rail.
#[derive(Default, Debug, PartialEq)]
pub struct TurnRailOutput {
    /// Direct scroll offset (during drag-scrubbing).
    pub scroll_to_offset: Option<f32>,
    /// Target message index to jump to and flash (on click or ▲/▼ user-prompt step).
    pub jump_to_msg: Option<usize>,
    /// True while the user is actively dragging the viewport lens.
    pub dragging: bool,
}

/// Paint and drive the Semantic Turn Rail inside `rect` (34 pt wide strip right of the stream).
#[allow(clippy::too_many_arguments)]
pub fn show_turn_rail(
    ui: &mut Ui,
    rect: Rect,
    entries: &[TurnRailEntry],
    scroll_offset: f32,
    viewport_h: f32,
    content_h: f32,
    state: &mut TurnRailState,
    reduced_motion: bool,
) -> TurnRailOutput {
    let mut out = TurnRailOutput::default();
    if rect.width() < 12.0 || rect.height() < 64.0 {
        return out;
    }
    if rect.height() < 64.0 || rect.width() < 20.0 {
        return out;
    }

    let pad_y = 8.0;
    let gap = 6.0;
    let cx = rect.center().x;

    let up_rect = Rect::from_center_size(
        Pos2::new(cx, rect.top() + pad_y + STEP_BTN_H * 0.5),
        Vec2::new(STEP_BTN_W, STEP_BTN_H),
    );
    let down_rect = Rect::from_center_size(
        Pos2::new(cx, rect.bottom() - pad_y - STEP_BTN_H * 0.5),
        Vec2::new(STEP_BTN_W, STEP_BTN_H),
    );
    let track_top = up_rect.bottom() + gap;
    let track_bot = (down_rect.top() - gap).max(track_top + 24.0);

    // 1. Top `▲` & bottom `▼` user-prompt step buttons.
    if paint_step_button(ui, up_rect, true, "Previous user prompt") {
        if let Some(target) = step_user_turn(entries, scroll_offset, -1) {
            state.trigger_flash(target);
            out.jump_to_msg = Some(target);
        }
    }
    if paint_step_button(ui, down_rect, false, "Next user prompt") {
        if let Some(target) = step_user_turn(entries, scroll_offset, 1) {
            state.trigger_flash(target);
            out.jump_to_msg = Some(target);
        }
    }

    // 2. Track hit-rect (always generous enough to grab smoothly) and animated visual width.
    let hit_rect = Rect::from_min_max(
        Pos2::new(cx - TRACK_HOVER_W * 0.5 - 3.0, track_top),
        Pos2::new(cx + TRACK_HOVER_W * 0.5 + 3.0, track_bot),
    );
    let resp = ui.interact(
        hit_rect,
        ui.id().with("turn_rail_track"),
        Sense::click_and_drag(),
    );
    let track_hovered = resp.hovered() || state.dragging;

    // Smooth width expansion 18 -> 21 pt
    let target_anim = if track_hovered { 1.0 } else { 0.0 };
    if reduced_motion {
        state.hover_anim = target_anim;
    } else {
        let delta = target_anim - state.hover_anim;
        if delta.abs() > 0.01 {
            state.hover_anim += delta * 0.35;
            ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
        } else {
            state.hover_anim = target_anim;
        }
    }
    let track_w = TRACK_REST_W + (TRACK_HOVER_W - TRACK_REST_W) * state.hover_anim;
    let track_rect = Rect::from_min_max(
        Pos2::new(cx - track_w * 0.5, track_top),
        Pos2::new(cx + track_w * 0.5, track_bot),
    );

    if track_hovered {
        ui.ctx().set_cursor_icon(if state.dragging {
            CursorIcon::Grabbing
        } else {
            CursorIcon::PointingHand
        });
    }

    let painter = ui.painter();
    let track_fill = if track_hovered {
        palette::RAIL_TRACK_HOVER
    } else {
        palette::INSET_BG
    };
    painter.rect_filled(track_rect, CornerRadius::same(9), track_fill);

    let track_inner = track_rect.shrink2(Vec2::new(2.0, 5.0));
    let track_h = track_inner.height().max(1.0);
    let safe_content_h = content_h.max(viewport_h).max(1.0);
    let max_scroll = (safe_content_h - viewport_h).max(0.0);

    // 3. Viewport lens geometry.
    let lens_h = ((viewport_h / safe_content_h) * track_h).clamp(MIN_LENS_H.min(track_h), track_h);
    let max_lens_travel = (track_h - lens_h).max(0.0);
    let scroll_frac = if max_scroll > 0.5 {
        (scroll_offset / max_scroll).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lens_top = track_inner.top() + scroll_frac * max_lens_travel;
    let lens_rect = Rect::from_min_max(
        Pos2::new(track_rect.left() + 1.0, lens_top),
        Pos2::new(
            track_rect.right() - 1.0,
            (lens_top + lens_h).min(track_inner.bottom()),
        ),
    );

    // 4. Pointer interaction in logical points: click-to-jump vs drag-to-scrub.
    if resp.drag_started() {
        if let Some(pos) = resp.interact_pointer_pos() {
            state.dragging = true;
            state.drag_start_y = pos.y;
            state.drag_start_scroll = scroll_offset;
            state.drag_moved = false;
        }
    }
    if state.dragging && resp.dragged() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let dy = pos.y - state.drag_start_y;
            if dy.abs() > DRAG_THRESHOLD_PT {
                state.drag_moved = true;
            }
            if state.drag_moved && max_scroll > 0.5 && max_lens_travel > 0.5 {
                let next_scroll = (state.drag_start_scroll + (dy / max_lens_travel) * max_scroll)
                    .clamp(0.0, max_scroll);
                out.scroll_to_offset = Some(next_scroll);
            }
        }
    }
    if resp.drag_stopped() {
        if !state.drag_moved {
            if let Some(pos) = resp.interact_pointer_pos() {
                if let Some(entry) = entry_at_y(entries, track_inner, safe_content_h, pos.y) {
                    state.trigger_flash(entry.msg_idx);
                    out.jump_to_msg = Some(entry.msg_idx);
                }
            }
        }
        state.dragging = false;
        state.drag_moved = false;
    } else if resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            if let Some(entry) = entry_at_y(entries, track_inner, safe_content_h, pos.y) {
                state.trigger_flash(entry.msg_idx);
                out.jump_to_msg = Some(entry.msg_idx);
            }
        }
    }
    out.dragging = state.dragging;

    // 5. Paint semantic turn markers inside the track.
    let now_t = ui.ctx().input(|i| i.time as f32);
    let view_center = scroll_offset + viewport_h * 0.35;

    for entry in entries {
        let y0 = track_inner.top() + (entry.y_start / safe_content_h).clamp(0.0, 1.0) * track_h;
        let y1 = track_inner.top()
            + ((entry.y_start + entry.height) / safe_content_h).clamp(0.0, 1.0) * track_h;
        let active = view_center >= entry.y_start && view_center <= entry.y_start + entry.height;

        if entry.is_user {
            let tick_h = if active { 4.2 } else { 3.5 };
            let tick_rect = Rect::from_min_size(
                Pos2::new(
                    track_inner.left() + 1.5,
                    y0.min(track_inner.bottom() - tick_h),
                ),
                Vec2::new((track_inner.width() - 3.0).max(4.0), tick_h),
            );
            painter.rect_filled(tick_rect, CornerRadius::same(2), user_tick_color(active));
        } else {
            let bar_h = (y1 - y0).max(6.0).min(track_inner.bottom() - y0);
            let bar_rect = Rect::from_min_size(
                Pos2::new(track_inner.left() + 2.0, y0),
                Vec2::new(3.0, bar_h.max(3.0)),
            );
            painter.rect_filled(
                bar_rect,
                CornerRadius::same(2),
                turn_bar_color(active, entry.has_diff),
            );

            // Right-aligned semantic pips rendered independently (matching HTML Turn 3 & 4):
            // err (rose, mid-upper turn), ok (green, lower turn), live (pulsing amber, bottom).
            let pip_x = track_inner.right() - 3.5;
            if entry.has_error {
                let err_y = (y0 + (bar_h * 0.40).min(18.0))
                    .clamp(track_inner.top() + 3.0, track_inner.bottom() - 3.0);
                painter.circle_filled(Pos2::new(pip_x, err_y), 2.5, palette::ROSE_TEXT);
            }
            if entry.has_pass {
                let ok_y = (y0 + (bar_h - 4.0).max(bar_h * 0.72))
                    .clamp(track_inner.top() + 3.0, track_inner.bottom() - 3.0);
                painter.circle_filled(Pos2::new(pip_x, ok_y), 2.5, palette::GREEN_TEXT);
            }
            if entry.is_live {
                let live_y =
                    (y0 + bar_h - 2.0).clamp(track_inner.top() + 3.0, track_inner.bottom() - 3.0);
                let pulse = if reduced_motion {
                    1.0
                } else {
                    ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
                    0.65 + 0.35 * (now_t * 4.5).sin()
                };
                painter.circle_filled(
                    Pos2::new(pip_x, live_y),
                    3.0,
                    Color32::from_rgba_unmultiplied(
                        palette::AMBER_TEXT.r(),
                        palette::AMBER_TEXT.g(),
                        palette::AMBER_TEXT.b(),
                        (pulse * 255.0) as u8,
                    ),
                );
            }
        }
    }

    // 6. Paint the translucent grey viewport lens + crisp right-edge indicator.
    let (lens_fill, edge_col) = lens_colors(track_hovered);
    painter.rect_filled(lens_rect, CornerRadius::same(8), lens_fill);
    let edge_bar = Rect::from_min_max(
        Pos2::new(lens_rect.right() - 3.5, lens_rect.top() + 4.0),
        Pos2::new(
            lens_rect.right() - 1.0,
            (lens_rect.bottom() - 4.0).max(lens_rect.top() + 8.0),
        ),
    );
    painter.rect_filled(edge_bar, CornerRadius::same(2), edge_col);

    // 7. Hover preview card (256 pt borderless floating card to the left of the rail).
    if resp.hovered() && !state.dragging {
        if let Some(pos) = resp.hover_pos() {
            if let Some(entry) = entry_at_y(entries, track_inner, safe_content_h, pos.y) {
                state.hovered_idx = Some(entry.msg_idx);
                state.hovered_y = pos.y;
                paint_hover_preview(ui.ctx(), rect, track_rect, entry, pos.y);
            } else {
                state.hovered_idx = None;
            }
        }
    } else {
        state.hovered_idx = None;
    }

    out
}

fn paint_step_button(ui: &mut Ui, rect: Rect, up: bool, tip: &str) -> bool {
    let resp = ui
        .interact(
            rect,
            ui.id().with(if up { "rail_up" } else { "rail_down" }),
            Sense::click(),
        )
        .on_hover_text(tip);
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered {
            palette::SURFACE_2
        } else {
            palette::SURFACE_1
        };
        let fg = if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_MUTED
        };
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        let icon = if up {
            palette::GlyphIcon::TriUp
        } else {
            palette::GlyphIcon::TriDown
        };
        palette::paint_glyph_icon(ui.painter(), rect.center(), icon, fg);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn paint_hover_preview(
    ctx: &egui::Context,
    rail_rect: Rect,
    track_rect: Rect,
    entry: &TurnRailEntry,
    cursor_y: f32,
) {
    let est_h = 68.0;
    let x = (track_rect.left() - PREVIEW_W - 10.0).max(8.0);
    let y = (cursor_y - est_h * 0.5).clamp(
        rail_rect.top() + 4.0,
        (rail_rect.bottom() - est_h - 4.0).max(rail_rect.top() + 4.0),
    );

    Area::new(Id::new("petard_chat_turn_rail_preview"))
        .order(Order::Tooltip)
        .interactable(false)
        .fixed_pos(Pos2::new(x, y))
        .show(ctx, |ui| {
            let frame = egui::Frame::NONE
                .fill(palette::SURFACE_2)
                .corner_radius(palette::R_CARD)
                .inner_margin(egui::Margin::symmetric(11, 9));
            let inner = frame.show(ui, |ui| {
                ui.set_width(PREVIEW_W - 22.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    // Header row: `#idx · You/Petard` + semantic badges
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let role_label = if entry.is_user {
                            format!("#{} · You", entry.turn_num)
                        } else {
                            format!("#{} · Petard", entry.turn_num)
                        };
                        let role_col = if entry.is_user {
                            palette::TEAL_TEXT
                        } else {
                            palette::VIOLET_TEXT
                        };
                        ui.label(
                            egui::RichText::new(role_label)
                                .size(11.0)
                                .strong()
                                .color(role_col),
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if entry.is_live {
                                preview_badge(ui, "live", palette::AMBER_TINT, palette::AMBER_TEXT);
                            }
                            if entry.has_error {
                                preview_badge(ui, "err", palette::ROSE_TINT, palette::ROSE_TEXT);
                            } else if entry.has_pass {
                                preview_badge(ui, "pass", palette::GREEN_TINT, palette::GREEN_TEXT);
                            }
                            if let Some((add, del)) = entry.diff_stats {
                                preview_badge(
                                    ui,
                                    &format!("+{add} -{del}"),
                                    palette::VIOLET_TINT,
                                    palette::VIOLET_TEXT,
                                );
                            }
                        });
                    });

                    // 2-line clamped snippet
                    let snippet = truncate_preview(&entry.snippet, 108);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(snippet)
                                .size(11.5)
                                .color(palette::TEXT_SECONDARY),
                        )
                        .wrap(),
                    );
                });
            });
            // Subtle shadow behind the card
            let shadow_painter = ui.ctx().layer_painter(egui::LayerId::new(
                Order::Foreground,
                Id::new("petard_chat_turn_rail_preview_shadow"),
            ));
            palette::paint_soft_shadow(&shadow_painter, inner.response.rect, palette::R_CARD);
        });
}

fn preview_badge(ui: &mut Ui, label: &str, bg: Color32, fg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(label).monospace().size(10.0).color(fg));
        });
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Pick the turn entry closest to cursor `y` in track space.
pub fn entry_at_y(
    entries: &[TurnRailEntry],
    track_inner: Rect,
    content_h: f32,
    y: f32,
) -> Option<&TurnRailEntry> {
    if entries.is_empty() {
        return None;
    }
    let frac = ((y - track_inner.top()) / track_inner.height().max(1.0)).clamp(0.0, 1.0);
    let target_y = frac * content_h.max(1.0);

    // First look for an exact hit inside a turn's vertical span.
    if let Some(exact) = entries
        .iter()
        .find(|e| target_y >= e.y_start && target_y <= e.y_start + e.height)
    {
        return Some(exact);
    }

    // Fallback: closest midpoint.
    entries.iter().min_by(|a, b| {
        let da = ((a.y_start + a.height * 0.5) - target_y).abs();
        let db = ((b.y_start + b.height * 0.5) - target_y).abs();
        da.total_cmp(&db)
    })
}

/// Step to the previous (`dir < 0`) or next (`dir > 0`) User Prompt relative to `scroll_offset`.
#[allow(dead_code)]
pub fn step_user_turn(entries: &[TurnRailEntry], scroll_offset: f32, dir: i32) -> Option<usize> {
    let users: Vec<&TurnRailEntry> = entries.iter().filter(|e| e.is_user).collect();
    if users.is_empty() {
        return None;
    }
    if dir < 0 {
        users
            .iter()
            .rev()
            .find(|e| e.y_start < scroll_offset - 12.0)
            .or_else(|| users.first())
            .map(|e| e.msg_idx)
    } else {
        users
            .iter()
            .find(|e| e.y_start > scroll_offset + 12.0)
            .or_else(|| users.last())
            .map(|e| e.msg_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_grey(c: Color32) -> bool {
        let [r, g, b, _] = c.to_srgba_unmultiplied();
        let (lo, hi) = (r.min(g).min(b), r.max(g).max(b));
        hi - lo <= 0x20
    }

    #[test]
    fn rail_structure_is_grey_and_colour_only_marks_meaning() {
        for hovered in [false, true] {
            let (lens, edge) = lens_colors(hovered);
            assert!(is_grey(lens) && is_grey(edge), "lens stays grey");
            assert!(lens.a() < 64, "lens stays see-through");
        }
        let (rest, rest_edge) = lens_colors(false);
        assert_eq!(
            (rest.a(), rest_edge.a()),
            (0, 0),
            "at rest the lens is not drawn"
        );
        let (hover, hover_edge) = lens_colors(true);
        assert!(
            hover.a() <= 8 && hover_edge.a() <= 48,
            "hovered, the lens is faint"
        );
        for active in [false, true] {
            assert!(is_grey(user_tick_color(active)));
            assert!(is_grey(turn_bar_color(active, false)));
            assert!(
                !is_grey(turn_bar_color(active, true)),
                "a proposed change stays violet"
            );
        }
    }

    fn sample_entries() -> Vec<TurnRailEntry> {
        vec![
            TurnRailEntry {
                msg_idx: 0,
                turn_num: 1,
                is_user: true,
                y_start: 0.0,
                height: 80.0,
                snippet: "First prompt".into(),
                has_diff: false,
                diff_stats: None,
                has_error: false,
                has_pass: false,
                is_live: false,
            },
            TurnRailEntry {
                msg_idx: 1,
                turn_num: 2,
                is_user: false,
                y_start: 90.0,
                height: 220.0,
                snippet: "First answer".into(),
                has_diff: true,
                diff_stats: Some((42, 7)),
                has_error: false,
                has_pass: true,
                is_live: false,
            },
            TurnRailEntry {
                msg_idx: 2,
                turn_num: 3,
                is_user: true,
                y_start: 320.0,
                height: 80.0,
                snippet: "Second prompt".into(),
                has_diff: false,
                diff_stats: None,
                has_error: false,
                has_pass: false,
                is_live: false,
            },
            TurnRailEntry {
                msg_idx: 3,
                turn_num: 4,
                is_user: false,
                y_start: 410.0,
                height: 190.0,
                snippet: "Second answer".into(),
                has_diff: false,
                diff_stats: None,
                has_error: true,
                has_pass: false,
                is_live: true,
            },
        ]
    }

    #[test]
    fn step_user_turn_moves_forward_and_backward() {
        let entries = sample_entries();
        assert_eq!(step_user_turn(&entries, 0.0, 1), Some(2));
        assert_eq!(step_user_turn(&entries, 320.0, -1), Some(0));
        assert_eq!(step_user_turn(&entries, 0.0, -1), Some(0));
        assert_eq!(step_user_turn(&entries, 500.0, 1), Some(2));
    }

    #[test]
    fn entry_at_y_maps_proportionally_to_turns() {
        let entries = sample_entries();
        let track = Rect::from_min_max(Pos2::new(0.0, 100.0), Pos2::new(18.0, 400.0));
        // Top of track -> msg 0
        let first = entry_at_y(&entries, track, 600.0, 105.0).unwrap();
        assert_eq!(first.msg_idx, 0);
        // Middle of track (50% = y 300) -> msg 1 (90..310)
        let mid = entry_at_y(&entries, track, 600.0, 250.0).unwrap();
        assert_eq!(mid.msg_idx, 1);
        // Bottom of track -> msg 3
        let last = entry_at_y(&entries, track, 600.0, 395.0).unwrap();
        assert_eq!(last.msg_idx, 3);
    }

    #[test]
    fn empty_entries_never_panic() {
        let track = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(18.0, 200.0));
        assert!(entry_at_y(&[], track, 100.0, 50.0).is_none());
        assert_eq!(step_user_turn(&[], 0.0, 1), None);
        assert_eq!(step_user_turn(&[], 0.0, -1), None);
    }
}
