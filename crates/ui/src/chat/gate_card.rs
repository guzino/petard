// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Inline Mutation Gate band drawn between the stream and the composer.
//!
//! Interface only for now: `show` draws nothing and reports no action. The band (before /
//! proposed diff, guard hits, `Approve (F10)` / `Reject` / `Inspect in Memory`) fills this in
//! without touching `chat/mod.rs`.

use crate::theme::Tokens;
use crate::transport::RunSnapshot;
use eframe::egui::Ui;

/// What the user chose on the gate band. Approvals go through `transport` so `F10` and the
/// button can never both dispatch for one pause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateAction {}

/// Height the band will take this frame, so the page can reserve it before the stream.
pub fn reserved_height(_run: Option<&RunSnapshot>, _col_w: f32) -> f32 {
    0.0
}

pub fn show(_ui: &mut Ui, _t: &Tokens, _run: Option<&RunSnapshot>) -> Option<GateAction> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_reserves_nothing() {
        assert_eq!(reserved_height(None, 760.0), 0.0);
    }
}
