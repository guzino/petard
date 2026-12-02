// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Agent "working" status pill.
//!
//! The real Petard mark (rendered from `assets/petard-logo.svg`) sits inside a thin orbit ring
//! with a short violet comet circling it, next to a status line that carries a soft shimmer
//! sweep, and a muted elapsed timer. Flat `SURFACE_1` capsule with the shared 1 pt control
//! border; no glow, no color cycling. Under `reduce_motion()` the comet parks at 12 o'clock and
//! the shimmer is off, so nothing repaints.

use super::palette;
use crate::motion;
use eframe::egui::{
    self, text::LayoutJob, Color32, ColorImage, FontId, Pos2, Rect, Sense, Shape, Stroke,
    TextFormat, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::f32::consts::{FRAC_PI_2, TAU};

/// Pill height (compact, one line).
pub const PILL_H: f32 = 32.0;
/// Logical height of the brand mark inside the orbit.
const MARK_H: f32 = 13.0;
/// Orbit ring radius around the mark.
const ORBIT_R: f32 = 10.5;
/// One comet revolution.
const ORBIT_PERIOD_S: f32 = 1.25;
/// Comet length as a fraction of the ring.
const COMET_SPAN: f32 = 0.30;
/// One shimmer sweep across the label (including a short rest).
const SHIMMER_PERIOD_S: f32 = 2.2;
/// Half-width of the shimmer highlight band, in points.
const SHIMMER_HALF_W: f32 = 22.0;

const PAD_L: f32 = 9.0;
const MARK_SLOT: f32 = 24.0;
const GAP: f32 = 8.0;
const TIMER_GAP: f32 = 12.0;
const PAD_R: f32 = 14.0;

const LABEL_BASE: Color32 = palette::TEXT_SECONDARY;
const LABEL_HIGHLIGHT: Color32 = palette::TEXT_HEADING;
const TIMER_INK: Color32 = palette::TEXT_MUTED;

/// Paints the working pill and returns its rect.
pub fn paint_working_pill(
    ui: &mut Ui,
    status_text: &str,
    elapsed_secs: Option<f32>,
    reduced_motion: bool,
) -> Rect {
    let t = if reduced_motion {
        0.0
    } else {
        ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
        ui.input(|i| i.time as f32)
    };

    let label_font = FontId::proportional(12.5);
    let timer_font = FontId::monospace(11.0);
    let timer = elapsed_secs.map(|s| format!("{s:.1}s"));
    let timer_w = timer
        .as_ref()
        .map_or(0.0, |s| TIMER_GAP + text_width(ui, s, &timer_font));

    let max_w = ui.available_width().max(120.0);
    let label_max = (max_w - PAD_L - MARK_SLOT - GAP - timer_w - PAD_R).max(40.0);
    let label = elide(ui, status_text, &label_font, label_max);
    let label_w = text_width(ui, &label, &label_font);
    let w = (PAD_L + MARK_SLOT + GAP + label_w + timer_w + PAD_R).min(max_w);

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, PILL_H), Sense::hover());
    if label != status_text {
        resp.on_hover_text(status_text);
    }
    if !ui.is_rect_visible(rect) {
        return rect;
    }

    let painter = ui.painter().clone();
    painter.rect_filled(rect, palette::R_PILL, palette::SURFACE_1);
    painter.rect_stroke(
        rect,
        palette::R_PILL,
        Stroke::new(1.0_f32, crate::shell::CONTROL_BORDER),
        egui::StrokeKind::Inside,
    );

    // Mark + orbit.
    let c = Pos2::new(rect.left() + PAD_L + MARK_SLOT * 0.5, rect.center().y);
    paint_orbit(&painter, c, t, reduced_motion);
    let tex = mark_texture(ui.ctx());
    let size = tex.size_vec2();
    let aspect = if size.y > 0.0 { size.x / size.y } else { 0.74 };
    let mark = Rect::from_center_size(c, Vec2::new(MARK_H * aspect, MARK_H));
    egui::Image::new(&tex).paint_at(ui, mark);

    // Label with shimmer sweep, baseline-aligned timer.
    let text_x = rect.left() + PAD_L + MARK_SLOT + GAP;
    let shimmer_x = (!reduced_motion).then(|| shimmer_center(t, label_w));
    let job = shimmer_job(ui, &label, &label_font, shimmer_x);
    let galley = ui.fonts(|f| f.layout_job(job));
    let top = rect.center().y - galley.size().y * 0.5;
    let baseline = top
        + galley.rows.first().map_or(galley.size().y * 0.78, |r| {
            r.glyphs.first().map_or(galley.size().y * 0.78, |g| g.pos.y)
        });
    painter.galley(Pos2::new(text_x, top), galley, LABEL_BASE);

    if let Some(s) = timer {
        let tg = painter.layout_no_wrap(s, timer_font, TIMER_INK);
        let off = tg
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map_or(tg.size().y * 0.78, |g| g.pos.y);
        let tx = (rect.right() - PAD_R - tg.size().x).max(text_x + label_w + TIMER_GAP);
        painter.galley(Pos2::new(tx, baseline - off), tg, TIMER_INK);
    }

    rect
}

/// Thin track ring plus a comet arc whose tail fades out; parked at 12 o'clock when static.
fn paint_orbit(painter: &egui::Painter, c: Pos2, t: f32, reduced_motion: bool) {
    painter.circle_stroke(c, ORBIT_R, Stroke::new(1.2_f32, palette::RING_TRACK));
    let head = if reduced_motion {
        -FRAC_PI_2
    } else {
        -FRAC_PI_2 + (t / ORBIT_PERIOD_S).fract() * TAU
    };
    let span = COMET_SPAN * TAU;
    const SEGS: usize = 14;
    for i in 0..SEGS {
        let a0 = head - span * (i as f32 + 1.0) / SEGS as f32;
        let a1 = head - span * i as f32 / SEGS as f32;
        // Head bright and slightly thicker, tail fades to nothing.
        let k = 1.0 - i as f32 / SEGS as f32;
        let alpha = (255.0 * k.powf(1.6)) as u8;
        let color = Color32::from_rgba_unmultiplied(
            palette::RING_VIOLET.r(),
            palette::RING_VIOLET.g(),
            palette::RING_VIOLET.b(),
            alpha,
        );
        let p0 = c + Vec2::angled(a0) * ORBIT_R;
        let p1 = c + Vec2::angled(a1) * ORBIT_R;
        painter.add(Shape::line_segment(
            [p0, p1],
            Stroke::new(1.2 + 0.5 * k, color),
        ));
    }
}

/// Shimmer band center (points from the label's left edge). Sweeps from before the first glyph
/// to past the last one, then rests briefly.
fn shimmer_center(t: f32, label_w: f32) -> f32 {
    let travel = label_w + SHIMMER_HALF_W * 4.0;
    let p = (t / SHIMMER_PERIOD_S).fract();
    let sweep = (p / 0.75).min(1.0); // last quarter of the period is a rest
    -SHIMMER_HALF_W * 2.0 + travel * ease_in_out(sweep)
}

/// Builds the label as per-character sections so each glyph can take the shimmer color.
fn shimmer_job(ui: &Ui, label: &str, font: &FontId, shimmer_x: Option<f32>) -> LayoutJob {
    let mut job = LayoutJob::default();
    let Some(sx) = shimmer_x else {
        job.append(label, 0.0, TextFormat::simple(font.clone(), LABEL_BASE));
        return job;
    };
    let mut x = 0.0;
    for ch in label.chars() {
        let s = ch.to_string();
        let w = text_width(ui, &s, font);
        let d = ((x + w * 0.5) - sx).abs() / SHIMMER_HALF_W;
        let k = (-d * d).exp(); // gaussian band
        job.append(
            &s,
            0.0,
            TextFormat::simple(font.clone(), lerp(LABEL_BASE, LABEL_HIGHLIGHT, k)),
        );
        x += w;
    }
    job
}

/// Brand mark rasterized from the SVG at exact physical pixels, cached in the context and
/// re-rendered only when the display scale changes.
fn mark_texture(ctx: &egui::Context) -> TextureHandle {
    let px = (MARK_H * ctx.pixels_per_point()).round().clamp(12.0, 256.0) as u32;
    let id = egui::Id::new("petard_working_mark");
    if let Some((cached_px, tex)) = ctx.data(|d| d.get_temp::<(u32, TextureHandle)>(id)) {
        if cached_px == px {
            return tex;
        }
    }
    // Supersample a larger render and let the GPU downscale slightly for crisp edges.
    let (premul, w, h) = crate::brand::render_height_premul(px.max(16));
    let image = ColorImage::from_rgba_premultiplied([w as usize, h as usize], &premul);
    let tex = ctx.load_texture(
        format!("petard-working-mark-{px}px"),
        image,
        TextureOptions::LINEAR,
    );
    ctx.data_mut(|d| d.insert_temp(id, (px, tex.clone())));
    tex
}

fn text_width(ui: &Ui, s: &str, font: &FontId) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    })
}

/// Tail-elides with ASCII `...` to fit `max_w`.
fn elide(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
    if text_width(ui, text, font) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (1..chars.len()).rev() {
        let cand = format!("{}...", chars[..n].iter().collect::<String>().trim_end());
        if text_width(ui, &cand, font) <= max_w {
            return cand;
        }
    }
    "...".into()
}

fn ease_in_out(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn lerp(a: Color32, b: Color32, k: f32) -> Color32 {
    let k = k.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(
        text: &str,
        elapsed: Option<f32>,
        reduced: bool,
        time: f64,
    ) -> (Rect, Vec<egui::epaint::ClippedShape>) {
        let ctx = egui::Context::default();
        let mut rect = Rect::NOTHING;
        let mut out = None;
        for frame in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    time: Some(time + frame as f64 * 0.016),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            rect = paint_working_pill(ui, text, elapsed, reduced);
                        });
                },
            ));
        }
        (rect, out.unwrap().shapes)
    }

    fn glyph_colors(shapes: &[egui::epaint::ClippedShape], text: &str) -> Vec<Color32> {
        shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) if ts.galley.text() == text => Some(
                    ts.galley
                        .rows
                        .iter()
                        .flat_map(|r| r.glyphs.iter())
                        .map(|g| {
                            ts.galley.job.sections[g.section_index as usize]
                                .format
                                .color
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .next()
            .unwrap_or_default()
    }

    #[test]
    fn pill_is_a_flat_bordered_capsule_with_the_brand_mark_label_and_timer() {
        let (rect, shapes) = render("Thinking...", Some(0.5), false, 1.0);
        assert!((rect.height() - PILL_H).abs() < 0.5, "{rect:?}");
        assert!(shapes.iter().any(|c| matches!(
            &c.shape,
            Shape::Rect(r) if r.fill == palette::SURFACE_1 && r.corner_radius == palette::R_PILL
        )));
        assert!(shapes.iter().any(|c| matches!(
            &c.shape,
            Shape::Rect(r) if r.stroke.color == crate::shell::CONTROL_BORDER
                && (r.stroke.width - 1.0).abs() < 0.05
        )));
        // The brand mark is a textured image (rendered from the SVG), not a procedural flame.
        assert!(shapes.iter().any(|c| match &c.shape {
            Shape::Rect(r) => r
                .brush
                .as_ref()
                .is_some_and(|b| b.fill_texture_id != egui::TextureId::default()),
            Shape::Mesh(m) => m.texture_id != egui::TextureId::default(),
            _ => false,
        }));
        let texts: Vec<String> = shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|s| s == "Thinking..."), "{texts:?}");
        assert!(texts.iter().any(|s| s == "0.5s"), "{texts:?}");
        // Everything stays inside the capsule.
        for c in &shapes {
            let b = c.shape.visual_bounding_rect();
            if b.is_finite() && b.width() < 590.0 {
                assert!(rect.expand(1.0).contains_rect(b), "{b:?} outside {rect:?}");
            }
        }
    }

    #[test]
    fn shimmer_sweeps_while_working_and_is_off_under_reduced_motion() {
        // Mid-sweep: the label carries a highlight band (more than one glyph color).
        let (_, shapes) = render("Reading header.rs", None, false, 0.9);
        let colors = glyph_colors(&shapes, "Reading header.rs");
        let distinct: std::collections::HashSet<_> = colors.iter().collect();
        assert!(distinct.len() > 2, "shimmer band expected: {colors:?}");
        assert!(colors.contains(&LABEL_HIGHLIGHT) || distinct.len() > 4);

        // Reduced motion: one flat label color, comet parked.
        let (_, shapes) = render("Reading header.rs", None, true, 0.9);
        let colors = glyph_colors(&shapes, "Reading header.rs");
        let distinct: std::collections::HashSet<_> = colors.iter().collect();
        assert_eq!(distinct.len(), 1, "{colors:?}");
    }

    #[test]
    fn comet_orbits_over_time() {
        let head_at = |time: f64| {
            let (_, shapes) = render("Working...", None, false, time);
            // Brightest, thickest comet segment is the head.
            shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::LineSegment { points, stroke } if stroke.width > 1.6 => Some(points[1]),
                    _ => None,
                })
                .next()
                .expect("comet head")
        };
        let a = head_at(0.0);
        let b = head_at(ORBIT_PERIOD_S as f64 * 0.25);
        assert!((a - b).length() > 5.0, "comet should move: {a:?} -> {b:?}");
    }

    #[test]
    fn long_status_elides_with_ascii_ellipsis_and_keeps_the_timer() {
        let long = "Reading crates/ui/src/chat/stream.rs and checking every caller ".repeat(4);
        let ctx = egui::Context::default();
        let mut rect = Rect::NOTHING;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        rect = paint_working_pill(ui, &long, Some(12.3), true);
                    });
            },
        );
        assert!(rect.width() <= 320.0);
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|s| s.ends_with("...")), "{texts:?}");
        assert!(texts.iter().any(|s| s == "12.3s"), "{texts:?}");
    }
}
