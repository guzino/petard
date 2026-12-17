// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The agent's questions (`ask_user`, #166) as a card under its assistant message.
//!
//! While the turn waits the card takes an answer: radio rows (one choice) or checkbox rows
//! (several), each with its description, an "Other" row with a text field, and Submit.
//! Number keys 1-4 pick options of the first question and Enter submits, when no text field
//! has focus. Once answered (or cancelled) the card shows the questions and the answers,
//! read-only.

use super::client::{AskCard, AskQuestion};
use super::palette;
use crate::icons;
use crate::shell;
use crate::theme::Tokens;
use crate::widgets::{self, TextInputOptions};
use eframe::egui::{
    self, CornerRadius, CursorIcon, Frame, Label, Pos2, Rect, RichText, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2,
};
use serde_json::{json, Value};
use std::collections::HashMap;

/// What the person has picked so far, per question.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AskDraft {
    picks: Vec<Vec<bool>>,
    other_on: Vec<bool>,
    other: Vec<String>,
    /// Submitted and posted; the card waits for the host to close it.
    sent: bool,
}

impl AskDraft {
    fn for_card(card: &AskCard) -> Self {
        Self {
            picks: card
                .questions
                .iter()
                .map(|q| vec![false; q.options.len()])
                .collect(),
            other_on: card
                .questions
                .iter()
                .map(|q| q.options.is_empty())
                .collect(),
            other: vec![String::new(); card.questions.len()],
            sent: false,
        }
    }

    fn pick(&mut self, q: &AskQuestion, qi: usize, oi: usize) {
        if q.multi_select {
            self.picks[qi][oi] = !self.picks[qi][oi];
        } else {
            self.picks[qi].iter_mut().for_each(|p| *p = false);
            self.picks[qi][oi] = true;
            self.other_on[qi] = false;
        }
    }

    fn toggle_other(&mut self, q: &AskQuestion, qi: usize) {
        if q.multi_select {
            self.other_on[qi] = !self.other_on[qi];
        } else {
            self.picks[qi].iter_mut().for_each(|p| *p = false);
            self.other_on[qi] = true;
        }
    }

    /// The answers body, once every question has one.
    pub fn answers(&self, card: &AskCard) -> Option<Value> {
        let mut out = serde_json::Map::new();
        for (qi, q) in card.questions.iter().enumerate() {
            let other = self.other_on[qi]
                .then(|| self.other[qi].trim().to_string())
                .filter(|s| !s.is_empty());
            let labels: Vec<String> = q
                .options
                .iter()
                .zip(&self.picks[qi])
                .filter(|(_, on)| **on)
                .map(|(o, _)| o.label.clone())
                .collect();
            let answer = if q.multi_select {
                let mut all = labels;
                if self.other_on[qi] {
                    all.push(other?);
                }
                if all.is_empty() {
                    return None;
                }
                json!(all)
            } else {
                json!(labels.into_iter().next().or(other)?)
            };
            out.insert(q.question.clone(), answer);
        }
        Some(Value::Object(out))
    }
}

/// The answer to `call_id` did not reach the host: its card takes a Submit again, with the
/// picks the person made.
pub fn answer_failed(drafts: &mut HashMap<String, AskDraft>, call_id: &str) {
    if let Some(draft) = drafts.get_mut(call_id) {
        draft.sent = false;
    }
}

/// Draws one card. Returns `(call_id, answers)` when the person submits.
pub fn render(
    ui: &mut Ui,
    t: &Tokens,
    card: &AskCard,
    live: bool,
    drafts: &mut HashMap<String, AskDraft>,
) -> Option<(String, Value)> {
    let mut submit = None;
    Frame::NONE
        .fill(palette::SURFACE_1)
        .stroke(Stroke::NONE)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if live && card.is_open() {
                submit = open_card(ui, t, card, drafts);
            } else {
                if !card.is_open() {
                    drafts.remove(&card.call_id);
                }
                closed_card(ui, card);
            }
        });
    submit
}

fn question_head(ui: &mut Ui, q: &AskQuestion) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        if !q.header.is_empty() {
            Frame::NONE
                .fill(palette::SURFACE_2)
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(6, 1))
                .show(ui, |ui| {
                    ui.add(
                        Label::new(
                            RichText::new(&q.header)
                                .size(10.5)
                                .color(palette::TEXT_MUTED),
                        )
                        .selectable(false),
                    );
                });
        }
        ui.add(
            Label::new(
                RichText::new(&q.question)
                    .size(12.5)
                    .strong()
                    .color(palette::TEXT_HEADING),
            )
            .wrap(),
        );
    });
}

fn closed_card(ui: &mut Ui, card: &AskCard) {
    for q in &card.questions {
        question_head(ui, q);
        let answer = card
            .answers
            .as_ref()
            .and_then(|a| a.get(&q.question))
            .map(|v| match v {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                v => v.as_str().unwrap_or_default().to_string(),
            });
        let (text, color) = match answer {
            Some(a) => (a, palette::TEXT_PRIMARY),
            None if card.cancelled => (
                "Not answered: the turn was stopped".into(),
                palette::TEXT_MUTED,
            ),
            None => ("Not answered".into(), palette::TEXT_MUTED),
        };
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            if card.answers.is_some() {
                icons::paint_check_icon(ui.painter(), r.center(), palette::GREEN_TEXT);
            }
            ui.add(Label::new(RichText::new(text).size(12.0).color(color)).wrap());
        });
        ui.add_space(4.0);
    }
}

fn open_card(
    ui: &mut Ui,
    t: &Tokens,
    card: &AskCard,
    drafts: &mut HashMap<String, AskDraft>,
) -> Option<(String, Value)> {
    let draft = drafts
        .entry(card.call_id.clone())
        .or_insert_with(|| AskDraft::for_card(card));
    if draft.picks.len() != card.questions.len() {
        *draft = AskDraft::for_card(card);
    }
    // Keys act when no text field has focus: 1-4 pick in the first question, Enter submits.
    // A sent answer takes no input until the host closes the card or the post fails.
    let sent = draft.sent;
    let keys_free = !sent && ui.ctx().memory(|m| m.focused().is_none());
    let mut enter = false;
    if keys_free {
        let first = &card.questions[0];
        let keys = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
        ];
        for (oi, key) in keys.iter().enumerate().take(first.options.len()) {
            if ui.input(|i| i.key_pressed(*key)) {
                draft.pick(first, 0, oi);
            }
        }
        enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
    }
    for (qi, q) in card.questions.iter().enumerate() {
        if qi > 0 {
            ui.add_space(6.0);
        }
        question_head(ui, q);
        ui.add_space(2.0);
        for (oi, opt) in q.options.iter().enumerate() {
            let on = draft.picks[qi][oi];
            let key = (oi < 4 && qi == 0).then(|| format!("{}", oi + 1));
            if option_row(
                ui,
                (&card.call_id, qi, oi),
                q.multi_select,
                on,
                &opt.label,
                &opt.description,
                key.as_deref(),
            )
            .clicked()
                && !sent
            {
                draft.pick(q, qi, oi);
            }
        }
        if !q.options.is_empty()
            && option_row(
                ui,
                (&card.call_id, qi, usize::MAX),
                q.multi_select,
                draft.other_on[qi],
                "Other",
                "",
                None,
            )
            .clicked()
            && !sent
        {
            draft.toggle_other(q, qi);
        }
        if draft.other_on[qi] {
            ui.horizontal(|ui| {
                ui.add_space(if q.options.is_empty() { 0.0 } else { 24.0 });
                let w = ui.available_width().clamp(120.0, 420.0);
                widgets::themed_text_input(
                    ui,
                    t,
                    ("ask_other", &card.call_id, qi),
                    &mut draft.other[qi],
                    TextInputOptions::new("Your answer", w),
                );
            });
        }
    }
    ui.add_space(6.0);
    let answers = draft.answers(card);
    let ready = answers.is_some() && !sent;
    let clicked = ui
        .horizontal(|ui| {
            let r = widgets::themed_primary_button(ui, t, "Submit", ready);
            let note = if sent {
                "Sending..."
            } else {
                "or type a reply below"
            };
            ui.add(
                Label::new(RichText::new(note).size(11.0).color(palette::TEXT_MUTED))
                    .selectable(false),
            );
            r.clicked()
        })
        .inner;
    match answers {
        Some(a) if !sent && (clicked || enter) => {
            draft.sent = true;
            Some((card.call_id.clone(), a))
        }
        _ => None,
    }
}

/// One option: a radio or checkbox marker, the label and its description. The whole row
/// takes the click.
fn option_row(
    ui: &mut Ui,
    id: (&str, usize, usize),
    multi: bool,
    on: bool,
    label: &str,
    description: &str,
    key: Option<&str>,
) -> egui::Response {
    let bg = ui.painter().add(Shape::Noop);
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (m, _) = ui.allocate_exact_size(Vec2::new(16.0, 18.0), Sense::hover());
        paint_marker(ui, m, multi, on);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add(
                Label::new(RichText::new(label).size(12.5).color(palette::TEXT_PRIMARY))
                    .wrap()
                    .selectable(false),
            );
            if !description.is_empty() {
                ui.add(
                    Label::new(
                        RichText::new(description)
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                    )
                    .wrap()
                    .selectable(false),
                );
            }
        });
        if let Some(k) = key {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    Label::new(
                        RichText::new(k)
                            .monospace()
                            .size(10.5)
                            .color(palette::TEXT_MUTED),
                    )
                    .selectable(false),
                );
            });
        }
    });
    let rect = row.response.rect.expand2(Vec2::new(4.0, 2.0));
    let resp = ui
        .interact(rect, ui.id().with(("ask_row", id)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if resp.hovered() || on {
        let fill = if on {
            palette::VIOLET_TINT
        } else {
            shell::CONTROL_HOVER_BG
        };
        ui.painter()
            .set(bg, Shape::rect_filled(rect, CornerRadius::same(6), fill));
    }
    resp
}

/// The shared control look: an `INPUT_BG` box or circle with the control border, violet
/// with a check or a dot when on.
fn paint_marker(ui: &Ui, slot: Rect, multi: bool, on: bool) {
    let p = ui.painter();
    let c = Pos2::new(slot.left() + 7.0, slot.center().y);
    if multi {
        let r = Rect::from_center_size(c, Vec2::splat(14.0));
        if on {
            p.rect_filled(r, CornerRadius::same(4), shell::ACCENT);
            icons::paint_check_icon(p, r.center(), egui::Color32::WHITE);
        } else {
            p.rect_filled(r, CornerRadius::same(4), shell::INPUT_BG);
            p.rect_stroke(
                r,
                CornerRadius::same(4),
                Stroke::new(1.0_f32, shell::CONTROL_BORDER),
                StrokeKind::Inside,
            );
        }
    } else if on {
        p.circle_filled(c, 7.0, shell::ACCENT);
        p.circle_filled(c, 2.8, egui::Color32::WHITE);
    } else {
        p.circle_filled(c, 7.0, shell::INPUT_BG);
        p.circle_stroke(c, 6.5, Stroke::new(1.0_f32, shell::CONTROL_BORDER));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(open: bool) -> AskCard {
        serde_json::from_value(json!({
            "call_id": "c1",
            "questions": [{
                "question": "Which build should the debugger attach to while we chase the double free?",
                "header": "Target",
                "multi_select": false,
                "options": [
                    { "label": "Debug", "description": "Symbols and no inlining, slower" },
                    { "label": "Release with symbols", "description": "What users run" }
                ]
            }, {
                "question": "Which checks?",
                "header": "Checks",
                "multi_select": true,
                "options": [
                    { "label": "ASan", "description": "" },
                    { "label": "UBSan", "description": "" }
                ]
            }],
            "answers": if open { Value::Null } else { json!({
                "Which build should the debugger attach to while we chase the double free?": "Debug",
                "Which checks?": ["ASan", "UBSan"]
            }) },
            "cancelled": false
        }))
        .unwrap()
    }

    struct Frame {
        texts: Vec<(String, Rect)>,
        submit: Option<(String, Value)>,
    }

    fn frame(
        ctx: &egui::Context,
        width: f32,
        card: &AskCard,
        drafts: &mut HashMap<String, AskDraft>,
        events: Vec<egui::Event>,
    ) -> Frame {
        let t = Tokens::default();
        let mut submit = None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 800.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    submit = render(ui, &t, card, true, drafts);
                });
            },
        );
        let texts = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect();
        Frame { texts, submit }
    }

    fn click(at: Pos2) -> Vec<egui::Event> {
        vec![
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
        ]
    }

    fn at(f: &Frame, text: &str) -> Pos2 {
        f.texts
            .iter()
            .find(|(s, _)| s == text)
            .unwrap_or_else(|| panic!("{text}: {:?}", f.texts))
            .1
            .center()
    }

    #[test]
    fn the_message_payload_carries_the_cards() {
        let msg: super::super::client::ChatMessage = serde_json::from_value(json!({
            "id": 3, "role": "assistant", "text": "x", "status": "running",
            "asks": [serde_json::to_value(json!({
                "call_id": "c1",
                "questions": [{ "question": "Q?", "header": "", "multi_select": false, "options": [] }],
                "answers": null, "cancelled": false
            })).unwrap()]
        }))
        .unwrap();
        assert!(msg.asks[0].is_open());
        let msgs = vec![msg];
        assert_eq!(
            super::super::client::open_question(&msgs).map(|c| c.call_id.as_str()),
            Some("c1")
        );
        let old: super::super::client::ChatMessage =
            serde_json::from_value(json!({ "role": "assistant", "text": "x" })).unwrap();
        assert!(old.asks.is_empty(), "older hosts send no cards");
    }

    /// The open card shows every question and option; text wraps and never clips at a wide
    /// or a phone-width stream.
    #[test]
    fn an_open_card_shows_its_options_and_fits() {
        for width in [686.0_f32, 375.0] {
            let ctx = egui::Context::default();
            let mut drafts = HashMap::new();
            let c = card(true);
            frame(&ctx, width, &c, &mut drafts, vec![]);
            let f = frame(&ctx, width, &c, &mut drafts, vec![]);
            for want in [
                "Target",
                "Debug",
                "Release with symbols",
                "ASan",
                "Other",
                "Submit",
                "1",
                "2",
            ] {
                assert!(f.texts.iter().any(|(s, _)| s == want), "{width}: {want}");
            }
            for (s, r) in &f.texts {
                assert!(
                    r.right() <= width + 0.5,
                    "{width}: {s:?} clips at {}",
                    r.right()
                );
            }
        }
    }

    /// Submit stays off until each question has an answer; clicks pick, and Submit returns
    /// the answers keyed by question.
    #[test]
    fn clicks_pick_options_and_submit_sends_the_answers() {
        let ctx = egui::Context::default();
        let mut drafts = HashMap::new();
        let c = card(true);
        frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        let f = frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        let mut f = frame(&ctx, 686.0, &c, &mut drafts, click(at(&f, "Submit")));
        assert!(f.submit.is_none(), "nothing picked yet");
        for label in ["Release with symbols", "ASan", "UBSan"] {
            let p = at(&f, label);
            frame(&ctx, 686.0, &c, &mut drafts, click(p));
            f = frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        }
        let p = at(&f, "Submit");
        f = frame(&ctx, 686.0, &c, &mut drafts, click(p));
        let (call_id, answers) = f.submit.expect("submitted");
        assert_eq!(call_id, "c1");
        assert_eq!(
            answers,
            json!({
                "Which build should the debugger attach to while we chase the double free?": "Release with symbols",
                "Which checks?": ["ASan", "UBSan"]
            })
        );
        assert!(
            drafts.is_empty() || drafts.values().all(|d| d.sent),
            "the draft leaves with the answer, or waits latched"
        );
    }

    /// #982: a sent answer is not sent twice (a second click or Enter does nothing while the
    /// card waits for the poll to close it), and a failed post keeps the picks to send again.
    #[test]
    fn a_sent_answer_latches_and_a_failed_post_keeps_the_picks() {
        let ctx = egui::Context::default();
        let mut drafts = HashMap::new();
        let c = card(true);
        frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        let mut f = frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        for label in ["Debug", "ASan"] {
            let p = at(&f, label);
            frame(&ctx, 686.0, &c, &mut drafts, click(p));
            f = frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        }
        let submit = at(&f, "Submit");
        let f = frame(&ctx, 686.0, &c, &mut drafts, click(submit));
        let (_, first) = f.submit.expect("the first Submit sends");
        let f = frame(&ctx, 686.0, &c, &mut drafts, click(submit));
        assert!(f.submit.is_none(), "a second click does not send again");
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let f = frame(&ctx, 686.0, &c, &mut drafts, vec![enter.clone()]);
        assert!(f.submit.is_none(), "nor does Enter");

        answer_failed(&mut drafts, "c1");
        frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        let f = frame(&ctx, 686.0, &c, &mut drafts, vec![enter]);
        let (_, again) = f.submit.expect("after a failed post the card sends again");
        assert_eq!(again, first, "with the same picks");
    }

    /// A number key picks in the first question; Other needs text before it counts.
    #[test]
    fn keys_pick_and_other_needs_text() {
        let c = card(true);
        let mut d = AskDraft::for_card(&c);
        d.pick(&c.questions[0], 0, 1);
        d.toggle_other(&c.questions[1], 1);
        assert_eq!(d.answers(&c), None, "Other without text is no answer");
        d.other[1] = "  MSan ".into();
        let a = d.answers(&c).unwrap();
        assert_eq!(a["Which checks?"], json!(["MSan"]));
        d.toggle_other(&c.questions[0], 0);
        assert_eq!(d.answers(&c), None, "Other replaced the single pick");

        let ctx = egui::Context::default();
        let mut drafts = HashMap::new();
        frame(&ctx, 686.0, &c, &mut drafts, vec![]);
        let key = |k| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&ctx, 686.0, &c, &mut drafts, vec![key(egui::Key::Num2)]);
        assert_eq!(drafts["c1"].picks[0], vec![false, true]);
    }

    /// An answered card reads back the answers; a stopped one says so.
    #[test]
    fn closed_cards_read_back_the_answers() {
        let ctx = egui::Context::default();
        let mut drafts = HashMap::new();
        let f = frame(&ctx, 686.0, &card(false), &mut drafts, vec![]);
        assert!(
            f.texts.iter().any(|(s, _)| s == "ASan, UBSan"),
            "{:?}",
            f.texts
        );
        assert!(!f.texts.iter().any(|(s, _)| s == "Submit"));
        let mut stopped = card(true);
        stopped.cancelled = true;
        let f = frame(&ctx, 686.0, &stopped, &mut drafts, vec![]);
        assert!(f
            .texts
            .iter()
            .any(|(s, _)| s == "Not answered: the turn was stopped"));
    }
}
