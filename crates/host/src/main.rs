// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard agent host: session, stub/model turns (H2), project mounts, chat → MCP tools.

mod mount;
mod provider;
mod toolchain;
mod turn;
mod workspace_fs;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use provider::ModelConfig;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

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

#[derive(Debug, Clone, Serialize)]
struct ChatMessage {
    role: String,
    text: String,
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
    /// P2: host-local promote/golden/board steps executed without an LLM round.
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
    model: ModelConfig,
    /// Recent host_op / tool strips for context packing.
    recent_ops: Vec<BoardOpBrief>,
    debugger: DebuggerBrief,
    /// Last successful exec_build args (for host-local rebuild).
    last_build_args: Option<Value>,
    last_run_binary_path: Option<String>,
    /// Last run_binary args (path + argv) so host-local verify matches seed/golden.
    last_run_binary_args: Option<Value>,
    cancel: Arc<AtomicBool>,
    turn: Option<JoinHandle<()>>,
}

impl HostState {
    fn new(control: String, workspace: PathBuf, model: ModelConfig) -> Self {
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
            model,
            recent_ops: Vec::new(),
            debugger: DebuggerBrief::default(),
            last_build_args: None,
            last_run_binary_path: None,
            last_run_binary_args: None,
            cancel: Arc::new(AtomicBool::new(false)),
            turn: None,
        }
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
            "model": self.model.model,
            "debugger": self.debugger,
        })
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
        return Err(anyhow!("github requires source (https://github.com/... URL)"));
    }
    let toolchain_raw = body
        .get("toolchain")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    let toolchain = toolchain::ToolchainProfile::parse(toolchain_raw)?.as_str().to_string();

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
        return Ok(format!("Extracted uploaded zip ({n} files) into project dir."));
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
    st.status = HostStatus::Starting;
    let control = st.control.clone();
    let cancel = Arc::clone(&st.cancel);
    let state_bg = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        turn::run_stub_turn(control, cancel, state_bg).await;
    });
    st.turn = Some(handle);
    Ok(st.snapshot())
}

async fn start_chat_turn(state: Arc<Mutex<HostState>>, user_text: String) -> Result<Value> {
    let mut st = state.lock().await;
    match st.status {
        HostStatus::Starting | HostStatus::Running | HostStatus::Stopping => {
            return Ok(st.snapshot());
        }
        HostStatus::Idle | HostStatus::Error => {}
    }
    st.cancel.store(false, Ordering::SeqCst);
    st.last_error = None;
    st.status = HostStatus::Starting;
    let control = st.control.clone();
    let cancel = Arc::clone(&st.cancel);
    let model = st.model.clone();
    let use_model = model.ready();
    let state_bg = Arc::clone(&state);
    let handle = if use_model {
        tokio::spawn(async move {
            turn::run_model_turn(control, cancel, state_bg, model, user_text).await;
        })
    } else {
        tokio::spawn(async move {
            turn::run_stub_turn(control, cancel, state_bg).await;
        })
    };
    st.turn = Some(handle);
    Ok(st.snapshot())
}

async fn stop_turn(state: Arc<Mutex<HostState>>) -> Value {
    let mut st = state.lock().await;
    st.cancel.store(true, Ordering::SeqCst);
    if matches!(st.status, HostStatus::Starting | HostStatus::Running) {
        st.status = HostStatus::Stopping;
    }
    let handle = st.turn.take();
    drop(st);
    if let Some(h) = handle {
        let _ = h.await;
    }
    let mut st = state.lock().await;
    if st.status == HostStatus::Stopping {
        st.status = HostStatus::Idle;
    }
    st.snapshot()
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
    let raw = read_http_message(stream, 4 * 1024 * 1024).await?;
    if raw.is_empty() {
        return Ok(());
    }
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
        ("POST", "/stop") => (200, stop_turn(Arc::clone(&state)).await),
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
                st.workspace.clone()
            };
            match create_project(&workspace, &body_json) {
                Ok(project) => {
                    let mut st = state.lock().await;
                    st.chat.clear();
                    if project.kind == "chat" && project.mount_status == "ready" {
                        let mode = if st.model.ready() {
                            "model provider tool loop"
                        } else {
                            "stub host turn"
                        };
                        st.chat.push(ChatMessage {
                            role: "system".into(),
                            text: format!(
                                "Project {} ({}) ready at {}. Send a message to run a {mode}.",
                                project.name, project.id, project.workspace_path
                            ),
                        });
                    }
                    let ok = project.mount_status == "ready"
                        || project.mount_status == "sandbox_ready";
                    st.project = Some(project.clone());
                    (
                        200,
                        json!({
                            "ok": ok,
                            "project": project,
                            "status": st.status,
                            "session_id": st.session_id,
                            "provider": st.model.label(),
                            "provider_ready": st.model.ready(),
                        }),
                    )
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/chat") => {
            let st = state.lock().await;
            (
                200,
                json!({
                    "ok": true,
                    "chat": st.chat,
                    "project": st.project,
                    "provider": st.model.label(),
                    "provider_ready": st.model.ready(),
                }),
            )
        }
        ("POST", "/chat") => {
            let text = body_json
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let Some(text) = text else {
                return write_json(
                    stream,
                    400,
                    &json!({ "ok": false, "error": "message required" }),
                )
                .await;
            };
            let (assistant_placeholder, reject) = {
                let mut st = state.lock().await;
                if st.project.as_ref().map(|p| p.kind.as_str()) != Some("chat") {
                    (
                        String::new(),
                        Some(json!({ "ok": false, "error": "active project kind must be chat" })),
                    )
                } else if st.model.wants_live() && !st.model.ready() {
                    (
                        String::new(),
                        Some(json!({
                            "ok": false,
                            "error": "live model provider selected but PETARD_MODEL_API_KEY (or OPENAI_API_KEY / XAI_API_KEY / OPENROUTER_API_KEY) is unset",
                            "provider": st.model.label(),
                            "provider_ready": false,
                        })),
                    )
                } else {
                    let placeholder = if st.model.ready() {
                        "Running model tool loop against control…".to_string()
                    } else {
                        "Running stub host turn (launch / get_regs / project)…".to_string()
                    };
                    st.chat.push(ChatMessage {
                        role: "user".into(),
                        text: text.clone(),
                    });
                    st.chat.push(ChatMessage {
                        role: "assistant".into(),
                        text: placeholder.clone(),
                    });
                    (placeholder, None)
                }
            };
            if let Some(err) = reject {
                return write_json(stream, 400, &err).await;
            }
            let _ = assistant_placeholder;
            match start_chat_turn(Arc::clone(&state), text.clone()).await {
                Ok(v) => {
                    let mut out = v;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("ok".into(), json!(true));
                        obj.insert("accepted_message".into(), json!(text));
                    }
                    (200, out)
                }
                Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
            }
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
            let st = state.lock().await;
            match workspace_fs::require_project_root(st.project.as_ref())
                .and_then(|root| workspace_fs::write_file(&root, &rel, &content))
            {
                Ok(v) => (200, v),
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/toolchains") => (200, json!({ "ok": true, "toolchains": toolchain::profiles_json() })),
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
                            let build_ms = v
                                .get("build_ms")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                            let cache = v
                                .get("cache")
                                .and_then(|x| x.as_str())
                                .unwrap_or("miss");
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
                            turn::emit_host_op_pub(
                                "exec_build",
                                &summary,
                                ok,
                                None,
                                build_ms,
                            )
                            .await;
                            {
                                let mut st = state.lock().await;
                                st.last_build_ms = build_ms;
                                st.last_build_cache = Some(cache.to_string());
                                if cache == "hit" {
                                    st.build_cache_hits =
                                        st.build_cache_hits.saturating_add(1);
                                } else {
                                    st.build_cache_misses =
                                        st.build_cache_misses.saturating_add(1);
                                    st.rebuilds_this_turn =
                                        st.rebuilds_this_turn.saturating_add(1);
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
        _ => (
            404,
            json!({
                "error": "not found",
                "paths": [
                    "/health", "/status", "/start", "/stop", "/last_error",
                    "/project", "/chat",
                    "/workspace/list", "/workspace/read", "/workspace/write",
                    "/toolchains", "/exec_build", "/run_binary"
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
        404 => "Not Found",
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
    serve_http(&bind, state).await
}
