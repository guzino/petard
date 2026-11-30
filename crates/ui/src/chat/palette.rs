// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Flat Obsidian-Neon tonal palette and borderless paint helpers for the Chat surface.
//!
//! Source of truth: `docs/flat-obsidian-neon-chat.html`.
//! Rule: zero strokes and zero hairline dividers at rest; depth comes purely from surface steps
//! (`SHELL_BG -> WELL_BG -> SURFACE_1 -> SURFACE_2 -> SURFACE_3`) and nested `INSET_BG` wells.

use eframe::egui::{Color32, CornerRadius, FontId, Painter, Pos2, Rect, Ui, Vec2};

// ── Tonal background ramp ─────────────────────────────────────────────────────

/// Outer Petard shell backdrop / gutters behind the recessed chat island.
#[allow(dead_code)]
pub const SHELL_BG: Color32 = Color32::from_rgb(0x14, 0x15, 0x1E);
/// Deep recessed chat island canvas.
pub const WELL_BG: Color32 = Color32::from_rgb(0x08, 0x09, 0x0D);
/// Cards, tool groups, composer dock, console strip, live status pill, rail buttons.
pub const SURFACE_1: Color32 = Color32::from_rgb(0x11, 0x13, 0x1B);
/// Elevated pills, user bubble, hover states, rail preview card, slash palette, inline code.
pub const SURFACE_2: Color32 = Color32::from_rgb(0x17, 0x1A, 0x25);
/// Hover states on elevated pills, selection popover, flat IDE toast.
pub const SURFACE_3: Color32 = Color32::from_rgb(0x20, 0x24, 0x33);
/// Nested code/diff/JSON wells, composer input well, segmented track, rail track well.
pub const INSET_BG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x13);
/// Subtle tonal step-up for the composer shell while the editor has keyboard focus.
pub const FOCUS_SURFACE: Color32 = Color32::from_rgb(0x13, 0x16, 0x20);
/// Hover fill for inactive top-bar tabs and top-bar action pills.
pub const TAB_HOVER: Color32 = Color32::from_rgb(0x1B, 0x1D, 0x29);
/// Hover fill for top-bar secondary action buttons (`Export`).
pub const BTN_HOVER: Color32 = Color32::from_rgb(0x24, 0x27, 0x37);
/// Hover fill for the recessed turn-rail track.
pub const RAIL_TRACK_HOVER: Color32 = Color32::from_rgb(0x0E, 0x10, 0x18);

// ── Text ramp ─────────────────────────────────────────────────────────────────

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE4, 0xE7, 0xF0);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x98, 0xA0, 0xB5);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x5C, 0x63, 0x7A);
pub const CODE_TEXT: Color32 = Color32::from_rgb(0xCB, 0xD5, 0xE1);
pub const DOT_IDLE: Color32 = Color32::from_rgb(0x46, 0x4C, 0x61);
pub const DOT_SEP: Color32 = Color32::from_rgb(0x2D, 0x32, 0x47);

// ── Flat semantic tints (zero strokes) ────────────────────────────────────────

pub const VIOLET: Color32 = Color32::from_rgb(0x7C, 0x4D, 0xFF);
pub const VIOLET_HOVER: Color32 = Color32::from_rgb(0x8D, 0x63, 0xFF);
pub const VIOLET_TEXT: Color32 = Color32::from_rgb(0xC4, 0xA5, 0xFF);
pub const VIOLET_TINT: Color32 = Color32::from_rgb(0x1D, 0x18, 0x33);
pub const VIOLET_TINT_HI: Color32 = Color32::from_rgb(0x27, 0x20, 0x45);

pub const TEAL_TEXT: Color32 = Color32::from_rgb(0x5E, 0xEA, 0xD4);
pub const TEAL_TINT: Color32 = Color32::from_rgb(0x0F, 0x23, 0x26);
pub const TEAL_TINT_HI: Color32 = Color32::from_rgb(0x14, 0x30, 0x35);

pub const GREEN_TEXT: Color32 = Color32::from_rgb(0x34, 0xD3, 0x99);
pub const GREEN_TINT: Color32 = Color32::from_rgb(0x10, 0x26, 0x1E);

pub const AMBER_TEXT: Color32 = Color32::from_rgb(0xFB, 0xBF, 0x24);
pub const AMBER_TINT: Color32 = Color32::from_rgb(0x26, 0x20, 0x12);
pub const AMBER_TINT_HI: Color32 = Color32::from_rgb(0x33, 0x2A, 0x16);

pub const ROSE_TEXT: Color32 = Color32::from_rgb(0xFB, 0x71, 0x85);
pub const ROSE_TINT: Color32 = Color32::from_rgb(0x28, 0x14, 0x1C);
pub const ROSE_TINT_HI: Color32 = Color32::from_rgb(0x36, 0x19, 0x24);

// ── Diff line tints (premultiplied RGBA ~9% tint for const-fn compatibility) ──

pub const DIFF_ADD_BG: Color32 = Color32::from_rgba_premultiplied(5, 19, 14, 23);
pub const DIFF_ADD_TEXT: Color32 = Color32::from_rgb(0xA7, 0xF3, 0xD0);
pub const DIFF_DEL_BG: Color32 = Color32::from_rgba_premultiplied(23, 10, 12, 23);
pub const DIFF_DEL_TEXT: Color32 = Color32::from_rgb(0xFE, 0xCD, 0xD3);

// ── Context ring track & fill ─────────────────────────────────────────────────

pub const RING_TRACK: Color32 = Color32::from_rgb(0x1E, 0x22, 0x30);
pub const RING_VIOLET: Color32 = Color32::from_rgb(0xA7, 0x8B, 0xFA);

// ── Corner radii ──────────────────────────────────────────────────────────────

pub const R_ISLAND: CornerRadius = CornerRadius::same(12);
pub const R_CARD: CornerRadius = CornerRadius::same(10);
pub const R_CTRL: CornerRadius = CornerRadius::same(7);
pub const R_CHIP: CornerRadius = CornerRadius::same(5);
pub const R_PILL: CornerRadius = CornerRadius::same(255);

/// Asymmetric user message bubble rounding (`11 11 4 11`).
pub const R_USER_BUBBLE: CornerRadius = CornerRadius {
    nw: 11,
    ne: 11,
    se: 4,
    sw: 11,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Paint a small flat status dot (`ok`, `err`, `run`, `idle`).
pub fn paint_status_dot(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    painter.circle_filled(center, radius, color);
}

/// Paint a tiny `3×3` footer dot separator (`#2D3247`).
pub fn paint_footer_dot(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(6.0, 14.0), eframe::egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 1.5, DOT_SEP);
}

/// Draw a flat borderless clickable pill button with hover tint transition.
#[allow(clippy::too_many_arguments)]
pub fn flat_pill_button(
    ui: &mut Ui,
    label: &str,
    font: FontId,
    bg: Color32,
    bg_hover: Color32,
    fg: Color32,
    fg_hover: Color32,
    pad: Vec2,
    rounding: CornerRadius,
) -> eframe::egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::WHITE);
    let size = Vec2::new(
        (galley.size().x + pad.x * 2.0).ceil(),
        (galley.size().y + pad.y * 2.0).max(20.0).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(size, eframe::egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered { bg_hover } else { bg };
        let ink = if hovered { fg_hover } else { fg };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, rounding, fill);
        }
        let pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, ink);
    }
    if resp.hovered() {
        ui.ctx()
            .set_cursor_icon(eframe::egui::CursorIcon::PointingHand);
    }
    resp
}

/// Compact token formatting for turn footers (`19.2k tok`, `840 tok`).
#[allow(dead_code)]
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

/// Compact duration formatting (`412 ms` below 1s, `12.4s` at/above 1s).
pub fn format_compact_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

/// Draw a subtle floating drop shadow behind a borderless popup / preview card.
pub fn paint_soft_shadow(painter: &Painter, rect: Rect, rounding: CornerRadius) {
    let spread = [
        (
            Rect::from_min_max(
                rect.min + Vec2::new(-2.0, 4.0),
                rect.max + Vec2::new(2.0, 10.0),
            ),
            32,
        ),
        (
            Rect::from_min_max(
                rect.min + Vec2::new(-1.0, 2.0),
                rect.max + Vec2::new(1.0, 5.0),
            ),
            44,
        ),
    ];
    for (r, alpha) in spread {
        painter.rect_filled(r, rounding, Color32::from_rgba_unmultiplied(0, 0, 0, alpha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_tokens_formats_small_k_and_m() {
        assert_eq!(format_compact_tokens(0), "0 tok");
        assert_eq!(format_compact_tokens(840), "840 tok");
        assert_eq!(format_compact_tokens(1_000), "1.0k tok");
        assert_eq!(format_compact_tokens(19_240), "19.2k tok");
        assert_eq!(format_compact_tokens(1_250_000), "1.2M tok");
    }

    #[test]
    fn compact_duration_formats_ms_and_seconds() {
        assert_eq!(format_compact_duration(412), "412 ms");
        assert_eq!(format_compact_duration(1_000), "1.0s");
        assert_eq!(format_compact_duration(12_400), "12.4s");
    }
}
