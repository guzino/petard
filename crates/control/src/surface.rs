// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! L0 live agent surface: HTTP static board + WebSocket event feed.

use crate::events::EventBus;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::accept_async;

const BOARD_HTML: &str = include_str!("../static/board.html");

pub async fn serve_surface(bind: &str, bus: Arc<EventBus>) -> Result<()> {
    let listener = TcpListener::bind(bind).await.context("bind surface HTTP")?;
    tracing::info!(%bind, "petard live surface listening (HTTP + WS)");
    loop {
        let (stream, peer) = listener.accept().await?;
        let bus = Arc::clone(&bus);
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, bus).await {
                tracing::debug!(%peer, "surface client ended: {e:#}");
            }
        });
    }
}

async fn handle_conn(mut stream: TcpStream, bus: Arc<EventBus>) -> Result<()> {
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first = req.lines().next().unwrap_or("");
    let path = first.split_whitespace().nth(1).unwrap_or("/");

    if is_websocket_upgrade(&req) && (path == "/ws" || path.starts_with("/ws?")) {
        // Re-feed the buffered request into tungstenite via a peekable approach:
        // We already consumed bytes; rebuild by writing a custom accept.
        return accept_ws_with_preface(stream, &buf[..n], bus).await;
    }

    match path {
        "/" | "/board" | "/board.html" | "/index.html" => {
            write_http(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                BOARD_HTML.as_bytes(),
            )
            .await?;
        }
        "/health" => {
            write_http(&mut stream, 200, "application/json", b"{\"ok\":true}").await?;
        }
        "/events/recent" => {
            let body = bus.recent_snapshot().to_string();
            write_http(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await?;
        }
        _ => {
            write_http(&mut stream, 404, "text/plain; charset=utf-8", b"not found").await?;
        }
    }
    Ok(())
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
