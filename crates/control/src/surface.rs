// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live agent surface: HTTP static board + review artifacts + WebSocket feed.

use crate::events::EventBus;
use crate::mcp::AppState;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

const BOARD_HTML: &str = include_str!("../static/board.html");
const DIFF_PEEK_LINES: usize = 48;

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

async fn handle_conn(
    mut stream: TcpStream,
    bus: Arc<EventBus>,
    review: PathBuf,
    state: Arc<Mutex<AppState>>,
) -> Result<()> {
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first = req.lines().next().unwrap_or("");
    let raw_path = first.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path, ""),
    };

    if is_websocket_upgrade(&req) && path == "/ws" {
        return accept_ws_with_preface(stream, &buf[..n], bus).await;
    }

    if path == "/" || path == "/board" || path == "/board.html" || path == "/index.html" {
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

fn is_websocket_upgrade(req: &str) -> bool {
    let lower = req.to_ascii_lowercase();
    lower.contains("upgrade: websocket") && lower.contains("sec-websocket-key:")
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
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
