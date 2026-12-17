// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR Graph painting: cards, edges, header/footer chrome, hover tooltip, and selection popover.

use super::feed::{prop_text, IrFeedState};
use super::layout::{
    CardKind, EdgeRoute, LaidCard, LaidGraph, RouteGeometry, HEADER_H, PRIMARY_H, ROW_H,
};
use super::{ChromeAction, Highlight, IrViewState, ViewTransform};
use crate::icons::{self, ChevronDir};
use crate::theme::Tokens;
use eframe::egui::{
    self, text::LayoutJob, Align, Color32, CornerRadius, CursorIcon, FontId, Frame, Galley, Id,
    Layout, Margin, Order, Painter, Pos2, Rect, RichText, ScrollArea, Sense, Shape, Stroke,
    StrokeKind, TextFormat, Ui, Vec2,
};
use eframe::epaint::{text::TextWrapping, CubicBezierShape};
use std::sync::Arc;

const CARD_FILL: Color32 = Color32::from_rgb(0x10, 0x13, 0x1C);
const LOD_FULL_MIN_ZOOM: f32 = 0.55;
const LOD_COMPACT_MIN_ZOOM: f32 = 0.35;
const DIMMED_CARD_ALPHA: f32 = 0.28;
const FADED_EDGE_ALPHA: f32 = 0.15;
const PAST_PROCESS_ALPHA: f32 = 0.45;
const ELLIPSIS: char = '\u{2026}';

const POPOVER_WIDTH: f32 = 300.0;
const POPOVER_MAX_HEIGHT: f32 = 360.0;
const POPOVER_GAP: f32 = 12.0;
const POPOVER_MARGIN: f32 = 8.0;
const POPOVER_PADDING: f32 = 12.0;
const POPOVER_HEADER_RESERVE: f32 = 52.0;
const POPOVER_SCROLL_FALLBACK_HEIGHT: f32 = 220.0;

#[derive(Debug, Clone)]
pub enum PopoverAction {
    Close,
    SelectCard(String),
    ExpandGroupAndSelect {
        group: String,
        segment_id: String,
    },
    CopyId(String),
    InspectInMemory {
        addr: Option<u64>,
        label: String,
        node_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct PopoverResponse {
    pub rect: Rect,
    pub action: Option<PopoverAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardDetail {
    Full,
    Compact,
    Macro,
}

fn card_detail(zoom: f32) -> CardDetail {
    if zoom >= LOD_FULL_MIN_ZOOM {
        CardDetail::Full
    } else if zoom >= LOD_COMPACT_MIN_ZOOM {
        CardDetail::Compact
    } else {
        CardDetail::Macro
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeEmphasis {
    Normal,
    Incident,
    Faded,
}

/// Font size for `base` px at `zoom`, snapped to half pixels so smooth zoom
/// does not rasterize a new glyph size every frame.
fn scaled_font(base: f32, zoom: f32) -> f32 {
    ((base * zoom * 2.0).round() / 2.0).max(1.0)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

fn accent_for(t: &Tokens, class: &str) -> Color32 {
    if class == "memory" {
        t.cyan
    } else {
        t.purple
    }
}

/// Structural edges (a module containing its processes) are not data or memory flow: they
/// paint as neutral hairlines and get their own legend entry (#993 M2).
pub(crate) fn is_structural_edge(kind: &str) -> bool {
    kind == "contains"
}

fn flow_color(t: &Tokens, flow: &str) -> Color32 {
    accent_for(t, if flow == "memory" { "memory" } else { "logic" })
}

fn title_color(t: &Tokens, accent: Color32) -> Color32 {
    mix(accent, t.ink, 0.35)
}

// ---------------------------------------------------------------------------
// Graph canvas
// ---------------------------------------------------------------------------

pub fn paint_graph(
    painter: &Painter,
    t: &Tokens,
    g: &LaidGraph,
    xf: &ViewTransform,
    hl: &Highlight,
) {
    let canvas = painter.clip_rect();
    let zoom = xf.zoom;
    let dimming = !hl.set.is_empty();

    for frame in &g.group_frames {
        paint_group_frame(
            painter,
            t,
            &frame.key,
            xf.rect_to_screen(frame.rect),
            xf.rect_to_screen(frame.collapse_rect),
            zoom,
        );
    }

    let emphasis_of = |route: &EdgeRoute| {
        if !dimming {
            EdgeEmphasis::Normal
        } else if is_incident(route, hl) {
            EdgeEmphasis::Incident
        } else {
            EdgeEmphasis::Faded
        }
    };
    for pass in [
        EdgeEmphasis::Faded,
        EdgeEmphasis::Normal,
        EdgeEmphasis::Incident,
    ] {
        for route in g.routes.iter().filter(|r| emphasis_of(r) == pass) {
            paint_route(painter, t, route, xf, pass);
        }
    }

    let detail = card_detail(zoom);
    for card in &g.cards {
        let rect = xf.rect_to_screen(card.rect);
        if !canvas.intersects(rect) {
            continue;
        }
        let alpha = if dimming && !hl.set.contains(&card.id) {
            DIMMED_CARD_ALPHA
        } else {
            1.0
        };
        let selected = hl.focus.as_deref() == Some(card.id.as_str());
        let expand_rect = card.expand_rect.map(|r| xf.rect_to_screen(r));
        paint_card(
            painter,
            t,
            card,
            rect,
            expand_rect,
            zoom,
            detail,
            alpha,
            selected,
        );
    }
}

fn is_incident(route: &EdgeRoute, hl: &Highlight) -> bool {
    let both_highlighted = hl.set.contains(&route.from_card) && hl.set.contains(&route.to_card);
    let touches_focus = hl
        .focus
        .as_deref()
        .is_none_or(|f| route.from_card == f || route.to_card == f);
    both_highlighted && touches_focus
}

fn paint_group_frame(
    painter: &Painter,
    t: &Tokens,
    key: &str,
    rect: Rect,
    collapse: Rect,
    zoom: f32,
) {
    if !painter.clip_rect().intersects(rect) {
        return;
    }
    let radius = CornerRadius::same((10.0 * zoom).clamp(4.0, 12.0) as u8);
    painter.rect(
        rect,
        radius,
        t.cyan.gamma_multiply(0.04),
        Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.28)),
        StrokeKind::Inside,
    );
    if card_detail(zoom) == CardDetail::Macro {
        return;
    }
    let pad = 10.0 * zoom;
    let label_w = (collapse.left() - rect.left() - 2.0 * pad).max(1.0);
    let galley = elided(
        painter,
        key,
        FontId::monospace(scaled_font(10.5, zoom)),
        mix(t.cyan, t.ink, 0.35),
        label_w,
    );
    painter.galley(
        rect.min + Vec2::new(pad, 7.0 * zoom),
        galley,
        Color32::PLACEHOLDER,
    );
    paint_pill(
        painter,
        t.cyan,
        collapse,
        Some(ChevronDir::Down),
        "",
        FontId::proportional(scaled_font(12.0, zoom)),
        1.0,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_card(
    painter: &Painter,
    t: &Tokens,
    card: &LaidCard,
    rect: Rect,
    expand_rect: Option<Rect>,
    zoom: f32,
    detail: CardDetail,
    alpha: f32,
    selected: bool,
) {
    let alpha = if card.dimmed {
        alpha * PAST_PROCESS_ALPHA
    } else {
        alpha
    };
    let accent = accent_for(t, &card.class);
    let radius_px = (8.0 * zoom).clamp(3.0, 10.0);
    let radius = CornerRadius::same(radius_px as u8);
    let (outer_glow, inner_glow) = if selected { (0.18, 0.38) } else { (0.08, 0.18) };

    painter.rect_stroke(
        rect.expand(3.5 * zoom),
        CornerRadius::same((radius_px + 3.0) as u8),
        Stroke::new(3.0 * zoom, accent.gamma_multiply(outer_glow * alpha)),
        StrokeKind::Outside,
    );
    painter.rect_stroke(
        rect.expand(1.2 * zoom),
        CornerRadius::same((radius_px + 1.0) as u8),
        Stroke::new(1.5 * zoom, accent.gamma_multiply(inner_glow * alpha)),
        StrokeKind::Outside,
    );
    painter.rect_filled(rect, radius, mix(t.bg_deep, CARD_FILL, alpha.max(0.6)));
    let border = if selected {
        Stroke::new(2.0_f32, accent.gamma_multiply(alpha))
    } else {
        Stroke::new(1.25_f32, accent.gamma_multiply(0.75 * alpha))
    };
    painter.rect_stroke(rect, radius, border, StrokeKind::Inside);

    let clip = rect.shrink(2.0 * zoom).intersect(painter.clip_rect());
    if !clip.is_positive() {
        return;
    }
    let content = painter.with_clip_rect(clip);
    let ink = t.ink.gamma_multiply(alpha);
    let muted = t.muted.gamma_multiply(alpha);
    let title_ink = title_color(t, accent).gamma_multiply(alpha);
    let pad = 10.0 * zoom;
    let inner_w = (rect.width() - 2.0 * pad).max(1.0);
    let display = &card.display;

    if detail == CardDetail::Macro {
        let galley = elided(
            &content,
            &display.title,
            FontId::proportional(scaled_font(11.0, zoom).max(4.0)),
            title_ink,
            inner_w,
        );
        let pos = rect.center() - galley.size() * 0.5;
        content.galley(pos, galley, Color32::PLACEHOLDER);
        return;
    }

    let header_top = rect.top() + 8.0 * zoom;
    let pill_font = FontId::proportional(scaled_font(9.5, zoom));
    let badge_w = pill_size(&content, None, &display.badge, &pill_font, zoom).x;
    let badge_rect = Rect::from_min_size(
        Pos2::new(rect.right() - pad - badge_w, header_top),
        Vec2::new(badge_w, 14.0 * zoom),
    );
    paint_pill(
        &content,
        accent,
        badge_rect,
        None,
        &display.badge,
        pill_font.clone(),
        alpha,
    );
    let title = elided(
        &content,
        &display.title,
        FontId::proportional(scaled_font(11.0, zoom)),
        title_ink,
        (inner_w - badge_w - 8.0 * zoom).max(1.0),
    );
    content.galley(
        Pos2::new(
            rect.left() + pad,
            badge_rect.center().y - title.size().y * 0.5,
        ),
        title,
        Color32::PLACEHOLDER,
    );

    let primary = smart_elided(
        &content,
        &display.primary,
        FontId::monospace(scaled_font(12.0, zoom)),
        ink,
        inner_w,
    );
    content.galley(
        Pos2::new(rect.left() + pad, rect.top() + HEADER_H * zoom),
        primary,
        Color32::PLACEHOLDER,
    );

    if detail == CardDetail::Compact {
        return;
    }

    let corner_text = corner_chip_text(card);
    let corner_rect = corner_text.as_ref().map(|(icon, text)| {
        let size = pill_size(&content, *icon, text, &pill_font, zoom);
        let default = Rect::from_min_size(
            Pos2::new(
                rect.right() - pad - size.x,
                rect.bottom() - 6.0 * zoom - size.y,
            ),
            size,
        );
        expand_rect
            .filter(|_| matches!(card.kind, CardKind::MemoryGroup { .. }))
            .unwrap_or(default)
    });

    let row_font = FontId::monospace(scaled_font(10.5, zoom));
    let rows_top = rect.top() + (HEADER_H + PRIMARY_H) * zoom;
    let row_count = display.rows.len().min(3);
    for (i, (key, value)) in display.rows.iter().take(3).enumerate() {
        let y = rows_top + i as f32 * ROW_H * zoom;
        let mut max_w = inner_w;
        if let Some(chip) = corner_rect {
            if i + 1 == row_count && chip.top() < y + ROW_H * zoom {
                max_w = (chip.left() - rect.left() - pad - 6.0 * zoom).max(1.0);
            }
        }
        let galley = key_value_galley(&content, key, value, row_font.clone(), muted, ink, max_w);
        content.galley(
            Pos2::new(rect.left() + pad, y),
            galley,
            Color32::PLACEHOLDER,
        );
    }

    if let (Some((icon, text)), Some(chip)) = (corner_text, corner_rect) {
        paint_pill(&content, accent, chip, icon, &text, pill_font, alpha);
    }
}

/// Corner chip: expand/collapse affordance for memory groups, otherwise the display tag.
fn corner_chip_text(card: &LaidCard) -> Option<(Option<ChevronDir>, String)> {
    match &card.kind {
        CardKind::MemoryGroup {
            member_ids,
            expanded,
            ..
        } => {
            let dir = if *expanded {
                ChevronDir::Down
            } else {
                ChevronDir::Right
            };
            Some((Some(dir), member_ids.len().to_string()))
        }
        CardKind::Node => card.display.tag.clone().map(|tag| (None, tag)),
    }
}

/// Width a vector chevron takes inside a pill, gap included.
fn pill_icon_w(font: &FontId, text: &str) -> f32 {
    let icon = font.size * 0.75;
    if text.is_empty() {
        icon
    } else {
        icon + font.size * 0.3
    }
}

fn pill_size(
    painter: &Painter,
    icon: Option<ChevronDir>,
    text: &str,
    font: &FontId,
    zoom: f32,
) -> Vec2 {
    let galley = painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE);
    let icon_w = icon.map_or(0.0, |_| pill_icon_w(font, text));
    Vec2::new(galley.size().x + icon_w + 10.0 * zoom, 14.0 * zoom)
}

/// A tag pill; `icon` paints a vector chevron before the text (#993 M6: no font glyphs).
fn paint_pill(
    painter: &Painter,
    accent: Color32,
    rect: Rect,
    icon: Option<ChevronDir>,
    text: &str,
    font: FontId,
    alpha: f32,
) {
    painter.rect(
        rect,
        CornerRadius::same(3),
        accent.gamma_multiply(0.12 * alpha),
        Stroke::new(1.0_f32, accent.gamma_multiply(0.45 * alpha)),
        StrokeKind::Inside,
    );
    let ink = mix(accent, Color32::WHITE, 0.4).gamma_multiply(alpha);
    let icon_w = icon.map_or(0.0, |_| pill_icon_w(&font, text));
    let icon_size = font.size * 0.75;
    let galley = painter.layout_no_wrap(text.to_owned(), font, ink);
    let content_w = icon_w + galley.size().x;
    let left = rect.center().x - content_w * 0.5;
    if let Some(dir) = icon {
        let c = Pos2::new(left + icon_size * 0.5, rect.center().y);
        icons::paint_chevron(painter, c, dir, icon_size, ink);
    }
    painter.galley(
        Pos2::new(left + icon_w, rect.center().y - galley.size().y * 0.5),
        galley,
        Color32::PLACEHOLDER,
    );
}

fn key_value_galley(
    painter: &Painter,
    key: &str,
    value: &str,
    font: FontId,
    key_color: Color32,
    value_color: Color32,
    max_width: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::default();
    job.append(
        &format!("{key}: "),
        0.0,
        TextFormat::simple(font.clone(), key_color),
    );
    job.append(value, 0.0, TextFormat::simple(font, value_color));
    job.wrap = single_row_wrap(max_width);
    painter.layout_job(job)
}

fn single_row_wrap(max_width: f32) -> TextWrapping {
    TextWrapping {
        max_width: max_width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some(ELLIPSIS),
    }
}

/// One-row galley elided at the end to fit `max_width`.
fn elided(
    painter: &Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap = single_row_wrap(max_width);
    painter.layout_job(job)
}

/// Hex values and paths keep both ends (`0x7a4a...cb70`); other text elides at the end.
fn smart_elided(
    painter: &Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<Galley> {
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= max_width {
        return full;
    }
    if !(text.starts_with("0x") || text.contains('/')) {
        return elided(painter, text, font, color, max_width);
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    let mut best = painter.layout_no_wrap(ELLIPSIS.to_string(), font.clone(), color);
    while lo < hi {
        let keep = (lo + hi).div_ceil(2);
        let galley = painter.layout_no_wrap(middle_cut(&chars, keep), font.clone(), color);
        if galley.size().x <= max_width {
            best = galley;
            lo = keep;
        } else {
            hi = keep - 1;
        }
    }
    best
}

/// Keep `keep` characters split between head and tail around an ellipsis.
fn middle_cut(chars: &[char], keep: usize) -> String {
    if keep >= chars.len() {
        return chars.iter().collect();
    }
    let head = keep.div_ceil(2);
    let tail = keep / 2;
    let mut out: String = chars[..head].iter().collect();
    out.push(ELLIPSIS);
    out.extend(&chars[chars.len() - tail..]);
    out
}

// ---------------------------------------------------------------------------
// Edges
// ---------------------------------------------------------------------------

fn paint_route(
    painter: &Painter,
    t: &Tokens,
    route: &EdgeRoute,
    xf: &ViewTransform,
    emphasis: EdgeEmphasis,
) {
    let zoom = xf.zoom;
    let structural = is_structural_edge(&route.kind);
    let color = if structural {
        t.muted
    } else {
        flow_color(t, &route.flow)
    };
    let arrow_len = (9.0 * zoom).clamp(4.0, 10.0);
    let (alpha, width) = match (structural, emphasis) {
        (true, EdgeEmphasis::Normal) => (0.3, 1.0),
        (true, EdgeEmphasis::Incident) => (0.8, (1.6 * zoom).clamp(1.0, 2.2)),
        (true, EdgeEmphasis::Faded) => (FADED_EDGE_ALPHA * 0.5, 1.0),
        (false, EdgeEmphasis::Normal) => (0.85, (1.6 * zoom).clamp(1.0, 2.4)),
        (false, EdgeEmphasis::Incident) => (1.0, (2.2 * zoom).clamp(1.4, 3.0)),
        (false, EdgeEmphasis::Faded) => (FADED_EDGE_ALPHA, (1.6 * zoom).clamp(1.0, 2.4)),
    };

    let (mut path, tip, dir) = match &route.geometry {
        RouteGeometry::Bezier(points) => {
            let [p0, p1, p2, p3] = points.map(|p| xf.to_screen(p));
            let dir = end_tangent(&[p0, p1, p2, p3]);
            let back = dir * arrow_len * 0.85;
            let curve = CubicBezierShape::from_points_stroke(
                [p0, p1, p2 - back, p3 - back],
                false,
                Color32::TRANSPARENT,
                Stroke::NONE,
            );
            (curve.flatten(Some(0.4)), p3, dir)
        }
        RouteGeometry::Polyline(points) if points.len() >= 2 => {
            let screen: Vec<Pos2> = points.iter().map(|p| xf.to_screen(*p)).collect();
            let tip = *screen.last().unwrap_or(&Pos2::ZERO);
            let dir = end_tangent(&screen);
            (rounded_polyline(&screen, 8.0 * zoom), tip, dir)
        }
        RouteGeometry::Polyline(_) => return,
    };
    if matches!(route.geometry, RouteGeometry::Polyline(_)) {
        trim_end(&mut path, arrow_len * 0.85);
    }
    if path.len() < 2 {
        return;
    }

    if emphasis == EdgeEmphasis::Incident {
        painter.add(Shape::line(
            path.clone(),
            Stroke::new((4.0 * zoom).clamp(2.0, 6.0), color.gamma_multiply(0.14)),
        ));
    }
    let stroke = Stroke::new(width, color.gamma_multiply(alpha));
    if route.derived {
        painter.extend(Shape::dashed_line(
            &path,
            stroke,
            6.0 * zoom.max(0.5),
            4.0 * zoom.max(0.5),
        ));
    } else {
        painter.add(Shape::line(path, stroke));
    }
    paint_arrowhead(painter, tip, dir, arrow_len, color.gamma_multiply(alpha));
}

/// Unit direction of travel at the end of a path, from the last non-degenerate segment.
fn end_tangent(points: &[Pos2]) -> Vec2 {
    let Some(&tip) = points.last() else {
        return Vec2::DOWN;
    };
    points
        .iter()
        .rev()
        .skip(1)
        .map(|p| tip - *p)
        .find(|d| d.length_sq() > 1e-6)
        .map(Vec2::normalized)
        .unwrap_or(Vec2::DOWN)
}

fn paint_arrowhead(painter: &Painter, tip: Pos2, dir: Vec2, len: f32, color: Color32) {
    let normal = Vec2::new(-dir.y, dir.x) * (len * 0.33);
    let base = tip - dir * len;
    painter.add(Shape::convex_polygon(
        vec![tip, base + normal, base - normal],
        color,
        Stroke::NONE,
    ));
}

/// Replace interior corners with short quadratic arcs of up to `radius`.
fn rounded_polyline(points: &[Pos2], radius: f32) -> Vec<Pos2> {
    if points.len() < 3 || radius <= 0.0 {
        return points.to_vec();
    }
    let mut out = vec![points[0]];
    for w in points.windows(3) {
        let (prev, corner, next) = (w[0], w[1], w[2]);
        let (into, out_of) = (corner - prev, next - corner);
        let (len_in, len_out) = (into.length(), out_of.length());
        if len_in < 1e-3 || len_out < 1e-3 {
            out.push(corner);
            continue;
        }
        let cut = radius.min(len_in * 0.5).min(len_out * 0.5);
        let start = corner - into / len_in * cut;
        let end = corner + out_of / len_out * cut;
        for step in 0..=4 {
            let s = step as f32 / 4.0;
            let a = start.lerp(corner, s);
            let b = corner.lerp(end, s);
            out.push(a.lerp(b, s));
        }
    }
    out.push(points[points.len() - 1]);
    out
}

/// Pull the final point back along the last segment so the stroke ends at the arrow base.
fn trim_end(path: &mut [Pos2], amount: f32) {
    let n = path.len();
    if n < 2 {
        return;
    }
    let seg = path[n - 1] - path[n - 2];
    let len = seg.length();
    if len > 1e-3 {
        let cut = amount.min(len - 0.5).max(0.0);
        path[n - 1] -= seg / len * cut;
    }
}

// ---------------------------------------------------------------------------
// Header and footer chrome
// ---------------------------------------------------------------------------

pub fn draw_header(
    ui: &mut Ui,
    t: &Tokens,
    g: &LaidGraph,
    showing_past: bool,
) -> Option<ChromeAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("SEMANTIC IR GRAPH")
                .strong()
                .size(13.0)
                .color(title_color(t, t.purple))
                .extra_letter_spacing(0.8),
        );
        let (info, info_resp) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
        icons::paint_info(ui.painter(), info.center(), 13.0, t.muted);
        info_resp
            .on_hover_ui(|ui| graph_help(ui, t))
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "How to read the graph")
            });

        let past = g.hidden_past_processes;
        if past > 0 {
            let text = if showing_past {
                format!("Hide {past} past")
            } else if past == 1 {
                "1 past process".to_string()
            } else {
                format!("{past} past processes")
            };
            if crate::shell::themed_selectable(ui, t, showing_past, &text, false).clicked() {
                action = Some(ChromeAction::TogglePastProcesses);
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let has_derived = g.routes.iter().any(|r| r.derived);
            let has_structural = g.routes.iter().any(|r| is_structural_edge(&r.kind));
            paint_legend(ui, t, has_derived, has_structural);
        });
    });
    action
}

fn graph_help(ui: &mut Ui, t: &Tokens) {
    ui.set_max_width(280.0);
    ui.label(RichText::new("Semantic IR Graph").strong().color(t.ink));
    ui.label(
        RichText::new("Purple cards: logic (process, thread, module, breakpoint).").color(t.muted),
    );
    ui.label(RichText::new("Cyan cards: memory (regions, reads, writes).").color(t.muted));
    ui.label(
        RichText::new(
            "Top lane flows left to right; memory regions sit below, grouped by backing file.",
        )
        .color(t.muted),
    );
    ui.add_space(4.0);
    ui.label(RichText::new("Scroll: zoom  -  Drag: pan  -  Click: details").color(t.muted));
    ui.label(
        RichText::new("Double-click: focus  -  F: fit  -  0: 100%  -  L: lock  -  Esc: clear")
            .color(t.muted),
    );
}

fn legend_entries(
    t: &Tokens,
    has_derived: bool,
    has_structural: bool,
) -> Vec<(Color32, &'static str, bool)> {
    let mut entries = vec![
        (t.purple, "Data Flow", false),
        (t.cyan, "Memory Flow", false),
    ];
    if has_derived {
        entries.push((t.cyan, "Derived", true));
    }
    if has_structural {
        entries.push((t.muted, "Contains", false));
    }
    entries
}

fn paint_legend(ui: &mut Ui, t: &Tokens, has_derived: bool, has_structural: bool) {
    let entries = legend_entries(t, has_derived, has_structural);
    let font = FontId::proportional(11.5);
    let row_h = 15.0;
    let swatch_w = 20.0;
    let gap = 8.0;
    let galleys: Vec<_> = entries
        .iter()
        .map(|(_, label, _)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), t.muted)
        })
        .collect();
    let text_w = galleys.iter().map(|g| g.size().x).fold(0.0, f32::max);
    let size = Vec2::new(swatch_w + gap + text_w, row_h * entries.len() as f32);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    for (i, ((color, _, dashed), galley)) in entries.iter().zip(galleys).enumerate() {
        let mid_y = rect.top() + row_h * (i as f32 + 0.5);
        let line = [
            Pos2::new(rect.left(), mid_y),
            Pos2::new(rect.left() + swatch_w, mid_y),
        ];
        let stroke = Stroke::new(2.0_f32, *color);
        if *dashed {
            painter.extend(Shape::dashed_line(&line, stroke, 4.0, 3.0));
        } else {
            painter.line_segment(line, stroke);
        }
        let text_pos = Pos2::new(rect.left() + swatch_w + gap, mid_y - galley.size().y * 0.5);
        painter.galley(text_pos, galley, Color32::PLACEHOLDER);
    }
}

#[derive(Debug, Clone, Copy)]
enum FooterSegment {
    Lock,
    ZoomOut,
    ZoomIn,
    Fit,
    Reset100,
}

pub fn draw_footer(
    ui: &mut Ui,
    t: &Tokens,
    feed: &IrFeedState,
    g: &LaidGraph,
    view: &IrViewState,
) -> Option<ChromeAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (dot, status, details) = if feed.reachable {
            let source = if g.source.is_empty() {
                "live"
            } else {
                g.source.as_str()
            };
            (
                t.ok,
                format!("Graph updated {}s ago", feed.fetched_at.elapsed().as_secs()),
                format!(
                    "v{} - {source} - {} nodes / {} edges",
                    g.version, g.node_count, g.edge_count
                ),
            )
        } else {
            let err = feed
                .last_error
                .clone()
                .unwrap_or_else(|| "IR offline".into());
            // A 404 is the surface answering that this project has no snapshot yet, as the
            // canvas says; only an unanswered request is "offline" (#993).
            if super::is_no_snapshot(&err) {
                (t.muted, "No IR snapshot yet".to_string(), err)
            } else {
                (t.danger, "IR offline".to_string(), err)
            }
        };
        Frame::NONE
            .fill(crate::shell::CONTROL_BG)
            .stroke(Stroke::new(1.0_f32, crate::shell::CONTROL_BORDER))
            .corner_radius(crate::shell::CONTROL_RADIUS)
            .inner_margin(Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    icons::status_dot(ui, dot);
                    ui.label(RichText::new(status).color(t.muted).size(11.0));
                });
            })
            .response
            .on_hover_text(details);
        if g.truncated {
            ui.label(RichText::new("truncated").color(t.amber).size(11.0));
        }
        if view.locked {
            ui.label(
                RichText::new("locked")
                    .color(crate::chat::palette::VIOLET_TEXT)
                    .size(11.0),
            );
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            action = segmented_zoom_bar(ui, t, view);
        });
    });
    action
}

fn segmented_zoom_bar(ui: &mut Ui, t: &Tokens, view: &IrViewState) -> Option<ChromeAction> {
    let segments = [
        (FooterSegment::Lock, 28.0),
        (FooterSegment::ZoomOut, 28.0),
        (FooterSegment::ZoomIn, 28.0),
        (FooterSegment::Fit, 28.0),
        (FooterSegment::Reset100, 48.0),
    ];
    // Chat control language: one bordered `CONTROL_BG` track, hover lift per segment.
    let height = crate::shell::CONTROL_HEIGHT;
    let width: f32 = segments.iter().map(|(_, w)| w).sum();
    let (bar, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect(
        bar,
        CornerRadius::same(crate::shell::CONTROL_RADIUS),
        crate::shell::CONTROL_BG,
        Stroke::new(1.0_f32, crate::shell::CONTROL_BORDER),
        StrokeKind::Inside,
    );

    // With no cards there is nothing to zoom, fit or lock (#993 m5).
    let enabled = !view.layout.cards.is_empty();
    let mut action = None;
    let mut x = bar.left();
    for (i, (segment, w)) in segments.iter().enumerate() {
        let rect = Rect::from_min_size(Pos2::new(x, bar.top()), Vec2::new(*w, height));
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let mut resp = ui.interact(rect, ui.id().with(("ir_zoom_bar", i)), sense);
        if enabled {
            resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        }
        let inner_r = crate::shell::CONTROL_RADIUS - 1;
        let corner = CornerRadius {
            nw: if i == 0 { inner_r } else { 0 },
            sw: if i == 0 { inner_r } else { 0 },
            ne: if i + 1 == segments.len() { inner_r } else { 0 },
            se: if i + 1 == segments.len() { inner_r } else { 0 },
        };
        let locked = matches!(segment, FooterSegment::Lock) && view.locked;
        if locked {
            painter.rect_filled(rect.shrink(1.0), corner, crate::shell::CONTROL_SELECTED_BG);
        } else if resp.hovered() {
            painter.rect_filled(rect.shrink(1.0), corner, crate::shell::CONTROL_HOVER_BG);
        }
        let color = match segment {
            _ if !enabled => t.muted.gamma_multiply(0.4),
            FooterSegment::Lock if view.locked => crate::chat::palette::VIOLET_TEXT,
            FooterSegment::Reset100 => t.ink,
            _ => t.muted,
        };
        let (tip, chrome) = match segment {
            FooterSegment::Lock if view.locked => ("Unlock layout (L)", ChromeAction::ToggleLock),
            FooterSegment::Lock => ("Lock layout (L)", ChromeAction::ToggleLock),
            FooterSegment::ZoomOut => ("Zoom out (-)", ChromeAction::ZoomOut),
            FooterSegment::ZoomIn => ("Zoom in (+)", ChromeAction::ZoomIn),
            FooterSegment::Fit => ("Fit graph to view (F)", ChromeAction::FitAll),
            FooterSegment::Reset100 => ("Reset to 100% (0)", ChromeAction::Reset100),
        };
        // Vector icons, never icon-font glyphs (#993 M6).
        let c = rect.center();
        match segment {
            FooterSegment::Lock => icons::paint_lock(&painter, c, view.locked, color),
            FooterSegment::ZoomOut => icons::paint_minus(&painter, c, color),
            FooterSegment::ZoomIn => icons::paint_plus(&painter, c, color),
            FooterSegment::Fit => icons::paint_fit(&painter, c, color),
            FooterSegment::Reset100 => {
                let galley = painter.layout_no_wrap(
                    format!("{}%", (view.xf.zoom * 100.0).round() as i32),
                    FontId::monospace(11.5),
                    color,
                );
                painter.galley(c - galley.size() * 0.5, galley, Color32::PLACEHOLDER);
            }
        }
        if i + 1 < segments.len() {
            painter.line_segment(
                [
                    Pos2::new(rect.right(), bar.top() + 1.0),
                    Pos2::new(rect.right(), bar.bottom() - 1.0),
                ],
                Stroke::new(1.0_f32, crate::shell::CONTROL_BORDER),
            );
        }
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, tip));
        if resp.on_hover_text(tip).clicked() && enabled {
            action = Some(chrome);
        }
        x += w;
    }
    action
}

// ---------------------------------------------------------------------------
// Hover tooltip and selection popover
// ---------------------------------------------------------------------------

pub fn hover_tooltip(ui: &mut Ui, t: &Tokens, card: &LaidCard) {
    let accent = accent_for(t, &card.class);
    ui.set_max_width(260.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(&card.display.title)
                .strong()
                .size(12.0)
                .color(title_color(t, accent)),
        );
        badge(ui, accent, &card.display.badge);
    });
    ui.label(
        RichText::new(&card.display.primary)
            .monospace()
            .size(11.5)
            .color(t.ink),
    );
    for (key, value) in card.props.iter().take(6) {
        ui.label(
            RichText::new(format!("{key}: {}", format_prop_value(key, value)))
                .monospace()
                .size(10.5)
                .color(t.muted),
        );
    }
    ui.label(
        RichText::new(card_node_id(card))
            .monospace()
            .size(10.0)
            .color(t.muted.gamma_multiply(0.8)),
    );
}

/// Place a popover of `size` beside `anchor`: right, else left, else below, else above,
/// then clamp inside `canvas` with a margin. `None` when the anchor is off-canvas.
pub fn place_popover(anchor: Rect, size: Vec2, canvas: Rect) -> Option<Rect> {
    if !anchor.intersects(canvas) {
        return None;
    }
    let bounds = canvas.shrink(POPOVER_MARGIN);
    if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return None;
    }
    let size = Vec2::new(size.x.min(bounds.width()), size.y.min(bounds.height()));
    let fits_x = |x: f32| x >= bounds.left() && x + size.x <= bounds.right();
    let fits_y = |y: f32| y >= bounds.top() && y + size.y <= bounds.bottom();

    let right_x = anchor.right() + POPOVER_GAP;
    let left_x = anchor.left() - POPOVER_GAP - size.x;
    let below_y = anchor.bottom() + POPOVER_GAP;
    let above_y = anchor.top() - POPOVER_GAP - size.y;
    let preferred = if fits_x(right_x) {
        Pos2::new(right_x, anchor.top())
    } else if fits_x(left_x) {
        Pos2::new(left_x, anchor.top())
    } else if fits_y(below_y) {
        Pos2::new(anchor.left(), below_y)
    } else if fits_y(above_y) {
        Pos2::new(anchor.left(), above_y)
    } else {
        Pos2::new(right_x, anchor.top())
    };
    let min = Pos2::new(
        preferred.x.clamp(bounds.left(), bounds.right() - size.x),
        preferred.y.clamp(bounds.top(), bounds.bottom() - size.y),
    );
    Some(Rect::from_min_size(min, size))
}

pub fn draw_selection_popover(
    ctx: &egui::Context,
    t: &Tokens,
    g: &LaidGraph,
    card: &LaidCard,
    anchor: Rect,
    canvas: Rect,
) -> Option<PopoverResponse> {
    let id = Id::new("ir_selection_popover");
    let max_height = POPOVER_MAX_HEIGHT.min(canvas.height() - 2.0 * POPOVER_MARGIN);
    let last_height = ctx
        .memory(|m| m.area_rect(id))
        .map_or(POPOVER_SCROLL_FALLBACK_HEIGHT, |r| r.height());
    let rect = place_popover(
        anchor,
        Vec2::new(POPOVER_WIDTH, last_height.min(max_height)),
        canvas,
    )?;
    let accent = accent_for(t, &card.class);
    let scroll_height = (max_height - POPOVER_HEADER_RESERVE - 2.0 * POPOVER_PADDING).max(40.0);
    let mut action = None;

    let offset = crate::shell::keyed_popup_offset(ctx, id, &card.id);
    let shown = egui::Area::new(id)
        .order(Order::Foreground)
        .fixed_pos(rect.min + offset)
        .constrain(true)
        .show(ctx, |ui| {
            crate::shell::popover_frame(Margin::same(POPOVER_PADDING as i8)).show(ui, |ui| {
                // The title band drags the popover; registered first so the close
                // button stays on top of it.
                let band = Rect::from_min_size(
                    ui.max_rect().min - Vec2::splat(POPOVER_PADDING),
                    Vec2::new(POPOVER_WIDTH, POPOVER_PADDING + 24.0),
                );
                crate::shell::popup_drag_handle(ui, id, band);
                ui.set_width(POPOVER_WIDTH - 2.0 * POPOVER_PADDING - 2.0);
                ui.horizontal(|ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    ui.label(
                        RichText::new(&card.display.title)
                            .strong()
                            .size(12.5)
                            .color(title_color(t, accent))
                            .extra_letter_spacing(0.6),
                    );
                    badge(ui, accent, &card.display.badge);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if crate::shell::themed_icon_button(
                            ui,
                            t,
                            "Close (Esc)",
                            true,
                            |p, c, col| {
                                crate::chat::palette::paint_glyph_icon(
                                    p,
                                    c,
                                    crate::chat::palette::GlyphIcon::Close,
                                    col,
                                )
                            },
                        )
                        .clicked()
                        {
                            action = Some(PopoverAction::Close);
                        }
                    });
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&card.display.primary)
                            .monospace()
                            .size(12.0)
                            .color(t.ink),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ScrollArea::vertical()
                    .max_height(scroll_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if let Some(a) = popover_body(ui, t, g, card) {
                            action = Some(a);
                        }
                    });
            });
        });

    let rect = shown.response.rect;
    ctx.layer_painter(shown.response.layer_id).rect_stroke(
        rect.expand(1.5),
        CornerRadius::same(10),
        Stroke::new(3.0_f32, accent.gamma_multiply(0.22)),
        StrokeKind::Outside,
    );
    Some(PopoverResponse { rect, action })
}

fn popover_body(ui: &mut Ui, t: &Tokens, g: &LaidGraph, card: &LaidCard) -> Option<PopoverAction> {
    let mut action = None;

    if let CardKind::MemoryGroup {
        key, member_ids, ..
    } = &card.kind
    {
        section_label(ui, t, &format!("SEGMENTS ({})", member_ids.len()));
        for (i, segment) in group_segments(g, card, member_ids).iter().enumerate() {
            let clicked = clickable_row(ui, t, ui.id().with(("ir_segment", i)), |ui| {
                ui.label(
                    RichText::new(&segment.range)
                        .monospace()
                        .size(10.5)
                        .color(t.ink),
                );
                ui.label(
                    RichText::new(&segment.perms)
                        .monospace()
                        .size(10.5)
                        .color(t.cyan),
                );
                ui.label(
                    RichText::new(&segment.size)
                        .monospace()
                        .size(10.5)
                        .color(t.muted),
                );
            });
            if clicked {
                action = Some(PopoverAction::ExpandGroupAndSelect {
                    group: key.clone(),
                    segment_id: segment.id.clone(),
                });
            }
        }
        ui.add_space(6.0);
    }

    section_label(ui, t, "PROPERTIES");
    if card.props.is_empty() {
        for (key, value) in &card.display.rows {
            property_row(ui, t, key, value);
        }
    } else {
        for (key, value) in &card.props {
            property_row(ui, t, key, &format_prop_value(key, value));
        }
    }
    ui.add_space(6.0);

    let node_id = card_node_id(card);
    if is_memory_inspectable(card) {
        if crate::shell::themed_secondary_button(ui, t, "Inspect in Memory", true)
            .on_hover_text("Open this node in the Memory tab")
            .clicked()
        {
            action = Some(inspect_in_memory_action(card));
        }
        ui.add_space(6.0);
    }

    section_label(ui, t, "ID");
    ui.horizontal(|ui| {
        if crate::shell::themed_icon_button(ui, t, "Copy id", true, |p, c, col| {
            crate::chat::palette::paint_glyph_icon(p, c, crate::chat::palette::GlyphIcon::Copy, col)
        })
        .clicked()
        {
            action = Some(PopoverAction::CopyId(node_id.clone()));
        }
        ui.add(
            egui::Label::new(
                RichText::new(&node_id)
                    .monospace()
                    .size(10.5)
                    .color(t.muted),
            )
            .wrap(),
        );
    });
    ui.add_space(6.0);

    let connections: Vec<(&EdgeRoute, bool)> = g
        .routes
        .iter()
        .filter_map(|r| {
            if r.from_card == card.id {
                Some((r, true))
            } else if r.to_card == card.id {
                Some((r, false))
            } else {
                None
            }
        })
        .collect();
    section_label(ui, t, &format!("CONNECTIONS ({})", connections.len()));
    for (i, (route, outgoing)) in connections.iter().enumerate() {
        let other_id = if *outgoing {
            &route.to_card
        } else {
            &route.from_card
        };
        let other_name = g
            .cards
            .iter()
            .find(|c| &c.id == other_id)
            .map(|c| format!("{} {}", c.display.title, c.display.primary))
            .unwrap_or_else(|| other_id.clone());
        let color = flow_color(t, &route.flow);
        let clicked = clickable_row(ui, t, ui.id().with(("ir_connection", i)), |ui| {
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.0, color);
            ui.label(
                RichText::new(if *outgoing { "out" } else { "in" })
                    .size(10.5)
                    .color(t.muted),
            );
            ui.label(
                RichText::new(&route.kind)
                    .monospace()
                    .size(10.5)
                    .color(color),
            );
            ui.add(egui::Label::new(RichText::new(other_name).size(11.0).color(t.ink)).truncate());
        });
        if clicked {
            action = Some(PopoverAction::SelectCard(other_id.clone()));
        }
    }
    action
}

/// The Memory deep link for `card`: its `addr` (or region `start`) and display name.
pub(super) fn inspect_in_memory_action(card: &LaidCard) -> PopoverAction {
    PopoverAction::InspectInMemory {
        addr: card
            .props
            .get("addr")
            .or_else(|| card.props.get("start"))
            .and_then(|v| v.as_u64()),
        label: card_label(card),
        node_id: card_node_id(card),
    }
}

/// `title primary`, how the popover and chat name a card.
pub(super) fn card_label(card: &LaidCard) -> String {
    format!("{} {}", card.display.title, card.display.primary)
}

pub(super) fn is_memory_inspectable(card: &LaidCard) -> bool {
    if matches!(card.kind, CardKind::MemoryGroup { .. }) || card.class == "memory" {
        return true;
    }
    matches!(
        card.display.badge.as_str(),
        "mem" | "read" | "write" | "bp" | "proc" | "thr"
    )
}

struct SegmentRow {
    id: String,
    range: String,
    perms: String,
    size: String,
}

/// Segment rows for a collapsed memory group: `props.segments` when layout provides them,
/// else member cards present in the graph, else bare ids.
fn group_segments(g: &LaidGraph, card: &LaidCard, member_ids: &[String]) -> Vec<SegmentRow> {
    let from_props = |v: &serde_json::Value| -> Option<SegmentRow> {
        let start = v.get("start")?.as_u64()?;
        let end = v.get("end")?.as_u64()?;
        Some(SegmentRow {
            id: v.get("id")?.as_str()?.to_string(),
            range: format!("0x{start:x}-0x{end:x}"),
            perms: v
                .get("perms")
                .and_then(|p| p.as_str())
                .unwrap_or_default()
                .to_string(),
            size: super::feed::format_bytes(end.saturating_sub(start)),
        })
    };
    if let Some(list) = card.props.get("segments").and_then(|s| s.as_array()) {
        let rows: Vec<SegmentRow> = list.iter().filter_map(from_props).collect();
        if !rows.is_empty() {
            return rows;
        }
    }
    member_ids
        .iter()
        .map(|id| {
            g.cards
                .iter()
                .find(|c| &c.id == id || c.raw_node_id.as_deref() == Some(id.as_str()))
                .and_then(|c| {
                    let mut v = serde_json::to_value(&c.props).ok()?;
                    v["id"] = serde_json::Value::String(id.clone());
                    from_props(&v)
                })
                .unwrap_or_else(|| SegmentRow {
                    id: id.clone(),
                    range: id.trim_start_matches("memory_region:").to_string(),
                    perms: String::new(),
                    size: String::new(),
                })
        })
        .collect()
}

pub(super) fn card_node_id(card: &LaidCard) -> String {
    card.raw_node_id.clone().unwrap_or_else(|| card.id.clone())
}

fn section_label(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(
        RichText::new(text)
            .size(10.0)
            .color(t.muted)
            .extra_letter_spacing(0.6),
    );
}

fn property_row(ui: &mut Ui, t: &Tokens, key: &str, value: &str) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            RichText::new(format!("{key}:"))
                .monospace()
                .size(10.5)
                .color(t.muted),
        );
        ui.add(egui::Label::new(RichText::new(value).monospace().size(10.5).color(t.ink)).wrap());
    });
}

fn badge(ui: &mut Ui, accent: Color32, text: &str) {
    let font = FontId::proportional(10.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(galley.size().x + 10.0, 15.0), Sense::hover());
    paint_pill(ui.painter(), accent, rect, None, text, font, 1.0);
}

/// Full-width row that highlights on hover and reports a click.
fn clickable_row(ui: &mut Ui, t: &Tokens, id: Id, add_contents: impl FnOnce(&mut Ui)) -> bool {
    let background = ui.painter().add(Shape::Noop);
    let inner = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        add_contents(ui);
    });
    let rect = Rect::from_min_max(
        Pos2::new(ui.min_rect().left(), inner.response.rect.top()),
        Pos2::new(ui.max_rect().right(), inner.response.rect.bottom()),
    )
    .expand2(Vec2::new(2.0, 1.0));
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if resp.hovered() {
        ui.painter().set(
            background,
            Shape::rect_filled(rect, CornerRadius::same(4), t.bg_panel),
        );
    }
    resp.clicked()
}

fn format_prop_value(key: &str, value: &serde_json::Value) -> String {
    let is_address = matches!(key, "addr" | "start" | "end" | "base");
    match value.as_u64() {
        Some(n) if is_address => format!("0x{n:x}"),
        _ => prop_text(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Rect {
        Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(900.0, 600.0))
    }

    fn card_at(x: f32, y: f32) -> Rect {
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(200.0, 90.0))
    }

    fn popover_size() -> Vec2 {
        Vec2::new(POPOVER_WIDTH, 240.0)
    }

    fn assert_inside_margin(r: Rect) {
        let bounds = canvas().shrink(POPOVER_MARGIN);
        assert!(bounds.contains_rect(r), "{r:?} not inside {bounds:?}");
    }

    #[test]
    fn popover_prefers_right_of_card_with_aligned_top() {
        let anchor = card_at(300.0, 200.0);
        let r = place_popover(anchor, popover_size(), canvas()).expect("placed");
        assert_eq!(r.left(), anchor.right() + POPOVER_GAP);
        assert_eq!(r.top(), anchor.top());
        assert_eq!(r.size(), popover_size());
    }

    #[test]
    fn popover_flips_left_near_right_edge() {
        let anchor = card_at(760.0, 200.0);
        let r = place_popover(anchor, popover_size(), canvas()).expect("placed");
        assert_eq!(r.right(), anchor.left() - POPOVER_GAP);
        assert_eq!(r.top(), anchor.top());
        assert_inside_margin(r);
    }

    #[test]
    fn popover_goes_below_then_above_when_no_side_fits() {
        let wide = Rect::from_min_size(Pos2::new(250.0, 80.0), Vec2::new(600.0, 90.0));
        let r = place_popover(wide, popover_size(), canvas()).expect("placed");
        assert_eq!(r.top(), wide.bottom() + POPOVER_GAP);
        assert_inside_margin(r);

        let low = Rect::from_min_size(Pos2::new(250.0, 520.0), Vec2::new(600.0, 90.0));
        let r = place_popover(low, popover_size(), canvas()).expect("placed");
        assert_eq!(r.bottom(), low.top() - POPOVER_GAP);
        assert_inside_margin(r);
    }

    #[test]
    fn popover_stays_inside_canvas_at_every_corner_and_edge() {
        let c = canvas();
        let anchors = [
            card_at(c.left() - 120.0, c.top() - 60.0),
            card_at(c.right() - 80.0, c.top() - 60.0),
            card_at(c.left() - 120.0, c.bottom() - 30.0),
            card_at(c.right() - 80.0, c.bottom() - 30.0),
            card_at(c.left() + 4.0, c.center().y),
            card_at(c.right() - 204.0, c.center().y),
            card_at(c.center().x, c.top() + 2.0),
            card_at(c.center().x, c.bottom() - 92.0),
        ];
        for anchor in anchors {
            let r = place_popover(anchor, popover_size(), c).expect("placed");
            assert_inside_margin(r);
        }
    }

    #[test]
    fn popover_shrinks_to_canvas_when_larger() {
        let small = Rect::from_min_size(Pos2::ZERO, Vec2::new(250.0, 180.0));
        let anchor = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(60.0, 40.0));
        let r = place_popover(anchor, Vec2::new(POPOVER_WIDTH, 400.0), small).expect("placed");
        assert!(small.shrink(POPOVER_MARGIN).contains_rect(r));
        assert_eq!(r.size(), small.shrink(POPOVER_MARGIN).size());
    }

    #[test]
    fn popover_hidden_when_anchor_off_canvas() {
        let c = canvas();
        assert!(place_popover(card_at(c.right() + 50.0, 200.0), popover_size(), c).is_none());
        assert!(place_popover(card_at(c.left() - 400.0, 200.0), popover_size(), c).is_none());
        assert!(place_popover(card_at(300.0, c.bottom() + 10.0), popover_size(), c).is_none());
    }

    fn painted_edge_colors(kind: &str) -> Vec<Color32> {
        use crate::ir_graph::layout::{EdgeRoute, LaidGraph, RouteGeometry};
        let t = Tokens::default();
        let graph = LaidGraph {
            routes: vec![EdgeRoute {
                id: "e1".into(),
                kind: kind.into(),
                from_card: "a".into(),
                to_card: "b".into(),
                flow: "logic".into(),
                derived: false,
                geometry: RouteGeometry::Polyline(vec![
                    Pos2::new(10.0, 10.0),
                    Pos2::new(200.0, 10.0),
                    Pos2::new(200.0, 150.0),
                ]),
            }],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let out = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter_at(Rect::from_min_size(Pos2::ZERO, Vec2::splat(400.0)));
                paint_graph(
                    &painter,
                    &t,
                    &graph,
                    &ViewTransform::default(),
                    &crate::ir_graph::Highlight::default(),
                );
            });
        });
        let mut colors = Vec::new();
        for cs in out.shapes {
            match cs.shape {
                Shape::Path(p) => {
                    if let egui::epaint::ColorMode::Solid(c) = p.stroke.color {
                        if p.stroke.width > 0.0 && c != Color32::TRANSPARENT {
                            colors.push(c);
                        }
                    }
                    if p.fill != Color32::TRANSPARENT {
                        colors.push(p.fill);
                    }
                }
                Shape::LineSegment { stroke, .. } => colors.push(stroke.color),
                _ => {}
            }
        }
        colors
    }

    fn channel_spread(c: Color32) -> u8 {
        let [r, g, b, _] = c.to_array();
        r.max(g).max(b) - r.min(g).min(b)
    }

    #[test]
    fn contains_edges_paint_as_neutral_hairlines_not_data_flow() {
        // #993 M2: 134 module-contains-process edges painted as purple Data Flow.
        let flow = painted_edge_colors("data_flow");
        assert!(!flow.is_empty(), "a data edge paints");
        assert!(
            flow.iter().any(|c| channel_spread(*c) > 60),
            "data edges stay purple"
        );

        let contains = painted_edge_colors("contains");
        assert!(!contains.is_empty(), "a contains edge still paints");
        for c in &contains {
            assert!(
                channel_spread(*c) <= 40,
                "contains edge painted in an accent colour: {c:?}"
            );
        }

        let t = Tokens::default();
        let labels: Vec<_> = legend_entries(&t, false, true)
            .iter()
            .map(|e| e.1)
            .collect();
        assert!(
            labels.contains(&"Contains"),
            "legend names the structural edges"
        );
        let labels: Vec<_> = legend_entries(&t, false, false)
            .iter()
            .map(|e| e.1)
            .collect();
        assert!(!labels.contains(&"Contains"));
    }

    #[test]
    fn zoom_lod_thresholds() {
        assert_eq!(card_detail(1.0), CardDetail::Full);
        assert_eq!(card_detail(0.55), CardDetail::Full);
        assert_eq!(card_detail(0.54), CardDetail::Compact);
        assert_eq!(card_detail(0.35), CardDetail::Compact);
        assert_eq!(card_detail(0.34), CardDetail::Macro);
    }

    #[test]
    fn scaled_font_snaps_to_half_pixels() {
        assert_eq!(scaled_font(12.0, 1.0), 12.0);
        assert_eq!(scaled_font(12.0, 0.87), 10.5);
        assert_eq!(scaled_font(10.0, 0.01), 1.0);
    }

    #[test]
    fn middle_cut_keeps_both_ends() {
        let chars: Vec<char> = "0x7a4a7390cb70".chars().collect();
        assert_eq!(middle_cut(&chars, 8), "0x7a\u{2026}cb70");
        assert_eq!(middle_cut(&chars, 99), "0x7a4a7390cb70");
        assert_eq!(middle_cut(&chars, 0), "\u{2026}");
    }

    #[test]
    fn end_tangent_uses_last_non_degenerate_segment() {
        let pts = [
            Pos2::new(0.0, 0.0),
            Pos2::new(10.0, 0.0),
            Pos2::new(10.0, 0.0),
        ];
        assert_eq!(end_tangent(&pts), Vec2::new(1.0, 0.0));
        let bezier = [
            Pos2::new(0.0, 0.0),
            Pos2::new(0.0, 30.0),
            Pos2::new(50.0, 40.0),
            Pos2::new(50.0, 80.0),
        ];
        assert_eq!(end_tangent(&bezier), Vec2::new(0.0, 1.0));
        assert_eq!(end_tangent(&[Pos2::ZERO]), Vec2::DOWN);
    }

    #[test]
    fn rounded_polyline_keeps_endpoints_and_cuts_corners() {
        let pts = [
            Pos2::new(0.0, 0.0),
            Pos2::new(0.0, 40.0),
            Pos2::new(60.0, 40.0),
        ];
        let out = rounded_polyline(&pts, 8.0);
        assert_eq!(out.first(), Some(&pts[0]));
        assert_eq!(out.last(), Some(&pts[2]));
        assert!(!out.contains(&pts[1]));
        assert!(out.iter().all(|p| p.x >= 0.0 && p.y <= 40.0));
        assert_eq!(rounded_polyline(&pts[..2], 8.0), pts[..2].to_vec());
    }

    #[test]
    fn trim_end_stops_stroke_at_arrow_base() {
        let mut path = vec![Pos2::new(0.0, 0.0), Pos2::new(0.0, 100.0)];
        trim_end(&mut path, 9.0);
        assert_eq!(path[1], Pos2::new(0.0, 91.0));
        let mut short = vec![Pos2::new(0.0, 0.0), Pos2::new(0.0, 4.0)];
        trim_end(&mut short, 9.0);
        assert!(short[1].y > 0.0);
    }

    #[test]
    fn address_props_render_as_hex() {
        assert_eq!(
            format_prop_value("addr", &serde_json::json!(4096)),
            "0x1000"
        );
        assert_eq!(format_prop_value("len", &serde_json::json!(32)), "32");
        assert_eq!(
            format_prop_value("perms", &serde_json::json!("r-xp")),
            "r-xp"
        );
    }

    #[test]
    fn incident_edges_require_focus_endpoint() {
        let route = EdgeRoute {
            id: "e".into(),
            kind: "contains".into(),
            from_card: "a".into(),
            to_card: "b".into(),
            flow: "data".into(),
            derived: false,
            geometry: RouteGeometry::Polyline(vec![Pos2::ZERO, Pos2::new(1.0, 1.0)]),
        };
        let hl = |focus: Option<&str>, set: &[&str]| Highlight {
            focus: focus.map(str::to_string),
            set: set.iter().map(|s| s.to_string()).collect(),
        };
        assert!(is_incident(&route, &hl(Some("a"), &["a", "b"])));
        assert!(!is_incident(&route, &hl(Some("c"), &["a", "b", "c"])));
        assert!(!is_incident(&route, &hl(Some("a"), &["a"])));
        assert!(is_incident(&route, &hl(None, &["a", "b"])));
    }

    #[test]
    fn inspect_in_memory_offer_covers_memory_and_target_cards_only() {
        use crate::ir_graph::feed::DisplayInfo;
        let mk = |class: &str, badge: &str| LaidCard {
            id: "c".into(),
            kind: CardKind::Node,
            class: class.into(),
            display: DisplayInfo {
                title: "t".into(),
                primary: "p".into(),
                badge: badge.into(),
                ..Default::default()
            },
            rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 40.0)),
            expand_rect: None,
            dimmed: false,
            raw_node_id: Some("n".into()),
            props: std::collections::BTreeMap::new(),
        };
        assert!(is_memory_inspectable(&mk("memory", "mem")));
        assert!(is_memory_inspectable(&mk("action", "read")));
        assert!(is_memory_inspectable(&mk("action", "write")));
        assert!(is_memory_inspectable(&mk("action", "bp")));
        assert!(is_memory_inspectable(&mk("runtime", "proc")));
        assert!(is_memory_inspectable(&mk("runtime", "thr")));
        assert!(!is_memory_inspectable(&mk("file", "file")));
        assert!(!is_memory_inspectable(&mk("tool", "tool")));
    }
}
