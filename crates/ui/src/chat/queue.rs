// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! UI-side follow-up queue (D6-a) and the queued follow-up strip above the composer.
//!
//! `Enter` while busy appends to a local FIFO; nothing is sent until the running turn ends.
//! The head auto-sends only when a turn ends cleanly (`completed -> idle`). A turn that ends
//! stopped, in error, or awaiting review pauses the queue until the user resumes it. At most
//! one queued send is in flight; a refused send (`409 turn_busy`) keeps its item at the head.
//! The queue lives in this process only and clears when the UI restarts.

use super::client::ChatMessage;
use super::layout::Tier;
use super::ComposerIntent;
use crate::theme::Tokens;
use crate::transport::RunState;
use eframe::egui::{self, Align, Color32, Layout, Rect, RichText, Sense, Stroke, Ui, Vec2};
use std::collections::VecDeque;

const HEADER_H: f32 = 22.0;
const ROW_H: f32 = 26.0;
const PAD: f32 = 6.0;
const GAP_BELOW: f32 = 4.0;
const MAX_ROWS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOutcome {
    /// Appended to the queue; the composer clears the draft.
    Queued,
    /// Steer the running turn with this text now; the composer clears the draft.
    Steer(String),
    /// Not handled; the composer keeps the draft and shows `reason`.
    Declined { reason: &'static str },
}

/// Work the page should do for the queue this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueCommand {
    Send(String),
    Steer(String),
    /// Move this text back into the composer for editing.
    Edit(String),
}

/// Why auto-drain stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseCause {
    Stopped,
    Error,
    AwaitingReview,
}

impl PauseCause {
    fn label(self) -> &'static str {
        match self {
            PauseCause::Stopped => "turn stopped",
            PauseCause::Error => "turn failed",
            PauseCause::AwaitingReview => "awaiting review",
        }
    }
}

/// How the turn that just went idle ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Paused(PauseCause),
}

/// Classifies a busy -> idle edge from the run state, the last assistant message `kind`, and
/// whether a stop was seen during the turn.
pub fn classify_outcome(
    run_state: Option<RunState>,
    last_kind: Option<&str>,
    saw_stop: bool,
) -> TurnOutcome {
    if saw_stop || matches!(last_kind, Some("stopped" | "steer_undelivered")) {
        return TurnOutcome::Paused(PauseCause::Stopped);
    }
    if run_state == Some(RunState::Error) || last_kind == Some("error") {
        return TurnOutcome::Paused(PauseCause::Error);
    }
    if run_state == Some(RunState::AwaitingReview) || last_kind == Some("review") {
        return TurnOutcome::Paused(PauseCause::AwaitingReview);
    }
    TurnOutcome::Completed
}

/// Host `status` of the latest turn: the last assistant message's, unless a steer the turn
/// never delivered landed after it.
pub fn last_turn_status(messages: &[ChatMessage]) -> Option<&str> {
    for m in messages.iter().rev() {
        if m.role == "assistant" {
            return m.status.as_deref();
        }
        if m.status.as_deref() == Some("steer_undelivered") {
            return m.status.as_deref();
        }
    }
    None
}

/// Per-frame facts the queue reacts to.
#[derive(Debug, Clone, Copy, Default)]
pub struct QueueTick<'a> {
    pub busy: bool,
    /// Chat project attached and host reachable.
    pub ready: bool,
    pub run_state: Option<RunState>,
    pub last_kind: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedItem {
    pub id: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlight {
    id: u64,
    text: String,
    seen_busy: bool,
}

#[derive(Debug, Default)]
pub struct QueueState {
    items: VecDeque<QueuedItem>,
    next_id: u64,
    paused: Option<PauseCause>,
    was_busy: bool,
    saw_stop: bool,
    in_flight: Option<InFlight>,
    /// A refused queued send: ignore the idle edge its own `sending` flag produces.
    skip_next_edge: bool,
    resume_requested: bool,
}

impl QueueState {
    #[cfg(test)]
    pub fn items(&self) -> impl Iterator<Item = &QueuedItem> {
        self.items.iter()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn paused(&self) -> Option<PauseCause> {
        self.paused
    }

    /// Offers a busy-turn `Queue` or `Steer` intent with the draft text.
    pub fn offer(
        &mut self,
        intent: ComposerIntent,
        text: &str,
        turn_id: Option<&str>,
    ) -> QueueOutcome {
        let text = text.trim();
        if text.is_empty() {
            return QueueOutcome::Declined {
                reason: "Nothing to send.",
            };
        }
        match intent {
            ComposerIntent::Steer if turn_id.is_none() => QueueOutcome::Declined {
                reason: "This host reports no running turn id, so it cannot be steered.",
            },
            ComposerIntent::Steer => QueueOutcome::Steer(text.to_string()),
            _ => {
                self.push(text);
                QueueOutcome::Queued
            }
        }
    }

    pub fn push(&mut self, text: &str) -> u64 {
        self.next_id += 1;
        self.items.push_back(QueuedItem {
            id: self.next_id,
            text: text.to_string(),
        });
        self.next_id
    }

    /// The user pressed Stop: the turn now ending must not drain the queue.
    pub fn note_stop(&mut self) {
        if self.was_busy {
            self.saw_stop = true;
        }
    }

    pub fn resume(&mut self) {
        self.paused = None;
        self.resume_requested = true;
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.paused = None;
        self.resume_requested = false;
    }

    pub fn remove(&mut self, id: u64) -> Option<QueuedItem> {
        let idx = self.items.iter().position(|i| i.id == id)?;
        if self.in_flight.as_ref().is_some_and(|f| f.id == id) {
            self.in_flight = None;
        }
        self.items.remove(idx)
    }

    pub fn move_up(&mut self, id: u64) {
        if let Some(idx) = self.items.iter().position(|i| i.id == id) {
            if idx > 0 {
                self.items.swap(idx, idx - 1);
            }
        }
    }

    /// A send the host refused came back. Returns `true` when it was the queued head in
    /// flight, which then stays queued (for the next clean idle edge) instead of returning
    /// to the composer.
    pub fn on_rejected(&mut self, text: &str) -> bool {
        let Some(f) = self.in_flight.take() else {
            return false;
        };
        if f.text != text {
            self.in_flight = Some(f);
            return false;
        }
        if !self.items.iter().any(|i| i.id == f.id) {
            self.items.push_front(QueuedItem {
                id: f.id,
                text: f.text,
            });
        }
        self.skip_next_edge = self.was_busy;
        true
    }

    /// Advances the drain state machine. Returns the text to send now, if any.
    pub fn tick(&mut self, tick: QueueTick<'_>) -> Option<String> {
        if tick.busy {
            if tick.run_state == Some(RunState::Stopping) {
                self.saw_stop = true;
            }
            if let Some(f) = self.in_flight.as_mut() {
                if !f.seen_busy {
                    f.seen_busy = true;
                    let id = f.id;
                    self.items.retain(|i| i.id != id);
                }
            }
            self.was_busy = true;
            return None;
        }
        let mut drain = std::mem::take(&mut self.resume_requested);
        if std::mem::take(&mut self.was_busy) {
            let saw_stop = std::mem::take(&mut self.saw_stop);
            if std::mem::take(&mut self.skip_next_edge) {
                return None;
            }
            self.in_flight = None;
            match classify_outcome(tick.run_state, tick.last_kind, saw_stop) {
                TurnOutcome::Completed => drain = true,
                TurnOutcome::Paused(cause) => {
                    if !self.items.is_empty() {
                        self.paused = Some(cause);
                    }
                    drain = false;
                }
            }
        }
        if !drain || !tick.ready || self.paused.is_some() || self.in_flight.is_some() {
            return None;
        }
        let head = self.items.front()?;
        self.in_flight = Some(InFlight {
            id: head.id,
            text: head.text.clone(),
            seen_busy: false,
        });
        Some(head.text.clone())
    }

    /// Height the strip takes this frame (0 when nothing is queued).
    pub fn reserved_height(&self) -> f32 {
        if self.items.is_empty() {
            return 0.0;
        }
        let rows = self.items.len().min(MAX_ROWS) as f32;
        let more = if self.items.len() > MAX_ROWS {
            16.0
        } else {
            0.0
        };
        PAD * 2.0 + HEADER_H + rows * ROW_H + more + GAP_BELOW
    }

    /// Draws the strip; row and header buttons mutate the queue or return a command.
    pub fn show_strip(
        &mut self,
        ui: &mut Ui,
        t: &Tokens,
        busy: bool,
        tier: Tier,
    ) -> Option<QueueCommand> {
        if self.items.is_empty() {
            return None;
        }
        let w = ui.available_width();
        ui.spacing_mut().item_spacing.y = 0.0;
        let (outer, _) =
            ui.allocate_exact_size(Vec2::new(w, self.reserved_height()), Sense::hover());
        let rect = Rect::from_min_size(outer.min, Vec2::new(w, outer.height() - GAP_BELOW));
        ui.painter()
            .rect_filled(rect, super::palette::R_CARD, super::palette::SURFACE_1);
        let inner = rect.shrink2(Vec2::new(10.0, PAD));
        let mut cmd = None;
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        {
            let ui = &mut child;
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
            ui.allocate_ui_with_layout(
                Vec2::new(inner.width(), HEADER_H),
                Layout::left_to_right(Align::Center),
                |ui| {
                    let title = format!("Queued next ({})", self.items.len());
                    ui.label(
                        RichText::new(title)
                            .color(super::palette::TEXT_MUTED)
                            .size(11.5),
                    );
                    if let Some(cause) = self.paused {
                        ui.label(
                            RichText::new(format!("Queue paused - {}", cause.label()))
                                .color(super::palette::AMBER_TEXT)
                                .size(11.5),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if small_button(ui, t, "Clear all", super::palette::TEXT_MUTED).clicked() {
                            self.clear();
                        }
                        if self.paused.is_some()
                            && small_button(ui, t, "Resume", super::palette::TEAL_TEXT)
                                .on_hover_text("Send the next queued follow-up now")
                                .clicked()
                        {
                            self.resume();
                        }
                    });
                },
            );
            let in_flight = self.in_flight.as_ref().map(|f| f.id);
            let rows: Vec<QueuedItem> = self.items.iter().take(MAX_ROWS).cloned().collect();
            for (idx, item) in rows.iter().enumerate() {
                ui.allocate_ui_with_layout(
                    Vec2::new(inner.width(), ROW_H),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let actions_w = row_actions_width(tier);
                        ui.label(
                            RichText::new(format!("[{}]", idx + 1))
                                .color(super::palette::TEXT_MUTED)
                                .monospace()
                                .size(11.0),
                        );
                        let label_w = (ui.available_width() - actions_w).max(24.0);
                        let preview = item.text.lines().next().unwrap_or("");
                        ui.allocate_ui_with_layout(
                            Vec2::new(label_w, ROW_H),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_min_width(label_w);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(preview)
                                            .color(super::palette::TEXT_PRIMARY)
                                            .size(12.0),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&item.text);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if in_flight == Some(item.id) {
                                ui.label(
                                    RichText::new("sending")
                                        .color(super::palette::TEXT_MUTED)
                                        .size(11.0),
                                );
                                return;
                            }
                            if super::palette::flat_icon_pill_button(
                                ui,
                                Some(super::palette::GlyphIcon::Close),
                                "",
                                eframe::egui::FontId::proportional(11.0),
                                super::palette::SURFACE_2,
                                super::palette::SURFACE_3,
                                super::palette::TEXT_MUTED,
                                super::palette::TEXT_HEADING,
                                Vec2::new(5.0, 3.0),
                                super::palette::R_CHIP,
                            )
                            .on_hover_text("Remove from queue")
                            .clicked()
                            {
                                self.remove(item.id);
                            }
                            if small_button(ui, t, "Edit", super::palette::TEXT_SECONDARY)
                                .on_hover_text("Move back into the composer")
                                .clicked()
                            {
                                if let Some(it) = self.remove(item.id) {
                                    cmd = Some(QueueCommand::Edit(it.text));
                                }
                            }
                            if idx > 0
                                && tier != Tier::Compact
                                && small_button(ui, t, "Up", super::palette::TEXT_SECONDARY)
                                    .on_hover_text("Move earlier in the queue")
                                    .clicked()
                            {
                                self.move_up(item.id);
                            }
                            let (label, tip) = if busy {
                                ("Steer now", "Deliver into the running turn (Ctrl+Enter)")
                            } else {
                                ("Send now", "Send this follow-up now")
                            };
                            if small_button(ui, t, label, super::palette::TEAL_TEXT)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                if let Some(it) = self.remove(item.id) {
                                    cmd = Some(if busy {
                                        QueueCommand::Steer(it.text)
                                    } else {
                                        QueueCommand::Send(it.text)
                                    });
                                }
                            }
                        });
                    },
                );
            }
            if self.items.len() > MAX_ROWS {
                ui.label(
                    RichText::new(format!("+{} more", self.items.len() - MAX_ROWS))
                        .color(t.muted)
                        .size(11.0),
                );
            }
        }
        cmd
    }
}

fn row_actions_width(tier: Tier) -> f32 {
    match tier {
        Tier::Compact => 150.0,
        _ => 190.0,
    }
}

fn small_button(ui: &mut Ui, _t: &Tokens, text: &str, color: Color32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(color).size(11.0))
            .fill(super::palette::SURFACE_2)
            .stroke(Stroke::NONE)
            .corner_radius(super::palette::R_CHIP)
            .min_size(Vec2::new(0.0, 20.0)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle(ready: bool) -> QueueTick<'static> {
        QueueTick {
            busy: false,
            ready,
            run_state: Some(RunState::Idle),
            last_kind: Some("final"),
        }
    }

    fn busy() -> QueueTick<'static> {
        QueueTick {
            busy: true,
            ready: true,
            run_state: Some(RunState::Running),
            last_kind: None,
        }
    }

    #[test]
    fn enter_while_busy_queues_and_steer_needs_a_turn_id() {
        let mut q = QueueState::default();
        assert_eq!(
            q.offer(ComposerIntent::Queue, " a ", Some("t")),
            QueueOutcome::Queued
        );
        assert_eq!(
            q.offer(ComposerIntent::Steer, "b", Some("t")),
            QueueOutcome::Steer("b".into())
        );
        assert!(matches!(
            q.offer(ComposerIntent::Steer, "b", None),
            QueueOutcome::Declined { .. }
        ));
        assert_eq!(
            q.items().map(|i| i.text.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
    }

    #[test]
    fn drains_fifo_only_on_completed_to_idle_edges() {
        let mut q = QueueState::default();
        q.tick(busy());
        q.push("first");
        q.push("second");
        assert_eq!(q.tick(busy()), None, "never while busy");
        assert_eq!(q.tick(idle(true)).as_deref(), Some("first"));
        assert_eq!(q.tick(idle(true)), None, "one in flight at a time");
        assert_eq!(q.len(), 2, "head stays until the host takes it");
        q.tick(busy());
        assert_eq!(q.len(), 1, "accepted send leaves the queue");
        assert_eq!(q.tick(idle(true)).as_deref(), Some("second"));
        q.tick(busy());
        assert_eq!(q.tick(idle(true)), None);
        assert!(q.is_empty());
    }

    #[test]
    fn idle_without_a_finished_turn_never_drains() {
        let mut q = QueueState::default();
        q.push("x");
        for _ in 0..3 {
            assert_eq!(q.tick(idle(true)), None);
        }
        q.tick(busy());
        assert_eq!(q.tick(idle(false)), None, "not ready: hold");
    }

    #[test]
    fn last_turn_status_reads_host_status_and_undelivered_steers() {
        let msg = |role: &str, status: Option<&str>| {
            let mut m = ChatMessage::local(role, "x");
            m.status = status.map(str::to_string);
            m
        };
        let stopped = [msg("user", None), msg("assistant", Some("stopped"))];
        assert_eq!(last_turn_status(&stopped), Some("stopped"));
        let delivered = [msg("assistant", Some("final")), msg("user", Some("steer"))];
        assert_eq!(last_turn_status(&delivered), Some("final"));
        let lost = [
            msg("assistant", Some("final")),
            msg("user", Some("steer_undelivered")),
        ];
        assert_eq!(last_turn_status(&lost), Some("steer_undelivered"));
        assert_eq!(
            classify_outcome(None, last_turn_status(&lost), false),
            TurnOutcome::Paused(PauseCause::Stopped)
        );
        assert_eq!(last_turn_status(&[msg("system", Some("system"))]), None);
    }

    #[test]
    fn stop_error_and_review_pause_until_resumed() {
        for (tick, cause) in [
            (
                QueueTick {
                    last_kind: Some("stopped"),
                    ..idle(true)
                },
                PauseCause::Stopped,
            ),
            (
                QueueTick {
                    run_state: Some(RunState::Error),
                    ..idle(true)
                },
                PauseCause::Error,
            ),
            (
                QueueTick {
                    run_state: Some(RunState::AwaitingReview),
                    ..idle(true)
                },
                PauseCause::AwaitingReview,
            ),
        ] {
            let mut q = QueueState::default();
            q.push("next");
            q.tick(busy());
            assert_eq!(q.tick(tick), None);
            assert_eq!(q.paused(), Some(cause));
            q.tick(busy());
            assert_eq!(q.tick(idle(true)), None, "a clean edge does not unpause");
            q.resume();
            assert_eq!(q.tick(idle(true)).as_deref(), Some("next"));
        }
    }

    #[test]
    fn user_stop_or_stopping_state_pauses_even_if_the_turn_looks_final() {
        let mut q = QueueState::default();
        q.push("next");
        q.tick(busy());
        q.note_stop();
        assert_eq!(q.tick(idle(true)), None);
        assert_eq!(q.paused(), Some(PauseCause::Stopped));

        let mut q = QueueState::default();
        q.push("next");
        q.tick(QueueTick {
            run_state: Some(RunState::Stopping),
            ..busy()
        });
        assert_eq!(q.tick(idle(true)), None);
        assert_eq!(q.paused(), Some(PauseCause::Stopped));
    }

    #[test]
    fn refused_send_keeps_the_head_for_the_next_clean_edge() {
        let mut q = QueueState::default();
        q.push("first");
        q.tick(busy());
        assert_eq!(q.tick(idle(true)).as_deref(), Some("first"));
        // `sending` makes the page busy, then the host answers 409 turn_busy.
        q.tick(busy());
        assert!(q.on_rejected("first"));
        assert_eq!(q.tick(idle(true)), None, "own sending edge ignored");
        assert_eq!(q.items().next().map(|i| i.text.as_str()), Some("first"));
        assert!(!q.on_rejected("first"), "nothing in flight now");
        q.tick(busy());
        assert_eq!(q.tick(idle(true)).as_deref(), Some("first"));
    }

    #[test]
    fn reorder_remove_and_clear() {
        let mut q = QueueState::default();
        let a = q.push("a");
        let b = q.push("b");
        q.push("c");
        q.move_up(b);
        q.move_up(b);
        assert_eq!(
            q.items().map(|i| i.text.as_str()).collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
        assert_eq!(q.remove(a).map(|i| i.text), Some("a".into()));
        assert_eq!(q.len(), 2);
        q.clear();
        assert!(q.is_empty() && q.reserved_height() == 0.0);
    }

    #[test]
    fn strip_shows_count_paused_state_and_steer_while_busy() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut q = QueueState::default();
        q.push("check rsp after the loop");
        q.push("then dump g_counter");
        q.tick(busy());
        q.tick(QueueTick {
            last_kind: Some("stopped"),
            ..idle(true)
        });
        let expected_h = q.reserved_height();
        let mut used_h = 0.0;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(760.0, 400.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let top = ui.cursor().top();
                    q.show_strip(ui, &t, true, Tier::Wide);
                    used_h = ui.cursor().top() - top;
                });
            },
        );
        let painted = format!("{:?}", out.shapes);
        for s in [
            "Queued next (2)",
            "Queue paused - turn stopped",
            "Resume",
            "Steer now",
        ] {
            assert!(painted.contains(s), "strip shows {s}");
        }
        assert!(
            (used_h - expected_h).abs() < 1.0,
            "{used_h} vs {expected_h}"
        );
    }
}
