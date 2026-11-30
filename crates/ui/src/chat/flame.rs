// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Procedural Petard Live Burning Flame + Synced Lightning & Ambient Illumination.
//!
//! Renders directly with `egui::Painter` and vertex-colored `epaint::Mesh` (zero external
//! shaders, crisp at every DPI):
//! - 4-phase 4.5s color cycle (Violet -> Crimson/Pink -> Solar Orange -> Magenta -> Violet)
//! - 3 layered animated flame shapes (`outer`, `mid`, `core`) with vertical 3-stop gradients
//! - 4 rising embers/sparks
//! - 3 double-flicker lightning arcs + branch forks with synchronized ambient surge flash
//! - Localized radial ambient illumination bleeding across the pill and onto the `#08090D` well
//! - Compact mini flame (`13×17`) for active/running Agent Tabs
//! - Strict `reduce_motion()` compliance (static crisp violet flame, zero repaints).

use super::palette;
use crate::motion;
use eframe::egui::{self, Color32, FontId, Mesh, Painter, Pos2, Rect, Shape, Stroke, Ui, Vec2};
use std::f32::consts::TAU;

/// 4.5-second color-cycle period matching `docs/flat-obsidian-neon-chat.html`.
const CYCLE_SECS: f32 = 4.5;

/// Synchronized color stops at a given instant in the 4.5s cycle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlamePalette {
    pub outer_base: Color32,
    pub outer_mid: Color32,
    pub outer_tip: Color32,
    pub mid_base: Color32,
    pub mid_tip: Color32,
    pub core_base: Color32,
    pub core_tip: Color32,
    pub aura: Color32,
    pub spark: Color32,
    pub lightning_glow: Color32,
    pub lightning_core: Color32,
}

impl FlamePalette {
    /// Static violet palette used when `reduce_motion()` is active or at phase `t = 0`.
    #[allow(dead_code)]
    pub fn violet() -> Self {
        Self::at_phase(0.0)
    }

    /// Evaluate the 4-phase smooth color cycle at elapsed `t_secs`.
    pub fn at_time(t_secs: f32) -> Self {
        let phase = (t_secs.rem_euclid(CYCLE_SECS)) / CYCLE_SECS;
        Self::at_phase(phase)
    }

    /// Evaluate at normalized phase `p` in `[0.0, 1.0)`.
    pub fn at_phase(phase: f32) -> Self {
        let p = phase.rem_euclid(1.0);
        // Keyframes: 0.00 Violet, 0.25 Crimson/Pink, 0.50 Solar Orange, 0.75 Magenta, 1.00 Violet
        let seg = p * 4.0;
        let idx = (seg.floor() as usize) % 4;
        let frac = smoothstep(seg - seg.floor());

        let stops = [
            // 0: Violet (default)
            Self {
                outer_base: rgb(0x52, 0x16, 0xB8),
                outer_mid: rgb(0x94, 0x45, 0xEB),
                outer_tip: rgb(0xE0, 0xB5, 0xFF),
                mid_base: rgb(0x7C, 0x4D, 0xFF),
                mid_tip: rgb(0xF3, 0xDF, 0xFF),
                core_base: rgb(0xE9, 0xD5, 0xFF),
                core_tip: rgb(0xFF, 0xFF, 0xFF),
                aura: rgb(0xB9, 0x75, 0xF5),
                spark: rgb(0xE9, 0xD5, 0xFF),
                lightning_glow: rgb(0xC0, 0x84, 0xFC),
                lightning_core: rgb(0xFA, 0xF5, 0xFF),
            },
            // 1: Crimson / Pink
            Self {
                outer_base: rgb(0x9E, 0x11, 0x4E),
                outer_mid: rgb(0xEC, 0x48, 0x99),
                outer_tip: rgb(0xFB, 0xCF, 0xE8),
                mid_base: rgb(0xDB, 0x27, 0x77),
                mid_tip: rgb(0xFD, 0xE8, 0xF3),
                core_base: rgb(0xFB, 0xCF, 0xE8),
                core_tip: rgb(0xFF, 0xF5, 0xFA),
                aura: rgb(0xE6, 0x39, 0x73),
                spark: rgb(0xF9, 0xA8, 0xD4),
                lightning_glow: rgb(0xF4, 0x72, 0xB6),
                lightning_core: rgb(0xFF, 0xF1, 0xF2),
            },
            // 2: Solar Orange
            Self {
                outer_base: rgb(0xC2, 0x41, 0x0C),
                outer_mid: rgb(0xF9, 0x73, 0x16),
                outer_tip: rgb(0xFE, 0xF0, 0x8A),
                mid_base: rgb(0xEA, 0x58, 0x0C),
                mid_tip: rgb(0xFE, 0xF9, 0xC3),
                core_base: rgb(0xFD, 0xE0, 0x47),
                core_tip: rgb(0xFF, 0xFF, 0xFF),
                aura: rgb(0xFF, 0x5E, 0x1A),
                spark: rgb(0xFD, 0xBA, 0x74),
                lightning_glow: rgb(0xFB, 0x92, 0x3C),
                lightning_core: rgb(0xFF, 0xFB, 0xEB),
            },
            // 3: Electric Magenta
            Self {
                outer_base: rgb(0x86, 0x19, 0x8F),
                outer_mid: rgb(0xD9, 0x46, 0xEF),
                outer_tip: rgb(0xF5, 0xD0, 0xFE),
                mid_base: rgb(0xA2, 0x1C, 0xAF),
                mid_tip: rgb(0xFA, 0xE8, 0xFF),
                core_base: rgb(0xF0, 0xAB, 0xFC),
                core_tip: rgb(0xFF, 0xFF, 0xFF),
                aura: rgb(0xB8, 0x32, 0xA8),
                spark: rgb(0xF0, 0xAB, 0xFC),
                lightning_glow: rgb(0xE8, 0x79, 0xF9),
                lightning_core: rgb(0xFD, 0xF4, 0xFF),
            },
        ];

        let a = stops[idx];
        let b = stops[(idx + 1) % 4];
        Self {
            outer_base: lerp_color(a.outer_base, b.outer_base, frac),
            outer_mid: lerp_color(a.outer_mid, b.outer_mid, frac),
            outer_tip: lerp_color(a.outer_tip, b.outer_tip, frac),
            mid_base: lerp_color(a.mid_base, b.mid_base, frac),
            mid_tip: lerp_color(a.mid_tip, b.mid_tip, frac),
            core_base: lerp_color(a.core_base, b.core_base, frac),
            core_tip: lerp_color(a.core_tip, b.core_tip, frac),
            aura: lerp_color(a.aura, b.aura, frac),
            spark: lerp_color(a.spark, b.spark, frac),
            lightning_glow: lerp_color(a.lightning_glow, b.lightning_glow, frac),
            lightning_core: lerp_color(a.lightning_core, b.lightning_core, frac),
        }
    }
}

/// Render the full Flat Obsidian-Neon Live Burning Flame status pill.
///
/// Includes localized radial ambient glow on the pill and subtle outer halo bleeding onto the
/// recessed `#08090D` canvas, synchronized with the animated flame + sparks + lightning arcs.
pub fn paint_live_flame_pill(
    ui: &mut Ui,
    status_text: &str,
    elapsed_secs: Option<f32>,
    reduced_motion: bool,
) -> Rect {
    let t_secs = if reduced_motion {
        0.0
    } else {
        ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
        ui.ctx().input(|i| i.time as f32)
    };
    let pal = FlamePalette::at_time(t_secs);
    let surge = if reduced_motion {
        0.0
    } else {
        lightning_surge(t_secs)
    };

    let status_galley = ui.painter().layout_no_wrap(
        status_text.to_string(),
        FontId::proportional(12.8),
        palette::LIVE_TEXT,
    );
    let timer_str = elapsed_secs.map(|s| format!("{s:.1}s")).unwrap_or_default();
    let timer_galley = (!timer_str.is_empty()).then(|| {
        ui.painter()
            .layout_no_wrap(timer_str, FontId::monospace(11.0), palette::TEXT_MUTED)
    });

    let flame_slot_w = 24.0;
    let gap = 10.0;
    let pad_l = 11.0;
    let pad_r = 14.0;
    let timer_w = timer_galley.as_ref().map_or(0.0, |g| g.size().x + 10.0);
    let pill_w = (pad_l + flame_slot_w + gap + status_galley.size().x + timer_w + pad_r)
        .min(ui.available_width().max(120.0));
    let pill_h = 40.0;

    let (rect, _) = ui.allocate_exact_size(Vec2::new(pill_w, pill_h), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return rect;
    }

    let painter = ui.painter();
    let flame_center = Pos2::new(rect.left() + pad_l + flame_slot_w * 0.5, rect.center().y);

    // 1. Subtle outer halo bleeding onto `#08090D` well behind the pill.
    let aura_pulse = if reduced_motion {
        0.85
    } else {
        0.78 + 0.22 * (t_secs * TAU / 1.65).sin()
    };
    paint_radial_glow(
        painter,
        flame_center,
        30.0 + surge * 8.0,
        with_alpha(pal.aura, ((26.0 + surge * 24.0) * aura_pulse) as u8),
    );

    // 2. Borderless `SURFACE_1` pill base (`r = 999`).
    painter.rect_filled(rect, palette::R_PILL, palette::SURFACE_1);

    // 3. Localized radial ambient illumination clipped inside the pill (color-synced + surge).
    let pill_painter = painter.with_clip_rect(rect);
    paint_radial_glow(
        &pill_painter,
        flame_center + Vec2::new(4.0, 0.0),
        (rect.width() * 0.55).clamp(48.0, 120.0),
        with_alpha(pal.aura, ((34.0 + surge * 28.0) * aura_pulse) as u8),
    );
    paint_radial_glow(
        &pill_painter,
        flame_center,
        20.0,
        with_alpha(pal.outer_tip, ((28.0 + surge * 30.0) * aura_pulse) as u8),
    );

    // 4. Layered burning flame + rising embers + synchronized lightning arcs.
    paint_full_flame(painter, flame_center, 1.0, t_secs, &pal, reduced_motion);

    // 5. Status text & right-aligned tabular elapsed timer.
    let text_x = rect.left() + pad_l + flame_slot_w + gap;
    let status_pos = Pos2::new(text_x, rect.center().y - status_galley.size().y * 0.5);
    painter.galley(status_pos, status_galley, palette::LIVE_TEXT);

    if let Some(tg) = timer_galley {
        let tx = (rect.right() - pad_r - tg.size().x).max(text_x + 40.0);
        let ty = rect.center().y - tg.size().y * 0.5;
        painter.galley(Pos2::new(tx, ty), tg, palette::TEXT_MUTED);
    }

    rect
}

/// Compact animated burning flame (`13×17`) for active/running Agent Tabs.
#[allow(dead_code)]
pub fn paint_mini_tab_flame(painter: &Painter, center: Pos2, t_secs: f32, reduced_motion: bool) {
    let t = if reduced_motion { 0.0 } else { t_secs };
    let pal = FlamePalette::at_time(t);
    let pulse = if reduced_motion {
        0.85
    } else {
        0.78 + 0.22 * (t * TAU / 1.65).sin()
    };
    paint_radial_glow(
        painter,
        center,
        11.0,
        with_alpha(pal.aura, (46.0 * pulse) as u8),
    );

    // Mini outer flame (scaled ~0.6x)
    let sway = if reduced_motion {
        0.0
    } else {
        (t * TAU / 1.8).sin() * 0.9
    };
    let stretch = if reduced_motion {
        1.0
    } else {
        1.0 + 0.05 * (t * TAU / 1.4).cos()
    };
    let outer = flame_teardrop(center + Vec2::new(0.0, 1.0), 5.6, 14.5 * stretch, sway);
    paint_vertical_gradient_polygon(
        painter,
        &outer,
        pal.outer_tip,
        pal.outer_mid,
        pal.outer_base,
    );

    let core = flame_teardrop(
        center + Vec2::new(0.0, 3.0),
        2.7,
        7.5 * stretch,
        -sway * 0.6,
    );
    paint_vertical_gradient_polygon(painter, &core, pal.core_tip, pal.core_base, pal.mid_base);
}

/// Full layered flame with embers and 3 double-flicker lightning arcs.
fn paint_full_flame(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    t: f32,
    pal: &FlamePalette,
    reduced_motion: bool,
) {
    let s = scale;
    let sway_outer = if reduced_motion {
        0.0
    } else {
        (t * TAU / 1.80).sin() * 1.3 * s
    };
    let sway_mid = if reduced_motion {
        0.0
    } else {
        (t * TAU / 1.35 + 1.1).sin() * 1.1 * s
    };
    let sway_core = if reduced_motion {
        0.0
    } else {
        (t * TAU / 1.05 + 2.3).sin() * 0.7 * s
    };
    let stretch_outer = if reduced_motion {
        1.0
    } else {
        1.0 + 0.055 * (t * TAU / 1.80).cos()
    };
    let stretch_mid = if reduced_motion {
        1.0
    } else {
        1.0 + 0.065 * (t * TAU / 1.35 + 0.6).cos()
    };

    // Soft inner aura right behind flame body
    paint_radial_glow(
        painter,
        center + Vec2::new(0.0, 1.0 * s),
        13.0 * s,
        with_alpha(pal.aura, 56),
    );

    // Layer 1: Outer flame
    let outer = flame_teardrop(
        center + Vec2::new(0.0, 1.5 * s),
        8.6 * s,
        21.5 * s * stretch_outer,
        sway_outer,
    );
    paint_vertical_gradient_polygon(
        painter,
        &outer,
        pal.outer_tip,
        pal.outer_mid,
        pal.outer_base,
    );

    // Layer 2: Mid flame
    let mid = flame_teardrop(
        center + Vec2::new(0.0, 3.2 * s),
        5.8 * s,
        15.0 * s * stretch_mid,
        sway_mid,
    );
    paint_vertical_gradient_polygon(painter, &mid, pal.mid_tip, pal.mid_base, pal.outer_base);

    // Layer 3: Hot core
    let core = flame_teardrop(
        center + Vec2::new(0.0, 5.2 * s),
        3.1 * s,
        8.6 * s,
        sway_core,
    );
    paint_vertical_gradient_polygon(painter, &core, pal.core_tip, pal.core_base, pal.mid_base);

    if reduced_motion {
        return;
    }

    // 4 rising embers/sparks (staggered 1.5s..2.1s cycles)
    let sparks: [(f32, f32, f32, f32); 4] = [
        (1.50, 0.00, -3.5, -1.8),
        (1.75, 0.42, 3.2, 2.0),
        (1.95, 0.85, -1.2, 1.4),
        (2.10, 1.30, 1.8, -1.5),
    ];
    for (period, offset, start_dx, drift_x) in sparks {
        let u = ((t + offset).rem_euclid(period)) / period;
        let alpha = if u < 0.2 {
            u / 0.2
        } else {
            (1.0 - (u - 0.2) / 0.8).max(0.0)
        };
        let radius = (1.6 - u * 0.9).max(0.45) * s;
        let pos = Pos2::new(
            center.x + (start_dx + drift_x * u + (u * TAU).sin() * 1.1) * s,
            center.y + (3.0 - u * 18.0) * s,
        );
        painter.circle_filled(pos, radius, with_alpha(pal.spark, (alpha * 220.0) as u8));
    }

    // 3 staggered double-flicker lightning arcs + forks
    paint_lightning_arc(
        painter,
        center,
        s,
        arc_intensity(t, 2.45, 0.15),
        &[
            Vec2::new(-5.5, 5.5),
            Vec2::new(-9.0, 1.2),
            Vec2::new(-6.2, -2.6),
            Vec2::new(-9.6, -7.8),
        ],
        Some(&[Vec2::new(-6.2, -2.6), Vec2::new(-3.4, -5.8)]),
        pal,
    );
    paint_lightning_arc(
        painter,
        center,
        s,
        arc_intensity(t, 2.90, 1.10),
        &[
            Vec2::new(5.2, 5.0),
            Vec2::new(8.8, 0.6),
            Vec2::new(6.0, -3.5),
            Vec2::new(9.4, -8.5),
        ],
        Some(&[Vec2::new(6.0, -3.5), Vec2::new(3.6, -6.5)]),
        pal,
    );
    paint_lightning_arc(
        painter,
        center,
        s,
        arc_intensity(t, 3.30, 2.05),
        &[
            Vec2::new(0.4, -4.0),
            Vec2::new(-2.4, -8.2),
            Vec2::new(1.5, -11.5),
            Vec2::new(-0.8, -14.5),
        ],
        None,
        pal,
    );
}

fn paint_lightning_arc(
    painter: &Painter,
    center: Pos2,
    s: f32,
    intensity: f32,
    pts: &[Vec2],
    fork: Option<&[Vec2]>,
    pal: &FlamePalette,
) {
    if intensity <= 0.02 || pts.len() < 2 {
        return;
    }
    let map = |v: &Vec2| Pos2::new(center.x + v.x * s, center.y + v.y * s);
    let main_pts: Vec<Pos2> = pts.iter().map(map).collect();
    let glow_a = (intensity * 155.0).min(255.0) as u8;
    let core_a = (intensity * 245.0).min(255.0) as u8;

    painter.add(Shape::line(
        main_pts.clone(),
        Stroke::new(2.4 * s, with_alpha(pal.lightning_glow, glow_a)),
    ));
    painter.add(Shape::line(
        main_pts,
        Stroke::new(1.0 * s, with_alpha(pal.lightning_core, core_a)),
    ));

    if let Some(f) = fork {
        let fork_pts: Vec<Pos2> = f.iter().map(map).collect();
        painter.add(Shape::line(
            fork_pts.clone(),
            Stroke::new(
                1.6 * s,
                with_alpha(pal.lightning_glow, (glow_a as f32 * 0.8) as u8),
            ),
        ));
        painter.add(Shape::line(
            fork_pts,
            Stroke::new(
                0.8 * s,
                with_alpha(pal.lightning_core, (core_a as f32 * 0.85) as u8),
            ),
        ));
    }
}

/// Double-flicker lightning envelope: two sharp bright spikes within a ~220ms burst.
fn arc_intensity(t: f32, period: f32, offset: f32) -> f32 {
    let local = (t + offset).rem_euclid(period);
    if local < 0.055 {
        (local / 0.025).min(1.0) * (1.0 - ((local - 0.025).max(0.0) / 0.03))
    } else if local > 0.085 && local < 0.165 {
        let u = (local - 0.085) / 0.08;
        (1.0 - (u - 0.35).abs() * 1.7).clamp(0.0, 1.0) * 0.85
    } else {
        0.0
    }
}

/// Combined ambient surge intensity across all 3 lightning arcs (`0.0..=1.0`).
fn lightning_surge(t: f32) -> f32 {
    arc_intensity(t, 2.45, 0.15)
        .max(arc_intensity(t, 2.90, 1.10))
        .max(arc_intensity(t, 3.30, 2.05))
}

/// Construct a smooth teardrop flame polygon centered near `center` (base bottom, tip top).
fn flame_teardrop(center: Pos2, half_w: f32, height: f32, tip_sway: f32) -> Vec<Pos2> {
    let base_y = center.y + height * 0.42;
    let tip_y = center.y - height * 0.58;
    let n = 22usize;
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        // Angle around perimeter starting at bottom (0) -> right -> tip (PI) -> left -> bottom
        let a = (i as f32 / n as f32) * TAU;
        let sin_a = a.sin();
        let cos_a = a.cos();
        // Normalized vertical progress u in [0 (base), 1 (tip)]
        let u = (1.0 - cos_a) * 0.5;
        // Teardrop width profile: plump lower belly, tapering S-curve into a sharp flame tongue
        let pinch = (1.0 - u).max(0.0).powf(0.72)
            * (0.38 + 0.62 * (u * std::f32::consts::PI).sin().max(0.0).powf(0.45));
        let x = center.x + sin_a * half_w * pinch + tip_sway * u * u;
        let y = base_y - u * (base_y - tip_y);
        pts.push(Pos2::new(x, y));
    }
    pts
}

/// Paint a convex-ish vertical 3-stop gradient polygon using a triangle fan from its centroid.
fn paint_vertical_gradient_polygon(
    painter: &Painter,
    pts: &[Pos2],
    top: Color32,
    mid: Color32,
    bottom: Color32,
) {
    if pts.len() < 3 {
        return;
    }
    let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
    let mut cx = 0.0f32;
    let mut cy = 0.0f32;
    for p in pts {
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
        cx += p.x;
        cy += p.y;
    }
    let span = (max_y - min_y).max(0.001);
    let center = Pos2::new(cx / pts.len() as f32, cy / pts.len() as f32);

    let color_at = |y: f32| {
        let u = ((y - min_y) / span).clamp(0.0, 1.0);
        if u < 0.5 {
            lerp_color(top, mid, u * 2.0)
        } else {
            lerp_color(mid, bottom, (u - 0.5) * 2.0)
        }
    };

    let mut mesh = Mesh::default();
    mesh.colored_vertex(center, color_at(center.y));
    for p in pts {
        mesh.colored_vertex(*p, color_at(p.y));
    }
    let n = pts.len() as u32;
    for i in 0..n {
        let a = 1 + i;
        let b = 1 + ((i + 1) % n);
        mesh.add_triangle(0, a, b);
    }
    painter.add(Shape::mesh(mesh));
}

/// Soft concentric radial glow (zero shaders, smooth falloff).
fn paint_radial_glow(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    if color.a() == 0 || radius <= 0.5 {
        return;
    }
    let steps = 4u32;
    let mut mesh = Mesh::default();
    let segs = 20u32;
    mesh.colored_vertex(center, color);
    let edge = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 0);
    // Single smooth radial fan (center = full alpha, rim = 0) + inner hot core
    for ring in 1..=steps {
        let frac = ring as f32 / steps as f32;
        let r = radius * frac;
        let alpha = ((1.0 - frac).powi(2) * color.a() as f32) as u8;
        let c = if ring == steps {
            edge
        } else {
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
        };
        let ring_start = mesh.vertices.len() as u32;
        for s in 0..segs {
            let a = (s as f32 / segs as f32) * TAU;
            mesh.colored_vertex(Pos2::new(center.x + a.cos() * r, center.y + a.sin() * r), c);
        }
        if ring == 1 {
            for s in 0..segs {
                mesh.add_triangle(0, ring_start + s, ring_start + (s + 1) % segs);
            }
        } else {
            let prev_start = ring_start - segs;
            for s in 0..segs {
                let s_next = (s + 1) % segs;
                mesh.add_triangle(prev_start + s, ring_start + s, ring_start + s_next);
                mesh.add_triangle(prev_start + s, ring_start + s_next, prev_start + s_next);
            }
        }
    }
    painter.add(Shape::mesh(mesh));
}

#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

#[inline]
fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

#[inline]
fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_cycle_wraps_seamlessly() {
        let start = FlamePalette::at_phase(0.0);
        let end = FlamePalette::at_phase(1.0);
        let wrapped = FlamePalette::at_time(CYCLE_SECS);
        assert_eq!(start, end);
        assert_eq!(start, wrapped);
    }

    #[test]
    fn color_cycle_hits_distinct_phases() {
        let violet = FlamePalette::at_phase(0.0);
        let crimson = FlamePalette::at_phase(0.25);
        let orange = FlamePalette::at_phase(0.50);
        let magenta = FlamePalette::at_phase(0.75);
        assert_ne!(violet.aura, crimson.aura);
        assert_ne!(crimson.aura, orange.aura);
        assert_ne!(orange.aura, magenta.aura);
        assert_ne!(magenta.aura, violet.aura);
    }

    #[test]
    fn teardrop_produces_finite_geometry() {
        let pts = flame_teardrop(Pos2::new(22.0, 18.0), 8.6, 21.5, 1.2);
        assert_eq!(pts.len(), 22);
        assert!(pts.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
    }

    #[test]
    fn lightning_envelope_bounded_in_unit_interval() {
        for i in 0..400 {
            let t = i as f32 * 0.01;
            let s = lightning_surge(t);
            assert!(
                (0.0..=1.0).contains(&s),
                "surge out of bounds at t={t}: {s}"
            );
        }
    }
}
