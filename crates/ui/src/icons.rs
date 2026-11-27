// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Crisp geometric vector icons (egui Painter) for sidebar navigation and titlebar chrome,
//! plus Material Symbols helpers used in Review and Console headers.

use eframe::egui::{Color32, CornerRadius, Painter, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind, Ui, Vec2};
use egui_material_icons::icons::{
    ICON_CHECK, ICON_CHEVRON_LEFT, ICON_CHEVRON_RIGHT, ICON_CLOSE, ICON_GPP_BAD, ICON_GPP_MAYBE,
    ICON_INFO, ICON_KEYBOARD, ICON_LAN, ICON_OPEN_IN_FULL, ICON_PALETTE, ICON_SHIELD,
    ICON_SHIELD_LOCK, ICON_TUNE, ICON_VIEW_SIDEBAR,
};
use std::f32::consts::{PI, TAU};

use crate::NavId;

pub const NAV: &[(NavId, &str)] = &[
    (NavId::IrGraph, "IR Graph"),
    (NavId::Memory, "Memory"),
    (NavId::Facts, "Facts"),
    (NavId::Agents, "Agents"),
    (NavId::Console, "Console"),
];

pub const CHEVRON_LEFT: &str = ICON_CHEVRON_LEFT;
pub const CHEVRON_RIGHT: &str = ICON_CHEVRON_RIGHT;
pub const SHIELD_LOCK: &str = ICON_SHIELD_LOCK;
pub const GPP_MAYBE: &str = ICON_GPP_MAYBE;
pub const GPP_BAD: &str = ICON_GPP_BAD;
pub const SHIELD: &str = ICON_SHIELD;
pub const LAN: &str = ICON_LAN;
pub const TUNE: &str = ICON_TUNE;
pub const PALETTE: &str = ICON_PALETTE;
pub const VIEW_SIDEBAR: &str = ICON_VIEW_SIDEBAR;
pub const KEYBOARD: &str = ICON_KEYBOARD;
pub const INFO: &str = ICON_INFO;
pub const APPROVE: &str = ICON_CHECK;
pub const REJECT: &str = ICON_CLOSE;
pub const EXPAND: &str = ICON_OPEN_IN_FULL;

pub fn glyph(icon: &str, size: f32, color: Color32) -> RichText {
    RichText::new(icon).size(size).color(color)
}

/// Solid status indicator (mockup chrome uses filled dots, not emoji bullets).
pub fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().circle_filled(rect.center(), 3.5, color);
    }
}

/// Paints cohesive ~21-22 px hollow geometric stroke icons matching `menu-design.png`.
pub fn paint_nav_icon(p: &Painter, c: Pos2, id: NavId, color: Color32) {
    let stroke = Stroke::new(1.65_f32, color);
    match id {
        NavId::IrGraph => {
            // 4-node network: hollow center node + 4 diagonal spokes to 4 hollow outer nodes.
            let r_center = 3.2_f32;
            let r_outer = 2.45_f32;
            p.circle_stroke(c, r_center, stroke);
            for (dx, dy) in [(-7.2_f32, -6.8_f32), (7.2, -6.8), (-7.2, 6.8), (7.2, 6.8)] {
                let outer = c + Vec2::new(dx, dy);
                let dir = Vec2::new(dx, dy).normalized();
                p.line_segment([c + dir * r_center, outer - dir * r_outer], stroke);
                p.circle_stroke(outer, r_outer, stroke);
            }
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
            // Friendly hollow robot head: antenna + rounded head + ear nubs + eyes + mouth.
            let head = Rect::from_center_size(c + Vec2::new(0.0, 2.2), Vec2::new(16.4, 12.6));
            p.rect_stroke(head, CornerRadius::same(4), stroke, StrokeKind::Middle);

            // Top antenna stem and tip dot.
            let ant_base = Pos2::new(c.x, head.top());
            let ant_top = Pos2::new(c.x, head.top() - 3.6);
            p.line_segment([ant_base, ant_top], stroke);
            p.circle_filled(ant_top - Vec2::new(0.0, 1.3), 1.65, color);

            // Side ear nubs.
            let ear_y = head.center().y;
            p.line_segment(
                [
                    Pos2::new(head.left() - 2.0, ear_y - 2.3),
                    Pos2::new(head.left() - 2.0, ear_y + 2.3),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(head.right() + 2.0, ear_y - 2.3),
                    Pos2::new(head.right() + 2.0, ear_y + 2.3),
                ],
                stroke,
            );

            // Eyes and mouth.
            p.circle_filled(c + Vec2::new(-3.4, 1.2), 1.45, color);
            p.circle_filled(c + Vec2::new(3.4, 1.2), 1.45, color);
            p.line_segment(
                [c + Vec2::new(-2.6, 5.1), c + Vec2::new(2.6, 5.1)],
                Stroke::new(1.55_f32, color),
            );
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
            p.line_segment(
                [c + Vec2::new(0.6, 2.8), c + Vec2::new(5.4, 2.8)],
                stroke,
            );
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

/// Paints a minimal crisp Settings gear icon for the titlebar right-side controls.
pub fn paint_settings_gear(p: &Painter, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.5_f32, color);
    p.circle_stroke(c, 2.6, stroke);
    p.circle_stroke(c, 5.4, stroke);
    for i in 0..8 {
        let a = TAU * (i as f32 / 8.0);
        let dir = Vec2::new(a.cos(), a.sin());
        p.line_segment([c + dir * 5.4, c + dir * 7.6], Stroke::new(1.9_f32, color));
    }
}
