// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bottom Bar App Control: run-state DTOs, `(epoch, seq)` ordering, state-to-enable matrix,
//! `/api/host/run/*` HTTP client, Painter glyphs, inline popovers, shortcuts, and responsive bar.

use crate::activity::{self, Activity, ActivityKind};
use crate::settings::StopBehavior;
use crate::shell::ButtonVariant;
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
const PRESSED_FLASH_MS: u128 = 150;

/// Hit square shared by every bottom-bar transport button, Stop included.
const TRANSPORT_BTN: f32 = 30.0;
/// Stop square edge. Matches the 13 pt Play triangle height so the solid square reads at the
/// same optical size as the Reset, Pause, Play, Step and Fast-Forward glyphs (12-14 pt extents).
const STOP_GLYPH_SIDE: f32 = 13.0;

// Bottom-bar colors are shell tokens (design guidelines 2.3 / 2.4), never a private palette.
const COLOR_ICON_HOVER_FILL: Color32 = crate::shell::CONTROL_HOVER_BG;
const COLOR_ICON_PRESSED_FILL: Color32 = crate::shell::CONTROL_ACTIVE_BG;
const COLOR_STOP_HOVER_FILL: Color32 = crate::chat::palette::ROSE_TINT;

const COLOR_PLAY_ENABLED: Color32 = crate::shell::ACCENT;
const COLOR_PLAY_HOVER: Color32 = crate::shell::ACCENT_HOVER;

const COLOR_DOT_AMBER: Color32 = crate::shell::ATTENTION_WARN;
const COLOR_DOT_RED: Color32 = crate::shell::ATTENTION_ERROR;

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

    /// One word for the step mode switch; [`Self::label`] is in its tooltip.
    pub fn short_label(self) -> &'static str {
        match self {
            StepMode::SemanticStep => "Semantic",
            StepMode::ToolStep => "Tool",
            StepMode::MutationGate => "Gate",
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
    /// A terminal command waits on a prompt only a person may answer (#293).
    NeedsYou,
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

/// `GET /api/host/context`: the next request's breakdown (#266).
pub fn get_context() -> Result<Value, String> {
    get_host_json("/api/host/context", "/context")
}

pub(crate) fn get_host_json(surface_path: &str, host_path: &str) -> Result<Value, String> {
    let _held = crate::endpoints::hold();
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

pub(crate) fn post_host_json(
    surface_path: &str,
    host_path: &str,
    body: Value,
) -> Result<(u16, Value), String> {
    let _held = crate::endpoints::hold();
    let urls = crate::endpoints::current().candidates(surface_path, host_path);
    let mut last_err = "unreachable".to_string();
    for (_, url) in urls {
        // Model settings are human-only (#778); signing the other host posts is harmless.
        match crate::human_key::send_json(ureq::post(&url).timeout(Duration::from_secs(10)), &body)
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
            let _held = crate::endpoints::hold();
            let url = crate::endpoints::surface(&format!("/api/snapshots/{encoded}/restore"));
            match crate::human_key::call(ureq::post(&url).timeout(Duration::from_secs(6))) {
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
    ResetPopover,
    StopPopover,
}

#[derive(Debug, Default)]
pub struct BottomBarState {
    /// The Agents page is open: Play is drawn in the accent purple there and like the
    /// other controls everywhere else. Set by the app each frame.
    pub agents_page: bool,
    /// The newest activity entry on show: `(posted at, hide at)`. Hovering pushes the hide
    /// time out; the error pill's close button pulls it in.
    pub activity_deadline: Option<(f64, f64)>,
    /// Step mode just picked on the switch, until the host reports it (or a few seconds
    /// pass), so the indicator moves on the click instead of on the next status poll.
    pub pending_mode: Option<(StepMode, Instant)>,
    /// From Settings > Run; only consulted when live targets exist.
    pub stop_behavior: StopBehavior,
    pub open_overlay: Option<OpenOverlay>,
    pub overlay_just_opened: bool,
    pub pressed: Option<(TransportButtonKind, Instant)>,
    pub reset_anchor: Option<Rect>,
    pub mode_anchor: Option<Rect>,
    pub stop_anchor: Option<Rect>,
    /// Session choice for the indexing strip. Not written to disk.
    pub index_progress_hidden: bool,
    /// Recent-activity list above the history button is open.
    pub activity_open: bool,
    activity_anchor: Option<Rect>,
    /// The history entry the open right-click menu acts on.
    activity_menu: Option<Activity>,
    /// Last run notice already posted to the activity feed.
    last_notice_posted: Option<String>,
    /// Last pause already posted to the activity feed.
    last_pause_posted: Option<String>,
}

impl BottomBarState {
    fn flash_press(&mut self, kind: TransportButtonKind) {
        self.pressed = Some((kind, Instant::now()));
    }

    fn is_pressed(&self, kind: TransportButtonKind) -> bool {
        self.pressed
            .is_some_and(|(k, at)| k == kind && at.elapsed().as_millis() < PRESSED_FLASH_MS)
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

/// The host doesn't know the total while it walks the tree: it sends `total: 0` and
/// the running count of files looked at in `done`.
pub fn index_total_known(status: &IndexStatus) -> bool {
    status.total > 0
}

fn files_label(count: u64) -> String {
    if count == 1 {
        "1 file".to_string()
    } else {
        format!("{count} files")
    }
}

pub fn index_count_label(status: &IndexStatus) -> String {
    let done = status.done;
    if index_total_known(status) {
        let total = status.total;
        format!("{done}/{total}")
    } else if done == 0 {
        "Scanning\u{2026}".to_string()
    } else {
        format!("Scanning\u{2026} {}", files_label(done))
    }
}

pub fn index_hover_text(status: &IndexStatus) -> String {
    let path = status.current_path.trim();
    let head = if index_total_known(status) {
        format!("Indexing {}/{}", status.done, status.total)
    } else if status.done == 0 {
        "Scanning the project".to_string()
    } else {
        format!("Scanning the project: {} so far", files_label(status.done))
    };
    if path.is_empty() {
        head
    } else {
        format!("{head}\n{path}")
    }
}

/// Vector chevron for the index toggle, or `None` when it should not be drawn.
pub fn index_toggle_chevron(
    hidden: bool,
    cluster_hovered: bool,
) -> Option<crate::icons::ChevronDir> {
    if hidden {
        Some(crate::icons::ChevronDir::Right)
    } else if cluster_hovered {
        Some(crate::icons::ChevronDir::Left)
    } else {
        None
    }
}

/// Indeterminate sweep: start and end of the moving segment as fractions of the
/// track, for `time` in seconds. Reduced motion holds a still segment.
pub fn index_sweep_span(time: f64, reduced: bool) -> (f32, f32) {
    const SEGMENT: f32 = 0.35;
    if reduced {
        return (0.0, SEGMENT);
    }
    let phase = (time / INDEX_SWEEP_SECS).fract() as f32;
    let head = phase * (1.0 + SEGMENT);
    ((head - SEGMENT).max(0.0), head.min(1.0))
}

/// Blocking poll of the surface route. 404 and transport failures hide the strip.
pub fn fetch_index_status() -> Option<IndexStatus> {
    let _held = crate::endpoints::hold();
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
    /// Right-corner activity slot (latest result, history, inspect-write).
    pub activity_rect: Option<Rect>,
    /// Always 0. The bar no longer paints zone dividers. Tests still read the count.
    #[allow(dead_code)]
    pub zone_dividers_drawn: usize,
    pub compact_stop: bool,
    pub index_rect: Option<Rect>,
    pub index_toggle_rect: Option<Rect>,
}

impl Default for BottomBarLayoutReport {
    fn default() -> Self {
        Self {
            footer_rect: Rect::NOTHING,
            control_rects: Vec::new(),
            activity_rect: None,
            zone_dividers_drawn: 0,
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

/// `POST /run/control` body for Deny (#982): the held call's turn and pause, and the note
/// (trimmed, at most 2000 characters). `None` unless a call is held before it runs.
pub fn build_deny_payload(run: &RunSnapshot, note: &str, request_id: String) -> Option<Value> {
    let held = run.state == RunState::Paused
        && run
            .pause
            .as_ref()
            .is_some_and(|p| p.boundary == PauseBoundary::Pre && p.tool.is_some());
    if !held {
        return None;
    }
    let note: String = note.trim().chars().take(2000).collect();
    Some(json!({
        "action": "deny",
        "request_id": request_id,
        "turn_id": run.turn_id.as_deref()?,
        "pause_id": run.pause_id?,
        "note": note,
    }))
}

/// Denies the held call once per pause, sharing the approval latch so a pause gets one
/// answer. The POST is signed like every `/run/control` request. Returns `false` when no
/// call is held or this pause was already answered.
pub fn deny_gate_once(
    ctx: &egui::Context,
    bar: &mut BottomBarState,
    store: &Arc<Mutex<RunControlStore>>,
    note: String,
) -> bool {
    let view = store.lock().map(|g| g.view.clone()).unwrap_or_default();
    let HostRunView::Live(run) = view else {
        return false;
    };
    let Some(body) = build_deny_payload(&run, &note, next_request_id()) else {
        return false;
    };
    let key = match gate_latch()
        .lock()
        .map(|mut g| g.claim(&run))
        .unwrap_or(GateClaim::NotPaused)
    {
        GateClaim::Dispatch(key) => key,
        GateClaim::AlreadySent | GateClaim::NotPaused => return false,
    };
    let store = Arc::clone(store);
    let ctx2 = ctx.clone();
    std::thread::Builder::new()
        .name("petard-run-deny".into())
        .spawn(move || {
            let res = post_host_json("/api/host/run/control", "/run/control", body);
            if !apply_control_response(&store, res, &ctx2) {
                if let Ok(mut g) = gate_latch().lock() {
                    g.release(&key);
                }
            }
        })
        .ok();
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

    // Draw upward-opening dropdown or inline popovers on foreground layer.
    draw_open_overlay(ctx, t, bar, &view, store, review_dirty, bar_ctx);
    draw_activity_history(ctx, t, bar);

    (effect, report)
}

/// Height of the bottom-bar pills (index progress, toggle).
const BAR_PILL_HEIGHT: f32 = 26.0;
/// Minimum gap between the left controls and the right-anchored status cluster.
const STATUS_LEFT_MIN_GAP: f32 = 12.0;
const INDEX_TRACK_W: f32 = 64.0;
/// One pass of the indeterminate sweep while the total is unknown.
const INDEX_SWEEP_SECS: f64 = 1.2;
const INDEX_TRACK_H: f32 = 4.0;
const INDEX_TEXT_GAP: f32 = 6.0;
const INDEX_INNER_GAP: f32 = 6.0;
const INDEX_TOGGLE: f32 = 22.0;
const INDEX_AFTER_MODE: f32 = 12.0;

#[allow(clippy::too_many_arguments)]
fn draw_bottom_bar_inner(
    ui: &mut Ui,
    t: &Tokens,
    bar: &mut BottomBarState,
    view: &HostRunView,
    notice: Option<&(String, bool)>,
    store: &Arc<Mutex<RunControlStore>>,
    review_dirty: &Arc<AtomicBool>,
    index: Option<&IndexStatus>,
) -> (TransportUiEffect, BottomBarLayoutReport) {
    let mut effect = TransportUiEffect::None;
    let mut report = BottomBarLayoutReport::default();

    let total_w = ui.ctx().screen_rect().width();
    let compact_stop = total_w < 760.0;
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
                false,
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
                false,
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
                bar.agents_page,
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
                false,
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
                false,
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

            // --- Zone 2: Step Mode switch, styled like the chat tabs. ---
            let active_mode = live_run.map(|r| r.mode).unwrap_or_default();
            let guard_off = live_run
                .and_then(|r| r.guard.as_deref())
                .is_some_and(|g| g == "off");
            let shown_mode = match bar.pending_mode {
                Some((mode, at)) if mode != active_mode && at.elapsed() < STEP_MODE_PENDING_MAX => {
                    mode
                }
                _ => {
                    bar.pending_mode = None;
                    active_mode
                }
            };
            let (mode_rect, picked) =
                step_mode_switch(ui, t, shown_mode, guard_off, &matrix.mode_dropdown);
            bar.mode_anchor = Some(mode_rect);
            report.control_rects.push(mode_rect);
            if let Some(mode) = picked {
                bar.pending_mode = Some((mode, Instant::now()));
                dispatch_mode_async(Arc::clone(store), mode, ui.ctx().clone());
            }

            // Right corner: the app's activity slot (latest result + history), plus the
            // inspect-pending-write button while the run is parked on a write gate.
            let right_cluster_w = activity_slot_width(total_w);

            if let Some(status) = index.filter(|s| index_toggle_visible(Some(s))) {
                let full_w = index_cluster_width(ui, status, bar.index_progress_hidden);
                let budget = (ui.available_width()
                    - right_cluster_w
                    - INDEX_AFTER_MODE
                    - STATUS_LEFT_MIN_GAP)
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

            let spacer = (ui.available_width() - right_cluster_w)
                .max(ZONE_GAP.min((ui.available_width() - right_cluster_w).max(0.0)));
            if spacer > 0.5 {
                ui.add_space(spacer);
            }

            let (slot_rect, inspect_write) =
                draw_activity_slot(ui, t, bar, view, notice, right_cluster_w);
            if inspect_write {
                effect = TransportUiEffect::InspectPendingWrite;
            }
            report.activity_rect = Some(slot_rect);
            report.control_rects.push(slot_rect);
        },
    );

    (effect, report)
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
            ui.allocate_exact_size(Vec2::new(width, BAR_PILL_HEIGHT), Sense::hover());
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
            if !index_total_known(status) {
                let reduced = crate::motion::reduce_motion();
                let time = ui.input(|i| i.time);
                let (from, to) = index_sweep_span(time, reduced);
                if to > from {
                    let fill = Rect::from_min_max(
                        Pos2::new(track.left() + track.width() * from, track.top()),
                        Pos2::new(track.left() + track.width() * to, track.bottom()),
                    );
                    ui.painter().rect_filled(
                        fill,
                        CornerRadius::same(2),
                        t.muted.gamma_multiply(0.9),
                    );
                }
                if !reduced {
                    ui.ctx().request_repaint();
                }
            }
            let frac = if index_total_known(status) {
                (status.done as f32 / status.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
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
        // Collapse shows only while the strip is hovered, so nothing sits beside the
        // count at rest. Expand stays: it is the only way back.
        let cluster = progress_rect.map_or(toggle_rect, |r| r.union(toggle_rect));
        if let Some(dir) =
            index_toggle_chevron(bar.index_progress_hidden, ui.rect_contains_pointer(cluster))
        {
            let color = if toggle_resp.hovered() {
                t.ink
            } else {
                t.muted
            };
            crate::icons::paint_chevron(ui.painter(), toggle_rect.center(), dir, 9.0, color);
        }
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
    accent: bool,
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

        let glyph_color = transport_glyph_color(t, kind, slot.enabled, hovered, accent);

        paint_transport_glyph(ui.painter(), rect.center(), kind, glyph_color);
    }

    let response = if slot.enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(&slot.tooltip)
}

/// Play is accent purple on the Agents page (`accent`) and plain ink like the other
/// controls everywhere else.
fn transport_glyph_color(
    t: &Tokens,
    kind: TransportButtonKind,
    enabled: bool,
    hovered: bool,
    accent: bool,
) -> Color32 {
    match kind {
        TransportButtonKind::Play if accent => {
            if !enabled {
                // The accent dimmed, as the other disabled glyphs dim their ink.
                COLOR_PLAY_ENABLED.gamma_multiply(0.45)
            } else if hovered {
                COLOR_PLAY_HOVER
            } else {
                COLOR_PLAY_ENABLED
            }
        }
        _ => {
            if !enabled {
                t.muted.gamma_multiply(0.45)
            } else if hovered {
                Color32::WHITE
            } else {
                t.ink
            }
        }
    }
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

/// How long the switch shows a picked mode before the host has reported it.
const STEP_MODE_PENDING_MAX: Duration = Duration::from_secs(3);

/// Step mode as a segmented switch in the chat tabs' style: a recessed track, one segment
/// per mode and a raised indicator that glides to the chosen one (snaps under reduced
/// motion). Each segment's tooltip has the mode's full name and what it does. Returns the
/// switch's rect and a newly picked mode.
fn step_mode_switch(
    ui: &mut Ui,
    t: &Tokens,
    active: StepMode,
    guard_off: bool,
    slot: &ControlSlot,
) -> (Rect, Option<StepMode>) {
    use crate::chat::header as tabs;
    use crate::chat::palette;
    let font = FontId::proportional(12.0);
    let widths: Vec<f32> = StepMode::ALL
        .iter()
        .map(|m| {
            ui.fonts(|f| f.layout_no_wrap(m.short_label().into(), font.clone(), t.ink))
                .size()
                .x
                + tabs::SEG_PAD_X * 2.0
        })
        .collect();
    let track_w = widths.iter().sum::<f32>()
        + tabs::SEG_GAP * (widths.len() as f32 - 1.0)
        + tabs::TRACK_PAD * 2.0;
    let (track, _) = ui.allocate_exact_size(Vec2::new(track_w, tabs::PILL_H), Sense::hover());
    let seg_h = tabs::PILL_H - tabs::TRACK_PAD * 2.0;
    let mut x = track.left() + tabs::TRACK_PAD;
    let segs: Vec<(StepMode, Rect)> = StepMode::ALL
        .iter()
        .zip(&widths)
        .map(|(&m, &w)| {
            let r = Rect::from_min_size(
                Pos2::new(x, track.top() + tabs::TRACK_PAD),
                Vec2::new(w, seg_h),
            );
            x += w + tabs::SEG_GAP;
            (m, r)
        })
        .collect();

    let p = ui.painter().clone();
    p.rect(
        track,
        tabs::R_TRACK,
        tabs::TRACK_BG,
        Stroke::new(1.0_f32, tabs::TRACK_BORDER),
        StrokeKind::Inside,
    );
    if let Some((_, on)) = segs.iter().find(|(m, _)| *m == active) {
        let anim_t = if crate::motion::reduce_motion() {
            0.0
        } else {
            tabs::INDICATOR_ANIM_S
        };
        let base = ui.id().with("step_mode_indicator");
        let l = ui
            .ctx()
            .animate_value_with_time(base.with("l"), on.left(), anim_t);
        let r = ui
            .ctx()
            .animate_value_with_time(base.with("r"), on.right(), anim_t);
        let ind = Rect::from_min_max(
            Pos2::new(l, on.top()),
            Pos2::new(r.max(l + 1.0), on.bottom()),
        );
        let (fill, border) = if slot.enabled {
            (tabs::ACTIVE_SEG_BG, tabs::ACTIVE_SEG_BORDER)
        } else {
            (tabs::ACTIVE_SEG_BG.gamma_multiply(0.6), tabs::TRACK_BORDER)
        };
        p.rect(
            ind,
            tabs::R_SEG,
            fill,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
    }

    let mut picked = None;
    for (mode, seg) in segs {
        let sense = if slot.enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(
            seg,
            ui.id().with(("step_mode_seg", mode.wire_name())),
            sense,
        );
        let is_active = mode == active;
        if slot.enabled && resp.hovered() && !is_active {
            p.rect_filled(seg, tabs::R_SEG, tabs::SEG_HOVER_BG);
        }
        let ink = if !slot.enabled {
            t.muted.gamma_multiply(0.55)
        } else if is_active || resp.hovered() {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_SECONDARY
        };
        p.text(
            seg.center(),
            egui::Align2::CENTER_CENTER,
            mode.short_label(),
            font.clone(),
            ink,
        );
        let gate_warn = guard_off && mode == StepMode::MutationGate;
        if gate_warn {
            p.circle_filled(
                Pos2::new(seg.right() - 4.0, seg.top() + 4.0),
                2.6,
                COLOR_DOT_AMBER,
            );
        }
        let tip = if slot.enabled {
            step_mode_segment_tooltip(mode, is_active, gate_warn)
        } else {
            step_mode_tooltip(slot)
        };
        let resp = if slot.enabled {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            resp
        };
        let resp = resp.on_hover_text(tip);
        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::RadioButton,
                slot.enabled,
                is_active,
                mode.label(),
            )
        });
        if slot.enabled && resp.clicked() && !is_active {
            picked = Some(mode);
        }
    }
    (track, picked)
}

/// A segment's tooltip: the mode's full name, what it does, and the host guard warning.
fn step_mode_segment_tooltip(mode: StepMode, active: bool, guard_off: bool) -> String {
    let mut tip = format!(
        "Step Mode: {}{}\n{}",
        mode.label(),
        if active { " (current)" } else { "" },
        mode.description()
    );
    if guard_off {
        tip.push_str("\nThe host guard is off.");
    }
    tip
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

fn activity_slot_width(total_w: f32) -> f32 {
    if total_w >= 1100.0 {
        360.0
    } else if total_w >= 760.0 {
        240.0
    } else {
        72.0
    }
}

const COLOR_ACTIVITY_DONE: Color32 = Color32::from_rgb(0x4F, 0xC2, 0x86);
const COLOR_ACTIVITY_WARN: Color32 = Color32::from_rgb(0xE3, 0xB3, 0x41);
const COLOR_ACTIVITY_FILE: Color32 = Color32::from_rgb(0x5E, 0xEA, 0xD4);
const COLOR_ACTIVITY_INFO: Color32 = Color32::from_rgb(0xA7, 0x8B, 0xFA);

fn activity_color(kind: ActivityKind) -> Color32 {
    match kind {
        ActivityKind::Done => COLOR_ACTIVITY_DONE,
        ActivityKind::Warn => COLOR_ACTIVITY_WARN,
        ActivityKind::Error => crate::shell::ATTENTION_ERROR,
        ActivityKind::File => COLOR_ACTIVITY_FILE,
        ActivityKind::Info => COLOR_ACTIVITY_INFO,
    }
}

/// Small per-kind glyph: check (done), page (file), `!` ring (warn), dot (info).
fn paint_activity_icon(p: &egui::Painter, c: Pos2, kind: ActivityKind, color: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    match kind {
        ActivityKind::Done => crate::icons::paint_check_icon(p, c, color),
        ActivityKind::File => {
            let page = Rect::from_center_size(c, Vec2::new(8.0, 10.0));
            p.add(Shape::line(
                vec![
                    page.left_top(),
                    Pos2::new(page.right() - 2.6, page.top()),
                    Pos2::new(page.right(), page.top() + 2.6),
                    page.right_bottom(),
                    page.left_bottom(),
                    page.left_top(),
                ],
                stroke,
            ));
        }
        ActivityKind::Warn | ActivityKind::Error => {
            p.circle_stroke(c, 4.6, stroke);
            p.line_segment([c + Vec2::new(0.0, -2.4), c + Vec2::new(0.0, 0.6)], stroke);
            p.circle_filled(c + Vec2::new(0.0, 2.4), 0.8, color);
        }
        ActivityKind::Info => {
            p.circle_filled(c, 2.6, color);
        }
    }
}

/// Clock face for the history button.
fn paint_history_icon(p: &egui::Painter, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    p.circle_stroke(c, 5.0, stroke);
    p.add(Shape::line(
        vec![c + Vec2::new(0.0, -3.0), c, c + Vec2::new(2.2, 1.4)],
        stroke,
    ));
}

fn format_age(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}

fn fit_activity_text(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
    let w = |s: &str| {
        ui.fonts(|f| f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE))
            .size()
            .x
    };
    if w(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (1..chars.len()).rev() {
        let cand = format!("{}...", chars[..n].iter().collect::<String>().trim_end());
        if w(&cand) <= max_w {
            return cand;
        }
    }
    String::new()
}

/// Right-corner activity slot. Shows the newest activity for a few seconds (fading out at the
/// end), a history button once anything was posted, and the inspect-pending-write button when
/// the run is paused on a `write_memory` gate. Run notices are posted into the feed here.
fn draw_activity_slot(
    ui: &mut Ui,
    t: &Tokens,
    bar: &mut BottomBarState,
    view: &HostRunView,
    notice: Option<&(String, bool)>,
    width: f32,
) -> (Rect, bool) {
    let ctx = ui.ctx().clone();
    if let Some((msg, is_err)) = notice {
        if bar.last_notice_posted.as_deref() != Some(msg.as_str()) {
            bar.last_notice_posted = Some(msg.clone());
            let kind = if *is_err {
                ActivityKind::Error
            } else {
                ActivityKind::Info
            };
            activity::post(&ctx, Activity::new(kind, msg.clone()));
        }
    }
    let pause_info = match view {
        HostRunView::Live(r) if r.state == RunState::Paused => r.pause.as_ref(),
        _ => None,
    };
    let is_write_gate = pause_info.is_some_and(|p| p.tool.as_deref() == Some("write_memory"));
    // A pause is news the user may not be looking at: post it once per distinct pause.
    let pause_key = pause_info.map(format_pause_body);
    if pause_key.is_some() && bar.last_pause_posted != pause_key {
        if let (Some(body), Some(p)) = (pause_key.as_ref(), pause_info) {
            let mut a = Activity::new(ActivityKind::Warn, format!("Paused {body}"));
            if let Some(detail) = p.args_detail.as_deref().filter(|d| !d.is_empty()) {
                a.detail = Some(detail.to_string());
            }
            activity::post(&ctx, a);
        }
    }
    bar.last_pause_posted = pause_key;

    let (slot, _) = ui.allocate_exact_size(Vec2::new(width, 32.0), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(slot)
            .layout(Layout::right_to_left(Align::Center)),
    );
    child.set_clip_rect(slot.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing.x = 4.0;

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

    let recent = activity::recent(&ctx);
    if recent.is_empty() {
        bar.activity_open = false;
        return (slot, inspect_write_clicked);
    }

    let (hist_rect, hist) = child.allocate_exact_size(Vec2::splat(22.0), Sense::click());
    bar.activity_anchor = Some(hist_rect);
    if child.is_rect_visible(hist_rect) {
        if hist.hovered() || bar.activity_open {
            child.painter().rect_filled(
                hist_rect,
                CornerRadius::same(6),
                crate::NAV_ITEM_HOVER_FILL,
            );
        }
        let ink = if hist.hovered() || bar.activity_open {
            t.ink
        } else {
            t.muted
        };
        paint_history_icon(child.painter(), hist_rect.center(), ink);
    }
    if hist
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Recent activity")
        .clicked()
    {
        bar.activity_open = !bar.activity_open;
    }

    // Newest entry: slides up and fades in when posted, slides down and fades out when its
    // time is up. Errors get a rose pill with a close button and stay longer.
    let latest = &recent[0];
    let now = ctx.input(|i| i.time);
    let deadline = match bar.activity_deadline {
        Some((at, until)) if at == latest.at => until,
        _ => latest.at + activity::visible_secs(latest.kind),
    };
    bar.activity_deadline = Some((latest.at, deadline));
    let shown = activity_reveal(now, latest.at, deadline, crate::motion::reduce_motion());
    if shown > 0.0 {
        ctx.request_repaint_after(Duration::from_millis(16));
        let is_error = latest.kind == ActivityKind::Error;
        let font = FontId::proportional(11.5);
        let close_w = if is_error { ACTIVITY_CLOSE_W } else { 0.0 };
        let text_max = (child.available_width() - 22.0 - close_w).max(0.0);
        let label = fit_activity_text(&child, &latest.text, &font, text_max);
        if !label.is_empty() {
            let text_w = child
                .fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE))
                .size()
                .x;
            let (r, resp) = child.allocate_exact_size(
                Vec2::new(
                    text_w + 26.0 + close_w + if is_error { 4.0 } else { 0.0 },
                    24.0,
                ),
                Sense::click(),
            );
            let hovered = resp.hovered();
            if hovered {
                bar.activity_deadline = Some((latest.at, deadline.max(now + ACTIVITY_HOLD_SECS)));
            }
            // Painted offset only: the layout keeps its place while the entry moves.
            let lift = (1.0 - shown) * ACTIVITY_SLIDE;
            let pr = r.translate(Vec2::new(0.0, lift));
            let p = child.painter().with_clip_rect(slot);
            if is_error {
                let rose = crate::shell::ATTENTION_ERROR;
                p.rect(
                    pr,
                    CornerRadius::same(6),
                    rose.gamma_multiply(0.12 * shown),
                    Stroke::new(1.0_f32, rose.gamma_multiply(0.45 * shown)),
                    StrokeKind::Inside,
                );
            } else if hovered {
                p.rect_filled(pr, CornerRadius::same(6), crate::NAV_ITEM_HOVER_FILL);
            }
            let icon_col = activity_color(latest.kind).gamma_multiply(shown);
            let text_col = if hovered || is_error { t.ink } else { t.muted }.gamma_multiply(shown);
            paint_activity_icon(
                &p,
                Pos2::new(pr.left() + 11.0, pr.center().y),
                latest.kind,
                icon_col,
            );
            p.text(
                Pos2::new(pr.left() + 20.0, pr.center().y),
                egui::Align2::LEFT_CENTER,
                &label,
                font,
                text_col,
            );
            let mut closed = false;
            if is_error {
                let close = Rect::from_center_size(
                    Pos2::new(r.right() - 4.0 - ACTIVITY_CLOSE_W * 0.5, r.center().y),
                    Vec2::splat(ACTIVITY_CLOSE_W),
                );
                let cresp = child.interact(
                    close,
                    child.id().with(("activity_close", latest.at.to_bits())),
                    Sense::click(),
                );
                let cc = close.translate(Vec2::new(0.0, lift));
                if cresp.hovered() {
                    p.rect_filled(cc, CornerRadius::same(4), crate::NAV_ITEM_HOVER_FILL);
                }
                let ink = if cresp.hovered() { t.ink } else { t.muted }.gamma_multiply(shown);
                let d = 3.2;
                let s2 = Stroke::new(1.3_f32, ink);
                p.line_segment(
                    [
                        cc.center() + Vec2::new(-d, -d),
                        cc.center() + Vec2::new(d, d),
                    ],
                    s2,
                );
                p.line_segment(
                    [
                        cc.center() + Vec2::new(-d, d),
                        cc.center() + Vec2::new(d, -d),
                    ],
                    s2,
                );
                if cresp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Dismiss")
                    .clicked()
                {
                    closed = true;
                    // Start the exit now; the entry stays in Recent activity.
                    bar.activity_deadline = Some((latest.at, now + ACTIVITY_ANIM_SECS));
                }
            }
            let tip = activity_tooltip(latest);
            if !closed
                && resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tip)
                    .clicked()
                && !open_activity(&ctx, latest)
            {
                bar.activity_open = true;
            }
        }
    }

    (slot, inspect_write_clicked)
}

/// Seconds the newest entry takes to slide in or out.
const ACTIVITY_ANIM_SECS: f64 = 0.2;
/// Points the entry travels while it slides.
const ACTIVITY_SLIDE: f32 = 8.0;
/// Width of the error pill's close button.
const ACTIVITY_CLOSE_W: f32 = 18.0;
/// After the pointer leaves, a held entry stays this long.
const ACTIVITY_HOLD_SECS: f64 = 1.5;

/// How far the newest entry is shown, `0..=1`: eases in after `at`, out before `deadline`.
/// Reduced motion shows it fully for its whole time instead.
fn activity_reveal(now: f64, at: f64, deadline: f64, reduced: bool) -> f32 {
    if now < at || now >= deadline {
        return 0.0;
    }
    if reduced {
        return 1.0;
    }
    let ease = |x: f64| {
        let x = x.clamp(0.0, 1.0);
        (1.0 - (1.0 - x).powi(3)) as f32
    };
    ease((now - at) / ACTIVITY_ANIM_SECS).min(ease((deadline - now) / ACTIVITY_ANIM_SECS))
}

/// Hover text for an activity entry: its detail (or text) plus what a click does.
fn activity_tooltip(entry: &Activity) -> String {
    let body = entry.detail.clone().unwrap_or_else(|| entry.text.clone());
    if entry.file.is_some() {
        format!(
            "{body}
Click to open again"
        )
    } else if entry.link.is_some() {
        format!(
            "{body}
Click to open in the browser"
        )
    } else {
        body
    }
}

/// Reopens the entry's file or opens its link; `false` when it has neither.
fn open_activity(ctx: &egui::Context, entry: &Activity) -> bool {
    if let Some(target) = &entry.file {
        activity::request_reopen(ctx, target.clone());
        true
    } else if let Some(url) = &entry.link {
        ctx.open_url(egui::OpenUrl::new_tab(url));
        true
    } else {
        false
    }
}

/// Right-click menu entries on a history row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryMenuAction {
    Open,
    ShowInExplorer,
    CopyText,
    CopyDetail,
    CopyPath,
    CopyLink,
}

/// The menu a history row offers (`None` is a separator): open and reveal first, then copies.
fn history_menu_rows(entry: &Activity) -> Vec<Option<(&'static str, HistoryMenuAction)>> {
    let mut rows = Vec::new();
    if entry.file.is_some() {
        rows.push(Some(("Open", HistoryMenuAction::Open)));
        rows.push(Some((
            "Show in Explorer",
            HistoryMenuAction::ShowInExplorer,
        )));
    } else if entry.link.is_some() {
        rows.push(Some(("Open link", HistoryMenuAction::Open)));
    }
    if !rows.is_empty() {
        rows.push(None);
    }
    rows.push(Some(("Copy text", HistoryMenuAction::CopyText)));
    if entry.detail.as_ref().is_some_and(|d| *d != entry.text) {
        rows.push(Some(("Copy detail", HistoryMenuAction::CopyDetail)));
    }
    if entry.file.is_some() {
        rows.push(Some(("Copy path", HistoryMenuAction::CopyPath)));
    }
    if entry.link.is_some() {
        rows.push(Some(("Copy link", HistoryMenuAction::CopyLink)));
    }
    rows
}

/// Runs a history menu pick; returns whether the list should close.
fn apply_history_menu(ctx: &egui::Context, entry: &Activity, action: HistoryMenuAction) -> bool {
    match action {
        HistoryMenuAction::Open => return open_activity(ctx, entry),
        HistoryMenuAction::ShowInExplorer => {
            if let Some(file) = &entry.file {
                activity::request_reveal(ctx, file.path.clone());
            }
            return true;
        }
        HistoryMenuAction::CopyText => ctx.copy_text(entry.text.clone()),
        HistoryMenuAction::CopyDetail => {
            ctx.copy_text(entry.detail.clone().unwrap_or_default());
        }
        HistoryMenuAction::CopyPath => {
            if let Some(file) = &entry.file {
                ctx.copy_text(file.path.clone());
            }
        }
        HistoryMenuAction::CopyLink => {
            if let Some(url) = &entry.link {
                ctx.copy_text(url.clone());
            }
        }
    }
    false
}

fn history_menu_id() -> egui::Id {
    egui::Id::new("bottom_bar_activity_history_menu")
}

/// Upward list of recent activity above the history button. File entries reopen the file.
fn draw_activity_history(ctx: &egui::Context, t: &Tokens, bar: &mut BottomBarState) {
    if !bar.activity_open {
        // However the list closed, its menu goes with it rather than reappearing on reopen.
        if bar.activity_menu.take().is_some() {
            ctx.data_mut(|d| d.remove::<Pos2>(history_menu_id().with("region_menu_pos")));
        }
        return;
    }
    let Some(anchor) = bar.activity_anchor else {
        bar.activity_open = false;
        return;
    };
    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        bar.activity_open = false;
        return;
    }
    let recent = activity::recent(ctx);
    let now = ctx.input(|i| i.time);
    let pos = Pos2::new(anchor.right(), anchor.top() - 6.0);
    let area = egui::Area::new(egui::Id::new("bottom_bar_activity_history"))
        .order(Order::Foreground)
        .pivot(egui::Align2::RIGHT_BOTTOM)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            crate::shell::popover_frame(Margin::same(12)).show(ui, |ui| {
                ui.set_width(320.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new("Recent activity").size(11.0).color(t.muted));
                ui.add_space(4.0);
                let mut under_pointer: Option<(Rect, &Activity)> = None;
                for entry in &recent {
                    let (r, resp) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 24.0),
                        if entry.opens() {
                            Sense::click()
                        } else {
                            Sense::hover()
                        },
                    );
                    let clickable = entry.opens();
                    if clickable && resp.hovered() {
                        ui.painter().rect_filled(
                            r,
                            CornerRadius::same(5),
                            crate::NAV_ITEM_HOVER_FILL,
                        );
                    }
                    paint_activity_icon(
                        ui.painter(),
                        Pos2::new(r.left() + 10.0, r.center().y),
                        entry.kind,
                        activity_color(entry.kind),
                    );
                    let age = format_age(now - entry.at);
                    let age_font = FontId::monospace(10.5);
                    let age_w = ui
                        .fonts(|f| f.layout_no_wrap(age.clone(), age_font.clone(), t.muted))
                        .size()
                        .x;
                    ui.painter().text(
                        Pos2::new(r.right() - 6.0, r.center().y),
                        egui::Align2::RIGHT_CENTER,
                        &age,
                        age_font,
                        t.muted,
                    );
                    let font = FontId::proportional(11.5);
                    let text_max = (r.width() - 20.0 - age_w - 16.0).max(0.0);
                    let label = fit_activity_text(ui, &entry.text, &font, text_max);
                    ui.painter().text(
                        Pos2::new(r.left() + 20.0, r.center().y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        font,
                        if clickable && resp.hovered() {
                            t.ink
                        } else {
                            Color32::from_rgb(0xC9, 0xCE, 0xDA)
                        },
                    );
                    let mut resp = resp;
                    if entry.detail.is_some() || clickable {
                        resp = resp.on_hover_text(activity_tooltip(entry));
                    }
                    if clickable {
                        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    }
                    if resp.clicked() && open_activity(ctx, entry) {
                        bar.activity_open = false;
                    }
                    if ui.rect_contains_pointer(r) {
                        under_pointer = Some((r, entry));
                    }
                }
                let region = under_pointer.map_or(Rect::NOTHING, |(r, _)| r);
                if ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(region) {
                    bar.activity_menu = under_pointer.map(|(_, e)| e.clone());
                }
                let Some(entry) = bar.activity_menu.clone() else {
                    return;
                };
                let rows = history_menu_rows(&entry);
                let mut picked = None;
                crate::shell::themed_region_menu(ui, history_menu_id(), region, |ui| {
                    for row in &rows {
                        match row {
                            Some((label, action)) => {
                                if crate::shell::themed_menu_item(
                                    ui,
                                    t,
                                    crate::shell::MenuItem::new(label),
                                ) {
                                    picked = Some(*action);
                                }
                            }
                            None => crate::shell::themed_menu_separator(ui),
                        }
                    }
                    picked.is_some()
                });
                if let Some(action) = picked {
                    bar.activity_menu = None;
                    if apply_history_menu(ctx, &entry, action) {
                        bar.activity_open = false;
                    }
                }
            });
        });
    // Click anywhere else closes the list (the history button toggles it itself); a click in
    // its row menu, which can hang past the list, is not outside.
    let menu_rect = ctx.memory(|m| m.area_rect(history_menu_id().with("region_menu")));
    let clicked_outside = ctx.input(|i| i.pointer.any_click())
        && ctx.pointer_interact_pos().is_some_and(|p| {
            !area.response.rect.contains(p)
                && !anchor.contains(p)
                && !menu_rect.is_some_and(|r| r.contains(p))
        });
    if clicked_outside {
        bar.activity_open = false;
    }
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
                    crate::shell::popover_frame(Margin::same(12)).show(ui, |ui| {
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
                        // Wraps to a second row when a long snapshot name does not fit.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                            let reset_btn = popover_btn(ui, t, "Reset Session", ButtonVariant::Primary);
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
                                let label = format!("Restore \"{}\"", clip_label(&snap.display_name, 28));
                                let restore_btn = popover_btn(ui, t, &label, ButtonVariant::Secondary)
                                    .on_hover_text(format!("Restore \"{}\"", snap.display_name));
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

                            let cancel_btn = popover_btn(ui, t, "Cancel", ButtonVariant::Secondary);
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
                    crate::shell::popover_frame(Margin::same(12)).show(ui, |ui| {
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
                                    t,
                                    "Stop, keep target frozen",
                                    ButtonVariant::Primary,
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
                                    t,
                                    "Stop and kill target",
                                    ButtonVariant::Danger,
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

                                let cancel_btn =
                                    popover_btn(ui, t, "Cancel", ButtonVariant::Secondary);
                                if cancel_btn.clicked() {
                                    bar.close_overlay();
                                }
                            } else {
                                let kill_btn = popover_btn(
                                    ui,
                                    t,
                                    "Kill and detach target(s)",
                                    ButtonVariant::Danger,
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

                                let cancel_btn =
                                    popover_btn(ui, t, "Cancel", ButtonVariant::Secondary);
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

/// `text` cut to `max` characters with an ellipsis.
fn clip_label(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Popover action button: the shared kit button (chat control language).
fn popover_btn(ui: &mut Ui, t: &Tokens, label: &str, variant: ButtonVariant) -> Response {
    crate::shell::themed_button(ui, t, label, variant, true)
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
                assert_eq!(rep.compact_stop, w < 760.0, "{name} @ {w}");
                assert_eq!(
                    rep.zone_dividers_drawn, 0,
                    "{name} @ {w}: the bottom bar draws no zone dividers"
                );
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
    fn step_mode_switch_picks_a_mode_and_names_it_in_the_tooltip() {
        let t = Tokens::default();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let on = ControlSlot::on("Step Mode");
        let frame = |events: Vec<egui::Event>, slot: &ControlSlot| {
            let mut got = (Rect::NOTHING, None);
            let out = ctx.run(screen_input(events), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    got = step_mode_switch(ui, &t, StepMode::SemanticStep, false, slot);
                });
            });
            (got, out)
        };
        let ((track, none), out) = frame(vec![], &on);
        assert_eq!(none, None);
        let texts = format!("{:?}", out.shapes);
        for m in StepMode::ALL {
            assert!(texts.contains(m.short_label()), "{}", m.short_label());
        }
        assert!(
            !texts.contains("Semantic Step"),
            "full names live in the tooltips"
        );
        // The three segments split the track; click the middle one (Tool).
        let tool = Pos2::new(track.center().x, track.center().y);
        let click = |p: Pos2| {
            vec![
                egui::Event::PointerMoved(p),
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let ((_, picked), _) = frame(click(tool), &on);
        assert_eq!(picked, Some(StepMode::ToolStep));
        let off = ControlSlot::off("Host offline");
        let _ = frame(vec![], &off);
        let ((_, picked), _) = frame(click(tool), &off);
        assert_eq!(picked, None, "a disabled switch picks nothing");

        let tip = step_mode_segment_tooltip(StepMode::MutationGate, false, true);
        assert!(
            tip.starts_with(
                "Step Mode: Mutation Gate
"
            ),
            "{tip}"
        );
        assert!(tip.contains(StepMode::MutationGate.description()));
        assert!(tip.contains("guard is off"));
        assert!(step_mode_segment_tooltip(StepMode::ToolStep, true, false).contains("(current)"));
    }

    #[test]
    fn activity_entries_slide_in_and_out_and_errors_stay_longer() {
        let at = 10.0;
        let until = at + activity::visible_secs(ActivityKind::Error);
        assert_eq!(activity_reveal(at, at, until, false), 0.0, "starts hidden");
        let mid = activity_reveal(at + ACTIVITY_ANIM_SECS * 0.5, at, until, false);
        assert!(mid > 0.0 && mid < 1.0, "eases in: {mid}");
        assert_eq!(activity_reveal(at + 1.0, at, until, false), 1.0);
        let leaving = activity_reveal(until - ACTIVITY_ANIM_SECS * 0.5, at, until, false);
        assert!(leaving > 0.0 && leaving < 1.0, "eases out: {leaving}");
        assert_eq!(activity_reveal(until, at, until, false), 0.0);
        assert_eq!(
            activity_reveal(at, at, until, true),
            1.0,
            "reduced motion snaps"
        );
        assert!(
            activity::visible_secs(ActivityKind::Error)
                > activity::visible_secs(ActivityKind::Done)
        );
    }

    #[test]
    fn play_is_purple_only_on_the_agents_page() {
        let t = Tokens::default();
        use TransportButtonKind::{Pause, Play};
        for (enabled, hovered) in [(true, false), (true, true), (false, false)] {
            assert_eq!(
                transport_glyph_color(&t, Play, enabled, hovered, false),
                transport_glyph_color(&t, Pause, enabled, hovered, false),
                "off the Agents page Play matches the other controls"
            );
        }
        assert_eq!(
            transport_glyph_color(&t, Play, true, false, true),
            COLOR_PLAY_ENABLED
        );
        assert_eq!(
            transport_glyph_color(&t, Pause, true, false, true),
            t.ink,
            "only Play takes the accent"
        );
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
    fn reset_popover_keeps_every_button_whole_with_a_long_snapshot_name() {
        use crate::widgets::overlay_test as ot;
        let t = Tokens::default();
        let bar_ctx = BottomBarContext {
            latest_snapshot: Some(LatestSnapshotInfo {
                id: "snap-1".into(),
                display_name: "UI tester baseline (bottom bar 5 popovers and more)".into(),
            }),
            ..Default::default()
        };
        let dirty = Arc::new(AtomicBool::new(false));
        let ctx = ot::context();
        crate::theme::apply(&ctx, &t);
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let mut bar = BottomBarState::default();
        bar.toggle_overlay(OpenOverlay::ResetPopover);
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(ot::input(1280.0, 800.0), |ctx| {
                let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
            }));
        }
        let out = out.unwrap();
        let texts = ot::texts(&out);
        for want in ["Reset Session", "Cancel"] {
            assert!(texts.iter().any(|s| s == want), "{want}: {texts:?}");
        }
        assert!(
            texts
                .iter()
                .any(|s| s.starts_with("Restore \"UI tester baseline") && s.ends_with("…\"")),
            "{texts:?}"
        );
        ot::assert_fits(&out, 1280.0, "Reset popover");
    }

    #[test]
    fn stop_popover_renders_borderless_at_every_width() {
        use crate::widgets::overlay_test as ot;
        let t = Tokens::default();
        let bar_ctx = BottomBarContext::default();
        let dirty = Arc::new(AtomicBool::new(false));
        for width in ot::TIERS {
            let ctx = ot::context();
            crate::theme::apply(&ctx, &t);
            let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
            let store = Arc::new(Mutex::new(RunControlStore {
                view,
                last_notice: None,
            }));
            let mut bar = BottomBarState::default();
            bar.toggle_overlay(OpenOverlay::StopPopover);
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(ot::input(width, 800.0), |ctx| {
                    let _ = show_bottom_bar(ctx, &t, &mut bar, &store, &dirty, &bar_ctx);
                }));
            }
            let out = out.unwrap();
            assert_eq!(bar.open_overlay, Some(OpenOverlay::StopPopover));
            ot::assert_fits(&out, width, "Stop popover");
            assert!(
                ot::assert_borderless(&out, "Stop popover") >= 1,
                "popover at {width}"
            );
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
            index_status: None,
        };
        let dirty = Arc::new(AtomicBool::new(false));

        for (overlay, fixture) in [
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

    /// #982 M7: Deny names the held call's turn and pause and carries the note, capped;
    /// with no call held there is nothing to deny.
    #[test]
    fn deny_payload_needs_a_held_call_and_carries_the_note() {
        let HostRunView::Live(paused) = parse_status_fixture(include_str!(
            "../fixtures/bottom_bar/paused_guard_write_memory.json"
        )) else {
            panic!("expected live snapshot");
        };
        let body = build_deny_payload(&paused, "  read it first ", "req-9".into())
            .expect("a held write_memory can be denied");
        assert_eq!(body["action"], "deny");
        assert_eq!(body["turn_id"], "t-01HF9B");
        assert_eq!(body["pause_id"], 17);
        assert_eq!(body["note"], "read it first");
        let long = "x".repeat(5000);
        let body = build_deny_payload(&paused, &long, "req-10".into()).unwrap();
        assert_eq!(body["note"].as_str().unwrap().len(), 2000);
        let mut post = (*paused).clone();
        if let Some(p) = post.pause.as_mut() {
            p.boundary = PauseBoundary::Post;
        }
        assert!(build_deny_payload(&post, "", "r".into()).is_none());
        let mut running = (*paused).clone();
        running.state = RunState::Running;
        assert!(build_deny_payload(&running, "", "r".into()).is_none());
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
    fn activity_slot_is_right_aligned_without_overflow() {
        let running = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        for w in [1280.0_f32, 900.0, 760.0, 740.0] {
            let (rep, _) = render_fixture_at(running.clone(), w, 800.0);
            let slot = rep.activity_rect.expect("activity slot");
            assert!(
                slot.left() > rep.footer_rect.center().x,
                "activity slot should sit on the right half at width {w}: {slot:?}"
            );
            let inner_right = rep.footer_rect.right() - 14.0;
            assert!(
                (slot.right() - inner_right).abs() < 1.5,
                "activity slot should be flush with the right inner edge at {w}: {slot:?}"
            );
            let mode_rect = rep.control_rects[6];
            assert!(
                mode_rect.right() < slot.left(),
                "step mode stays left of the activity slot at width {w}"
            );
        }
    }

    fn run_bar_frames(
        ctx: &egui::Context,
        bar: &mut BottomBarState,
        store: &Arc<Mutex<RunControlStore>>,
        time: f64,
        events: Vec<egui::Event>,
    ) -> (BottomBarLayoutReport, egui::FullOutput) {
        let t = Tokens::default();
        let dirty = Arc::new(AtomicBool::new(false));
        let bar_ctx = BottomBarContext::default();
        let mut report = BottomBarLayoutReport::default();
        let out = ctx.run(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                let (_, rep) = show_bottom_bar(ctx, &t, bar, store, &dirty, &bar_ctx);
                report = rep;
            },
        );
        (report, out)
    }

    fn painted_text(out: &egui::FullOutput) -> Vec<String> {
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    fn click_at(p: Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(p),
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn history_menus_offer_only_what_the_entry_can_serve() {
        let labels = |a: &Activity| -> Vec<&'static str> {
            history_menu_rows(a)
                .iter()
                .map(|r| r.map_or("-", |(l, _)| l))
                .collect()
        };
        assert_eq!(
            labels(&Activity::opened_file("crates/control/src/ir.rs", Some(12))),
            [
                "Open",
                "Show in Explorer",
                "-",
                "Copy text",
                "Copy detail",
                "Copy path"
            ]
        );
        assert_eq!(
            labels(&Activity::new(ActivityKind::Done, "Deleted rev 3")),
            ["Copy text"]
        );
        let mut pr = Activity::new(ActivityKind::Done, "Opened PR #12");
        pr.link = Some("https://example.invalid/pr/12".into());
        assert_eq!(labels(&pr), ["Open link", "-", "Copy text", "Copy link"]);
    }

    #[test]
    fn right_click_on_a_history_row_copies_and_reveals() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &Tokens::default());
        ctx.enable_accesskit();
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let mut bar = BottomBarState::default();
        activity::post(
            &ctx,
            Activity::opened_file("crates/control/src/ir.rs", Some(12)),
        );
        let (rep, _) = run_bar_frames(&ctx, &mut bar, &store, 1.0, vec![]);
        let slot = rep.activity_rect.expect("slot");
        let hist = Pos2::new(slot.right() - 11.0, slot.center().y);
        let mut time = 1.1;
        // In a RefCell so `pick` and the steps between picks can both drive frames.
        let frame = std::cell::RefCell::new(|bar: &mut BottomBarState, events| {
            time += 0.02;
            run_bar_frames(&ctx, bar, &store, time, events).1
        });
        let frame = |bar: &mut BottomBarState, events| (frame.borrow_mut())(bar, events);
        let _ = frame(&mut bar, click_at(hist));
        let out = frame(&mut bar, vec![]);
        let row =
            out.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == "Opened ir.rs:12" => Some(
                        Pos2::new(ts.pos.x + 4.0, ts.pos.y + ts.galley.size().y * 0.5),
                    ),
                    _ => None,
                })
                .min_by(|a, b| a.y.total_cmp(&b.y))
                .expect("history row");
        let item_at = |out: &egui::FullOutput, label: &str| {
            let update = out.platform_output.accesskit_update.as_ref()?;
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())?;
            Some(Pos2::new(
                ((b.x0 + b.x1) / 2.0) as f32,
                ((b.y0 + b.y1) / 2.0) as f32,
            ))
        };
        let right_click = |p: Pos2| {
            click_at(p)
                .into_iter()
                .map(|e| match e {
                    egui::Event::PointerButton {
                        pos,
                        pressed,
                        modifiers,
                        ..
                    } => egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers,
                    },
                    e => e,
                })
                .collect::<Vec<_>>()
        };
        let pick = |bar: &mut BottomBarState, label: &str| {
            // Park the pointer so the last pick's tooltip is gone before the right-click.
            for _ in 0..2 {
                let _ = frame(bar, vec![egui::Event::PointerMoved(Pos2::new(5.0, 5.0))]);
            }
            let _ = frame(bar, right_click(row));
            let _ = frame(bar, vec![]);
            let out = frame(bar, vec![]);
            let at = item_at(&out, label).unwrap_or_else(|| panic!("menu misses {label}"));
            let out = frame(bar, click_at(at));
            out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
        };

        assert_eq!(
            pick(&mut bar, "Copy path").as_deref(),
            Some("crates/control/src/ir.rs")
        );
        assert!(bar.activity_open, "copying keeps the list open");
        assert_eq!(
            activity::take_reopen(&ctx),
            None,
            "right-click opens nothing"
        );

        pick(&mut bar, "Show in Explorer");
        assert_eq!(
            activity::take_reveal(&ctx).as_deref(),
            Some("crates/control/src/ir.rs")
        );
        assert!(!bar.activity_open, "revealing closes the list");

        // Reopening the list does not bring a stale menu back.
        let _ = frame(&mut bar, vec![egui::Event::PointerMoved(row)]);
        let _ = frame(&mut bar, click_at(hist));
        let out = frame(&mut bar, vec![]);
        assert!(bar.activity_open);
        assert!(item_at(&out, "Copy text").is_none());

        // A menu opened on the reopened list sits above it, so its items take the click.
        assert_eq!(
            pick(&mut bar, "Copy text").as_deref(),
            Some("Opened ir.rs:12")
        );
        assert!(bar.activity_open, "copying keeps the list open");
        assert_eq!(activity::take_reopen(&ctx), None, "the row under the menu");
    }

    #[test]
    fn activity_shows_fresh_then_fades_and_history_reopens_files() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &Tokens::default());
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let mut bar = BottomBarState::default();

        // Nothing posted: no history button, no text.
        let (_, out) = run_bar_frames(&ctx, &mut bar, &store, 1.0, vec![]);
        assert!(!painted_text(&out).iter().any(|s| s.starts_with("Opened")));

        activity::post(
            &ctx,
            Activity::opened_file("crates/control/src/ir.rs", Some(12)),
        );
        let (rep, out) = run_bar_frames(&ctx, &mut bar, &store, 1.5, vec![]);
        assert!(
            painted_text(&out).iter().any(|s| s == "Opened ir.rs:12"),
            "{:?}",
            painted_text(&out)
        );
        let slot = rep.activity_rect.expect("slot");

        // Long after: the line is gone but history keeps it.
        let later = 1.5 + activity::FRESH_SECS + 1.0;
        let (_, out) = run_bar_frames(&ctx, &mut bar, &store, later, vec![]);
        assert!(!painted_text(&out).iter().any(|s| s == "Opened ir.rs:12"));

        // History button sits at the slot's right edge; open it and click the file row.
        let hist = Pos2::new(slot.right() - 11.0, slot.center().y);
        let _ = run_bar_frames(&ctx, &mut bar, &store, later + 0.1, click_at(hist));
        assert!(bar.activity_open, "history opens from the clock button");
        let (_, out) = run_bar_frames(&ctx, &mut bar, &store, later + 0.2, vec![]);
        let row =
            out.shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == "Opened ir.rs:12" => Some(
                        Pos2::new(ts.pos.x + 4.0, ts.pos.y + ts.galley.size().y * 0.5),
                    ),
                    _ => None,
                })
                .expect("history row");
        let _ = run_bar_frames(&ctx, &mut bar, &store, later + 0.3, click_at(row));
        assert_eq!(
            activity::take_reopen(&ctx),
            Some(activity::FileTarget {
                path: "crates/control/src/ir.rs".into(),
                line: Some(12),
            })
        );
        assert!(!bar.activity_open, "picking a file closes the list");
    }

    #[test]
    fn hovering_a_history_row_shows_its_detail() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &Tokens::default());
        let view = parse_status_fixture(include_str!("../fixtures/bottom_bar/running.json"));
        let store = Arc::new(Mutex::new(RunControlStore {
            view,
            last_notice: None,
        }));
        let mut bar = BottomBarState::default();
        activity::post(
            &ctx,
            Activity::new(ActivityKind::Done, "Deleted rev 3")
                .with_detail("Rev 2 is now the latest"),
        );
        let (rep, _) = run_bar_frames(&ctx, &mut bar, &store, 1.0, vec![]);
        let slot = rep.activity_rect.expect("slot");
        let hist = Pos2::new(slot.right() - 11.0, slot.center().y);
        let _ = run_bar_frames(&ctx, &mut bar, &store, 1.1, click_at(hist));
        assert!(bar.activity_open);
        let (_, out) = run_bar_frames(&ctx, &mut bar, &store, 1.2, vec![]);
        // The history row, not the fresh line in the bar: the list is above the bar.
        let row =
            out.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == "Deleted rev 3" => Some(
                        Pos2::new(ts.pos.x + 4.0, ts.pos.y + ts.galley.size().y * 0.5),
                    ),
                    _ => None,
                })
                .min_by(|a, b| a.y.total_cmp(&b.y))
                .expect("history row");
        // Glide onto the row over a few frames, as a mouse does.
        for (i, dx) in [-30.0, -20.0, -10.0, 0.0].into_iter().enumerate() {
            let _ = run_bar_frames(
                &ctx,
                &mut bar,
                &store,
                1.3 + i as f64 * 0.05,
                vec![egui::Event::PointerMoved(row + Vec2::new(dx, 0.0))],
            );
        }
        let mut shown = false;
        for n in 0..30 {
            let (_, out) = run_bar_frames(&ctx, &mut bar, &store, 2.0 + n as f64 * 0.1, vec![]);
            shown |= painted_text(&out)
                .iter()
                .any(|s| s.contains("Rev 2 is now the latest"));
        }
        assert!(shown, "hovering the row shows its detail");
        assert!(bar.activity_open);
    }

    #[test]
    fn run_notices_and_pauses_post_once_to_the_activity_feed() {
        let ctx = egui::Context::default();
        let paused = parse_status_fixture(include_str!(
            "../fixtures/bottom_bar/paused_guard_write_memory.json"
        ));
        let store = Arc::new(Mutex::new(RunControlStore {
            view: paused,
            last_notice: Some(("Stop sent".into(), false)),
        }));
        let mut bar = BottomBarState::default();
        for frame in 0..3 {
            let _ = run_bar_frames(&ctx, &mut bar, &store, frame as f64 * 0.1, vec![]);
        }
        let recent = activity::recent(&ctx);
        assert_eq!(
            recent.iter().filter(|a| a.text == "Stop sent").count(),
            1,
            "{recent:?}"
        );
        assert_eq!(
            recent
                .iter()
                .filter(|a| a.text.starts_with("Paused "))
                .count(),
            1,
            "{recent:?}"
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
            open_overlay: Some(OpenOverlay::ResetPopover),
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
        assert_eq!(bar.open_overlay, Some(OpenOverlay::ResetPopover));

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
        let status_rect = rep.activity_rect.expect("activity slot");
        let mode = bar.mode_anchor.expect("mode");
        assert_eq!(rep.zone_dividers_drawn, 0);
        assert!(progress.left() >= mode.right() + INDEX_AFTER_MODE - 0.5);
        assert!(toggle.left() >= progress.right() - 0.5);
        assert!(toggle.right() <= status_rect.left() + 0.5);
        assert!((rep.footer_rect.height() - FOOTER_HEIGHT).abs() <= 0.5);
    }

    #[test]
    fn index_scanning_reads_as_a_running_count_not_zero_of_zero() {
        let scanning = |done: u64| IndexStatus {
            phase: IndexPhase::Indexing,
            done,
            total: 0,
            current_path: "src/a.c".into(),
        };
        assert_eq!(index_count_label(&scanning(0)), "Scanning\u{2026}");
        assert_eq!(index_count_label(&scanning(1)), "Scanning\u{2026} 1 file");
        assert_eq!(
            index_count_label(&scanning(1234)),
            "Scanning\u{2026} 1234 files"
        );
        assert_eq!(
            index_hover_text(&scanning(40)),
            "Scanning the project: 40 files so far\nsrc/a.c"
        );
        let known = IndexStatus {
            total: 50,
            ..scanning(20)
        };
        assert_eq!(index_count_label(&known), "20/50");
        assert!(index_hover_text(&known).starts_with("Indexing 20/50"));
    }

    #[test]
    fn index_toggle_is_a_chevron_that_stays_out_of_the_way() {
        use crate::icons::ChevronDir;
        assert_eq!(
            index_toggle_chevron(false, false),
            None,
            "nothing beside the count at rest"
        );
        assert_eq!(index_toggle_chevron(false, true), Some(ChevronDir::Left));
        assert_eq!(index_toggle_chevron(true, false), Some(ChevronDir::Right));
        assert_eq!(index_toggle_chevron(true, true), Some(ChevronDir::Right));
    }

    #[test]
    fn index_sweep_moves_across_the_track_and_holds_under_reduced_motion() {
        let spans: Vec<_> = (0..12)
            .map(|i| index_sweep_span(i as f64 * INDEX_SWEEP_SECS / 12.0, false))
            .collect();
        for (from, to) in &spans {
            assert!((0.0..=1.0).contains(from) && (0.0..=1.0).contains(to) && from <= to);
        }
        assert!(
            spans.windows(2).any(|w| w[1].0 > w[0].0),
            "the segment moves"
        );
        assert_eq!(index_sweep_span(0.0, true), index_sweep_span(5.3, true));
        let (from, to) = index_sweep_span(5.3, true);
        assert!(to > from);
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
    #[test]
    fn bottom_bar_colors_are_shell_tokens() {
        // #984: no private hex palette in the bottom bar.
        use crate::chat::palette;
        use crate::shell;
        assert_eq!(COLOR_PLAY_ENABLED, shell::ACCENT);
        assert_eq!(COLOR_PLAY_HOVER, shell::ACCENT_HOVER);
        assert_eq!(COLOR_DOT_AMBER, shell::ATTENTION_WARN);
        assert_eq!(COLOR_DOT_RED, shell::ATTENTION_ERROR);
        assert_eq!(COLOR_ICON_HOVER_FILL, shell::CONTROL_HOVER_BG);
        assert_eq!(COLOR_ICON_PRESSED_FILL, shell::CONTROL_ACTIVE_BG);
        assert_eq!(COLOR_STOP_HOVER_FILL, palette::ROSE_TINT);
        let t = Tokens::default();
        assert_eq!(
            transport_glyph_color(&t, TransportButtonKind::Play, true, false, true),
            shell::ACCENT,
            "the Play fill is the accent"
        );
    }
}
