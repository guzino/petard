// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard agent host: session, stub turns, project mounts (I1/I2), chat → MCP tools.

mod mount;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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

struct HostState {
    status: HostStatus,
    session_id: String,
    last_error: Option<String>,
    turns_completed: u64,
    ops_started: u64,
    control: String,
    workspace: PathBuf,
    project: Option<Project>,
    chat: Vec<ChatMessage>,
    cancel: Arc<AtomicBool>,
    turn: Option<JoinHandle<()>>,
}

impl HostState {
    fn new(control: String, workspace: PathBuf) -> Self {
        Self {
            status: HostStatus::Idle,
            session_id: new_session_id(),
            last_error: None,
            turns_completed: 0,
            ops_started: 0,
            control,
            workspace,
            project: None,
            chat: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            turn: None,
        }
    }

    fn snapshot(&self) -> Value {
        json!({
            "status": self.status,
            "session_id": self.session_id,
            "last_error": self.last_error,
            "turns_completed": self.turns_completed,
            "ops_started": self.ops_started,
            "control": self.control,
            "ok": self.status != HostStatus::Error,
            "project": self.project,
            "chat": self.chat,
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

struct McpClient {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    next_id: u64,
}

impl McpClient {
    async fn connect(addr: &str) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .with_context(|| format!("connect control MCP at {addr}"))?;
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
        "# {}\n\n- id: `{}`\n- kind: `{}`\n- source: `{}`\n- workspace: `{}`\n- mount: `{}`\n- note: {}\n",
        project.name,
        project.id,
        project.kind,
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
        source,
        workspace_path,
        mount_status,
        mount_note,
    };
    write_project_marker(workspace, &project)?;
    // Also drop a copy of the marker inside the project dir when it exists.
    if dest.is_dir() {
        let _ = std::fs::write(
            dest.join("PROJECT.md"),
            format!(
                "# {}\n\n- id: `{}`\n- kind: `{}`\n- mount: `{}`\n- note: {}\n",
                project.name, project.id, project.kind, project.mount_status, project.mount_note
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

async fn run_stub_turn(control: String, cancel: Arc<AtomicBool>, state: Arc<Mutex<HostState>>) {
    let result = stub_turn_inner(&control, &cancel, &state).await;
    let mut st = state.lock().await;
    match result {
        Ok(ops) => {
            st.turns_completed = st.turns_completed.saturating_add(1);
            st.status = HostStatus::Idle;
            st.last_error = None;
            tracing::info!(ops, "stub turn complete");
        }
        Err(e) => {
            if cancel.load(Ordering::SeqCst) {
                st.status = HostStatus::Idle;
                st.last_error = None;
                tracing::info!("stub turn cancelled");
            } else {
                st.status = HostStatus::Error;
                st.last_error = Some(e.to_string());
                tracing::error!("stub turn failed: {e:#}");
            }
        }
    }
    st.turn = None;
    st.cancel.store(false, Ordering::SeqCst);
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

async fn start_turn(state: Arc<Mutex<HostState>>) -> Result<Value> {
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
        run_stub_turn(control, cancel, state_bg).await;
    });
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

fn parse_http_request(raw: &[u8]) -> Result<(String, String, Vec<u8>)> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = std::str::from_utf8(&raw[..sep.min(raw.len())]).unwrap_or("");
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let body = if sep + 4 <= raw.len() {
        raw[sep + 4..].to_vec()
    } else {
        Vec::new()
    };
    Ok((method, path, body))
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
    // Full headers+body so POST /project is not truncated across TCP reads.
    let raw = read_http_message(stream, 4 * 1024 * 1024).await?;
    if raw.is_empty() {
        return Ok(());
    }
    let (method, path, body_bytes) = parse_http_request(&raw)?;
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
        ("POST", "/start") => match start_turn(Arc::clone(&state)).await {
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
                        st.chat.push(ChatMessage {
                            role: "system".into(),
                            text: format!(
                                "Project {} ({}) ready. Send a message to run a host stub turn.",
                                project.name, project.id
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
                        }),
                    )
                }
                Err(e) => (400, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/chat") => {
            let st = state.lock().await;
            (200, json!({ "ok": true, "chat": st.chat, "project": st.project }))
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
            {
                let mut st = state.lock().await;
                if st.project.as_ref().map(|p| p.kind.as_str()) != Some("chat") {
                    return write_json(
                        stream,
                        400,
                        &json!({ "ok": false, "error": "active project kind must be chat" }),
                    )
                    .await;
                }
                st.chat.push(ChatMessage {
                    role: "user".into(),
                    text: text.clone(),
                });
                st.chat.push(ChatMessage {
                    role: "assistant".into(),
                    text: "Running stub host turn (launch / get_regs / project)…".into(),
                });
            }
            match start_turn(Arc::clone(&state)).await {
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
        _ => (
            404,
            json!({
                "error": "not found",
                "paths": [
                    "/health", "/status", "/start", "/stop", "/last_error",
                    "/project", "/chat"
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

    tracing::info!(%control, %bind, workspace = %workspace.display(), "petard-host starting");
    let state = Arc::new(Mutex::new(HostState::new(control, workspace)));
    serve_http(&bind, state).await
}
