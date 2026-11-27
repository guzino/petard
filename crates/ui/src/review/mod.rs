// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review panel: shared projection contract (`feed`), viewport modes, and UI entry point.
//!
//! PR 0 establishes the shared DTO contract, checked-in fixtures, and module boundary while
//! preserving the existing stub visual output verbatim (zero visual change).

pub mod feed;

use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{self, Color32, CornerRadius, Frame, RichText, Stroke, Ui, Vec2};

/// Right-hand Human Review viewport mode (Focus ~92% intentionally omitted in v1 so live agent
/// control always remains visible).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewMode {
    /// 40 px vertical edge status strip; pulses on new proposed revision without forcing open.
    Collapsed,
    /// 390 px default (draggable 320..=620 px) alongside IR Graph / Agents / Console.
    #[default]
    Docked,
    /// 68% default (draggable up to leaving >= 360 px center column); 220 px Change Story + diff.
    Expanded,
}

/// Diff presentation preference inside the Human Review pane.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffLayoutPref {
    /// Hysteresis: Split at >= 660 px pane width, Unified below 560 px.
    #[default]
    Auto,
    Unified,
    Split,
}

/// Export mode requested after approving a revision.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Patch,
    Branch,
}

/// Payload for creating a human-authored constraint from the Review steer bar.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConstraintRequest {
    pub kind: feed::ConstraintKind,
    pub text: String,
}

/// Cross-surface and HTTP actions emitted by the Human Review panel (wired in Wave 1 / Wave 2).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAction {
    JumpToIrNode(String),
    JumpToConsoleOp(String),
    Approve {
        revision: u32,
        note: Option<String>,
    },
    Reject {
        revision: u32,
        reason: String,
        hunk_ids: Vec<String>,
        constraint: Option<NewConstraintRequest>,
    },
    AddConstraint(NewConstraintRequest),
    RetireConstraint(String),
    CreateSnapshot {
        note: String,
    },
    RestoreSnapshot(String),
    Export {
        revision: u32,
        mode: ExportMode,
    },
    Refresh,
}

/// PR 0 stub renderer moved verbatim from `main.rs` (zero visual change; keeps PR #62 check #27
/// intact — no IR selection state is accepted or rendered here).
pub fn draw_review_stub(ui: &mut Ui, t: &Tokens) {
    ui.label(
        RichText::new("HUMAN REVIEW")
            .strong()
            .color(t.ink)
            .size(13.0),
    );
    ui.label(
        RichText::new("Projected C Source")
            .color(t.muted)
            .size(12.0),
    );
    ui.add_space(8.0);
    // Code surface only - minimal fill for readability, no page-card nesting.
    Frame::NONE
        .fill(t.bg_elevated)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_height(160.0);
            ui.label(
                RichText::new(
                    "-  // awaiting projection\n+  // R2 loads DIFF.*.patch\n+  // Approve/Reject API TBD",
                )
                .monospace()
                .color(t.muted)
                .size(12.0),
            );
        });
    ui.add_space(10.0);
    ui.label(
        RichText::new("Projection Approve/Reject wires in R2.")
            .color(t.muted)
            .size(12.0),
    );
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let reject = egui::Button::new(
            RichText::new(format!("{}  Reject", icons::REJECT))
                .size(14.0)
                .color(t.ink),
        )
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.7)))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(110.0, 36.0));
        let approve = egui::Button::new(
            RichText::new(format!("{}  Approve", icons::APPROVE))
                .size(14.0)
                .color(Color32::WHITE),
        )
        .fill(t.purple_deep)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(120.0, 36.0));
        ui.add_enabled(false, reject);
        ui.add_enabled(false, approve);
    });
}
