// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard agent host (H0): session + stub turn loop over control MCP (:7400).
//! Attach API for the IDE shell: start / stop / status / last_error.

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[derive(Parser, Debug)]
#[command(
    name = "petard-host",
    about = "Petard agent host — MCP client + attach HTTP API (H0)"
)]
struct Cli {
    /// Control MCP address (newline-delimited JSON-RPC)
    #[arg(long, default_value = "127.0.0.1:7400")]
    control: String,

    /// Attach API bind (HTTP)
    #[arg(long, default_value = "127.0.0.1:7420")]
    bind: String,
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

struct HostState {
    status: HostStatus,
    session_id: String,
    last_error: Option<String>,
    turns_completed: u64,
    ops_started: u64,
    control: String,
    cancel: Arc<AtomicBool>,
    turn: Option<JoinHandle<()>>,
}

impl HostState {
    fn new(control: String) -> Self {
        Self {
            status: HostStatus::Idle,
            session_id: new_session_id(),
            last_error: None,
            turns_completed: 0,
            ops_started: 0,
            control,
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
        })
    }
}

fn new_session_id() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!("host-{}", N.fetch_add(1, Ordering::Relaxed))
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
                // Skip unrelated notifications / other ids.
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
    if matches!(
        st.status,
        HostStatus::Starting | HostStatus::Running
    ) {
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

async fn handle_http(stream: &mut TcpStream, state: Arc<Mutex<HostState>>) -> Result<()> {
    let mut buf = vec![0u8; 8192];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first = req.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    let (status, body) = match (method, path) {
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
        ("POST", "/stop") => (200, stop_turn(state).await),
        _ => (
            404,
            json!({"error": "not found", "paths": ["/health", "/status", "/start", "/stop", "/last_error"]}),
        ),
    };

    let payload = serde_json::to_vec_pretty(&body)?;
    let reason = if status == 200 { "OK" } else if status == 404 { "Not Found" } else { "Error" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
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

    tracing::info!(%control, %bind, "petard-host starting (H0 stub turns)");
    let state = Arc::new(Mutex::new(HostState::new(control)));
    serve_http(&bind, state).await
}
