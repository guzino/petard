// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Multi-agent coordinator orchestration, bounded worker runtime, workspace single-writer lock,
//! and host-side enforcement of Petard's exclusive Single-Debugger Lease.
//!
//! Hard invariants:
//! - At most ONE agent may hold the Debugger Lease at any moment (`debugger_lease`).
//! - Only `Coordinator` and `Debugger` roles may ever hold the Debugger Lease.
//! - Non-lease agents never receive debugger tool schemas (Layer 1), are blocked by host
//!   dispatch (Layer 2), and are rejected server-side by `petard-control` (Layer 3).
//! - Flat 1-level coordinator tree: workers never receive orchestration tools (`spawn_agent`,
//!   `wait_agents`, `cancel_agent`, `handoff_debugger_lease`) and never call `project`.
//! - At most ONE `Editor` worker holds the workspace write lease at a time.

use crate::provider::{self, ChatMsg, ModelConfig};
use crate::turn;
use crate::{HostState, DEFAULT_AGENT_ID};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Maximum concurrent active worker agents per coordinator turn.
pub const MAX_CONCURRENT_WORKERS: usize = 4;
/// Runaway guard on worker rounds. A worker normally stops by answering; the stall
/// detector and this ceiling only end a run that never does. See [`worker_max_rounds`].
pub const DEFAULT_WORKER_MAX_ROUNDS: u32 = 200;
/// Guard on the size of one worker model call (its input tokens), until worker context
/// compaction lands. Total tokens are reported, not capped: every round re-sends the
/// context, so a total cap would act as a round budget. See [`worker_max_context_tokens`].
pub const DEFAULT_WORKER_MAX_CONTEXT_TOKENS: u64 = 600_000;
/// When this many rounds are left before the ceiling, a worker is told to start wrapping up.
const WORKER_WRAP_UP_ROUNDS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Coordinator,
    Debugger,
    Researcher,
    Editor,
    Verifier,
}

impl AgentRole {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentRole::Coordinator => "coordinator",
            AgentRole::Debugger => "debugger",
            AgentRole::Researcher => "researcher",
            AgentRole::Editor => "editor",
            AgentRole::Verifier => "verifier",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "coordinator" | "primary" => Some(AgentRole::Coordinator),
            "debugger" => Some(AgentRole::Debugger),
            "researcher" | "explorer" => Some(AgentRole::Researcher),
            "editor" | "coder" => Some(AgentRole::Editor),
            "verifier" | "tester" => Some(AgentRole::Verifier),
            _ => None,
        }
    }

    pub fn can_hold_debugger_lease(self) -> bool {
        matches!(self, AgentRole::Coordinator | AgentRole::Debugger)
    }

    /// Workers default to the fast model tier when one is configured.
    pub fn defaults_to_fast_model(self) -> bool {
        matches!(self, AgentRole::Researcher | AgentRole::Verifier)
    }

    /// Other names `spawn_agent` accepts for this role.
    pub fn aliases(self) -> &'static [&'static str] {
        match self {
            AgentRole::Coordinator => &["primary"],
            AgentRole::Researcher => &["explorer"],
            AgentRole::Editor => &["coder"],
            AgentRole::Verifier => &["tester"],
            AgentRole::Debugger => &[],
        }
    }

    /// The role paragraph of a worker's system prompt.
    pub fn guidance(self) -> &'static str {
        match self {
            AgentRole::Debugger => {
                "You are Petard's exclusive Debugger specialist. You hold the Single-Debugger Lease                  for this task. Inspect live process state, prove hypotheses in memory with                  `write_memory`, record concise `record_trace` / `apply_constraint` evidence, and                  return exact addresses, register/memory findings, and evidence node IDs to the                  Coordinator. Do NOT edit source files or call `project`."
            }
            AgentRole::Researcher => {
                "You are a read-only Researcher worker. Explore files, IR snapshots, memory guards,                  Facts, or web/GitHub docs and return a concise, factual report with exact file paths                  and line numbers. You have no debugger or write tools."
            }
            AgentRole::Editor => {
                "You are a focused Editor worker with the single-writer workspace lease. Apply minimal,                  clean source edits with `workspace_patch` / `workspace_write`, run `exec_build` /                  `exec_test` to verify, and report every touched file and test outcome to the                  Coordinator. Do NOT call `project`."
            }
            AgentRole::Verifier => {
                "You are a read-only Verifier worker. Run builds, unit tests, or binaries (`exec_build`,                  `exec_test`, `run_binary`) and report exact pass/fail summaries and any first failure                  to the Coordinator. Do NOT edit source files or call `project`."
            }
            AgentRole::Coordinator => "You are the Coordinator.",
        }
    }
}

/// Roles the Coordinator can spawn with `spawn_agent`, in the order Facts lists them.
pub const WORKER_ROLES: [AgentRole; 4] = [
    AgentRole::Debugger,
    AgentRole::Researcher,
    AgentRole::Editor,
    AgentRole::Verifier,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunStatus {
    Running,
    WaitingGate,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub agent_id: String,
    pub role: AgentRole,
    pub status: AgentRunStatus,
    pub task_summary: String,
    pub holds_debugger_lease: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    pub rounds_used: u32,
    pub rounds_budget: u32,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_node_ids: Vec<String>,
    /// Why a finished worker stopped (see [`WorkerReport::stop_reason`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// The report is not the worker's own final answer.
    #[serde(default)]
    pub partial: bool,
    /// Input tokens the worker used.
    #[serde(default)]
    pub prompt_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebuggerLeaseView {
    pub holder_agent_id: String,
    pub lease_epoch: u64,
    pub acquired_at_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct WorkerReport {
    pub agent_id: String,
    pub role: String,
    pub status: String,
    pub summary: String,
    pub error: Option<String>,
    pub rounds_used: u32,
    /// Input tokens the worker's model calls used.
    pub prompt_tokens: u64,
    /// Why it stopped: `answered`, `cancelled`, `user_stop`, `stalled`, `round_ceiling`,
    /// `token_ceiling` or `error`.
    pub stop_reason: String,
    /// True when the report is not the worker's own final answer.
    pub partial: bool,
    pub touched_files: Vec<String>,
    pub evidence_node_ids: Vec<String>,
}

impl WorkerReport {
    pub fn to_json(&self) -> Value {
        json!({
            "agent_id": self.agent_id,
            "role": self.role,
            "status": self.status,
            "summary": self.summary,
            "error": self.error,
            "rounds_used": self.rounds_used,
            "prompt_tokens": self.prompt_tokens,
            "stop_reason": self.stop_reason,
            "partial": self.partial,
            "touched_files": self.touched_files,
            "evidence_node_ids": self.evidence_node_ids,
        })
    }
}

/// Host-side coordinator state for active workers, single-debugger lease, and single-writer lock.
#[derive(Debug, Default)]
pub struct MultiAgentRegistry {
    coordinator_id: String,
    debugger_lease: Option<DebuggerLeaseView>,
    next_epoch: u64,
    workspace_writer: Option<String>,
    agents: Vec<AgentSummary>,
    worker_cancels: HashMap<String, Arc<AtomicBool>>,
    next_seq: HashMap<String, u32>,
}

impl MultiAgentRegistry {
    pub fn coordinator_id(&self) -> &str {
        if self.coordinator_id.is_empty() {
            DEFAULT_AGENT_ID
        } else {
            &self.coordinator_id
        }
    }

    /// Maps `"primary"` / `"coordinator"` aliases to the turn's canonical coordinator id
    /// (`st.session_id`, matching `_meta.agent_id`).
    pub fn resolve_agent_id(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed == DEFAULT_AGENT_ID
            || trimmed == "coordinator"
            || trimmed == self.coordinator_id()
        {
            self.coordinator_id().to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn reset_for_turn(&mut self, coordinator_id: &str) -> DebuggerLeaseView {
        self.cancel_all();
        self.coordinator_id = coordinator_id.to_string();
        self.agents.clear();
        self.worker_cancels.clear();
        self.workspace_writer = None;
        self.next_seq.clear();
        self.next_epoch = self.next_epoch.saturating_add(1);
        let lease = DebuggerLeaseView {
            holder_agent_id: coordinator_id.to_string(),
            lease_epoch: self.next_epoch,
            acquired_at_ms: now_ms(),
        };
        self.debugger_lease = Some(lease.clone());
        lease
    }

    pub fn has_active_debugger_worker(&self) -> bool {
        self.agents.iter().any(|a| {
            a.role == AgentRole::Debugger
                && matches!(
                    a.status,
                    AgentRunStatus::Running | AgentRunStatus::WaitingGate
                )
        })
    }

    /// Enforces single-writer workspace access across both Coordinator and Editor workers.
    /// While an Editor worker holds `workspace_writer`, the Coordinator is blocked from
    /// mutating files; when no Editor holds it, only the Coordinator may write.
    pub fn can_write_workspace(&self, agent_id: &str) -> Result<(), String> {
        let canonical = self.resolve_agent_id(agent_id);
        match self.workspace_writer.as_deref() {
            Some(holder) if holder == canonical => Ok(()),
            Some(holder) => Err(format!(
                "workspace_write_lease_held: currently held by `{holder}`; wait for or cancel `{holder}` first"
            )),
            None if canonical == self.coordinator_id() => Ok(()),
            None => Err(format!(
                "workspace_write_not_held: agent `{canonical}` does not hold the workspace write lock"
            )),
        }
    }

    pub fn coordinator_can_write_workspace(&self) -> bool {
        self.workspace_writer.is_none()
    }

    pub fn set_worker_status(&mut self, agent_id: &str, status: AgentRunStatus) {
        if let Some(a) = self.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            a.status = status;
        }
    }

    pub fn next_worker_id(&mut self, role: AgentRole) -> String {
        let key = role.as_str().to_string();
        let entry = self.next_seq.entry(key.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        format!("{key}-{}", *entry)
    }

    pub fn active_worker_count(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| {
                matches!(
                    a.status,
                    AgentRunStatus::Running | AgentRunStatus::WaitingGate
                )
            })
            .count()
    }

    pub fn debugger_holder(&self) -> Option<&str> {
        self.debugger_lease
            .as_ref()
            .map(|l| l.holder_agent_id.as_str())
    }

    pub fn holds_debugger_lease(&self, agent_id: &str) -> bool {
        let canonical = self.resolve_agent_id(agent_id);
        self.debugger_holder() == Some(canonical.as_str())
    }

    pub fn handoff_debugger_lease(
        &mut self,
        from: Option<&str>,
        to: &str,
    ) -> Result<DebuggerLeaseView, String> {
        let to_id = self.resolve_agent_id(to);
        let Some(cur) = self.debugger_lease.as_ref() else {
            return Err("no_active_lease: cannot hand off when no debugger lease is held".into());
        };
        if let Some(expected) = from {
            let expected_id = self.resolve_agent_id(expected);
            if cur.holder_agent_id != expected_id {
                return Err(format!(
                    "debugger_lease_held: currently held by `{}` (epoch {})",
                    cur.holder_agent_id, cur.lease_epoch
                ));
            }
        }
        self.next_epoch = self.next_epoch.saturating_add(1);
        let lease = DebuggerLeaseView {
            holder_agent_id: to_id.clone(),
            lease_epoch: self.next_epoch,
            acquired_at_ms: now_ms(),
        };
        self.debugger_lease = Some(lease.clone());
        for a in &mut self.agents {
            a.holds_debugger_lease = a.agent_id == to_id;
        }
        Ok(lease)
    }

    pub fn release_debugger_to(
        &mut self,
        from: &str,
        fallback: Option<&str>,
    ) -> Option<DebuggerLeaseView> {
        let from_id = self.resolve_agent_id(from);
        if self.debugger_holder() != Some(from_id.as_str()) {
            return self.debugger_lease.clone();
        }
        match fallback {
            Some(target) => {
                let target_id = self.resolve_agent_id(target);
                self.next_epoch = self.next_epoch.saturating_add(1);
                let lease = DebuggerLeaseView {
                    holder_agent_id: target_id.clone(),
                    lease_epoch: self.next_epoch,
                    acquired_at_ms: now_ms(),
                };
                self.debugger_lease = Some(lease.clone());
                for a in &mut self.agents {
                    a.holds_debugger_lease = a.agent_id == target_id;
                }
                Some(lease)
            }
            None => {
                self.debugger_lease = None;
                for a in &mut self.agents {
                    a.holds_debugger_lease = false;
                }
                None
            }
        }
    }

    pub fn clear_lease(&mut self) {
        self.debugger_lease = None;
        for a in &mut self.agents {
            a.holds_debugger_lease = false;
        }
    }

    pub fn acquire_workspace_write(&mut self, agent_id: &str) -> Result<(), String> {
        match self.workspace_writer.as_deref() {
            None => {
                self.workspace_writer = Some(agent_id.to_string());
                Ok(())
            }
            Some(cur) if cur == agent_id => Ok(()),
            Some(other) => Err(format!(
                "workspace_write_lease_held: currently held by `{other}`"
            )),
        }
    }

    pub fn release_workspace_write(&mut self, agent_id: &str) {
        if self.workspace_writer.as_deref() == Some(agent_id) {
            self.workspace_writer = None;
        }
    }

    pub fn register_worker(&mut self, summary: AgentSummary, cancel: Arc<AtomicBool>) {
        self.worker_cancels.insert(summary.agent_id.clone(), cancel);
        self.agents.push(summary);
    }

    pub fn update_worker_progress(
        &mut self,
        agent_id: &str,
        rounds_used: u32,
        active_tool: Option<String>,
    ) {
        if let Some(a) = self.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            a.rounds_used = rounds_used;
            a.active_tool = active_tool;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_worker(
        &mut self,
        agent_id: &str,
        status: AgentRunStatus,
        summary: Option<String>,
        error: Option<String>,
        rounds_used: u32,
        touched_files: Vec<String>,
        evidence_node_ids: Vec<String>,
    ) {
        self.release_workspace_write(agent_id);
        if let Some(a) = self.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            a.status = status;
            a.active_tool = None;
            a.rounds_used = rounds_used;
            a.finished_at_ms = Some(now_ms());
            a.summary = summary;
            a.error = error;
            a.touched_files = touched_files;
            a.evidence_node_ids = evidence_node_ids;
        }
    }

    /// Records how a finished worker ended: its stop reason, whether the report is partial,
    /// and its token use.
    pub fn set_outcome(
        &mut self,
        agent_id: &str,
        stop_reason: &str,
        partial: bool,
        prompt_tokens: u64,
    ) {
        if let Some(a) = self.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            a.stop_reason = Some(stop_reason.to_string());
            a.partial = partial;
            a.prompt_tokens = prompt_tokens;
        }
    }

    /// Marks a worker the turn end had to abort before it could report. Keeps its rounds.
    pub fn mark_stopped_without_report(&mut self, agent_id: &str, summary: &str) {
        self.release_workspace_write(agent_id);
        if let Some(a) = self.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            if matches!(
                a.status,
                AgentRunStatus::Running | AgentRunStatus::WaitingGate
            ) {
                a.status = AgentRunStatus::Cancelled;
                a.active_tool = None;
                a.finished_at_ms = Some(now_ms());
                a.summary = Some(summary.to_string());
                a.stop_reason = Some("turn_end".into());
                a.partial = true;
            }
        }
    }

    pub fn cancel_one(&mut self, agent_id: &str) -> bool {
        if let Some(flag) = self.worker_cancels.get(agent_id) {
            flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        for flag in self.worker_cancels.values() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn snapshot_agents(&self) -> Vec<AgentSummary> {
        self.agents.clone()
    }

    pub fn snapshot_lease(&self) -> Option<DebuggerLeaseView> {
        self.debugger_lease.clone()
    }

    pub fn agent_role(&self, agent_id: &str) -> Option<AgentRole> {
        let canonical = self.resolve_agent_id(agent_id);
        if canonical == self.coordinator_id() {
            return Some(AgentRole::Coordinator);
        }
        self.agents
            .iter()
            .find(|a| a.agent_id == canonical)
            .map(|a| a.role)
    }
}

/// Mirror of `petard-control::mcp::is_debugger_tool`: every live ptrace / snapshot-restore tool.
pub fn is_debugger_tool(name: &str) -> bool {
    matches!(
        name,
        "launch"
            | "attach"
            | "stop"
            | "detach"
            | "reset"
            | "continue"
            | "step"
            | "step_over"
            | "step_out"
            | "run_to"
            | "select_target"
            | "list_threads"
            | "set_breakpoint"
            | "catch_syscall"
            | "remove_breakpoint"
            | "breakpoint_limits"
            | "list_breakpoints"
            | "read_memory"
            | "write_memory"
            | "asan_shadow"
            | "asan_poison"
            | "dirty_pages"
            | "get_regs"
            | "set_regs"
            | "force_return"
            | "signal_policy"
            | "send_signal"
            | "write_stdin"
            | "maps"
            | "evaluate"
            | "runtime_info"
            | "debug_info_status"
            | "restore_snapshot"
            | "backtrace"
            | "lookup_symbol"
            | "addr_info"
            | "heap_chunk"
            | "heap_bins"
            | "search_memory"
            | "who_points_to"
            | "telescope"
            | "disassemble"
            | "read_output"
            | "select_thread"
            | "hit_summary"
            | "hit_log"
            | "type_layout"
            | "print_value"
            | "frame_locals"
            | "pin_memory"
            | "unpin_memory"
            | "list_pins"
            | "memory_diff"
            | "thread_census"
            | "sandbox_audit"
            | "sandbox_denials"
    )
}

pub fn is_orchestration_tool(name: &str) -> bool {
    matches!(
        name,
        "spawn_agent" | "wait_agents" | "cancel_agent" | "handoff_debugger_lease"
    )
}

/// Layer-2 policy check: is `tool_name` permitted for `role` given `holds_debugger_lease`
/// and `can_write_workspace`?
pub fn tool_allowed_for_role(
    tool_name: &str,
    role: AgentRole,
    holds_debugger_lease: bool,
    can_write_workspace: bool,
    multiagent_enabled: bool,
) -> bool {
    if is_orchestration_tool(tool_name) {
        return role == AgentRole::Coordinator && multiagent_enabled;
    }
    if is_debugger_tool(tool_name) {
        // Snapshot restore remains a human HTTP action; never expose to debugger workers.
        if tool_name == "restore_snapshot" && role != AgentRole::Coordinator {
            return false;
        }
        return role.can_hold_debugger_lease() && holds_debugger_lease;
    }
    if tool_name == "project" {
        return role == AgentRole::Coordinator;
    }
    if matches!(tool_name, "workspace_write" | "workspace_patch") && !can_write_workspace {
        return false;
    }
    match role {
        AgentRole::Coordinator => true,
        AgentRole::Debugger => matches!(
            tool_name,
            "workspace_list"
                | "workspace_read"
                | "facts_read"
                | "snapshot_ir"
                | "snapshot_ir_delta"
                | "list_memory_guards"
                | "list_targets"
                | "record_trace"
                | "record_test"
                | "apply_constraint"
                | "exec_build"
                | "run_binary"
        ),
        AgentRole::Researcher => matches!(
            tool_name,
            "workspace_list"
                | "workspace_read"
                | "facts_read"
                | "web_fetch"
                | "github_read"
                | "snapshot_ir"
                | "snapshot_ir_delta"
                | "list_memory_guards"
                | "list_targets"
        ),
        AgentRole::Editor => matches!(
            tool_name,
            "workspace_list"
                | "workspace_read"
                | "workspace_patch"
                | "workspace_write"
                | "exec_build"
                | "exec_test"
                | "run_binary"
                | "record_test"
                | "facts_read"
                | "snapshot_ir"
                | "snapshot_ir_delta"
                | "list_memory_guards"
                | "terminal"
                | "terminal_input"
                | "sweep"
        ),
        AgentRole::Verifier => matches!(
            tool_name,
            "workspace_list"
                | "workspace_read"
                | "exec_build"
                | "exec_test"
                | "run_binary"
                | "record_test"
                | "facts_read"
                | "snapshot_ir"
                | "snapshot_ir_delta"
                | "list_memory_guards"
                | "terminal"
                | "terminal_input"
                | "sweep"
        ),
    }
}

/// OpenAI-format tool definitions for Coordinator-only multi-agent orchestration.
pub fn orchestration_tool_defs() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "spawn_agent",
                "description": "Delegate a sub-task to a specialist worker agent. By default the call blocks until the worker finishes and returns its report; several spawn_agent calls in one reply run in parallel. Set `background: true` to keep working while it runs: its report is then delivered to you automatically when it finishes (no polling needed). Workers run until they answer; there is no round budget to set. Delegate only independent or context-heavy work, and do not repeat a worker's work yourself while it runs. Roles: `debugger` (exclusive Single-Debugger Lease holder; at most one may run at a time), `researcher` (read-only static/IR/web/GitHub explorer, parallelizable), `editor` (single-writer workspace edits + build/test, no debugger), `verifier` (read-only build/test runner, no debugger). Workers cannot spawn sub-agents or call `project`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "role": {
                            "type": "string",
                            "enum": ["debugger", "researcher", "editor", "verifier"],
                            "description": "Specialist role for the worker."
                        },
                        "task": {
                            "type": "string",
                            "description": "Concrete, bounded instruction for the worker."
                        },
                        "hold_debugger_lease": {
                            "type": "boolean",
                            "description": "Required/default true for role=debugger; rejected for all other roles. Transfers the exclusive debugger lease to this worker until it finishes or hands it back."
                        },
                        "background": {
                            "type": "boolean",
                            "description": "Run without blocking (default false). The report is delivered to you automatically when the worker finishes."
                        },
                        "model_tier": {
                            "type": "string",
                            "enum": ["primary", "fast"],
                            "description": "Optional model tier (default: fast for researcher/verifier, primary for debugger/editor)."
                        }
                    },
                    "required": ["role", "task"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "wait_agents",
                "description": "Wait for background worker agents to finish and return their reports (summary, touched files, evidence node ids, debugger lease holder). Without timeout_secs it waits until they finish. If timeout_secs passes first, the worker keeps running and is reported as `running`; waiting never cancels a worker.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "agent_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Worker agent_ids returned by spawn_agent."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Optional: stop waiting after this many seconds. The worker is not cancelled."
                        }
                    },
                    "required": ["agent_ids"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "cancel_agent",
                "description": "Cancel a running worker agent and reclaim any workspace or debugger lease it holds. Its partial findings are still returned.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "agent_id": { "type": "string" },
                        "reason": { "type": "string" }
                    },
                    "required": ["agent_id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "handoff_debugger_lease",
                "description": "Explicitly transfer the exclusive Single-Debugger Lease between `primary` (Coordinator) and a `debugger` worker when no debugger op is in flight.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "to_agent_id": {
                            "type": "string",
                            "description": "Target agent id (`primary` or an existing `debugger-*` agent)."
                        }
                    },
                    "required": ["to_agent_id"]
                }
            }
        }),
    ]
}

/// Filter OpenAI tool definitions for a specific role, debugger lease, and workspace write lock.
pub fn filter_tools_for_role(
    openai_tools: &[Value],
    role: AgentRole,
    holds_debugger_lease: bool,
    can_write_workspace: bool,
    multiagent_enabled: bool,
) -> Vec<Value> {
    let mut out: Vec<Value> = openai_tools
        .iter()
        .filter(|entry| {
            let name = entry
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            tool_allowed_for_role(
                name,
                role,
                holds_debugger_lease,
                can_write_workspace,
                multiagent_enabled,
            )
        })
        .cloned()
        .collect();
    if role == AgentRole::Coordinator && multiagent_enabled {
        let mut seen: std::collections::HashSet<String> = out
            .iter()
            .filter_map(|e| e.pointer("/function/name").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        for def in orchestration_tool_defs() {
            if let Some(name) = def.pointer("/function/name").and_then(Value::as_str) {
                if seen.insert(name.to_string()) {
                    out.push(def);
                }
            }
        }
    }
    out
}

pub fn multiagent_enabled() -> bool {
    match std::env::var("PETARD_MULTIAGENT") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

pub const COORDINATOR_PROMPT_SECTION: &str = "\n\n--- Multi-Agent Coordinator ---\n\
You are the Coordinator (`primary`) for this chat thread. For simple tasks you may work directly, \
and for multi-part investigations you may delegate bounded sub-tasks via `spawn_agent` / `wait_agents` / `cancel_agent`.\n\
Hard rules:\n\
- Single-Debugger Lease: ONLY ONE agent at a time may use live debugger tools (`launch`, `attach`, `continue`, `step`, `set_breakpoint`, `read_memory`, `write_memory`, `get_regs`, `set_regs`, `maps`, `evaluate`, etc.).\n\
- Never spawn more than one `debugger` worker concurrently. While a `debugger` worker holds the lease, debugger tools are removed from your toolset until it finishes or hands the lease back.\n\
- Use `researcher` workers in parallel for read-only code/IR/GitHub/web exploration, and `verifier` for build/test runs.\n\
- Only one `editor` worker may write workspace files at a time.\n\
- Only you (the Coordinator) may call `project` after aggregating worker results and evidence.\n";

pub fn worker_system_prompt(
    role: AgentRole,
    agent_id: &str,
    holds_debugger_lease: bool,
    workspace_hint: &str,
    constraints_prompt: &str,
) -> String {
    let role_guidance = role.guidance();
    let mut prompt = format!(
        "You are Petard worker `{agent_id}` (role: `{}`).\n{role_guidance}\n\
         Debugger lease held: {holds_debugger_lease}.\n\
         Workspace: {workspace_hint}\n\
         Keep tool calls tight and return a concise structured summary when finished.",
        role.as_str()
    );
    if !constraints_prompt.trim().is_empty() {
        prompt.push_str("\n\nActive constraints and memory guards (must be respected):\n");
        prompt.push_str(constraints_prompt.trim());
    }
    prompt
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseSyncOutcome {
    Synced,
    Unreachable,
    Rejected(u16, String),
}

fn parse_http_status_and_body(raw: &[u8]) -> (Option<u16>, String) {
    let text = String::from_utf8_lossy(raw);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.trim().to_string())
        .unwrap_or_default();
    (status, body)
}

/// Synchronizes the exclusive debugger lease with `petard-control` `POST /api/debug/lease`,
/// returning the parsed HTTP outcome so callers can roll back host state on `409 Conflict`.
pub async fn sync_control_lease(
    surface_url: &str,
    host_token: Option<&str>,
    body: Value,
) -> LeaseSyncOutcome {
    let trimmed = surface_url.trim();
    if trimmed.is_empty() {
        return LeaseSyncOutcome::Unreachable;
    }
    let addr = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed)
        .split('/')
        .next()
        .unwrap_or("");
    if addr.is_empty() {
        return LeaseSyncOutcome::Unreachable;
    }
    let payload = body.to_string();
    let mut req = format!(
        "POST /api/debug/lease HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(tok) = host_token.map(str::trim).filter(|s| !s.is_empty()) {
        req.push_str(&format!("X-Petard-Host-Token: {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);

    let fut = async {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        while buf.len() < 8192 {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(raw)) => match parse_http_status_and_body(&raw) {
            (Some(code), _) if (200..300).contains(&code) => LeaseSyncOutcome::Synced,
            (Some(code), body) => LeaseSyncOutcome::Rejected(code, body),
            (None, body) => LeaseSyncOutcome::Rejected(502, body),
        },
        _ => LeaseSyncOutcome::Unreachable,
    }
}

/// Spawns a bounded background worker task that runs its own model+MCP tool loop under
/// `agent_id` and updates `HostState.multiagent` on progress and completion.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_worker_task(
    control: String,
    surface_url: String,
    host_token: Option<String>,
    state: Arc<Mutex<HostState>>,
    parent_cancel: Arc<AtomicBool>,
    worker_cancel: Arc<AtomicBool>,
    model_cfg: ModelConfig,
    all_openai_tools: Vec<Value>,
    agent_id: String,
    role: AgentRole,
    task: String,
    holds_debugger_lease: bool,
    max_rounds: u32,
    workspace_hint: String,
    constraints_prompt: String,
) -> JoinHandle<WorkerReport> {
    // The worker takes its own script queue when a test loaded one for it (#983).
    let model_cfg = model_cfg.for_script_agent(&agent_id);
    tokio::spawn(async move {
        let started_ms = now_ms();
        let chat_msg = {
            let mut st = state.lock().await;
            crate::worker_chat::begin(&mut st, &agent_id, role.as_str(), &task, &model_cfg.model)
        };
        let report = run_worker_turn(
            &control,
            &state,
            chat_msg,
            &parent_cancel,
            &worker_cancel,
            &model_cfg,
            &all_openai_tools,
            &agent_id,
            role,
            &task,
            holds_debugger_lease,
            max_rounds,
            &workspace_hint,
            &constraints_prompt,
        )
        .await;

        let status = match report.status.as_str() {
            "completed" => AgentRunStatus::Completed,
            "cancelled" => AgentRunStatus::Cancelled,
            _ => AgentRunStatus::Failed,
        };
        let (handed_back, coord_id, turn_id) = {
            let mut st = state.lock().await;
            let mut reg = st.multiagent.lock().unwrap_or_else(|e| e.into_inner());
            let coord = reg.coordinator_id().to_string();
            let had_lease = reg.holds_debugger_lease(&agent_id);
            reg.finish_worker(
                &agent_id,
                status,
                if report.summary.is_empty() {
                    None
                } else {
                    Some(report.summary.clone())
                },
                report.error.clone(),
                report.rounds_used,
                report.touched_files.clone(),
                report.evidence_node_ids.clone(),
            );
            reg.set_outcome(
                &agent_id,
                &report.stop_reason,
                report.partial,
                report.prompt_tokens,
            );
            if had_lease {
                let _ = reg.release_debugger_to(&agent_id, Some(&coord));
            }
            drop(reg);
            crate::worker_chat::finish(
                &mut st,
                &agent_id,
                chat_msg,
                &report.status,
                &report.summary,
                report.error.as_deref(),
                report.rounds_used,
                started_ms,
            );
            crate::publish_run(&mut st, None);
            (had_lease, coord, st.run.turn_id.clone())
        };
        if handed_back {
            let _ = sync_control_lease(
                &surface_url,
                host_token.as_deref(),
                json!({
                    "action": "handoff",
                    "from_agent_id": agent_id,
                    "to_agent_id": coord_id,
                    "turn_id": turn_id,
                }),
            )
            .await;
        }
        report
    })
}

async fn cancellable_worker<T, F>(
    parent_cancel: &AtomicBool,
    worker_cancel: &AtomicBool,
    fut: F,
) -> anyhow::Result<T>
where
    F: std::future::Future<Output = anyhow::Result<T>>,
{
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    loop {
        tokio::select! {
            res = &mut fut => return res,
            _ = tick.tick() => {
                if parent_cancel.load(Ordering::SeqCst) || worker_cancel.load(Ordering::SeqCst) {
                    return Err(anyhow::anyhow!("cancelled"));
                }
            }
        }
    }
}

/// Why a worker stopped. Every exit goes through [`finalize_worker`], so each one still
/// yields a report.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkerExit {
    /// The worker replied without tool calls: its answer is the report.
    Answered(String),
    /// The coordinator cancelled it (`cancel_agent`).
    Cancelled,
    /// The user stopped the turn.
    UserStop,
    /// The stall detector stopped it after a warning.
    Stalled(String),
    /// The runaway round ceiling was reached.
    RoundCeiling(u32),
    /// One call's context reached the input-token ceiling.
    TokenCeiling(u64),
    /// A model or transport error ended the run.
    Failed(String),
}

impl WorkerExit {
    fn stop_reason(&self) -> &'static str {
        match self {
            WorkerExit::Answered(_) => "answered",
            WorkerExit::Cancelled => "cancelled",
            WorkerExit::UserStop => "user_stop",
            WorkerExit::Stalled(_) => "stalled",
            WorkerExit::RoundCeiling(_) => "round_ceiling",
            WorkerExit::TokenCeiling(_) => "token_ceiling",
            WorkerExit::Failed(_) => "error",
        }
    }

    /// One line for the report: why the worker stopped.
    fn headline(&self) -> String {
        match self {
            WorkerExit::Answered(_) => "Finished.".into(),
            WorkerExit::Cancelled => "Stopped: cancelled by the coordinator.".into(),
            WorkerExit::UserStop => "Stopped: the user stopped the turn.".into(),
            WorkerExit::Stalled(why) => format!("Stopped: no progress ({why})."),
            WorkerExit::RoundCeiling(n) => {
                format!("Stopped: reached the {n}-round safety ceiling.")
            }
            WorkerExit::TokenCeiling(n) => {
                format!("Stopped: its context reached the {n}-token safety ceiling.")
            }
            WorkerExit::Failed(e) => format!("Stopped: {e}"),
        }
    }

    /// Exits after which one more text-only model call can still recover the findings.
    fn wants_wrap_up_call(&self) -> bool {
        matches!(
            self,
            WorkerExit::Stalled(_) | WorkerExit::RoundCeiling(_) | WorkerExit::TokenCeiling(_)
        )
    }
}

/// What a worker did so far, kept so that any exit can still report it.
#[derive(Debug, Default)]
struct WorkerProgress {
    messages: Vec<ChatMsg>,
    rounds_used: u32,
    /// Input tokens over all calls (reported).
    prompt_tokens: u64,
    /// Input tokens of the latest call: the size of the context (capped).
    last_prompt_tokens: u64,
    touched_files: Vec<String>,
    evidence_node_ids: Vec<String>,
    /// One line per tool call: `name target -> ok|error`.
    activity: Vec<String>,
    /// The last non-empty text the worker wrote next to its tool calls.
    last_note: Option<String>,
}

/// The part of a tool call's arguments worth showing in a one-line activity entry.
fn activity_target(args: &Value) -> String {
    for key in [
        "path", "command", "cmd", "query", "url", "repo", "binary", "pattern", "expr",
    ] {
        if let Some(v) = args.get(key).and_then(Value::as_str) {
            let mut s: String = v.chars().take(100).collect();
            if v.chars().count() > 100 {
                s.push('…');
            }
            if let (Some(a), Some(b)) = (
                args.get("start_line").and_then(Value::as_u64),
                args.get("end_line").and_then(Value::as_u64),
            ) {
                s.push_str(&format!(":{a}-{b}"));
            }
            return s;
        }
    }
    let raw = args.to_string();
    if raw == "{}" || raw == "null" {
        return String::new();
    }
    let mut s: String = raw.chars().take(80).collect();
    if raw.chars().count() > 80 {
        s.push('…');
    }
    s
}

/// A report built from the transcript alone, for exits where no model call is possible.
fn local_report(exit: &WorkerExit, p: &WorkerProgress) -> String {
    const SHOWN: usize = 25;
    let mut out = exit.headline();
    if let Some(note) = p.last_note.as_deref() {
        out.push_str("\n\nLast notes from the worker:\n");
        out.push_str(note.trim());
    }
    if p.activity.is_empty() {
        out.push_str("\n\nIt made no tool calls.");
    } else {
        let skip = p.activity.len().saturating_sub(SHOWN);
        out.push_str(&format!(
            "\n\nWhat it did ({} tool call(s){}):",
            p.activity.len(),
            if skip > 0 {
                format!(", last {SHOWN} shown")
            } else {
                String::new()
            }
        ));
        for line in &p.activity[skip..] {
            out.push_str("\n- ");
            out.push_str(line);
        }
    }
    if !p.touched_files.is_empty() {
        out.push_str(&format!(
            "\n\nFiles written: {}",
            p.touched_files.join(", ")
        ));
    }
    out
}

fn wrap_up_prompt(exit: &WorkerExit) -> String {
    format!(
        "{} You cannot call any more tools. Reply now with your structured findings so far: \
         what you established (with exact file:line citations and evidence), what you suspect \
         but did not verify, and the next steps you would take.",
        exit.headline()
    )
}

/// The runaway ceiling on worker rounds. Workers normally stop by answering; this only ends
/// a loop that never does. `PETARD_WORKER_MAX_ROUNDS` overrides it.
pub fn worker_max_rounds() -> u32 {
    std::env::var("PETARD_WORKER_MAX_ROUNDS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_WORKER_MAX_ROUNDS)
}

/// The ceiling on one worker call's input tokens. `PETARD_WORKER_MAX_CONTEXT_TOKENS`
/// overrides it.
pub fn worker_max_context_tokens() -> u64 {
    std::env::var("PETARD_WORKER_MAX_CONTEXT_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_WORKER_MAX_CONTEXT_TOKENS)
}

/// Tools that change the debug target or the workspace. After one of them, earlier reads
/// can return something new, so the stall detector starts over.
fn changes_state(tool: &str) -> bool {
    matches!(
        tool,
        "launch"
            | "attach"
            | "stop"
            | "detach"
            | "reset"
            | "continue"
            | "step"
            | "step_over"
            | "step_out"
            | "run_to"
            | "select_target"
            | "select_thread"
            | "set_breakpoint"
            | "remove_breakpoint"
            | "write_memory"
            | "set_regs"
            | "force_return"
            | "signal_policy"
            | "send_signal"
            | "write_stdin"
            | "sandbox_audit"
            | "restore_snapshot"
            | "workspace_write"
            | "workspace_patch"
            | "exec_build"
            | "exec_test"
            | "run_binary"
            | "project"
    )
}

/// A hash of a tool result for the stall detector, ignoring fields that change on every
/// call (timings, timestamps, sequence numbers), so only a real change in content counts.
pub fn result_fingerprint(result: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    fn volatile(key: &str) -> bool {
        key.ends_with("_ms")
            || key.ends_with("_ns")
            || key.ends_with("_at")
            || matches!(
                key,
                "ts" | "timestamp" | "time" | "elapsed" | "duration" | "took" | "seq" | "epoch"
            )
    }
    fn strip(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, _)| !volatile(k))
                    .map(|(k, v)| (k.clone(), strip(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(strip).collect()),
            other => other.clone(),
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    strip(result).to_string().hash(&mut h);
    h.finish()
}

/// What the stall detector concluded about one round of tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallVerdict {
    Progress,
    /// First stall: tell the model to change approach or report.
    Warn(String),
    /// Stalled again after the warning: stop.
    Stalled(String),
}

/// Spots an agent that keeps calling tools without learning anything new: the same calls
/// round after round, or many rounds of calls it has already made. Progress is measured,
/// not rounds counted.
#[derive(Debug, Default)]
pub struct StallDetector {
    seen: std::collections::HashSet<String>,
    last_round: Option<Vec<String>>,
    identical_streak: u32,
    stale_streak: u32,
    warned: bool,
}

impl StallDetector {
    /// Rounds in a row with exactly the same calls.
    pub const IDENTICAL_ROUNDS: u32 = 3;
    /// Rounds in a row whose calls were all made before.
    pub const STALE_ROUNDS: u32 = 6;

    fn signature(name: &str, args: &Value, result: u64) -> String {
        format!("{name} {args} #{result:016x}")
    }

    /// Feeds one round's tool calls: (name, args, [`result_fingerprint`] of the result).
    /// A call that returns something new is progress even when its arguments repeat, so
    /// re-running a build or a log command after a change is never a stall.
    pub fn observe<'a>(
        &mut self,
        calls: impl IntoIterator<Item = (&'a str, &'a Value, u64)>,
    ) -> StallVerdict {
        let mut round: Vec<String> = calls
            .into_iter()
            .map(|(n, a, r)| Self::signature(n, a, r))
            .collect();
        if round.is_empty() {
            return StallVerdict::Progress;
        }
        round.sort();
        // Stepping, continuing, writing memory or files, building: the target or workspace
        // changed, so repeating an earlier read is new information again.
        if round
            .iter()
            .any(|sig| changes_state(sig.split(' ').next().unwrap_or("")))
        {
            self.seen.clear();
            self.seen.extend(round.iter().cloned());
            self.last_round = Some(round);
            self.identical_streak = 0;
            self.stale_streak = 0;
            return StallVerdict::Progress;
        }
        let identical = self.last_round.as_ref() == Some(&round);
        self.identical_streak = if identical {
            self.identical_streak + 1
        } else {
            1
        };
        let mut new = false;
        for sig in &round {
            new |= self.seen.insert(sig.clone());
        }
        self.stale_streak = if new { 0 } else { self.stale_streak + 1 };
        self.last_round = Some(round);

        let why = if self.identical_streak >= Self::IDENTICAL_ROUNDS {
            format!(
                "the same tool calls {} rounds in a row",
                self.identical_streak
            )
        } else if self.stale_streak >= Self::STALE_ROUNDS {
            format!(
                "{} rounds in a row repeating calls it had already made",
                self.stale_streak
            )
        } else {
            return StallVerdict::Progress;
        };
        self.identical_streak = 0;
        self.stale_streak = 0;
        if self.warned {
            StallVerdict::Stalled(why)
        } else {
            self.warned = true;
            StallVerdict::Warn(format!(
                "You are not making progress: {why}, with the same results. \
                 Either try a different approach (another file, command or hypothesis), \
                 or stop calling tools and report your findings now."
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_turn(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    // The worker's own chat message (`worker_chat`) its rounds and tool calls go to.
    chat_msg: u64,
    parent_cancel: &Arc<AtomicBool>,
    worker_cancel: &Arc<AtomicBool>,
    model_cfg: &ModelConfig,
    all_openai_tools: &[Value],
    agent_id: &str,
    role: AgentRole,
    task: &str,
    holds_debugger_lease: bool,
    max_rounds: u32,
    workspace_hint: &str,
    constraints_prompt: &str,
) -> WorkerReport {
    let sys = worker_system_prompt(
        role,
        agent_id,
        holds_debugger_lease,
        workspace_hint,
        constraints_prompt,
    );
    let mut progress = WorkerProgress {
        messages: vec![ChatMsg::system(sys), ChatMsg::user(task.to_string())],
        ..WorkerProgress::default()
    };
    let exit = drive_worker(
        control,
        state,
        chat_msg,
        parent_cancel,
        worker_cancel,
        model_cfg,
        all_openai_tools,
        agent_id,
        role,
        max_rounds,
        &mut progress,
    )
    .await;
    finalize_worker(
        state,
        chat_msg,
        parent_cancel,
        worker_cancel,
        model_cfg,
        all_openai_tools,
        agent_id,
        role,
        exit,
        progress,
    )
    .await
}

/// Turns any worker exit into a report. Nothing the worker learned is thrown away: an
/// answer is the report; a stall or ceiling gets one text-only call to write up findings;
/// cancels, stops and errors get a report rebuilt from the transcript.
#[allow(clippy::too_many_arguments)]
async fn finalize_worker(
    state: &Arc<Mutex<HostState>>,
    chat_msg: u64,
    parent_cancel: &Arc<AtomicBool>,
    worker_cancel: &Arc<AtomicBool>,
    model_cfg: &ModelConfig,
    all_openai_tools: &[Value],
    agent_id: &str,
    role: AgentRole,
    exit: WorkerExit,
    mut p: WorkerProgress,
) -> WorkerReport {
    let mut report = WorkerReport {
        agent_id: agent_id.to_string(),
        role: role.as_str().to_string(),
        status: "completed".into(),
        summary: String::new(),
        error: None,
        rounds_used: p.rounds_used,
        prompt_tokens: p.prompt_tokens,
        stop_reason: exit.stop_reason().to_string(),
        partial: true,
        touched_files: std::mem::take(&mut p.touched_files),
        evidence_node_ids: std::mem::take(&mut p.evidence_node_ids),
    };
    if let WorkerExit::Answered(text) = &exit {
        report.summary = text.clone();
        report.partial = false;
        return report;
    }

    let mut written: Option<String> = None;
    let cancelled = || parent_cancel.load(Ordering::SeqCst) || worker_cancel.load(Ordering::SeqCst);
    if exit.wants_wrap_up_call() && !cancelled() {
        p.messages.push(ChatMsg::user(wrap_up_prompt(&exit)));
        let tools = filter_tools_for_role(all_openai_tools, role, false, false, false);
        let started = std::time::Instant::now();
        if let Ok(outcome) = cancellable_worker(
            parent_cancel,
            worker_cancel,
            provider::chat_completions_text_only(model_cfg, &p.messages, &tools),
        )
        .await
        {
            {
                let mut st = state.lock().await;
                crate::worker_chat::round(
                    &mut st,
                    agent_id,
                    chat_msg,
                    p.rounds_used,
                    &outcome,
                    false,
                    started.elapsed().as_millis() as u64,
                );
            }
            written = outcome
                .message
                .content
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty());
        }
    }

    report.summary = match written {
        Some(text) => format!(
            "{text}\n\n_{} These findings may be incomplete; the worker can be resumed._",
            exit.headline()
        ),
        None => local_report(&exit, &p),
    };
    match &exit {
        WorkerExit::Cancelled | WorkerExit::UserStop => report.status = "cancelled".into(),
        WorkerExit::Failed(e) => {
            report.error = Some(e.clone());
            if p.activity.is_empty() && p.last_note.is_none() {
                report.status = "failed".into();
            }
        }
        _ => {}
    }
    report
}

/// The worker's model/tool loop. Returns why it stopped; `progress` keeps everything it did.
#[allow(clippy::too_many_arguments)]
async fn drive_worker(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    chat_msg: u64,
    parent_cancel: &Arc<AtomicBool>,
    worker_cancel: &Arc<AtomicBool>,
    model_cfg: &ModelConfig,
    all_openai_tools: &[Value],
    agent_id: &str,
    role: AgentRole,
    max_rounds: u32,
    p: &mut WorkerProgress,
) -> WorkerExit {
    let cancel_exit = || {
        if parent_cancel.load(Ordering::SeqCst) {
            Some(WorkerExit::UserStop)
        } else if worker_cancel.load(Ordering::SeqCst) {
            Some(WorkerExit::Cancelled)
        } else {
            None
        }
    };
    let max_context = worker_max_context_tokens();
    let mut stall = StallDetector::default();

    let mut client = match turn::mcp_handshake(control, worker_cancel).await {
        Ok((c, _)) => c,
        Err(e) => {
            return cancel_exit().unwrap_or_else(|| {
                WorkerExit::Failed(format!("could not connect to control MCP: {e:#}"))
            });
        }
    };

    loop {
        if let Some(exit) = cancel_exit() {
            return exit;
        }
        if p.rounds_used >= max_rounds {
            return WorkerExit::RoundCeiling(max_rounds);
        }
        if p.last_prompt_tokens >= max_context {
            return WorkerExit::TokenCeiling(max_context);
        }
        p.rounds_used += 1;
        let rounds_used = p.rounds_used;
        let (cur_lease, can_write) = {
            let mut st = state.lock().await;
            let flags = if let Ok(mut reg) = st.multiagent.lock() {
                reg.update_worker_progress(agent_id, rounds_used, None);
                (
                    reg.holds_debugger_lease(agent_id),
                    reg.can_write_workspace(agent_id).is_ok(),
                )
            } else {
                (false, false)
            };
            crate::publish_run(&mut st, None);
            flags
        };
        let worker_tools =
            filter_tools_for_role(all_openai_tools, role, cur_lease, can_write, false);
        if let Some(note) = budget_warning(rounds_used, max_rounds) {
            p.messages.push(ChatMsg::user(note));
        }

        let round_started = std::time::Instant::now();
        let outcome = match cancellable_worker(
            parent_cancel,
            worker_cancel,
            provider::chat_completions(model_cfg, &p.messages, &worker_tools),
        )
        .await
        {
            Ok(o) => o,
            Err(e) => {
                return cancel_exit()
                    .unwrap_or_else(|| WorkerExit::Failed(format!("model call failed: {e:#}")));
            }
        };
        if let Some(u) = outcome.usage.as_ref() {
            p.last_prompt_tokens = u64::from(u.prompt_tokens);
            p.prompt_tokens = p.prompt_tokens.saturating_add(p.last_prompt_tokens);
        }

        let tool_calls = provider::extract_tool_calls(&outcome.message);
        {
            let mut st = state.lock().await;
            crate::worker_chat::round(
                &mut st,
                agent_id,
                chat_msg,
                rounds_used,
                &outcome,
                !tool_calls.is_empty(),
                round_started.elapsed().as_millis() as u64,
            );
        }
        let text = outcome
            .message
            .content
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if tool_calls.is_empty() {
            return WorkerExit::Answered(text.unwrap_or_else(|| "Completed.".into()));
        }
        if text.is_some() {
            p.last_note = text;
        }
        p.messages.push(outcome.message);
        let mut observed: Vec<(String, Value, u64)> = Vec::with_capacity(tool_calls.len());

        for (call_id, name, args, _extra) in tool_calls {
            if let Some(exit) = cancel_exit() {
                return exit;
            }
            let step_id = if call_id.is_empty() {
                format!("wcall_{rounds_used}_{name}")
            } else {
                call_id.clone()
            };
            let step_started = std::time::Instant::now();
            {
                let mut st = state.lock().await;
                if let Ok(mut reg) = st.multiagent.lock() {
                    reg.update_worker_progress(agent_id, rounds_used, Some(name.clone()));
                }
                crate::worker_chat::step_start(
                    &mut st,
                    agent_id,
                    chat_msg,
                    rounds_used,
                    &step_id,
                    &name,
                    &args,
                );
                crate::publish_run(&mut st, None);
            }

            let (cur_lease, can_write) = state
                .lock()
                .await
                .multiagent
                .lock()
                .map(|r| {
                    (
                        r.holds_debugger_lease(agent_id),
                        r.can_write_workspace(agent_id).is_ok(),
                    )
                })
                .unwrap_or((false, false));

            let result = if !tool_allowed_for_role(&name, role, cur_lease, can_write, false) {
                json!({
                    "ok": false,
                    "error": if is_debugger_tool(&name) {
                        "debugger_lease_denied"
                    } else if matches!(name.as_str(), "workspace_write" | "workspace_patch") {
                        "workspace_write_locked"
                    } else {
                        "tool_not_allowed_for_role"
                    },
                    "tool": name,
                    "role": role.as_str(),
                })
            } else {
                match turn::gate_for_worker(
                    state,
                    worker_cancel,
                    parent_cancel,
                    agent_id,
                    &name,
                    &args,
                    &mut client,
                )
                .await
                {
                    Err(e) => {
                        if let Some(exit) = cancel_exit() {
                            return exit;
                        }
                        json!({ "ok": false, "error": format!("gate error: {e:#}") })
                    }
                    Ok(turn::WorkerGate::Skip) => json!({
                        "ok": false,
                        "rejected": true,
                        "error": "rejected_by_human",
                        "tool": name,
                    }),
                    Ok(turn::WorkerGate::Denied(note)) => {
                        let mut out = turn::denied_result(&name, &note);
                        // `step_end` shows it as skipped, like other refusals.
                        out["rejected"] = json!(true);
                        out
                    }
                    Ok(turn::WorkerGate::Run) => {
                        let out = if provider::is_host_local_tool(&name) {
                            turn::run_host_local_tool_for_worker(state, agent_id, &name, &args)
                                .await
                        } else {
                            let meta =
                                turn::mcp_call_meta_for_agent(state, &call_id, agent_id).await;
                            match client.tool_with_meta(&name, args.clone(), meta).await {
                                Ok(v) => v,
                                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
                            }
                        };
                        let _ = turn::gate_post_for_worker(
                            state,
                            worker_cancel,
                            parent_cancel,
                            agent_id,
                            &name,
                        )
                        .await;
                        out
                    }
                }
            };

            let ok = result.get("ok").and_then(Value::as_bool) != Some(false);
            observed.push((name.clone(), args.clone(), result_fingerprint(&result)));
            let target = activity_target(&args);
            p.activity.push(format!(
                "{name}{}{} -> {}",
                if target.is_empty() { "" } else { " " },
                target,
                if ok { "ok" } else { "error" }
            ));
            // Only a write that reports success counts as a file written.
            if matches!(name.as_str(), "workspace_write" | "workspace_patch")
                && result.get("ok").and_then(Value::as_bool) == Some(true)
            {
                if let Some(path) = args.get("path").and_then(Value::as_str) {
                    if !p.touched_files.iter().any(|x| x == path) {
                        p.touched_files.push(path.to_string());
                    }
                }
            }
            if let Some(node_id) = result
                .get("node_id")
                .or_else(|| result.pointer("/structuredContent/node_id"))
                .and_then(Value::as_str)
            {
                if !p.evidence_node_ids.iter().any(|x| x == node_id) {
                    p.evidence_node_ids.push(node_id.to_string());
                }
            }
            {
                let mut st = state.lock().await;
                crate::worker_chat::step_end(
                    &mut st,
                    agent_id,
                    chat_msg,
                    &step_id,
                    &result,
                    step_started.elapsed().as_millis() as u64,
                );
            }
            let content = provider::truncate_tool_result(&name, &result, 6000);
            let id = if call_id.is_empty() {
                format!("wcall_{rounds_used}")
            } else {
                call_id
            };
            p.messages.push(ChatMsg::tool_result(id, content));
        }

        match stall.observe(observed.iter().map(|(n, a, r)| (n.as_str(), a, *r))) {
            StallVerdict::Progress => {}
            StallVerdict::Warn(note) => p.messages.push(ChatMsg::user(note)),
            StallVerdict::Stalled(why) => return WorkerExit::Stalled(why),
        }
    }
}

/// A note for the worker when the round ceiling is near, so it reports in time instead of
/// being cut off. Sent once, `WORKER_WRAP_UP_ROUNDS` rounds before the ceiling.
fn budget_warning(round: u32, max_rounds: u32) -> Option<String> {
    if max_rounds <= WORKER_WRAP_UP_ROUNDS || round != max_rounds - WORKER_WRAP_UP_ROUNDS + 1 {
        return None;
    }
    Some(format!(
        "Safety ceiling: this is round {round} of at most {max_rounds}, so you have {WORKER_WRAP_UP_ROUNDS} rounds left including this one. \
         Finish only the most important remaining check, then reply without tool calls with your structured findings \
         (exact file:line citations, evidence, and what is still unverified)."
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tools() -> Vec<Value> {
        let names = [
            "launch",
            "attach",
            "continue",
            "write_memory",
            "read_memory",
            "get_regs",
            "workspace_read",
            "workspace_write",
            "workspace_patch",
            "exec_build",
            "exec_test",
            "run_binary",
            "snapshot_ir",
            "list_memory_guards",
            "record_trace",
            "project",
            "github_read",
            "web_fetch",
        ];
        names
            .iter()
            .map(|n| json!({ "type": "function", "function": { "name": n } }))
            .collect()
    }

    fn tool_names(list: &[Value]) -> Vec<String> {
        list.iter()
            .filter_map(|v| v.pointer("/function/name").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn workers_have_no_round_budget_only_a_high_ceiling() {
        const { assert!(DEFAULT_WORKER_MAX_ROUNDS >= 200) };
        const { assert!(DEFAULT_WORKER_MAX_CONTEXT_TOKENS >= 200_000) };
        let defs = orchestration_tool_defs();
        let def = |name: &str| {
            defs.iter()
                .find(|t| t.pointer("/function/name") == Some(&json!(name)))
                .cloned()
                .unwrap()
        };
        let spawn = def("spawn_agent");
        let props = spawn.pointer("/function/parameters/properties").unwrap();
        assert!(props.get("max_rounds").is_none(), "no round budget to set");
        assert_eq!(props.pointer("/background/type"), Some(&json!("boolean")));
        let desc = spawn["function"]["description"].as_str().unwrap();
        assert!(desc.contains("blocks until the worker finishes"), "{desc}");
        let wait = def("wait_agents");
        let desc = wait["function"]["description"].as_str().unwrap();
        assert!(desc.contains("never cancels"), "{desc}");
        assert!(wait
            .pointer("/function/parameters/properties/timeout_secs/maximum")
            .is_none());
    }

    #[test]
    fn budget_warning_fires_once_before_the_ceiling() {
        let warned: Vec<u32> = (1..=20)
            .filter(|r| budget_warning(*r, 20).is_some())
            .collect();
        assert_eq!(warned, vec![18]);
        let note = budget_warning(18, 20).unwrap();
        assert!(note.contains("round 18 of at most 20") && note.contains("3 rounds left"));
        assert!(!note.contains("  "), "no stray indentation: {note}");
        assert!((1..=3).all(|r| budget_warning(r, 3).is_none()));
    }

    #[test]
    fn stall_detector_warns_then_stops_on_identical_rounds() {
        let mut d = StallDetector::default();
        let args = json!({ "path": "util/netevent.c" });
        let round = || vec![("workspace_read", &args, 7)];
        assert_eq!(d.observe(round()), StallVerdict::Progress);
        assert_eq!(d.observe(round()), StallVerdict::Progress);
        let StallVerdict::Warn(note) = d.observe(round()) else {
            panic!("third identical round should warn");
        };
        assert!(
            note.contains("3 rounds in a row") && note.contains("report"),
            "{note}"
        );
        assert_eq!(d.observe(round()), StallVerdict::Progress);
        assert_eq!(d.observe(round()), StallVerdict::Progress);
        assert!(matches!(d.observe(round()), StallVerdict::Stalled(_)));
    }

    #[test]
    fn stall_detector_counts_repeated_calls_not_rounds() {
        // A long run that keeps reading new places is progress, however many rounds.
        let mut d = StallDetector::default();
        for i in 0..300 {
            let args = json!({ "path": format!("f{i}.c") });
            assert_eq!(
                d.observe(vec![("workspace_read", &args, 7)]),
                StallVerdict::Progress
            );
        }
        // Cycling through calls it has already made, in different orders, is not.
        let a = json!({ "path": "f1.c" });
        let b = json!({ "path": "f2.c" });
        let mut verdicts = Vec::new();
        for i in 0..6 {
            let round = if i % 2 == 0 {
                vec![("workspace_read", &a, 7)]
            } else {
                vec![("workspace_read", &b, 7)]
            };
            verdicts.push(d.observe(round));
        }
        assert!(
            matches!(verdicts.last(), Some(StallVerdict::Warn(_))),
            "{verdicts:?}"
        );
        // A round with no tool calls never counts.
        assert_eq!(d.observe(Vec::new()), StallVerdict::Progress);
    }

    #[test]
    fn stepping_through_code_is_never_a_stall() {
        let mut d = StallDetector::default();
        let none = json!({});
        let regs = json!({ "thread": 1 });
        for _ in 0..50 {
            assert_eq!(d.observe(vec![("step", &none, 1)]), StallVerdict::Progress);
            assert_eq!(
                d.observe(vec![("get_regs", &regs, 2)]),
                StallVerdict::Progress
            );
        }
        // Without a state change in between, the same read is a repeat.
        assert_eq!(
            d.observe(vec![("get_regs", &regs, 2)]),
            StallVerdict::Progress
        );
        assert!(matches!(
            d.observe(vec![("get_regs", &regs, 2)]),
            StallVerdict::Warn(_)
        ));
    }

    #[test]
    fn a_repeated_call_with_new_output_is_progress() {
        // Re-running the same terminal, sweep or test command is fine while its output
        // changes; only the same call with the same output repeats.
        let mut d = StallDetector::default();
        let args = json!({ "command": "make check" });
        for i in 0..50u64 {
            assert_eq!(
                d.observe(vec![("terminal", &args, i)]),
                StallVerdict::Progress
            );
        }
        assert_eq!(
            d.observe(vec![("terminal", &args, 49)]),
            StallVerdict::Progress
        );
        assert!(matches!(
            d.observe(vec![("terminal", &args, 49)]),
            StallVerdict::Warn(_)
        ));
    }

    #[test]
    fn result_fingerprint_ignores_timings() {
        let a = json!({ "ok": true, "output": "PASS", "elapsed_ms": 12, "meta": { "ts": 1 } });
        let b = json!({ "ok": true, "output": "PASS", "elapsed_ms": 99, "meta": { "ts": 2 } });
        let c = json!({ "ok": true, "output": "FAIL", "elapsed_ms": 12, "meta": { "ts": 1 } });
        assert_eq!(result_fingerprint(&a), result_fingerprint(&b));
        assert_ne!(result_fingerprint(&a), result_fingerprint(&c));
    }

    #[test]
    fn local_report_keeps_what_the_worker_did() {
        let p = WorkerProgress {
            rounds_used: 18,
            last_note: Some("Suspect comm_timer_delete frees a live event.".into()),
            activity: (0..30)
                .map(|i| format!("workspace_read util/netevent.c:{i}-{} -> ok", i + 10))
                .collect(),
            touched_files: vec!["notes.md".into()],
            ..WorkerProgress::default()
        };
        let text = local_report(&WorkerExit::Cancelled, &p);
        assert!(
            text.starts_with("Stopped: cancelled by the coordinator."),
            "{text}"
        );
        assert!(text.contains("Suspect comm_timer_delete"), "{text}");
        assert!(text.contains("30 tool call(s), last 25 shown"), "{text}");
        assert!(text.contains("util/netevent.c:29-39 -> ok"), "{text}");
        assert!(
            !text.contains("util/netevent.c:4-14"),
            "oldest entries are trimmed"
        );
        assert!(text.contains("Files written: notes.md"), "{text}");

        let empty = local_report(&WorkerExit::UserStop, &WorkerProgress::default());
        assert!(empty.contains("the user stopped the turn") && empty.contains("no tool calls"));
    }

    #[test]
    fn exits_map_to_stop_reasons_and_wrap_up_calls() {
        assert_eq!(WorkerExit::Answered("x".into()).stop_reason(), "answered");
        assert_eq!(WorkerExit::RoundCeiling(200).stop_reason(), "round_ceiling");
        assert!(WorkerExit::Stalled("loop".into()).wants_wrap_up_call());
        assert!(WorkerExit::TokenCeiling(3).wants_wrap_up_call());
        // A cancel or stop must not wait on another model call.
        assert!(!WorkerExit::Cancelled.wants_wrap_up_call());
        assert!(!WorkerExit::UserStop.wants_wrap_up_call());
        assert!(!WorkerExit::Failed("boom".into()).wants_wrap_up_call());
        assert_eq!(
            activity_target(&json!({ "path": "a.c", "start_line": 4, "end_line": 9 })),
            "a.c:4-9"
        );
        assert_eq!(activity_target(&json!({})), "");
    }

    /// The names a `pub fn {name}(name: &str) -> bool { matches!(...) }` in `src` lists.
    fn listed_names(src: &str, func: &str) -> std::collections::BTreeSet<String> {
        let start = src
            .find(&format!("pub fn {func}(name: &str) -> bool {{"))
            .unwrap_or_else(|| panic!("no {func}"));
        let body = &src[start..];
        let body = &body[..body.find("\n}").expect("end of the function")];
        body.split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    /// petard-control's `is_debugger_tool`, read from its source: the list the control
    /// side enforces the lease with.
    fn control_debugger_tools() -> std::collections::BTreeSet<String> {
        listed_names(include_str!("../../control/src/mcp.rs"), "is_debugger_tool")
    }

    /// #837: the host's lists drifted from the control's (the pin tools and
    /// `thread_census` were missing). The multi-agent list mirrors the control list
    /// exactly; the provider's only names debugger tools; every debugger tool the host
    /// runs in parallel is one the control side gates too.
    #[test]
    fn host_debugger_tool_lists_match_the_control_list() {
        let control = control_debugger_tools();
        for name in [
            "pin_memory",
            "unpin_memory",
            "list_pins",
            "memory_diff",
            "thread_census",
            "launch",
        ] {
            assert!(
                control.contains(name),
                "control list lacks {name}: {control:?}"
            );
            assert!(is_debugger_tool(name), "multiagent lacks {name}");
            assert!(
                crate::provider::is_debugger_tool(name),
                "provider lacks {name}"
            );
        }
        let host = listed_names(include_str!("multiagent.rs"), "is_debugger_tool");
        assert_eq!(
            host, control,
            "multiagent is_debugger_tool mirrors control's"
        );
        for name in &control {
            assert!(is_debugger_tool(name), "multiagent lacks {name}");
        }
        let provider = listed_names(include_str!("provider.rs"), "is_debugger_tool");
        let extra: Vec<&String> = provider.difference(&control).collect();
        assert!(
            extra.is_empty(),
            "provider names non-debugger tools: {extra:?}"
        );
        for name in ["list_pins", "memory_diff", "thread_census"] {
            assert!(crate::provider::is_parallel_safe_tool(name), "{name}");
        }
        for name in ["pin_memory", "unpin_memory", "write_memory", "continue"] {
            assert!(!crate::provider::is_parallel_safe_tool(name), "{name}");
        }
    }

    #[test]
    fn non_debugger_roles_never_receive_debugger_or_orchestration_or_project_tools() {
        let tools = sample_tools();
        for role in [
            AgentRole::Researcher,
            AgentRole::Editor,
            AgentRole::Verifier,
        ] {
            // Even if someone erroneously passes holds_debugger_lease=true, non-debugger roles
            // cannot hold debugger tools.
            let filtered =
                filter_tools_for_role(&tools, role, true, role == AgentRole::Editor, true);
            let names = tool_names(&filtered);
            assert!(
                names.iter().all(|n| !is_debugger_tool(n)),
                "{role:?} received debugger tool: {names:?}"
            );
            assert!(
                names.iter().all(|n| !is_orchestration_tool(n)),
                "{role:?} received orchestration tool: {names:?}"
            );
            assert!(
                !names.iter().any(|n| n == "project"),
                "{role:?} must not receive project: {names:?}"
            );
        }
        // Researcher is strictly read-only.
        let r_names = tool_names(&filter_tools_for_role(
            &tools,
            AgentRole::Researcher,
            false,
            false,
            true,
        ));
        assert!(r_names.iter().any(|n| n == "workspace_read"));
        assert!(r_names.iter().any(|n| n == "github_read"));
        assert!(!r_names.iter().any(|n| n == "workspace_write"));
    }

    #[test]
    fn coordinator_loses_debugger_tools_when_debugger_worker_holds_lease() {
        let tools = sample_tools();
        let solo = tool_names(&filter_tools_for_role(
            &tools,
            AgentRole::Coordinator,
            true,
            true,
            true,
        ));
        assert!(solo.iter().any(|n| n == "write_memory"));
        assert!(solo.iter().any(|n| n == "spawn_agent"));
        assert!(solo.iter().any(|n| n == "project"));

        let delegated = tool_names(&filter_tools_for_role(
            &tools,
            AgentRole::Coordinator,
            false,
            true,
            true,
        ));
        assert!(delegated.iter().all(|n| !is_debugger_tool(n)));
        assert!(delegated.iter().any(|n| n == "spawn_agent"));
        assert!(delegated.iter().any(|n| n == "project"));

        let dbg = tool_names(&filter_tools_for_role(
            &tools,
            AgentRole::Debugger,
            true,
            false,
            true,
        ));
        assert!(dbg.iter().any(|n| n == "write_memory"));
        assert!(dbg.iter().any(|n| n == "launch"));
        assert!(!dbg.iter().any(|n| n == "workspace_write"));
        assert!(!dbg.iter().any(|n| n == "project"));
        assert!(!dbg.iter().any(|n| is_orchestration_tool(n)));
    }

    #[test]
    fn coordinator_and_editor_workspace_write_lock_are_mutually_exclusive() {
        let mut reg = MultiAgentRegistry::default();
        reg.reset_for_turn("host-7");
        assert!(reg.can_write_workspace("host-7").is_ok());
        assert!(reg.can_write_workspace("primary").is_ok());
        assert!(reg.coordinator_can_write_workspace());

        reg.acquire_workspace_write("editor-1").unwrap();
        assert!(reg.can_write_workspace("editor-1").is_ok());
        assert!(reg.can_write_workspace("host-7").is_err());
        assert!(reg.can_write_workspace("primary").is_err());
        assert!(!reg.coordinator_can_write_workspace());

        let tools = sample_tools();
        let names = tool_names(&filter_tools_for_role(
            &tools,
            AgentRole::Coordinator,
            true,
            false,
            true,
        ));
        assert!(names.iter().any(|n| n == "workspace_read"));
        assert!(names.iter().any(|n| n == "project"));
        assert!(!names.iter().any(|n| n == "workspace_write"));
        assert!(!names.iter().any(|n| n == "workspace_patch"));

        reg.release_workspace_write("editor-1");
        assert!(reg.can_write_workspace("host-7").is_ok());
        assert!(reg.can_write_workspace("editor-1").is_err());
    }

    #[test]
    fn at_most_one_debugger_worker_enforced_even_without_lease_flag() {
        let mut reg = MultiAgentRegistry::default();
        reg.reset_for_turn("host-9");
        assert!(!reg.has_active_debugger_worker());
        reg.register_worker(
            AgentSummary {
                agent_id: "debugger-1".into(),
                role: AgentRole::Debugger,
                status: AgentRunStatus::Running,
                task_summary: "inspect crash".into(),
                holds_debugger_lease: false,
                active_tool: None,
                rounds_used: 0,
                rounds_budget: 8,
                started_at_ms: 0,
                finished_at_ms: None,
                summary: None,
                error: None,
                touched_files: vec![],
                evidence_node_ids: vec![],
                stop_reason: None,
                partial: false,
                prompt_tokens: 0,
            },
            Arc::new(AtomicBool::new(false)),
        );
        assert!(reg.has_active_debugger_worker());
        reg.finish_worker(
            "debugger-1",
            AgentRunStatus::Completed,
            Some("done".into()),
            None,
            1,
            vec![],
            vec![],
        );
        assert!(!reg.has_active_debugger_worker());
    }

    #[test]
    fn restore_snapshot_is_excluded_from_debugger_worker_tools() {
        assert!(!tool_allowed_for_role(
            "restore_snapshot",
            AgentRole::Debugger,
            true,
            false,
            false
        ));
        assert!(tool_allowed_for_role(
            "write_memory",
            AgentRole::Debugger,
            true,
            false,
            false
        ));
    }

    #[test]
    fn sync_control_lease_parses_http_status_and_rejects_409() {
        let (st_ok, _) = parse_http_status_and_body(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}");
        assert_eq!(st_ok, Some(200));
        let (st_409, body) = parse_http_status_and_body(
            b"HTTP/1.1 409 Conflict\r\n\r\n{\"error\":\"debugger_lease_held\"}",
        );
        assert_eq!(st_409, Some(409));
        assert!(body.contains("debugger_lease_held"));
    }

    #[test]
    fn single_debugger_lease_and_workspace_write_lock_enforce_exclusivity() {
        let mut reg = MultiAgentRegistry::default();
        let initial = reg.reset_for_turn(DEFAULT_AGENT_ID);
        assert_eq!(initial.holder_agent_id, DEFAULT_AGENT_ID);
        assert_eq!(initial.lease_epoch, 1);

        // Handoff to debugger-1 succeeds and bumps epoch.
        let dbg1 = reg.next_worker_id(AgentRole::Debugger);
        assert_eq!(dbg1, "debugger-1");
        let l2 = reg
            .handoff_debugger_lease(Some(DEFAULT_AGENT_ID), &dbg1)
            .unwrap();
        assert_eq!(l2.holder_agent_id, "debugger-1");
        assert_eq!(l2.lease_epoch, 2);

        // Attempting a second concurrent debugger handoff from primary fails fast!
        let err = reg
            .handoff_debugger_lease(Some(DEFAULT_AGENT_ID), "debugger-2")
            .unwrap_err();
        assert!(err.contains("debugger_lease_held"), "got {err}");

        // Workspace single-writer lock rejects second editor.
        reg.acquire_workspace_write("editor-1").unwrap();
        assert!(reg
            .acquire_workspace_write("editor-2")
            .unwrap_err()
            .contains("workspace_write_lease_held"));
        reg.release_workspace_write("editor-1");
        reg.acquire_workspace_write("editor-2").unwrap();

        // Release debugger lease returns it to coordinator cleanly.
        let back = reg
            .release_debugger_to("debugger-1", Some(DEFAULT_AGENT_ID))
            .unwrap();
        assert_eq!(back.holder_agent_id, DEFAULT_AGENT_ID);
        assert_eq!(back.lease_epoch, 3);
    }

    #[test]
    fn cancel_all_cascades_to_all_registered_workers() {
        let mut reg = MultiAgentRegistry::default();
        reg.reset_for_turn(DEFAULT_AGENT_ID);
        let c1 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::new(AtomicBool::new(false));
        reg.register_worker(
            AgentSummary {
                agent_id: "researcher-1".into(),
                role: AgentRole::Researcher,
                status: AgentRunStatus::Running,
                task_summary: "scan files".into(),
                holds_debugger_lease: false,
                active_tool: None,
                rounds_used: 0,
                rounds_budget: 8,
                started_at_ms: 1,
                finished_at_ms: None,
                summary: None,
                error: None,
                touched_files: Vec::new(),
                evidence_node_ids: Vec::new(),
                stop_reason: None,
                partial: false,
                prompt_tokens: 0,
            },
            Arc::clone(&c1),
        );
        reg.register_worker(
            AgentSummary {
                agent_id: "debugger-1".into(),
                role: AgentRole::Debugger,
                status: AgentRunStatus::Running,
                task_summary: "inspect crash".into(),
                holds_debugger_lease: true,
                active_tool: None,
                rounds_used: 0,
                rounds_budget: 14,
                started_at_ms: 2,
                finished_at_ms: None,
                summary: None,
                error: None,
                touched_files: Vec::new(),
                evidence_node_ids: Vec::new(),
                stop_reason: None,
                partial: false,
                prompt_tokens: 0,
            },
            Arc::clone(&c2),
        );
        assert_eq!(reg.active_worker_count(), 2);
        reg.cancel_all();
        assert!(c1.load(Ordering::SeqCst));
        assert!(c2.load(Ordering::SeqCst));
    }
}
