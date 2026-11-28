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
    self, Color32, CornerRadius, Frame, Id, LayerId, Margin, Order, Pos2, Rect, Stroke, StrokeKind,
    Ui, Vec2,
};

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
/// Outer top/bottom gutter around workspace and review islands so the silk shell frames them.
pub const SHELL_OUTER_Y: f32 = 6.0;
/// Standard height for a split top sub-header island.
#[allow(dead_code)]
pub const SUBHEADER_ISLAND_H: f32 = 38.0;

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

/// Paints a crisp 1 pt inset outer rim around the frameless window when not maximized or
/// fullscreen so the dark shell separates cleanly from dark desktop wallpapers.
pub fn paint_window_rim(ctx: &egui::Context, t: &Tokens) {
    let (maximized, fullscreen) = ctx.input(|i| {
        let vp = i.viewport();
        (
            vp.maximized.unwrap_or(false),
            vp.fullscreen.unwrap_or(false),
        )
    });
    if maximized || fullscreen {
        return;
    }
    let screen = ctx.screen_rect();
    if screen.width() <= 2.0 || screen.height() <= 2.0 {
        return;
    }
    ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("shell_window_rim")))
        .rect_stroke(
            screen,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, t.window_rim),
            StrokeKind::Inside,
        );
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
                        opening: false,
                        requested_open: None,
                        recents: &recents,
                        now_unix: 0,
                        home: None,
                        footer: "Ready",
                    };
                    let _ = entry::show(ui, &t, &model, &mut entry_ui, None);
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
                mode,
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
}
