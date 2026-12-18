// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Chat summarize / compact (`POST /chat/summarize`).
//!
//! Replaces the older part of the conversation with one summary message so later turns send
//! less. The last `keep_tail_turns` turns stay verbatim after it; the removed messages are
//! archived under `.petard/chat-archive/`.
//!
//! Cost shape (prompt caching is prefix-based on every supported provider):
//! - The summary request is the conversation's own prefix (the last turn's exact system
//!   message and tool list, then the replayed history) plus one instruction at the end, sent
//!   with `tool_choice: "none"`. While the primary model's cache is warm almost all of that
//!   input is billed at the cached rate, which is cheaper than any model reading it uncached.
//! - When the cache is cold (no turn on this model for `WARM_CACHE` or a different model),
//!   every input token is billed in full, so the fast model writes the summary instead.
//! - The summary is replayed right after the system message with a fixed wrapper, so the new
//!   shorter prefix is stable from the next turn on. Compacting again folds the previous
//!   summary into the new one.

use crate::provider::{self, ChatMsg, ModelConfig, TokenUsage};
use crate::ChatMessage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// `ChatMessage.status` of a summary.
pub(crate) const SUMMARY_STATUS: &str = "summary";
/// Turns kept verbatim after the summary unless the request says otherwise.
pub(crate) const DEFAULT_KEEP_TAIL_TURNS: usize = 2;
pub(crate) const MAX_KEEP_TAIL_TURNS: usize = 20;
/// How long after a model call its prompt cache is assumed warm. Conservative: OpenAI keeps
/// in-memory caches 5-10 minutes at least, Gemini's implicit cache is best effort.
pub(crate) const WARM_CACHE: Duration = Duration::from_secs(300);

/// Wrapper the summary is replayed with. Fixed text, so the replayed prefix is byte-stable.
pub(crate) const SUMMARY_HEADER: &str = "[Summary of the earlier conversation, written when \
the chat was compacted. The original messages were removed from the context; rely on this \
summary for what happened before.]";

/// Instruction appended after the replayed conversation.
pub(crate) const SUMMARIZE_INSTRUCTION: &str = "\
The host is compacting this conversation to save context. Write a summary that will REPLACE \
all earlier messages; the most recent exchanges stay verbatim after it, so concentrate on \
everything before them. Do not call tools. Write plain Markdown with exactly these sections \
(omit a section only if it would be empty):

## Goal
What the user is trying to achieve overall, and any standing preferences or instructions.

## Done so far
Decisions made and work completed, with exact file paths, functions and commands.

## Findings
Facts established by tools: crash sites, addresses, register or memory values, test and build \
results, IR or review revision numbers. Keep exact values; drop raw tool dumps.

## Open items
Unresolved bugs, failing tests, pending review state, and what the user asked for next.

## Constraints
Rules and constraints that still apply.

Be specific and dense. At most about 900 words. Use plain ASCII: no arrows, emoji or box-drawing characters.";

/// Metadata kept on a summary message.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CompactionInfo {
    /// Messages the summary replaced (including an earlier summary).
    pub replaced_messages: usize,
    pub kept_tail_turns: usize,
    /// `warm` (primary model, cached prefix) or `cold` (fast model).
    pub cache: String,
    /// Workspace-relative archive of the replaced messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    pub at_ms: u64,
    /// Made by auto-summarize (the request size reached the limit), not `/summarize`.
    #[serde(default)]
    pub automatic: bool,
    /// Projected request size that triggered an automatic summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u32>,
}

/// What the last model round of a turn sent: the cache anchor a summary can reuse.
#[derive(Debug, Clone)]
pub(crate) struct RequestShape {
    pub model: String,
    pub system: String,
    pub tools: Vec<Value>,
    pub at: Instant,
    /// Prompt plus output tokens of that round: the size the next request starts from.
    pub tokens: u32,
    /// How many messages that request had (what was appended since is on top of `tokens`).
    pub messages_len: usize,
    /// Output tokens of that round, and its prompt tokens served from the provider's cache
    /// when it reports them (`GET /context`).
    pub completion_tokens: u32,
    pub cached_tokens: Option<u32>,
    /// Characters appended inside the turn since that round, as auto-summarize last counted
    /// them: the "Since last request" share of the next request.
    pub since_chars: usize,
}

impl RequestShape {
    pub fn is_warm_for(&self, model: &str, now: Instant) -> bool {
        self.model == model && now.saturating_duration_since(self.at) < WARM_CACHE
    }
}

impl ChatMessage {
    pub(crate) fn is_summary(&self) -> bool {
        self.status.as_deref() == Some(SUMMARY_STATUS)
    }
}

/// A user message that starts a turn (steers and undelivered steers join the running turn).
fn starts_turn(m: &ChatMessage) -> bool {
    m.role == "user"
        && !matches!(
            m.status.as_deref(),
            Some("steer") | Some("steer_undelivered")
        )
}

/// Index of the first message kept verbatim: the start of the `keep_tail_turns`-th turn from
/// the end. `None` when there is nothing older than that to summarize (only a summary, or
/// nothing at all).
pub(crate) fn split_point(chat: &[ChatMessage], keep_tail_turns: usize) -> Option<usize> {
    let starts: Vec<usize> = chat
        .iter()
        .enumerate()
        .filter(|(_, m)| starts_turn(m))
        .map(|(i, _)| i)
        .collect();
    let cut = if keep_tail_turns == 0 {
        chat.len()
    } else if starts.len() > keep_tail_turns {
        starts[starts.len() - keep_tail_turns]
    } else {
        return None;
    };
    // Something besides an earlier summary must be replaced.
    chat[..cut]
        .iter()
        .any(|m| !m.is_summary() && (m.role == "user" || m.role == "assistant"))
        .then_some(cut)
}

/// The model's view of a summary message.
pub(crate) fn summary_message(summary: &str) -> ChatMsg {
    ChatMsg::user(format!("{SUMMARY_HEADER}\n\n{}", summary.trim()))
}

/// Which model writes the summary and with which prefix.
pub(crate) struct SummaryRequest {
    pub cfg: ModelConfig,
    pub system: String,
    pub tools: Vec<Value>,
    pub warm: bool,
}

/// Warm cache: the primary model with the last turn's exact system message and tools.
/// Cold: the fast model (when one is configured), the current system message and no tools.
pub(crate) fn plan_request(
    cfg: &ModelConfig,
    anchor: Option<&RequestShape>,
    fresh_system: String,
    now: Instant,
) -> SummaryRequest {
    match anchor.filter(|a| a.is_warm_for(&cfg.model, now)) {
        Some(a) => SummaryRequest {
            cfg: cfg.clone(),
            system: a.system.clone(),
            tools: a.tools.clone(),
            warm: true,
        },
        None => SummaryRequest {
            cfg: if cfg.uses_distinct_fast_model() {
                cfg.with_mechanical_model()
            } else {
                cfg.clone()
            },
            system: fresh_system,
            tools: Vec::new(),
            warm: false,
        },
    }
}

/// The summary request: system message, the replayed conversation (all of it, so the prefix
/// matches what the last turn sent), then the instruction.
pub(crate) fn request_messages(
    system: &str,
    history: &[ChatMessage],
    replay: impl Fn(&mut Vec<ChatMsg>, &[ChatMessage]),
) -> Vec<ChatMsg> {
    let mut messages = vec![ChatMsg::system(system.to_string())];
    replay(&mut messages, history);
    messages.push(ChatMsg::user(SUMMARIZE_INSTRUCTION.to_string()));
    messages
}

/// The model's summary text, or an error when it came back empty.
pub(crate) fn summary_text(outcome: &provider::CompletionOutcome) -> anyhow::Result<String> {
    let text = outcome
        .message
        .content
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    if text.is_empty() {
        anyhow::bail!("the model returned an empty summary");
    }
    Ok(text.to_string())
}

/// Writes `removed` to `<project>/.petard/chat-archive/chat-<ms>.json`; returns the
/// project-relative path.
pub(crate) fn archive(
    project_dir: &Path,
    removed: &[ChatMessage],
    at_ms: u64,
) -> anyhow::Result<String> {
    let rel = PathBuf::from(".petard")
        .join("chat-archive")
        .join(format!("chat-{at_ms}.json"));
    let path = project_dir.join(&rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Scrubbed as `chat.json` is (#1032).
    let removed: Vec<ChatMessage> = removed
        .iter()
        .map(crate::tool_output::chat_message_for_disk)
        .collect();
    std::fs::write(&path, serde_json::to_vec_pretty(&removed)?)?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// Rough token count of what the next turn will replay, for the context ring until a real
/// prompt size comes back.
pub(crate) fn estimate_tokens(system: &str, chat: &[ChatMessage]) -> u32 {
    let chars: usize = system.len()
        + chat
            .iter()
            .map(|m| {
                m.model_text().len()
                    + m.tool_steps
                        .iter()
                        .map(|s| {
                            s.args_preview.as_deref().map_or(0, str::len)
                                + s.output_preview.as_deref().map_or(0, str::len)
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
    u32::try_from(chars / 4).unwrap_or(u32::MAX)
}

/// Usage line for logs.
pub(crate) fn usage_note(usage: Option<&TokenUsage>) -> String {
    match usage {
        Some(u) => format!(
            "prompt {} (cached {}), output {}",
            u.prompt_tokens,
            u.cached_tokens
                .map_or_else(|| "unknown".to_string(), |c| c.to_string()),
            u.completion_tokens
        ),
        None => "no usage reported".into(),
    }
}

type SharedState = std::sync::Arc<tokio::sync::Mutex<crate::HostState>>;

/// Default auto-summarize point, in percent of the context window.
pub(crate) const DEFAULT_AUTO_PERCENT: u8 = 80;
pub(crate) const MIN_AUTO_PERCENT: u8 = 50;
pub(crate) const MAX_AUTO_PERCENT: u8 = 95;
/// Room left for the reply (and the next tool result) below the window.
const REPLY_RESERVE_TOKENS: u64 = 16_000;
/// Long contexts cost more per token past ~200k on several providers; a 1M window still
/// summarizes by here.
const AUTO_CAP_TOKENS: u64 = 400_000;
/// Auto summaries allowed inside one turn's tool loop.
const MAX_MID_TURN_RUNS: u32 = 2;
/// After a summary the projected size should fall well under the limit; if it is still this
/// share of it, more summaries would only thrash.
const THRASH_SHARE_PERCENT: u64 = 70;

/// The automatic summarize trigger: on or off, and where (percent of the window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoCompact {
    pub enabled: bool,
    pub percent: u8,
}

impl Default for AutoCompact {
    fn default() -> Self {
        Self {
            enabled: true,
            percent: DEFAULT_AUTO_PERCENT,
        }
    }
}

/// Tokens a request may reach before it is summarized first:
/// `min(percent of the window, window - reply reserve, 400k)`.
pub(crate) fn auto_limit(window: u32, percent: u8) -> u32 {
    let w = u64::from(window);
    let by_pct = w * u64::from(percent.clamp(MIN_AUTO_PERCENT, MAX_AUTO_PERCENT)) / 100;
    let by_reserve = w.saturating_sub(REPLY_RESERVE_TOKENS).max(w / 2);
    u32::try_from(by_pct.min(by_reserve).min(AUTO_CAP_TOKENS)).unwrap_or(u32::MAX)
}

impl AutoCompact {
    /// `PETARD_AUTO_SUMMARIZE=0|off|false` turns it off; `PETARD_AUTO_SUMMARIZE_PCT` moves it.
    pub fn from_env() -> Self {
        let mut out = Self::default();
        if let Ok(v) = std::env::var("PETARD_AUTO_SUMMARIZE") {
            out.enabled = !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            );
        }
        if let Some(p) = std::env::var("PETARD_AUTO_SUMMARIZE_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
        {
            out.percent = p.clamp(MIN_AUTO_PERCENT, MAX_AUTO_PERCENT);
        }
        out
    }

    pub fn limit(&self, window: u32) -> Option<u32> {
        (self.enabled && window > 0).then(|| auto_limit(window, self.percent))
    }

    /// `auto_summarize` in `GET /status` and the model route.
    pub fn view(&self, window: u32) -> Value {
        serde_json::json!({
            "enabled": self.enabled,
            "percent": self.percent,
            "limit_tokens": self.limit(window),
        })
    }

    /// Takes `auto_summarize` (bool) and `auto_summarize_percent` (50-95) out of a model
    /// settings body. `Ok(true)` when either was present.
    pub fn apply(&mut self, body: &mut Value) -> Result<bool, String> {
        let Some(obj) = body.as_object_mut() else {
            return Ok(false);
        };
        let mut changed = false;
        if let Some(v) = obj.remove("auto_summarize") {
            self.enabled = v.as_bool().ok_or("auto_summarize must be a boolean")?;
            changed = true;
        }
        if let Some(v) = obj.remove("auto_summarize_percent") {
            let p = v
                .as_u64()
                .filter(|p| (u64::from(MIN_AUTO_PERCENT)..=u64::from(MAX_AUTO_PERCENT)).contains(p))
                .ok_or("auto_summarize_percent must be 50 to 95")?;
            self.percent = p as u8;
            changed = true;
        }
        Ok(changed)
    }
}

/// `manual` (`/summarize`) or `auto` (the limit was reached).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Manual,
    Auto,
}

/// Everything a summary needs, taken under the state lock.
pub(crate) struct Prepared {
    project_id: String,
    workspace: String,
    history: Vec<ChatMessage>,
    req: SummaryRequest,
    cut: usize,
    boundary_id: u64,
    keep: usize,
}

/// Messages that make up the conversation so far. Inside a turn this stops before the turn's
/// own user message: the summary covers history, never the turn being worked.
fn conversation(chat: &[ChatMessage], in_turn: bool) -> Vec<ChatMessage> {
    let end = if in_turn {
        chat.iter()
            .rposition(|m| m.role == "user")
            .unwrap_or(chat.len())
    } else {
        chat.len()
    };
    chat[..end]
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant" || m.is_summary())
        .cloned()
        .collect()
}

/// Checks and snapshots for a summary; marks the host `compacting`. `Err` is the HTTP reply.
pub(crate) fn prepare(
    st: &mut crate::HostState,
    keep: usize,
    in_turn: bool,
) -> Result<Prepared, (u16, Value)> {
    use serde_json::json;
    let Some(project) = st.project.clone() else {
        return Err((409, json!({ "ok": false, "error": "no_project" })));
    };
    if !st.model.ready() {
        return Err((
            503,
            json!({
                "ok": false,
                "error": "provider_not_ready",
                "message": "Summarize needs a model. Set the provider and API key in Settings > Run, or in .env.",
            }),
        ));
    }
    let Some(cut) = split_point(&st.chat, keep) else {
        return Err((
            409,
            json!({
                "ok": false,
                "error": "nothing_to_compact",
                "message": format!("Nothing older than the last {keep} turn(s) to summarize."),
            }),
        ));
    };
    let history = conversation(&st.chat, in_turn);
    let fresh_system = crate::turn::stable_system_prompt(
        Some(&project.workspace_path),
        Some(&project.name),
        Some(&project.toolchain),
    );
    let req = plan_request(
        &st.summary_config(),
        st.last_request.as_ref(),
        fresh_system,
        Instant::now(),
    );
    let boundary_id = st.chat[cut - 1].id;
    st.compacting = true;
    st.compaction_error = None;
    Ok(Prepared {
        project_id: project.id,
        workspace: project.workspace_path,
        history,
        req,
        cut,
        boundary_id,
        keep,
    })
}

/// `POST /chat/summarize {keep_tail_turns?}`: starts a summary in the background and answers
/// 202 at once (a summary can take longer than a client request timeout). The chat refresh
/// (`chat_state`) carries the result; `GET /status` reports `compacting` and
/// `compaction_error`.
pub(crate) async fn handle_summarize(state: &SharedState, body: &Value) -> (u16, Value) {
    use serde_json::json;
    let keep = body
        .get("keep_tail_turns")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(MAX_KEEP_TAIL_TURNS))
        .unwrap_or(DEFAULT_KEEP_TAIL_TURNS);
    let mut st = state.lock().await;
    if st.project.is_some() && st.is_turn_busy() {
        return (
            409,
            json!({
                "ok": false,
                "error": "turn_busy",
                "message": "Wait for the current turn to finish, then summarize.",
            }),
        );
    }
    let prepared = match prepare(&mut st, keep, false) {
        Ok(p) => p,
        Err(reply) => return reply,
    };
    crate::publish_chat_state(&mut st);
    drop(st);
    let reply = json!({
        "ok": true,
        "started": true,
        "replacing": prepared.cut,
        "keep_tail_turns": keep,
        "cache": if prepared.req.warm { "warm" } else { "cold" },
        "model": prepared.req.cfg.model,
    });
    let state = std::sync::Arc::clone(state);
    tokio::spawn(async move {
        let _ = run(&state, prepared, Trigger::Manual, None).await;
    });
    (202, reply)
}

/// Writes the summary and splices it in. Clears `compacting`; a failure is recorded in
/// `compaction_error` and returned.
pub(crate) async fn run(
    state: &SharedState,
    p: Prepared,
    trigger: Trigger,
    tokens_before: Option<u32>,
) -> Result<(), String> {
    let images = crate::turn::thread_images(
        Some(Path::new(&p.workspace)),
        &p.history,
        p.req.cfg.supports_vision(),
    );
    let messages = request_messages(&p.req.system, &p.history, |out, h| {
        crate::turn::replay_prior_turns(out, h, &images)
    });
    let result = provider::chat_completions_text_only(&p.req.cfg, &messages, &p.req.tools)
        .await
        .and_then(|o| summary_text(&o).map(|t| (t, o.usage)));
    let mut st = state.lock().await;
    st.compacting = false;
    let fail = |st: &mut crate::HostState, msg: String| {
        st.compaction_error = Some(msg.clone());
        crate::publish_chat_state(st);
        Err(msg)
    };
    let (text, usage) = match result {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("chat summarize failed: {e:#}");
            return fail(&mut st, format!("Summarize failed: {e:#}"));
        }
    };
    tracing::info!(
        model = %p.req.cfg.model,
        warm = p.req.warm,
        auto = trigger == Trigger::Auto,
        usage = %usage_note(usage.as_ref()),
        "chat summarized"
    );
    // A clear, a new chat or a project switch can change the chat meanwhile: only splice
    // when the replaced range is exactly what was sent.
    let same_project = st.project.as_ref().is_some_and(|x| x.id == p.project_id);
    let same_range = st.chat.len() >= p.cut && st.chat[p.cut - 1].id == p.boundary_id;
    if !same_project || !same_range {
        return fail(
            &mut st,
            "The chat changed while summarizing; nothing was replaced.".into(),
        );
    }
    let removed: Vec<ChatMessage> = st.chat.drain(..p.cut).collect();
    let at_ms = crate::project_store::now_ms();
    let archive = match archive(Path::new(&p.workspace), &removed, at_ms) {
        Ok(rel) => Some(rel),
        Err(e) => {
            tracing::warn!("chat archive not written: {e:#}");
            None
        }
    };
    let mut msg = st.new_chat_message("system", text, Some(SUMMARY_STATUS), None);
    msg.model = Some(p.req.cfg.model.clone());
    msg.usage = usage;
    msg.compaction = Some(CompactionInfo {
        replaced_messages: removed.len(),
        kept_tail_turns: p.keep,
        cache: if p.req.warm { "warm" } else { "cold" }.into(),
        archive,
        at_ms,
        automatic: trigger == Trigger::Auto,
        tokens_before,
    });
    st.chat.insert(0, msg);
    let in_turn = st.turn.is_some();
    let estimate = estimate_tokens(&p.req.system, &conversation(&st.chat, in_turn));
    st.last_prompt_tokens = Some(estimate);
    if let Some(anchor) = st.last_request.as_mut() {
        anchor.tokens = estimate;
    }
    st.compaction_error = None;
    st.bump_chat_rev();
    st.persist_active_chat();
    crate::publish_chat_state(&mut st);
    Ok(())
}

/// Per-turn auto-summarize bookkeeping.
#[derive(Debug, Default)]
pub(crate) struct TurnGuard {
    mid_turn_runs: u32,
    gave_up: bool,
}

/// The limit and the projected size of the next request, or `None` when auto-summarize is
/// off or there is no measurement yet.
fn projected(st: &crate::HostState, extra_chars: usize) -> Option<(u32, u32)> {
    let limit = st.auto_compact.limit(st.active_context_window_tokens())?;
    let base = st
        .last_request
        .as_ref()
        .map(|a| a.tokens)
        .filter(|t| *t > 0)
        .or(st.last_prompt_tokens)?;
    let projected = base.saturating_add(u32::try_from(extra_chars / 4).unwrap_or(u32::MAX));
    Some((projected, limit))
}

/// After a summary: if the next request is still close to the limit, stop for this turn and
/// say why (more summaries would only refill and thrash).
fn check_thrash(st: &mut crate::HostState, guard: &mut TurnGuard, limit: u32) {
    let after = st.last_prompt_tokens.unwrap_or(0);
    if u64::from(after) * 100 >= u64::from(limit) * THRASH_SHARE_PERCENT {
        guard.gave_up = true;
        st.compaction_error = Some(
            "Context is still near the auto-summarize limit after summarizing. Start a new chat \
             or summarize keeping fewer turns."
                .into(),
        );
        crate::publish_chat_state(st);
    }
}

/// Before a turn's first request: summarize the older history when the last request plus the
/// new message would pass the limit. Keeps the turn before this one verbatim.
pub(crate) async fn auto_before_turn(state: &SharedState, user_text: &str, guard: &mut TurnGuard) {
    let prepared = {
        let mut st = state.lock().await;
        let Some((size, limit)) = projected(&st, user_text.len()) else {
            return;
        };
        if size < limit {
            return;
        }
        tracing::info!(size, limit, "auto-summarize before the turn");
        match prepare(&mut st, DEFAULT_KEEP_TAIL_TURNS, true) {
            Ok(p) => (p, size, limit),
            Err(_) => return,
        }
    };
    let (p, size, limit) = prepared;
    if run(state, p, Trigger::Auto, Some(size)).await.is_ok() {
        let mut st = state.lock().await;
        check_thrash(&mut st, guard, limit);
    }
}

/// Inside the tool loop, before the next request: when the last request plus what was appended
/// since passes the limit, summarize the history before this turn and rebuild the request as
/// `[system][summary + kept turns][this turn's messages, unchanged]`. Returns the rebuilt
/// messages and the new index where this turn's own messages start.
pub(crate) async fn auto_mid_turn(
    state: &SharedState,
    messages: &[ChatMsg],
    turn_start: usize,
    vision: bool,
    guard: &mut TurnGuard,
) -> Option<(Vec<ChatMsg>, usize)> {
    if guard.gave_up || guard.mid_turn_runs >= MAX_MID_TURN_RUNS {
        return None;
    }
    let (p, size, limit) = {
        let mut st = state.lock().await;
        let since = st
            .last_request
            .as_ref()
            .map_or(0, |a| a.messages_len)
            .min(messages.len());
        let appended: usize = messages[since..]
            .iter()
            .map(|m| m.content.as_deref().map_or(0, str::len))
            .sum();
        if let Some(last) = st.last_request.as_mut() {
            last.since_chars = appended;
        }
        let (size, limit) = projected(&st, appended)?;
        if size < limit {
            return None;
        }
        tracing::info!(size, limit, "auto-summarize inside the turn");
        // Keep the turn before this one; this turn's messages are not part of the summary.
        (
            prepare(&mut st, DEFAULT_KEEP_TAIL_TURNS, true).ok()?,
            size,
            limit,
        )
    };
    guard.mid_turn_runs += 1;
    let workspace = p.workspace.clone();
    if run(state, p, Trigger::Auto, Some(size)).await.is_err() {
        guard.gave_up = true;
        return None;
    }
    let mut st = state.lock().await;
    check_thrash(&mut st, guard, limit);
    let history = conversation(&st.chat, true);
    drop(st);
    let images = crate::turn::thread_images(Some(Path::new(&workspace)), &history, vision);
    let mut rebuilt = vec![messages[0].clone()];
    crate::turn::replay_prior_turns(&mut rebuilt, &history, &images);
    let new_start = rebuilt.len();
    rebuilt.extend_from_slice(&messages[turn_start.min(messages.len())..]);
    Some((rebuilt, new_start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(role: &str, text: &str, status: Option<&str>) -> ChatMessage {
        let mut m = ChatMessage::simple(role, text);
        m.status = status.map(str::to_string);
        m
    }

    fn turns(n: usize) -> Vec<ChatMessage> {
        (0..n)
            .flat_map(|i| {
                [
                    msg("user", &format!("q{i}"), None),
                    msg("assistant", &format!("a{i}"), Some("final")),
                ]
            })
            .collect()
    }

    #[test]
    fn the_split_keeps_whole_recent_turns_and_needs_something_older() {
        let chat = turns(4);
        assert_eq!(split_point(&chat, 2), Some(4));
        assert_eq!(
            split_point(&chat, 0),
            Some(8),
            "keep nothing: everything goes"
        );
        assert_eq!(
            split_point(&turns(2), 2),
            None,
            "nothing older than the tail"
        );

        // A steer joins its turn instead of starting one.
        let mut chat = turns(3);
        chat.insert(5, msg("user", "steer", Some("steer")));
        assert_eq!(split_point(&chat, 1), Some(4));

        // Only an earlier summary before the tail: nothing new to fold in.
        let mut chat = vec![msg("system", "old summary", Some(SUMMARY_STATUS))];
        chat.extend(turns(2));
        assert_eq!(split_point(&chat, 2), None);
        chat.extend(turns(1));
        assert_eq!(
            split_point(&chat, 2),
            Some(3),
            "summary plus one turn get folded"
        );
    }

    #[test]
    fn a_warm_cache_reuses_the_last_request_and_a_cold_one_uses_the_fast_model() {
        let mut cfg = ModelConfig::scripted(vec![]);
        cfg.model = "primary".into();
        cfg.fast_model = "fast".into();
        let now = Instant::now();
        let anchor = RequestShape {
            model: "primary".into(),
            system: "LAST_TURN_SYSTEM".into(),
            tools: vec![json!({"type": "function"})],
            at: now,
            tokens: 1000,
            messages_len: 3,
            completion_tokens: 0,
            cached_tokens: None,
            since_chars: 0,
        };
        let warm = plan_request(&cfg, Some(&anchor), "fresh".into(), now);
        assert!(warm.warm);
        assert_eq!(warm.cfg.model, "primary");
        assert_eq!(warm.system, "LAST_TURN_SYSTEM");
        assert_eq!(warm.tools.len(), 1);

        let later = now + WARM_CACHE + Duration::from_secs(1);
        let cold = plan_request(&cfg, Some(&anchor), "fresh".into(), later);
        assert!(!cold.warm);
        assert_eq!(cold.cfg.model, "fast");
        assert_eq!(cold.system, "fresh");
        assert!(cold.tools.is_empty());

        let other_model = RequestShape {
            model: "other".into(),
            ..anchor
        };
        assert!(!plan_request(&cfg, Some(&other_model), "fresh".into(), now).warm);
        assert!(!plan_request(&cfg, None, "fresh".into(), now).warm);
    }

    #[test]
    fn the_summary_is_replayed_with_a_fixed_wrapper() {
        let m = summary_message("  body  ");
        assert_eq!(m.role, "user");
        assert_eq!(
            m.content.as_deref(),
            Some(&*format!("{SUMMARY_HEADER}\n\nbody"))
        );
    }

    #[test]
    fn persisting_a_long_chat_keeps_its_summary() {
        let dir = std::env::temp_dir().join(format!("petard-compact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut chat = vec![msg("system", "THE_SUMMARY", Some(SUMMARY_STATUS))];
        chat.extend(turns(crate::project_store::MAX_PERSISTED_CHAT));
        crate::project_store::save_project_chat(&dir, &chat).unwrap();
        let saved = crate::project_store::load_project_chat(&dir);
        assert_eq!(saved.len(), crate::project_store::MAX_PERSISTED_CHAT);
        assert!(saved[0].is_summary());
        assert_eq!(saved.last().unwrap().text, chat.last().unwrap().text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_prompt_tokens_are_read_from_usage() {
        let openai = json!({"prompt_tokens": 1000, "completion_tokens": 10, "total_tokens": 1010,
                            "prompt_tokens_details": {"cached_tokens": 896}});
        assert_eq!(
            TokenUsage::from_wire(&openai).unwrap().cached_tokens,
            Some(896)
        );
        let gemini = json!({"prompt_tokens": 10, "cached_content_token_count": 4});
        assert_eq!(
            TokenUsage::from_wire(&gemini).unwrap().cached_tokens,
            Some(4)
        );
        let none = json!({"prompt_tokens": 10});
        assert_eq!(
            TokenUsage::from_wire(&none).unwrap().cached_tokens,
            None,
            "unknown, not zero"
        );
    }

    #[test]
    fn the_auto_limit_leaves_reply_room_and_caps_long_windows() {
        assert_eq!(auto_limit(200_000, 80), 160_000);
        assert_eq!(auto_limit(128_000, 80), 102_400);
        assert_eq!(
            auto_limit(1_000_000, 80),
            400_000,
            "1M windows stop at 400k"
        );
        assert_eq!(
            auto_limit(100_000, 95),
            84_000,
            "never into the reply reserve"
        );
        assert_eq!(
            auto_limit(200_000, 10),
            100_000,
            "percent is clamped to 50..95"
        );
        let off = AutoCompact {
            enabled: false,
            percent: 80,
        };
        assert_eq!(off.limit(200_000), None);
    }

    #[test]
    fn auto_summarize_settings_come_off_the_model_body() {
        let mut auto = AutoCompact::default();
        let mut body =
            json!({ "auto_summarize": false, "auto_summarize_percent": 70, "model": "m" });
        assert_eq!(auto.apply(&mut body), Ok(true));
        assert_eq!(
            auto,
            AutoCompact {
                enabled: false,
                percent: 70
            }
        );
        assert_eq!(
            body,
            json!({ "model": "m" }),
            "model fields are left for the model route"
        );
        let mut bad = json!({ "auto_summarize_percent": 99 });
        assert!(auto.apply(&mut bad).is_err());
        let mut none = json!({ "model": "m" });
        assert_eq!(auto.apply(&mut none), Ok(false));
    }
}
