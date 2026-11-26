// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host turn runners: offline stub sequence and live model tool loop (H2).

use crate::provider::{self, ChatMsg, ModelConfig};
use crate::toolchain;
use crate::workspace_fs;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::{ChatMessage, HostState, HostStatus};

struct McpClient {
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
        self.call(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }
}

async fn mcp_handshake(control: &str, cancel: &AtomicBool) -> Result<(McpClient, Value)> {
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

pub async fn run_stub_turn(control: String, cancel: Arc<AtomicBool>, state: Arc<Mutex<HostState>>) {
    let result = stub_turn_inner(&control, &cancel, &state).await;
    finish_turn(&state, &cancel, result, "stub").await;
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

    for (name, args) in steps {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("cancelled"));
        }
        tracing::info!(tool = name, "host tool call");
        client.tool(name, args).await?;
        ops += 1;
        {
            let mut st = state.lock().await;
            st.ops_started = st.ops_started.saturating_add(1);
        }
    }
    Ok(ops)
}

pub async fn run_model_turn(
    control: String,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<HostState>>,
    cfg: ModelConfig,
    user_text: String,
) {
    let result = model_turn_inner(&control, &cancel, &state, &cfg, &user_text).await;
    finish_turn(&state, &cancel, result, "model").await;
}

async fn model_turn_inner(
    control: &str,
    cancel: &AtomicBool,
    state: &Arc<Mutex<HostState>>,
    cfg: &ModelConfig,
    user_text: &str,
) -> Result<u64> {
    {
        let mut st = state.lock().await;
        st.status = HostStatus::Starting;
        st.last_error = None;
    }

    let (mut client, tools_raw) = mcp_handshake(control, cancel).await?;
    let mut openai_tools = provider::mcp_tools_to_openai(&tools_raw);
    openai_tools.extend(provider::host_local_tool_schemas());

    let (workspace_path, project_name, toolchain, history, outline) = {
        let st = state.lock().await;
        let path = st
            .project
            .as_ref()
            .map(|p| p.workspace_path.clone());
        let name = st.project.as_ref().map(|p| p.name.clone());
        let tc = st.project.as_ref().map(|p| p.toolchain.clone());
        let hist: Vec<(String, String)> = st
            .chat
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .map(|m| (m.role.clone(), m.text.clone()))
            .collect();
        let outline = st
            .project
            .as_ref()
            .and_then(|p| {
                let root = std::path::Path::new(&p.workspace_path);
                workspace_fs::list_dir(root, ".").ok()
            })
            .and_then(|v| {
                let entries = v.get("entries")?.as_array()?;
                let mut pairs: Vec<(String, bool)> = Vec::new();
                for e in entries {
                    let name = e.get("name")?.as_str()?.to_string();
                    let is_dir = e.get("is_dir").and_then(|x| x.as_bool()).unwrap_or(false);
                    pairs.push((name, is_dir));
                }
                Some(provider::pack_workspace_outline(&pairs))
            })
            .unwrap_or_default();
        (path, name, tc, hist, outline)
    };

    {
        let mut st = state.lock().await;
        st.status = HostStatus::Running;
    }

    let mut messages: Vec<ChatMsg> = Vec::new();
    let mut sys = provider::system_prompt(
        workspace_path.as_deref(),
        project_name.as_deref(),
        toolchain.as_deref(),
    );
    if !outline.is_empty() {
        sys.push_str(&outline);
    }
    messages.push(ChatMsg::system(sys));
    // Prior turns except the just-appended user message (already in history last).
    for (role, text) in history.iter().take(history.len().saturating_sub(1)) {
        if role == "user" {
            messages.push(ChatMsg::user(text.clone()));
        } else if role == "assistant" {
            // Skip our ephemeral "Running…" placeholders.
            if text.starts_with("Running stub") || text.starts_with("Running model") {
                continue;
            }
            messages.push(ChatMsg::assistant_text(text.clone()));
        }
    }
    messages.push(ChatMsg::user(user_text.to_string()));

    let mut ops = 0u64;
    let mut final_text = String::new();
    let mut turn_tools: Vec<String> = Vec::new();
    let mut close_loop_nudges: u32 = 0;
    let mut saw_workspace_write = false;
    let mut run_binary_ok_after_write: Option<bool> = None;

    // Helper: record host-local verify signal after each tool result.
    let note_tool_result = |name: &str,
                            result: &Value,
                            saw_ww: &mut bool,
                            rb_ok: &mut Option<bool>| {
        if name == "workspace_write" {
            *saw_ww = true;
            // New promote invalidates prior verify.
            *rb_ok = None;
        } else if name == "run_binary" && *saw_ww {
            let ok = result.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            *rb_ok = Some(ok);
        }
    };

    // Main rounds + optional host close-the-loop nudges with a few extra rounds.
    let mut round: u32 = 0;
    let max_total = cfg.max_rounds.saturating_add(8);
    while round < max_total {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("cancelled"));
        }
        // After the normal budget, only continue if we still have nudge budget used.
        if round >= cfg.max_rounds && close_loop_nudges == 0 {
            break;
        }
        tracing::info!(round, "model chat completions");
        let outcome = provider::chat_completions(cfg, &messages, &openai_tools).await?;
        let tool_calls = provider::extract_tool_calls(&outcome.message);

        if tool_calls.is_empty() {
            final_text = outcome
                .message
                .content
                .clone()
                .unwrap_or_else(|| "(no assistant text)".into());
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
            break;
        }

        // Keep the assistant tool_calls message in the transcript.
        messages.push(outcome.message);

        for (call_id, name, args) in tool_calls {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("cancelled"));
            }
            tracing::info!(tool = %name, "model tool call");
            turn_tools.push(name.clone());
            let t0 = std::time::Instant::now();
            let (result, board_ok, board_err, args_summary) =
                if provider::is_host_local_tool(&name) {
                    let summary = host_local_args_summary(&name, &args);
                    match run_host_local_tool(state, &name, &args).await {
                        Ok(v) => {
                            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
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
                } else {
                    let summary = args
                        .as_object()
                        .map(|o| {
                            o.keys()
                                .take(4)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "-".into());
                    match client.tool(&name, args).await {
                        Ok(v) => (v, true, None, summary),
                        Err(e) => {
                            let msg = e.to_string();
                            (json!({ "error": msg.clone() }), false, Some(msg), summary)
                        }
                    }
                };
            note_tool_result(
                &name,
                &result,
                &mut saw_workspace_write,
                &mut run_binary_ok_after_write,
            );
            let duration_ms = t0.elapsed().as_millis() as u64;
            if provider::is_host_local_tool(&name) {
                emit_host_op(&name, &args_summary, board_ok, board_err.as_deref(), duration_ms)
                    .await;
            }
            ops += 1;
            {
                let mut st = state.lock().await;
                st.ops_started = st.ops_started.saturating_add(1);
            }
            let content = provider::truncate_tool_content(&result, 8_000);
            let id = if call_id.is_empty() {
                format!("call_{ops}")
            } else {
                call_id
            };
            messages.push(ChatMsg::tool_result(id, content));
        }

        // Mid-turn: launched and promoted with no live memory proof yet.
        if close_loop_nudges < 2 {
            let has_launch = turn_tools.iter().any(|t| t == "launch" || t == "attach");
            let has_ww = turn_tools.iter().any(|t| t == "workspace_write");
            let has_wm = turn_tools.iter().any(|t| t == "write_memory");
            if has_launch && has_ww && !has_wm {
                tracing::info!("host mid-turn live-proof-before-promote nudge");
                close_loop_nudges += 1;
                messages.push(ChatMsg::user(
                    "Host check: you promoted after launch/attach without write_memory. \
                     If this is a wrong live value or trap, call write_memory NOW to prove \
                     golden under the debugger before further workspace_write. Then promote \
                     source to match, verify run_binary, project."
                        .to_string(),
                ));
            }
        }

        round += 1;
        if outcome.finish_reason == "stop" && ops > 0 {
            // Some providers finish with stop after tools; ask once more without forcing tools.
            continue;
        }
    }

    // If the model burned the budget on tools only, still try close-loop nudges.
    while final_text.is_empty() && close_loop_nudges < 2 && !cancel.load(Ordering::SeqCst) {
        let Some(nudge) = provider::close_loop_gap(&turn_tools, run_binary_ok_after_write) else {
            break;
        };
        tracing::info!(nudge = close_loop_nudges + 1, "host close-loop nudge after tool budget");
        close_loop_nudges += 1;
        messages.push(ChatMsg::user(nudge.to_string()));
        for extra in 0..4u32 {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            tracing::info!(extra, "model chat completions (close-loop)");
            let outcome = provider::chat_completions(cfg, &messages, &openai_tools).await?;
            let tool_calls = provider::extract_tool_calls(&outcome.message);
            if tool_calls.is_empty() {
                final_text = outcome
                    .message
                    .content
                    .clone()
                    .unwrap_or_else(|| format!("Completed {ops} tool call(s)."));
                // Re-check gap for a second nudge on next while iteration.
                if close_loop_nudges < 2
                    && provider::close_loop_gap(&turn_tools, run_binary_ok_after_write).is_some()
                {
                    messages.push(ChatMsg::assistant_text(final_text.clone()));
                    final_text.clear();
                }
                break;
            }
            messages.push(outcome.message);
            for (call_id, name, args) in tool_calls {
                turn_tools.push(name.clone());
                let t0 = std::time::Instant::now();
                let (result, board_ok, board_err, args_summary) =
                    if provider::is_host_local_tool(&name) {
                        let summary = host_local_args_summary(&name, &args);
                        match run_host_local_tool(state, &name, &args).await {
                            Ok(v) => {
                                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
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
                    } else {
                        let summary = args
                            .as_object()
                            .map(|o| {
                                o.keys()
                                    .take(4)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join(",")
                            })
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "-".into());
                        match client.tool(&name, args).await {
                            Ok(v) => (v, true, None, summary),
                            Err(e) => {
                                let msg = e.to_string();
                                (json!({ "error": msg.clone() }), false, Some(msg), summary)
                            }
                        }
                    };
                note_tool_result(
                    &name,
                    &result,
                    &mut saw_workspace_write,
                    &mut run_binary_ok_after_write,
                );
                let duration_ms = t0.elapsed().as_millis() as u64;
                if provider::is_host_local_tool(&name) {
                    emit_host_op(
                        &name,
                        &args_summary,
                        board_ok,
                        board_err.as_deref(),
                        duration_ms,
                    )
                    .await;
                }
                ops += 1;
                {
                    let mut st = state.lock().await;
                    st.ops_started = st.ops_started.saturating_add(1);
                }
                let content = provider::truncate_tool_content(&result, 8_000);
                let id = if call_id.is_empty() {
                    format!("call_{ops}")
                } else {
                    call_id
                };
                messages.push(ChatMsg::tool_result(id, content));
            }
        }
    }

    if final_text.is_empty() {
        // Cap reached with only tool rounds — one last completion without tools for a summary.
        if !cancel.load(Ordering::SeqCst) {
            let outcome = provider::chat_completions(cfg, &messages, &[]).await;
            if let Ok(o) = outcome {
                final_text = o
                    .message
                    .content
                    .unwrap_or_else(|| format!("Completed {ops} tool call(s)."));
            } else {
                final_text = format!("Completed {ops} tool call(s).");
            }
        } else {
            return Err(anyhow!("cancelled"));
        }
    }
    if close_loop_nudges > 0 {
        tracing::info!(
            tools = turn_tools.len(),
            nudges = close_loop_nudges,
            gap_cleared =
                provider::close_loop_gap(&turn_tools, run_binary_ok_after_write).is_none(),
            "close-loop nudge finished"
        );
    }

    {
        let mut st = state.lock().await;
        // Replace trailing placeholder assistant line if present.
        if let Some(last) = st.chat.last_mut() {
            if last.role == "assistant"
                && (last.text.starts_with("Running stub") || last.text.starts_with("Running model"))
            {
                last.text = final_text.clone();
            } else {
                st.chat.push(ChatMessage {
                    role: "assistant".into(),
                    text: final_text.clone(),
                });
            }
        } else {
            st.chat.push(ChatMessage {
                role: "assistant".into(),
                text: final_text,
            });
        }
    }

    Ok(ops)
}

fn host_local_args_summary(name: &str, args: &Value) -> String {
    match name {
        "workspace_write" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let n = args
                .get("content")
                .and_then(|v| v.as_str())
                .map(|s| s.len())
                .unwrap_or(0);
            format!("path={path}, bytes={n}")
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
        _ => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            format!("path={path}")
        }
    }
}

async fn run_host_local_tool(
    state: &Arc<Mutex<HostState>>,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let st = state.lock().await;
    let root = workspace_fs::require_project_root(st.project.as_ref())?;
    match name {
        "workspace_list" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            workspace_fs::list_dir(&root, path)
        }
        "workspace_read" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("path required"))?;
            workspace_fs::read_file(&root, path)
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
            workspace_fs::write_file(&root, path, content)
        }
        "exec_build" | "run_binary" => {
            let profile = toolchain::ToolchainProfile::parse(
                st.project
                    .as_ref()
                    .map(|p| p.toolchain.as_str())
                    .unwrap_or("none"),
            )?;
            drop(st);
            match name {
                "exec_build" => toolchain::exec_build(&root, profile, args).await,
                _ => toolchain::run_binary(&root, profile, args).await,
            }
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
    let surface = std::env::var("PETARD_SURFACE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:7410".to_string());
    let url = format!(
        "{}/events/host_op",
        surface.trim_end_matches('/')
    );
    let body = json!({
        "tool": tool,
        "args_summary": args_summary,
        "ok": ok,
        "error": error,
        "duration_ms": duration_ms,
    });
    if let Err(e) = post_json_loopback(&url, &body).await {
        tracing::warn!(%tool, "failed to emit host_op to board: {e:#}");
    }
}

async fn post_json_loopback(url: &str, body: &Value) -> Result<()> {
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
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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

async fn finish_turn(
    state: &Arc<Mutex<HostState>>,
    cancel: &AtomicBool,
    result: Result<u64>,
    kind: &str,
) {
    let mut st = state.lock().await;
    match result {
        Ok(ops) => {
            st.turns_completed = st.turns_completed.saturating_add(1);
            st.status = HostStatus::Idle;
            st.last_error = None;
            if kind == "stub" {
                if let Some(last) = st.chat.last_mut() {
                    if last.role == "assistant"
                        && (last.text.starts_with("Running stub")
                            || last.text.starts_with("Running model"))
                    {
                        last.text = format!(
                            "Stub turn complete ({ops} tool calls: reset/launch/get_regs/project/reset)."
                        );
                    }
                }
            }
            tracing::info!(ops, kind, "turn complete");
        }
        Err(e) => {
            if cancel.load(Ordering::SeqCst) {
                st.status = HostStatus::Idle;
                st.last_error = None;
                tracing::info!(kind, "turn cancelled");
            } else {
                st.status = HostStatus::Error;
                st.last_error = Some(e.to_string());
                tracing::error!(kind, "turn failed: {e:#}");
                if let Some(last) = st.chat.last_mut() {
                    if last.role == "assistant"
                        && (last.text.starts_with("Running stub")
                            || last.text.starts_with("Running model"))
                    {
                        last.text = format!("Turn failed: {e}");
                    }
                }
            }
        }
    }
    st.turn = None;
    st.cancel.store(false, Ordering::SeqCst);
}
