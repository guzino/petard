// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Unified obsidian-silk gradient window shell and recessed matte island helpers.
//!
//! Paints a single continuous multi-lobe dark gradient across the entire viewport on
//! `LayerId::background()` using a cached 32x20 subdivided `egui::epaint::Mesh` with
//! deterministic 4x4 Bayer ordered dithering (zero GPU shaders or textures). Structural
//! panels sit transparently on top of this backdrop, while content panes sit inside
//! recessed `#0B080C` islands separated by negative space.

use eframe::egui::epaint::{Mesh, Shape, Vertex};
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Frame, Key, LayerId, Layout, Margin,
    Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use crate::icons;
use crate::theme::Tokens;

/// Horizontal transparent gutter between the main workspace island and the Human Review island.
/// Doubles as the drag-to-resize hit zone.
pub const SHELL_GUTTER_X: f32 = 8.0;
/// Vertical transparent gutter between a split top toolbar island and its main canvas island.
pub const SHELL_GUTTER_Y: f32 = 6.0;
/// Outer right bezel beside the rightmost island at normal desktop widths (`>= 900 pt`).
pub const SHELL_OUTER_RIGHT: f32 = 10.0;
/// Tighter outer right bezel below `SHELL_COMPACT_BREAKPOINT` so code/diffs keep usable width.
pub const SHELL_OUTER_RIGHT_COMPACT: f32 = 6.0;
/// Viewport width threshold below which `SHELL_OUTER_RIGHT_COMPACT` applies.
pub const SHELL_COMPACT_BREAKPOINT: f32 = 900.0;
/// Crisp corner radius shared by recessed content islands.
pub const ISLAND_RADIUS: u8 = 8;
/// Padding around a header row at the top of an island (the chat header, the side dock
/// header): the row's 27 pt controls then sit 8 pt from the island's top and side edges.
pub const ISLAND_HEADER_INSET_X: f32 = 8.0;
pub const ISLAND_HEADER_INSET_TOP: f32 = 4.0;

/// [`ISLAND_HEADER_INSET_X`] / [`ISLAND_HEADER_INSET_TOP`] as a frame margin.
pub fn island_header_margin() -> Margin {
    Margin {
        left: ISLAND_HEADER_INSET_X as i8,
        right: ISLAND_HEADER_INSET_X as i8,
        top: ISLAND_HEADER_INSET_TOP as i8,
        bottom: 0,
    }
}

/// Outer top/bottom gutter around workspace and review islands so the silk shell frames them.
pub const SHELL_OUTER_Y: f32 = 6.0;
/// Standard height for a split top sub-header island.
#[allow(dead_code)]
pub const SUBHEADER_ISLAND_H: f32 = 38.0;

/// Base obsidian-silk shell fill (`#131419`), lifted above `#09090C` recessed matte islands.
pub const SHELL_BG: Color32 = Color32::from_rgb(0x13, 0x14, 0x19);
// ── Shared control language (mirrors the Agents chat: `crate::chat::palette`) ─────────────
// Buttons, dropdown triggers, steppers and segmented tracks: `SURFACE_2` fill with a 1 px
// `DOT_SEP` border, a lighter fill + border on hover, violet border when focused or open.
// Text inputs sit one step lower (`SURFACE_1`) with the same border rules.

/// Rest fill for controls (`#171A25`, chat `SURFACE_2`).
pub const CONTROL_BG: Color32 = crate::chat::palette::SURFACE_2;
/// Hover fill for controls (`#202433`, chat `SURFACE_3`).
pub const CONTROL_HOVER_BG: Color32 = crate::chat::palette::SURFACE_3;
/// Pressed fill for controls (`#242737`, chat `BTN_HOVER`).
pub const CONTROL_ACTIVE_BG: Color32 = crate::chat::palette::BTN_HOVER;
/// Disabled fill for controls (`#11131B`, chat `SURFACE_1`).
pub const CONTROL_DISABLED_BG: Color32 = crate::chat::palette::SURFACE_1;
/// Selected pill / row fill (`#272045`, chat `VIOLET_TINT_HI`).
pub const CONTROL_SELECTED_BG: Color32 = crate::chat::palette::VIOLET_TINT_HI;
/// 1 px control border at rest (`#2D3247`, chat `DOT_SEP`).
pub const CONTROL_BORDER: Color32 = crate::chat::palette::DOT_SEP;
/// 1 px control border on hover (`#3E4560`).
pub const CONTROL_BORDER_HOVER: Color32 = Color32::from_rgb(0x3E, 0x45, 0x60);
/// Fill for text inputs (`#11131B`, chat `SURFACE_1`).
pub const INPUT_BG: Color32 = crate::chat::palette::SURFACE_1;
/// Control corner radius (chat `R_CTRL`).
pub const CONTROL_RADIUS: u8 = 7;
/// Single-line control height (chat header / composer pills).
pub const CONTROL_HEIGHT: f32 = 27.0;
/// Accent for primary actions, on-states, focus (chat `VIOLET`).
pub const ACCENT: Color32 = crate::chat::palette::VIOLET;
pub const ACCENT_HOVER: Color32 = crate::chat::palette::VIOLET_HOVER;
/// Focus / open border.
pub const ACCENT_FOCUS: Color32 = Color32::from_rgb(0x8D, 0x63, 0xFF);
/// Attention dot on an icon (dock tabs, title-bar status): works, but needs a look.
pub const ATTENTION_WARN: Color32 = crate::chat::palette::AMBER_TEXT;
/// Attention dot on an icon: not working (unreachable, offline).
pub const ATTENTION_ERROR: Color32 = crate::chat::palette::ROSE_TEXT;

/// Fill for themed search fields (same as text inputs).
pub const SEARCH_INPUT_BG: Color32 = INPUT_BG;
/// Hover fill for themed search fields.
pub const SEARCH_INPUT_HOVER_BG: Color32 = INPUT_BG;
/// Corner radius for themed search fields.
pub const SEARCH_INPUT_RADIUS: u8 = CONTROL_RADIUS;
/// Single-line height for themed search fields.
pub const SEARCH_INPUT_HEIGHT: f32 = CONTROL_HEIGHT;

/// Paints the chat-style 1 px control border: violet when focused/open, lighter on hover.
pub fn paint_control_border(ui: &egui::Ui, rect: Rect, hovered: bool, focused: bool) {
    let color = if focused {
        ACCENT_FOCUS
    } else if hovered {
        CONTROL_BORDER_HOVER
    } else {
        CONTROL_BORDER
    };
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(CONTROL_RADIUS),
        Stroke::new(1.0_f32, color),
        StrokeKind::Inside,
    );
}

/// The keyboard focus ring for a custom-painted clickable row or cell (#292): an
/// `ACCENT_FOCUS` border while `resp` has focus (Tab, arrow keys). Call it right after the
/// row is allocated: it paints on a sublayer just above the row's layer, so the row's own
/// fills and text, painted later, never cover it. Clipped like the row (scroll areas).
pub fn paint_row_focus(ui: &egui::Ui, resp: &egui::Response) {
    if !resp.has_focus() {
        return;
    }
    // Tab onto a row below the fold brings it into view (egui does this only for its own
    // widgets).
    if resp.gained_focus() {
        resp.scroll_to_me(None);
    }
    let parent = ui.layer_id();
    let layer = egui::LayerId::new(parent.order, parent.id.with("row_focus_ring"));
    ui.ctx().set_sublayer(parent, layer);
    ui.ctx()
        .layer_painter(layer)
        .with_clip_rect(ui.clip_rect())
        .rect_stroke(
            resp.rect,
            CornerRadius::same(CONTROL_RADIUS),
            Stroke::new(1.0_f32, ACCENT_FOCUS),
            StrokeKind::Inside,
        );
}

#[allow(unused_imports)]
pub use crate::widgets::{
    claim_middle_press, keyed_popup_offset, middle_autoscroll, middle_autoscroll_step,
    modal_chrome, modal_header, modal_shell_frame, movable_modal_area, paint_kit_icon,
    popover_frame, popup_drag_handle, popup_offset, themed_button, themed_button_width,
    themed_button_with_icon, themed_checkbox, themed_context_menu, themed_danger_button,
    themed_disclosure, themed_dropdown, themed_ghost_button, themed_ghost_button_with_icon,
    themed_icon_button, themed_menu_item, themed_menu_separator, themed_modal,
    themed_primary_button, themed_region_menu, themed_secondary_button, themed_segmented_control,
    themed_selectable, themed_slider_i32, themed_stepper_i32, themed_text_area, themed_text_input,
    themed_toggle, ButtonVariant, DropdownOption, DropdownResponse, KitIcon, MenuItem, ModalHeader,
    ModalResponse, SegmentOption, SegmentedResponse, TextInputOptions, TextInputResponse,
    MODAL_BACKDROP, MODAL_HEADER_H,
};

/// Subdivided grid columns for the cached obsidian-silk backdrop mesh.
pub const BACKDROP_COLS: usize = 32;
/// Subdivided grid rows for the cached obsidian-silk backdrop mesh.
pub const BACKDROP_ROWS: usize = 20;

/// Base obsidian-silk shell RGB (`#131419`), lifted above `#09090C` matte islands so recessed
/// surfaces separate purely through negative space and tonal contrast (zero border lines).
const BASE_RGB: [f32; 3] = [19.0, 20.0, 25.0];

/// Standard 4x4 Bayer threshold matrix (values 0..15) for deterministic anti-banding dithering.
const BAYER_4X4: [[f32; 4]; 4] = [
    [0.0, 8.0, 2.0, 10.0],
    [12.0, 4.0, 14.0, 6.0],
    [3.0, 11.0, 1.0, 9.0],
    [15.0, 7.0, 13.0, 5.0],
];

/// Outer right bezel width for a given window width.
pub fn outer_right_bezel(window_w: f32) -> f32 {
    if window_w < SHELL_COMPACT_BREAKPOINT {
        SHELL_OUTER_RIGHT_COMPACT
    } else {
        SHELL_OUTER_RIGHT
    }
}

/// Deterministic 4x4 Bayer dither offset in `[-0.5, 0.5)` RGB units.
pub fn bayer_dither_offset(col: usize, row: usize) -> f32 {
    BAYER_4X4[row & 3][col & 3] / 16.0 - 0.5
}

/// Evaluates the 3-lobe obsidian-silk backdrop lighting field at normalized coordinates
/// `u = x / W`, `v = y / H` in `[0.0, 1.0]`, returning floating-point RGB in `0.0..=255.0`.
pub fn sample_backdrop_rgb(u: f32, v: f32) -> [f32; 3] {
    let u = u.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);

    // Lobe 1: primary top-center-right diagonal silk band rotated -18 deg.
    let dx1 = u - 0.62;
    let dy1 = v - 0.05;
    let angle = -18.0_f32.to_radians();
    let (sin_a, cos_a) = angle.sin_cos();
    let rx1 = (dx1 * cos_a - dy1 * sin_a) / 0.24;
    let ry1 = (dx1 * sin_a + dy1 * cos_a) / 0.22;
    let w1 = (-0.5 * (rx1 * rx1 + ry1 * ry1)).exp();

    // Lobe 2: soft upper-left rail illumination.
    let rx2 = (u - 0.14) / 0.28;
    let ry2 = (v - 0.04) / 0.30;
    let w2 = (-0.5 * (rx2 * rx2 + ry2 * ry2)).exp();

    // Lobe 3: secondary bottom-right corner counter-sheen.
    let rx3 = (u - 0.99) / 0.22;
    let ry3 = (v - 0.99) / 0.28;
    let w3 = (-0.5 * (rx3 * rx3 + ry3 * ry3)).exp();

    [
        (BASE_RGB[0] + 16.0 * w1 + 10.0 * w2 + 7.0 * w3).clamp(0.0, 255.0),
        (BASE_RGB[1] + 16.0 * w1 + 10.0 * w2 + 7.0 * w3).clamp(0.0, 255.0),
        (BASE_RGB[2] + 19.0 * w1 + 12.0 * w2 + 9.0 * w3).clamp(0.0, 255.0),
    ]
}

fn quantize_rgb(rgb: [f32; 3], dither: f32) -> Color32 {
    Color32::from_rgb(
        (rgb[0] + dither).round().clamp(0.0, 255.0) as u8,
        (rgb[1] + dither).round().clamp(0.0, 255.0) as u8,
        (rgb[2] + dither).round().clamp(0.0, 255.0) as u8,
    )
}

/// Samples the quantized obsidian-silk backdrop color at `pos` inside `screen`.
pub fn sample_backdrop_color(pos: Pos2, screen: Rect) -> Color32 {
    let w = screen.width().max(1.0);
    let h = screen.height().max(1.0);
    let u = (pos.x - screen.left()) / w;
    let v = (pos.y - screen.top()) / h;
    quantize_rgb(sample_backdrop_rgb(u, v), 0.0)
}

/// Builds the 32x20 subdivided backdrop mesh covering `rect`.
pub fn build_backdrop_mesh(rect: Rect) -> Mesh {
    let cols = BACKDROP_COLS;
    let rows = BACKDROP_ROWS;
    let stride = cols + 1;
    let mut mesh = Mesh::default();
    mesh.vertices.reserve(stride * (rows + 1));
    mesh.indices.reserve(cols * rows * 6);

    let w = rect.width().max(1.0);
    let h = rect.height().max(1.0);

    for row in 0..=rows {
        let v = row as f32 / rows as f32;
        let y = rect.top() + v * h;
        for col in 0..=cols {
            let u = col as f32 / cols as f32;
            let x = rect.left() + u * w;
            let color = quantize_rgb(sample_backdrop_rgb(u, v), bayer_dither_offset(col, row));
            mesh.vertices.push(Vertex {
                pos: Pos2::new(x, y),
                uv: Pos2::ZERO,
                color,
            });
        }
    }

    for row in 0..rows {
        for col in 0..cols {
            let tl = (row * stride + col) as u32;
            let tr = tl + 1;
            let bl = ((row + 1) * stride + col) as u32;
            let br = bl + 1;
            mesh.indices.extend_from_slice(&[tl, tr, br, tl, br, bl]);
        }
    }

    mesh
}

/// Viewport-keyed cache for the obsidian-silk backdrop mesh (rebuilt only on resize).
pub struct ShellBackdropCache {
    rect: Rect,
    mesh: Mesh,
    rebuilds: u64,
}

impl Default for ShellBackdropCache {
    fn default() -> Self {
        Self {
            rect: Rect::NOTHING,
            mesh: Mesh::default(),
            rebuilds: 0,
        }
    }
}

impl ShellBackdropCache {
    /// Returns the cached mesh for `rect`, rebuilding only when the viewport rect changes.
    pub fn ensure_mesh(&mut self, rect: Rect) -> &Mesh {
        if self.mesh.is_empty() || self.rect != rect {
            self.rect = rect;
            self.mesh = build_backdrop_mesh(rect);
            self.rebuilds += 1;
        }
        &self.mesh
    }

    /// Paints the unified gradient backdrop once on `LayerId::background()`.
    pub fn paint(&mut self, ctx: &egui::Context) {
        let screen = ctx.screen_rect();
        if screen.width() <= 0.0 || screen.height() <= 0.0 {
            return;
        }
        let mesh = self.ensure_mesh(screen).clone();
        ctx.layer_painter(LayerId::background())
            .add(Shape::mesh(mesh));
    }

    #[cfg(test)]
    pub fn rebuild_count(&self) -> u64 {
        self.rebuilds
    }
}

/// The frameless window has no painted outer stroke. A 1 pt rim read as a border on the
/// desktop, so this stays a no-op. `window_rim` remains on the theme for callers that
/// still pass tokens through.
pub fn paint_window_rim(_ctx: &egui::Context, t: &Tokens) {
    let _ = t.window_rim;
}

/// Standard matte-obsidian recessed island frame (`#09090C` fill, 8 pt corners, zero stroke).
/// Separation comes purely from tonal contrast and negative space against the silk shell.
pub fn island_frame(t: &Tokens, inner_margin: Margin) -> Frame {
    Frame::NONE
        .fill(t.bg_island)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .stroke(Stroke::NONE)
        .inner_margin(inner_margin)
}

/// Renders a two-island vertical stack inside `ui`: a `header_h` top toolbar island, an unpainted
/// `SHELL_GUTTER_Y` (6 pt) transparent gradient gutter, and a main canvas island filling the
/// remaining height.
#[allow(dead_code)]
pub fn show_split_islands<R1, R2>(
    ui: &mut Ui,
    t: &Tokens,
    header_h: f32,
    header_margin: Margin,
    body_margin: Margin,
    add_header: impl FnOnce(&mut Ui) -> R1,
    add_body: impl FnOnce(&mut Ui) -> R2,
) -> (R1, R2) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let avail = ui.available_size();
        let w = avail.x.max(1.0);
        let h_inner_w = (w - header_margin.sum().x).max(1.0);
        let h_inner_h = (header_h - header_margin.sum().y).max(1.0);
        let r1 = island_frame(t, header_margin)
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(h_inner_w, h_inner_h));
                ui.set_max_size(Vec2::new(h_inner_w, h_inner_h));
                add_header(ui)
            })
            .inner;

        ui.add_space(SHELL_GUTTER_Y);

        let rem_h = (avail.y - header_h - SHELL_GUTTER_Y).max(1.0);
        let b_inner_w = (w - body_margin.sum().x).max(1.0);
        let b_inner_h = (rem_h - body_margin.sum().y).max(1.0);
        let r2 = island_frame(t, body_margin)
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(b_inner_w, b_inner_h));
                ui.set_max_size(Vec2::new(b_inner_w, b_inner_h));
                add_body(ui)
            })
            .inner;

        (r1, r2)
    })
    .inner
}

/// Output from [`themed_search_input`] exposing layout rects and clear state.
#[derive(Debug)]
pub struct SearchInputResponse {
    #[allow(dead_code)]
    pub rect: Rect,
    pub text_response: Response,
    #[allow(dead_code)]
    pub clear_rect: Option<Rect>,
    #[allow(dead_code)]
    pub cleared: bool,
}

/// Reusable islands-themed single-line search field shared by Opening, Memory, and Facts.
///
/// Renders a soft `#11151E` rounded pill with zero border at rest, a subtle hover lift, a crisp
/// purple accent ring ONLY when focused, a leading geometric magnifying-glass icon, vertically
/// centered frameless text input, and a trailing icon-only clear (`x`) button when non-empty.
pub fn themed_search_input(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl std::hash::Hash,
    query: &mut String,
    placeholder: &str,
    width: f32,
) -> SearchInputResponse {
    let w = width.max(88.0);
    let (rect, outer_resp) =
        ui.allocate_exact_size(Vec2::new(w, SEARCH_INPUT_HEIGHT), Sense::click());
    let bg_idx = ui.painter().add(Shape::Noop);

    let icon_center = Pos2::new(rect.left() + 14.0, rect.center().y);
    let has_text = !query.is_empty();
    let right_pad = if has_text { 26.0 } else { 10.0 };
    let left_pad = 26.0;
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + left_pad, rect.top() + 2.0),
        Pos2::new(
            (rect.right() - right_pad).max(rect.left() + left_pad + 16.0),
            rect.bottom() - 2.0,
        ),
    );

    let edit_id = ui.make_persistent_id(id_salt);
    let mut edit_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(edit_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    edit_ui.set_clip_rect(edit_rect.intersect(ui.clip_rect()));
    let text_response = edit_ui.add_sized(
        edit_rect.size(),
        egui::TextEdit::singleline(query)
            .id(edit_id)
            .frame(false)
            // The edit box fills the field; keep the line in its middle, not at the top.
            .vertical_align(Align::Center)
            .font(FontId::proportional(12.5))
            .text_color(t.ink)
            .hint_text(
                RichText::new(placeholder)
                    .size(12.5)
                    .color(t.muted.gamma_multiply(0.85)),
            ),
    );
    crate::widgets::name_text_edit(ui.ctx(), edit_id, placeholder);

    let mut cleared = false;
    let mut clear_rect = None;
    if has_text {
        let cr = Rect::from_center_size(
            Pos2::new(rect.right() - 13.0, rect.center().y),
            Vec2::splat(18.0),
        );
        clear_rect = Some(cr);
        let clear_resp = ui
            .interact(cr, edit_id.with("clear"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Clear search");
        if clear_resp.hovered() {
            ui.painter()
                .rect_filled(cr, CornerRadius::same(5), t.bg_elevated);
        }
        icons::paint_clear_x_icon(
            ui.painter(),
            cr.center(),
            3.2,
            if clear_resp.hovered() { t.ink } else { t.muted },
        );
        if clear_resp.clicked() {
            query.clear();
            cleared = true;
            ui.memory_mut(|m| m.request_focus(edit_id));
        }
    }

    // Clicking the empty pill padding outside the clear button focuses the input.
    if outer_resp.clicked() && !cleared {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }

    // Escape clears a non-empty query or blurs cleanly.
    if (text_response.has_focus() || text_response.lost_focus())
        && ui.input(|i| i.key_pressed(Key::Escape))
    {
        if !query.is_empty() {
            query.clear();
            cleared = true;
        }
        ui.memory_mut(|m| m.surrender_focus(edit_id));
    }

    let has_focus = ui.memory(|m| m.has_focus(edit_id));
    let hovered = outer_resp.hovered() || text_response.hovered() || ui.rect_contains_pointer(rect);
    let fill = if has_focus {
        SEARCH_INPUT_BG
    } else if hovered {
        SEARCH_INPUT_HOVER_BG
    } else {
        SEARCH_INPUT_BG
    };
    let radius = CornerRadius::same(SEARCH_INPUT_RADIUS);
    ui.painter()
        .set(bg_idx, Shape::rect_filled(rect, radius, fill));
    if has_focus {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, t.purple.gamma_multiply(0.85)),
            StrokeKind::Inside,
        );
    }

    let icon_color = if has_focus {
        t.ink.gamma_multiply(0.88)
    } else {
        t.muted
    };
    icons::paint_search_icon(ui.painter(), icon_center, 4.0, icon_color);

    SearchInputResponse {
        rect,
        text_response,
        clear_rect,
        cleared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::RawInput;

    #[test]
    fn backdrop_evaluator_matches_reference_lobes_and_base() {
        // Primary top-center-right silk peak near (0.62, 0.05) -> ~#23242C (35, 36, 44).
        let peak = sample_backdrop_rgb(0.62, 0.05);
        assert!(
            (peak[0] - 35.0).abs() <= 3.0
                && (peak[1] - 36.0).abs() <= 3.0
                && (peak[2] - 44.0).abs() <= 3.0,
            "unexpected top silk peak: {peak:?}"
        );
        // Secondary bottom-right counter-sheen near (0.99, 0.99) -> ~#1A1B22 (26, 27, 34).
        let br = sample_backdrop_rgb(0.99, 0.99);
        assert!(
            (br[0] - 26.0).abs() <= 2.5
                && (br[1] - 27.0).abs() <= 2.5
                && (br[2] - 34.0).abs() <= 2.5,
            "unexpected bottom-right sheen: {br:?}"
        );
        // Upper-left rail lift near (0.14, 0.04) -> ~#1D1E25 (29, 30, 37), well above base.
        let ul = sample_backdrop_rgb(0.14, 0.04);
        assert!(ul[0] > BASE_RGB[0] + 8.0 && ul[2] > BASE_RGB[2] + 9.0);
        // Bottom-center obsidian-silk base -> near #131419 (19, 20, 25), clearly brighter than
        // the #09090C recessed matte islands so islands pop with zero border strokes.
        let base = sample_backdrop_rgb(0.50, 0.98);
        assert!(
            (base[0] - BASE_RGB[0]).abs() <= 1.5
                && (base[1] - BASE_RGB[1]).abs() <= 1.5
                && (base[2] - BASE_RGB[2]).abs() <= 1.5,
            "unexpected shell base: {base:?}"
        );
        assert!(
            base[0] >= 18.0 && base[2] >= 24.0,
            "shell base must stay visibly above #09090C islands: {base:?}"
        );
        // Subtle cool obsidian-slate spectral signature: B > R across sampled points.
        for (u, v) in [(0.62, 0.05), (0.14, 0.04), (0.99, 0.99), (0.50, 0.98)] {
            let rgb = sample_backdrop_rgb(u, v);
            assert!(rgb[2] > rgb[0], "expected B > R at ({u}, {v}), got {rgb:?}");
        }
    }

    #[test]
    fn bayer_dither_is_bounded_and_zero_mean_over_4x4_tile() {
        let mut sum = 0.0_f32;
        for row in 0..4 {
            for col in 0..4 {
                let d = bayer_dither_offset(col, row);
                assert!((-0.5..0.5).contains(&d), "out of range: {d}");
                sum += d;
            }
        }
        // Mean of (0..15)/16 - 0.5 is -1/32, so sum over 16 cells is -0.5.
        assert!((sum + 0.5).abs() < 1e-5, "unexpected tile sum: {sum}");
    }

    #[test]
    fn backdrop_mesh_covers_rect_and_caches_steady_frames() {
        let r1 = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut cache = ShellBackdropCache::default();
        let m1 = cache.ensure_mesh(r1);
        assert_eq!(m1.vertices.len(), (BACKDROP_COLS + 1) * (BACKDROP_ROWS + 1));
        assert_eq!(m1.indices.len(), BACKDROP_COLS * BACKDROP_ROWS * 6);
        assert_eq!(m1.vertices.first().unwrap().pos, r1.min);
        assert_eq!(m1.vertices.last().unwrap().pos, r1.max);
        assert_eq!(cache.rebuild_count(), 1);

        // Steady-state frame with identical rect must hit the cache.
        let _ = cache.ensure_mesh(r1);
        assert_eq!(cache.rebuild_count(), 1);

        // Resize triggers exactly one rebuild.
        let r2 = Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1080.0));
        let m2 = cache.ensure_mesh(r2);
        assert_eq!(m2.vertices.last().unwrap().pos, r2.max);
        assert_eq!(cache.rebuild_count(), 2);
    }

    #[test]
    fn split_islands_leave_exact_vertical_gradient_gutter() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut header_rect = Rect::NOTHING;
        let mut body_rect = Rect::NOTHING;

        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                .show(ctx, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    let (r1, r2) = show_split_islands(
                        ui,
                        &t,
                        SUBHEADER_ISLAND_H,
                        Margin::symmetric(12, 6),
                        Margin::same(12),
                        |ui| ui.min_rect(),
                        |ui| ui.min_rect(),
                    );
                    header_rect = r1;
                    body_rect = r2;
                });
        });

        // Island frames use Stroke::NONE, so outer bounds equal inner rect + margin only.
        let header_outer_bottom = header_rect.bottom() + 6.0;
        let body_outer_top = body_rect.top() - 12.0;
        let gutter = body_outer_top - header_outer_bottom;
        assert!(
            (gutter - SHELL_GUTTER_Y).abs() <= 0.5,
            "expected {SHELL_GUTTER_Y} pt gutter, got {gutter} (header_outer_bottom={header_outer_bottom}, body_outer_top={body_outer_top})"
        );
        let frame = island_frame(&t, Margin::same(12));
        assert_eq!(frame.stroke, Stroke::NONE);
        assert_eq!(frame.corner_radius, CornerRadius::same(ISLAND_RADIUS));
    }

    #[test]
    fn outer_right_bezel_tightens_below_compact_breakpoint() {
        assert_eq!(outer_right_bezel(1280.0), SHELL_OUTER_RIGHT);
        assert_eq!(outer_right_bezel(900.0), SHELL_OUTER_RIGHT);
        assert_eq!(outer_right_bezel(899.0), SHELL_OUTER_RIGHT_COMPACT);
    }

    #[test]
    fn frameless_window_has_no_outer_rim() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            paint_window_rim(ctx, &t);
        });
        assert!(
            out.shapes.is_empty(),
            "the frameless shell must not stroke an outer window border"
        );
    }

    #[test]
    fn headless_shell_renders_entry_and_workspace_review_docked_and_collapsed() {
        use crate::entry::{self, recents::Recents, EntryModel, EntryUiState};
        use crate::readiness::{Readiness, ReadinessState};
        use crate::review::{self, ReviewFeedState, ReviewMode, ReviewViewState};
        use std::sync::{Arc, Mutex};

        let t = Tokens::default();
        assert_eq!(t.bg_deep, Color32::from_rgb(0x09, 0x09, 0x0C));
        assert_eq!(t.bg_island, t.bg_deep);
        assert_eq!(island_frame(&t, Margin::same(8)).stroke, Stroke::NONE);

        // 1. Entry screen over unified backdrop + frameless rim (not maximized).
        let ctx = egui::Context::default();
        let mut cache = ShellBackdropCache::default();
        let mut entry_ui = EntryUiState::default();
        let recents = Recents::default();
        let readiness = Readiness {
            state: ReadinessState::Ready,
            full: "Sandbox ready".into(),
            compact: "Ready",
            tooltip: "Sandbox ready".into(),
        };
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run(input.clone(), |ctx| {
            cache.paint(ctx);
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                .show(ctx, |ui| {
                    let model = EntryModel {
                        readiness: &readiness,
                        banner: None,
                        opening: None,
                        open_error: None,
                        requested_open: None,
                        recents: &recents,
                        now_unix: 0,
                        home: None,
                        footer: "Ready",
                    };
                    let _ = entry::show(ui, &t, &model, &mut entry_ui);
                });
            paint_window_rim(ctx, &t);
        });
        assert!(!out.shapes.is_empty());
        assert_eq!(cache.rebuild_count(), 1);

        // 2. Workspace with Review Docked and Collapsed: verify 8 pt gutter and island geometry.
        let feed_slot = Arc::new(Mutex::new(ReviewFeedState::default()));
        for mode in [ReviewMode::Docked, ReviewMode::Collapsed] {
            let ctx = egui::Context::default();
            let mut cache = ShellBackdropCache::default();
            let mut review_state = ReviewViewState {
                dock: crate::dock::DockLayout {
                    mode,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut center_island_rect = Rect::NOTHING;
            let out = ctx.run(input.clone(), |ctx| {
                cache.paint(ctx);
                egui::SidePanel::left("nav_shell_test")
                    .exact_width(180.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                    .show(ctx, |ui| {
                        ui.label("nav");
                    });
                let _ =
                    review::show_review_panel(ctx, &t, 180.0, false, &mut review_state, &feed_slot);
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                    .show(ctx, |ui| {
                        center_island_rect = island_frame(&t, Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_min_size(ui.available_size());
                                ui.label("workspace");
                            })
                            .response
                            .rect;
                    });
                paint_window_rim(ctx, &t);
            });
            assert!(!out.shapes.is_empty());
            assert!(
                center_island_rect.width() > 600.0 && center_island_rect.height() > 600.0,
                "unexpected center island rect in {mode:?}: {center_island_rect:?}"
            );
        }
    }

    #[test]
    fn themed_search_input_paints_borderless_tonal_pill_icon_focus_ring_and_clear_button() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        // 1. Idle + empty: rounded tonal fill, zero border stroke, leading magnifying-glass icon,
        //    and no clear button.
        let mut query = String::new();
        let mut pill_rect = Rect::NOTHING;
        let mut edit_id = egui::Id::NULL;
        let mut clear_rect = None;
        let out_idle = ctx.run(input.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(t.bg_island))
                .show(ctx, |ui| {
                    let resp = themed_search_input(
                        ui,
                        &t,
                        "test_themed_search",
                        &mut query,
                        "Search",
                        220.0,
                    );
                    pill_rect = resp.rect;
                    edit_id = resp.text_response.id;
                    clear_rect = resp.clear_rect;
                });
        });
        assert!(
            clear_rect.is_none(),
            "empty query must not render clear button"
        );
        assert!(
            (pill_rect.width() - 220.0).abs() < 0.5
                && (pill_rect.height() - SEARCH_INPUT_HEIGHT).abs() < 0.5,
            "unexpected pill rect: {pill_rect:?}"
        );
        let radius = CornerRadius::same(SEARCH_INPUT_RADIUS);
        let has_fill = out_idle.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Rect(r)
                    if r.fill == SEARCH_INPUT_BG
                        && r.corner_radius == radius
                        && r.stroke == Stroke::NONE
                        && (r.rect.min - pill_rect.min).length() < 0.5
                        && (r.rect.max - pill_rect.max).length() < 0.5
            )
        });
        assert!(has_fill, "expected borderless tonal search fill at rest");
        let has_idle_stroke = out_idle.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Rect(r)
                    if r.corner_radius == radius
                        && r.stroke.width > 0.0
                        && (r.rect.min - pill_rect.min).length() < 0.5
            )
        });
        assert!(
            !has_idle_stroke,
            "idle search field must not paint a border"
        );
        let has_lens = out_idle.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Circle(c) if pill_rect.contains(c.center) && c.stroke.width > 0.0
            )
        });
        assert!(
            has_lens,
            "expected leading magnifying-glass lens inside pill"
        );

        // 2. Focused + non-empty: crisp purple focus ring and trailing clear (`x`) button.
        query = "petard".into();
        ctx.memory_mut(|m| m.request_focus(edit_id));
        let mut focused_clear = None;
        let out_focused = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(t.bg_island))
                .show(ctx, |ui| {
                    let resp = themed_search_input(
                        ui,
                        &t,
                        "test_themed_search",
                        &mut query,
                        "Search",
                        220.0,
                    );
                    focused_clear = resp.clear_rect;
                });
        });
        let cr = focused_clear.expect("non-empty query must render clear button");
        assert!(
            pill_rect.contains_rect(cr),
            "clear button {cr:?} must sit inside pill {pill_rect:?}"
        );
        let expected_focus_color = t.purple.gamma_multiply(0.85);
        let has_focus_ring = out_focused.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Rect(r)
                    if r.corner_radius == radius
                        && r.stroke.width > 0.5
                        && r.stroke.color == expected_focus_color
                        && (r.rect.min - pill_rect.min).length() < 0.5
            )
        });
        assert!(
            has_focus_ring,
            "focused search field must paint purple focus ring"
        );
        let clear_lines = out_focused
            .shapes
            .iter()
            .filter(|cs| {
                matches!(
                    &cs.shape,
                    Shape::LineSegment { points, stroke }
                        if stroke.width > 0.0
                            && cr.contains(points[0])
                            && cr.contains(points[1])
                )
            })
            .count();
        assert!(
            clear_lines >= 2,
            "expected geometric clear (x) strokes inside {cr:?}, got {clear_lines}"
        );
    }
}
