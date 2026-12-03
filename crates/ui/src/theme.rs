// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Design tokens for Petard (flat dark + purple/cyan neon chrome).

use eframe::egui::{self, style::ScrollStyle, Color32, Visuals};

/// Shared dark-neon scrollbar tokens applied both to egui `ScrollArea`s (`style.spacing.scroll`)
/// and to custom-painted scrollbars (e.g. Split diff synced horizontal bar).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarTokens {
    pub track: Color32,
    pub handle_idle: Color32,
    pub handle_hover: Color32,
    pub handle_active: Color32,
    pub bar_width: f32,
    pub floating_width: f32,
    pub handle_min_length: f32,
}

/// Titlebar and window-frame spacing tokens (points).
pub const TITLEBAR_H: f32 = 40.0;
pub const CAPTION_BTN_W: f32 = 46.0;
pub const TOOL_BTN: f32 = 28.0;
pub const ZONE_GAP: f32 = 12.0;
pub const ITEM_GAP: f32 = 8.0;
pub const MIN_DRAG_GAP: f32 = 48.0;

#[derive(Clone, Copy)]
pub struct Tokens {
    pub bg_deep: Color32,
    pub bg_island: Color32,
    pub window_rim: Color32,
    #[allow(dead_code)]
    pub bg_chrome: Color32,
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
    /// Accent reserved for step / press chrome (amber).
    pub amber: Color32,
    pub caption_hover: Color32,
    pub caption_pressed: Color32,
    pub close_hover: Color32,
    pub close_pressed: Color32,
    pub scrollbar: ScrollbarTokens,
}

impl Default for Tokens {
    fn default() -> Self {
        let bg_deep = Color32::from_rgb(0x09, 0x09, 0x0C);
        let bg_panel = Color32::from_rgb(0x12, 0x15, 0x1C);
        let border = Color32::from_rgb(0x2A, 0x31, 0x40);
        let purple_deep = Color32::from_rgb(0x5B, 0x3F, 0xD9);
        Self {
            bg_deep,
            bg_island: bg_deep,
            window_rim: Color32::from_rgba_unmultiplied(255, 255, 255, 10),
            bg_chrome: Color32::from_rgb(0x0E, 0x11, 0x17),
            bg_panel,
            bg_elevated: Color32::from_rgb(0x1A, 0x1E, 0x28),
            border,
            purple: Color32::from_rgb(0x7C, 0x5C, 0xFF),
            purple_deep,
            cyan: Color32::from_rgb(0x2E, 0xE6, 0xD6),
            ink: Color32::from_rgb(0xE8, 0xEC, 0xF4),
            muted: Color32::from_rgb(0x8B, 0x95, 0xA8),
            ok: Color32::from_rgb(0x3D, 0xDC, 0x97),
            danger: Color32::from_rgb(0xE8, 0x5D, 0x5D),
            amber: Color32::from_rgb(0xF0, 0xB4, 0x29),
            caption_hover: Color32::from_rgb(0x1A, 0x1E, 0x28),
            caption_pressed: Color32::from_rgb(0x23, 0x28, 0x36),
            close_hover: Color32::from_rgb(0xC4, 0x2B, 0x1C),
            close_pressed: Color32::from_rgb(0xB3, 0x27, 0x1A),
            scrollbar: ScrollbarTokens {
                track: bg_panel,
                handle_idle: border,
                handle_hover: Color32::from_rgb(0x52, 0x40, 0x9C),
                handle_active: purple_deep,
                bar_width: 6.0,
                floating_width: 4.0,
                handle_min_length: 24.0,
            },
        }
    }
}

pub fn apply(ctx: &egui::Context, t: &Tokens) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = t.bg_deep;
    visuals.panel_fill = t.bg_panel;
    visuals.override_text_color = Some(t.ink);
    visuals.widgets.noninteractive.bg_fill = t.bg_elevated;
    // With `scroll.foreground_color = false`, egui 0.31 paints every ScrollArea handle from
    // `widgets.{inactive,hovered,active}.bg_fill` and track from `extreme_bg_color`.
    visuals.widgets.inactive.bg_fill = t.scrollbar.handle_idle;
    visuals.widgets.hovered.bg_fill = t.scrollbar.handle_hover;
    visuals.widgets.active.bg_fill = t.scrollbar.handle_active;
    visuals.selection.bg_fill = t.purple.gamma_multiply(0.45);
    visuals.hyperlink_color = t.cyan;
    visuals.extreme_bg_color = t.scrollbar.track;
    visuals.faint_bg_color = t.bg_elevated;
    // Any raw egui button / combo / text field left in the app wears the chat control language
    // (`weak_bg_fill` + `bg_stroke` drive buttons; `bg_fill` stays on scrollbar handles).
    {
        use crate::chat::palette as p;
        use crate::shell::{ACCENT_FOCUS, CONTROL_BORDER, CONTROL_BORDER_HOVER, CONTROL_RADIUS};
        let r = egui::CornerRadius::same(CONTROL_RADIUS);
        let w = &mut visuals.widgets;
        for (wv, fill, border, ink) in [
            (
                &mut w.inactive,
                p::SURFACE_2,
                CONTROL_BORDER,
                p::TEXT_PRIMARY,
            ),
            (
                &mut w.hovered,
                p::SURFACE_3,
                CONTROL_BORDER_HOVER,
                p::TEXT_HEADING,
            ),
            (&mut w.active, p::BTN_HOVER, ACCENT_FOCUS, p::TEXT_HEADING),
            (&mut w.open, p::SURFACE_3, ACCENT_FOCUS, p::TEXT_HEADING),
        ] {
            wv.weak_bg_fill = fill;
            wv.bg_stroke = egui::Stroke::new(1.0_f32, border);
            wv.fg_stroke = egui::Stroke::new(1.0_f32, ink);
            wv.corner_radius = r;
            wv.expansion = 0.0;
        }
        w.noninteractive.corner_radius = r;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, p::VIOLET_TEXT);
        visuals.menu_corner_radius = egui::CornerRadius::same(8);
    }
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    // Raw buttons / combos land on the shared 27 pt control height.
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = crate::shell::CONTROL_HEIGHT;
    style.spacing.window_margin = egui::Margin::same(0);
    style.spacing.scroll = ScrollStyle {
        floating: true,
        bar_width: t.scrollbar.bar_width,
        handle_min_length: t.scrollbar.handle_min_length,
        bar_inner_margin: 2.0,
        bar_outer_margin: 2.0,
        floating_width: t.scrollbar.floating_width,
        floating_allocated_width: 0.0,
        foreground_color: false,
        dormant_background_opacity: 0.0,
        active_background_opacity: 0.45,
        interact_background_opacity: 0.80,
        dormant_handle_opacity: 0.65,
        active_handle_opacity: 0.90,
        interact_handle_opacity: 1.0,
    };
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollbar_theme_tokens_override_egui_light_grey_defaults() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        apply(&ctx, &t);

        let style = ctx.style();
        assert!(
            !style.spacing.scroll.foreground_color,
            "ScrollArea handles must use themed bg_fill instead of default light-grey fg_stroke"
        );
        assert!((style.spacing.scroll.bar_width - t.scrollbar.bar_width).abs() < 1e-4);
        assert!(
            (style.spacing.scroll.handle_min_length - t.scrollbar.handle_min_length).abs() < 1e-4
        );
        assert_eq!(
            style.visuals.widgets.inactive.bg_fill,
            t.scrollbar.handle_idle
        );
        assert_eq!(
            style.visuals.widgets.hovered.bg_fill,
            t.scrollbar.handle_hover
        );
        assert_eq!(
            style.visuals.widgets.active.bg_fill,
            t.scrollbar.handle_active
        );
        assert_eq!(style.visuals.extreme_bg_color, t.scrollbar.track);
        // Ensure the idle handle is dark slate, never egui's default (180,180,180) light grey.
        assert!(t.scrollbar.handle_idle.r() < 80);
        assert!(t.scrollbar.handle_idle.g() < 80);
        assert!(t.scrollbar.handle_idle.b() < 90);
    }
}

/// Font name of the symbol fallback added to the proportional family.
const SYMBOL_FALLBACK_FONT: &str = "petard-symbol-fallback";

/// Let proportional text (chat, labels) draw arrows and other symbols.
///
/// egui's proportional chain (Ubuntu-Light, then the emoji fonts) has no Arrows block,
/// so model replies with `→` or `⇒` painted empty boxes (#306). The bundled monospace
/// font, Hack, has them: it joins the proportional chain as the last fallback, so it
/// only draws glyphs the other fonts lack.
pub fn install_symbol_fallback(ctx: &egui::Context) {
    let defs = egui::FontDefinitions::default();
    let Some(hack) = defs.font_data.get("Hack") else {
        return;
    };
    ctx.add_font(egui::epaint::text::FontInsert::new(
        SYMBOL_FALLBACK_FONT,
        (**hack).clone(),
        vec![egui::epaint::text::InsertFontFamily {
            family: egui::FontFamily::Proportional,
            priority: egui::epaint::text::FontPriority::Lowest,
        }],
    ));
}

#[cfg(test)]
mod symbol_fallback_tests {
    #[test]
    fn proportional_text_draws_arrows() {
        let ctx = egui::Context::default();
        super::install_symbol_fallback(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        let body = egui::FontId::proportional(14.0);
        for c in "←→↑↓↔⇒⇐⟶".chars() {
            assert!(ctx.fonts(|f| f.has_glyph(&body, c)), "no glyph for {c:?}");
        }
        // Latin text still comes from the proportional font, not the fallback.
        let mono = egui::FontId::monospace(14.0);
        let w = |id: &egui::FontId| ctx.fonts(|f| f.glyph_width(id, 'm'));
        assert_ne!(w(&body), w(&mono));
    }
}
