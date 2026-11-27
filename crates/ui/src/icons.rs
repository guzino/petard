// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Glyphs that render with egui's default fonts + material-icons fallback.
//! Avoid emoji / geometric Unicode that becomes tofu without a color font.

use eframe::egui::{self, Color32, Pos2, RichText, Sense, Ui, Vec2};
use egui_material_icons::icons::{
    ICON_CHECK, ICON_CHEVRON_LEFT, ICON_CHEVRON_RIGHT, ICON_CLOSE, ICON_DATABASE,
    ICON_FAST_FORWARD, ICON_HUB, ICON_OPEN_IN_FULL, ICON_PAUSE, ICON_PLAY_ARROW, ICON_REFRESH,
    ICON_SETTINGS, ICON_SKIP_NEXT, ICON_SKIP_PREVIOUS, ICON_SMART_TOY, ICON_STOP, ICON_TERMINAL,
    ICON_VIEW_IN_AR,
};

use crate::NavId;

pub const NAV: &[(NavId, &str, &str)] = &[
    (NavId::IrGraph, ICON_HUB, "IR Graph"),
    (NavId::Memory, ICON_VIEW_IN_AR, "Memory"),
    (NavId::Facts, ICON_DATABASE, "Facts"),
    (NavId::Agents, ICON_SMART_TOY, "Agents"),
    (NavId::Console, ICON_TERMINAL, "Console"),
];

pub const SETTINGS: &str = ICON_SETTINGS;
pub const CHEVRON_LEFT: &str = ICON_CHEVRON_LEFT;
pub const CHEVRON_RIGHT: &str = ICON_CHEVRON_RIGHT;
pub const APPROVE: &str = ICON_CHECK;
pub const REJECT: &str = ICON_CLOSE;
pub const STOP: &str = ICON_STOP;
pub const EXPAND: &str = ICON_OPEN_IN_FULL;

pub const TRANSPORT: &[(&str, &str)] = &[
    (ICON_REFRESH, "Reset (stub)"),
    (ICON_PAUSE, "Pause (stub)"),
    (ICON_PLAY_ARROW, "Play (stub)"),
    (ICON_SKIP_PREVIOUS, "Step back (stub)"),
    (ICON_SKIP_NEXT, "Step forward (stub)"),
    (ICON_FAST_FORWARD, "Fast forward (stub)"),
];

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

pub fn paint_nav_glyph(ui: &mut Ui, center: Pos2, icon: &str, color: Color32) {
    ui.painter().text(
        center,
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::proportional(20.0),
        color,
    );
}
