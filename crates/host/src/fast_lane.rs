// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fast lane (#378): a short follow-up to a live session starts on `fast_model`.
//!
//! Plain rules, no classifier. The turn hands off to the primary model for the rest of the
//! turn on the first sign it needs more: more than [`MAX_FAST_ROUNDS`] rounds, a write, a
//! tool error, or a failed claim check. The hand-off is one-way.

use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Longest message (in characters) that counts as a short follow-up.
pub const MAX_CHARS: usize = 80;
/// Model rounds the fast model may spend before the turn hands off.
pub const MAX_FAST_ROUNDS: u32 = 2;
/// A turn that ended this recently still counts as context to follow up on.
pub const RECENT_TURN: Duration = Duration::from_secs(5 * 60);

/// Whether `text` reads as a short follow-up: under [`MAX_CHARS`], no code block.
pub fn short_follow_up(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && t.chars().count() < MAX_CHARS && !t.contains("```")
}

/// Why a turn may not start in the fast lane, or `None` when it may.
pub struct Eligibility {
    /// The Settings > Run toggle.
    pub enabled: bool,
    /// A fast model is set and differs from the primary one.
    pub distinct_fast_model: bool,
    /// The composer pinned a model or effort, for the session or this turn (#174).
    pub composer_override: bool,
    pub has_attachments: bool,
    /// A target is under debugger control.
    pub target_live: bool,
    pub last_turn_end: Option<Instant>,
}

impl Eligibility {
    pub fn allows(&self, text: &str) -> bool {
        let recent = self
            .last_turn_end
            .is_some_and(|t| t.elapsed() <= RECENT_TURN);
        self.enabled
            && self.distinct_fast_model
            && !self.composer_override
            && !self.has_attachments
            && short_follow_up(text)
            && (self.target_live || recent)
    }
}

/// Why a fast-lane turn moved to the primary model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handoff {
    /// The fast model used its round budget.
    Rounds,
    /// A workspace write or patch, `write_memory`, `project` or `spawn_agent`.
    Write(String),
    /// A tool call failed.
    ToolError(String),
    /// The fast model's answer claimed work no tool call backs.
    ClaimCheck,
}

impl Handoff {
    pub fn reason(&self) -> String {
        match self {
            Self::Rounds => format!("more than {MAX_FAST_ROUNDS} rounds"),
            Self::Write(tool) => format!("{tool} call"),
            Self::ToolError(tool) => format!("{tool} failed"),
            Self::ClaimCheck => "claim check failed".into(),
        }
    }
}

/// Tools that hand a fast-lane turn to the primary model.
pub fn is_handoff_tool(name: &str) -> bool {
    crate::provider::is_workspace_write_tool(name)
        || matches!(name, "write_memory" | "project" | "spawn_agent")
}

/// One turn's route: whether it is in the fast lane, and what happened there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lane {
    /// The turn started in the fast lane.
    pub started: bool,
    /// Rounds the fast model ran.
    pub rounds: u32,
    pub handoff: Option<Handoff>,
    /// The model each round of the turn called, in order.
    pub round_models: Vec<String>,
}

impl Lane {
    pub fn start(fast: bool) -> Self {
        Self {
            started: fast,
            ..Self::default()
        }
    }

    /// Still on the fast model.
    pub fn active(&self) -> bool {
        self.started && self.handoff.is_none()
    }

    /// Before a model round: whether it runs on the fast model. Hands off once the fast
    /// model has used its rounds.
    pub fn begin_round(&mut self) -> bool {
        if self.active() && self.rounds >= MAX_FAST_ROUNDS {
            self.hand_off(Handoff::Rounds);
        }
        if self.active() {
            self.rounds += 1;
            true
        } else {
            false
        }
    }

    /// After a tool call made in the fast lane.
    pub fn after_tool(&mut self, name: &str, ok: bool) {
        if is_handoff_tool(name) {
            self.hand_off(Handoff::Write(name.to_string()));
        } else if !ok {
            self.hand_off(Handoff::ToolError(name.to_string()));
        }
    }

    pub fn claim_check_failed(&mut self) {
        self.hand_off(Handoff::ClaimCheck);
    }

    /// Records the first hand-off only; later triggers change nothing. Returns whether this
    /// call handed off.
    pub fn hand_off(&mut self, why: Handoff) -> bool {
        if !self.active() {
            return false;
        }
        tracing::info!(
            fast_rounds = self.rounds,
            reason = %why.reason(),
            "fast lane: handing off to the primary model"
        );
        self.handoff = Some(why);
        true
    }

    /// The `route` object in the status JSON.
    pub fn json(&self, fast_model: &str, primary: &str) -> Value {
        json!({
            "lane": if !self.started { "primary" } else if self.handoff.is_some() { "handed_off" } else { "fast" },
            "fast_lane": self.started,
            "fast_rounds": self.rounds,
            "handoff_reason": self.handoff.as_ref().map(Handoff::reason),
            // The model the last round actually called, else the one the next will.
            "model": self.round_models.last().map_or(
                if self.active() { fast_model } else { primary },
                String::as_str,
            ),
            "round_models": self.round_models,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eligible() -> Eligibility {
        Eligibility {
            enabled: true,
            distinct_fast_model: true,
            composer_override: false,
            has_attachments: false,
            target_live: true,
            last_turn_end: None,
        }
    }

    #[test]
    fn short_follow_ups_to_a_live_session_take_the_fast_lane() {
        assert!(eligible().allows("continue"));
        assert!(eligible().allows("step 3 more"));
        assert!(!eligible().allows(&"x".repeat(MAX_CHARS)));
        assert!(!eligible().allows("run ```ls```"));
        assert!(!eligible().allows("   "));
        for off in [
            Eligibility {
                enabled: false,
                ..eligible()
            },
            Eligibility {
                distinct_fast_model: false,
                ..eligible()
            },
            Eligibility {
                composer_override: true,
                ..eligible()
            },
            Eligibility {
                has_attachments: true,
                ..eligible()
            },
            Eligibility {
                target_live: false,
                ..eligible()
            },
        ] {
            assert!(!off.allows("continue"));
        }
        let recent = Eligibility {
            target_live: false,
            last_turn_end: Some(Instant::now()),
            ..eligible()
        };
        assert!(recent.allows("yes, do it"));
    }

    #[test]
    fn the_lane_hands_off_once_and_for_good() {
        let mut lane = Lane::start(true);
        assert!(lane.begin_round());
        assert!(lane.begin_round());
        assert!(!lane.begin_round(), "third round goes to the primary model");
        assert_eq!(lane.handoff, Some(Handoff::Rounds));
        assert_eq!(lane.rounds, 2);

        let mut lane = Lane::start(true);
        lane.begin_round();
        lane.after_tool("read_memory", true);
        assert!(lane.active());
        lane.after_tool("workspace_patch", true);
        assert_eq!(lane.handoff, Some(Handoff::Write("workspace_patch".into())));
        lane.after_tool("get_regs", false);
        assert_eq!(
            lane.handoff,
            Some(Handoff::Write("workspace_patch".into())),
            "first wins"
        );
        assert!(!lane.begin_round());

        let mut lane = Lane::start(true);
        lane.after_tool("get_regs", false);
        assert_eq!(lane.handoff, Some(Handoff::ToolError("get_regs".into())));

        let mut lane = Lane::start(true);
        lane.claim_check_failed();
        assert_eq!(lane.json("f", "p")["handoff_reason"], "claim check failed");
        assert_eq!(lane.json("f", "p")["model"], "p");

        let mut primary = Lane::start(false);
        assert!(!primary.begin_round());
        primary.after_tool("project", true);
        assert_eq!(primary.handoff, None);
        assert_eq!(primary.json("f", "p")["lane"], "primary");
    }
}
