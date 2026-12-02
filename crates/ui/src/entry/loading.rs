// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Islands-styled loading progress and inline open-error recovery primitives shared between
//! Entry and project flow sheets.

use crate::app_state::{OpenPhase, OpenProgress};
use crate::chat::palette;
use crate::entry::{fit_text, Elide};
use crate::motion;
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, Ui, UiBuilder, Vec2,
};
use std::f32::consts::TAU;

/// Context for a failed open attempt so Entry can render an inline recovery banner with Retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFailure {
    pub message: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub recent_id: Option<String>,
    pub gone: bool,
}

impl OpenFailure {
    pub fn display_name(&self) -> Option<&str> {
        self.project_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.project_id.as_deref().filter(|s| !s.is_empty()))
    }

    pub fn can_retry(&self) -> bool {
        !self.gone && (self.recent_id.is_some() || self.project_id.is_some())
    }

    pub fn heading(&self) -> String {
        match self.display_name() {
            Some(name) => format!("Could not open {name}"),
            None => "Could not open project".into(),
        }
    }
}

/// User action from [`show_error_banner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorBannerAction {
    None,
    Retry,
    Dismiss,
}

/// Vector accent spinner in `shell::ACCENT` (`#7C4DFF`).
///
/// Respects `reduce_motion`: renders a static accent arc when reduced motion is enabled and
/// schedules throttled repaints (`~30 Hz`) otherwise.
pub fn paint_accent_spinner(ui: &mut Ui, size: f32, reduce_motion: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let center = rect.center();
    let radius = (size * 0.5 - 1.5).max(3.0);
    let painter = ui.painter();

    painter.circle_stroke(
        center,
        radius,
        Stroke::new(1.8_f32, shell::CONTROL_BORDER.gamma_multiply(0.75)),
    );

    let start = if reduce_motion {
        -TAU * 0.25
    } else {
        motion::schedule_pulse(ui.ctx(), false);
        (ui.input(|i| i.time) as f32 * 4.2) % TAU
    };
    let sweep = TAU * 0.70;
    let steps = 18usize;
    let pts: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let angle = start + sweep * (i as f32 / steps as f32);
            Pos2::new(
                center.x + radius * angle.cos(),
                center.y + radius * angle.sin(),
            )
        })
        .collect();
    painter.add(Shape::line(pts, Stroke::new(1.8_f32, shell::ACCENT)));
}

fn phase_index(phase: OpenPhase) -> usize {
    match phase {
        OpenPhase::RequestingOpen => 0,
        OpenPhase::WaitingForHost => 1,
        OpenPhase::EnteringWorkspace => 2,
    }
}

fn paint_phase_meter(ui: &mut Ui, phase: OpenPhase) {
    let w = ui.available_width().max(48.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 3.0), Sense::hover());
    let gap = 5.0;
    let seg_w = ((rect.width() - gap * 2.0) / 3.0).max(8.0);
    let active = phase_index(phase);
    let painter = ui.painter();
    for step in 0..3 {
        let min_x = rect.min.x + step as f32 * (seg_w + gap);
        let seg = Rect::from_min_size(
            Pos2::new(min_x, rect.min.y),
            Vec2::new(seg_w, rect.height()),
        );
        let fill = if step <= active {
            shell::ACCENT
        } else {
            shell::CONTROL_BORDER
        };
        painter.rect_filled(seg, CornerRadius::same(2), fill);
    }
}

/// Matte tonal loading island card showing the accent spinner, project name (when known),
/// phase label, optional extra detail, and 3-phase progress meter.
pub fn show_loading_card(ui: &mut Ui, t: &Tokens, progress: &OpenProgress, detail: Option<&str>) {
    let reduce = motion::reduce_motion();
    Frame::NONE
        .fill(shell::INPUT_BG)
        .corner_radius(CornerRadius::same(shell::ISLAND_RADIUS))
        .stroke(Stroke::NONE)
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            let content_w = ui.available_width().max(120.0);
            ui.set_width(content_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                paint_accent_spinner(ui, 18.0, reduce);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let text_w = ui.available_width().max(60.0);
                    let title_raw = match progress.display_name() {
                        Some(name) => format!("Opening {name}"),
                        None => "Opening project".into(),
                    };
                    let title_font = FontId::proportional(14.0);
                    let title = fit_text(ui.ctx(), &title_raw, &title_font, text_w, Elide::End);
                    ui.label(
                        RichText::new(title)
                            .font(title_font)
                            .strong()
                            .color(palette::TEXT_HEADING),
                    );
                    ui.label(
                        RichText::new(progress.phase_label())
                            .size(12.0)
                            .color(t.muted),
                    );
                    if let Some(extra) = detail.filter(|s| !s.is_empty()) {
                        ui.add(
                            egui::Label::new(
                                RichText::new(extra)
                                    .size(11.5)
                                    .color(palette::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                    }
                });
            });
            ui.add_space(10.0);
            paint_phase_meter(ui, progress.phase);
        });
}

/// Centered matte loading island over the Entry recessed island with a non-modal scrim.
///
/// The scrim stays inside `island_rect` so clicks to Entry rows underneath are blocked while
/// the titlebar and egui event loop remain responsive.
pub fn show_loading_island_overlay(
    ui: &mut Ui,
    t: &Tokens,
    island_rect: Rect,
    progress: &OpenProgress,
) {
    if island_rect.width() <= 32.0 || island_rect.height() <= 32.0 {
        return;
    }
    let _ = ui.interact(
        island_rect,
        ui.id().with("entry_loading_scrim"),
        Sense::click_and_drag(),
    );
    ui.painter().rect_filled(
        island_rect,
        CornerRadius::same(shell::ISLAND_RADIUS),
        Color32::from_rgba_unmultiplied(9, 9, 12, 188),
    );

    let card_w = 380.0_f32.min((island_rect.width() - 32.0).max(160.0));
    let card_h = 96.0_f32.min((island_rect.height() - 24.0).max(76.0));
    let card_rect = Rect::from_center_size(island_rect.center(), Vec2::new(card_w, card_h));
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(card_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_clip_rect(island_rect.intersect(ui.clip_rect()));
    show_loading_card(&mut child, t, progress, None);
}

/// Themed inline error panel with Retry (when retryable) and Dismiss kit actions.
pub fn show_error_banner(
    ui: &mut Ui,
    t: &Tokens,
    title: &str,
    message: &str,
    can_retry: bool,
    retry_enabled: bool,
) -> ErrorBannerAction {
    let mut action = ErrorBannerAction::None;
    Frame::NONE
        .fill(shell::INPUT_BG)
        .corner_radius(CornerRadius::same(shell::ISLAND_RADIUS))
        .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.45)))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            let content_w = ui.available_width().max(120.0);
            ui.set_width(content_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.5, t.danger);
                let title_font = FontId::proportional(13.0);
                let max_w = ui.available_width().max(40.0);
                let fitted = fit_text(ui.ctx(), title, &title_font, max_w, Elide::End);
                ui.label(
                    RichText::new(fitted)
                        .font(title_font)
                        .strong()
                        .color(palette::TEXT_HEADING),
                );
            });
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(message).size(12.0).color(t.danger)).wrap());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if can_retry
                    && shell::themed_secondary_button(ui, t, "Retry", retry_enabled).clicked()
                {
                    action = ErrorBannerAction::Retry;
                }
                if shell::themed_ghost_button(ui, t, "Dismiss", true).clicked() {
                    action = ErrorBannerAction::Dismiss;
                }
            });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::sheet;

    fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(s: &egui::Shape, out: &mut Vec<String>) {
            match s {
                egui::Shape::Text(ts) => out.push(ts.galley.text().to_string()),
                egui::Shape::Vec(vs) => vs.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        for c in shapes {
            walk(&c.shape, &mut out);
        }
        out
    }

    #[test]
    fn loading_card_shows_project_name_phase_and_accent_meter() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let progress = OpenProgress::new(
            OpenPhase::WaitingForHost,
            Some("p-1".into()),
            Some("firmware".into()),
        );
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 240.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show_loading_card(ui, &t, &progress, None);
                    });
                },
            ));
        }
        let out = out.unwrap();
        let texts = collect_texts(&out.shapes);
        assert!(texts.iter().any(|s| s == "Opening firmware"), "{texts:?}");
        assert!(texts.iter().any(|s| s == "Opening project"), "{texts:?}");
        let rects = sheet::rect_shapes(&out.shapes);
        assert!(
            rects.iter().any(|r| r.fill == shell::INPUT_BG),
            "matte tonal card fill missing"
        );
        assert!(
            rects.iter().any(|r| r.fill == shell::ACCENT),
            "accent phase meter missing"
        );
        assert!(
            !rects.iter().any(|r| r.fill == t.purple),
            "must use shell::ACCENT, not legacy purple"
        );
    }

    #[test]
    fn error_banner_uses_kit_controls_and_shows_retry() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 240.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show_error_banner(
                            ui,
                            &t,
                            "Could not open alpha",
                            "Could not reach the sandbox",
                            true,
                            true,
                        );
                    });
                },
            ));
        }
        let out = out.unwrap();
        let texts = collect_texts(&out.shapes);
        for want in [
            "Could not open alpha",
            "Could not reach the sandbox",
            "Retry",
            "Dismiss",
        ] {
            assert!(texts.iter().any(|s| s == want), "{want}: {texts:?}");
        }
        let rects = sheet::rect_shapes(&out.shapes);
        assert!(
            sheet::has_kit_frame(&rects, shell::CONTROL_BG, shell::CONTROL_HEIGHT),
            "Retry button uses kit secondary control frame"
        );
    }
}
