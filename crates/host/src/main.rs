// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard agent host: session, stub/model turns (H2), project mounts, chat → MCP tools.

mod mount;
mod provider;
mod review_client;
mod run_control;
#[cfg(test)]
mod run_control_tests;
mod toolchain;
mod turn;
mod workspace_fs;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use provider::ModelConfig;
use review_client::{Decision, ReviewFeedback};
use run_control::{Action, Mode, Rejection, Request, RunControl, RunState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::task::JoinHandle;

/// Stop/Reset waits this long for the turn to unwind before aborting its task.
const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Parser, Debug)]
#[command(
    name = "petard-host",
    about = "Petard agent host — MCP client + attach/project/chat HTTP API"
)]
struct Cli {
    /// Control MCP address (newline-delimited JSON-RPC)
    #[arg(long, default_value = "127.0.0.1:7400")]
    control: String,

    /// Attach API bind (HTTP)
    #[arg(long, default_value = "127.0.0.1:7420")]
    bind: String,

    /// Workspace directory (shared with control)
    #[arg(long, default_value = "/workspace")]
    workspace: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostStatus {
    Idle,
    Starting,
    Running,
    Stopping,
    Error,
}

#[derive(Debug, Clone, Serialize)]
struct Project {
    id: String,
    name: String,
    kind: String,
    /// Toolchain profile id: none | c-gnu | python3 | node22 | rust-stable
    toolchain: String,
    source: Option<String>,
    workspace_path: String,
    mount_status: String,
    mount_note: String,
}

pub(crate) const DEFAULT_AGENT_ID: &str = "primary";

fn default_agent_id() -> String {
    DEFAULT_AGENT_ID.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ThinkingSegment {
    pub round: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatToolStep {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    pub round: u32,
    pub name: String,
    /// "running" | "gated" | "ok" | "error" | "skipped"
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GateResolution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatMessage {
    #[serde(default)]
    pub id: u64,
    pub role: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default = "default_agent_id")]
    pub agent_id: String,
    /// "running" | "final" | "steer" | "steer_undelivered" | "review" | "system" | "stopped" | "error"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<ThinkingSegment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_steps: Vec<ChatToolStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_resolutions: Vec<GateResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<provider::TokenUsage>,
}

#[cfg(test)]
impl ChatMessage {
    pub(crate) fn simple(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: 0,
            role: role.into(),
            text: text.into(),
            turn_id: None,
            session_id: String::new(),
            agent_id: default_agent_id(),
            status: None,
            model: None,
            rounds: None,
            duration_ms: None,
            thinking: Vec::new(),
            tool_steps: Vec::new(),
            gate_resolutions: Vec::new(),
            usage: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboxKind {
    Review,
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnInboxItem {
    pub kind: InboxKind,
    pub msg_id: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BoardOpBrief {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct DebuggerBrief {
    pub attached: bool,
    pub pid: Option<u64>,
    pub stop: Option<String>,
    pub binary: Option<String>,
}

struct HostState {
    status: HostStatus,
    session_id: String,
    last_error: Option<String>,
    turns_completed: u64,
    ops_started: u64,
    /// Model chat-completion rounds in the last finished turn (P1 metric).
    last_model_rounds: u32,
    /// Tool-loop iterations (same as rounds that executed tools or nudges).
    last_tool_loop_iterations: u32,
    skipped_redundant_inspects: u32,
    hot_path_nudges: u32,
    /// P2: rounds routed to PETARD_MODEL_FAST after live proof.
    fast_model_rounds: u32,
    /// P2: host-local promote/golden/project steps executed without an LLM round.
    host_local_mechanical_ops: u32,
    /// Approx chars in the last context pack (budget check).
    last_context_pack_chars: u32,
    /// P3: fingerprint / object-cache hits on exec_build.
    build_cache_hits: u32,
    /// P3: real compiles (cache miss / partial / link).
    build_cache_misses: u32,
    /// P3: wall ms of last exec_build.
    last_build_ms: u64,
    /// P3: hit | partial | link | miss from last exec_build.
    last_build_cache: Option<String>,
    /// P3: background rebuilds started after promote.
    speculative_rebuilds: u32,
    /// P3: speculative rebuilds joined instead of cold wait.
    speculative_rebuild_joined: u32,
    /// P3: real compiles this turn (non-hit).
    rebuilds_this_turn: u32,
    control: String,
    workspace: PathBuf,
    project: Option<Project>,
    chat: Vec<ChatMessage>,
    /// Monotonic id generator for `ChatMessage::id`.
    chat_seq: u64,
    /// Monotonic revision bumped on every mutation to `chat`; drives `GET /chat?since_rev=`.
    chat_rev: u64,
    /// Incremented on every turn spawn; guards `run_stop` cleanup against finish-vs-stop races.
    turn_epoch: u64,
    model: ModelConfig,
    /// Recent host_op / tool strips for context packing.
    recent_ops: Vec<BoardOpBrief>,
    debugger: DebuggerBrief,
    /// Roster count of live (`stopped` | `running`) targets from control `/api/memory/targets`.
    live_targets_count: Option<u32>,
    /// Live target ids (`pid:<n>`) from control `/api/memory/targets`.
    live_target_ids: Vec<String>,
    /// Last successful exec_build args (for host-local rebuild).
    last_build_args: Option<Value>,
    last_run_binary_path: Option<String>,
    /// Last run_binary args (path + argv) so host-local verify matches seed/golden.
    last_run_binary_args: Option<Value>,
    /// Control HTTP surface (review session, touch, constraints).
    surface_url: String,
    /// Mid-turn human review rejections and native steer nudges, drained before each model round.
    turn_inbox: Vec<TurnInboxItem>,
    /// Revision the human approved mid-turn; the turn stops editing at the next round.
    review_stop: Option<u32>,
    last_review: Option<Value>,
    review_session: Option<Value>,
    cancel: Arc<AtomicBool>,
    turn: Option<JoinHandle<()>>,
    /// Bottom bar run control (`run` in `/status`).
    run: RunControl,
    /// Wakes a turn held at a gate after a release or a stop.
    run_notify: Arc<Notify>,
    /// `X-Petard-Host-Token` for control's guarded host routes.
    host_token: Option<String>,
    /// Ordered `POST /events/{agent_state,chat_state}` queue; started on first publish.
    publisher: Option<mpsc::UnboundedSender<Publish>>,
    /// Fires once the latest `run_gate` push has been answered by control. A released turn
    /// waits on it so `/events/recent` lists the approval before the call it released.
    gate_ack: Option<oneshot::Receiver<()>>,
}

/// One queued `POST /events/{agent_state,chat_state}`. `ack` fires after the push completes.
pub(crate) struct Publish {
    path: &'static str,
    body: Value,
    ack: Option<oneshot::Sender<()>>,
}

impl HostState {
    fn new(control: String, workspace: PathBuf, model: ModelConfig) -> Self {
        let default_budget = model.max_rounds;
        Self {
            status: HostStatus::Idle,
            session_id: new_session_id(),
            last_error: None,
            turns_completed: 0,
            ops_started: 0,
            last_model_rounds: 0,
            last_tool_loop_iterations: 0,
            skipped_redundant_inspects: 0,
            hot_path_nudges: 0,
            fast_model_rounds: 0,
            host_local_mechanical_ops: 0,
            last_context_pack_chars: 0,
            build_cache_hits: 0,
            build_cache_misses: 0,
            last_build_ms: 0,
            last_build_cache: None,
            speculative_rebuilds: 0,
            speculative_rebuild_joined: 0,
            rebuilds_this_turn: 0,
            control,
            workspace,
            project: None,
            chat: Vec::new(),
            chat_seq: 0,
            chat_rev: 0,
            turn_epoch: 0,
            model,
            recent_ops: Vec::new(),
            debugger: DebuggerBrief::default(),
            live_targets_count: None,
            live_target_ids: Vec::new(),
            last_build_args: None,
            last_run_binary_path: None,
            last_run_binary_args: None,
            surface_url: review_client::surface_url_from_env(),
            turn_inbox: Vec::new(),
            review_stop: None,
            last_review: None,
            review_session: None,
            cancel: Arc::new(AtomicBool::new(false)),
            turn: None,
            run: {
                let mut rc = RunControl::default();
                if default_budget > 0 {
                    rc.rounds.budget = default_budget;
                }
                rc
            },
            run_notify: Arc::new(Notify::new()),
            host_token: review_client::host_token_from_env(),
            publisher: None,
            gate_ack: None,
        }
    }

    fn run_mode(&self) -> Mode {
        self.run.mode(self.project.as_ref().map(|p| p.id.as_str()))
    }

    fn effective_live_targets(&self) -> u32 {
        self.live_targets_count
            .unwrap_or_else(|| u32::from(self.debugger.attached))
    }

    fn effective_live_target_ids(&self) -> Vec<String> {
        if !self.live_target_ids.is_empty() {
            return self.live_target_ids.clone();
        }
        if self.debugger.attached {
            if let Some(pid) = self.debugger.pid {
                return vec![format!("pid:{pid}")];
            }
        }
        Vec::new()
    }

    fn run_json(&self) -> Value {
        let r = &self.run;
        let last_decision = self
            .last_review
            .as_ref()
            .and_then(|v| v.get("decision"))
            .and_then(Value::as_str);
        let status = if r.state == RunState::AwaitingReview {
            Some("proposed")
        } else {
            match last_decision {
                Some("approve") => Some("approved"),
                Some("reject") => Some("needs_revision"),
                _ => None,
            }
        };
        let revision = r.proposed_revision.or_else(|| {
            self.last_review
                .as_ref()
                .and_then(|v| v.get("revision"))
                .and_then(Value::as_u64)
        });
        json!({
            "epoch": r.epoch,
            "seq": r.seq,
            "turn_id": r.turn_id,
            "state": r.state.as_str(),
            "substate": r.substate.map(|s| s.as_str()),
            "mode": self.run_mode().as_str(),
            "default_mode": r.default_mode.as_str(),
            "pause_id": r.pause.as_ref().map(|p| p.id),
            "pause": r.pause_json(),
            "pending_calls": r.pending_calls,
            "rounds": r.rounds_json(),
            "review": {
                "revision": revision,
                "status": status,
                "queued_rejections": self.review_pending_count(),
            },
            "live_targets": self.effective_live_targets(),
            "live_target_ids": self.effective_live_target_ids(),
            "last_instruction_preview": r.last_instruction_preview,
            "last_error": self.last_error,
            "guard": r.guard,
        })
    }

    fn push_board_op(&mut self, tool: &str, ok: bool, duration_ms: u64) {
        self.recent_ops.push(BoardOpBrief {
            tool: tool.to_string(),
            ok,
            duration_ms,
        });
        const MAX: usize = 24;
        if self.recent_ops.len() > MAX {
            let drop_n = self.recent_ops.len() - MAX;
            self.recent_ops.drain(0..drop_n);
        }
    }

    fn snapshot(&self) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "status": self.status,
            "session_id": self.session_id,
            "last_error": self.last_error,
            "turns_completed": self.turns_completed,
            "ops_started": self.ops_started,
            "last_model_rounds": self.last_model_rounds,
            "last_tool_loop_iterations": self.last_tool_loop_iterations,
            "skipped_redundant_inspects": self.skipped_redundant_inspects,
            "hot_path_nudges": self.hot_path_nudges,
            "fast_model_rounds": self.fast_model_rounds,
            "host_local_mechanical_ops": self.host_local_mechanical_ops,
            "last_context_pack_chars": self.last_context_pack_chars,
            "build_cache_hits": self.build_cache_hits,
            "build_cache_misses": self.build_cache_misses,
            "last_build_ms": self.last_build_ms,
            "last_build_cache": self.last_build_cache,
            "speculative_rebuilds": self.speculative_rebuilds,
            "speculative_rebuild_joined": self.speculative_rebuild_joined,
            "rebuilds_this_turn": self.rebuilds_this_turn,
            "fast_model": self.model.fast_model,
            "control": self.control,
            "ok": self.status != HostStatus::Error,
            "project": self.project,
            "chat": self.chat,
            "provider": self.model.label(),
            "provider_ready": self.model.ready(),
            "scripted_enabled": self.model.scripted_enabled(),
            "scripted_pending_steps": self.model.pending_script_steps(),
            "model": self.model.model,
            "debugger": self.debugger,
            "live_targets": self.effective_live_targets(),
            "live_target_ids": self.effective_live_target_ids(),
            "review": {
                "session": self.review_session,
                "last_feedback": self.last_review,
                "pending_feedback": self.review_pending_count(),
            },
            "run": self.run_json(),
            "chat_rev": self.chat_rev,
            "agent_id": DEFAULT_AGENT_ID,
        })
    }

    pub(crate) fn next_chat_id(&mut self) -> u64 {
        self.chat_seq = self.chat_seq.saturating_add(1);
        self.chat_seq
    }

    pub(crate) fn bump_chat_rev(&mut self) -> u64 {
        self.chat_rev = self.chat_rev.saturating_add(1);
        self.chat_rev
    }

    pub(crate) fn push_chat_msg(
        &mut self,
        role: &str,
        text: String,
        status: Option<&str>,
        turn_id: Option<String>,
    ) -> u64 {
        let id = self.next_chat_id();
        self.chat.push(ChatMessage {
            id,
            role: role.to_string(),
            text,
            turn_id,
            session_id: self.session_id.clone(),
            agent_id: default_agent_id(),
            status: status.map(str::to_string),
            model: None,
            rounds: None,
            duration_ms: None,
            thinking: Vec::new(),
            tool_steps: Vec::new(),
            gate_resolutions: Vec::new(),
            usage: None,
        });
        id
    }

    pub(crate) fn chat_msg_mut(&mut self, id: u64) -> Option<&mut ChatMessage> {
        if id == 0 {
            return None;
        }
        self.chat.iter_mut().rev().find(|m| m.id == id)
    }

    pub(crate) fn review_pending_count(&self) -> usize {
        self.turn_inbox
            .iter()
            .filter(|i| i.kind == InboxKind::Review)
            .count()
    }

    pub(crate) fn push_review_inbox(&mut self, text: String, msg_id: Option<u64>) {
        self.turn_inbox.push(TurnInboxItem {
            kind: InboxKind::Review,
            msg_id,
            text,
        });
    }

    pub(crate) fn push_steer_inbox(&mut self, text: String, msg_id: Option<u64>) {
        self.turn_inbox.push(TurnInboxItem {
            kind: InboxKind::Steer,
            msg_id,
            text,
        });
    }

    pub(crate) fn drain_undelivered_steers(&mut self) -> usize {
        let dropped = std::mem::take(&mut self.turn_inbox);
        let mut marked = 0usize;
        for item in dropped {
            if item.kind == InboxKind::Steer {
                if let Some(id) = item.msg_id {
                    if let Some(msg) = self.chat_msg_mut(id) {
                        msg.status = Some("steer_undelivered".into());
                        marked += 1;
                    }
                }
            }
        }
        marked
    }

    pub(crate) fn is_turn_busy(&self) -> bool {
        self.turn.is_some()
            || self.run.active()
            || matches!(
                self.status,
                HostStatus::Starting | HostStatus::Running | HostStatus::Stopping
            )
    }
}

fn ensure_publisher(st: &mut HostState) {
    if st.publisher.as_ref().is_none_or(|tx| tx.is_closed()) {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(push_agent_state(
            st.surface_url.clone(),
            st.host_token.clone(),
            rx,
        ));
        st.publisher = Some(tx);
    }
}

/// Bumps `run.seq` and queues `POST /events/agent_state {run, gate?}` for control.
/// Non-blocking; one worker keeps pushes in `seq` order. A gate push leaves `gate_ack`
/// behind for the turn it releases.
/// Records a resolved Mutation Gate on the active turn's assistant `ChatMessage` (CC-5)
/// so the UI renders compact emerald/red gate audit pills live.
fn record_gate_resolution(st: &mut HostState, gate: &Value) {
    if gate.get("reason").and_then(Value::as_str) != Some("mutation_gate") {
        return;
    }
    let pause_id = gate.get("pause_id").and_then(Value::as_u64);
    let raw_decision = gate
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("resolved");
    let decision = match raw_decision {
        "stopped" => "rejected",
        other => other,
    };
    let tool = gate
        .get("tool")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let summary = gate
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let addr = gate.get("addr").filter(|v| !v.is_null()).cloned();
    let len = gate.get("len").and_then(Value::as_u64);
    let turn_id = gate.get("turn_id").and_then(Value::as_str);

    let target_idx = turn_id.and_then(|tid| {
        st.chat
            .iter()
            .rposition(|m| m.role == "assistant" && m.turn_id.as_deref() == Some(tid))
    });
    let target_msg = match target_idx {
        Some(idx) => st.chat.get_mut(idx),
        None => last_turn_placeholder(&mut st.chat),
    };
    let Some(msg) = target_msg else {
        return;
    };
    if let Some(pid) = pause_id {
        if msg.gate_resolutions.iter().any(|g| g.pause_id == Some(pid)) {
            return;
        }
    }
    let op_id = tool.as_deref().and_then(|tname| {
        msg.tool_steps
            .iter()
            .rev()
            .find(|s| s.name == tname)
            .and_then(|s| s.op_id.clone())
    });
    msg.gate_resolutions.push(GateResolution {
        pause_id,
        tool,
        decision: Some(decision.to_string()),
        summary,
        addr,
        len,
        op_id,
    });
    st.bump_chat_rev();
    publish_chat_state(st);
}

pub(crate) fn publish_run(st: &mut HostState, gate: Option<Value>) {
    if let Some(ref g) = gate {
        record_gate_resolution(st, g);
    }
    st.run.seq += 1;
    let mut body = json!({ "run": st.run_json() });
    let ack = gate.map(|g| {
        body["gate"] = g;
        let (tx, rx) = oneshot::channel();
        st.gate_ack = Some(rx);
        tx
    });
    ensure_publisher(st);
    if let Some(tx) = &st.publisher {
        let _ = tx.send(Publish {
            path: "/events/agent_state",
            body,
            ack,
        });
    }
}

/// Queues `POST /events/chat_state {rev, turn_id, session_id, agent_id}` for control so
/// `/ws` clients know to refresh `GET /api/chat?since_rev=...`.
pub(crate) fn publish_chat_state(st: &mut HostState) {
    let body = json!({
        "rev": st.chat_rev,
        "turn_id": st.run.turn_id,
        "session_id": st.session_id,
        "agent_id": DEFAULT_AGENT_ID,
    });
    ensure_publisher(st);
    if let Some(tx) = &st.publisher {
        let _ = tx.send(Publish {
            path: "/events/chat_state",
            body,
            ack: None,
        });
    }
}

/// Sends every gate event, but only the newest `agent_state` / `chat_state` from a backlog.
async fn push_agent_state(
    surface: String,
    token: Option<String>,
    mut rx: mpsc::UnboundedReceiver<Publish>,
) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        let last_agent = batch.iter().rposition(|p| p.path == "/events/agent_state");
        let last_chat = batch.iter().rposition(|p| p.path == "/events/chat_state");
        for (i, Publish { path, body, ack }) in batch.into_iter().enumerate() {
            let keep = match path {
                "/events/agent_state" => Some(i) == last_agent || body.get("gate").is_some(),
                "/events/chat_state" => Some(i) == last_chat,
                _ => true,
            };
            if !keep {
                continue;
            }
            match review_client::post_host_route(&surface, path, &body, token.as_deref()).await {
                Ok((s, _)) if (200..300).contains(&s) => {}
                Ok((404, _)) => tracing::debug!(%path, "control lacks host route (older build)"),
                Ok((s, b)) => tracing::warn!(status = s, %path, %b, "control rejected host event"),
                Err(e) => tracing::debug!(%path, "host event push failed: {e:#}"),
            }
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
    }
}

/// Retry delays for reading `/health`; the compose entrypoint starts the host before
/// control's surface is listening.
const GUARD_RETRY: [Duration; 6] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
    Duration::from_millis(3200),
];

/// Mirrors control's `/health` `host_guard` into `run.guard`, retrying briefly while
/// control is still coming up.
fn spawn_guard_refresh(state: &Arc<Mutex<HostState>>, surface: String) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let mut delays = GUARD_RETRY.iter();
        let guard = loop {
            match review_client::fetch_host_guard(&surface).await {
                Ok(guard) => break guard,
                Err(e) => match delays.next() {
                    Some(d) => tokio::time::sleep(*d).await,
                    None => {
                        tracing::debug!("host_guard unknown, control unreachable: {e:#}");
                        return;
                    }
                },
            }
        };
        let mut st = state.lock().await;
        if st.run.guard != guard {
            st.run.guard = guard;
            publish_run(&mut st, None);
        }
    });
}

/// Best effort call to a control debug route. An older control without it answers 404:
/// logged, and the caller carries on (the turn still cancels).
async fn control_debug(surface: &str, token: Option<&str>, path: &str, reason: &str) -> bool {
    match review_client::post_host_route(surface, path, &json!({ "reason": reason }), token).await {
        Ok((s, _)) if (200..300).contains(&s) => true,
        Ok((404, _)) => {
            tracing::info!(%path, "control predates {path}; continuing without it");
            false
        }
        Ok((s, b)) => {
            tracing::warn!(%path, status = s, %b, "control debug route failed");
            false
        }
        Err(e) => {
            tracing::warn!(%path, "control debug route unreachable: {e:#}");
            false
        }
    }
}

fn new_session_id() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!("host-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn new_project_id() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!("proj-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn write_project_marker(workspace: &Path, project: &Project) -> Result<()> {
    std::fs::create_dir_all(workspace).ok();
    let marker_dir = workspace.join(".petard");
    std::fs::create_dir_all(&marker_dir)
        .with_context(|| format!("mkdir {}", marker_dir.display()))?;
    let json_path = marker_dir.join("project.json");
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(project).unwrap_or_else(|_| "{}".into()),
    )
    .with_context(|| format!("write {}", json_path.display()))?;
    let md = format!(
        "# {}\n\n- id: `{}`\n- kind: `{}`\n- toolchain: `{}`\n- source: `{}`\n- workspace: `{}`\n- mount: `{}`\n- note: {}\n",
        project.name,
        project.id,
        project.kind,
        project.toolchain,
        project.source.as_deref().unwrap_or("-"),
        project.workspace_path,
        project.mount_status,
        project.mount_note,
    );
    std::fs::write(workspace.join("PROJECT.md"), md)
        .with_context(|| format!("write {}/PROJECT.md", workspace.display()))?;
    Ok(())
}

fn create_project(workspace: &Path, body: &Value) -> Result<Project> {
    let kind = body
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "chat" | "upload" | "github") {
        return Err(anyhow!("kind must be chat, upload, or github"));
    }
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("sandbox")
        .chars()
        .take(64)
        .collect::<String>();
    let source = body
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let zip_b64 = body
        .get("zip_base64")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if kind == "upload" && source.is_none() && zip_b64.is_none() {
        return Err(anyhow!(
            "upload requires source (workspace-relative zip path) or zip_base64"
        ));
    }
    if kind == "github" && source.is_none() {
        return Err(anyhow!(
            "github requires source (https://github.com/... URL)"
        ));
    }
    let toolchain_raw = body
        .get("toolchain")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    let toolchain = toolchain::ToolchainProfile::parse(toolchain_raw)?
        .as_str()
        .to_string();

    let id = new_project_id();
    let dest = mount::project_dir(workspace, &id);

    let (mount_status, mount_note, workspace_path) = match kind.as_str() {
        "chat" => {
            mount::prepare_project_dir(&dest)?;
            (
                "ready".to_string(),
                "Agent chat session; empty project dir under /workspace/projects.".to_string(),
                dest.display().to_string(),
            )
        }
        "upload" => match mount_upload(workspace, &dest, source.as_deref(), zip_b64) {
            Ok(note) => ("ready".to_string(), note, dest.display().to_string()),
            Err(e) => {
                let _ = std::fs::create_dir_all(&dest);
                (
                    "failed".to_string(),
                    format!("Upload mount failed: {e:#}"),
                    dest.display().to_string(),
                )
            }
        },
        "github" => {
            let url = mount::validate_github_url(source.as_deref().unwrap_or(""))?;
            match mount::shallow_clone(&url, &dest) {
                Ok(()) => {
                    let n = mount::count_entries(&dest);
                    (
                        "ready".to_string(),
                        format!("Shallow-cloned {url} ({n} files)."),
                        dest.display().to_string(),
                    )
                }
                Err(e) => {
                    let _ = std::fs::create_dir_all(&dest);
                    (
                        "failed".to_string(),
                        format!("GitHub clone failed: {e:#}"),
                        dest.display().to_string(),
                    )
                }
            }
        }
        _ => unreachable!(),
    };

    let project = Project {
        id,
        name,
        kind,
        toolchain,
        source,
        workspace_path,
        mount_status,
        mount_note,
    };
    write_project_marker(workspace, &project)?;
    if dest.is_dir() {
        let _ = std::fs::write(
            dest.join("PROJECT.md"),
            format!(
                "# {}\n\n- id: `{}`\n- kind: `{}`\n- toolchain: `{}`\n- mount: `{}`\n- note: {}\n",
                project.name,
                project.id,
                project.kind,
                project.toolchain,
                project.mount_status,
                project.mount_note
            ),
        );
    }
    Ok(project)
}

fn mount_upload(
    workspace: &Path,
    dest: &Path,
    source: Option<&str>,
    zip_b64: Option<&str>,
) -> Result<String> {
    if let Some(b64) = zip_b64 {
        let bytes = mount::decode_base64(b64)?;
        if bytes.len() < 4 || &bytes[..2] != b"PK" {
            return Err(anyhow!("zip_base64 is not a zip file"));
        }
        mount::extract_zip_bytes(&bytes, dest, workspace)?;
        let n = mount::count_entries(dest);
        return Ok(format!(
            "Extracted uploaded zip ({n} files) into project dir."
        ));
    }
    let src = source.ok_or_else(|| anyhow!("missing zip source"))?;
    let zip_path = mount::resolve_zip_path(workspace, src)?;
    mount::extract_zip_file(&zip_path, dest)?;
    let n = mount::count_entries(dest);
    Ok(format!(
        "Extracted {} ({n} files) into project dir.",
        zip_path
            .strip_prefix(workspace)
            .unwrap_or(&zip_path)
            .display()
    ))
}

async fn start_stub_turn(state: Arc<Mutex<HostState>>) -> Result<Value> {
    let mut st = state.lock().await;
    match st.status {
        HostStatus::Starting | HostStatus::Running | HostStatus::Stopping => {
            return Ok(st.snapshot());
        }
        HostStatus::Idle | HostStatus::Error => {}
    }
    st.cancel.store(false, Ordering::SeqCst);
    st.last_error = None;
    st.session_id = new_session_id();
    st.turn_epoch = st.turn_epoch.wrapping_add(1);
    st.status = HostStatus::Starting;
    st.run.begin_turn(0, "stub turn");
    publish_run(&mut st, None);
    spawn_guard_refresh(&state, st.surface_url.clone());
    let control = st.control.clone();
    let cancel = Arc::clone(&st.cancel);
    let state_bg = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        turn::run_stub_turn(control, cancel, state_bg, None).await;
    });
    st.turn = Some(handle);
    Ok(st.snapshot())
}

/// Starts a chat turn while the caller holds the state lock. Returns false (no-op)
/// when a turn is already active.
pub(crate) fn spawn_chat_turn_locked(
    st: &mut HostState,
    state: &Arc<Mutex<HostState>>,
    user_text: String,
    assistant_msg_id: Option<u64>,
) -> bool {
    match st.status {
        HostStatus::Starting | HostStatus::Running | HostStatus::Stopping => return false,
        HostStatus::Idle | HostStatus::Error => {}
    }
    st.cancel.store(false, Ordering::SeqCst);
    st.last_error = None;
    st.turn_inbox.clear();
    st.review_stop = None;
    st.turn_epoch = st.turn_epoch.wrapping_add(1);
    st.status = HostStatus::Starting;
    let budget = if st.model.ready() {
        st.model.max_rounds
    } else {
        0
    };
    st.run.begin_turn(budget, &user_text);
    if let Some(id) = assistant_msg_id {
        let tid = st.run.turn_id.clone();
        if let Some(msg) = st.chat_msg_mut(id) {
            msg.turn_id = tid;
        }
    }
    publish_run(st, None);
    spawn_guard_refresh(state, st.surface_url.clone());
    let control = st.control.clone();
    let cancel = Arc::clone(&st.cancel);
    let model = st.model.clone();
    let use_model = model.ready();
    let state_bg = Arc::clone(state);
    let handle = if use_model {
        tokio::spawn(async move {
            turn::run_model_turn(
                control,
                cancel,
                state_bg,
                model,
                user_text,
                assistant_msg_id,
            )
            .await;
        })
    } else {
        tokio::spawn(async move {
            turn::run_stub_turn(control, cancel, state_bg, assistant_msg_id).await;
        })
    };
    st.turn = Some(handle);
    true
}

const MODEL_TURN_PLACEHOLDER: &str = "Running model tool loop against control…";
const STUB_TURN_PLACEHOLDER: &str = "Running stub host turn (launch / get_regs / project)…";

#[cfg(test)]
pub(crate) fn turn_placeholder(model_ready: bool) -> ChatMessage {
    let text = if model_ready {
        MODEL_TURN_PLACEHOLDER
    } else {
        STUB_TURN_PLACEHOLDER
    };
    let mut msg = ChatMessage::simple("assistant", text);
    msg.status = Some("running".into());
    msg
}

pub(crate) fn push_turn_placeholder(st: &mut HostState, model_ready: bool) -> u64 {
    let text = if model_ready {
        MODEL_TURN_PLACEHOLDER
    } else {
        STUB_TURN_PLACEHOLDER
    };
    let id = st.push_chat_msg("assistant", text.into(), Some("running"), None);
    if model_ready {
        let model_name = st.model.model.clone();
        if let Some(msg) = st.chat_msg_mut(id) {
            msg.model = Some(model_name);
        }
    }
    id
}

/// The in-flight turn's assistant placeholder. Review feedback or steer messages can land
/// after it, so it is not always the last message.
pub(crate) fn last_turn_placeholder(chat: &mut [ChatMessage]) -> Option<&mut ChatMessage> {
    chat.iter_mut().rev().find(|m| {
        m.role == "assistant"
            && (m.text.starts_with("Running stub") || m.text.starts_with("Running model"))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewAction {
    /// Reject while a turn runs: deliver at the next tool round.
    InjectNextRound,
    /// Reject while idle: start a revision turn with the feedback as the prompt.
    StartRevisionTurn,
    /// Approve while a turn runs: stop editing at the next round boundary.
    EndTurn,
    /// Keep in chat only (approve while idle, or no model/project to revise with).
    Record,
}

impl ReviewAction {
    fn as_str(self) -> &'static str {
        match self {
            ReviewAction::InjectNextRound => "inject_next_round",
            ReviewAction::StartRevisionTurn => "start_revision_turn",
            ReviewAction::EndTurn => "end_turn",
            ReviewAction::Record => "record",
        }
    }
}

fn review_action(decision: Decision, status: HostStatus, can_revise: bool) -> ReviewAction {
    let running = matches!(status, HostStatus::Starting | HostStatus::Running);
    match decision {
        Decision::Reject if running => ReviewAction::InjectNextRound,
        Decision::Reject if can_revise && status != HostStatus::Stopping => {
            ReviewAction::StartRevisionTurn
        }
        Decision::Approve if running => ReviewAction::EndTurn,
        _ => ReviewAction::Record,
    }
}

fn validate_agent_id(body: &Value) -> std::result::Result<String, (u16, Value)> {
    match body
        .get("agent_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => Ok(DEFAULT_AGENT_ID.to_string()),
        Some(id) if id == DEFAULT_AGENT_ID => Ok(id.to_string()),
        Some(other) => Err((
            400,
            json!({
                "ok": false,
                "error": "unsupported_agent_id",
                "agent_id": other,
                "supported_agent_ids": [DEFAULT_AGENT_ID],
            }),
        )),
    }
}

/// Atomic `POST /chat`: validates, appends user + running assistant placeholder, and spawns
/// the turn under a single `HostState` lock so concurrent sends can never race or orphan.
async fn handle_chat_post(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let text = body
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(text) = text else {
        return (400, json!({ "ok": false, "error": "message required" }));
    };
    let agent_id = match validate_agent_id(body) {
        Ok(id) => id,
        Err(err) => return err,
    };

    let mut st = state.lock().await;
    if st.project.as_ref().map(|p| p.kind.as_str()) != Some("chat") {
        return (
            400,
            json!({ "ok": false, "error": "active project kind must be chat" }),
        );
    }
    if st.model.wants_live() && !st.model.ready() {
        return (
            400,
            json!({
                "ok": false,
                "error": "live model provider selected but PETARD_MODEL_API_KEY (or OPENAI_API_KEY / XAI_API_KEY / OPENROUTER_API_KEY) is unset",
                "provider": st.model.label(),
                "provider_ready": false,
            }),
        );
    }
    if st.is_turn_busy() {
        return (
            409,
            json!({
                "ok": false,
                "error": "turn_busy",
                "status": st.status,
                "run": st.run_json(),
            }),
        );
    }

    let model_ready = st.model.ready();
    let user_msg_id = st.push_chat_msg("user", text.clone(), None, None);
    let assistant_msg_id = push_turn_placeholder(&mut st, model_ready);
    if !spawn_chat_turn_locked(&mut st, state, text.clone(), Some(assistant_msg_id)) {
        st.chat
            .retain(|m| m.id != user_msg_id && m.id != assistant_msg_id);
        return (
            409,
            json!({
                "ok": false,
                "error": "turn_busy",
                "status": st.status,
                "run": st.run_json(),
            }),
        );
    }
    let turn_id = st.run.turn_id.clone();
    if let Some(m) = st.chat_msg_mut(user_msg_id) {
        m.turn_id = turn_id.clone();
    }
    let rev = st.bump_chat_rev();
    publish_chat_state(&mut st);

    let mut out = st.snapshot();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("accepted_message".into(), json!(text));
        obj.insert("message_id".into(), json!(user_msg_id));
        obj.insert("assistant_message_id".into(), json!(assistant_msg_id));
        obj.insert("turn_id".into(), json!(turn_id));
        obj.insert("agent_id".into(), json!(agent_id));
        obj.insert("rev".into(), json!(rev));
    }
    (200, out)
}

/// Native `POST /chat/steer`: queues a mid-turn user nudge into `turn_inbox` so the model
/// receives it before its next round. Never writes to `Constraints` or `IntentNote`.
async fn handle_chat_steer(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let text = body
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(text) = text else {
        return (400, json!({ "ok": false, "error": "message required" }));
    };
    let req_turn_id = body
        .get("turn_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(req_turn_id) = req_turn_id else {
        return (400, json!({ "ok": false, "error": "turn_id required" }));
    };
    let agent_id = match validate_agent_id(body) {
        Ok(id) => id,
        Err(err) => return err,
    };

    let mut st = state.lock().await;
    let active = st.turn.is_some()
        && st.run.active()
        && matches!(st.status, HostStatus::Starting | HostStatus::Running);
    if !active {
        return (
            409,
            json!({
                "ok": false,
                "error": "no_active_turn",
                "status": st.status,
                "run": st.run_json(),
            }),
        );
    }
    if st.run.turn_id.as_deref() != Some(req_turn_id.as_str()) {
        return (
            409,
            json!({
                "ok": false,
                "error": "stale_turn",
                "active_turn_id": st.run.turn_id,
                "run": st.run_json(),
            }),
        );
    }
    let msg_id = st.push_chat_msg(
        "user",
        text.clone(),
        Some("steer"),
        Some(req_turn_id.clone()),
    );
    st.push_steer_inbox(text, Some(msg_id));
    let rev = st.bump_chat_rev();
    publish_chat_state(&mut st);
    (
        200,
        json!({
            "ok": true,
            "accepted": "steer",
            "message_id": msg_id,
            "turn_id": req_turn_id,
            "session_id": st.session_id,
            "agent_id": agent_id,
            "rev": rev,
        }),
    )
}

/// `POST /review/feedback` from control. Never cancels a tool call or touches files:
/// a reject reaches the agent at a round boundary (or starts a revision turn when idle),
/// an approve ends the active turn gracefully. When `project_id` is supplied, it must match
/// the host's active project or the feedback is ignored (409) so a review action on Project A
/// can never fire a live model turn inside Project B.
async fn handle_review_feedback(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let (fb, decision) = match ReviewFeedback::parse(body) {
        Ok(parsed) => parsed,
        Err(e) => return (400, json!({ "ok": false, "error": format!("{e:#}") })),
    };
    let message = provider::review_feedback_message(&fb, decision);
    let mut st = state.lock().await;
    if let Some(fb_project) = fb.project_id() {
        let active_project = st.project.as_ref().map(|p| p.id.as_str());
        if active_project != Some(fb_project) {
            let reason = if active_project.is_none() {
                "no_active_project"
            } else {
                "project_mismatch"
            };
            return (
                409,
                json!({
                    "ok": false,
                    "ignored": true,
                    "reason": reason,
                    "action": "ignored",
                    "feedback_project_id": fb_project,
                    "active_project_id": active_project,
                }),
            );
        }
    }
    let can_revise =
        st.model.ready() && workspace_fs::require_project_root(st.project.as_ref()).is_ok();
    let action = review_action(decision, st.status, can_revise);
    st.last_review = Some(json!({
        "project_id": fb.project_id(),
        "decision": decision.as_str(),
        "revision": fb.revision,
        "note": fb.note(),
        "hunk_ids": fb.hunk_ids,
        "constraint_id": fb.constraint_id,
        "action": action.as_str(),
    }));
    let role = match decision {
        Decision::Reject => "user",
        Decision::Approve => "system",
    };
    let active_turn_id = st.run.turn_id.clone();
    let fb_msg_id = st.push_chat_msg(role, message.clone(), Some("review"), active_turn_id);
    st.run.proposed = false;
    if st.run.state == RunState::AwaitingReview {
        st.run.state = RunState::Idle;
    }
    let mut gate = None;
    match action {
        ReviewAction::InjectNextRound => st.push_review_inbox(message, Some(fb_msg_id)),
        ReviewAction::EndTurn => {
            st.review_stop = Some(fb.revision);
            gate = st.run.release_for_review_approval();
            st.run_notify.notify_waiters();
        }
        ReviewAction::StartRevisionTurn => {
            let assistant_id = push_turn_placeholder(&mut st, true);
            if spawn_chat_turn_locked(&mut st, state, message, Some(assistant_id)) {
                let tid = st.run.turn_id.clone();
                if let Some(m) = st.chat_msg_mut(fb_msg_id) {
                    m.turn_id = tid;
                }
            } else {
                st.chat.retain(|m| m.id != assistant_id);
            }
        }
        ReviewAction::Record => {}
    }
    st.bump_chat_rev();
    publish_run(&mut st, gate);
    publish_chat_state(&mut st);
    (
        200,
        json!({
            "ok": true,
            "project_id": fb.project_id(),
            "decision": decision.as_str(),
            "revision": fb.revision,
            "action": action.as_str(),
        }),
    )
}

/// Best effort: control scopes the live review diff to this project and captures its baseline.
async fn register_review_session(state: &Arc<Mutex<HostState>>, project: &Project) -> Result<()> {
    let surface = state.lock().await.surface_url.clone();
    let head = workspace_fs::git_head(Path::new(&project.workspace_path));
    let payload = review_client::session_payload(
        &project.id,
        &project.workspace_path,
        &project.kind,
        head.as_deref(),
    );
    let result = review_client::register_session(&surface, &payload).await;
    let mut st = state.lock().await;
    if st.project.as_ref().map(|p| p.id.as_str()) != Some(project.id.as_str()) {
        return Ok(());
    }
    let (summary, out) = match result {
        Ok(v) => (
            json!({
                "ok": true,
                "project_id": project.id,
                "git_head": head,
                "status": v.get("status"),
                "baseline_source": v.get("baseline_source"),
            }),
            Ok(()),
        ),
        Err(e) => (
            json!({ "ok": false, "project_id": project.id, "error": format!("{e:#}") }),
            Err(e),
        ),
    };
    st.review_session = Some(summary);
    out
}

/// Best effort: after a project write, refresh control's live diff for `path`. Re-registers
/// the review session once if control lost it.
pub(crate) async fn review_touch(
    state: &Arc<Mutex<HostState>>,
    path: &str,
    op_id: Option<&str>,
    rationale: Option<&str>,
) {
    let (surface, project) = {
        let st = state.lock().await;
        (st.surface_url.clone(), st.project.clone())
    };
    let payload = review_client::touch_payload(path, op_id, rationale);
    let err = match review_client::touch(&surface, &payload).await {
        Ok(_) => return,
        Err(e) => e,
    };
    let retried = match project {
        Some(p) if review_client::is_no_session(&err) => {
            match register_review_session(state, &p).await {
                Ok(()) => review_client::touch(&surface, &payload).await.map(|_| ()),
                Err(e) => Err(e),
            }
        }
        _ => Err(err),
    };
    if let Err(e) = retried {
        tracing::debug!(%path, "review touch skipped: {e:#}");
    }
}

/// Stop (`kill` = also end the debuggee) or Reset (always kills, zeroes the round meter).
/// Cancels the turn, discards any held call, interrupts the target through control, and
/// returns after the turn task has joined. Reset never starts a new turn.
async fn run_stop(state: &Arc<Mutex<HostState>>, reset: bool, kill: bool) -> (u16, Value) {
    let reason = if reset { "reset" } else { "stop" };
    let (handle, surface, token, epoch) = {
        let mut st = state.lock().await;
        if st.turn.is_none() && !st.run.active() && !st.debugger.attached {
            return (
                200,
                json!({ "ok": true, "noop": true, "run": st.run_json() }),
            );
        }
        st.cancel.store(true, Ordering::SeqCst);
        if matches!(st.status, HostStatus::Starting | HostStatus::Running) {
            st.status = HostStatus::Stopping;
        }
        let gate = st.run.begin_stop();
        publish_run(&mut st, gate);
        st.run_notify.notify_waiters();
        (
            st.turn.take(),
            st.surface_url.clone(),
            st.host_token.clone(),
            st.turn_epoch,
        )
    };
    let path = if kill {
        "/api/debug/reset"
    } else {
        "/api/debug/interrupt"
    };
    let control_ok = control_debug(&surface, token.as_deref(), path, reason).await;
    if let Some(mut h) = handle {
        if tokio::time::timeout(STOP_JOIN_TIMEOUT, &mut h)
            .await
            .is_err()
        {
            tracing::warn!(reason, "turn did not unwind in time; aborting its task");
            h.abort();
        }
    }
    let mut st = state.lock().await;
    if st.turn_epoch == epoch {
        if st.status == HostStatus::Stopping {
            st.status = HostStatus::Idle;
        }
        st.turn = None;
        st.cancel.store(false, Ordering::SeqCst);
        st.run.end_turn(RunState::Idle);
        let marked = st.drain_undelivered_steers();
        if marked > 0 {
            st.bump_chat_rev();
            publish_chat_state(&mut st);
        }
        if reset {
            st.run.reset_rounds();
        }
    }
    if kill && control_ok {
        st.debugger = DebuggerBrief::default();
    }
    publish_run(&mut st, None);
    (
        200,
        json!({ "ok": true, "noop": false, "run": st.run_json() }),
    )
}

fn run_rejection(st: &HostState, rejection: Rejection) -> (u16, Value) {
    match rejection {
        Rejection::BadRequest(detail) => (
            400,
            json!({ "ok": false, "error": "bad_request", "detail": detail }),
        ),
        other => (
            409,
            json!({
                "ok": false,
                "error": other.as_str(),
                "allowed": st.run.allowed(st.run_mode()),
                "run": st.run_json(),
            }),
        ),
    }
}

/// `POST /run/control`. Replies are cached by `request_id`, so a retried click is idempotent.
async fn handle_run_control(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let req = match Request::parse(body) {
        Ok(r) => r,
        Err(detail) => {
            return (
                400,
                json!({ "ok": false, "error": "bad_request", "detail": detail }),
            )
        }
    };
    if let Some(reply) = state.lock().await.run.cached_reply(&req.request_id) {
        return reply;
    }
    let reply = match req.action {
        Action::Stop | Action::Reset => {
            let rejected = {
                let st = state.lock().await;
                st.run.check(&req).err().map(|r| run_rejection(&st, r))
            };
            match rejected {
                Some(reply) => reply,
                None => run_stop(state, req.action == Action::Reset, req.kill).await,
            }
        }
        _ => {
            let mut st = state.lock().await;
            let mode = st.run_mode();
            match st.run.apply(mode, &req) {
                Ok(applied) => {
                    if !applied.noop {
                        publish_run(&mut st, applied.gate);
                        st.run_notify.notify_waiters();
                    }
                    if applied.interrupt {
                        let (surface, token) = (st.surface_url.clone(), st.host_token.clone());
                        tokio::spawn(async move {
                            control_debug(
                                &surface,
                                token.as_deref(),
                                "/api/debug/interrupt",
                                "pause",
                            )
                            .await;
                        });
                    }
                    (
                        200,
                        json!({ "ok": true, "noop": applied.noop, "run": st.run_json() }),
                    )
                }
                Err(r) => run_rejection(&st, r),
            }
        }
    };
    state
        .lock()
        .await
        .run
        .remember_reply(&req.request_id, reply.clone());
    reply
}

/// `POST /run/mode`: per-project step mode; applies at the next boundary.
async fn handle_run_mode(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let bad = |detail: &str| {
        (
            400,
            json!({ "ok": false, "error": "bad_request", "detail": detail }),
        )
    };
    let Some(request_id) = body
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return bad("request_id required");
    };
    let Some(mode) = body
        .get("mode")
        .and_then(Value::as_str)
        .and_then(Mode::parse)
    else {
        return bad("mode must be semantic_step, tool_step, or mutation_gate");
    };
    let default_scope = match body.get("scope") {
        None | Some(Value::Null) => false,
        Some(v) => match v.as_str() {
            Some("project") => false,
            Some("default") => true,
            _ => return bad("scope must be project or default"),
        },
    };
    let mut st = state.lock().await;
    if let Some(reply) = st.run.cached_reply(request_id) {
        return reply;
    }
    if default_scope {
        st.run.default_mode = mode;
    } else {
        let project = st.project.as_ref().map(|p| p.id.clone());
        st.run.set_mode(project.as_deref(), mode);
    }
    publish_run(&mut st, None);
    let reply = (200, json!({ "ok": true, "run": st.run_json() }));
    st.run.remember_reply(request_id, reply.clone());
    reply
}

fn parse_http_request(raw: &[u8]) -> Result<(String, String, String, Vec<u8>)> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = std::str::from_utf8(&raw[..sep.min(raw.len())]).unwrap_or("");
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };
    let body = if sep + 4 <= raw.len() {
        raw[sep + 4..].to_vec()
    } else {
        Vec::new()
    };
    Ok((method, path, query, body))
}

fn parse_http_headers(raw: &[u8]) -> std::collections::HashMap<String, String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = std::str::from_utf8(&raw[..sep.min(raw.len())]).unwrap_or("");
    let mut headers = std::collections::HashMap::new();
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    headers
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorize_scripted_request(
    peer_ip: Option<std::net::IpAddr>,
    expected_token: Option<&str>,
    headers: &std::collections::HashMap<String, String>,
    scripted_enabled: bool,
) -> std::result::Result<(), (u16, &'static str)> {
    if !scripted_enabled {
        return Err((403, "scripted_provider_disabled"));
    }
    let is_loopback = peer_ip.map(|ip| ip.is_loopback()).unwrap_or(false);
    if !is_loopback {
        return Err((403, "loopback_only"));
    }
    let Some(expected) = expected_token.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((401, "host_token_not_configured"));
    };
    let provided = headers
        .get("x-petard-host-token")
        .map(String::as_str)
        .or_else(|| {
            headers.get("authorization").and_then(|v| {
                v.strip_prefix("Bearer ")
                    .or_else(|| v.strip_prefix("bearer "))
            })
        })
        .map(str::trim)
        .unwrap_or("");
    if provided.is_empty() || !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err((401, "unauthorized"));
    }
    Ok(())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some(kv) => kv,
            None => (pair, ""),
        };
        if k == key {
            return Some(urlencoding_decode(v));
        }
    }
    None
}

fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(a), Some(b)) = (h(bytes[i + 1]), h(bytes[i + 2])) {
                    out.push((a << 4) | b);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn read_http_message(stream: &mut TcpStream, max: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > max {
            anyhow::bail!("HTTP request too large");
        }
        if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = std::str::from_utf8(&buf[..sep]).unwrap_or("");
            let mut content_len = 0usize;
            for line in header.lines().skip(1) {
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            if buf.len() >= sep + 4 + content_len {
                buf.truncate(sep + 4 + content_len);
                return Ok(buf);
            }
        }
    }
    Ok(buf)
}

async fn handle_http(stream: &mut TcpStream, state: Arc<Mutex<HostState>>) -> Result<()> {
    let peer_ip = stream.peer_addr().ok().map(|a| a.ip());
    let raw = read_http_message(stream, 4 * 1024 * 1024).await?;
    if raw.is_empty() {
        return Ok(());
    }
    let headers = parse_http_headers(&raw);
    let (method, path, query, body_bytes) = parse_http_request(&raw)?;
    let body_json: Value = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
    };

    let (status, body) = match (method.as_str(), path.as_str()) {
        ("GET", "/health") => (200, json!({"ok": true, "service": "petard-host"})),
        ("GET", "/status") | ("GET", "/last_error") => {
            let st = state.lock().await;
            (200, st.snapshot())
        }
        ("POST", "/start") => match start_stub_turn(Arc::clone(&state)).await {
            Ok(v) => (200, v),
            Err(e) => {
                let mut st = state.lock().await;
                st.status = HostStatus::Error;
                st.last_error = Some(e.to_string());
                (500, st.snapshot())
            }
        },
        ("POST", "/stop") => {
            run_stop(&state, false, false).await;
            (200, state.lock().await.snapshot())
        }
        ("POST", "/run/control") => handle_run_control(&state, &body_json).await,
        ("POST", "/run/mode") => handle_run_mode(&state, &body_json).await,
        ("GET", "/project") => {
            let st = state.lock().await;
            (
                200,
                json!({
                    "project": st.project,
                    "ok": true,
                }),
            )
        }
        ("POST", "/project") => {
            let workspace = {
                let st = state.lock().await;
                if st.is_turn_busy() {
                    return write_json(
                        stream,
                        409,
                        &json!({
                            "ok": false,
                            "error": "turn_busy",
                            "status": st.status,
                            "run": st.run_json(),
                        }),
                    )
                    .await;
                }
                st.workspace.clone()
            };
            match create_project(&workspace, &body_json) {
                Ok(project) => {
                    let mut st = state.lock().await;
                    if st.is_turn_busy() {
                        return write_json(
                            stream,
                            409,
                            &json!({
                                "ok": false,
                                "error": "turn_busy",
                                "status": st.status,
                                "run": st.run_json(),
                            }),
                        )
                        .await;
                    }
                    st.chat.clear();
                    if project.kind == "chat" && project.mount_status == "ready" {
                        let mode = if st.model.ready() {
                            "model provider tool loop"
                        } else {
                            "stub host turn"
                        };
                        let text = format!(
                            "Project {} ({}) ready at {}. Send a message to run a {mode}.",
                            project.name, project.id, project.workspace_path
                        );
                        st.push_chat_msg("system", text, Some("system"), None);
                    }
                    st.bump_chat_rev();
                    let ok =
                        project.mount_status == "ready" || project.mount_status == "sandbox_ready";
                    st.project = Some(project.clone());
                    st.review_session = None;
                    if st.turn.is_none() && st.run.clear_for_project() {
                        st.last_review = None;
                        st.turn_inbox.clear();
                        st.review_stop = None;
                        publish_run(&mut st, None);
                    }
                    publish_chat_state(&mut st);
                    if ok {
                        let (state_bg, mounted) = (Arc::clone(&state), project.clone());
                        tokio::spawn(async move {
                            if let Err(e) = register_review_session(&state_bg, &mounted).await {
                                tracing::warn!(project = %mounted.id, "review session not registered: {e:#}");
                            }
                        });
                    }
                    (
                        200,
                        json!({
                            "ok": ok,
                            "project": project,
                            "status": st.status,
                            "session_id": st.session_id,
                            "agent_id": DEFAULT_AGENT_ID,
                            "rev": st.chat_rev,
                            "provider": st.model.label(),
                            "provider_ready": st.model.ready(),
                        }),
                    )
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/chat") => {
            let since_rev = query_param(&query, "since_rev").and_then(|s| s.parse::<u64>().ok());
            let snap = {
                let st = state.lock().await;
                if since_rev == Some(st.chat_rev) {
                    Err((st.chat_rev, st.session_id.clone()))
                } else {
                    Ok((
                        st.chat_rev,
                        st.session_id.clone(),
                        st.chat.clone(),
                        st.project.clone(),
                        st.model.label().to_string(),
                        st.model.ready(),
                    ))
                }
            };
            match snap {
                Err((rev, session_id)) => (
                    200,
                    json!({
                        "ok": true,
                        "rev": rev,
                        "unchanged": true,
                        "session_id": session_id,
                        "agent_id": DEFAULT_AGENT_ID,
                    }),
                ),
                Ok((rev, session_id, chat, project, provider, provider_ready)) => (
                    200,
                    json!({
                        "ok": true,
                        "rev": rev,
                        "unchanged": false,
                        "session_id": session_id,
                        "agent_id": DEFAULT_AGENT_ID,
                        "chat": chat,
                        "project": project,
                        "provider": provider,
                        "provider_ready": provider_ready,
                    }),
                ),
            }
        }
        ("POST", "/chat") => handle_chat_post(&state, &body_json).await,
        ("POST", "/chat/steer") => handle_chat_steer(&state, &body_json).await,
        ("GET", "/workspace/list") => {
            let rel = query_param(&query, "path").unwrap_or_else(|| ".".into());
            let st = state.lock().await;
            match workspace_fs::require_project_root(st.project.as_ref())
                .and_then(|root| workspace_fs::list_dir(&root, &rel))
            {
                Ok(v) => (200, v),
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/workspace/read") => {
            let Some(rel) = query_param(&query, "path").filter(|s| !s.is_empty()) else {
                return write_json(
                    stream,
                    400,
                    &json!({ "ok": false, "error": "path query required" }),
                )
                .await;
            };
            let st = state.lock().await;
            match workspace_fs::require_project_root(st.project.as_ref())
                .and_then(|root| workspace_fs::read_file(&root, &rel))
            {
                Ok(v) => (200, v),
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("POST", "/workspace/write") => {
            let rel = body_json
                .get("path")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let content = body_json
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let (Some(rel), Some(content)) = (rel, content) else {
                return write_json(
                    stream,
                    400,
                    &json!({ "ok": false, "error": "path and content required" }),
                )
                .await;
            };
            let written = {
                let st = state.lock().await;
                workspace_fs::require_project_root(st.project.as_ref())
                    .and_then(|root| workspace_fs::write_file(&root, &rel, &content))
            };
            match written {
                Ok(v) => {
                    let path = v["path"].as_str().unwrap_or(&rel).to_string();
                    let rationale = body_json["rationale"].as_str().map(str::to_string);
                    let state_bg = Arc::clone(&state);
                    tokio::spawn(async move {
                        review_touch(&state_bg, &path, None, rationale.as_deref()).await;
                    });
                    (200, v)
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("POST", "/review/feedback") => handle_review_feedback(&state, &body_json).await,
        ("GET", "/toolchains") => (
            200,
            json!({ "ok": true, "toolchains": toolchain::profiles_json() }),
        ),
        ("POST", "/exec_build") => {
            let prepared = {
                let st = state.lock().await;
                let project = st.project.clone();
                project
                    .ok_or_else(|| anyhow!("no active project"))
                    .and_then(|p| {
                        let root = workspace_fs::require_project_root(Some(&p))?;
                        let profile = toolchain::ToolchainProfile::parse(&p.toolchain)?;
                        Ok((root, profile))
                    })
            };
            match prepared {
                Ok((root, profile)) => {
                    match toolchain::exec_build(&root, profile, &body_json).await {
                        Ok(v) => {
                            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                            let build_ms = v.get("build_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                            let cache = v.get("cache").and_then(|x| x.as_str()).unwrap_or("miss");
                            let summary = format!(
                                "source={}, output={}, cache={cache}",
                                body_json
                                    .get("source")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("-"),
                                body_json
                                    .get("output")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("-")
                            );
                            turn::emit_host_op_pub("exec_build", &summary, ok, None, build_ms)
                                .await;
                            {
                                let mut st = state.lock().await;
                                st.last_build_ms = build_ms;
                                st.last_build_cache = Some(cache.to_string());
                                if cache == "hit" {
                                    st.build_cache_hits = st.build_cache_hits.saturating_add(1);
                                } else {
                                    st.build_cache_misses = st.build_cache_misses.saturating_add(1);
                                    st.rebuilds_this_turn = st.rebuilds_this_turn.saturating_add(1);
                                }
                                if ok {
                                    st.last_build_args = Some(body_json.clone());
                                    if let Some(out) = body_json
                                        .get("output")
                                        .and_then(|x| x.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        st.last_run_binary_path = Some(out.to_string());
                                    } else if let Some(bin) =
                                        v.get("binary").and_then(|x| x.as_str())
                                    {
                                        st.last_run_binary_path = Some(bin.to_string());
                                    }
                                }
                                st.push_board_op("exec_build", ok, build_ms);
                            }
                            (200, v)
                        }
                        Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("POST", "/run_binary") => {
            let prepared = {
                let st = state.lock().await;
                let project = st.project.clone();
                project
                    .ok_or_else(|| anyhow!("no active project"))
                    .and_then(|p| {
                        let root = workspace_fs::require_project_root(Some(&p))?;
                        let profile = toolchain::ToolchainProfile::parse(&p.toolchain)?;
                        Ok((root, profile))
                    })
            };
            match prepared {
                Ok((root, profile)) => {
                    match toolchain::run_binary(&root, profile, &body_json).await {
                        Ok(v) => {
                            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                            let summary = format!(
                                "path={}",
                                body_json
                                    .get("path")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("-")
                            );
                            turn::emit_host_op_pub("run_binary", &summary, ok, None, 0).await;
                            {
                                let mut st = state.lock().await;
                                if let Some(path) = body_json
                                    .get("path")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    st.last_run_binary_path = Some(path.to_string());
                                }
                                st.last_run_binary_args = Some(body_json.clone());
                                st.push_board_op("run_binary", ok, 0);
                            }
                            (200, v)
                        }
                        Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/test/script") => {
            let st = state.lock().await;
            match authorize_scripted_request(
                peer_ip,
                st.host_token.as_deref(),
                &headers,
                st.model.scripted_enabled(),
            ) {
                Ok(()) => (
                    200,
                    json!({
                        "ok": true,
                        "enabled": true,
                        "active": st.model.kind == provider::ProviderKind::Scripted,
                        "provider": st.model.label(),
                        "pending_steps": st.model.pending_script_steps(),
                    }),
                ),
                Err((code, err)) => (code, json!({ "ok": false, "error": err })),
            }
        }
        ("POST", "/test/script") => {
            let mut st = state.lock().await;
            match authorize_scripted_request(
                peer_ip,
                st.host_token.as_deref(),
                &headers,
                st.model.scripted_enabled(),
            ) {
                Ok(()) => match provider::parse_script_steps(&body_json) {
                    Ok(steps) => {
                        let reset = body_json
                            .get("reset")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let activate = body_json
                            .get("activate")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        if activate {
                            st.model.kind = provider::ProviderKind::Scripted;
                            st.model.label = "scripted".to_string();
                        }
                        let pending = st.model.load_script(steps, reset);
                        (
                            200,
                            json!({
                                "ok": true,
                                "provider": st.model.label(),
                                "pending_steps": pending,
                            }),
                        )
                    }
                    Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
                },
                Err((code, err)) => (code, json!({ "ok": false, "error": err })),
            }
        }
        _ => (
            404,
            json!({
                "error": "not found",
                "paths": [
                    "/health", "/status", "/start", "/stop", "/last_error",
                    "/run/control", "/run/mode",
                    "/project", "/chat",
                    "/workspace/list", "/workspace/read", "/workspace/write",
                    "/toolchains", "/exec_build", "/run_binary", "/review/feedback",
                    "/test/script"
                ]
            }),
        ),
    };

    write_json(stream, status, &body).await
}

async fn write_json(stream: &mut TcpStream, status: u16, body: &Value) -> Result<()> {
    let payload = serde_json::to_vec_pretty(body)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

async fn serve_http(bind: &str, state: Arc<Mutex<HostState>>) -> Result<()> {
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind host API at {bind}"))?;
    tracing::info!(%bind, "petard-host attach API listening");
    loop {
        let (mut stream, peer) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle_http(&mut stream, state).await {
                tracing::debug!(%peer, "host API client ended: {e:#}");
            }
        });
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "petard_host=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let control = std::env::var("PETARD_CONTROL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or(cli.control);
    let bind = std::env::var("PETARD_HOST_BIND")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or(cli.bind);
    let workspace = std::env::var("PETARD_WORKSPACE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or(cli.workspace);
    let model = ModelConfig::from_env();

    tracing::info!(
        %control,
        %bind,
        workspace = %workspace.display(),
        provider = model.label(),
        provider_ready = model.ready(),
        model = %model.model,
        "petard-host starting"
    );
    let state = Arc::new(Mutex::new(HostState::new(control, workspace, model)));
    let surface = state.lock().await.surface_url.clone();
    spawn_guard_refresh(&state, surface);
    serve_http(&bind, state).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::review_client::test_support::{closed_surface, fake_surface};
    use provider::ProviderKind;

    fn model(ready: bool) -> ModelConfig {
        ModelConfig {
            kind: if ready {
                ProviderKind::OpenaiCompatible
            } else {
                ProviderKind::Stub
            },
            label: "test".into(),
            api_key: ready.then(|| "k".to_string()),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "m".into(),
            fast_model: String::new(),
            max_rounds: 2,
            scripted_opt_in: false,
            script_queue: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::new(),
            )),
            script_log: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn test_state(surface: &str) -> Arc<Mutex<HostState>> {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), model(false));
        st.surface_url = surface.to_string();
        Arc::new(Mutex::new(st))
    }

    fn project(id: &str, root: &Path) -> Project {
        Project {
            id: id.into(),
            name: id.into(),
            kind: "chat".into(),
            toolchain: "none".into(),
            source: None,
            workspace_path: root.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
        }
    }

    fn project_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-host-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn reject_body(rev: u32) -> Value {
        json!({
            "decision": "reject", "revision": rev, "note": "Add NULL guard",
            "hunk_ids": ["a1b2c3d4e5f6"], "constraint_id": "contract:null-guard"
        })
    }

    /// Control MCP stand-in that hangs up on connect, so a spawned model turn fails fast.
    async fn hangup_control() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        addr
    }

    #[test]
    fn review_action_routes_by_decision_and_turn_state() {
        use HostStatus::*;
        let (rej, app) = (Decision::Reject, Decision::Approve);
        for running in [Starting, Running] {
            assert_eq!(
                review_action(rej, running, true),
                ReviewAction::InjectNextRound
            );
            assert_eq!(
                review_action(rej, running, false),
                ReviewAction::InjectNextRound
            );
            assert_eq!(review_action(app, running, true), ReviewAction::EndTurn);
        }
        for idle in [Idle, Error] {
            assert_eq!(
                review_action(rej, idle, true),
                ReviewAction::StartRevisionTurn
            );
            assert_eq!(review_action(rej, idle, false), ReviewAction::Record);
            assert_eq!(review_action(app, idle, true), ReviewAction::Record);
        }
        assert_eq!(review_action(rej, Stopping, true), ReviewAction::Record);
        assert_eq!(review_action(app, Stopping, true), ReviewAction::Record);
    }

    #[tokio::test]
    async fn reject_while_running_queues_for_next_round() {
        let state = test_state(&closed_surface().await);
        state.lock().await.status = HostStatus::Running;
        let (code, out) = handle_review_feedback(&state, &reject_body(3)).await;
        assert_eq!(code, 200);
        assert_eq!(out["action"], "inject_next_round");
        let st = state.lock().await;
        assert_eq!(st.turn_inbox.len(), 1);
        assert!(st.turn_inbox[0]
            .text
            .starts_with("[Human Review - Rejected rev 3]"));
        assert!(st.turn_inbox[0]
            .text
            .contains("Hunks flagged: a1b2c3d4e5f6"));
        let last = st.chat.last().unwrap();
        assert_eq!(
            (last.role.as_str(), &last.text),
            ("user", &st.turn_inbox[0].text)
        );
        assert_eq!(st.review_stop, None);
        assert_eq!(st.status, HostStatus::Running);
        assert_eq!(
            st.snapshot()["review"]["last_feedback"]["constraint_id"],
            "contract:null-guard"
        );
    }

    #[tokio::test]
    async fn approve_while_running_ends_turn_without_touching_work() {
        let state = test_state(&closed_surface().await);
        state.lock().await.status = HostStatus::Running;
        let body = json!({ "decision": "approve", "revision": 4, "note": null, "hunk_ids": [], "constraint_id": null });
        let (code, out) = handle_review_feedback(&state, &body).await;
        assert_eq!((code, out["action"].as_str()), (200, Some("end_turn")));
        let st = state.lock().await;
        assert_eq!(st.review_stop, Some(4));
        assert!(st.turn_inbox.is_empty());
        assert!(!st.cancel.load(Ordering::SeqCst));
        assert_eq!(st.status, HostStatus::Running);
        let last = st.chat.last().unwrap();
        assert_eq!(last.role, "system");
        assert!(last.text.contains("approved rev 4; stop editing."));
    }

    #[tokio::test]
    async fn approve_or_reject_while_idle_without_model_only_records() {
        let state = test_state(&closed_surface().await);
        let (_, out) =
            handle_review_feedback(&state, &json!({ "decision": "approve", "revision": 1 })).await;
        assert_eq!(out["action"], "record");
        let (_, out) = handle_review_feedback(&state, &reject_body(1)).await;
        assert_eq!(out["action"], "record");
        let st = state.lock().await;
        assert_eq!(st.status, HostStatus::Idle);
        assert!(st.turn.is_none() && st.turn_inbox.is_empty() && st.review_stop.is_none());
        assert_eq!(st.chat.len(), 2);
    }

    #[tokio::test]
    async fn reject_while_idle_starts_revision_turn() {
        let state = test_state(&closed_surface().await);
        {
            let mut st = state.lock().await;
            st.model = model(true);
            st.control = hangup_control().await;
            st.project = Some(project("proj-r", &project_dir("revise")));
        }
        let (code, out) = handle_review_feedback(&state, &reject_body(2)).await;
        assert_eq!(
            (code, out["action"].as_str()),
            (200, Some("start_revision_turn"))
        );
        let handle = {
            let mut st = state.lock().await;
            assert_eq!(st.status, HostStatus::Starting);
            let roles: Vec<&str> = st.chat.iter().map(|m| m.role.as_str()).collect();
            assert_eq!(roles, ["user", "assistant"]);
            assert_eq!(st.chat[1].text, MODEL_TURN_PLACEHOLDER);
            st.turn.take().unwrap()
        };
        handle.await.unwrap();
        let st = state.lock().await;
        assert_eq!(st.status, HostStatus::Error);
        assert!(
            st.chat[1].text.starts_with("Turn failed:"),
            "{}",
            st.chat[1].text
        );
    }

    #[tokio::test]
    async fn invalid_feedback_is_400_and_changes_nothing() {
        let state = test_state(&closed_surface().await);
        let (code, out) =
            handle_review_feedback(&state, &json!({ "decision": "maybe", "revision": 1 })).await;
        assert_eq!((code, out["ok"].as_bool()), (400, Some(false)));
        let st = state.lock().await;
        assert!(st.chat.is_empty() && st.last_review.is_none());
    }

    #[tokio::test]
    async fn feedback_route_is_served_on_the_host_api() {
        let state = test_state(&closed_surface().await);
        state.lock().await.status = HostStatus::Running;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            handle_http(&mut sock, st).await.unwrap();
        });
        let body = reject_body(7).to_string();
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /review/feedback HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        sock.read_to_string(&mut raw).await.unwrap();
        assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
        let json: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(json["action"], "inject_next_round");
        assert_eq!(state.lock().await.turn_inbox.len(), 1);
    }

    #[test]
    fn placeholder_is_found_behind_review_messages() {
        let mut chat = vec![
            ChatMessage::simple("user", "fix it"),
            turn_placeholder(false),
            ChatMessage::simple("user", "[Human Review - Rejected rev 1]"),
        ];
        last_turn_placeholder(&mut chat).unwrap().text = "done".into();
        assert_eq!(chat[1].text, "done");
        assert!(last_turn_placeholder(&mut chat).is_none());
    }

    #[tokio::test]
    async fn mount_session_and_touch_reregister_on_no_session() {
        let sessions = Arc::new(AtomicU64::new(0));
        let s = Arc::clone(&sessions);
        let (base, mut seen) = fake_surface(move |_, path| match path {
            "/api/review/session" => {
                s.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    r#"{"ok":true,"status":"active","baseline_source":"snapshot"}"#.into(),
                )
            }
            "/api/review/touch" if s.load(Ordering::SeqCst) < 2 => {
                (409, r#"{"ok":false,"reason":"no_session"}"#.into())
            }
            _ => (200, r#"{"ok":true}"#.into()),
        })
        .await;
        let state = test_state(&base);
        let root = project_dir("session");
        let p = project("proj-s", &root);
        state.lock().await.project = Some(p.clone());

        register_review_session(&state, &p).await.unwrap();
        let (method, path, body) = seen.recv().await.unwrap();
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("POST", "/api/review/session")
        );
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["project_id"], "proj-s");
        assert_eq!(body["root"], root.display().to_string());
        assert_eq!(body["kind"], "chat");
        assert!(body.get("git_head").is_none());
        let session = state.lock().await.review_session.clone().unwrap();
        assert_eq!(
            (session["ok"].as_bool(), session["baseline_source"].as_str()),
            (Some(true), Some("snapshot"))
        );

        review_touch(&state, "src/a.c", Some("call_3"), Some("guard NULL")).await;
        let paths: Vec<(String, Value)> = [seen.recv().await, seen.recv().await, seen.recv().await]
            .into_iter()
            .map(|r| {
                let (_, path, body) = r.unwrap();
                (path, serde_json::from_str(&body).unwrap())
            })
            .collect();
        assert_eq!(paths[0].0, "/api/review/touch");
        assert_eq!(paths[1].0, "/api/review/session");
        assert_eq!(paths[2].0, "/api/review/touch");
        assert_eq!(
            paths[2].1,
            json!({ "path": "src/a.c", "op_id": "call_3", "rationale": "guard NULL" })
        );
    }

    #[tokio::test]
    async fn feedback_for_mismatched_or_missing_project_is_ignored_without_starting_turn() {
        let state = test_state(&closed_surface().await);
        {
            let mut st = state.lock().await;
            st.model = model(true);
            st.control = hangup_control().await;
        }

        let mut body = reject_body(2);
        body["project_id"] = json!("proj-a");

        // No active project on host -> 409 ignored, no turn started, no chat/last_review mutation.
        let (code, out) = handle_review_feedback(&state, &body).await;
        assert_eq!(code, 409, "{out}");
        assert_eq!(out["ignored"], true);
        assert_eq!(out["reason"], "no_active_project");
        {
            let st = state.lock().await;
            assert_eq!(st.status, HostStatus::Idle);
            assert!(st.turn.is_none() && st.chat.is_empty() && st.last_review.is_none());
        }

        // Active project is proj-b -> feedback for proj-a is 409 ignored, never touches proj-b.
        {
            let mut st = state.lock().await;
            st.project = Some(project("proj-b", &project_dir("proj-b")));
        }
        let (code, out) = handle_review_feedback(&state, &body).await;
        assert_eq!(code, 409, "{out}");
        assert_eq!(out["ignored"], true);
        assert_eq!(out["reason"], "project_mismatch");
        assert_eq!(out["feedback_project_id"], "proj-a");
        assert_eq!(out["active_project_id"], "proj-b");
        {
            let st = state.lock().await;
            assert_eq!(st.status, HostStatus::Idle);
            assert!(st.turn.is_none() && st.chat.is_empty() && st.last_review.is_none());
        }

        // Matching project_id -> starts revision turn normally.
        body["project_id"] = json!("proj-b");
        let (code, out) = handle_review_feedback(&state, &body).await;
        assert_eq!(
            (code, out["action"].as_str(), out["project_id"].as_str()),
            (200, Some("start_revision_turn"), Some("proj-b"))
        );
        let handle = state.lock().await.turn.take().unwrap();
        handle.await.unwrap();
    }
}
