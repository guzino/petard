// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bottom bar run control: tool classes, step modes, the pause/step/resume state machine,
//! and the round meter. Pure state with no I/O; the turn loop and the HTTP routes drive it.
//! The agent never sees any of this: no MCP tool, no `pause_id`, no gate in its transcript.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};

const REPLY_CACHE: usize = 64;
const ARGS_DETAIL_MAX: usize = 2048;
const SUMMARY_MAX: usize = 160;
const INSTRUCTION_PREVIEW: usize = 80;
pub const DEFAULT_ROUND_BUDGET: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    SemanticStep,
    ToolStep,
    MutationGate,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::SemanticStep => "semantic_step",
            Mode::ToolStep => "tool_step",
            Mode::MutationGate => "mutation_gate",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "semantic_step" => Some(Mode::SemanticStep),
            "tool_step" => Some(Mode::ToolStep),
            "mutation_gate" => Some(Mode::MutationGate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Running,
    Pausing,
    Paused,
    AwaitingReview,
    Stopping,
    Error,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Idle => "idle",
            RunState::Running => "running",
            RunState::Pausing => "pausing",
            RunState::Paused => "paused",
            RunState::AwaitingReview => "awaiting_review",
            RunState::Stopping => "stopping",
            RunState::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Substate {
    Starting,
    Stepping,
    FastForward,
    WaitingModel,
    WaitingTool,
    Interrupting,
}

impl Substate {
    pub fn as_str(self) -> &'static str {
        match self {
            Substate::Starting => "starting",
            Substate::Stepping => "stepping",
            Substate::FastForward => "fast_forward",
            Substate::WaitingModel => "waiting_model",
            Substate::WaitingTool => "waiting_tool",
            Substate::Interrupting => "interrupting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Pre,
    Post,
    RoundEnd,
}

impl Boundary {
    pub fn as_str(self) -> &'static str {
        match self {
            Boundary::Pre => "pre",
            Boundary::Post => "post",
            Boundary::RoundEnd => "round_end",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    User,
    Step,
    MutationGate,
    Proposal,
    /// A terminal command waits on a prompt only a person may answer (#293).
    NeedsYou,
}

impl PauseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PauseReason::User => "user",
            PauseReason::Step => "step",
            PauseReason::MutationGate => "mutation_gate",
            PauseReason::Proposal => "proposal",
            PauseReason::NeedsYou => "needs_you",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolClass {
    pub class: &'static str,
    pub checkpoint: bool,
    pub intrusive: bool,
}

/// Tool classes from the bottom bar plan. Unknown tools fail closed: checkpoint and intrusive.
pub fn classify(tool: &str) -> ToolClass {
    let (class, checkpoint, intrusive) = match tool {
        "workspace_list" | "workspace_read" | "facts_read" | "get_regs" | "maps"
        | "read_memory" | "runtime_info" | "breakpoint_limits" | "list_breakpoints"
        | "snapshot_ir" | "snapshot_ir_delta" | "list_targets" | "list_threads"
        | "list_processes" | "list_snapshots" | "evaluate" | "update_todos" | "ask_user"
        | "heap_chunk" | "heap_bins" => ("observe", false, false),
        // Memory scans (#505): they read the stopped target, never write it.
        "search_memory" | "who_points_to" | "telescope" => ("observe", false, false),
        // Where each module's debug info comes from (#433): read-only.
        "debug_info_status" => ("observe", false, false),
        // Pinned ranges (#501): they read the target and keep bytes, they never write it.
        "pin_memory" | "unpin_memory" | "list_pins" | "memory_diff" => ("observe", false, false),
        // ASan shadow memory (#500): reading it observes; poisoning writes the target.
        "asan_shadow" => ("observe", false, false),
        // The syscalls the sandbox denied the target (#492): evidence, read only.
        "sandbox_denials" => ("observe", false, false),
        // Written pages (#502): arming clears the kernel's soft-dirty bits, never memory.
        "dirty_pages" => ("observe", false, false),
        "continue" | "step" | "step_over" | "step_out" | "run_to" | "stop" => {
            ("execute", true, false)
        }
        "launch" | "attach" | "detach" | "reset" => ("lifecycle", true, true),
        "select_target" => ("lifecycle", true, false),
        // Changes which signals stop `continue` and reach the target (#489).
        // Syscall catchpoints (#480) are breakpoints in the same id space.
        "set_breakpoint" | "remove_breakpoint" | "catch_syscall" | "signal_policy" => {
            ("breakpoints", true, true)
        }
        // Stops every thread at each syscall from then on (#492): how the target runs
        // changes, its state does not.
        "sandbox_audit" => ("breakpoints", true, false),
        "write_memory" | "set_regs" | "force_return" | "send_signal" | "write_stdin"
        | "asan_poison" => ("mutate-live", true, true),
        "workspace_write" | "workspace_patch" => ("mutate-source", true, true),
        "exec_build" | "exec_test" | "run_binary" | "record_test" | "record_trace" => {
            ("verify", true, false)
        }
        "apply_constraint" | "snapshot_sandbox" | "restore_snapshot" => ("knowledge", true, false),
        "web_fetch" | "github_read" => ("network", false, false),
        "terminal" | "terminal_input" | "sweep" => ("terminal", false, false),
        "project" => ("propose", true, false),
        // A project's own MCP server (#165): outside the sandbox's knowledge, so gated.
        t if crate::mcp_ext::is_external(t) => ("external", true, true),
        _ => ("unknown", true, true),
    };
    ToolClass {
        class,
        checkpoint,
        intrusive,
    }
}

/// Tools that resume the debuggee; a Pause while one runs asks control to interrupt it.
pub fn resumes_target(tool: &str) -> bool {
    matches!(
        tool,
        "continue" | "step" | "step_over" | "step_out" | "run_to"
    )
}

/// Fault-safe structured preview of a gated `write_memory` call (M1.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPreview {
    pub target: String,
    pub addr: u64,
    pub addr_hex: String,
    pub len: usize,
    pub proposed_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perms: Option<String>,
    #[serde(default)]
    pub guard_hits: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Pause {
    /// JSON number on the wire; increases on every pause of the process.
    pub id: u64,
    pub reason: PauseReason,
    pub boundary: Boundary,
    pub tool: Option<String>,
    pub class: Option<ToolClass>,
    pub summary: String,
    /// The first address in the call's arguments as the model wrote them, for the gate
    /// pill when there is no memory preview: taken before `summary` is scrubbed (#1032).
    pub summary_addr: Option<String>,
    pub args_detail: Option<String>,
    pub memory_preview: Option<MemoryPreview>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepArm {
    /// Tool Step released from a post or round_end boundary still owes one call.
    skip_pre: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rounds {
    pub used: u32,
    pub budget: u32,
    pub host_local: u32,
    pub final_: bool,
}

impl Default for Rounds {
    fn default() -> Self {
        Self {
            used: 0,
            budget: DEFAULT_ROUND_BUDGET,
            host_local: 0,
            final_: false,
        }
    }
}

impl Rounds {
    pub fn nudge(&self) -> u32 {
        self.used.saturating_sub(self.budget)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Pause,
    Resume,
    Step,
    FastForward,
    Stop,
    Reset,
    /// Refuse the call held at a pre-call gate and let the turn go on: the agent gets the
    /// refusal, with the person's note, as that call's result (#982).
    Deny,
}

impl Action {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "deny" => Some(Action::Deny),
            "pause" => Some(Action::Pause),
            "resume" => Some(Action::Resume),
            "step" => Some(Action::Step),
            "fast_forward" => Some(Action::FastForward),
            "stop" => Some(Action::Stop),
            "reset" => Some(Action::Reset),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub action: Action,
    pub request_id: String,
    pub turn_id: Option<String>,
    pub pause_id: Option<u64>,
    /// Stop with `options.target: "kill"`; Reset always kills.
    pub kill: bool,
    /// Deny: the person's note to the agent (may be empty).
    pub note: String,
}

/// Longest note a Deny carries to the agent.
pub const DENY_NOTE_MAX: usize = 2000;

impl Request {
    pub fn parse(body: &Value) -> Result<Self, String> {
        let text = |k: &str| {
            body.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let action = text("action").ok_or("action required")?;
        let action = Action::parse(&action).ok_or_else(|| format!("unknown action {action:?}"))?;
        let request_id = text("request_id").ok_or("request_id required")?;
        let turn_id = text("turn_id");
        let pause_id = match body.get("pause_id") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.as_u64().ok_or("pause_id must be a u64")?),
            Some(Value::String(s)) => Some(
                s.trim()
                    .parse::<u64>()
                    .map_err(|_| "pause_id must be a u64")?,
            ),
            Some(_) => return Err("pause_id must be a u64".into()),
        };
        if matches!(
            action,
            Action::Pause | Action::Resume | Action::Step | Action::FastForward | Action::Deny
        ) && turn_id.is_none()
        {
            return Err("turn_id required".into());
        }
        if matches!(action, Action::Resume | Action::Deny) && pause_id.is_none() {
            return Err("pause_id required".into());
        }
        let note = match body.get("note") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.trim().chars().take(DENY_NOTE_MAX).collect(),
            Some(_) => return Err("note must be a string".into()),
        };
        let kill = match body.pointer("/options/target").and_then(Value::as_str) {
            None | Some("keep") => action == Action::Reset,
            Some("kill") => true,
            Some(other) => {
                return Err(format!(
                    "options.target must be keep or kill, got {other:?}"
                ))
            }
        };
        Ok(Self {
            action,
            request_id,
            turn_id,
            pause_id,
            kill,
            note,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    StaleTurn,
    StalePause,
    InvalidState,
    BadRequest(String),
}

impl Rejection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Rejection::StaleTurn => "stale_turn",
            Rejection::StalePause => "stale_pause",
            Rejection::InvalidState => "invalid_state",
            Rejection::BadRequest(_) => "bad_request",
        }
    }
}

/// Side effects of an accepted gate action for the caller to carry out after the state lock.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Applied {
    pub noop: bool,
    /// `run_gate` payload when a held pause was released.
    pub gate: Option<Value>,
    /// Pause landed while the debuggee runs: ask control to interrupt it.
    pub interrupt: bool,
}

/// How a released pause ended, for the gate that held it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Released {
    Proceed,
    /// Resumed or stepped from a Mutation Gate: proceed, carrying one approval that the
    /// call spends when it runs.
    Approved,
    /// The person denied the held call, with this note.
    Deny(String),
}

#[derive(Debug)]
pub struct RunControl {
    /// Unique per host process, so control never orders a restarted host behind the old one.
    pub epoch: String,
    pub seq: u64,
    pub turn_id: Option<String>,
    turns: u64,
    pub state: RunState,
    pub substate: Option<Substate>,
    modes: HashMap<String, Mode>,
    /// Mode for projects that never had one set explicitly.
    pub default_mode: Mode,
    /// End the turn as soon as the fix loop closes (verified promote, then project). Off,
    /// the model finishes on its own and closure only silences host nudges.
    pub hard_break_on_fix_loop_close: bool,
    pause_requested: bool,
    step: Option<StepArm>,
    fast_forward: bool,
    pub pause: Option<Pause>,
    pauses: u64,
    pub pending_calls: u32,
    pub current_tool: Option<String>,
    pub rounds: Rounds,
    pub last_instruction_preview: Option<String>,
    pub guard: String,
    /// A `project` call landed this turn; the turn ends awaiting review.
    pub proposed: bool,
    pub proposed_revision: Option<u64>,
    /// Review approved while paused: held and later calls are skipped until the turn ends.
    pub ending: bool,
    /// Mutation Gate approvals not yet spent: each Resume or Step of a held intrusive call
    /// adds one, and that call spends it when it runs. `decide` never reads it, so a call
    /// queued behind another can't run on that call's approval.
    approved_intrusive: u32,
    /// Intrusive calls that ran in Mutation Gate without a human release. Must stay 0.
    pub ungated_intrusive: u32,
    /// How each released pause ended, by pause id, until the gate that held it takes it:
    /// a Deny's note there means the call does not run and the note goes to the agent as
    /// its result. Keyed so a decision reaches only the call the person saw (#1001).
    pub released: HashMap<u64, Released>,
    replies: VecDeque<(String, (u16, Value))>,
}

impl Default for RunControl {
    fn default() -> Self {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        Self::new(format!("e-{millis}-{}", std::process::id()))
    }
}

impl RunControl {
    pub fn new(epoch: String) -> Self {
        Self::new_with_budget(epoch, DEFAULT_ROUND_BUDGET)
    }

    pub fn new_with_budget(epoch: String, default_budget: u32) -> Self {
        let budget = if default_budget == 0 {
            DEFAULT_ROUND_BUDGET
        } else {
            default_budget
        };
        Self {
            epoch,
            seq: 0,
            turn_id: None,
            turns: 0,
            state: RunState::Idle,
            substate: None,
            modes: HashMap::new(),
            default_mode: Mode::default(),
            hard_break_on_fix_loop_close: false,
            pause_requested: false,
            step: None,
            fast_forward: false,
            pause: None,
            pauses: 0,
            pending_calls: 0,
            current_tool: None,
            rounds: Rounds {
                budget,
                ..Rounds::default()
            },
            last_instruction_preview: None,
            guard: "off".into(),
            proposed: false,
            proposed_revision: None,
            ending: false,
            approved_intrusive: 0,
            ungated_intrusive: 0,
            released: HashMap::new(),
            replies: VecDeque::new(),
        }
    }

    /// Step mode for a project (`None` = no project). Revision turns inherit it.
    pub fn mode(&self, project: Option<&str>) -> Mode {
        self.modes
            .get(project.unwrap_or(""))
            .copied()
            .unwrap_or(self.default_mode)
    }

    /// Takes effect at the next boundary: every boundary reads the mode afresh.
    pub fn set_mode(&mut self, project: Option<&str>, mode: Mode) {
        self.modes.insert(project.unwrap_or("").to_string(), mode);
    }

    /// A new active project starts from a clean bar: no review outcome, meter or instruction
    /// from the previous project. Refused (false) while a turn is in flight.
    pub fn clear_for_project(&mut self) -> bool {
        if self.active() {
            return false;
        }
        self.turn_id = None;
        self.state = RunState::Idle;
        self.substate = None;
        self.pause_requested = false;
        self.step = None;
        self.fast_forward = false;
        self.pause = None;
        self.pending_calls = 0;
        self.current_tool = None;
        self.rounds = Rounds {
            budget: self.rounds.budget,
            ..Rounds::default()
        };
        self.last_instruction_preview = None;
        self.proposed = false;
        self.proposed_revision = None;
        self.ending = false;
        self.approved_intrusive = 0;
        self.released.clear();
        true
    }

    pub fn begin_turn(&mut self, budget: u32, instruction: &str) {
        self.turns += 1;
        self.turn_id = Some(format!("t-{}", self.turns));
        self.state = RunState::Running;
        self.substate = Some(Substate::Starting);
        self.pause_requested = false;
        self.step = None;
        self.fast_forward = false;
        self.pause = None;
        self.pending_calls = 0;
        self.current_tool = None;
        self.rounds = Rounds {
            budget,
            ..Rounds::default()
        };
        let preview: String = instruction.chars().take(INSTRUCTION_PREVIEW).collect();
        self.last_instruction_preview = Some(preview).filter(|s| !s.is_empty());
        self.proposed = false;
        self.ending = false;
        self.approved_intrusive = 0;
        self.released.clear();
    }

    pub fn end_turn(&mut self, state: RunState) {
        self.turn_id = None;
        self.state = state;
        self.substate = None;
        self.pause_requested = false;
        self.step = None;
        self.fast_forward = false;
        self.pause = None;
        self.pending_calls = 0;
        self.current_tool = None;
        self.rounds.final_ = true;
        self.ending = false;
        self.approved_intrusive = 0;
        self.released.clear();
    }

    pub fn active(&self) -> bool {
        matches!(
            self.state,
            RunState::Running | RunState::Pausing | RunState::Paused | RunState::Stopping
        )
    }

    /// Substate to show when nothing is in flight.
    pub fn resting_substate(&self) -> Option<Substate> {
        if self.state == RunState::Paused {
            None
        } else if self.fast_forward {
            Some(Substate::FastForward)
        } else if self.step.is_some() {
            Some(Substate::Stepping)
        } else {
            None
        }
    }

    /// Whether the turn must hold at this boundary, and why.
    pub fn decide(
        &mut self,
        mode: Mode,
        boundary: Boundary,
        tool: Option<&str>,
    ) -> Option<PauseReason> {
        if self.pause_requested {
            return Some(PauseReason::User);
        }
        match boundary {
            Boundary::Pre => {
                let class = classify(tool?);
                if mode == Mode::ToolStep {
                    if let Some(arm) = self.step.as_mut() {
                        if arm.skip_pre {
                            arm.skip_pre = false;
                        } else {
                            return Some(PauseReason::Step);
                        }
                    }
                }
                if mode == Mode::MutationGate && class.intrusive {
                    return Some(PauseReason::MutationGate);
                }
                None
            }
            Boundary::Post => {
                let class = classify(tool?);
                if self.fast_forward && tool == Some("project") {
                    return Some(PauseReason::Proposal);
                }
                if self.step.is_some() && mode != Mode::ToolStep && class.checkpoint {
                    return Some(PauseReason::Step);
                }
                None
            }
            Boundary::RoundEnd => self.step.map(|_| PauseReason::Step),
        }
    }

    /// The turn is about to run `tool` in `mode`; consumes a Mutation Gate approval.
    pub fn note_execute(&mut self, mode: Mode, tool: &str) {
        if mode == Mode::MutationGate && classify(tool).intrusive {
            if self.approved_intrusive > 0 {
                self.approved_intrusive -= 1;
            } else {
                self.ungated_intrusive = self.ungated_intrusive.saturating_add(1);
                tracing::warn!(%tool, "intrusive call ran in mutation gate without a human release");
            }
        }
    }

    pub fn enter_pause(
        &mut self,
        reason: PauseReason,
        boundary: Boundary,
        tool: Option<&str>,
        args: Option<&Value>,
    ) -> u64 {
        self.pauses += 1;
        let id = self.pauses;
        let args_text = args.map(|a| serde_json::to_string(a).unwrap_or_default());
        // The summary goes into chat (`gate_resolutions`, `chat.json`) and the `run_gate`
        // audit, so it is made from the scrubbed arguments, before it is cut (#1032).
        // `args_detail` shows the person the call they are deciding, live only: it is
        // never saved or audited.
        let scrubbed = args
            .map(|a| serde_json::to_string(&crate::tool_output::scrub_json(a)).unwrap_or_default());
        let summary_addr = args_text
            .as_deref()
            .and_then(|a| extract_hex_addr(&truncate(a, SUMMARY_MAX)));
        let summary = match (tool, scrubbed.as_deref()) {
            (Some(_), Some(a)) => truncate(a, SUMMARY_MAX),
            (Some(_), None) => match boundary {
                Boundary::Post => "completed".to_string(),
                Boundary::Pre => "pending".to_string(),
                Boundary::RoundEnd => "round end".to_string(),
            },
            (None, _) => "model replied without tool calls".to_string(),
        };
        self.pause = Some(Pause {
            id,
            reason,
            boundary,
            tool: tool.map(str::to_string),
            class: tool.map(classify),
            summary,
            summary_addr,
            args_detail: args_text.map(|a| truncate(&a, ARGS_DETAIL_MAX)),
            memory_preview: None,
        });
        self.state = RunState::Paused;
        self.substate = None;
        self.pause_requested = false;
        self.step = None;
        self.fast_forward = false;
        id
    }

    /// Releases the held pause. Returns the `run_gate` payload.
    fn release(&mut self, how: Action) -> Value {
        let p = self.pause.take().expect("release requires a pause");
        let decision = match how {
            Action::Resume if p.reason == PauseReason::MutationGate => "approved",
            Action::Resume => "resumed",
            Action::Step => "stepped",
            Action::FastForward => "fast_forwarded",
            Action::Pause => "resumed",
            Action::Stop | Action::Reset => "stopped",
            Action::Deny => "denied",
        };
        let approved =
            p.reason == PauseReason::MutationGate && matches!(how, Action::Resume | Action::Step);
        if approved {
            self.approved_intrusive = self.approved_intrusive.saturating_add(1);
        }
        // A Deny overwrites this with its note in `apply`.
        self.released.insert(
            p.id,
            if approved {
                Released::Approved
            } else {
                Released::Proceed
            },
        );
        self.state = RunState::Running;
        match how {
            Action::Step => {
                self.step = Some(StepArm {
                    skip_pre: p.boundary != Boundary::Pre,
                });
            }
            Action::FastForward => self.fast_forward = true,
            _ => {}
        }
        self.substate = self.resting_substate();
        self.gate_event(&p, decision)
    }

    fn gate_event(&self, p: &Pause, decision: &str) -> Value {
        let mut obj = json!({
            "turn_id": self.turn_id,
            "pause_id": p.id,
            "boundary": p.boundary.as_str(),
            "reason": p.reason.as_str(),
            "decision": decision,
            "tool": p.tool,
            "summary": p.summary,
            "actor": "human",
        });
        if let Some(ref mp) = p.memory_preview {
            obj["addr"] = json!(mp.addr_hex);
            obj["len"] = json!(mp.len as u64);
        } else if let Some(ref addr_hex) = p.summary_addr {
            obj["addr"] = json!(addr_hex);
        }
        obj
    }

    #[cfg(test)]
    pub(crate) fn release_for_test(&mut self, how: Action, _pause_id: u64) -> Value {
        self.release(how)
    }

    /// The gate that held pause `id` is gone without taking its decision: its worker was
    /// cancelled or its task aborted (#1001). Takes the pause off the screen if it is still
    /// there, so the calls queued behind it can show, and forgets its decision, giving back
    /// an approval its call never spent. Returns the `run_gate` payload when it was shown.
    pub fn abandon_pause(&mut self, id: u64) -> Option<Value> {
        if self.released.remove(&id) == Some(Released::Approved) {
            self.approved_intrusive = self.approved_intrusive.saturating_sub(1);
        }
        if self.pause.as_ref().map(|p| p.id) != Some(id) {
            return None;
        }
        let p = self.pause.take()?;
        if self.state == RunState::Paused {
            self.state = RunState::Running;
        }
        self.substate = self.resting_substate();
        let mut gate = self.gate_event(&p, "cancelled");
        gate["actor"] = json!("system");
        Some(gate)
    }

    /// Review approve while paused: let the turn go so it ends at its next round,
    /// without running the held call.
    pub fn release_for_review_approval(&mut self) -> Option<Value> {
        self.pause.as_ref()?;
        self.ending = true;
        Some(self.release(Action::Resume))
    }

    /// A "Needs you" pause ends without run control: `decision` is `answered` (the person
    /// answered the prompt), `exited` or `timed_out`. Returns its `run_gate` payload.
    pub fn release_needs_you(&mut self, decision: &str) -> Option<Value> {
        if self.pause.as_ref()?.reason != PauseReason::NeedsYou {
            return None;
        }
        let mut gate = self.release(Action::Resume);
        gate["decision"] = json!(decision);
        Some(gate)
    }

    /// Stop/Reset: discard any held pause. Returns its `run_gate stopped` payload.
    pub fn begin_stop(&mut self) -> Option<Value> {
        let gate = self.pause.take().map(|p| self.gate_event(&p, "stopped"));
        self.released.clear();
        self.state = RunState::Stopping;
        self.substate = Some(Substate::Interrupting);
        self.pause_requested = false;
        self.step = None;
        self.fast_forward = false;
        self.pending_calls = 0;
        gate
    }

    pub fn reset_rounds(&mut self) {
        self.rounds = Rounds {
            budget: self.rounds.budget,
            ..Rounds::default()
        };
    }

    /// The held pause is before a call, so Deny can refuse that call.
    pub fn deniable(&self) -> bool {
        self.state == RunState::Paused
            && self
                .pause
                .as_ref()
                .is_some_and(|p| p.boundary == Boundary::Pre && p.tool.is_some())
    }

    pub fn allowed(&self, mode: Mode) -> Vec<&'static str> {
        let ff = mode != Mode::MutationGate;
        let mut out: Vec<&'static str> = match self.state {
            RunState::Running => vec!["pause", "step"],
            RunState::Pausing => vec!["pause"],
            RunState::Paused => vec!["pause", "resume", "step"],
            _ => vec![],
        };
        if self.deniable() {
            out.push("deny");
        }
        if ff
            && matches!(
                self.state,
                RunState::Running | RunState::Pausing | RunState::Paused
            )
        {
            out.push("fast_forward");
        }
        out.extend(["stop", "reset"]);
        out
    }

    /// Turn and pause checks shared by every action.
    pub fn check(&self, req: &Request) -> Result<(), Rejection> {
        let needs_turn = matches!(
            req.action,
            Action::Pause | Action::Resume | Action::Step | Action::FastForward | Action::Deny
        );
        match (&self.turn_id, &req.turn_id) {
            (None, _) if needs_turn => return Err(Rejection::InvalidState),
            (Some(cur), Some(given)) if cur != given => return Err(Rejection::StaleTurn),
            _ => {}
        }
        if matches!(
            req.action,
            Action::Resume | Action::Step | Action::FastForward | Action::Deny
        ) {
            let held = self.pause.as_ref().map(|p| p.id);
            match (held, req.pause_id) {
                (Some(h), Some(g)) if h == g => {}
                (Some(_), None) => {
                    return Err(Rejection::BadRequest(
                        "pause_id required while paused".into(),
                    ))
                }
                (None, None) if !matches!(req.action, Action::Resume | Action::Deny) => {}
                _ => return Err(Rejection::StalePause),
            }
        }
        Ok(())
    }

    /// Pause / Resume / Step / Fast-Forward. Stop and Reset are driven by the host routes.
    pub fn apply(&mut self, mode: Mode, req: &Request) -> Result<Applied, Rejection> {
        self.check(req)?;
        let mut out = Applied::default();
        match (req.action, self.state) {
            (Action::Pause, RunState::Pausing | RunState::Paused | RunState::Stopping) => {
                out.noop = true;
            }
            (Action::Pause, RunState::Running) => {
                self.pause_requested = true;
                self.state = RunState::Pausing;
                if self.current_tool.as_deref().is_some_and(resumes_target) {
                    self.substate = Some(Substate::Interrupting);
                    out.interrupt = true;
                }
            }
            (Action::FastForward, _) if mode == Mode::MutationGate => {
                return Err(Rejection::InvalidState)
            }
            (Action::Deny, RunState::Paused) if self.deniable() => {
                let mut gate = self.release(Action::Deny);
                gate["note"] = json!(req.note);
                if let Some(id) = req.pause_id {
                    self.released.insert(id, Released::Deny(req.note.clone()));
                }
                out.gate = Some(gate);
            }
            (Action::Resume | Action::Step | Action::FastForward, RunState::Paused) => {
                out.gate = Some(self.release(req.action));
            }
            (Action::Step, RunState::Running) => {
                self.step = Some(StepArm { skip_pre: false });
                self.fast_forward = false;
                self.state = RunState::Pausing;
                if self.current_tool.is_none() && self.substate != Some(Substate::WaitingModel) {
                    self.substate = Some(Substate::Stepping);
                }
            }
            (Action::FastForward, RunState::Running | RunState::Pausing) => {
                self.pause_requested = false;
                self.step = None;
                self.fast_forward = true;
                self.state = RunState::Running;
                if self.current_tool.is_none() && self.substate != Some(Substate::WaitingModel) {
                    self.substate = Some(Substate::FastForward);
                }
            }
            _ => return Err(Rejection::InvalidState),
        }
        Ok(out)
    }

    pub fn cached_reply(&self, request_id: &str) -> Option<(u16, Value)> {
        self.replies
            .iter()
            .find(|(id, _)| id == request_id)
            .map(|(_, r)| r.clone())
    }

    pub fn remember_reply(&mut self, request_id: &str, reply: (u16, Value)) {
        if self.cached_reply(request_id).is_some() {
            return;
        }
        if self.replies.len() >= REPLY_CACHE {
            self.replies.pop_front();
        }
        self.replies.push_back((request_id.to_string(), reply));
    }

    pub fn set_pause_memory_preview(&mut self, pause_id: u64, preview: MemoryPreview) -> bool {
        if let Some(p) = self.pause.as_mut() {
            if p.id == pause_id {
                p.memory_preview = Some(preview);
                return true;
            }
        }
        false
    }

    /// The `pause` object in `run` (null unless paused).
    pub fn pause_json(&self) -> Value {
        match &self.pause {
            None => Value::Null,
            Some(p) => {
                let mut obj = json!({
                    "reason": p.reason.as_str(),
                    "boundary": p.boundary.as_str(),
                    "tool": p.tool,
                    "class": p.class.map(|c| c.class),
                    "intrusive": p.class.map(|c| c.intrusive),
                    "summary": p.summary,
                    "args_detail": p.args_detail,
                });
                if let Some(ref mp) = p.memory_preview {
                    obj["memory_preview"] = json!(mp);
                }
                obj
            }
        }
    }

    pub fn rounds_json(&self) -> Value {
        json!({
            "used": self.rounds.used,
            "budget": self.rounds.budget,
            "nudge": self.rounds.nudge(),
            "host_local": self.rounds.host_local,
            "final": self.rounds.final_,
        })
    }
}

fn extract_hex_addr(s: &str) -> Option<String> {
    for tok in s.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`')) {
        let w = tok.trim_matches(|c: char| matches!(c, '.' | ':' | '[' | ']'));
        if let Some(hex) = w.strip_prefix("0x").or_else(|| w.strip_prefix("0X")) {
            if (4..=16).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(w.to_string());
            }
        }
    }
    None
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tool control's MCP surface or the host offers today.
    const KNOWN_TOOLS: &[&str] = &[
        "launch",
        "attach",
        "stop",
        "detach",
        "reset",
        "continue",
        "step",
        "step_over",
        "step_out",
        "run_to",
        "read_memory",
        "write_memory",
        "get_regs",
        "set_regs",
        "force_return",
        "signal_policy",
        "send_signal",
        "write_stdin",
        "set_breakpoint",
        "remove_breakpoint",
        "catch_syscall",
        "breakpoint_limits",
        "list_breakpoints",
        "runtime_info",
        "debug_info_status",
        "evaluate",
        "maps",
        "snapshot_ir",
        "snapshot_ir_delta",
        "project",
        "apply_constraint",
        "snapshot_sandbox",
        "list_snapshots",
        "restore_snapshot",
        "list_targets",
        "select_target",
        "list_threads",
        "sandbox_audit",
        "sandbox_denials",
        "heap_chunk",
        "heap_bins",
        "asan_shadow",
        "asan_poison",
        "search_memory",
        "who_points_to",
        "telescope",
        "record_test",
        "record_trace",
        "workspace_list",
        "workspace_read",
        "workspace_write",
        "workspace_patch",
        "exec_build",
        "exec_test",
        "run_binary",
        "terminal",
        "terminal_input",
        "sweep",
    ];

    fn req(action: &str, turn: Option<&str>, pause: Option<u64>) -> Request {
        let mut body = json!({ "action": action, "request_id": "r" });
        if let Some(t) = turn {
            body["turn_id"] = json!(t);
        }
        if let Some(p) = pause {
            body["pause_id"] = json!(p);
        }
        Request::parse(&body).unwrap()
    }

    fn running() -> RunControl {
        let mut rc = RunControl::new("e".into());
        rc.begin_turn(8, "fix the bug");
        rc
    }

    #[test]
    fn every_known_tool_has_a_class_and_unknown_fails_closed() {
        for t in KNOWN_TOOLS {
            assert_ne!(classify(t).class, "unknown", "{t} has no class row");
        }
        let unknown = classify("format_disk");
        assert!(unknown.checkpoint && unknown.intrusive);
        assert!(!classify("read_memory").checkpoint);
        assert!(classify("write_memory").intrusive);
        assert!(!classify("exec_build").intrusive && !classify("project").intrusive);
        let exec_test = classify("exec_test");
        assert_eq!(
            (exec_test.class, exec_test.checkpoint, exec_test.intrusive),
            ("verify", true, false)
        );
        assert!(!classify("select_target").intrusive && classify("select_target").checkpoint);
        // #489: the signal table is breakpoints-like, sending a signal mutates live state.
        assert_eq!(
            classify("signal_policy"),
            ToolClass {
                class: "breakpoints",
                checkpoint: true,
                intrusive: true
            }
        );
        // #500: reading ASan shadow observes; poisoning writes the target's shadow.
        assert_eq!(classify("asan_shadow").class, "observe");
        assert_eq!(classify("asan_poison"), classify("write_memory"));
        // #480: syscall catchpoints are breakpoints, gated like set_breakpoint.
        assert_eq!(classify("catch_syscall"), classify("set_breakpoint"));
        assert_eq!(classify("catch_syscall").class, "breakpoints");
        assert_eq!(
            classify("send_signal"),
            ToolClass {
                class: "mutate-live",
                checkpoint: true,
                intrusive: true
            }
        );
    }

    #[test]
    fn clear_for_project_resets_the_bar_but_never_mid_turn() {
        let mut rc = RunControl::new("e".into());
        rc.set_mode(Some("p1"), Mode::MutationGate);
        rc.begin_turn(8, "fix the loop");
        rc.rounds.used = 8;
        assert!(!rc.clear_for_project(), "refused while running");
        assert_eq!(rc.state, RunState::Running);

        rc.proposed = true;
        rc.proposed_revision = Some(3);
        rc.end_turn(RunState::AwaitingReview);
        let seq = rc.seq;
        assert!(rc.clear_for_project());
        assert_eq!(rc.state, RunState::Idle);
        assert_eq!(
            (rc.rounds.used, rc.rounds.budget),
            (0, DEFAULT_ROUND_BUDGET)
        );
        assert!(!rc.rounds.final_ && rc.last_instruction_preview.is_none());
        assert_eq!((rc.proposed, rc.proposed_revision), (false, None));
        assert_eq!(rc.seq, seq, "seq stays monotonic for control");
        assert_eq!(
            rc.mode(Some("p1")),
            Mode::MutationGate,
            "modes stay per project"
        );
    }

    #[test]
    fn default_mode_covers_only_projects_without_an_explicit_mode() {
        let mut rc = RunControl::new("e".into());
        rc.set_mode(Some("p1"), Mode::ToolStep);
        rc.default_mode = Mode::MutationGate;
        assert_eq!(rc.mode(Some("p1")), Mode::ToolStep);
        assert_eq!(rc.mode(Some("p2")), Mode::MutationGate);
        assert_eq!(rc.mode(None), Mode::MutationGate);
        rc.end_turn(RunState::Idle);
        assert!(rc.clear_for_project());
        assert_eq!(
            rc.default_mode,
            Mode::MutationGate,
            "survives a project switch"
        );
    }

    #[test]
    fn request_parse_enforces_required_fields() {
        let bad = |body: Value| Request::parse(&body).unwrap_err();
        assert!(bad(json!({ "action": "pause", "turn_id": "t-1" })).contains("request_id"));
        assert!(bad(json!({ "action": "pause", "request_id": "r" })).contains("turn_id"));
        assert!(
            bad(json!({ "action": "resume", "request_id": "r", "turn_id": "t" }))
                .contains("pause_id")
        );
        assert!(bad(json!({ "action": "jump", "request_id": "r" })).contains("unknown action"));
        assert!(bad(
            json!({ "action": "stop", "request_id": "r", "options": { "target": "nuke" } })
        )
        .contains("keep or kill"));
        let stop = Request::parse(&json!({ "action": "stop", "request_id": "r" })).unwrap();
        assert!(!stop.kill, "stop defaults to keep");
        let kill = Request::parse(
            &json!({ "action": "stop", "request_id": "r", "options": { "target": "kill" } }),
        )
        .unwrap();
        assert!(kill.kill);
        let pid = |v: Value| {
            Request::parse(
                &json!({ "action": "resume", "request_id": "r", "turn_id": "t", "pause_id": v }),
            )
        };
        assert_eq!(pid(json!(17)).unwrap().pause_id, Some(17));
        assert_eq!(
            pid(json!("17")).unwrap().pause_id,
            Some(17),
            "digit strings tolerated"
        );
        assert!(pid(json!("p-1")).unwrap_err().contains("u64"));
        assert!(pid(json!(-1)).unwrap_err().contains("u64"));
        assert!(pid(json!(1.5)).unwrap_err().contains("u64"));
        assert!(
            Request::parse(&json!({ "action": "reset", "request_id": "r" }))
                .unwrap()
                .kill
        );
    }

    #[test]
    fn idle_rejects_gate_actions_with_allowed_list() {
        let mut rc = RunControl::new("e".into());
        for a in ["pause", "resume", "step", "fast_forward"] {
            let r = req(a, Some("t-1"), Some(1));
            assert_eq!(
                rc.apply(Mode::SemanticStep, &r),
                Err(Rejection::InvalidState),
                "{a}"
            );
        }
        assert_eq!(rc.allowed(Mode::SemanticStep), vec!["stop", "reset"]);
    }

    #[test]
    fn pause_transitions_running_pausing_paused_and_noop() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        let out = rc
            .apply(Mode::SemanticStep, &req("pause", Some(&t), None))
            .unwrap();
        assert!(!out.noop && !out.interrupt);
        assert_eq!(rc.state, RunState::Pausing);
        assert!(
            rc.apply(Mode::SemanticStep, &req("pause", Some(&t), None))
                .unwrap()
                .noop
        );
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Pre, Some("get_regs")),
            Some(PauseReason::User)
        );
        let id = rc.enter_pause(
            PauseReason::User,
            Boundary::Pre,
            Some("get_regs"),
            Some(&json!({})),
        );
        assert_eq!(rc.state, RunState::Paused);
        assert!(
            rc.apply(Mode::SemanticStep, &req("pause", Some(&t), None))
                .unwrap()
                .noop
        );
        // #982: a call held before it runs can also be denied.
        assert_eq!(
            rc.allowed(Mode::SemanticStep),
            vec![
                "pause",
                "resume",
                "step",
                "deny",
                "fast_forward",
                "stop",
                "reset"
            ]
        );

        assert_eq!(
            rc.apply(Mode::SemanticStep, &req("resume", Some(&t), Some(999))),
            Err(Rejection::StalePause)
        );
        assert_eq!(
            rc.apply(Mode::SemanticStep, &req("resume", Some("t-0"), Some(id))),
            Err(Rejection::StaleTurn)
        );
        let out = rc
            .apply(Mode::SemanticStep, &req("resume", Some(&t), Some(id)))
            .unwrap();
        assert_eq!(out.gate.unwrap()["decision"], "resumed");
        assert_eq!(rc.state, RunState::Running);
        assert!(rc.pause.is_none());
        assert_eq!(
            rc.apply(Mode::SemanticStep, &req("resume", Some(&t), Some(id))),
            Err(Rejection::StalePause),
            "a released pause is stale"
        );
    }

    #[test]
    fn pause_during_continue_asks_for_interrupt() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        rc.current_tool = Some("continue".into());
        let out = rc
            .apply(Mode::SemanticStep, &req("pause", Some(&t), None))
            .unwrap();
        assert!(out.interrupt);
        assert_eq!(rc.substate, Some(Substate::Interrupting));
    }

    #[test]
    fn step_while_running_and_paused_requires_matching_pause_id() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        assert_eq!(
            rc.apply(Mode::SemanticStep, &req("step", Some(&t), Some(1))),
            Err(Rejection::StalePause)
        );
        rc.apply(Mode::SemanticStep, &req("step", Some(&t), None))
            .unwrap();
        assert_eq!(rc.state, RunState::Pausing);
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Pre, Some("write_memory")),
            None
        );
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Post, Some("read_memory")),
            None
        );
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Post, Some("write_memory")),
            Some(PauseReason::Step)
        );
        let id = rc.enter_pause(
            PauseReason::Step,
            Boundary::Post,
            Some("write_memory"),
            None,
        );
        assert!(matches!(
            rc.apply(Mode::SemanticStep, &req("step", Some(&t), None)),
            Err(Rejection::BadRequest(_))
        ));
        let out = rc
            .apply(Mode::SemanticStep, &req("step", Some(&t), Some(id)))
            .unwrap();
        assert_eq!(out.gate.unwrap()["decision"], "stepped");
        assert_eq!(rc.substate, Some(Substate::Stepping));
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::RoundEnd, None),
            Some(PauseReason::Step)
        );
    }

    /// #293: a "Needs you" pause ends with the decision that ended it; another pause
    /// is not released this way.
    #[test]
    fn a_needs_you_pause_records_how_it_ended() {
        for decision in ["answered", "exited", "timed_out"] {
            let mut rc = running();
            rc.enter_pause(
                PauseReason::NeedsYou,
                Boundary::Post,
                Some("terminal"),
                None,
            );
            let gate = rc.release_needs_you(decision).unwrap();
            assert_eq!(gate["decision"], decision);
            assert_eq!(gate["reason"], "needs_you");
            assert!(rc.pause.is_none());
            assert_eq!(rc.state, RunState::Running);
        }
        let mut rc = running();
        rc.enter_pause(PauseReason::User, Boundary::Post, Some("terminal"), None);
        assert!(rc.release_needs_you("answered").is_none());
        assert!(rc.pause.is_some());
    }

    #[test]
    fn tool_step_counts_calls_from_any_boundary() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        let mode = Mode::ToolStep;
        let id = rc.enter_pause(PauseReason::User, Boundary::Pre, Some("get_regs"), None);
        rc.apply(mode, &req("step", Some(&t), Some(id))).unwrap();
        assert_eq!(rc.decide(mode, Boundary::Post, Some("get_regs")), None);
        assert_eq!(
            rc.decide(mode, Boundary::Pre, Some("maps")),
            Some(PauseReason::Step)
        );

        let id = rc.enter_pause(PauseReason::User, Boundary::Post, Some("maps"), None);
        rc.apply(mode, &req("step", Some(&t), Some(id))).unwrap();
        assert_eq!(
            rc.decide(mode, Boundary::Pre, Some("maps")),
            None,
            "owes one call"
        );
        assert_eq!(rc.decide(mode, Boundary::Post, Some("maps")), None);
        assert_eq!(
            rc.decide(mode, Boundary::Pre, Some("get_regs")),
            Some(PauseReason::Step)
        );
    }

    #[test]
    fn mutation_gate_holds_intrusive_pre_and_rejects_fast_forward() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        let mode = Mode::MutationGate;
        assert_eq!(rc.decide(mode, Boundary::Pre, Some("read_memory")), None);
        assert_eq!(rc.decide(mode, Boundary::Pre, Some("exec_build")), None);
        assert_eq!(rc.decide(mode, Boundary::Pre, Some("project")), None);
        assert_eq!(
            rc.decide(mode, Boundary::Pre, Some("mystery")),
            Some(PauseReason::MutationGate)
        );
        assert_eq!(
            rc.decide(mode, Boundary::Pre, Some("write_memory")),
            Some(PauseReason::MutationGate)
        );
        let id = rc.enter_pause(
            PauseReason::MutationGate,
            Boundary::Pre,
            Some("write_memory"),
            None,
        );
        assert_eq!(
            rc.apply(mode, &req("fast_forward", Some(&t), Some(id))),
            Err(Rejection::InvalidState)
        );
        assert!(!rc.allowed(mode).contains(&"fast_forward"));
        let out = rc.apply(mode, &req("resume", Some(&t), Some(id))).unwrap();
        assert_eq!(out.gate.unwrap()["decision"], "approved");
        rc.note_execute(mode, "write_memory");
        rc.note_execute(mode, "set_regs");
        assert_eq!(rc.ungated_intrusive, 1);
    }

    /// #1001: a held call approved and then abandoned (its worker cancelled before it took
    /// the decision) gives its approval back, so no later call runs on it.
    #[test]
    fn an_abandoned_approval_is_given_back() {
        let mut rc = RunControl::new("e".into());
        rc.begin_turn(10, "x");
        let t = rc.turn_id.clone().unwrap();
        let mode = Mode::MutationGate;
        let id = rc.enter_pause(
            PauseReason::MutationGate,
            Boundary::Pre,
            Some("write_memory"),
            None,
        );
        rc.apply(mode, &req("resume", Some(&t), Some(id))).unwrap();
        assert_eq!(rc.released.get(&id), Some(&Released::Approved));
        assert_eq!(rc.abandon_pause(id), None, "no longer shown");
        assert!(rc.released.is_empty());
        rc.note_execute(mode, "write_memory");
        assert_eq!(rc.ungated_intrusive, 1, "the approval was given back");
        // Still shown when abandoned: taken off the screen, the turn runs on.
        let id = rc.enter_pause(
            PauseReason::MutationGate,
            Boundary::Pre,
            Some("write_memory"),
            None,
        );
        let gate = rc.abandon_pause(id).expect("was shown");
        assert_eq!(
            (gate["decision"].as_str(), gate["actor"].as_str()),
            (Some("cancelled"), Some("system"))
        );
        assert!(rc.pause.is_none());
        assert_eq!(rc.state, RunState::Running);
    }

    #[test]
    fn fast_forward_holds_only_at_post_project() {
        let mut rc = running();
        let t = rc.turn_id.clone().unwrap();
        rc.apply(Mode::SemanticStep, &req("step", Some(&t), None))
            .unwrap();
        rc.apply(Mode::SemanticStep, &req("fast_forward", Some(&t), None))
            .unwrap();
        assert_eq!(rc.state, RunState::Running);
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Post, Some("write_memory")),
            None
        );
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::RoundEnd, None),
            None
        );
        assert_eq!(
            rc.decide(Mode::SemanticStep, Boundary::Post, Some("project")),
            Some(PauseReason::Proposal)
        );
    }

    #[test]
    fn stop_discards_pause_and_end_turn_finalizes_rounds() {
        let mut rc = running();
        rc.enter_pause(
            PauseReason::User,
            Boundary::Pre,
            Some("launch"),
            Some(&json!({"binary": "a"})),
        );
        let gate = rc.begin_stop().unwrap();
        assert_eq!(gate["decision"], "stopped");
        assert_eq!(gate["tool"], "launch");
        assert_eq!(rc.state, RunState::Stopping);
        assert!(rc.pause.is_none() && rc.begin_stop().is_none());
        rc.rounds.used = 10;
        assert_eq!(rc.rounds.nudge(), 2);
        rc.end_turn(RunState::Idle);
        assert!(rc.turn_id.is_none() && rc.rounds.final_);
        assert_eq!(rc.state, RunState::Idle);
        rc.reset_rounds();
        assert_eq!(
            (rc.rounds.used, rc.rounds.budget, rc.rounds.final_),
            (0, 8, false)
        );
    }

    #[test]
    fn review_approval_releases_and_marks_ending() {
        let mut rc = running();
        assert!(rc.release_for_review_approval().is_none());
        rc.enter_pause(
            PauseReason::User,
            Boundary::Pre,
            Some("workspace_write"),
            None,
        );
        let gate = rc.release_for_review_approval().unwrap();
        assert_eq!(gate["decision"], "resumed");
        assert!(rc.ending && rc.state == RunState::Running);
    }

    #[test]
    fn mode_is_per_project_and_defaults_to_semantic() {
        let mut rc = RunControl::new("e".into());
        assert_eq!(rc.mode(Some("a")), Mode::SemanticStep);
        rc.set_mode(Some("a"), Mode::MutationGate);
        assert_eq!(rc.mode(Some("a")), Mode::MutationGate);
        assert_eq!(rc.mode(Some("b")), Mode::SemanticStep);
        assert_eq!(Mode::parse("tool_step"), Some(Mode::ToolStep));
        assert_eq!(Mode::parse("warp"), None);
    }

    #[test]
    fn pause_detail_is_capped_and_reply_cache_is_bounded() {
        let mut rc = running();
        let big = json!({ "content": "x".repeat(5000) });
        rc.enter_pause(
            PauseReason::User,
            Boundary::Pre,
            Some("workspace_write"),
            Some(&big),
        );
        let p = rc.pause_json();
        assert!(p["args_detail"].as_str().unwrap().len() <= ARGS_DETAIL_MAX);
        assert!(p["summary"].as_str().unwrap().len() <= SUMMARY_MAX);
        assert_eq!(p["intrusive"], true);
        for i in 0..70 {
            rc.remember_reply(&format!("r{i}"), (200, json!(i)));
        }
        assert!(rc.cached_reply("r0").is_none());
        assert_eq!(rc.cached_reply("r69"), Some((200, json!(69))));
        rc.begin_turn(8, &"y".repeat(200));
        assert_eq!(rc.last_instruction_preview.as_ref().unwrap().len(), 80);
    }
}
