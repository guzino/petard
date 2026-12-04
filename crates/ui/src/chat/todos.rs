// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The agent's todo list for a turn (`update_todos`, #166), under its assistant message.
//!
//! While the turn runs the checklist is pinned open: a hollow circle for pending, a turning
//! arc for the current step, a check for done, and a `2/5` count. Once the turn ends it
//! folds to its count and opens on click.

use super::client::TodoItem;
use super::palette;
use crate::icons;
use eframe::egui::{
    self, CornerRadius, CursorIcon, Frame, Label, Pos2, RichText, Sense, Shape, Stroke, Ui, Vec2,
};
use std::collections::HashSet;

/// `(completed, total)`.
pub fn progress(todos: &[TodoItem]) -> (usize, usize) {
    (
        todos.iter().filter(|t| t.status == "completed").count(),
        todos.len(),
    )
}

/// The disclosure key of a message's list in the stream's expanded set.
pub fn key(msg_key: &str) -> String {
    format!("todos:{msg_key}")
}

/// Draws the list. `live` pins it open (the turn is running); otherwise `expanded` decides.
pub fn render(
    ui: &mut Ui,
    msg_key: &str,
    todos: &[TodoItem],
    live: bool,
    expanded: &mut HashSet<String>,
) {
    if todos.is_empty() {
        return;
    }
    let card_key = key(msg_key);
    let open = live || expanded.contains(&card_key);
    let (done, total) = progress(todos);
    Frame::NONE
        .fill(palette::SURFACE_1)
        .stroke(Stroke::NONE)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let hdr = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    if !live {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        let dir = if open {
                            icons::ChevronDir::Down
                        } else {
                            icons::ChevronDir::Right
                        };
                        icons::paint_chevron(
                            ui.painter(),
                            r.center(),
                            dir,
                            7.0,
                            palette::TEXT_MUTED,
                        );
                    }
                    // Not selectable, so a click on the text folds the list.
                    ui.add(
                        Label::new(
                            RichText::new("Todos")
                                .size(12.2)
                                .strong()
                                .color(palette::TEXT_HEADING),
                        )
                        .selectable(false),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(format!("{done}/{total}"))
                                .size(10.5)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                        )
                        .selectable(false),
                    );
                })
                .response;
            if !live {
                let hdr = hdr
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                if hdr.clicked() {
                    if open {
                        expanded.remove(&card_key);
                    } else {
                        expanded.insert(card_key.clone());
                    }
                }
            }
            if !open {
                return;
            }
            ui.add_space(4.0);
            for item in todos {
                item_row(ui, item, live);
            }
        });
}

fn item_row(ui: &mut Ui, item: &TodoItem, live: bool) {
    let current = item.status == "in_progress";
    let bg = ui.painter().add(Shape::Noop);
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        let c = r.center();
        match item.status.as_str() {
            "completed" => icons::paint_check_icon(ui.painter(), c, palette::GREEN_TEXT),
            "in_progress" => {
                paint_turning_arc(ui, c, live);
            }
            _ => {
                ui.painter()
                    .circle_stroke(c, 4.5, Stroke::new(1.3_f32, palette::DOT_IDLE));
            }
        }
        let color = match item.status.as_str() {
            "completed" => palette::TEXT_MUTED,
            "in_progress" => palette::TEXT_HEADING,
            _ => palette::TEXT_PRIMARY,
        };
        let mut text = RichText::new(&item.content).size(12.0).color(color);
        if current {
            text = text.strong();
        }
        ui.add(Label::new(text).wrap());
    });
    if current {
        ui.painter().set(
            bg,
            Shape::rect_filled(
                row.response.rect.expand2(Vec2::new(6.0, 1.0)),
                CornerRadius::same(5),
                palette::VIOLET_TINT,
            ),
        );
    }
}

/// The current step's marker: an arc that turns while the turn runs, still in history.
fn paint_turning_arc(ui: &Ui, c: Pos2, live: bool) {
    let phase = if live {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(50));
        ui.input(|i| i.time) as f32 * 4.0
    } else {
        0.0
    };
    let pts: Vec<Pos2> = (0..=16)
        .map(|i| {
            let a = phase + i as f32 / 16.0 * std::f32::consts::PI * 1.4;
            c + Vec2::new(a.cos(), a.sin()) * 4.5
        })
        .collect();
    ui.painter()
        .add(Shape::line(pts, Stroke::new(1.6_f32, palette::VIOLET_TEXT)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> Vec<TodoItem> {
        serde_json::from_value(serde_json::json!([
            { "content": "Reproduce the abort under the debugger", "status": "completed" },
            { "content": "Find who frees the timer event twice, then prove it in memory before touching the source", "status": "in_progress" },
            { "content": "Prove the fix in memory", "status": "pending" }
        ]))
        .unwrap()
    }

    /// Text shapes of one frame at `width`, with `events`.
    fn frame(
        ctx: &egui::Context,
        width: f32,
        live: bool,
        expanded: &mut HashSet<String>,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Rect)> {
        let todos = list();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(width, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    render(ui, "m7", &todos, live, expanded);
                });
            },
        );
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_message_payload_carries_the_list() {
        let msg: super::super::client::ChatMessage = serde_json::from_value(serde_json::json!({
            "id": 3, "role": "assistant", "text": "x",
            "todos": [{ "content": "a", "status": "in_progress" }]
        }))
        .unwrap();
        assert_eq!(msg.todos[0].status, "in_progress");
        let old: super::super::client::ChatMessage =
            serde_json::from_value(serde_json::json!({ "role": "assistant", "text": "x" }))
                .unwrap();
        assert!(old.todos.is_empty(), "older hosts send no list");
        assert_eq!(progress(&list()), (1, 3));
    }

    /// While the turn runs the list is pinned open with its count; it fits a wide and a
    /// phone-width stream.
    #[test]
    fn a_live_list_is_pinned_open_and_fits() {
        for width in [686.0_f32, 375.0] {
            let ctx = egui::Context::default();
            let mut expanded = HashSet::new();
            let mut texts = Vec::new();
            for _ in 0..2 {
                texts = frame(&ctx, width, true, &mut expanded, vec![]);
            }
            for want in ["Todos", "1/3", "Prove the fix in memory"] {
                assert!(
                    texts.iter().any(|(s, _)| s == want),
                    "{width}: {want}: {texts:?}"
                );
            }
            assert!(
                texts.iter().any(|(s, _)| s.starts_with("Find who frees")),
                "{width}: the current item wraps, never truncates"
            );
            for (s, r) in &texts {
                assert!(
                    r.right() <= width + 0.5,
                    "{width}: {s:?} clips at {}",
                    r.right()
                );
            }
        }
    }

    /// After the turn the list folds to its count and opens on a click.
    #[test]
    fn a_finished_list_folds_to_its_count_and_opens_on_click() {
        let ctx = egui::Context::default();
        let mut expanded = HashSet::new();
        let mut texts = Vec::new();
        for _ in 0..2 {
            texts = frame(&ctx, 686.0, false, &mut expanded, vec![]);
        }
        assert!(texts.iter().any(|(s, _)| s == "1/3"));
        assert!(
            !texts.iter().any(|(s, _)| s == "Prove the fix in memory"),
            "folded"
        );
        let at = texts.iter().find(|(s, _)| s == "Todos").unwrap().1.center();
        let click = vec![
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        frame(&ctx, 686.0, false, &mut expanded, click);
        assert!(expanded.contains(&key("m7")));
        let texts = frame(&ctx, 686.0, false, &mut expanded, vec![]);
        assert!(texts.iter().any(|(s, _)| s == "Prove the fix in memory"));
    }
}
