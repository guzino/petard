// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bottom Bar App Control: run-state DTOs, `(epoch, seq)` ordering, state-to-enable matrix,
//! `/api/host/run/*` HTTP client, Painter glyphs, inline popovers, shortcuts, and responsive bar.

use crate::settings::StopBehavior;
use crate::theme::{Tokens, ZONE_GAP};
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Frame, Key, Layout, Margin, Order,
    Painter, Pos2, Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind, Ui, Vec2,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FOOTER_HEIGHT: f32 = 50.0;
const ROUND_RING_SIZE: f32 = 16.0;
const ROUND_RING_RADIUS: f32 = 6.0;
const PRESSED_FLASH_MS: u128 = 150;
const ROUND_METER_TOOLTIP: &str = "Model rounds used of this turn's budget. Turns usually finish before the budget; this is not a time or completion estimate.";

/// Hit square shared by every bottom-bar transport button, Stop included.
const TRANSPORT_BTN: f32 = 30.0;
/// Stop square edge. Matches the 13 pt Play triangle height so the solid square reads at the
/// same optical size as the Reset, Pause, Play, Step and Fast-Forward glyphs (12-14 pt extents).
const STOP_GLYPH_SIDE: f32 = 13.0;

// Section 2 exact visual palette constants.
const COLOR_ICON_HOVER_FILL: Color32 = Color32::from_rgb(0x1A, 0x20, 0x30);
const COLOR_ICON_PRESSED_FILL: Color32 = Color32::from_rgb(0x24, 0x2C, 0x42);
const COLOR_CONTROL_FILL: Color32 = Color32::from_rgb(0x11, 0x15, 0x1E);
const COLOR_CONTROL_BORDER: Color32 = Color32::from_rgb(0x27, 0x2E, 0x3D);
const COLOR_CONTROL_BORDER_HOVER: Color32 = Color32::from_rgb(0x3A, 0x44, 0x5A);
const COLOR_STOP_HOVER_FILL: Color32 = Color32::from_rgb(0x1D, 0x13, 0x18);
const COLOR_METER_TRACK: Color32 = Color32::from_rgb(0x22, 0x27, 0x36);

const COLOR_PLAY_ENABLED: Color32 = Color32::from_rgb(0x8B, 0x5C, 0xF6);
const COLOR_PLAY_HOVER: Color32 = Color32::from_rgb(0xA7, 0x8B, 0xFA);
const COLOR_PLAY_DISABLED: Color32 = Color32::from_rgb(0x5B, 0x44, 0x9C);

const COLOR_DOT_RUNNING: Color32 = Color32::from_rgb(0x34, 0xD3, 0x99);
const COLOR_DOT_PURPLE: Color32 = Color32::from_rgb(0x8B, 0x5C, 0xF6);
const COLOR_DOT_AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
const COLOR_DOT_IDLE: Color32 = Color32::from_rgb(0x6B, 0x72, 0x80);
const COLOR_DOT_RED: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);

static REQ_COUNTER: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// DTOs matching `docs/bottom-bar-plan.md` Section 3.3
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    #[default]
    Idle,
    Running,
    Pausing,
    Paused,
    AwaitingReview,
    Stopping,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSubstate {
    Starting,
    Stepping,
    FastForward,
    WaitingModel,
    WaitingTool,
    Interrupting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepMode {
    #[default]
    SemanticStep,
    ToolStep,
    MutationGate,
}

impl StepMode {
    pub const ALL: [StepMode; 3] = [
        StepMode::SemanticStep,
        StepMode::ToolStep,
        StepMode::MutationGate,
    ];

    pub fn wire_name(self) -> &'static str {
        match self {
            StepMode::SemanticStep => "semantic_step",
            StepMode::ToolStep => "tool_step",
            StepMode::MutationGate => "mutation_gate",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StepMode::SemanticStep => "Semantic Step",
            StepMode::ToolStep => "Tool Step",
            StepMode::MutationGate => "Mutation Gate",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            StepMode::SemanticStep => "Step to the next new fact or change",
            StepMode::ToolStep => "Step one tool call",
            StepMode::MutationGate => "Approve every memory, register, source or process change",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    User,
    Step,
    MutationGate,
    Proposal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseBoundary {
    Pre,
    Post,
    RoundEnd,
}

impl PauseBoundary {
    pub fn prefix(self) -> &'static str {
        match self {
            PauseBoundary::Pre => "before",
            PauseBoundary::Post => "after",
            PauseBoundary::RoundEnd => "at round end",
        }
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_null_default_budget<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?.unwrap_or_else(default_budget))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseInfo {
    pub reason: PauseReason,
    pub boundary: PauseBoundary,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub intrusive: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub summary: String,
    #[serde(default)]
    pub args_detail: Option<String>,
    /// Structured preview of a gated `write_memory` (M1.4); absent on older hosts.
    #[serde(default)]
    pub memory_preview: Option<MemoryPreview>,
}

/// Fault-safe preview of a gated `write_memory`: `before_hex` is missing (with
/// `before_error`) when the before-read failed, and `proposed_hex` is capped at 4 KiB.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPreview {
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub addr: u64,
    #[serde(default)]
    pub addr_hex: String,
    #[serde(default)]
    pub len: usize,
    #[serde(default)]
    pub proposed_hex: String,
    #[serde(default)]
    pub before_hex: Option<String>,
    #[serde(default)]
    pub before_error: Option<String>,
    #[serde(default)]
    pub truncated: Option<bool>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub perms: Option<String>,
    #[serde(default)]
    pub guard_hits: Vec<String>,
}

impl MemoryPreview {
    pub fn is_truncated(&self) -> bool {
        self.truncated == Some(true)
    }
}

fn default_budget() -> u32 {
    8
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundsInfo {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub used: u32,
    #[serde(
        default = "default_budget",
        deserialize_with = "deserialize_null_default_budget"
    )]
    pub budget: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub nudge: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub host_local: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub r#final: bool,
}

impl Default for RoundsInfo {
    fn default() -> Self {
        Self {
            used: 0,
            budget: default_budget(),
            nudge: 0,
            host_local: 0,
            r#final: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummaryInfo {
    #[serde(default)]
    pub revision: Option<u32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub queued_rejections: u32,
}

/// Summary of a coordinated worker agent run surfaced in `/status`, `/events/agent_state`,
/// and `ChatMessage.delegations`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunSummary {
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub task_summary: String,
    #[serde(default)]
    pub holds_debugger_lease: bool,
    #[serde(default)]
    pub active_tool: Option<String>,
    #[serde(default)]
    pub rounds_used: u32,
    #[serde(default)]
    pub rounds_budget: u32,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default)]
    pub evidence_node_ids: Vec<String>,
}

/// Active exclusive debugger lease holder reported by `petard-host` and `petard-control`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebuggerLeaseView {
    #[serde(default)]
    pub holder_agent_id: String,
    #[serde(default)]
    pub lease_epoch: u64,
    #[serde(default)]
    pub acquired_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub epoch: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub seq: u64,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub state: RunState,
    #[serde(default)]
    pub substate: Option<RunSubstate>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub mode: StepMode,
    /// Host-wide default for projects without their own mode; absent on hosts before PR-S3.
    #[serde(default)]
    pub default_mode: Option<StepMode>,
    /// Host turn policy; absent on hosts before `POST /run/policy`.
    #[serde(default)]
    pub hard_break_on_fix_loop_close: Option<bool>,
    #[serde(default)]
    pub pause_id: Option<u64>,
    #[serde(default)]
    pub pause: Option<PauseInfo>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub pending_calls: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub rounds: RoundsInfo,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub review: ReviewSummaryInfo,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub live_targets: u32,
    #[serde(default)]
    pub last_instruction_preview: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub guard: Option<String>,
    #[serde(default)]
    pub agents: Vec<AgentRunSummary>,
    #[serde(default)]
    pub debugger_lease: Option<DebuggerLeaseView>,
}

impl RunSnapshot {
    pub fn has_active_turn(&self) -> bool {
        matches!(
            self.state,
            RunState::Running | RunState::Pausing | RunState::Paused
        )
    }

    pub fn never_run(&self) -> bool {
        self.turn_id.is_none() && self.rounds.used == 0 && !self.rounds.r#final
    }

    pub fn meter_ratio(&self) -> f32 {
        if self.never_run() || self.rounds.budget == 0 {
            0.0
        } else {
            (self.rounds.used as f32 / self.rounds.budget as f32).clamp(0.0, 1.0)
        }
    }

    pub fn meter_color(&self) -> Color32 {
        let raw_ratio = if self.rounds.budget == 0 {
            0.0
        } else {
            self.rounds.used as f32 / self.rounds.budget as f32
        };
        let base = if raw_ratio >= 1.0 {
            COLOR_DOT_RED
        } else if raw_ratio >= 0.75 {
            COLOR_DOT_AMBER
        } else {
            COLOR_DOT_PURPLE
        };
        if self.rounds.r#final {
            base.gamma_multiply(0.55)
        } else {
            base
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Store & `(epoch, seq)` Monotonicity
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRunView {
    Offline {
        reason: String,
    },
    Legacy {
        status: String,
        last_error: Option<String>,
    },
    ParseError {
        detail: String,
    },
    Live(Box<RunSnapshot>),
}

impl Default for HostRunView {
    fn default() -> Self {
        Self::Offline {
            reason: "not polled yet".into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunControlStore {
    pub view: HostRunView,
    pub last_notice: Option<(String, bool)>, // (message, is_error)
}

impl RunControlStore {
    /// Applies a `RunSnapshot` from WS `agent_state`, `/status`, or a `/run/*` response.
    /// Returns `true` when accepted, `false` when dropped as stale/duplicate.
    pub fn apply_run_snapshot(&mut self, incoming: RunSnapshot) -> bool {
        if let HostRunView::Live(current) = &self.view {
            if !incoming.epoch.is_empty() && incoming.epoch != current.epoch {
                // New host epoch resets sequence ordering.
                self.view = HostRunView::Live(Box::new(incoming));
                return true;
            }
            if incoming.epoch == current.epoch && incoming.seq <= current.seq {
                return false;
            }
        }
        self.view = HostRunView::Live(Box::new(incoming));
        true
    }

    /// Applies raw JSON returned by `GET /api/host/status` (or the direct host's `/status`).
    pub fn apply_status_value(&mut self, value: &Value) {
        if let Some(run_val) = value.get("run").filter(|v| !v.is_null()) {
            match serde_json::from_value::<RunSnapshot>(run_val.clone()) {
                Ok(mut run) => {
                    // Fall back to top-level `last_error` if host omitted it inside `run`.
                    if run.last_error.is_none() {
                        run.last_error = value
                            .get("last_error")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                    }
                    if run.agents.is_empty() {
                        if let Some(arr) = value.get("agents").and_then(|v| v.as_array()) {
                            run.agents = arr
                                .iter()
                                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                                .collect();
                        }
                    }
                    if run.debugger_lease.is_none() {
                        if let Some(lease_val) = value.get("debugger_lease") {
                            run.debugger_lease = serde_json::from_value(lease_val.clone()).ok();
                        }
                    }
                    self.apply_run_snapshot(run);
                }
                Err(err) => {
                    let detail = err.to_string();
                    eprintln!("[petard-ui] failed to parse status.run: {detail}");
                    self.view = HostRunView::ParseError {
                        detail: detail.clone(),
                    };
                    self.set_notice(format!("Run state parse error: {detail}"), true);
                }
            }
            return;
        }
        // Host responded without `run` -> older host binary (legacy fallback).
        let status = value
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("idle")
            .to_string();
        let last_error = value
            .get("last_error")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        self.view = HostRunView::Legacy { status, last_error };
    }

    pub fn mark_offline(&mut self, reason: impl Into<String>) {
        self.view = HostRunView::Offline {
            reason: reason.into(),
        };
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.last_notice = Some((msg.into(), is_error));
    }

    pub fn clear_notice(&mut self) {
        self.last_notice = None;
    }
}

/// Parses a status fixture JSON (matching either live, legacy, or offline payloads) into `HostRunView`.
#[cfg(test)]
pub fn parse_status_fixture(raw: &str) -> HostRunView {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return HostRunView::Offline {
            reason: "invalid json".into(),
        };
    };
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) && val.get("run").is_none() {
        let reason = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("host offline")
            .to_string();
        return HostRunView::Offline { reason };
    }
    let mut store = RunControlStore::default();
    store.apply_status_value(&val);
    store.view
}

// ---------------------------------------------------------------------------
// Pure State-to-Enable Matrix (Section 1.6 & 2.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSlot {
    pub enabled: bool,
    pub tooltip: String,
}

impl ControlSlot {
    fn on(tooltip: impl Into<String>) -> Self {
        Self {
            enabled: true,
            tooltip: tooltip.into(),
        }
    }

    fn off(tooltip: impl Into<String>) -> Self {
        Self {
            enabled: false,
            tooltip: tooltip.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlMatrix {
    pub reset: ControlSlot,
    pub pause: ControlSlot,
    pub play: ControlSlot,
    pub step: ControlSlot,
    pub fast_forward: ControlSlot,
    pub stop: ControlSlot,
    pub mode_dropdown: ControlSlot,
}

pub fn compute_control_matrix(view: &HostRunView) -> ControlMatrix {
    match view {
        HostRunView::Offline { reason } => {
            let tip = format!("Host offline ({reason})");
            ControlMatrix {
                reset: ControlSlot::off(tip.clone()),
                pause: ControlSlot::off(tip.clone()),
                play: ControlSlot::off(tip.clone()),
                step: ControlSlot::off(tip.clone()),
                fast_forward: ControlSlot::off(tip.clone()),
                stop: ControlSlot::off(tip.clone()),
                mode_dropdown: ControlSlot::off(tip),
            }
        }
        HostRunView::Legacy { .. } => {
            let tip = "Host too old (upgrade petard-host for run control)";
            ControlMatrix {
                reset: ControlSlot::off(tip),
                pause: ControlSlot::off(tip),
                play: ControlSlot::off(tip),
                step: ControlSlot::off(tip),
                fast_forward: ControlSlot::off(tip),
                stop: ControlSlot::off(tip),
                mode_dropdown: ControlSlot::off(tip),
            }
        }
        HostRunView::ParseError { detail } => {
            let tip = format!("Run state parse error: {detail}");
            ControlMatrix {
                reset: ControlSlot::off(tip.clone()),
                pause: ControlSlot::off(tip.clone()),
                play: ControlSlot::off(tip.clone()),
                step: ControlSlot::off(tip.clone()),
                fast_forward: ControlSlot::off(tip.clone()),
                stop: ControlSlot::off(tip.clone()),
                mode_dropdown: ControlSlot::off(tip),
            }
        }
        HostRunView::Live(run) => {
            let stopping = run.state == RunState::Stopping;
            let active_turn = run.has_active_turn();
            let intrusive_pause = run.state == RunState::Paused
                && run.mode == StepMode::MutationGate
                && run.pause.as_ref().is_some_and(|p| p.intrusive);

            // Reset
            let reset = if stopping {
                ControlSlot::off("Stopping in progress")
            } else if run.turn_id.is_some()
                || active_turn
                || run.live_targets > 0
                || run.rounds.used > 0
            {
                ControlSlot::on("Reset session (Ctrl+Shift+F5)")
            } else {
                ControlSlot::off("Nothing to reset (idle, no live targets, 0 rounds)")
            };

            // Pause
            let pause = match run.state {
                RunState::Running => ControlSlot::on("Pause at next boundary (F6)"),
                RunState::Pausing => ControlSlot::off("Pausing at next boundary..."),
                RunState::Paused => ControlSlot::off("Already paused"),
                RunState::Stopping => ControlSlot::off("Stopping in progress"),
                RunState::Idle | RunState::AwaitingReview | RunState::Error => {
                    ControlSlot::off("No running turn to pause")
                }
            };

            // Play
            let play = match run.state {
                RunState::Paused => {
                    if intrusive_pause {
                        ControlSlot::on("Approve and continue to the next change (F5)")
                    } else {
                        ControlSlot::on("Resume execution (F5)")
                    }
                }
                RunState::Idle | RunState::AwaitingReview => {
                    ControlSlot::on("Start a turn: type an instruction (F5)")
                }
                RunState::Running => ControlSlot::off("Turn is already running"),
                RunState::Pausing => ControlSlot::off("Waiting for turn to pause"),
                RunState::Stopping => ControlSlot::off("Stopping in progress"),
                RunState::Error => {
                    ControlSlot::off("Turn failed: check error or send a new instruction")
                }
            };

            // Step
            let step = match run.state {
                RunState::Paused => {
                    if intrusive_pause {
                        let detail = run
                            .pause
                            .as_ref()
                            .map(format_pause_action_detail)
                            .unwrap_or_else(|| "pending op".into());
                        ControlSlot::on(format!("Approve and run once: {detail} (F10)"))
                    } else {
                        ControlSlot::on(format!("Step once ({}) (F10)", run.mode.label()))
                    }
                }
                RunState::Running => ControlSlot::on(format!(
                    "Pause after current unit ({}) (F10)",
                    run.mode.label()
                )),
                RunState::Pausing => ControlSlot::off("Waiting for turn to pause"),
                RunState::Stopping => ControlSlot::off("Stopping in progress"),
                RunState::Idle | RunState::AwaitingReview | RunState::Error => {
                    ControlSlot::off("Paused or running only: start a turn first")
                }
            };

            // Fast-Forward (locked decision: disabled in Mutation Gate with tooltip)
            let fast_forward = if run.mode == StepMode::MutationGate {
                ControlSlot::off(
                    "Disabled in Mutation Gate: intrusive changes always need your approval",
                )
            } else {
                match run.state {
                    RunState::Running | RunState::Paused => {
                        ControlSlot::on("Fast-Forward to proposal (Ctrl+F5)")
                    }
                    RunState::Pausing => ControlSlot::off("Waiting for turn to pause"),
                    RunState::Stopping => ControlSlot::off("Stopping in progress"),
                    RunState::Idle | RunState::AwaitingReview | RunState::Error => {
                        ControlSlot::off("Start or pause a turn to fast-forward")
                    }
                }
            };

            // Stop Session
            let stop = if stopping {
                ControlSlot::off("Stopping in progress")
            } else if active_turn || run.live_targets > 0 {
                if run.live_targets > 0 && active_turn {
                    ControlSlot::on("Stop session: keep or kill live target (Shift+F5)")
                } else if run.live_targets > 0 {
                    ControlSlot::on("Kill and detach live target(s) (Shift+F5)")
                } else {
                    ControlSlot::on("Stop active turn (Shift+F5)")
                }
            } else {
                ControlSlot::off("No active turn or live target")
            };

            // Step Mode dropdown (always allowed in any Live state)
            let mode_dropdown = ControlSlot::on(format!(
                "Step Mode: {} - {}",
                run.mode.label(),
                run.mode.description()
            ));

            ControlMatrix {
                reset,
                pause,
                play,
                step,
                fast_forward,
                stop,
                mode_dropdown,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard Shortcuts (Section 2.3 — pure decision function for unit tests)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportShortcut {
    Play,
    Pause,
    Step,
    FastForward,
    Stop,
    Reset,
    ClosePopover,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TransportShortcutInput {
    pub has_open_overlay: bool,
    /// A chat popover (composer mode menu, later `/` and `@`) was open last frame; its own
    /// `Esc` handling wins so one press never closes it and a bottom-bar overlay together.
    pub chat_popover_open: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub key_f5: bool,
    pub key_f6: bool,
    pub key_f10: bool,
    pub key_esc: bool,
}

/// Text focus is deliberately not an input: F5 / F6 / F10 (with modifiers) fire while a
/// `TextEdit` is focused, so `Approve (F10)` works from the chat composer, and no text widget
/// uses them. Letter chords live in other handlers that stay gated on text focus.
pub fn decide_transport_shortcut(inp: TransportShortcutInput) -> Option<TransportShortcut> {
    if inp.key_esc && inp.chat_popover_open {
        return None;
    }
    if inp.key_esc && inp.has_open_overlay {
        return Some(TransportShortcut::ClosePopover);
    }
    if inp.key_f5 {
        if inp.ctrl && inp.shift {
            return Some(TransportShortcut::Reset);
        }
        if inp.ctrl {
            return Some(TransportShortcut::FastForward);
        }
        if inp.shift {
            return Some(TransportShortcut::Stop);
        }
        return Some(TransportShortcut::Play);
    }
    if inp.key_f6 {
        return Some(TransportShortcut::Pause);
    }
    if inp.key_f10 {
        return Some(TransportShortcut::Step);
    }
    None
}

// ---------------------------------------------------------------------------
// HTTP Commands (`POST /api/host/run/control`, `/api/host/run/mode`, Reset+Restore)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopTargetOption {
    Keep,
    Kill,
}

impl StopTargetOption {
    fn as_str(self) -> &'static str {
        match self {
            StopTargetOption::Keep => "keep",
            StopTargetOption::Kill => "kill",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction {
    Pause,
    Resume,
    Step,
    FastForward,
    Stop(StopTargetOption),
    Reset,
}

impl ControlAction {
    fn wire_name(self) -> &'static str {
        match self {
            ControlAction::Pause => "pause",
            ControlAction::Resume => "resume",
            ControlAction::Step => "step",
            ControlAction::FastForward => "fast_forward",
            ControlAction::Stop(_) => "stop",
            ControlAction::Reset => "reset",
        }
    }
}

/// Generates a unique UUID-v4-formatted request ID without adding extra crate dependencies.
pub fn next_request_id() -> String {
    let seq = REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let hi = splitmix64(nanos ^ (pid.wrapping_shl(32)) ^ seq);
    let lo = splitmix64(hi ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&hi.to_be_bytes());
    b[8..].copy_from_slice(&lo.to_be_bytes());
    // Set RFC 4122 version 4 and variant 10xx bits.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Builds the JSON request body for `POST /api/host/run/control` per Section 3.1.
pub fn build_control_payload(
    action: ControlAction,
    run: &RunSnapshot,
    request_id: String,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("action".into(), json!(action.wire_name()));
    obj.insert("request_id".into(), json!(request_id));
    if let Some(tid) = run.turn_id.as_deref() {
        obj.insert("turn_id".into(), json!(tid));
    }
    match action {
        ControlAction::Resume => {
            if let Some(pid) = run.pause_id {
                obj.insert("pause_id".into(), json!(pid));
            }
        }
        ControlAction::Step | ControlAction::FastForward => {
            if run.state == RunState::Paused {
                if let Some(pid) = run.pause_id {
                    obj.insert("pause_id".into(), json!(pid));
                }
            }
        }
        ControlAction::Stop(target) => {
            obj.insert("options".into(), json!({ "target": target.as_str() }));
        }
        ControlAction::Pause | ControlAction::Reset => {}
    }
    Value::Object(obj)
}

fn secret_field(body: &Value) -> bool {
    body.get("api_key").is_some() || body.get("key").is_some() || body.get("token").is_some()
}

fn get_host_json(surface_path: &str, host_path: &str) -> Result<Value, String> {
    let urls = crate::endpoints::current().candidates(surface_path, host_path);
    let mut last_err = "unreachable".to_string();
    for (_, url) in urls {
        match ureq::get(&url).timeout(Duration::from_secs(10)).call() {
            Ok(resp) => {
                return resp
                    .into_json::<Value>()
                    .map_err(|e| format!("bad JSON: {e}"));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let val = resp.into_json::<Value>().unwrap_or(Value::Null);
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request rejected");
                return Err(format!("HTTP {code}: {err}"));
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

/// `GET /api/host/model`. The value is the public view; callers must not read an `api_key`.
pub fn get_model() -> Result<Value, String> {
    get_host_json("/api/host/model", "/model")
}

/// `POST /api/host/model`. Refuses a body that carries a secret field.
pub fn post_model(body: &Value) -> Result<(u16, Value), String> {
    if secret_field(body) {
        return Err("refusing to send a secret field".into());
    }
    post_host_json("/api/host/model", "/model", body.clone())
}

/// `POST /api/host/model/test`. The host answers with a status line and no key.
pub fn post_model_test() -> Result<(u16, Value), String> {
    post_host_json("/api/host/model/test", "/model/test", json!({}))
}

/// `POST /api/host/model/key` with `clear: true`.
pub fn post_model_key_clear() -> Result<(u16, Value), String> {
    post_host_json(
        "/api/host/model/key",
        "/model/key",
        json!({ "clear": true }),
    )
}

/// `POST /api/host/model/key`. Takes ownership of the key so the caller can drop its copy.
/// The returned error never includes the key text.
pub fn post_model_key(mut key: String) -> Result<(u16, Value), String> {
    let trimmed = key.trim().to_string();
    key.clear();
    key.shrink_to_fit();
    drop(key);
    if trimmed.is_empty() {
        return Err("api_key is empty".into());
    }
    let result = post_host_json(
        "/api/host/model/key",
        "/model/key",
        json!({ "api_key": trimmed.clone() }),
    );
    match result {
        Ok((code, val)) => {
            if response_echoes_secret(&val, &trimmed) {
                Err("response included a secret".into())
            } else {
                Ok((code, val))
            }
        }
        Err(e) => Err(scrub_secret(&e, &trimmed)),
    }
}

fn response_echoes_secret(val: &Value, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let Some(obj) = val.as_object() else {
        return false;
    };
    ["error", "message"].iter().any(|name| {
        obj.get(*name)
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains(secret))
    })
}

fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() || !text.contains(secret) {
        return text.to_string();
    }
    let shown = text.replace(secret, "[redacted]");
    if shown.trim().is_empty() {
        "request failed".into()
    } else {
        shown
    }
}

fn post_host_json(
    surface_path: &str,
    host_path: &str,
    body: Value,
) -> Result<(u16, Value), String> {
    let urls = crate::endpoints::current().candidates(surface_path, host_path);
    let mut last_err = "unreachable".to_string();
    for (_, url) in urls {
        match ureq::post(&url)
            .timeout(Duration::from_secs(10))
            .send_json(body.clone())
        {
            Ok(resp) => {
                let status = resp.status();
                let val = resp.into_json::<Value>().unwrap_or(Value::Null);
                return Ok((status, val));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let val = resp.into_json::<Value>().unwrap_or(Value::Null);
                return Ok((code, val));
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }
    Err(last_err)
}

fn apply_control_response(
    store: &Arc<Mutex<RunControlStore>>,
    res: Result<(u16, Value), String>,
    ctx: &egui::Context,
) -> bool {
    let mut ok = false;
    if let Ok(mut g) = store.lock() {
        match res {
            Ok((code, val)) => {
                if let Some(run_val) = val.get("run").filter(|v| !v.is_null()) {
                    if let Ok(run) = serde_json::from_value::<RunSnapshot>(run_val.clone()) {
                        g.apply_run_snapshot(run);
                    }
                }
                if (200..300).contains(&code) {
                    g.clear_notice();
                    ok = true;
                } else {
                    let err = val
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("request rejected");
                    g.set_notice(format!("HTTP {code}: {err}"), true);
                }
            }
            Err(e) => {
                g.set_notice(format!("Command failed: {e}"), true);
            }
        }
    }
    ctx.request_repaint();
    ok
}

fn stop_seq_id() -> egui::Id {
    egui::Id::new("transport_stop_dispatch_seq")
}

/// Count of Stop requests actually sent (popover confirmed or direct dispatch), per context.
/// Opening the Stop popover does not count; Cancel never reaches here.
pub fn stop_dispatch_seq(ctx: &egui::Context) -> u64 {
    ctx.data(|d| d.get_temp::<u64>(stop_seq_id()).unwrap_or(0))
}

pub fn note_stop_dispatched(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        let n = d.get_temp::<u64>(stop_seq_id()).unwrap_or(0);
        d.insert_temp(stop_seq_id(), n + 1);
    });
}

pub fn dispatch_control_async(
    store: Arc<Mutex<RunControlStore>>,
    action: ControlAction,
    run: RunSnapshot,
    review_dirty: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    if matches!(action, ControlAction::Stop(_)) {
        note_stop_dispatched(&ctx);
    }
    let body = build_control_payload(action, &run, next_request_id());
    std::thread::Builder::new()
        .name(format!("petard-run-{}", action.wire_name()))
        .spawn(move || {
            let res = post_host_json("/api/host/run/control", "/run/control", body);
            if apply_control_response(&store, res, &ctx)
                && matches!(action, ControlAction::Reset | ControlAction::Stop(_))
            {
                review_dirty.store(true, Ordering::Release);
            }
        })
        .ok();
}

/// Sends one control command on the calling thread (close guard Stop). `Err` carries the host or
/// transport error; the run store is updated exactly like the async path.
pub fn send_control_blocking(
    store: &Arc<Mutex<RunControlStore>>,
    action: ControlAction,
    run: &RunSnapshot,
    ctx: &egui::Context,
) -> Result<(), String> {
    if matches!(action, ControlAction::Stop(_)) {
        note_stop_dispatched(ctx);
    }
    let body = build_control_payload(action, run, next_request_id());
    let res = post_host_json("/api/host/run/control", "/run/control", body);
    let err = match &res {
        Ok((code, _)) if (200..300).contains(code) => None,
        Ok((code, val)) => Some(format!(
            "HTTP {code}: {}",
            val.get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("request rejected")
        )),
        Err(e) => Some(e.clone()),
    };
    apply_control_response(store, res, ctx);
    err.map_or(Ok(()), Err)
}

pub fn dispatch_mode_async(store: Arc<Mutex<RunControlStore>>, mode: StepMode, ctx: egui::Context) {
    let body = json!({
        "mode": mode.wire_name(),
        "request_id": next_request_id(),
    });
    std::thread::Builder::new()
        .name("petard-run-mode".into())
        .spawn(move || {
            let res = post_host_json("/api/host/run/mode", "/run/mode", body);
            apply_control_response(&store, res, &ctx);
        })
        .ok();
}

/// When the host reports a `run.default_mode` that differs from the saved preference, returns
/// the host epoch to re-apply it for. Hosts without `default_mode` are never sent `scope`, since
/// they would apply it to the active project instead. One attempt per (epoch, mode).
pub fn default_mode_resync(
    status: &Value,
    desired: StepMode,
    last_attempt: Option<&(String, StepMode)>,
) -> Option<String> {
    let run = status.get("run")?;
    let host_default: StepMode = serde_json::from_value(run.get("default_mode")?.clone()).ok()?;
    if host_default == desired {
        return None;
    }
    let epoch = run
        .get("epoch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if last_attempt.is_some_and(|(e, m)| *e == epoch && *m == desired) {
        return None;
    }
    Some(epoch)
}

pub fn default_mode_payload(mode: StepMode, request_id: String) -> Value {
    json!({
        "mode": mode.wire_name(),
        "scope": "default",
        "request_id": request_id,
    })
}

/// Blocking; call from a background thread such as the status poller.
pub fn apply_default_mode_blocking(
    store: &Arc<Mutex<RunControlStore>>,
    mode: StepMode,
) -> Result<(), String> {
    let body = default_mode_payload(mode, next_request_id());
    let (code, val) = post_host_json("/api/host/run/mode", "/run/mode", body)?;
    if !(200..300).contains(&code) {
        let err = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("request rejected");
        return Err(format!("HTTP {code}: {err}"));
    }
    if let Some(run_val) = val.get("run").filter(|v| !v.is_null()) {
        if let Ok(run) = serde_json::from_value::<RunSnapshot>(run_val.clone()) {
            if let Ok(mut g) = store.lock() {
                g.apply_run_snapshot(run);
            }
        }
    }
    Ok(())
}

/// When the host reports a `run.hard_break_on_fix_loop_close` that differs from the saved
/// preference, returns the host epoch to re-apply it for. Hosts without the field are never
/// posted to. One attempt per (epoch, value).
pub fn fix_loop_policy_resync(
    status: &Value,
    desired: bool,
    last_attempt: Option<&(String, bool)>,
) -> Option<String> {
    let run = status.get("run")?;
    if run.get("hard_break_on_fix_loop_close")?.as_bool()? == desired {
        return None;
    }
    let epoch = run
        .get("epoch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if last_attempt.is_some_and(|(e, v)| *e == epoch && *v == desired) {
        return None;
    }
    Some(epoch)
}

pub fn fix_loop_policy_payload(hard_break: bool, request_id: String) -> Value {
    json!({
        "hard_break_on_fix_loop_close": hard_break,
        "request_id": request_id,
    })
}

/// Sends the policy through `poster(payload) -> Result<(status_code, body), String>` and
/// applies the returned run snapshot.
pub fn apply_fix_loop_policy_with<F>(
    store: &Arc<Mutex<RunControlStore>>,
    hard_break: bool,
    request_id: String,
    poster: F,
) -> Result<(), String>
where
    F: FnOnce(Value) -> Result<(u16, Value), String>,
{
    let (code, val) = poster(fix_loop_policy_payload(hard_break, request_id))?;
    if !(200..300).contains(&code) {
        let err = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("request rejected");
        return Err(format!("HTTP {code}: {err}"));
    }
    if let Some(run_val) = val.get("run").filter(|v| !v.is_null()) {
        if let Ok(run) = serde_json::from_value::<RunSnapshot>(run_val.clone()) {
            if let Ok(mut g) = store.lock() {
                g.apply_run_snapshot(run);
            }
        }
    }
    Ok(())
}

/// Blocking; call from a background thread such as the status poller.
pub fn apply_fix_loop_policy_blocking(
    store: &Arc<Mutex<RunControlStore>>,
    hard_break: bool,
) -> Result<(), String> {
    apply_fix_loop_policy_with(store, hard_break, next_request_id(), |body| {
        post_host_json("/api/host/run/policy", "/run/policy", body)
    })
}

pub fn dispatch_reset_and_restore_async(
    store: Arc<Mutex<RunControlStore>>,
    run: RunSnapshot,
    snapshot_id: String,
    review_dirty: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    let body = build_control_payload(ControlAction::Reset, &run, next_request_id());
    std::thread::Builder::new()
        .name("petard-run-reset-restore".into())
        .spawn(move || {
            let res = post_host_json("/api/host/run/control", "/run/control", body);
            if !apply_control_response(&store, res, &ctx) {
                return;
            }
            let encoded = percent_encode_segment(&snapshot_id);
            let url = crate::endpoints::surface(&format!("/api/snapshots/{encoded}/restore"));
            match ureq::post(&url).timeout(Duration::from_secs(6)).call() {
                Ok(_) => {
                    if let Ok(mut g) = store.lock() {
                        g.set_notice(format!("Reset and restored snapshot {snapshot_id}"), false);
                    }
                    review_dirty.store(true, Ordering::Release);
                }
                Err(ureq::Error::Status(409, _)) => {
                    if let Ok(mut g) = store.lock() {
                        g.set_notice(
                            "Snapshot restore blocked (409 live target still attached)",
                            true,
                        );
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = store.lock() {
                        g.set_notice(format!("Snapshot restore failed: {e}"), true);
                    }
                }
            }
            ctx.request_repaint();
        })
        .ok();
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// UI State, Effects, and Context Inputs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportButtonKind {
    Reset,
    Pause,
    Play,
    Step,
    FastForward,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOverlay {
    StepModeMenu,
    ResetPopover,
    StopPopover,
}

#[derive(Debug, Default)]
pub struct BottomBarState {
    /// From Settings > Run; only consulted when live targets exist.
    pub stop_behavior: StopBehavior,
    pub open_overlay: Option<OpenOverlay>,
    pub overlay_just_opened: bool,
    pub pressed: Option<(TransportButtonKind, Instant)>,
    pub reset_anchor: Option<Rect>,
    pub mode_anchor: Option<Rect>,
    pub stop_anchor: Option<Rect>,
    /// Brief `t.ok` checkmark confirmation window after clicking the project chip to copy.
    pub project_copied_until: Option<Instant>,
    /// Session choice for the indexing strip. Not written to disk.
    pub index_progress_hidden: bool,
}

impl BottomBarState {
    fn flash_press(&mut self, kind: TransportButtonKind) {
        self.pressed = Some((kind, Instant::now()));
    }

    fn is_pressed(&self, kind: TransportButtonKind) -> bool {
        self.pressed
            .is_some_and(|(k, at)| k == kind && at.elapsed().as_millis() < PRESSED_FLASH_MS)
    }

    pub fn is_project_copied(&self, now: Instant) -> bool {
        self.project_copied_until.is_some_and(|until| now < until)
    }

    pub fn close_overlay(&mut self) {
        self.open_overlay = None;
        self.overlay_just_opened = false;
    }

    fn toggle_overlay(&mut self, which: OpenOverlay) {
        if self.open_overlay == Some(which) {
            self.close_overlay();
        } else {
            self.open_overlay = Some(which);
            self.overlay_just_opened = true;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestSnapshotInfo {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BottomBarProjectInfo {
    pub name: String,
    pub id: String,
    pub workspace_path: Option<String>,
    pub origin: Option<String>,
}

impl BottomBarProjectInfo {
    pub fn display_name(&self) -> Option<&str> {
        let name = self.name.trim();
        if !name.is_empty() {
            Some(name)
        } else {
            let id = self.id.trim();
            (!id.is_empty()).then_some(id)
        }
    }

    pub fn copy_value(&self) -> Option<&str> {
        if let Some(p) = self
            .workspace_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p)
        } else {
            self.display_name()
        }
    }

    pub fn origin_label(&self) -> Option<String> {
        let raw = self.origin.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let label = match raw.to_ascii_lowercase().as_str() {
            "local" => "Local".to_string(),
            "git" => "Git".to_string(),
            "ssh" => "SSH".to_string(),
            "github" => "GitHub".to_string(),
            "upload" => "Upload".to_string(),
            "chat" => "Chat".to_string(),
            _ => raw.to_string(),
        };
        Some(label)
    }

    pub fn tooltip_text(&self) -> String {
        let Some(display) = self.display_name() else {
            return String::new();
        };
        let mut lines = vec![display.to_string()];
        let id = self.id.trim();
        if !id.is_empty() && id != display {
            lines.push(format!("Project ID: {id}"));
        }
        let path = self
            .workspace_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = path {
            lines.push(format!("Path: {p}"));
        }
        if let Some(src) = self.origin_label() {
            lines.push(format!("Source: {src}"));
        }
        if path.is_some() {
            lines.push("Click to copy workspace path".to_string());
        } else {
            lines.push("Click to copy project name".to_string());
        }
        lines.join("\n")
    }
}

/// `GET /api/index/status` phase. The UI does not walk the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexPhase {
    Idle,
    Indexing,
    Ready,
    Error,
}

/// Snapshot from `GET /api/index/status`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IndexStatus {
    pub phase: IndexPhase,
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub current_path: String,
}

/// `None` when the route is missing, not OK, or not the status object.
/// A 404 hides the indicator even if the body looks like a live index.
pub fn index_status_from_response(code: u16, body: &Value) -> Option<IndexStatus> {
    if code == 404 || !(200..300).contains(&code) {
        return None;
    }
    serde_json::from_value(body.clone()).ok()
}

pub fn index_progress_visible(status: Option<&IndexStatus>, hidden_by_user: bool) -> bool {
    status.is_some_and(|s| s.phase == IndexPhase::Indexing) && !hidden_by_user
}

pub fn index_toggle_visible(status: Option<&IndexStatus>) -> bool {
    status.is_some_and(|s| s.phase == IndexPhase::Indexing)
}

pub fn index_count_label(status: &IndexStatus) -> String {
    let done = status.done;
    let total = status.total;
    format!("{done}/{total}")
}

pub fn index_hover_text(status: &IndexStatus) -> String {
    let path = status.current_path.trim();
    let done = status.done;
    let total = status.total;
    if path.is_empty() {
        format!("Indexing {done}/{total}")
    } else {
        format!("Indexing {done}/{total}\n{path}")
    }
}

/// Blocking poll of the surface route. 404 and transport failures hide the strip.
pub fn fetch_index_status() -> Option<IndexStatus> {
    let url = crate::endpoints::surface("/api/index/status");
    let got = match ureq::get(&url).timeout(Duration::from_millis(800)).call() {
        Ok(resp) => {
            let code = resp.status();
            let body = resp.into_json::<Value>().unwrap_or(Value::Null);
            Ok((code, body))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_json::<Value>().unwrap_or(Value::Null);
            Ok((code, body))
        }
        Err(_) => Err(()),
    };
    match got {
        Ok((code, body)) => index_status_from_response(code, &body),
        Err(()) => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct BottomBarContext {
    pub latest_snapshot: Option<LatestSnapshotInfo>,
    pub live_target_labels: Vec<String>,
    pub project: Option<BottomBarProjectInfo>,
    pub index_status: Option<IndexStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportUiEffect {
    None,
    FocusComposer,
    InspectPendingWrite,
}

#[derive(Debug, Clone)]
pub struct BottomBarLayoutReport {
    pub footer_rect: Rect,
    pub control_rects: Vec<Rect>,
    pub project_rect: Option<Rect>,
    pub status_rect: Option<Rect>,
    pub meter_rect: Option<Rect>,
    pub meter_ratio: f32,
    /// Always 0. The bar no longer paints zone dividers. Tests still read the count.
    #[allow(dead_code)]
    pub zone_dividers_drawn: usize,
    pub showed_meter: bool,
    pub compact_stop: bool,
    pub index_rect: Option<Rect>,
    pub index_toggle_rect: Option<Rect>,
}

impl Default for BottomBarLayoutReport {
    fn default() -> Self {
        Self {
            footer_rect: Rect::NOTHING,
            control_rects: Vec::new(),
            project_rect: None,
            status_rect: None,
            meter_rect: None,
            meter_ratio: 0.0,
            zone_dividers_drawn: 0,
            showed_meter: false,
            compact_stop: false,
            index_rect: None,
            index_toggle_rect: None,
        }
    }
}

/// Pause through the same dispatch as F6 (used by the Memory running banner). Returns
/// `false` when Pause is not enabled for the current run state.
pub fn request_pause(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
) -> bool {
    let view = store.lock().map(|g| g.view.clone()).unwrap_or_default();
    let matrix = compute_control_matrix(&view);
    let HostRunView::Live(run) = view else {
        return false;
    };
    if !matrix.pause.enabled {
        return false;
    }
    bar.flash_press(TransportButtonKind::Pause);
    bar.close_overlay();
    dispatch_control_async(
        Arc::clone(store),
        ControlAction::Pause,
        *run,
        Arc::clone(review_dirty),
        ctx.clone(),
    );
    true
}

/// Identity of one host pause: `(host epoch, pause_id)`.
pub type PauseKey = (String, u64);

/// Remembers the pause an approval (Step while paused) was already sent for, so F10, the
/// bottom-bar Step button and the Memory gate Approve button fire at most once per pause.
#[derive(Debug, Default)]
pub struct GateLatch {
    claimed: Option<PauseKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateClaim {
    /// First approval for this pause: dispatch it.
    Dispatch(PauseKey),
    /// Already sent for this pause (or still in flight): do nothing.
    AlreadySent,
    /// Not paused with a `pause_id`; a plain step is not gated by the latch.
    NotPaused,
}

impl GateLatch {
    pub fn claim(&mut self, run: &RunSnapshot) -> GateClaim {
        let Some(pid) = run.pause_id.filter(|_| run.state == RunState::Paused) else {
            return GateClaim::NotPaused;
        };
        let key = (run.epoch.clone(), pid);
        if self.claimed.as_ref() == Some(&key) {
            return GateClaim::AlreadySent;
        }
        self.claimed = Some(key.clone());
        GateClaim::Dispatch(key)
    }

    /// Re-arms after a failed request so the user can retry the same pause.
    pub fn release(&mut self, key: &PauseKey) {
        if self.claimed.as_ref() == Some(key) {
            self.claimed = None;
        }
    }
}

fn gate_latch() -> &'static Mutex<GateLatch> {
    static LATCH: std::sync::OnceLock<Mutex<GateLatch>> = std::sync::OnceLock::new();
    LATCH.get_or_init(|| Mutex::new(GateLatch::default()))
}

/// `pause_id` the latch last approved, for the Memory gate banner.
pub fn gate_approval_sent_pause() -> Option<u64> {
    gate_latch()
        .lock()
        .ok()
        .and_then(|g| g.claimed.as_ref().map(|(_, p)| *p))
}

/// Sends Step (approve) for the current run state through the once-per-pause latch.
fn dispatch_step_once(
    ctx: &egui::Context,
    store: &Arc<Mutex<RunControlStore>>,
    run: RunSnapshot,
) -> bool {
    let claim = gate_latch()
        .lock()
        .map(|mut g| g.claim(&run))
        .unwrap_or(GateClaim::NotPaused);
    let key = match claim {
        GateClaim::AlreadySent => return false,
        GateClaim::Dispatch(key) => Some(key),
        GateClaim::NotPaused => None,
    };
    let body = build_control_payload(ControlAction::Step, &run, next_request_id());
    let store = Arc::clone(store);
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("petard-run-step".into())
        .spawn(move || {
            let res = post_host_json("/api/host/run/control", "/run/control", body);
            let ok = apply_control_response(&store, res, &ctx);
            if let (false, Some(key)) = (ok, key.as_ref()) {
                if let Ok(mut g) = gate_latch().lock() {
                    g.release(key);
                }
            }
        })
        .ok();
    true
}

/// Approves the paused gate (Step with `pause_id`) at most once per pause. Returns `false`
/// when Step is disabled or this pause was already approved.
pub fn approve_gate_once(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
) -> bool {
    let view = store.lock().map(|g| g.view.clone()).unwrap_or_default();
    let matrix = compute_control_matrix(&view);
    let HostRunView::Live(run) = view else {
        return false;
    };
    if !matrix.step.enabled || run.state != RunState::Paused {
        return false;
    }
    if !dispatch_step_once(ctx, store, *run) {
        return false;
    }
    bar.flash_press(TransportButtonKind::Step);
    bar.close_overlay();
    true
}

/// Stop through the same path as Shift+F5 (popover or direct, per Settings > Run).
pub fn request_stop(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
) -> bool {
    let view = store.lock().map(|g| g.view.clone()).unwrap_or_default();
    let matrix = compute_control_matrix(&view);
    let HostRunView::Live(run) = view else {
        return false;
    };
    if !matrix.stop.enabled {
        return false;
    }
    bar.flash_press(TransportButtonKind::Stop);
    trigger_stop(ctx, bar, store, &run, review_dirty);
    true
}

// ---------------------------------------------------------------------------
// Global Shortcut Integration
// ---------------------------------------------------------------------------

/// Foreground `Area` ids of chat popovers that handle their own `Esc`.
pub const CHAT_POPOVER_AREA_IDS: &[&str] = &[
    "agents_mode_menu",
    "agents_model_menu",
    "agents_effort_menu",
    "agents_composer_popover",
];

/// Whether any chat popover was shown last frame (shortcuts run before the page draws).
pub fn chat_popover_open(ctx: &egui::Context) -> bool {
    ctx.memory(|m| {
        CHAT_POPOVER_AREA_IDS.iter().any(|id| {
            m.areas().visible_last_frame(&egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new(*id),
            ))
        })
    })
}

/// Modifiers recorded on the first F5 / F6 / F10 press this frame. A quick chord (or injected
/// input) can release Shift / Ctrl before the frame runs, so the frame-level modifier state
/// would read `Shift+F5` as a bare `F5`.
fn fkey_modifiers(events: &[egui::Event]) -> Option<egui::Modifiers> {
    events.iter().find_map(|e| match e {
        egui::Event::Key {
            key: Key::F5 | Key::F6 | Key::F10,
            pressed: true,
            modifiers,
            ..
        } => Some(*modifiers),
        _ => None,
    })
}

pub fn handle_shortcuts(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
) -> TransportUiEffect {
    if crate::shortcuts::is_modal_open(ctx) {
        return TransportUiEffect::None;
    }
    let has_overlay = bar.open_overlay.is_some();
    let chat_popover = chat_popover_open(ctx);
    let inp = ctx.input(|i| {
        let m = fkey_modifiers(&i.events).unwrap_or(i.modifiers);
        TransportShortcutInput {
            has_open_overlay: has_overlay,
            chat_popover_open: chat_popover,
            ctrl: m.ctrl || m.command,
            shift: m.shift,
            key_f5: i.key_pressed(Key::F5),
            key_f6: i.key_pressed(Key::F6),
            key_f10: i.key_pressed(Key::F10),
            key_esc: i.key_pressed(Key::Escape),
        }
    });

    let Some(shortcut) = decide_transport_shortcut(inp) else {
        return TransportUiEffect::None;
    };

    if shortcut == TransportShortcut::ClosePopover {
        // Consumed so the same press does not also blur a focused composer.
        ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        bar.close_overlay();
        return TransportUiEffect::None;
    }

    let view = store.lock().map(|g| g.view.clone()).unwrap_or_default();
    let matrix = compute_control_matrix(&view);
    let HostRunView::Live(run) = view else {
        return TransportUiEffect::None;
    };
    let run = *run;

    match shortcut {
        TransportShortcut::Play if matrix.play.enabled => {
            bar.flash_press(TransportButtonKind::Play);
            trigger_play(ctx, bar, store, &run, review_dirty)
        }
        TransportShortcut::Pause if matrix.pause.enabled => {
            bar.flash_press(TransportButtonKind::Pause);
            bar.close_overlay();
            dispatch_control_async(
                Arc::clone(store),
                ControlAction::Pause,
                run,
                Arc::clone(review_dirty),
                ctx.clone(),
            );
            TransportUiEffect::None
        }
        TransportShortcut::Step if matrix.step.enabled => {
            if dispatch_step_once(ctx, store, run) {
                bar.flash_press(TransportButtonKind::Step);
                bar.close_overlay();
            }
            TransportUiEffect::None
        }
        TransportShortcut::FastForward if matrix.fast_forward.enabled => {
            bar.flash_press(TransportButtonKind::FastForward);
            bar.close_overlay();
            dispatch_control_async(
                Arc::clone(store),
                ControlAction::FastForward,
                run,
                Arc::clone(review_dirty),
                ctx.clone(),
            );
            TransportUiEffect::None
        }
        TransportShortcut::Stop if matrix.stop.enabled => {
            bar.flash_press(TransportButtonKind::Stop);
            trigger_stop(ctx, bar, store, &run, review_dirty);
            TransportUiEffect::None
        }
        TransportShortcut::Reset if matrix.reset.enabled => {
            bar.flash_press(TransportButtonKind::Reset);
            bar.toggle_overlay(OpenOverlay::ResetPopover);
            TransportUiEffect::None
        }
        _ => TransportUiEffect::None,
    }
}

fn trigger_play(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    run: &RunSnapshot,
    review_dirty: &Arc<AtomicBool>,
) -> TransportUiEffect {
    bar.close_overlay();
    if matches!(run.state, RunState::Idle | RunState::AwaitingReview) {
        return TransportUiEffect::FocusComposer;
    }
    dispatch_control_async(
        Arc::clone(store),
        ControlAction::Resume,
        run.clone(),
        Arc::clone(review_dirty),
        ctx.clone(),
    );
    TransportUiEffect::None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDecision {
    Popover,
    Dispatch(StopTargetOption),
}

/// Without live targets Stop always keeps (there is nothing to kill); with them the saved
/// behaviour decides between the popover and a direct Keep / Kill.
pub fn decide_stop(live_targets: u32, behavior: StopBehavior) -> StopDecision {
    if live_targets == 0 {
        return StopDecision::Dispatch(StopTargetOption::Keep);
    }
    match behavior {
        StopBehavior::Ask => StopDecision::Popover,
        StopBehavior::KeepFrozen => StopDecision::Dispatch(StopTargetOption::Keep),
        StopBehavior::Kill => StopDecision::Dispatch(StopTargetOption::Kill),
    }
}

fn trigger_stop(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    run: &RunSnapshot,
    review_dirty: &Arc<AtomicBool>,
) {
    match decide_stop(run.live_targets, bar.stop_behavior) {
        StopDecision::Popover => bar.toggle_overlay(OpenOverlay::StopPopover),
        StopDecision::Dispatch(target) => {
            bar.close_overlay();
            dispatch_control_async(
                Arc::clone(store),
                ControlAction::Stop(target),
                run.clone(),
                Arc::clone(review_dirty),
                ctx.clone(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Bottom Bar Rendering (Section 2 fidelity to `media/bottom-bar-mockup.png`)
// ---------------------------------------------------------------------------

pub fn show_bottom_bar(
    ctx: &egui::Context,
    t: &Tokens,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
    bar_ctx: &BottomBarContext,
) -> (TransportUiEffect, BottomBarLayoutReport) {
    let (view, notice) = store
        .lock()
        .map(|g| (g.view.clone(), g.last_notice.clone()))
        .unwrap_or_default();

    let mut effect = TransportUiEffect::None;
    let mut report = BottomBarLayoutReport::default();

    let panel_resp = egui::TopBottomPanel::bottom("footer")
        .exact_height(FOOTER_HEIGHT)
        .show_separator_line(false)
        .frame(
            Frame::NONE
                .fill(Color32::TRANSPARENT)
                .inner_margin(Margin::symmetric(14, 0)),
        )
        .show(ctx, |ui| {
            let (eff, rep) = draw_bottom_bar_inner(
                ui,
                t,
                bar,
                &view,
                notice.as_ref(),
                store,
                review_dirty,
                bar_ctx.project.as_ref(),
                bar_ctx.index_status.as_ref(),
            );
            effect = eff;
            report = rep;
        });

    report.footer_rect = panel_resp.response.rect;

    // Keep pressed highlight crisp for 150 ms.
    if let Some((_, at)) = bar.pressed {
        if at.elapsed().as_millis() < PRESSED_FLASH_MS {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            bar.pressed = None;
        }
    }

    // Keep project copy checkmark crisp for 1.5 s without jitter.
    if let Some(until) = bar.project_copied_until {
        let now = Instant::now();
        if now < until {
            let rem = until.saturating_duration_since(now);
            ctx.request_repaint_after(rem.min(Duration::from_millis(100)));
        } else {
            bar.project_copied_until = None;
        }
    }

    // Draw upward-opening dropdown or inline popovers on foreground layer.
    draw_open_overlay(ctx, t, bar, &view, store, review_dirty, bar_ctx);

    (effect, report)
}

const PROJECT_LEFT_MIN_GAP: f32 = 12.0;
const PROJECT_RIGHT_GAP: f32 = 14.0;
const PROJECT_MIN_WIDTH: f32 = 64.0;
const PROJECT_PILL_HEIGHT: f32 = 26.0;
const PROJECT_PAD_X: f32 = 8.0;
const PROJECT_ICON_W: f32 = 13.0;
const PROJECT_ICON_GAP: f32 = 6.0;
const PROJECT_COPIED_FLASH_MS: u64 = 1500;
const INDEX_TRACK_W: f32 = 64.0;
const INDEX_TRACK_H: f32 = 4.0;
const INDEX_TEXT_GAP: f32 = 6.0;
const INDEX_INNER_GAP: f32 = 6.0;
const INDEX_TOGGLE: f32 = 22.0;
const INDEX_AFTER_MODE: f32 = 12.0;

fn project_tier_cap_width(total_w: f32) -> f32 {
    if total_w >= 1100.0 {
        260.0
    } else if total_w >= 760.0 {
        180.0
    } else {
        120.0
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bottom_bar_inner(
    ui: &mut Ui,
    t: &Tokens,
    bar: &mut BottomBarState,
    view: &HostRunView,
    notice: Option<&(String, bool)>,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
    project: Option<&BottomBarProjectInfo>,
    index: Option<&IndexStatus>,
) -> (TransportUiEffect, BottomBarLayoutReport) {
    let mut effect = TransportUiEffect::None;
    let mut report = BottomBarLayoutReport::default();

    let total_w = ui.ctx().screen_rect().width();
    let show_meter = total_w >= 760.0;
    let compact_stop = total_w < 760.0;
    report.showed_meter = show_meter;
    report.compact_stop = compact_stop;

    let matrix = compute_control_matrix(view);
    let live_run: Option<&RunSnapshot> = match view {
        HostRunView::Live(r) => Some(r.as_ref()),
        _ => None,
    };

    let bar_h = ui.available_height().max(FOOTER_HEIGHT);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), bar_h),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;

            // --- Zone 1: Transport icon buttons. No hairlines between them. ---
            let reset_resp = transport_icon_btn(
                ui,
                TransportButtonKind::Reset,
                &matrix.reset,
                bar.is_pressed(TransportButtonKind::Reset)
                    || bar.open_overlay == Some(OpenOverlay::ResetPopover),
                t,
            );
            bar.reset_anchor = Some(reset_resp.rect);
            report.control_rects.push(reset_resp.rect);
            if reset_resp.clicked() && matrix.reset.enabled {
                bar.flash_press(TransportButtonKind::Reset);
                bar.toggle_overlay(OpenOverlay::ResetPopover);
            }
            ui.add_space(4.0);

            let pause_resp = transport_icon_btn(
                ui,
                TransportButtonKind::Pause,
                &matrix.pause,
                bar.is_pressed(TransportButtonKind::Pause),
                t,
            );
            report.control_rects.push(pause_resp.rect);
            if pause_resp.clicked() {
                if let (true, Some(run)) = (matrix.pause.enabled, live_run) {
                    bar.flash_press(TransportButtonKind::Pause);
                    bar.close_overlay();
                    dispatch_control_async(
                        Arc::clone(store),
                        ControlAction::Pause,
                        run.clone(),
                        Arc::clone(review_dirty),
                        ui.ctx().clone(),
                    );
                }
            }
            ui.add_space(4.0);

            let stop_resp = stop_session_button(
                ui,
                &matrix.stop,
                bar.is_pressed(TransportButtonKind::Stop)
                    || bar.open_overlay == Some(OpenOverlay::StopPopover),
            );
            bar.stop_anchor = Some(stop_resp.rect);
            report.control_rects.push(stop_resp.rect);
            if stop_resp.clicked() {
                if let (true, Some(run)) = (matrix.stop.enabled, live_run) {
                    bar.flash_press(TransportButtonKind::Stop);
                    trigger_stop(ui.ctx(), bar, store, run, review_dirty);
                }
            }
            ui.add_space(4.0);

            let play_resp = transport_icon_btn(
                ui,
                TransportButtonKind::Play,
                &matrix.play,
                bar.is_pressed(TransportButtonKind::Play),
                t,
            );
            report.control_rects.push(play_resp.rect);
            if play_resp.clicked() {
                if let (true, Some(run)) = (matrix.play.enabled, live_run) {
                    bar.flash_press(TransportButtonKind::Play);
                    effect = trigger_play(ui.ctx(), bar, store, run, review_dirty);
                }
            }
            ui.add_space(4.0);

            let step_resp = transport_icon_btn(
                ui,
                TransportButtonKind::Step,
                &matrix.step,
                bar.is_pressed(TransportButtonKind::Step),
                t,
            );
            report.control_rects.push(step_resp.rect);
            if step_resp.clicked() {
                if let (true, Some(run)) = (matrix.step.enabled, live_run) {
                    if dispatch_step_once(ui.ctx(), store, run.clone()) {
                        bar.flash_press(TransportButtonKind::Step);
                        bar.close_overlay();
                    }
                }
            }
            ui.add_space(4.0);

            let ff_resp = transport_icon_btn(
                ui,
                TransportButtonKind::FastForward,
                &matrix.fast_forward,
                bar.is_pressed(TransportButtonKind::FastForward),
                t,
            );
            report.control_rects.push(ff_resp.rect);
            if ff_resp.clicked() {
                if let (true, Some(run)) = (matrix.fast_forward.enabled, live_run) {
                    bar.flash_press(TransportButtonKind::FastForward);
                    bar.close_overlay();
                    dispatch_control_async(
                        Arc::clone(store),
                        ControlAction::FastForward,
                        run.clone(),
                        Arc::clone(review_dirty),
                        ui.ctx().clone(),
                    );
                }
            }

            ui.add_space(8.0);

            // --- Zone 2: upward Step Mode dropdown. No text label; the tooltip names it. ---
            let mode_w = if total_w < 760.0 { 134.0 } else { 148.0 };
            let active_mode = live_run.map(|r| r.mode).unwrap_or_default();
            let guard_off = live_run
                .and_then(|r| r.guard.as_deref())
                .is_some_and(|g| g == "off");
            let mode_resp = step_mode_button(
                ui,
                t,
                mode_w,
                active_mode,
                guard_off && active_mode == StepMode::MutationGate,
                &matrix.mode_dropdown,
                bar.open_overlay == Some(OpenOverlay::StepModeMenu),
            );
            bar.mode_anchor = Some(mode_resp.rect);
            report.control_rects.push(mode_resp.rect);
            if mode_resp.clicked() && matrix.mode_dropdown.enabled {
                bar.toggle_overlay(OpenOverlay::StepModeMenu);
            }

            // Push project chip (when present and budget >= 64 pt) + agent status + circular
            // rounds ring to the right edge of the bottom bar while keeping transport buttons
            // and step mode selector anchored on the left. Fixed status slot width keeps both
            // the project chip and the ring anchored when the inspect-write icon appears.
            let status_w = 44.0;
            let ring_gap = if show_meter { 8.0 } else { 0.0 };
            let right_cluster_w = status_w
                + if show_meter {
                    ring_gap + ROUND_RING_SIZE
                } else {
                    0.0
                };

            if let Some(status) = index.filter(|s| index_toggle_visible(Some(s))) {
                let full_w = index_cluster_width(ui, status, bar.index_progress_hidden);
                let project_reserve = if project.is_some_and(|p| p.display_name().is_some()) {
                    PROJECT_MIN_WIDTH + PROJECT_RIGHT_GAP
                } else {
                    0.0
                };
                let budget = (ui.available_width()
                    - right_cluster_w
                    - INDEX_AFTER_MODE
                    - PROJECT_LEFT_MIN_GAP
                    - project_reserve)
                    .max(0.0);
                if budget + 0.5 >= full_w {
                    ui.add_space(INDEX_AFTER_MODE);
                    let (progress, toggle) = draw_index_cluster(ui, t, bar, status);
                    report.index_rect = progress;
                    report.index_toggle_rect = toggle;
                    if let Some(rect) = progress {
                        report.control_rects.push(rect);
                    }
                    if let Some(rect) = toggle {
                        report.control_rects.push(rect);
                    }
                }
            }

            let remaining_budget =
                (ui.available_width() - right_cluster_w - PROJECT_LEFT_MIN_GAP - PROJECT_RIGHT_GAP)
                    .max(0.0);
            let effective_max_w = project_tier_cap_width(total_w).min(remaining_budget);

            if let Some(proj) = project.filter(|p| p.display_name().is_some()) {
                if effective_max_w >= PROJECT_MIN_WIDTH {
                    let display = proj.display_name().unwrap_or("");
                    let font = FontId::proportional(12.0);
                    let chrome_w = PROJECT_PAD_X * 2.0 + PROJECT_ICON_W + PROJECT_ICON_GAP;
                    let text_max_w = (effective_max_w - chrome_w).max(16.0);
                    let fitted = truncate_single_line_ascii(ui, display, &font, text_max_w);
                    let text_w = ui
                        .fonts(|f| f.layout_no_wrap(fitted.clone(), font.clone(), t.muted))
                        .size()
                        .x;
                    let chip_w = (chrome_w + text_w).min(effective_max_w);
                    let spacer =
                        (ui.available_width() - chip_w - PROJECT_RIGHT_GAP - right_cluster_w)
                            .max(PROJECT_LEFT_MIN_GAP);
                    if spacer > 0.5 {
                        ui.add_space(spacer);
                    }
                    let chip_rect = draw_project_chip(ui, t, bar, proj, &fitted, chip_w, font);
                    report.project_rect = Some(chip_rect);
                    report.control_rects.push(chip_rect);
                    ui.add_space(PROJECT_RIGHT_GAP);
                } else {
                    let spacer = (ui.available_width() - right_cluster_w)
                        .max(ZONE_GAP.min((ui.available_width() - right_cluster_w).max(0.0)));
                    if spacer > 0.5 {
                        ui.add_space(spacer);
                    }
                }
            } else {
                let spacer = (ui.available_width() - right_cluster_w)
                    .max(ZONE_GAP.min((ui.available_width() - right_cluster_w).max(0.0)));
                if spacer > 0.5 {
                    ui.add_space(spacer);
                }
            }

            let (status_rect, inspect_write) = draw_status_block(ui, view, notice, status_w);
            if inspect_write {
                effect = TransportUiEffect::InspectPendingWrite;
            }
            report.status_rect = Some(status_rect);
            report.control_rects.push(status_rect);

            if show_meter {
                ui.add_space(ring_gap);
                let (m_rect, ratio) = draw_round_meter(ui, view, ROUND_RING_SIZE);
                report.meter_rect = Some(m_rect);
                report.meter_ratio = ratio;
                report.control_rects.push(m_rect);
            }
        },
    );

    (effect, report)
}

/// Tail-truncates `text` to a single line within `max_w` using plain ASCII `"..."`.
fn truncate_single_line_ascii(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
    let measure = |s: &str| {
        ui.fonts(|f| f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE))
            .size()
            .x
    };
    if measure(text) <= max_w {
        return text.to_string();
    }
    let ellipsis = "...";
    if measure(ellipsis) >= max_w {
        return ellipsis.to_string();
    }
    let char_bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0usize;
    let mut hi = char_bounds.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let prefix = if mid == char_bounds.len() {
            text
        } else {
            &text[..char_bounds[mid]]
        };
        let candidate = format!("{prefix}{ellipsis}");
        if measure(&candidate) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix = if lo == char_bounds.len() {
        text
    } else {
        &text[..char_bounds[lo]]
    };
    format!("{}{ellipsis}", prefix.trim_end())
}

/// Renders the right-anchored, borderless project chip in the workspace bottom bar.
fn draw_project_chip(
    ui: &mut Ui,
    t: &Tokens,
    bar: &mut BottomBarState,
    proj: &BottomBarProjectInfo,
    fitted_label: &str,
    chip_w: f32,
    font: FontId,
) -> Rect {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(chip_w, PROJECT_PILL_HEIGHT), Sense::click());
    let hovered = resp.hovered();
    let copied = bar.is_project_copied(Instant::now());

    if ui.is_rect_visible(rect) {
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(8), crate::NAV_ITEM_HOVER_FILL);
        }
        let fg = if hovered { t.ink } else { t.muted };
        let icon_center = Pos2::new(
            rect.left() + PROJECT_PAD_X + PROJECT_ICON_W * 0.5,
            rect.center().y,
        );
        if copied {
            crate::icons::paint_check_icon(ui.painter(), icon_center, t.ok);
        } else {
            crate::icons::paint_folder_icon(ui.painter(), icon_center, fg);
        }
        let text_x = rect.left() + PROJECT_PAD_X + PROJECT_ICON_W + PROJECT_ICON_GAP;
        let galley = ui.fonts(|f| f.layout_no_wrap(fitted_label.to_string(), font, fg));
        let text_pos = Pos2::new(text_x, rect.center().y - galley.size().y * 0.5);
        let clip = Rect::from_min_max(
            Pos2::new(text_x, rect.top()),
            Pos2::new((rect.right() - PROJECT_PAD_X).max(text_x), rect.bottom()),
        );
        ui.painter()
            .with_clip_rect(clip)
            .galley(text_pos, galley, fg);
    }

    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(proj.tooltip_text());
    if resp.clicked() {
        if let Some(copy_text) = proj.copy_value() {
            ui.ctx().copy_text(copy_text.to_string());
            bar.project_copied_until =
                Some(Instant::now() + Duration::from_millis(PROJECT_COPIED_FLASH_MS));
            ui.ctx().request_repaint();
        }
    }
    rect
}

fn index_progress_width(ui: &Ui, label: &str) -> f32 {
    let font = FontId::proportional(11.5);
    let text_w = ui
        .fonts(|f| f.layout_no_wrap(label.to_string(), font, Color32::WHITE))
        .size()
        .x;
    INDEX_TRACK_W + INDEX_TEXT_GAP + text_w
}

fn index_cluster_width(ui: &Ui, status: &IndexStatus, hidden: bool) -> f32 {
    if hidden {
        INDEX_TOGGLE
    } else {
        index_progress_width(ui, &index_count_label(status)) + INDEX_INNER_GAP + INDEX_TOGGLE
    }
}

/// Quiet done/total track plus a borderless toggle. No stroke.
fn draw_index_cluster(
    ui: &mut Ui,
    t: &Tokens,
    bar: &mut BottomBarState,
    status: &IndexStatus,
) -> (Option<Rect>, Option<Rect>) {
    let mut progress_rect = None;
    if index_progress_visible(Some(status), bar.index_progress_hidden) {
        let label = index_count_label(status);
        let font = FontId::proportional(11.5);
        let width = index_progress_width(ui, &label);
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(width, PROJECT_PILL_HEIGHT), Sense::hover());
        let fg = if resp.hovered() { t.ink } else { t.muted };
        if ui.is_rect_visible(rect) {
            if resp.hovered() {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(8), crate::NAV_ITEM_HOVER_FILL);
            }
            let track = Rect::from_min_size(
                Pos2::new(rect.left(), rect.center().y - INDEX_TRACK_H * 0.5),
                Vec2::new(INDEX_TRACK_W, INDEX_TRACK_H),
            );
            ui.painter()
                .rect_filled(track, CornerRadius::same(2), t.muted.gamma_multiply(0.28));
            let frac = if status.total == 0 {
                0.0
            } else {
                (status.done as f32 / status.total as f32).clamp(0.0, 1.0)
            };
            if frac > 0.0 {
                let fill = Rect::from_min_size(
                    track.min,
                    Vec2::new((track.width() * frac).max(2.0), track.height()),
                );
                ui.painter()
                    .rect_filled(fill, CornerRadius::same(2), t.muted.gamma_multiply(0.9));
            }
            let galley = ui.fonts(|f| f.layout_no_wrap(label, font, fg));
            let text_pos = Pos2::new(
                rect.left() + INDEX_TRACK_W + INDEX_TEXT_GAP,
                rect.center().y - galley.size().y * 0.5,
            );
            ui.painter().galley(text_pos, galley, fg);
        }
        resp.on_hover_text(index_hover_text(status));
        progress_rect = Some(rect);
        ui.add_space(INDEX_INNER_GAP);
    }

    let (toggle_rect, toggle_resp) =
        ui.allocate_exact_size(Vec2::splat(INDEX_TOGGLE), Sense::click());
    if ui.is_rect_visible(toggle_rect) {
        if toggle_resp.hovered() {
            ui.painter().rect_filled(
                toggle_rect,
                CornerRadius::same(8),
                crate::NAV_ITEM_HOVER_FILL,
            );
        }
        let mark = if bar.index_progress_hidden { "+" } else { "-" };
        ui.painter().text(
            toggle_rect.center(),
            egui::Align2::CENTER_CENTER,
            mark,
            FontId::proportional(13.0),
            t.muted,
        );
    }
    let tip = if bar.index_progress_hidden {
        "Show indexing progress"
    } else {
        "Hide indexing progress"
    };
    let toggle_resp = toggle_resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip);
    if toggle_resp.clicked() {
        bar.index_progress_hidden = !bar.index_progress_hidden;
    }
    (progress_rect, Some(toggle_rect))
}

fn transport_icon_btn(
    ui: &mut Ui,
    kind: TransportButtonKind,
    slot: &ControlSlot,
    pressed: bool,
    t: &Tokens,
) -> Response {
    let sense = if slot.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(TRANSPORT_BTN), sense);
    let hovered = response.hovered();

    if ui.is_rect_visible(rect) {
        let bg = if pressed && slot.enabled {
            COLOR_ICON_PRESSED_FILL
        } else if hovered && slot.enabled {
            COLOR_ICON_HOVER_FILL
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(5), bg);
        }

        let glyph_color = match kind {
            TransportButtonKind::Play => {
                if !slot.enabled {
                    COLOR_PLAY_DISABLED
                } else if hovered {
                    COLOR_PLAY_HOVER
                } else {
                    COLOR_PLAY_ENABLED
                }
            }
            _ => {
                if !slot.enabled {
                    t.muted.gamma_multiply(0.45)
                } else if hovered {
                    Color32::WHITE
                } else {
                    t.ink
                }
            }
        };

        paint_transport_glyph(ui.painter(), rect.center(), kind, glyph_color);
    }

    let response = if slot.enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(&slot.tooltip)
}

fn paint_transport_glyph(p: &Painter, c: Pos2, kind: TransportButtonKind, color: Color32) {
    match kind {
        TransportButtonKind::Reset => {
            // Crisp 285-degree circular arc + filled arrowhead.
            let r = 6.2_f32;
            let start_deg: f32 = -130.0;
            let sweep_deg: f32 = 285.0;
            let segs = 24usize;
            let pts: Vec<Pos2> = (0..=segs)
                .map(|i| {
                    let deg = start_deg + sweep_deg * (i as f32 / segs as f32);
                    let rad = deg.to_radians();
                    Pos2::new(c.x + r * rad.cos(), c.y + r * rad.sin())
                })
                .collect();
            p.add(Shape::line(pts, Stroke::new(1.75_f32, color)));
            // Arrowhead at the start of the arc pointing counter-clockwise/down-left.
            let tip_rad = start_deg.to_radians();
            let tip = Pos2::new(c.x + r * tip_rad.cos(), c.y + r * tip_rad.sin());
            let arrow = vec![
                tip + Vec2::new(-1.0, 2.2),
                tip + Vec2::new(3.6, 0.8),
                tip + Vec2::new(0.4, -3.2),
            ];
            p.add(Shape::convex_polygon(arrow, color, Stroke::NONE));
        }
        TransportButtonKind::Pause => {
            let left = Rect::from_center_size(c + Vec2::new(-3.2, 0.0), Vec2::new(3.0, 12.0));
            let right = Rect::from_center_size(c + Vec2::new(3.2, 0.0), Vec2::new(3.0, 12.0));
            p.rect_filled(left, CornerRadius::same(1), color);
            p.rect_filled(right, CornerRadius::same(1), color);
        }
        TransportButtonKind::Play => {
            let tri = vec![
                c + Vec2::new(-4.5, -6.5),
                c + Vec2::new(6.5, 0.0),
                c + Vec2::new(-4.5, 6.5),
            ];
            p.add(Shape::convex_polygon(tri, color, Stroke::NONE));
        }
        TransportButtonKind::Step => {
            let tri = vec![
                c + Vec2::new(-6.0, -5.6),
                c + Vec2::new(2.2, 0.0),
                c + Vec2::new(-6.0, 5.6),
            ];
            p.add(Shape::convex_polygon(tri, color, Stroke::NONE));
            let bar = Rect::from_center_size(c + Vec2::new(4.8, 0.0), Vec2::new(2.3, 11.4));
            p.rect_filled(bar, CornerRadius::same(1), color);
        }
        TransportButtonKind::FastForward => {
            let t1 = vec![
                c + Vec2::new(-7.4, -5.2),
                c + Vec2::new(-0.4, 0.0),
                c + Vec2::new(-7.4, 5.2),
            ];
            let t2 = vec![
                c + Vec2::new(-0.4, -5.2),
                c + Vec2::new(6.6, 0.0),
                c + Vec2::new(-0.4, 5.2),
            ];
            p.add(Shape::convex_polygon(t1, color, Stroke::NONE));
            p.add(Shape::convex_polygon(t2, color, Stroke::NONE));
        }
        TransportButtonKind::Stop => {
            crate::icons::paint_stop_square_sized(p, c, STOP_GLYPH_SIDE, color);
        }
    }
}

fn paint_chevron_down(p: &Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    p.line_segment([c + Vec2::new(-4.0, -1.8), c + Vec2::new(0.0, 2.2)], s);
    p.line_segment([c + Vec2::new(0.0, 2.2), c + Vec2::new(4.0, -1.8)], s);
}

fn step_mode_button(
    ui: &mut Ui,
    t: &Tokens,
    width: f32,
    mode: StepMode,
    show_guard_warn: bool,
    slot: &ControlSlot,
    open: bool,
) -> Response {
    let sense = if slot.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 30.0), sense);
    let hovered = response.hovered();

    if ui.is_rect_visible(rect) {
        let border = if open || (hovered && slot.enabled) {
            COLOR_CONTROL_BORDER_HOVER
        } else {
            COLOR_CONTROL_BORDER
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            COLOR_CONTROL_FILL,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let text_color = if slot.enabled {
            t.ink
        } else {
            t.muted.gamma_multiply(0.55)
        };
        ui.painter().text(
            Pos2::new(rect.left() + 11.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            mode.label(),
            FontId::proportional(12.5),
            text_color,
        );
        if show_guard_warn {
            ui.painter().circle_filled(
                Pos2::new(rect.right() - 25.0, rect.center().y),
                3.0,
                COLOR_DOT_AMBER,
            );
        }
        paint_chevron_down(
            ui.painter(),
            Pos2::new(rect.right() - 13.0, rect.center().y),
            if slot.enabled {
                t.muted
            } else {
                t.muted.gamma_multiply(0.45)
            },
        );
    }

    let response = if slot.enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(step_mode_tooltip(slot))
}

/// The bar paints no "Step Mode" label, so the selector's tooltip always names it.
fn step_mode_tooltip(slot: &ControlSlot) -> String {
    if slot.tooltip.starts_with("Step Mode") {
        slot.tooltip.clone()
    } else {
        format!("Step Mode\n{}", slot.tooltip)
    }
}

fn stop_session_button(ui: &mut Ui, slot: &ControlSlot, pressed: bool) -> Response {
    let sense = if slot.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(TRANSPORT_BTN), sense);
    let hovered = response.hovered();

    if ui.is_rect_visible(rect) {
        let fill = if (hovered || pressed) && slot.enabled {
            COLOR_STOP_HOVER_FILL
        } else if hovered {
            COLOR_ICON_HOVER_FILL
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        }
        let sq_color = if slot.enabled {
            COLOR_DOT_RED
        } else {
            COLOR_DOT_RED.gamma_multiply(0.38)
        };
        crate::icons::paint_stop_square_sized(
            ui.painter(),
            rect.center(),
            STOP_GLYPH_SIDE,
            sq_color,
        );
    }

    let response = if slot.enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    let tip = if slot.enabled {
        "Stop session"
    } else {
        slot.tooltip.as_str()
    };
    response.on_hover_text(tip)
}

fn status_presentation(view: &HostRunView) -> (&'static str, Color32, bool, String) {
    match view {
        HostRunView::Offline { reason } => (
            "Offline",
            COLOR_DOT_RED,
            false,
            format!("Host unreachable: {reason}"),
        ),
        HostRunView::Legacy { status, last_error } => {
            let (label, color) = match status.as_str() {
                "running" | "starting" => ("Running", COLOR_DOT_RUNNING),
                "error" => ("Error", COLOR_DOT_RED),
                _ => ("Idle", COLOR_DOT_IDLE),
            };
            let tip = last_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|e| format!("Legacy host error: {e}"))
                .unwrap_or_else(|| "Legacy petard-host (upgrade for run control)".into());
            (label, color, false, tip)
        }
        HostRunView::ParseError { detail } => (
            "Parse error",
            COLOR_DOT_RED,
            false,
            format!("Failed to parse host run state: {detail}"),
        ),
        HostRunView::Live(run) => match run.state {
            RunState::Idle => ("Idle", COLOR_DOT_IDLE, false, "Agent idle".into()),
            RunState::Running => match run.substate {
                Some(RunSubstate::FastForward) => (
                    "Fast-Forward",
                    COLOR_DOT_PURPLE,
                    false,
                    "Running to next Human Review proposal".into(),
                ),
                Some(RunSubstate::Stepping) => (
                    "Stepping",
                    COLOR_DOT_RUNNING,
                    false,
                    format!("Stepping ({})", run.mode.label()),
                ),
                Some(RunSubstate::Starting) => {
                    ("Starting", COLOR_DOT_RUNNING, false, "Starting turn".into())
                }
                _ => ("Running", COLOR_DOT_RUNNING, false, "Agent running".into()),
            },
            RunState::Pausing => {
                let label = match run.substate {
                    Some(RunSubstate::WaitingModel) => "Pausing - model reply",
                    Some(RunSubstate::Interrupting) => "Interrupting target",
                    Some(RunSubstate::WaitingTool) => "Pausing - tool",
                    _ => "Pausing",
                };
                let tip = match run.substate {
                    Some(RunSubstate::WaitingModel) => {
                        "Pausing: waiting for in-flight model reply, then holding tool calls"
                    }
                    Some(RunSubstate::Interrupting) => {
                        "Pausing: interrupting live debuggee target (SIGSTOP)"
                    }
                    _ => "Pausing at next safe boundary",
                };
                (label, COLOR_DOT_AMBER, true, tip.into())
            }
            RunState::Paused => {
                let mut tip = match run.pause.as_ref() {
                    Some(p) => format!("Paused {}", format_pause_body(p)),
                    None => "Paused at boundary".into(),
                };
                if run.review.queued_rejections > 0 {
                    tip.push_str(&format!(
                        "\n{} rejection(s) queued",
                        run.review.queued_rejections
                    ));
                }
                ("Paused", COLOR_DOT_AMBER, false, tip)
            }
            RunState::AwaitingReview => {
                let tip = match run.review.revision {
                    Some(rev) => format!("Awaiting human review (rev {rev})"),
                    None => "Awaiting human review".into(),
                };
                ("Awaiting review", COLOR_DOT_PURPLE, false, tip)
            }
            RunState::Stopping => (
                "Stopping",
                COLOR_DOT_AMBER,
                true,
                "Stopping active turn and targets".into(),
            ),
            RunState::Error => {
                let tip = run
                    .last_error
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|e| format!("Turn failed: {e}"))
                    .unwrap_or_else(|| "Last turn failed".into());
                ("Error", COLOR_DOT_RED, false, tip)
            }
        },
    }
}

/// Formats `<tool> <summary>` without repeating `<tool>` when `summary` already starts with it.
pub fn format_pause_action_detail(p: &PauseInfo) -> String {
    let tool = p.tool.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let summary = p.summary.trim();
    match (tool, summary.is_empty()) {
        (Some(t), true) => t.to_string(),
        (Some(t), false) => {
            if summary_starts_with_tool(summary, t) {
                summary.to_string()
            } else {
                format!("{t} {summary}")
            }
        }
        (None, false) => summary.to_string(),
        (None, true) => String::new(),
    }
}

fn summary_starts_with_tool(summary: &str, tool: &str) -> bool {
    let Some(rest) = summary.strip_prefix(tool) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(char::is_whitespace)
        || rest.starts_with(':')
        || rest.starts_with('(')
        || rest.starts_with('{')
}

/// Formats `<boundary> <deduped tool + summary>` (e.g. `before launch {...}`).
pub fn format_pause_body(p: &PauseInfo) -> String {
    let detail = format_pause_action_detail(p);
    if detail.is_empty() {
        p.boundary.prefix().to_string()
    } else {
        format!("{} {detail}", p.boundary.prefix())
    }
}

pub fn format_round_counter(view: &HostRunView) -> String {
    match view {
        HostRunView::Offline { .. }
        | HostRunView::Legacy { .. }
        | HostRunView::ParseError { .. } => "Round: - / -".into(),
        HostRunView::Live(run) => {
            if run.never_run() {
                if run.rounds.budget == 0 {
                    "Round: - / -".into()
                } else {
                    format!("Round: - / {}", run.rounds.budget)
                }
            } else if run.rounds.nudge > 0 {
                format!(
                    "Round: {} / {} +{}",
                    run.rounds.used, run.rounds.budget, run.rounds.nudge
                )
            } else if run.rounds.r#final {
                format!("Round: {} / {} · done", run.rounds.used, run.rounds.budget)
            } else {
                format!("Round: {} / {}", run.rounds.used, run.rounds.budget)
            }
        }
    }
}

fn draw_status_block(
    ui: &mut Ui,
    view: &HostRunView,
    notice: Option<&(String, bool)>,
    width: f32,
) -> (Rect, bool) {
    let (state_text, dot_color, spinning, mut line1_tip) = status_presentation(view);
    if let Some((msg, _)) = notice {
        line1_tip.push_str(&format!("\n{msg}"));
    }
    let pause_info = match view {
        HostRunView::Live(r) if r.state == RunState::Paused => r.pause.as_ref(),
        _ => None,
    };
    let is_write_gate = pause_info.is_some_and(|p| p.tool.as_deref() == Some("write_memory"));
    let mut tip = format!("{state_text}\n{line1_tip}");
    if let Some(p) = pause_info {
        tip.push_str(&format!("\n{}", format_pause_body(p)));
        if let Some(detail) = p.args_detail.as_deref().filter(|s| !s.is_empty()) {
            tip.push('\n');
            tip.push_str(detail);
        }
    }

    let (block_rect, _) = ui.allocate_exact_size(Vec2::new(width, 32.0), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(block_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    child.set_clip_rect(block_rect);
    child.spacing_mut().item_spacing.x = 4.0;
    paint_status_indicator(&mut child, dot_color, spinning).on_hover_text(&tip);

    let mut inspect_write_clicked = false;
    if is_write_gate {
        let (btn_rect, btn) = child.allocate_exact_size(Vec2::splat(22.0), Sense::click());
        if child.is_rect_visible(btn_rect) && btn.hovered() {
            child.painter().rect_filled(
                btn_rect,
                CornerRadius::same(6),
                COLOR_DOT_AMBER.gamma_multiply(0.18),
            );
        }
        if child.is_rect_visible(btn_rect) {
            let page = Rect::from_center_size(btn_rect.center(), Vec2::new(8.0, 10.0));
            child.painter().rect_stroke(
                page,
                CornerRadius::same(1),
                Stroke::new(1.2_f32, COLOR_DOT_AMBER),
                StrokeKind::Inside,
            );
        }
        if btn
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Inspect pending write")
            .clicked()
        {
            inspect_write_clicked = true;
        }
    }

    (block_rect, inspect_write_clicked)
}

fn paint_status_indicator(ui: &mut Ui, color: Color32, spinning: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let c = rect.center();
    if spinning {
        let t = ui.input(|i| i.time) as f32;
        let start = t * 5.0;
        let segs = 14usize;
        let r = 3.8_f32;
        let pts: Vec<Pos2> = (0..=segs)
            .map(|k| {
                let a = start + (std::f32::consts::PI * 1.35) * (k as f32 / segs as f32);
                Pos2::new(c.x + r * a.cos(), c.y + r * a.sin())
            })
            .collect();
        ui.painter()
            .add(Shape::line(pts, Stroke::new(1.6_f32, color)));
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    } else {
        ui.painter().circle_filled(c, 3.5, color);
    }
    resp
}

fn draw_round_meter(ui: &mut Ui, view: &HostRunView, diameter: f32) -> (Rect, f32) {
    let (target_ratio, fill_color, host_local) = match view {
        HostRunView::Live(run) => (run.meter_ratio(), run.meter_color(), run.rounds.host_local),
        HostRunView::Offline { .. }
        | HostRunView::Legacy { .. }
        | HostRunView::ParseError { .. } => (0.0, COLOR_DOT_PURPLE, 0),
    };

    // Animate only between real value changes (no shimmer / idle motion).
    let animated = ui.ctx().animate_value_with_time(
        ui.id().with("bottom_bar_round_meter"),
        target_ratio,
        0.16,
    );

    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    if ui.is_rect_visible(rect) {
        let c = rect.center();
        let r = ROUND_RING_RADIUS.min((diameter * 0.5) - 1.5).max(3.0);
        // Subtle muted circular track.
        ui.painter().circle_stroke(
            c,
            r,
            Stroke::new(1.6_f32, COLOR_METER_TRACK.gamma_multiply(0.65)),
        );
        // Subtle clockwise progress arc starting at 12 o'clock (-PI/2).
        if animated >= 0.999 {
            ui.painter()
                .circle_stroke(c, r, Stroke::new(1.8_f32, fill_color.gamma_multiply(0.75)));
        } else if animated > 0.001 {
            let start = -std::f32::consts::FRAC_PI_2;
            let sweep = std::f32::consts::TAU * animated;
            let segs = ((animated * 28.0).ceil() as usize).clamp(4, 28);
            let pts: Vec<Pos2> = (0..=segs)
                .map(|k| {
                    let a = start + sweep * (k as f32 / segs as f32);
                    Pos2::new(c.x + r * a.cos(), c.y + r * a.sin())
                })
                .collect();
            ui.painter().add(Shape::line(
                pts,
                Stroke::new(1.8_f32, fill_color.gamma_multiply(0.75)),
            ));
        }
    }

    let mut tip = format!("{}\n{ROUND_METER_TOOLTIP}", format_round_counter(view));
    if host_local > 0 {
        tip.push_str(&format!("\n+{host_local} host-local"));
    }
    resp.on_hover_text(tip);
    (rect, target_ratio)
}

// ---------------------------------------------------------------------------
// Upward Step Mode Dropdown & Inline Non-Modal Popovers (Section 2.1 & 2.5)
// ---------------------------------------------------------------------------

fn draw_open_overlay(
    ctx: &egui::Context,
    t: &Tokens,
    bar: &mut BottomBarState,
    view: &HostRunView,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
    bar_ctx: &BottomBarContext,
) {
    let Some(overlay) = bar.open_overlay else {
        return;
    };
    let HostRunView::Live(run) = view else {
        bar.close_overlay();
        return;
    };

    // Close on Escape unconditionally.
    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        bar.close_overlay();
        return;
    }

    let just_opened = std::mem::take(&mut bar.overlay_just_opened);
    let (overlay_rect, anchor_rect) = match overlay {
        OpenOverlay::StepModeMenu => {
            let anchor = bar.mode_anchor;
            let pos = bar
                .mode_anchor
                .map(|r| Pos2::new(r.left(), r.top() - 6.0))
                .unwrap_or_else(|| {
                    Pos2::new(220.0, ctx.screen_rect().bottom() - FOOTER_HEIGHT - 6.0)
                });
            let guard_off = run.guard.as_deref() == Some("off");
            let resp = egui::Area::new(egui::Id::new("bottom_bar_step_mode_menu"))
                .order(Order::Foreground)
                .pivot(egui::Align2::LEFT_BOTTOM)
                .fixed_pos(pos)
                .show(ctx, |ui| {
                    popover_frame(t).show(ui, |ui| {
                        ui.set_min_width(292.0);
                        ui.set_max_width(320.0);
                        for mode in StepMode::ALL {
                            let selected = run.mode == mode;
                            let item_resp = draw_mode_menu_item(
                                ui,
                                t,
                                mode,
                                selected,
                                mode == StepMode::MutationGate && guard_off,
                            );
                            if item_resp.clicked() {
                                bar.close_overlay();
                                if !selected {
                                    dispatch_mode_async(Arc::clone(store), mode, ctx.clone());
                                }
                            }
                        }
                    });
                });
            (Some(resp.response.rect), anchor)
        }
        OpenOverlay::ResetPopover => {
            let anchor = bar.reset_anchor;
            let pos = bar
                .reset_anchor
                .map(|r| Pos2::new(r.left(), r.top() - 8.0))
                .unwrap_or_else(|| {
                    Pos2::new(14.0, ctx.screen_rect().bottom() - FOOTER_HEIGHT - 8.0)
                });
            let resp = egui::Area::new(egui::Id::new("bottom_bar_reset_popover"))
                .order(Order::Foreground)
                .pivot(egui::Align2::LEFT_BOTTOM)
                .fixed_pos(pos)
                .show(ctx, |ui| {
                    popover_frame(t).show(ui, |ui| {
                        ui.set_max_width(360.0);
                        ui.label(
                            RichText::new("Reset session")
                                .strong()
                                .size(13.0)
                                .color(t.ink),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "Reset session: cancels the turn and kills {} live process(es). Source edits, review revisions, snapshots and constraints are kept.",
                                run.live_targets
                            ))
                            .size(12.0)
                            .color(t.muted),
                        );
                        if let Some(prev) = run
                            .last_instruction_preview
                            .as_deref()
                            .filter(|s| !s.is_empty())
                        {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!("Last instruction: '{prev}'"))
                                    .size(11.5)
                                    .color(t.ink),
                            );
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let reset_btn = popover_btn(
                                ui,
                                "Reset Session",
                                COLOR_CONTROL_FILL,
                                t.purple,
                                t.ink,
                            );
                            if just_opened {
                                reset_btn.request_focus();
                            }
                            if reset_btn.clicked() {
                                bar.close_overlay();
                                dispatch_control_async(
                                    Arc::clone(store),
                                    ControlAction::Reset,
                                    (**run).clone(),
                                    Arc::clone(review_dirty),
                                    ctx.clone(),
                                );
                            }

                            if let Some(snap) = &bar_ctx.latest_snapshot {
                                let label = format!("Restore \"{}\"", snap.display_name);
                                let restore_btn = popover_btn(
                                    ui,
                                    &label,
                                    COLOR_CONTROL_FILL,
                                    t.cyan.gamma_multiply(0.75),
                                    t.ink,
                                );
                                if restore_btn.clicked() {
                                    bar.close_overlay();
                                    dispatch_reset_and_restore_async(
                                        Arc::clone(store),
                                        (**run).clone(),
                                        snap.id.clone(),
                                        Arc::clone(review_dirty),
                                        ctx.clone(),
                                    );
                                }
                            }

                            let cancel_btn = popover_btn(
                                ui,
                                "Cancel",
                                Color32::TRANSPARENT,
                                COLOR_CONTROL_BORDER,
                                t.muted,
                            );
                            if cancel_btn.clicked() {
                                bar.close_overlay();
                            }
                        });
                    });
                });
            (Some(resp.response.rect), anchor)
        }
        OpenOverlay::StopPopover => {
            let anchor = bar.stop_anchor;
            let pos = bar
                .stop_anchor
                .map(|r| Pos2::new(r.left(), r.top() - 8.0))
                .unwrap_or_else(|| {
                    Pos2::new(14.0, ctx.screen_rect().bottom() - FOOTER_HEIGHT - 8.0)
                });
            let active_turn = run.has_active_turn();
            let target_summary =
                format_live_targets_summary(run.live_targets, &bar_ctx.live_target_labels);
            let resp = egui::Area::new(egui::Id::new("bottom_bar_stop_popover"))
                .order(Order::Foreground)
                .pivot(egui::Align2::LEFT_BOTTOM)
                .fixed_pos(pos)
                .show(ctx, |ui| {
                    popover_frame(t).show(ui, |ui| {
                        ui.set_max_width(370.0);
                        ui.label(
                            RichText::new(if active_turn {
                                "Stop session"
                            } else {
                                "Live target attached"
                            })
                            .strong()
                            .size(13.0)
                            .color(t.ink),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("Stop the agent. {target_summary}"))
                                .size(12.0)
                                .color(t.muted),
                        );
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if active_turn {
                                let keep_btn = popover_btn(
                                    ui,
                                    "Stop, keep target frozen",
                                    COLOR_CONTROL_FILL,
                                    t.purple,
                                    t.ink,
                                );
                                if just_opened {
                                    keep_btn.request_focus();
                                }
                                if keep_btn.clicked() {
                                    bar.close_overlay();
                                    dispatch_control_async(
                                        Arc::clone(store),
                                        ControlAction::Stop(StopTargetOption::Keep),
                                        (**run).clone(),
                                        Arc::clone(review_dirty),
                                        ctx.clone(),
                                    );
                                }

                                let kill_btn = popover_btn(
                                    ui,
                                    "Stop and kill target",
                                    COLOR_STOP_HOVER_FILL,
                                    COLOR_DOT_RED,
                                    t.ink,
                                );
                                if kill_btn.clicked() {
                                    bar.close_overlay();
                                    dispatch_control_async(
                                        Arc::clone(store),
                                        ControlAction::Stop(StopTargetOption::Kill),
                                        (**run).clone(),
                                        Arc::clone(review_dirty),
                                        ctx.clone(),
                                    );
                                }

                                let cancel_btn = popover_btn(
                                    ui,
                                    "Cancel",
                                    Color32::TRANSPARENT,
                                    COLOR_CONTROL_BORDER,
                                    t.muted,
                                );
                                if cancel_btn.clicked() {
                                    bar.close_overlay();
                                }
                            } else {
                                let kill_btn = popover_btn(
                                    ui,
                                    "Kill and detach target(s)",
                                    COLOR_STOP_HOVER_FILL,
                                    COLOR_DOT_RED,
                                    t.ink,
                                );
                                if kill_btn.clicked() {
                                    bar.close_overlay();
                                    dispatch_control_async(
                                        Arc::clone(store),
                                        ControlAction::Stop(StopTargetOption::Kill),
                                        (**run).clone(),
                                        Arc::clone(review_dirty),
                                        ctx.clone(),
                                    );
                                }

                                let cancel_btn = popover_btn(
                                    ui,
                                    "Cancel",
                                    COLOR_CONTROL_FILL,
                                    COLOR_CONTROL_BORDER_HOVER,
                                    t.ink,
                                );
                                if just_opened {
                                    cancel_btn.request_focus();
                                }
                                if cancel_btn.clicked() {
                                    bar.close_overlay();
                                }
                            }
                        });
                    });
                });
            (Some(resp.response.rect), anchor)
        }
    };

    // Dismiss on click outside both the popover and its anchor button (never on the open frame).
    if !just_opened {
        let clicked_outside = ctx.input(|i| {
            if !i.pointer.any_pressed() {
                return false;
            }
            let Some(pos) = i.pointer.interact_pos() else {
                return false;
            };
            let in_overlay = overlay_rect.is_some_and(|r| r.contains(pos));
            let in_anchor = anchor_rect.is_some_and(|r| r.contains(pos));
            !in_overlay && !in_anchor
        });
        if clicked_outside {
            bar.close_overlay();
        }
    }
}

fn popover_frame(_t: &Tokens) -> Frame {
    Frame::NONE
        .fill(Color32::from_rgb(0x13, 0x17, 0x22))
        .stroke(Stroke::new(1.0_f32, COLOR_CONTROL_BORDER_HOVER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

fn popover_btn(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    border: Color32,
    text_color: Color32,
) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(text_color))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(0.0, 28.0)),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

fn draw_mode_menu_item(
    ui: &mut Ui,
    t: &Tokens,
    mode: StepMode,
    selected: bool,
    show_guard_off: bool,
) -> Response {
    let w = ui.available_width().max(260.0);
    let h = 44.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            t.purple.gamma_multiply(0.18)
        } else if hovered {
            COLOR_ICON_HOVER_FILL
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if selected {
            Stroke::new(1.0_f32, t.purple.gamma_multiply(0.7))
        } else {
            Stroke::NONE
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.top() + 14.0),
            egui::Align2::LEFT_CENTER,
            mode.label(),
            FontId::proportional(12.5),
            if selected { Color32::WHITE } else { t.ink },
        );
        if show_guard_off {
            ui.painter().text(
                Pos2::new(rect.right() - 10.0, rect.top() + 14.0),
                egui::Align2::RIGHT_CENTER,
                "host guard off",
                FontId::proportional(10.5),
                COLOR_DOT_AMBER,
            );
        }
        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.top() + 31.0),
            egui::Align2::LEFT_CENTER,
            mode.description(),
            FontId::proportional(11.0),
            t.muted,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub fn format_live_targets_summary(live_targets: u32, labels: &[String]) -> String {
    if labels.is_empty() {
        format!("{live_targets} live process(es).")
    } else {
        format!("{live_targets} live process(es): {}.", labels.join(", "))
    }
}

// ---------------------------------------------------------------------------
// Unit Tests, Fixture Matrix & Headless Render Verification
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_model_refuses_a_secret_field_without_sending() {
        let err = post_model(&json!({
            "provider": "xai",
            "api_key": "sk-sentinel-do-not-leak"
        }))
        .unwrap_err();
        assert!(err.contains("secret"), "{err}");
        assert!(!err.contains("sk-sentinel"), "{err}");
    }

    #[test]
    fn scrub_secret_strips_the_key_from_an_error() {
        let shown = scrub_secret(
            "connection failed for sk-sentinel-do-not-leak",
            "sk-sentinel-do-not-leak",
        );
        assert!(!shown.contains("sk-sentinel"), "{shown}");
        assert!(shown.contains("[redacted]"), "{shown}");
        assert!(!response_echoes_secret(
            &json!({ "provider": "xai", "message": "Key is set." }),
            "xai",
        ));
        assert!(response_echoes_secret(
            &json!({ "error": "rejected sk-sentinel-do-not-leak" }),
            "sk-sentinel-do-not-leak",
        ));
    }

    fn glyph_bounds(kind: TransportButtonKind) -> Rect {
        let ctx = egui::Context::default();
        let c = Pos2::new(40.0, 40.0);
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            let p = ctx.layer_painter(egui::LayerId::background());
            paint_transport_glyph(&p, c, kind, Color32::WHITE);
        });
        out.shapes.iter().fold(Rect::NOTHING, |acc, s| {
            acc.union(s.shape.visual_bounding_rect())
        })
    }

    #[test]
    fn stop_glyph_matches_the_other_transport_icons() {
        use TransportButtonKind::*;
        let extents: Vec<f32> = [Reset, Pause, Play, Step, FastForward]
            .into_iter()
            .map(|k| glyph_bounds(k).size().max_elem())
            .collect();
        let lo = extents.iter().copied().fold(f32::MAX, f32::min);
        let hi = extents.iter().copied().fold(f32::MIN, f32::max);
        let stop = glyph_bounds(Stop).size();
        assert!((stop.x - stop.y).abs() < 0.01, "stop is a square: {stop:?}");
        assert!(
            stop.x >= lo && stop.x <= hi,
            "stop {} pt should sit within the other glyphs' {lo}..{hi} pt extents",
            stop.x
        );
        assert!(stop.x > 12.0, "stop glyph was sized up from 12 pt");
    }

    #[test]
    fn stop_button_uses_the_transport_hit_square() {
        let (rep, _) = render_fixture_at(
            parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json")),
            1280.0,
            800.0,
        );
        // Reset, Pause, Stop, Play, Step, Fast-Forward.
        for r in &rep.control_rects[..6] {
            assert_eq!(r.size(), Vec2::splat(TRANSPORT_BTN), "{r:?}");
        }
    }

    #[test]
    fn step_mode_tooltip_always_names_the_selector() {
        let live = ControlSlot::on("Step Mode: Mutation Gate - pause before writes");
        assert_eq!(step_mode_tooltip(&live), live.tooltip);
        let off = ControlSlot::off("Host offline");
        assert_eq!(step_mode_tooltip(&off), "Step Mode\nHost offline");
    }

    const FIXTURES: &[(&str, &str)] = &[
        (
            "offline",
            include_str!("../fixtures/bottom_bar/offline.json"),
        ),
        (
            "legacy_host",
            include_str!("../fixtures/bottom_bar/legacy_host.json"),
        ),
        (
            "idle_never",
            include_str!("../fixtures/bottom_bar/idle_never.json"),
        ),
        (
            "idle_done",
            include_str!("../fixtures/bottom_bar/idle_done.json"),
        ),
        (
            "running",
            include_str!("../fixtures/bottom_bar/running.json"),
        ),
        (
            "pausing_model",
            include_str!("../fixtures/bottom_bar/pausing_model.json"),
        ),
        (
            "paused_guard_write_memory",
            include_str!("../fixtures/bottom_bar/paused_guard_write_memory.json"),
        ),
        (
            "paused_post_breakpoint",
            include_str!("../fixtures/bottom_bar/paused_post_breakpoint.json"),
        ),
        (
            "paused_round_end",
            include_str!("../fixtures/bottom_bar/paused_round_end.json"),
        ),
        (
            "stepping",
            include_str!("../fixtures/bottom_bar/stepping.json"),
        ),
        (
            "fast_forward",
            include_str!("../fixtures/bottom_bar/fast_forward.json"),
        ),
        (
            "awaiting_review",
            include_str!("../fixtures/bottom_bar/awaiting_review.json"),
        ),
        (
            "stopping",
            include_str!("../fixtures/bottom_bar/stopping.json"),
        ),
        ("error", include_str!("../fixtures/bottom_bar/error.json")),
        (
            "over_budget",
            include_str!("../fixtures/bottom_bar/over_budget.json"),
        ),
    ];

    fn render_fixture_at(
        view: HostRunView,
        width: f32,
        height: f32,
    ) -> (BottomBarLayoutReport, egui::FullOutput) {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);

        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let bar_ctx = BottomBarContext {
            latest_snapshot: Some(LatestSnapshotInfo {
                id: "snap-1".into(),
                display_name: "before-patch".into(),
            }),
            live_target_labels: vec!["pid 4242 bugsum".into()],
            project: None,
            index_status: None,
        };

        let mut report = BottomBarLayoutReport::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height))),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            let (_eff, rep) = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            report = rep;
        });
        (report, out)
    }

    #[test]
    fn no_empty_clicked_handlers_in_transport() {
        let src = include_str!("transport.rs");
        let bytes = src.as_bytes();
        let needle = ".clicked()";
        let mut pos = 0;
        let mut count = 0;
        while let Some(idx) = src[pos..].find(needle) {
            let abs = pos + idx + needle.len();
            pos = abs;
            // Skip self-reference inside this test function.
            if src[..abs].ends_with("\".clicked()") {
                continue;
            }
            count += 1;
            let rest = &src[abs..];
            if let Some(brace_rel) = rest.find('{') {
                // Only inspect `{ ... }` directly belonging to this `if ...clicked() {`.
                let between = &rest[..brace_rel];
                if between.contains(';') {
                    continue;
                }
                let after_open = &rest[brace_rel + 1..];
                let mut trimmed = after_open.trim_start();
                while trimmed.starts_with("//") {
                    if let Some(nl) = trimmed.find('\n') {
                        trimmed = trimmed[nl + 1..].trim_start();
                    } else {
                        break;
                    }
                }
                assert!(
                    !trimmed.starts_with('}'),
                    "empty .clicked() handler found near byte offset {abs} in transport.rs"
                );
            }
            let _ = bytes;
        }
        assert!(
            count >= 10,
            "expected real .clicked() handlers in transport.rs, saw {count}"
        );
    }

    #[test]
    fn gate_latch_fires_approve_at_most_once_per_pause() {
        let mut latch = GateLatch::default();
        let paused = |pid: u64| RunSnapshot {
            epoch: "e1".into(),
            state: RunState::Paused,
            pause_id: Some(pid),
            ..Default::default()
        };
        let key = match latch.claim(&paused(7)) {
            GateClaim::Dispatch(k) => k,
            other => panic!("first F10 must dispatch, got {other:?}"),
        };
        assert_eq!(key, ("e1".to_string(), 7));
        assert_eq!(latch.claim(&paused(7)), GateClaim::AlreadySent);
        assert_eq!(latch.claim(&paused(7)), GateClaim::AlreadySent);
        latch.release(&key);
        assert!(matches!(latch.claim(&paused(7)), GateClaim::Dispatch(_)));
        assert!(matches!(latch.claim(&paused(8)), GateClaim::Dispatch(_)));
        latch.release(&key);
        assert_eq!(latch.claim(&paused(8)), GateClaim::AlreadySent);
        let running = RunSnapshot {
            state: RunState::Running,
            pause_id: Some(9),
            ..Default::default()
        };
        assert_eq!(latch.claim(&running), GateClaim::NotPaused);
    }

    #[test]
    fn epoch_seq_ordering_drops_stale_and_resets_on_new_epoch() {
        let mut store = RunControlStore::default();
        let r1 = RunSnapshot {
            epoch: "e1".into(),
            seq: 10,
            state: RunState::Running,
            ..Default::default()
        };
        assert!(store.apply_run_snapshot(r1));

        // Older seq in same epoch is dropped.
        let stale = RunSnapshot {
            epoch: "e1".into(),
            seq: 9,
            state: RunState::Idle,
            ..Default::default()
        };
        assert!(!store.apply_run_snapshot(stale));
        assert!(matches!(
            store.view,
            HostRunView::Live(ref r) if r.seq == 10 && r.state == RunState::Running
        ));

        // Equal seq in same epoch is dropped.
        let dup = RunSnapshot {
            epoch: "e1".into(),
            seq: 10,
            state: RunState::Paused,
            ..Default::default()
        };
        assert!(!store.apply_run_snapshot(dup));

        // Newer seq in same epoch is accepted.
        let next = RunSnapshot {
            epoch: "e1".into(),
            seq: 11,
            state: RunState::Paused,
            pause_id: Some(3),
            ..Default::default()
        };
        assert!(store.apply_run_snapshot(next));
        assert!(matches!(
            store.view,
            HostRunView::Live(ref r) if r.seq == 11 && r.state == RunState::Paused
        ));

        // New epoch resets ordering even with lower seq.
        let new_epoch = RunSnapshot {
            epoch: "e2".into(),
            seq: 1,
            state: RunState::Idle,
            ..Default::default()
        };
        assert!(store.apply_run_snapshot(new_epoch));
        assert!(matches!(
            store.view,
            HostRunView::Live(ref r) if r.epoch == "e2" && r.seq == 1
        ));
    }

    #[test]
    fn state_to_enable_matrix_matches_spec_for_all_fixtures() {
        let by_name = |name: &str| -> HostRunView {
            let raw = FIXTURES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, s)| *s)
                .expect("fixture exists");
            parse_status_fixture(raw)
        };

        // Offline: all disabled with non-empty tooltips.
        let m = compute_control_matrix(&by_name("offline"));
        assert!(!m.reset.enabled && !m.pause.enabled && !m.play.enabled);
        assert!(!m.step.enabled && !m.fast_forward.enabled && !m.stop.enabled);
        assert!(!m.mode_dropdown.enabled);
        assert!(m.play.tooltip.contains("offline"));

        // Legacy host: all disabled with "Host too old" tooltip.
        let m = compute_control_matrix(&by_name("legacy_host"));
        assert!(!m.play.enabled && !m.stop.enabled && !m.mode_dropdown.enabled);
        assert!(m.play.tooltip.to_ascii_lowercase().contains("host too old"));

        // Idle (never run): Play focuses composer, Reset/Pause/Step/FF/Stop disabled.
        let m = compute_control_matrix(&by_name("idle_never"));
        assert!(!m.reset.enabled);
        assert!(!m.pause.enabled);
        assert!(m.play.enabled);
        assert!(!m.step.enabled);
        assert!(!m.fast_forward.enabled);
        assert!(!m.stop.enabled);
        assert!(m.mode_dropdown.enabled);

        // Idle (done, rounds.used > 0): Reset enabled, Stop disabled (no live targets).
        let m = compute_control_matrix(&by_name("idle_done"));
        assert!(m.reset.enabled);
        assert!(m.play.enabled);
        assert!(!m.stop.enabled);

        // Running: Reset, Pause, Step, FF, Stop enabled; Play disabled.
        let m = compute_control_matrix(&by_name("running"));
        assert!(m.reset.enabled && m.pause.enabled && !m.play.enabled);
        assert!(m.step.enabled && m.fast_forward.enabled && m.stop.enabled);

        // Pausing: Pause/Play/Step/FF disabled, Stop still enabled to abort slow model call.
        let m = compute_control_matrix(&by_name("pausing_model"));
        assert!(!m.pause.enabled && !m.play.enabled && !m.step.enabled && !m.fast_forward.enabled);
        assert!(m.stop.enabled);

        // Paused in Mutation Gate on intrusive write_memory:
        // Play + Step approve; Fast-Forward MUST be disabled with explicit tooltip.
        let m = compute_control_matrix(&by_name("paused_guard_write_memory"));
        assert!(m.play.enabled && m.step.enabled && m.stop.enabled && m.reset.enabled);
        assert!(!m.pause.enabled);
        assert!(!m.fast_forward.enabled);
        assert!(m.fast_forward.tooltip.contains("Mutation Gate"));
        assert!(m
            .step
            .tooltip
            .contains("Approve and run once: write_memory"));
        assert!(m.play.tooltip.contains("Approve and continue"));

        // Paused in Semantic Step: Play, Step, FF, Stop, Reset all enabled.
        let m = compute_control_matrix(&by_name("paused_post_breakpoint"));
        assert!(m.play.enabled && m.step.enabled && m.fast_forward.enabled && m.stop.enabled);
        assert!(!m.pause.enabled);

        // Awaiting review (with live_targets == 1): Play (composer focus), Reset, Stop enabled.
        let m = compute_control_matrix(&by_name("awaiting_review"));
        assert!(m.play.enabled && m.reset.enabled && m.stop.enabled);
        assert!(!m.pause.enabled && !m.step.enabled && !m.fast_forward.enabled);

        // Stopping: all transport controls disabled (no duplicate Stop/Pause clicks).
        let m = compute_control_matrix(&by_name("stopping"));
        assert!(!m.reset.enabled && !m.pause.enabled && !m.play.enabled);
        assert!(!m.step.enabled && !m.fast_forward.enabled && !m.stop.enabled);

        // Error: Reset enabled (rounds.used == 2), others disabled.
        let m = compute_control_matrix(&by_name("error"));
        assert!(m.reset.enabled && !m.pause.enabled && !m.play.enabled && !m.stop.enabled);
    }

    #[test]
    fn all_fixtures_render_cleanly_at_1280_900_and_740_without_clipping() {
        for &(name, raw) in FIXTURES {
            let view = parse_status_fixture(raw);
            let expected_ratio = match &view {
                HostRunView::Live(r) => r.meter_ratio(),
                _ => 0.0,
            };

            for (w, h) in [(1280.0_f32, 800.0_f32), (900.0, 700.0), (740.0, 700.0)] {
                let (rep, out) = render_fixture_at(view.clone(), w, h);
                assert!(
                    !out.shapes.is_empty(),
                    "fixture {name} @ {w}x{h} rendered zero shapes"
                );
                assert!(
                    (rep.footer_rect.height() - FOOTER_HEIGHT).abs() < 1.0,
                    "fixture {name} @ {w}x{h} footer height {} != {FOOTER_HEIGHT}",
                    rep.footer_rect.height()
                );
                assert!(
                    !format!("{:?}", out.shapes).contains("Step Mode"),
                    "{name} @ {w}: the bar paints no Step Mode label"
                );
                assert_eq!(rep.showed_meter, w >= 760.0, "{name} @ {w}");
                assert_eq!(rep.compact_stop, w < 760.0, "{name} @ {w}");
                assert_eq!(
                    rep.zone_dividers_drawn, 0,
                    "{name} @ {w}: the bottom bar draws no zone dividers"
                );
                if w >= 760.0 {
                    assert!(
                        (rep.meter_ratio - expected_ratio).abs() < 1e-5,
                        "fixture {name}: meter_ratio {} != expected {expected_ratio}",
                        rep.meter_ratio
                    );
                }
                for rect in &rep.control_rects {
                    assert!(
                        rect.left() >= -0.5 && rect.right() <= w + 0.5,
                        "fixture {name} @ {w}x{h}: control rect {rect:?} clipped horizontally"
                    );
                    assert!(
                        rect.top() >= rep.footer_rect.top() - 1.0
                            && rect.bottom() <= rep.footer_rect.bottom() + 1.0,
                        "fixture {name} @ {w}x{h}: control rect {rect:?} overflowed footer {:?}",
                        rep.footer_rect
                    );
                }
                for pair in rep.control_rects.windows(2) {
                    assert!(
                        pair[0].right() <= pair[1].left() + 0.5,
                        "fixture {name} @ {w}x{h}: overlapping controls {:?} and {:?}",
                        pair[0],
                        pair[1]
                    );
                }
            }
        }
    }

    #[test]
    fn idle_and_awaiting_review_play_focuses_composer_without_network() {
        let ctx = egui::Context::default();
        let store = Arc::new(Mutex::new(RunControlStore::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();

        for fixture in [
            include_str!("../fixtures/bottom_bar/idle_never.json"),
            include_str!("../fixtures/bottom_bar/awaiting_review.json"),
        ] {
            let HostRunView::Live(run) = parse_status_fixture(fixture) else {
                panic!("expected live view");
            };
            let eff = trigger_play(&ctx, &mut bar, &store, &run, &dirty);
            assert_eq!(eff, TransportUiEffect::FocusComposer);
        }
    }

    #[test]
    fn upward_dropdown_and_inline_popovers_render_above_footer_and_close_on_esc() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);

        let bar_ctx = BottomBarContext {
            latest_snapshot: Some(LatestSnapshotInfo {
                id: "snap-9".into(),
                display_name: "clean-baseline".into(),
            }),
            live_target_labels: vec!["pid 4242 bugsum".into()],
            project: None,
            index_status: None,
        };
        let dirty = Arc::new(AtomicBool::new(false));

        for (overlay, fixture) in [
            (
                OpenOverlay::StepModeMenu,
                include_str!("../fixtures/bottom_bar/paused_guard_write_memory.json"),
            ),
            (
                OpenOverlay::ResetPopover,
                include_str!("../fixtures/bottom_bar/running.json"),
            ),
            (
                OpenOverlay::StopPopover,
                include_str!("../fixtures/bottom_bar/running.json"),
            ),
            (
                OpenOverlay::StopPopover,
                include_str!("../fixtures/bottom_bar/awaiting_review.json"),
            ),
        ] {
            let view = parse_status_fixture(fixture);
            let store = Arc::new(Mutex::new(RunControlStore {
                view,
                last_notice: None,
            }));
            let mut bar = BottomBarState::default();
            bar.toggle_overlay(overlay);

            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            });
            assert!(!out.shapes.is_empty());
            assert_eq!(bar.open_overlay, Some(overlay));

            // Pressing Escape closes the overlay with zero side effects.
            let esc_raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events: vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: Some(Key::Escape),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(esc_raw, |ctx| {
                let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            });
            assert_eq!(bar.open_overlay, None, "Esc must close {overlay:?}");
        }
    }

    #[test]
    fn round_counter_and_meter_colors_follow_budget_thresholds() {
        let never = parse_status_fixture(include_str!("../fixtures/bottom_bar/idle_never.json"));
        assert_eq!(format_round_counter(&never), "Round: - / 8");
        if let HostRunView::Live(r) = &never {
            assert_eq!(r.meter_ratio(), 0.0);
        }

        let running = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        assert_eq!(format_round_counter(&running), "Round: 3 / 8");
        if let HostRunView::Live(r) = &running {
            assert!((r.meter_ratio() - 3.0 / 8.0).abs() < 1e-5);
            assert_eq!(r.meter_color(), COLOR_DOT_PURPLE);
        }

        let ff = parse_status_fixture(include_str!("../fixtures/bottom_bar/fast_forward.json"));
        if let HostRunView::Live(r) = &ff {
            // 6 / 8 == 0.75 -> amber budget threshold.
            assert_eq!(r.meter_color(), COLOR_DOT_AMBER);
        }

        let over = parse_status_fixture(include_str!("../fixtures/bottom_bar/over_budget.json"));
        assert_eq!(format_round_counter(&over), "Round: 9 / 8 +1");
        if let HostRunView::Live(r) = &over {
            assert_eq!(r.meter_ratio(), 1.0);
            assert_eq!(r.meter_color(), COLOR_DOT_RED);
        }
    }

    #[test]
    fn shortcuts_respect_keyboard_focus_and_modifier_precedence() {
        // F-keys (focused TextEdit or not, see the headless F10 test below).
        for (inp, want) in [
            (
                TransportShortcutInput {
                    key_f5: true,
                    ..Default::default()
                },
                TransportShortcut::Play,
            ),
            (
                TransportShortcutInput {
                    shift: true,
                    key_f5: true,
                    ..Default::default()
                },
                TransportShortcut::Stop,
            ),
            (
                TransportShortcutInput {
                    key_f6: true,
                    ..Default::default()
                },
                TransportShortcut::Pause,
            ),
            (
                TransportShortcutInput {
                    key_f10: true,
                    ..Default::default()
                },
                TransportShortcut::Step,
            ),
        ] {
            assert_eq!(decide_transport_shortcut(inp), Some(want));
        }
        // An open chat popover owns Esc, even with a bottom-bar overlay open.
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                has_open_overlay: true,
                chat_popover_open: true,
                key_esc: true,
                ..Default::default()
            }),
            None
        );
        // Esc closes an open popover even when focus is inside a widget.
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                has_open_overlay: true,
                key_esc: true,
                ..Default::default()
            }),
            Some(TransportShortcut::ClosePopover)
        );
        // Modifier precedence on F5.
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                ctrl: true,
                shift: true,
                key_f5: true,
                ..Default::default()
            }),
            Some(TransportShortcut::Reset)
        );
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                ctrl: true,
                key_f5: true,
                ..Default::default()
            }),
            Some(TransportShortcut::FastForward)
        );
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                shift: true,
                key_f5: true,
                ..Default::default()
            }),
            Some(TransportShortcut::Stop)
        );
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                key_f5: true,
                ..Default::default()
            }),
            Some(TransportShortcut::Play)
        );
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                key_f6: true,
                ..Default::default()
            }),
            Some(TransportShortcut::Pause)
        );
        assert_eq!(
            decide_transport_shortcut(TransportShortcutInput {
                key_f10: true,
                ..Default::default()
            }),
            Some(TransportShortcut::Step)
        );
    }

    #[test]
    fn control_payload_includes_required_ids_and_options() {
        let HostRunView::Live(paused) = parse_status_fixture(include_str!(
            "../fixtures/bottom_bar/paused_guard_write_memory.json"
        )) else {
            panic!("expected live snapshot");
        };

        let step = build_control_payload(ControlAction::Step, &paused, "req-1".into());
        assert_eq!(step["action"], "step");
        assert_eq!(step["request_id"], "req-1");
        assert_eq!(step["turn_id"], "t-01HF9B");
        assert_eq!(step["pause_id"], 17);

        let stop = build_control_payload(
            ControlAction::Stop(StopTargetOption::Kill),
            &paused,
            "req-2".into(),
        );
        assert_eq!(stop["action"], "stop");
        assert_eq!(stop["options"]["target"], "kill");
        assert!(stop.get("pause_id").is_none());
    }

    #[test]
    fn stop_behavior_decides_popover_or_direct_dispatch() {
        use StopBehavior::*;
        assert_eq!(decide_stop(1, Ask), StopDecision::Popover);
        assert_eq!(
            decide_stop(2, KeepFrozen),
            StopDecision::Dispatch(StopTargetOption::Keep)
        );
        assert_eq!(
            decide_stop(1, Kill),
            StopDecision::Dispatch(StopTargetOption::Kill)
        );
        for b in [Ask, KeepFrozen, Kill] {
            assert_eq!(
                decide_stop(0, b),
                StopDecision::Dispatch(StopTargetOption::Keep)
            );
        }

        let ctx = egui::Context::default();
        let store = Arc::new(Mutex::new(RunControlStore::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let HostRunView::Live(run) =
            parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"))
        else {
            panic!("expected live view");
        };
        assert!(run.live_targets > 0);
        let mut bar = BottomBarState::default();
        assert_eq!(bar.stop_behavior, Ask);
        trigger_stop(&ctx, &mut bar, &store, &run, &dirty);
        assert_eq!(bar.open_overlay, Some(OpenOverlay::StopPopover));
    }

    #[test]
    fn default_mode_resync_only_for_hosts_that_report_a_differing_default() {
        let status = |default_mode: Option<&str>| {
            let mut run = serde_json::json!({ "epoch": "e7", "mode": "tool_step" });
            if let Some(m) = default_mode {
                run["default_mode"] = serde_json::json!(m);
            }
            serde_json::json!({ "run": run })
        };
        let gate = StepMode::MutationGate;
        assert_eq!(default_mode_resync(&status(None), gate, None), None);
        assert_eq!(
            default_mode_resync(&status(Some("mutation_gate")), gate, None),
            None
        );
        assert_eq!(
            default_mode_resync(&status(Some("semantic_step")), gate, None).as_deref(),
            Some("e7")
        );
        let tried = ("e7".to_string(), gate);
        assert_eq!(
            default_mode_resync(&status(Some("semantic_step")), gate, Some(&tried)),
            None
        );
        let other_epoch = ("e6".to_string(), gate);
        assert!(
            default_mode_resync(&status(Some("semantic_step")), gate, Some(&other_epoch)).is_some()
        );

        let body = default_mode_payload(gate, "req-9".into());
        assert_eq!(body["scope"], "default");
        assert_eq!(body["mode"], "mutation_gate");
        assert_eq!(body["request_id"], "req-9");
    }

    #[test]
    fn fix_loop_policy_resync_only_for_hosts_that_report_a_differing_value() {
        let status = |value: Option<bool>| {
            let mut run = serde_json::json!({ "epoch": "e7", "mode": "tool_step" });
            if let Some(v) = value {
                run["hard_break_on_fix_loop_close"] = serde_json::json!(v);
            }
            serde_json::json!({ "run": run })
        };
        assert_eq!(fix_loop_policy_resync(&status(None), true, None), None);
        assert_eq!(
            fix_loop_policy_resync(&status(Some(true)), true, None),
            None
        );
        assert_eq!(
            fix_loop_policy_resync(&status(Some(false)), true, None).as_deref(),
            Some("e7")
        );
        let tried = ("e7".to_string(), true);
        assert_eq!(
            fix_loop_policy_resync(&status(Some(false)), true, Some(&tried)),
            None
        );
        let other_epoch = ("e6".to_string(), true);
        assert!(fix_loop_policy_resync(&status(Some(false)), true, Some(&other_epoch)).is_some());
        assert_eq!(
            fix_loop_policy_resync(&status(Some(true)), false, None).as_deref(),
            Some("e7")
        );

        let body = fix_loop_policy_payload(true, "req-9".into());
        assert_eq!(body["hard_break_on_fix_loop_close"], true);
        assert_eq!(body["request_id"], "req-9");
    }

    #[test]
    fn fix_loop_policy_apply_posts_once_and_takes_the_host_run_snapshot() {
        let store = Arc::new(Mutex::new(RunControlStore::default()));
        let mut sent = Vec::new();
        let ok = apply_fix_loop_policy_with(&store, true, "req-1".into(), |body| {
            sent.push(body);
            Ok((
                200,
                json!({ "ok": true, "run": {
                    "epoch": "e1", "seq": 3, "state": "idle", "mode": "semantic_step",
                    "hard_break_on_fix_loop_close": true
                }}),
            ))
        });
        assert_eq!(ok, Ok(()));
        assert_eq!(sent, vec![fix_loop_policy_payload(true, "req-1".into())]);
        let applied = match &store.lock().unwrap().view {
            HostRunView::Live(s) => s.hard_break_on_fix_loop_close,
            other => panic!("expected a live run view, got {other:?}"),
        };
        assert_eq!(applied, Some(true));

        let err = apply_fix_loop_policy_with(&store, false, "req-2".into(), |_| {
            Ok((400, json!({ "ok": false, "error": "bad_request" })))
        });
        assert_eq!(err, Err("HTTP 400: bad_request".into()));
        let unreachable =
            apply_fix_loop_policy_with(&store, false, "req-3".into(), |_| Err("down".into()));
        assert_eq!(unreachable, Err("down".into()));
    }

    #[test]
    fn request_ids_are_unique_uuid_v4_shaped() {
        let a = next_request_id();
        let b = next_request_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
    }

    #[test]
    fn paused_round_end_with_null_intrusive_parses_cleanly_as_paused() {
        let view =
            parse_status_fixture(include_str!("../fixtures/bottom_bar/paused_round_end.json"));
        let HostRunView::Live(run) = view else {
            panic!("round_end pause with null intrusive must parse as Live, got {view:?}");
        };
        assert_eq!(run.state, RunState::Paused);
        assert_eq!(run.mode, StepMode::MutationGate);
        let pause = run.pause.as_ref().expect("pause present");
        assert_eq!(pause.boundary, PauseBoundary::RoundEnd);
        assert_eq!(pause.tool, None);
        assert_eq!(pause.class, None);
        assert!(!pause.intrusive);
        assert_eq!(pause.summary, "model replied without tool calls");

        let m = compute_control_matrix(&HostRunView::Live(run));
        assert!(m.play.enabled && m.step.enabled && m.stop.enabled);
        assert!(!m.fast_forward.enabled);
    }

    #[test]
    fn malformed_run_object_surfaces_parse_error_not_legacy_host() {
        let malformed = serde_json::json!({
            "ok": true,
            "status": "running",
            "run": {
                "state": "not_a_real_state_variant",
                "seq": 99
            }
        });
        let mut store = RunControlStore::default();
        store.apply_status_value(&malformed);
        assert!(
            matches!(store.view, HostRunView::ParseError { .. }),
            "malformed status.run must surface ParseError, got {:?}",
            store.view
        );
        let m = compute_control_matrix(&store.view);
        assert!(!m.play.enabled);
        assert!(
            !m.play.tooltip.to_ascii_lowercase().contains("host too old"),
            "parse error tooltip must not falsely blame old host: {}",
            m.play.tooltip
        );
        assert!(m.play.tooltip.to_ascii_lowercase().contains("parse error"));
    }

    #[test]
    fn meter_left_edge_stays_anchored_across_running_and_paused_states() {
        let running = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let paused = parse_status_fixture(include_str!(
            "../fixtures/bottom_bar/paused_guard_write_memory.json"
        ));
        let (rep_run, _) = render_fixture_at(running, 1280.0, 800.0);
        let (rep_paused, _) = render_fixture_at(paused, 1280.0, 800.0);
        let mr_run = rep_run.meter_rect.expect("running meter");
        let mr_paused = rep_paused.meter_rect.expect("paused meter");
        assert!(
            (mr_run.left() - mr_paused.left()).abs() < 0.5,
            "meter left edge shifted: running={} paused={}",
            mr_run.left(),
            mr_paused.left()
        );
        assert!(
            (mr_run.width() - mr_paused.width()).abs() < 0.5,
            "meter width shifted: running={} paused={}",
            mr_run.width(),
            mr_paused.width()
        );
    }

    #[test]
    fn status_and_round_ring_are_right_aligned_without_overflow() {
        let running = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        for w in [1280.0_f32, 900.0, 760.0, 740.0] {
            let (rep, _) = render_fixture_at(running.clone(), w, 800.0);
            let status_r = rep.status_rect.expect("status rect");
            assert!(
                status_r.left() > rep.footer_rect.center().x,
                "status should sit on right half at width {w}: {status_r:?}"
            );
            assert!(
                status_r.right() <= rep.footer_rect.right() + 0.5,
                "status overflows right edge at width {w}: {status_r:?}"
            );
            // Transport icons + step mode stay on the left half.
            let mode_rect = rep.control_rects[6];
            assert!(
                mode_rect.right() < status_r.left(),
                "step mode should stay left of right-aligned status at width {w}"
            );
            if w >= 760.0 {
                let mr = rep.meter_rect.expect("meter ring");
                assert!(
                    (mr.width() - ROUND_RING_SIZE).abs() < 0.5
                        && (mr.height() - ROUND_RING_SIZE).abs() < 0.5,
                    "round meter should be {ROUND_RING_SIZE}x{ROUND_RING_SIZE} ring: {mr:?}"
                );
                assert!(
                    mr.left() > status_r.right(),
                    "ring should sit to the right of status dot at width {w}: status={status_r:?} ring={mr:?}"
                );
                let inner_right = rep.footer_rect.right() - 14.0;
                assert!(
                    (mr.right() - inner_right).abs() < 1.5,
                    "ring should align flush to right inner edge at width {w}: mr={mr:?} inner_right={inner_right}"
                );
            } else {
                assert!(rep.meter_rect.is_none());
            }
        }
    }

    #[test]
    fn round_progress_renders_circular_ring_track_and_clockwise_arc() {
        let collect = |view: HostRunView| {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let store = Arc::new(Mutex::new(RunControlStore {
                view,
                last_notice: None,
            }));
            let review_dirty = Arc::new(AtomicBool::new(false));
            let mut bar = BottomBarState::default();
            let mut rep = BottomBarLayoutReport::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    ..Default::default()
                },
                |ctx| {
                    let (_, r) = show_bottom_bar(
                        ctx,
                        &t,
                        &mut bar,
                        &store,
                        &review_dirty,
                        &BottomBarContext::default(),
                    );
                    rep = r;
                },
            );
            (rep, out)
        };

        // Running fixture has rounds.used > 0 -> track circle + clockwise progress arc from 12 o'clock.
        let running = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let (rep_run, out_run) = collect(running);
        let mr = rep_run.meter_rect.expect("running ring rect");
        let c = mr.center();
        let has_track = out_run.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Circle(circle)
                    if (circle.center - c).length() < 0.75
                        && (circle.radius - ROUND_RING_RADIUS).abs() < 0.5
                        && circle.stroke.width > 0.0
            )
        });
        assert!(has_track, "expected circular track stroke inside {mr:?}");

        let progress_arc = out_run.shapes.iter().find_map(|cs| match &cs.shape {
            Shape::Path(path)
                if path.points.len() >= 4 && mr.expand(2.0).contains(path.points[0]) =>
            {
                Some(&path.points)
            }
            _ => None,
        });
        let pts = progress_arc.expect("expected clockwise progress arc path for active rounds");
        // Starts at 12 o'clock (c.x, c.y - r) and sweeps clockwise (+x).
        assert!(
            (pts[0].x - c.x).abs() < 0.5 && (pts[0].y - (c.y - ROUND_RING_RADIUS)).abs() < 0.5,
            "arc must start at 12 o'clock: start={:?} center={c:?}",
            pts[0]
        );
        assert!(
            pts[1].x > pts[0].x,
            "arc must sweep clockwise from 12 o'clock: p0={:?} p1={:?}",
            pts[0],
            pts[1]
        );

        // Idle never-run snapshot has 0 rounds -> track circle only, no progress arc inside ring rect.
        let idle = HostRunView::Live(Box::default());
        let (rep_idle, out_idle) = collect(idle);
        let mr_idle = rep_idle.meter_rect.expect("idle ring rect");
        let has_idle_arc = out_idle.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                Shape::Path(path) if !path.points.is_empty() && mr_idle.expand(1.0).contains(path.points[0])
            )
        });
        assert!(
            !has_idle_arc,
            "idle 0-round ring must not draw a progress arc"
        );
    }

    #[test]
    fn pause_summary_deduplicates_leading_tool_name() {
        let dup = PauseInfo {
            reason: PauseReason::MutationGate,
            boundary: PauseBoundary::Pre,
            tool: Some("launch".into()),
            class: Some("lifecycle".into()),
            intrusive: true,
            summary: r#"launch {"binary":"/usr/local/bin/hello"}"#.into(),
            args_detail: None,
            memory_preview: None,
        };
        assert_eq!(
            format_pause_body(&dup),
            r#"before launch {"binary":"/usr/local/bin/hello"}"#
        );

        let distinct = PauseInfo {
            reason: PauseReason::MutationGate,
            boundary: PauseBoundary::Pre,
            tool: Some("write_memory".into()),
            class: Some("mutate-live".into()),
            intrusive: true,
            summary: "0x401000 <- 2a000000 (4 B)".into(),
            args_detail: None,
            memory_preview: None,
        };
        assert_eq!(
            format_pause_body(&distinct),
            "before write_memory 0x401000 <- 2a000000 (4 B)"
        );

        let round_end = PauseInfo {
            reason: PauseReason::Step,
            boundary: PauseBoundary::RoundEnd,
            tool: None,
            class: None,
            intrusive: false,
            summary: "model replied without tool calls".into(),
            args_detail: None,
            memory_preview: None,
        };
        assert_eq!(
            format_pause_body(&round_end),
            "at round end model replied without tool calls"
        );
    }

    #[test]
    fn write_memory_pause_renders_inspect_write_cta_and_emits_effect() {
        let mut snap = RunSnapshot {
            state: RunState::Paused,
            pause: Some(PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: Some("mutate-live".into()),
                intrusive: true,
                summary: "0x401000 <- 2a000000 (4 B)".into(),
                args_detail: None,
                memory_preview: None,
            }),
            ..Default::default()
        };
        let store = Arc::new(Mutex::new(RunControlStore {
            view: HostRunView::Live(Box::new(snap.clone())),
            ..Default::default()
        }));
        let review_dirty = Arc::new(AtomicBool::new(false));
        let t = Tokens::default();
        let ctx = egui::Context::default();
        let mut bar = BottomBarState::default();
        let mut effect = TransportUiEffect::None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ctx| {
                let (eff, _) = show_bottom_bar(
                    ctx,
                    &t,
                    &mut bar,
                    &store,
                    &review_dirty,
                    &BottomBarContext::default(),
                );
                effect = eff;
            },
        );
        assert_eq!(effect, TransportUiEffect::None);

        snap.pause.as_mut().unwrap().tool = Some("apply_patch".into());
        let store2 = Arc::new(Mutex::new(RunControlStore {
            view: HostRunView::Live(Box::new(snap)),
            ..Default::default()
        }));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ctx| {
                let (eff, _) = show_bottom_bar(
                    ctx,
                    &t,
                    &mut bar,
                    &store2,
                    &review_dirty,
                    &BottomBarContext::default(),
                );
                effect = eff;
            },
        );
        assert_eq!(effect, TransportUiEffect::None);
    }

    fn key_event(key: Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn screen_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn f10_in_a_focused_text_edit_approves_the_gate_through_transport() {
        let ctx = egui::Context::default();
        let run = RunSnapshot {
            epoch: "composer-f10".into(),
            turn_id: Some("t-1".into()),
            state: RunState::Paused,
            pause_id: Some(41),
            pause: Some(PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: Some("mutate-live".into()),
                intrusive: true,
                summary: "write_memory 4 B".into(),
                args_detail: None,
                memory_preview: None,
            }),
            ..Default::default()
        };
        let store = Arc::new(Mutex::new(RunControlStore {
            view: HostRunView::Live(Box::new(run)),
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let mut draft = String::new();
        let _ = ctx.run(screen_input(vec![]), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.text_edit_multiline(&mut draft).request_focus();
            });
        });
        let mut effect = TransportUiEffect::FocusComposer;
        let _ = ctx.run(
            screen_input(vec![key_event(Key::F10, egui::Modifiers::NONE)]),
            |ctx| {
                assert!(crate::shortcuts::text_input_focused(ctx));
                effect = handle_shortcuts(ctx, &mut bar, &store, &dirty);
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.text_edit_multiline(&mut draft);
                });
            },
        );
        assert_eq!(effect, TransportUiEffect::None);
        assert!(
            bar.is_pressed(TransportButtonKind::Step),
            "F10 reached the Step dispatch while typing"
        );
        assert!(draft.is_empty());
    }

    #[test]
    fn shift_f5_in_a_focused_text_edit_opens_the_stop_popover() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let run = RunSnapshot {
            epoch: "composer-stop".into(),
            turn_id: Some("t-2".into()),
            state: RunState::Running,
            live_targets: 1,
            ..Default::default()
        };
        let store = Arc::new(Mutex::new(RunControlStore {
            view: HostRunView::Live(Box::new(run)),
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let mut draft = String::new();
        // Frame-level modifiers stay NONE: Shift was already released when the frame ran.
        let mut frame = |events: Vec<egui::Event>, bar: &mut BottomBarState| {
            ctx.run(screen_input(events), |ctx| {
                handle_shortcuts(ctx, bar, &store, &dirty);
                show_bottom_bar(ctx, &t, bar, &store, &dirty, &BottomBarContext::default());
                egui::CentralPanel::default().show(ctx, |ui| {
                    let r = ui.add(egui::TextEdit::multiline(&mut draft).id_salt("composer"));
                    if draft.is_empty() && !r.has_focus() && bar.open_overlay.is_none() {
                        r.request_focus();
                    }
                });
            })
        };
        frame(vec![], &mut bar);
        frame(vec![], &mut bar);
        assert!(crate::shortcuts::text_input_focused(&ctx));
        frame(vec![key_event(Key::F5, egui::Modifiers::SHIFT)], &mut bar);
        assert_eq!(bar.open_overlay, Some(OpenOverlay::StopPopover));
        let mut shown = false;
        for _ in 0..3 {
            let out = frame(vec![], &mut bar);
            shown = format!("{:?}", out.shapes).contains("Stop, keep target frozen");
        }
        assert!(
            shown,
            "the Stop popover stays open after Shift+F5 from the composer"
        );
        assert_eq!(bar.open_overlay, Some(OpenOverlay::StopPopover));
    }

    #[test]
    fn esc_with_a_chat_popover_open_leaves_the_bottom_bar_overlay_alone() {
        let ctx = egui::Context::default();
        let store = Arc::new(Mutex::new(RunControlStore::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState {
            open_overlay: Some(OpenOverlay::StepModeMenu),
            ..Default::default()
        };
        let _ = ctx.run(screen_input(vec![]), |ctx| {
            egui::Area::new(egui::Id::new(CHAT_POPOVER_AREA_IDS[0]))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| ui.label("Mutation Gate"));
        });
        let mut esc_left_for_chat = false;
        let _ = ctx.run(
            screen_input(vec![key_event(Key::Escape, egui::Modifiers::NONE)]),
            |ctx| {
                assert!(chat_popover_open(ctx));
                handle_shortcuts(ctx, &mut bar, &store, &dirty);
                esc_left_for_chat = ctx.input(|i| i.key_pressed(Key::Escape));
            },
        );
        assert!(esc_left_for_chat, "the chat popover still sees its Esc");
        assert_eq!(bar.open_overlay, Some(OpenOverlay::StepModeMenu));

        let mut esc_consumed = false;
        let _ = ctx.run(
            screen_input(vec![key_event(Key::Escape, egui::Modifiers::NONE)]),
            |ctx| {
                assert!(!chat_popover_open(ctx));
                handle_shortcuts(ctx, &mut bar, &store, &dirty);
                esc_consumed = !ctx.input(|i| i.key_pressed(Key::Escape));
            },
        );
        assert_eq!(bar.open_overlay, None, "next Esc closes the overlay");
        assert!(
            esc_consumed,
            "and is consumed so the composer does not also blur"
        );
    }

    #[test]
    fn project_chip_respects_tier_caps_gaps_and_fixed_status_alignment() {
        let long_name = "super-long-workspace-project-name-that-must-tail-truncate-cleanly-across-every-viewport-tier";
        let proj = BottomBarProjectInfo {
            name: long_name.into(),
            id: "proj-42".into(),
            workspace_path: Some("/workspace/super-long-project".into()),
            origin: Some("github".into()),
        };

        for (fixture_name, raw_json) in [
            (
                "running",
                include_str!("../fixtures/bottom_bar/running.json"),
            ),
            (
                "paused_guard_write_memory",
                include_str!("../fixtures/bottom_bar/paused_guard_write_memory.json"),
            ),
        ] {
            let view = parse_status_fixture(raw_json);
            for (w, h, tier_cap) in [
                (1920.0, 1080.0, 260.0),
                (1280.0, 800.0, 260.0),
                (900.0, 700.0, 180.0),
                (740.0, 700.0, 120.0),
            ] {
                let ctx = egui::Context::default();
                let t = Tokens::default();
                crate::theme::apply(&ctx, &t);
                let store = Arc::new(Mutex::new(RunControlStore {
                    view: view.clone(),
                    last_notice: None,
                }));
                let dirty = Arc::new(AtomicBool::new(false));
                let mut bar = BottomBarState::default();
                let bar_ctx = BottomBarContext {
                    project: Some(proj.clone()),
                    ..Default::default()
                };
                let mut report = BottomBarLayoutReport::default();
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                        ..Default::default()
                    },
                    |ctx| {
                        let (_eff, rep) =
                            show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
                        report = rep;
                    },
                );
                let project_rect = report
                    .project_rect
                    .unwrap_or_else(|| panic!("expected project_rect at {w}x{h} ({fixture_name})"));
                let status_rect = report.status_rect.expect("status_rect present");
                let mode_rect = bar.mode_anchor.expect("mode_anchor present");

                assert!(
                    project_rect.width() <= tier_cap + 0.5,
                    "{fixture_name}@{w}: project width {} exceeded cap {tier_cap}",
                    project_rect.width()
                );
                assert!(
                    project_rect.height() <= PROJECT_PILL_HEIGHT + 0.5,
                    "{fixture_name}@{w}: single-line pill height exceeded: {}",
                    project_rect.height()
                );
                assert!(
                    (report.footer_rect.height() - FOOTER_HEIGHT).abs() <= 0.5,
                    "{fixture_name}@{w}: footer stretched to {}",
                    report.footer_rect.height()
                );
                assert!(
                    project_rect.left() >= mode_rect.right() + PROJECT_LEFT_MIN_GAP - 0.5,
                    "{fixture_name}@{w}: project_rect {project_rect:?} collided with mode_rect {mode_rect:?}"
                );
                assert!(
                    project_rect.right() + PROJECT_RIGHT_GAP <= status_rect.left() + 0.5,
                    "{fixture_name}@{w}: project_rect {project_rect:?} collided with status_rect {status_rect:?}"
                );
            }
        }
    }

    #[test]
    fn project_chip_hides_below_min_budget_and_when_project_is_none() {
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let t = Tokens::default();

        // 1. None project renders nothing even at wide viewport.
        let ctx_none = egui::Context::default();
        crate::theme::apply(&ctx_none, &t);
        let mut bar_none = BottomBarState::default();
        let mut rep_none = BottomBarLayoutReport::default();
        let _ = ctx_none.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ctx| {
                let (_, rep) = show_bottom_bar(
                    ctx,
                    &t,
                    &mut bar_none,
                    &store,
                    &dirty,
                    &BottomBarContext::default(),
                );
                rep_none = rep;
            },
        );
        assert_eq!(rep_none.project_rect, None);

        // 2. Ultra-narrow viewport (< 64 pt remaining budget) hides the project chip cleanly.
        let ctx_narrow = egui::Context::default();
        crate::theme::apply(&ctx_narrow, &t);
        let mut bar_narrow = BottomBarState::default();
        let mut rep_narrow = BottomBarLayoutReport::default();
        let bar_ctx = BottomBarContext {
            project: Some(BottomBarProjectInfo {
                name: "petard".into(),
                id: "petard".into(),
                workspace_path: Some("/workspace/petard".into()),
                origin: Some("local".into()),
            }),
            ..Default::default()
        };
        let _ = ctx_narrow.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(460.0, 600.0))),
                ..Default::default()
            },
            |ctx| {
                let (_, rep) = show_bottom_bar(ctx, &t, &mut bar_narrow, &store, &dirty, &bar_ctx);
                rep_narrow = rep;
            },
        );
        assert_eq!(
            rep_narrow.project_rect, None,
            "ultra-narrow viewport must hide project chip cleanly"
        );
    }

    #[test]
    fn project_chip_tooltip_and_click_to_copy_confirmation_window() {
        let proj = BottomBarProjectInfo {
            name: "petard".into(),
            id: "proj-99".into(),
            workspace_path: Some("/workspace/petard".into()),
            origin: Some("git".into()),
        };
        let tip = proj.tooltip_text();
        assert!(tip.contains("petard"), "tip={tip}");
        assert!(tip.contains("Project ID: proj-99"), "tip={tip}");
        assert!(tip.contains("Path: /workspace/petard"), "tip={tip}");
        assert!(tip.contains("Source: Git"), "tip={tip}");
        assert!(tip.contains("Click to copy workspace path"), "tip={tip}");

        let proj_same_id = BottomBarProjectInfo {
            name: "petard".into(),
            id: "petard".into(),
            workspace_path: None,
            origin: Some("local".into()),
        };
        let tip2 = proj_same_id.tooltip_text();
        assert!(!tip2.contains("Project ID:"), "tip2={tip2}");
        assert!(tip2.contains("Source: Local"), "tip2={tip2}");
        assert!(tip2.contains("Click to copy project name"), "tip2={tip2}");

        // Click on the chip triggers the 1.5 s copied confirmation state.
        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let bar_ctx = BottomBarContext {
            project: Some(proj),
            ..Default::default()
        };
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut chip_rect = Rect::NOTHING;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let (_, rep) = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
                chip_rect = rep.project_rect.expect("project_rect");
            },
        );
        assert!(!bar.is_project_copied(Instant::now()));

        let center = chip_rect.center();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            },
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            },
        );
        let now = Instant::now();
        assert!(
            bar.is_project_copied(now),
            "clicking project chip should activate 1.5 s copied confirmation"
        );
        assert!(
            !bar.is_project_copied(now + Duration::from_secs(2)),
            "copied confirmation must expire after 1.5 s"
        );
    }

    fn sample_project() -> BottomBarProjectInfo {
        BottomBarProjectInfo {
            name: "petard".into(),
            id: "petard".into(),
            workspace_path: Some("/workspace/petard".into()),
            origin: Some("local".into()),
        }
    }

    fn indexing_body() -> Value {
        json!({
            "phase": "indexing",
            "done": 3,
            "total": 10,
            "current_path": "src/codec.c"
        })
    }

    fn render_bar(
        ctx: &egui::Context,
        t: &Tokens,
        bar: &mut BottomBarState,
        store: &Arc<Mutex<RunControlStore>>,
        dirty: &Arc<AtomicBool>,
        status: Option<IndexStatus>,
        events: Vec<egui::Event>,
    ) -> BottomBarLayoutReport {
        let bar_ctx = BottomBarContext {
            project: Some(sample_project()),
            index_status: status,
            ..Default::default()
        };
        let mut report = BottomBarLayoutReport::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                let (_, rep) = show_bottom_bar(ctx, t, bar, store, dirty, &bar_ctx);
                report = rep;
            },
        );
        report
    }

    #[test]
    fn index_progress_shows_while_indexing_without_colliding() {
        let body = indexing_body();
        let status = index_status_from_response(200, &body).expect("status");
        assert_eq!(status.phase, IndexPhase::Indexing);
        assert!(index_hover_text(&status).contains("src/codec.c"));
        assert!(index_progress_visible(Some(&status), false));

        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let rep = render_bar(&ctx, &t, &mut bar, &store, &dirty, Some(status), vec![]);
        let progress = rep.index_rect.expect("progress while indexing");
        let toggle = rep.index_toggle_rect.expect("toggle while indexing");
        let project = rep.project_rect.expect("project chip");
        let status_rect = rep.status_rect.expect("status");
        let mode = bar.mode_anchor.expect("mode");
        assert_eq!(rep.zone_dividers_drawn, 0);
        assert!(progress.left() >= mode.right() + INDEX_AFTER_MODE - 0.5);
        assert!(toggle.left() >= progress.right() - 0.5);
        assert!(toggle.right() <= project.left() + 0.5);
        assert!(project.right() <= status_rect.left() + 0.5);
        assert!((rep.footer_rect.height() - FOOTER_HEIGHT).abs() <= 0.5);
    }

    #[test]
    fn index_progress_hides_when_idle_ready_or_missing() {
        let indexing = indexing_body();
        assert!(
            index_status_from_response(404, &indexing).is_none(),
            "a 404 hides the indicator"
        );
        assert!(index_status_from_response(500, &indexing).is_none());

        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/idle_never.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        for phase in ["idle", "ready", "error"] {
            let status = index_status_from_response(
                200,
                &json!({"phase": phase, "done": 4, "total": 4, "current_path": "src/a.c"}),
            )
            .unwrap_or_else(|| panic!("parse {phase}"));
            assert!(!index_progress_visible(Some(&status), false));
            assert!(!index_toggle_visible(Some(&status)));
            let rep = render_bar(&ctx, &t, &mut bar, &store, &dirty, Some(status), vec![]);
            assert_eq!(rep.index_rect, None, "{phase}");
            assert_eq!(rep.index_toggle_rect, None, "{phase}");
        }
        let missing = render_bar(&ctx, &t, &mut bar, &store, &dirty, None, vec![]);
        assert_eq!(missing.index_rect, None);
        assert_eq!(missing.index_toggle_rect, None);
    }

    #[test]
    fn index_progress_toggle_remembers_for_the_session() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let live = index_status_from_response(200, &indexing_body()).unwrap();
        let shown = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            vec![],
        );
        let toggle = shown.index_toggle_rect.expect("toggle");
        let center = toggle.center();
        let press = |pressed: bool| {
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let _ = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            press(true),
        );
        let _ = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            press(false),
        );
        assert!(bar.index_progress_hidden);
        let hidden = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            vec![],
        );
        assert_eq!(hidden.index_rect, None);
        assert!(hidden.index_toggle_rect.is_some());

        let ready = IndexStatus {
            phase: IndexPhase::Ready,
            done: 10,
            total: 10,
            current_path: String::new(),
        };
        let idle_bar = render_bar(&ctx, &t, &mut bar, &store, &dirty, Some(ready), vec![]);
        assert_eq!(idle_bar.index_rect, None);
        assert_eq!(idle_bar.index_toggle_rect, None);
        assert!(bar.index_progress_hidden, "the choice survives ready");

        let again = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            vec![],
        );
        assert_eq!(again.index_rect, None);
        let show_at = again
            .index_toggle_rect
            .expect("toggle stays while indexing");
        let center = show_at.center();
        let press = |pressed: bool| {
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let _ = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            press(true),
        );
        let _ = render_bar(
            &ctx,
            &t,
            &mut bar,
            &store,
            &dirty,
            Some(live.clone()),
            press(false),
        );
        assert!(!bar.index_progress_hidden);
        let restored = render_bar(&ctx, &t, &mut bar, &store, &dirty, Some(live), vec![]);
        assert!(restored.index_rect.is_some());
    }
}
