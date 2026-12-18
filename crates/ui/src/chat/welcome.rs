// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Calm empty state shown in place of the stream when the transcript is empty: a one-line
//! tagline over four starter prompts (2x2, or 1x4 in the Compact tier), centered in the view.

use super::layout::{self, Tier};
use crate::theme::Tokens;
use eframe::egui::{Align2, CursorIcon, FontId, Label, Pos2, Rect, RichText, Sense, Ui, Vec2};

const CARD_H: f32 = 74.0;
const CARD_GAP: f32 = 10.0;
/// Space between the tagline and the cards.
const TAGLINE_GAP: f32 = 18.0;
const TAGLINE: &str =
    "Agent-native development: live process control, memory inspection, and verified patching.";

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WelcomeAction {
    /// Put the prompt in the composer and focus it.
    Fill(String),
    /// Shift+click: send the prompt right away.
    Send(String),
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

/// Height of the starter grid: two rows wide, four rows Compact.
pub fn cards_height(tier: Tier) -> f32 {
    let cols = if tier == Tier::Compact { 1 } else { 2 };
    let rows = STARTERS.len().div_ceil(cols);
    rows as f32 * CARD_H + (rows.saturating_sub(1)) as f32 * CARD_GAP
}

/// Space above the tagline so the tagline and cards sit centered in a view `view_h` tall,
/// never closer than a small margin to the top (the view scrolls when it is too short).
pub fn top_pad(view_h: f32, group_h: f32, tier: Tier) -> f32 {
    let min = if tier == Tier::Compact { 16.0 } else { 24.0 };
    ((view_h - group_h) * 0.5).max(min)
}

/// Draws the welcome view in the centered column `col_w` wide inside `ui`, centered
/// vertically in the visible height `view_h`.
pub fn show(
    ui: &mut Ui,
    _t: &Tokens,
    m: &WelcomeModel,
    col_w: f32,
    view_h: f32,
) -> Option<WelcomeAction> {
    let mut action = None;
    let tier = layout::tier(ui.available_width());
    let tagline_h = ui
        .fonts(|f| {
            f.layout(
                TAGLINE.to_string(),
                FontId::proportional(13.0),
                super::palette::TEXT_SECONDARY,
                ui.available_width(),
            )
        })
        .size()
        .y;
    let group_h = tagline_h + TAGLINE_GAP + cards_height(tier);
    ui.add_space(top_pad(view_h, group_h, tier));
    ui.vertical_centered(|ui| {
        ui.add(
            Label::new(
                RichText::new(TAGLINE)
                    .color(super::palette::TEXT_SECONDARY)
                    .size(13.0),
            )
            .wrap(),
        );
    });
    ui.add_space(TAGLINE_GAP);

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
        let fill = if resp.hovered() {
            super::palette::SURFACE_2
        } else {
            super::palette::SURFACE_1
        };
        p.rect_filled(rect, super::palette::R_CARD, fill);
        let inner = rect.shrink2(Vec2::new(14.0, 11.0));
        let clip = p.with_clip_rect(rect.shrink(1.0));
        clip.text(
            inner.left_top(),
            Align2::LEFT_TOP,
            starter.title,
            FontId::proportional(13.0),
            super::palette::TEXT_HEADING,
        );
        let galley = ui.fonts(|f| {
            f.layout(
                starter.prompt.to_string(),
                FontId::proportional(11.5),
                super::palette::TEXT_SECONDARY,
                inner.width(),
            )
        });
        clip.galley(
            inner.left_top() + Vec2::new(0.0, 21.0),
            galley,
            super::palette::TEXT_SECONDARY,
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> WelcomeModel {
        WelcomeModel {
            reachable: true,
            has_project: true,
            provider_ready: true,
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
    fn welcome_group_is_centered_in_the_view_with_a_floor() {
        let wide = cards_height(Tier::Wide);
        assert_eq!(wide, 2.0 * CARD_H + CARD_GAP);
        assert_eq!(cards_height(Tier::Compact), 4.0 * CARD_H + 3.0 * CARD_GAP);
        let group = 16.0 + TAGLINE_GAP + wide;
        let pad = top_pad(600.0, group, Tier::Wide);
        assert!(
            (pad - (600.0 - group) * 0.5).abs() < 0.01,
            "space above equals space below"
        );
        assert_eq!(
            top_pad(100.0, group, Tier::Wide),
            24.0,
            "short views keep a margin"
        );
        assert_eq!(top_pad(100.0, group, Tier::Compact), 16.0);
    }

    #[test]
    fn starter_prompts_are_ascii() {
        for s in &STARTERS {
            assert!(s.title.is_ascii() && s.prompt.is_ascii());
        }
    }
}
