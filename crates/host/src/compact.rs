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

Be specific and dense. At most about 900 words.";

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
}

/// What the last model round of a turn sent: the cache anchor a summary can reuse.
#[derive(Debug, Clone)]
pub(crate) struct RequestShape {
    pub model: String,
    pub system: String,
    pub tools: Vec<Value>,
    pub at: Instant,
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
    std::fs::write(&path, serde_json::to_vec_pretty(removed)?)?;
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

/// `POST /chat/summarize {keep_tail_turns?}`: starts a summary in the background and answers
/// 202 at once (a summary can take longer than a client request timeout). The chat refresh
/// (`chat_state`) carries the result; `GET /status` reports `compacting` and
/// `compaction_error`.
pub(crate) async fn handle_summarize(
    state: &std::sync::Arc<tokio::sync::Mutex<crate::HostState>>,
    body: &Value,
) -> (u16, Value) {
    use serde_json::json;
    let keep = body
        .get("keep_tail_turns")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(MAX_KEEP_TAIL_TURNS))
        .unwrap_or(DEFAULT_KEEP_TAIL_TURNS);
    let mut st = state.lock().await;
    let Some(project) = st.project.clone() else {
        return (409, json!({ "ok": false, "error": "no_project" }));
    };
    if st.is_turn_busy() {
        return (
            409,
            json!({
                "ok": false,
                "error": "turn_busy",
                "message": "Wait for the current turn to finish, then summarize.",
            }),
        );
    }
    if !st.model.ready() {
        return (
            503,
            json!({
                "ok": false,
                "error": "provider_not_ready",
                "message": "Summarize needs a model. Set the provider and API key in Settings > Run, or in .env.",
            }),
        );
    }
    let Some(cut) = split_point(&st.chat, keep) else {
        return (
            409,
            json!({
                "ok": false,
                "error": "nothing_to_compact",
                "message": format!(
                    "Nothing older than the last {keep} turn(s) to summarize."
                ),
            }),
        );
    };
    let history: Vec<ChatMessage> = st
        .chat
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant" || m.is_summary())
        .cloned()
        .collect();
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
    crate::publish_chat_state(&mut st);
    drop(st);

    let reply = json!({
        "ok": true,
        "started": true,
        "replacing": cut,
        "keep_tail_turns": keep,
        "cache": if req.warm { "warm" } else { "cold" },
        "model": req.cfg.model,
    });
    let state = std::sync::Arc::clone(state);
    tokio::spawn(async move {
        run_summary(
            state,
            project.id,
            project.workspace_path,
            history,
            req,
            cut,
            boundary_id,
            keep,
        )
        .await;
    });
    (202, reply)
}

#[allow(clippy::too_many_arguments)]
async fn run_summary(
    state: std::sync::Arc<tokio::sync::Mutex<crate::HostState>>,
    project_id: String,
    workspace: String,
    history: Vec<ChatMessage>,
    req: SummaryRequest,
    cut: usize,
    boundary_id: u64,
    keep: usize,
) {
    let images = crate::turn::thread_images(
        Some(Path::new(&workspace)),
        &history,
        req.cfg.supports_vision(),
    );
    let messages = request_messages(&req.system, &history, |out, h| {
        crate::turn::replay_prior_turns(out, h, &images)
    });
    let result = provider::chat_completions_text_only(&req.cfg, &messages, &req.tools)
        .await
        .and_then(|o| summary_text(&o).map(|t| (t, o.usage)));
    let mut st = state.lock().await;
    st.compacting = false;
    let (text, usage) = match result {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("chat summarize failed: {e:#}");
            st.compaction_error = Some(format!("Summarize failed: {e:#}"));
            crate::publish_chat_state(&mut st);
            return;
        }
    };
    tracing::info!(
        model = %req.cfg.model,
        warm = req.warm,
        usage = %usage_note(usage.as_ref()),
        "chat summarized"
    );
    // Turns were blocked while summarizing, but a clear, a new chat or a project switch can
    // still change the chat: only splice when the replaced range is exactly what was sent.
    let same_project = st.project.as_ref().is_some_and(|p| p.id == project_id);
    let same_range = st.chat.len() > cut - 1 && st.chat[cut - 1].id == boundary_id;
    if !same_project || !same_range {
        st.compaction_error =
            Some("The chat changed while summarizing; nothing was replaced.".into());
        crate::publish_chat_state(&mut st);
        return;
    }
    let removed: Vec<ChatMessage> = st.chat.drain(..cut).collect();
    let at_ms = crate::project_store::now_ms();
    let archive = match archive(Path::new(&workspace), &removed, at_ms) {
        Ok(rel) => Some(rel),
        Err(e) => {
            tracing::warn!("chat archive not written: {e:#}");
            None
        }
    };
    let mut msg = st.new_chat_message("system", text, Some(SUMMARY_STATUS), None);
    msg.model = Some(req.cfg.model.clone());
    msg.usage = usage;
    msg.compaction = Some(CompactionInfo {
        replaced_messages: removed.len(),
        kept_tail_turns: keep,
        cache: if req.warm { "warm" } else { "cold" }.into(),
        archive,
        at_ms,
    });
    st.chat.insert(0, msg);
    st.last_prompt_tokens = Some(estimate_tokens(&req.system, &st.chat));
    st.compaction_error = None;
    st.bump_chat_rev();
    st.persist_active_chat();
    crate::publish_chat_state(&mut st);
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
}
