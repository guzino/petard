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
//! - Localized radial ambient illumination strictly clipped inside the full capsule bounds
//! - Compact mini flame (`13×17`) for active/running Agent Tabs
//! - Strict `reduce_motion()` compliance (static crisp violet flame, zero repaints).

use super::palette;
use crate::motion;
use eframe::egui::{self, Color32, FontId, Mesh, Painter, Pos2, Rect, Shape, Stroke, Ui, Vec2};
use std::f32::consts::TAU;

/// 4.5-second color-cycle period matching `docs/flat-obsidian-neon-chat.html`.
const CYCLE_SECS: f32 = 4.5;

/// Crisp off-white sans-serif ink for the live status label inside the capsule pill.
const PILL_STATUS_TEXT: Color32 = palette::LIVE_TEXT;
/// Muted cool-gray ink for the secondary elapsed duration (`2.2s`) inside the capsule pill.
const PILL_TIMER_TEXT: Color32 = Color32::from_rgb(0x88, 0x92, 0xA6);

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
/// The pill is a fully capsule-rounded (`border-radius: 9999px`) dark surface with the
/// localized radial ambient glow strictly clipped inside the capsule geometry so nothing
/// bleeds onto the outer chat canvas, keeping the animated flame + sparks + lightning arcs
/// intact.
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

    let status_font = FontId::proportional(13.5);
    let timer_font = FontId::monospace(10.8);

    let timer_str = elapsed_secs.map(|s| format!("{s:.1}s")).unwrap_or_default();
    let timer_galley = (!timer_str.is_empty()).then(|| {
        ui.painter()
            .layout_no_wrap(timer_str, timer_font, PILL_TIMER_TEXT)
    });

    // Balanced vertical & generous horizontal capsule padding so the flame and timer
    // have clean breathing room from the rounded ends.
    let pill_h = 44.0;
    let flame_slot_w = 24.0;
    let gap = 10.0;
    let pad_l = 16.0;
    let timer_gap = 14.0;
    let pad_r = 20.0;
    let timer_w = timer_galley
        .as_ref()
        .map_or(0.0, |g| timer_gap + g.size().x);

    let max_pill_w = ui.available_width().max(140.0);
    let max_status_w = (max_pill_w - pad_l - flame_slot_w - gap - timer_w - pad_r).max(40.0);
    let status_galley = layout_elided_no_wrap(
        ui.painter(),
        status_text,
        status_font,
        PILL_STATUS_TEXT,
        max_status_w,
    );

    let pill_w = (pad_l + flame_slot_w + gap + status_galley.size().x + timer_w + pad_r)
        .min(max_pill_w)
        .max(pill_h);

    let (rect, _) = ui.allocate_exact_size(Vec2::new(pill_w, pill_h), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return rect;
    }

    let painter = ui.painter();
    let flame_center = Pos2::new(rect.left() + pad_l + flame_slot_w * 0.5, rect.center().y);

    let aura_pulse = if reduced_motion {
        0.85
    } else {
        0.78 + 0.22 * (t_secs * TAU / 1.65).sin()
    };

    // 1. Fully capsule-rounded (`r = 9999px`) dark pill base — zero outer halo bleed.
    painter.rect_filled(rect, palette::R_PILL, palette::SURFACE_1);

    // 2. Localized radial ambient illumination strictly clipped inside the capsule geometry
    //    so all 4 corners stay smoothly rounded and the glow fades naturally into the dark
    //    surface toward the right without bleeding onto the outer chat canvas.
    let glow_bounds = rect.shrink(0.25);
    paint_capsule_radial_glow(
        painter,
        glow_bounds,
        flame_center + Vec2::new(5.0, 0.0),
        (rect.width() * 0.52).clamp(54.0, 128.0),
        with_alpha(pal.aura, ((40.0 + surge * 26.0) * aura_pulse) as u8),
    );
    paint_capsule_radial_glow(
        painter,
        glow_bounds,
        flame_center,
        24.0,
        with_alpha(pal.outer_tip, ((30.0 + surge * 28.0) * aura_pulse) as u8),
    );

    // 3. Layered burning flame + rising embers + synchronized lightning arcs (unchanged).
    paint_full_flame(
        painter,
        flame_center,
        1.0,
        t_secs,
        &pal,
        reduced_motion,
        Some(glow_bounds),
    );

    // 4. Clean off-white status text & secondary muted cool-gray elapsed timer aligned on baseline.
    let text_x = rect.left() + pad_l + flame_slot_w + gap;
    let status_top = rect.center().y - status_galley.size().y * 0.5;
    let status_baseline = status_top
        + status_galley
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|g| g.pos.y)
            .unwrap_or(status_galley.size().y * 0.78);
    painter.galley(
        Pos2::new(text_x, status_top),
        status_galley,
        PILL_STATUS_TEXT,
    );

    if let Some(tg) = timer_galley {
        let tx = (rect.right() - pad_r - tg.size().x).max(text_x + 40.0);
        let timer_baseline_off = tg
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|g| g.pos.y)
            .unwrap_or(tg.size().y * 0.78);
        let ty = status_baseline - timer_baseline_off;
        painter.galley(Pos2::new(tx, ty), tg, PILL_TIMER_TEXT);
    }

    rect
}

fn layout_elided_no_wrap(
    painter: &Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let full = painter.layout_no_wrap(text.to_string(), font.clone(), color);
    if full.size().x <= max_width {
        return full;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let g = painter.layout_no_wrap(candidate, font.clone(), color);
        if g.size().x <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let trimmed: String = chars[..lo].iter().collect();
    let label = format!("{}…", trimmed.trim_end());
    painter.layout_no_wrap(label, font, color)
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
    clip_capsule: Option<Rect>,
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

    // Soft inner aura right behind flame body (clipped to capsule when inside the pill)
    let aura_center = center + Vec2::new(0.0, 1.0 * s);
    if let Some(cap) = clip_capsule {
        paint_capsule_radial_glow(
            painter,
            cap,
            aura_center,
            13.0 * s,
            with_alpha(pal.aura, 56),
        );
    } else {
        paint_radial_glow(painter, aura_center, 13.0 * s, with_alpha(pal.aura, 56));
    }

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

/// Exact ray exit distance `t >= 0` from an interior point `origin` along unit direction `dir`
/// to the boundary of the horizontal capsule `rect` (`r = min(w, h) / 2`).
fn ray_exit_capsule(rect: Rect, origin: Pos2, dir: Vec2) -> f32 {
    let r = (rect.height() * 0.5).min(rect.width() * 0.5).max(0.0);
    if r <= 0.0 {
        return 0.0;
    }
    let left_cx = rect.left() + r;
    let right_cx = rect.right() - r;
    let cy = rect.center().y;
    let mut t_best = 0.0_f32;

    // 1 & 2. Left and right hemispherical end-cap disks.
    for cx in [left_cx, right_cx] {
        let oc = origin - Pos2::new(cx, cy);
        let b = oc.dot(dir);
        let c = oc.length_sq() - r * r;
        let disc = b * b - c;
        if disc >= 0.0 {
            let t_high = -b + disc.sqrt();
            if t_high > t_best {
                t_best = t_high;
            }
        }
    }

    // 3. Center rectangular slab `[left_cx..right_cx] × [top..bottom]`.
    if right_cx >= left_cx {
        let (tx_min, tx_max) = if dir.x.abs() > 1e-6 {
            let t1 = (left_cx - origin.x) / dir.x;
            let t2 = (right_cx - origin.x) / dir.x;
            (t1.min(t2), t1.max(t2))
        } else if origin.x >= left_cx && origin.x <= right_cx {
            (f32::NEG_INFINITY, f32::INFINITY)
        } else {
            (1.0, -1.0)
        };
        let (ty_min, ty_max) = if dir.y.abs() > 1e-6 {
            let t1 = (rect.top() - origin.y) / dir.y;
            let t2 = (rect.bottom() - origin.y) / dir.y;
            (t1.min(t2), t1.max(t2))
        } else if origin.y >= rect.top() && origin.y <= rect.bottom() {
            (f32::NEG_INFINITY, f32::INFINITY)
        } else {
            (1.0, -1.0)
        };
        let t_enter = tx_min.max(ty_min).max(0.0);
        let t_exit = tx_max.min(ty_max);
        if t_exit >= t_enter && t_exit > t_best {
            t_best = t_exit;
        }
    }

    t_best
}

/// Soft concentric radial glow strictly clipped to the rounded capsule `capsule_rect`
/// (`border-radius: 9999px`) so zero pixels ever escape the curved ends or straight edges.
fn paint_capsule_radial_glow(
    painter: &Painter,
    capsule_rect: Rect,
    center: Pos2,
    radius: f32,
    color: Color32,
) {
    if color.a() == 0
        || radius <= 0.5
        || capsule_rect.width() <= 0.5
        || capsule_rect.height() <= 0.5
    {
        return;
    }
    // Clamp the glow origin inside the capsule spine neighborhood so the ray test is exact.
    let r_cap = (capsule_rect.height() * 0.5).min(capsule_rect.width() * 0.5);
    let left_cx = capsule_rect.left() + r_cap;
    let right_cx = capsule_rect.right() - r_cap;
    let cy = capsule_rect.center().y;
    let spine_x = center.x.clamp(left_cx, right_cx);
    let to_c = center - Pos2::new(spine_x, cy);
    let origin = if to_c.length() > r_cap - 0.5 {
        Pos2::new(spine_x, cy) + to_c.normalized() * (r_cap - 0.5).max(0.0)
    } else {
        center
    };

    let steps = 6u32;
    let segs = 64u32;
    let mut mesh = Mesh::default();
    mesh.colored_vertex(origin, color);

    // Precompute exact ray exit distance for each spoke.
    let mut dirs_and_caps = Vec::with_capacity(segs as usize);
    for s in 0..segs {
        let a = (s as f32 / segs as f32) * TAU;
        let dir = Vec2::new(a.cos(), a.sin());
        let cap_t = ray_exit_capsule(capsule_rect, origin, dir);
        dirs_and_caps.push((dir, cap_t));
    }

    for ring in 1..=steps {
        let frac = ring as f32 / steps as f32;
        let ring_start = mesh.vertices.len() as u32;
        for &(dir, cap_t) in &dirs_and_caps {
            let target_t = radius * frac;
            let actual_t = target_t.min(cap_t);
            let u = (actual_t / radius).clamp(0.0, 1.0);
            let alpha = if ring == steps && target_t <= cap_t {
                0
            } else {
                ((1.0 - u).powi(2) * color.a() as f32)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            let c = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
            mesh.colored_vertex(origin + dir * actual_t, c);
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

    fn capsule_sdf(p: Pos2, rect: Rect) -> f32 {
        let r = (rect.height() * 0.5).min(rect.width() * 0.5);
        let left_cx = rect.left() + r;
        let right_cx = rect.right() - r;
        let spine = Pos2::new(p.x.clamp(left_cx, right_cx), rect.center().y);
        (p - spine).length() - r
    }

    #[test]
    fn live_flame_pill_is_fully_capsule_rounded_with_no_outer_glow_bleed() {
        let ctx = egui::Context::default();
        let mut pill_rect = Rect::NOTHING;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    pill_rect =
                        paint_live_flame_pill(ui, "Patching settings_modal.rs...", Some(2.2), true);
                });
            },
        );
        assert!(pill_rect.height() >= 42.0, "generous capsule height");

        // Every vertex of every mesh painted inside the pill must stay strictly within
        // the rounded capsule (zero outer halo bleed and zero squared left corners).
        let mut saw_pill_base = false;
        let mut mesh_vertices_checked = 0usize;
        for clipped in &out.shapes {
            match &clipped.shape {
                Shape::Rect(r) if r.fill == palette::SURFACE_1 => {
                    saw_pill_base = true;
                    assert_eq!(
                        r.corner_radius,
                        palette::R_PILL,
                        "pill must use full capsule rounding on all corners"
                    );
                }
                Shape::Mesh(m) => {
                    for v in &m.vertices {
                        mesh_vertices_checked += 1;
                        let sdf = capsule_sdf(v.pos, pill_rect);
                        assert!(
                            sdf <= 0.05,
                            "mesh vertex {:?} escaped capsule {:?} (sdf={sdf:.3})",
                            v.pos,
                            pill_rect
                        );
                    }
                }
                _ => {}
            }
        }
        assert!(saw_pill_base, "pill base rect rendered");
        assert!(
            mesh_vertices_checked > 100,
            "radial glow + flame meshes rendered"
        );
        let shapes = ctx.tessellate(out.shapes, out.pixels_per_point);
        assert!(!shapes.is_empty());
    }

    #[test]
    fn live_flame_pill_renders_status_and_smaller_muted_timer_with_clean_spacing() {
        let ctx = egui::Context::default();
        let mut pill_rect = Rect::NOTHING;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    pill_rect =
                        paint_live_flame_pill(ui, "Patching settings_modal.rs...", Some(2.2), true);
                });
            },
        );

        let mut status_box: Option<(Rect, Color32)> = None;
        let mut timer_box: Option<(Rect, Color32)> = None;
        for c in &out.shapes {
            if let Shape::Text(ts) = &c.shape {
                let txt = ts.galley.text();
                let r = Rect::from_min_size(ts.pos, ts.galley.size());
                if txt == "Patching settings_modal.rs..." {
                    status_box = Some((r, ts.fallback_color));
                } else if txt == "2.2s" {
                    timer_box = Some((r, ts.fallback_color));
                }
            }
        }
        let (s_rect, s_col) = status_box.expect("status label painted");
        let (t_rect, t_col) = timer_box.expect("timer label painted");
        assert_eq!(s_col, PILL_STATUS_TEXT);
        assert_eq!(t_col, PILL_TIMER_TEXT);
        assert!(
            t_rect.height() < s_rect.height(),
            "elapsed timer should be noticeably smaller than status label"
        );
        assert!(
            t_rect.left() - s_rect.right() >= 10.0,
            "clean spacing between status label and timer"
        );
        assert!(
            pill_rect.right() - t_rect.right() >= 18.0,
            "generous right padding before rounded capsule edge"
        );
    }
}
