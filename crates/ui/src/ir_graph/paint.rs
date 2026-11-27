// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR Graph painting, chrome, and selection popover contract (PR 0 preserves current look; PR C polishes).

use super::feed::IrFeedState;
use super::layout::{LaidCard, LaidGraph, RouteGeometry};
use super::{ChromeAction, Highlight, IrViewState, ViewTransform};
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Painter, Pos2, Rect, RichText,
    Shape, Stroke, Ui, Vec2,
};
use eframe::epaint::CubicBezierShape;
use egui_material_icons::icons::{
    ICON_ADD, ICON_FULLSCREEN, ICON_LOCK, ICON_LOCK_OPEN, ICON_REMOVE,
};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum PopoverAction {
    Close,
    SelectCard(String),
    ExpandGroupAndSelect { group: String, segment_id: String },
    CopyId(String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PopoverResponse {
    pub rect: Rect,
    pub action: Option<PopoverAction>,
}

#[allow(dead_code)]
pub fn place_popover(_anchor: Rect, _size: Vec2, _canvas: Rect) -> Option<Rect> {
    None
}

#[allow(dead_code)]
pub fn draw_selection_popover(
    _ctx: &egui::Context,
    _t: &Tokens,
    _g: &LaidGraph,
    _card: &LaidCard,
    _anchor: Rect,
    _canvas: Rect,
) -> Option<PopoverResponse> {
    None
}

#[allow(dead_code)]
pub fn hover_tooltip(_ui: &mut Ui, _t: &Tokens, _card: &LaidCard) {}

pub fn draw_header(
    ui: &mut Ui,
    t: &Tokens,
    _g: &LaidGraph,
    _showing_past: bool,
) -> Option<ChromeAction> {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("SEMANTIC IR GRAPH")
                .strong()
                .color(t.ink)
                .size(13.0),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new("Data Flow").color(t.purple).size(11.0));
            ui.label(RichText::new("·").color(t.muted));
            ui.label(RichText::new("Memory Flow").color(t.cyan).size(11.0));
        });
    });
    None
}

pub fn paint_graph(
    painter: &Painter,
    t: &Tokens,
    g: &LaidGraph,
    xf: &ViewTransform,
    hl: &Highlight,
) {
    let canvas = painter.clip_rect();
    for e in &g.routes {
        let color = if e.flow == "memory" { t.cyan } else { t.purple };
        match &e.geometry {
            RouteGeometry::Bezier([p0, p1, p2, p3]) => {
                let a_c = xf.to_screen(*p0);
                let ctrl1 = xf.to_screen(*p1);
                let ctrl2 = xf.to_screen(*p2);
                let b_c = xf.to_screen(*p3);
                painter.add(CubicBezierShape::from_points_stroke(
                    [a_c, ctrl1, ctrl2, b_c],
                    false,
                    Color32::TRANSPARENT,
                    Stroke::new(1.6_f32, color.gamma_multiply(0.85)),
                ));
                paint_arrow(painter, a_c, b_c, color);
            }
            RouteGeometry::Polyline(pts) if pts.len() >= 2 => {
                let screen: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(
                    screen.clone(),
                    Stroke::new(1.6_f32, color.gamma_multiply(0.85)),
                ));
                let n = screen.len();
                paint_arrow(painter, screen[n - 2], screen[n - 1], color);
            }
            RouteGeometry::Polyline(_) => {}
        }
    }

    for card in &g.cards {
        let rect = xf.rect_to_screen(card.rect);
        if !canvas.intersects(rect) {
            continue;
        }
        let is_mem = card.class == "memory";
        let accent = if is_mem { t.cyan } else { t.purple };
        let selected = hl.focus.as_deref() == Some(card.id.as_str());
        let fill = t.bg_panel;
        painter.rect_filled(rect, CornerRadius::same(6), fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(if selected { 2.2_f32 } else { 1.2_f32 }, accent),
            egui::StrokeKind::Outside,
        );
        let header =
            Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + 18.0 * xf.zoom));
        painter.rect_filled(
            header,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            accent.gamma_multiply(0.22),
        );
        painter.text(
            header.left_center() + Vec2::new(8.0 * xf.zoom, 0.0),
            Align2::LEFT_CENTER,
            format!(
                "{} ({})",
                short_kind(&card.display.title),
                card.display.badge
            ),
            FontId::proportional((10.0 * xf.zoom).clamp(8.0, 13.0)),
            accent,
        );
        let label = truncate(&card.display.primary, 28);
        painter.text(
            Pos2::new(rect.left() + 8.0 * xf.zoom, header.bottom() + 6.0 * xf.zoom),
            Align2::LEFT_TOP,
            label,
            FontId::proportional((12.0 * xf.zoom).clamp(9.0, 15.0)),
            t.ink,
        );
        let id_short = truncate(&card.id, 22);
        painter.text(
            Pos2::new(rect.left() + 8.0 * xf.zoom, rect.bottom() - 14.0 * xf.zoom),
            Align2::LEFT_BOTTOM,
            id_short,
            FontId::monospace((10.0 * xf.zoom).clamp(8.0, 12.0)),
            t.muted,
        );
    }
}

fn paint_arrow(painter: &Painter, from: Pos2, tip: Pos2, color: Color32) {
    let mut dir = tip - from;
    if dir.length_sq() > 1e-6 {
        dir = dir.normalized();
    } else {
        dir = Vec2::new(0.0, 1.0);
    }
    let left = tip - dir * 8.0 + Vec2::new(-dir.y, dir.x) * 4.0;
    let right = tip - dir * 8.0 - Vec2::new(-dir.y, dir.x) * 4.0;
    painter.add(Shape::convex_polygon(
        vec![tip, left, right],
        color.gamma_multiply(0.9),
        Stroke::NONE,
    ));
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
        let (dot, status) = if feed.reachable {
            let ago = feed.fetched_at.elapsed().as_secs();
            let src = g.source.as_str().if_empty("live");
            (
                t.ok,
                format!(
                    "Graph updated {ago}s ago · v{} · {src} · {}n/{}e{}{}",
                    g.version,
                    g.node_count,
                    g.edge_count,
                    if g.truncated { " · truncated" } else { "" },
                    if view.locked { " · locked" } else { "" },
                ),
            )
        } else {
            (
                t.danger,
                feed.last_error
                    .clone()
                    .unwrap_or_else(|| "IR offline".into()),
            )
        };
        icons::status_dot(ui, dot);
        ui.label(RichText::new(status).color(t.muted).size(11.0));

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(egui::Button::new(icons::glyph(ICON_FULLSCREEN, 14.0, t.muted)).frame(false))
                .on_hover_text("Fit graph")
                .clicked()
            {
                action = Some(ChromeAction::FitAll);
            }
            ui.label(
                RichText::new(format!("{}%", (view.xf.zoom * 100.0).round() as i32))
                    .color(t.muted)
                    .size(11.0),
            );
            if ui
                .add(egui::Button::new(icons::glyph(ICON_ADD, 14.0, t.muted)).frame(false))
                .on_hover_text("Zoom in")
                .clicked()
            {
                action = Some(ChromeAction::ZoomIn);
            }
            if ui
                .add(egui::Button::new(icons::glyph(ICON_REMOVE, 14.0, t.muted)).frame(false))
                .on_hover_text("Zoom out")
                .clicked()
            {
                action = Some(ChromeAction::ZoomOut);
            }
            let lock_icon = if view.locked {
                ICON_LOCK
            } else {
                ICON_LOCK_OPEN
            };
            if ui
                .add(
                    egui::Button::new(icons::glyph(
                        lock_icon,
                        14.0,
                        if view.locked { t.purple } else { t.muted },
                    ))
                    .frame(false),
                )
                .on_hover_text(if view.locked {
                    "Unlock layout"
                } else {
                    "Lock layout"
                })
                .clicked()
            {
                action = Some(ChromeAction::ToggleLock);
            }
        });
    });

    if let Some(sel) = view.selected.as_ref() {
        if let Some(card) = g.cards.iter().find(|c| &c.id == sel) {
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "Selected · {} · {} · {}",
                    card.display.title, card.class, card.display.primary
                ))
                .color(t.ink)
                .size(11.0),
            );
            if !card.props.is_empty() {
                let peek: Vec<String> = card
                    .props
                    .iter()
                    .take(4)
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                ui.label(RichText::new(peek.join(" · ")).color(t.muted).size(10.0));
            }
        }
    }
    action
}

fn short_kind(kind: &str) -> &str {
    match kind {
        "memory_region" => "MEMORY",
        "basic_block" => "BLOCK",
        "address_range" => "ADDR",
        "intent" => "INTENT",
        other => other,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push_str("...");
        out
    }
}

trait StrExt {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str;
}

impl StrExt for str {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.is_empty() {
            fallback
        } else {
            self
        }
    }
}
