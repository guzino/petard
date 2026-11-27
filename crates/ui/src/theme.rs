// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Design tokens from the Petard IDE mockup (dark + purple/cyan).

use crate::NavId;
use eframe::egui::{self, Color32, Visuals};

#[derive(Clone, Copy)]
pub struct Tokens {
    pub bg_deep: Color32,
    pub bg_panel: Color32,
    pub bg_elevated: Color32,
    pub border: Color32,
    pub purple: Color32,
    pub purple_deep: Color32,
    pub cyan: Color32,
    pub ink: Color32,
    pub muted: Color32,
    pub ok: Color32,
    pub danger: Color32,
}

impl Default for Tokens {
    fn default() -> Self {
        Self {
            bg_deep: Color32::from_rgb(0x0B, 0x0D, 0x11),
            bg_panel: Color32::from_rgb(0x12, 0x15, 0x1C),
            bg_elevated: Color32::from_rgb(0x1A, 0x1E, 0x28),
            border: Color32::from_rgb(0x2A, 0x31, 0x40),
            purple: Color32::from_rgb(0x7C, 0x5C, 0xFF),
            purple_deep: Color32::from_rgb(0x5B, 0x3F, 0xD9),
            cyan: Color32::from_rgb(0x2E, 0xE6, 0xD6),
            ink: Color32::from_rgb(0xE8, 0xEC, 0xF4),
            muted: Color32::from_rgb(0x8B, 0x95, 0xA8),
            ok: Color32::from_rgb(0x3D, 0xDC, 0x97),
            danger: Color32::from_rgb(0xE8, 0x5D, 0x5D),
        }
    }
}

pub const NAV: &[(NavId, &str, &str)] = &[
    (NavId::IrGraph, "◈", "IR Graph"),
    (NavId::Memory, "▦", "Memory"),
    (NavId::Facts, "▤", "Facts"),
    (NavId::Agents, "◎", "Agents"),
];

pub fn apply(ctx: &egui::Context, t: &Tokens) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = t.bg_deep;
    visuals.panel_fill = t.bg_panel;
    visuals.override_text_color = Some(t.ink);
    visuals.widgets.noninteractive.bg_fill = t.bg_elevated;
    visuals.widgets.inactive.bg_fill = t.bg_elevated;
    visuals.widgets.hovered.bg_fill = t.bg_elevated;
    visuals.widgets.active.bg_fill = t.purple_deep;
    visuals.selection.bg_fill = t.purple.gamma_multiply(0.45);
    visuals.hyperlink_color = t.cyan;
    visuals.extreme_bg_color = t.bg_deep;
    visuals.faint_bg_color = t.bg_elevated;
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(0);
    ctx.set_style(style);
}
