// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Follow-up queue and mid-turn steer, fed by composer intents while a turn is busy.
//!
//! Interface only for now: nothing is accepted, so the composer keeps the draft. The UI-side
//! FIFO (strict completed -> idle drain) and native steer fill this in without touching
//! `chat/mod.rs`.

use super::ComposerIntent;
use crate::theme::Tokens;
use eframe::egui::Ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueOutcome {
    /// Taken by the queue or sent as a steer; the composer clears the draft.
    #[allow(dead_code)]
    Accepted,
    /// Not handled; the composer keeps the draft and shows `reason`.
    Declined { reason: &'static str },
}

#[derive(Debug, Default)]
pub struct QueueState {}

impl QueueState {
    /// Offers a busy-turn `Queue` or `Steer` intent with the draft text.
    pub fn offer(&mut self, intent: ComposerIntent, _text: &str) -> QueueOutcome {
        let reason = match intent {
            ComposerIntent::Steer => "Steering a running turn is not available yet.",
            _ => "Queueing a follow-up is not available yet.",
        };
        QueueOutcome::Declined { reason }
    }

    /// Height the queued follow-up strip will take this frame.
    pub fn reserved_height(&self) -> f32 {
        0.0
    }

    pub fn show_strip(&mut self, _ui: &mut Ui, _t: &Tokens) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_declines_so_the_draft_is_kept() {
        let mut q = QueueState::default();
        for intent in [ComposerIntent::Queue, ComposerIntent::Steer] {
            assert!(matches!(
                q.offer(intent, "next"),
                QueueOutcome::Declined { .. }
            ));
        }
        assert_eq!(q.reserved_height(), 0.0);
    }
}
