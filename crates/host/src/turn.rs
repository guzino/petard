// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host turn runners: offline stub sequence and live model tool loop (H2).

use crate::provider::{self, ChatMsg, ModelConfig};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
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
    let openai_tools = provider::mcp_tools_to_openai(&tools_raw);

    let (workspace_path, project_name, history) = {
        let st = state.lock().await;
        let path = st
            .project
            .as_ref()
            .map(|p| p.workspace_path.clone());
        let name = st.project.as_ref().map(|p| p.name.clone());
        let hist: Vec<(String, String)> = st
            .chat
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .map(|m| (m.role.clone(), m.text.clone()))
            .collect();
        (path, name, hist)
    };

    {
        let mut st = state.lock().await;
        st.status = HostStatus::Running;
    }

    let mut messages: Vec<ChatMsg> = Vec::new();
    messages.push(ChatMsg::system(provider::system_prompt(
        workspace_path.as_deref(),
        project_name.as_deref(),
    )));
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

    for round in 0..cfg.max_rounds {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("cancelled"));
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
            break;
        }

        // Keep the assistant tool_calls message in the transcript.
        messages.push(outcome.message);

        for (call_id, name, args) in tool_calls {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("cancelled"));
            }
            tracing::info!(tool = %name, "model tool call");
            let result = match client.tool(&name, args).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            };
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

        if outcome.finish_reason == "stop" && ops > 0 {
            // Some providers finish with stop after tools; ask once more without forcing tools.
            continue;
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
