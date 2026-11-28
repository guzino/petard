// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Entry screen, shown while no project is open.
//!
//! This is the minimal flat placeholder: brand, sandbox readiness, the `Open it` banner when the
//! sandbox already has a project, and a quick New Project. The full layout (Recent Projects and
//! the Open / Clone / SSH / GitHub flows) replaces the body of `show`.

use crate::app_state::Banner;
use crate::theme::Tokens;
use eframe::egui::{self, Align, Layout, RichText, Ui, Vec2};

pub const TAGLINE: &str = "Agent-native debugging, memory inspection, and verified patching.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Connecting,
    Offline,
    Ready,
}

pub struct EntryModel<'a> {
    pub readiness: Readiness,
    pub banner: Option<&'a Banner>,
    pub opening: bool,
    pub requested_open: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryAction {
    OpenActive,
    NewProject,
    OpenConnectionSettings,
}

const COLUMN_MAX_W: f32 = 560.0;

pub fn show(ui: &mut Ui, t: &Tokens, m: &EntryModel<'_>) -> Option<EntryAction> {
    let mut action = None;
    let avail = ui.available_width();
    let col_w = avail.min(COLUMN_MAX_W);
    let side = ((avail - col_w) * 0.5).max(0.0);
    let top = (ui.available_height() * 0.18).clamp(16.0, 120.0);
    ui.add_space(top);
    ui.horizontal(|ui| {
        ui.add_space(side);
        ui.allocate_ui_with_layout(
            Vec2::new(col_w, ui.available_height()),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(col_w);
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.label(RichText::new("Petard").size(26.0).strong().color(t.ink));
                ui.add(egui::Label::new(RichText::new(TAGLINE).size(13.0).color(t.muted)).wrap());
                ui.add_space(6.0);
                if readiness_line(ui, t, m.readiness) {
                    action = Some(EntryAction::OpenConnectionSettings);
                }
                ui.add_space(14.0);

                if let Some(Banner::HostHasProject(p)) = m.banner {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "The sandbox already has project {} open.",
                                p.display_name()
                            ))
                            .size(13.0)
                            .color(t.amber),
                        )
                        .wrap(),
                    );
                    if ui
                        .add(egui::Button::new(RichText::new("Open it").color(t.cyan)).frame(false))
                        .clicked()
                    {
                        action = Some(EntryAction::OpenActive);
                    }
                    ui.add_space(10.0);
                }

                let can_create = m.readiness == Readiness::Ready && !m.opening;
                let label = if m.opening {
                    "Creating project..."
                } else {
                    "New Project"
                };
                let resp = ui
                    .add_enabled(
                        can_create,
                        egui::Button::new(RichText::new(label).size(14.0).color(t.purple))
                            .frame(false),
                    )
                    .on_disabled_hover_text(if m.opening {
                        "Waiting for the sandbox to open the new project"
                    } else {
                        "Sandbox offline"
                    });
                if resp.clicked() {
                    action = Some(EntryAction::NewProject);
                }

                if let Some(path) = m.requested_open {
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Requested: {path}"))
                                .size(12.0)
                                .color(t.muted),
                        )
                        .truncate(),
                    );
                }
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Open Project, Clone Repo, Connect via SSH and Connect GitHub are coming soon.",
                        )
                        .size(12.0)
                        .color(t.muted),
                    )
                    .wrap(),
                );
            },
        );
    });
    action
}

/// Status dot plus text; returns `true` when clicked (opens Connection settings).
fn readiness_line(ui: &mut Ui, t: &Tokens, r: Readiness) -> bool {
    let (color, text) = match r {
        Readiness::Connecting => (t.muted, "Connecting to sandbox"),
        Readiness::Offline => (t.danger, "Sandbox offline - start the stack"),
        Readiness::Ready => (t.ok, "Sandbox ready"),
    };
    let resp = ui
        .horizontal(|ui| {
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.5, color);
            ui.label(RichText::new(text).size(12.0).color(t.ink));
        })
        .response
        .interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Connection settings");
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::ProjectRef;
    use eframe::egui::{Pos2, Rect};

    fn render(w: f32, h: f32, m: &EntryModel<'_>) -> (Vec<String>, Vec<Rect>) {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(ui, &t, m);
                });
            },
        );
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            if let egui::epaint::Shape::Text(ts) = &clipped.shape {
                texts.push(ts.galley.text().to_string());
                rects.push(ts.visual_bounding_rect());
            }
        }
        (texts, rects)
    }

    #[test]
    fn entry_stub_fits_without_overflow_at_target_sizes() {
        let p = ProjectRef {
            id: "proj-2".into(),
            name: "a-very-long-project-name-that-keeps-going-and-going-for-a-while".into(),
        };
        let banner = Banner::HostHasProject(p);
        let m = EntryModel {
            readiness: Readiness::Ready,
            banner: Some(&banner),
            opening: false,
            requested_open: Some("C:/src/some/really/deep/folder/that/is/long/enough/to/truncate"),
        };
        for (w, h) in [
            (1280.0, 800.0),
            (900.0, 700.0),
            (760.0, 700.0),
            (760.0, 600.0),
        ] {
            let (texts, rects) = render(w, h, &m);
            assert!(texts.iter().any(|s| s == "Open it"), "{w}x{h}: {texts:?}");
            for r in rects {
                assert!(r.max.x <= w + 0.5, "{w}x{h}: text past right edge {r:?}");
            }
        }
    }

    #[test]
    fn entry_stub_copy_is_ascii_and_names_petard() {
        let m = EntryModel {
            readiness: Readiness::Offline,
            banner: None,
            opening: false,
            requested_open: None,
        };
        let (texts, _) = render(1280.0, 800.0, &m);
        assert!(texts.iter().any(|s| s == "Petard"));
        assert!(texts
            .iter()
            .any(|s| s == "Sandbox offline - start the stack"));
        assert!(!texts.iter().any(|s| s == "Open it"));
        for s in &texts {
            assert!(s.is_ascii(), "{s}");
            assert!(!s.contains("Petard I"), "{s}");
        }
    }
}
