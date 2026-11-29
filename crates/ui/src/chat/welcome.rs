// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Calm empty state shown in place of the stream when the transcript is empty: title and
//! four starter prompts (2x2, or 1x4 in the Compact tier). Readiness and the live target
//! live on the composer footer, beside the model pill.

use super::layout::{self, Tier};
use crate::theme::Tokens;
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Label, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};

const CARD_H: f32 = 74.0;
const CARD_GAP: f32 = 10.0;

pub struct Starter {
    pub title: &'static str,
    pub prompt: &'static str,
}

pub const STARTERS: [Starter; 4] = [
    Starter {
        title: "Map & Audit Memory",
        prompt: "Inspect mapped regions, flag rwxp or JIT segments, and summarize the stack and heap layout.",
    },
    Starter {
        title: "Explain Stop / Crash",
        prompt: "Read $rip, $rsp, $rbp and the top 64 bytes of stack to diagnose why the target stopped.",
    },
    Starter {
        title: "Patch with Live Proof",
        prompt: "Reproduce the bug under the debugger, verify the fix in memory, and propose a tested diff.",
    },
    Starter {
        title: "Guard Sensitive Globals",
        prompt: "Review recent agent memory ops and suggest Memory Guards for critical addresses.",
    },
];

#[derive(Debug, Clone)]
pub struct WelcomeModel {
    pub reachable: bool,
    pub has_project: bool,
    pub provider_ready: bool,
    pub model_label: String,
    pub surface_label: String,
    pub target_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WelcomeAction {
    /// Put the prompt in the composer and focus it.
    Fill(String),
    /// Shift+click: send the prompt right away.
    Send(String),
    InitChat,
    OpenConnectionSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Offline,
    NoSession,
    KeyNeeded,
    Ready,
}

pub fn readiness(m: &WelcomeModel) -> Readiness {
    if !m.reachable {
        Readiness::Offline
    } else if !m.has_project {
        Readiness::NoSession
    } else if !m.provider_ready {
        Readiness::KeyNeeded
    } else {
        Readiness::Ready
    }
}

/// Starter card rects for a column `col_w` wide starting at `origin` (2x2, or 1x4 Compact).
pub fn card_rects(origin: Pos2, col_w: f32, tier: Tier) -> Vec<Rect> {
    let cols = if tier == Tier::Compact { 1 } else { 2 };
    let card_w = (col_w - CARD_GAP * (cols - 1) as f32) / cols as f32;
    (0..STARTERS.len())
        .map(|i| {
            let (row, col) = (i / cols, i % cols);
            Rect::from_min_size(
                origin
                    + Vec2::new(
                        col as f32 * (card_w + CARD_GAP),
                        row as f32 * (CARD_H + CARD_GAP),
                    ),
                Vec2::new(card_w, CARD_H),
            )
        })
        .collect()
}

/// Draws the welcome view in the centered column `col_w` wide inside `ui`.
pub fn show(ui: &mut Ui, t: &Tokens, m: &WelcomeModel, col_w: f32) -> Option<WelcomeAction> {
    let mut action = None;
    let tier = layout::tier(ui.available_width());
    ui.add_space(if tier == Tier::Compact { 16.0 } else { 40.0 });
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("Petard").color(t.ink).strong().size(18.0));
        ui.add_space(4.0);
        ui.add(
            Label::new(
                RichText::new("Agent-native debugging, memory inspection, and verified patching.")
                    .color(t.muted)
                    .size(12.5),
            )
            .wrap(),
        );
        ui.add_space(14.0);
    });
    ui.add_space(18.0);

    let rects = {
        let origin = Pos2::new(ui.max_rect().center().x - col_w * 0.5, ui.cursor().top());
        card_rects(origin, col_w, tier)
    };
    let total_h = rects.last().map(|r| r.bottom()).unwrap_or(0.0) - ui.cursor().top();
    ui.allocate_exact_size(
        Vec2::new(ui.available_width(), total_h.max(0.0)),
        Sense::hover(),
    );
    let ready = readiness(m) == Readiness::Ready;
    for (i, (starter, rect)) in STARTERS.iter().zip(rects).enumerate() {
        let resp = ui
            .interact(rect, ui.id().with(("agents_starter", i)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(if ready {
                "Click to edit in the composer, Shift+click to send"
            } else {
                "Click to put this prompt in the composer"
            });
        let p = ui.painter();
        let border = if resp.hovered() {
            t.purple.gamma_multiply(0.65)
        } else {
            Color32::TRANSPARENT
        };
        p.rect(
            rect,
            CornerRadius::same(8),
            t.bg_chrome,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let inner = rect.shrink2(Vec2::new(12.0, 10.0));
        let clip = p.with_clip_rect(rect.shrink(1.0));
        clip.text(
            inner.left_top(),
            Align2::LEFT_TOP,
            starter.title,
            FontId::proportional(12.5),
            t.ink,
        );
        let galley = ui.fonts(|f| {
            f.layout(
                starter.prompt.to_string(),
                FontId::proportional(11.0),
                t.muted,
                inner.width(),
            )
        });
        clip.galley(inner.left_top() + Vec2::new(0.0, 20.0), galley, t.muted);
        if resp.clicked() {
            let shift = ui.input(|i| i.modifiers.shift);
            action = Some(if shift && ready {
                WelcomeAction::Send(starter.prompt.to_string())
            } else {
                WelcomeAction::Fill(starter.prompt.to_string())
            });
        }
    }
    action
}

/// Footer chip beside the model pill. The label does not repeat the model name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChip {
    pub kind: Readiness,
    pub label: String,
    pub tooltip: String,
    pub action: Option<WelcomeAction>,
}

pub fn status_chip(m: &WelcomeModel) -> StatusChip {
    match readiness(m) {
        Readiness::Offline => StatusChip {
            kind: Readiness::Offline,
            label: "Offline".into(),
            tooltip: format!(
                "Surface offline ({}). Click to open Connection settings.",
                m.surface_label
            ),
            action: Some(WelcomeAction::OpenConnectionSettings),
        },
        Readiness::NoSession => StatusChip {
            kind: Readiness::NoSession,
            label: "No session".into(),
            tooltip: "Session not initialized. Click to start a chat session.".into(),
            action: Some(WelcomeAction::InitChat),
        },
        Readiness::KeyNeeded => StatusChip {
            kind: Readiness::KeyNeeded,
            label: "API key needed".into(),
            tooltip: format!("Provider {} needs an API key.", m.model_label),
            action: None,
        },
        Readiness::Ready => {
            let target = m
                .target_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("No target attached yet")
                .to_string();
            StatusChip {
                kind: Readiness::Ready,
                label: target.clone(),
                tooltip: format!("Ready. {target}"),
                action: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> WelcomeModel {
        WelcomeModel {
            reachable: true,
            has_project: true,
            provider_ready: true,
            model_label: "grok-4".into(),
            surface_label: "127.0.0.1:7410".into(),
            target_label: None,
        }
    }

    #[test]
    fn readiness_is_honest_about_each_blocker() {
        let mut m = model();
        assert_eq!(readiness(&m), Readiness::Ready);
        m.provider_ready = false;
        assert_eq!(readiness(&m), Readiness::KeyNeeded);
        m.has_project = false;
        assert_eq!(readiness(&m), Readiness::NoSession);
        m.reachable = false;
        assert_eq!(readiness(&m), Readiness::Offline);
    }

    #[test]
    fn status_chip_keeps_the_model_name_out_of_the_label() {
        let ready = status_chip(&model());
        assert_eq!(ready.kind, Readiness::Ready);
        assert_eq!(ready.label, "No target attached yet");
        assert!(!ready.label.contains("grok-4"));
        assert!(ready.tooltip.contains("No target attached yet"));
        assert!(ready.action.is_none());

        let mut attached = model();
        attached.target_label = Some("pid 40 hello".into());
        assert_eq!(status_chip(&attached).label, "pid 40 hello");

        let mut key = model();
        key.provider_ready = false;
        let chip = status_chip(&key);
        assert_eq!(chip.kind, Readiness::KeyNeeded);
        assert_eq!(chip.label, "API key needed");
        assert!(!chip.label.contains("grok-4"));
        assert!(chip.tooltip.contains("grok-4"));

        let mut offline = model();
        offline.reachable = false;
        let chip = status_chip(&offline);
        assert_eq!(chip.label, "Offline");
        assert_eq!(chip.action, Some(WelcomeAction::OpenConnectionSettings));
        assert!(chip.tooltip.contains("127.0.0.1:7410"));

        let mut session = model();
        session.has_project = false;
        let chip = status_chip(&session);
        assert_eq!(chip.label, "No session");
        assert_eq!(chip.action, Some(WelcomeAction::InitChat));
    }

    #[test]
    fn starter_grid_is_2x2_wide_and_1x4_compact_within_the_column() {
        let origin = Pos2::new(100.0, 0.0);
        let wide = card_rects(origin, 760.0, Tier::Wide);
        assert_eq!(wide[0].top(), wide[1].top());
        assert!(wide[0].right() <= wide[1].left());
        assert!(wide[2].top() > wide[0].bottom());
        let compact = card_rects(origin, 359.0, Tier::Compact);
        for pair in compact.windows(2) {
            assert!(pair[0].bottom() <= pair[1].top());
            assert_eq!(pair[0].left(), pair[1].left());
        }
        for r in wide.iter().chain(compact.iter()) {
            assert!(r.left() >= origin.x && r.right() <= origin.x + 760.0 + 0.01);
        }
    }

    #[test]
    fn starter_prompts_are_ascii() {
        for s in &STARTERS {
            assert!(s.title.is_ascii() && s.prompt.is_ascii());
        }
    }
}
