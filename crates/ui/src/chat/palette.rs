// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Flat Obsidian-Neon tonal palette and borderless paint helpers for the Chat surface.
//!
//! Source of truth: `docs/flat-obsidian-neon-chat.html`.
//! Rule: no structural strokes or hairline dividers; depth comes from surface steps
//! (`SHELL_BG -> WELL_BG -> SURFACE_1 -> SURFACE_2 -> SURFACE_3`) and nested `INSET_BG` wells.
//! Controls carry the shared 1 pt border. This palette is the app-wide reference; see
//! `docs/design-guidelines.md`.

use eframe::egui::{Color32, CornerRadius, FontId, Painter, Pos2, Rect, Shape, Stroke, Ui, Vec2};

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

/// Bright heading / active tab / user bubble / tool name ink (`--text-heading`).
pub const TEXT_HEADING: Color32 = Color32::from_rgb(0xF0, 0xF2, 0xF8);
/// Editorial prose body ink (`--text-primary`).
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xD9, 0xDD, 0xE8);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x98, 0xA0, 0xB5);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x5C, 0x63, 0x7A);
/// Placeholder text in empty inputs: a step below `TEXT_MUTED`, present but quiet.
pub const TEXT_PLACEHOLDER: Color32 = Color32::from_rgb(0x41, 0x47, 0x5A);
pub const CODE_TEXT: Color32 = Color32::from_rgb(0xCB, 0xD5, 0xE1);
/// Subtle circular bullet dot in editorial prose lists (`#737B92`).
pub const BULLET_DOT: Color32 = Color32::from_rgb(0x73, 0x7B, 0x92);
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

/// The chat island: the same corners as every other content island.
pub const R_ISLAND: CornerRadius = CornerRadius::same(crate::shell::ISLAND_RADIUS);
pub const R_CARD: CornerRadius = CornerRadius::same(10);
pub const R_CTRL: CornerRadius = CornerRadius::same(7);
pub const R_CHIP: CornerRadius = CornerRadius::same(5);
pub const R_PILL: CornerRadius = CornerRadius::same(255);

/// Asymmetric user message bubble rounding (`12 12 4 12`).
pub const R_USER_BUBBLE: CornerRadius = CornerRadius {
    nw: 12,
    ne: 12,
    se: 4,
    sw: 12,
};

// ── Geometric Vector Glyphs (zero font-fallback dependency) ──────────────────

/// Crisp vector UI glyphs that replace Unicode symbols missing from egui's bundled fonts
/// (`↩`, `↳`, `⌖`, `⚡`, `▶`, `▼`, `▲`, `✕`, `↓`, `→`, `⏎`, `✓`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphIcon {
    /// Curved return-left arrow (`↩ Reply`).
    Reply,
    /// Right-angle branch arrow (`↳ Replying to ...`).
    ReplyBranch,
    /// Precision target crosshair (`⌖ Selection`).
    Target,
    /// Crisp lightning bolt (`⚡ Rebuild` / `⚡ Launch`).
    Bolt,
    /// Subtle git-pull / sync icon (`Pull & Clean`).
    GitPull,
    /// Solid small right triangle (`▶`).
    TriRight,
    /// Solid small down triangle (`▼`).
    TriDown,
    /// Solid small up triangle (`▲`).
    TriUp,
    /// Crisp close cross (`✕` / `×`).
    Close,
    /// Downward scroll arrow (`↓ Live`).
    ScrollDown,
    /// Return/Enter key arrow (`⏎`).
    #[allow(dead_code)]
    ReturnKey,
    /// Crisp checkmark (`✓ Copied`).
    Check,
    /// Two offset rounded sheets (`Copy`).
    Copy,
    /// Arrow down into a tray (`Reuse`: load a prompt back into the composer).
    Reuse,
    /// Pencil (`Edit`: edit a sent prompt in place and resend it).
    Edit,
    /// Circular arrow (`Retry`: run the last prompt again).
    Retry,
    /// Forward slash (`/` commands).
    Slash,
}

/// Paint a crisp geometric `GlyphIcon` centered at `c` (roughly 10×10 pt visual bounds).
pub fn paint_glyph_icon(p: &Painter, c: Pos2, icon: GlyphIcon, color: Color32) {
    let s = Stroke::new(1.35_f32, color);
    match icon {
        GlyphIcon::Reply => {
            // Left-pointing arrowhead at (-4.0, -1.5) + curved hook down to (+3.5, +3.0).
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-1.3, -4.0),
                    c + Vec2::new(-4.0, -1.5),
                    c + Vec2::new(-1.3, 1.0),
                ],
                s,
            ));
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-3.6, -1.5),
                    c + Vec2::new(1.8, -1.5),
                    c + Vec2::new(3.5, -0.3),
                    c + Vec2::new(3.8, 1.4),
                    c + Vec2::new(2.6, 3.0),
                    c + Vec2::new(0.4, 3.3),
                ],
                s,
            ));
        }
        GlyphIcon::ReplyBranch => {
            // L-shaped down-then-right arrow (`↳`).
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-3.2, -3.5),
                    c + Vec2::new(-3.2, 1.5),
                    c + Vec2::new(3.4, 1.5),
                ],
                s,
            ));
            p.add(Shape::line(
                vec![
                    c + Vec2::new(1.0, -1.0),
                    c + Vec2::new(3.6, 1.5),
                    c + Vec2::new(1.0, 4.0),
                ],
                s,
            ));
        }
        GlyphIcon::Target => {
            // Crosshair circle + 4 cardinal ticks (`⌖`).
            let thin = Stroke::new(1.2_f32, color);
            p.circle_stroke(c, 3.1, thin);
            p.line_segment([c + Vec2::new(0.0, -5.0), c + Vec2::new(0.0, -2.2)], thin);
            p.line_segment([c + Vec2::new(0.0, 2.2), c + Vec2::new(0.0, 5.0)], thin);
            p.line_segment([c + Vec2::new(-5.0, 0.0), c + Vec2::new(-2.2, 0.0)], thin);
            p.line_segment([c + Vec2::new(2.2, 0.0), c + Vec2::new(5.0, 0.0)], thin);
        }
        GlyphIcon::Bolt => {
            // Two-triangle solid lightning bolt (`⚡`).
            let top = vec![
                c + Vec2::new(1.0, -5.2),
                c + Vec2::new(-3.6, 0.5),
                c + Vec2::new(0.4, 0.5),
            ];
            let bot = vec![
                c + Vec2::new(3.6, -0.5),
                c + Vec2::new(-0.4, -0.5),
                c + Vec2::new(-1.0, 5.2),
            ];
            p.add(Shape::convex_polygon(top, color, Stroke::NONE));
            p.add(Shape::convex_polygon(bot, color, Stroke::NONE));
        }
        GlyphIcon::GitPull => {
            // Subtle git-pull / sync downward arrow above a clean baseline bar.
            let thin = Stroke::new(1.3_f32, color);
            p.line_segment([c + Vec2::new(0.0, -4.6), c + Vec2::new(0.0, 1.8)], thin);
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-2.8, -0.8),
                    c + Vec2::new(0.0, 2.0),
                    c + Vec2::new(2.8, -0.8),
                ],
                thin,
            ));
            p.line_segment([c + Vec2::new(-3.4, 4.4), c + Vec2::new(3.4, 4.4)], thin);
        }
        GlyphIcon::TriRight => {
            let pts = vec![
                c + Vec2::new(-2.4, -3.4),
                c + Vec2::new(3.0, 0.0),
                c + Vec2::new(-2.4, 3.4),
            ];
            p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        GlyphIcon::TriDown => {
            let pts = vec![
                c + Vec2::new(-3.4, -2.2),
                c + Vec2::new(3.4, -2.2),
                c + Vec2::new(0.0, 3.0),
            ];
            p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        GlyphIcon::TriUp => {
            let pts = vec![
                c + Vec2::new(-3.4, 2.2),
                c + Vec2::new(3.4, 2.2),
                c + Vec2::new(0.0, -3.0),
            ];
            p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        GlyphIcon::Close => {
            crate::icons::paint_clear_x_icon(p, c, 3.3, color);
        }
        GlyphIcon::ScrollDown => {
            crate::icons::paint_scroll_down(p, c, color);
        }
        GlyphIcon::ReturnKey => {
            // Down-from-right then left arrowhead (`⏎`).
            let thin = Stroke::new(1.25_f32, color);
            p.add(Shape::line(
                vec![
                    c + Vec2::new(3.4, -3.2),
                    c + Vec2::new(3.4, 1.2),
                    c + Vec2::new(-3.2, 1.2),
                ],
                thin,
            ));
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-1.0, -1.0),
                    c + Vec2::new(-3.4, 1.2),
                    c + Vec2::new(-1.0, 3.4),
                ],
                thin,
            ));
        }
        GlyphIcon::Check => {
            crate::icons::paint_check_icon(p, c, color);
        }
        GlyphIcon::Copy => {
            // Back sheet (only its exposed top/right edge) + front sheet outline.
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-2.2, -2.4),
                    c + Vec2::new(-2.2, -4.3),
                    c + Vec2::new(4.3, -4.3),
                    c + Vec2::new(4.3, 2.2),
                    c + Vec2::new(2.4, 2.2),
                ],
                s,
            ));
            p.rect_stroke(
                Rect::from_min_max(c + Vec2::new(-4.3, -2.2), c + Vec2::new(2.2, 4.3)),
                CornerRadius::same(1),
                s,
                eframe::egui::StrokeKind::Middle,
            );
        }
        GlyphIcon::Reuse => {
            // Open tray with an arrow dropping into it.
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-4.3, 1.2),
                    c + Vec2::new(-4.3, 4.3),
                    c + Vec2::new(4.3, 4.3),
                    c + Vec2::new(4.3, 1.2),
                ],
                s,
            ));
            p.add(Shape::line_segment(
                [c + Vec2::new(0.0, -4.6), c + Vec2::new(0.0, 1.8)],
                s,
            ));
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-2.4, -0.6),
                    c + Vec2::new(0.0, 1.8),
                    c + Vec2::new(2.4, -0.6),
                ],
                s,
            ));
        }
        GlyphIcon::Slash => {
            p.line_segment([c + Vec2::new(2.4, -4.6), c + Vec2::new(-2.4, 4.6)], s);
        }
        GlyphIcon::Retry => {
            // Three-quarter circle, open at the top right, with its arrowhead.
            let r = 4.0_f32;
            let pts: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = (-60.0_f32 + 285.0 * i as f32 / 16.0).to_radians();
                    c + Vec2::new(a.cos(), a.sin()) * r
                })
                .collect();
            // The stroke runs back toward the gap; its head points along that tangent.
            let a0 = (-60.0_f32).to_radians();
            let dir = Vec2::new(a0.sin(), -a0.cos());
            let side = Vec2::new(-dir.y, dir.x);
            let end = pts[0];
            p.add(Shape::line(pts, s));
            p.add(Shape::line(
                vec![
                    end - dir * 2.2 + side * 1.9,
                    end,
                    end - dir * 2.2 - side * 1.9,
                ],
                s,
            ));
        }
        GlyphIcon::Edit => {
            // Diagonal pencil: two parallel body edges, a pointed tip, and a capped end.
            let n = Vec2::new(1.1, 1.1);
            let top = c + Vec2::new(2.8, -4.4);
            let base = c + Vec2::new(-2.4, 0.8);
            let tip = c + Vec2::new(-4.2, 4.2);
            p.add(Shape::line(
                vec![top - n, base - n, tip, base + n, top + n],
                s,
            ));
            p.add(Shape::line(vec![top - n, top + n], s));
        }
    }
}

/// Icon-only ghost button for message action rows: transparent at rest, `SURFACE_2` wash on
/// hover, icon `fg` -> `TEXT_HEADING`. The label lives in the tooltip.
pub fn ghost_icon_button(
    ui: &mut Ui,
    icon: GlyphIcon,
    fg: Color32,
    tooltip: &str,
) -> eframe::egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 22.0), eframe::egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter().rect_filled(rect, R_CHIP, SURFACE_2);
        }
        let ink = if hovered && fg == TEXT_MUTED {
            TEXT_HEADING
        } else {
            fg
        };
        paint_glyph_icon(ui.painter(), rect.center(), icon, ink);
    }
    resp.widget_info(|| {
        eframe::egui::WidgetInfo::labeled(eframe::egui::WidgetType::Button, true, tooltip)
    });
    resp.on_hover_cursor(eframe::egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Test helper: accessible labels of every widget in a frame's output (icon-only buttons have
/// no painted text, so tests find them by label).
#[cfg(test)]
pub fn accessible_labels(out: &eframe::egui::FullOutput) -> Vec<String> {
    out.platform_output
        .accesskit_update
        .as_ref()
        .map(|u| {
            u.nodes
                .iter()
                .filter_map(|(_, n)| n.label().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Paint a small flat status dot (`ok`, `err`, `run`, `idle`).
pub fn paint_status_dot(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    painter.circle_filled(center, radius, color);
}

/// Paint a tiny `3×3` footer dot separator (`#2D3247`).
pub fn paint_footer_dot(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(5.0, 14.0), eframe::egui::Sense::hover());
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
    flat_icon_pill_button(
        ui, None, label, font, bg, bg_hover, fg, fg_hover, pad, rounding,
    )
}

/// Draw a flat borderless clickable pill button with an optional leading geometric `GlyphIcon`.
#[allow(clippy::too_many_arguments)]
pub fn flat_icon_pill_button(
    ui: &mut Ui,
    icon: Option<GlyphIcon>,
    label: &str,
    font: FontId,
    bg: Color32,
    bg_hover: Color32,
    fg: Color32,
    fg_hover: Color32,
    pad: Vec2,
    rounding: CornerRadius,
) -> eframe::egui::Response {
    let galley = if label.is_empty() {
        None
    } else {
        Some(
            ui.painter()
                .layout_no_wrap(label.to_string(), font, Color32::WHITE),
        )
    };
    let icon_w = if icon.is_some() { 11.0 } else { 0.0 };
    let icon_gap = if icon.is_some() && galley.is_some() {
        4.5
    } else {
        0.0
    };
    let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
    let text_h = galley.as_ref().map_or(12.0, |g| g.size().y);
    let size = Vec2::new(
        (icon_w + icon_gap + text_w + pad.x * 2.0).ceil(),
        (text_h + pad.y * 2.0).max(20.0).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(size, eframe::egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered { bg_hover } else { bg };
        let ink = if hovered { fg_hover } else { fg };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, rounding, fill);
        }
        let mut x = rect.left() + pad.x;
        if let Some(ic) = icon {
            paint_glyph_icon(
                ui.painter(),
                Pos2::new(x + icon_w * 0.5, rect.center().y),
                ic,
                ink,
            );
            x += icon_w + icon_gap;
        }
        if let Some(g) = galley {
            let pos = Pos2::new(x, rect.center().y - g.size().y * 0.5);
            ui.painter().galley(pos, g, ink);
        }
    }
    if resp.hovered() {
        ui.ctx()
            .set_cursor_icon(eframe::egui::CursorIcon::PointingHand);
    }
    resp
}

/// Flat `.subtle-btn` (transparent at rest, `SURFACE_2` hover, `TEXT_MUTED` -> `TEXT_HEADING`).
pub fn subtle_icon_button(
    ui: &mut Ui,
    icon: Option<GlyphIcon>,
    label: &str,
    fg: Color32,
) -> eframe::egui::Response {
    flat_icon_pill_button(
        ui,
        icon,
        label,
        FontId::proportional(11.5),
        Color32::TRANSPARENT,
        SURFACE_2,
        fg,
        TEXT_HEADING,
        Vec2::new(7.0, 3.0),
        R_CHIP,
    )
}

/// Compact token formatting for turn footers (`19.2k tok`, `840 tok`).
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
