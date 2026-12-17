// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Per-agent transcripts for workers the Coordinator spawns with `spawn_agent`.
//!
//! Each worker gets its own chat keyed by its agent id (`researcher-1`, `editor-1`, ...): the
//! task it was given, then one assistant message that grows as the worker works (round notes,
//! thinking, every tool call with its result) and ends with its report. The desktop app shows
//! each chat in that agent's own tab. Worker ids restart per turn, so a later `researcher-1`
//! continues the same chat with a new task.
//!
//! Every change bumps the chat revision, so the existing `chat_state` pulse and
//! `GET /chat?since_rev=` refresh carry worker activity too.

use crate::provider::CompletionOutcome;
use crate::{
    publish_chat_state, ChatMessage, ChatToolStep, HostState, RoundExplanation, ThinkingSegment,
};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Messages kept per agent; the oldest go first.
pub(crate) const MAX_WORKER_MESSAGES: usize = 120;
/// Longest tool argument / result preview stored on a step.
const PREVIEW_CHARS: usize = 512;

fn preview(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out: String = trimmed.chars().take(PREVIEW_CHARS).collect();
    if trimmed.chars().count() > PREVIEW_CHARS {
        out.push_str("...");
    }
    Some(out)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn changed(st: &mut HostState) {
    st.bump_chat_rev();
    publish_chat_state(st);
}

fn message(
    st: &mut HostState,
    agent_id: &str,
    role: &str,
    text: String,
    status: &str,
) -> ChatMessage {
    let turn_id = st.run.turn_id.clone();
    let mut msg = st.new_chat_message(role, text, Some(status), turn_id);
    msg.agent_id = agent_id.to_string();
    msg
}

fn push(st: &mut HostState, agent_id: &str, msg: ChatMessage) -> u64 {
    let id = msg.id;
    let chat = st.worker_chats.entry(agent_id.to_string()).or_default();
    chat.push(msg);
    let overflow = chat.len().saturating_sub(MAX_WORKER_MESSAGES);
    chat.drain(..overflow);
    id
}

fn assistant_mut<'a>(
    st: &'a mut HostState,
    agent_id: &str,
    msg_id: u64,
) -> Option<&'a mut ChatMessage> {
    st.worker_chats
        .get_mut(agent_id)?
        .iter_mut()
        .rev()
        .find(|m| m.id == msg_id)
}

/// The worker starts: its task as the user line, then a running assistant message.
/// Returns the assistant message id the rest of the run writes to.
pub(crate) fn begin(
    st: &mut HostState,
    agent_id: &str,
    role: &str,
    task: &str,
    model: &str,
) -> u64 {
    let task_msg = message(st, agent_id, "user", task.to_string(), "final");
    push(st, agent_id, task_msg);
    let mut reply = message(st, agent_id, "assistant", String::new(), "running");
    reply.model = Some(if model.is_empty() {
        role.to_string()
    } else {
        model.to_string()
    });
    reply.rounds = Some(0);
    let id = push(st, agent_id, reply);
    changed(st);
    id
}

/// One model round came back: its thinking, any note written next to tool calls, and usage.
pub(crate) fn round(
    st: &mut HostState,
    agent_id: &str,
    msg_id: u64,
    round: u32,
    outcome: &CompletionOutcome,
    has_tool_calls: bool,
    round_ms: u64,
) {
    let Some(msg) = assistant_mut(st, agent_id, msg_id) else {
        return;
    };
    msg.rounds = Some(round);
    if let Some(text) = outcome.reasoning.as_ref().filter(|t| !t.trim().is_empty()) {
        msg.thinking.push(ThinkingSegment {
            round,
            text: text.clone(),
            duration_ms: Some(round_ms),
        });
    }
    if has_tool_calls {
        if let Some(text) = outcome
            .message
            .content
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            msg.round_explanations.push(RoundExplanation {
                round,
                text: text.to_string(),
                duration_ms: Some(round_ms),
            });
        }
    }
    if let Some(u) = outcome.usage.as_ref() {
        match msg.usage.as_mut() {
            Some(existing) => existing.accumulate(u),
            None => msg.usage = Some(u.clone()),
        }
    }
    changed(st);
}

/// A tool call starts (`running`).
pub(crate) fn step_start(
    st: &mut HostState,
    agent_id: &str,
    msg_id: u64,
    round: u32,
    call_id: &str,
    name: &str,
    args: &Value,
) {
    let Some(msg) = assistant_mut(st, agent_id, msg_id) else {
        return;
    };
    msg.tool_steps.push(ChatToolStep {
        id: call_id.to_string(),
        op_id: None,
        round,
        name: name.to_string(),
        status: "running".into(),
        duration_ms: None,
        args_preview: serde_json::to_string(args).ok().and_then(|s| preview(&s)),
        output_preview: None,
        extra_content: None,
        edit: crate::tool_output::edit_preview(name, args),
        output_ref: None,
    });
    changed(st);
}

/// A tool call finished: `ok`, `error` or `skipped` (refused by role or a human).
pub(crate) fn step_end(
    st: &mut HostState,
    agent_id: &str,
    msg_id: u64,
    call_id: &str,
    result: &Value,
    duration_ms: u64,
) {
    let Some(msg) = assistant_mut(st, agent_id, msg_id) else {
        return;
    };
    let Some(step) = msg.tool_steps.iter_mut().rev().find(|s| s.id == call_id) else {
        return;
    };
    let failed = result.get("ok").and_then(Value::as_bool) == Some(false)
        || result.get("isError").and_then(Value::as_bool) == Some(true);
    let refused = result.get("rejected").and_then(Value::as_bool) == Some(true)
        || matches!(
            result.get("error").and_then(Value::as_str),
            Some("tool_not_allowed_for_role" | "debugger_lease_denied" | "workspace_write_locked")
        );
    step.status = if refused {
        "skipped"
    } else if failed {
        "error"
    } else {
        "ok"
    }
    .into();
    step.duration_ms = Some(duration_ms);
    step.output_preview = serde_json::to_string(result).ok().and_then(|s| preview(&s));
    // The full output, for "Show full output" (#982).
    if crate::tool_output::exceeds_preview(result, PREVIEW_CHARS) {
        if let Some(project) = st.project.as_ref().map(|p| p.id.clone()) {
            let text = crate::tool_output::full_text(result);
            let turn = st.run.turn_id.clone().unwrap_or_default();
            let id = st.tool_outputs.insert(&project, &turn, text);
            if let Some(step) = assistant_mut(st, agent_id, msg_id)
                .and_then(|m| m.tool_steps.iter_mut().rev().find(|s| s.id == call_id))
            {
                step.output_ref = Some(id);
            }
        }
    }
    changed(st);
}

/// The worker is done: its report becomes the reply text.
/// `status` is the report status: `completed`, `cancelled` or `failed`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish(
    st: &mut HostState,
    agent_id: &str,
    msg_id: u64,
    status: &str,
    summary: &str,
    error: Option<&str>,
    rounds_used: u32,
    started_ms: u64,
) {
    let Some(msg) = assistant_mut(st, agent_id, msg_id) else {
        return;
    };
    let text = match (summary.trim(), error) {
        ("", Some(e)) => e.to_string(),
        ("", None) => "Completed.".to_string(),
        (s, Some(e)) if status == "failed" => format!("{s}\n\n{e}"),
        (s, _) => s.to_string(),
    };
    msg.text = text;
    msg.status = Some(
        match status {
            "completed" => "final",
            "cancelled" => "stopped",
            _ => "error",
        }
        .into(),
    );
    msg.rounds = Some(rounds_used);
    msg.duration_ms = Some(now_ms().saturating_sub(started_ms));
    // A step still marked running never got a result (cancelled mid-call).
    for step in msg.tool_steps.iter_mut().filter(|s| s.status == "running") {
        step.status = "skipped".into();
    }
    changed(st);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatMsg, ModelConfig};
    use serde_json::json;
    use std::path::PathBuf;

    fn state() -> HostState {
        HostState::new(
            "127.0.0.1:0".into(),
            PathBuf::from("."),
            ModelConfig::from_env(),
        )
    }

    fn outcome(content: Option<&str>, reasoning: Option<&str>) -> CompletionOutcome {
        let mut message = ChatMsg::assistant_text(content.unwrap_or_default().to_string());
        message.content = content.map(str::to_string);
        CompletionOutcome {
            message,
            finish_reason: "stop".into(),
            reasoning: reasoning.map(str::to_string),
            usage: None,
        }
    }

    #[tokio::test]
    async fn a_worker_run_becomes_its_own_chat() {
        let mut st = state();
        let rev0 = st.chat_rev;
        let id = begin(
            &mut st,
            "researcher-1",
            "researcher",
            "Find the parser",
            "gemini",
        );
        assert!(
            st.chat_rev > rev0,
            "a worker change bumps the chat revision"
        );
        assert!(st.chat.is_empty(), "the primary chat is untouched");

        round(
            &mut st,
            "researcher-1",
            id,
            1,
            &outcome(Some("Looking in src."), Some("hmm")),
            true,
            40,
        );
        step_start(
            &mut st,
            "researcher-1",
            id,
            1,
            "c1",
            "workspace_read",
            &json!({"path": "src/p.rs"}),
        );
        step_end(
            &mut st,
            "researcher-1",
            id,
            "c1",
            &json!({"ok": true, "text": "fn parse"}),
            12,
        );
        step_start(
            &mut st,
            "researcher-1",
            id,
            1,
            "c2",
            "workspace_write",
            &json!({"path": "x"}),
        );
        step_end(
            &mut st,
            "researcher-1",
            id,
            "c2",
            &json!({"ok": false, "error": "tool_not_allowed_for_role"}),
            0,
        );
        finish(
            &mut st,
            "researcher-1",
            id,
            "completed",
            "Parser is in src/p.rs.",
            None,
            2,
            0,
        );

        let chat = &st.worker_chats["researcher-1"];
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[0].role, "user");
        assert_eq!(chat[0].text, "Find the parser");
        assert!(chat.iter().all(|m| m.agent_id == "researcher-1"));
        let reply = &chat[1];
        assert_eq!(reply.status.as_deref(), Some("final"));
        assert_eq!(reply.text, "Parser is in src/p.rs.");
        assert_eq!(reply.rounds, Some(2));
        assert_eq!(reply.round_explanations[0].text, "Looking in src.");
        assert_eq!(reply.thinking[0].text, "hmm");
        let steps: Vec<(&str, &str)> = reply
            .tool_steps
            .iter()
            .map(|s| (s.name.as_str(), s.status.as_str()))
            .collect();
        assert_eq!(
            steps,
            [("workspace_read", "ok"), ("workspace_write", "skipped")]
        );
        assert!(reply.tool_steps[0]
            .args_preview
            .as_deref()
            .unwrap()
            .contains("src/p.rs"));
    }

    #[tokio::test]
    async fn a_failed_or_cancelled_worker_says_so_and_closes_open_steps() {
        let mut st = state();
        let id = begin(&mut st, "editor-1", "editor", "Patch it", "");
        step_start(&mut st, "editor-1", id, 1, "c1", "exec_build", &json!({}));
        finish(
            &mut st,
            "editor-1",
            id,
            "cancelled",
            "Cancelled during tool execution.",
            None,
            1,
            0,
        );
        let reply = &st.worker_chats["editor-1"][1];
        assert_eq!(reply.status.as_deref(), Some("stopped"));
        assert_eq!(reply.tool_steps[0].status, "skipped");
        assert_eq!(reply.model.as_deref(), Some("editor"));

        let id = begin(&mut st, "editor-1", "editor", "Again", "");
        finish(
            &mut st,
            "editor-1",
            id,
            "failed",
            "",
            Some("budget reached"),
            20,
            0,
        );
        let chat = &st.worker_chats["editor-1"];
        assert_eq!(chat.len(), 4, "a later task continues the same chat");
        assert_eq!(chat[3].status.as_deref(), Some("error"));
        assert_eq!(chat[3].text, "budget reached");
    }

    #[tokio::test]
    async fn a_long_running_agent_keeps_only_recent_messages() {
        let mut st = state();
        for n in 0..(MAX_WORKER_MESSAGES + 10) {
            let id = begin(&mut st, "verifier-1", "verifier", &format!("task {n}"), "");
            finish(&mut st, "verifier-1", id, "completed", "ok", None, 1, 0);
        }
        let chat = &st.worker_chats["verifier-1"];
        assert_eq!(chat.len(), MAX_WORKER_MESSAGES);
        assert_eq!(chat.last().unwrap().text, "ok");
    }
}
