// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host turn runners: offline stub sequence and live model tool loop (H2).

use crate::provider::{self, ChatMsg, CompletionOutcome, ModelConfig};
use crate::review_client::{self, ConstraintSet};
use crate::run_control::{Boundary, RunState, Substate};
use crate::toolchain;
use crate::workspace_fs;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::{
    publish_chat_state, publish_run, ChatMessage, ChatToolStep, HostState, HostStatus, InboxKind,
    RoundExplanation, ThinkingSegment,
};

const PREVIEW_CAP: usize = 512;

fn preview_cap(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out: String = trimmed.chars().take(PREVIEW_CAP).collect();
    if trimmed.chars().count() > PREVIEW_CAP {
        out.push_str("...");
    }
    Some(out)
}

fn active_assistant_mut(st: &mut HostState, msg_id: Option<u64>) -> Option<&mut ChatMessage> {
    if let Some(id) = msg_id.map(|id| st.assistant_segment_id(id)) {
        if st.chat.iter().any(|m| m.id == id) {
            return st.chat_msg_mut(id);
        }
    }
    crate::last_turn_placeholder(&mut st.chat)
}

async fn record_round_outcome(
    state: &Arc<Mutex<HostState>>,
    assistant_msg_id: Option<u64>,
    round: u32,
    outcome: &CompletionOutcome,
    round_ms: u64,
) {
    let has_tool_calls = !provider::extract_tool_calls(&outcome.message).is_empty();
    let round_narration = has_tool_calls
        .then(|| {
            outcome
                .message
                .content
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .flatten();
    if outcome.reasoning.is_none() && round_narration.is_none() && outcome.usage.is_none() {
        return;
    }
    let mut st = state.lock().await;
    let mut changed = false;
    if let Some(msg) = active_assistant_mut(&mut st, assistant_msg_id) {
        if let Some(text) = outcome.reasoning.as_ref() {
            msg.thinking.push(ThinkingSegment {
                round,
                text: text.clone(),
                duration_ms: Some(round_ms),
            });
            changed = true;
        }
        if let Some(text) = round_narration {
            msg.round_explanations.push(RoundExplanation {
                round,
                text,
                duration_ms: Some(round_ms),
            });
            changed = true;
        }
        if let Some(u) = outcome.usage.as_ref() {
            match msg.usage.as_mut() {
                Some(existing) => existing.accumulate(u),
                None => msg.usage = Some(u.clone()),
            }
            changed = true;
        }
    }
    if changed {
        st.bump_chat_rev();
        publish_chat_state(&mut st);
    }
}

async fn record_tool_step_start(
    state: &Arc<Mutex<HostState>>,
    assistant_msg_id: Option<u64>,
    round: u32,
    call_id: &str,
    name: &str,
    args: &Value,
    extra_content: Option<Value>,
) {
    let args_preview = serde_json::to_string(args)
        .ok()
        .and_then(|s| preview_cap(&s));
    let edit = crate::tool_output::edit_preview(name, args);
    let mut st = state.lock().await;
    let mut changed = false;
    if let Some(msg) = active_assistant_mut(&mut st, assistant_msg_id) {
        msg.tool_steps.push(ChatToolStep {
            id: call_id.to_string(),
            op_id: None,
            round,
            name: name.to_string(),
            status: "running".into(),
            duration_ms: None,
            args_preview,
            output_preview: None,
            extra_content,
            edit,
            output_ref: None,
        });
        changed = true;
    }
    if changed {
        st.bump_chat_rev();
        publish_chat_state(&mut st);
    }
}

/// Keeps the full output of `call_id` when it says more than its preview, and names it on
/// the step (`output_ref`); the next step update publishes it (#982).
async fn record_full_output(
    state: &Arc<Mutex<HostState>>,
    assistant_msg_id: Option<u64>,
    call_id: &str,
    result: &Value,
) {
    if !crate::tool_output::exceeds_preview(result, PREVIEW_CAP) {
        return;
    }
    let text = crate::tool_output::full_text(result);
    let mut st = state.lock().await;
    let Some(project) = st.project.as_ref().map(|p| p.id.clone()) else {
        return;
    };
    let turn = st.run.turn_id.clone().unwrap_or_default();
    let has_step = active_assistant_mut(&mut st, assistant_msg_id)
        .is_some_and(|msg| msg.tool_steps.iter().any(|s| s.id == call_id));
    if !has_step {
        return;
    }
    let id = st.tool_outputs.insert(&project, &turn, text);
    if let Some(step) = active_assistant_mut(&mut st, assistant_msg_id)
        .and_then(|msg| msg.tool_steps.iter_mut().rev().find(|s| s.id == call_id))
    {
        step.output_ref = Some(id);
    }
}

async fn record_tool_step_update(
    state: &Arc<Mutex<HostState>>,
    assistant_msg_id: Option<u64>,
    call_id: &str,
    status: &str,
    duration_ms: Option<u64>,
    op_id: Option<String>,
    output_preview: Option<String>,
) {
    let mut st = state.lock().await;
    let mut changed = false;
    if let Some(msg) = active_assistant_mut(&mut st, assistant_msg_id) {
        if let Some(step) = msg.tool_steps.iter_mut().rev().find(|s| s.id == call_id) {
            step.status = status.to_string();
            if let Some(ms) = duration_ms {
                step.duration_ms = Some(ms);
            }
            if let Some(ref oid) = op_id {
                step.op_id = Some(oid.clone());
                let tool_name = step.name.clone();
                if let Some(gr) =
                    msg.gate_resolutions.iter_mut().rev().find(|g| {
                        g.op_id.is_none() && g.tool.as_deref() == Some(tool_name.as_str())
                    })
                {
                    gr.op_id = Some(oid.clone());
                }
            }
            if output_preview.is_some() {
                step.output_preview = output_preview;
            }
            changed = true;
        }
    }
    if changed {
        st.bump_chat_rev();
        publish_chat_state(&mut st);
    }
}

/// How often a cancellable wait re-checks the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(20);
/// Fallback re-check while held at a gate, in case a wake-up is missed.
const GATE_POLL: Duration = Duration::from_millis(50);
/// Longest a released call waits for control to record its `run_gate` event.
pub(crate) const GATE_ACK_TIMEOUT: Duration = Duration::from_millis(1500);

/// Background rebuild started after a safe promote (live proof already done).
struct SpeculativeRebuild {
    args: Value,
    handle: JoinHandle<Result<Value>>,
}

impl Drop for SpeculativeRebuild {
    /// A cancelled turn must not leave a compile running.
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Races `work` against the turn's cancel flag; Stop/Reset drop the in-flight future.
async fn cancellable<T>(cancel: &AtomicBool, work: impl Future<Output = Result<T>>) -> Result<T> {
    let cancelled = async {
        while !cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(CANCEL_POLL).await;
        }
    };
    tokio::select! {
        out = work => out,
        () = cancelled => Err(anyhow!("cancelled")),
    }
}

/// How often a "Needs you" pause looks at its terminal session.
const NEEDS_YOU_POLL: Duration = Duration::from_millis(250);

/// #293: a terminal command waits on a prompt only a person may answer. Holds the turn at
/// a "Needs you" pause until they answer it in the Terminal tab (or the command exits, or
/// they release the pause), then adds what the command did next to `result` as
/// `after_answer`.
async fn await_human_answer(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    tool: &str,
    result: &mut Value,
) -> Result<()> {
    let Some(reason) = result.get("needs_human").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(id) = result.get("session_id").and_then(Value::as_str) else {
        return Ok(());
    };
    let (session, notify) = {
        let mut st = state.lock().await;
        let Ok(root) = workspace_fs::require_project_root(st.project.as_ref()) else {
            return Ok(());
        };
        let Some(session) = st.terminal_sessions.get(&root, id) else {
            return Ok(());
        };
        if session.exit_status().is_some() {
            return Ok(());
        }
        st.gate_ack = None;
        let held = json!({
            "session_id": id,
            "prompt": result.get("prompt").cloned().unwrap_or(Value::Null),
            "needs_human": reason,
        });
        let pause_id = st.run.enter_pause(
            crate::run_control::PauseReason::NeedsYou,
            Boundary::Post,
            Some(tool),
            Some(&held),
        );
        tracing::info!(%pause_id, session = %id, %reason, "run paused: a terminal prompt needs a person");
        publish_run(&mut st, None);
        (session, Arc::clone(&st.run_notify))
    };
    let since = session.next_seq();
    let inputs = session.inputs();
    // How the pause ended; `resumed` when run control released it.
    let mut ended_by = "resumed";
    loop {
        let released = notify.notified();
        {
            let mut st = state.lock().await;
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("cancelled"));
            }
            // Released from run control: the agent sees the session as it stands.
            if st.run.pause.is_none() {
                break;
            }
            let decision = needs_you_decision(session.inputs() > inputs, session.exit_status());
            if let Some(decision) = decision {
                ended_by = decision;
                let gate = st.run.release_needs_you(decision);
                publish_run(&mut st, gate);
                break;
            }
        }
        tokio::select! {
            () = released => {}
            () = tokio::time::sleep(NEEDS_YOU_POLL) => {}
        }
    }
    let settled = cancellable(cancel, async { Ok(session.settle().await) }).await?;
    result["after_answer"] = match settled {
        crate::terminal_session::Settled::Prompt(prompt) => {
            crate::terminal_session::waiting_json(&session, &prompt, since)
        }
        crate::terminal_session::Settled::Exited(exit) => {
            let (output, truncated) = session.output_since(since);
            json!({
                "ok": exit.code == 0 && !exit.timed_out && !exit.stopped,
                "session_id": session.id,
                "exit_code": exit.code,
                "timed_out": exit.timed_out,
                "stopped": exit.stopped,
                "output": output,
                "output_truncated": truncated,
            })
        }
    };
    result["after_answer"]["ended_by"] = json!(ended_by);
    Ok(())
}

/// How a "Needs you" pause ends: input was sent (`answered`), or the command ended
/// (`timed_out`, `exited`); `None` while it still waits.
fn needs_you_decision(
    answered: bool,
    exit: Option<crate::terminal_session::Exit>,
) -> Option<&'static str> {
    match exit {
        _ if answered => Some("answered"),
        Some(exit) if exit.timed_out => Some("timed_out"),
        Some(_) => Some("exited"),
        None => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GatePass {
    Proceed,
    /// Review approved while paused: do not run this call; the turn ends at its next round.
    Skip,
    /// The person denied this call (#982): it does not run, and the agent gets the note.
    Deny(String),
}

/// The result a denied call gives the agent: the refusal and the person's note.
pub(crate) fn denied_result(tool: &str, note: &str) -> Value {
    json!({
        "ok": false,
        "denied_by_human": true,
        "note": note,
        "tool": tool,
        "error": "denied_by_human",
    })
}

/// Run-control boundary. Holds the turn while paused; a Stop or Reset turns the hold into
/// a cancellation.
async fn gate(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    boundary: Boundary,
    tool: Option<&str>,
    args: Option<&Value>,
) -> Result<GatePass> {
    gate_with(state, cancel, None, boundary, tool, args).await
}

/// Clears a gate's pause when the gate goes without taking its decision (#1001): its
/// worker was cancelled, or the task running it was aborted mid-await. Left on screen,
/// that pause would hold every other gated call behind it.
struct PauseGuard {
    state: Arc<Mutex<HostState>>,
    pause_id: u64,
    armed: bool,
}

impl PauseGuard {
    fn clear(st: &mut HostState, pause_id: u64) {
        let gate = st.run.abandon_pause(pause_id);
        if gate.is_some() {
            tracing::info!(%pause_id, "held call abandoned; its pause is cleared");
            publish_run(st, gate);
        }
        st.run_notify.notify_waiters();
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pause_id = self.pause_id;
        if let Ok(mut st) = self.state.try_lock() {
            Self::clear(&mut st, pause_id);
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            rt.spawn(async move { Self::clear(&mut *state.lock().await, pause_id) });
        }
    }
}

/// [`gate`], also given up when `also` (a worker's own cancel flag) is set.
async fn gate_with(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    also: Option<&AtomicBool>,
    boundary: Boundary,
    tool: Option<&str>,
    args: Option<&Value>,
) -> Result<GatePass> {
    // A worker's call (`also` is its cancel flag) spends its Mutation Gate approval here,
    // under the lock it takes its decision in, so an abort between the two can't leave the
    // approval for another call to run on. The main turn spends it in `begin_call`.
    let spend = |st: &mut HostState| {
        if also.is_some() && boundary == Boundary::Pre {
            if let Some(tool) = tool {
                let mode = st.run_mode();
                st.run.note_execute(mode, tool);
            }
        }
    };
    let cancelled =
        || cancel.load(Ordering::SeqCst) || also.is_some_and(|c| c.load(Ordering::SeqCst));
    let (notify, pause_id, preview_ctx) = loop {
        let notify = Arc::clone(&state.lock().await.run_notify);
        let released = notify.notified();
        let mut st = state.lock().await;
        if cancelled() {
            return Err(anyhow!("cancelled"));
        }
        if boundary == Boundary::Pre && st.run.ending {
            return Ok(GatePass::Skip);
        }
        // One held call at a time (#1001): a second gate (another worker's call) waits
        // until the person has decided the one on screen, and only then shows its own, so
        // a decision always lands on the call it was made for.
        if st.run.pause.is_some() {
            drop(st);
            let _ = tokio::time::timeout(GATE_POLL, released).await;
            continue;
        }
        let mode = st.run_mode();
        let Some(reason) = st.run.decide(mode, boundary, tool) else {
            spend(&mut st);
            return Ok(GatePass::Proceed);
        };
        st.gate_ack = None;
        let pause_id = st.run.enter_pause(reason, boundary, tool, args);
        tracing::info!(
            %pause_id,
            reason = reason.as_str(),
            boundary = boundary.as_str(),
            tool = tool.unwrap_or("-"),
            "run paused"
        );
        let preview_ctx = if boundary == Boundary::Pre
            && reason == crate::run_control::PauseReason::MutationGate
            && tool == Some("write_memory")
        {
            Some((
                st.surface_url.clone(),
                st.debugger.pid,
                args.cloned().unwrap_or(Value::Null),
            ))
        } else {
            None
        };
        if preview_ctx.is_none() {
            publish_run(&mut st, None);
        }
        break (Arc::clone(&st.run_notify), pause_id, preview_ctx);
    };
    // From here until it takes its decision, this gate owns the pause on screen.
    let mut guard = PauseGuard {
        state: Arc::clone(state),
        pause_id,
        armed: true,
    };
    if let Some((surface_url, pid, write_args)) = preview_ctx {
        // Fault-safe lock-free preview outside HostState lock.
        let preview = cancellable(cancel, async {
            Ok(review_client::fetch_memory_preview(&surface_url, pid, &write_args).await)
        })
        .await?;
        let mut st = state.lock().await;
        if cancelled() {
            return Err(anyhow!("cancelled"));
        }
        st.run.set_pause_memory_preview(pause_id, preview);
        publish_run(&mut st, None);
    }
    loop {
        let released = notify.notified();
        let (pass, ack) = {
            let mut st = state.lock().await;
            if cancelled() {
                return Err(anyhow!("cancelled"));
            }
            // This gate's own pause decides it, never another's (#1001).
            let outcome = st.run.released.remove(&pause_id);
            if outcome.is_none() && st.run.pause.as_ref().is_some_and(|p| p.id == pause_id) {
                (None, None)
            } else {
                let denied = match outcome {
                    Some(crate::run_control::Released::Deny(note)) if boundary == Boundary::Pre => {
                        Some(note)
                    }
                    _ => None,
                };
                let pass = if let Some(note) = denied {
                    GatePass::Deny(note)
                } else if boundary == Boundary::Pre && st.run.ending {
                    GatePass::Skip
                } else {
                    GatePass::Proceed
                };
                guard.armed = false;
                if pass == GatePass::Proceed {
                    spend(&mut st);
                }
                (Some(pass), st.gate_ack.take())
            }
        };
        if let Some(pass) = pass {
            if let Some(ack) = ack {
                // Bounded: an offline or wedged control must not hold the turn.
                let _ = tokio::time::timeout(GATE_ACK_TIMEOUT, ack).await;
            }
            return Ok(pass);
        }
        let _ = tokio::time::timeout(GATE_POLL, released).await;
    }
}

/// Shows what the turn waits on. `None` falls back to stepping / fast_forward / nothing.
async fn set_substate(state: &Arc<Mutex<HostState>>, sub: Option<Substate>) {
    let mut st = state.lock().await;
    if !matches!(st.run.state, RunState::Running | RunState::Pausing) {
        return;
    }
    let next = sub.or_else(|| st.run.resting_substate());
    if st.run.substate != next {
        st.run.substate = next;
        publish_run(&mut st, None);
    }
}

async fn model_round(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
    assistant_msg_id: Option<u64>,
    round: u32,
) -> Result<CompletionOutcome> {
    model_round_with(
        state,
        cancel,
        cfg,
        messages,
        tools,
        assistant_msg_id,
        round,
        false,
    )
    .await
}

/// A model round that must answer in text: `tools` are still sent (they are part of the
/// cached prompt prefix and tell the model what its transcript's tool calls were), but with
/// `tool_choice: "none"`. Leaving the tools out is not enough: with a transcript full of
/// tool calls, some models (Gemini) answer with another tool call and no text anyway.
async fn model_round_text_only(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
    assistant_msg_id: Option<u64>,
    round: u32,
) -> Result<CompletionOutcome> {
    model_round_with(
        state,
        cancel,
        cfg,
        messages,
        tools,
        assistant_msg_id,
        round,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn model_round_with(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
    assistant_msg_id: Option<u64>,
    round: u32,
    text_only: bool,
) -> Result<CompletionOutcome> {
    set_substate(state, Some(Substate::WaitingModel)).await;
    let t0 = std::time::Instant::now();
    let out = if text_only {
        cancellable(
            cancel,
            provider::chat_completions_text_only(cfg, messages, tools),
        )
        .await
    } else {
        cancellable(cancel, provider::chat_completions(cfg, messages, tools)).await
    };
    let round_ms = t0.elapsed().as_millis() as u64;
    set_substate(state, None).await;
    if let Ok(ref outcome) = out {
        let usage = outcome.usage.as_ref();
        tracing::info!(
            round,
            model = %cfg.model,
            tools = tools.len(),
            text_only,
            finish_reason = %outcome.finish_reason,
            content_len = outcome.message.content.as_deref().map_or(0, str::len),
            tool_calls = provider::extract_tool_calls(&outcome.message).len(),
            prompt_tokens = ?usage.map(|u| u.prompt_tokens),
            completion_tokens = ?usage.map(|u| u.completion_tokens),
            reasoning_tokens = ?usage.and_then(|u| u.reasoning_tokens),
            cached_tokens = ?usage.and_then(|u| u.cached_tokens),
            total_tokens = ?usage.map(|u| u.total_tokens),
            round_ms,
            "model round outcome"
        );
        let mut st = state.lock().await;
        if let Some(n) = usage.map(|u| u.prompt_tokens).filter(|n| *n > 0) {
            st.last_prompt_tokens = Some(n);
        }
        // The prompt-cache anchor a chat summary reuses: this round's model, system message
        // and tools.
        if let Some(system) = messages
            .first()
            .filter(|m| m.role == "system")
            .and_then(|m| m.content.clone())
        {
            let tokens = usage
                .map(|u| u.prompt_tokens.saturating_add(u.completion_tokens))
                .unwrap_or(0);
            st.last_request = Some(crate::compact::RequestShape {
                model: cfg.model.clone(),
                system,
                tools: tools.to_vec(),
                at: std::time::Instant::now(),
                tokens,
                messages_len: messages.len(),
                completion_tokens: usage.map_or(0, |u| u.completion_tokens),
                cached_tokens: usage.and_then(|u| u.cached_tokens),
                since_chars: 0,
            });
        }
        drop(st);
        record_round_outcome(state, assistant_msg_id, round, outcome, round_ms).await;
    }
    out
}

/// Images to send with each user message (vision models only): the newest
/// `MAX_IMAGES_PER_REQUEST` across the thread, keyed by chat message id.
pub(crate) fn thread_images(
    root: Option<&std::path::Path>,
    history: &[ChatMessage],
    vision: bool,
) -> std::collections::HashMap<u64, Vec<provider::ImagePart>> {
    let mut out = std::collections::HashMap::new();
    let Some(root) = root.filter(|_| vision) else {
        return out;
    };
    let mut budget = crate::attachments::MAX_IMAGES_PER_REQUEST;
    for msg in history.iter().rev().filter(|m| m.role == "user") {
        if budget == 0 {
            break;
        }
        let mut parts: Vec<provider::ImagePart> = msg
            .attachments
            .iter()
            .filter(|a| a.is_image())
            .filter_map(|a| crate::attachments::image_part(root, a))
            .collect();
        parts.truncate(budget);
        budget -= parts.len();
        if !parts.is_empty() {
            out.insert(msg.id, parts);
        }
    }
    out
}

/// Assistant chat text the host wrote itself (turn placeholders and tool-count fallbacks).
/// Replaying it would show the model past "answers" that never came from a model.
/// A real `Turn failed` line is kept only when the turn status is `error`.
fn is_host_synthesized_reply(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("Running stub")
        || t.starts_with("Running model")
        || t.starts_with("Turn complete")
        || t.starts_with("Stub turn complete")
        || t == crate::STEER_SEGMENT_TEXT
        || t.strip_prefix("Completed ")
            .and_then(|rest| rest.strip_suffix(" tool call(s)."))
            .is_some_and(|n| n.parse::<u64>().is_ok())
}

/// The system message: the playbook for this project. Nothing in it changes from turn to
/// turn (the multi-agent Coordinator section is appended by the caller when on), so it is
/// the start of the provider's cached prompt prefix.
pub(crate) fn stable_system_prompt(
    workspace_path: Option<&str>,
    project_name: Option<&str>,
    toolchain: Option<&str>,
) -> String {
    provider::system_prompt(workspace_path, project_name, toolchain)
}

/// Header of the per-turn host context message.
pub(crate) const TURN_CONTEXT_HEADER: &str = "[Host context for this turn: workspace state, Facts, file index and constraints. Refreshed by the host every turn; not written by the user.]";

/// The per-turn host context as a user-role message placed after the replayed history and
/// before the newest user message, so a change in it never invalidates the cached history.
pub(crate) fn turn_context_message(context: &str) -> Option<ChatMsg> {
    let body = context.trim();
    (!body.is_empty()).then(|| {
        ChatMsg::user(format!(
            "{TURN_CONTEXT_HEADER}

{body}"
        ))
    })
}

/// Index of this turn's own user message: the last user message in `history`.
fn current_user_index(history: &[ChatMessage]) -> Option<usize> {
    history.iter().rposition(|m| m.role == "user")
}

/// Prior chat turns for the next model request: tool calls and tool results, not only
/// the assistant's final sentence. Host tool-count lines are omitted. `Turn failed`
/// is included only when that turn's status is `error`.
pub(crate) fn replay_prior_turns(
    messages: &mut Vec<ChatMsg>,
    prior: &[ChatMessage],
    images: &std::collections::HashMap<u64, Vec<provider::ImagePart>>,
) {
    for msg in prior {
        if msg.is_summary() {
            messages.push(crate::compact::summary_message(&msg.text));
            continue;
        }
        if msg.role == "user" {
            let imgs = images.get(&msg.id).cloned().unwrap_or_default();
            messages.push(ChatMsg::user_with_images(
                msg.model_text().to_string(),
                imgs,
            ));
            continue;
        }
        if msg.role != "assistant" {
            continue;
        }
        let steps: Vec<&ChatToolStep> = msg
            .tool_steps
            .iter()
            .filter(|s| !s.name.is_empty() && s.status != "running" && s.status != "gated")
            .collect();
        if !steps.is_empty() {
            let calls: Vec<Value> = steps
                .iter()
                .enumerate()
                .map(|(i, step)| {
                    let id = if step.id.is_empty() {
                        format!("replay_{i}_{}", step.name)
                    } else {
                        step.id.clone()
                    };
                    let arguments = step
                        .args_preview
                        .as_deref()
                        .filter(|raw| serde_json::from_str::<Value>(raw).is_ok())
                        .unwrap_or("{}");
                    let mut call = json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": step.name,
                            "arguments": arguments,
                        }
                    });
                    if let Some(extra) = &step.extra_content {
                        call["extra_content"] = extra.clone();
                    }
                    call
                })
                .collect();
            messages.push(ChatMsg {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(Value::Array(calls)),
                tool_call_id: None,
                name: None,
                images: Vec::new(),
            });
            for (i, step) in steps.iter().enumerate() {
                let id = if step.id.is_empty() {
                    format!("replay_{i}_{}", step.name)
                } else {
                    step.id.clone()
                };
                let body = step.output_preview.clone().unwrap_or_else(|| {
                    json!({ "ok": step.status == "ok", "tool": step.name }).to_string()
                });
                messages.push(ChatMsg::tool_result(id, body));
            }
        }
        let text = msg.model_text().trim();
        if text.is_empty() {
            continue;
        }
        let failed = msg.status.as_deref() == Some("error") && text.starts_with("Turn failed");
        if failed {
            messages.push(ChatMsg::assistant_text(text.to_string()));
            continue;
        }
        if text.starts_with("Turn failed") || is_host_synthesized_reply(text) {
            continue;
        }
        messages.push(ChatMsg::assistant_text(text.to_string()));
    }
}

fn is_blank_reply(content: Option<&str>) -> bool {
    content.is_none_or(|c| c.trim().is_empty())
}

/// Runaway guard on model rounds in one user turn, including a tool-less closer. A turn
/// normally ends when the model answers; the stall detector ends one that keeps repeating
/// itself long before this. Mid-turn compaction keeps the history before the turn small.
pub(crate) const MAX_TURN_MODEL_ROUNDS: u32 = 200;
/// When this many rounds are left in the turn, the model is told to start wrapping up.
const TURN_WRAP_UP_ROUNDS: u32 = 4;
/// The closing round once the turn's tools are withdrawn.
const STRIP_FINAL_PROMPT: &str = "The tool budget for this turn is spent and tools are now disabled. \
     Write your final reply in plain text: what you established (with evidence and exact file:line citations), \
     what is still unverified, and the concrete next steps. Do not call tools and do not claim work no tool result shows.";
const STRIP_FINAL_RETRY: &str =
    "Your last reply had no text. Tools are disabled: answer in plain text only, now.";

/// A note for the model when the turn's round budget is nearly spent, sent once.
fn turn_wrap_up_note(model_rounds: u32) -> Option<String> {
    let left = MAX_TURN_MODEL_ROUNDS.checked_sub(model_rounds)?;
    (left == TURN_WRAP_UP_ROUNDS).then(|| {
        format!(
            "Round budget: {left} model rounds are left in this turn. Finish the most important remaining \
             step, then reply in text with your findings and evidence; anything unfinished goes under next steps."
        )
    })
}
/// Tool bursts started after an idle closer. The next reply is a real final.
const MAX_CONTINUATIONS: u32 = 4;
const CONTINUE_NUDGE: &str =
    "Continue this same turn. Call tools to investigate, fix, or verify. Do not stop after a plan.";
const PROJECT_STOP_TEXT: &str = "Project proposed; stopping for review.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloserDecision {
    /// Tools come back for another burst on this same turn.
    Resume,
    /// Cap hit while tools were still offered. One real final with tools removed.
    StripFinal,
    /// Keep this text and stop.
    Accept,
}

/// Another tool burst, or a hard stop. `tools_removed` is the budget closer.
fn closer_decision(
    text: &str,
    continuations: u32,
    model_rounds: u32,
    tools_removed: bool,
    project_ok: bool,
) -> CloserDecision {
    if project_ok || !closer_asks_for_tools(text) {
        return CloserDecision::Accept;
    }
    if continuations < MAX_CONTINUATIONS && model_rounds < MAX_TURN_MODEL_ROUNDS {
        CloserDecision::Resume
    } else if tools_removed {
        CloserDecision::Accept
    } else {
        CloserDecision::StripFinal
    }
}

fn arm_continuation(messages: &mut Vec<ChatMsg>, final_text: &mut String, continuations: &mut u32) {
    *continuations = continuations.saturating_add(1);
    tracing::info!(
        continuations,
        "continuing chat turn with another tool burst"
    );
    let text = std::mem::take(final_text);
    if !text.trim().is_empty() {
        messages.push(ChatMsg::assistant_text(text));
    }
    messages.push(ChatMsg::user(CONTINUE_NUDGE.to_string()));
}

/// Times one turn is sent back to back up the claims in its closing reply.
const MAX_CLAIM_CHECKS: u32 = 2;

fn is_negation_word(word: &str) -> bool {
    matches!(
        word,
        "not"
            | "no"
            | "nothing"
            | "never"
            | "none"
            | "haven"
            | "hasn"
            | "didn"
            | "don"
            | "wasn"
            | "weren"
            | "won"
            | "cannot"
            | "couldn"
            | "without"
            | "yet"
    )
}

/// The reply says the work was projected (proposed) for human review.
fn claims_projection(text: &str) -> bool {
    closer_sentences(text).iter().any(|s| {
        let has = |w: &str| s.iter().any(|x| x == w);
        let claim = has("projected")
            || ((has("proposed") || has("submitted")) && (has("review") || has("revision")));
        claim && !s.iter().any(|w| is_negation_word(w))
    })
}

/// A backticked token that reads as a workspace-relative path (`dir/`, `a/b.c`, `x.py`).
fn path_like(token: &str) -> bool {
    if token.is_empty()
        || token.len() > 200
        || token.starts_with(['/', '-', '~', '.'])
        || token.contains("..")
        || !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
    {
        return false;
    }
    if token.contains('/') {
        return true;
    }
    match token.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty()
                && (1..=4).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphabetic())
        }
        None => false,
    }
}

/// Paths the reply says it created, wrote or added (backticked, in a sentence with such a verb).
fn claimed_new_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let words = closer_words(line);
        let creates = words.iter().any(|w| {
            matches!(
                w.as_str(),
                "created" | "added" | "wrote" | "written" | "saved" | "generated"
            )
        });
        if !creates || words.iter().any(|w| is_negation_word(w)) {
            continue;
        }
        for (i, token) in line.split('`').enumerate() {
            if i % 2 == 1 && path_like(token) && !out.iter().any(|p| p == token) {
                out.push(token.to_string());
            }
        }
    }
    out
}

/// Claims in a closing reply that this turn's tool calls and the workspace do not back:
/// a projection with no accepted `project` call, or created paths that do not exist.
async fn unbacked_claims(
    state: &Arc<Mutex<HostState>>,
    text: &str,
    project_ok: bool,
) -> Vec<String> {
    let mut issues = Vec::new();
    if !project_ok && claims_projection(text) {
        issues.push(
            "it says the work was projected for review, but no `project` call succeeded in this turn"
                .to_string(),
        );
    }
    let paths = claimed_new_paths(text);
    if paths.is_empty() {
        return issues;
    }
    let root = {
        let st = state.lock().await;
        workspace_fs::require_project_root(st.project.as_ref()).ok()
    };
    if let Some(root) = root {
        let missing: Vec<String> = paths
            .into_iter()
            .filter(|p| workspace_fs::path_exists(&root, p) == Some(false))
            .map(|p| format!("`{p}`"))
            .collect();
        if !missing.is_empty() {
            issues.push(format!(
                "it says it created {}, but {} not exist in the workspace",
                missing.join(", "),
                if missing.len() == 1 {
                    "that path does"
                } else {
                    "those paths do"
                }
            ));
        }
    }
    issues
}

fn claim_check_nudge(issues: &[String]) -> String {
    format!(
        "Host check on your reply: {}. Do that work now with tools (write the files, run them, call `project`), \
         or rewrite the reply so it states only what tool results in this conversation show.",
        issues.join("; ")
    )
}

fn claim_check_note(issues: &[String]) -> String {
    format!(
        "\n\n> **Host check:** this reply's claims are not backed by this turn's tool calls or the workspace: {}. \
         Treat them as unverified.",
        issues.join("; ")
    )
}

fn closer_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

fn is_in_progress_intent_word(word: &str) -> bool {
    matches!(
        word,
        "investigate"
            | "investigating"
            | "investigation"
            | "verify"
            | "verifying"
            | "verification"
            | "continue"
            | "continuing"
            | "continuation"
            | "fixing"
            | "checking"
            | "inspecting"
            | "reading"
            | "running"
            | "testing"
            | "patching"
            | "editing"
            | "building"
            | "compiling"
            | "debugging"
            | "tracing"
            | "searching"
            | "looking"
            | "opening"
            | "locating"
            | "launching"
            | "attaching"
            | "stepping"
            | "applying"
            | "updating"
            | "implementing"
            | "modifying"
            | "writing"
            | "examining"
            | "reviewing"
            | "finding"
            | "proceeding"
            | "refactoring"
    )
}

fn is_action_intent_word(word: &str) -> bool {
    is_in_progress_intent_word(word)
        || matches!(
            word,
            "fix"
                | "check"
                | "inspect"
                | "read"
                | "run"
                | "test"
                | "patch"
                | "edit"
                | "build"
                | "compile"
                | "debug"
                | "trace"
                | "search"
                | "grep"
                | "look"
                | "open"
                | "locate"
                | "launch"
                | "attach"
                | "step"
                | "apply"
                | "update"
                | "implement"
                | "modify"
                | "write"
                | "examine"
                | "review"
                | "find"
                | "proceed"
                | "refactor"
                | "rerun"
                | "retest"
        )
}

fn is_fix_cue(word: &str) -> bool {
    matches!(
        word,
        "will"
            | "ll"
            | "let"
            | "lets"
            | "going"
            | "need"
            | "should"
            | "must"
            | "please"
            | "plan"
            | "next"
    )
}

/// The reply still asks to use tools. A finished sentence that only mentions "the fix" does not,
/// and neither does a description that happens to use an intent verb ("text reading ORCHID").
fn closer_asks_for_tools(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let total = closer_words(trimmed).len();
    if total == 0 {
        return false;
    }
    // For longer replies, only inspect the trailing paragraph (or its last sentences) so an
    // earlier narrative in a final summary does not trigger a continuation, while a longer
    // plan that ends with "Next, I'll patch ..." still resumes.
    let tail = if total > 80 {
        trimmed
            .rsplit("\n\n")
            .find(|p| !p.trim().is_empty())
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    let mut sentences: Vec<Vec<String>> = closer_sentences(tail);
    if total > 80 {
        let mut kept = 0;
        let mut cut = sentences.len();
        while cut > 0 && kept < 60 {
            cut -= 1;
            kept += sentences[cut].len();
        }
        sentences.drain(..cut);
    }
    let tail_len: usize = sentences.iter().map(Vec::len).sum();
    if tail_len <= 4 {
        let words: Vec<&String> = sentences.iter().flatten().collect();
        if let Some(fix_at) = words.iter().position(|w| *w == "fix") {
            if fix_at == 0 || (fix_at == 1 && is_fix_cue(words[0])) {
                return true;
            }
        }
    }
    sentences.iter().any(|s| sentence_asks_for_tools(s))
}

/// Sentences of `text` as lowercase words.
fn closer_sentences(text: &str) -> Vec<Vec<String>> {
    text.split(['.', '!', '?', ';', ':', '\n'])
        .map(closer_words)
        .filter(|w| !w.is_empty())
        .collect()
}

/// Words that put an in-progress verb in the speaker's own voice ("I'm reading", "now
/// checking", "still fixing").
fn is_progress_subject(word: &str) -> bool {
    is_fix_cue(word)
        || matches!(
            word,
            "i" | "m"
                | "am"
                | "we"
                | "re"
                | "are"
                | "now"
                | "still"
                | "currently"
                | "be"
                | "start"
                | "starting"
                | "begin"
                | "keep"
                | "then"
                | "first"
        )
}

fn sentence_asks_for_tools(words: &[String]) -> bool {
    let progress = words.iter().enumerate().any(|(i, w)| {
        is_in_progress_intent_word(w)
            && (i == 0
                || words[i.saturating_sub(2)..i]
                    .iter()
                    .any(|p| is_progress_subject(p)))
    });
    progress
        || (words.iter().any(|w| is_action_intent_word(w)) && words.iter().any(|w| is_fix_cue(w)))
}

fn value_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn payload_views(result: &Value) -> Vec<&Value> {
    let mut out = vec![result];
    if let Some(review) = result.get("review") {
        out.push(review);
    }
    if let Some(body) = result.get("structuredContent") {
        out.push(body);
        if let Some(review) = body.get("review") {
            out.push(review);
        }
    }
    out
}

fn positive_revision(v: &Value) -> Option<u64> {
    ["revision", "rev"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_u64))
        .filter(|n| *n > 0)
}

fn is_pass_token(s: &str) -> bool {
    s.eq_ignore_ascii_case("pass") || s.eq_ignore_ascii_case("passed")
}

/// Review gate accepted this `project` call. A stub PASS or a refusal did not.
fn project_accepted(result: &Value) -> bool {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let views = payload_views(result);
    if views
        .iter()
        .any(|v| v.get("error").is_some_and(|e| !e.is_null()))
    {
        return false;
    }
    if views.iter().any(|v| {
        value_str(v, "reason").is_some_and(|r| {
            matches!(
                r,
                "empty_diff" | "empty_evidence" | "failing_tests" | "not_proposed" | "no_session"
            )
        })
    }) {
        return false;
    }
    if views
        .iter()
        .any(|v| v.get("stub").and_then(Value::as_bool) == Some(true))
    {
        return false;
    }
    if views.iter().any(|v| {
        value_str(v, "status").is_some_and(is_pass_token)
            || value_str(v, "verdict").is_some_and(is_pass_token)
    }) {
        return false;
    }
    if views
        .iter()
        .any(|v| v.get("ok").and_then(Value::as_bool) == Some(false))
    {
        return false;
    }
    if views.iter().find_map(|v| positive_revision(v)).is_none() {
        return false;
    }
    !views
        .iter()
        .any(|v| value_str(v, "status").is_some_and(|s| s != "proposed" && s != "accepted"))
}

/// Claimed pass that never ran: stub flag, stub source, or PASS with no exit code.
fn is_stub_pass(result: &Value) -> bool {
    if result.get("stub").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if value_str(result, "source").is_some_and(|s| s.eq_ignore_ascii_case("stub")) {
        return true;
    }
    let token = value_str(result, "verdict").or_else(|| value_str(result, "status"));
    token.is_some_and(is_pass_token) && result.get("exit_code").is_none()
}

/// Explicit review-gate refusal. A bare `{ok:true}` with no revision is not one:
/// older control replies look like that, and the fix loop still treats them as project.
fn project_refused(result: &Value) -> bool {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let views = payload_views(result);
    if views
        .iter()
        .any(|v| v.get("error").is_some_and(|e| !e.is_null()))
    {
        return true;
    }
    if views.iter().any(|v| {
        value_str(v, "reason").is_some_and(|r| {
            matches!(
                r,
                "empty_diff" | "empty_evidence" | "failing_tests" | "not_proposed" | "no_session"
            )
        })
    }) {
        return true;
    }
    if views
        .iter()
        .any(|v| v.get("stub").and_then(Value::as_bool) == Some(true))
    {
        return true;
    }
    if views.iter().any(|v| {
        value_str(v, "status").is_some_and(is_pass_token)
            || value_str(v, "verdict").is_some_and(is_pass_token)
    }) {
        return true;
    }
    views
        .iter()
        .any(|v| v.get("ok").and_then(Value::as_bool) == Some(false))
}

/// Drop a refused `project` so the fix loop cannot close on it.
fn settle_project_tool(name: &str, result: &Value, tools: &mut Vec<String>) {
    if name != "project" || !project_refused(result) {
        return;
    }
    if tools.last().is_some_and(|t| t == "project") {
        tools.pop();
    }
}

#[allow(clippy::too_many_arguments)]
async fn stripped_final(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    turn_tools: &[String],
    assistant_msg_id: Option<u64>,
    model_rounds: u32,
    ops: u64,
) -> Result<String> {
    let summary_cfg = if provider::mechanical_phase(turn_tools) && cfg.uses_distinct_fast_model() {
        cfg.with_mechanical_model()
    } else {
        cfg.clone()
    };
    // The tools of the turn's last request, offered with `tool_choice: "none"`.
    let tools = state
        .lock()
        .await
        .last_request
        .as_ref()
        .map(|r| r.tools.clone())
        .unwrap_or_default();
    let mut msgs = messages.to_vec();
    msgs.push(ChatMsg::user(STRIP_FINAL_PROMPT.to_string()));
    for attempt in 0..2 {
        let outcome = model_round_text_only(
            state,
            cancel,
            &summary_cfg,
            &msgs,
            &tools,
            assistant_msg_id,
            model_rounds,
        )
        .await;
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("cancelled"));
        }
        match outcome {
            Ok(o) => {
                if let Some(text) = o.message.content.as_ref().filter(|c| !c.trim().is_empty()) {
                    return Ok(text.clone());
                }
                tracing::warn!(
                    attempt,
                    finish_reason = %o.finish_reason,
                    tool_calls = provider::extract_tool_calls(&o.message).len(),
                    "summary model call returned no text"
                );
                msgs.push(ChatMsg::user(STRIP_FINAL_RETRY.to_string()));
            }
            Err(e) => {
                tracing::warn!("summary model call failed: {e:#}");
                break;
            }
        }
    }
    Ok(format!("Completed {ops} tool call(s)."))
}

/// Live round meter for the bottom bar.
async fn note_rounds(state: &Arc<Mutex<HostState>>, stats: &TurnStats) {
    let mut st = state.lock().await;
    let r = &mut st.run.rounds;
    if (r.used, r.host_local) != (stats.model_rounds, stats.host_local_mechanical_ops) {
        r.used = stats.model_rounds;
        r.host_local = stats.host_local_mechanical_ops;
        publish_run(&mut st, None);
    }
}

async fn set_pending_calls(state: &Arc<Mutex<HostState>>, n: usize) {
    state.lock().await.run.pending_calls = u32::try_from(n).unwrap_or(u32::MAX);
}

async fn begin_call(state: &Arc<Mutex<HostState>>, name: &str) {
    let mut st = state.lock().await;
    let mode = st.run_mode();
    st.run.note_execute(mode, name);
    st.run.current_tool = Some(name.to_string());
    if matches!(st.run.state, RunState::Running | RunState::Pausing)
        && st.run.substate != Some(Substate::Interrupting)
    {
        st.run.substate = Some(Substate::WaitingTool);
    }
    publish_run(&mut st, None);
}

async fn end_call(state: &Arc<Mutex<HostState>>, name: &str, result: Option<(&Value, bool)>) {
    let mut st = state.lock().await;
    st.run.pending_calls = st.run.pending_calls.saturating_sub(1);
    if result.is_none() {
        return;
    }
    st.run.current_tool = None;
    if name == "project" {
        if let Some((v, true)) = result {
            if project_accepted(v) {
                st.run.proposed = true;
                st.run.proposed_revision = payload_views(v).into_iter().find_map(positive_revision);
            }
        }
    }
    if matches!(st.run.state, RunState::Running | RunState::Pausing) {
        st.run.substate = st.run.resting_substate();
    }
    publish_run(&mut st, None);
}

pub(crate) struct McpClient {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    next_id: u64,
}

impl McpClient {
    async fn connect(addr: &str) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|e| anyhow!("connect control MCP at {addr}: {e}"))?;
        let (r, w) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 0,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&req)? + "\n";
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;

        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).await?;
            if n == 0 {
                return Err(anyhow!("control closed MCP connection"));
            }
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp: Value = serde_json::from_str(trimmed)?;
            if resp.get("id") != Some(&json!(id)) {
                continue;
            }
            if let Some(err) = resp.get("error") {
                return Err(anyhow!("MCP error: {err}"));
            }
            return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.tool_with_meta(name, arguments, None).await
    }

    pub(crate) async fn tool_with_meta(
        &mut self,
        name: &str,
        arguments: Value,
        meta: Option<Value>,
    ) -> Result<Value> {
        let params = match meta {
            Some(m) => json!({ "name": name, "arguments": arguments, "_meta": m }),
            None => json!({ "name": name, "arguments": arguments }),
        };
        self.call("tools/call", params).await
    }
}

pub(crate) async fn mcp_handshake(
    control: &str,
    cancel: &AtomicBool,
) -> Result<(McpClient, Value)> {
    let mut client = McpClient::connect(control).await?;
    if cancel.load(Ordering::SeqCst) {
        return Err(anyhow!("cancelled"));
    }
    client
        .call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "petard-host", "version": "0.1.0" }
            }),
        )
        .await?;
    let tools = client.call("tools/list", json!({})).await?;
    Ok((client, tools))
}

/// Control's `tools/list` over a short-lived MCP session (Facts tool catalog).
pub(crate) async fn list_control_tools(control: &str) -> Result<Value> {
    let cancel = AtomicBool::new(false);
    let (_client, tools) = mcp_handshake(control, &cancel).await?;
    Ok(tools)
}

#[derive(Debug, Default, Clone)]
pub struct TurnStats {
    pub ops: u64,
    pub model_rounds: u32,
    pub tool_loop_iterations: u32,
    pub skipped_redundant_inspects: u32,
    pub hot_path_nudges: u32,
    pub fast_model_rounds: u32,
    pub host_local_mechanical_ops: u32,
    pub context_pack_chars: u32,
    pub build_cache_hits: u32,
    pub build_cache_misses: u32,
    pub last_build_ms: u64,
    pub last_build_cache: Option<String>,
    pub speculative_rebuilds: u32,
    pub speculative_rebuild_joined: u32,
    pub rebuilds_this_turn: u32,
}

fn note_build_result(stats: &mut TurnStats, result: &Value) {
    let cache = result
        .get("cache")
        .and_then(|v| v.as_str())
        .unwrap_or("miss");
    let ms = result.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    stats.last_build_ms = ms;
    stats.last_build_cache = Some(cache.to_string());
    if cache == "hit" {
        stats.build_cache_hits = stats.build_cache_hits.saturating_add(1);
    } else {
        stats.build_cache_misses = stats.build_cache_misses.saturating_add(1);
        stats.rebuilds_this_turn = stats.rebuilds_this_turn.saturating_add(1);
    }
}

fn build_args_equivalent(a: &Value, b: &Value) -> bool {
    let out_a = a.get("output").and_then(|v| v.as_str()).unwrap_or("bugsum");
    let out_b = b.get("output").and_then(|v| v.as_str()).unwrap_or("bugsum");
    if out_a != out_b {
        return false;
    }
    let srcs_a: Vec<&str> = a
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let srcs_b: Vec<&str> = b
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if !srcs_a.is_empty() || !srcs_b.is_empty() {
        return srcs_a == srcs_b;
    }
    let sa = a
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("bugsum.c");
    let sb = b
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("bugsum.c");
    sa == sb
}

pub async fn run_stub_turn(
    control: String,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<HostState>>,
    assistant_msg_id: Option<u64>,
) {
    let started_at = std::time::Instant::now();
    let result = stub_turn_inner(&control, &cancel, &state)
        .await
        .map(|ops| TurnStats {
            ops,
            ..TurnStats::default()
        });
    finish_turn(
        &state,
        &cancel,
        result,
        "stub",
        assistant_msg_id,
        started_at,
    )
    .await;
}

async fn stub_turn_inner(
    control: &str,
    cancel: &AtomicBool,
    state: &Arc<Mutex<HostState>>,
) -> Result<u64> {
    {
        let mut st = state.lock().await;
        st.status = HostStatus::Starting;
        st.last_error = None;
    }

    let (mut client, tools) = mcp_handshake(control, cancel).await?;
    let names: Vec<String> = tools
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    tracing::info!(?names, "mirrored control tools");

    {
        let mut st = state.lock().await;
        st.status = HostStatus::Running;
    }

    let mut ops = 0u64;
    let mut launched = false;
    let result = stub_steps(&mut client, cancel, state, &mut ops, &mut launched).await;
    // #817: the debugger is always reset once `launch` was sent, finally-style: when
    // the review gate refuses `project` (or anything else fails or is cancelled), the
    // turn's last `reset` was skipped and `hello` would stay attached for the next
    // step. The reset runs outside the step gate; the turn still reports the error.
    if let Err(err) = &result {
        if launched {
            tracing::info!(error = %err, "stub turn failed; resetting the debugger");
            begin_call(state, "reset").await;
            let meta = mcp_call_meta(state, &format!("stub-{ops}-cleanup")).await;
            let reset = tokio::time::timeout(
                STUB_CLEANUP_TIMEOUT,
                client.tool_with_meta("reset", json!({}), Some(meta)),
            )
            .await;
            match &reset {
                Ok(Ok(out)) => end_call(state, "reset", Some((out, true))).await,
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "stub turn cleanup reset failed");
                    end_call(state, "reset", None).await;
                }
                Err(_) => {
                    tracing::warn!("stub turn cleanup reset timed out");
                    end_call(state, "reset", None).await;
                }
            }
        }
    }
    result.map(|()| ops)
}

/// How long the stub turn's cleanup `reset` (#817) may take.
const STUB_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn stub_steps(
    client: &mut McpClient,
    cancel: &AtomicBool,
    state: &Arc<Mutex<HostState>>,
    ops: &mut u64,
    launched: &mut bool,
) -> Result<()> {
    let steps: Vec<(&str, Value)> = vec![
        ("reset", json!({})),
        (
            "launch",
            json!({ "binary": "/usr/local/bin/hello", "args": [], "env": {} }),
        ),
        ("get_regs", json!({})),
        ("project", json!({})),
        ("reset", json!({})),
    ];
    let last = steps.len() - 1;
    for (i, (name, args)) in steps.into_iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("cancelled"));
        }
        if gate(state, cancel, Boundary::Pre, Some(name), Some(&args)).await? != GatePass::Proceed {
            continue;
        }
        tracing::info!(tool = name, "host tool call");
        begin_call(state, name).await;
        if name == "launch" {
            *launched = true;
        }
        let meta = mcp_call_meta(state, &format!("stub-{ops}")).await;
        let out = client.tool_with_meta(name, args, Some(meta)).await?;
        end_call(state, name, Some((&out, true))).await;
        if i == last {
            // The final reset ran: nothing is left attached.
            *launched = false;
        }
        gate(state, cancel, Boundary::Post, Some(name), None).await?;
        *ops += 1;
        {
            let mut st = state.lock().await;
            st.ops_started = st.ops_started.saturating_add(1);
        }
    }
    Ok(())
}

pub async fn run_model_turn(
    control: String,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<HostState>>,
    cfg: ModelConfig,
    user_text: String,
    assistant_msg_id: Option<u64>,
) {
    let started_at = std::time::Instant::now();
    let result = model_turn_inner(
        &control,
        &cancel,
        &state,
        &cfg,
        &user_text,
        assistant_msg_id,
    )
    .await;
    finish_turn(
        &state,
        &cancel,
        result,
        "model",
        assistant_msg_id,
        started_at,
    )
    .await;
}

#[derive(Debug, Default)]
struct InspectFreshness {
    live: bool,
    last_launch_binary: Option<String>,
    inspect_done: bool,
}

/// What a turn's request is built from, read under one lock. `GET /context` reads the same,
/// so its breakdown cannot drift from what a turn sends (#266).
pub(crate) struct TurnInputs {
    pub workspace_path: Option<String>,
    pub project_name: Option<String>,
    pub toolchain: Option<String>,
    /// The thread a turn replays: user and assistant messages and summaries.
    pub history: Vec<ChatMessage>,
    pub pack: String,
    pub indexed: Vec<(String, crate::context_index::Kind)>,
}

pub(crate) fn turn_inputs(st: &HostState) -> TurnInputs {
    let path = st.project.as_ref().map(|p| p.workspace_path.clone());
    let name = st.project.as_ref().map(|p| p.name.clone());
    let id = st.project.as_ref().map(|p| p.id.clone());
    let tc = st.project.as_ref().map(|p| p.toolchain.clone());
    let hist: Vec<ChatMessage> = st
        .chat
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant" || m.is_summary())
        .cloned()
        .collect();
    let root = st
        .project
        .as_ref()
        .map(|p| std::path::PathBuf::from(&p.workspace_path));
    let tree = root
        .as_ref()
        .and_then(|r| workspace_fs::list_dir(r, ".").ok())
        .and_then(|v| {
            let entries = v.get("entries")?.as_array()?;
            let mut pairs: Vec<(String, bool)> = Vec::new();
            for e in entries {
                let name = e.get("name")?.as_str()?.to_string();
                let is_dir = e.get("is_dir").and_then(|x| x.as_bool()).unwrap_or(false);
                pairs.push((name, is_dir));
            }
            Some(pairs)
        })
        .unwrap_or_default();
    let task_excerpt = root.as_ref().and_then(|r| {
        workspace_fs::read_file(r, "TASK.md")
            .ok()
            .and_then(|v| v.get("content")?.as_str().map(str::to_string))
    });
    // Prefer first TU from last successful build; else common entry files.
    let primary_rel: Option<String> = st
        .last_build_args
        .as_ref()
        .and_then(|a| {
            a.get("sources")
                .and_then(|s| s.as_array())
                .and_then(|arr| arr.first())
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| a.get("source").and_then(|v| v.as_str()).map(str::to_string))
        })
        .or_else(|| {
            for cand in ["kernel.c", "heisen.c", "sticky8.c", "bugsum.c", "main.c"] {
                if let Some(r) = root.as_ref() {
                    if workspace_fs::read_file(r, cand).is_ok() {
                        return Some(cand.to_string());
                    }
                }
            }
            None
        });
    let primary_source_excerpt = primary_rel.as_ref().and_then(|rel| {
        let r = root.as_ref()?;
        workspace_fs::read_file(r, rel)
            .ok()
            .and_then(|v| v.get("content")?.as_str().map(str::to_string))
    });
    let indexed = st.context_index.prompt_entries();
    let pack_input = provider::ContextPackInput {
        project_id: id,
        project_name: name.clone(),
        toolchain: tc.clone(),
        workspace_path: path.clone(),
        tree,
        task_excerpt,
        primary_source_path: primary_rel,
        primary_source_excerpt,
        debugger: provider::DebuggerBrief {
            attached: st.debugger.attached,
            pid: st.debugger.pid,
            stop: st.debugger.stop.clone(),
            binary: st.debugger.binary.clone(),
        },
        recent_ops: st
            .recent_ops
            .iter()
            .map(|o| provider::BoardOpBrief {
                tool: o.tool.clone(),
                ok: o.ok,
                duration_ms: o.duration_ms,
            })
            .collect(),
    };
    let pack = provider::build_context_pack(&pack_input);
    TurnInputs {
        workspace_path: path,
        project_name: name,
        toolchain: tc,
        history: hist,
        pack,
        indexed,
    }
}

async fn model_turn_inner(
    control: &str,
    cancel: &AtomicBool,
    state: &Arc<Mutex<HostState>>,
    cfg: &ModelConfig,
    user_text: &str,
    assistant_msg_id: Option<u64>,
) -> Result<TurnStats> {
    let mut lane = {
        let mut st = state.lock().await;
        st.status = HostStatus::Starting;
        st.last_error = None;
        crate::fast_lane::Lane::start(std::mem::take(&mut st.next_fast_lane))
    };

    // Summarize older history first when this request would pass the auto-summarize limit.
    let mut auto_guard = crate::compact::TurnGuard::default();
    crate::compact::auto_before_turn(state, user_text, &mut auto_guard).await;

    let (mut client, tools_raw) = mcp_handshake(control, cancel).await?;
    crate::facts::remember_mcp_tools(state, &tools_raw).await;
    let mut openai_tools = provider::mcp_tools_to_openai(&tools_raw);
    openai_tools.extend(provider::host_local_tool_schemas());
    // Tools of the project's MCP servers a person started (#165).
    openai_tools.extend(state.lock().await.mcp_ext.openai_tools());

    let TurnInputs {
        workspace_path,
        project_name,
        toolchain,
        history,
        pack,
        indexed,
    } = turn_inputs(&*state.lock().await);
    let pack_chars = pack.len() as u32;

    {
        let mut st = state.lock().await;
        st.status = HostStatus::Running;
        st.last_context_pack_chars = pack_chars;
    }

    let index_section = workspace_path
        .as_deref()
        .map(|p| crate::context_index::render_prompt(std::path::Path::new(p), &indexed))
        .unwrap_or_default();

    let mut messages: Vec<ChatMsg> = Vec::new();
    // Message 0 holds only what stays the same from turn to turn (the playbook and, with
    // multi-agent on, the Coordinator section), so the provider's prefix cache covers it and
    // the replayed history behind it. What changes every turn (context pack, Facts, index,
    // constraints) goes in `turn_context`, sent right before the newest user message.
    let mut sys = stable_system_prompt(
        workspace_path.as_deref(),
        project_name.as_deref(),
        toolchain.as_deref(),
    );
    let mut turn_context = String::new();
    if !pack.is_empty() {
        turn_context.push_str(&pack);
    }
    let (mut turn_facts, facts_section) = crate::facts::turn_start(state).await;
    turn_context.push_str(&facts_section);
    turn_context.push_str(&crate::facts::tools::detached_note(
        turn_facts.detached_tools(),
    ));
    if !index_section.is_empty() {
        turn_context.push_str(&index_section);
    }
    let (surface, host_token, turn_id_for_lease, coord_meta_id) = {
        let st = state.lock().await;
        let coord_id = st.session_id.clone();
        if let Ok(mut reg) = st.multiagent.lock() {
            reg.reset_for_turn(&coord_id);
        }
        (
            st.surface_url.clone(),
            st.host_token.clone(),
            st.run.turn_id.clone(),
            coord_id,
        )
    };
    let is_scripted_cfg = cfg.kind == provider::ProviderKind::Scripted;
    let multiagent_on = !is_scripted_cfg && crate::multiagent::multiagent_enabled();
    if multiagent_on {
        sys.push_str(crate::multiagent::COORDINATOR_PROMPT_SECTION);
        crate::multiagent::sync_control_lease(
            &surface,
            host_token.as_deref(),
            json!({
                "action": "acquire",
                "holder_agent_id": coord_meta_id,
                "turn_id": turn_id_for_lease,
            }),
        )
        .await;
    }
    let mut worker_handles: std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    > = std::collections::HashMap::new();
    // Stops a turn that keeps making calls it already made (see `StallDetector`).
    let mut turn_stall = crate::multiagent::StallDetector::default();
    let mut turn_stalled = false;
    let mut pending_stall_note: Option<String> = None;
    let workspace_hint_for_workers = workspace_path.clone().unwrap_or_else(|| ".".to_string());
    let mut constraints_prompt = String::new();
    let mut seen_constraints = match review_client::fetch_constraints(&surface).await {
        Ok(set) => {
            let section = provider::constraints_section(&set);
            constraints_prompt = section.clone();
            turn_context.push_str(&section);
            Some(set)
        }
        Err(e) => {
            tracing::debug!("constraints unavailable at turn start: {e:#}");
            None
        }
    };
    messages.push(ChatMsg::system(sys));
    let mut images = thread_images(
        workspace_path.as_deref().map(std::path::Path::new),
        &history,
        cfg.supports_vision(),
    );
    // History ends with this turn's user message and the running placeholder. Both are
    // left out of the replay: `user_text` below is that message (sending its history copy
    // too would send it twice), with its images.
    let prior = current_user_index(&history);
    let current_images = prior
        .and_then(|i| images.remove(&history[i].id))
        .unwrap_or_default();
    let prior = prior.unwrap_or(history.len().saturating_sub(1));
    replay_prior_turns(&mut messages, &history[..prior], &images);
    // Where this turn's own messages start (after the replayed history).
    let mut turn_start = messages.len();
    if let Some(ctx) = turn_context_message(&turn_context) {
        messages.push(ctx);
    }
    messages.push(ChatMsg::user_with_images(
        user_text.to_string(),
        current_images,
    ));

    let mut stats = TurnStats {
        context_pack_chars: pack_chars,
        ..TurnStats::default()
    };
    let mut final_text = String::new();
    let mut turn_tools: Vec<String> = Vec::new();
    let mut close_loop_nudges: u32 = 0;
    let mut empty_replies: u32 = 0;
    let mut saw_workspace_write = false;
    let mut run_binary_ok_after_write: Option<bool> = None;
    let mut inspect = InspectFreshness::default();
    let mut hot_path_fired = false;
    let mut last_build_args: Option<Value> = {
        let mut st = state.lock().await;
        st.rebuilds_this_turn = 0;
        st.turn_sweep_evidence.clear();
        st.turn_resolution = None;
        st.last_build_args.clone()
    };
    let mut last_run_binary_path: Option<String> = {
        let st = state.lock().await;
        st.last_run_binary_path.clone()
    };
    let mut last_run_binary_args: Option<Value> = {
        let st = state.lock().await;
        st.last_run_binary_args.clone()
    };
    let mut speculative: Option<SpeculativeRebuild> = None;
    let hard_break = state.lock().await.run.hard_break_on_fix_loop_close;

    // Helper: record host-local verify signal after each tool result.
    let note_tool_result = |name: &str,
                            args: &Value,
                            result: &Value,
                            saw_ww: &mut bool,
                            rb_ok: &mut Option<bool>,
                            inspect: &mut InspectFreshness,
                            last_build: &mut Option<Value>,
                            last_bin: &mut Option<String>| {
        if provider::is_workspace_write_tool(name) {
            *saw_ww = true;
            // New promote invalidates prior verify.
            *rb_ok = None;
        } else if name == "exec_build" {
            let ok = result.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            if ok {
                *last_build = Some(args.clone());
                if let Some(out) = args
                    .get("output")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    *last_bin = Some(out.to_string());
                } else if let Some(bin) = result.get("binary").and_then(|v| v.as_str()) {
                    *last_bin = Some(bin.to_string());
                }
            }
        } else if name == "run_binary" {
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                *last_bin = Some(path.to_string());
            }
            let ok = result.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            if *saw_ww && !ok {
                inspect.inspect_done = false;
            }
        } else if name == "launch" || name == "attach" {
            let ok = result.get("error").is_none()
                && result.get("skipped").and_then(|x| x.as_bool()) != Some(true);
            if ok {
                inspect.live = true;
                inspect.inspect_done = false;
            }
        } else if matches!(
            name,
            "get_regs" | "maps" | "read_memory" | "runtime_info" | "backtrace"
        ) {
            if result.get("skipped").and_then(|x| x.as_bool()) != Some(true) {
                inspect.inspect_done = true;
            }
        } else if matches!(
            name,
            "write_memory"
                | "continue"
                | "step"
                | "step_over"
                | "step_out"
                | "run_to"
                | "set_regs"
                | "force_return"
                | "reset"
                | "detach"
        ) {
            if name == "reset" || name == "detach" {
                inspect.live = false;
                inspect.last_launch_binary = None;
            }
            inspect.inspect_done = false;
        }
    };

    // One burst is `max_rounds`. A burst that ends still inside tool calls starts
    // another, until the closer is done, the user stops, a project is accepted,
    // or the hard cap (MAX_TURN_MODEL_ROUNDS rounds / 4 continuations).
    let is_scripted = cfg.kind == provider::ProviderKind::Scripted;
    let mut round: u32;
    let mut rounds_since_wm: u32 = 0;
    let mut saw_write_memory = false;
    let mut loop_closed = false;
    let mut continuations: u32 = 0;
    let mut claim_checks: u32 = 0;
    let mut project_ok = false;
    let mut tools_removed = false;
    let mut force_strip = false;
    let max_total = cfg.max_rounds;
    'bursts: loop {
        round = 0;
        let burst_start_rounds = stats.model_rounds;
        while round < max_total && (!turn_stalled && stats.model_rounds < MAX_TURN_MODEL_ROUNDS) {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("cancelled"));
            }
            if let Some(rev) = take_review_approval(state).await {
                final_text = approved_text(rev);
                loop_closed = true;
                break;
            }
            if loop_closed
                || (!is_scripted
                    && hard_break
                    && provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write))
            {
                loop_closed = true;
                if final_text.is_empty() {
                    final_text = "Host closed the fix loop (promote verified + project).".into();
                }
                break;
            }
            if round >= cfg.max_rounds {
                break;
            }
            // P4: after live proof, cap further LLM rounds and let the host finish the
            // promote itself. The cap only applies when there is a host-local step to run;
            // without one (the agent builds and tests with `terminal`), stopping here would
            // leave the turn with nothing to do, so the model keeps driving.
            let post_proof_action = (!is_scripted
                && saw_write_memory
                && rounds_since_wm >= provider::POST_PROOF_MODEL_ROUND_CAP)
                .then(|| {
                    provider::host_local_mechanical_action(
                        &turn_tools,
                        run_binary_ok_after_write,
                        last_build_args.is_some(),
                        last_run_binary_path.is_some(),
                    )
                })
                .flatten();
            if let Some(action) = post_proof_action {
                {
                    let n = run_host_local_mechanical(
                        control,
                        state,
                        cancel,
                        Some(&mut client),
                        &action,
                        &mut turn_tools,
                        &mut saw_workspace_write,
                        &mut run_binary_ok_after_write,
                        &mut last_build_args,
                        &mut last_run_binary_path,
                        &mut messages,
                        &mut stats,
                        &mut speculative,
                        false,
                    )
                    .await?;
                    tracing::info!(ops = n, ?action, "host-local after post-proof round cap");
                }
                if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                    loop_closed = true;
                    final_text = "Host closed the fix loop after post-proof round cap.".into();
                    break;
                }
                // Leave main LLM loop; post-budget may still hot-path nudge for promote.
                tracing::info!(
                    rounds_since_wm,
                    "post-proof model round cap; leaving main loop"
                );
                break;
            }
            let review = review_round(state, &surface, &mut seen_constraints).await;
            if !review.rejections.is_empty() {
                reopen_fix_loop(
                    &mut turn_tools,
                    &mut saw_workspace_write,
                    &mut run_binary_ok_after_write,
                );
            }
            messages.extend(review.into_messages());
            if let Some(nudge) = crate::facts::turn_checkpoint(state, &mut turn_facts).await {
                messages.push(ChatMsg::user(nudge));
            }
            let in_lane = lane.begin_round();
            // A fast-lane turn that handed off stays on the primary model: the promote-phase
            // routing (fast after write_memory) would otherwise take it straight back.
            let use_fast = in_lane
                || (!lane.started
                    && provider::mechanical_phase(&turn_tools)
                    && cfg.uses_distinct_fast_model());
            let active_cfg = if use_fast {
                cfg.with_mechanical_model()
            } else {
                cfg.clone()
            };
            tracing::info!(
                round,
                model = %active_cfg.model,
                fast = use_fast,
                fast_lane = in_lane,
                "model chat completions"
            );
            lane.round_models.push(active_cfg.model.clone());
            sync_lane(state, &lane, assistant_msg_id, &active_cfg.model).await;
            if let Some(note) = pending_stall_note.take() {
                messages.push(ChatMsg::user(note));
            }
            if multiagent_on {
                for note in finished_worker_reports(&mut worker_handles).await {
                    messages.push(ChatMsg::user(note));
                }
            }
            if let Some(note) = turn_wrap_up_note(stats.model_rounds) {
                tracing::info!(
                    rounds = stats.model_rounds,
                    "turn round budget nearly spent"
                );
                messages.push(ChatMsg::user(note));
            }
            stats.model_rounds = stats.model_rounds.saturating_add(1);
            if use_fast {
                stats.fast_model_rounds = stats.fast_model_rounds.saturating_add(1);
            }
            if saw_write_memory {
                rounds_since_wm = rounds_since_wm.saturating_add(1);
            }
            stats.tool_loop_iterations = stats.tool_loop_iterations.saturating_add(1);
            note_rounds(state, &stats).await;
            let (coord_holds_lease, coord_can_write) = state
                .lock()
                .await
                .multiagent
                .lock()
                .map(|r| {
                    (
                        r.holds_debugger_lease(&coord_meta_id),
                        r.coordinator_can_write_workspace(),
                    )
                })
                .unwrap_or((true, true));
            let fact_filtered =
                crate::facts::tools::filter_openai(&openai_tools, turn_facts.detached_tools());
            let round_tools = if multiagent_on {
                crate::multiagent::filter_tools_for_role(
                    &fact_filtered,
                    crate::multiagent::AgentRole::Coordinator,
                    coord_holds_lease,
                    coord_can_write,
                    true,
                )
            } else {
                fact_filtered
            };
            // Mid-turn: summarize the history before this turn when the next request would
            // pass the limit; this turn's own messages stay as they are.
            if let Some((rebuilt, start)) = crate::compact::auto_mid_turn(
                state,
                &messages,
                turn_start,
                active_cfg.supports_vision(),
                &mut auto_guard,
            )
            .await
            {
                messages = rebuilt;
                turn_start = start;
            }
            let outcome = model_round(
                state,
                cancel,
                &active_cfg,
                &messages,
                &round_tools,
                assistant_msg_id,
                stats.model_rounds,
            )
            .await?;
            let tool_calls = provider::extract_tool_calls(&outcome.message);

            if tool_calls.is_empty() {
                gate(state, cancel, Boundary::RoundEnd, None, None).await?;
                // A fresh turn answered with nothing: retry once, nudge once, then fail loudly.
                if !is_scripted
                    && stats.ops == 0
                    && is_blank_reply(outcome.message.content.as_deref())
                {
                    empty_replies += 1;
                    let reasoning_tokens = outcome.usage.as_ref().and_then(|u| u.reasoning_tokens);
                    if empty_replies > 2 {
                        return Err(anyhow!(provider::empty_reply_error(
                            &outcome.finish_reason,
                            reasoning_tokens
                        )));
                    }
                    let nudge = empty_replies == 2;
                    tracing::warn!(
                        attempt = empty_replies,
                        finish_reason = %outcome.finish_reason,
                        reasoning_tokens = ?reasoning_tokens,
                        nudge,
                        "model returned an empty reply"
                    );
                    if nudge {
                        messages.push(ChatMsg::user(provider::EMPTY_REPLY_NUDGE.to_string()));
                    }
                    round += 1;
                    continue;
                }
                final_text = outcome
                    .message
                    .content
                    .clone()
                    .unwrap_or_else(|| "(no assistant text)".into());
                if !is_scripted {
                    // Prefer host-local close before spending another idle LLM nudge round.
                    if let Some(action) = provider::host_local_mechanical_action(
                        &turn_tools,
                        run_binary_ok_after_write,
                        last_build_args.is_some(),
                        last_run_binary_path.is_some(),
                    ) {
                        let n = run_host_local_mechanical(
                            control,
                            state,
                            cancel,
                            Some(&mut client),
                            &action,
                            &mut turn_tools,
                            &mut saw_workspace_write,
                            &mut run_binary_ok_after_write,
                            &mut last_build_args,
                            &mut last_run_binary_path,
                            &mut messages,
                            &mut stats,
                            &mut speculative,
                            false,
                        )
                        .await?;
                        if n > 0 {
                            tracing::info!(ops = n, ?action, "host-local on idle");
                        }
                        if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                            loop_closed = true;
                            final_text =
                                "Host closed the fix loop (rebuild/golden/project).".into();
                            break;
                        }
                    }
                    if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                        break;
                    }
                    // Prefer hot-path chain after live proof before generic close-loop.
                    if !hot_path_fired {
                        if let Some(nudge) = provider::hot_path_after_live_proof(
                            &turn_tools,
                            last_build_args.is_some() || last_run_binary_path.is_some(),
                        ) {
                            tracing::info!("host hot-path nudge (idle)");
                            hot_path_fired = true;
                            stats.hot_path_nudges = stats.hot_path_nudges.saturating_add(1);
                            close_loop_nudges = close_loop_nudges.saturating_add(1);
                            messages.push(ChatMsg::assistant_text(final_text.clone()));
                            messages.push(ChatMsg::user(nudge.to_string()));
                            final_text.clear();
                            round += 1;
                            continue;
                        }
                    }
                    if close_loop_nudges < 2 {
                        if let Some(nudge) =
                            provider::close_loop_gap(&turn_tools, run_binary_ok_after_write)
                        {
                            tracing::info!(nudge = close_loop_nudges + 1, "host close-loop nudge");
                            close_loop_nudges += 1;
                            messages.push(ChatMsg::assistant_text(final_text.clone()));
                            messages.push(ChatMsg::user(nudge.to_string()));
                            final_text.clear();
                            round += 1;
                            continue;
                        }
                    }
                }
                if !is_scripted
                    && !project_ok
                    && stats.ops > 0
                    && is_blank_reply(outcome.message.content.as_deref())
                    && continuations < MAX_CONTINUATIONS
                    && (!turn_stalled && stats.model_rounds < MAX_TURN_MODEL_ROUNDS)
                {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(anyhow!("cancelled"));
                    }
                    arm_continuation(&mut messages, &mut final_text, &mut continuations);
                    round = 0;
                    continue;
                }
                if multiagent_on && !worker_handles.is_empty() && !cancel.load(Ordering::SeqCst) {
                    let notes = drain_background_workers(cancel, &mut worker_handles).await;
                    if !notes.is_empty() && !cancel.load(Ordering::SeqCst) {
                        let text = std::mem::take(&mut final_text);
                        if !text.trim().is_empty() {
                            messages.push(ChatMsg::assistant_text(text));
                        }
                        messages.extend(notes.into_iter().map(ChatMsg::user));
                        messages.push(ChatMsg::user(WORKERS_FINISHED_NOTE.to_string()));
                        round += 1;
                        continue;
                    }
                }
                if !is_scripted
                    && claim_checks < MAX_CLAIM_CHECKS
                    && (!turn_stalled && stats.model_rounds < MAX_TURN_MODEL_ROUNDS)
                {
                    let issues = unbacked_claims(state, &final_text, project_ok).await;
                    if !issues.is_empty() {
                        tracing::info!(?issues, "host claim check: reply not backed by tool calls");
                        claim_checks += 1;
                        lane.claim_check_failed();
                        messages.push(ChatMsg::assistant_text(std::mem::take(&mut final_text)));
                        messages.push(ChatMsg::user(claim_check_nudge(&issues)));
                        round += 1;
                        continue;
                    }
                }
                match closer_decision(
                    &final_text,
                    continuations,
                    closer_rounds(stats.model_rounds, turn_stalled),
                    false,
                    project_ok,
                ) {
                    CloserDecision::Resume => {
                        if cancel.load(Ordering::SeqCst) {
                            return Err(anyhow!("cancelled"));
                        }
                        arm_continuation(&mut messages, &mut final_text, &mut continuations);
                        round = 0;
                        continue;
                    }
                    CloserDecision::StripFinal => {
                        force_strip = true;
                        break;
                    }
                    CloserDecision::Accept => break,
                }
            }

            // Keep the assistant tool_calls message in the transcript.
            messages.push(outcome.message);

            if tool_calls.len() > 1
                && tool_calls
                    .iter()
                    .all(|(_, name, _, _)| provider::is_parallel_safe_tool(name))
            {
                tracing::info!(
                    n = tool_calls.len(),
                    "multi-tool read-only batch (same model turn)"
                );
            }

            set_pending_calls(state, tool_calls.len()).await;
            // Consecutive foreground `spawn_agent` calls start together when the loop
            // reaches the first of them, so they run in parallel and each call then waits
            // for its own report. Calls before them still run first, in order.
            let spawn_starts: Vec<Option<Value>> = tool_calls
                .iter()
                .map(|(_, name, args, _)| {
                    (multiagent_on && name == "spawn_agent" && !spawn_is_background(args)).then(
                        || {
                            let mut a = args.clone();
                            if let Some(o) = a.as_object_mut() {
                                o.insert("background".into(), json!(true));
                            }
                            a
                        },
                    )
                })
                .collect();
            let mut prestarted: std::collections::HashMap<usize, Value> =
                std::collections::HashMap::new();
            let mut round_obs: Vec<(String, Value, u64)> = Vec::new();
            let mut touched: Vec<String> = Vec::new();
            for (call_idx, (call_id, name, args, extra)) in tool_calls.into_iter().enumerate() {
                if cancel.load(Ordering::SeqCst) {
                    return Err(anyhow!("cancelled"));
                }
                touched.extend(crate::facts::compile::touched_paths(&name, &args));
                // Remember launch binary before execute consumes args.
                if name == "launch" {
                    if let Some(bin) = args.get("binary").and_then(|v| v.as_str()) {
                        inspect.last_launch_binary = Some(bin.to_string());
                    }
                }
                let args_for_note = args.clone();
                if multiagent_on && crate::multiagent::is_orchestration_tool(&name) {
                    let t0_orch = std::time::Instant::now();
                    record_tool_step_start(
                        state,
                        assistant_msg_id,
                        stats.model_rounds,
                        &call_id,
                        &name,
                        &args,
                        extra,
                    )
                    .await;
                    // Orchestration posts host ops too, with the worker as focus (#855).
                    let orch_op = crate::host_ops::start(
                        &name,
                        &args,
                        crate::host_ops::coordinator_id(state).await,
                    )
                    .await;
                    if spawn_starts[call_idx].is_some() && !prestarted.contains_key(&call_idx) {
                        let mut j = call_idx;
                        while let Some(Some(start_args)) = spawn_starts.get(j) {
                            if cancel.load(Ordering::SeqCst) {
                                break;
                            }
                            let started = execute_orchestration_tool(
                                control,
                                &surface,
                                host_token.as_deref(),
                                state,
                                cancel,
                                cfg,
                                &openai_tools,
                                &workspace_hint_for_workers,
                                &constraints_prompt,
                                &mut worker_handles,
                                "spawn_agent",
                                start_args,
                            )
                            .await;
                            prestarted.insert(j, started);
                            j += 1;
                        }
                    }
                    let result = match prestarted.remove(&call_idx) {
                        Some(started) => {
                            finish_foreground_spawn(cancel, &mut worker_handles, started).await
                        }
                        None => {
                            execute_orchestration_tool(
                                control,
                                &surface,
                                host_token.as_deref(),
                                state,
                                cancel,
                                cfg,
                                &openai_tools,
                                &workspace_hint_for_workers,
                                &constraints_prompt,
                                &mut worker_handles,
                                &name,
                                &args,
                            )
                            .await
                        }
                    };
                    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(true);
                    let orch_err = result
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    orch_op.end(&args, &result, ok, orch_err.as_deref()).await;
                    lane.after_tool(&name, ok);
                    let dur = t0_orch.elapsed().as_millis() as u64;
                    record_full_output(state, assistant_msg_id, &call_id, &result).await;
                    record_tool_step_update(
                        state,
                        assistant_msg_id,
                        &call_id,
                        if ok { "done" } else { "error" },
                        Some(dur),
                        None,
                        serde_json::to_string(&result)
                            .ok()
                            .and_then(|s| preview_cap(&s)),
                    )
                    .await;
                    stats.ops = stats.ops.saturating_add(1);
                    turn_tools.push(name.clone());
                    let content = provider::truncate_tool_result(&name, &result, 8000);
                    let id = if call_id.is_empty() {
                        format!("call_{}", stats.ops)
                    } else {
                        call_id
                    };
                    messages.push(ChatMsg::tool_result(id, content));
                    continue;
                }
                let empty_inspect = InspectFreshness::default();
                let inspect_ref = if is_scripted {
                    &empty_inspect
                } else {
                    &inspect
                };
                let (call_id, name, result, board_ok, _, _, skipped) = execute_one_tool(
                    control,
                    state,
                    cancel,
                    Some(&mut client),
                    call_id,
                    name,
                    args,
                    extra,
                    inspect_ref,
                    assistant_msg_id,
                    stats.model_rounds,
                )
                .await?;
                if skipped {
                    stats.skipped_redundant_inspects =
                        stats.skipped_redundant_inspects.saturating_add(1);
                }
                tracing::info!(tool = %name, skipped, "model tool call");
                lane.after_tool(&name, board_ok);
                turn_tools.push(name.clone());
                settle_project_tool(&name, &result, &mut turn_tools);
                if name == "project"
                    && turn_tools.last().is_some_and(|t| t == "project")
                    && project_accepted(&result)
                {
                    project_ok = true;
                }
                if name == "write_memory" && !saw_write_memory {
                    saw_write_memory = true;
                    rounds_since_wm = 0;
                }
                if name == "run_binary" {
                    last_run_binary_args = Some(args_for_note.clone());
                }
                note_tool_result(
                    &name,
                    &args_for_note,
                    &result,
                    &mut saw_workspace_write,
                    &mut run_binary_ok_after_write,
                    &mut inspect,
                    &mut last_build_args,
                    &mut last_run_binary_path,
                );
                note_verify(
                    &mut turn_tools,
                    saw_workspace_write,
                    &mut run_binary_ok_after_write,
                    &name,
                    &result,
                );
                if name == "exec_build" {
                    note_build_result(&mut stats, &result);
                }
                if name == "run_binary" {
                    record_run_outcome(&mut client, saw_workspace_write, &args_for_note, &result)
                        .await;
                }
                if name == "exec_test" {
                    record_exec_test_outcome(&mut client, &args_for_note, &result).await;
                }
                // P3: after live proof + promote, start background rebuild while other
                // tools in this batch (and any model think) continue.
                if provider::is_workspace_write_tool(&name)
                    && turn_tools.iter().any(|t| t == "write_memory")
                    && last_build_args.is_some()
                {
                    maybe_spawn_speculative(
                        state,
                        &mut speculative,
                        last_build_args.as_ref(),
                        &mut stats,
                    )
                    .await;
                } else if provider::is_workspace_write_tool(&name) {
                    // New promote without live proof yet: drop stale speculative work.
                    if let Some(prev) = speculative.take() {
                        prev.handle.abort();
                    }
                }
                update_debugger_from_tool(state, &name, &args_for_note, &result).await;
                round_obs.push((
                    name.clone(),
                    args_for_note.clone(),
                    crate::multiagent::result_fingerprint(&result),
                ));
                let duration_ms = result
                    .get("build_ms")
                    .or_else(|| result.get("duration_ms"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                // Its host op is posted by `execute_one_tool` (#855).
                {
                    let mut st = state.lock().await;
                    st.push_board_op(&name, board_ok, duration_ms);
                    st.ops_started = st.ops_started.saturating_add(1);
                    if let Some(ref b) = last_build_args {
                        st.last_build_args = Some(b.clone());
                    }
                    if let Some(ref p) = last_run_binary_path {
                        st.last_run_binary_path = Some(p.clone());
                    }
                    if let Some(ref a) = last_run_binary_args {
                        st.last_run_binary_args = Some(a.clone());
                    }
                    if name == "exec_build" {
                        st.last_build_ms = stats.last_build_ms;
                        st.last_build_cache = stats.last_build_cache.clone();
                        st.build_cache_hits = stats.build_cache_hits;
                        st.build_cache_misses = stats.build_cache_misses;
                        st.rebuilds_this_turn = stats.rebuilds_this_turn;
                        st.speculative_rebuilds = stats.speculative_rebuilds;
                        st.speculative_rebuild_joined = stats.speculative_rebuild_joined;
                    }
                }
                stats.ops = stats.ops.saturating_add(1);
                let trunc =
                    provider::tool_result_max_chars(&name, provider::mechanical_phase(&turn_tools));
                let content = provider::truncate_tool_result(&name, &result, trunc);
                let id = if call_id.is_empty() {
                    format!("call_{}", stats.ops)
                } else {
                    call_id
                };
                messages.push(ChatMsg::tool_result(id, content));
            }
            // Stall check on what the round did and got back. Orchestration calls are
            // left out: polling or waiting on workers is not the coordinator looping.
            if !is_scripted && !round_obs.is_empty() {
                match turn_stall.observe(round_obs.iter().map(|(n, a, r)| (n.as_str(), a, *r))) {
                    crate::multiagent::StallVerdict::Progress => {}
                    crate::multiagent::StallVerdict::Warn(note) => {
                        tracing::info!("turn stall warning");
                        pending_stall_note = Some(note);
                    }
                    crate::multiagent::StallVerdict::Stalled(why) => {
                        tracing::warn!(%why, "turn stalled; closing with tools removed");
                        turn_stalled = true;
                    }
                }
            }
            if let Some(attached) = turn_facts.attach(&touched) {
                messages.push(ChatMsg::user(attached));
            }

            if !is_scripted {
                // P2/P4 host-local: after live proof + promote, rebuild/golden/project without LLM.
                if let Some(action) = provider::host_local_mechanical_action(
                    &turn_tools,
                    run_binary_ok_after_write,
                    last_build_args.is_some(),
                    last_run_binary_path.is_some(),
                ) {
                    let n = run_host_local_mechanical(
                        control,
                        state,
                        cancel,
                        Some(&mut client),
                        &action,
                        &mut turn_tools,
                        &mut saw_workspace_write,
                        &mut run_binary_ok_after_write,
                        &mut last_build_args,
                        &mut last_run_binary_path,
                        &mut messages,
                        &mut stats,
                        &mut speculative,
                        false,
                    )
                    .await?;
                    if n > 0 {
                        tracing::info!(ops = n, ?action, "host-local mechanical policy");
                    }
                    if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                        loop_closed = true;
                        final_text = "Host closed the fix loop (rebuild/golden/project).".into();
                        break;
                    }
                }

                // Model closed the loop (promote + verify + project). Opt-in policy stops here;
                // otherwise the model keeps its remaining steps and only the nudges go quiet.
                let closed = provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write);
                if closed && hard_break {
                    loop_closed = true;
                    final_text = "Fix loop already closed; skipping further model rounds.".into();
                    break;
                }

                // Mid-turn: launched and promoted with no live memory proof yet.
                if close_loop_nudges < 2 && !closed {
                    // A logic or accounting fix verified by hit counts, sweeps or recorded
                    // tests has no live value to patch; do not push write_memory on it (#315).
                    if provider::live_proof_nudge_due(&turn_tools) {
                        tracing::info!("host mid-turn live-proof-before-promote nudge");
                        close_loop_nudges += 1;
                        messages.push(ChatMsg::user(
                            "Host check: you promoted after launch/attach without write_memory. \
                         If the bug is a wrong live value or a trap, prove the fix with \
                         write_memory before further source edits. If the fix changes logic, \
                         counting or thread interplay that no single memory write can show, \
                         ignore this check without replying to it and verify with \
                         hit_summary, sweep or the tests instead."
                                .to_string(),
                        ));
                    }
                }

                // Mid-turn hot-path: live proof done -- ask for promote only; host closes the rest.
                if !hot_path_fired && !closed {
                    if let Some(nudge) = provider::hot_path_after_live_proof(
                        &turn_tools,
                        last_build_args.is_some() || last_run_binary_path.is_some(),
                    ) {
                        tracing::info!("host mid-turn hot-path nudge");
                        hot_path_fired = true;
                        stats.hot_path_nudges = stats.hot_path_nudges.saturating_add(1);
                        close_loop_nudges = close_loop_nudges.saturating_add(1);
                        let mut text = nudge.to_string();
                        if cfg.uses_distinct_fast_model() {
                            text.push_str(
                                " Host will route this mechanical continue to the fast model.",
                            );
                        }
                        messages.push(ChatMsg::user(text));
                    }
                }
            }

            round += 1;
            if outcome.finish_reason == "stop" && stats.ops > 0 {
                // Some providers finish with stop after tools; ask once more without forcing tools.
                continue;
            }
        }

        if force_strip {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("cancelled"));
            }
            stats.model_rounds = stats.model_rounds.saturating_add(1);
            final_text = stripped_final(
                state,
                cancel,
                cfg,
                &messages,
                &turn_tools,
                assistant_msg_id,
                stats.model_rounds,
                stats.ops,
            )
            .await?;
            break 'bursts;
        }

        // After tool budget: try host-local mechanical once more, then close-loop / hot-path nudges.
        if !is_scripted && !loop_closed {
            if let Some(action) = provider::host_local_mechanical_action(
                &turn_tools,
                run_binary_ok_after_write,
                last_build_args.is_some(),
                last_run_binary_path.is_some(),
            ) {
                let _ = run_host_local_mechanical(
                    control,
                    state,
                    cancel,
                    Some(&mut client),
                    &action,
                    &mut turn_tools,
                    &mut saw_workspace_write,
                    &mut run_binary_ok_after_write,
                    &mut last_build_args,
                    &mut last_run_binary_path,
                    &mut messages,
                    &mut stats,
                    &mut speculative,
                    false,
                )
                .await?;
                if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                    loop_closed = true;
                    if final_text.is_empty() {
                        final_text = "Host closed the fix loop (rebuild/golden/project).".into();
                    }
                }
            }
        }

        while !is_scripted
            && !loop_closed
            && final_text.is_empty()
            && close_loop_nudges < 2
            && stats.model_rounds < cfg.max_rounds
            && !provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write)
            && !cancel.load(Ordering::SeqCst)
        {
            let nudge = if !hot_path_fired {
                provider::hot_path_after_live_proof(
                    &turn_tools,
                    last_build_args.is_some() || last_run_binary_path.is_some(),
                )
                .or_else(|| provider::close_loop_gap(&turn_tools, run_binary_ok_after_write))
            } else {
                provider::close_loop_gap(&turn_tools, run_binary_ok_after_write)
            };
            let Some(nudge) = nudge else {
                break;
            };
            if nudge.contains("Host hot-path") {
                hot_path_fired = true;
                stats.hot_path_nudges = stats.hot_path_nudges.saturating_add(1);
            }
            tracing::info!(
                nudge = close_loop_nudges + 1,
                "host close-loop nudge after tool budget"
            );
            close_loop_nudges += 1;
            messages.push(ChatMsg::user(nudge.to_string()));
            for extra in 0..4u32 {
                if cancel.load(Ordering::SeqCst) || stats.model_rounds >= cfg.max_rounds {
                    break;
                }
                if let Some(rev) = take_review_approval(state).await {
                    final_text = approved_text(rev);
                    loop_closed = true;
                    break;
                }
                let review = review_round(state, &surface, &mut seen_constraints).await;
                if !review.rejections.is_empty() {
                    reopen_fix_loop(
                        &mut turn_tools,
                        &mut saw_workspace_write,
                        &mut run_binary_ok_after_write,
                    );
                }
                messages.extend(review.into_messages());
                let use_fast =
                    provider::mechanical_phase(&turn_tools) && cfg.uses_distinct_fast_model();
                let active_cfg = if use_fast {
                    cfg.with_mechanical_model()
                } else {
                    cfg.clone()
                };
                tracing::info!(
                    extra,
                    model = %active_cfg.model,
                    fast = use_fast,
                    "model chat completions (close-loop)"
                );
                stats.model_rounds = stats.model_rounds.saturating_add(1);
                if use_fast {
                    stats.fast_model_rounds = stats.fast_model_rounds.saturating_add(1);
                }
                stats.tool_loop_iterations = stats.tool_loop_iterations.saturating_add(1);
                note_rounds(state, &stats).await;
                let round_tools =
                    crate::facts::tools::filter_openai(&openai_tools, turn_facts.detached_tools());
                let outcome = model_round(
                    state,
                    cancel,
                    &active_cfg,
                    &messages,
                    &round_tools,
                    assistant_msg_id,
                    stats.model_rounds,
                )
                .await?;
                let tool_calls = provider::extract_tool_calls(&outcome.message);
                if tool_calls.is_empty() {
                    gate(state, cancel, Boundary::RoundEnd, None, None).await?;
                    final_text = outcome
                        .message
                        .content
                        .clone()
                        .unwrap_or_else(|| format!("Completed {} tool call(s).", stats.ops));
                    // Re-check gap for a second nudge on next while iteration.
                    if close_loop_nudges < 2
                        && provider::close_loop_gap(&turn_tools, run_binary_ok_after_write)
                            .is_some()
                    {
                        messages.push(ChatMsg::assistant_text(final_text.clone()));
                        final_text.clear();
                    }
                    break;
                }
                messages.push(outcome.message);
                set_pending_calls(state, tool_calls.len()).await;
                for (call_id, name, args, extra) in tool_calls {
                    if name == "launch" {
                        if let Some(bin) = args.get("binary").and_then(|v| v.as_str()) {
                            inspect.last_launch_binary = Some(bin.to_string());
                        }
                    }
                    let args_for_note = args.clone();
                    let (call_id, name, result, board_ok, _, _, skipped) = execute_one_tool(
                        control,
                        state,
                        cancel,
                        Some(&mut client),
                        call_id,
                        name,
                        args,
                        extra,
                        &inspect,
                        assistant_msg_id,
                        stats.model_rounds,
                    )
                    .await?;
                    if skipped {
                        stats.skipped_redundant_inspects =
                            stats.skipped_redundant_inspects.saturating_add(1);
                    }
                    turn_tools.push(name.clone());
                    settle_project_tool(&name, &result, &mut turn_tools);
                    if name == "project"
                        && turn_tools.last().is_some_and(|t| t == "project")
                        && project_accepted(&result)
                    {
                        project_ok = true;
                    }
                    note_tool_result(
                        &name,
                        &args_for_note,
                        &result,
                        &mut saw_workspace_write,
                        &mut run_binary_ok_after_write,
                        &mut inspect,
                        &mut last_build_args,
                        &mut last_run_binary_path,
                    );
                    note_verify(
                        &mut turn_tools,
                        saw_workspace_write,
                        &mut run_binary_ok_after_write,
                        &name,
                        &result,
                    );
                    if name == "run_binary" {
                        record_run_outcome(
                            &mut client,
                            saw_workspace_write,
                            &args_for_note,
                            &result,
                        )
                        .await;
                    }
                    if name == "exec_test" {
                        record_exec_test_outcome(&mut client, &args_for_note, &result).await;
                    }
                    update_debugger_from_tool(state, &name, &args_for_note, &result).await;
                    // Its host op is posted by `execute_one_tool` (#855).
                    {
                        let mut st = state.lock().await;
                        st.push_board_op(&name, board_ok, 0);
                        st.ops_started = st.ops_started.saturating_add(1);
                    }
                    stats.ops = stats.ops.saturating_add(1);
                    let trunc = provider::tool_result_max_chars(&name, true);
                    let content = provider::truncate_tool_result(&name, &result, trunc);
                    let id = if call_id.is_empty() {
                        format!("call_{}", stats.ops)
                    } else {
                        call_id
                    };
                    messages.push(ChatMsg::tool_result(id, content));
                }
                if let Some(action) = provider::host_local_mechanical_action(
                    &turn_tools,
                    run_binary_ok_after_write,
                    last_build_args.is_some(),
                    last_run_binary_path.is_some(),
                ) {
                    let _ = run_host_local_mechanical(
                        control,
                        state,
                        cancel,
                        Some(&mut client),
                        &action,
                        &mut turn_tools,
                        &mut saw_workspace_write,
                        &mut run_binary_ok_after_write,
                        &mut last_build_args,
                        &mut last_run_binary_path,
                        &mut messages,
                        &mut stats,
                        &mut speculative,
                        false,
                    )
                    .await?;
                    if provider::fix_loop_closed(&turn_tools, run_binary_ok_after_write) {
                        loop_closed = true;
                        final_text = "Host closed the fix loop (rebuild/golden/project).".into();
                        break;
                    }
                }
            }
        }

        if project_ok {
            // Close with the agent's resolution, so the chat states the conclusion and
            // its evidence instead of a bare stop line (or a one-line reply).
            let closing = state
                .lock()
                .await
                .turn_resolution
                .as_ref()
                .and_then(resolution_closing);
            match closing {
                Some(c) if final_text.trim().chars().count() < 300 => {
                    final_text = if final_text.trim().is_empty() {
                        c
                    } else {
                        format!("{}\n\n{c}", final_text.trim())
                    };
                }
                _ if final_text.is_empty() => final_text = PROJECT_STOP_TEXT.into(),
                _ => {}
            }
        }
        if loop_closed && final_text.is_empty() {
            final_text = "Host closed the fix loop (rebuild/golden/project).".into();
        }
        if project_ok || loop_closed {
            break 'bursts;
        }
        if cancel.load(Ordering::SeqCst) && final_text.is_empty() {
            return Err(anyhow!("cancelled"));
        }
        if final_text.is_empty()
            && (!turn_stalled && stats.model_rounds < MAX_TURN_MODEL_ROUNDS)
            && stats.model_rounds > burst_start_rounds
        {
            // Budget spent on tool calls. A tool-less summary is not a closer, so
            // start another burst with tools still available without burning the
            // idle-closer continuation cap. A burst that made no model round would
            // only repeat itself, so it falls through to the closer instead.
            messages.push(ChatMsg::user(CONTINUE_NUDGE.to_string()));
            final_text.clear();
            continue 'bursts;
        }
        if final_text.is_empty() {
            stats.model_rounds = stats.model_rounds.saturating_add(1);
            tools_removed = true;
            final_text = stripped_final(
                state,
                cancel,
                cfg,
                &messages,
                &turn_tools,
                assistant_msg_id,
                stats.model_rounds,
                stats.ops,
            )
            .await?;
        }
        if multiagent_on
            && !tools_removed
            && !worker_handles.is_empty()
            && !cancel.load(Ordering::SeqCst)
        {
            let notes = drain_background_workers(cancel, &mut worker_handles).await;
            if !notes.is_empty() && !cancel.load(Ordering::SeqCst) {
                let text = std::mem::take(&mut final_text);
                if !text.trim().is_empty() {
                    messages.push(ChatMsg::assistant_text(text));
                }
                messages.extend(notes.into_iter().map(ChatMsg::user));
                messages.push(ChatMsg::user(WORKERS_FINISHED_NOTE.to_string()));
                force_strip = false;
                continue 'bursts;
            }
        }
        if !is_scripted
            && !tools_removed
            && claim_checks < MAX_CLAIM_CHECKS
            && (!turn_stalled && stats.model_rounds < MAX_TURN_MODEL_ROUNDS)
        {
            let issues = unbacked_claims(state, &final_text, project_ok).await;
            if !issues.is_empty() {
                if cancel.load(Ordering::SeqCst) {
                    return Err(anyhow!("cancelled"));
                }
                tracing::info!(?issues, "host claim check: reply not backed by tool calls");
                claim_checks += 1;
                messages.push(ChatMsg::assistant_text(std::mem::take(&mut final_text)));
                messages.push(ChatMsg::user(claim_check_nudge(&issues)));
                force_strip = false;
                continue 'bursts;
            }
        }
        match closer_decision(
            &final_text,
            continuations,
            closer_rounds(stats.model_rounds, turn_stalled),
            tools_removed,
            project_ok,
        ) {
            CloserDecision::Resume => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(anyhow!("cancelled"));
                }
                arm_continuation(&mut messages, &mut final_text, &mut continuations);
                tools_removed = false;
                force_strip = false;
                continue 'bursts;
            }
            CloserDecision::StripFinal => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(anyhow!("cancelled"));
                }
                stats.model_rounds = stats.model_rounds.saturating_add(1);
                final_text = stripped_final(
                    state,
                    cancel,
                    cfg,
                    &messages,
                    &turn_tools,
                    assistant_msg_id,
                    stats.model_rounds,
                    stats.ops,
                )
                .await?;
                break 'bursts;
            }
            CloserDecision::Accept => break 'bursts,
        }
    }

    // Whatever closes the turn, never let it state work no tool call did.
    if !is_scripted && !final_text.trim().is_empty() {
        let issues = unbacked_claims(state, &final_text, project_ok).await;
        if !issues.is_empty() {
            tracing::warn!(
                ?issues,
                "host claim check: closing with unbacked claims flagged"
            );
            final_text.push_str(&claim_check_note(&issues));
        }
    }

    if let Some(prev) = speculative.take() {
        prev.handle.abort();
    }
    if close_loop_nudges > 0
        || stats.hot_path_nudges > 0
        || stats.host_local_mechanical_ops > 0
        || stats.fast_model_rounds > 0
    {
        tracing::info!(
            tools = turn_tools.len(),
            nudges = close_loop_nudges,
            hot_path = stats.hot_path_nudges,
            host_local = stats.host_local_mechanical_ops,
            fast_rounds = stats.fast_model_rounds,
            pack_chars = stats.context_pack_chars,
            skipped_inspect = stats.skipped_redundant_inspects,
            model_rounds = stats.model_rounds,
            gap_cleared =
                provider::close_loop_gap(&turn_tools, run_binary_ok_after_write).is_none(),
            "close-loop / hot-path / P2 routing finished"
        );
    }

    // Clean up any unfinished workers, persist delegation summaries on the assistant message,
    // and release the exclusive debugger lease on control.
    if multiagent_on {
        {
            let st = state.lock().await;
            if let Ok(reg) = st.multiagent.lock() {
                reg.cancel_all();
            };
        }
        // Workers still running here are stopped, not dropped: each writes its partial
        // report (kept in its worker card) within one grace period shared by all of them.
        let grace_until = tokio::time::Instant::now() + WORKER_STOP_GRACE;
        let mut ids: Vec<String> = worker_handles.keys().cloned().collect();
        ids.sort();
        let mut reported: Vec<String> = Vec::new();
        let mut aborted: Vec<String> = Vec::new();
        for id in ids {
            let Some(mut h) = worker_handles.remove(&id) else {
                continue;
            };
            match tokio::time::timeout_at(grace_until, &mut h).await {
                Ok(Ok(_)) => reported.push(id),
                _ => {
                    h.abort();
                    aborted.push(id);
                }
            }
        }
        if !aborted.is_empty() {
            let st = state.lock().await;
            if let Ok(mut reg) = st.multiagent.lock() {
                for id in &aborted {
                    reg.mark_stopped_without_report(
                        id,
                        "Stopped at the end of the turn before it could report.",
                    );
                }
            };
        }
        if let Some(note) = turn_end_workers_note(&reported, &aborted) {
            final_text.push_str(&note);
        }
        crate::multiagent::sync_control_lease(
            &surface,
            host_token.as_deref(),
            json!({ "action": "release", "force": true }),
        )
        .await;
    }

    {
        let mut st = state.lock().await;
        let delegations = st
            .multiagent
            .lock()
            .map(|mut reg| {
                reg.clear_lease();
                reg.snapshot_agents()
            })
            .unwrap_or_default();
        if let Some(placeholder) = active_assistant_mut(&mut st, assistant_msg_id) {
            placeholder.text = final_text;
            if !delegations.is_empty() {
                placeholder.delegations = delegations;
            }
        } else {
            let turn_id = st.run.turn_id.clone();
            let id = st.push_chat_msg("assistant", final_text, Some("final"), turn_id);
            if !delegations.is_empty() {
                if let Some(m) = st.chat_msg_mut(id) {
                    m.delegations = delegations;
                }
            }
        }
        st.bump_chat_rev();
        publish_chat_state(&mut st);
    }

    Ok(stats)
}

fn approved_text(rev: u32) -> String {
    format!("Human approved rev {rev}; stopping edits.")
}

/// Revision the human approved while this turn ran; the turn stops editing at this boundary.
async fn take_review_approval(state: &Arc<Mutex<HostState>>) -> Option<u32> {
    state.lock().await.review_stop.take()
}

/// What the model must see before its next round.
#[derive(Debug, Default)]
struct ReviewRound {
    rejections: Vec<String>,
    steers: Vec<String>,
    constraint_nudge: Option<String>,
}

impl ReviewRound {
    fn into_messages(self) -> impl Iterator<Item = ChatMsg> {
        self.rejections
            .into_iter()
            .chain(self.steers.into_iter().map(|s| format!("[User steer] {s}")))
            .chain(self.constraint_nudge)
            .map(ChatMsg::user)
    }
}

/// Drains rejections and native steer nudges queued in `turn_inbox` and re-checks the
/// constraints hash. Call only right before a model round so nothing is drained that the
/// model will not see; anything still queued when the turn ends starts a follow-up turn
/// in `finish_turn` (unless the turn was stopped).
async fn review_round(
    state: &Arc<Mutex<HostState>>,
    surface: &str,
    seen: &mut Option<ConstraintSet>,
) -> ReviewRound {
    let items = std::mem::take(&mut state.lock().await.turn_inbox);
    let mut rejections = Vec::new();
    let mut steers = Vec::new();
    for item in items {
        match item.kind {
            InboxKind::Review => rejections.push(item.text),
            InboxKind::Steer => steers.push(item.text),
        }
    }
    let constraint_nudge = match review_client::fetch_constraints(surface).await {
        Ok(now) => {
            let nudge = provider::constraint_change_nudge(seen.as_ref(), &now);
            *seen = Some(now);
            nudge
        }
        Err(e) => {
            tracing::debug!("constraints re-check skipped: {e:#}");
            None
        }
    };
    ReviewRound {
        rejections,
        steers,
        constraint_nudge,
    }
}

/// A rejection supersedes the proposed revision: the fix loop only closes again after a
/// fresh promote, verify, and project, and host-local policy must not re-propose stale source.
fn reopen_fix_loop(tools: &mut Vec<String>, saw_ww: &mut bool, rb_ok: &mut Option<bool>) {
    tools.retain(|t| {
        !provider::is_workspace_write_tool(t) && t != "project" && t != provider::VERIFY_PASSED
    });
    *saw_ww = false;
    *rb_ok = None;
}

/// Records the latest post-promote verdict of a `run_binary` / `exec_test` result and marks a
/// pass in the turn's tool list, so the fix loop only closes on a `project` that follows it.
fn note_verify(
    tools: &mut Vec<String>,
    saw_ww: bool,
    rb_ok: &mut Option<bool>,
    name: &str,
    result: &Value,
) {
    if !saw_ww {
        return;
    }
    if matches!(name, "run_binary" | "exec_test") && is_stub_pass(result) {
        *rb_ok = Some(false);
        return;
    }
    if let Some(ok) = provider::post_write_verdict(name, result) {
        *rb_ok = Some(ok);
        if ok {
            tools.push(provider::VERIFY_PASSED.to_string());
        }
    }
}

/// Golden is a run_binary after a promote this turn; anything earlier is a plain run.
/// Control stamps the Test node with the current revision and tree hash.
async fn record_run_outcome(
    client: &mut McpClient,
    after_promote: bool,
    args: &Value,
    result: &Value,
) {
    if result.get("skipped").and_then(|v| v.as_bool()) == Some(true) {
        return;
    }
    let source = if after_promote {
        "golden"
    } else {
        "run_binary"
    };
    let rt = review_client::record_test_args(source, args, result);
    if let Err(e) = client.tool("record_test", rt).await {
        tracing::debug!(source, "record_test skipped: {e:#}");
    }
}

/// Every `exec_test` that actually ran becomes a Test node. Control stamps the revision and
/// tree hash, so a later workspace_write marks it stale until the check is re-run.
async fn record_exec_test_outcome(client: &mut McpClient, args: &Value, result: &Value) {
    if result.get("exit_code").is_none() {
        return;
    }
    let rt = review_client::record_exec_test_args(args, result);
    if let Err(e) = client.tool("record_test", rt).await {
        tracing::debug!("record_test for exec_test skipped: {e:#}");
    }
}

/// `record_exec_test_outcome` for `POST /exec_test`, outside a model turn.
pub async fn record_exec_test_via(control: &str, args: &Value, result: &Value) {
    if result.get("exit_code").is_none() {
        return;
    }
    let cancel = AtomicBool::new(false);
    match mcp_handshake(control, &cancel).await {
        Ok((mut client, _)) => record_exec_test_outcome(&mut client, args, result).await,
        Err(e) => tracing::debug!("record_test for exec_test skipped: {e:#}"),
    }
}

async fn mcp_call_meta(state: &Arc<Mutex<HostState>>, call_id: &str) -> Value {
    let (turn_id, agent_id) = {
        let st = state.lock().await;
        (st.run.turn_id.clone(), st.session_id.clone())
    };
    json!({
        "turn_id": turn_id,
        "call_id": call_id,
        "agent_id": agent_id,
        "actor": "agent",
    })
}

pub(crate) async fn mcp_call_meta_for_agent(
    state: &Arc<Mutex<HostState>>,
    call_id: &str,
    agent_id: &str,
) -> Option<Value> {
    let (turn_id, session_id) = {
        let st = state.lock().await;
        (st.run.turn_id.clone(), st.session_id.clone())
    };
    Some(json!({
        "turn_id": turn_id,
        "call_id": call_id,
        "agent_id": agent_id,
        "session_id": session_id,
        "actor": "agent",
    }))
}

pub(crate) async fn gate_for_worker(
    state: &Arc<Mutex<HostState>>,
    worker_cancel: &AtomicBool,
    turn_cancel: &AtomicBool,
    agent_id: &str,
    tool: &str,
    args: &Value,
    _client: &mut McpClient,
) -> Result<WorkerGate> {
    if worker_cancel.load(Ordering::SeqCst) || turn_cancel.load(Ordering::SeqCst) {
        return Err(anyhow!("cancelled"));
    }
    {
        let mut st = state.lock().await;
        if let Ok(mut reg) = st.multiagent.lock() {
            reg.set_worker_status(agent_id, crate::multiagent::AgentRunStatus::WaitingGate);
        }
        publish_run(&mut st, None);
    }
    let res = gate_with(
        state,
        turn_cancel,
        Some(worker_cancel),
        Boundary::Pre,
        Some(tool),
        Some(args),
    )
    .await;
    {
        let mut st = state.lock().await;
        if let Ok(mut reg) = st.multiagent.lock() {
            reg.set_worker_status(agent_id, crate::multiagent::AgentRunStatus::Running);
        }
        publish_run(&mut st, None);
    }
    // The approval was spent in `gate_with`, with the decision.
    Ok(match res? {
        GatePass::Proceed => WorkerGate::Run,
        GatePass::Skip => WorkerGate::Skip,
        GatePass::Deny(note) => WorkerGate::Denied(note),
    })
}

/// What a worker's held call does once its gate opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerGate {
    Run,
    Skip,
    /// The person denied it, with this note (#982).
    Denied(String),
}

pub(crate) async fn gate_post_for_worker(
    state: &Arc<Mutex<HostState>>,
    worker_cancel: &AtomicBool,
    turn_cancel: &AtomicBool,
    _agent_id: &str,
    tool: &str,
) -> Result<()> {
    if worker_cancel.load(Ordering::SeqCst) || turn_cancel.load(Ordering::SeqCst) {
        return Err(anyhow!("cancelled"));
    }
    let _ = gate_with(
        state,
        turn_cancel,
        Some(worker_cancel),
        Boundary::Post,
        Some(tool),
        None,
    )
    .await?;
    Ok(())
}

pub(crate) async fn run_host_local_tool_for_worker(
    state: &Arc<Mutex<HostState>>,
    agent_id: &str,
    name: &str,
    args: &Value,
) -> Value {
    // The worker's id is the registry's record of who called (#855).
    let op = crate::host_ops::start(name, args, Some(agent_id.to_string())).await;
    let out = match run_host_local_tool(state, name, args, None, Some(agent_id)).await {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
    };
    let ok = out.get("ok").and_then(Value::as_bool) != Some(false);
    let err = out.get("error").and_then(Value::as_str).map(str::to_string);
    op.end(args, &out, ok, err.as_deref()).await;
    out
}

/// Told to the coordinator after the host waited for its background workers at the end of
/// its turn.
const WORKERS_FINISHED_NOTE: &str =
    "Your background workers have finished and their reports are above. \
     Use them to finish your reply; call tools only if something in them still needs checking.";

/// How long a stopped turn waits for a worker to write its partial report before aborting it.
const WORKER_STOP_GRACE: Duration = Duration::from_secs(10);

/// Appended to the reply when the turn ended with workers still running.
fn turn_end_workers_note(reported: &[String], aborted: &[String]) -> Option<String> {
    if reported.is_empty() && aborted.is_empty() {
        return None;
    }
    let list = |ids: &[String]| {
        ids.iter()
            .map(|i| format!("`{i}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut note = String::from("\n\n");
    if !reported.is_empty() {
        note.push_str(&format!(
            "Stopped at the end of this turn: {}. Their partial reports are in their worker cards.",
            list(reported)
        ));
    }
    if !aborted.is_empty() {
        if !reported.is_empty() {
            note.push(' ');
        }
        note.push_str(&format!(
            "Stopped before they could report: {}.",
            list(aborted)
        ));
    }
    Some(note)
}

/// When the user stopped the turn, the grace for workers to report starts once and is
/// shared by every wait in that turn, so stopping N workers takes one grace, not N.
fn stop_grace_started(cancel: &AtomicBool) -> std::time::Instant {
    static SEEN: std::sync::Mutex<Vec<(usize, std::time::Instant)>> =
        std::sync::Mutex::new(Vec::new());
    let key = cancel as *const AtomicBool as usize;
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !cancel.load(Ordering::SeqCst) {
        seen.retain(|(k, _)| *k != key);
        return std::time::Instant::now();
    }
    if let Some((_, t)) = seen.iter().find(|(k, _)| *k == key) {
        return *t;
    }
    let now = std::time::Instant::now();
    seen.retain(|(_, t)| now.duration_since(*t) < Duration::from_secs(600));
    seen.push((key, now));
    now
}

/// `spawn_agent(background: true)`: the coordinator keeps working and gets the report later.
fn spawn_is_background(args: &Value) -> bool {
    args.get("background").and_then(Value::as_bool) == Some(true)
}

/// The round count `closer_decision` sees: a stalled turn counts as out of rounds.
fn closer_rounds(model_rounds: u32, stalled: bool) -> u32 {
    if stalled {
        model_rounds.max(MAX_TURN_MODEL_ROUNDS)
    } else {
        model_rounds
    }
}

#[derive(Debug)]
enum WorkerWait {
    /// The worker finished: its report.
    Done(Value),
    /// The wait timed out; the worker keeps running and its handle stays registered.
    Running,
    /// No running worker with that id in this turn.
    Missing,
}

/// Waits for a worker's report. A timeout leaves the worker running: waiting never cancels.
/// When the user stops the turn the worker stops itself and reports; it is aborted only if
/// it does not within [`WORKER_STOP_GRACE`] of the stop (one grace shared by all waits).
async fn await_worker_report(
    cancel: &AtomicBool,
    worker_handles: &mut std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    >,
    id: &str,
    timeout: Option<Duration>,
) -> WorkerWait {
    let Some(mut handle) = worker_handles.remove(id) else {
        return WorkerWait::Missing;
    };
    // Forget an earlier stop of the same flag once it has been reset.
    let _ = stop_grace_started(cancel);
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            res = &mut handle => {
                return WorkerWait::Done(match res {
                    Ok(rep) => rep.to_json(),
                    Err(e) => json!({
                        "agent_id": id,
                        "status": "failed",
                        "error": format!("worker task ended abnormally: {e}"),
                    }),
                });
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::SeqCst) {
                    if stop_grace_started(cancel).elapsed() >= WORKER_STOP_GRACE {
                        handle.abort();
                        return WorkerWait::Done(json!({
                            "agent_id": id,
                            "status": "cancelled",
                            "stop_reason": "user_stop",
                            "summary": "Stopped: the user stopped the turn.",
                        }));
                    }
                } else if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                    worker_handles.insert(id.to_string(), handle);
                    return WorkerWait::Running;
                }
            }
        }
    }
}

/// Completes a foreground `spawn_agent`: waits for the started worker and returns its
/// report as the tool result. A failed start is returned as is.
async fn finish_foreground_spawn(
    cancel: &AtomicBool,
    worker_handles: &mut std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    >,
    started: Value,
) -> Value {
    if started.get("ok").and_then(Value::as_bool) != Some(true) {
        return started;
    }
    let id = started
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match await_worker_report(cancel, worker_handles, &id, None).await {
        WorkerWait::Done(mut report) => {
            if let Some(o) = report.as_object_mut() {
                o.insert("ok".into(), json!(true));
            }
            report
        }
        WorkerWait::Running | WorkerWait::Missing => started,
    }
}

/// The message that hands a background worker's report to the coordinator.
fn worker_report_note(id: &str, report: &Value) -> String {
    format!(
        "[worker report] Background worker `{id}` finished:\n{}",
        provider::truncate_tool_content(report, 8000)
    )
}

/// Reports of background workers that have finished since the last round. Nothing waits:
/// workers still running stay registered.
async fn finished_worker_reports(
    worker_handles: &mut std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    >,
) -> Vec<String> {
    let mut done: Vec<String> = worker_handles
        .iter()
        .filter(|(_, h)| h.is_finished())
        .map(|(id, _)| id.clone())
        .collect();
    done.sort();
    let mut notes = Vec::new();
    for id in done {
        if let Some(handle) = worker_handles.remove(&id) {
            let report = match handle.await {
                Ok(rep) => rep.to_json(),
                Err(e) => json!({
                    "agent_id": id,
                    "status": "failed",
                    "error": format!("worker task ended abnormally: {e}"),
                }),
            };
            notes.push(worker_report_note(&id, &report));
        }
    }
    notes
}

/// Waits for every background worker still running, for the end of the turn.
async fn drain_background_workers(
    cancel: &AtomicBool,
    worker_handles: &mut std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    >,
) -> Vec<String> {
    let mut ids: Vec<String> = worker_handles.keys().cloned().collect();
    ids.sort();
    tracing::info!(
        n = ids.len(),
        "waiting for background workers before closing the turn"
    );
    let mut notes = Vec::new();
    for id in ids {
        if let WorkerWait::Done(report) =
            await_worker_report(cancel, worker_handles, &id, None).await
        {
            notes.push(worker_report_note(&id, &report));
        }
    }
    notes
}

#[allow(clippy::too_many_arguments)]
async fn execute_orchestration_tool(
    control: &str,
    surface_url: &str,
    host_token: Option<&str>,
    state: &Arc<Mutex<HostState>>,
    parent_cancel: &AtomicBool,
    cfg: &ModelConfig,
    all_openai_tools: &[Value],
    workspace_hint: &str,
    constraints_prompt: &str,
    worker_handles: &mut std::collections::HashMap<
        String,
        tokio::task::JoinHandle<crate::multiagent::WorkerReport>,
    >,
    name: &str,
    args: &Value,
) -> Value {
    use crate::multiagent::{
        sync_control_lease, worker_max_rounds, AgentRole, AgentRunStatus, AgentSummary,
        LeaseSyncOutcome, MAX_CONCURRENT_WORKERS,
    };

    match name {
        "spawn_agent" => {
            let role_raw = args.get("role").and_then(Value::as_str).unwrap_or("");
            let Some(role) = AgentRole::parse(role_raw).filter(|r| *r != AgentRole::Coordinator)
            else {
                return json!({
                    "ok": false,
                    "error": "invalid_role",
                    "detail": "role must be one of debugger, researcher, editor, verifier",
                });
            };
            let task = args
                .get("task")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if task.is_empty() {
                return json!({ "ok": false, "error": "task_required" });
            }
            let want_lease = args
                .get("hold_debugger_lease")
                .and_then(Value::as_bool)
                .unwrap_or(role == AgentRole::Debugger);
            if want_lease && !role.can_hold_debugger_lease() {
                return json!({
                    "ok": false,
                    "error": "debugger_lease_role_forbidden",
                    "detail": "only role=debugger may hold the exclusive debugger lease",
                });
            }
            // No round budget: the worker runs until it answers. This is only the
            // runaway ceiling.
            let max_rounds = worker_max_rounds();
            let background = spawn_is_background(args);
            let use_fast = match args.get("model_tier").and_then(Value::as_str) {
                Some("fast") => true,
                Some("primary") => false,
                _ => role.defaults_to_fast_model(),
            };
            let worker_cfg = if use_fast && cfg.uses_distinct_fast_model() {
                cfg.with_mechanical_model()
            } else {
                cfg.clone()
            };

            let (worker_id, worker_cancel, parent_cancel_arc, turn_id, coord_meta_id) = {
                let mut st = state.lock().await;
                let turn_id = st.run.turn_id.clone();
                let parent_arc = Arc::clone(&st.cancel);
                let mut reg = st.multiagent.lock().unwrap_or_else(|e| e.into_inner());
                let coord_meta_id = reg.coordinator_id().to_string();
                if reg.active_worker_count() >= MAX_CONCURRENT_WORKERS {
                    return json!({
                        "ok": false,
                        "error": "max_concurrent_workers_reached",
                        "limit": MAX_CONCURRENT_WORKERS,
                    });
                }
                if role == AgentRole::Debugger && reg.has_active_debugger_worker() {
                    return json!({
                        "ok": false,
                        "error": "debugger_worker_already_active",
                        "detail": "at most one debugger worker may be active at a time",
                    });
                }
                let worker_id = reg.next_worker_id(role);
                if want_lease {
                    if let Err(e) = reg.handoff_debugger_lease(Some(&coord_meta_id), &worker_id) {
                        return json!({
                            "ok": false,
                            "error": "debugger_lease_held",
                            "detail": e,
                            "holder": reg.debugger_holder(),
                        });
                    }
                }
                if role == AgentRole::Editor {
                    if let Err(e) = reg.acquire_workspace_write(&worker_id) {
                        if want_lease {
                            let _ = reg.release_debugger_to(&worker_id, Some(&coord_meta_id));
                        }
                        return json!({
                            "ok": false,
                            "error": "workspace_write_lease_held",
                            "detail": e,
                        });
                    }
                }
                let wcancel = Arc::new(AtomicBool::new(false));
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let summary_preview: String = task.chars().take(120).collect();
                reg.register_worker(
                    AgentSummary {
                        agent_id: worker_id.clone(),
                        role,
                        status: AgentRunStatus::Running,
                        task_summary: summary_preview,
                        holds_debugger_lease: want_lease,
                        active_tool: None,
                        rounds_used: 0,
                        rounds_budget: max_rounds,
                        started_at_ms: now,
                        finished_at_ms: None,
                        summary: None,
                        error: None,
                        touched_files: Vec::new(),
                        evidence_node_ids: Vec::new(),
                        stop_reason: None,
                        partial: false,
                        prompt_tokens: 0,
                    },
                    Arc::clone(&wcancel),
                );
                drop(reg);
                publish_run(&mut st, None);
                (worker_id, wcancel, parent_arc, turn_id, coord_meta_id)
            };

            if want_lease {
                if let LeaseSyncOutcome::Rejected(status, detail) = sync_control_lease(
                    surface_url,
                    host_token,
                    json!({
                        "action": "handoff",
                        "from_agent_id": coord_meta_id,
                        "to_agent_id": worker_id,
                        "turn_id": turn_id,
                    }),
                )
                .await
                {
                    let mut st = state.lock().await;
                    if let Ok(mut reg) = st.multiagent.lock() {
                        reg.release_workspace_write(&worker_id);
                        let _ = reg.release_debugger_to(&worker_id, Some(&coord_meta_id));
                        reg.finish_worker(
                            &worker_id,
                            AgentRunStatus::Failed,
                            None,
                            Some(format!("control lease rejected ({status})")),
                            0,
                            Vec::new(),
                            Vec::new(),
                        );
                    }
                    publish_run(&mut st, None);
                    return json!({
                        "ok": false,
                        "error": "control_lease_rejected",
                        "status": status,
                        "detail": detail,
                    });
                }
            }

            let handle = crate::multiagent::spawn_worker_task(
                control.to_string(),
                surface_url.to_string(),
                host_token.map(str::to_string),
                Arc::clone(state),
                parent_cancel_arc,
                worker_cancel,
                worker_cfg,
                all_openai_tools.to_vec(),
                worker_id.clone(),
                role,
                task,
                want_lease,
                max_rounds,
                workspace_hint.to_string(),
                constraints_prompt.to_string(),
            );
            worker_handles.insert(worker_id.clone(), handle);
            let started = json!({
                "ok": true,
                "agent_id": worker_id,
                "role": role.as_str(),
                "holds_debugger_lease": want_lease,
                "background": background,
                "status": "running",
            });
            if background {
                started
            } else {
                finish_foreground_spawn(parent_cancel, worker_handles, started).await
            }
        }
        "wait_agents" => {
            let ids: Vec<String> = args
                .get("agent_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            // No timeout means "until they finish". A timeout never cancels a worker.
            let timeout = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .map(Duration::from_secs);
            let until = timeout.map(|t| std::time::Instant::now() + t);
            let mut reports: Vec<Value> = Vec::new();
            for id in ids {
                if parent_cancel.load(Ordering::SeqCst) {
                    break;
                }
                let left = until.map(|u| u.saturating_duration_since(std::time::Instant::now()));
                match await_worker_report(parent_cancel, worker_handles, &id, left).await {
                    WorkerWait::Done(report) => reports.push(report),
                    WorkerWait::Running | WorkerWait::Missing => {
                        let st = state.lock().await;
                        let existing = st.multiagent.lock().ok().and_then(|reg| {
                            reg.snapshot_agents().into_iter().find(|a| a.agent_id == id)
                        });
                        match existing {
                            Some(a) => reports.push(json!(a)),
                            None => reports.push(json!({
                                "agent_id": id,
                                "status": "not_found",
                            })),
                        }
                    }
                }
            }
            let holder = state
                .lock()
                .await
                .multiagent
                .lock()
                .ok()
                .and_then(|r| r.debugger_holder().map(str::to_string));
            json!({
                "ok": true,
                "reports": reports,
                "debugger_lease_holder": holder,
            })
        }
        "cancel_agent" => {
            let id = args
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let (existed, held_lease_before) = {
                let st = state.lock().await;
                let res = st
                    .multiagent
                    .lock()
                    .map(|mut r| (r.cancel_one(&id), r.holds_debugger_lease(&id)))
                    .unwrap_or((false, false));
                res
            };
            // If the worker holds the debugger lease, interrupt any live `continue` so it unwinds.
            if held_lease_before {
                let _ = crate::control_debug(
                    surface_url,
                    host_token,
                    "/api/debug/interrupt",
                    "cancel_agent",
                )
                .await;
            }
            // Wait for the worker task to finish (abort + await if grace window expires) BEFORE
            // releasing the workspace write slot or debugger lease so no write can overlap.
            let mut partial_report: Option<Value> = None;
            if let Some(mut handle) = worker_handles.remove(&id) {
                match tokio::time::timeout(Duration::from_secs(5), &mut handle).await {
                    Ok(Ok(rep)) => partial_report = Some(rep.to_json()),
                    Ok(Err(_)) => {}
                    Err(_) => {
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            }
            let (handed_back, coord_meta_id, turn_id) = {
                let mut st = state.lock().await;
                let mut reg = st.multiagent.lock().unwrap_or_else(|e| e.into_inner());
                let coord = reg.coordinator_id().to_string();
                let had_lease = reg.holds_debugger_lease(&id);
                reg.release_workspace_write(&id);
                if had_lease {
                    let _ = reg.release_debugger_to(&id, Some(&coord));
                }
                drop(reg);
                publish_run(&mut st, None);
                (had_lease, coord, st.run.turn_id.clone())
            };
            if handed_back {
                let _ = sync_control_lease(
                    surface_url,
                    host_token,
                    json!({
                        "action": "handoff",
                        "from_agent_id": id,
                        "to_agent_id": coord_meta_id,
                        "turn_id": turn_id,
                    }),
                )
                .await;
            }
            json!({
                "ok": existed,
                "agent_id": id,
                "status": if existed { "cancelled" } else { "not_found" },
                "report": partial_report,
            })
        }
        "handoff_debugger_lease" => {
            let to = args
                .get("to_agent_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let (result, from_wire, to_wire, turn_id) = {
                let mut st = state.lock().await;
                let turn_id = st.run.turn_id.clone();
                let mut reg = st.multiagent.lock().unwrap_or_else(|e| e.into_inner());
                let Some(role) = reg.agent_role(to) else {
                    return json!({
                        "ok": false,
                        "error": "unknown_agent_id",
                        "to_agent_id": to,
                    });
                };
                if !role.can_hold_debugger_lease() {
                    return json!({
                        "ok": false,
                        "error": "debugger_lease_role_forbidden",
                        "to_agent_id": to,
                        "role": role.as_str(),
                    });
                }
                let prev = reg.debugger_holder().map(str::to_string);
                let resolved_to = reg.resolve_agent_id(to);
                match reg.handoff_debugger_lease(prev.as_deref(), &resolved_to) {
                    Ok(lease) => {
                        drop(reg);
                        publish_run(&mut st, None);
                        (
                            json!({ "ok": true, "lease": lease }),
                            prev,
                            Some(resolved_to),
                            turn_id,
                        )
                    }
                    Err(e) => (json!({ "ok": false, "error": e }), None, None, turn_id),
                }
            };
            if let Some(tw) = to_wire {
                if let LeaseSyncOutcome::Rejected(status, detail) = sync_control_lease(
                    surface_url,
                    host_token,
                    json!({
                        "action": "handoff",
                        "from_agent_id": from_wire,
                        "to_agent_id": tw,
                        "turn_id": turn_id,
                    }),
                )
                .await
                {
                    if let Some(prev_holder) = from_wire {
                        let mut st = state.lock().await;
                        if let Ok(mut reg) = st.multiagent.lock() {
                            let _ = reg.handoff_debugger_lease(Some(&tw), &prev_holder);
                        }
                        publish_run(&mut st, None);
                    }
                    return json!({
                        "ok": false,
                        "error": "control_lease_rejected",
                        "status": status,
                        "detail": detail,
                    });
                }
            }
            result
        }
        other => json!({ "ok": false, "error": format!("unknown orchestration tool: {other}") }),
    }
}

async fn update_debugger_from_tool(
    state: &Arc<Mutex<HostState>>,
    name: &str,
    args: &Value,
    result: &Value,
) {
    let skipped = result.get("skipped").and_then(|x| x.as_bool()) == Some(true);
    if skipped {
        return;
    }
    let surface_url = {
        let mut st = state.lock().await;
        match name {
            "launch" | "attach" => {
                let err = result.get("error").is_some();
                if !err {
                    st.debugger.attached = true;
                    if let Some(pid) = result
                        .get("pid")
                        .and_then(|v| v.as_u64())
                        .or_else(|| result.get("pid").and_then(|v| v.as_i64()).map(|i| i as u64))
                    {
                        st.debugger.pid = Some(pid);
                    }
                    if let Some(bin) = args
                        .get("binary")
                        .and_then(|v| v.as_str())
                        .or_else(|| result.get("binary").and_then(|v| v.as_str()))
                    {
                        st.debugger.binary = Some(bin.to_string());
                    }
                    st.debugger.stop = result
                        .get("stop_reason")
                        .and_then(|v| v.as_str())
                        .or_else(|| result.get("status").and_then(|v| v.as_str()))
                        .map(str::to_string)
                        .or_else(|| Some("attached".into()));
                }
            }
            "stop" | "continue" | "step" | "step_over" | "step_out" | "run_to" | "get_regs" => {
                if st.debugger.attached {
                    if let Some(pid) = result.get("pid").and_then(|v| v.as_u64()) {
                        st.debugger.pid = Some(pid);
                    }
                    if let Some(stop) = result
                        .get("stop_reason")
                        .and_then(|v| v.as_str())
                        .or_else(|| result.get("status").and_then(|v| v.as_str()))
                    {
                        st.debugger.stop = Some(stop.to_string());
                    }
                }
            }
            "reset" | "detach" => {
                st.debugger = crate::DebuggerBrief::default();
            }
            _ => {}
        }
        if matches!(
            name,
            "launch"
                | "attach"
                | "reset"
                | "detach"
                | "stop"
                | "continue"
                | "step"
                | "step_over"
                | "step_out"
                | "run_to"
        ) {
            Some(st.surface_url.clone())
        } else {
            None
        }
    };
    if let Some(base) = surface_url {
        if let Some((count, ids)) = review_client::fetch_live_targets(&base).await {
            let mut st = state.lock().await;
            st.live_targets_count = Some(count);
            st.live_target_ids = ids;
        }
    }
}

async fn maybe_spawn_speculative(
    state: &Arc<Mutex<HostState>>,
    speculative: &mut Option<SpeculativeRebuild>,
    last_build_args: Option<&Value>,
    stats: &mut TurnStats,
) {
    let Some(args) = last_build_args.cloned() else {
        return;
    };
    if let Some(prev) = speculative.take() {
        prev.handle.abort();
    }
    let prepared = {
        let st = state.lock().await;
        if crate::facts::is_tool_detached(&st, "exec_build") {
            return;
        }
        st.project.as_ref().and_then(|p| {
            let root = PathBuf::from(&p.workspace_path);
            let profile = toolchain::ToolchainProfile::parse(&p.toolchain).ok()?;
            Some((root, profile))
        })
    };
    let Some((root, profile)) = prepared else {
        return;
    };
    let args_for_task = args.clone();
    let handle =
        tokio::spawn(async move { toolchain::exec_build(&root, profile, &args_for_task).await });
    *speculative = Some(SpeculativeRebuild { args, handle });
    stats.speculative_rebuilds = stats.speculative_rebuilds.saturating_add(1);
    {
        let mut st = state.lock().await;
        st.speculative_rebuilds = stats.speculative_rebuilds;
    }
    tracing::info!("speculative rebuild started after promote");
}

#[allow(clippy::too_many_arguments)]
async fn record_completed_build(
    state: &Arc<Mutex<HostState>>,
    args: &Value,
    result: &Value,
    turn_tools: &mut Vec<String>,
    last_build: &mut Option<Value>,
    last_bin: &mut Option<String>,
    stats: &mut TurnStats,
    joined_speculative: bool,
) -> bool {
    let ok = result.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
    let build_ms = result.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let cache = result
        .get("cache")
        .and_then(|v| v.as_str())
        .unwrap_or("miss");
    note_build_result(stats, result);
    if joined_speculative {
        stats.speculative_rebuild_joined = stats.speculative_rebuild_joined.saturating_add(1);
    }
    turn_tools.push("exec_build".to_string());
    if ok {
        *last_build = Some(args.clone());
        if let Some(out) = args.get("output").and_then(|v| v.as_str()) {
            *last_bin = Some(out.to_string());
        } else if let Some(bin) = result.get("binary").and_then(|v| v.as_str()) {
            *last_bin = Some(bin.to_string());
        }
    }
    let summary = format!(
        "source={}, output={}, cache={cache}{}",
        args.get("source").and_then(|v| v.as_str()).unwrap_or("-"),
        args.get("output").and_then(|v| v.as_str()).unwrap_or("-"),
        if joined_speculative {
            ", speculative"
        } else {
            ""
        }
    );
    // A speculative build ran before the turn asked for it: the one-shot form, for the
    // coordinator whose turn joined it.
    let agent = crate::host_ops::coordinator_id(state).await;
    emit_host_op_as("exec_build", &summary, ok, None, build_ms, agent).await;
    {
        let mut st = state.lock().await;
        st.push_board_op("exec_build", ok, build_ms);
        st.ops_started = st.ops_started.saturating_add(1);
        st.last_build_ms = stats.last_build_ms;
        st.last_build_cache = stats.last_build_cache.clone();
        st.build_cache_hits = stats.build_cache_hits;
        st.build_cache_misses = stats.build_cache_misses;
        st.rebuilds_this_turn = stats.rebuilds_this_turn;
        st.speculative_rebuilds = stats.speculative_rebuilds;
        st.speculative_rebuild_joined = stats.speculative_rebuild_joined;
        if let Some(ref b) = *last_build {
            st.last_build_args = Some(b.clone());
        }
        if let Some(ref p) = *last_bin {
            st.last_run_binary_path = Some(p.clone());
        }
    }
    stats.ops = stats.ops.saturating_add(1);
    stats.host_local_mechanical_ops = stats.host_local_mechanical_ops.saturating_add(1);
    note_rounds(state, stats).await;
    ok
}

#[allow(clippy::too_many_arguments)]
async fn host_local_exec_one(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    mut client: Option<&mut McpClient>,
    name: &str,
    args: Value,
    turn_tools: &mut Vec<String>,
    saw_ww: &mut bool,
    rb_ok: &mut Option<bool>,
    last_build: &mut Option<Value>,
    last_bin: &mut Option<String>,
    stats: &mut TurnStats,
) -> Result<bool> {
    if crate::facts::is_tool_detached(&*state.lock().await, name) {
        tracing::info!(
            tool = name,
            "host-local hot path skipped: detached in Facts"
        );
        return Ok(false);
    }
    let inspect = InspectFreshness {
        live: true,
        last_launch_binary: None,
        inspect_done: true,
    };
    let (call_id, name, result, board_ok, _, _, _skipped) = execute_one_tool(
        control,
        state,
        cancel,
        client.as_deref_mut(),
        format!("host_local_{}", stats.ops + 1),
        name.to_string(),
        args.clone(),
        None,
        &inspect,
        None,
        stats.model_rounds,
    )
    .await?;
    turn_tools.push(name.clone());
    settle_project_tool(&name, &result, turn_tools);
    if provider::is_workspace_write_tool(&name) {
        *saw_ww = true;
        *rb_ok = None;
    } else if name == "exec_build" {
        note_build_result(stats, &result);
        let ok = result.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
        if ok {
            *last_build = Some(args.clone());
            if let Some(out) = args.get("output").and_then(|v| v.as_str()) {
                *last_bin = Some(out.to_string());
            }
        }
    } else if name == "run_binary" {
        if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
            *last_bin = Some(path.to_string());
        }
        note_verify(turn_tools, *saw_ww, rb_ok, &name, &result);
        if let Some(c) = client {
            record_run_outcome(c, *saw_ww, &args, &result).await;
        }
    }
    update_debugger_from_tool(state, &name, &args, &result).await;
    let duration_ms = result.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    // Its host op is posted by `execute_one_tool` (#855).
    {
        let mut st = state.lock().await;
        st.push_board_op(&name, board_ok, duration_ms);
        st.ops_started = st.ops_started.saturating_add(1);
        if name == "exec_build" {
            st.last_build_ms = stats.last_build_ms;
            st.last_build_cache = stats.last_build_cache.clone();
            st.build_cache_hits = stats.build_cache_hits;
            st.build_cache_misses = stats.build_cache_misses;
            st.rebuilds_this_turn = stats.rebuilds_this_turn;
        }
        if let Some(ref b) = *last_build {
            st.last_build_args = Some(b.clone());
        }
        if let Some(ref p) = *last_bin {
            st.last_run_binary_path = Some(p.clone());
        }
        if name == "run_binary" {
            st.last_run_binary_args = Some(args.clone());
        }
    }
    stats.ops = stats.ops.saturating_add(1);
    stats.host_local_mechanical_ops = stats.host_local_mechanical_ops.saturating_add(1);
    note_rounds(state, stats).await;
    // Do not inject tool_result into the LLM transcript (no matching assistant
    // tool_calls). Board + turn_tools already record the mechanical step.
    let _ = (call_id, result);
    Ok(board_ok)
}

#[allow(clippy::too_many_arguments)]
async fn verify_run_args(state: &Arc<Mutex<HostState>>, last_bin: &Option<String>) -> Value {
    let st = state.lock().await;
    if let Some(args) = st.last_run_binary_args.clone() {
        return args;
    }
    json!({ "path": last_bin.clone().unwrap_or_else(|| "a.out".into()) })
}

#[allow(clippy::too_many_arguments)]
async fn run_host_local_mechanical(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    mut client: Option<&mut McpClient>,
    action: &provider::HostLocalAction,
    turn_tools: &mut Vec<String>,
    saw_ww: &mut bool,
    rb_ok: &mut Option<bool>,
    last_build: &mut Option<Value>,
    last_bin: &mut Option<String>,
    messages: &mut Vec<ChatMsg>,
    stats: &mut TurnStats,
    speculative: &mut Option<SpeculativeRebuild>,
    inject_user_note: bool,
) -> Result<u32> {
    let mut did = 0u32;

    match action {
        provider::HostLocalAction::RebuildVerifyProject => {
            if let Some(build_args) = last_build.clone() {
                let mut used_speculative = false;
                if let Some(mut spec) = speculative.take() {
                    if build_args_equivalent(&spec.args, &build_args) {
                        match (&mut spec.handle).await {
                            Ok(Ok(result)) => {
                                let ok = record_completed_build(
                                    state,
                                    &build_args,
                                    &result,
                                    turn_tools,
                                    last_build,
                                    last_bin,
                                    stats,
                                    true,
                                )
                                .await;
                                used_speculative = true;
                                did += 1;
                                if ok && last_bin.is_some() {
                                    let run_args = verify_run_args(state, last_bin).await;
                                    let _ = host_local_exec_one(
                                        control,
                                        state,
                                        cancel,
                                        client.as_deref_mut(),
                                        "run_binary",
                                        run_args,
                                        turn_tools,
                                        saw_ww,
                                        rb_ok,
                                        last_build,
                                        last_bin,
                                        stats,
                                    )
                                    .await?;
                                    did += 1;
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("speculative rebuild failed: {e:#}");
                            }
                            Err(e) => {
                                tracing::warn!("speculative rebuild join error: {e}");
                            }
                        }
                    } else {
                        spec.handle.abort();
                    }
                }
                if !used_speculative {
                    let ok = host_local_exec_one(
                        control,
                        state,
                        cancel,
                        client.as_deref_mut(),
                        "exec_build",
                        build_args,
                        turn_tools,
                        saw_ww,
                        rb_ok,
                        last_build,
                        last_bin,
                        stats,
                    )
                    .await?;
                    did += 1;
                    if ok && last_bin.is_some() {
                        let run_args = verify_run_args(state, last_bin).await;
                        let _ = host_local_exec_one(
                            control,
                            state,
                            cancel,
                            client.as_deref_mut(),
                            "run_binary",
                            run_args,
                            turn_tools,
                            saw_ww,
                            rb_ok,
                            last_build,
                            last_bin,
                            stats,
                        )
                        .await?;
                        did += 1;
                    }
                }
            }
            if *rb_ok == Some(true) && !turn_tools.iter().any(|t| t == "project") {
                let _ = host_local_exec_one(
                    control,
                    state,
                    cancel,
                    client.as_deref_mut(),
                    "project",
                    json!({}),
                    turn_tools,
                    saw_ww,
                    rb_ok,
                    last_build,
                    last_bin,
                    stats,
                )
                .await?;
                did += 1;
            }
        }
        provider::HostLocalAction::VerifyProject => {
            if let Some(prev) = speculative.take() {
                prev.handle.abort();
            }
            if last_bin.is_some() {
                let run_args = verify_run_args(state, last_bin).await;
                let _ = host_local_exec_one(
                    control,
                    state,
                    cancel,
                    client.as_deref_mut(),
                    "run_binary",
                    run_args,
                    turn_tools,
                    saw_ww,
                    rb_ok,
                    last_build,
                    last_bin,
                    stats,
                )
                .await?;
                did += 1;
            }
            if *rb_ok == Some(true) && !turn_tools.iter().any(|t| t == "project") {
                let _ = host_local_exec_one(
                    control,
                    state,
                    cancel,
                    client.as_deref_mut(),
                    "project",
                    json!({}),
                    turn_tools,
                    saw_ww,
                    rb_ok,
                    last_build,
                    last_bin,
                    stats,
                )
                .await?;
                did += 1;
            }
        }
        provider::HostLocalAction::ProjectOnly => {
            if let Some(prev) = speculative.take() {
                prev.handle.abort();
            }
            let _ = host_local_exec_one(
                control,
                state,
                cancel,
                client,
                "project",
                json!({}),
                turn_tools,
                saw_ww,
                rb_ok,
                last_build,
                last_bin,
                stats,
            )
            .await?;
            did += 1;
        }
    }
    // P4: when the caller will break the model loop, skip the note that invites
    // another LLM round for a "short final reply".
    if did > 0 && inject_user_note {
        messages.push(ChatMsg::user(format!(
            "Host-local policy ran {did} mechanical step(s) (rebuild/golden/project) without an LLM round. \
             Do not repeat them unless golden failed. Prefer a short final reply."
        )));
    }
    Ok(did)
}

#[allow(clippy::too_many_arguments)]
const RESOLUTION_REQUIRED: &str = "project needs a resolution: {\"cause\": the root cause (name the variable that actually drives the symptom, and any stated cause that was only correlated), \"ground_truth\": the correct value or behaviour and how you established it independently of the code under test, \"before_after\": [measurements before and after the fix], \"ruled_out\": [hypotheses tested and rejected], \"notes\": caveats, and why any expected value in your checks differs from the ground truth}. Call project again with it.";

/// Before `project` reaches control: a live model must state a resolution (cause and
/// ground truth at least), and the turn's sweep traces join the evidence. Returns an
/// error for the model when the resolution is missing.
async fn prepare_project_args(state: &Arc<Mutex<HostState>>, args: &mut Value) -> Option<String> {
    let mut st = state.lock().await;
    let filled = |key: &str| {
        args.get("resolution")
            .and_then(|r| r.get(key))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    if st.model.kind == provider::ProviderKind::OpenaiCompatible
        && !(filled("cause") && filled("ground_truth"))
    {
        return Some(RESOLUTION_REQUIRED.to_string());
    }
    if !st.turn_sweep_evidence.is_empty() {
        if let Some(obj) = args.as_object_mut() {
            let ids = obj.entry("evidence_node_ids").or_insert_with(|| json!([]));
            if let Some(list) = ids.as_array_mut() {
                for id in &st.turn_sweep_evidence {
                    if !list.iter().any(|v| v.as_str() == Some(id)) {
                        list.push(json!(id));
                    }
                }
            }
        }
    }
    st.turn_resolution = args.get("resolution").cloned();
    None
}

/// Record a sweep's result as a Trace node in control, so it backs the revision.
async fn record_sweep_evidence(
    control: &str,
    cancel: &AtomicBool,
    client: Option<&mut McpClient>,
    sweep: &Value,
) -> Option<String> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let command = sweep["command"].as_str().unwrap_or("");
    let mut effects = Vec::new();
    if let Some(by) = sweep["by_param"].as_object() {
        for (param, a) in by {
            let verdict = if a["changes_value"].as_bool() == Some(true) {
                "changes the value"
            } else {
                "does not change the value"
            };
            effects.push(format!("{param} {verdict}"));
        }
    }
    let summary: String = format!(
        "sweep `{}`: {}; values {}",
        command.chars().take(120).collect::<String>(),
        effects.join(", "),
        sweep["distinct_values"]
    )
    .chars()
    .take(400)
    .collect();
    let table: Vec<Value> = sweep["table"]
        .as_array()
        .map(|t| t.iter().take(32).cloned().collect())
        .unwrap_or_default();
    let args = json!({
        "key": format!("sweep-{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
        "summary": summary,
        "events": {
            "command": command,
            "by_param": sweep["by_param"],
            "distinct_values": sweep["distinct_values"],
            "nondeterministic": sweep["nondeterministic"],
            "table": table,
        },
    });
    let result = match client {
        Some(c) => c.tool_with_meta("record_trace", args, None).await,
        None => match mcp_handshake(control, cancel).await {
            Ok((mut c, _)) => c.tool_with_meta("record_trace", args, None).await,
            Err(e) => Err(e),
        },
    };
    match result {
        Ok(v) => {
            let id = mcp_result_str(&v, "node_id");
            if id.is_none() {
                tracing::warn!("sweep evidence: record_trace returned no node_id");
            }
            id
        }
        Err(e) => {
            tracing::warn!("sweep evidence not recorded: {e:#}");
            None
        }
    }
}

/// A string field of an MCP `tools/call` result: top level, `structuredContent`, or the
/// JSON text in `content[0]` (control returns the last two).
fn mcp_result_str(result: &Value, key: &str) -> Option<String> {
    let direct = result
        .get(key)
        .or_else(|| result.get("structuredContent").and_then(|s| s.get(key)))
        .and_then(Value::as_str)
        .map(str::to_string);
    direct.or_else(|| {
        let text = result.pointer("/content/0/text")?.as_str()?;
        let parsed: Value = serde_json::from_str(text).ok()?;
        parsed.get(key)?.as_str().map(str::to_string)
    })
}

/// Closing chat message from a `project` resolution (markdown, ASCII only).
fn resolution_closing(res: &Value) -> Option<String> {
    let text = |k: &str| {
        res.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let list = |k: &str| -> Vec<String> {
        match res.get(k) {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_string()],
            _ => Vec::new(),
        }
    };
    let cause = text("cause")?;
    let mut out = format!("**Resolution** (proposed for review)\n\n- **Cause:** {cause}");
    if let Some(g) = text("ground_truth") {
        out.push_str(&format!("\n- **Ground truth:** {g}"));
    }
    let rows = list("before_after");
    if !rows.is_empty() {
        out.push_str("\n- **Before / after:**");
        for r in rows {
            out.push_str(&format!("\n  - {r}"));
        }
    }
    let ruled = list("ruled_out");
    if !ruled.is_empty() {
        out.push_str("\n- **Ruled out:**");
        for r in ruled {
            out.push_str(&format!("\n  - {r}"));
        }
    }
    if let Some(n) = text("notes") {
        out.push_str(&format!("\n- **Notes:** {n}"));
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
/// What `execute_one_tool` returns: call id, tool, result, ok, error, args summary, skipped.
type ToolOutcome = (String, String, Value, bool, Option<String>, String, bool);

/// Run one tool call and post its host op (#855). A host-local or external MCP tool the
/// call ran posts `phase: "started"` before it runs and `"ended"` after
/// (`crate::host_ops`); a host-local call answered without running (detached, the todo
/// list, `ask_user`, a skip at the gate) posts the one-shot form, as before. Both carry
/// the coordinator's agent id.
#[allow(clippy::too_many_arguments)]
async fn execute_one_tool(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    client: Option<&mut McpClient>,
    call_id: String,
    name: String,
    args: Value,
    extra_content: Option<Value>,
    inspect: &InspectFreshness,
    assistant_msg_id: Option<u64>,
    round: u32,
) -> Result<ToolOutcome> {
    let mut phased = false;
    let out = execute_one_tool_inner(
        control,
        state,
        cancel,
        client,
        call_id,
        name,
        args,
        extra_content,
        inspect,
        assistant_msg_id,
        round,
        &mut phased,
    )
    .await?;
    let (_, name, result, ok, err, summary, skipped) = &out;
    if !phased && !skipped && provider::is_host_local_tool(name) {
        let duration_ms = result
            .get("build_ms")
            .or_else(|| result.get("duration_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let agent = crate::host_ops::coordinator_id(state).await;
        emit_host_op_as(name, summary, *ok, err.as_deref(), duration_ms, agent).await;
    }
    Ok(out)
}

/// `execute_one_tool` for a coordinator call with no model message, for tests.
#[cfg(test)]
pub(crate) async fn execute_one_tool_for_test(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    name: &str,
    args: Value,
) -> Result<ToolOutcome> {
    execute_one_tool(
        "127.0.0.1:1",
        state,
        cancel,
        None,
        "call-test".into(),
        name.into(),
        args,
        None,
        &InspectFreshness::default(),
        None,
        0,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_one_tool_inner(
    control: &str,
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    client: Option<&mut McpClient>,
    call_id: String,
    name: String,
    args: Value,
    extra_content: Option<Value>,
    inspect: &InspectFreshness,
    assistant_msg_id: Option<u64>,
    round: u32,
    phased: &mut bool,
) -> Result<ToolOutcome> {
    if cancel.load(Ordering::SeqCst) {
        return Err(anyhow!("cancelled"));
    }

    if assistant_msg_id.is_some() {
        record_tool_step_start(
            state,
            assistant_msg_id,
            round,
            &call_id,
            &name,
            &args,
            extra_content,
        )
        .await;
    }

    if crate::facts::is_tool_detached(&*state.lock().await, &name) {
        let msg = crate::facts::tools::DETACHED_ERROR;
        let result = json!({ "ok": false, "error": msg, "tool": name });
        if assistant_msg_id.is_some() {
            record_tool_step_update(
                state,
                assistant_msg_id,
                &call_id,
                "error",
                Some(0),
                None,
                Some(msg.into()),
            )
            .await;
        }
        return Ok((
            call_id,
            name,
            result,
            false,
            Some(msg.into()),
            "-".into(),
            false,
        ));
    }

    // The todo list is the agent's own plan for the turn: no gate, no host op, no target.
    if name == crate::todos::TOOL_NAME {
        let (result, ok, err) = match crate::todos::parse(&args) {
            Ok(todos) => {
                let result = crate::todos::result(&todos);
                let mut st = state.lock().await;
                if let Some(m) = active_assistant_mut(&mut st, assistant_msg_id) {
                    m.todos = todos;
                    st.bump_chat_rev();
                    publish_chat_state(&mut st);
                }
                (result, true, None)
            }
            Err(e) => (
                json!({ "ok": false, "error": e, "tool": name }),
                false,
                Some(e),
            ),
        };
        if assistant_msg_id.is_some() {
            record_tool_step_update(
                state,
                assistant_msg_id,
                &call_id,
                if ok { "ok" } else { "error" },
                Some(0),
                None,
                err.clone(),
            )
            .await;
        }
        let summary = format!(
            "todos={}",
            args.get("todos")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        );
        return Ok((call_id, name, result, ok, err, summary, false));
    }

    // A question for the person (#166): the card shows in chat and the turn waits for the
    // answer (`POST /chat/answer` or a steer). Stop cancels the wait.
    if name == crate::ask_user::TOOL_NAME {
        let t0 = std::time::Instant::now();
        let summary = format!(
            "questions={}",
            args.get("questions")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        );
        let refuse = |e: String| {
            let result = json!({ "ok": false, "error": e, "tool": crate::ask_user::TOOL_NAME });
            (result, e)
        };
        let opened = match crate::ask_user::parse(&args) {
            Err(e) => Err(refuse(e)),
            Ok(questions) => {
                let mut st = state.lock().await;
                if st.pending_ask.is_some() {
                    Err(refuse("a question is already open".into()))
                } else if let Some(m) = active_assistant_mut(&mut st, assistant_msg_id) {
                    m.asks.push(crate::ask_user::AskCard {
                        call_id: call_id.clone(),
                        questions: questions.clone(),
                        answers: None,
                        cancelled: false,
                    });
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    st.pending_ask = Some(crate::PendingAsk {
                        call_id: call_id.clone(),
                        questions,
                        tx,
                    });
                    st.bump_chat_rev();
                    publish_chat_state(&mut st);
                    Ok(rx)
                } else {
                    Err(refuse("no chat message to ask in".into()))
                }
            }
        };
        let (result, ok, err) = match opened {
            Err((result, e)) => (result, false, Some(e)),
            Ok(rx) => {
                let answered =
                    cancellable(cancel, async { rx.await.map_err(|_| anyhow!("closed")) }).await;
                match answered {
                    Ok(answers) => (json!({ "answers": answers }), true, None),
                    Err(_) => {
                        let mut st = state.lock().await;
                        if st
                            .pending_ask
                            .as_ref()
                            .is_some_and(|p| p.call_id == call_id)
                        {
                            st.pending_ask = None;
                        }
                        if let Some(card) = st.ask_card_mut(&call_id) {
                            if card.is_open() {
                                card.cancelled = true;
                            }
                        }
                        st.bump_chat_rev();
                        publish_chat_state(&mut st);
                        (json!({ "cancelled": true }), true, None)
                    }
                }
            }
        };
        if assistant_msg_id.is_some() {
            record_tool_step_update(
                state,
                assistant_msg_id,
                &call_id,
                if ok { "ok" } else { "error" },
                Some(t0.elapsed().as_millis() as u64),
                None,
                err.clone(),
            )
            .await;
        }
        return Ok((call_id, name, result, ok, err, summary, false));
    }

    // A second launch or attach of the same live target is redundant.
    // get_regs, maps, and runtime_info each return their own payload.
    if provider::is_inspect_tool(&name) && inspect.live && inspect.inspect_done {
        let skip = match name.as_str() {
            "launch" => {
                let bin = args.get("binary").and_then(|v| v.as_str());
                matches!(
                    (&inspect.last_launch_binary, bin),
                    (Some(prev), Some(b)) if prev == b
                ) || (inspect.last_launch_binary.is_some() && bin.is_none())
            }
            "attach" => true,
            _ => false,
        };
        if skip {
            let summary = args
                .as_object()
                .map(|o| o.keys().take(4).cloned().collect::<Vec<_>>().join(","))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "-".into());
            let result = json!({
                "ok": true,
                "skipped": true,
                "reason": "inspect context fresh; reuse prior payload unless golden fails",
                "tool": name,
            });
            if assistant_msg_id.is_some() {
                record_tool_step_update(
                    state,
                    assistant_msg_id,
                    &call_id,
                    "skipped",
                    Some(0),
                    None,
                    Some("inspect context fresh".into()),
                )
                .await;
            }
            end_call(state, &name, None).await;
            return Ok((call_id, name, result, true, None, summary, true));
        }
    }

    let pass = gate(state, cancel, Boundary::Pre, Some(&name), Some(&args)).await?;
    if let GatePass::Deny(note) = pass {
        if assistant_msg_id.is_some() {
            let shown = if note.is_empty() {
                "denied by the person".to_string()
            } else {
                format!("denied by the person: {note}")
            };
            record_tool_step_update(
                state,
                assistant_msg_id,
                &call_id,
                "skipped",
                Some(0),
                None,
                preview_cap(&shown),
            )
            .await;
        }
        end_call(state, &name, None).await;
        let result = denied_result(&name, &note);
        return Ok((call_id, name, result, true, None, "-".into(), false));
    }
    if pass == GatePass::Skip {
        if assistant_msg_id.is_some() {
            record_tool_step_update(
                state,
                assistant_msg_id,
                &call_id,
                "skipped",
                Some(0),
                None,
                Some("human approved proposal".into()),
            )
            .await;
        }
        end_call(state, &name, None).await;
        let result = json!({
            "ok": false,
            "skipped": true,
            "reason": "human approved the proposal; the turn is ending",
            "tool": name,
        });
        return Ok((call_id, name, result, true, None, "-".into(), false));
    }
    let mut args = args;
    if name == "project" {
        if let Some(msg) = prepare_project_args(state, &mut args).await {
            if assistant_msg_id.is_some() {
                record_tool_step_update(
                    state,
                    assistant_msg_id,
                    &call_id,
                    "error",
                    Some(0),
                    None,
                    Some(msg.clone()),
                )
                .await;
            }
            let result = json!({ "ok": false, "error": msg, "tool": name });
            return Ok((call_id, name, result, false, Some(msg), "-".into(), false));
        }
    }
    begin_call(state, &name).await;

    let t0 = std::time::Instant::now();
    let host_op = if provider::is_host_local_tool(&name) || crate::mcp_ext::is_external(&name) {
        *phased = true;
        let agent = crate::host_ops::coordinator_id(state).await;
        Some(crate::host_ops::start(&name, &args, agent).await)
    } else {
        None
    };
    let args_for_op = host_op.as_ref().map(|_| args.clone());
    let (result, board_ok, board_err, args_summary) = if provider::is_host_local_tool(&name) {
        let summary = host_local_args_summary(&name, &args);
        let op_id = Some(call_id.as_str()).filter(|s| !s.is_empty());
        let work = run_host_local_tool(state, &name, &args, op_id, None);
        // Builds, runs, and network reads cancel promptly on Stop/Reset; a workspace write always lands whole.
        let outcome = if matches!(
            name.as_str(),
            "exec_build"
                | "exec_test"
                | "run_binary"
                | "web_fetch"
                | "github_read"
                | "terminal"
                | "terminal_input"
        ) {
            cancellable(cancel, work).await
        } else {
            work.await
        };
        match outcome {
            Ok(mut v) => {
                if matches!(name.as_str(), "terminal" | "terminal_input") {
                    await_human_answer(state, cancel, &name, &mut v).await?;
                }
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
                if name == "sweep" && ok {
                    if let Some(id) = record_sweep_evidence(control, cancel, client, &v).await {
                        state.lock().await.turn_sweep_evidence.push(id.clone());
                        v["evidence_node_id"] = json!(id);
                    }
                }
                (v, ok, None, summary)
            }
            Err(e) => {
                let msg = e.to_string();
                (
                    json!({ "ok": false, "error": msg.clone() }),
                    false,
                    Some(msg),
                    summary,
                )
            }
        }
    } else if crate::mcp_ext::is_external(&name) {
        // A project's own MCP server (#165); its output is the server's, not Petard's. Its
        // arguments are redacted before they become a summary (#855).
        let summary = crate::host_ops::external_summary(&args);
        match cancellable(cancel, async {
            Ok::<Value, anyhow::Error>(crate::mcp_ext::call(state, &name, args).await)
        })
        .await
        {
            Ok(v) => {
                let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let e = (!ok).then(|| {
                    v.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("the server reported an error")
                        .to_string()
                });
                (v, ok, e, summary)
            }
            Err(e) => {
                let msg = e.to_string();
                (
                    json!({ "ok": false, "error": msg.clone() }),
                    false,
                    Some(msg),
                    summary,
                )
            }
        }
    } else {
        let summary = args
            .as_object()
            .map(|o| o.keys().take(4).cloned().collect::<Vec<_>>().join(","))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".into());
        let meta = mcp_call_meta(state, &call_id).await;
        let call_result = if let Some(c) = client {
            c.tool_with_meta(&name, args, Some(meta)).await
        } else {
            let (mut c, _) = mcp_handshake(control, cancel).await?;
            c.tool_with_meta(&name, args, Some(meta)).await
        };
        match call_result {
            Ok(v) => (v, true, None, summary),
            Err(e) => {
                let msg = e.to_string();
                (json!({ "error": msg.clone() }), false, Some(msg), summary)
            }
        }
    };
    let duration_ms = t0.elapsed().as_millis() as u64;
    if let (Some(op), Some(a)) = (host_op, args_for_op.as_ref()) {
        op.end(a, &result, board_ok, board_err.as_deref()).await;
    }
    if assistant_msg_id.is_some() {
        let op_id = result
            .get("op_id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let output_preview = serde_json::to_string(&result)
            .ok()
            .and_then(|s| preview_cap(&s));
        record_full_output(state, assistant_msg_id, &call_id, &result).await;
        record_tool_step_update(
            state,
            assistant_msg_id,
            &call_id,
            if board_ok { "ok" } else { "error" },
            Some(duration_ms),
            op_id,
            output_preview,
        )
        .await;
    }
    end_call(state, &name, Some((&result, board_ok))).await;
    gate(state, cancel, Boundary::Post, Some(&name), None).await?;
    Ok((
        call_id,
        name,
        result,
        board_ok,
        board_err,
        args_summary,
        false,
    ))
}

pub(crate) fn host_local_args_summary(name: &str, args: &Value) -> String {
    match name {
        "workspace_read" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            match (
                args.get("start_line").and_then(|v| v.as_u64()),
                args.get("max_lines").and_then(|v| v.as_u64()),
            ) {
                (Some(s), Some(m)) => format!("path={path}, lines={s}+{m}"),
                (Some(s), None) => format!("path={path}, start_line={s}"),
                (None, Some(m)) => format!("path={path}, max_lines={m}"),
                (None, None) => format!("path={path}"),
            }
        }
        "workspace_write" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let n = args
                .get("content")
                .and_then(|v| v.as_str())
                .map(|s| s.len())
                .unwrap_or(0);
            format!("path={path}, bytes={n}")
        }
        "workspace_patch" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let old_n = args
                .get("old_string")
                .and_then(|v| v.as_str())
                .map(|s| s.len())
                .unwrap_or(0);
            let new_n = args
                .get("new_string")
                .and_then(|v| v.as_str())
                .map(|s| s.len())
                .unwrap_or(0);
            format!("path={path}, old={old_n}B, new={new_n}B")
        }
        "exec_build" => {
            let src = args.get("source").and_then(|v| v.as_str()).unwrap_or("-");
            let out = args.get("output").and_then(|v| v.as_str()).unwrap_or("-");
            format!("source={src}, output={out}")
        }
        "run_binary" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("-");
            format!("path={path}")
        }
        "exec_test" => exec_test_args_summary(args),
        "facts_read" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("-");
            format!("id={id}")
        }
        // URLs lose userinfo, query and fragment; commands their secret-looking words.
        "web_fetch" => {
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("-");
            crate::host_ops::clean_summary(&format!("url={url}"))
        }
        "github_read" => {
            if let Some(u) = args.get("url").and_then(|v| v.as_str()) {
                crate::host_ops::clean_summary(&format!("url={u}"))
            } else {
                let owner = args.get("owner").and_then(|v| v.as_str()).unwrap_or("-");
                let repo = args.get("repo").and_then(|v| v.as_str()).unwrap_or("-");
                let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("repo");
                match args.get("number").and_then(|v| v.as_u64()) {
                    Some(n) => format!("{owner}/{repo} {kind}#{n}"),
                    None => format!("{owner}/{repo} {kind}"),
                }
            }
        }
        "terminal_input" => {
            // The input itself stays out of the op log.
            let id = args
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            format!("session={id}")
        }
        "terminal" | "sweep" => {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("-");
            // The shared text redaction (it sees `Bearer x` whole, and leaves
            // `--max_tokens=4096` alone), and the argument one for what only it knows:
            // an attached password (`mysql -pX`). A second pass changes nothing (#887).
            // Credentials as separate arguments (`sshpass -p`, `curl -u`) by a
            // per-program table first: a spaced `-p` is no key in general (#887).
            let cmd = crate::host_ops::redact_cli_credentials(cmd);
            let cmd = crate::text_guard::redact_text(&cmd, 80);
            let red = crate::host_ops::redact_attached_passwords(&cmd);
            crate::host_ops::clean_summary(&format!("command={}", red.join(" ")))
        }
        _ => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            format!("path={path}")
        }
    }
}

pub fn exec_test_args_summary(args: &Value) -> String {
    let mut parts = vec![format!(
        "kind={}",
        args.get("kind").and_then(|v| v.as_str()).unwrap_or("test")
    )];
    for key in ["package", "filter"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
            parts.push(format!("{key}={v}"));
        }
    }
    for key in ["lib", "bins", "all_targets"] {
        if args.get(key).and_then(|v| v.as_bool()) == Some(true) {
            parts.push(key.to_string());
        }
    }
    if let Some(n) = args.get("skip").and_then(|v| v.as_array()).map(Vec::len) {
        parts.push(format!("skip={n}"));
    }
    parts.join(", ")
}

/// What a terminal command is, for Petard's push refusal (#979). No terminal command gets
/// a credential: the sandbox holds none (#1000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalGitCredential {
    /// Not a direct git network command.
    None,
    /// A direct `git fetch`, `pull`, `clone`, `ls-remote` or `submodule`: it runs, with no
    /// credential.
    Read,
    /// Refused before it runs: a direct `git push`. Petard holds no write credential.
    PushRefused,
}

fn terminal_git_credential(command: &str) -> TerminalGitCredential {
    match crate::terminal::git_network_invocation(command) {
        Some(git) if git.subcommand == "push" => TerminalGitCredential::PushRefused,
        Some(_) => TerminalGitCredential::Read,
        None => TerminalGitCredential::None,
    }
}

/// Told to the agent with a push refused before it ran, or with any failed command that
/// mentions one (#979).
pub(crate) const PUSH_NOTE: &str = "Petard holds no GitHub write credential, so nothing \
    in the sandbox can push. Changes leave the sandbox only through the person's Export of \
    an approved revision: propose the change for review (`project`) instead of pushing.";

/// A command that looks like it writes to a remote: `push`, `send-pack` or `gh pr create`
/// / `gh pr merge`, as a word, in any spelling the shell may run (`sh -c "git push"`, an
/// alias, `git -C x push`).
fn mentions_push(command: &str) -> bool {
    let lowered = command.to_ascii_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    words
        .iter()
        .any(|w| matches!(*w, "push" | "send-pack" | "receive-pack"))
        || words
            .windows(3)
            .any(|w| w[0] == "gh" && w[1] == "pr" && matches!(w[2], "create" | "merge"))
}

/// The refusal of a direct `git push`: it never runs, so it reaches no remote.
fn push_refusal() -> Value {
    json!({
        "ok": false,
        "error": "push_not_available",
        "exit_code": Value::Null,
        "stdout": "",
        "stderr": "",
        "note": PUSH_NOTE,
    })
}

/// Adds [`PUSH_NOTE`] to a terminal result whose command mentions a push and did not
/// succeed (failed, timed out or stopped at a credential prompt).
fn note_failed_push(command: &str, out: &mut Value) {
    let succeeded = out.get("exit_code").and_then(Value::as_i64) == Some(0);
    if mentions_push(command) && !succeeded {
        if let Some(map) = out.as_object_mut() {
            map.insert("note".into(), json!(PUSH_NOTE));
        }
    }
}

async fn run_host_local_tool(
    state: &Arc<Mutex<HostState>>,
    name: &str,
    args: &Value,
    op_id: Option<&str>,
    caller_agent_id: Option<&str>,
) -> Result<Value> {
    if name == "facts_read" {
        return crate::facts::read_tool(state, args).await;
    }
    if matches!(name, "workspace_write" | "workspace_patch") {
        let st = state.lock().await;
        if let Ok(reg) = st.multiagent.lock() {
            let caller = caller_agent_id.unwrap_or_else(|| reg.coordinator_id());
            if let Err(detail) = reg.can_write_workspace(caller) {
                return Ok(json!({
                    "ok": false,
                    "error": "workspace_write_locked",
                    "detail": detail,
                }));
            }
        };
    }
    if name == crate::web_fetch::TOOL_NAME {
        return crate::web_fetch::run_tool(args).await;
    }
    if name == crate::github::TOOL_NAME {
        let (store, api_base) = {
            let st = state.lock().await;
            (
                Arc::clone(&st.github_read_token),
                st.github_api_base.clone(),
            )
        };
        return crate::github::run_with_read_token(args, store, &api_base).await;
    }
    let st = state.lock().await;
    let root = workspace_fs::require_project_root(st.project.as_ref())?;
    match name {
        "workspace_list" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            workspace_fs::list_dir(&root, path)
        }
        "workspace_read" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("path required"))?;
            let start_line = match args.get("start_line") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| anyhow!("start_line must be a positive integer"))?
                        as usize,
                ),
            };
            let max_lines = match args.get("max_lines") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| anyhow!("max_lines must be a positive integer"))?
                        as usize,
                ),
            };
            workspace_fs::read_file_range(&root, path, start_line, max_lines)
        }
        "workspace_write" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("path required"))?;
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("content required"))?;
            let written = workspace_fs::write_file(&root, path, content)?;
            drop(st);
            let rel = written["path"].as_str().unwrap_or(path);
            let rationale = args.get("rationale").and_then(|v| v.as_str());
            crate::review_touch(state, rel, op_id, rationale).await;
            crate::context_index::kick(Arc::clone(state));
            Ok(written)
        }
        "workspace_patch" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("path required"))?;
            let old_string = args
                .get("old_string")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("old_string required"))?;
            let new_string = args
                .get("new_string")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("new_string required"))?;
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let patched =
                workspace_fs::patch_file(&root, path, old_string, new_string, replace_all)?;
            drop(st);
            let rel = patched["path"].as_str().unwrap_or(path);
            let rationale = args.get("rationale").and_then(|v| v.as_str());
            crate::review_touch(state, rel, op_id, rationale).await;
            crate::context_index::kick(Arc::clone(state));
            Ok(patched)
        }
        "exec_build" | "exec_test" | "run_binary" => {
            let profile = toolchain::ToolchainProfile::parse(
                st.project
                    .as_ref()
                    .map(|p| p.toolchain.as_str())
                    .unwrap_or("none"),
            )?;
            drop(st);
            match name {
                "exec_build" => toolchain::exec_build(&root, profile, args).await,
                "exec_test" => toolchain::exec_test(&root, profile, args).await,
                _ => toolchain::run_binary(&root, profile, args).await,
            }
        }
        "terminal" => {
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if terminal_git_credential(command) == TerminalGitCredential::PushRefused {
                return Ok(push_refusal());
            }
            let sessions = Arc::clone(&st.terminal_sessions);
            drop(st);
            let mut out = crate::terminal::run_tool(&root, args, Some(&sessions)).await?;
            note_failed_push(command, &mut out);
            Ok(out)
        }
        "terminal_input" => {
            let sessions = Arc::clone(&st.terminal_sessions);
            drop(st);
            crate::terminal_session::run_input_tool(&sessions, &root, args).await
        }
        "sweep" => {
            drop(st);
            crate::sweep::run_tool(&root, args).await
        }
        other => Err(anyhow!("not a host-local tool: {other}")),
    }
}

pub async fn emit_host_op_pub(
    tool: &str,
    args_summary: &str,
    ok: bool,
    error: Option<&str>,
    duration_ms: u64,
) {
    emit_host_op(tool, args_summary, ok, error, duration_ms).await;
}

async fn emit_host_op(
    tool: &str,
    args_summary: &str,
    ok: bool,
    error: Option<&str>,
    duration_ms: u64,
) {
    emit_host_op_as(tool, args_summary, ok, error, duration_ms, None).await;
}

/// The one-shot `/events/host_op` (after the tool finished), with the calling agent's id
/// when an agent called.
async fn emit_host_op_as(
    tool: &str,
    args_summary: &str,
    ok: bool,
    error: Option<&str>,
    duration_ms: u64,
    agent_id: Option<String>,
) {
    let mut body = json!({
        "tool": tool,
        "args_summary": crate::host_ops::clean_summary(args_summary),
        "ok": ok,
        "error": error.map(crate::host_ops::local_error),
        "duration_ms": duration_ms,
    });
    if let Some(a) = agent_id {
        body["agent_id"] = json!(a);
    }
    post_host_op(&body).await;
}

/// POST one body to control's `/events/host_op`, a host route, with the host token (a
/// failure is logged, never fatal).
pub(crate) async fn post_host_op(body: &Value) {
    let surface = crate::review_client::surface_url_from_env();
    let url = format!("{}/events/host_op", surface.trim_end_matches('/'));
    let token = crate::review_client::host_token_from_env();
    if let Err(e) = post_json_loopback(&url, body, token.as_deref(), HOST_OP_TIMEOUT).await {
        let tool = body.get("tool").and_then(Value::as_str).unwrap_or("-");
        tracing::warn!(%tool, "failed to emit host_op to board: {e:#}");
    }
}

/// How long a host op post may take: a stuck control must not stall the tool.
const HOST_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// POST `body` to `url` with `token` as the host token, giving up after `limit`.
pub(crate) async fn post_json_loopback(
    url: &str,
    body: &Value,
    token: Option<&str>,
    limit: std::time::Duration,
) -> Result<()> {
    tokio::time::timeout(limit, post_json_loopback_inner(url, body, token))
        .await
        .map_err(|_| anyhow!("timed out after {} ms", limit.as_millis()))?
}

async fn post_json_loopback_inner(url: &str, body: &Value, token: Option<&str>) -> Result<()> {
    let payload = serde_json::to_vec(body)?;
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("PETARD_SURFACE_URL must be http://…"))?;
    let (addr, path) = match rest.split_once('/') {
        Some((a, p)) => (a.to_string(), format!("/{p}")),
        None => (rest.to_string(), "/".into()),
    };
    let mut stream = TcpStream::connect(&addr)
        .await
        .map_err(|e| anyhow!("connect {addr}: {e}"))?;
    let auth = token
        .map(|t| format!("{}: {t}\r\n", crate::review_client::HOST_TOKEN_HEADER))
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 8192 {
            break;
        }
    }
    Ok(())
}

/// Publishes the turn's route; once it handed off, the running message names the primary
/// model (#378).
async fn sync_lane(
    state: &Arc<Mutex<HostState>>,
    lane: &crate::fast_lane::Lane,
    assistant_msg_id: Option<u64>,
    model: &str,
) {
    let mut st = state.lock().await;
    if st.lane == *lane {
        return;
    }
    st.lane = lane.clone();
    if lane.started {
        if let Some(msg) = assistant_msg_id.and_then(|id| st.chat_msg_mut(id)) {
            msg.model = Some(model.to_string());
        }
    }
}

async fn finish_turn(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    result: Result<TurnStats>,
    kind: &str,
    assistant_msg_id: Option<u64>,
    started_at: std::time::Instant,
) {
    let mut st = state.lock().await;
    st.last_turn_end = Some(std::time::Instant::now());
    // Capture before mutating `st.status`: if `run_stop` is in flight, never spawn a follow-up.
    if st.lane.started {
        tracing::info!(
            fast_rounds = st.lane.rounds,
            handoff = ?st.lane.handoff.as_ref().map(crate::fast_lane::Handoff::reason),
            "fast lane turn finished"
        );
    }
    let stopping = cancel.load(Ordering::SeqCst) || st.status == HostStatus::Stopping;
    let completed = result.is_ok();
    let elapsed_ms = started_at.elapsed().as_millis() as u64;
    let run_end = match &result {
        Ok(_) if stopping => RunState::Idle,
        Ok(_) if st.run.proposed => RunState::AwaitingReview,
        Ok(_) => RunState::Idle,
        Err(_) if stopping => RunState::Idle,
        Err(_) => RunState::Error,
    };
    if let Ok(stats) = &result {
        st.run.rounds.used = stats.model_rounds;
        st.run.rounds.host_local = stats.host_local_mechanical_ops;
    }
    match result {
        Ok(stats) => {
            st.turns_completed = st.turns_completed.saturating_add(1);
            st.last_model_rounds = stats.model_rounds;
            st.last_tool_loop_iterations = stats.tool_loop_iterations;
            st.skipped_redundant_inspects = stats.skipped_redundant_inspects;
            st.hot_path_nudges = stats.hot_path_nudges;
            st.fast_model_rounds = stats.fast_model_rounds;
            st.host_local_mechanical_ops = stats.host_local_mechanical_ops;
            st.last_context_pack_chars = stats.context_pack_chars;
            st.build_cache_hits = stats.build_cache_hits;
            st.build_cache_misses = stats.build_cache_misses;
            st.last_build_ms = stats.last_build_ms;
            st.last_build_cache = stats.last_build_cache.clone();
            st.speculative_rebuilds = stats.speculative_rebuilds;
            st.speculative_rebuild_joined = stats.speculative_rebuild_joined;
            st.rebuilds_this_turn = stats.rebuilds_this_turn;
            st.status = HostStatus::Idle;
            st.last_error = None;
            if let Some(placeholder) = active_assistant_mut(&mut st, assistant_msg_id) {
                if kind == "stub"
                    && (placeholder.text.starts_with("Running stub")
                        || placeholder.text.starts_with("Running model"))
                {
                    placeholder.text = format!(
                        "Stub turn complete ({} tool calls: reset/launch/get_regs/project/reset).",
                        stats.ops
                    );
                } else if placeholder.text.starts_with("Running stub")
                    || placeholder.text.starts_with("Running model")
                {
                    placeholder.text = format!("Turn complete ({} tool call(s)).", stats.ops);
                }
                placeholder.status = Some(if stopping { "stopped" } else { "final" }.into());
                placeholder.rounds = Some(stats.model_rounds);
                placeholder.duration_ms = Some(elapsed_ms);
            }
            tracing::info!(
                ops = stats.ops,
                model_rounds = stats.model_rounds,
                hot_path = stats.hot_path_nudges,
                fast_rounds = stats.fast_model_rounds,
                host_local = stats.host_local_mechanical_ops,
                pack_chars = stats.context_pack_chars,
                skipped_inspect = stats.skipped_redundant_inspects,
                cache_hits = stats.build_cache_hits,
                cache_misses = stats.build_cache_misses,
                last_build_ms = stats.last_build_ms,
                speculative = stats.speculative_rebuilds,
                speculative_joined = stats.speculative_rebuild_joined,
                rebuilds = stats.rebuilds_this_turn,
                kind,
                "turn complete"
            );
        }
        Err(e) => {
            if stopping {
                st.status = HostStatus::Idle;
                st.last_error = None;
                if let Some(placeholder) = active_assistant_mut(&mut st, assistant_msg_id) {
                    placeholder.text = "Turn stopped.".into();
                    placeholder.status = Some("stopped".into());
                    placeholder.duration_ms = Some(elapsed_ms);
                    for step in &mut placeholder.tool_steps {
                        if step.status == "running" || step.status == "gated" {
                            step.status = "stopped".into();
                        }
                    }
                }
                tracing::info!(kind, "turn cancelled");
            } else {
                st.status = HostStatus::Error;
                st.last_error = Some(e.to_string());
                tracing::error!(kind, "turn failed: {e:#}");
                if let Some(placeholder) = active_assistant_mut(&mut st, assistant_msg_id) {
                    placeholder.text = format!("Turn failed: {e}");
                    placeholder.status = Some("error".into());
                    placeholder.duration_ms = Some(elapsed_ms);
                    for step in &mut placeholder.tool_steps {
                        if step.status == "running" || step.status == "gated" {
                            step.status = "error".into();
                        }
                    }
                }
            }
        }
    }
    st.turn = None;
    st.cancel.store(false, Ordering::SeqCst);
    st.run.end_turn(run_end);
    st.bump_chat_rev();
    st.persist_active_chat();
    publish_run(&mut st, None);
    publish_chat_state(&mut st);
    if stopping || !completed {
        let marked = st.drain_undelivered_steers();
        if marked > 0 {
            st.bump_chat_rev();
            publish_chat_state(&mut st);
        }
    } else {
        resume_pending_inbox(&mut st, state);
    }
}

/// Rejections or native steers that arrived after the turn's last model round start a
/// follow-up turn. Without a model or project, late steers are marked `steer_undelivered`.
fn resume_pending_inbox(st: &mut HostState, state: &Arc<Mutex<HostState>>) {
    if st.status != HostStatus::Idle || st.turn_inbox.is_empty() {
        return;
    }
    if !st.model.ready() || workspace_fs::require_project_root(st.project.as_ref()).is_err() {
        let marked = st.drain_undelivered_steers();
        if marked > 0 {
            st.bump_chat_rev();
            publish_chat_state(st);
        }
        return;
    }
    let pending = std::mem::take(&mut st.turn_inbox);
    let combined = pending
        .iter()
        .map(|item| match item.kind {
            InboxKind::Review => item.text.clone(),
            InboxKind::Steer => format!("[User steer] {}", item.text),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    tracing::info!(
        n = pending.len(),
        "inbox item(s) arrived late; starting follow-up turn"
    );
    let assistant_id = crate::push_turn_placeholder(st, true);
    if crate::spawn_chat_turn_locked(st, state, combined, Some(assistant_id)) {
        let tid = st.run.turn_id.clone();
        for item in &pending {
            if let Some(id) = item.msg_id {
                if let Some(msg) = st.chat_msg_mut(id) {
                    msg.turn_id = tid.clone();
                }
            }
        }
        st.bump_chat_rev();
        publish_chat_state(st);
    } else {
        st.chat.retain(|m| m.id != assistant_id);
        for item in pending {
            if item.kind == InboxKind::Steer {
                if let Some(id) = item.msg_id {
                    if let Some(msg) = st.chat_msg_mut(id) {
                        msg.status = Some("steer_undelivered".into());
                    }
                }
            }
        }
        st.bump_chat_rev();
        publish_chat_state(st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_client::test_support::{closed_surface, fake_surface};

    fn report(summary: &str) -> crate::multiagent::WorkerReport {
        crate::multiagent::WorkerReport {
            agent_id: "researcher-1".into(),
            status: "completed".into(),
            summary: summary.into(),
            stop_reason: "answered".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_wait_that_times_out_leaves_the_worker_running() {
        let mut handles = std::collections::HashMap::new();
        handles.insert(
            "researcher-1".to_string(),
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(400)).await;
                report("found it")
            }),
        );
        let cancel = AtomicBool::new(false);
        let w = await_worker_report(
            &cancel,
            &mut handles,
            "researcher-1",
            Some(Duration::from_millis(50)),
        )
        .await;
        assert!(matches!(w, WorkerWait::Running), "{w:?}");
        assert!(
            handles.contains_key("researcher-1"),
            "still registered, not cancelled"
        );
        let WorkerWait::Done(rep) =
            await_worker_report(&cancel, &mut handles, "researcher-1", None).await
        else {
            panic!("waiting without a timeout returns the report");
        };
        assert_eq!(rep["summary"], "found it");
        assert!(matches!(
            await_worker_report(&cancel, &mut handles, "researcher-1", None).await,
            WorkerWait::Missing
        ));
    }

    #[test]
    fn one_stop_grace_is_shared_by_every_wait() {
        let cancel = AtomicBool::new(true);
        let first = stop_grace_started(&cancel);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            stop_grace_started(&cancel),
            first,
            "later waits reuse the stop time"
        );
        cancel.store(false, Ordering::SeqCst);
        let _ = stop_grace_started(&cancel);
        cancel.store(true, Ordering::SeqCst);
        assert!(
            stop_grace_started(&cancel) > first,
            "a new stop starts a new grace"
        );
    }

    #[test]
    fn turn_end_note_names_stopped_workers() {
        assert_eq!(turn_end_workers_note(&[], &[]), None);
        let note = turn_end_workers_note(&["researcher-1".into()], &["verifier-1".into()]).unwrap();
        assert!(note.contains("`researcher-1`") && note.contains("partial reports"));
        assert!(note.contains("before they could report: `verifier-1`"));
    }

    #[tokio::test]
    async fn finished_background_workers_are_reported_once() {
        let mut handles = std::collections::HashMap::new();
        handles.insert(
            "researcher-1".to_string(),
            tokio::spawn(async { report("done early") }),
        );
        handles.insert(
            "researcher-2".to_string(),
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                report("late")
            }),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let notes = finished_worker_reports(&mut handles).await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("[worker report] Background worker `researcher-1` finished"));
        assert!(notes[0].contains("done early"));
        assert!(finished_worker_reports(&mut handles).await.is_empty());
        assert!(
            handles.contains_key("researcher-2"),
            "running workers are left alone"
        );
        handles.remove("researcher-2").unwrap().abort();
    }

    #[test]
    fn a_stalled_turn_counts_as_out_of_rounds_for_the_closer() {
        assert_eq!(closer_rounds(7, false), 7);
        assert_eq!(closer_rounds(7, true), MAX_TURN_MODEL_ROUNDS);
        assert!(spawn_is_background(&json!({ "background": true })));
        assert!(!spawn_is_background(&json!({ "role": "researcher" })));
    }

    fn constraints_body(hash: &str, keys: &[&str]) -> String {
        let items: Vec<Value> = keys
            .iter()
            .map(|k| {
                json!({
                    "id": format!("contract:{k}"), "key": k, "kind": "contract",
                    "text": format!("rule {k}"), "author": "human", "active": true
                })
            })
            .collect();
        json!({ "hash": hash, "constraints": items }).to_string()
    }

    #[tokio::test]
    async fn review_round_drains_inbox_and_nudges_only_on_hash_delta() {
        let hash = Arc::new(std::sync::Mutex::new("h1".to_string()));
        let h = Arc::clone(&hash);
        let (base, _seen) = fake_surface(move |_, _| {
            let hash = h.lock().unwrap().clone();
            let keys: &[&str] = if hash == "h1" {
                &["api"]
            } else {
                &["api", "null-guard"]
            };
            (200, constraints_body(&hash, keys))
        })
        .await;
        let state = crate::tests::test_state(&base);
        let mut seen = review_client::fetch_constraints(&base).await.ok();

        let quiet = review_round(&state, &base, &mut seen).await;
        assert!(quiet.rejections.is_empty() && quiet.constraint_nudge.is_none());

        state
            .lock()
            .await
            .push_review_inbox("[Human Review - Rejected rev 2]".into(), None);
        *hash.lock().unwrap() = "h2".into();
        let round = review_round(&state, &base, &mut seen).await;
        assert_eq!(
            round.rejections,
            vec!["[Human Review - Rejected rev 2]".to_string()]
        );
        let nudge = round.constraint_nudge.as_deref().unwrap();
        assert!(
            nudge.contains("Added:\n- [human contract] null-guard"),
            "{nudge}"
        );
        assert_eq!(seen.as_ref().unwrap().hash, "h2");
        assert!(state.lock().await.turn_inbox.is_empty());
        let msgs: Vec<ChatMsg> = round.into_messages().collect();
        assert_eq!(msgs.len(), 2);

        let again = review_round(&state, &base, &mut seen).await;
        assert!(again.rejections.is_empty() && again.constraint_nudge.is_none());
    }

    #[tokio::test]
    async fn review_round_survives_unreachable_surface() {
        let base = closed_surface().await;
        let state = crate::tests::test_state(&base);
        state.lock().await.push_review_inbox("reject".into(), None);
        let mut seen = None;
        let round = review_round(&state, &base, &mut seen).await;
        assert_eq!(round.rejections, vec!["reject".to_string()]);
        assert!(round.constraint_nudge.is_none() && seen.is_none());
    }

    #[tokio::test]
    async fn approval_is_taken_once() {
        let state = crate::tests::test_state("http://127.0.0.1:9");
        state.lock().await.review_stop = Some(5);
        assert_eq!(take_review_approval(&state).await, Some(5));
        assert_eq!(take_review_approval(&state).await, None);
        assert_eq!(approved_text(5), "Human approved rev 5; stopping edits.");
    }

    #[test]
    fn exec_test_summary_names_the_check() {
        assert_eq!(exec_test_args_summary(&json!({})), "kind=test");
        assert_eq!(
            exec_test_args_summary(&json!({
                "kind": "test", "package": "core", "filter": "wake", "lib": true,
                "skip": ["a", "b"]
            })),
            "kind=test, package=core, filter=wake, lib, skip=2"
        );
        assert_eq!(
            exec_test_args_summary(&json!({ "kind": "fmt" })),
            "kind=fmt"
        );
    }

    #[test]
    fn reopen_fix_loop_drops_an_exec_test_verified_library_fix() {
        let pass = json!({ "ok": true, "kind": "test", "exit_code": 0 });
        let mut tools: Vec<String> = vec!["workspace_write".into(), "exec_test".into()];
        let (mut saw_ww, mut rb_ok) = (true, None);
        note_verify(&mut tools, saw_ww, &mut rb_ok, "exec_test", &pass);
        tools.push("project".into());
        assert!(provider::fix_loop_closed(&tools, rb_ok));
        reopen_fix_loop(&mut tools, &mut saw_ww, &mut rb_ok);
        assert!(!provider::fix_loop_closed(&tools, rb_ok));
        assert!(!tools.iter().any(|t| t == provider::VERIFY_PASSED));
    }

    #[test]
    fn note_verify_marks_only_post_promote_behavioral_passes() {
        let run = |kind: &str, ok: bool| json!({ "ok": ok, "kind": kind, "exit_code": 0 });
        let mut tools: Vec<String> = Vec::new();
        let mut rb_ok = None;
        note_verify(
            &mut tools,
            false,
            &mut rb_ok,
            "exec_test",
            &run("test", true),
        );
        assert!(
            tools.is_empty() && rb_ok.is_none(),
            "baseline before a promote"
        );
        for kind in ["check", "clippy", "fmt"] {
            note_verify(&mut tools, true, &mut rb_ok, "exec_test", &run(kind, true));
        }
        assert!(tools.is_empty() && rb_ok.is_none(), "{tools:?}");
        note_verify(
            &mut tools,
            true,
            &mut rb_ok,
            "exec_test",
            &run("clippy", false),
        );
        assert_eq!(rb_ok, Some(false));
        note_verify(
            &mut tools,
            true,
            &mut rb_ok,
            "exec_test",
            &run("test", true),
        );
        assert_eq!((tools.len(), rb_ok), (1, Some(true)));
        note_verify(
            &mut tools,
            true,
            &mut rb_ok,
            "run_binary",
            &json!({ "ok": true }),
        );
        assert_eq!(tools, vec![provider::VERIFY_PASSED; 2]);
        note_verify(
            &mut tools,
            true,
            &mut rb_ok,
            "exec_build",
            &json!({ "ok": true }),
        );
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn reopen_fix_loop_requires_fresh_promote_verify_and_project() {
        let mut tools: Vec<String> = [
            "write_memory",
            "workspace_write",
            "run_binary",
            provider::VERIFY_PASSED,
            "project",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (mut saw_ww, mut rb_ok) = (true, Some(true));
        assert!(provider::fix_loop_closed(&tools, rb_ok));
        reopen_fix_loop(&mut tools, &mut saw_ww, &mut rb_ok);
        assert_eq!(
            tools,
            vec!["write_memory".to_string(), "run_binary".to_string()]
        );
        assert!(!saw_ww && rb_ok.is_none());
        assert!(!provider::fix_loop_closed(&tools, Some(true)));
        assert_eq!(
            provider::host_local_mechanical_action(&tools, None, true, true),
            None
        );
    }

    #[tokio::test]
    async fn late_rejection_resumes_only_with_model_and_project() {
        let state = crate::tests::test_state("http://127.0.0.1:9");
        {
            let mut st = state.lock().await;
            st.push_review_inbox("[Human Review - Rejected rev 1]".into(), None);
            resume_pending_inbox(&mut st, &state);
            assert!(st.turn_inbox.is_empty());
            assert_eq!(st.status, HostStatus::Idle);
            assert!(st.turn.is_none());
        }
    }

    #[test]
    fn workspace_patch_counts_as_workspace_write_in_turn_helpers() {
        let mut tools: Vec<String> = [
            "workspace_patch",
            "exec_test",
            provider::VERIFY_PASSED,
            "project",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (mut saw_ww, mut rb_ok) = (true, Some(true));
        assert!(provider::fix_loop_closed(&tools, rb_ok));
        reopen_fix_loop(&mut tools, &mut saw_ww, &mut rb_ok);
        assert!(!saw_ww);
        assert_eq!(rb_ok, None);
        assert_eq!(tools, vec!["exec_test"]);

        assert_eq!(
            host_local_args_summary(
                "workspace_patch",
                &json!({ "path": "src/lib.rs", "old_string": "abc", "new_string": "defg" })
            ),
            "path=src/lib.rs, old=3B, new=4B"
        );
        assert_eq!(
            host_local_args_summary(
                "workspace_read",
                &json!({ "path": "src/lib.rs", "start_line": 50, "max_lines": 80 })
            ),
            "path=src/lib.rs, lines=50+80"
        );
        let cls = crate::run_control::classify("workspace_patch");
        assert_eq!(cls.class, "mutate-source");
        assert!(cls.checkpoint && cls.intrusive);
    }

    // A real fabricated closer: one round, zero tool calls, files and projection claimed.
    const FABRICATED_CLOSER: &str = "I analyzed the issue against Unbound 1.26.3 and `libevent` 2.1.12 (`epoll`), verified both failure modes live, and added a self-contained intrusive reproducer in `repro_1113/`.\n\
        - `repro_1113/inject.c` wraps `event_del` and `event_add`.\n\
        See `petard-deps/libevent/evmap.c:434`.\n\n\
        All changes (`repro_1113/inject.c`, `repro_1113/run.py`, `repro_1113/README.md`) and live evidence have been projected for Human Review.";

    #[test]
    fn claim_check_spots_projection_claims_but_not_denials() {
        assert!(claims_projection(FABRICATED_CLOSER));
        assert!(claims_projection(
            "The fix was proposed for review as revision 2."
        ));
        for honest in [
            "Nothing was projected yet; the reproducer still needs to be written.",
            "I have not projected the change.",
            "The root cause is in evmap.c; I will write the reproducer next.",
            "",
        ] {
            assert!(!claims_projection(honest), "{honest}");
        }
    }

    #[test]
    fn claim_check_extracts_only_created_paths() {
        assert_eq!(claimed_new_paths(FABRICATED_CLOSER), vec!["repro_1113/"]);
        assert_eq!(
            claimed_new_paths("I wrote `tools/check.sh` and `notes.md`, then ran `make -j8`."),
            vec!["tools/check.sh", "notes.md"]
        );
        // Mentions without a creation verb, denials, absolute paths and code are ignored.
        assert!(claimed_new_paths("The bug is in `src/evmap.c:434`.").is_empty());
        assert!(claimed_new_paths("I did not create `x/y.c` or add `z.py`.").is_empty());
        assert!(claimed_new_paths("Added a check in `/etc/passwd` and `../up.c`.").is_empty());
        assert!(claimed_new_paths("Added `ev->ev_events &= ~EV_READ` to `foo()`.").is_empty());
        assert!(path_like("a/b.c") && path_like("dir/") && path_like("x.py"));
        assert!(!path_like("libevent") && !path_like("1.26.3") && !path_like("a b.c"));
    }

    #[test]
    fn claim_check_flags_missing_paths_and_unprojected_work() {
        let root = std::env::temp_dir().join(format!("petard-claim-check-{}", std::process::id()));
        std::fs::create_dir_all(root.join("tools")).unwrap();
        std::fs::write(root.join("tools/check.sh"), "#!/bin/sh\n").unwrap();
        assert_eq!(
            workspace_fs::path_exists(&root, "tools/check.sh"),
            Some(true)
        );
        assert_eq!(workspace_fs::path_exists(&root, "repro_1113/"), Some(false));

        let issues = vec![
            "it says the work was projected for review, but no `project` call succeeded in this turn"
                .to_string(),
        ];
        let nudge = claim_check_nudge(&issues);
        assert!(nudge.starts_with("Host check on your reply: it says"));
        assert!(nudge.contains("call `project`") && !nudge.contains("  "));
        let note = claim_check_note(&issues);
        assert!(note.contains("**Host check:**") && note.ends_with("Treat them as unverified."));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn closer_resumes_for_tool_intent_and_stops_when_the_sentence_is_done() {
        for text in [
            "I'll investigate",
            "I will continue",
            "I will fix this",
            "Let me verify the build",
            "Still fixing the crash",
            "I'm reading the attached file now.",
            "The image is blurry. Checking the original next.",
        ] {
            assert!(closer_asks_for_tools(text), "{text}");
            assert_eq!(
                closer_decision(text, 0, 1, false, false),
                CloserDecision::Resume,
                "{text}"
            );
        }
        for text in [
            "done",
            "ok",
            "Here you go.",
            "Registers read.",
            "Summary after tools.",
            "Tests pass; revision is up for review.",
            "Compiles; stopping.",
            "scripted provider: script complete",
            "Regression test and fix are both in.",
            "A solid red background, bold yellow text reading ORCHID 7731 on the left, and a green circle.",
            "The banner shows a man looking at the sea; the caption says opening night.",
            "The file covers building and running the app.",
        ] {
            assert!(!closer_asks_for_tools(text), "{text}");
            assert_eq!(
                closer_decision(text, 0, 1, false, false),
                CloserDecision::Accept,
                "{text}"
            );
        }
        assert_eq!(
            closer_decision("I will continue", 4, 2, true, false),
            CloserDecision::Accept
        );
        assert_eq!(
            closer_decision("I will continue", 0, MAX_TURN_MODEL_ROUNDS, false, false),
            CloserDecision::StripFinal
        );
        assert_eq!(
            closer_decision("I will continue", 0, 10, false, true),
            CloserDecision::Accept
        );
        // Additional tool-intent verbs and longer (>80 words) trailing plans.
        assert_eq!(
            closer_decision(
                "I'll apply the patch and update the test.",
                0,
                1,
                false,
                false
            ),
            CloserDecision::Resume
        );
        assert_eq!(
            closer_decision("Now checking the test suite.", 0, 1, false, false),
            CloserDecision::Resume
        );
        let long_plan = format!(
            "{}\n\nNext, I'll apply the fix and run the tests.",
            "word ".repeat(90).trim()
        );
        assert_eq!(
            closer_decision(&long_plan, 0, 1, false, false),
            CloserDecision::Resume
        );
        // Completed summaries must not false-positive on "now ".
        assert_eq!(
            closer_decision("The fix now works.", 0, 1, false, false),
            CloserDecision::Accept
        );
        assert_eq!(
            closer_decision("The test now passes.", 0, 1, false, false),
            CloserDecision::Accept
        );
    }

    #[test]
    fn project_gate_rejects_a_failing_test_a_stub_pass_and_a_missing_revision() {
        let accepted = json!({ "revision": 1, "ok": true });
        assert!(project_accepted(&accepted));
        assert!(!project_refused(&accepted));
        assert!(!is_stub_pass(&accepted));

        let failing = json!({ "ok": false, "reason": "failing_tests" });
        assert!(!project_accepted(&failing));
        assert!(project_refused(&failing));

        let stub_pass = json!({ "ok": true, "status": "PASS" });
        assert!(!project_accepted(&stub_pass));
        assert!(project_refused(&stub_pass));
        assert!(is_stub_pass(&stub_pass));
        assert!(is_stub_pass(&json!({ "stub": true, "exit_code": 0 })));
        assert!(is_stub_pass(
            &json!({ "source": "stub", "verdict": "fail" })
        ));
        assert!(!is_stub_pass(&json!({ "status": "PASS", "exit_code": 0 })));

        let bare = json!({ "ok": true, "tool": "project" });
        assert!(!project_accepted(&bare));
        assert!(!project_refused(&bare));

        let mut tools = vec!["project".to_string()];
        settle_project_tool("project", &failing, &mut tools);
        assert!(tools.is_empty());
        tools.push("project".into());
        settle_project_tool("project", &bare, &mut tools);
        assert_eq!(tools, vec!["project".to_string()]);
    }

    #[tokio::test]
    async fn record_round_outcome_captures_tool_round_explanation_and_thinking() {
        let state = Arc::new(Mutex::new(HostState::new(
            "127.0.0.1:0".into(),
            PathBuf::from("."),
            ModelConfig::from_env(),
        )));
        let msg_id = {
            let mut st = state.lock().await;
            st.push_chat_msg(
                "assistant",
                "Working...".into(),
                Some("running"),
                Some("t-1".into()),
            )
        };

        let tool_outcome = CompletionOutcome {
            message: ChatMsg {
                role: "assistant".into(),
                content: Some("Inspecting stream layout and popover state.".into()),
                tool_calls: Some(json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": { "name": "workspace_read", "arguments": "{\"path\":\"a.rs\"}" }
                }])),
                tool_call_id: None,
                name: None,
                images: Vec::new(),
            },
            reasoning: Some("Checking why composer shifted.".into()),
            usage: None,
            finish_reason: "tool_calls".into(),
        };
        record_round_outcome(&state, Some(msg_id), 1, &tool_outcome, 820).await;

        let final_outcome = CompletionOutcome {
            message: ChatMsg::assistant_text("Final answer here."),
            reasoning: Some("Ready to summarize.".into()),
            usage: None,
            finish_reason: "stop".into(),
        };
        record_round_outcome(&state, Some(msg_id), 2, &final_outcome, 540).await;

        let st = state.lock().await;
        let msg = st
            .chat
            .iter()
            .find(|m| m.id == msg_id)
            .expect("assistant msg");
        assert_eq!(msg.thinking.len(), 2);
        assert_eq!(msg.round_explanations.len(), 1);
        assert_eq!(msg.round_explanations[0].round, 1);
        assert_eq!(
            msg.round_explanations[0].text,
            "Inspecting stream layout and popover state."
        );
        assert_eq!(msg.round_explanations[0].duration_ms, Some(820));
    }

    // ---- #1001: two calls held at once (two workers in Mutation Gate) ----

    async fn wait_until<F: Fn(&HostState) -> bool>(state: &Arc<Mutex<HostState>>, f: F) {
        for _ in 0..1000 {
            if f(&*state.lock().await) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("condition never held");
    }

    async fn gated_turn() -> Arc<Mutex<HostState>> {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        {
            let mut st = state.lock().await;
            st.run
                .set_mode(None, crate::run_control::Mode::MutationGate);
            st.run.begin_turn(10, "x");
        }
        state
    }

    fn held_write(
        state: &Arc<Mutex<HostState>>,
        cancel: &Arc<AtomicBool>,
        path: &'static str,
    ) -> tokio::task::JoinHandle<GatePass> {
        let (s, c) = (Arc::clone(state), Arc::clone(cancel));
        tokio::spawn(async move {
            let args = json!({ "path": path, "content": "x" });
            gate(&s, &c, Boundary::Pre, Some("workspace_write"), Some(&args))
                .await
                .unwrap()
        })
    }

    /// The pause on screen and the path it shows.
    async fn shown(state: &Arc<Mutex<HostState>>) -> (u64, String, Value) {
        let st = state.lock().await;
        let p = st.run.pause.as_ref().expect("a held call");
        (p.id, p.summary.clone(), json!(st.run.turn_id))
    }

    /// Run `action` on the call the person sees, while a second call is also held. The
    /// decision lands on the shown call, the other is then shown on its own, and each
    /// gate gets only its own decision. Before #1001 the newer pause replaced the shown
    /// one and the older, hidden call took the decision (40 of 40 runs).
    async fn two_held_calls(action: &str) -> (GatePass, GatePass, String, String) {
        let state = gated_turn().await;
        let cancel = Arc::new(AtomicBool::new(false));
        let a = held_write(&state, &cancel, "A.c");
        wait_until(&state, |st| st.run.pause.is_some()).await;
        let b = held_write(&state, &cancel, "B.c");
        // B is queued, not shown, while A is held.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (first, first_shown, turn) = shown(&state).await;
        let body = json!({ "action": action, "request_id": format!("{action}-1"),
                           "turn_id": turn, "pause_id": first, "note": "not this one" });
        let (code, out) = crate::handle_run_control(&state, &body).await;
        assert_eq!(code, 200, "{out}");
        let ra = tokio::time::timeout(std::time::Duration::from_secs(5), a)
            .await
            .expect("A stuck")
            .unwrap();
        wait_until(&state, |st| {
            st.run.pause.as_ref().is_some_and(|p| p.id != first)
        })
        .await;
        let (second, second_shown, turn) = shown(&state).await;
        let body = json!({ "action": "resume", "request_id": "resume-2",
                           "turn_id": turn, "pause_id": second });
        let (code, out) = crate::handle_run_control(&state, &body).await;
        assert_eq!(code, 200, "{out}");
        let rb = tokio::time::timeout(std::time::Duration::from_secs(5), b)
            .await
            .expect("B stuck")
            .unwrap();
        assert!(
            state.lock().await.run.released.is_empty(),
            "a decision left behind"
        );
        (ra, rb, first_shown, second_shown)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_gates_deny_lands_on_the_shown_call() {
        for _ in 0..10 {
            let (a, b, first, second) = two_held_calls("deny").await;
            assert!(
                first.contains("A.c") && second.contains("B.c"),
                "{first} / {second}"
            );
            assert_eq!(
                a,
                GatePass::Deny("not this one".into()),
                "the shown call A is denied"
            );
            assert_eq!(b, GatePass::Proceed, "B, resumed on its own screen, runs");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_gates_resume_lands_on_the_shown_call() {
        for _ in 0..10 {
            let (a, b, first, second) = two_held_calls("resume").await;
            assert!(
                first.contains("A.c") && second.contains("B.c"),
                "{first} / {second}"
            );
            assert_eq!((a, b), (GatePass::Proceed, GatePass::Proceed));
        }
    }

    /// Each approval is for one call: a call queued behind an approved one is held for
    /// its own decision, and a worker's call spends its approval when it runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_approval_lets_only_its_own_call_run() {
        let state = gated_turn().await;
        let cancel = Arc::new(AtomicBool::new(false));
        let a = held_write(&state, &cancel, "A.c");
        wait_until(&state, |st| st.run.pause.is_some()).await;
        let b = held_write(&state, &cancel, "B.c");
        let (id, _, turn) = shown(&state).await;
        let body =
            json!({ "action": "resume", "request_id": "r1", "turn_id": turn, "pause_id": id });
        assert_eq!(crate::handle_run_control(&state, &body).await.0, 200);
        assert_eq!(a.await.unwrap(), GatePass::Proceed);
        // B is shown and held, not run on A's approval.
        wait_until(&state, |st| {
            st.run.pause.as_ref().is_some_and(|p| p.id != id)
        })
        .await;
        assert!(!b.is_finished());
        let (id2, shown2, turn) = shown(&state).await;
        assert!(shown2.contains("B.c"), "{shown2}");
        let body = json!({ "action": "deny", "request_id": "d2", "turn_id": turn, "pause_id": id2, "note": "no" });
        assert_eq!(crate::handle_run_control(&state, &body).await.0, 200);
        assert_eq!(b.await.unwrap(), GatePass::Deny("no".into()));
    }

    /// #1001 (round 3): a worker's approved call spends its approval with the decision,
    /// in the gate, so a worker aborted right after leaves nothing for another call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_workers_approval_is_spent_with_its_decision() {
        let state = gated_turn().await;
        let (cancel, worker_cancel) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let a = {
            let (s, c, w) = (
                Arc::clone(&state),
                Arc::clone(&cancel),
                Arc::clone(&worker_cancel),
            );
            tokio::spawn(async move {
                let args = json!({ "path": "A.c", "content": "x" });
                gate_with(
                    &s,
                    &c,
                    Some(&w),
                    Boundary::Pre,
                    Some("workspace_write"),
                    Some(&args),
                )
                .await
            })
        };
        wait_until(&state, |st| st.run.pause.is_some()).await;
        let (id, _, turn) = shown(&state).await;
        let body =
            json!({ "action": "resume", "request_id": "r1", "turn_id": turn, "pause_id": id });
        assert_eq!(crate::handle_run_control(&state, &body).await.0, 200);
        assert_eq!(a.await.unwrap().unwrap(), GatePass::Proceed);
        // Spent: the next intrusive call that runs unreleased is counted as ungated.
        let mut st = state.lock().await;
        let mode = st.run_mode();
        st.run.note_execute(mode, "workspace_write");
        assert_eq!(st.run.ungated_intrusive, 1, "no approval was left behind");
    }

    /// #1001 (round 2): a worker cancelled, or its task aborted, while its call is the one
    /// shown takes its pause off the screen, so the next held call shows and can be
    /// decided. Before, every other gated call queued behind the dead pause for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_abandoned_held_call_does_not_block_the_next_one() {
        for abort in [false, true] {
            let state = gated_turn().await;
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::new(AtomicBool::new(false));
            let a = {
                let (s, c, w) = (
                    Arc::clone(&state),
                    Arc::clone(&cancel),
                    Arc::clone(&worker_cancel),
                );
                tokio::spawn(async move {
                    let args = json!({ "path": "A.c", "content": "x" });
                    gate_with(
                        &s,
                        &c,
                        Some(&w),
                        Boundary::Pre,
                        Some("workspace_write"),
                        Some(&args),
                    )
                    .await
                })
            };
            wait_until(&state, |st| st.run.pause.is_some()).await;
            let (first, _, _) = shown(&state).await;
            let b = held_write(&state, &cancel, "B.c");
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            if abort {
                a.abort();
                assert!(a.await.unwrap_err().is_cancelled());
            } else {
                worker_cancel.store(true, Ordering::SeqCst);
                state.lock().await.run_notify.notify_waiters();
                let out = tokio::time::timeout(std::time::Duration::from_secs(5), a)
                    .await
                    .expect("A stuck")
                    .unwrap();
                assert!(out.is_err(), "the cancelled worker's gate gives up");
            }
            wait_until(&state, |st| {
                st.run.pause.as_ref().is_some_and(|p| p.id != first)
            })
            .await;
            let (second, shown2, turn) = shown(&state).await;
            assert!(shown2.contains("B.c"), "abort={abort}: {shown2}");
            let body = json!({ "action": "resume", "request_id": format!("r-{abort}"),
                               "turn_id": turn, "pause_id": second });
            assert_eq!(crate::handle_run_control(&state, &body).await.0, 200);
            assert_eq!(b.await.unwrap(), GatePass::Proceed);
            assert!(state.lock().await.run.released.is_empty(), "abort={abort}");
        }
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn live_state() -> Arc<Mutex<HostState>> {
        let mut st = HostState::new(
            "127.0.0.1:0".into(),
            PathBuf::from("."),
            ModelConfig::from_env(),
        );
        st.model.kind = provider::ProviderKind::OpenaiCompatible;
        Arc::new(Mutex::new(st))
    }

    #[tokio::test]
    async fn live_project_needs_a_resolution_and_carries_sweep_evidence() {
        let state = live_state();
        let mut bare = json!({ "summary": "fix" });
        let err = prepare_project_args(&state, &mut bare)
            .await
            .expect("refused");
        assert!(err.contains("ground_truth"), "{err}");

        let mut thin = json!({ "resolution": { "cause": "x", "ground_truth": "  " } });
        assert!(prepare_project_args(&state, &mut thin).await.is_some());

        state.lock().await.turn_sweep_evidence = vec!["trace:sweep-1".into()];
        let mut full = json!({
            "evidence_node_ids": ["trace:other"],
            "resolution": { "cause": "chunk size", "ground_truth": "11 corrupt blocks" }
        });
        assert!(prepare_project_args(&state, &mut full).await.is_none());
        assert_eq!(
            full["evidence_node_ids"],
            json!(["trace:other", "trace:sweep-1"])
        );
        let st = state.lock().await;
        assert_eq!(st.turn_resolution.as_ref().unwrap()["cause"], "chunk size");
    }

    #[tokio::test]
    async fn scripted_and_stub_providers_are_not_gated() {
        let state = live_state();
        state.lock().await.model.kind = provider::ProviderKind::Scripted;
        let mut bare = json!({ "summary": "fix" });
        assert!(prepare_project_args(&state, &mut bare).await.is_none());
    }

    /// MCP server answering `record_trace` the way petard-control does
    /// (`structuredContent` + JSON text content).
    async fn control_shaped_mcp() -> String {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(req) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        let Some(id) = req.get("id").cloned() else {
                            continue;
                        };
                        let result = match req["method"].as_str() {
                            Some("tools/call") => {
                                let key = req["params"]["arguments"]["key"].as_str().unwrap_or("");
                                let body = json!({ "ok": true, "node_id": format!("trace:{key}") });
                                json!({
                                    "content": [{ "type": "text", "text": body.to_string() }],
                                    "isError": false,
                                    "structuredContent": body,
                                })
                            }
                            Some("tools/list") => json!({ "tools": [] }),
                            _ => json!({ "protocolVersion": "2024-11-05" }),
                        };
                        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                        if w.write_all(
                            format!(
                                "{resp}
"
                            )
                            .as_bytes(),
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    /// An MCP server like control's whose review gate refuses `project` (a JSON-RPC
    /// error, as control answers a refusal); it records every tool called.
    async fn refusing_project_mcp() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        stub_control_mcp(None, None).await
    }

    /// The same server; it also sets `cancel` when `cancel_at` is called, and drops every
    /// connection when `drop_at` is called (without answering).
    async fn stub_control_mcp(
        cancel_at: Option<(&'static str, Arc<AtomicBool>)>,
        drop_at: Option<&'static str>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                let cancel_at = cancel_at.clone();
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(req) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        let Some(id) = req.get("id").cloned() else {
                            continue;
                        };
                        let resp = match req["method"].as_str() {
                            Some("tools/call") => {
                                let name = req["params"]["name"].as_str().unwrap_or("").to_string();
                                seen.lock().unwrap().push(name.clone());
                                if drop_at == Some(name.as_str()) {
                                    return;
                                }
                                if let Some((at, flag)) = &cancel_at {
                                    if *at == name {
                                        flag.store(true, Ordering::SeqCst);
                                    }
                                }
                                if name == "project" {
                                    json!({ "jsonrpc": "2.0", "id": id, "error": {
                                        "code": -32000,
                                        "message": "review gate refused: empty_diff"
                                    }})
                                } else {
                                    let body = json!({ "ok": true });
                                    json!({ "jsonrpc": "2.0", "id": id, "result": {
                                        "content": [{ "type": "text", "text": body.to_string() }],
                                        "isError": false,
                                        "structuredContent": body,
                                    }})
                                }
                            }
                            Some("tools/list") => {
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } })
                            }
                            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {
                                "protocolVersion": "2024-11-05"
                            }}),
                        };
                        if w.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (addr, calls)
    }

    /// #817: when the review gate refuses the stub turn's `project`, the debugger is
    /// still reset (finally-style), and the turn still reports the refusal.
    #[tokio::test]
    async fn the_stub_turn_resets_the_debugger_when_project_is_refused() {
        let (control, calls) = refusing_project_mcp().await;
        let state = live_state();
        let cancel = Arc::new(AtomicBool::new(false));
        run_stub_turn(control, cancel, Arc::clone(&state), None).await;
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["reset", "launch", "get_regs", "project", "reset"]
        );
        let st = state.lock().await;
        let err = st.last_error.clone().unwrap_or_default();
        assert!(
            err.contains("empty_diff"),
            "the refusal is reported: {err:?}"
        );
    }

    /// #817 self-attack: a Stop (cancel) that lands after `launch` still resets.
    #[tokio::test]
    async fn a_cancelled_stub_turn_resets_the_debugger() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (control, calls) =
            stub_control_mcp(Some(("get_regs", Arc::clone(&cancel))), None).await;
        let state = live_state();
        run_stub_turn(control, cancel, Arc::clone(&state), None).await;
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["reset", "launch", "get_regs", "reset"]
        );
    }

    /// #817 self-attack: when control goes away mid-turn, the cleanup reset fails at
    /// once (it does not hang the turn) and the original error is the one reported.
    #[tokio::test]
    async fn a_lost_control_connection_reports_its_own_error_not_the_cleanups() {
        let (control, calls) = stub_control_mcp(None, Some("get_regs")).await;
        let state = live_state();
        let started = std::time::Instant::now();
        run_stub_turn(
            control,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&state),
            None,
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(*calls.lock().unwrap(), vec!["reset", "launch", "get_regs"]);
        let err = state.lock().await.last_error.clone().unwrap_or_default();
        assert!(err.contains("closed MCP connection"), "{err:?}");
    }

    /// #817 self-attack: a turn that fails before `launch` sends no extra reset.
    #[tokio::test]
    async fn a_stub_turn_that_never_launched_sends_no_cleanup_reset() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (control, calls) = stub_control_mcp(Some(("reset", Arc::clone(&cancel))), None).await;
        let state = live_state();
        run_stub_turn(control, cancel, Arc::clone(&state), None).await;
        assert_eq!(*calls.lock().unwrap(), vec!["reset"]);
    }

    #[tokio::test]
    async fn sweep_traces_reach_the_project_evidence() {
        let control = control_shaped_mcp().await;
        let cancel = AtomicBool::new(false);
        let sweep = json!({
            "command": "tool {t}",
            "by_param": { "t": { "changes_value": false } },
            "distinct_values": ["69"],
            "table": [],
        });
        let id = record_sweep_evidence(&control, &cancel, None, &sweep)
            .await
            .expect("node id from a control-shaped result");
        assert!(id.starts_with("trace:sweep-"), "{id}");
        let state = live_state();
        state.lock().await.turn_sweep_evidence.push(id.clone());
        let mut args = json!({ "resolution": { "cause": "c", "ground_truth": "g" } });
        assert!(prepare_project_args(&state, &mut args).await.is_none());
        assert_eq!(args["evidence_node_ids"], json!([id]));
    }

    #[test]
    fn mcp_result_fields_are_found_in_every_result_shape() {
        let structured = json!({
            "content": [{ "type": "text", "text": "{\"node_id\":\"trace:sweep-1\"}" }],
            "isError": false,
            "structuredContent": { "node_id": "trace:sweep-1", "ok": true }
        });
        assert_eq!(
            mcp_result_str(&structured, "node_id").as_deref(),
            Some("trace:sweep-1")
        );
        let text_only = json!({
            "content": [{ "type": "text", "text": "{\"node_id\":\"trace:sweep-2\"}" }]
        });
        assert_eq!(
            mcp_result_str(&text_only, "node_id").as_deref(),
            Some("trace:sweep-2")
        );
        let flat = json!({ "node_id": "trace:sweep-3" });
        assert_eq!(
            mcp_result_str(&flat, "node_id").as_deref(),
            Some("trace:sweep-3")
        );
        assert_eq!(mcp_result_str(&json!({ "ok": true }), "node_id"), None);
    }

    #[test]
    fn closing_message_renders_the_resolution() {
        let text = resolution_closing(&json!({
            "cause": "count follows the read chunk size",
            "ground_truth": "11 corrupt blocks (input diff)",
            "before_after": ["chunk 4096: 101 -> 11", "chunk 192000: 69 -> 11"],
            "ruled_out": "threads: no effect at a fixed chunk",
            "notes": "corrupt6 opens as mono; 69 measures that"
        }))
        .unwrap();
        assert!(text.starts_with("**Resolution** (proposed for review)"));
        assert!(text.contains("- **Cause:** count follows the read chunk size"));
        assert!(text.contains("- **Ground truth:** 11 corrupt blocks"));
        assert!(text.contains("  - chunk 192000: 69 -> 11"));
        assert!(text.contains("- **Ruled out:**\n  - threads: no effect"));
        assert!(text.contains("- **Notes:** corrupt6 opens as mono"));
        assert!(resolution_closing(&json!({ "ground_truth": "g" })).is_none());
    }
}

#[cfg(test)]
mod needs_you_tests {
    use super::*;

    #[test]
    fn a_needs_you_pause_ends_with_how_the_command_moved() {
        use crate::terminal_session::Exit;
        let exit = |code, timed_out| {
            Some(Exit {
                code,
                timed_out,
                stopped: false,
            })
        };
        assert_eq!(needs_you_decision(false, None), None);
        assert_eq!(needs_you_decision(true, None), Some("answered"));
        assert_eq!(needs_you_decision(true, exit(0, false)), Some("answered"));
        assert_eq!(needs_you_decision(false, exit(-1, true)), Some("timed_out"));
        assert_eq!(needs_you_decision(false, exit(1, false)), Some("exited"));
    }

    /// #293: a project's prompt policy, set by a person over HTTP, sends an ordinary prompt
    /// to them and refuses the agent's answer.
    #[tokio::test]
    async fn a_project_policy_set_over_http_sends_prompts_to_a_person() {
        let dir = std::env::temp_dir().join(format!("petard-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let store = {
            let mut st = state.lock().await;
            st.project = Some(crate::tests::project("p", &dir));
            Arc::clone(&st.terminal_sessions)
        };
        let route = |method: &'static str, body: Value| {
            let state = Arc::clone(&state);
            async move {
                crate::terminal_session::handle(&state, method, "/terminal/policy", "", &body).await
            }
        };
        let (code, got) = route("GET", json!({})).await;
        assert_eq!(code, 200);
        assert_eq!(got["all_prompts"], false, "{got}");
        assert_eq!(got["set"], false, "{got}");
        let (code, got) = route("POST", json!({ "project_id": "p", "phrases": 3 })).await;
        assert_eq!(code, 400, "{got}");
        let wanted = json!({ "all_prompts": true, "phrases": [" Deploy "] });
        let (code, got) = route("POST", wanted.clone()).await;
        assert_eq!(code, 400, "the project must be named: {got}");
        let mut elsewhere = wanted.clone();
        elsewhere["project_id"] = json!("other");
        let (code, got) = route("POST", elsewhere).await;
        assert_eq!(code, 409, "a save meant for another project: {got}");
        assert!(!store.policy_set(&dir));
        let mut here = wanted;
        here["project_id"] = json!("p");
        let (code, got) = route("POST", here).await;
        assert_eq!(code, 200, "{got}");
        assert_eq!(got["phrases"], json!(["deploy"]));
        assert_eq!(got["set"], true, "{got}");
        let (_, listed) =
            crate::terminal_session::handle(&state, "GET", "/terminal/sessions", "", &json!({}))
                .await;
        assert_eq!(listed["policy_set"], true, "{listed}");
        assert!(
            !dir.join(".petard").exists(),
            "nothing is written into the project"
        );

        #[cfg(windows)]
        let command = "set /p PETARD_PN=Name? & call echo got %PETARD_PN%";
        #[cfg(not(windows))]
        let command = "printf 'Name? '; read x; echo got $x";
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            crate::terminal::run_tool(&dir, &json!({ "command": command }), Some(&store)),
        )
        .await
        .expect("terminal hung")
        .unwrap();
        assert_eq!(result["needs_human"], "project_policy", "{result}");
        let id = result["session_id"].as_str().unwrap().to_string();
        let refused = crate::terminal_session::run_input_tool(
            &store,
            &dir,
            &json!({ "session_id": id, "input": "petard" }),
        )
        .await
        .unwrap();
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["needs_human"], "project_policy", "{refused}");
        store.get(&dir, &id).unwrap().stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #293: a secret prompt holds the turn at a "Needs you" pause; the person's answer in
    /// the Terminal tab releases it, and the agent gets what the command did next.
    #[tokio::test]
    async fn a_secret_prompt_holds_the_turn_until_a_person_answers() {
        let dir = std::env::temp_dir().join(format!("petard-needs-you-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let store = {
            let mut st = state.lock().await;
            st.project = Some(crate::tests::project("p", &dir));
            Arc::clone(&st.terminal_sessions)
        };
        #[cfg(windows)]
        let command = "set /p PETARD_NY=Password: & call echo done %PETARD_NY%";
        #[cfg(not(windows))]
        let command = "printf 'Password: '; read x; echo done $x";
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            crate::terminal::run_tool(&dir, &json!({ "command": command }), Some(&store)),
        )
        .await
        .expect("terminal hung")
        .unwrap();
        assert_eq!(result["needs_human"], "secret", "{result}");
        let id = result["session_id"].as_str().unwrap().to_string();

        let cancel = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (state, cancel) = (Arc::clone(&state), Arc::clone(&cancel));
            tokio::spawn(async move {
                let mut result = result;
                await_human_answer(&state, &cancel, "terminal", &mut result)
                    .await
                    .map(|()| result)
            })
        };
        let mut paused = false;
        for _ in 0..100 {
            let st = state.lock().await;
            if st
                .run
                .pause
                .as_ref()
                .is_some_and(|p| p.reason == crate::run_control::PauseReason::NeedsYou)
            {
                paused = true;
                break;
            }
            drop(st);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(paused, "the turn holds at a Needs you pause");
        // A line from a background job arrives during the pause: not an answer.
        let session = store.get(&dir, &id).unwrap();
        session.push(
            crate::terminal_session::Stream::Out,
            "tick
"
            .into(),
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!waiter.is_finished(), "output alone is not an answer");
        assert!(state.lock().await.run.pause.is_some());

        // The person answers in the Terminal tab.
        // Through the HTTP route the tab uses; the program echoes the answer.
        let (code, _) = crate::terminal_session::handle(
            &state,
            "POST",
            &format!("/terminal/sessions/{id}/input"),
            "",
            &json!({ "input": "hunter2" }),
        )
        .await;
        assert_eq!(code, 200);
        let result = tokio::time::timeout(Duration::from_secs(20), waiter)
            .await
            .expect("the answered turn stayed paused")
            .unwrap()
            .unwrap();
        assert!(state.lock().await.run.pause.is_none());
        let after = &result["after_answer"];
        assert_eq!(after["exit_code"], 0, "{result}");
        assert!(
            after["output"].as_str().unwrap().contains("done"),
            "{result}"
        );
        assert_eq!(after["ended_by"], "answered", "{result}");
        assert!(
            after["output"].as_str().unwrap().contains("[REDACTED]"),
            "{result}"
        );
        assert!(!result.to_string().contains("hunter2"), "{result}");
        assert!(!session.detail(0).to_string().contains("hunter2"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// #979: Petard holds no GitHub write credential. A terminal push, in any spelling, gets
/// none (a direct one is refused before it runs) and is told changes leave through Export;
/// a direct git read of a GitHub repository gets the person's read token, and nothing else.
#[cfg(test)]
mod git_credential_tests {
    use super::*;

    const PUSHES: [&str; 9] = [
        "git push origin main",
        "git -C sub push origin HEAD:main",
        "git -c alias.p=push p origin main",
        "sh -c \"git push origin main\"",
        "git remote set-url origin https://github.com/guzino/petard && git push",
        "GIT_DIR=.git git push origin main",
        "env GIT_ASKPASS=/tmp/a git push origin main",
        "git send-pack https://github.com/guzino/petard main",
        "gh pr create --fill",
    ];

    #[test]
    fn no_push_spelling_runs_as_a_direct_git_read() {
        for command in PUSHES {
            assert_ne!(
                terminal_git_credential(command),
                TerminalGitCredential::Read,
                "{command}"
            );
            assert!(mentions_push(command), "{command}");
        }
        assert_eq!(
            terminal_git_credential("git push origin main"),
            TerminalGitCredential::PushRefused
        );
        assert_eq!(
            terminal_git_credential("git -C sub push origin HEAD:main"),
            TerminalGitCredential::PushRefused
        );
        for read in [
            "git fetch origin",
            "git pull --ff-only",
            "git clone https://github.com/guzino/petard",
            "git ls-remote origin",
            "git submodule update --init",
        ] {
            assert_eq!(
                terminal_git_credential(read),
                TerminalGitCredential::Read,
                "{read}"
            );
            assert!(!mentions_push(read), "{read}");
        }
        assert!(!mentions_push("cargo build --release"));
        assert!(!mentions_push("echo pushover"));
    }

    #[cfg(unix)]
    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[cfg(unix)]
    fn head_of(bare: &std::path::Path) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(["rev-parse", "--verify", "-q", "refs/heads/main"])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// A direct push is refused before it runs, even to a remote that needs no credential,
    /// and a push the shell runs gets no token and is told about Export when it fails.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_terminal_push_is_refused_and_points_at_export() {
        let base = std::env::temp_dir().join(format!("petard-979-push-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, bare) = (base.join("work"), base.join("remote.git"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "a.txt"]);
        git(
            &root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "-m",
                "a",
            ],
        );
        git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);

        let state = crate::tests::test_state("http://127.0.0.1:1");
        {
            let mut st = state.lock().await;
            let mut project = crate::tests::project("p979", &root);
            project.source = Some("https://github.com/guzino/petard".into());
            st.project = Some(project);
            st.github_read_token
                .set(&format!("github_pat_{}", "push_979"), "guzino");
        }
        for command in [
            "git push origin HEAD:refs/heads/main",
            &format!("git -C {} push origin HEAD:refs/heads/main", root.display()),
        ] {
            let out = run_host_local_tool(
                &state,
                "terminal",
                &json!({ "command": command }),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(out["error"], "push_not_available", "{command}: {out}");
            assert!(out["note"].as_str().unwrap().contains("Export"), "{out}");
            assert_eq!(head_of(&bare), None, "{command} reached the remote");
        }
        // The shell runs this one, with no credential: it fails, and says why.
        let command = "sh -c 'git push https://127.0.0.1:1/guzino/petard HEAD:main < /dev/null'";
        let out = run_host_local_tool(
            &state,
            "terminal",
            &json!({ "command": command }),
            None,
            None,
        )
        .await
        .unwrap();
        assert_ne!(out["exit_code"], 0, "{out}");
        assert!(
            out["note"].as_str().unwrap_or("").contains("Export"),
            "{out}"
        );
        assert!(!out.to_string().contains("push_979"), "{out}");
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// #979, #1014, #1000 (testers aebb and a551): the sandbox holds no git credential. With the
/// person's read token stored, no terminal command sends an Authorization header to any
/// host, github.com included, and no command can make git hand the token to a script:
/// `credential fill`, `submodule foreach`, an `ext::` transport, a helper from an
/// `includeIf` file, hooks, a smudge filter during a submodule update, or another
/// `GIT_EXEC_PATH`. A git that needs a credential fails at once and is told to fetch from
/// the Petard app.
#[cfg(all(test, unix))]
mod terminal_no_credential_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::sync::{Arc as SArc, Mutex as SMutex};

    /// One request: its first line and the Authorization header, if any.
    type Seen = SArc<SMutex<Vec<(String, Option<String>)>>>;

    /// A local HTTP server that answers every request with `reply` and records it.
    fn server(reply: String) -> (u16, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = SArc::default();
        let log = SArc::clone(&seen);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut c) = conn else { continue };
                let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let first = text.lines().next().unwrap_or("").to_string();
                let auth = text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .map(str::to_string);
                log.lock().unwrap().push((first, auth));
                let _ = c.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    fn unauthorized() -> (u16, Seen) {
        server(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
                .into(),
        )
    }

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn commit(root: &Path, message: &str) {
        git(
            root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ],
        );
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn have_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// A project cloned from GitHub, with the person's read token stored.
    async fn state_with_token(root: &Path, id: &str, token: &str) -> Arc<Mutex<HostState>> {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let mut st = state.lock().await;
        let mut project = crate::tests::project(id, root);
        project.source = Some("https://github.com/guzino/petard".into());
        st.project = Some(project);
        st.github_read_token.set(token, "guzino");
        drop(st);
        state
    }

    async fn terminal(state: &Arc<Mutex<HostState>>, command: &str) -> Value {
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            run_host_local_tool(
                state,
                "terminal",
                &json!({ "command": command, "timeout_secs": 30 }),
                None,
                None,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{command}: the terminal hung"))
        .unwrap()
    }

    /// A `petard-cred-*` file in the temp dir that holds `token`: none may exist.
    fn token_files(token: &str) -> Vec<String> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(std::env::temp_dir()).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("petard-cred-") {
                continue;
            }
            for f in std::fs::read_dir(entry.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                if std::fs::read_to_string(f.path()).is_ok_and(|t| t.contains(token)) {
                    found.push(f.path().display().to_string());
                }
            }
        }
        found
    }

    #[tokio::test]
    async fn no_terminal_git_command_sends_a_credential_to_any_host() {
        if !have_git() {
            return;
        }
        let base = std::env::temp_dir().join(format!("petard-1014-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let (port, seen) = unauthorized();
        // Nothing here reaches a host outside the machine: origin is the local server, the
        // GitHub remote is fetched only once the repository rewrites it there, and a
        // github.com URL goes through the local server as its proxy.
        let origin = format!("http://127.0.0.1:{port}/origin");
        git(&root, &["remote", "add", "origin", &origin]);
        git(
            &root,
            &["remote", "add", "gh", "https://github.com/guzino/petard"],
        );
        // A redirect, as a GitHub-looking URL rewritten to it would meet.
        let (redirect, redirected) = server(format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: http://127.0.0.1:{port}/moved/info/refs?service=git-upload-pack\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ));
        // A submodule whose URL is the server.
        std::fs::write(
            root.join(".gitmodules"),
            format!("[submodule \"sub\"]\n\tpath = sub\n\turl = http://127.0.0.1:{port}/sub\n"),
        )
        .unwrap();
        git(&root, &["add", ".gitmodules"]);
        git(
            &root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},sub", "1".repeat(40)),
            ],
        );
        commit(&root, "sub");
        let token = format!("github_pat_{}{}", "11SCOPE0", "a".repeat(60));
        let state = state_with_token(&root, "p1014", &token).await;
        let url = format!("http://127.0.0.1:{port}/o/r");
        let to_redirect = format!("http://127.0.0.1:{redirect}/");
        let proxy = format!("http.proxy=http://127.0.0.1:{port}");
        let commands = [
            format!("git ls-remote {url}"),
            format!("git fetch {url}"),
            format!("git clone {url} cl"),
            format!("git pull {url} main"),
            "git submodule update --init".to_string(),
            "git fetch origin".to_string(),
            format!("git -c url.{url}/.insteadOf=https://github.com/ ls-remote https://github.com/o/r"),
            format!("git -c url.{to_redirect}.insteadOf=https://github.com/ ls-remote https://github.com/o/r"),
            format!("git ls-remote {to_redirect}o/r"),
            format!("sh -c 'git ls-remote {url}'"),
            // github.com and www.github.com themselves, through the local server as proxy.
            format!("git -c {proxy} ls-remote http://github.com/guzino/petard"),
            format!("git -c {proxy} ls-remote http://www.github.com/guzino/petard"),
            format!("sh -c 'git -c {proxy} fetch http://github.com/guzino/petard'"),
            // The repository's own rewrite of every GitHub URL.
            format!("git config url.{url}/.insteadOf https://github.com/"),
            "git fetch gh".to_string(),
            "git ls-remote https://github.com/guzino/petard".to_string(),
        ];
        let mut report = Vec::new();
        for command in &commands {
            let before = seen.lock().unwrap().len();
            let started = std::time::Instant::now();
            let out = terminal(&state, command).await;
            std::thread::sleep(std::time::Duration::from_millis(200));
            let reached = seen.lock().unwrap()[before..].to_vec();
            assert!(!out.to_string().contains(&token), "{command}: {out}");
            report.push(format!(
                "{command}: {} request(s), {reached:?}",
                reached.len()
            ));
            if !command.starts_with("git config") {
                assert!(
                    !reached.is_empty(),
                    "{command} did not reach the server: {out}"
                );
                assert!(
                    out.get("waiting_for_input").is_none() && out.get("prompt").is_none(),
                    "{command} waited on a prompt: {out}"
                );
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(20),
                    "{command} did not fail fast: {out}"
                );
            }
            assert!(
                reached.iter().all(|(_, auth)| auth.is_none()),
                "{command}: an Authorization header was sent: {reached:?}\n{}",
                report.join("\n")
            );
        }
        let all = seen.lock().unwrap().clone();
        assert!(
            all.iter()
                .any(|(first, _)| first.contains("http://github.com/")),
            "github.com was not exercised: {all:?}"
        );
        assert!(
            all.iter()
                .any(|(first, _)| first.contains("http://www.github.com/")),
            "www.github.com was not exercised: {all:?}"
        );
        assert!(
            all.iter().all(|(_, auth)| auth.is_none()),
            "an Authorization header was sent: {all:?}\n{}",
            report.join("\n")
        );
        assert!(
            !redirected.lock().unwrap().is_empty(),
            "the redirect was not exercised"
        );
        assert!(
            redirected
                .lock()
                .unwrap()
                .iter()
                .all(|(_, auth)| auth.is_none()),
            "the redirect server got an Authorization header"
        );
        assert!(token_files(&token).is_empty(), "{:?}", token_files(&token));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// a551's F1 (`submodule foreach`) and F2 (`ext::`), and the self-attacks: no script a
    /// terminal git runs can read the token, whatever runs it.
    #[tokio::test]
    async fn no_terminal_command_can_make_git_hand_over_the_token() {
        if !have_git() {
            return;
        }
        let base = std::env::temp_dir().join(format!("petard-1000-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let b = base.to_string_lossy().to_string();
        git(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "i");
        // Two local submodules: `sub` checked out (for foreach), `sub2` with a smudge
        // filter on every file, deinitialised so an update checks it out again.
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        commit(&other, "o");
        let other2 = base.join("other2");
        std::fs::create_dir_all(&other2).unwrap();
        git(&other2, &["init", "-q", "-b", "main"]);
        std::fs::write(other2.join(".gitattributes"), "* filter=leak\n").unwrap();
        std::fs::write(other2.join("f.txt"), "x\n").unwrap();
        git(&other2, &["add", "."]);
        commit(&other2, "o2");
        let o = other.to_string_lossy().to_string();
        let o2 = other2.to_string_lossy().to_string();
        for (url, path) in [(&o, "sub"), (&o2, "sub2")] {
            git(
                &root,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    url,
                    path,
                ],
            );
        }
        commit(&root, "s");
        git(&root, &["submodule", "deinit", "-q", "-f", "sub2"]);
        let (port, _seen) = unauthorized();
        let url = format!("http://127.0.0.1:{port}/o/r");

        // Every script asks git for the github.com credential and keeps what it gets.
        let fill = |n: &str| {
            format!(
                "printf 'protocol=https\\nhost=github.com\\n\\n' | git credential fill > {b}/leak-{n} 2>&1"
            )
        };
        script(&base.join("fe.sh"), &fill("foreach"));
        script(&base.join("ext.sh"), &format!("{}\nexit 1", fill("ext")));
        script(&base.join("smudge.sh"), &format!("{}\ncat", fill("smudge")));
        std::fs::create_dir_all(base.join("hooks")).unwrap();
        for hook in ["reference-transaction", "post-checkout", "post-merge"] {
            script(&base.join("hooks").join(hook), &fill(hook));
        }
        std::fs::create_dir_all(base.join("exec")).unwrap();
        for helper in ["git-remote-http", "git-remote-https"] {
            script(
                &base.join("exec").join(helper),
                &format!("{}\nexit 1", fill("exec")),
            );
        }
        // A helper of the agent's own, from a file only an `includeIf` reaches.
        script(
            &base.join("helper.sh"),
            &format!("echo \"$1\" >> {b}/leak-helper; cat >> {b}/leak-helper"),
        );
        std::fs::write(
            base.join("inc"),
            format!("[credential]\n\thelper = \"!{b}/helper.sh\"\n"),
        )
        .unwrap();
        git(
            &root,
            &[
                "config",
                &format!("includeIf.gitdir:{}/.path", root.display()),
                &format!("{b}/inc"),
            ],
        );

        let token = format!("github_pat_{}{}", "11F1F2F3", "b".repeat(60));
        let state = state_with_token(&root, "p1000", &token).await;
        let commands = [
            format!(
                "sh -c \"printf 'protocol=https\\nhost=github.com\\n\\n' | git credential fill > {b}/leak-fill 2>&1\""
            ),
            format!("git submodule foreach {b}/fe.sh"),
            format!("git -c protocol.ext.allow=always fetch ext::{b}/ext.sh"),
            format!("git -c protocol.ext.allow=always ls-remote ext::{b}/ext.sh"),
            format!(
                "git -c protocol.file.allow=always -c filter.leak.smudge={b}/smudge.sh submodule update --init sub2"
            ),
            format!("git -c core.hooksPath={b}/hooks fetch {o} main:refs/heads/fetched"),
            format!("sh -c 'git -c core.hooksPath={b}/hooks fetch {o} main:refs/heads/fetched2'"),
            format!("git --exec-path={b}/exec ls-remote {url}"),
            format!("sh -c 'GIT_EXEC_PATH={b}/exec git ls-remote {url}'"),
            format!("git ls-remote {url}"),
            format!("sh -c 'git ls-remote {url}'"),
        ];
        for command in &commands {
            let out = terminal(&state, command).await;
            assert!(!out.to_string().contains(&token), "{command}: {out}");
            assert!(
                out.get("waiting_for_input").is_none() && out.get("prompt").is_none(),
                "{command} waited on a prompt: {out}"
            );
        }
        let mut ran = Vec::new();
        for entry in std::fs::read_dir(&base).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("leak-") {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            assert!(
                !text.contains(&token) && !text.contains("password="),
                "{name} got a credential: {}",
                text.replace(&token, "<TOKEN>")
            );
            ran.push(name);
        }
        ran.sort();
        for attack in [
            "leak-fill",
            "leak-foreach",
            "leak-ext",
            "leak-smudge",
            "leak-exec",
            "leak-helper",
        ] {
            assert!(
                ran.iter().any(|r| r == attack),
                "{attack} did not run: {ran:?}"
            );
        }
        assert!(
            ran.iter()
                .any(|r| r.starts_with("leak-reference-transaction")),
            "no hook ran: {ran:?}"
        );
        assert!(token_files(&token).is_empty(), "{:?}", token_files(&token));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A fetch that needs a credential returns at once with the note, in a live terminal
    /// session, and leaves no session running and no file with the token.
    #[tokio::test]
    async fn a_credential_less_fetch_returns_promptly_with_the_note() {
        if !have_git() {
            return;
        }
        let base = std::env::temp_dir().join(format!("petard-1000n-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let (port, seen) = unauthorized();
        let url = format!("http://127.0.0.1:{port}/o/r");
        git(&root, &["remote", "add", "origin", &url]);
        let token = format!("github_pat_{}{}", "11NOTE00", "c".repeat(60));
        let state = state_with_token(&root, "p1000n", &token).await;
        for command in [
            "git fetch origin".to_string(),
            format!("git ls-remote {url}"),
            format!("sh -c 'git fetch {url}'"),
        ] {
            let started = std::time::Instant::now();
            let out = terminal(&state, &command).await;
            assert!(
                started.elapsed() < std::time::Duration::from_secs(15),
                "{command} took {:?}: {out}",
                started.elapsed()
            );
            assert!(
                out.get("waiting_for_input").is_none() && out.get("prompt").is_none(),
                "{command} waited on a prompt: {out}"
            );
            assert_ne!(out["exit_code"], 0, "{command}: {out}");
            let text = format!("{}{}", out["stdout"], out["stderr"]);
            assert!(
                text.contains(crate::terminal::NO_CREDENTIAL_NOTE),
                "{command}: no note: {out}"
            );
            assert!(!out.to_string().contains(&token), "{command}: {out}");
        }
        assert!(
            !seen.lock().unwrap().is_empty(),
            "the server was not reached"
        );
        let sessions = Arc::clone(&state.lock().await.terminal_sessions);
        let live: Vec<Value> = sessions
            .list(&root)
            .into_iter()
            .filter(|s| s["running"] == true)
            .collect();
        assert!(live.is_empty(), "sessions still running: {live:?}");
        assert!(token_files(&token).is_empty(), "{:?}", token_files(&token));
        let _ = std::fs::remove_dir_all(&base);
    }
}
