// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Crisp geometric vector icons (egui Painter) for sidebar navigation and titlebar chrome,
//! plus Material Symbols helpers used in Review and Console headers.

use eframe::egui::{
    Color32, CornerRadius, CursorIcon, Painter, Pos2, Rect, Response, RichText, Sense, Shape,
    Stroke, StrokeKind, Ui, Vec2, WidgetText,
};
use egui_material_icons::icons::{
    ICON_CHECK, ICON_CLOSE, ICON_FOLDER, ICON_INFO, ICON_KEYBOARD, ICON_LAN, ICON_PALETTE,
    ICON_TUNE, ICON_VIEW_SIDEBAR,
};
use std::f32::consts::{PI, TAU};

use crate::NavId;

/// Sidebar order: where you work with the agent, then live runtime state (Memory), its
/// causality (IR Graph), what is known about it (Facts), and the raw debugger last (Console).
pub const NAV: &[(NavId, &str)] = &[
    (NavId::Agents, "Agents"),
    (NavId::Memory, "Memory"),
    (NavId::IrGraph, "IR Graph"),
    (NavId::Facts, "Facts"),
    (NavId::Console, "Console"),
];

pub const LAN: &str = ICON_LAN;
pub const TUNE: &str = ICON_TUNE;
pub const PALETTE: &str = ICON_PALETTE;
pub const VIEW_SIDEBAR: &str = ICON_VIEW_SIDEBAR;
pub const KEYBOARD: &str = ICON_KEYBOARD;
pub const FOLDER: &str = ICON_FOLDER;
pub const INFO: &str = ICON_INFO;
pub const APPROVE: &str = ICON_CHECK;
pub const REJECT: &str = ICON_CLOSE;

/// Solid status indicator (mockup chrome uses filled dots, not emoji bullets).
pub fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().circle_filled(rect.center(), 3.5, color);
    }
}

/// Paints a crisp 13x10 pt hollow geometric folder outline centered at `center` (1.25 pt stroke,
/// small top-left folder tab matching Petard's minimal hollow icon family).
pub fn paint_folder_icon(painter: &Painter, center: Pos2, color: Color32) {
    let left = center.x - 6.5;
    let right = center.x + 6.5;
    let top = center.y - 5.0;
    let bottom = center.y + 5.0;
    let tab_right = left + 4.8;
    let shoulder_y = top + 2.2;
    let pts = vec![
        Pos2::new(left + 1.0, top),
        Pos2::new(tab_right - 0.6, top),
        Pos2::new(tab_right + 1.2, shoulder_y),
        Pos2::new(right - 1.0, shoulder_y),
        Pos2::new(right, shoulder_y + 1.0),
        Pos2::new(right, bottom - 1.0),
        Pos2::new(right - 1.0, bottom),
        Pos2::new(left + 1.0, bottom),
        Pos2::new(left, bottom - 1.0),
        Pos2::new(left, top + 1.0),
    ];
    painter.add(Shape::closed_line(pts, Stroke::new(1.25_f32, color)));
}

/// Paints a crisp hollow geometric checkmark centered at `center` (1.5 pt stroke) for brief
/// in-place copy confirmation.
/// A 9x11 pt page with a folded corner (files in pickers and chips).
pub fn paint_file_icon(painter: &Painter, center: Pos2, color: Color32) {
    let page = Rect::from_center_size(center, Vec2::new(9.0, 11.0));
    let fold = 2.8;
    painter.add(Shape::closed_line(
        vec![
            page.left_top(),
            Pos2::new(page.right() - fold, page.top()),
            Pos2::new(page.right(), page.top() + fold),
            page.right_bottom(),
            page.left_bottom(),
        ],
        Stroke::new(1.2_f32, color),
    ));
}

pub fn paint_check_icon(painter: &Painter, center: Pos2, color: Color32) {
    let pts = vec![
        center + Vec2::new(-4.5, 0.2),
        center + Vec2::new(-1.3, 3.4),
        center + Vec2::new(4.8, -3.4),
    ];
    painter.add(Shape::line(pts, Stroke::new(1.5_f32, color)));
}

/// Direction for crisp geometric vector chevrons (`paint_chevron`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChevronDir {
    Right,
    Down,
    Left,
    Up,
}

/// Paints a crisp 3-point geometric vector chevron centered at `center`.
pub fn paint_chevron(p: &Painter, center: Pos2, dir: ChevronDir, size: f32, color: Color32) {
    let half_w = size * 0.27;
    let half_h = size * 0.44;
    let stroke = Stroke::new((size * 0.20).clamp(1.3, 1.75), color);
    let pts = match dir {
        ChevronDir::Right => vec![
            center + Vec2::new(-half_w, -half_h),
            center + Vec2::new(half_w, 0.0),
            center + Vec2::new(-half_w, half_h),
        ],
        ChevronDir::Left => vec![
            center + Vec2::new(half_w, -half_h),
            center + Vec2::new(-half_w, 0.0),
            center + Vec2::new(half_w, half_h),
        ],
        ChevronDir::Down => vec![
            center + Vec2::new(-half_h, -half_w),
            center + Vec2::new(0.0, half_w),
            center + Vec2::new(half_h, -half_w),
        ],
        ChevronDir::Up => vec![
            center + Vec2::new(-half_h, half_w),
            center + Vec2::new(0.0, -half_w),
            center + Vec2::new(half_h, half_w),
        ],
    };
    p.add(Shape::line(pts, stroke));
}

/// Frameless disclosure toggle with a leading vector chevron and label in one hitbox.
pub fn disclosure_button(
    ui: &mut Ui,
    open: bool,
    label: impl Into<RichText>,
    icon_color: Color32,
    hover_color: Color32,
) -> Response {
    let widget_text: WidgetText = label.into().into();
    let max_w = (ui.available_width() - 16.0).max(24.0);
    let galley = widget_text.into_galley(
        ui,
        Some(eframe::egui::TextWrapMode::Extend),
        max_w,
        eframe::egui::TextStyle::Button,
    );
    let icon_slot = 13.0;
    let size = Vec2::new(
        (icon_slot + galley.size().x + 4.0).min(ui.available_width().max(icon_slot + 4.0)),
        galley.size().y.max(18.0),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let dir = if open {
            ChevronDir::Down
        } else {
            ChevronDir::Right
        };
        let fg = if hovered { hover_color } else { icon_color };
        paint_chevron(
            ui.painter(),
            Pos2::new(rect.left() + 5.5, rect.center().y),
            dir,
            7.0,
            fg,
        );
        let text_pos = Pos2::new(
            rect.left() + icon_slot,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter()
            .with_clip_rect(rect)
            .galley(text_pos, galley, fg);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Paints cohesive ~21-22 px hollow geometric stroke icons matching `menu-design.png`.
pub fn paint_nav_icon(p: &Painter, c: Pos2, id: NavId, color: Color32) {
    let stroke = Stroke::new(1.65_f32, color);
    match id {
        NavId::IrGraph => {
            // A small flow graph: one node feeding two, joined by elbow edges.
            let node = Vec2::new(6.4, 5.2);
            let top = Rect::from_center_size(c + Vec2::new(0.0, -6.6), node);
            let left = Rect::from_center_size(c + Vec2::new(-6.6, 6.6), node);
            let right = Rect::from_center_size(c + Vec2::new(6.6, 6.6), node);
            for r in [top, left, right] {
                p.rect_stroke(r, CornerRadius::same(2), stroke, StrokeKind::Middle);
            }
            let bus_y = c.y;
            p.line_segment([top.center_bottom(), Pos2::new(c.x, bus_y)], stroke);
            p.add(Shape::line(
                vec![
                    left.center_top(),
                    Pos2::new(left.center().x, bus_y),
                    Pos2::new(right.center().x, bus_y),
                    right.center_top(),
                ],
                stroke,
            ));
        }
        NavId::Memory => {
            // Isometric wireframe 3D cube: outer hexagon + 3 inner Y-spokes.
            let top = c + Vec2::new(0.0, -9.8);
            let tr = c + Vec2::new(8.6, -4.9);
            let br = c + Vec2::new(8.6, 4.9);
            let bot = c + Vec2::new(0.0, 9.8);
            let bl = c + Vec2::new(-8.6, 4.9);
            let tl = c + Vec2::new(-8.6, -4.9);
            p.add(Shape::closed_line(vec![top, tr, br, bot, bl, tl], stroke));
            p.line_segment([c, tl], stroke);
            p.line_segment([c, tr], stroke);
            p.line_segment([c, bot], stroke);
        }
        NavId::Facts => {
            // 3-tier hollow database cylinder: top ellipse, vertical side walls, 2 lower arcs.
            let rx = 8.4_f32;
            let ry = 3.0_f32;
            let top_y = c.y - 6.4;
            let mid_y = c.y;
            let bot_y = c.y + 6.4;

            let top_pts: Vec<Pos2> = (0..28)
                .map(|i| {
                    let a = TAU * (i as f32 / 28.0);
                    Pos2::new(c.x + rx * a.cos(), top_y + ry * a.sin())
                })
                .collect();
            p.add(Shape::closed_line(top_pts, stroke));

            p.line_segment(
                [Pos2::new(c.x - rx, top_y), Pos2::new(c.x - rx, bot_y)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x + rx, top_y), Pos2::new(c.x + rx, bot_y)],
                stroke,
            );

            for y in [mid_y, bot_y] {
                let arc: Vec<Pos2> = (0..=16)
                    .map(|i| {
                        let a = PI * (i as f32 / 16.0);
                        Pos2::new(c.x + rx * a.cos(), y + ry * a.sin())
                    })
                    .collect();
                p.add(Shape::line(arc, stroke));
            }
        }
        NavId::Agents => {
            // A chat bubble with a four-point spark: talking to the agent.
            let body = Rect::from_min_max(c + Vec2::new(-9.5, -8.5), c + Vec2::new(9.5, 5.5));
            p.add(Shape::closed_line(
                chat_bubble_outline(body, 4.0, c.x - 5.5, c.x - 1.0, c + Vec2::new(-6.5, 9.5)),
                stroke,
            ));
            p.add(Shape::closed_line(
                spark_outline(c + Vec2::new(0.0, -1.5), 4.6, 1.2),
                Stroke::new(1.4_f32, color),
            ));
        }
        NavId::Console => {
            // Cohesive hollow terminal frame + `>` prompt chevron + `_` cursor line.
            let frame = Rect::from_center_size(c, Vec2::new(19.0, 15.0));
            p.rect_stroke(frame, CornerRadius::same(3), stroke, StrokeKind::Middle);
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-5.2, -2.8),
                    c + Vec2::new(-2.0, 0.0),
                    c + Vec2::new(-5.2, 2.8),
                ],
                stroke,
            ));
            p.line_segment([c + Vec2::new(0.6, 2.8), c + Vec2::new(5.4, 2.8)], stroke);
        }
    }
}

/// Paints a crisp hollow-stroke `panel-left` (`left_side = true`) or `panel-right`
/// (`left_side = false`) toggle icon matching the nav icon family.
/// When `expanded` is true, the controlled rail pane gets a subtle tinted fill so
/// expanded vs collapsed state reads at a glance.
pub fn panel_toggle(p: &Painter, c: Pos2, left_side: bool, expanded: bool, color: Color32) {
    let stroke = Stroke::new(1.65_f32, color);
    let frame = Rect::from_center_size(c, Vec2::new(18.0, 14.5));
    let div_x = if left_side {
        frame.left() + 5.6
    } else {
        frame.right() - 5.6
    };
    if expanded {
        let rail = if left_side {
            Rect::from_min_max(
                Pos2::new(frame.left() + 0.8, frame.top() + 0.8),
                Pos2::new(div_x, frame.bottom() - 0.8),
            )
        } else {
            Rect::from_min_max(
                Pos2::new(div_x, frame.top() + 0.8),
                Pos2::new(frame.right() - 0.8, frame.bottom() - 0.8),
            )
        };
        p.rect_filled(rail, CornerRadius::same(2), color.gamma_multiply(0.24));
    }
    p.rect_stroke(frame, CornerRadius::same(3), stroke, StrokeKind::Middle);
    p.line_segment(
        [
            Pos2::new(div_x, frame.top() + 0.5),
            Pos2::new(div_x, frame.bottom() - 0.5),
        ],
        stroke,
    );
}

pub const GEAR_TEETH: usize = 6;
pub const GEAR_ROOT_R: f32 = 5.5;
pub const GEAR_TIP_R: f32 = 7.9;
pub const GEAR_HUB_R: f32 = 2.3;
const GEAR_BASE_HALF: f32 = 13.0 * PI / 180.0;
const GEAR_TIP_HALF: f32 = 8.0 * PI / 180.0;
const GEAR_ROOT_STEPS: usize = 4;

/// Closed outline of a 6-tooth gear centered on `c`, one tooth pointing straight up.
/// Each tooth is a tapered trapezoid (13 deg half-width at the root, 8 deg at the tip)
/// with a three-point tip arc; the valleys follow the root circle. The 34 deg valleys
/// leave ~1.7 px of open space at the root under a 1.6 px stroke.
pub fn settings_gear_outline(c: Pos2) -> Vec<Pos2> {
    settings_gear_outline_scaled(c, 1.0)
}

/// [`settings_gear_outline`] with every radius multiplied by `scale`.
fn settings_gear_outline_scaled(c: Pos2, scale: f32) -> Vec<Pos2> {
    let at = |a: f32, r: f32| c + Vec2::new(a.cos(), a.sin()) * (r * scale);
    let pitch = TAU / GEAR_TEETH as f32;
    let mut pts = Vec::with_capacity(GEAR_TEETH * (7 + GEAR_ROOT_STEPS));
    for i in 0..GEAR_TEETH {
        let mid = -PI / 2.0 + pitch * i as f32;
        pts.push(at(mid - GEAR_BASE_HALF, GEAR_ROOT_R));
        pts.push(at(mid - GEAR_TIP_HALF, GEAR_TIP_R));
        pts.push(at(mid, GEAR_TIP_R));
        pts.push(at(mid + GEAR_TIP_HALF, GEAR_TIP_R));
        pts.push(at(mid + GEAR_BASE_HALF, GEAR_ROOT_R));
        let valley = pitch - 2.0 * GEAR_BASE_HALF;
        for s in 1..GEAR_ROOT_STEPS {
            let a = mid + GEAR_BASE_HALF + valley * s as f32 / GEAR_ROOT_STEPS as f32;
            pts.push(at(a, GEAR_ROOT_R));
        }
    }
    pts
}

/// Outline of a rounded `body` with a tail on its bottom edge between `tail_x0` and
/// `tail_x1` (both inside the straight part) that points to `tip`.
fn chat_bubble_outline(body: Rect, r: f32, tail_x0: f32, tail_x1: f32, tip: Pos2) -> Vec<Pos2> {
    const STEPS: usize = 6;
    let arc = |pts: &mut Vec<Pos2>, center: Pos2, from: f32| {
        for i in 0..=STEPS {
            let a = from + (PI / 2.0) * i as f32 / STEPS as f32;
            pts.push(center + Vec2::new(a.cos(), a.sin()) * r);
        }
    };
    let mut pts = Vec::with_capacity(4 * (STEPS + 1) + 3);
    // Clockwise from the top-left corner (y grows down).
    arc(&mut pts, Pos2::new(body.left() + r, body.top() + r), PI);
    arc(
        &mut pts,
        Pos2::new(body.right() - r, body.top() + r),
        -PI / 2.0,
    );
    arc(
        &mut pts,
        Pos2::new(body.right() - r, body.bottom() - r),
        0.0,
    );
    pts.push(Pos2::new(tail_x1, body.bottom()));
    pts.push(tip);
    pts.push(Pos2::new(tail_x0, body.bottom()));
    arc(
        &mut pts,
        Pos2::new(body.left() + r, body.bottom() - r),
        PI / 2.0,
    );
    pts
}

/// Outline of a four-point spark: tips at `outer` on the axes, waist at `inner` on the
/// diagonals.
fn spark_outline(c: Pos2, outer: f32, inner: f32) -> Vec<Pos2> {
    (0..8)
        .map(|i| {
            let a = -PI / 2.0 + PI / 4.0 * i as f32;
            let r = if i % 2 == 0 { outer } else { inner };
            c + Vec2::new(a.cos(), a.sin()) * r
        })
        .collect()
}

/// Paints the hollow-stroke Settings gear in the `panel_toggle` / nav icon family.
/// The center is snapped to a physical pixel center so the outline stays sharp at any
/// `pixels_per_point`.
pub fn paint_settings_gear(p: &Painter, c: Pos2, color: Color32) {
    let ppp = p.pixels_per_point();
    let c = Pos2::new(
        ((c.x * ppp).floor() + 0.5) / ppp,
        ((c.y * ppp).floor() + 0.5) / ppp,
    );
    let stroke = Stroke::new(1.6_f32, color);
    p.add(Shape::closed_line(settings_gear_outline(c), stroke));
    p.circle_stroke(c, GEAR_HUB_R, stroke);
}

/// Stroke width shared by the right-hand title-bar icons (status, Settings, dock tabs), so
/// they read as one family. Each of them fits a box of about 15 x 14 pt.
pub const TITLEBAR_ICON_STROKE: f32 = 1.4;

/// Scale of the title-bar Settings gear: 14.2 pt across the teeth, the size of its neighbours.
const TITLEBAR_GEAR_SCALE: f32 = 0.9;

/// The Settings gear sized and stroked for the title bar's right-hand icon row.
pub fn paint_titlebar_settings_gear(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(TITLEBAR_ICON_STROKE, color);
    p.add(Shape::closed_line(
        settings_gear_outline_scaled(c, TITLEBAR_GEAR_SCALE),
        stroke,
    ));
    p.circle_stroke(c, GEAR_HUB_R * TITLEBAR_GEAR_SCALE, stroke);
}

pub(crate) fn snap_center(p: &Painter, c: Pos2) -> Pos2 {
    let ppp = p.pixels_per_point();
    Pos2::new(
        ((c.x * ppp).floor() + 0.5) / ppp,
        ((c.y * ppp).floor() + 0.5) / ppp,
    )
}

/// Sandbox: a hollow shield (12x14 pt), drawn in the title-bar icon family.
pub fn paint_shield(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(TITLEBAR_ICON_STROKE, color);
    // Right half from the top center down to the point, mirrored for the left half.
    let half = [
        (0.0, -7.0),
        (3.1, -5.9),
        (6.0, -5.2),
        (6.0, -0.7),
        (5.3, 2.1),
        (3.4, 4.6),
        (0.0, 7.0),
    ];
    let mut pts: Vec<Pos2> = half.iter().map(|&(x, y)| c + Vec2::new(x, y)).collect();
    pts.extend(
        half.iter()
            .rev()
            .skip(1)
            .take(half.len() - 2)
            .map(|&(x, y)| c + Vec2::new(-x, y)),
    );
    p.add(Shape::closed_line(pts, stroke));
}

/// Surface connection: two stacked server units with a status light each (15x13 pt).
pub fn paint_surface_icon(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(TITLEBAR_ICON_STROKE, color);
    for dy in [-3.4_f32, 3.4] {
        let unit = Rect::from_center_size(c + Vec2::new(0.0, dy), Vec2::new(15.0, 5.6));
        p.rect_stroke(unit, CornerRadius::same(2), stroke, StrokeKind::Middle);
        p.circle_filled(Pos2::new(unit.left() + 3.4, unit.center().y), 1.0, color);
        p.line_segment(
            [
                Pos2::new(unit.right() - 6.0, unit.center().y),
                Pos2::new(unit.right() - 3.2, unit.center().y),
            ],
            stroke,
        );
    }
}

/// Chat Send: vertical shaft with a V head pointing up (14x14 box).
pub fn paint_send_arrow(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.65_f32, color);
    p.line_segment([c + Vec2::new(0.0, 4.5), c + Vec2::new(0.0, -4.5)], stroke);
    p.add(Shape::line(
        vec![
            c + Vec2::new(-4.0, -0.5),
            c + Vec2::new(0.0, -4.5),
            c + Vec2::new(4.0, -0.5),
        ],
        stroke,
    ));
}

/// Chat Stop: filled 9x9 rounded square.
#[cfg(test)]
pub fn paint_stop_square(p: &Painter, c: Pos2, color: Color32) {
    paint_stop_square_sized(p, c, 9.0, color);
}

/// Filled stop square with a `side` pt edge and 2 pt corners.
pub fn paint_stop_square_sized(p: &Painter, c: Pos2, side: f32, color: Color32) {
    let c = snap_center(p, c);
    p.rect_filled(
        Rect::from_center_size(c, Vec2::splat(side)),
        CornerRadius::same(2),
        color,
    );
}

/// Chat Queue: three left-aligned bars and a small down-right enter arrow.
pub fn paint_queue_icon(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.5_f32, color);
    for (dy, len) in [(-3.5, 9.0), (0.0, 6.0), (3.5, 4.0)] {
        p.line_segment(
            [c + Vec2::new(-5.0, dy), c + Vec2::new(-5.0 + len, dy)],
            stroke,
        );
    }
    p.add(Shape::line(
        vec![
            c + Vec2::new(4.5, -1.0),
            c + Vec2::new(4.5, 3.0),
            c + Vec2::new(1.5, 3.0),
        ],
        stroke,
    ));
    p.add(Shape::line(
        vec![
            c + Vec2::new(2.8, 1.7),
            c + Vec2::new(1.5, 3.0),
            c + Vec2::new(2.8, 4.3),
        ],
        stroke,
    ));
}

/// Git branch: a trunk with two commits and a branch curving off to a third.
pub fn paint_git_branch(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.3_f32, color);
    let trunk_x = c.x - 3.0;
    let top = Pos2::new(trunk_x, c.y - 4.5);
    let bottom = Pos2::new(trunk_x, c.y + 4.5);
    let tip = Pos2::new(c.x + 3.5, c.y - 2.5);
    p.line_segment(
        [top + Vec2::new(0.0, 1.8), bottom - Vec2::new(0.0, 1.8)],
        stroke,
    );
    p.circle_stroke(top, 1.7, stroke);
    p.circle_stroke(bottom, 1.7, stroke);
    p.circle_stroke(tip, 1.7, stroke);
    let start = tip + Vec2::new(0.0, 1.8);
    let end = Pos2::new(trunk_x, c.y + 1.8);
    let ctrl = Pos2::new(tip.x, end.y);
    let pts: Vec<Pos2> = (0..=8)
        .map(|i| {
            let u = i as f32 / 8.0;
            let a = start.lerp(ctrl, u);
            let b = ctrl.lerp(end, u);
            a.lerp(b, u)
        })
        .collect();
    p.add(Shape::line(pts, stroke));
}

/// Titlebar app menu: two 13 pt bars over a shorter 8 pt one, left-aligned, 4 pt apart,
/// with rounded ends.
pub fn paint_menu(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let (thick, left) = (1.5_f32, c.x - 6.5);
    for (dy, len) in [(-4.0_f32, 13.0_f32), (0.0, 13.0), (4.0, 8.0)] {
        let bar = Rect::from_min_size(
            Pos2::new(left, c.y + dy - thick * 0.5),
            Vec2::new(len, thick),
        );
        p.rect_filled(bar, CornerRadius::same(1), color);
    }
}

/// Plus (New / attach): snapped orthogonal cross.
pub fn paint_plus(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.6_f32, color);
    p.line_segment([c + Vec2::new(-4.5, 0.0), c + Vec2::new(4.5, 0.0)], stroke);
    p.line_segment([c + Vec2::new(0.0, -4.5), c + Vec2::new(0.0, 4.5)], stroke);
}

/// Copy / Export: two offset hollow rects, the front one knocked out to `fill`.
pub fn paint_copy_icon(p: &Painter, c: Pos2, color: Color32, fill: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.4_f32, color);
    let size = Vec2::new(7.5, 8.5);
    let back = Rect::from_center_size(c + Vec2::new(1.5, -1.5), size);
    let front = Rect::from_center_size(c + Vec2::new(-1.5, 1.5), size);
    p.rect_stroke(back, CornerRadius::same(1), stroke, StrokeKind::Middle);
    p.rect(
        front,
        CornerRadius::same(1),
        fill,
        stroke,
        StrokeKind::Middle,
    );
}

/// Jump to latest: shaft with a downward chevron.
pub fn paint_scroll_down(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    let stroke = Stroke::new(1.5_f32, color);
    p.line_segment([c + Vec2::new(0.0, -3.5), c + Vec2::new(0.0, 3.5)], stroke);
    p.add(Shape::line(
        vec![
            c + Vec2::new(-3.5, 0.5),
            c + Vec2::new(0.0, 3.5),
            c + Vec2::new(3.5, 0.5),
        ],
        stroke,
    ));
}

/// Number of segments in a full `paint_context_ring` sweep.
pub const RING_SEGMENTS: usize = 24;

/// Points of the round-budget arc: clockwise from 12 o'clock, `ratio` of a full turn.
pub fn context_ring_arc(c: Pos2, r: f32, ratio: f32) -> Vec<Pos2> {
    let ratio = ratio.clamp(0.0, 1.0);
    let steps = ((RING_SEGMENTS as f32 * ratio).ceil() as usize).max(1);
    (0..=steps)
        .map(|i| {
            let a = -PI / 2.0 + TAU * ratio * i as f32 / steps as f32;
            c + Vec2::new(a.cos(), a.sin()) * r
        })
        .collect()
}

/// Round-budget ring: muted full track plus a foreground arc for `ratio` (0..=1).
pub fn paint_context_ring(p: &Painter, c: Pos2, ratio: f32, track: Color32, color: Color32) {
    let c = snap_center(p, c);
    p.circle_stroke(c, 6.0, Stroke::new(2.0_f32, track));
    if ratio > 0.0 {
        p.add(Shape::line(
            context_ring_arc(c, 6.0, ratio),
            Stroke::new(2.0_f32, color),
        ));
    }
}

/// Paints a crisp geometric magnifying-glass icon centered inside a ~14 px box.
pub fn paint_search_icon(p: &Painter, c: Pos2, radius: f32, color: Color32) {
    let lens_c = c + Vec2::new(-radius * 0.24, -radius * 0.24);
    p.circle_stroke(lens_c, radius, Stroke::new(1.4_f32, color));
    let dir = Vec2::splat(std::f32::consts::FRAC_1_SQRT_2);
    let handle_start = lens_c + dir * radius;
    let handle_end = lens_c + dir * (radius + 3.4);
    p.line_segment([handle_start, handle_end], Stroke::new(1.5_f32, color));
}

/// Paints a crisp geometric clear (`x`) glyph centered at `c`.
pub fn paint_clear_x_icon(p: &Painter, c: Pos2, half: f32, color: Color32) {
    let stroke = Stroke::new(1.4_f32, color);
    p.line_segment(
        [c + Vec2::new(-half, -half), c + Vec2::new(half, half)],
        stroke,
    );
    p.line_segment(
        [c + Vec2::new(half, -half), c + Vec2::new(-half, half)],
        stroke,
    );
}

/// Minus (zoom out): snapped horizontal bar, the companion of [`paint_plus`].
pub fn paint_minus(p: &Painter, c: Pos2, color: Color32) {
    let c = snap_center(p, c);
    p.line_segment(
        [c + Vec2::new(-4.5, 0.0), c + Vec2::new(4.5, 0.0)],
        Stroke::new(1.6_f32, color),
    );
}

/// Padlock (10x12 pt): a body with a shackle; an open lock swings the shackle's right leg up.
pub fn paint_lock(p: &Painter, c: Pos2, locked: bool, color: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    let body = Rect::from_center_size(c + Vec2::new(0.0, 2.0), Vec2::new(9.0, 6.5));
    p.rect_stroke(body, CornerRadius::same(1), stroke, StrokeKind::Inside);
    let (l, r) = (body.left() + 2.0, body.right() - 2.0);
    let top = body.top() - 4.0;
    let lift = if locked { 0.0 } else { 2.5 };
    let mut pts = vec![Pos2::new(l, body.top())];
    for i in 0..=8 {
        let a = PI + PI * i as f32 / 8.0;
        let rx = (r - l) * 0.5;
        pts.push(Pos2::new(
            (l + r) * 0.5 + rx * a.cos(),
            top + 1.0 - lift + rx.min(3.0) * a.sin(),
        ));
    }
    pts.push(Pos2::new(r, body.top() - lift));
    p.add(Shape::line(pts, stroke));
}

/// Fit to view: four corner brackets around `c` (10x10 pt).
pub fn paint_fit(p: &Painter, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.4_f32, color);
    let (h, a) = (5.0, 2.5);
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        let corner = c + Vec2::new(sx * h, sy * h);
        p.add(Shape::line(
            vec![
                corner - Vec2::new(0.0, sy * a),
                corner,
                corner - Vec2::new(sx * a, 0.0),
            ],
            stroke,
        ));
    }
}

/// Info: a hollow circle holding a dot and a stem, sized by `diameter`.
pub fn paint_info(p: &Painter, c: Pos2, diameter: f32, color: Color32) {
    let r = diameter * 0.5;
    p.circle_stroke(c, r - 0.7, Stroke::new(1.2_f32, color));
    p.circle_filled(c + Vec2::new(0.0, -r * 0.42), (r * 0.13).max(0.8), color);
    p.line_segment(
        [c + Vec2::new(0.0, -r * 0.1), c + Vec2::new(0.0, r * 0.48)],
        Stroke::new((r * 0.2).max(1.2), color),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, epaint::PathShape, LayerId};

    #[test]
    fn settings_gear_outline_is_a_symmetric_six_tooth_ring() {
        let c = Pos2::new(100.0, 50.0);
        let pts = settings_gear_outline(c);
        assert_eq!(pts.len(), GEAR_TEETH * (5 + GEAR_ROOT_STEPS - 1));

        let radii: Vec<f32> = pts.iter().map(|p| (*p - c).length()).collect();
        for r in &radii {
            assert!(
                (r - GEAR_ROOT_R).abs() < 1e-3 || (r - GEAR_TIP_R).abs() < 1e-3,
                "every vertex sits on the root or tip circle, got {r}"
            );
        }
        let tips = radii
            .iter()
            .filter(|r| (*r - GEAR_TIP_R).abs() < 1e-3)
            .count();
        assert_eq!(tips, GEAR_TEETH * 3);

        let top = pts[2];
        assert!(
            (top.x - c.x).abs() < 1e-3 && top.y < c.y,
            "tooth 0 points up: {top:?}"
        );
        for p in &pts {
            let mirrored = Pos2::new(2.0 * c.x - p.x, p.y);
            assert!(
                pts.iter().any(|q| (*q - mirrored).length() < 1e-3),
                "outline is mirror-symmetric about the vertical axis"
            );
        }

        let root_gap = (TAU / GEAR_TEETH as f32 - 2.0 * GEAR_BASE_HALF) * GEAR_ROOT_R;
        assert!(
            root_gap - 1.6 > 1.5,
            "valleys stay open under the stroke: {root_gap}"
        );
    }

    const _: () = assert!(
        GEAR_ROOT_R - GEAR_HUB_R - 1.6 >= 1.5,
        "hub ring clear of the outline"
    );
    const _: () = assert!(
        2.0 * GEAR_TIP_R + 1.6 <= crate::theme::TOOL_BTN - 10.0,
        "fits the button"
    );

    #[test]
    fn settings_gear_paints_hollow_strokes_snapped_to_pixel_centers() {
        for ppp in [1.0_f32, 1.5, 2.0] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                viewports: std::iter::once((
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        native_pixels_per_point: Some(ppp),
                        ..Default::default()
                    },
                ))
                .collect(),
                ..Default::default()
            };
            let color = Color32::from_rgb(1, 2, 3);
            let out = ctx.run(input, |ctx| {
                let p = ctx.layer_painter(LayerId::background());
                paint_settings_gear(&p, Pos2::new(40.3, 20.7), color);
            });
            let shapes: Vec<Shape> = out.shapes.into_iter().map(|s| s.shape).collect();
            assert_eq!(shapes.len(), 2, "outline + hub ring at ppp {ppp}");
            let Shape::Path(PathShape {
                points,
                closed,
                fill,
                stroke,
            }) = &shapes[0]
            else {
                panic!("first shape is the gear outline path");
            };
            assert!(*closed);
            assert_eq!(
                *fill,
                Color32::TRANSPARENT,
                "gear is hollow, not a filled blob"
            );
            assert!((1.5..=1.65).contains(&stroke.width));
            assert_eq!(points.len(), GEAR_TEETH * (5 + GEAR_ROOT_STEPS - 1));
            let Shape::Circle(hub) = &shapes[1] else {
                panic!("second shape is the hub ring");
            };
            assert_eq!(hub.fill, Color32::TRANSPARENT);
            for v in [hub.center.x, hub.center.y] {
                let frac = (v * ppp).fract();
                assert!(
                    (frac - 0.5).abs() < 1e-3,
                    "center {v} snapped to pixel center at ppp {ppp}"
                );
            }
        }
    }

    #[test]
    fn paint_chevron_draws_three_point_strokes_in_all_directions() {
        use eframe::egui::{CentralPanel, Context, RawInput};
        let ctx = Context::default();
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(64.0))),
            ..Default::default()
        };
        let mut out = ctx.run(raw, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let p = ui.painter();
                for (i, dir) in [
                    ChevronDir::Right,
                    ChevronDir::Down,
                    ChevronDir::Left,
                    ChevronDir::Up,
                ]
                .into_iter()
                .enumerate()
                {
                    paint_chevron(
                        p,
                        Pos2::new(16.0 + i as f32 * 10.0, 20.0),
                        dir,
                        7.0,
                        Color32::WHITE,
                    );
                }
            });
        });
        let strokes: Vec<_> = out
            .shapes
            .drain(..)
            .filter_map(|cs| match cs.shape {
                Shape::Path(path) if !path.closed && path.points.len() == 3 => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(strokes.len(), 4, "expected 4 three-point chevron paths");
        // Right points right (middle x > endpoints x), Down points down (middle y > endpoints y),
        // Left points left (middle x < endpoints x), Up points up (middle y < endpoints y).
        assert!(strokes[0].points[1].x > strokes[0].points[0].x);
        assert!(strokes[1].points[1].y > strokes[1].points[0].y);
        assert!(strokes[2].points[1].x < strokes[2].points[0].x);
        assert!(strokes[3].points[1].y < strokes[3].points[0].y);
    }

    #[test]
    fn context_ring_arc_sweeps_clockwise_from_twelve_oclock() {
        let c = Pos2::new(50.0, 50.0);
        let quarter = context_ring_arc(c, 6.0, 0.25);
        let first = quarter[0];
        let last = *quarter.last().unwrap();
        assert!((first - Pos2::new(50.0, 44.0)).length() < 1e-3, "{first:?}");
        assert!((last - Pos2::new(56.0, 50.0)).length() < 1e-3, "{last:?}");
        assert_eq!(context_ring_arc(c, 6.0, 1.0).len(), RING_SEGMENTS + 1);
        assert_eq!(context_ring_arc(c, 6.0, 3.0).len(), RING_SEGMENTS + 1);
        for pt in context_ring_arc(c, 6.0, 0.6) {
            assert!(((pt - c).length() - 6.0).abs() < 1e-3);
        }
    }

    #[test]
    fn chat_painters_stay_inside_their_14px_box() {
        use eframe::egui::{Context, LayerId, RawInput};
        let ctx = Context::default();
        let c = Pos2::new(40.0, 40.0);
        let out = ctx.run(RawInput::default(), |ctx| {
            let p = ctx.layer_painter(LayerId::background());
            paint_send_arrow(&p, c, Color32::WHITE);
            paint_stop_square(&p, c, Color32::WHITE);
            paint_queue_icon(&p, c, Color32::WHITE);
            paint_plus(&p, c, Color32::WHITE);
            paint_copy_icon(&p, c, Color32::WHITE, Color32::BLACK);
            paint_scroll_down(&p, c, Color32::WHITE);
            paint_context_ring(&p, c, 0.5, Color32::GRAY, Color32::WHITE);
            paint_search_icon(&p, c, 4.0, Color32::WHITE);
            paint_clear_x_icon(&p, c, 3.2, Color32::WHITE);
        });
        let bounds = Rect::from_center_size(c, Vec2::splat(16.0));
        assert!(out.shapes.len() >= 14);
        for s in out.shapes {
            let r = s.shape.visual_bounding_rect();
            assert!(bounds.contains_rect(r), "{r:?} escapes {bounds:?}");
        }
    }
}
