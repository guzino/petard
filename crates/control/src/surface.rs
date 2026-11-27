// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live agent surface: IDE shell + board + review artifacts + WebSocket feed.

use crate::events::EventBus;
use crate::mcp::AppState;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

const SHELL_HTML: &str = include_str!("../static/shell.html");
const BOARD_HTML: &str = include_str!("../static/board.html");
const DIFF_PEEK_LINES: usize = 48;

fn host_base() -> String {
    std::env::var("PETARD_HOST_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:7420".to_string())
}

pub async fn serve_surface(
    bind: &str,
    bus: Arc<EventBus>,
    review: PathBuf,
    state: Arc<Mutex<AppState>>,
) -> Result<()> {
    let listener = TcpListener::bind(bind).await.context("bind surface HTTP")?;
    tracing::info!(%bind, "petard live surface listening (HTTP + WS)");
    loop {
        let (stream, peer) = listener.accept().await?;
        let bus = Arc::clone(&bus);
        let review = review.clone();
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, bus, review, state).await {
                tracing::debug!(%peer, "surface client ended: {e:#}");
            }
        });
    }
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

async fn handle_conn(
    mut stream: TcpStream,
    bus: Arc<EventBus>,
    review: PathBuf,
    state: Arc<Mutex<AppState>>,
) -> Result<()> {
    // Full request (headers + body) so POST /api/project is not truncated mid-body.
    let raw = read_http_message(&mut stream, 4 * 1024 * 1024).await?;
    if raw.is_empty() {
        return Ok(());
    }
    let n = raw.len();
    let req = String::from_utf8_lossy(&raw);
    let first = req.lines().next().unwrap_or("");
    let raw_path = first.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path, ""),
    };

    if is_websocket_upgrade(&req) && path == "/ws" {
        return accept_ws_with_preface(stream, &raw[..n], bus).await;
    }

    if path == "/" || path == "/shell" || path == "/shell.html" || path == "/index.html" {
        write_http(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            SHELL_HTML.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    if path == "/board" || path == "/board.html" {
        write_http(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            BOARD_HTML.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    if path == "/health" {
        write_http(&mut stream, 200, "application/json", b"{\"ok\":true}").await?;
        return Ok(());
    }
    if let Some(rest) = path.strip_prefix("/api/host") {
        let sub = if rest.is_empty() { "/status" } else { rest };
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw)).await;
    }
    if path == "/api/project" || path.starts_with("/api/project/") {
        let sub = if path == "/api/project" {
            "/project"
        } else {
            path.trim_start_matches("/api")
        };
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw)).await;
    }
    if path == "/api/chat" || path.starts_with("/api/chat/") {
        let sub = if path == "/api/chat" {
            "/chat"
        } else {
            path.trim_start_matches("/api")
        };
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw)).await;
    }
    if path == "/events/recent" {
        let body = bus.recent_snapshot().to_string();
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    if path == "/api/ir" {
        let params = parse_query(query);
        let limit = params
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(200)
            .clamp(1, 2000);
        let app = state.lock().await;
        let body = app.session.ir.ui_view(limit).to_string();
        drop(app);
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    if path == "/api/ir/delta" {
        let params = parse_query(query);
        let since = params
            .get("since_version")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let app = state.lock().await;
        let body = app.session.ir.delta_since(since).to_string();
        drop(app);
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    // Host-local tools (workspace_*) emit board strips without going through control MCP.
    if path == "/events/host_op" && method_of(&req) == "POST" {
        let body_bytes = body_of(&raw);
        let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
        let tool = payload
            .get("tool")
            .and_then(|v| v.as_str())
            .unwrap_or("host_op")
            .to_string();
        let args_summary = payload
            .get("args_summary")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_string();
        let ok = payload
            .get("ok")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let error = payload
            .get("error")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let duration_ms = payload
            .get("duration_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let op_id = bus.next_op_id();
        let t0 = crate::events::now_ms();
        bus.emit_started(crate::events::OpStarted {
            op_id: op_id.clone(),
            tool: tool.clone(),
            args_summary,
            target_pid: None,
            press: None,
            t0_unix_ms: t0,
        });
        bus.emit_ended(crate::events::OpEnded {
            op_id,
            tool,
            status: if ok { "done".into() } else { "error".into() },
            duration_ms,
            press: None,
            stop_reason: None,
            error,
            target_pid: None,
            links: Vec::new(),
            t1_unix_ms: t0.saturating_add(duration_ms),
        });
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            br#"{"ok":true}"#,
        )
        .await?;
        return Ok(());
    }
    if path == "/companion" {
        let body = companion_payload(&state, &review, query).await;
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
        return Ok(());
    }
    if let Some(rel) = path.strip_prefix("/review/") {
        return serve_review_file(&mut stream, &review, rel).await;
    }
    write_http(&mut stream, 404, "text/plain; charset=utf-8", b"not found").await?;
    Ok(())
}

async fn companion_payload(state: &Arc<Mutex<AppState>>, review: &Path, query: &str) -> String {
    let params = parse_query(query);
    let tool = params.get("tool").map(String::as_str);
    let pid = params
        .get("pid")
        .and_then(|s| s.parse::<i32>().ok());
    let op_id = params.get("op_id").cloned();

    let app = state.lock().await;
    let ir = app.session.ir.companion_view(tool, pid);
    drop(app);

    let diff_peek = read_peek(review, "DIFF.ir.patch")
        .or_else(|| read_peek(review, "DIFF.patch"))
        .unwrap_or_default();
    let status_peek = read_peek(review, "STATUS.md").unwrap_or_default();
    let has_dashboard = review.join("dashboard.html").is_file();
    let has_ir_file = review.join("ir.json").is_file();

    json!({
        "type": "companion",
        "op_id": op_id,
        "ir": ir,
        "projection": {
            "has_dashboard": has_dashboard,
            "has_ir_file": has_ir_file,
            "dashboard_href": if has_dashboard { Some("/review/dashboard.html") } else { None::<&str> },
            "ir_href": if has_ir_file { Some("/review/ir.json") } else { None::<&str> },
            "diff_peek": diff_peek,
            "status_peek": status_peek,
        }
    })
    .to_string()
}

fn parse_query(query: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((a, b)) => (a, b),
            None => (part, ""),
        };
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn read_peek(review: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(review.join(name)).ok()?;
    let mut lines = text.lines().take(DIFF_PEEK_LINES).collect::<Vec<_>>();
    let truncated = text.lines().count() > DIFF_PEEK_LINES;
    if truncated {
        lines.push("...");
    }
    Some(lines.join("\n"))
}

async fn serve_review_file(stream: &mut TcpStream, review: &Path, rel: &str) -> Result<()> {
    let rel = percent_decode(rel);
    let joined = match safe_join(review, &rel) {
        Some(p) => p,
        None => {
            write_http(stream, 404, "text/plain; charset=utf-8", b"not found").await?;
            return Ok(());
        }
    };
    match std::fs::read(&joined) {
        Ok(bytes) => {
            let ct = content_type(&joined);
            write_http(stream, 200, ct, &bytes).await?;
        }
        Err(_) => {
            write_http(stream, 404, "text/plain; charset=utf-8", b"not found").await?;
        }
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((a << 4) | b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let mut clean = PathBuf::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let rooted = root.join(&clean);
    if !rooted.starts_with(root) {
        return None;
    }
    Some(rooted)
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "patch" | "diff" | "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn method_of(req: &str) -> &str {
    req.lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or("GET")
}

fn is_websocket_upgrade(req: &str) -> bool {
    let lower = req.to_ascii_lowercase();
    lower.contains("upgrade: websocket") && lower.contains("sec-websocket-key:")
}

fn body_of(raw: &[u8]) -> Vec<u8> {
    match raw.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(sep) if sep + 4 <= raw.len() => raw[sep + 4..].to_vec(),
        _ => Vec::new(),
    }
}

/// Proxy shell attach/project/chat calls to petard-host (same-origin for the browser).
fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

async fn proxy_host(
    stream: &mut TcpStream,
    method: &str,
    subpath: &str,
    body: Vec<u8>,
) -> Result<()> {
    let base = host_base();
    let url_path = match subpath {
        "/" | "" => "/status",
        p if p.starts_with('/') => p,
        _ => return write_http(stream, 404, "text/plain; charset=utf-8", b"not found").await,
    };
    let host_url = base.trim_end_matches('/');
    let host_addr = match host_url.strip_prefix("http://") {
        Some(rest) => rest
            .split_once('/')
            .map(|(addr, _)| addr.to_string())
            .unwrap_or_else(|| rest.to_string()),
        None => {
            let body = json!({
                "status": "error",
                "last_error": format!("invalid PETARD_HOST_URL: {base}"),
                "ok": false
            })
            .to_string();
            return write_http(
                stream,
                502,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await;
        }
    };
    match forward_http(&host_addr, method, url_path, &body).await {
        Ok((code, body)) => {
            write_http(stream, code, "application/json; charset=utf-8", &body).await
        }
        Err(e) => {
            let body = json!({
                "status": "error",
                "last_error": format!("petard-host unreachable at {base}: {e}"),
                "ok": false,
                "hint": "Start host with the compose entrypoint (petard-host on :7420) or set PETARD_HOST_URL."
            })
            .to_string();
            write_http(
                stream,
                502,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await
        }
    }
}

async fn forward_http(
    addr: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>)> {
    let mut up = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connect petard-host at {addr}"))?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    up.write_all(req.as_bytes()).await?;
    if !body.is_empty() {
        up.write_all(body).await?;
    }
    up.flush().await?;
    let mut raw = Vec::new();
    up.read_to_end(&mut raw).await?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("host response missing header terminator"))?;
    let header = std::str::from_utf8(&raw[..sep]).unwrap_or("");
    let status = header
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let body = raw[sep + 4..].to_vec();
    Ok((status, body))
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

/// Accept WebSocket when the HTTP request was already read from the socket.
async fn accept_ws_with_preface(
    stream: TcpStream,
    preface: &[u8],
    bus: Arc<EventBus>,
) -> Result<()> {
    // Put bytes back: use a Cursor-backed combine. Simpler path: parse key and
    // complete handshake manually, then frame with tungstenite on the stream.
    // Prefer: PeekableIO - custom AsyncRead that yields preface first.
    let stream = PrefaceStream::new(stream, preface.to_vec());
    let ws = accept_async(stream)
        .await
        .context("websocket accept")?;
    let (mut sink, mut stream) = ws.split();

    // Initial snapshot so a late browser catches recent ops.
    let snap = bus.recent_snapshot().to_string();
    sink.send(Message::Text(snap.into())).await.ok();

    let mut rx = bus.subscribe();
    loop {
        tokio::select! {
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(line) => {
                        if sink.send(Message::Text(line.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

/// TcpStream wrapper that replays buffered request bytes before reading the socket.
struct PrefaceStream {
    inner: TcpStream,
    preface: Vec<u8>,
    pos: usize,
}

impl PrefaceStream {
    fn new(inner: TcpStream, preface: Vec<u8>) -> Self {
        Self {
            inner,
            preface,
            pos: 0,
        }
    }
}

impl tokio::io::AsyncRead for PrefaceStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.preface.len() {
            let rest = &self.preface[self.pos..];
            let n = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..n]);
            self.pos += n;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PrefaceStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
