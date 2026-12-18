// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard agent host: session, stub/model turns (H2), project mounts, chat → MCP tools.

mod ask_user;
mod attachments;
mod compact;
mod context_index;
mod context_view;
mod env_source;
mod exec_test;
mod export_patch;
mod facts;
mod fast_lane;
mod github;
mod github_auth;
mod github_repo;
mod host_ops;
#[cfg(test)]
mod human_routes_tests;
// Shared with petard-control and petard-ui so all three build the same signed string (#778).
#[path = "../../control/src/human_sig.rs"]
#[allow(dead_code)]
mod human_sig;
mod mcp_ext;
mod mount;
mod multiagent;
mod project_fetch;
mod project_store;
mod provider;
mod review_client;
mod review_export;
mod run_control;
#[cfg(test)]
mod run_control_tests;
mod script;
// One environment policy for sandbox commands, shared with petard-control (#772).
#[path = "../../control/src/sandbox_env.rs"]
mod sandbox_env;
mod sweep;
mod terminal;
mod terminal_session;
// Shared with petard-control (`#[path]`): op event text redaction (#855).
#[path = "../../control/src/text_guard.rs"]
#[allow(dead_code)]
mod text_guard;
mod todos;
mod tool_output;
mod toolchain;
mod turn;
mod web_fetch;
mod worker_chat;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Project {
    id: String,
    name: String,
    kind: String,
    /// Toolchain profile id: none | c-gnu | python3 | node22 | rust-stable | go-stable
    toolchain: String,
    /// Sanitized source display string (never contains embedded credentials).
    source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git_branch: Option<String>,
    workspace_path: String,
    mount_status: String,
    mount_note: String,
    #[serde(default)]
    created_at_ms: u64,
    #[serde(default)]
    last_opened_at_ms: u64,
}

impl Project {
    fn to_meta(&self, last_closed_at_ms: Option<u64>) -> project_store::ProjectMeta {
        project_store::ProjectMeta {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind.clone(),
            toolchain: self.toolchain.clone(),
            source_display: self.source.clone(),
            git_branch: self.git_branch.clone(),
            workspace_path: self.workspace_path.clone(),
            mount_status: self.mount_status.clone(),
            mount_note: self.mount_note.clone(),
            created_at_ms: self.created_at_ms,
            last_opened_at_ms: self.last_opened_at_ms,
            last_closed_at_ms,
        }
    }

    fn from_meta(m: project_store::ProjectMeta) -> Self {
        Self {
            id: m.id,
            name: m.name,
            kind: m.kind,
            toolchain: m.toolchain,
            source: m.source_display,
            git_branch: m.git_branch,
            workspace_path: m.workspace_path,
            mount_status: m.mount_status,
            mount_note: m.mount_note,
            created_at_ms: m.created_at_ms,
            last_opened_at_ms: m.last_opened_at_ms,
        }
    }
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

/// Model explanation emitted alongside tool calls during an intermediate round.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RoundExplanation {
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
    /// Gemini `tool_calls[].extra_content`, echoed on later turns. Not shown in the UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<Value>,
    /// `workspace_patch` / `workspace_write`: the edit, capped and scrubbed
    /// (`tool_output::edit_preview`, #982).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<Value>,
    /// Id of the full output in `GET /chat/tool_output?id=`, when it says more than
    /// `output_preview` (#982).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<String>,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatReplyQuote {
    pub author: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatSelectionAttachment {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub code: String,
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
    /// "running" | "segment" | "final" | "steer" | "steer_undelivered" | "review" | "system" |
    /// "stopped" | "error"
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
    pub round_explanations: Vec<RoundExplanation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_steps: Vec<ChatToolStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_resolutions: Vec<GateResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<provider::TokenUsage>,
    /// Facts command this user message invoked: `{ id, invocation, rel_path, args,
    /// expanded_chars }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Value>,
    /// The prompt the model got for a `/command` message (`text` keeps `/slug args`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_text: Option<String>,
    /// Multi-agent worker runs delegated by the Coordinator during this assistant turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegations: Vec<multiagent::AgentSummary>,
    /// The agent's todo list for this turn (`update_todos`, #166): its last call wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<todos::Todo>,
    /// Questions the agent asked in this turn (`ask_user`, #166) and their answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<ask_user::AskCard>,
    /// Optional reply quote attached to a user turn (`↳ Replying to ...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ChatReplyQuote>,
    /// Optional code selection card attached to a user turn (`⌖ Selection · path :start–end`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<ChatSelectionAttachment>,
    /// Files and images sent with a user turn (metadata only; bytes live in the project).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<attachments::ChatAttachment>,
    /// Set on a chat summary (`status: "summary"`): what it replaced and how it was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<compact::CompactionInfo>,
}

impl ChatMessage {
    /// What the model sees for this message in later turns.
    pub(crate) fn model_text(&self) -> &str {
        self.expanded_text.as_deref().unwrap_or(&self.text)
    }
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
            round_explanations: Vec::new(),
            tool_steps: Vec::new(),
            gate_resolutions: Vec::new(),
            usage: None,
            command: None,
            expanded_text: None,
            delegations: Vec::new(),
            todos: Vec::new(),
            asks: Vec::new(),
            reply_to: None,
            selection: None,
            attachments: Vec::new(),
            compaction: None,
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
    /// Prompt tokens from the latest model round. `None` until a completion reports usage.
    last_prompt_tokens: Option<u32>,
    /// The last model round's model, system message and tools: the prompt-cache anchor a
    /// chat summary reuses (`compact`).
    last_request: Option<compact::RequestShape>,
    /// A chat summarize is running (`POST /chat/summarize`); blocks new turns.
    compacting: bool,
    /// Why the last chat summarize failed; cleared by the next success, clear or new chat.
    compaction_error: Option<String>,
    /// Automatic summarize before a request that would pass `compact::auto_limit`.
    auto_compact: compact::AutoCompact,
    /// Model id before composer session overrides. New chat restores this unless pinned.
    model_baseline: String,
    /// Reasoning effort paired with `model_baseline`.
    effort_baseline: String,
    /// Context window override paired with `model_baseline`.
    context_window_baseline: Option<u32>,
    /// When true, New chat keeps the composer session override.
    composer_pinned: bool,
    /// When true, the next turn uses `fast_model` without replacing the session model.
    composer_fast: bool,
    /// Settings > Run: short follow-ups to a live session start on `fast_model` (#378).
    fast_lane_enabled: bool,
    /// The next turn starts in the fast lane. Set at spawn, taken by the turn.
    next_fast_lane: bool,
    /// The current (or last) turn's route, for the status JSON and the composer.
    lane: fast_lane::Lane,
    /// When the last turn finished, for the fast lane's "recent context" rule.
    last_turn_end: Option<std::time::Instant>,
    /// Next turn only. Taken when that turn spawns. Does not change `model`.
    turn_model: Option<String>,
    turn_effort: Option<String>,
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
    /// Trace node ids recorded for this turn's `sweep` runs; attached to `project`.
    turn_sweep_evidence: Vec<String>,
    /// `resolution` from this turn's last `project` call, for the closing message.
    turn_resolution: Option<Value>,
    control: String,
    workspace: PathBuf,
    project: Option<Project>,
    chat: Vec<ChatMessage>,
    /// Each spawned worker's own transcript, keyed by agent id (`researcher-1`). See
    /// `worker_chat`. Cleared with the primary chat.
    worker_chats: std::collections::BTreeMap<String, Vec<ChatMessage>>,
    /// Full outputs of recent tool calls, for chat's "Show full output" (#982).
    tool_outputs: tool_output::Store,
    /// Monotonic id generator for `ChatMessage::id`.
    chat_seq: u64,
    /// Monotonic revision bumped on every mutation to `chat`; drives `GET /chat?since_rev=`.
    chat_rev: u64,
    /// Monotonic revision bumped on every project create/open/close; drives WS `project_state`.
    project_rev: u64,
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
    /// `(turn assistant id, current segment id)` once a mid-turn steer split the assistant
    /// message. The turn keeps its original id; live updates resolve to the segment.
    assistant_segment: Option<(u64, u64)>,
    /// The `ask_user` card the running turn waits on (#166). Answered by `POST /chat/answer`
    /// or a steer; Stop cancels it.
    pending_ask: Option<PendingAsk>,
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
    /// The desktop app's public key: human-only routes ([`human_route`]) must be signed
    /// with its private key, which never enters the sandbox (#778).
    human: Arc<human_sig::Verifier>,
    /// Ordered `POST /events/{agent_state,chat_state,project_state,project_job,facts_changed}` queue; started on first publish.
    publisher: Option<mpsc::UnboundedSender<Publish>>,
    /// Fires once the latest `run_gate` push has been answered by control. A released turn
    /// waits on it so `/events/recent` lists the approval before the call it released.
    gate_ack: Option<oneshot::Receiver<()>>,
    /// B4: async project clone jobs (bounded history; active job carries a cancel channel).
    jobs: std::collections::BTreeMap<String, ProjectJobEntry>,
    /// Last Facts index for the active project (`GET /facts`).
    facts: facts::FactsCache,
    /// External MCP servers a person started for the active project (#165).
    mcp_ext: mcp_ext::Pool,
    /// Background source and guidance index (`GET /index/status`).
    context_index: context_index::IndexState,
    /// The person's GitHub read token (#979). RAM only. Dropped with this state.
    github_read_token: Arc<github_auth::ReadTokenStore>,
    /// Where Fetch may fetch each project from (#1031), by project id: the URL a clone
    /// made here came from, or one the person typed and signed. RAM only, because every
    /// file in the sandbox is the agent's to write (the project's `meta.json` included);
    /// a project with no entry here asks the person to type its URL.
    fetch_origins: std::collections::HashMap<String, String>,
    /// GitHub API base for the read token's user lookup and `github_read`. Production is
    /// `https://api.github.com`.
    github_api_base: String,
    /// Multi-agent Coordinator registry (active workers, single-debugger lease, single-writer lock).
    multiagent: Arc<std::sync::Mutex<multiagent::MultiAgentRegistry>>,
    /// Live `terminal` sessions (#293), scoped by project.
    terminal_sessions: Arc<terminal_session::Store>,
}

const MAX_RETAINED_JOBS: usize = 32;

/// Public status snapshot for an async clone job (`GET /api/project/jobs/:id` and WS `project_job`).
/// Never contains credentials: `source`, `message`, and `error` are always scrubbed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectJob {
    pub(crate) job_id: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) branch: Option<String>,
    pub(crate) depth: u32,
    pub(crate) toolchain: String,
    pub(crate) state: String,
    pub(crate) phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) progress_pct: Option<u8>,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<Project>,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
}

impl ProjectJob {
    fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "succeeded" | "failed" | "cancelled")
    }
}

struct ProjectJobEntry {
    job: ProjectJob,
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

/// One queued `POST /events/{agent_state,chat_state}`. `ack` fires after the push completes.
pub(crate) struct Publish {
    path: &'static str,
    body: Value,
    ack: Option<oneshot::Sender<()>>,
}

/// What `POST /model` may change, taken before it applies so a refused body (a secret,
/// a bad value after valid ones) changes nothing (#168).
struct ModelPostUndo {
    auto_compact: compact::AutoCompact,
    model: provider::ModelConfig,
    model_baseline: String,
    effort_baseline: String,
    context_window_baseline: Option<u32>,
    composer_pinned: bool,
    composer_fast: bool,
    fast_lane_enabled: bool,
    turn_model: Option<String>,
    turn_effort: Option<String>,
}

impl ModelPostUndo {
    fn take(st: &HostState) -> Self {
        Self {
            auto_compact: st.auto_compact,
            model: st.model.clone(),
            model_baseline: st.model_baseline.clone(),
            effort_baseline: st.effort_baseline.clone(),
            context_window_baseline: st.context_window_baseline,
            composer_pinned: st.composer_pinned,
            composer_fast: st.composer_fast,
            fast_lane_enabled: st.fast_lane_enabled,
            turn_model: st.turn_model.clone(),
            turn_effort: st.turn_effort.clone(),
        }
    }

    fn restore(self, st: &mut HostState) {
        st.auto_compact = self.auto_compact;
        st.model = self.model;
        st.model_baseline = self.model_baseline;
        st.effort_baseline = self.effort_baseline;
        st.context_window_baseline = self.context_window_baseline;
        st.composer_pinned = self.composer_pinned;
        st.composer_fast = self.composer_fast;
        st.fast_lane_enabled = self.fast_lane_enabled;
        st.turn_model = self.turn_model;
        st.turn_effort = self.turn_effort;
    }
}

impl HostState {
    fn new(control: String, workspace: PathBuf, model: ModelConfig) -> Self {
        let default_budget = model.max_rounds;
        let model_baseline = model.model.clone();
        let effort_baseline = model.reasoning_effort.clone();
        let context_window_baseline = model.context_window_tokens;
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
            last_prompt_tokens: None,
            last_request: None,
            compacting: false,
            compaction_error: None,
            auto_compact: compact::AutoCompact::from_env(),
            model_baseline,
            effort_baseline,
            context_window_baseline,
            composer_pinned: false,
            composer_fast: false,
            fast_lane_enabled: true,
            next_fast_lane: false,
            lane: fast_lane::Lane::default(),
            last_turn_end: None,
            turn_model: None,
            turn_effort: None,
            build_cache_hits: 0,
            build_cache_misses: 0,
            last_build_ms: 0,
            last_build_cache: None,
            speculative_rebuilds: 0,
            speculative_rebuild_joined: 0,
            rebuilds_this_turn: 0,
            turn_sweep_evidence: Vec::new(),
            turn_resolution: None,
            control,
            workspace,
            project: None,
            chat: Vec::new(),
            worker_chats: Default::default(),
            tool_outputs: Default::default(),
            chat_seq: 0,
            chat_rev: 0,
            project_rev: 0,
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
            assistant_segment: None,
            pending_ask: None,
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
            human: Arc::new(human_sig::Verifier::from_env()),
            publisher: None,
            gate_ack: None,
            jobs: std::collections::BTreeMap::new(),
            facts: facts::FactsCache::default(),
            mcp_ext: mcp_ext::Pool::default(),
            context_index: context_index::IndexState::default(),
            github_read_token: Arc::new(github_auth::ReadTokenStore::new()),
            fetch_origins: std::collections::HashMap::new(),
            github_api_base: "https://api.github.com".to_string(),
            multiagent: Arc::new(std::sync::Mutex::new(
                multiagent::MultiAgentRegistry::default(),
            )),
            terminal_sessions: Arc::new(terminal_session::Store::default()),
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
                // A discard froze the next revision, which waits for the person (#986).
                Some("discard") => Some("proposed"),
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
            "hard_break_on_fix_loop_close": r.hard_break_on_fix_loop_close,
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

    /// Model id the next turn will call: a one-shot, else the fast model, else the session model.
    fn active_model_id(&self) -> &str {
        if let Some(id) = self
            .turn_model
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return id;
        }
        if self.composer_fast {
            let fast = self.model.fast_model.trim();
            if !fast.is_empty() {
                return fast;
            }
        }
        self.model.model.as_str()
    }

    /// The thread changed under the last request (clear, rewind, project switch): its
    /// measured size no longer describes the next one, for the ring, auto-summarize or
    /// `GET /context`.
    fn forget_request_size(&mut self) {
        self.last_prompt_tokens = None;
        self.last_request = None;
    }

    /// Whether a turn for `user_text` starts in the fast lane (#378). Call before
    /// `turn_config`, which takes the one-shot overrides.
    fn fast_lane_for(&self, user_text: &str) -> bool {
        let has_attachments = self
            .chat
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .is_some_and(|m| !m.attachments.is_empty());
        fast_lane::Eligibility {
            enabled: self.fast_lane_enabled,
            distinct_fast_model: self.model.uses_distinct_fast_model(),
            composer_override: self.composer_fast
                || self.composer_pinned
                || self.turn_model.is_some()
                || self.turn_effort.is_some()
                || self.model.model != self.model_baseline
                || self.model.reasoning_effort != self.effort_baseline,
            has_attachments,
            target_live: self.debugger.attached || self.effective_live_targets() > 0,
            last_turn_end: self.last_turn_end,
        }
        .allows(user_text)
    }

    fn turn_config(&mut self) -> ModelConfig {
        let mut model = self.model.clone();
        if self.composer_fast {
            let fast = self.model.fast_model.trim();
            if !fast.is_empty() {
                model.model = fast.to_string();
            }
        }
        if let Some(id) = self.turn_model.take() {
            model.model = id;
        }
        if let Some(effort) = self.turn_effort.take() {
            model.reasoning_effort = effort;
        }
        model
    }

    /// The model a chat summary uses as primary: the session's choice, without consuming a
    /// one-shot override meant for the next turn.
    fn summary_config(&self) -> ModelConfig {
        let mut model = self.model.clone();
        if self.composer_fast {
            let fast = self.model.fast_model.trim();
            if !fast.is_empty() {
                model.model = fast.to_string();
            }
        }
        if let Some(id) = self.turn_model.as_ref() {
            model.model = id.clone();
        }
        model
    }

    /// New chat drops a one-shot override. An unpinned session override returns to the baseline.
    fn clear_chat_overrides(&mut self) {
        self.turn_model = None;
        self.turn_effort = None;
        if !self.composer_pinned {
            self.model.model = self.model_baseline.clone();
            self.model.reasoning_effort = self.effort_baseline.clone();
            self.model.context_window_tokens = self.context_window_baseline;
        }
    }

    /// Public model view plus pin and one-shot fields. Never includes the API key.
    fn model_view(&self) -> Value {
        let mut view = self.model.public_json();
        if let Some(obj) = view.as_object_mut() {
            obj.insert("model_baseline".into(), json!(self.model_baseline));
            obj.insert("model_pinned".into(), json!(self.composer_pinned));
            obj.insert("turn_model".into(), json!(self.turn_model));
            obj.insert("turn_reasoning_effort".into(), json!(self.turn_effort));
            obj.insert("fast_active".into(), json!(self.composer_fast));
            obj.insert("fast_lane".into(), json!(self.fast_lane_enabled));
        }
        view
    }

    /// `scope` is `settings` (missing counts as settings), `session`, or `turn`.
    /// A pin-only body does not rewrite the baseline.
    fn apply_model_post(&mut self, body: &Value) -> Result<(), String> {
        let obj = body
            .as_object()
            .ok_or_else(|| "JSON object required".to_string())?;
        if obj.contains_key("api_key") || obj.contains_key("key") || obj.contains_key("token") {
            return Err("secrets are not accepted on this route".into());
        }
        let scope = match obj.get("scope") {
            None => "settings",
            Some(Value::String(s)) if matches!(s.as_str(), "settings" | "session" | "turn") => {
                s.as_str()
            }
            Some(Value::String(_)) => {
                return Err("scope must be settings, session, or turn".into());
            }
            Some(_) => return Err("scope must be a string".into()),
        };
        let pin = match obj.get("pin") {
            None => None,
            Some(Value::Bool(on)) => Some(*on),
            Some(_) => return Err("pin must be a boolean".into()),
        };
        let fast = match obj.get("fast") {
            None => None,
            Some(Value::Bool(on)) => Some(*on),
            Some(_) => return Err("fast must be a boolean".into()),
        };
        let fast_lane = match obj.get("fast_lane") {
            None => None,
            Some(Value::Bool(on)) => Some(*on),
            Some(_) => return Err("fast_lane must be a boolean".into()),
        };
        if let Some(on) = fast_lane {
            self.fast_lane_enabled = on;
        }
        let touches_config = [
            "provider",
            "model",
            "fast_model",
            "base_url",
            "max_rounds",
            "reasoning_effort",
            "context_window_tokens",
        ]
        .iter()
        .any(|key| obj.contains_key(*key));
        if touches_config {
            match scope {
                "turn" => self.apply_turn_fields(obj)?,
                "session" => self.apply_session_fields(body)?,
                _ => {
                    let sets_model = obj.get("model").is_some_and(Value::is_string);
                    self.model.apply_public(body)?;
                    self.model_baseline = self.model.model.clone();
                    self.effort_baseline = self.model.reasoning_effort.clone();
                    self.context_window_baseline = self.model.context_window_tokens;
                    self.turn_model = None;
                    self.turn_effort = None;
                    if sets_model {
                        self.composer_fast = false;
                    }
                }
            }
        }
        if let Some(on) = pin {
            self.composer_pinned = on;
        }
        if let Some(on) = fast {
            if on && self.model.fast_model.trim().is_empty() {
                return Err("no fast model is configured".into());
            }
            self.composer_fast = on;
        }
        Ok(())
    }

    fn apply_turn_fields(&mut self, obj: &serde_json::Map<String, Value>) -> Result<(), String> {
        for key in ["provider", "fast_model", "base_url", "max_rounds"] {
            if obj.contains_key(key) {
                return Err("turn scope accepts only model and reasoning_effort".into());
            }
        }
        if let Some(value) = obj.get("model") {
            self.turn_model = match value {
                Value::Null => None,
                Value::String(id) => Some(provider::check_model_id(id)?),
                _ => return Err("model must be a string".into()),
            };
        }
        if let Some(value) = obj.get("reasoning_effort") {
            self.turn_effort = match value {
                Value::Null => None,
                Value::String(effort) => Some(provider::check_reasoning_effort(effort)?),
                _ => return Err("reasoning_effort must be a string".into()),
            };
        }
        Ok(())
    }

    fn apply_session_fields(&mut self, body: &Value) -> Result<(), String> {
        let obj = body
            .as_object()
            .ok_or_else(|| "JSON object required".to_string())?;
        let restore_model = obj.get("model").is_some_and(Value::is_null);
        let restore_effort = obj.get("reasoning_effort").is_some_and(Value::is_null);
        let restore_cw = obj.get("context_window_tokens").is_some_and(Value::is_null);
        let mut filtered = body.clone();
        if let Some(copy) = filtered.as_object_mut() {
            if restore_model {
                copy.remove("model");
            }
            if restore_effort {
                copy.remove("reasoning_effort");
            }
            if restore_cw {
                copy.remove("context_window_tokens");
            }
            copy.remove("scope");
            copy.remove("pin");
            copy.remove("fast");
        }
        let still = filtered.as_object().is_some_and(|copy| {
            [
                "provider",
                "model",
                "fast_model",
                "base_url",
                "max_rounds",
                "reasoning_effort",
                "context_window_tokens",
            ]
            .iter()
            .any(|key| copy.contains_key(*key))
        });
        if still {
            self.model.apply_public(&filtered)?;
        }
        if obj.get("model").is_some_and(Value::is_string) {
            self.composer_fast = false;
        }
        if restore_model {
            self.model.model = self.model_baseline.clone();
        }
        if restore_effort {
            self.model.reasoning_effort = self.effort_baseline.clone();
        }
        if restore_cw {
            self.model.context_window_tokens = self.context_window_baseline;
        }
        self.turn_model = None;
        self.turn_effort = None;
        Ok(())
    }

    fn active_context_window_max(&self) -> u32 {
        provider::context_window_tokens(self.active_model_id())
    }

    fn active_context_window_tokens(&self) -> u32 {
        let max = self.active_context_window_max();
        self.model
            .context_window_tokens
            .filter(|&cw| cw > 0)
            .map_or(max, |cw| cw.min(max))
    }

    fn snapshot(&self) -> Value {
        let mut snap = json!({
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
            "route": self.lane.json(self.model.fast_model.trim(), &self.model.model),
            "host_local_mechanical_ops": self.host_local_mechanical_ops,
            "last_context_pack_chars": self.last_context_pack_chars,
            "context_used_tokens": provider::context_used_tokens(
                self.last_prompt_tokens,
                self.last_context_pack_chars,
            ),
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
            // Where Fetch fetches the open project from (#1031); `null` when unrecorded.
            "fetch_origin": self.project.as_ref().and_then(|p| self.fetch_origins.get(&p.id)),
            "chat": self.chat,
            "provider": self.model.label(),
            "provider_ready": self.model.ready(),
            "scripted_enabled": self.model.scripted_enabled(),
            "scripted_pending_steps": self.model.pending_script_steps(),
            "model": self.model.model,
            "reasoning_effort": self.model.reasoning_effort,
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
            "project_rev": self.project_rev,
        });
        let (agents_snap, lease_snap) = self
            .multiagent
            .lock()
            .map(|r| (r.snapshot_agents(), r.snapshot_lease()))
            .unwrap_or_default();
        if let Some(obj) = snap.as_object_mut() {
            obj.insert("agent_id".into(), json!(DEFAULT_AGENT_ID));
            obj.insert("compacting".into(), json!(self.compacting));
            obj.insert("compaction_error".into(), json!(self.compaction_error));
            obj.insert(
                "auto_summarize".into(),
                self.auto_compact.view(self.active_context_window_tokens()),
            );
            obj.insert(
                "context_window_tokens".into(),
                json!(self.active_context_window_tokens()),
            );
            obj.insert(
                "context_window_max_tokens".into(),
                json!(self.active_context_window_max()),
            );
            obj.insert("model_baseline".into(), json!(self.model_baseline));
            obj.insert("model_pinned".into(), json!(self.composer_pinned));
            obj.insert("turn_model".into(), json!(self.turn_model));
            obj.insert("turn_reasoning_effort".into(), json!(self.turn_effort));
            obj.insert("fast_active".into(), json!(self.composer_fast));
            obj.insert("fast_lane".into(), json!(self.fast_lane_enabled));
            obj.insert("agents".into(), json!(agents_snap));
            obj.insert("debugger_lease".into(), json!(lease_snap));
        }
        snap
    }

    /// Saves the open project's chat. A failure is logged and, unless an error already
    /// shows, reported once through `last_error` (#982).
    pub(crate) fn persist_active_chat(&mut self) {
        let Some(proj) = &self.project else {
            return;
        };
        let dir = Path::new(&proj.workspace_path);
        if let Err(e) = project_store::save_project_chat(dir, &self.chat) {
            tracing::warn!(project = %proj.id, "chat not saved: {e:#}");
            if self.last_error.is_none() {
                self.last_error = Some(format!("Chat not saved: {e:#}"));
            }
        }
    }

    pub(crate) fn bump_project_rev(&mut self) -> u64 {
        self.project_rev = self.project_rev.saturating_add(1);
        self.project_rev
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
        let msg = self.new_chat_message(role, text, status, turn_id);
        let id = msg.id;
        self.chat.push(msg);
        id
    }

    /// A fresh primary-agent message with the next id; the caller decides where it goes.
    pub(crate) fn new_chat_message(
        &mut self,
        role: &str,
        text: String,
        status: Option<&str>,
        turn_id: Option<String>,
    ) -> ChatMessage {
        let id = self.next_chat_id();
        ChatMessage {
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
            round_explanations: Vec::new(),
            tool_steps: Vec::new(),
            gate_resolutions: Vec::new(),
            usage: None,
            command: None,
            expanded_text: None,
            delegations: Vec::new(),
            todos: Vec::new(),
            asks: Vec::new(),
            reply_to: None,
            selection: None,
            attachments: Vec::new(),
            compaction: None,
        }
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

    /// The message the turn's live updates land in: the newest assistant segment once a
    /// mid-turn steer split `turn_msg_id`, otherwise `turn_msg_id` itself.
    pub(crate) fn assistant_segment_id(&self, turn_msg_id: u64) -> u64 {
        match self.assistant_segment {
            Some((root, segment)) if root == turn_msg_id => segment,
            _ => turn_msg_id,
        }
    }

    /// Appends a mid-turn steer row. While the turn's assistant message is still a running
    /// shell, it is sealed as a `segment` and a fresh running segment opens below the steer,
    /// so post-steer tool steps, live status, gates and the final reply render after it.
    /// In-flight (running / gated) steps, pending gate pills and usage move to the new segment.
    pub(crate) fn push_steer_msg(&mut self, text: String, turn_id: &str) -> u64 {
        let running = self.chat.iter().rposition(|m| {
            m.role == "assistant"
                && m.status.as_deref() == Some("running")
                && m.turn_id.as_deref() == Some(turn_id)
                && is_turn_shell_text(&m.text)
        });
        let Some(idx) = running else {
            return self.push_chat_msg("user", text, Some("steer"), Some(turn_id.to_string()));
        };
        let prev = &mut self.chat[idx];
        let prev_id = prev.id;
        let shell = if prev.text.starts_with("Running stub") {
            STUB_TURN_PLACEHOLDER
        } else {
            MODEL_TURN_PLACEHOLDER
        };
        let (in_flight, done): (Vec<_>, Vec<_>) = std::mem::take(&mut prev.tool_steps)
            .into_iter()
            .partition(|s| s.status == "running" || s.status == "gated");
        prev.tool_steps = done;
        let (pending_gates, kept_gates): (Vec<_>, Vec<_>) =
            std::mem::take(&mut prev.gate_resolutions)
                .into_iter()
                .partition(|g| {
                    g.op_id.is_none()
                        && in_flight
                            .iter()
                            .any(|s| g.tool.as_deref() == Some(s.name.as_str()))
                });
        prev.gate_resolutions = kept_gates;
        let model = prev.model.clone();
        let usage = prev.usage.take();
        // The turn's todo list stays pinned to its live segment: a steer does not clear it.
        let todos = std::mem::take(&mut prev.todos);
        let finished_work = !prev.tool_steps.is_empty()
            || !prev.thinking.is_empty()
            || !prev.gate_resolutions.is_empty();
        if finished_work {
            prev.status = Some("segment".into());
            prev.text = STEER_SEGMENT_TEXT.into();
        } else {
            // Nothing finished above the steer: move the running segment below it instead of
            // leaving an empty sealed bubble (repeat steers while paused at one gate).
            self.chat.remove(idx);
        }

        let steer_id = self.push_chat_msg("user", text, Some("steer"), Some(turn_id.to_string()));
        let segment_id = self.push_chat_msg(
            "assistant",
            shell.into(),
            Some("running"),
            Some(turn_id.into()),
        );
        if let Some(seg) = self.chat_msg_mut(segment_id) {
            seg.model = model;
            seg.usage = usage;
            seg.tool_steps = in_flight;
            seg.gate_resolutions = pending_gates;
            seg.todos = todos;
        }
        let root = match self.assistant_segment {
            Some((root, current)) if current == prev_id => root,
            _ => prev_id,
        };
        self.assistant_segment = Some((root, segment_id));
        steer_id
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
        self.compacting
            || self.turn.is_some()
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
    let (agents, debugger_lease) = st
        .multiagent
        .lock()
        .map(|r| (r.snapshot_agents(), r.snapshot_lease()))
        .unwrap_or_default();
    let mut body = json!({
        "run": st.run_json(),
        "agents": agents,
        "debugger_lease": debugger_lease,
    });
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

/// Queues `POST /events/project_state {rev, session_id, reason, project}` for control so
/// `/ws` clients synchronize Entry/Workspace transitions immediately.
pub(crate) fn publish_project_state(st: &mut HostState, reason: &str) {
    let body = json!({
        "rev": st.project_rev,
        "session_id": st.session_id,
        "reason": reason,
        "project": st.project,
    });
    ensure_publisher(st);
    if let Some(tx) = &st.publisher {
        let _ = tx.send(Publish {
            path: "/events/project_state",
            body,
            ack: None,
        });
    }
}

/// Queues `POST /events/project_job` for control so `/ws` clients receive live clone progress.
pub(crate) fn publish_project_job(st: &mut HostState, job: &ProjectJob) {
    let body = serde_json::to_value(job).unwrap_or_else(|_| json!({}));
    ensure_publisher(st);
    if let Some(tx) = &st.publisher {
        let _ = tx.send(Publish {
            path: "/events/project_job",
            body,
            ack: None,
        });
    }
}

fn generate_job_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("job-{}-{n}", project_store::now_ms())
}

fn prune_finished_jobs(jobs: &mut std::collections::BTreeMap<String, ProjectJobEntry>) {
    while jobs.len() > MAX_RETAINED_JOBS {
        let oldest = jobs
            .iter()
            .filter(|(_, e)| e.job.is_terminal())
            .min_by_key(|(_, e)| e.job.updated_at_ms)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                jobs.remove(&k);
            }
            None => break,
        }
    }
}

/// Sends every gate event, but only the newest `agent_state` / `chat_state` / `project_state`
/// / `facts_changed`, and coalesces non-terminal `project_job` progress updates.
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
        let last_project = batch
            .iter()
            .rposition(|p| p.path == "/events/project_state");
        let last_job = batch.iter().rposition(|p| p.path == "/events/project_job");
        let last_facts = batch
            .iter()
            .rposition(|p| p.path == "/events/facts_changed");
        for (i, Publish { path, body, ack }) in batch.into_iter().enumerate() {
            let keep = match path {
                "/events/agent_state" => Some(i) == last_agent || body.get("gate").is_some(),
                "/events/chat_state" => Some(i) == last_chat,
                "/events/project_state" => Some(i) == last_project,
                "/events/facts_changed" => Some(i) == last_facts,
                "/events/project_job" => {
                    let terminal = matches!(
                        body.get("state").and_then(Value::as_str),
                        Some("succeeded" | "failed" | "cancelled")
                    );
                    terminal || Some(i) == last_job
                }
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
pub(crate) async fn control_debug(
    surface: &str,
    token: Option<&str>,
    path: &str,
    reason: &str,
) -> bool {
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

/// `host-<boot>-<n>`: unique across host restarts, so the desktop app sees a restarted
/// host as a new session and re-applies the provider and key it holds. A plain counter
/// restarted at `host-1` after every container rebuild, the app thought nothing had
/// changed, and the host silently stayed on the `.env` provider.
fn new_session_id() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let boot = BOOT.get_or_init(|| {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        format!("{ms:x}")
    });
    format!("host-{boot}-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn parse_ephemeral_auth(body: &Value) -> Option<mount::CloneAuth> {
    let auth = body.get("auth")?.as_object()?;
    let token = auth
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let username = auth
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("x-access-token");
    Some(mount::CloneAuth {
        username: username.to_string(),
        token: token.to_string(),
    })
}

/// The credential a clone of `clean_url` uses (#979). A GitHub token that can write
/// (classic, OAuth, app) is refused for every host (#1000 review): a percent-encoded or
/// raw-IP spelling can still reach GitHub. A GitHub repository is cloned with the person's
/// read-only token: one given in the request or the URL must be a fine-grained token
/// ([`github_auth::check_read_token`]); without one, the stored read token is used, or
/// none for a public repository. Another host gets what the request gave, as before: its
/// scope cannot be read from the token.
fn clone_credential(
    clean_url: &str,
    given: Option<mount::CloneAuth>,
    read_token: &github_auth::ReadTokenStore,
) -> std::result::Result<Option<mount::CloneAuth>, String> {
    if given
        .as_ref()
        .is_some_and(|g| github_auth::is_write_capable_token(&g.token))
    {
        return Err(format!(
            "this is a classic or OAuth GitHub token, which can write. {}",
            github_auth::READ_TOKEN_HELP
        ));
    }
    // github.com and www.github.com in any spelling git still reaches them by (case,
    // trailing dot, port) take the read-token rule (#1000 review).
    if !github_repo::is_github_url(clean_url) {
        return Ok(given);
    }
    if let Some(given) = given {
        return match github_auth::check_read_token(given.token.trim()) {
            Ok(()) => Ok(Some(given)),
            Err(why) => Err(format!("{why}. {}", github_auth::READ_TOKEN_HELP)),
        };
    }
    Ok(read_token.current().map(|token| mount::CloneAuth {
        username: "x-access-token".into(),
        token: token.as_str().to_string(),
    }))
}

async fn create_project(
    workspace: &Path,
    body: &Value,
    read_token: &github_auth::ReadTokenStore,
) -> Result<Project> {
    let kind = body
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        kind.as_str(),
        "chat" | "local" | "upload" | "clone" | "github"
    ) {
        return Err(anyhow!(
            "kind must be chat, local, upload, clone, or github"
        ));
    }
    let explicit_name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(64).collect::<String>());
    let raw_source = body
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
    let branch = body
        .get("branch")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let depth = body
        .get("depth")
        .and_then(Value::as_u64)
        .map(|d| d.min(1000) as u32);
    let explicit_auth = parse_ephemeral_auth(body);

    if kind == "local" && raw_source.is_none() {
        return Err(anyhow!(
            "local requires source (directory path inside workspace)"
        ));
    }
    if kind == "upload" && raw_source.is_none() && zip_b64.is_none() {
        return Err(anyhow!(
            "upload requires source (workspace-relative zip path) or zip_base64"
        ));
    }
    if matches!(kind.as_str(), "clone" | "github") && raw_source.is_none() {
        return Err(anyhow!(
            "{kind} requires source (https://... repository URL)"
        ));
    }
    let default_toolchain = if matches!(kind.as_str(), "local" | "upload" | "clone" | "github") {
        "auto"
    } else {
        "none"
    };
    let toolchain_raw = body
        .get("toolchain")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_toolchain);
    let auto_toolchain = toolchain_raw.eq_ignore_ascii_case("auto");
    let mut toolchain = if auto_toolchain {
        "none".to_string()
    } else {
        toolchain::ToolchainProfile::parse(toolchain_raw)?
            .as_str()
            .to_string()
    };

    let mut name = explicit_name.clone().unwrap_or_else(|| "sandbox".into());
    let now = project_store::now_ms();

    let (id, project_root, mount_status, mount_note, workspace_path, source_display) =
        match kind.as_str() {
            "local" => {
                let local_dir =
                    mount::resolve_local_dir(workspace, raw_source.as_deref().unwrap_or(""))?;
                if explicit_name.is_none() {
                    if let Some(base) = local_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                    {
                        name = base.chars().take(64).collect();
                    }
                }
                let id = project_store::generate_project_id(&name);
                let ws_canon =
                    std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
                let rel_display = local_dir
                    .strip_prefix(&ws_canon)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| local_dir.display().to_string());
                let n = mount::count_entries(&local_dir);
                (
                    id,
                    local_dir.clone(),
                    "ready".to_string(),
                    format!("Mapped local directory {rel_display} ({n} files) in place."),
                    local_dir.display().to_string(),
                    Some(rel_display),
                )
            }
            "chat" => {
                let id = project_store::generate_project_id(&name);
                let dest = mount::project_dir(workspace, &id);
                mount::prepare_project_dir(&dest)?;
                (
                    id,
                    dest.clone(),
                    "ready".to_string(),
                    "Agent chat session; empty project dir under /workspace/projects.".to_string(),
                    dest.display().to_string(),
                    None,
                )
            }
            "upload" => {
                let id = project_store::generate_project_id(&name);
                let dest = mount::project_dir(workspace, &id);
                match mount_upload(workspace, &dest, raw_source.as_deref(), zip_b64) {
                    Ok(note) => (
                        id,
                        dest.clone(),
                        "ready".to_string(),
                        note,
                        dest.display().to_string(),
                        raw_source.clone(),
                    ),
                    Err(e) => {
                        let _ = std::fs::create_dir_all(&dest);
                        (
                            id,
                            dest.clone(),
                            "failed".to_string(),
                            format!("Upload mount failed: {e:#}"),
                            dest.display().to_string(),
                            raw_source.clone(),
                        )
                    }
                }
            }
            "clone" | "github" => {
                let parsed = if kind == "github" {
                    mount::validate_github_url(raw_source.as_deref().unwrap_or(""))?
                } else {
                    mount::validate_clone_url(raw_source.as_deref().unwrap_or(""))?
                };
                let effective_auth = clone_credential(
                    &parsed.clean_url,
                    explicit_auth.or(parsed.inline_auth),
                    read_token,
                )
                .map_err(|e| anyhow!(e))?;
                let clean_url = parsed.clean_url;
                let id = project_store::generate_project_id(&name);
                let dest = mount::project_dir(workspace, &id);
                match mount::clone_repo(
                    &clean_url,
                    &dest,
                    branch.as_deref(),
                    depth,
                    effective_auth.as_ref(),
                )
                .await
                {
                    Ok(()) => {
                        let n = mount::count_entries(&dest);
                        (
                            id,
                            dest.clone(),
                            "ready".to_string(),
                            format!("Cloned {clean_url} ({n} files)."),
                            dest.display().to_string(),
                            Some(clean_url),
                        )
                    }
                    Err(e) => {
                        let _ = std::fs::create_dir_all(&dest);
                        let scrubbed = mount::strip_secret(
                            &format!("{e:#}"),
                            effective_auth.as_ref().map(|a| a.token.as_str()),
                        );
                        (
                            id,
                            dest.clone(),
                            "failed".to_string(),
                            format!("Clone failed: {scrubbed}"),
                            dest.display().to_string(),
                            Some(clean_url),
                        )
                    }
                }
            }
            _ => unreachable!(),
        };

    if auto_toolchain && project_root.is_dir() {
        toolchain = project_store::detect_toolchain(&project_root).to_string();
    }

    let project = Project {
        id,
        name,
        kind,
        toolchain,
        source: source_display,
        git_branch: branch,
        workspace_path,
        mount_status,
        mount_note,
        created_at_ms: now,
        last_opened_at_ms: now,
    };
    let meta = project.to_meta(None);
    if project_root.is_dir() {
        project_store::save_project_meta(&project_root, &meta)?;
    }
    let _ = project_store::sync_registry(workspace, Some(&meta), None);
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
    st.assistant_segment = None;
    // A question an earlier turn never got an answer to (the turn was aborted) is closed.
    st.pending_ask = None;
    for card in st.chat.iter_mut().flat_map(|m| m.asks.iter_mut()) {
        if card.is_open() {
            card.cancelled = true;
        }
    }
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
    let fast = st.model.ready() && st.fast_lane_for(&user_text);
    st.next_fast_lane = fast;
    st.lane = fast_lane::Lane::start(fast);
    if fast {
        let fast_model = st.model.fast_model.trim().to_string();
        tracing::info!(model = %fast_model, "fast lane: short follow-up starts on the fast model");
        if let Some(msg) = assistant_msg_id.and_then(|id| st.chat_msg_mut(id)) {
            msg.model = Some(fast_model);
        }
    }
    let model = st.turn_config();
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

const MODEL_TURN_PLACEHOLDER: &str = "Running model turn...";
const STUB_TURN_PLACEHOLDER: &str = "Running stub turn...";
/// Text of an assistant segment sealed by a mid-turn steer (`status: segment`).
pub(crate) const STEER_SEGMENT_TEXT: &str = "Steered; continuing below.";

fn is_turn_shell_text(text: &str) -> bool {
    text.starts_with("Running stub") || text.starts_with("Running model")
}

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
        let model_name = st.active_model_id().to_string();
        if let Some(msg) = st.chat_msg_mut(id) {
            msg.model = Some(model_name);
        }
    }
    id
}

/// The in-flight turn's assistant placeholder. Review feedback or steer messages can land
/// after it, so it is not always the last message.
pub(crate) fn last_turn_placeholder(chat: &mut [ChatMessage]) -> Option<&mut ChatMessage> {
    chat.iter_mut()
        .rev()
        .find(|m| m.role == "assistant" && is_turn_shell_text(&m.text))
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
    /// Reject while the turn stops: kept in chat with a note that no revision turn
    /// started (#982).
    RecordWhileStopping,
}

impl ReviewAction {
    fn as_str(self) -> &'static str {
        match self {
            ReviewAction::InjectNextRound => "inject_next_round",
            ReviewAction::StartRevisionTurn => "start_revision_turn",
            ReviewAction::EndTurn => "end_turn",
            ReviewAction::Record => "record",
            ReviewAction::RecordWhileStopping => "record_while_stopping",
        }
    }
}

fn review_action(decision: Decision, status: HostStatus, can_revise: bool) -> ReviewAction {
    let running = matches!(status, HostStatus::Starting | HostStatus::Running);
    match decision {
        Decision::Reject if running => ReviewAction::InjectNextRound,
        Decision::Reject if status == HostStatus::Stopping => ReviewAction::RecordWhileStopping,
        Decision::Reject if can_revise => ReviewAction::StartRevisionTurn,
        Decision::Approve if running => ReviewAction::EndTurn,
        // A discard is the person's edit (#986); it owes the agent no revision turn.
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

fn check_chat_project_ready(project: Option<&Project>) -> Result<(), String> {
    let Some(p) = project else {
        return Err("no active project; create or open one first".to_string());
    };
    if !matches!(
        p.kind.as_str(),
        "chat" | "local" | "upload" | "clone" | "git" | "github"
    ) {
        return Err(format!("unsupported project kind for chat: {}", p.kind));
    }
    if p.mount_status != "ready" && p.mount_status != "sandbox_ready" {
        return Err(format!(
            "active project mount_status is {}; need ready",
            p.mount_status
        ));
    }
    Ok(())
}

/// The longest run of consecutive backticks in `text`.
fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// A human review decision in the thread (`status: review`): Reject feedback (role user)
/// or an Approve note (role system). A rewind never cuts one out.
fn is_review_record(m: &ChatMessage) -> bool {
    m.status.as_deref() == Some("review")
}

/// A prompt that Retry or edit-and-resend may rewind to: one the user wrote to the primary
/// agent: not a steer, and not review feedback (`status: review`), which
/// also arrives as a user message but belongs to the review loop.
fn is_rewind_target(m: &ChatMessage) -> bool {
    m.role == "user"
        && m.agent_id == DEFAULT_AGENT_ID
        && !m
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("steer") || s == "review")
}

/// Atomic `POST /chat`: validates, appends user + running assistant placeholder, and spawns
/// the turn under a single `HostState` lock so concurrent sends can never race or orphan.
/// `command: { id, args? }` (or a leading `/slug args` naming an enabled Facts command) is
/// recorded as `/slug args` and the turn runs on the expanded prompt.
async fn handle_chat_post(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    // Retry and edit-and-resend (#269): `rewind_to` names an earlier prompt. It and every
    // message after it leave the thread, and this message takes its place. Without a
    // `message` the prompt goes out again as written. Either way it keeps its reply quote,
    // selection and attachments unless the body brings its own.
    let rewind_to = body.get("rewind_to").and_then(Value::as_u64);
    let rewind_src: Option<ChatMessage> = match rewind_to {
        None => None,
        Some(id) => {
            let st = state.lock().await;
            let at = st
                .chat
                .iter()
                .position(|m| m.id == id)
                .filter(|&i| is_rewind_target(&st.chat[i]));
            // Review feedback after the prompt is a human gate's record: a rewind must not
            // cut it out of the thread.
            if at.is_some_and(|at| st.chat[at + 1..].iter().any(is_review_record)) {
                return (
                    409,
                    json!({ "ok": false, "error": "rewind_past_review", "rewind_to": id }),
                );
            }
            match at.map(|i| &st.chat[i]) {
                Some(m) => Some(m.clone()),
                _ => {
                    return (
                        404,
                        json!({ "ok": false, "error": "rewind_target_not_found", "rewind_to": id }),
                    )
                }
            }
        }
    };
    let message = body
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| rewind_src.as_ref().map(|m| m.text.as_str()));
    let command = body.get("command").filter(|v| !v.is_null());
    if message.is_none() && command.is_none() {
        return (400, json!({ "ok": false, "error": "message required" }));
    }
    let agent_id = match validate_agent_id(body) {
        Ok(id) => id,
        Err(err) => return err,
    };
    let expansion = if command.is_some() || message.is_some_and(|m| m.starts_with('/')) {
        match facts::resolve_command(state, message, command).await {
            Ok(x) => x,
            Err(reply) => return reply,
        }
    } else {
        None
    };
    let text = match &expansion {
        Some(x) => x.display.clone(),
        None => message.unwrap_or_default().to_string(),
    };
    let reply_to: Option<ChatReplyQuote> = body
        .get("reply_to")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .or_else(|| rewind_src.as_ref().and_then(|m| m.reply_to.clone()))
        .filter(|q: &ChatReplyQuote| !q.snippet.trim().is_empty());
    let selection: Option<ChatSelectionAttachment> = body
        .get("selection")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .or_else(|| rewind_src.as_ref().and_then(|m| m.selection.clone()))
        .filter(|s: &ChatSelectionAttachment| !s.path.trim().is_empty());
    let mut turn_text = expansion
        .as_ref()
        .map(|x| x.prompt.clone())
        .unwrap_or_else(|| text.clone());
    if reply_to.is_some() || selection.is_some() {
        let mut prefix = String::new();
        if let Some(q) = reply_to.as_ref() {
            prefix.push_str(&format!("[Replying to {}: \"{}\"]\n", q.author, q.snippet));
        }
        if let Some(sel) = selection.as_ref() {
            // A fence longer than any backtick run in the code, so the code cannot close it.
            let fence = "`".repeat(longest_backtick_run(&sel.code).max(2) + 1);
            prefix.push_str(&format!(
                "[Selection {}:{}–{}]\n{fence}\n{}\n{fence}\n",
                sel.path, sel.start_line, sel.end_line, sel.code
            ));
        }
        prefix.push_str(&turn_text);
        turn_text = prefix;
    }

    let mut st = state.lock().await;
    if let Err(err) = check_chat_project_ready(st.project.as_ref()) {
        return (400, json!({ "ok": false, "error": err }));
    }
    if st.model.wants_live() && !st.model.ready() {
        return (
            400,
            json!({
                "ok": false,
                "error": "live model provider selected but no API key is set",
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

    // Attachments: validated and staged in the project before anything is recorded, so a
    // rejected file leaves no user message behind and the composer keeps its draft.
    let attached = match body.get("attachments") {
        // A rewound prompt's files are already in the project.
        None | Some(Value::Null)
            if rewind_src
                .as_ref()
                .is_some_and(|m| !m.attachments.is_empty()) =>
        {
            let src = rewind_src
                .as_ref()
                .map(|m| m.attachments.clone())
                .unwrap_or_default();
            if let Some(p) = st.project.as_ref() {
                let root = std::path::PathBuf::from(&p.workspace_path);
                turn_text.push_str(&attachments::model_text(
                    &root,
                    &src,
                    st.model.supports_vision(),
                ));
            }
            src
        }
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => {
            let root = match st.project.as_ref() {
                Some(p) => std::path::PathBuf::from(&p.workspace_path),
                None => return (400, json!({ "ok": false, "error": "no_project" })),
            };
            match attachments::accept(&root, raw) {
                Ok(list) => {
                    turn_text.push_str(&attachments::model_text(
                        &root,
                        &list,
                        st.model.supports_vision(),
                    ));
                    list
                }
                Err(e) => {
                    return (
                        400,
                        json!({
                            "ok": false,
                            "error": "attachment_rejected",
                            "message": e.message,
                            "index": e.index,
                        }),
                    )
                }
            }
        }
    };

    // Everything is checked: only now does the rewind cut the thread.
    let dropped = match rewind_to {
        None => Vec::new(),
        Some(id) => match st.chat.iter().position(|m| m.id == id) {
            // Feedback can land between the first check and here: check again under this lock.
            Some(at) if st.chat[at + 1..].iter().any(is_review_record) => {
                return (
                    409,
                    json!({ "ok": false, "error": "rewind_past_review", "rewind_to": id }),
                );
            }
            Some(at) => {
                // The replayed history changes, so the last prompt size no longer holds.
                st.forget_request_size();
                st.chat.split_off(at)
            }
            None => {
                return (
                    409,
                    json!({ "ok": false, "error": "rewind_target_not_found", "rewind_to": id }),
                )
            }
        },
    };
    let rewound = dropped.len();
    let model_ready = st.model.ready();
    let user_msg_id = st.push_chat_msg("user", text.clone(), None, None);
    if let Some(m) = st.chat_msg_mut(user_msg_id) {
        if let Some(x) = &expansion {
            m.command = Some(x.summary());
            m.expanded_text = Some(turn_text.clone());
        } else if reply_to.is_some() || selection.is_some() || !attached.is_empty() {
            m.expanded_text = Some(turn_text.clone());
        }
        m.reply_to = reply_to;
        m.selection = selection;
        m.attachments = attached;
    }
    let assistant_msg_id = push_turn_placeholder(&mut st, model_ready);
    if !spawn_chat_turn_locked(&mut st, state, turn_text, Some(assistant_msg_id)) {
        st.chat
            .retain(|m| m.id != user_msg_id && m.id != assistant_msg_id);
        st.chat.extend(dropped);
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
        if let Some(x) = &expansion {
            obj.insert("command".into(), x.summary());
        }
        obj.insert("message_id".into(), json!(user_msg_id));
        obj.insert("assistant_message_id".into(), json!(assistant_msg_id));
        obj.insert("turn_id".into(), json!(turn_id));
        obj.insert("agent_id".into(), json!(agent_id));
        obj.insert("rev".into(), json!(rev));
        if rewind_to.is_some() {
            obj.insert("rewound_messages".into(), json!(rewound));
        }
    }
    (200, out)
}

/// `GET /chat/attachment?id=att-...`: the bytes of a file or image sent with a chat message
/// (base64 JSON). Only attachments recorded on a message in the active thread are served.
async fn handle_chat_attachment(state: &Arc<Mutex<HostState>>, query: &str) -> (u16, Value) {
    let Some(id) = query_param(query, "id").filter(|s| !s.is_empty()) else {
        return (400, json!({ "ok": false, "error": "id required" }));
    };
    let (meta, root) = {
        let st = state.lock().await;
        let meta = st
            .chat
            .iter()
            .flat_map(|m| m.attachments.iter())
            .find(|a| a.id == id)
            .cloned();
        let root = st
            .project
            .as_ref()
            .map(|p| std::path::PathBuf::from(&p.workspace_path));
        (meta, root)
    };
    let (Some(meta), Some(root)) = (meta, root) else {
        return (404, json!({ "ok": false, "error": "not_found" }));
    };
    match attachments::read_bytes(&root, &meta) {
        Some(bytes) => (
            200,
            json!({
                "ok": true,
                "id": meta.id,
                "label": meta.label,
                "media_type": meta.media_type,
                "bytes": bytes.len(),
                "data": attachments::base64_encode(&bytes),
            }),
        ),
        None => (410, json!({ "ok": false, "error": "gone", "id": meta.id })),
    }
}

/// `POST /chat/clear`: starts a fresh thread in the active project (composer `New` / `/new`).
/// The project, its files and its mount stay as they are.
async fn handle_chat_clear(state: &Arc<Mutex<HostState>>) -> (u16, Value) {
    let mut st = state.lock().await;
    if st.project.is_none() {
        return (409, json!({ "ok": false, "error": "no_project" }));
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
    st.chat.clear();
    st.worker_chats.clear();
    st.clear_chat_overrides();
    // Nothing is replayed any more: the ring falls back to the context pack estimate.
    st.forget_request_size();
    st.compaction_error = None;
    st.bump_chat_rev();
    st.persist_active_chat();
    publish_chat_state(&mut st);
    (
        200,
        json!({
            "ok": true,
            "rev": st.chat_rev,
            "session_id": st.session_id,
            "project": st.project,
            "provider": st.model.label(),
            "provider_ready": st.model.ready(),
        }),
    )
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
    // A steer while the agent waits on a question answers it with the steer's text (#166),
    // so a steer never queues behind a question.
    if let Some(pending) = st.pending_ask.take() {
        let answers = ask_user::free_text_answers(&pending.questions, &text);
        st.resolve_ask(pending, answers);
        st.model.script_ctl.signal(script::ScriptEvent::Answer);
        let rev = st.bump_chat_rev();
        publish_chat_state(&mut st);
        return (
            200,
            json!({ "ok": true, "accepted": "answer", "turn_id": req_turn_id, "rev": rev }),
        );
    }
    let msg_id = st.push_steer_msg(text.clone(), &req_turn_id);
    st.push_steer_inbox(text, Some(msg_id));
    st.model.script_ctl.signal(script::ScriptEvent::Steer);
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

/// The `ask_user` call a running turn waits on.
pub(crate) struct PendingAsk {
    pub call_id: String,
    pub questions: Vec<ask_user::AskQuestion>,
    pub tx: tokio::sync::oneshot::Sender<serde_json::Map<String, Value>>,
}

impl HostState {
    /// The card of `call_id`, wherever a steer left it (sealed segments included).
    pub(crate) fn ask_card_mut(&mut self, call_id: &str) -> Option<&mut ask_user::AskCard> {
        self.chat
            .iter_mut()
            .rev()
            .flat_map(|m| m.asks.iter_mut())
            .find(|c| c.call_id == call_id)
    }

    /// Records the answers on the card and wakes the waiting tool call.
    pub(crate) fn resolve_ask(
        &mut self,
        pending: PendingAsk,
        answers: serde_json::Map<String, Value>,
    ) {
        if let Some(card) = self.ask_card_mut(&pending.call_id) {
            card.answers = Some(answers.clone());
        }
        let _ = pending.tx.send(answers);
    }
}

/// `POST /chat/answer` `{ call_id, answers }`: the person answers the agent's open question.
/// Only the app calls it; the agent has no tool that can.
async fn handle_chat_answer(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let call_id = body.get("call_id").and_then(Value::as_str).unwrap_or("");
    let mut st = state.lock().await;
    let Some(pending) = st.pending_ask.take() else {
        return (409, json!({ "ok": false, "error": "no_open_question" }));
    };
    if pending.call_id != call_id {
        let open = pending.call_id.clone();
        st.pending_ask = Some(pending);
        return (
            409,
            json!({ "ok": false, "error": "stale_question", "open_call_id": open }),
        );
    }
    let answers = match ask_user::check_answers(&pending.questions, body) {
        Ok(a) => a,
        Err(e) => {
            st.pending_ask = Some(pending);
            return (400, json!({ "ok": false, "error": e }));
        }
    };
    st.resolve_ask(pending, answers);
    st.model.script_ctl.signal(script::ScriptEvent::Answer);
    let rev = st.bump_chat_rev();
    publish_chat_state(&mut st);
    (200, json!({ "ok": true, "rev": rev }))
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
        "from_rev": fb.from_rev,
        "constraint_id": fb.constraint_id,
        "action": action.as_str(),
    }));
    let role = match decision {
        Decision::Reject => "user",
        Decision::Approve | Decision::Discard => "system",
    };
    let active_turn_id = st.run.turn_id.clone();
    let fb_msg_id = st.push_chat_msg(role, message.clone(), Some("review"), active_turn_id);
    // After a discard the next revision is proposed and still waits for the person.
    if decision != Decision::Discard {
        st.run.proposed = false;
        if st.run.state == RunState::AwaitingReview {
            st.run.state = RunState::Idle;
        }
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
        ReviewAction::RecordWhileStopping => {
            st.push_chat_msg(
                "system",
                "The turn was stopping, so this rejection started no revision turn. Send a \
                 message to have the agent revise."
                    .into(),
                Some("review"),
                None,
            );
        }
    }
    st.model
        .script_ctl
        .signal(script::ScriptEvent::ReviewDecision);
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
    let (surface, token) = {
        let st = state.lock().await;
        (st.surface_url.clone(), st.host_token.clone())
    };
    let head = workspace_fs::git_head(Path::new(&project.workspace_path));
    let payload = review_client::session_payload(
        &project.id,
        &project.workspace_path,
        &project.kind,
        head.as_deref(),
    );
    let result = review_client::register_session(&surface, &payload, token.as_deref()).await;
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
        // The live diff in Review misses this write until the next one lands (#982).
        tracing::warn!(%path, "review touch failed; the live diff is stale: {e:#}");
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
        if let Ok(reg) = st.multiagent.lock() {
            reg.cancel_all();
        }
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
    multiagent::sync_control_lease(
        &surface,
        token.as_deref(),
        json!({ "action": "release", "force": true }),
    )
    .await;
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

/// `GET /chat/tool_output?id=`: the full output of a tool call in the open project's chat
/// (a step of it, or of one of its agents, names `id`). Anything else is 404 (#982).
fn tool_output_reply(st: &HostState, id: &str) -> (u16, Value) {
    let named = |msgs: &[ChatMessage]| {
        msgs.iter()
            .flat_map(|m| &m.tool_steps)
            .any(|s| s.output_ref.as_deref() == Some(id))
    };
    let in_chat = !id.is_empty() && (named(&st.chat) || st.worker_chats.values().any(|c| named(c)));
    let project = st.project.as_ref().map(|p| p.id.as_str());
    match project
        .filter(|_| in_chat)
        .and_then(|p| st.tool_outputs.get(id, p))
    {
        Some(text) => (200, json!({ "ok": true, "id": id, "text": text })),
        None => (404, json!({ "ok": false, "error": "not_found", "id": id })),
    }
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

/// `POST /run/policy`: host-wide turn policy; applies from the next fix-loop check.
async fn handle_run_policy(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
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
    let Some(hard_break) = body
        .get("hard_break_on_fix_loop_close")
        .and_then(Value::as_bool)
    else {
        return bad("hard_break_on_fix_loop_close must be true or false");
    };
    let mut st = state.lock().await;
    if let Some(reply) = st.run.cached_reply(request_id) {
        return reply;
    }
    st.run.hard_break_on_fix_loop_close = hard_break;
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

fn github_human_route(path: &str) -> Option<github_auth::SessionRoute> {
    match path {
        "/github/session" | "/api/github/session" => Some(github_auth::SessionRoute::Session),
        "/github/status" | "/api/github/status" => Some(github_auth::SessionRoute::Status),
        _ => None,
    }
}

/// `DELETE /projects/:id`, or its `/api/projects/:id` alias (#970): the project id it names.
fn route_project_delete<'a>(method: &str, path: &'a str) -> Option<&'a str> {
    if method != "DELETE" {
        return None;
    }
    path.strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))
}

/// Human-only routes on this API (#778): they run only with the desktop app's signature.
/// Each test mirrors the router in `handle_http`, so no spelling of the action skips it.
/// - model settings: `POST /model` (can point `base_url` anywhere the stored key is then
///   sent), `/model/key`, `/model/test` (sends the key to the configured endpoint);
/// - Export of an approved revision: `POST /projects/:id/export` (#978);
/// - Fetch with the person's read token: `POST /projects/:id/fetch` (#1031);
/// - the GitHub read token hand-off (#979; any method but `GET`);
/// - deleting a project: `DELETE /projects/:id` and its `/api` alias (#970);
/// - starting or stopping an external MCP server: `POST /facts/mcp/servers/{name}`.
fn human_route(method: &str, path: &str) -> bool {
    (method == "POST"
        && matches!(
            path,
            "/model"
                | "/model/key"
                | "/model/test"
                // Pause, stop and step the agent; set how far it may run unattended.
                // `/start` and `/stop` are the older attach and cancel: `/stop` does what
                // `/run/control` stop does.
                | "/start"
                | "/stop"
                | "/run/control"
                | "/run/mode"
                | "/run/policy"
                // Drops the conversation the person is reviewing.
                | "/chat/clear"
                // The person's answer to the agent's `ask_user` question.
                | "/chat/answer"
        ))
        || route_project_delete(method, path).is_some()
        || review_export::route_export(method, path).is_some()
        || project_fetch::route_fetch(method, path).is_some()
        || (method != "GET" && github_human_route(path).is_some())
        || (method == "POST" && path.starts_with("/facts/mcp/servers/"))
}

/// `POST /project` that clones (`clone`, `github`, or any kind but the three that fetch
/// nothing): only the person may start it, because petard-host clones a GitHub URL with
/// their read token, and an agent's unsigned request could otherwise pull any private
/// repository the token reads into the sandbox (#1031 review). Chat, local and upload
/// projects stay unsigned; a body that is not JSON counts as a clone.
fn project_create_is_human(method: &str, path: &str, body: &[u8]) -> bool {
    if method != "POST" || path != "/project" {
        return false;
    }
    let kind = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("kind").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    !matches!(kind.as_str(), "chat" | "local" | "upload")
}

/// Checks the signature on a [`human_route`]. The desktop app may reach the route directly
/// or through petard-control's proxy (`/api/host/*`, `/api/projects/*`, `/api/github/*`,
/// `/api/facts/*`), which strips the prefix it signed; those prefixed forms name this same
/// action, so a signature over any of them is accepted here, and only here.
fn authorize_human(
    verifier: &human_sig::Verifier,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    headers: &std::collections::HashMap<String, String>,
) -> std::result::Result<(), (u16, Value)> {
    let targets: Vec<String> = [String::new(), "/api".into(), "/api/host".into()]
        .iter()
        .map(|prefix| human_sig::path_and_query(&format!("{prefix}{path}"), query))
        .collect();
    verifier
        .verify(
            method,
            &targets,
            body,
            |name| headers.get(name).cloned(),
            human_sig::now_secs(),
        )
        .map_err(|r| (r.status, r.json()))
}

/// `POST /review/feedback` tells the agent a person approved or rejected a revision, so it
/// must carry that person's decision: petard-control forwards the desktop app's signed
/// approve, force-approve or reject request (`human_request` plus the signature headers),
/// and the feedback's decision and revision must be the ones that request names. A body
/// the sandbox made up has no such signature (#778).
fn authorize_review_feedback(
    verifier: &human_sig::Verifier,
    body: &Value,
    headers: &std::collections::HashMap<String, String>,
) -> std::result::Result<(), (u16, Value)> {
    verifier
        .verify_review_feedback(
            body,
            |name| headers.get(name).cloned(),
            human_sig::now_secs(),
        )
        .map_err(|r| (r.status, r.json()))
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

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
/// `POST /chat` carries base64 attachments (8 MiB of files is about 10.7 MiB encoded).
const MAX_CHAT_BODY_BYTES: usize = 12 * 1024 * 1024;

/// Reads HTTP request headers up to `\r\n\r\n`, returning `(head_bytes, body_prefix)`.
/// Returns `Ok(None)` if the peer closed before sending any bytes.
async fn read_http_head(stream: &mut TcpStream) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = buf[..sep + 4].to_vec();
            let prefix = buf[sep + 4..].to_vec();
            return Ok(Some((head, prefix)));
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            anyhow::bail!("HTTP header too large");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some((buf, Vec::new())));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn read_http_body_bounded(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_len: usize,
    max: usize,
) -> std::result::Result<Vec<u8>, (u16, Value)> {
    if content_len > max {
        return Err((
            413,
            json!({
                "ok": false,
                "error": "payload_too_large",
                "max_bytes": max,
            }),
        ));
    }
    if content_len == 0 {
        return Ok(Vec::new());
    }
    let mut body = prefix;
    if body.len() >= content_len {
        body.truncate(content_len);
        return Ok(body);
    }
    let mut tmp = [0u8; 8192];
    while body.len() < content_len {
        let want = (content_len - body.len()).min(tmp.len());
        let n = match stream.read(&mut tmp[..want]).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                return Err((
                    400,
                    json!({ "ok": false, "error": "read_failed", "detail": e.to_string() }),
                ));
            }
        };
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(body)
}

#[cfg(test)]
async fn read_http_message(stream: &mut TcpStream, max: usize) -> Result<Vec<u8>> {
    let Some((head, prefix)) = read_http_head(stream).await? else {
        return Ok(Vec::new());
    };
    let headers = parse_http_headers(&head);
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if head.len().saturating_add(content_len) > max {
        anyhow::bail!("HTTP request too large");
    }
    let body = read_http_body_bounded(stream, prefix, content_len, max)
        .await
        .map_err(|(_, v)| anyhow!("{v}"))?;
    let mut raw = Vec::with_capacity(head.len() + body.len());
    raw.extend_from_slice(&head);
    raw.extend_from_slice(&body);
    Ok(raw)
}

struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetAction {
    Ask,
    KeepFrozen,
    Kill,
}

fn parse_target_action(body: &Value) -> std::result::Result<TargetAction, (u16, Value)> {
    let raw = body
        .get("target_action")
        .and_then(Value::as_str)
        .unwrap_or("ask")
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "" | "ask" => Ok(TargetAction::Ask),
        "keep_frozen" | "keep" => Ok(TargetAction::KeepFrozen),
        "kill" => Ok(TargetAction::Kill),
        other => Err((
            400,
            json!({
                "ok": false,
                "error": "bad_request",
                "detail": format!("target_action must be ask, keep_frozen, or kill (got {other:?})"),
            }),
        )),
    }
}

async fn enforce_target_action(
    state: &Arc<Mutex<HostState>>,
    action: TargetAction,
) -> std::result::Result<(), (u16, Value)> {
    let (live_n, live_ids, surface, token) = {
        let st = state.lock().await;
        (
            st.effective_live_targets(),
            st.effective_live_target_ids(),
            st.surface_url.clone(),
            st.host_token.clone(),
        )
    };
    if live_n == 0 {
        return Ok(());
    }
    match action {
        TargetAction::Ask => Err((
            409,
            json!({
                "ok": false,
                "error": "live_targets_active",
                "live_targets": live_n,
                "live_target_ids": live_ids,
                "allowed_actions": ["keep_frozen", "kill"],
            }),
        )),
        TargetAction::KeepFrozen => {
            let _ =
                control_debug(&surface, token.as_deref(), "/api/debug/interrupt", "pause").await;
            Ok(())
        }
        TargetAction::Kill => {
            let ok = control_debug(&surface, token.as_deref(), "/api/debug/reset", "reset").await;
            if ok {
                let mut st = state.lock().await;
                st.debugger = DebuggerBrief::default();
                st.live_targets_count = Some(0);
                st.live_target_ids.clear();
            }
            Ok(())
        }
    }
}

async fn handle_projects_list(state: &Arc<Mutex<HostState>>) -> (u16, Value) {
    let (workspace, active_id, project_rev) = {
        let st = state.lock().await;
        (
            st.workspace.clone(),
            st.project.as_ref().map(|p| p.id.clone()),
            st.project_rev,
        )
    };
    let projects = project_store::sync_registry(&workspace, None, None);
    (
        200,
        json!({
            "ok": true,
            "project_rev": project_rev,
            "active_project_id": active_id,
            "projects": projects,
        }),
    )
}

async fn activate_created_project(state: &Arc<Mutex<HostState>>, project: Project) -> (u16, Value) {
    let mut st = state.lock().await;
    // A clone made here, under a new id: Fetch may update its origin/* from that URL only.
    if matches!(project.kind.as_str(), "clone" | "github") && project.mount_status == "ready" {
        if let Some(url) = project
            .source
            .as_deref()
            .filter(|u| u.starts_with("https://"))
        {
            st.fetch_origins.insert(project.id.clone(), url.to_string());
        }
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
    st.persist_active_chat();
    st.chat.clear();
    st.worker_chats.clear();
    st.forget_request_size();
    st.bump_chat_rev();
    st.bump_project_rev();
    let ok = project.mount_status == "ready" || project.mount_status == "sandbox_ready";
    // Servers belong to the project they were enabled for.
    st.mcp_ext.clear();
    st.project = Some(project.clone());
    st.review_session = None;
    if st.turn.is_none() && st.run.clear_for_project() {
        st.last_review = None;
        st.turn_inbox.clear();
        st.review_stop = None;
        publish_run(&mut st, None);
    }
    st.persist_active_chat();
    publish_chat_state(&mut st);
    publish_project_state(&mut st, "created");
    if ok {
        let (state_bg, mounted) = (Arc::clone(state), project.clone());
        tokio::spawn(async move {
            if let Err(e) = register_review_session(&state_bg, &mounted).await {
                tracing::warn!(project = %mounted.id, "review session not registered: {e:#}");
            }
        });
        context_index::kick(Arc::clone(state));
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
            "project_rev": st.project_rev,
            "provider": st.model.label(),
            "provider_ready": st.model.ready(),
        }),
    )
}

async fn handle_project_create(state: &Arc<Mutex<HostState>>, body_json: &Value) -> (u16, Value) {
    let is_async = body_json
        .get("async")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kind = body_json
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if is_async && matches!(kind.as_str(), "clone" | "github") {
        return handle_project_create_async(state, body_json, kind).await;
    }

    let target_action = match parse_target_action(body_json) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    let workspace = {
        let st = state.lock().await;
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
        st.workspace.clone()
    };
    if let Err(reply) = enforce_target_action(state, target_action).await {
        return reply;
    }
    let read_token = Arc::clone(&state.lock().await.github_read_token);
    match create_project(&workspace, body_json, &read_token).await {
        Ok(project) => activate_created_project(state, project).await,
        Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
    }
}

/// Validates and starts an asynchronous `clone`/`github` job, returning `202 Accepted`.
/// Progress streams over WS `project_job` and is pollable via `GET /api/project/jobs/:id`.
async fn handle_project_create_async(
    state: &Arc<Mutex<HostState>>,
    body_json: &Value,
    kind: String,
) -> (u16, Value) {
    let target_action = match parse_target_action(body_json) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    let Some(raw_source) = body_json
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            400,
            json!({ "ok": false, "error": format!("{kind} requires source (https://... repository URL)") }),
        );
    };
    let parsed = match if kind == "github" {
        mount::validate_github_url(raw_source)
    } else {
        mount::validate_clone_url(raw_source)
    } {
        Ok(p) => p,
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };

    let branch = match body_json
        .get("branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_b) => match mount::validate_clone_branch(raw_b) {
            Ok(b) => Some(b),
            Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
        },
        None => None,
    };
    let depth = match body_json.get("depth") {
        None | Some(Value::Null) => 1u32,
        Some(v) => match v.as_u64() {
            Some(d) if d <= 1000 => d as u32,
            _ => {
                return (
                    400,
                    json!({ "ok": false, "error": "depth must be an integer between 0 and 1000" }),
                );
            }
        },
    };
    let toolchain_raw = body_json
        .get("toolchain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    let auto_toolchain = toolchain_raw.eq_ignore_ascii_case("auto");
    let toolchain_req = if auto_toolchain {
        "auto".to_string()
    } else {
        match toolchain::ToolchainProfile::parse(toolchain_raw) {
            Ok(p) => p.as_str().to_string(),
            Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
        }
    };

    let derived_name = parsed
        .clean_url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("repo")
        .trim_end_matches(".git");
    let name = body_json
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if derived_name.is_empty() {
            "sandbox"
        } else {
            derived_name
        })
        .chars()
        .take(64)
        .collect::<String>();

    let explicit_auth = parse_ephemeral_auth(body_json);
    let read_token = Arc::clone(&state.lock().await.github_read_token);
    let effective_auth = match clone_credential(
        &parsed.clean_url,
        explicit_auth.or(parsed.inline_auth),
        &read_token,
    ) {
        Ok(auth) => auth,
        Err(detail) => {
            return (
                400,
                json!({ "ok": false, "error": "read_token_refused", "detail": detail }),
            )
        }
    };
    let clean_url = parsed.clean_url;

    let workspace = {
        let st = state.lock().await;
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
        if let Some((active_id, _)) = st.jobs.iter().find(|(_, e)| !e.job.is_terminal()) {
            return (
                409,
                json!({
                    "ok": false,
                    "error": "job_busy",
                    "job_id": active_id,
                }),
            );
        }
        st.workspace.clone()
    };
    if let Err(reply) = enforce_target_action(state, target_action).await {
        return reply;
    }

    let now = project_store::now_ms();
    let job_id = generate_job_id();
    let job = ProjectJob {
        job_id: job_id.clone(),
        kind: kind.clone(),
        name: name.clone(),
        source: clean_url.clone(),
        branch: branch.clone(),
        depth,
        toolchain: toolchain_req.clone(),
        state: "queued".into(),
        phase: "queued".into(),
        progress_pct: Some(0),
        message: format!("Queued clone of {clean_url}."),
        error: None,
        project: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    {
        let mut st = state.lock().await;
        st.jobs.insert(
            job_id.clone(),
            ProjectJobEntry {
                job: job.clone(),
                cancel_tx,
            },
        );
        prune_finished_jobs(&mut st.jobs);
        publish_project_job(&mut st, &job);
    }

    let state_bg = Arc::clone(state);
    let job_id_bg = job_id.clone();
    tokio::spawn(async move {
        run_clone_job(
            state_bg,
            workspace,
            job_id_bg,
            kind,
            name,
            clean_url,
            branch,
            depth,
            toolchain_req,
            auto_toolchain,
            effective_auth,
            cancel_rx,
        )
        .await;
    });

    (
        202,
        json!({
            "ok": true,
            "async": true,
            "job": job,
        }),
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_clone_job(
    state: Arc<Mutex<HostState>>,
    workspace: PathBuf,
    job_id: String,
    kind: String,
    name: String,
    clean_url: String,
    branch: Option<String>,
    depth: u32,
    toolchain_req: String,
    auto_toolchain: bool,
    auth: Option<mount::CloneAuth>,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let id = project_store::generate_project_id(&name);
    let dest = mount::project_dir(&workspace, &id);

    // Transition to running.
    {
        let mut st = state.lock().await;
        if let Some(entry) = st.jobs.get_mut(&job_id) {
            entry.job.state = "running".into();
            entry.job.phase = "starting".into();
            entry.job.progress_pct = Some(2);
            entry.job.message = format!("Cloning {clean_url}...");
            entry.job.updated_at_ms = project_store::now_ms();
            let snap = entry.job.clone();
            publish_project_job(&mut st, &snap);
        }
    }

    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<mount::CloneProgress>();
    let state_prog = Arc::clone(&state);
    let job_id_prog = job_id.clone();
    let prog_task = tokio::spawn(async move {
        let mut last_phase: Option<&'static str> = None;
        let mut last_pct: Option<u8> = None;
        let mut last_emit = std::time::Instant::now() - Duration::from_secs(1);
        while let Some(p) = prog_rx.recv().await {
            let phase_changed = last_phase != Some(p.phase);
            let pct_delta = match (last_pct, p.progress_pct) {
                (Some(a), Some(b)) => b.abs_diff(a) >= 5,
                (None, Some(_)) => true,
                _ => false,
            };
            if !phase_changed && !pct_delta && last_emit.elapsed() < Duration::from_millis(150) {
                continue;
            }
            last_phase = Some(p.phase);
            last_pct = p.progress_pct;
            last_emit = std::time::Instant::now();
            let mut st = state_prog.lock().await;
            if let Some(entry) = st.jobs.get_mut(&job_id_prog) {
                if entry.job.is_terminal() {
                    break;
                }
                entry.job.phase = p.phase.into();
                entry.job.progress_pct = p.progress_pct;
                entry.job.message = p.message;
                entry.job.updated_at_ms = project_store::now_ms();
                let snap = entry.job.clone();
                publish_project_job(&mut st, &snap);
            }
        }
    });

    let clone_res = mount::clone_repo_with_progress(
        &clean_url,
        &dest,
        branch.as_deref(),
        Some(depth),
        auth.as_ref(),
        cancel_rx.clone(),
        move |p| {
            let _ = prog_tx.send(p);
        },
    )
    .await;
    let _ = prog_task.await;

    match clone_res {
        Err(mount::CloneError::Cancelled) => {
            let _ = std::fs::remove_dir_all(&dest);
            let mut st = state.lock().await;
            if let Some(entry) = st.jobs.get_mut(&job_id) {
                entry.job.state = "cancelled".into();
                entry.job.phase = "cancelled".into();
                entry.job.message = "Clone cancelled.".into();
                entry.job.error = None;
                entry.job.updated_at_ms = project_store::now_ms();
                let snap = entry.job.clone();
                publish_project_job(&mut st, &snap);
            }
        }
        Err(mount::CloneError::Failed(msg)) => {
            let _ = std::fs::remove_dir_all(&dest);
            let scrubbed = mount::strip_secret(&msg, auth.as_ref().map(|a| a.token.as_str()));
            let mut st = state.lock().await;
            if let Some(entry) = st.jobs.get_mut(&job_id) {
                entry.job.state = "failed".into();
                entry.job.phase = "failed".into();
                entry.job.message = "Clone failed.".into();
                entry.job.error = Some(scrubbed);
                entry.job.updated_at_ms = project_store::now_ms();
                let snap = entry.job.clone();
                publish_project_job(&mut st, &snap);
            }
        }
        Ok(()) => {
            if *cancel_rx.borrow() {
                let _ = std::fs::remove_dir_all(&dest);
                let mut st = state.lock().await;
                if let Some(entry) = st.jobs.get_mut(&job_id) {
                    entry.job.state = "cancelled".into();
                    entry.job.phase = "cancelled".into();
                    entry.job.message = "Clone cancelled.".into();
                    entry.job.updated_at_ms = project_store::now_ms();
                    let snap = entry.job.clone();
                    publish_project_job(&mut st, &snap);
                }
                return;
            }
            let toolchain = if auto_toolchain && dest.is_dir() {
                project_store::detect_toolchain(&dest).to_string()
            } else {
                toolchain_req
            };
            let n = mount::count_entries(&dest);
            let now = project_store::now_ms();
            let project = Project {
                id,
                name,
                kind,
                toolchain: toolchain.clone(),
                source: Some(clean_url.clone()),
                git_branch: branch,
                workspace_path: dest.display().to_string(),
                mount_status: "ready".into(),
                mount_note: format!("Cloned {clean_url} ({n} files)."),
                created_at_ms: now,
                last_opened_at_ms: now,
            };
            let meta = project.to_meta(None);
            if let Err(e) = project_store::save_project_meta(&dest, &meta) {
                let _ = std::fs::remove_dir_all(&dest);
                let mut st = state.lock().await;
                if let Some(entry) = st.jobs.get_mut(&job_id) {
                    entry.job.state = "failed".into();
                    entry.job.phase = "failed".into();
                    entry.job.message = "Failed to save project metadata.".into();
                    entry.job.error = Some(e.to_string());
                    entry.job.updated_at_ms = project_store::now_ms();
                    let snap = entry.job.clone();
                    publish_project_job(&mut st, &snap);
                }
                return;
            }
            let _ = project_store::sync_registry(&workspace, Some(&meta), None);

            let (code, reply) = activate_created_project(&state, project.clone()).await;
            let mut st = state.lock().await;
            if let Some(entry) = st.jobs.get_mut(&job_id) {
                if code == 200 {
                    entry.job.state = "succeeded".into();
                    entry.job.phase = "ready".into();
                    entry.job.progress_pct = Some(100);
                    entry.job.toolchain = toolchain;
                    entry.job.message = format!("Cloned {clean_url} ({n} files).");
                    entry.job.error = None;
                    entry.job.project = Some(project);
                } else {
                    entry.job.state = "failed".into();
                    entry.job.phase = "failed".into();
                    entry.job.message = "Cloned repository could not be activated.".into();
                    entry.job.error = Some(
                        reply
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("activation_failed")
                            .to_string(),
                    );
                }
                entry.job.updated_at_ms = project_store::now_ms();
                let snap = entry.job.clone();
                publish_project_job(&mut st, &snap);
            }
        }
    }
}

async fn handle_project_job_get(state: &Arc<Mutex<HostState>>, job_id: &str) -> (u16, Value) {
    let st = state.lock().await;
    match st.jobs.get(job_id) {
        Some(entry) => (200, json!({ "ok": true, "job": entry.job })),
        None => (
            404,
            json!({ "ok": false, "error": "job_not_found", "job_id": job_id }),
        ),
    }
}

async fn handle_project_job_cancel(state: &Arc<Mutex<HostState>>, job_id: &str) -> (u16, Value) {
    let mut st = state.lock().await;
    let Some(entry) = st.jobs.get_mut(job_id) else {
        return (
            404,
            json!({ "ok": false, "error": "job_not_found", "job_id": job_id }),
        );
    };
    if entry.job.is_terminal() {
        return (
            200,
            json!({ "ok": true, "already_finished": true, "job": entry.job }),
        );
    }
    let _ = entry.cancel_tx.send(true);
    entry.job.phase = "cancelling".into();
    entry.job.message = "Cancelling clone...".into();
    entry.job.updated_at_ms = project_store::now_ms();
    let snap = entry.job.clone();
    publish_project_job(&mut st, &snap);
    (200, json!({ "ok": true, "cancelling": true, "job": snap }))
}

async fn handle_project_upload(
    state: &Arc<Mutex<HostState>>,
    stream: &mut TcpStream,
    query: &str,
    body_prefix: Vec<u8>,
    content_length: Option<usize>,
) -> (u16, Value) {
    let Some(content_len) = content_length else {
        return (
            400,
            json!({
                "ok": false,
                "error": "missing_content_length",
                "detail": "POST /project/upload requires a Content-Length header",
            }),
        );
    };
    if content_len == 0 {
        return (
            400,
            json!({
                "ok": false,
                "error": "empty_upload",
                "detail": "POST /project/upload requires a non-empty zip body",
            }),
        );
    }
    if content_len > mount::MAX_UPLOAD_BYTES {
        return (
            413,
            json!({
                "ok": false,
                "error": "payload_too_large",
                "max_bytes": mount::MAX_UPLOAD_BYTES,
                "content_length": content_len,
            }),
        );
    }

    let target_action_val = query_param(query, "target_action")
        .map(|s| json!({ "target_action": s }))
        .unwrap_or(Value::Null);
    let target_action = match parse_target_action(&target_action_val) {
        Ok(a) => a,
        Err(reply) => return reply,
    };

    let name = query_param(query, "name")
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "upload".into());
    let toolchain_raw = query_param(query, "toolchain")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "auto".into());
    let auto_toolchain = toolchain_raw.eq_ignore_ascii_case("auto");
    let mut toolchain = if auto_toolchain {
        "none".to_string()
    } else {
        match toolchain::ToolchainProfile::parse(&toolchain_raw) {
            Ok(p) => p.as_str().to_string(),
            Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
        }
    };

    let workspace = {
        let st = state.lock().await;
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
        st.workspace.clone()
    };
    if let Err(reply) = enforce_target_action(state, target_action).await {
        return reply;
    }

    static UPLOAD_SEQ: AtomicU64 = AtomicU64::new(1);
    let tmp_dir = workspace.join(".petard").join("tmp");
    if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
        return (
            500,
            json!({ "ok": false, "error": format!("prepare tmp dir: {e}") }),
        );
    }
    let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = tmp_dir.join(format!("stream-upload-{}-{seq}.zip", std::process::id()));
    let _guard = TempFileGuard {
        path: tmp_path.clone(),
    };

    let mut out_file = match std::fs::File::create(&tmp_path) {
        Ok(f) => std::io::BufWriter::new(f),
        Err(e) => {
            return (
                500,
                json!({ "ok": false, "error": format!("create temp zip: {e}") }),
            );
        }
    };

    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;
    let mut written: usize = 0;

    let first_take = body_prefix.len().min(content_len);
    if first_take > 0 {
        use std::io::Write;
        for &b in &body_prefix[..first_take.min(2)] {
            if magic_len < 2 {
                magic[magic_len] = b;
                magic_len += 1;
            }
        }
        if let Err(e) = out_file.write_all(&body_prefix[..first_take]) {
            return (
                500,
                json!({ "ok": false, "error": format!("write temp zip: {e}") }),
            );
        }
        written += first_take;
    }

    let mut chunk = [0u8; 32 * 1024];
    while written < content_len {
        let want = (content_len - written).min(chunk.len());
        let n = match stream.read(&mut chunk[..want]).await {
            Ok(0) => {
                return (
                    400,
                    json!({
                        "ok": false,
                        "error": "incomplete_upload",
                        "detail": format!("client closed after {written} of {content_len} bytes"),
                    }),
                );
            }
            Ok(n) => n,
            Err(e) => {
                return (
                    400,
                    json!({ "ok": false, "error": "read_failed", "detail": e.to_string() }),
                );
            }
        };
        if written.saturating_add(n) > mount::MAX_UPLOAD_BYTES {
            return (
                413,
                json!({
                    "ok": false,
                    "error": "payload_too_large",
                    "max_bytes": mount::MAX_UPLOAD_BYTES,
                }),
            );
        }
        if magic_len < 2 {
            for &b in &chunk[..n] {
                if magic_len < 2 {
                    magic[magic_len] = b;
                    magic_len += 1;
                } else {
                    break;
                }
            }
        }
        use std::io::Write;
        if let Err(e) = out_file.write_all(&chunk[..n]) {
            return (
                500,
                json!({ "ok": false, "error": format!("write temp zip: {e}") }),
            );
        }
        written += n;
    }
    {
        use std::io::Write;
        if let Err(e) = out_file.flush() {
            return (
                500,
                json!({ "ok": false, "error": format!("flush temp zip: {e}") }),
            );
        }
    }
    drop(out_file);

    if magic_len < 2 || &magic != b"PK" {
        return (
            400,
            json!({
                "ok": false,
                "error": "invalid_zip",
                "detail": "uploaded body is not a zip archive (missing PK signature)",
            }),
        );
    }

    let id = project_store::generate_project_id(&name);
    let dest = mount::project_dir(&workspace, &id);
    let tmp_clone = tmp_path.clone();
    let dest_clone = dest.clone();
    let extract_res =
        tokio::task::spawn_blocking(move || mount::extract_zip_file_safe(&tmp_clone, &dest_clone))
            .await;

    let file_count = match extract_res {
        Ok(Ok(n)) => n,
        Ok(Err(mount::ZipError::TooLarge(m))) => {
            return (
                413,
                json!({ "ok": false, "error": "zip_limit_exceeded", "detail": m }),
            );
        }
        Ok(Err(mount::ZipError::UnsafePath(m))) => {
            return (
                400,
                json!({ "ok": false, "error": "zip_unsafe_path", "detail": m }),
            );
        }
        Ok(Err(mount::ZipError::Invalid(m))) => {
            return (
                400,
                json!({ "ok": false, "error": "invalid_zip", "detail": m }),
            );
        }
        Err(e) => {
            return (
                500,
                json!({ "ok": false, "error": format!("extract task failed: {e}") }),
            );
        }
    };

    if auto_toolchain && dest.is_dir() {
        toolchain = project_store::detect_toolchain(&dest).to_string();
    }
    let now = project_store::now_ms();
    let project = Project {
        id,
        name,
        kind: "upload".into(),
        toolchain,
        source: Some(format!("upload ({written} bytes)")),
        git_branch: None,
        workspace_path: dest.display().to_string(),
        mount_status: "ready".into(),
        mount_note: format!("Uploaded and extracted zip ({file_count} files)."),
        created_at_ms: now,
        last_opened_at_ms: now,
    };
    let meta = project.to_meta(None);
    if let Err(e) = project_store::save_project_meta(&dest, &meta) {
        return (
            500,
            json!({ "ok": false, "error": format!("save project metadata: {e}") }),
        );
    }
    let _ = project_store::sync_registry(&workspace, Some(&meta), None);
    activate_created_project(state, project).await
}

async fn handle_project_open(state: &Arc<Mutex<HostState>>, body_json: &Value) -> (u16, Value) {
    let target_action = match parse_target_action(body_json) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    let Some(raw_id) = body_json
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (400, json!({ "ok": false, "error": "project_id required" }));
    };
    let restore_chat = body_json
        .get("restore_chat")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let workspace = {
        let st = state.lock().await;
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
        st.workspace.clone()
    };
    let found = match project_store::find_project(&workspace, raw_id) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return (
                404,
                json!({ "ok": false, "error": "not_found", "project_id": raw_id }),
            );
        }
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };
    let (mut meta, exists_on_disk) = found;
    if !exists_on_disk {
        return (
            410,
            json!({
                "ok": false,
                "error": "missing_on_disk",
                "project_id": meta.id,
                "workspace_path": meta.workspace_path,
            }),
        );
    }
    if let Err(reply) = enforce_target_action(state, target_action).await {
        return reply;
    }

    meta.last_opened_at_ms = project_store::now_ms();
    let dir = match project_store::project_dir_for_meta(&meta) {
        Ok(d) => d,
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };
    let _ = project_store::save_project_meta(&dir, &meta);
    let _ = project_store::sync_registry(&workspace, Some(&meta), None);
    let restored_chat = if restore_chat {
        project_store::load_project_chat(&dir)
    } else {
        Vec::new()
    };
    let project = Project::from_meta(meta);

    let mut st = state.lock().await;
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
    st.persist_active_chat();
    st.chat = restored_chat;
    st.worker_chats.clear();
    st.forget_request_size();
    let max_id = st.chat.iter().map(|m| m.id).max().unwrap_or(0);
    if max_id > st.chat_seq {
        st.chat_seq = max_id;
    }
    st.bump_chat_rev();
    st.bump_project_rev();
    // Servers belong to the project they were enabled for.
    st.mcp_ext.clear();
    st.project = Some(project.clone());
    st.review_session = None;
    if st.turn.is_none() && st.run.clear_for_project() {
        st.last_review = None;
        st.turn_inbox.clear();
        st.review_stop = None;
        publish_run(&mut st, None);
    }
    publish_chat_state(&mut st);
    publish_project_state(&mut st, "opened");
    let (state_bg, mounted) = (Arc::clone(state), project.clone());
    tokio::spawn(async move {
        if let Err(e) = register_review_session(&state_bg, &mounted).await {
            tracing::warn!(project = %mounted.id, "review session not registered: {e:#}");
        }
    });
    if matches!(project.mount_status.as_str(), "ready" | "sandbox_ready") {
        context_index::kick(Arc::clone(state));
    } else {
        st.context_index.reset_idle();
    }
    (
        200,
        json!({
            "ok": true,
            "project": project,
            "status": st.status,
            "session_id": st.session_id,
            "agent_id": DEFAULT_AGENT_ID,
            "rev": st.chat_rev,
            "project_rev": st.project_rev,
            "chat_restored": st.chat.len(),
            "provider": st.model.label(),
            "provider_ready": st.model.ready(),
        }),
    )
}

async fn handle_project_close(state: &Arc<Mutex<HostState>>, body_json: &Value) -> (u16, Value) {
    let target_action = match parse_target_action(body_json) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    let force_stop_turn = body_json
        .get("force_stop_turn")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (has_project, turn_busy, project_rev, status, run_val) = {
        let st = state.lock().await;
        (
            st.project.is_some(),
            st.is_turn_busy(),
            st.project_rev,
            st.status,
            st.run_json(),
        )
    };
    if !has_project {
        return (
            200,
            json!({
                "ok": true,
                "noop": true,
                "project": Value::Null,
                "project_rev": project_rev,
                "run": run_val,
            }),
        );
    }
    if turn_busy {
        if !force_stop_turn {
            return (
                409,
                json!({
                    "ok": false,
                    "error": "turn_busy",
                    "status": status,
                    "run": run_val,
                }),
            );
        }
        let kill = target_action == TargetAction::Kill;
        let _ = run_stop(state, false, kill).await;
    }
    if let Err(reply) = enforce_target_action(state, target_action).await {
        return reply;
    }

    let (surface, token, closed_id, project_rev, run_val) = {
        let mut st = state.lock().await;
        st.persist_active_chat();
        st.mcp_ext.clear();
        let closed_id = if let Some(proj) = st.project.take() {
            let dir = PathBuf::from(&proj.workspace_path);
            let meta = proj.to_meta(Some(project_store::now_ms()));
            if dir.is_dir() {
                let _ = project_store::save_project_meta(&dir, &meta);
            }
            let _ = project_store::sync_registry(&st.workspace, Some(&meta), None);
            Some(proj.id)
        } else {
            None
        };
        st.chat.clear();
        st.worker_chats.clear();
        st.context_index.reset_idle();
        st.review_session = None;
        st.last_review = None;
        st.turn_inbox.clear();
        st.review_stop = None;
        st.last_build_args = None;
        st.last_run_binary_path = None;
        st.last_run_binary_args = None;
        st.run.clear_for_project();
        st.bump_chat_rev();
        st.bump_project_rev();
        publish_run(&mut st, None);
        publish_chat_state(&mut st);
        publish_project_state(&mut st, "closed");
        (
            st.surface_url.clone(),
            st.host_token.clone(),
            closed_id,
            st.project_rev,
            st.run_json(),
        )
    };

    let review_cleared = match review_client::clear_session(&surface, token.as_deref()).await {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!(
                "review session clear failed (control unreachable or older build): {e:#}"
            );
            false
        }
    };

    (
        200,
        json!({
            "ok": true,
            "noop": false,
            "closed_project_id": closed_id,
            "project": Value::Null,
            "project_rev": project_rev,
            "review_cleared": review_cleared,
            "run": run_val,
        }),
    )
}

/// Whether a project record's `workspace_path` is the project's own folder
/// (`workspace/projects/<id>`), written as it was at creation or with a trailing slash.
fn same_project_root(recorded: &str, root: &Path) -> bool {
    let recorded = recorded.trim();
    let recorded = recorded.strip_suffix(['/', '\\']).unwrap_or(recorded);
    Path::new(recorded) == root
}

/// `POST /projects/:id/fetch {url, record?}` (#1031), signed by the person: fetches the
/// https URL in the body into the project's `origin/*`, with the read token for a GitHub
/// URL. One Fetch per project at a time.
///
/// The URL must be the project's recorded origin ([`HostState::fetch_origins`]): the one
/// a clone made here came from, never the agent-writable `meta.json`. Another URL is
/// `409 source_mismatch`. A project with no record (made before this run of petard-host,
/// or not cloned here) is `409 source_unrecorded` unless the body says `"record": true`,
/// which the app sends only with a URL the person typed themselves; that URL becomes the
/// record once its Fetch succeeds.
async fn handle_project_fetch(
    state: &Arc<Mutex<HostState>>,
    project_id: &str,
    body: &Value,
) -> (u16, Value) {
    let bad = |msg: String| {
        (
            400,
            json!({ "ok": false, "reason": "bad_request", "error": msg }),
        )
    };
    let project_id = match project_store::validate_project_id(project_id) {
        Ok(id) => id,
        Err(err) => return bad(err.to_string()),
    };
    let (workspace, read_token) = {
        let st = state.lock().await;
        (st.workspace.clone(), Arc::clone(&st.github_read_token))
    };
    // The root is derived here, never taken from `meta.json`: the agent can write that,
    // and its `workspace_path` could name another project or a directory outside the
    // workspace while the person confirms this project's URL.
    let root = mount::project_dir(&workspace, &project_id);
    match project_store::find_project(&workspace, &project_id) {
        Ok(Some((meta, true))) => {
            if !same_project_root(&meta.workspace_path, &root) {
                return (
                    409,
                    json!({
                        "ok": false,
                        "reason": "workspace_mismatch",
                        "error": "the project's record names a folder other than its own \
                                  (workspace/projects/<id>); Fetch writes only there",
                    }),
                );
            }
        }
        Ok(_) => {
            return (
                404,
                json!({ "ok": false, "reason": "not_found", "error": "project not found" }),
            )
        }
        Err(err) => return bad(err.to_string()),
    }
    // Opened once here, every component without following a link, and held: the Fetch
    // writes only through this descriptor, so a folder swapped for a link (or another
    // repository) while the remote is fetched is never written (#1031 review).
    let held = match project_fetch::open_project(&workspace, &project_id) {
        Ok(held) => held,
        Err(err) => return (err.status, err.to_json()),
    };
    let Some(url) = body.get("url").and_then(Value::as_str) else {
        return bad("url is required: the repository the person fetches".into());
    };
    let parsed = match mount::validate_clone_url(url) {
        Ok(parsed) => parsed,
        Err(err) => return bad(format!("{err:#}")),
    };
    if parsed.inline_auth.is_some() {
        return bad("the URL must not carry a credential".into());
    }
    let record = body.get("record").and_then(Value::as_bool) == Some(true);
    let recorded = state.lock().await.fetch_origins.get(&project_id).cloned();
    match &recorded {
        Some(origin) if *origin != parsed.clean_url => {
            return (
                409,
                json!({
                    "ok": false,
                    "reason": "source_mismatch",
                    "origin": origin,
                    "error": format!(
                        "this project's origin is {origin}; Fetch updates origin/* from it only"
                    ),
                }),
            )
        }
        Some(_) => {}
        None if record => {}
        None => {
            return (
                409,
                json!({
                    "ok": false,
                    "reason": "source_unrecorded",
                    "error": "petard-host has no record of where this project came from; \
                              type the repository URL to fetch from",
                }),
            )
        }
    }
    let auth = match clone_credential(&parsed.clean_url, None, &read_token) {
        Ok(auth) => auth,
        Err(err) => return bad(err),
    };

    static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains(&project_id) {
            return (
                409,
                json!({ "ok": false, "reason": "busy", "error": "a Fetch of this project is already running" }),
            );
        }
        running.push(project_id.clone());
    }
    struct Done(String);
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id| id != &self.0);
        }
    }
    let _done = Done(project_id.clone());

    tracing::info!(project = %project_id, url = %parsed.clean_url, "person-started fetch");
    match project_fetch::fetch_project(
        &parsed.clean_url,
        auth.as_ref(),
        &held,
        project_fetch::Limits::default(),
    )
    .await
    {
        Ok(value) => {
            if recorded.is_none() {
                // The person typed and signed this URL, and it fetched: it is the record now.
                state
                    .lock()
                    .await
                    .fetch_origins
                    .entry(project_id.clone())
                    .or_insert_with(|| parsed.clean_url.clone());
            }
            (200, value)
        }
        Err(err) => {
            tracing::warn!(project = %project_id, reason = err.reason, "fetch failed: {}", err.message);
            (err.status, err.to_json())
        }
    }
}

/// `POST /projects/:id/export {revision, worktree_hash}` (human-only, #978): what the
/// desktop app writes into the folder the person picks. Nothing is written here.
async fn handle_review_export(
    state: &Arc<Mutex<HostState>>,
    project_id: &str,
    body: &Value,
) -> (u16, Value) {
    let project_id = match project_store::validate_project_id(project_id) {
        Ok(id) => id,
        Err(err) => {
            return (
                400,
                json!({ "ok": false, "reason": "bad_request", "error": err.to_string() }),
            )
        }
    };
    let (workspace, surface, human) = {
        let st = state.lock().await;
        (
            st.workspace.clone(),
            st.surface_url.clone(),
            Arc::clone(&st.human),
        )
    };
    match project_store::find_project(&workspace, &project_id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                404,
                json!({ "ok": false, "reason": "not_found", "error": "project not found" }),
            )
        }
        Err(err) => {
            return (
                400,
                json!({ "ok": false, "reason": "bad_request", "error": err.to_string() }),
            )
        }
    }
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    review_export::handle(
        review_export::ExportEnv {
            project_id,
            surface,
            human,
            now_secs,
        },
        body,
    )
    .await
}

/// `POST /project/rename {project_id, name}` (#291): a new display name for a sandbox
/// project; the open project's name changes with it.
async fn handle_project_rename(state: &Arc<Mutex<HostState>>, body: &Value) -> (u16, Value) {
    let raw_id = body.get("project_id").and_then(Value::as_str).unwrap_or("");
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let workspace = state.lock().await.workspace.clone();
    match project_store::rename_project(&workspace, raw_id, name) {
        Ok(Some(meta)) => {
            let mut st = state.lock().await;
            if let Some(p) = st.project.as_mut().filter(|p| p.id == meta.id) {
                p.name = meta.name.clone();
                st.bump_project_rev();
                publish_project_state(&mut st, "renamed");
            }
            (
                200,
                json!({ "ok": true, "project_id": meta.id, "name": meta.name }),
            )
        }
        Ok(None) => (
            404,
            json!({ "ok": false, "error": "not_found", "project_id": raw_id }),
        ),
        Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
    }
}

async fn handle_project_delete(state: &Arc<Mutex<HostState>>, raw_id: &str) -> (u16, Value) {
    let id = match project_store::validate_project_id(raw_id) {
        Ok(id) => id,
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };
    let workspace = {
        let st = state.lock().await;
        if st.project.as_ref().map(|p| p.id.as_str()) == Some(id.as_str()) {
            return (
                409,
                json!({
                    "ok": false,
                    "error": "project_active",
                    "project_id": id,
                }),
            );
        }
        st.workspace.clone()
    };
    let deleted = project_store::delete_project(&workspace, &id);
    match deleted {
        Ok(true) => (200, json!({ "ok": true, "deleted_project_id": id })),
        Ok(false) => (
            404,
            json!({ "ok": false, "error": "not_found", "project_id": id }),
        ),
        Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
    }
}

async fn handle_http(stream: &mut TcpStream, state: Arc<Mutex<HostState>>) -> Result<()> {
    let peer_ip = stream.peer_addr().ok().map(|a| a.ip());
    let Some((head_bytes, body_prefix)) = read_http_head(stream).await? else {
        return Ok(());
    };
    let headers = parse_http_headers(&head_bytes);
    let (method, path, query, _) = parse_http_request(&head_bytes)?;
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok());

    if method == "POST" && path == "/project/upload" {
        let (status, body) =
            handle_project_upload(&state, stream, &query, body_prefix, content_length).await;
        return write_json(stream, status, &body).await;
    }

    let mut body_bytes = match read_http_body_bounded(
        stream,
        body_prefix,
        content_length.unwrap_or(0),
        if method == "POST" && path == "/chat" {
            MAX_CHAT_BODY_BYTES
        } else {
            MAX_JSON_BODY_BYTES
        },
    )
    .await
    {
        Ok(b) => b,
        Err((status, body)) => return write_json(stream, status, &body).await,
    };
    if human_route(&method, &path) || project_create_is_human(&method, &path, &body_bytes) {
        let verifier = Arc::clone(&state.lock().await.human);
        if let Err((status, body)) =
            authorize_human(&verifier, &method, &path, &query, &body_bytes, &headers)
        {
            return write_json(stream, status, &body).await;
        }
    }
    let mut body_json: Value = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
    };
    if method == "POST" && path == "/review/feedback" {
        let verifier = Arc::clone(&state.lock().await.human);
        if let Err((status, body)) = authorize_review_feedback(&verifier, &body_json, &headers) {
            return write_json(stream, status, &body).await;
        }
    }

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
        ("GET", "/chat/tool_output") => {
            let st = state.lock().await;
            tool_output_reply(&st, query_param(&query, "id").as_deref().unwrap_or(""))
        }
        ("POST", "/run/control") => handle_run_control(&state, &body_json).await,
        ("POST", "/run/mode") => handle_run_mode(&state, &body_json).await,
        ("POST", "/run/policy") => handle_run_policy(&state, &body_json).await,
        ("GET", "/model") => {
            let st = state.lock().await;
            (200, st.model.public_json())
        }
        ("POST", "/model") => {
            let mut st = state.lock().await;
            // All or nothing: a refused body leaves every field as it was.
            let undo = ModelPostUndo::take(&st);
            // Auto-summarize settings ride on this route but are not model fields.
            let mut body = body_json.clone();
            let applied = st.auto_compact.apply(&mut body).and_then(|auto| {
                let model_fields = body.as_object().is_some_and(|o| !o.is_empty());
                if model_fields || !auto {
                    st.apply_model_post(&body)
                } else {
                    Ok(())
                }
            });
            match applied {
                Ok(()) => {
                    let mut view = st.model_view();
                    view["auto_summarize"] =
                        st.auto_compact.view(st.active_context_window_tokens());
                    (200, view)
                }
                Err(e) => {
                    undo.restore(&mut st);
                    (400, json!({ "ok": false, "error": e }))
                }
            }
        }
        ("POST", "/model/key") => {
            let mut st = state.lock().await;
            provider::apply_key_body(&mut st.model, &mut body_json)
        }
        ("POST", "/model/test") => {
            // Read under the lock, call the provider without it.
            let (view, target) = {
                let st = state.lock().await;
                (st.model.test_report(), st.model.live_test_target())
            };
            match target {
                Some((url, key, model)) => (
                    200,
                    provider::live_test_report(view, &url, &key, &model).await,
                ),
                None => (200, view),
            }
        }
        ("GET", "/projects") => handle_projects_list(&state).await,
        ("GET", "/project") => {
            let st = state.lock().await;
            (
                200,
                json!({
                    "project": st.project,
                    "project_rev": st.project_rev,
                    "ok": true,
                }),
            )
        }
        ("POST", "/project") => handle_project_create(&state, &body_json).await,
        ("POST", "/project/open") => handle_project_open(&state, &body_json).await,
        ("POST", "/project/close") => handle_project_close(&state, &body_json).await,
        ("POST", "/project/rename") => handle_project_rename(&state, &body_json).await,
        ("GET", p) if p.starts_with("/project/jobs/") => {
            let id = p.trim_start_matches("/project/jobs/");
            handle_project_job_get(&state, id).await
        }
        ("POST", p) if p.starts_with("/project/jobs/") && p.ends_with("/cancel") => {
            let id = p
                .trim_start_matches("/project/jobs/")
                .trim_end_matches("/cancel");
            handle_project_job_cancel(&state, id).await
        }
        (method, p) if route_project_delete(method, p).is_some() => {
            let id = route_project_delete(method, p).expect("route");
            handle_project_delete(&state, id).await
        }
        ("GET", "/chat/attachment") => handle_chat_attachment(&state, &query).await,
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
                        st.worker_chats.clone(),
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
                Ok((rev, session_id, chat, workers, project, provider, provider_ready)) => (
                    200,
                    json!({
                        "ok": true,
                        "rev": rev,
                        "unchanged": false,
                        "session_id": session_id,
                        "agent_id": DEFAULT_AGENT_ID,
                        "chat": chat,
                        // Spawned agents' own chats, keyed by agent id.
                        "workers": workers,
                        "project": project,
                        "provider": provider,
                        "provider_ready": provider_ready,
                    }),
                ),
            }
        }
        ("POST", "/chat") => handle_chat_post(&state, &body_json).await,
        ("POST", "/chat/steer") => handle_chat_steer(&state, &body_json).await,
        ("POST", "/chat/answer") => handle_chat_answer(&state, &body_json).await,
        ("POST", "/chat/clear") => handle_chat_clear(&state).await,
        ("POST", "/chat/summarize") => compact::handle_summarize(&state, &body_json).await,
        ("GET", "/context") => context_view::handle_context(&state).await,
        ("GET", "/index/status") => {
            let st = state.lock().await;
            (200, context_index::status_for(&st))
        }
        (m, p) if facts::is_route(p) => facts::handle(&state, m, p, &query, &body_json).await,
        (m, p) if terminal_session::is_route(p) => {
            terminal_session::handle(&state, m, p, &query, &body_json).await
        }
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
                    context_index::kick(Arc::clone(&state));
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
        ("POST", "/exec_test") => {
            let prepared = {
                let st = state.lock().await;
                let control = st.control.clone();
                st.project
                    .clone()
                    .ok_or_else(|| anyhow!("no active project"))
                    .and_then(|p| {
                        let root = workspace_fs::require_project_root(Some(&p))?;
                        let profile = toolchain::ToolchainProfile::parse(&p.toolchain)?;
                        Ok((root, profile, control))
                    })
            };
            match prepared {
                Ok((root, profile, control)) => {
                    match toolchain::exec_test(&root, profile, &body_json).await {
                        Ok(v) => {
                            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                            let ms = v.get("duration_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                            let summary = turn::exec_test_args_summary(&body_json);
                            turn::emit_host_op_pub("exec_test", &summary, ok, None, ms).await;
                            turn::record_exec_test_via(&control, &body_json, &v).await;
                            state.lock().await.push_board_op("exec_test", ok, ms);
                            (200, v)
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            let summary = turn::exec_test_args_summary(&body_json);
                            turn::emit_host_op_pub("exec_test", &summary, false, Some(&msg), 0)
                                .await;
                            (400, json!({ "ok": false, "error": msg }))
                        }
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
                Ok(()) => (200, script::get_status(&st.model)),
                Err((code, err)) => (code, json!({ "ok": false, "error": err })),
            }
        }
        ("GET", "/test/script/inputs") => {
            let st = state.lock().await;
            match authorize_scripted_request(
                peer_ip,
                st.host_token.as_deref(),
                &headers,
                st.model.scripted_enabled(),
            ) {
                Ok(()) => script::get_inputs(&st.model, &query),
                Err((code, err)) => (code, json!({ "ok": false, "error": err })),
            }
        }
        (method, path) if project_fetch::route_fetch(method, path).is_some() => {
            let id = project_fetch::route_fetch(method, path).expect("fetch route");
            handle_project_fetch(&state, &id, &body_json).await
        }
        (method, path) if review_export::route_export(method, path).is_some() => {
            let id = review_export::route_export(method, path).expect("export route");
            handle_review_export(&state, &id, &body_json).await
        }
        (method, path) if github_human_route(path).is_some() => {
            let route = github_human_route(path).expect("route");
            let (store, api_base) = {
                let st = state.lock().await;
                (
                    Arc::clone(&st.github_read_token),
                    st.github_api_base.clone(),
                )
            };
            github_auth::ingest_read_token(
                &store,
                method,
                route,
                &mut body_json,
                &mut body_bytes,
                &api_base,
            )
            .await
        }
        ("POST", "/test/script") => {
            let mut st = state.lock().await;
            match authorize_scripted_request(
                peer_ip,
                st.host_token.as_deref(),
                &headers,
                st.model.scripted_enabled(),
            ) {
                Ok(()) => script::post_script(&mut st.model, &body_json),
                Err((code, err)) => (code, json!({ "ok": false, "error": err })),
            }
        }
        _ => (
            404,
            json!({
                "error": "not found",
                "paths": [
                    "/health", "/status", "/start", "/stop", "/last_error",
                    "/run/control", "/run/mode", "/run/policy", "/model", "/model/key", "/model/test",
                    "/projects", "/project", "/project/open", "/project/close", "/chat", "/chat/clear", "/chat/summarize", "/chat/answer",
                    "/workspace/list", "/workspace/read", "/workspace/write", "/index/status",
                    "/toolchains", "/exec_build", "/exec_test", "/run_binary", "/review/feedback",
                    "/github/session", "/github/status", "/test/script"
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
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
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

/// Raises the soft open-file limit to the hard one: a Fetch keeps a descriptor per ref
/// directory while it locks (#1031), and the usual soft limit is 1024.
fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        use nix::libc;
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid `rlimit` for the kernel to fill and read.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 && lim.rlim_cur < lim.rlim_max {
                let wanted = libc::rlimit {
                    rlim_cur: lim.rlim_max,
                    rlim_max: lim.rlim_max,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) != 0 {
                    tracing::warn!(
                        "could not raise the open-file limit: {}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Take the secrets (host token, model keys, GitHub tokens) out of the environment
    // before anything reads it or starts a child: petard-host keeps the values, no child
    // inherits them. Non-dumpable, so the agent's shell (same uid) cannot read them from
    // /proc/<pid>/environ or /proc/<pid>/mem either (#772).
    let sealed = env_source::seal_process_secrets();
    let dumpable = sandbox_env::deny_same_uid_inspection();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "petard_host=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = dumpable {
        tracing::warn!("could not make petard-host non-dumpable: {e}");
    }
    raise_open_file_limit();
    tracing::info!(
        secrets_removed = sealed,
        "secrets kept out of child environments"
    );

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
    if let Some(reason) = state.lock().await.human.unconfigured_reason() {
        tracing::warn!(
            "{} {reason}: model settings, the GitHub read token and MCP server start refuse every request",
            human_sig::PUBKEY_ENV
        );
    }
    let surface = state.lock().await.surface_url.clone();
    spawn_guard_refresh(&state, surface);
    facts::spawn_ticker(Arc::clone(&state));
    context_index::spawn_ticker(Arc::clone(&state));
    serve_http(&bind, state).await
}

#[cfg(test)]
mod clone_credential_tests {
    use super::*;

    /// #1000 review (tester's p1000 probe): every spelling of github.com git still reaches
    /// takes the read-token rule: a classic token is refused and the stored read token is
    /// used, never a GitHub token sent past the check.
    #[test]
    fn p1000_clone_credential_host_spellings() {
        let classic = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let spellings = [
            "https://github.com/octo/r.git",
            "https://GitHub.com/octo/r.git",
            "https://GITHUB.COM/octo/r.git",
            "https://www.github.com/octo/r.git",
            "https://github.com:443/octo/r.git",
            "https://github.com./octo/r.git",
            "HTTPS://github.com/octo/r.git",
            "https://github.com/octo/r.git/",
            "https://github.com//octo/r.git",
            "https://github.com/octo/r.git?x=1",
        ];
        let store = github_auth::ReadTokenStore::new();
        for kind in ["github", "clone"] {
            for raw in spellings {
                let with_tok = raw.replacen("://", &format!("://x-access-token:{classic}@"), 1);
                let parsed = if kind == "github" {
                    mount::validate_github_url(&with_tok)
                } else {
                    mount::validate_clone_url(&with_tok)
                };
                let Ok(parsed) = parsed else {
                    continue; // refused outright: no clone, no token
                };
                let r = clone_credential(&parsed.clean_url, parsed.inline_auth, &store);
                assert!(
                    r.is_err(),
                    "kind={kind} {raw} (clean {}): a classic token was taken",
                    parsed.clean_url
                );
            }
        }
        let fine = format!("github_pat_11AAAAAAA0{}", "b".repeat(60));
        store.set(&fine, "octo");
        for kind in ["github", "clone"] {
            for raw in spellings {
                let parsed = if kind == "github" {
                    mount::validate_github_url(raw)
                } else {
                    mount::validate_clone_url(raw)
                };
                let Ok(parsed) = parsed else { continue };
                let r = clone_credential(&parsed.clean_url, None, &store).unwrap();
                assert_eq!(
                    r.map(|a| a.token.clone()),
                    Some(fine.clone()),
                    "kind={kind} {raw}: the read token is not used"
                );
            }
        }
    }

    fn given(token: &str) -> Option<mount::CloneAuth> {
        Some(mount::CloneAuth {
            username: "x-access-token".into(),
            token: token.into(),
        })
    }

    /// #979: a GitHub clone uses the person's read token: one given must be fine-grained,
    /// and without one the stored token is used. Another host gets what was given.
    #[test]
    fn a_github_clone_takes_only_a_fine_grained_read_token() {
        let store = github_auth::ReadTokenStore::new();
        let github = "https://github.com/guzino/petard.git";
        let fine = format!("github_pat_{}", "clone_979");
        for classic in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
            let token = format!("{classic}clone979");
            let err = clone_credential(github, given(&token), &store)
                .err()
                .unwrap_or_else(|| panic!("{classic} was taken"));
            assert!(err.contains("fine-grained"), "{err}");
            assert!(!err.contains(&token), "{err}");
        }
        assert_eq!(
            clone_credential(github, given(&fine), &store)
                .unwrap()
                .map(|a| a.token.clone()),
            Some(fine.clone())
        );
        assert!(clone_credential(github, None, &store).unwrap().is_none());
        store.set(&fine, "guzino");
        assert_eq!(
            clone_credential(github, None, &store)
                .unwrap()
                .map(|a| a.token.clone()),
            Some(fine.clone())
        );
        // Not GitHub: the stored GitHub token is never sent there.
        let other = "https://gitlab.example.invalid/x/y.git";
        assert!(clone_credential(other, None, &store).unwrap().is_none());
        let theirs = format!("glpat-{}", "x");
        assert_eq!(
            clone_credential(other, given(&theirs), &store)
                .unwrap()
                .map(|a| a.token.clone()),
            Some(theirs)
        );
    }

    /// #1000 review: a token that can write is refused for every host (a percent-encoded
    /// or raw-IP spelling can still reach GitHub), and the stored read token goes only to
    /// github.com and www.github.com, not any other `*.github.com`.
    #[test]
    fn a_write_token_is_refused_everywhere_and_the_read_token_stays_on_github() {
        let store = github_auth::ReadTokenStore::new();
        let fine = format!("github_pat_{}", "spelling_1000");
        store.set(&fine, "guzino");
        for url in [
            "https://gitlab.example.invalid/x/y.git",
            "https://140.82.112.3/o/r.git",
            "https://%67ithub.com/o/r.git",
            "https://github%2ecom/o/r.git",
            "https://gist.github.com/o/r.git",
        ] {
            for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
                let token = format!("{prefix}{}", "spelling1000");
                let err = clone_credential(url, given(&token), &store)
                    .err()
                    .unwrap_or_else(|| panic!("{url}: {prefix} was taken"));
                assert!(!err.contains(&token), "{err}");
            }
        }
        for url in [
            "https://gist.github.com/o/r.git",
            "https://api.github.com/o/r.git",
            "https://codeload.github.com/o/r.git",
            "https://140.82.112.3/o/r.git",
        ] {
            assert!(
                clone_credential(url, None, &store).unwrap().is_none(),
                "{url}"
            );
        }
        for url in [
            "https://www.github.com/o/r.git",
            "https://GitHub.com./o/r.git",
        ] {
            assert_eq!(
                clone_credential(url, None, &store)
                    .unwrap()
                    .map(|a| a.token.clone()),
                Some(fine.clone()),
                "{url}"
            );
        }
    }

    /// The clone route refuses a classic token in the URL before any job starts.
    #[tokio::test]
    async fn a_github_clone_with_a_classic_token_in_the_url_is_refused() {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let secret = format!("ghp_{}", "url_secret_979");
        let (code, reply) = handle_project_create(
            &state,
            &json!({
                "kind": "clone",
                "async": true,
                "source": format!("https://x-access-token:{secret}@github.com/guzino/petard.git"),
            }),
        )
        .await;
        assert_eq!(code, 400, "{reply}");
        assert_eq!(reply["error"], "read_token_refused");
        assert!(!reply.to_string().contains(&secret));
        assert!(state.lock().await.jobs.is_empty());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_selection_fence_outlasts_backticks_in_the_code() {
        assert_eq!(longest_backtick_run("no ticks"), 0);
        assert_eq!(longest_backtick_run("a `b` ```c``` ``"), 3);
        let fence = "`".repeat(
            longest_backtick_run(
                "x
```
y",
            )
            .max(2)
                + 1,
        );
        assert_eq!(fence, "````");
        assert_eq!("`".repeat(longest_backtick_run("plain").max(2) + 1), "```");
    }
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
            key_source: if ready {
                provider::KeySource::Env
            } else {
                provider::KeySource::None
            },
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "m".into(),
            fast_model: String::new(),
            reasoning_effort: String::new(),
            context_window_tokens: None,
            max_rounds: 2,
            scripted_opt_in: false,
            script_queue: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::new(),
            )),
            script_log: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            script_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            script_ctl: Default::default(),
            script_agent: None,
        }
    }

    #[test]
    fn status_snapshot_reports_context_and_omits_the_key() {
        let mut cfg = model(true);
        cfg.api_key = Some("sk-sentinel-do-not-leak".into());
        cfg.model = "grok-4.7".into();
        cfg.reasoning_effort = "high".into();
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), cfg);
        st.last_prompt_tokens = Some(12_000);
        st.last_context_pack_chars = 8_000;
        let snap = st.snapshot();
        let text = snap.to_string();
        assert!(!text.contains("sk-sentinel"));
        assert!(!text.contains("api_key"));
        st.github_read_token
            .set("github_pat_snapshot_sentinel", "guzino");
        let with_token = st.snapshot().to_string();
        assert!(!with_token.contains("github_pat_snapshot_sentinel"));
        assert_eq!(snap["context_window_tokens"], 256_000);
        assert_eq!(snap["context_window_max_tokens"], 256_000);
        assert_eq!(snap["context_used_tokens"], 12_000);
        assert_eq!(snap["model"], "grok-4.7");
        assert_eq!(snap["reasoning_effort"], "high");
        assert_eq!(snap["model_baseline"], "grok-4.7");
        assert_eq!(snap["model_pinned"], false);
        assert!(snap["turn_model"].is_null());
    }

    #[test]
    fn session_context_window_patch_persists_clamps_and_resets_when_unpinned() {
        let mut cfg = model(true);
        cfg.label = "gemini".into();
        cfg.model = "gemini-4-neon".into();
        let mut st = HostState::new("http://127.0.0.1:1".into(), std::env::temp_dir(), cfg);
        assert_eq!(st.snapshot()["context_window_tokens"], 1_000_000);
        assert_eq!(st.snapshot()["context_window_max_tokens"], 1_000_000);

        st.apply_model_post(&json!({
            "scope": "session",
            "context_window_tokens": 256_000
        }))
        .unwrap();
        assert_eq!(st.snapshot()["context_window_tokens"], 256_000);
        assert_eq!(st.snapshot()["context_window_max_tokens"], 1_000_000);

        // Values above model max clamp cleanly to model max.
        st.apply_model_post(&json!({
            "scope": "session",
            "context_window_tokens": 2_000_000
        }))
        .unwrap();
        assert_eq!(st.snapshot()["context_window_tokens"], 1_000_000);

        // Switching to a smaller-window model clamps the saved override.
        st.apply_model_post(&json!({
            "scope": "session",
            "context_window_tokens": 512_000
        }))
        .unwrap();
        st.apply_model_post(&json!({
            "scope": "session",
            "model": "gpt-4o-mini"
        }))
        .unwrap();
        assert_eq!(st.snapshot()["context_window_tokens"], 128_000);
        assert_eq!(st.snapshot()["context_window_max_tokens"], 128_000);

        // Unpinned clear_chat_overrides returns to the baseline model & window.
        st.clear_chat_overrides();
        assert_eq!(st.snapshot()["context_window_tokens"], 1_000_000);
    }

    #[test]
    fn pin_keeps_a_session_override_and_a_turn_override_does_not() {
        let mut cfg = model(true);
        cfg.api_key = Some("sk-sentinel-do-not-leak".into());
        cfg.model = "grok-4.7".into();
        cfg.reasoning_effort = "high".into();
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), cfg);

        st.apply_model_post(&json!({"scope": "session", "model": "grok-4"}))
            .unwrap();
        assert_eq!(st.model.model, "grok-4");
        assert_eq!(st.model_baseline, "grok-4.7");
        st.clear_chat_overrides();
        assert_eq!(st.model.model, "grok-4.7");

        st.apply_model_post(&json!({
            "scope": "session",
            "model": "grok-4",
            "pin": true
        }))
        .unwrap();
        st.clear_chat_overrides();
        assert_eq!(st.model.model, "grok-4");
        assert!(st.composer_pinned);
        assert!(st.turn_model.is_none());

        st.apply_model_post(&json!({
            "scope": "turn",
            "model": "custom-grok",
            "reasoning_effort": "low"
        }))
        .unwrap();
        assert_eq!(st.model.model, "grok-4");
        assert_eq!(st.model.reasoning_effort, "high");
        let once = st.turn_config();
        assert_eq!(once.model, "custom-grok");
        assert_eq!(once.reasoning_effort, "low");
        assert_eq!(st.model.model, "grok-4");
        assert!(st.turn_model.is_none());
        assert_eq!(st.turn_config().model, "grok-4");

        let err = st
            .apply_model_post(&json!({"scope": "turn", "model": "bad\nid"}))
            .unwrap_err();
        assert!(!err.contains("sk-sentinel"));
        let view = st.model_view().to_string();
        assert!(!view.contains("sk-sentinel"));
        assert!(!view.contains("api_key"));

        st.apply_model_post(&json!({"model": "gpt-4o-mini"}))
            .unwrap();
        assert_eq!(st.model.model, "gpt-4o-mini");
        assert_eq!(st.model_baseline, "gpt-4o-mini");
        st.apply_model_post(&json!({"pin": false})).unwrap();
        assert!(!st.composer_pinned);
        assert_eq!(st.model.model, "gpt-4o-mini");
        assert!(st
            .apply_model_post(&json!({"scope": "later", "model": "grok-4"}))
            .is_err());
    }

    #[test]
    fn fast_toggle_uses_the_fast_model_without_replacing_the_session_model() {
        let mut cfg = model(true);
        cfg.api_key = Some("sk-sentinel-do-not-leak".into());
        cfg.label = "xai".into();
        cfg.model = "grok-4.7".into();
        cfg.fast_model = "grok-4-ultra-fast".into();
        cfg.reasoning_effort = "high".into();
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), cfg);
        st.apply_model_post(&json!({"fast": true})).unwrap();
        assert!(st.composer_fast);
        assert_eq!(st.model.model, "grok-4.7");
        assert_eq!(st.model_baseline, "grok-4.7");
        let once = st.turn_config();
        assert_eq!(once.model, "grok-4-ultra-fast");
        assert!(once.reasoning_effort_for_request().is_none());
        let body = provider::completion_request_body(
            &once.model,
            &[],
            &[],
            once.reasoning_effort_for_request().as_deref(),
        );
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        assert_eq!(st.model.model, "grok-4.7");
        assert_eq!(
            st.model.reasoning_effort_for_request().as_deref(),
            Some("high")
        );
        assert!(st.composer_fast);

        st.apply_model_post(&json!({"scope": "session", "model": "grok-4"}))
            .unwrap();
        assert!(!st.composer_fast);
        assert_eq!(st.model.model, "grok-4");
        st.apply_model_post(&json!({"fast": true})).unwrap();
        assert_eq!(st.active_model_id(), "grok-4-ultra-fast");
        st.apply_model_post(&json!({"fast": false})).unwrap();
        assert_eq!(st.turn_config().model, "grok-4");

        let mut bare = model(true);
        bare.fast_model.clear();
        let mut empty = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), bare);
        let err = empty.apply_model_post(&json!({"fast": true})).unwrap_err();
        assert!(!err.contains("sk-sentinel"));
        let view = st.model_view().to_string();
        assert!(!view.contains("api_key"));
        assert!(!view.contains("sk-sentinel"));
    }

    pub(crate) fn test_state(surface: &str) -> Arc<Mutex<HostState>> {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), model(false));
        st.surface_url = surface.to_string();
        // Trusts the fixed test key; `human_routes_tests::send_signed` signs with it.
        st.human = Arc::new(human_sig::Verifier::new(Some(&human_sig::public_key_hex(
            &human_sig::test_keys::human(),
        ))));
        Arc::new(Mutex::new(st))
    }

    pub(crate) fn project(id: &str, root: &Path) -> Project {
        Project {
            id: id.into(),
            name: id.into(),
            kind: "chat".into(),
            toolchain: "none".into(),
            source: None,
            git_branch: None,
            workspace_path: root.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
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
        assert_eq!(
            review_action(rej, Stopping, true),
            ReviewAction::RecordWhileStopping,
            "#982: a reject while stopping is not dropped silently"
        );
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

    /// #982: a reject that lands while the turn stops starts no revision turn; the chat
    /// says so instead of dropping it silently.
    #[tokio::test]
    async fn reject_while_stopping_tells_the_person_no_revision_started() {
        let state = test_state(&closed_surface().await);
        {
            let mut st = state.lock().await;
            st.model = model(true);
            st.project = Some(project("proj-s", &project_dir("stopping")));
            st.status = HostStatus::Stopping;
        }
        let (code, out) = handle_review_feedback(&state, &reject_body(3)).await;
        assert_eq!(code, 200, "{out}");
        assert_eq!(out["action"], "record_while_stopping");
        let st = state.lock().await;
        assert!(st.turn.is_none());
        let last = st.chat.last().unwrap();
        assert!(
            last.text.contains("started no revision turn"),
            "{:?}",
            last.text
        );
    }

    /// #982: a chat that cannot be saved is reported once, not dropped silently.
    #[tokio::test]
    async fn an_unsaved_chat_is_reported() {
        let state = test_state(&closed_surface().await);
        let dir = project_dir("unsaved");
        // `.petard/chat.json` is a directory: the save fails.
        std::fs::create_dir_all(dir.join(".petard").join("chat.json")).unwrap();
        let mut st = state.lock().await;
        st.project = Some(project("proj-u", &dir));
        st.push_chat_msg("user", "hello".into(), None, None);
        st.persist_active_chat();
        assert!(
            st.snapshot()["last_error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Chat not saved")),
            "{}",
            st.snapshot()["last_error"]
        );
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
        // As control forwards it: with the person's signed reject request (#778).
        let signed_body = r#"{"revision":7,"reason":"Add NULL guard"}"#;
        let mut fb = reject_body(7);
        fb["human_request"] =
            json!({ "method": "POST", "target": "/api/review/reject", "body": signed_body });
        let body = fb.to_string();
        let h = crate::human_sig::sign(
            &crate::human_sig::test_keys::human(),
            "POST",
            "/api/review/reject",
            signed_body.as_bytes(),
            crate::human_sig::now_secs(),
        );
        let extra: String = h
            .pairs()
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /review/feedback HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}",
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

    /// `POST /model` signed with the test key, as the desktop app sends it (#778).
    async fn post_model(state: &Arc<Mutex<HostState>>, body: Value) -> (u16, Value) {
        crate::human_routes_tests::send_signed(state, "POST", "/model", &body.to_string()).await
    }

    /// A refused `POST /model` changes nothing, even fields it lists before the bad one.
    #[tokio::test]
    async fn a_refused_model_post_changes_nothing() {
        let state = test_state(&closed_surface().await);
        let before = {
            let st = state.lock().await;
            (
                st.auto_compact,
                st.fast_lane_enabled,
                st.model.public_json(),
            )
        };
        for body in [
            json!({ "api_key": "sk-x", "auto_summarize": !before.0.enabled, "auto_summarize_percent": 60 }),
            json!({ "fast_lane": !before.1, "provider": "bogus" }),
            json!({ "fast_lane": !before.1, "max_rounds": 9, "scope": "nope" }),
            json!({ "auto_summarize_percent": 60, "model": 7 }),
        ] {
            let (code, out) = post_model(&state, body.clone()).await;
            assert_eq!(code, 400, "{body} -> {out}");
            let st = state.lock().await;
            assert_eq!(st.auto_compact, before.0, "{body}");
            assert_eq!(st.fast_lane_enabled, before.1, "{body}");
            assert_eq!(st.model.public_json(), before.2, "{body}");
        }
        // A valid body still applies.
        let (code, _) = post_model(
            &state,
            json!({ "fast_lane": !before.1, "auto_summarize_percent": 60 }),
        )
        .await;
        assert_eq!(code, 200);
        let st = state.lock().await;
        assert_eq!(st.fast_lane_enabled, !before.1);
        assert_eq!(st.auto_compact.percent, 60);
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

    fn done_step(id: &str) -> ChatToolStep {
        ChatToolStep {
            id: id.into(),
            op_id: None,
            round: 1,
            name: "read_memory".into(),
            status: "ok".into(),
            duration_ms: None,
            args_preview: None,
            output_preview: None,
            extra_content: None,
            edit: None,
            output_ref: None,
        }
    }

    #[test]
    fn steer_seals_each_segment_and_resolves_the_turn_id_to_the_newest() {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), model(false));
        st.push_chat_msg("user", "go".into(), None, Some("t-1".into()));
        let root = push_turn_placeholder(&mut st, false);
        st.chat_msg_mut(root).unwrap().turn_id = Some("t-1".into());
        st.chat_msg_mut(root)
            .unwrap()
            .tool_steps
            .push(done_step("a"));

        let s1 = st.push_steer_msg("one".into(), "t-1");
        let seg1 = st.assistant_segment_id(root);
        assert_ne!(seg1, root);
        st.chat_msg_mut(seg1)
            .unwrap()
            .tool_steps
            .push(done_step("b"));
        let s2 = st.push_steer_msg("two".into(), "t-1");
        let seg2 = st.assistant_segment_id(root);
        assert_ne!(seg2, seg1);

        let ids: Vec<u64> = st.chat.iter().skip(1).map(|m| m.id).collect();
        assert_eq!(ids, [root, s1, seg1, s2, seg2]);
        let status = |id: u64| st.chat.iter().find(|m| m.id == id).unwrap().status.clone();
        assert_eq!(status(root).as_deref(), Some("segment"));
        assert_eq!(status(seg1).as_deref(), Some("segment"));
        assert_eq!(status(seg2).as_deref(), Some("running"));
        let tail = st.chat.last().unwrap();
        assert_eq!(tail.text, STUB_TURN_PLACEHOLDER);
        assert_eq!(tail.turn_id.as_deref(), Some("t-1"));
        assert!(last_turn_placeholder(&mut st.chat).is_some_and(|m| m.id == seg2));
    }

    #[test]
    fn a_steer_keeps_the_todo_list_on_the_live_segment() {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), model(false));
        st.push_chat_msg("user", "go".into(), None, Some("t-1".into()));
        let root = push_turn_placeholder(&mut st, false);
        let list = vec![todos::Todo {
            content: "Find the double free".into(),
            status: todos::TodoStatus::InProgress,
        }];
        {
            let m = st.chat_msg_mut(root).unwrap();
            m.turn_id = Some("t-1".into());
            m.tool_steps.push(done_step("a"));
            m.todos = list.clone();
        }
        st.push_steer_msg("also check the timer".into(), "t-1");
        let seg = st.assistant_segment_id(root);
        let find = |id: u64| st.chat.iter().find(|m| m.id == id).unwrap();
        assert_eq!(find(seg).todos, list, "pinned to the live segment");
        assert!(find(root).todos.is_empty(), "shown once");
    }

    #[test]
    fn steer_after_the_reply_text_landed_or_for_another_turn_only_appends() {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), model(false));
        let root = push_turn_placeholder(&mut st, false);
        st.chat_msg_mut(root).unwrap().turn_id = Some("t-1".into());
        let s0 = st.push_steer_msg("other turn".into(), "t-2");
        st.chat_msg_mut(root).unwrap().text = "final answer".into();
        let s1 = st.push_steer_msg("late".into(), "t-1");
        let ids: Vec<u64> = st.chat.iter().map(|m| m.id).collect();
        assert_eq!(ids, [root, s0, s1]);
        assert_eq!(st.chat[0].status.as_deref(), Some("running"));
        assert_eq!(st.assistant_segment_id(root), root);
    }

    #[test]
    fn turn_placeholders_are_ascii_and_still_recognized() {
        for model_ready in [true, false] {
            let mut chat = vec![turn_placeholder(model_ready)];
            assert!(chat[0].text.is_ascii(), "{:?}", chat[0].text);
            assert!(chat[0].text.ends_with("..."));
            assert!(last_turn_placeholder(&mut chat).is_some());
        }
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

    #[tokio::test]
    async fn b1_project_lifecycle_create_list_close_open_delete_and_guards() {
        let ws = std::env::temp_dir().join(format!(
            "petard-b1-lifecycle-{}-{}",
            std::process::id(),
            project_store::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();

        let state = test_state(&closed_surface().await);
        state.lock().await.workspace = ws.clone();

        // 1. Create a chat project -> collision-free id, no PROJECT.md in project root.
        let (code, created) = handle_project_create(
            &state,
            &json!({ "name": "bugsum", "kind": "chat", "toolchain": "c-gnu" }),
        )
        .await;
        assert_eq!(code, 200, "{created}");
        let pid = created["project"]["id"].as_str().unwrap().to_string();
        assert!(pid.starts_with("p-bugsum-"), "{pid}");
        let proj_dir = PathBuf::from(created["project"]["workspace_path"].as_str().unwrap());
        assert!(
            !proj_dir.join("PROJECT.md").exists(),
            "must not pollute project root with PROJECT.md"
        );
        assert!(project_store::meta_path(&proj_dir).is_file());

        // Add a user chat message so we can verify chat persistence across close + reopen.
        {
            let mut st = state.lock().await;
            st.push_chat_msg("user", "inspect sum_array".into(), None, None);
        }

        // 2. List projects shows active project.
        let (code, listed) = handle_projects_list(&state).await;
        assert_eq!(code, 200);
        assert_eq!(listed["active_project_id"], pid);
        assert_eq!(listed["projects"].as_array().unwrap().len(), 1);

        // 2b. Rename (#291): the list, meta.json and the open project all take the new name;
        // a blank name or an unknown id changes nothing.
        let rev = state.lock().await.project_rev;
        let (code, renamed) =
            handle_project_rename(&state, &json!({ "project_id": pid, "name": "  sum bug  " }))
                .await;
        assert_eq!(code, 200, "{renamed}");
        assert_eq!(renamed["name"], "sum bug");
        {
            let st = state.lock().await;
            assert_eq!(st.project.as_ref().unwrap().name, "sum bug");
            assert!(st.project_rev > rev);
        }
        let (_, listed) = handle_projects_list(&state).await;
        assert_eq!(listed["projects"][0]["name"], "sum bug");
        assert_eq!(
            project_store::load_project_meta(&proj_dir).unwrap().name,
            "sum bug"
        );
        for bad in [
            json!({ "project_id": pid, "name": "  " }),
            json!({ "project_id": pid, "name": "a
b" }),
        ] {
            let (code, _) = handle_project_rename(&state, &bad).await;
            assert_eq!(code, 400);
        }
        let (code, _) =
            handle_project_rename(&state, &json!({ "project_id": "p-nope", "name": "x" })).await;
        assert_eq!(code, 404);
        assert_eq!(state.lock().await.project.as_ref().unwrap().name, "sum bug");

        // 3. Delete active project is refused with 409 project_active.
        let (code, del_err) = handle_project_delete(&state, &pid).await;
        assert_eq!(code, 409, "{del_err}");
        assert_eq!(del_err["error"], "project_active");

        // 4. Close while turn is busy returns 409 turn_busy.
        state.lock().await.status = HostStatus::Running;
        let (code, busy) = handle_project_close(&state, &json!({})).await;
        assert_eq!(code, 409, "{busy}");
        assert_eq!(busy["error"], "turn_busy");
        state.lock().await.status = HostStatus::Idle;

        // 5. Close while live targets exist with target_action=ask returns 409 live_targets_active.
        {
            let mut st = state.lock().await;
            st.debugger.attached = true;
            st.debugger.pid = Some(4127);
        }
        let (code, live_err) =
            handle_project_close(&state, &json!({ "target_action": "ask" })).await;
        assert_eq!(code, 409, "{live_err}");
        assert_eq!(live_err["error"], "live_targets_active");
        assert_eq!(live_err["live_targets"], 1);

        // 6. Close with target_action=keep_frozen succeeds and clears active project.
        let (code, closed) =
            handle_project_close(&state, &json!({ "target_action": "keep_frozen" })).await;
        assert_eq!(code, 200, "{closed}");
        assert_eq!(closed["noop"], false);
        assert!(closed["project"].is_null());
        assert!(state.lock().await.project.is_none());

        // Clear simulated debugger attachment before reopening.
        state.lock().await.debugger = DebuggerBrief::default();

        // 7. Reopen restores chat history and reactivates project.
        let (code, reopened) = handle_project_open(&state, &json!({ "project_id": pid })).await;
        assert_eq!(code, 200, "{reopened}");
        assert_eq!(reopened["project"]["id"], pid);
        {
            let st = state.lock().await;
            assert!(
                st.chat.iter().any(|m| m.text == "inspect sum_array"),
                "reopen must restore persisted chat.json"
            );
        }

        // 8. Close and delete removes workspace dir and registry entry.
        let (code, _) = handle_project_close(&state, &json!({})).await;
        assert_eq!(code, 200);
        let (code, deleted) = handle_project_delete(&state, &pid).await;
        assert_eq!(code, 200, "{deleted}");
        assert!(!proj_dir.exists());
        let (_, listed2) = handle_projects_list(&state).await;
        assert!(listed2["projects"].as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&ws);
    }

    fn make_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn b2_mapped_local_open_autodetects_toolchain_and_blocks_traversal() {
        let (surface, mut seen) = fake_surface(|_, _| (200, r#"{"ok":true}"#.into())).await;
        let state = test_state(&surface);
        let ws = project_dir("b2-local-ws");
        let repo_dir = ws.join("repos").join("bitkit-demo");
        std::fs::create_dir_all(repo_dir.join("src")).unwrap();
        std::fs::write(repo_dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn ok() -> bool { true }\n",
        )
        .unwrap();
        state.lock().await.workspace = ws.clone();

        // Traversal and outside-mount paths must fail with 400 and leave project unset.
        for bad in ["../outside", "repos/../../outside", "/etc", ".petard", ""] {
            let (code, err) =
                handle_project_create(&state, &json!({ "kind": "local", "source": bad })).await;
            assert_eq!(code, 400, "expected 400 for {bad:?}, got {err}");
            assert_eq!(err["ok"], false);
            assert!(state.lock().await.project.is_none());
        }

        // Valid mapped local directory opens in place with auto-detected rust-stable toolchain.
        let (code, created) = handle_project_create(
            &state,
            &json!({ "kind": "local", "source": "repos/bitkit-demo" }),
        )
        .await;
        assert_eq!(code, 200, "{created}");
        assert_eq!(created["ok"], true);
        assert_eq!(created["project"]["kind"], "local");
        assert_eq!(created["project"]["name"], "bitkit-demo");
        assert_eq!(created["project"]["toolchain"], "rust-stable");
        let canon_repo = std::fs::canonicalize(&repo_dir).unwrap();
        assert_eq!(
            created["project"]["workspace_path"],
            canon_repo.display().to_string()
        );
        assert!(repo_dir.join(".petard/meta.json").is_file());

        // Verify project_state event was emitted to control.
        let mut saw_project_state = false;
        while let Ok(Some((_, path, _))) =
            tokio::time::timeout(Duration::from_millis(250), seen.recv()).await
        {
            if path == "/events/project_state" {
                saw_project_state = true;
                break;
            }
        }
        assert!(saw_project_state, "local open must broadcast project_state");

        // Closing and unregistering a mapped local project must NOT delete the user's folder.
        let pid = created["project"]["id"].as_str().unwrap().to_string();
        let (code, _) = handle_project_close(&state, &json!({})).await;
        assert_eq!(code, 200);
        let (code, _) = handle_project_delete(&state, &pid).await;
        assert_eq!(code, 200);
        assert!(
            repo_dir.join("Cargo.toml").is_file(),
            "delete_project must never remove mapped local folders outside /workspace/projects"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn b2_streaming_zip_upload_valid_zipslip_and_size_limit() {
        let (surface, mut seen) = fake_surface(|_, _| (200, r#"{"ok":true}"#.into())).await;
        let state = test_state(&surface);
        let ws = project_dir("b2-upload-ws");
        state.lock().await.workspace = ws.clone();

        async fn send_raw(state: &Arc<Mutex<HostState>>, req_bytes: &[u8]) -> (u16, Value) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let st = Arc::clone(state);
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                handle_http(&mut sock, st).await.unwrap();
            });
            let mut sock = TcpStream::connect(addr).await.unwrap();
            sock.write_all(req_bytes).await.unwrap();
            let mut resp = Vec::new();
            sock.read_to_end(&mut resp).await.unwrap();
            let text = String::from_utf8_lossy(&resp);
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let code: u16 = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (code, serde_json::from_str(body).unwrap())
        }

        // 1. Over-limit Content-Length (> 64 MiB) is rejected immediately with 413.
        let over_req = format!(
            "POST /project/upload?name=huge HTTP/1.1\r\nHost: x\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
            mount::MAX_UPLOAD_BYTES + 1
        );
        let (code, body) = send_raw(&state, over_req.as_bytes()).await;
        assert_eq!(code, 413, "{body}");
        assert_eq!(body["error"], "payload_too_large");

        // 2. Zip-slip archive is rejected with 400 zip_unsafe_path and leaves project unset.
        let evil_zip = make_test_zip(&[("../escape.txt", b"nope")]);
        let mut evil_req = format!(
            "POST /project/upload?name=evil HTTP/1.1\r\nHost: x\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
            evil_zip.len()
        )
        .into_bytes();
        evil_req.extend_from_slice(&evil_zip);
        let (code, body) = send_raw(&state, &evil_req).await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(body["error"], "zip_unsafe_path");
        assert!(state.lock().await.project.is_none());

        // 3. Valid zip extracts cleanly, auto-detects node22, writes .petard/meta.json, and emits project_state.
        let ok_zip = make_test_zip(&[
            ("package.json", br#"{"name":"web-app"}"#),
            ("src/index.js", b"console.log('ok');\n"),
        ]);
        let mut ok_req = format!(
            "POST /project/upload?name=web-app HTTP/1.1\r\nHost: x\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
            ok_zip.len()
        )
        .into_bytes();
        ok_req.extend_from_slice(&ok_zip);
        let (code, body) = send_raw(&state, &ok_req).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["project"]["kind"], "upload");
        assert_eq!(body["project"]["name"], "web-app");
        assert_eq!(body["project"]["toolchain"], "node22");
        let extracted = PathBuf::from(body["project"]["workspace_path"].as_str().unwrap());
        assert!(extracted.join("package.json").is_file());
        assert!(extracted.join("src/index.js").is_file());
        assert!(extracted.join(".petard/meta.json").is_file());

        let mut saw_project_state = false;
        while let Ok(Some((_, path, _))) =
            tokio::time::timeout(Duration::from_millis(250), seen.recv()).await
        {
            if path == "/events/project_state" {
                saw_project_state = true;
                break;
            }
        }
        assert!(saw_project_state, "zip upload must broadcast project_state");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn b4_async_clone_validation_rejects_branch_flags_depth_and_ssrf() {
        let state = test_state(&closed_surface().await);
        for (label, payload) in [
            (
                "branch-flag",
                json!({
                    "kind": "clone",
                    "async": true,
                    "source": "https://github.com/org/repo.git",
                    "branch": "--upload-pack=evil"
                }),
            ),
            (
                "depth-oob",
                json!({
                    "kind": "clone",
                    "async": true,
                    "source": "https://github.com/org/repo.git",
                    "depth": 5000
                }),
            ),
            (
                "ssrf",
                json!({
                    "kind": "clone",
                    "async": true,
                    "source": "https://127.0.0.1/org/repo.git"
                }),
            ),
            (
                "non-github",
                json!({
                    "kind": "github",
                    "async": true,
                    "source": "https://gitlab.com/org/repo.git"
                }),
            ),
        ] {
            let (code, body) = handle_project_create(&state, &payload).await;
            assert_eq!(code, 400, "expected 400 for {label}, got {body}");
            assert_eq!(body["ok"], false);
        }
    }

    /// #1031 (ab3d #1034 item 1): a clone made here records its URL as the project's Fetch
    /// origin, in memory; other projects (and a failed clone) record none, and the status
    /// names the open project's origin.
    #[tokio::test]
    async fn a_clone_made_here_records_the_fetch_origin() {
        let (surface, _seen) = fake_surface(|_, _| (200, r#"{"ok":true}"#.into())).await;
        let state = test_state(&surface);
        let ws = project_dir("fetch-origin-ws");
        state.lock().await.workspace = ws.clone();
        let project = |id: &str, kind: &str, status: &str, source: Option<&str>| Project {
            id: id.into(),
            name: id.into(),
            kind: kind.into(),
            toolchain: "none".into(),
            source: source.map(str::to_string),
            git_branch: None,
            workspace_path: ws.join(id).display().to_string(),
            mount_status: status.into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
        };
        for p in [
            project("p-local", "local", "ready", Some("repos/x")),
            project(
                "p-upload",
                "upload",
                "ready",
                Some("https://github.com/o/u"),
            ),
            project(
                "p-failed",
                "github",
                "failed",
                Some("https://github.com/o/f"),
            ),
        ] {
            let (code, v) = activate_created_project(&state, p).await;
            assert_eq!(code, 200, "{v}");
        }
        assert!(state.lock().await.fetch_origins.is_empty());
        assert_eq!(state.lock().await.snapshot()["fetch_origin"], Value::Null);
        let (code, v) = activate_created_project(
            &state,
            project("p-gh", "github", "ready", Some("https://github.com/o/r")),
        )
        .await;
        assert_eq!(code, 200, "{v}");
        let st = state.lock().await;
        assert_eq!(
            st.fetch_origins.get("p-gh").map(String::as_str),
            Some("https://github.com/o/r")
        );
        assert_eq!(st.fetch_origins.len(), 1);
        assert_eq!(st.snapshot()["fetch_origin"], "https://github.com/o/r");
        drop(st);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn b4_async_clone_job_polling_cancel_scrubbing_and_completion() {
        let (surface, mut seen) = fake_surface(|_, _| (200, r#"{"ok":true}"#.into())).await;
        let state = test_state(&surface);
        let ws = project_dir("b4-async-ws");
        state.lock().await.workspace = ws.clone();

        // 1. Start an async clone with embedded credentials; verify 202 + zero token leak + cancel.
        // Another host's token: a GitHub token that can write is refused for every host
        // (#1000 review).
        let secret_owned = format!("{}-{}", "glpat", "AsyncSecretToken777");
        let secret = secret_owned.as_str();
        let (code, resp) = handle_project_create(
            &state,
            &json!({
                "kind": "clone",
                "async": true,
                "name": "secret-repo",
                "source": format!("https://alice:{secret}@example.invalid/org/secret-repo.git"),
                "branch": "main",
                "depth": 1,
            }),
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        assert_eq!(resp["async"], true);
        let resp_str = resp.to_string();
        assert!(
            !resp_str.contains(secret),
            "202 response leaked token: {resp_str}"
        );
        let job_id = resp["job"]["job_id"].as_str().unwrap().to_string();

        // Poll GET /project/jobs/:id
        let (code, polled) = handle_project_job_get(&state, &job_id).await;
        assert_eq!(code, 200, "{polled}");
        assert_eq!(polled["job"]["job_id"], job_id);
        assert!(!polled.to_string().contains(secret));

        // Cancel POST /project/jobs/:id/cancel
        let (code, cancel_resp) = handle_project_job_cancel(&state, &job_id).await;
        assert_eq!(code, 200, "{cancel_resp}");

        // Wait until terminal state (cancelled or failed) and verify no secret leaked.
        let mut final_job = Value::Null;
        for _ in 0..80 {
            let (_, cur) = handle_project_job_get(&state, &job_id).await;
            let st = cur["job"]["state"].as_str().unwrap_or("");
            if matches!(st, "cancelled" | "failed" | "succeeded") {
                final_job = cur;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            matches!(
                final_job["job"]["state"].as_str(),
                Some("cancelled" | "failed")
            ),
            "expected terminal cancelled/failed, got {final_job}"
        );
        assert!(!final_job.to_string().contains(secret));

        // Unknown job returns 404.
        let (code, _) = handle_project_job_get(&state, "job-does-not-exist").await;
        assert_eq!(code, 404);

        // 2. End-to-end completion via run_clone_job against a local git repo:
        // verifies toolchain auto-detect, .petard/meta.json, WS project_job + project_state.
        let origin_repo = ws.join("origin-rust");
        std::fs::create_dir_all(&origin_repo).unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&origin_repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if git_ok {
            std::fs::write(origin_repo.join("Cargo.toml"), "[package]\nname = \"b4\"\n").unwrap();
            for args in [
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "user.name", "Test"],
                vec!["add", "."],
                vec!["commit", "-m", "init"],
            ] {
                assert!(std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&origin_repo)
                    .status()
                    .unwrap()
                    .success());
            }
            let job2_id = generate_job_id();
            let now = project_store::now_ms();
            let job2 = ProjectJob {
                job_id: job2_id.clone(),
                kind: "clone".into(),
                name: "b4-rust".into(),
                source: origin_repo.display().to_string(),
                branch: Some("main".into()),
                depth: 1,
                toolchain: "auto".into(),
                state: "queued".into(),
                phase: "queued".into(),
                progress_pct: Some(0),
                message: "Queued".into(),
                error: None,
                project: None,
                created_at_ms: now,
                updated_at_ms: now,
            };
            let (tx, rx) = tokio::sync::watch::channel(false);
            state.lock().await.jobs.insert(
                job2_id.clone(),
                ProjectJobEntry {
                    job: job2,
                    cancel_tx: tx,
                },
            );
            run_clone_job(
                Arc::clone(&state),
                ws.clone(),
                job2_id.clone(),
                "clone".into(),
                "b4-rust".into(),
                origin_repo.display().to_string(),
                Some("main".into()),
                1,
                "auto".into(),
                true,
                None,
                rx,
            )
            .await;

            let (code, done) = handle_project_job_get(&state, &job2_id).await;
            assert_eq!(code, 200, "{done}");
            assert_eq!(done["job"]["state"], "succeeded", "{done}");
            assert_eq!(done["job"]["progress_pct"], 100);
            assert_eq!(done["job"]["toolchain"], "rust-stable");
            let proj_path =
                PathBuf::from(done["job"]["project"]["workspace_path"].as_str().unwrap());
            assert!(proj_path.join("Cargo.toml").is_file());
            assert!(proj_path.join(".petard/meta.json").is_file());

            let mut saw_job_evt = false;
            let mut saw_state_evt = false;
            while let Ok(Some((_, path, body))) =
                tokio::time::timeout(Duration::from_millis(250), seen.recv()).await
            {
                assert!(!body.contains(secret), "WS event leaked secret: {body}");
                if path == "/events/project_job" {
                    saw_job_evt = true;
                } else if path == "/events/project_state" {
                    saw_state_evt = true;
                }
            }
            assert!(saw_job_evt, "must emit /events/project_job");
            assert!(saw_state_evt, "must emit /events/project_state");
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn chat_gate_allows_all_ready_workspace_project_kinds_and_rejects_none() {
        assert!(check_chat_project_ready(None).is_err());

        for kind in ["chat", "local", "upload", "clone", "git", "github"] {
            let p = Project {
                id: format!("p-{kind}-1"),
                name: format!("proj-{kind}"),
                kind: kind.into(),
                toolchain: "rust-stable".into(),
                source: None,
                git_branch: None,
                workspace_path: "/workspace/projects/p-1".into(),
                mount_status: "ready".into(),
                mount_note: String::new(),
                created_at_ms: 0,
                last_opened_at_ms: 0,
            };
            assert!(
                check_chat_project_ready(Some(&p)).is_ok(),
                "kind={kind} should be accepted by chat gate"
            );
        }

        let not_ready = Project {
            id: "p-err-1".into(),
            name: "proj-err".into(),
            kind: "github".into(),
            toolchain: "rust-stable".into(),
            source: None,
            git_branch: None,
            workspace_path: "/workspace/projects/p-err-1".into(),
            mount_status: "pending".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
        };
        assert!(check_chat_project_ready(Some(&not_ready)).is_err());

        let unknown_kind = Project {
            kind: "unknown".into(),
            mount_status: "ready".into(),
            ..not_ready
        };
        assert!(check_chat_project_ready(Some(&unknown_kind)).is_err());
    }

    #[tokio::test]
    async fn chat_clear_starts_a_fresh_thread_and_keeps_the_open_project() {
        let state = test_state("http://127.0.0.1:1");
        let (code, body) = handle_chat_clear(&state).await;
        assert_eq!((code, body["error"].as_str()), (409, Some("no_project")));

        let root = project_dir("chat-clear");
        for kind in ["upload", "local", "clone", "github", "chat"] {
            let rev0 = {
                let mut st = state.lock().await;
                st.project = Some(Project {
                    kind: kind.into(),
                    ..project(&format!("p-{kind}"), &root)
                });
                st.push_chat_msg("user", "hello".into(), None, None);
                st.push_chat_msg("assistant", "hi".into(), None, None);
                st.status = HostStatus::Running;
                st.chat_rev
            };
            let (code, body) = handle_chat_clear(&state).await;
            assert_eq!((code, body["error"].as_str()), (409, Some("turn_busy")));
            assert_eq!(
                state.lock().await.chat.len(),
                2,
                "busy turn keeps the thread"
            );

            state.lock().await.status = HostStatus::Idle;
            let (code, body) = handle_chat_clear(&state).await;
            assert_eq!(code, 200, "{body}");
            assert_eq!(body["project"]["id"], format!("p-{kind}"));
            assert_eq!(body["project"]["kind"], kind);
            let st = state.lock().await;
            assert!(st.chat.is_empty());
            assert!(st.chat_rev > rev0);
            let p = st.project.as_ref().unwrap();
            assert_eq!(
                (p.id.as_str(), p.kind.as_str()),
                (format!("p-{kind}").as_str(), kind)
            );
            assert!(check_chat_project_ready(Some(p)).is_ok());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
