// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host chat client for the Agents tab via the surface's `/api` proxies.
//!
//! Wire DTOs accept both the original `{ role, text }` transcript and the richer message
//! shape (`id`, `turn_id`, `session_id`, `agent_id`, `tool_steps`, `thinking`, `usage`, `rev`).
//! Every added field is optional, and malformed list entries are dropped instead of failing
//! the whole transcript.

use crate::endpoints;
use crate::entry::flows::clone::{CloneAuth, JobProgress};
use crate::github::TransientToken;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static PROJECT_CREATES: Mutex<(u64, Option<Instant>)> = Mutex::new((0, None));

/// Count and time of the latest `sandbox` create from `start_new_chat`, so the shell can tell a project
/// switch this client asked for from one made elsewhere.
pub fn project_create_marker() -> Option<(u64, Instant)> {
    PROJECT_CREATES
        .lock()
        .ok()
        .and_then(|g| g.1.map(|at| (g.0, at)))
}

fn note_project_create() {
    if let Ok(mut g) = PROJECT_CREATES.lock() {
        g.0 += 1;
        g.1 = Some(Instant::now());
    }
}

/// Persistent egui widget ID for the Agents chat composer TextEdit (focused by bottom-bar Play when idle).
pub const COMPOSER_DRAFT_ID: &str = "agents_chat_draft";

/// Session and agent id used when the host omits them (single-agent hosts).
pub const PRIMARY_ID: &str = "primary";

const GET_TIMEOUT: Duration = Duration::from_millis(1200);
const POST_TIMEOUT: Duration = Duration::from_secs(30);

fn primary_id() -> String {
    PRIMARY_ID.to_string()
}

fn lenient_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Option::<Vec<Value>>::deserialize(d)?.unwrap_or_default();
    Ok(raw
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

fn lenient_opt<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Option::<Value>::deserialize(d)?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ThinkingSegment {
    #[serde(default)]
    pub round: u32,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Model explanation emitted alongside tool calls during an intermediate round.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoundExplanation {
    #[serde(default)]
    pub round: u32,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Host `ChatToolStep`: `{id, op_id, round, name, status, duration_ms, args_preview,
/// output_preview}`. `call_id` / `tool` are accepted as older aliases; `class`, `summary`
/// and `links` are optional extras the host may add later.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ChatToolStep {
    #[serde(default, alias = "call_id")]
    pub id: Option<String>,
    #[serde(default)]
    pub op_id: Option<String>,
    #[serde(default)]
    pub round: Option<u32>,
    #[serde(default, alias = "tool")]
    pub name: String,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub args_preview: Option<String>,
    #[serde(default)]
    pub output_preview: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub links: Vec<Value>,
    /// `workspace_patch` / `workspace_write`: `{path, old, new, write, replace_all,
    /// truncated}`, capped and scrubbed by the host (#982).
    #[serde(default)]
    pub edit: Option<Value>,
    /// Id of the full output, for `GET /chat/tool_output?id=` (#982).
    #[serde(default)]
    pub output_ref: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct GateResolution {
    #[serde(default)]
    pub pause_id: Option<u64>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub addr: Option<Value>,
    #[serde(default)]
    pub len: Option<u64>,
    #[serde(default)]
    pub op_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    /// Prompt tokens the provider served from its prompt cache; absent when not reported.
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

/// What a chat summary replaced and how it was made (`status: "summary"` messages).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CompactionInfo {
    #[serde(default)]
    pub replaced_messages: usize,
    #[serde(default)]
    pub kept_tail_turns: usize,
    /// `warm` (primary model reading its prompt cache) or `cold` (fast model).
    #[serde(default)]
    pub cache: String,
    /// Workspace-relative archive of the replaced messages.
    #[serde(default)]
    pub archive: Option<String>,
    /// Made by auto-summarize (a request neared the context limit), not by a manual summarize.
    #[serde(default)]
    pub automatic: bool,
    /// Projected request size that triggered an automatic summary.
    #[serde(default)]
    pub tokens_before: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct ChatReplyQuote {
    pub author: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
}

/// A file or image recorded on a user message (`GET /api/chat`, issue #173).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ChatAttachmentMeta {
    pub id: String,
    /// `workspace_file` | `file` | `image`.
    pub kind: String,
    pub label: String,
    pub media_type: String,
    pub bytes: u64,
    pub path: Option<String>,
    pub staged: Option<String>,
}

impl ChatAttachmentMeta {
    pub fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }
}

/// An attachment the composer sends with `POST /api/chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutgoingAttachment {
    /// A file in the project, by project-relative path (the host reads it in place).
    WorkspaceFile { path: String },
    /// A file from outside the project.
    File {
        label: String,
        media_type: String,
        data: Arc<Vec<u8>>,
    },
    Image {
        label: String,
        media_type: String,
        data: Arc<Vec<u8>>,
    },
}

impl OutgoingAttachment {
    pub fn label(&self) -> String {
        match self {
            Self::WorkspaceFile { path } => path.rsplit('/').next().unwrap_or(path).to_string(),
            Self::File { label, .. } | Self::Image { label, .. } => label.clone(),
        }
    }

    pub fn bytes(&self) -> Option<usize> {
        match self {
            Self::WorkspaceFile { .. } => None,
            Self::File { data, .. } | Self::Image { data, .. } => Some(data.len()),
        }
    }

    /// The `attachments[]` entry for `POST /api/chat`.
    pub fn to_json(&self) -> Value {
        match self {
            Self::WorkspaceFile { path } => json!({ "kind": "workspace_file", "path": path }),
            Self::File {
                label,
                media_type,
                data,
            } => json!({
                "kind": "file",
                "label": label,
                "media_type": media_type,
                "encoding": "base64",
                "data": base64_encode(data),
            }),
            Self::Image {
                label,
                media_type,
                data,
            } => json!({
                "kind": "image",
                "label": label,
                "media_type": media_type,
                "encoding": "base64",
                "data": base64_encode(data),
            }),
        }
    }

    /// What the local echo of the user message shows until the host answers.
    pub fn local_meta(&self) -> ChatAttachmentMeta {
        let (kind, media_type, path) = match self {
            Self::WorkspaceFile { path } => ("workspace_file", String::new(), Some(path.clone())),
            Self::File { media_type, .. } => ("file", media_type.clone(), None),
            Self::Image { media_type, .. } => ("image", media_type.clone(), None),
        };
        ChatAttachmentMeta {
            id: String::new(),
            kind: kind.into(),
            label: self.label(),
            media_type,
            bytes: self.bytes().unwrap_or(0) as u64,
            path,
            staged: None,
        }
    }
}

/// Standard base64 with padding (attachment upload).
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Standard base64 decode (attachment download); `None` on bad input.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct ChatSelectionAttachment {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChatMessage {
    /// Monotonic host id; `0` on hosts that predate message ids and for local echoes.
    #[serde(default)]
    pub id: u64,
    #[serde(default = "primary_id")]
    pub session_id: String,
    #[serde(default = "primary_id")]
    pub agent_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    /// Host message status: `running` | `segment` | `final` | `steer` | `steer_undelivered` |
    /// `review` | `system` | `stopped` | `error` (older payloads called it `kind`).
    #[serde(default, alias = "kind")]
    pub status: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub rounds: Option<u32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub thinking: Vec<ThinkingSegment>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub round_explanations: Vec<RoundExplanation>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub tool_steps: Vec<ChatToolStep>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub gate_resolutions: Vec<GateResolution>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub usage: Option<TokenUsage>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub delegations: Vec<crate::transport::AgentRunSummary>,
    /// The agent's todo list for this turn (`update_todos`, #166).
    #[serde(default, deserialize_with = "lenient_vec")]
    pub todos: Vec<TodoItem>,
    /// Questions the agent asked in this turn (`ask_user`, #166).
    #[serde(default, deserialize_with = "lenient_vec")]
    pub asks: Vec<AskCard>,
    /// Optional reply quote pill rendered above a user bubble.
    #[serde(default, deserialize_with = "lenient_opt")]
    pub reply_to: Option<ChatReplyQuote>,
    /// Optional code selection card rendered above a user bubble.
    #[serde(default, deserialize_with = "lenient_opt")]
    pub selection: Option<ChatSelectionAttachment>,
    /// Files and images sent with this user message.
    #[serde(default, deserialize_with = "lenient_vec")]
    pub attachments: Vec<ChatAttachmentMeta>,
    /// Set on a chat summary (`role: "system"`, `status: "summary"`).
    #[serde(default)]
    pub compaction: Option<CompactionInfo>,
}

/// One step of the agent's todo list. `status`: `pending` | `in_progress` | `completed`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskQuestion {
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub options: Vec<AskOption>,
}

/// One `ask_user` call: open until answered or cancelled.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskCard {
    pub call_id: String,
    #[serde(default)]
    pub questions: Vec<AskQuestion>,
    /// By question text: a label, several labels, or free text.
    #[serde(default)]
    pub answers: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub cancelled: bool,
}

impl AskCard {
    pub fn is_open(&self) -> bool {
        self.answers.is_none() && !self.cancelled
    }
}

/// The question the running turn waits on: an open card on a running assistant message.
pub fn open_question(messages: &[ChatMessage]) -> Option<&AskCard> {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == "assistant" && m.status.as_deref() == Some("running"))
        .flat_map(|m| m.asks.iter())
        .find(|c| c.is_open())
}

impl Default for ChatMessage {
    fn default() -> Self {
        Self::local("", "")
    }
}

/// Older hosts seeded each opened project with `Project <name> (<id>) ready at <path>. ...`;
/// saved `chat.json` files still carry it, so the stream never paints it.
pub fn is_ready_banner(msg: &ChatMessage) -> bool {
    msg.role == "system" && msg.text.starts_with("Project ") && msg.text.contains(" ready at ")
}

impl ChatMessage {
    pub fn local(role: &str, text: &str) -> Self {
        Self {
            id: 0,
            session_id: primary_id(),
            agent_id: primary_id(),
            role: role.into(),
            text: text.into(),
            turn_id: None,
            status: None,
            model: None,
            rounds: None,
            duration_ms: None,
            thinking: Vec::new(),
            round_explanations: Vec::new(),
            tool_steps: Vec::new(),
            gate_resolutions: Vec::new(),
            usage: None,
            delegations: Vec::new(),
            todos: Vec::new(),
            asks: Vec::new(),
            reply_to: None,
            selection: None,
            attachments: Vec::new(),
            compaction: None,
        }
    }

    /// A chat summary standing in for the older conversation.
    pub fn is_summary(&self) -> bool {
        self.status.as_deref() == Some("summary")
    }

    /// True for the in-flight assistant line a turn rewrites when it finishes.
    /// `continuing` is that same line while the host keeps the turn open.
    pub fn is_placeholder(&self) -> bool {
        match self.status.as_deref() {
            Some("running" | "placeholder" | "continuing") => self.role == "assistant",
            Some(_) => false,
            None => {
                self.role == "assistant"
                    && (self.text.starts_with("Running model")
                        || self.text.starts_with("Running stub")
                        || self.text == SENDING_PLACEHOLDER)
            }
        }
    }

    /// Assistant work the host sealed when a mid-turn steer landed; the turn continues in a
    /// newer assistant message below the steer.
    pub fn is_steer_segment(&self) -> bool {
        self.role == "assistant" && self.status.as_deref() == Some("segment")
    }
}

const SENDING_PLACEHOLDER: &str = "Sending...";

/// True for the `Sending...` line this app adds under a prompt until the host answers.
fn is_local_sending(m: &ChatMessage) -> bool {
    m.id == 0 && m.role == "assistant" && m.text == SENDING_PLACEHOLDER
}

/// Drops `Sending...` lines left over from earlier sends, so at most one shows: the newest.
fn retire_local_sending(messages: &mut Vec<ChatMessage>) {
    messages.retain(|m| !is_local_sending(m));
}

/// Takes back the prompt and `Sending...` line a refused or failed send added, so nothing
/// spins for a turn that never started. The prompt goes back to the composer instead.
fn drop_local_echo(messages: &mut Vec<ChatMessage>, prompt: &str) {
    if messages.last().is_some_and(is_local_sending) {
        messages.pop();
    }
    if messages
        .last()
        .is_some_and(|m| m.id == 0 && m.role == "user" && m.text == prompt)
    {
        messages.pop();
    }
}

const CHAT_PROJECT_KINDS: [&str; 6] = ["chat", "local", "upload", "clone", "git", "github"];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatProject {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mount_status: String,
    /// Toolchain profile: `none`, `c-gnu`, `python3`, `node22`, `rust-stable`,
    /// `go-stable`. Empty on hosts that don't report it.
    #[serde(default)]
    pub toolchain: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChatState {
    pub reachable: bool,
    pub host_status: String,
    pub session_id: String,
    pub provider: String,
    pub provider_ready: bool,
    pub project: Option<ChatProject>,
    pub messages: Vec<ChatMessage>,
    /// Each spawned agent's own chat, keyed by agent id (`researcher-1`); shown in its tab.
    pub workers: std::collections::BTreeMap<String, Vec<ChatMessage>>,
    /// Transcript revision from hosts that report one; enables `?since_rev=` polling.
    pub rev: Option<u64>,
    pub last_error: Option<String>,
    pub action_error: Option<String>,
    /// Bumped when an action (send, resend, new chat, summarize) starts, so the same error
    /// from a repeated action still reaches the bottom bar each time.
    pub action_seq: u64,
    /// Why the last chat poll could not reach the sandbox; cleared by the next poll that does.
    pub offline_error: Option<String>,
    pub busy: bool,
    pub sending: bool,
    /// Text of a send the host refused, so the composer can restore it.
    pub rejected_draft: Option<String>,
    /// Attachments of a send the host refused, restored to the composer with the draft.
    pub rejected_attachments: Option<Vec<OutgoingAttachment>>,
    /// One-line outcome of a steer the composer should show (taken once).
    pub steer_notice: Option<String>,
    /// The `ask_user` calls whose answers did not reach the host; their cards take Submit
    /// again (taken once, #982). One entry per card: two failures in one frame both count.
    pub failed_answers: Vec<String>,
    /// The host is summarizing the chat; sending waits for it.
    pub compacting: bool,
    /// Why the last summarize failed, as the host reports it.
    pub compaction_error: Option<String>,
}

/// `Lost connection to the host (127.0.0.1:7410)` from a poll error that starts with the URL
/// it tried, or without the address when the error names none.
pub fn offline_summary(err: &str) -> String {
    let authority = err
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', ' ', '?']).next().unwrap_or(""))
        .filter(|a| !a.is_empty());
    match authority {
        Some(a) => format!("Lost connection to the host ({a})"),
        None => "Lost connection to the host".to_string(),
    }
}

impl ChatState {
    /// The sandbox answered after being unreachable (for example a control container restart):
    /// drop errors raised during the outage and the transcript revision so the next poll pulls a
    /// full transcript from the restarted host. A rejected draft stays for the composer.
    pub fn on_reconnect(&mut self) {
        self.offline_error = None;
        self.action_error = None;
        self.rev = None;
    }

    /// One-line bottom-bar notice while the host cannot be reached, if it cannot. The raw
    /// transport error stays out of it; the title bar's connection icon carries the state.
    pub fn offline_notice(&self) -> Option<String> {
        self.offline_error
            .as_deref()
            .filter(|_| !self.reachable)
            .map(offline_summary)
    }

    /// True when the host has any project open, ready or not. `Init Chat` only shows (and only
    /// ever creates a `sandbox` project) when this is false.
    pub fn has_active_project(&self) -> bool {
        self.project.as_ref().is_some_and(|p| !p.id.is_empty())
    }

    /// True when the open project can take a chat turn. Mirrors the host's
    /// `check_chat_project_ready`: every workspace kind, mounted.
    pub fn has_chat_project(&self) -> bool {
        self.project.as_ref().is_some_and(|p| {
            !p.id.is_empty()
                && CHAT_PROJECT_KINDS.contains(&p.kind.as_str())
                && matches!(p.mount_status.as_str(), "ready" | "sandbox_ready")
        })
    }

    /// True once the transcript holds a user or assistant message. The host seeds every new
    /// chat project with a `system` "Project ... ready" line, which alone still counts as empty.
    pub fn has_conversation(&self) -> bool {
        self.messages
            .iter()
            .any(|m| m.role != "system" && m.status.as_deref() != Some("system"))
    }

    pub fn turn_busy(&self) -> bool {
        matches!(
            self.host_status.as_str(),
            "starting" | "running" | "pausing" | "paused" | "stopping"
        ) || self.busy
            || self.sending
            || self.compacting
    }
}

#[derive(Debug, Deserialize)]
struct StatusBody {
    #[serde(default)]
    status: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default, deserialize_with = "lenient_vec")]
    chat: Vec<ChatMessage>,
    /// A chat summarize is running on the host.
    #[serde(default)]
    compacting: bool,
    #[serde(default)]
    compaction_error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatGetBody {
    #[serde(default, deserialize_with = "lenient_vec")]
    chat: Vec<ChatMessage>,
    /// Absent on hosts that predate per-agent chats.
    #[serde(default)]
    workers: std::collections::BTreeMap<String, Vec<ChatMessage>>,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
    #[serde(default)]
    rev: Option<u64>,
    #[serde(default)]
    unchanged: bool,
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    /// Human-readable detail (`attachment_rejected`).
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default, deserialize_with = "lenient_vec")]
    chat: Vec<ChatMessage>,
    #[serde(default)]
    rev: Option<u64>,
}

/// Merge a successful `/api/host/status` (or host `/status`) payload into chat state.
pub fn apply_status_json(state: &mut ChatState, value: Value) {
    match serde_json::from_value::<StatusBody>(value) {
        Ok(body) => {
            if !state.reachable {
                state.on_reconnect();
            }
            state.reachable = true;
            state.compacting = body.compacting;
            state.compaction_error = body.compaction_error;
            if !state.sending && !state.busy {
                state.host_status = body.status;
                state.session_id = body.session_id;
                state.provider = body.provider;
                state.provider_ready = body.provider_ready;
                state.last_error = body.last_error;
                state.project = body.project;
                // Status chat can lag /api/chat; only adopt when it grows or matches.
                if body.chat.len() >= state.messages.len() {
                    state.messages = body.chat;
                }
            }
        }
        Err(e) => {
            state.reachable = false;
            state.action_error = Some(format!("bad status json: {e}"));
        }
    }
}

pub fn mark_unreachable(state: &mut ChatState) {
    state.reachable = false;
    if state.host_status.is_empty() {
        state.host_status = "offline".into();
    }
}

/// Merge a `GET /chat` body. Errors when the body could not be parsed.
fn apply_chat_get(state: &mut ChatState, value: Value) -> Result<(), String> {
    let body = serde_json::from_value::<ChatGetBody>(value).map_err(|e| e.to_string())?;
    if !state.reachable {
        state.on_reconnect();
    }
    state.reachable = true;
    state.offline_error = None;
    if body.rev.is_some() {
        state.rev = body.rev;
    }
    if body.unchanged {
        return Ok(());
    }
    state.messages = body.chat;
    state.workers = body.workers;
    state.project = body.project;
    if !body.provider.is_empty() {
        state.provider = body.provider;
    }
    state.provider_ready = body.provider_ready;
    Ok(())
}

fn get_json(path_surface: &str, path_host: &str) -> Result<Value, String> {
    let _held = crate::endpoints::hold();
    let mut last = "unreachable".to_string();
    for (_src, url) in endpoints::current().candidates(path_surface, path_host) {
        match ureq::get(&url).timeout(GET_TIMEOUT).call() {
            Ok(resp) => {
                return resp
                    .into_json::<Value>()
                    .map_err(|e| format!("bad json: {e}"));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_json::<Value>().unwrap_or(Value::Null);
                let why = body
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request rejected");
                last = format!("HTTP {code}: {why}");
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

/// A failed chat poll: unreachable is the offline banner's; a refusal from a host that
/// answered (`HTTP 4xx`) is an error the person sees, not a silent stale chat (#982).
pub(crate) fn note_refresh_error(g: &mut ChatState, e: String) {
    if e.starts_with("HTTP 4") {
        g.action_error = Some(format!("Chat not refreshed: {e}"));
    } else if !g.reachable {
        g.offline_error = Some(e);
    }
}

/// The one URL a non-idempotent POST may go to: the first (active) endpoint candidate.
/// A POST is never retried on a fallback URL, since the first request may already have landed.
fn post_target(candidates: Vec<(String, String)>) -> Option<String> {
    candidates.into_iter().next().map(|(_, url)| url)
}

/// Sends one POST and returns `(status, body)`; HTTP error statuses are returned, not retried.
fn post_once(
    path_surface: &str,
    path_host: &str,
    body: Option<Value>,
) -> Result<(u16, Value), String> {
    let _held = crate::endpoints::hold();
    let url = post_target(endpoints::current().candidates(path_surface, path_host))
        .ok_or_else(|| "no endpoint configured".to_string())?;
    // Signed: some of these (`/chat/clear`) are human-only, and a signature costs a route
    // that is not nothing.
    let req = ureq::post(&url).timeout(POST_TIMEOUT);
    let result = match body {
        Some(v) => crate::human_key::send_json(req, &v),
        None => crate::human_key::call(req),
    };
    match result {
        Ok(resp) => {
            let code = resp.status();
            let value = resp
                .into_json::<Value>()
                .map_err(|e| format!("bad json: {e}"))?;
            Ok((code, value))
        }
        Err(ureq::Error::Status(code, resp)) => {
            Ok((code, resp.into_json::<Value>().unwrap_or(Value::Null)))
        }
        Err(e) => Err(e.to_string()),
    }
}

fn chat_get_path(rev: Option<u64>) -> (String, String) {
    match rev {
        Some(r) => (
            format!("/api/chat?since_rev={r}"),
            format!("/chat?since_rev={r}"),
        ),
        None => ("/api/chat".into(), "/chat".into()),
    }
}

pub fn refresh_chat(slot: &Arc<Mutex<ChatState>>) {
    let rev = slot.lock().ok().and_then(|g| g.rev);
    let (surface, host) = chat_get_path(rev);
    match get_json(&surface, &host) {
        Ok(value) => {
            if let Ok(mut g) = slot.lock() {
                if g.sending || g.busy {
                    return;
                }
                if let Err(e) = apply_chat_get(&mut g, value) {
                    g.action_error = Some(format!("bad chat json: {e}"));
                }
            }
        }
        Err(e) => {
            if let Ok(mut g) = slot.lock() {
                note_refresh_error(&mut g, e);
            }
        }
    }
}

/// What header `Init Chat` / `New` and `/new` ask the host for.
#[derive(Debug, Clone, PartialEq)]
pub enum NewChat {
    /// `POST /chat/clear`: a fresh thread in the open project, which stays open.
    ClearThread,
    /// `POST /project` for an empty `sandbox` chat project; only when nothing is open.
    CreateSandbox,
}

impl NewChat {
    pub fn for_state(state: &ChatState) -> Self {
        if state.has_active_project() {
            Self::ClearThread
        } else {
            Self::CreateSandbox
        }
    }

    /// `(surface path, host path, body)` of the request.
    pub fn request(&self) -> (&'static str, &'static str, Value) {
        match self {
            Self::ClearThread => ("/api/chat/clear", "/chat/clear", json!({})),
            Self::CreateSandbox => (
                "/api/project",
                "/project",
                json!({ "name": "sandbox", "kind": "chat", "toolchain": "none" }),
            ),
        }
    }
}

/// Header `Init Chat` / `New` and `/new`: clears the thread of the open project, or creates a
/// `sandbox` chat project when none is open.
/// Asks the host to summarize the chat, keeping the last `keep_tail_turns` turns verbatim.
/// The host answers 202 and works in the background; `compacting` stays set until a status
/// poll reports it done, and the chat refresh brings the summary.
pub fn summarize_chat(slot: Arc<Mutex<ChatState>>, keep_tail_turns: usize) {
    if let Ok(mut g) = slot.lock() {
        g.compacting = true;
        g.compaction_error = None;
        g.action_error = None;
        g.action_seq = g.action_seq.wrapping_add(1);
    }
    std::thread::Builder::new()
        .name("petard-chat-summarize".into())
        .spawn(move || {
            let body = serde_json::json!({ "keep_tail_turns": keep_tail_turns });
            let result = post_once("/api/chat/summarize", "/chat/summarize", Some(body));
            if let Ok(mut g) = slot.lock() {
                match result {
                    Ok((202 | 200, _)) => {}
                    Ok((_, value)) => {
                        g.compacting = false;
                        g.compaction_error = Some(
                            value["message"]
                                .as_str()
                                .or_else(|| value["error"].as_str())
                                .unwrap_or("Summarize was refused")
                                .to_string(),
                        );
                    }
                    Err(e) => {
                        g.compacting = false;
                        g.compaction_error = Some(format!("Summarize failed: {e}"));
                    }
                }
            }
        })
        .ok();
}

pub fn start_new_chat(slot: Arc<Mutex<ChatState>>) {
    let plan = match slot.lock() {
        Ok(g) => NewChat::for_state(&g),
        Err(_) => return,
    };
    if plan == NewChat::CreateSandbox {
        note_project_create();
    }
    std::thread::Builder::new()
        .name("petard-chat-new".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.busy = true;
                g.action_error = None;
                g.action_seq = g.action_seq.wrapping_add(1);
            }
            let (surface, host, body) = plan.request();
            let result = post_once(surface, host, Some(body));
            if let Ok(mut g) = slot.lock() {
                g.busy = false;
                match result {
                    Ok((code, value)) => {
                        let cleared = plan == NewChat::ClearThread && code < 400;
                        apply_action(&mut g, code, value);
                        if cleared {
                            g.messages.clear();
                        }
                        g.rev = None;
                        drop(g);
                        refresh_chat(&slot);
                    }
                    Err(e) => g.action_error = Some(format!("new chat failed: {e}")),
                }
            }
        })
        .ok();
}

/// `POST /api/project/close`. Blocking; call it from a worker thread.
pub fn close_project_blocking(req: &crate::close_guard::CloseRequest) -> Result<(), String> {
    let body = json!({
        "target_action": req.target_action.as_str(),
        "force_stop_turn": req.force_stop_turn,
    });
    let (code, value) = post_once("/api/project/close", "/project/close", Some(body))?;
    close_result(code, &value)
}

/// Why `POST /api/project/open` failed; `gone` means the project or its files no longer exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenError {
    pub message: String,
    pub gone: bool,
}

pub fn open_project_blocking(project_id: &str) -> Result<(), OpenError> {
    let body = json!({ "project_id": project_id, "restore_chat": true });
    let (code, value) =
        post_once("/api/project/open", "/project/open", Some(body)).map_err(|e| OpenError {
            message: format!("Could not reach the sandbox: {e}"),
            gone: false,
        })?;
    open_result(code, &value)
}

fn open_result(code: u16, value: &Value) -> Result<(), OpenError> {
    let error = value.get("error").and_then(Value::as_str).unwrap_or("");
    match (code, error) {
        (404, _) | (_, "not_found") => Err(OpenError {
            message: "That project is no longer in the sandbox.".into(),
            gone: true,
        }),
        (410, _) | (_, "missing_on_disk") => Err(OpenError {
            message: "That project's files are missing in the sandbox.".into(),
            gone: true,
        }),
        _ => close_result(code, value).map_err(|e| OpenError {
            message: format!("Could not open the project: {e}."),
            gone: false,
        }),
    }
}

/// `POST /api/project/rename` (#291). Blocking; call it from a worker thread.
pub fn rename_project_blocking(project_id: &str, name: &str) -> Result<(), String> {
    let body = json!({ "project_id": project_id, "name": name });
    let (code, value) = post_once("/api/project/rename", "/project/rename", Some(body))?;
    project_edit_result(code, &value)
}

/// `DELETE /api/projects/<id>` (#291). Blocking; call it from a worker thread.
pub fn delete_project_blocking(project_id: &str) -> Result<(), String> {
    let path = format!("/projects/{}", percent_encode(project_id));
    let _held = crate::endpoints::hold();
    let url = post_target(endpoints::current().candidates(&format!("/api{path}"), &path))
        .ok_or_else(|| "no endpoint configured".to_string())?;
    match crate::human_key::call(ureq::delete(&url).timeout(POST_TIMEOUT)) {
        Ok(resp) => {
            let code = resp.status();
            project_edit_result(code, &resp.into_json().unwrap_or(Value::Null))
        }
        Err(ureq::Error::Status(code, resp)) => {
            project_edit_result(code, &resp.into_json().unwrap_or(Value::Null))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// The user-facing outcome of a rename or delete.
fn project_edit_result(code: u16, value: &Value) -> Result<(), String> {
    if (200..300).contains(&code) && value.get("ok").and_then(Value::as_bool) != Some(false) {
        return Ok(());
    }
    Err(
        match value.get("error").and_then(Value::as_str).unwrap_or("") {
            "project_active" => "Close the project before deleting it.".into(),
            "not_found" => "That project is no longer in the sandbox.".into(),
            "" => format!("HTTP {code}"),
            e => e.to_string(),
        },
    )
}

/// `GET /api/projects`, for the Recent Projects missing check.
pub fn list_projects_blocking() -> Result<crate::entry::recents::ProjectList, String> {
    let value = get_json("/api/projects", "/projects")?;
    if value.get("projects").is_none() {
        return Err("no projects field".into());
    }
    serde_json::from_value(value).map_err(|e| e.to_string())
}

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Creates the project `spec` describes: `POST /api/project` for chat and mapped local
/// folders, or pack + `POST /api/project/upload` for imports. Blocking; call it from a worker.
pub fn create_project_blocking(
    spec: &crate::app_state::ProjectSpec,
    cancel: &std::sync::atomic::AtomicBool,
    auth: Option<CloneAuth>,
    progress: &Mutex<Option<JobProgress>>,
) -> Result<(), String> {
    use crate::app_state::ProjectSpec;
    note_project_create();
    let (code, value) = match spec {
        ProjectSpec::Clone { .. } => {
            let res = clone_blocking(spec, cancel, auth, progress);
            if res.is_ok() {
                note_project_create();
            }
            return res;
        }
        ProjectSpec::Chat { name, toolchain } => post_once(
            "/api/project",
            "/project",
            Some(json!({ "kind": "chat", "name": name, "toolchain": toolchain })),
        )?,
        ProjectSpec::Local {
            name,
            source,
            toolchain,
        } => post_once(
            "/api/project",
            "/project",
            Some(
                json!({ "kind": "local", "name": name, "source": source, "toolchain": toolchain }),
            ),
        )?,
        ProjectSpec::Import {
            name,
            path,
            toolchain,
        } => {
            let zip = crate::entry::flows::local::pack_folder(
                path,
                crate::entry::flows::local::MAX_IMPORT_ZIP_BYTES,
                cancel,
            )?;
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(crate::entry::flows::local::CANCELLED.into());
            }
            let query = format!(
                "?name={}&toolchain={}",
                query_escape(name),
                query_escape(toolchain)
            );
            post_zip(
                &format!("/api/project/upload{query}"),
                &format!("/project/upload{query}"),
                &zip,
            )?
        }
    };
    let res = create_result(code, &value);
    if res.is_ok() {
        // An import can outlast the marker window; the host switches when the request returns.
        note_project_create();
    }
    res
}

const JOB_POLL: Duration = Duration::from_millis(400);
/// Consecutive failed job polls before the clone is reported as lost.
const JOB_POLL_FAILURES: u32 = 25;

/// A clone of a github.com repository: its credential, if any, must be a fine-grained read
/// token (#979); without one petard-host uses the GitHub read token it holds.
fn is_github_clone(spec: &crate::app_state::ProjectSpec) -> bool {
    match spec {
        crate::app_state::ProjectSpec::Clone { kind, source, .. } => {
            kind == "github"
                || crate::entry::flows::clone::parse_clone_url(source).is_ok_and(|u| u.github)
        }
        _ => false,
    }
}

/// Refuses a GitHub clone credential that is not a fine-grained read token, before any
/// request is made.
fn check_clone_auth(
    spec: &crate::app_state::ProjectSpec,
    auth: Option<&CloneAuth>,
) -> Result<(), String> {
    match auth {
        Some(a)
            if is_github_clone(spec)
                && !a.token.is_empty()
                && !crate::github_session::is_read_token(a.token.as_str()) =>
        {
            Err(format!(
                "GitHub clones take only a fine-grained read token. {}",
                crate::github_session::HOW_TO_CREATE
            ))
        }
        _ => Ok(()),
    }
}

/// `POST /api/project` body for an async clone. `source` is always credential-free, and a
/// GitHub clone never carries a token other than a fine-grained read token.
pub fn clone_request_body(spec: &crate::app_state::ProjectSpec, auth: Option<&CloneAuth>) -> Value {
    let crate::app_state::ProjectSpec::Clone {
        kind,
        name,
        source,
        branch,
        depth,
        toolchain,
    } = spec
    else {
        return Value::Null;
    };
    let mut body = json!({
        "kind": kind,
        "async": true,
        "name": name,
        "source": crate::entry::recents::strip_userinfo(source),
        "depth": depth,
        "toolchain": toolchain,
    });
    if let Some(b) = branch {
        body["branch"] = json!(b);
    }
    if let Some(a) = auth.filter(|a| !a.token.is_empty() && check_clone_auth(spec, Some(a)).is_ok())
    {
        body["auth"] = json!({ "username": a.username, "token": a.token.as_str() });
    }
    body
}

/// Overwrites the token copy inside a request body once the request has been sent.
fn wipe_body_token(body: &mut Value) {
    for pointer in ["/auth/token", "/token"] {
        if let Some(Value::String(s)) = body.pointer_mut(pointer) {
            drop(TransientToken::new(std::mem::take(s)));
        }
    }
}

/// `POST /api/github/session` with the GitHub read token. Anything but a fine-grained token
/// is refused before a request is made (#979). The body is wiped and the serialized bytes
/// are zeroized when the request returns. The response is refused if it echoes the token.
pub fn post_github_session(token: &crate::github::TransientToken) -> Result<Value, String> {
    crate::github_session::check_read_token(token.as_str())?;
    let mut body = json!({ "token": token.as_str() });
    let result = post_secret_json("/api/github/session", "/github/session", &mut body);
    let wiped = body.to_string();
    if !token.is_empty() && wiped.contains(token.as_str()) {
        return Err("session request kept a token copy".into());
    }
    match result {
        Ok((code, value)) => {
            let rendered = value.to_string();
            if !token.is_empty() && rendered.contains(token.as_str()) {
                return Err("session response included a token".into());
            }
            crate::github_session::session_result(code, value)
        }
        Err(err) => Err(err),
    }
}

/// `post_once` for a body that may carry a token: the serialized bytes and the token inside
/// `body` are zeroed as soon as the request returns, whatever the outcome.
fn post_secret_json(
    path_surface: &str,
    path_host: &str,
    body: &mut Value,
) -> Result<(u16, Value), String> {
    let bytes = serde_json::to_vec(&*body).map_err(|e| e.to_string());
    wipe_body_token(body);
    let bytes = TransientToken::from_bytes(bytes?);
    let _held = crate::endpoints::hold();
    let url = post_target(endpoints::current().candidates(path_surface, path_host))
        .ok_or_else(|| "no endpoint configured".to_string())?;
    // The GitHub read token and clone credentials are sent by the person only (#778).
    let result = crate::human_key::signed(ureq::post(&url).timeout(POST_TIMEOUT), bytes.as_bytes())
        .set("Content-Type", "application/json")
        .send_bytes(bytes.as_bytes());
    drop(bytes);
    match result {
        Ok(resp) => {
            let code = resp.status();
            Ok((code, resp.into_json::<Value>().unwrap_or(Value::Null)))
        }
        Err(ureq::Error::Status(code, resp)) => {
            Ok((code, resp.into_json::<Value>().unwrap_or(Value::Null)))
        }
        Err(e) => Err(format!("Could not reach the sandbox: {e}")),
    }
}

fn clone_blocking(
    spec: &crate::app_state::ProjectSpec,
    cancel: &std::sync::atomic::AtomicBool,
    auth: Option<CloneAuth>,
    progress: &Mutex<Option<JobProgress>>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    check_clone_auth(spec, auth.as_ref())?;
    let mut body = clone_request_body(spec, auth.as_ref());
    drop(auth);
    let (code, value) = post_secret_json("/api/project", "/project", &mut body)?;
    if code == 409 && value.get("error").and_then(Value::as_str) == Some("job_busy") {
        return Err("Another clone is already running in the sandbox.".into());
    }
    let Some(mut job) = (code == 202)
        .then(|| JobProgress::from_json(&value))
        .flatten()
    else {
        return create_result(code, &value);
    };
    let path = format!("/project/jobs/{}", job.job_id);
    let mut cancel_sent = false;
    let mut failures = 0;
    loop {
        if let Ok(mut g) = progress.lock() {
            *g = Some(job.clone());
        }
        if let Some(outcome) = job.outcome() {
            return outcome;
        }
        std::thread::sleep(JOB_POLL);
        if cancel.load(Ordering::Acquire) && !cancel_sent {
            cancel_sent = post_once(
                &format!("/api{path}/cancel"),
                &format!("{path}/cancel"),
                Some(json!({})),
            )
            .is_ok();
        }
        match get_json(&format!("/api{path}"), &path)
            .ok()
            .and_then(|v| JobProgress::from_json(&v))
        {
            Some(next) => {
                failures = 0;
                job = next;
            }
            None => {
                failures += 1;
                if failures >= JOB_POLL_FAILURES {
                    return Err("Lost contact with the sandbox during the clone.".into());
                }
            }
        }
    }
}

fn post_zip(path_surface: &str, path_host: &str, zip: &[u8]) -> Result<(u16, Value), String> {
    let _held = crate::endpoints::hold();
    let url = post_target(endpoints::current().candidates(path_surface, path_host))
        .ok_or_else(|| "no endpoint configured".to_string())?;
    let result = ureq::post(&url)
        .timeout(UPLOAD_TIMEOUT)
        .set("Content-Type", "application/zip")
        .send_bytes(zip);
    match result {
        Ok(resp) => {
            let code = resp.status();
            Ok((code, resp.into_json::<Value>().unwrap_or(Value::Null)))
        }
        Err(ureq::Error::Status(code, resp)) => {
            Ok((code, resp.into_json::<Value>().unwrap_or(Value::Null)))
        }
        Err(e) => Err(format!("Upload failed: {e}")),
    }
}

/// Percent-encodes a query value (unreserved ASCII passes through).
fn query_escape(s: &str) -> String {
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

fn create_result(code: u16, value: &Value) -> Result<(), String> {
    if code == 413 {
        return Err("The packed folder is over the 64 MiB upload limit.".into());
    }
    close_result(code, value).map_err(|e| format!("Could not create the project: {e}."))
}

fn close_result(code: u16, value: &Value) -> Result<(), String> {
    if (200..300).contains(&code) && value.get("ok").and_then(Value::as_bool) != Some(false) {
        return Ok(());
    }
    let error = value.get("error").and_then(Value::as_str).unwrap_or("");
    Err(match error {
        "turn_busy" => "the agent is still running a turn".into(),
        "live_targets_active" => {
            let n = value
                .get("live_targets")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("live targets are still running ({n})")
        }
        _ => {
            let detail = value
                .get("detail")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(error);
            if detail.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {detail}")
            }
        }
    })
}

pub fn send_message(slot: Arc<Mutex<ChatState>>, message: String) {
    send_message_with_meta(slot, message, None, None, Vec::new());
}

/// Entries of a project directory (`GET /api/host/workspace/list?path=`).
pub fn list_workspace_dir(rel: &str) -> Result<Vec<Value>, String> {
    let q = format!("path={}", percent_encode(rel));
    let v = get_json(
        &format!("/api/host/workspace/list?{q}"),
        &format!("/workspace/list?{q}"),
    )?;
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("could not list the folder")
            .to_string());
    }
    Ok(v.get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Bytes of an attachment sent earlier (`GET /api/chat/attachment?id=`).
pub fn fetch_attachment(id: &str) -> Result<Vec<u8>, String> {
    let q = format!("id={}", percent_encode(id));
    let v = get_json(
        &format!("/api/chat/attachment?{q}"),
        &format!("/chat/attachment?{q}"),
    )
    .map_err(|e| {
        if e.contains("410") {
            "The attachment is no longer in the project.".to_string()
        } else if e.contains("404") {
            "This attachment is not in the current chat.".to_string()
        } else {
            e
        }
    })?;
    match v.get("data").and_then(Value::as_str) {
        Some(data) => base64_decode(data).ok_or_else(|| "attachment data is corrupt".to_string()),
        None => Err(match v.get("error").and_then(Value::as_str) {
            Some("gone") => "The attachment is no longer in the project.".to_string(),
            Some(e) => e.to_string(),
            None => "attachment unavailable".to_string(),
        }),
    }
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The text sent when the user attaches files without typing anything.
pub const ATTACHMENT_ONLY_MESSAGE: &str = "(see attached)";

pub fn send_message_with_meta(
    slot: Arc<Mutex<ChatState>>,
    message: String,
    reply_to: Option<ChatReplyQuote>,
    selection: Option<ChatSelectionAttachment>,
    attachments: Vec<OutgoingAttachment>,
) {
    let mut message = message.trim().to_string();
    if message.is_empty() && !attachments.is_empty() {
        message = ATTACHMENT_ONLY_MESSAGE.to_string();
    }
    if message.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("petard-chat-send".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.sending = true;
                g.action_error = None;
                g.action_seq = g.action_seq.wrapping_add(1);
                g.rejected_draft = None;
                let mut user_msg = ChatMessage::local("user", &message);
                user_msg.reply_to = reply_to.clone();
                user_msg.selection = selection.clone();
                user_msg.attachments = attachments.iter().map(|a| a.local_meta()).collect();
                retire_local_sending(&mut g.messages);
                g.messages.push(user_msg);
                g.messages
                    .push(ChatMessage::local("assistant", SENDING_PLACEHOLDER));
            }
            let mut body = json!({ "message": message });
            if let Some(q) = reply_to {
                body["reply_to"] = serde_json::to_value(q).unwrap_or(Value::Null);
            }
            if let Some(sel) = selection {
                body["selection"] = serde_json::to_value(sel).unwrap_or(Value::Null);
            }
            if !attachments.is_empty() {
                body["attachments"] = Value::Array(
                    attachments
                        .iter()
                        .map(OutgoingAttachment::to_json)
                        .collect(),
                );
            }
            let result = post_once("/api/chat", "/chat", Some(body));
            if let Ok(mut g) = slot.lock() {
                g.sending = false;
                match result {
                    Ok((code, value)) => {
                        let refused = code >= 400 || value.get("ok") == Some(&json!(false));
                        if refused {
                            // No turn started (no API key, project not ready, busy): the
                            // prompt goes back to the composer, the reason to the bottom bar.
                            g.rejected_draft = Some(message.clone());
                            if !attachments.is_empty() {
                                g.rejected_attachments = Some(attachments.clone());
                            }
                            drop_local_echo(&mut g.messages, &message);
                            // Pull the whole host transcript next, not a delta on top of
                            // the local echo.
                            g.rev = None;
                        }
                        apply_action(&mut g, code, value);
                        drop(g);
                        refresh_chat(&slot);
                    }
                    Err(e) => {
                        g.action_error = Some(format!("send failed: {e}"));
                        g.rejected_draft = Some(message.clone());
                        if !attachments.is_empty() {
                            g.rejected_attachments = Some(attachments.clone());
                        }
                        drop_local_echo(&mut g.messages, &message);
                        g.rev = None;
                    }
                }
            }
        })
        .ok();
}

/// The `POST /chat` body for Retry (`message: None`) or edit-and-resend (#269).
pub fn resend_body(rewind_to: u64, message: Option<&str>) -> Value {
    let mut body = json!({ "rewind_to": rewind_to });
    if let Some(m) = message {
        body["message"] = json!(m);
    }
    body
}

/// Shows a resend at once: the prompt and everything after it give way to the prompt as it
/// goes out again and a placeholder response. `false` when the prompt is not in the chat.
pub fn rewind_locally(state: &mut ChatState, rewind_to: u64, message: Option<&str>) -> bool {
    let Some(at) = state
        .messages
        .iter()
        .position(|m| m.id == rewind_to)
        .filter(|_| rewind_to > 0)
    else {
        return false;
    };
    let old = state.messages.split_off(at).swap_remove(0);
    retire_local_sending(&mut state.messages);
    let mut user_msg = ChatMessage::local("user", message.unwrap_or(&old.text));
    user_msg.reply_to = old.reply_to;
    user_msg.selection = old.selection;
    user_msg.attachments = old.attachments;
    state.messages.push(user_msg);
    state
        .messages
        .push(ChatMessage::local("assistant", SENDING_PLACEHOLDER));
    true
}

/// Retry (`message: None`) or edit-and-resend a prompt (#269): `POST /chat` with
/// `rewind_to`. A refused edit goes back to the composer as a draft.
pub fn resend(slot: Arc<Mutex<ChatState>>, rewind_to: u64, message: Option<String>) {
    let message = message
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    std::thread::Builder::new()
        .name("petard-chat-resend".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.sending = true;
                g.action_error = None;
                g.action_seq = g.action_seq.wrapping_add(1);
                g.rejected_draft = None;
                rewind_locally(&mut g, rewind_to, message.as_deref());
            }
            let body = resend_body(rewind_to, message.as_deref());
            let result = post_once("/api/chat", "/chat", Some(body));
            if let Ok(mut g) = slot.lock() {
                g.sending = false;
                let refused = match result {
                    Ok((code, value)) => {
                        apply_action(&mut g, code, value);
                        code >= 400
                    }
                    Err(e) => {
                        g.action_error = Some(format!("send failed: {e}"));
                        true
                    }
                };
                if refused {
                    g.rejected_draft = message.clone();
                    // The local rewind ends in `Sending...`; a full pull puts the host's
                    // thread back.
                    g.rev = None;
                }
            }
            // The host's thread replaces the local one either way.
            refresh_chat(&slot);
        })
        .ok();
}

/// How the host answered `POST /chat/steer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerResult {
    /// Delivered at the running turn's next model round.
    Accepted,
    /// The turn already ended; the text should go out as a normal message.
    NoActiveTurn,
    /// A different turn is running now; the steer was meant for an older one.
    StaleTurn,
    Rejected(String),
    Failed(String),
}

pub fn steer_body(message: &str, turn_id: &str) -> Value {
    json!({
        "message": message,
        "turn_id": turn_id,
        "session_id": PRIMARY_ID,
        "agent_id": PRIMARY_ID,
    })
}

pub fn classify_steer(result: Result<(u16, Value), String>) -> SteerResult {
    let (code, value) = match result {
        Ok(r) => r,
        Err(e) => return SteerResult::Failed(e),
    };
    let error = value.get("error").and_then(Value::as_str).unwrap_or("");
    match (code, error) {
        (200..=299, _) if value.get("ok").and_then(Value::as_bool) != Some(false) => {
            SteerResult::Accepted
        }
        (409, "no_active_turn") => SteerResult::NoActiveTurn,
        (409, "stale_turn") => SteerResult::StaleTurn,
        (_, "") => SteerResult::Rejected(format!("steer rejected (HTTP {code})")),
        (_, e) => SteerResult::Rejected(rejection_text(e)),
    }
}

/// Folds a steer outcome into chat state. Returns `true` when the text should be sent as a
/// normal message instead (the turn ended before the steer arrived).
pub fn apply_steer_result(state: &mut ChatState, result: SteerResult, message: &str) -> bool {
    match result {
        SteerResult::Accepted => {
            state.action_error = None;
            state.steer_notice = None;
            false
        }
        SteerResult::NoActiveTurn => {
            state.steer_notice = None;
            true
        }
        SteerResult::StaleTurn => {
            state.rejected_draft = Some(message.to_string());
            state.steer_notice =
                Some("A newer turn started before the steer landed; draft kept.".into());
            false
        }
        SteerResult::Rejected(e) => {
            state.rejected_draft = Some(message.to_string());
            state.steer_notice = Some(e);
            false
        }
        SteerResult::Failed(e) => {
            state.rejected_draft = Some(message.to_string());
            state.steer_notice = Some(format!("Steer failed: {e}; draft kept."));
            false
        }
    }
}

/// The person's answers to the agent's open question (`POST /chat/answer`, #166).
pub fn answer_question(slot: Arc<Mutex<ChatState>>, call_id: String, answers: Value) {
    std::thread::Builder::new()
        .name("petard-chat-answer".into())
        .spawn(move || {
            let result = post_once(
                "/api/chat/answer",
                "/chat/answer",
                Some(json!({ "call_id": call_id, "answers": answers })),
            );
            let error = match result {
                Ok((200..=299, _)) => None,
                Ok((_, v)) => Some(match v.get("error").and_then(Value::as_str) {
                    Some("no_open_question") | Some("stale_question") => {
                        "That question is no longer open.".to_string()
                    }
                    Some(e) => format!("Answer not sent: {e}"),
                    None => "Answer not sent.".to_string(),
                }),
                Err(e) => Some(format!("Answer not sent: {e}")),
            };
            if let Ok(mut g) = slot.lock() {
                record_answer_outcome(&mut g, call_id, error);
            }
            refresh_chat(&slot);
        })
        .ok();
}

/// Starts a fetch for each full tool output the chat asked for (#982); each lands in the
/// timeline's store and repaints.
pub fn fetch_full_outputs(ctx: &eframe::egui::Context) {
    use super::timeline::{full_outputs, valid_output_id, FullOutput};
    let store = full_outputs(ctx);
    let pending = store
        .lock()
        .map(|mut g| std::mem::take(&mut g.pending))
        .unwrap_or_default();
    for id in pending.into_iter().filter(|id| valid_output_id(id)) {
        let (store, ctx) = (store.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("petard-tool-output".into())
            .spawn(move || {
                let q = format!("/chat/tool_output?id={id}");
                let got = get_json(&format!("/api/host{q}"), &q);
                let entry = match got {
                    Ok(v) => match v.get("text").and_then(Value::as_str) {
                        Some(text) => FullOutput::Text(text.to_string()),
                        None => FullOutput::Failed("no text in the reply".into()),
                    },
                    Err(e) if e.contains("404") => {
                        FullOutput::Failed("no longer kept by the host".into())
                    }
                    Err(e) => FullOutput::Failed(e),
                };
                if let Ok(mut g) = store.lock() {
                    g.entries.insert(id, entry);
                }
                ctx.request_repaint();
            })
            .ok();
    }
}

/// What became of an `ask_user` answer: a failure unlatches that card and says why.
pub(crate) fn record_answer_outcome(g: &mut ChatState, call_id: String, error: Option<String>) {
    if error.is_some() && !g.failed_answers.contains(&call_id) {
        g.failed_answers.push(call_id);
    }
    if error.is_some() {
        g.action_error = error;
    }
}

/// Native mid-turn steer (`POST /chat/steer`, one target, never retried on a fallback URL).
pub fn steer(slot: Arc<Mutex<ChatState>>, message: String, turn_id: String) {
    let message = message.trim().to_string();
    if message.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("petard-chat-steer".into())
        .spawn(move || {
            let result = classify_steer(post_once(
                "/api/chat/steer",
                "/chat/steer",
                Some(steer_body(&message, &turn_id)),
            ));
            let fall_back = match slot.lock() {
                Ok(mut g) => apply_steer_result(&mut g, result, &message),
                Err(_) => false,
            };
            if fall_back {
                send_message(slot, message);
            } else {
                refresh_chat(&slot);
            }
        })
        .ok();
}

fn rejection_text(error: &str) -> String {
    match error {
        "turn_busy" => "The agent is busy with a turn; message not sent.".into(),
        "rewind_target_not_found" => "That prompt is no longer in the chat; nothing sent.".into(),
        other => other.to_string(),
    }
}

fn apply_action(state: &mut ChatState, code: u16, value: Value) {
    match serde_json::from_value::<ActionBody>(value.clone()) {
        Ok(body) => {
            state.reachable = true;
            let rejected = code >= 400 || body.ok == Some(false);
            let err = match (body.error.as_deref(), body.message) {
                (Some("attachment_rejected"), Some(m)) => Some(format!("Attachment rejected: {m}")),
                (_, _) => body.error.or(body.last_error),
            };
            state.action_error = if rejected {
                Some(
                    err.map(|e| rejection_text(&e))
                        .unwrap_or_else(|| format!("request rejected (HTTP {code})")),
                )
            } else {
                err
            };
            if !body.status.is_empty() {
                state.host_status = body.status;
            }
            if !body.session_id.is_empty() {
                state.session_id = body.session_id;
            }
            if !body.provider.is_empty() {
                state.provider = body.provider;
            }
            if !rejected {
                state.provider_ready = body.provider_ready;
            }
            if body.project.is_some() {
                state.project = body.project;
            }
            if !body.chat.is_empty() {
                state.messages = body.chat;
                state.rev = body.rev;
            }
        }
        Err(_) => {
            // Status-shaped payloads still useful.
            apply_status_json(state, value);
        }
    }
}

/// Clean Markdown export of the visible transcript (placeholders and tool dumps omitted).
pub fn export_markdown(messages: &[ChatMessage]) -> String {
    let mut out = String::from("# Petard chat\n");
    for m in messages.iter().filter(|m| !m.is_placeholder()) {
        let who = match m.role.as_str() {
            _ if m.is_summary() => "Summary of the earlier conversation",
            "user" => "You",
            "assistant" => "Petard",
            "system" => "System",
            other => other,
        };
        out.push_str(&format!("\n**{who}:**\n\n{}\n", m.text.trim_end()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #982: a chat poll the host refuses (4xx) is shown, not swallowed; unreachable stays
    /// the offline banner's.
    #[test]
    fn a_refused_chat_poll_is_an_action_error() {
        let mut g = ChatState {
            reachable: true,
            ..Default::default()
        };
        note_refresh_error(&mut g, "HTTP 409: no_active_project".into());
        assert_eq!(
            g.action_error.as_deref(),
            Some("Chat not refreshed: HTTP 409: no_active_project")
        );
        let mut g = ChatState::default();
        note_refresh_error(&mut g, "connection refused".into());
        assert_eq!(g.action_error, None);
        assert_eq!(g.offline_error.as_deref(), Some("connection refused"));
    }

    /// #982 (tester): two answers failing before the page takes them unlatch both cards.
    #[test]
    fn two_failed_answers_in_one_frame_unlatch_both_cards() {
        let mut g = ChatState::default();
        record_answer_outcome(&mut g, "c1".into(), Some("Answer not sent.".into()));
        record_answer_outcome(&mut g, "c2".into(), Some("Answer not sent.".into()));
        record_answer_outcome(&mut g, "c3".into(), None);
        assert_eq!(g.failed_answers, ["c1", "c2"]);
        assert_eq!(g.action_error.as_deref(), Some("Answer not sent."));
    }

    fn clone_spec(source: &str) -> crate::app_state::ProjectSpec {
        crate::app_state::ProjectSpec::Clone {
            kind: "clone".into(),
            name: "demo".into(),
            source: source.into(),
            branch: Some("dev".into()),
            depth: 1,
            toolchain: "auto".into(),
        }
    }

    #[test]
    fn f09_clone_body_is_async_credential_free_and_token_is_wiped() {
        let spec = clone_spec("https://user:leak@git.example.com/o/r.git");
        let body = clone_request_body(&spec, None);
        assert_eq!(
            body,
            json!({"kind": "clone", "async": true, "name": "demo",
                "source": "https://git.example.com/o/r.git", "branch": "dev",
                "depth": 1, "toolchain": "auto"})
        );
        assert!(!body.to_string().contains("leak"));

        let once = format!("glpat-{}", "onceonly");
        let auth = CloneAuth {
            username: "x-access-token".into(),
            token: TransientToken::new(once.clone()),
        };
        let mut body = clone_request_body(&spec, Some(&auth));
        assert_eq!(body["auth"]["token"], once.as_str());
        assert_eq!(body["auth"]["username"], "x-access-token");
        wipe_body_token(&mut body);
        assert_eq!(body["auth"]["token"], "");
        assert!(!format!("{auth:?}").contains(&once));

        let empty = CloneAuth {
            username: "u".into(),
            token: TransientToken::new(String::new()),
        };
        assert!(clone_request_body(&spec, Some(&empty))
            .get("auth")
            .is_none());
        let chat = crate::app_state::ProjectSpec::Chat {
            name: "c".into(),
            toolchain: "none".into(),
        };
        assert_eq!(clone_request_body(&chat, None), Value::Null);
    }

    #[test]
    fn spawned_agents_chats_arrive_by_agent_id() {
        let mut st = ChatState::default();
        let body = json!({
            "ok": true,
            "rev": 7,
            "chat": [{ "role": "user", "text": "fan out" }],
            "workers": {
                "researcher-1": [
                    { "id": 3, "role": "user", "text": "Find the parser", "agent_id": "researcher-1" },
                    { "id": 4, "role": "assistant", "text": "", "status": "running",
                      "agent_id": "researcher-1",
                      "tool_steps": [{ "id": "c1", "round": 1, "name": "workspace_read", "status": "ok" }] }
                ]
            }
        });
        apply_chat_get(&mut st, body).unwrap();
        let chat = &st.workers["researcher-1"];
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[1].agent_id, "researcher-1");
        assert_eq!(chat[1].tool_steps.len(), 1);

        // Older hosts send no `workers`.
        apply_chat_get(&mut st, json!({ "ok": true, "rev": 8, "chat": [] })).unwrap();
        assert!(st.workers.is_empty());
    }

    #[test]
    fn a_refused_send_takes_back_its_echo_and_only_the_newest_sending_shows() {
        let sent = |text: &str| {
            vec![
                ChatMessage::local("user", text),
                ChatMessage::local("assistant", SENDING_PLACEHOLDER),
            ]
        };
        let mut host = ChatMessage::local("assistant", "Project sandbox ready");
        host.id = 1;
        let mut msgs = vec![host.clone()];
        msgs.extend(sent("asc"));
        drop_local_echo(&mut msgs, "asc");
        assert_eq!(
            msgs.len(),
            1,
            "no prompt or spinner is left for a turn that never ran"
        );

        let mut msgs = vec![host.clone()];
        msgs.extend(sent("one"));
        msgs.extend(sent("two"));
        retire_local_sending(&mut msgs);
        msgs.push(ChatMessage::local("user", "three"));
        msgs.push(ChatMessage::local("assistant", SENDING_PLACEHOLDER));
        let spinning: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter(|(_, m)| m.is_placeholder())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(spinning, vec![msgs.len() - 1], "only the last line spins");

        // A different prompt at the end is not taken back.
        let mut msgs = vec![host];
        msgs.extend(sent("kept"));
        drop_local_echo(&mut msgs, "other");
        assert_eq!(
            msgs.len(),
            2,
            "the spinner goes, the unrelated prompt stays"
        );
    }

    #[test]
    fn chat_recovers_after_control_restart() {
        let status = || json!({"status": "idle", "project": {"id": "c1", "name": "sandbox", "kind": "chat", "mount_status": "ready"}});
        let mut s = ChatState::default();
        apply_status_json(&mut s, status());
        s.rev = Some(9);
        assert!(s.reachable && s.has_chat_project());

        mark_unreachable(&mut s);
        s.offline_error = Some("http://127.0.0.1:7410/api/chat : Connection Failed".into());
        s.action_error = Some("send failed: Connection Failed".into());
        s.rejected_draft = Some("hello".into());
        assert!(s.offline_notice().is_some());

        apply_status_json(&mut s, status());
        assert!(s.reachable && s.has_chat_project());
        assert_eq!(s.offline_notice(), None);
        assert_eq!(s.rev, None, "restart forces a full transcript pull");
        assert_eq!(s.rejected_draft.as_deref(), Some("hello"));

        mark_unreachable(&mut s);
        s.rev = Some(3);
        apply_chat_get(&mut s, json!({"chat": [], "rev": 1})).unwrap();
        assert!(s.reachable);
        assert_eq!(s.rev, Some(1));
    }

    #[test]
    fn offline_notice_names_the_host_not_the_transport_error() {
        let mut s = ChatState {
            offline_error: Some(
                "http://127.0.0.1:7410/api/chat?since_rev=3: Network Error: Network Error: \
                 Error encountered in the status line"
                    .into(),
            ),
            ..ChatState::default()
        };
        assert_eq!(
            s.offline_notice().as_deref(),
            Some("Lost connection to the host (127.0.0.1:7410)")
        );
        s.reachable = true;
        assert_eq!(s.offline_notice(), None, "only while unreachable");
        assert_eq!(offline_summary("down"), "Lost connection to the host");
    }

    /// #979: no request body for petard-host carries a GitHub token other than a
    /// fine-grained read token, whatever the desktop's own GitHub sign-in holds.
    #[test]
    fn github_clone_and_session_bodies_never_carry_a_sign_in_token() {
        let github = crate::app_state::ProjectSpec::Clone {
            kind: "github".into(),
            name: "notes".into(),
            source: "https://github.com/alice/notes.git".into(),
            branch: None,
            depth: 1,
            toolchain: "auto".into(),
        };
        // A github.com URL sent as a plain clone counts as GitHub too.
        let plain = clone_spec("https://github.com/alice/notes.git");
        for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "tok"] {
            let token = format!("{prefix}{}", "s".repeat(24));
            for spec in [&github, &plain] {
                let auth = CloneAuth {
                    username: "x-access-token".into(),
                    token: TransientToken::new(token.clone()),
                };
                assert!(check_clone_auth(spec, Some(&auth)).is_err(), "{prefix}");
                let body = clone_request_body(spec, Some(&auth));
                assert!(body.get("auth").is_none(), "{prefix}");
                assert!(!body.to_string().contains(&token));
            }
            // The session route refuses it before any request is made.
            let err = post_github_session(&TransientToken::new(token.clone())).unwrap_err();
            assert!(err.contains("fine-grained"), "{err}");
        }
        // No credential: petard-host uses its read token.
        assert!(clone_request_body(&github, None).get("auth").is_none());
        assert!(check_clone_auth(&github, None).is_ok());
        let fine = format!(
            "{}{}",
            crate::github_session::READ_TOKEN_PREFIX,
            "f".repeat(24)
        );
        let auth = CloneAuth {
            username: "x-access-token".into(),
            token: TransientToken::new(fine.clone()),
        };
        assert!(check_clone_auth(&github, Some(&auth)).is_ok());
        assert_eq!(
            clone_request_body(&github, Some(&auth))["auth"]["token"],
            fine.as_str()
        );
        // Other hosts keep their credentials as before.
        let other = clone_spec("https://git.example.com/o/r.git");
        let classic = CloneAuth {
            username: "bob".into(),
            token: TransientToken::new(format!("ghp_{}", "z".repeat(8))),
        };
        assert!(check_clone_auth(&other, Some(&classic)).is_ok());
        assert!(clone_request_body(&other, Some(&classic))
            .get("auth")
            .is_some());
    }

    #[test]
    fn secret_bodies_are_wiped() {
        let mut secret = json!({"auth": {"token": "abc"}});
        let bytes = serde_json::to_vec(&secret).unwrap();
        wipe_body_token(&mut secret);
        let mut buf = TransientToken::from_bytes(bytes);
        assert!(buf.as_str().contains("abc"));
        buf.clear();
        assert!(buf.as_bytes().is_empty());

        let session_secret = format!("{}{}", crate::github_session::READ_TOKEN_PREFIX, "sentinel");
        let session_secret = session_secret.as_str();
        let mut session = json!({ "token": session_secret });
        let session_bytes = serde_json::to_vec(&session).unwrap();
        wipe_body_token(&mut session);
        assert_eq!(session["token"], "");
        assert!(!session.to_string().contains(session_secret));
        let mut session_buf = TransientToken::from_bytes(session_bytes);
        assert!(session_buf.as_str().contains(session_secret));
        session_buf.clear();
        assert!(session_buf.as_bytes().is_empty());
    }

    #[test]
    fn close_result_maps_b1_replies() {
        assert_eq!(
            close_result(200, &json!({ "ok": true, "noop": false })),
            Ok(())
        );
        assert_eq!(
            close_result(200, &json!({ "ok": true, "noop": true })),
            Ok(())
        );
        assert_eq!(
            close_result(409, &json!({ "ok": false, "error": "turn_busy" })),
            Err("the agent is still running a turn".into())
        );
        assert_eq!(
            close_result(
                409,
                &json!({ "ok": false, "error": "live_targets_active", "live_targets": 2 })
            ),
            Err("live targets are still running (2)".into())
        );
        assert_eq!(
            close_result(
                400,
                &json!({ "error": "bad_request", "detail": "bad target" })
            ),
            Err("HTTP 400: bad target".into())
        );
        assert_eq!(close_result(502, &Value::Null), Err("HTTP 502".into()));
    }

    #[test]
    fn create_result_and_query_escape() {
        assert_eq!(
            create_result(200, &json!({ "ok": true, "project": {} })),
            Ok(())
        );
        assert_eq!(
            create_result(400, &json!({ "ok": false, "error": "local path escapes allowed workspace mount" })),
            Err("Could not create the project: HTTP 400: local path escapes allowed workspace mount.".into())
        );
        assert!(create_result(413, &json!({ "error": "payload_too_large" }))
            .unwrap_err()
            .contains("64 MiB"));
        assert_eq!(query_escape("my app/v2"), "my%20app%2Fv2");
        assert_eq!(query_escape("rust-stable"), "rust-stable");
    }

    #[test]
    fn open_result_flags_gone_projects() {
        assert_eq!(open_result(200, &json!({ "ok": true })), Ok(()));
        let e = open_result(404, &json!({ "ok": false, "error": "not_found" })).unwrap_err();
        assert!(e.gone);
        let e = open_result(410, &json!({ "ok": false, "error": "missing_on_disk" })).unwrap_err();
        assert!(e.gone);
        let e = open_result(409, &json!({ "ok": false, "error": "turn_busy" })).unwrap_err();
        assert!(!e.gone);
        assert_eq!(
            e.message,
            "Could not open the project: the agent is still running a turn."
        );
    }

    fn with_project(kind: &str, id: &str, mount_status: &str) -> ChatState {
        let mut st = ChatState::default();
        apply_status_json(
            &mut st,
            json!({
                "status": "idle",
                "project": {
                    "id": id, "name": "petard-mem-challenge", "kind": kind,
                    "mount_status": mount_status,
                },
            }),
        );
        st
    }

    #[test]
    fn every_ready_workspace_kind_is_chat_ready_and_new_never_creates_a_sandbox() {
        for kind in ["upload", "local", "clone", "git", "github", "chat"] {
            for mount in ["ready", "sandbox_ready"] {
                let st = with_project(kind, "p-1", mount);
                assert!(st.has_active_project(), "{kind}/{mount}");
                assert!(st.has_chat_project(), "{kind}/{mount}");
                assert_eq!(NewChat::for_state(&st), NewChat::ClearThread, "{kind}");
            }
            let mounting = with_project(kind, "p-1", "pending");
            assert!(mounting.has_active_project());
            assert!(!mounting.has_chat_project(), "{kind}: not mounted yet");
            assert_eq!(NewChat::for_state(&mounting), NewChat::ClearThread);
        }
        let odd = with_project("unknown", "p-1", "ready");
        assert!(!odd.has_chat_project(), "the host refuses unknown kinds");
        assert_eq!(NewChat::for_state(&odd), NewChat::ClearThread);

        for st in [ChatState::default(), with_project("chat", "", "ready")] {
            assert!(!st.has_active_project());
            assert!(!st.has_chat_project());
            assert_eq!(NewChat::for_state(&st), NewChat::CreateSandbox);
        }

        let (surface, host, body) = NewChat::ClearThread.request();
        assert_eq!(
            (surface, host, body),
            ("/api/chat/clear", "/chat/clear", json!({}))
        );
        let (surface, host, body) = NewChat::CreateSandbox.request();
        assert_eq!((surface, host), ("/api/project", "/project"));
        assert_eq!(body["kind"], "chat");
        assert_eq!(body["name"], "sandbox");
    }

    #[test]
    fn clear_reply_keeps_the_open_project_and_provider_ready() {
        let mut st = with_project("upload", "p-up", "ready");
        st.provider_ready = true;
        apply_action(
            &mut st,
            200,
            json!({
                "ok": true, "rev": 7, "session_id": "s1",
                "project": { "id": "p-up", "name": "petard-mem-challenge", "kind": "upload", "mount_status": "ready" },
                "provider": "xai", "provider_ready": true,
            }),
        );
        let p = st.project.as_ref().unwrap();
        assert_eq!((p.id.as_str(), p.kind.as_str()), ("p-up", "upload"));
        assert!(st.provider_ready && st.has_chat_project());
        assert_eq!(st.action_error, None);
    }

    #[test]
    fn legacy_role_text_transcript_still_parses_with_primary_defaults() {
        let mut st = ChatState::default();
        let body = json!({
            "ok": true,
            "chat": [
                { "role": "user", "text": "hi" },
                { "role": "assistant", "text": "Running model turn..." }
            ],
            "project": { "id": "p1", "name": "sandbox", "kind": "chat", "mount_status": "ready" },
            "provider": "xai",
            "provider_ready": true
        });
        apply_chat_get(&mut st, body).unwrap();
        assert_eq!(st.messages.len(), 2);
        assert_eq!(st.messages[0].id, 0);
        assert_eq!(st.messages[0].session_id, PRIMARY_ID);
        assert_eq!(st.messages[0].agent_id, PRIMARY_ID);
        assert!(st.messages[1].is_placeholder());
        assert!(st.has_chat_project());
        assert_eq!(st.rev, None);
    }

    #[test]
    fn rich_message_fields_parse_and_malformed_entries_are_dropped() {
        let mut st = ChatState::default();
        let body = json!({
            "ok": true,
            "rev": 7,
            "chat": [
                {
                    "id": 12, "session_id": "s-1", "agent_id": "primary", "role": "assistant",
                    "text": "done", "turn_id": "t-3", "kind": "final", "model": "grok-4",
                    "rounds": 2, "duration_ms": 900,
                    "thinking": [{ "round": 1, "text": "look at rip", "duration_ms": 400 }, 5],
                    "tool_steps": [
                        { "tool": "get_regs", "op_id": "op-14", "status": "ok", "duration_ms": 12 },
                        "garbage"
                    ],
                    "gate_resolutions": [{ "pause_id": 3, "decision": "approve", "addr": "0x401000" }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 },
                    "future_field": { "nested": true }
                },
                { "id": 13, "role": "user", "text": "next", "usage": "not an object" }
            ]
        });
        apply_chat_get(&mut st, body).unwrap();
        assert_eq!(st.rev, Some(7));
        let m = &st.messages[0];
        assert_eq!((m.id, m.session_id.as_str()), (12, "s-1"));
        assert_eq!(m.turn_id.as_deref(), Some("t-3"));
        assert_eq!(m.thinking.len(), 1);
        assert_eq!(m.tool_steps.len(), 1);
        assert_eq!(m.tool_steps[0].op_id.as_deref(), Some("op-14"));
        assert_eq!(m.gate_resolutions.len(), 1);
        assert_eq!(m.usage.map(|u| u.total_tokens), Some(15));
        assert!(!m.is_placeholder());
        assert_eq!(st.messages[1].usage, None);
    }

    #[test]
    fn host_tool_step_and_message_status_fields_parse() {
        let mut st = ChatState::default();
        let body = json!({
            "rev": 3,
            "chat": [
                { "id": 1, "role": "system", "text": "Project sandbox ready", "status": "system" },
                { "id": 2, "role": "user", "text": "check rsp", "turn_id": "t-1", "status": "steer" },
                {
                    "id": 3, "role": "assistant", "text": "Running model turn...",
                    "turn_id": "t-1", "status": "running",
                    "tool_steps": [{
                        "id": "call_7", "op_id": "op-0012", "round": 2, "name": "read_memory",
                        "status": "ok", "duration_ms": 14,
                        "args_preview": "{\"addr\":\"0x4040c0\",\"len\":8}",
                        "output_preview": "{\"bytes\":\"9090\"}"
                    }]
                },
                { "id": 4, "role": "assistant", "text": "Turn stopped.", "status": "stopped" }
            ]
        });
        apply_chat_get(&mut st, body).unwrap();
        assert_eq!(st.messages.len(), 4);
        assert!(!st.messages[0].is_placeholder());
        assert_eq!(st.messages[1].status.as_deref(), Some("steer"));
        let running = &st.messages[2];
        assert!(
            running.is_placeholder(),
            "host `running` marks the in-flight line"
        );
        let step = &running.tool_steps[0];
        assert_eq!(step.id.as_deref(), Some("call_7"));
        assert_eq!(step.name, "read_memory");
        assert_eq!(step.round, Some(2));
        assert_eq!(step.op_id.as_deref(), Some("op-0012"));
        assert!(step.args_preview.as_deref().unwrap().contains("0x4040c0"));
        assert!(step.output_preview.is_some());
        assert_eq!(st.messages[3].status.as_deref(), Some("stopped"));
        assert!(!st.messages[3].is_placeholder());

        let legacy: ChatToolStep =
            serde_json::from_value(json!({ "call_id": "c1", "tool": "get_regs" })).unwrap();
        assert_eq!(
            (legacy.id.as_deref(), legacy.name.as_str()),
            (Some("c1"), "get_regs")
        );
        let legacy_msg: ChatMessage =
            serde_json::from_value(json!({ "role": "user", "text": "x", "kind": "steer" }))
                .unwrap();
        assert_eq!(legacy_msg.status.as_deref(), Some("steer"));
    }

    /// Retry / edit-and-resend (#269): the body names the prompt, and the chat shows the
    /// resend at once in place of the prompt and everything after it.
    #[test]
    fn resend_rewinds_the_local_thread() {
        assert_eq!(resend_body(7, None), json!({ "rewind_to": 7 }));
        assert_eq!(
            resend_body(7, Some("uno")),
            json!({ "rewind_to": 7, "message": "uno" })
        );
        let mut state = ChatState::default();
        for (id, role, text) in [
            (1, "user", "one"),
            (2, "assistant", "a"),
            (3, "user", "two"),
        ] {
            let mut m = ChatMessage::local(role, text);
            m.id = id;
            if id == 1 {
                m.reply_to = Some(ChatReplyQuote {
                    author: "Petard".into(),
                    snippet: "earlier".into(),
                    msg_id: None,
                });
            }
            state.messages.push(m);
        }
        assert!(
            !rewind_locally(&mut state, 9, None),
            "an unknown prompt changes nothing"
        );
        assert_eq!(state.messages.len(), 3);
        assert!(rewind_locally(&mut state, 1, Some("uno")));
        let shown: Vec<_> = state
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.text.as_str()))
            .collect();
        assert_eq!(shown, [("user", "uno"), ("assistant", SENDING_PLACEHOLDER)]);
        assert!(
            state.messages[0].reply_to.is_some(),
            "the prompt keeps its reply quote"
        );
        assert!(
            !rewind_locally(&mut state, 0, None),
            "a local echo has no host id"
        );
    }

    #[test]
    fn project_edits_explain_a_refusal() {
        assert_eq!(project_edit_result(200, &json!({ "ok": true })), Ok(()));
        assert_eq!(
            project_edit_result(409, &json!({ "ok": false, "error": "project_active" })),
            Err("Close the project before deleting it.".into())
        );
        assert_eq!(
            project_edit_result(404, &json!({ "error": "not_found" })),
            Err("That project is no longer in the sandbox.".into())
        );
        assert_eq!(
            project_edit_result(400, &json!({ "error": "name must be 1 to 80 characters" })),
            Err("name must be 1 to 80 characters".into())
        );
        assert_eq!(
            project_edit_result(502, &Value::Null),
            Err("HTTP 502".into())
        );
    }

    #[test]
    fn unchanged_since_rev_keeps_the_transcript() {
        let mut st = ChatState {
            messages: vec![ChatMessage::local("user", "kept")],
            rev: Some(4),
            ..Default::default()
        };
        apply_chat_get(&mut st, json!({ "ok": true, "rev": 4, "unchanged": true })).unwrap();
        assert_eq!(st.messages.len(), 1);
        assert_eq!(st.rev, Some(4));
        assert_eq!(chat_get_path(Some(4)).0, "/api/chat?since_rev=4");
        assert_eq!(chat_get_path(None).1, "/chat");
    }

    #[test]
    fn post_goes_to_exactly_one_url_even_with_a_host_fallback() {
        let cands = vec![
            (
                "surface".to_string(),
                "http://127.0.0.1:7410/api/chat".to_string(),
            ),
            ("host".to_string(), "http://127.0.0.1:7420/chat".to_string()),
        ];
        assert_eq!(
            post_target(cands).as_deref(),
            Some("http://127.0.0.1:7410/api/chat")
        );
        assert_eq!(post_target(Vec::new()), None);
    }

    #[test]
    fn busy_rejection_is_reported_without_touching_provider_state() {
        let mut st = ChatState {
            provider_ready: true,
            ..Default::default()
        };
        apply_action(
            &mut st,
            409,
            json!({ "ok": false, "error": "turn_busy", "status": "running" }),
        );
        assert_eq!(
            st.action_error.as_deref(),
            Some("The agent is busy with a turn; message not sent.")
        );
        assert!(st.provider_ready);
        assert_eq!(st.host_status, "running");
    }

    #[test]
    fn steer_body_carries_turn_and_primary_ids() {
        assert_eq!(
            steer_body("check rsp", "t-9"),
            json!({
                "message": "check rsp",
                "turn_id": "t-9",
                "session_id": "primary",
                "agent_id": "primary",
            })
        );
    }

    #[test]
    fn steer_200_and_409_outcomes() {
        let ok = classify_steer(Ok((
            200,
            json!({ "ok": true, "accepted": "steer", "deliver": "next_round" }),
        )));
        assert_eq!(ok, SteerResult::Accepted);
        let mut st = ChatState {
            steer_notice: Some("old".into()),
            ..Default::default()
        };
        assert!(!apply_steer_result(&mut st, ok, "x"));
        assert!(st.steer_notice.is_none() && st.rejected_draft.is_none());

        let idle = classify_steer(Ok((409, json!({ "ok": false, "error": "no_active_turn" }))));
        assert_eq!(idle, SteerResult::NoActiveTurn);
        assert!(
            apply_steer_result(&mut st, idle, "x"),
            "falls back to a normal send"
        );
        assert!(st.rejected_draft.is_none());

        let stale = classify_steer(Ok((409, json!({ "ok": false, "error": "stale_turn" }))));
        assert_eq!(stale, SteerResult::StaleTurn);
        assert!(!apply_steer_result(&mut st, stale, "keep me"));
        assert_eq!(st.rejected_draft.as_deref(), Some("keep me"));
        assert!(st.steer_notice.is_some());

        assert!(matches!(
            classify_steer(Ok((404, Value::Null))),
            SteerResult::Rejected(_)
        ));
        let failed = classify_steer(Err("connection refused".into()));
        assert!(matches!(failed, SteerResult::Failed(_)));
        let mut st = ChatState::default();
        assert!(!apply_steer_result(&mut st, failed, "again"));
        assert_eq!(st.rejected_draft.as_deref(), Some("again"));
    }

    #[test]
    fn export_skips_placeholders_and_labels_roles() {
        let msgs = vec![
            ChatMessage::local("user", "why?"),
            ChatMessage::local("assistant", "Running model tool loop"),
            ChatMessage::local("assistant", "because"),
        ];
        let md = export_markdown(&msgs);
        assert!(md.contains("**You:**\n\nwhy?"));
        assert!(md.contains("**Petard:**\n\nbecause"));
        assert!(!md.contains("Running model"));
    }
}
