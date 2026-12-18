// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Surface HTTP + WebSocket API for the native app and `petard-host`: IR, review,
//! constraints, snapshots, host proxy, review artifacts, and the live op feed.

use crate::events::EventBus;
use crate::host_routes::{HostRoutes, TOKEN_HEADER};
use crate::ir::ConstraintSource;
use crate::mcp::AppState;
use crate::memory::MemoryView;
use crate::review::{self, DiffScope, ReviewError, ViewQuery};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    /// Test-only petard-host address for this test's runtime thread, so a test can stand
    /// in for the host without the process-wide `PETARD_HOST_URL`.
    pub(crate) static HOST_BASE_FOR_TEST: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

fn host_base() -> String {
    #[cfg(test)]
    if let Some(base) = HOST_BASE_FOR_TEST.with(|b| b.borrow().clone()) {
        return base;
    }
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
    host: Arc<HostRoutes>,
    memory: Arc<MemoryView>,
    sandbox_backend: &str,
) -> Result<()> {
    let listener = TcpListener::bind(bind).await.context("bind surface HTTP")?;
    tracing::info!(%bind, host_guard = host.guard_label(), "petard live surface listening (HTTP + WS)");
    let health = health_body(&host, sandbox_backend).into();
    serve_listener(listener, bus, review, state, host, memory, health).await
}

/// Fixed for the life of the process, and built once so `/health` never waits on
/// `AppState` (held across a running `continue`).
fn health_body(host: &HostRoutes, sandbox_backend: &str) -> String {
    json!({
        "ok": true,
        "host_guard": host.guard_label(),
        // The public key human-only routes are checked against (not a secret), so the
        // desktop app can tell whether the stack trusts its key.
        "human_key": host.human_key(),
        "version": env!("CARGO_PKG_VERSION"),
        "sandbox_backend": sandbox_backend,
    })
    .to_string()
}

pub(crate) async fn serve_listener(
    listener: TcpListener,
    bus: Arc<EventBus>,
    review: PathBuf,
    state: Arc<Mutex<AppState>>,
    host: Arc<HostRoutes>,
    memory: Arc<MemoryView>,
    health: Arc<str>,
) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let bus = Arc::clone(&bus);
        let review = review.clone();
        let state = Arc::clone(&state);
        let host = Arc::clone(&host);
        let memory = Arc::clone(&memory);
        let health = Arc::clone(&health);
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, bus, review, state, host, memory, health).await {
                tracing::debug!(%peer, "surface client ended: {e:#}");
            }
        });
    }
}

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_STANDARD_BODY_BYTES: usize = 4 * 1024 * 1024;
/// `POST /api/chat` carries base64 attachments (issue #173); the host enforces the real limits.
const MAX_CHAT_BODY_BYTES: usize = 12 * 1024 * 1024;
const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;

async fn read_http_head(stream: &mut TcpStream) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = buf[..sep + 4].to_vec();
            let prefix = buf[sep + 4..].to_vec();
            return Ok(Some((head, prefix)));
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            anyhow::bail!("HTTP header too large");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some((buf, Vec::new())));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn read_remaining_body(
    stream: &mut TcpStream,
    mut body: Vec<u8>,
    content_len: usize,
) -> Result<Vec<u8>> {
    if body.len() >= content_len {
        body.truncate(content_len);
        return Ok(body);
    }
    let mut tmp = [0u8; 8192];
    while body.len() < content_len {
        let want = (content_len - body.len()).min(tmp.len());
        let n = stream.read(&mut tmp[..want]).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(body)
}

#[cfg(test)]
async fn read_http_message(stream: &mut TcpStream, max: usize) -> Result<Vec<u8>> {
    let Some((head, prefix)) = read_http_head(stream).await? else {
        return Ok(Vec::new());
    };
    let head_str = String::from_utf8_lossy(&head);
    let content_len = header_value(&head_str, "content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if head.len().saturating_add(content_len) > max {
        anyhow::bail!("HTTP request too large");
    }
    let body = read_remaining_body(stream, prefix, content_len).await?;
    let mut raw = Vec::with_capacity(head.len() + body.len());
    raw.extend_from_slice(&head);
    raw.extend_from_slice(&body);
    Ok(raw)
}

async fn handle_conn(
    mut stream: TcpStream,
    bus: Arc<EventBus>,
    review: PathBuf,
    state: Arc<Mutex<AppState>>,
    host: Arc<HostRoutes>,
    memory: Arc<MemoryView>,
    health: Arc<str>,
) -> Result<()> {
    let Some((head_bytes, body_prefix)) = read_http_head(&mut stream).await? else {
        return Ok(());
    };
    let head_str = String::from_utf8_lossy(&head_bytes);
    let first = head_str.lines().next().unwrap_or("");
    let method = method_of(&head_str);
    let raw_path = first.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path, ""),
    };
    let content_len =
        header_value(&head_str, "content-length").and_then(|v| v.trim().parse::<usize>().ok());

    if method == "POST" && (path == "/api/project/upload" || path == "/api/host/project/upload") {
        let sub = with_query("/project/upload", query);
        let content_type =
            header_value(&head_str, "content-type").unwrap_or_else(|| "application/zip".into());
        return proxy_host_upload_stream(
            &mut stream,
            &sub,
            &content_type,
            content_len,
            &body_prefix,
        )
        .await;
    }

    let eff_len = content_len.unwrap_or(0);
    let max_body = if method == "POST" && path == "/api/chat" {
        MAX_CHAT_BODY_BYTES
    } else {
        MAX_STANDARD_BODY_BYTES
    };
    if eff_len > max_body {
        let body = json!({
            "ok": false,
            "error": "payload_too_large",
            "max_bytes": max_body,
        })
        .to_string();
        return write_http(
            &mut stream,
            413,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    }

    let body = read_remaining_body(&mut stream, body_prefix, eff_len).await?;
    let mut raw = Vec::with_capacity(head_bytes.len() + body.len());
    raw.extend_from_slice(&head_bytes);
    raw.extend_from_slice(&body);
    let n = raw.len();
    let req = String::from_utf8_lossy(&raw);

    // Before any routing: a human-only action runs only when the desktop app signed it.
    if HostRoutes::is_human_route(method, path) {
        if let Err(reply) =
            host.authorize_human(method, path, query, &body, |h| header_value(&head_str, h))
        {
            let body = reply.body.map(|b| b.to_string()).unwrap_or_default();
            return write_http(
                &mut stream,
                reply.status,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await;
        }
    }

    if is_websocket_upgrade(&req) && path == "/ws" {
        return accept_ws_with_preface(stream, &raw[..n], bus).await;
    }

    if path == "/health" {
        write_http(&mut stream, 200, "application/json", health.as_bytes()).await?;
        return Ok(());
    }
    if crate::memory::is_memory_api(path) {
        let (status, body) = crate::memory::handle_with_body(
            &memory,
            method_of(&req),
            path,
            &parse_query(query),
            &body_of(&raw),
        );
        return write_http(
            &mut stream,
            status,
            "application/json; charset=utf-8",
            body.to_string().as_bytes(),
        )
        .await;
    }
    if HostRoutes::is_host_route(method_of(&req), path) {
        let token = header_value(&req, TOKEN_HEADER);
        let reply = host
            .handle(path, token.as_deref(), &body_of(&raw), &bus, &state)
            .await;
        let body = reply.body.map(|b| b.to_string()).unwrap_or_default();
        return write_http(
            &mut stream,
            reply.status,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    }
    // petard-host checks the signature on its own human-only routes (#778); pass it on.
    let human = human_sig_headers(&head_str);
    if let Some(rest) = path.strip_prefix("/api/host") {
        let sub = if rest.is_empty() { "/status" } else { rest };
        // The scripted test provider's routes (#983) take the host token; no other route
        // ever gets it through this proxy.
        let mut headers = human.clone();
        headers.extend(script_token_header(sub, &head_str));
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &headers).await;
    }
    if path == "/api/project"
        || path.starts_with("/api/project/")
        || path == "/api/projects"
        || path.starts_with("/api/projects/")
    {
        let sub = path.trim_start_matches("/api");
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if let Some(sub) = github_session_host_path(path) {
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if path == "/api/chat" || path.starts_with("/api/chat/") {
        let sub = if path == "/api/chat" {
            "/chat"
        } else {
            path.trim_start_matches("/api")
        };
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if let Some(sub) = index_status_subpath(path) {
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if let Some(sub) = facts_subpath(path) {
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if let Some(sub) = terminal_subpath(path) {
        let sub = with_query(sub, query);
        return proxy_host(&mut stream, method_of(&req), &sub, body_of(&raw), &human).await;
    }
    if path == "/api/debug/lease" && method_of(&req) == "GET" {
        let lease_arc = Arc::clone(&state.lock().await.debugger_lease);
        let body = lease_arc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
            .to_string();
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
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
    if is_review_api(path) {
        let if_none_match = header_value(&req, "if-none-match");
        // Approve and reject pass the app's signed request on to petard-host, which only
        // acts on review feedback a person signed (#778).
        let evidence = HumanEvidence {
            method: method.to_string(),
            target: crate::human_sig::path_and_query(path, query),
            headers: human_sig_headers(&head_str),
        };
        let reply = review_api_signed(
            method_of(&req),
            path,
            query,
            &body_of(&raw),
            if_none_match,
            &state,
            Some(&evidence),
        )
        .await;
        return write_http(&mut stream, reply.status, reply.content_type, &reply.body).await;
    }
    if method_of(&req) == "GET" {
        if let Some(rev) = export_files_rev(path) {
            let reply = get_export_files(rev, query, &state).await;
            return write_http(&mut stream, reply.status, reply.content_type, &reply.body).await;
        }
    }
    if let Some(rel) = path.strip_prefix("/review/") {
        return serve_review_file(&mut stream, &review, rel).await;
    }
    write_http(&mut stream, 404, "text/plain; charset=utf-8", b"not found").await?;
    Ok(())
}

/// Host route for `GET /api/index/status`. The `/api` prefix is stripped, same as facts.
fn github_session_host_path(path: &str) -> Option<&'static str> {
    match path {
        "/api/github/session" => Some("/github/session"),
        "/api/github/status" => Some("/github/status"),
        _ => None,
    }
}

fn index_status_subpath(path: &str) -> Option<&str> {
    (path == "/api/index/status").then(|| &path["/api".len()..])
}

/// Host route for a `/api/facts*` request. The path stays percent-encoded so item ids
/// containing `/` reach the host intact.
fn facts_subpath(path: &str) -> Option<&str> {
    (path == "/api/facts" || path.starts_with("/api/facts/")).then(|| &path["/api".len()..])
}

/// Host route for a `/api/terminal/sessions*` request (#293).
fn terminal_subpath(path: &str) -> Option<&str> {
    (path == "/api/terminal/sessions" || path.starts_with("/api/terminal/sessions/"))
        .then(|| &path["/api".len()..])
}

fn export_files_rev(path: &str) -> Option<u32> {
    let rest = path.strip_prefix("/review/revisions/")?;
    let (rev, tail) = rest.split_once('/')?;
    if tail != "export-files" {
        return None;
    }
    rev.parse().ok().filter(|n: &u32| *n > 0)
}

async fn get_export_files(rev: u32, query: &str, state: &Arc<Mutex<AppState>>) -> Reply {
    let params = parse_query(query);
    let Some(project_id) = params.get("project_id").cloned().filter(|s| !s.is_empty()) else {
        return Reply::bad("project_id required");
    };
    let Some(worktree_hash) = params
        .get("worktree_hash")
        .cloned()
        .filter(|s| !s.is_empty())
    else {
        return Reply::bad("worktree_hash required");
    };
    // Export (#978) asks for the base commit's side of each path too (`with_base=1`).
    let with_base = params.get("with_base").map(String::as_str) == Some("1");
    match with_app(state, move |app| {
        if with_base {
            app.review
                .export_files_with_base(&project_id, rev, &worktree_hash)
        } else {
            app.review.export_files(&project_id, rev, &worktree_hash)
        }
    })
    .await
    {
        Ok(Ok(body)) => Reply::ok(body),
        Ok(Err(err)) => Reply::error(err),
        Err(reply) => reply,
    }
}

fn is_review_api(path: &str) -> bool {
    ["/api/review", "/api/constraints", "/api/snapshots"]
        .iter()
        .any(|p| {
            path == *p
                || path
                    .strip_prefix(p)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

fn header_value(req: &str, name: &str) -> Option<String> {
    req.lines()
        .skip(1)
        .take_while(|l| !l.is_empty())
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Reply {
    fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            body: v.to_string().into_bytes(),
        }
    }

    fn ok(v: Value) -> Self {
        Self::json(200, &v)
    }

    fn error(e: ReviewError) -> Self {
        Self::json(e.status, &e.body)
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::error(ReviewError::bad_request(message))
    }

    fn not_found(reason: &str, message: impl Into<String>) -> Self {
        Self::json(404, &json!({ "reason": reason, "error": message.into() }))
    }
}

type Routed = std::result::Result<Reply, Reply>;

/// Review work touches the filesystem and git, so it runs off the async runtime.
async fn with_app<T, F>(state: &Arc<Mutex<AppState>>, f: F) -> std::result::Result<T, Reply>
where
    T: Send + 'static,
    F: FnOnce(&mut AppState) -> T + Send + 'static,
{
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || f(&mut state.blocking_lock()))
        .await
        .map_err(|e| {
            Reply::json(
                500,
                &json!({ "reason": "internal", "error": e.to_string() }),
            )
        })
}

fn parse_body<T: DeserializeOwned>(body: &[u8]) -> std::result::Result<T, Reply> {
    let src: &[u8] = if body.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        body
    };
    serde_json::from_slice(src).map_err(|e| Reply::bad(format!("invalid JSON body: {e}")))
}

fn query_u32(
    params: &std::collections::BTreeMap<String, String>,
    key: &str,
) -> std::result::Result<Option<u32>, Reply> {
    match params.get(key).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => s
            .parse()
            .map(Some)
            .map_err(|_| Reply::bad(format!("{key} must be a non-negative integer"))),
    }
}

#[derive(Deserialize)]
struct SessionReq {
    project_id: String,
    root: String,
    git_head: Option<String>,
}

#[derive(Deserialize)]
struct TouchReq {
    path: String,
    op_id: Option<String>,
}

#[derive(Deserialize)]
struct ApproveReq {
    revision: u32,
    note: Option<String>,
    #[serde(default)]
    create_snapshot: bool,
}

#[derive(Deserialize)]
struct ForceApproveReq {
    /// Required: the revision the person saw, 0 for the working tree. petard-host binds the
    /// feedback to it (#778).
    revision: u32,
    note: Option<String>,
}

/// `POST /api/review/base/repin` (#1015).
#[derive(Deserialize)]
struct RepinReq {
    project_id: String,
    /// The project's `HEAD` the person saw and confirmed.
    head: String,
}

/// `POST /api/review/hunks/discard` (#986).
#[derive(Deserialize)]
struct DiscardReq {
    project_id: String,
    revision: u32,
    /// The fingerprint of revision N the person saw and signed.
    #[serde(default)]
    tree_sha256: String,
    #[serde(default)]
    hunk_ids: Vec<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize)]
struct RejectReq {
    revision: u32,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    hunk_ids: Vec<String>,
    constraint: Option<ConstraintReq>,
}

#[derive(Deserialize)]
struct ConstraintReq {
    key: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    text: String,
    target: Option<String>,
    expression: Option<String>,
    #[serde(default)]
    memory: Option<crate::ir::MemoryConstraintSpec>,
}

impl ConstraintReq {
    /// `(key, kind)` after validation, so a bad constraint never half-applies a rejection.
    fn validated(&self) -> std::result::Result<(String, String), Reply> {
        let text = self.text.trim();
        if text.is_empty() {
            return Err(Reply::bad("constraint text required"));
        }
        let kind = self
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .unwrap_or("contract");
        if kind != "contract" && kind != "intent" {
            return Err(Reply::bad("constraint kind must be contract or intent"));
        }
        if let Some(ref mem) = self.memory {
            mem.validate().map_err(Reply::bad)?;
        }
        let key = self
            .key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| review::constraint_key_for(text));
        Ok((key, kind.to_string()))
    }

    /// The constraint's id, and the warning of a memory guard over Petard int3s already
    /// in its data (#850).
    fn apply(&self, app: &mut AppState) -> std::result::Result<(String, Option<Value>), Reply> {
        let (key, kind) = self.validated()?;
        let project_id = app.review.active_project_id().map(str::to_string);
        let (id, _) = app
            .session
            .ir
            .apply_constraint_with_memory(
                &key,
                &kind,
                self.text.trim(),
                self.target.as_deref(),
                self.expression.as_deref(),
                self.memory.as_ref(),
                ConstraintSource::Human,
                project_id.as_deref(),
            )
            .map_err(Reply::bad)?;
        // Applied again: it binds the target it names now (#845).
        let warned = self
            .memory
            .is_some()
            .then(|| app.session.guard_applied(&id))
            .flatten();
        Ok((id, warned))
    }
}

fn constraints_body(app: &AppState, project_override: Option<&str>) -> Value {
    let project_id = project_override.or_else(|| app.review.active_project_id());
    let items = review::constraint_items(&app.session.ir, project_id);
    json!({ "hash": review::constraints_hash(&items), "constraints": items })
}

/// Singular `/api/review*`, `/api/constraints*`, `/api/snapshots*`. Approve, reject,
/// constraint retirement, and workspace restore exist only here, never as MCP tools.
#[cfg(test)]
async fn review_api(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    if_none_match: Option<String>,
    state: &Arc<Mutex<AppState>>,
) -> Reply {
    review_api_signed(method, path, query, body, if_none_match, state, None).await
}

/// The signed request and its exact body, when the route was reached over HTTP.
type Signed<'a> = Option<(&'a HumanEvidence, &'a [u8])>;

/// The desktop app's signed request behind an approve or reject, already verified here.
/// petard-host checks the same signature again before it acts on the review feedback, so
/// a forged `POST /review/feedback` from the sandbox is refused there (#778).
#[derive(Debug, Clone, Default)]
struct HumanEvidence {
    method: String,
    target: String,
    headers: Vec<(&'static str, String)>,
}

async fn review_api_signed(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    if_none_match: Option<String>,
    state: &Arc<Mutex<AppState>>,
    evidence: Option<&HumanEvidence>,
) -> Reply {
    let signed = evidence.map(|e| (e, body));
    let params = parse_query(query);
    let routed = match (method, path) {
        ("GET", "/api/review") => get_view(&params, if_none_match, state).await,
        ("GET", "/api/review/context") => get_context(&params, state).await,
        ("GET", "/api/review/patch") => get_patch(&params, state).await,
        ("POST", "/api/review/touch") => post_touch(body, state).await,
        ("POST", "/api/review/approve") => post_approve(body, state, signed).await,
        ("POST", "/api/review/force-approve") => post_force_approve(body, state, signed).await,
        ("POST", "/api/review/revisions/last") => post_delete_last_revision(state).await,
        ("POST", "/api/review/reject") => post_reject(body, state, signed).await,
        ("POST", "/api/review/hunks/discard") => post_discard(body, state, signed).await,
        ("POST", "/api/review/base/repin") => post_repin(body, state).await,
        ("GET", "/api/constraints") => {
            let project_override = params.get("project_id").cloned();
            with_app(state, move |app| {
                Reply::ok(constraints_body(app, project_override.as_deref()))
            })
            .await
        }
        ("POST", "/api/constraints") => post_constraint(body, state).await,
        ("DELETE", p) if p.starts_with("/api/constraints/") => {
            retire_constraint(percent_decode(&p["/api/constraints/".len()..]), state).await
        }
        ("GET", "/api/snapshots") => {
            with_app(state, |app| match app.snapshots.list() {
                Ok(v) => Reply::ok(v),
                Err(e) => Reply::error(e.into()),
            })
            .await
        }
        ("POST", "/api/snapshots") => post_snapshot(body, state).await,
        ("POST", p) if p.starts_with("/api/snapshots/") && p.ends_with("/restore") => {
            let id = &p["/api/snapshots/".len()..p.len() - "/restore".len()];
            restore_snapshot(percent_decode(id), state).await
        }
        _ => Err(Reply::not_found(
            "no_route",
            format!("no route for {method} {path}"),
        )),
    };
    routed.unwrap_or_else(|r| r)
}

async fn get_view(
    params: &std::collections::BTreeMap<String, String>,
    if_none_match: Option<String>,
    state: &Arc<Mutex<AppState>>,
) -> Routed {
    let scope = params.get("scope").map(String::as_str).unwrap_or("");
    let scope = DiffScope::parse(scope)
        .ok_or_else(|| Reply::bad("scope must be cumulative, delta, or since_rev"))?;
    let q = ViewQuery {
        scope,
        rev: query_u32(params, "rev")?,
        base: query_u32(params, "base")?,
    };
    let seen = params
        .get("etag")
        .cloned()
        .or(if_none_match)
        .map(|s| s.trim().trim_matches('"').to_string());
    let view = with_app(state, move |app| {
        let AppState {
            session,
            review,
            snapshots,
            ..
        } = app;
        review.view_if_changed(
            &session.ir,
            || snapshots.list_meta().unwrap_or_default(),
            q,
            seen.as_deref(),
        )
    })
    .await?
    .map_err(Reply::error)?;
    let Some(view) = view else {
        return Ok(Reply {
            status: 304,
            content_type: "application/json; charset=utf-8",
            body: Vec::new(),
        });
    };
    serde_json::to_value(&view)
        .map(Reply::ok)
        .map_err(|e| Reply::error(e.into()))
}

async fn get_context(
    params: &std::collections::BTreeMap<String, String>,
    state: &Arc<Mutex<AppState>>,
) -> Routed {
    let path = params.get("path").cloned().unwrap_or_default();
    let start = query_u32(params, "start")?.ok_or_else(|| Reply::bad("start required"))?;
    let end = query_u32(params, "end")?.ok_or_else(|| Reply::bad("end required"))?;
    let rev = query_u32(params, "rev")?;
    let lines = with_app(state, move |app| app.review.context(&path, start, end, rev))
        .await?
        .map_err(Reply::error)?;
    Ok(Reply::ok(json!({ "lines": lines })))
}

async fn get_patch(
    params: &std::collections::BTreeMap<String, String>,
    state: &Arc<Mutex<AppState>>,
) -> Routed {
    let scope = params.get("scope").map(String::as_str).unwrap_or("");
    let scope =
        DiffScope::parse(scope).ok_or_else(|| Reply::bad("scope must be cumulative or delta"))?;
    let rev = query_u32(params, "rev")?;
    let patch = with_app(state, move |app| app.review.patch(scope, rev))
        .await?
        .map_err(Reply::error)?;
    Ok(Reply {
        status: 200,
        content_type: "text/plain; charset=utf-8",
        body: patch.into_bytes(),
    })
}

/// `POST /api/review/session`, the host's own call (#1015): a host route, so with
/// `PETARD_HOST_TOKEN` set only petard-host reaches it (`host_routes`). Registering an
/// open project again never moves its pinned base (`ReviewStore::register_session`).
pub(crate) async fn register_session_reply(
    body: &[u8],
    state: &Arc<Mutex<AppState>>,
) -> (u16, Value) {
    let reply = match post_session(body, state).await {
        Ok(r) | Err(r) => r,
    };
    let value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    (reply.status, value)
}

async fn post_session(body: &[u8], state: &Arc<Mutex<AppState>>) -> Routed {
    let req: SessionReq = parse_body(body)?;
    with_app(state, move |app| {
        let AppState {
            session, review, ..
        } = &mut *app;
        let out = review
            .register_session(
                &req.project_id,
                Path::new(&req.root),
                req.git_head.as_deref(),
                &session.ir,
            )
            .map_err(Reply::error)?;
        app.emit_constraints();
        app.emit_projection();
        Ok(Reply::ok(out))
    })
    .await?
}

async fn post_touch(body: &[u8], state: &Arc<Mutex<AppState>>) -> Routed {
    let req: TouchReq = parse_body(body)?;
    let (out, generation) = with_app(state, move |app| {
        app.review.touch(&req.path, req.op_id.as_deref())
    })
    .await?
    .map_err(Reply::error)?;
    schedule_live_refresh(Arc::clone(state), generation);
    Ok(Reply::ok(out))
}

/// Debounced live diff: only the last touch in a burst rescans and broadcasts.
fn schedule_live_refresh(state: Arc<Mutex<AppState>>, generation: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(review::TOUCH_DEBOUNCE).await;
        let _ = tokio::task::spawn_blocking(move || {
            let mut app = state.blocking_lock();
            if app.review.touch_generation() != generation {
                return;
            }
            match app.review.refresh_live(true) {
                Ok(()) => app.emit_projection(),
                Err(e) => tracing::warn!("live review refresh failed: {:?}", e.body),
            }
        })
        .await;
    });
}

async fn post_approve(body: &[u8], state: &Arc<Mutex<AppState>>, signed: Signed<'_>) -> Routed {
    let req: ApproveReq = parse_body(body)?;
    let revision = req.revision;
    let approval = stored_approval(signed);
    let (feedback, snapshot) = with_app(state, move |app| {
        let feedback = app
            .review
            .approve(req.revision, req.note.as_deref(), approval.as_ref())
            .map_err(Reply::error)?;
        let snapshot = req.create_snapshot.then(|| {
            let note = format!("approved rev {}", req.revision);
            let AppState {
                session, snapshots, ..
            } = &mut *app;
            snapshots
                .create(&mut session.ir, None, &note, Some(req.revision))
                .unwrap_or_else(|e| json!({ "error": format!("{e:#}") }))
        });
        app.events
            .emit_review_decided(req.revision, "approve", feedback["note"].as_str());
        app.emit_projection();
        Ok::<_, Reply>((feedback, snapshot))
    })
    .await??;
    let host_feedback = forward_feedback(&host_base(), &feedback, signed).await;
    Ok(Reply::ok(json!({
        "ok": true,
        "revision": revision,
        "status": "approved",
        "feedback": feedback,
        "host_feedback": host_feedback,
        "snapshot": snapshot,
    })))
}

async fn post_force_approve(
    body: &[u8],
    state: &Arc<Mutex<AppState>>,
    signed: Signed<'_>,
) -> Routed {
    let req: ForceApproveReq = parse_body(body)?;
    let approval = stored_approval(signed);
    let feedback = with_app(state, move |app| {
        let ir = app.session.ir.clone();
        let feedback = app
            .review
            .force_approve(
                &ir,
                Some(req.revision),
                req.note.as_deref(),
                approval.as_ref(),
            )
            .map_err(Reply::error)?;
        let decided = feedback["revision"].as_u64().unwrap_or(0) as u32;
        app.events
            .emit_review_decided(decided, "approve", feedback["note"].as_str());
        app.emit_projection();
        Ok::<_, Reply>(feedback)
    })
    .await??;
    let revision = feedback["revision"].clone();
    let overrides = feedback["overrides"].clone();
    let host_feedback = forward_feedback(&host_base(), &feedback, signed).await;
    Ok(Reply::ok(json!({
        "ok": true,
        "revision": revision,
        "status": "approved",
        "forced": true,
        "overrides": overrides,
        "feedback": feedback,
        "host_feedback": host_feedback,
    })))
}

/// The person's verified approve request as the review store keeps it: Export checks this
/// signature against the tree it exports (#782). `None` off HTTP (no signature to keep).
fn stored_approval(signed: Signed<'_>) -> Option<Value> {
    let (evidence, body) = signed?;
    let header = |name: &str| {
        evidence
            .headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    };
    Some(crate::human_sig::stored_approval(
        &evidence.method,
        &evidence.target,
        &String::from_utf8_lossy(body),
        header,
    ))
}

/// Human-only and signed (checked before routing, `HostRoutes::is_human_route`); never an
/// MCP tool (#1015).
async fn post_repin(body: &[u8], state: &Arc<Mutex<AppState>>) -> Routed {
    let req: RepinReq = parse_body(body)?;
    let out = with_app(state, move |app| {
        let ir = app.session.ir.clone();
        let out = app
            .review
            .repin_base(&req.project_id, &req.head, &ir)
            .map_err(Reply::error)?;
        app.emit_projection();
        Ok::<_, Reply>(out)
    })
    .await??;
    Ok(Reply::ok(out))
}

async fn post_delete_last_revision(state: &Arc<Mutex<AppState>>) -> Routed {
    let out = with_app(state, |app| {
        let out = app.review.delete_last_revision().map_err(Reply::error)?;
        app.emit_projection();
        Ok(out)
    })
    .await??;
    Ok(Reply::ok(out))
}

async fn post_reject(body: &[u8], state: &Arc<Mutex<AppState>>, signed: Signed<'_>) -> Routed {
    let req: RejectReq = parse_body(body)?;
    if let Some(c) = &req.constraint {
        c.validated()?;
    }
    let revision = req.revision;
    let feedback = with_app(state, move |app| {
        let mut feedback = app
            .review
            .reject(req.revision, &req.reason, &req.hunk_ids, None)
            .map_err(Reply::error)?;
        if let Some(c) = &req.constraint {
            let (id, warned) = c.apply(app)?;
            feedback["constraint_id"] = json!(id);
            if let Some(w) = warned {
                feedback["constraint_warning"] = w;
            }
            app.emit_constraints();
        }
        app.events
            .emit_review_decided(req.revision, "reject", feedback["note"].as_str());
        app.emit_projection();
        Ok::<_, Reply>(feedback)
    })
    .await??;
    let host_feedback = forward_feedback(&host_base(), &feedback, signed).await;
    Ok(Reply::ok(json!({
        "ok": true,
        "revision": revision,
        "status": "needs_revision",
        "feedback": feedback,
        "host_feedback": host_feedback,
    })))
}

/// The person's Discard of selected hunks (#986). Refused while an agent turn runs in the
/// project: the agent could be writing the very files. Past this check, a write that
/// still lands meanwhile is caught by the store (`409 stale` before, `409 drifted` while).
async fn post_discard(body: &[u8], state: &Arc<Mutex<AppState>>, signed: Signed<'_>) -> Routed {
    let req: DiscardReq = parse_body(body)?;
    let cached = with_app(state, |app| {
        app.events.recent_snapshot()["agent_state"].clone()
    })
    .await?;
    if let Some(busy) = agent_turn_running(&host_base(), cached, &req.project_id).await {
        return Err(Reply::json(
            409,
            &json!({
                "reason": "agent_turn_running",
                "error": "the agent is working in this project; stop or finish its turn before discarding",
                "run_state": busy,
            }),
        ));
    }
    let request = stored_approval(signed);
    let feedback = with_app(state, move |app| {
        // Again under the lock, from the state the host last published: a turn that
        // started while the host was asked is refused here, not raced.
        if let Some(busy) = cached_turn_running(&app.events.recent_snapshot()["agent_state"]) {
            return Err(Reply::json(
                409,
                &json!({
                    "reason": "agent_turn_running",
                    "error": "the agent is working in this project; stop or finish its turn before discarding",
                    "run_state": busy,
                }),
            ));
        }
        let ir = app.session.ir.clone();
        let feedback = app
            .review
            .discard_hunks(
                &ir,
                &req.project_id,
                req.revision,
                &req.tree_sha256,
                &req.hunk_ids,
                req.note.as_deref(),
                request.as_ref(),
            )
            .map_err(Reply::error)?;
        app.events
            .emit_review_decided(req.revision, "discard", feedback["note"].as_str());
        app.events.emit_review_discarded(&feedback);
        app.emit_projection();
        Ok::<_, Reply>(feedback)
    })
    .await??;
    let host_feedback = forward_feedback(&host_base(), &feedback, signed).await;
    Ok(Reply::ok(json!({
        "ok": true,
        "revision": feedback["revision"],
        "from_rev": feedback["from_rev"],
        "status": "proposed",
        "tree_sha256": feedback["tree_sha256"],
        "feedback": feedback,
        "host_feedback": host_feedback,
    })))
}

/// The host's run state when an agent turn is under way in `project_id` (`running`,
/// `pausing`, `paused` or `stopping`, or a worker agent running or waiting at a gate);
/// `None` when none is. Asks the host; if it cannot be reached, the last state it
/// published (`cached`) decides.
async fn agent_turn_running(base: &str, cached: Value, project_id: &str) -> Option<String> {
    let busy = |state: &str| matches!(state, "running" | "pausing" | "paused" | "stopping");
    let worker = |agents: &Value| {
        agents.as_array().and_then(|a| {
            a.iter()
                .find(|w| matches!(w["status"].as_str(), Some("running" | "waiting_gate")))
                .map(|w| format!("worker {}", w["agent_id"].as_str().unwrap_or("?")))
        })
    };
    let asked = match host_addr(base) {
        Some(addr) => tokio::time::timeout(
            Duration::from_secs(2),
            forward_http(&addr, "GET", "/status", b"", &[]),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, body)| serde_json::from_slice::<Value>(&body).ok()),
        None => None,
    };
    match asked {
        Some(status) => {
            let state = status["run"]["state"].as_str().unwrap_or("");
            let host = status["status"].as_str().unwrap_or("");
            let host_busy = matches!(host, "running" | "starting" | "stopping");
            // A turn in another project writes another root.
            let here = status["project"]["id"]
                .as_str()
                .is_none_or(|p| p == project_id);
            let shown = if busy(state) { state } else { host };
            if !here {
                return None;
            }
            if busy(state) || host_busy {
                return Some(shown.to_string());
            }
            worker(&status["agents"])
        }
        None => cached_turn_running(&cached),
    }
}

/// [`agent_turn_running`] from the state the host last published: the host's `run` object
/// (`/events/agent_state`), with the worker list folded in.
fn cached_turn_running(cached: &Value) -> Option<String> {
    let state = cached["state"].as_str().unwrap_or("");
    if matches!(state, "running" | "pausing" | "paused" | "stopping") {
        return Some(state.to_string());
    }
    cached["agents"].as_array().and_then(|a| {
        a.iter()
            .find(|w| matches!(w["status"].as_str(), Some("running" | "waiting_gate")))
            .map(|w| format!("worker {}", w["agent_id"].as_str().unwrap_or("?")))
    })
}

async fn post_constraint(body: &[u8], state: &Arc<Mutex<AppState>>) -> Routed {
    let req: ConstraintReq = parse_body(body)?;
    with_app(state, move |app| {
        let (id, warned) = req.apply(app)?;
        app.emit_constraints();
        let mut out = constraints_body(app, None);
        out["ok"] = json!(true);
        out["id"] = json!(id);
        if let Some(Value::Object(w)) = warned {
            out.as_object_mut().unwrap().extend(w);
        }
        Ok(Reply::ok(out))
    })
    .await?
}

async fn retire_constraint(id: String, state: &Arc<Mutex<AppState>>) -> Routed {
    with_app(state, move |app| {
        let id = app
            .session
            .ir
            .retire_constraint(&id)
            .map_err(|e| Reply::not_found("no_constraint", e))?;
        app.emit_constraints();
        let mut out = constraints_body(app, None);
        out["ok"] = json!(true);
        out["id"] = json!(id);
        Ok(Reply::ok(out))
    })
    .await?
}

#[derive(Deserialize)]
struct SnapshotReq {
    id: Option<String>,
    #[serde(default)]
    note: String,
}

async fn post_snapshot(body: &[u8], state: &Arc<Mutex<AppState>>) -> Routed {
    let req: SnapshotReq = parse_body(body)?;
    with_app(state, move |app| {
        let revision = Some(app.review.latest_rev()).filter(|r| *r > 0);
        let AppState {
            session, snapshots, ..
        } = &mut *app;
        snapshots
            .create(&mut session.ir, req.id.as_deref(), &req.note, revision)
            .map(Reply::ok)
            .map_err(|e| Reply::bad(format!("{e:#}")))
    })
    .await?
}

/// Restores IR plus the active project's files. Refused while a debuggee is attached,
/// because the live process would no longer match the restored source and graph.
async fn restore_snapshot(id: String, state: &Arc<Mutex<AppState>>) -> Routed {
    with_app(state, move |app| {
        if app.session.has_live_target() {
            return Err(Reply::json(
                409,
                &json!({
                    "reason": "live_target_attached",
                    "error": "detach or reset the live target before restoring a snapshot",
                }),
            ));
        }
        if !app.snapshots.exists(&id) {
            return Err(Reply::not_found(
                "no_snapshot",
                format!("snapshot not found: {id}"),
            ));
        }
        let AppState {
            session, snapshots, ..
        } = &mut *app;
        let ir = snapshots
            .restore(&mut session.ir, &id)
            .map_err(|e| Reply::error(e.into()))?;
        let workspace = match app.review.project_root().map(Path::to_path_buf) {
            Some(root) => {
                let restored = app
                    .snapshots
                    .restore_workspace(&id, &root)
                    .unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
                app.review.mark_dirty();
                restored
            }
            None => Value::Null,
        };
        app.emit_constraints();
        app.emit_projection();
        Ok(Reply::ok(
            json!({ "ok": true, "ir": ir, "workspace": workspace }),
        ))
    })
    .await?
}

/// Best effort: the human decision is already recorded, so an absent host (404 before
/// the feedback endpoint ships, or connection refused) is reported, never an error.
///
/// The feedback carries the person's signed request (`human_request` plus the signature
/// headers); petard-host verifies it and that the decision and revision match it.
async fn forward_feedback(base: &str, payload: &Value, signed: Signed<'_>) -> Value {
    let Some(addr) = host_addr(base) else {
        return json!({ "delivered": false, "error": format!("invalid PETARD_HOST_URL: {base}") });
    };
    let mut payload = payload.clone();
    let headers: &[(&str, String)] = match signed {
        Some((evidence, body)) => {
            payload["human_request"] = json!({
                "method": evidence.method,
                "target": evidence.target,
                "body": String::from_utf8_lossy(body),
            });
            &evidence.headers
        }
        None => &[],
    };
    let body = payload.to_string();
    let sent = tokio::time::timeout(
        FEEDBACK_TIMEOUT,
        forward_http(&addr, "POST", "/review/feedback", body.as_bytes(), headers),
    )
    .await;
    match sent {
        Ok(Ok((status, body))) => {
            let delivered = (200..300).contains(&status);
            let mut out = json!({ "delivered": delivered, "status": status });
            if !delivered {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
                    if let Some(reason) = parsed.get("reason").and_then(|v| v.as_str()) {
                        out["reason"] = json!(reason);
                    }
                }
            }
            out
        }
        Ok(Err(e)) => json!({ "delivered": false, "error": format!("{e:#}") }),
        Err(_) => json!({ "delivered": false, "error": "timed out" }),
    }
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

async fn serve_review_file(stream: &mut TcpStream, review: &Path, rel: &str) -> Result<()> {
    let rel = percent_decode(rel);
    match (safe_join(review, &rel), review_file_bytes(review, &rel)) {
        (Some(joined), Some(bytes)) => {
            let ct = content_type(&joined);
            write_http(stream, 200, ct, &bytes).await?;
        }
        _ => {
            write_http(stream, 404, "text/plain; charset=utf-8", b"not found").await?;
        }
    }
    Ok(())
}

/// The bytes of the regular file `rel` under the review store `review`, read with no
/// symlink followed below it (#782): the agent can write the whole store, and a link
/// there must not serve a file from elsewhere.
fn review_file_bytes(review: &Path, rel: &str) -> Option<Vec<u8>> {
    let joined = safe_join(review, rel)?;
    let clean = joined
        .strip_prefix(review)
        .ok()?
        .to_str()?
        .replace('\\', "/");
    crate::beneath::read(crate::beneath::Base::plain(review), &clean)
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
        "json" => "application/json; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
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

/// Re-attaches the query string to a path proxied to petard-host.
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
    human: &[(&str, String)],
) -> Result<()> {
    let base = host_base();
    let url_path = match subpath {
        "/" | "" => "/status",
        p if p.starts_with('/') => p,
        _ => return write_http(stream, 404, "text/plain; charset=utf-8", b"not found").await,
    };
    let host_addr = match host_addr(&base) {
        Some(addr) => addr,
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
    match forward_http(&host_addr, method, url_path, &body, human).await {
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

fn host_addr(base: &str) -> Option<String> {
    let rest = base.trim_end_matches('/').strip_prefix("http://")?;
    Some(
        rest.split_once('/')
            .map(|(addr, _)| addr)
            .unwrap_or(rest)
            .to_string(),
    )
}

/// The desktop app's signature headers on a request, to pass through to petard-host, which
/// checks them on its own human-only routes. Values outside `[0-9a-f]` are dropped (they
/// cannot verify anyway), so nothing else can be spliced into the forwarded head.
fn human_sig_headers(head: &str) -> Vec<(&'static str, String)> {
    crate::human_sig::HEADERS
        .iter()
        .filter_map(|&name| {
            let v = header_value(head, name)?;
            v.bytes()
                .all(|b| b.is_ascii_hexdigit())
                .then_some((name, v))
        })
        .collect()
}

/// The routes of the scripted test provider (#983) that may receive `X-Petard-Host-Token`
/// through the `/api/host/*` proxy, by exact path (no query). petard-host still refuses them
/// unless `PETARD_SCRIPTED_PROVIDER` (or the scripted provider) is on and the token matches.
const SCRIPT_TOKEN_ROUTES: [&str; 2] = ["/test/script", "/test/script/inputs"];

/// `X-Petard-Host-Token` from the request, to forward only when `sub` (the host path, no
/// query) is a scripted-provider route. A value with anything but visible, non-space ASCII
/// is dropped, so nothing can be spliced into the forwarded head.
fn script_token_header(sub: &str, head: &str) -> Option<(&'static str, String)> {
    if !SCRIPT_TOKEN_ROUTES.contains(&sub) {
        return None;
    }
    let token = header_value(head, "X-Petard-Host-Token")?;
    (!token.is_empty() && token.len() <= 512 && token.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(("X-Petard-Host-Token", token))
}

async fn forward_http(
    addr: &str,
    method: &str,
    path: &str,
    body: &[u8],
    extra_headers: &[(&str, String)],
) -> Result<(u16, Vec<u8>)> {
    let mut up = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connect petard-host at {addr}"))?;
    let extra: String = extra_headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n",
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

async fn proxy_host_upload_stream(
    stream: &mut TcpStream,
    subpath: &str,
    content_type: &str,
    content_len: Option<usize>,
    body_prefix: &[u8],
) -> Result<()> {
    let Some(total_len) = content_len else {
        let body = json!({
            "ok": false,
            "error": "missing_content_length",
            "detail": "POST /api/project/upload requires a Content-Length header",
        })
        .to_string();
        return write_http(
            stream,
            400,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    };
    if total_len > MAX_UPLOAD_BODY_BYTES {
        let body = json!({
            "ok": false,
            "error": "payload_too_large",
            "max_bytes": MAX_UPLOAD_BODY_BYTES,
            "content_length": total_len,
        })
        .to_string();
        return write_http(
            stream,
            413,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    }

    let base = host_base();
    let Some(host_addr) = host_addr(&base) else {
        let body = json!({
            "status": "error",
            "last_error": format!("invalid PETARD_HOST_URL: {base}"),
            "ok": false,
        })
        .to_string();
        return write_http(
            stream,
            502,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    };

    let mut up = match TcpStream::connect(&host_addr).await {
        Ok(s) => s,
        Err(e) => {
            let body = json!({
                "status": "error",
                "last_error": format!("petard-host unreachable at {base}: {e}"),
                "ok": false,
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

    let safe_ct = content_type.replace(['\r', '\n'], "");
    let req_head = format!(
        "POST {subpath} HTTP/1.1\r\nHost: {host_addr}\r\nConnection: close\r\nContent-Type: {safe_ct}\r\nContent-Length: {total_len}\r\n\r\n"
    );
    up.write_all(req_head.as_bytes()).await?;

    let mut sent = body_prefix.len().min(total_len);
    if sent > 0 {
        up.write_all(&body_prefix[..sent]).await?;
    }
    let mut chunk = [0u8; 32 * 1024];
    while sent < total_len {
        let want = (total_len - sent).min(chunk.len());
        let n = stream.read(&mut chunk[..want]).await?;
        if n == 0 {
            break;
        }
        up.write_all(&chunk[..n]).await?;
        sent += n;
    }
    up.flush().await?;

    let mut raw = Vec::new();
    up.read_to_end(&mut raw).await?;
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        let body =
            json!({ "ok": false, "error": "host response missing header terminator" }).to_string();
        return write_http(
            stream,
            502,
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    };
    let header = std::str::from_utf8(&raw[..sep]).unwrap_or("");
    let status = header
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    write_http(
        stream,
        status,
        "application/json; charset=utf-8",
        &raw[sep + 4..],
    )
    .await
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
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
    let ws = accept_async(stream).await.context("websocket accept")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::InterruptGate;
    use crate::review::test_support::scratch;

    /// Tester probe 786l: the agent can write the whole review store; a symlink planted
    /// in it (a file, or a directory on the way) is not served (#782).
    #[test]
    fn review_files_are_not_served_through_a_symlink() {
        let base = scratch("surface-782-review-link");
        let review = base.join("review");
        let outside = base.join("outside");
        std::fs::create_dir_all(review.join("projects/p1/revs/rev-1")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "OUTSIDE_SECRET_TEXT").unwrap();
        std::fs::write(review.join("ir.json"), "{}").unwrap();
        assert_eq!(
            review_file_bytes(&review, "ir.json").as_deref(),
            Some(&b"{}"[..])
        );
        std::os::unix::fs::symlink(outside.join("secret.txt"), review.join("DIFF.ir.patch"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, review.join("projects/p1/revs/rev-1/tree")).unwrap();
        assert_eq!(review_file_bytes(&review, "DIFF.ir.patch"), None);
        assert_eq!(
            review_file_bytes(&review, "projects/p1/revs/rev-1/tree/secret.txt"),
            None
        );
    }

    /// One-shot fake host: answers the next request with `status` and returns what it received.
    async fn fake_host(status: u16) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_message(&mut sock, 1 << 20).await.unwrap();
            let reply =
                format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            sock.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(raw).unwrap()
        });
        (base, handle)
    }

    /// #986: a discard waits for the agent's turn. The host's `/status` decides: its run
    /// state, its status, a worker still running, and only in the same project. When the
    /// host cannot be reached, the run state it last published decides.
    #[tokio::test]
    async fn discard_waits_for_a_running_agent_turn_in_the_project() {
        async fn host_says(status: Value) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let raw = read_http_message(&mut sock, 1 << 20).await.unwrap();
                assert!(raw.starts_with(b"GET /status "));
                let body = status.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
            });
            base
        }
        let idle = json!({ "status": "idle", "project": { "id": "p1" }, "run": { "state": "awaiting_review" }, "agents": [] });
        let cases = [
            (idle.clone(), None),
            (
                json!({ "status": "running", "project": { "id": "p1" }, "run": { "state": "running" } }),
                Some("running"),
            ),
            (
                json!({ "status": "idle", "project": { "id": "p1" }, "run": { "state": "paused" } }),
                Some("paused"),
            ),
            (
                json!({ "status": "stopping", "project": { "id": "p1" }, "run": { "state": "idle" } }),
                Some("stopping"),
            ),
            (
                json!({ "status": "running", "project": { "id": "p2" }, "run": { "state": "running" } }),
                None,
            ),
            (
                json!({ "status": "idle", "project": { "id": "p1" }, "run": { "state": "idle" },
                        "agents": [{ "agent_id": "w1", "status": "completed" }, { "agent_id": "w2", "status": "waiting_gate" }] }),
                Some("worker w2"),
            ),
        ];
        for (status, want) in cases {
            let base = host_says(status.clone()).await;
            let got = agent_turn_running(&base, Value::Null, "p1").await;
            assert_eq!(got.as_deref(), want, "{status}");
        }
        // The host is unreachable: the cached run state decides.
        let gone = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert_eq!(
            agent_turn_running(&gone, json!({ "state": "running" }), "p1")
                .await
                .as_deref(),
            Some("running")
        );
        assert_eq!(
            agent_turn_running(&gone, json!({ "state": "idle" }), "p1").await,
            None
        );
        assert_eq!(agent_turn_running(&gone, Value::Null, "p1").await, None);
    }

    #[test]
    fn github_session_routes_proxy_to_the_host_path() {
        assert_eq!(
            github_session_host_path("/api/github/session"),
            Some("/github/session")
        );
        assert_eq!(
            github_session_host_path("/api/github/status"),
            Some("/github/status")
        );
        // The GitHub App installation is gone with the write path (#979).
        assert_eq!(github_session_host_path("/api/github/installation"), None);
        assert_eq!(github_session_host_path("/api/projects/p/github/pr"), None);
    }

    /// petard-host checks the signature on its human-only routes (#778), so the proxy must
    /// pass the three headers through unchanged, and nothing that could split the head.
    #[tokio::test]
    async fn host_proxy_passes_the_human_signature_through() {
        let head = "POST /api/host/model HTTP/1.1\r\nX-Petard-Human-Sig: ab12\r\nx-petard-human-ts: 1700000000\r\nX-Petard-Human-Nonce: 0f0f\r\nX-Other: 1\r\n\r\n";
        let human = human_sig_headers(head);
        assert_eq!(
            human,
            vec![
                (crate::human_sig::SIG_HEADER, "ab12".to_string()),
                (crate::human_sig::TS_HEADER, "1700000000".to_string()),
                (crate::human_sig::NONCE_HEADER, "0f0f".to_string()),
            ]
        );
        let spliced = "POST /x HTTP/1.1\r\nX-Petard-Human-Sig: ab X-Evil: 1\r\n\r\n";
        assert!(human_sig_headers(spliced).is_empty());

        let (base, host) = fake_host(200).await;
        let addr = host_addr(&base).unwrap();
        let (code, _) = forward_http(&addr, "POST", "/model", b"{}", &human)
            .await
            .unwrap();
        assert_eq!(code, 200);
        let req = host.await.unwrap();
        assert!(req.starts_with("POST /model HTTP/1.1\r\n"), "{req}");
        for line in [
            "x-petard-human-sig: ab12\r\n",
            "x-petard-human-ts: 1700000000\r\n",
            "x-petard-human-nonce: 0f0f\r\n",
        ] {
            assert!(req.contains(line), "{line:?} missing from {req}");
        }
        assert!(!req.to_ascii_lowercase().contains("x-other"), "{req}");
    }

    /// #983: the host token reaches petard-host through `/api/host/*` for the scripted
    /// provider's two routes only, by exact path; every other route, a near miss or a value
    /// that could split the head forwards no token.
    #[tokio::test]
    async fn host_token_is_forwarded_for_the_script_routes_only() {
        let head = |path: &str, token: &str| {
            format!("POST /api/host{path} HTTP/1.1\r\nX-Petard-Host-Token: {token}\r\n\r\n")
        };
        for sub in ["/test/script", "/test/script/inputs"] {
            assert_eq!(
                script_token_header(sub, &head(sub, "tok-123")),
                Some(("X-Petard-Host-Token", "tok-123".to_string())),
                "{sub}"
            );
        }
        for sub in [
            "/model",
            "/model/key",
            "/chat",
            "/start",
            "/status",
            "/test/scripts",
            "/test/script/",
            "/test/script/../model",
            "/test/script/inputs/x",
            "/TEST/SCRIPT",
            "//test/script",
            "/projects/p/github/commit",
            "/review/feedback",
        ] {
            assert_eq!(
                script_token_header(sub, &head(sub, "tok-123")),
                None,
                "{sub}"
            );
        }
        assert_eq!(
            script_token_header("/test/script", &head("/test/script", "a b")),
            None
        );
        assert_eq!(
            script_token_header("/test/script", "GET / HTTP/1.1\r\n\r\n"),
            None
        );
        let long = "x".repeat(513);
        assert_eq!(
            script_token_header("/test/script", &head("/test/script", &long)),
            None
        );

        // On the wire: the token goes out for /test/script and not for /model.
        for (sub, forwarded) in [("/test/script", true), ("/model", false)] {
            let (base, host) = fake_host(200).await;
            let addr = host_addr(&base).unwrap();
            let headers: Vec<(&str, String)> = script_token_header(sub, &head(sub, "tok-123"))
                .into_iter()
                .collect();
            let (code, _) = forward_http(&addr, "GET", sub, b"", &headers)
                .await
                .unwrap();
            assert_eq!(code, 200);
            let req = host.await.unwrap().to_ascii_lowercase();
            assert_eq!(
                req.contains("x-petard-host-token: tok-123\r\n"),
                forwarded,
                "{sub}: {req}"
            );
        }
    }

    fn feedback() -> Value {
        json!({ "decision": "reject", "revision": 2, "note": "guard", "hunk_ids": [], "constraint_id": null })
    }

    #[tokio::test]
    async fn feedback_forward_tolerates_missing_endpoint() {
        let (base, host) = fake_host(404).await;
        let out = forward_feedback(&base, &feedback(), None).await;
        assert_eq!(out, json!({ "delivered": false, "status": 404 }));
        let req = host.await.unwrap();
        assert!(req.starts_with("POST /review/feedback HTTP/1.1"));
        let body: Value = serde_json::from_slice(&body_of(req.as_bytes())).unwrap();
        assert_eq!(body, feedback());
    }

    /// petard-host acts on review feedback only with the person's signed request (#778), so
    /// control forwards that request and its signature headers with the feedback.
    #[tokio::test]
    async fn feedback_forward_carries_the_signed_decision() {
        let (base, host) = fake_host(200).await;
        let evidence = HumanEvidence {
            method: "POST".into(),
            target: "/api/review/reject".into(),
            headers: vec![
                (crate::human_sig::SIG_HEADER, "ab12".to_string()),
                (crate::human_sig::TS_HEADER, "1700000000".to_string()),
                (crate::human_sig::NONCE_HEADER, "0f0f".to_string()),
            ],
        };
        let signed_body = br#"{"revision":2,"reason":"guard"}"#;
        let out = forward_feedback(&base, &feedback(), Some((&evidence, signed_body))).await;
        assert_eq!(out["delivered"], true);
        let req = host.await.unwrap();
        for line in [
            "x-petard-human-sig: ab12\r\n",
            "x-petard-human-ts: 1700000000\r\n",
            "x-petard-human-nonce: 0f0f\r\n",
        ] {
            assert!(req.contains(line), "{line:?} missing from {req}");
        }
        let body: Value = serde_json::from_slice(&body_of(req.as_bytes())).unwrap();
        assert_eq!(
            body["human_request"],
            json!({ "method": "POST", "target": "/api/review/reject", "body": r#"{"revision":2,"reason":"guard"}"# })
        );
        assert_eq!(body["decision"], "reject");
    }

    #[tokio::test]
    async fn feedback_forward_reports_delivery() {
        let (base, host) = fake_host(200).await;
        let out = forward_feedback(&base, &feedback(), None).await;
        assert_eq!(out, json!({ "delivered": true, "status": 200 }));
        host.await.unwrap();
    }

    #[tokio::test]
    async fn feedback_forward_tolerates_connection_refused() {
        // Bound but never listening: the kernel refuses every connect to this
        // port, and holding it (without SO_REUSEADDR) for the whole test keeps
        // a parallel test from claiming it. Dropping a listener would leave a
        // window where another test could bind the port and accept.
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let base = format!("http://{}", reserved.local_addr().unwrap());
        let out = forward_feedback(&base, &feedback(), None).await;
        assert_eq!(out["delivered"], false);
        assert!(out["error"]
            .as_str()
            .unwrap()
            .contains("connect petard-host"));

        let out = forward_feedback("https://nope", &feedback(), None).await;
        assert_eq!(out["delivered"], false);
    }

    #[test]
    fn health_reports_guard_version_and_sandbox_backend() {
        let gate = Arc::new(crate::debug::InterruptGate::default());
        let key = "ab".repeat(32);
        for (token, guard, human_key) in [
            (None, "off", None),
            (Some("s3cre".to_string()), "on", Some(key.as_str())),
        ] {
            let host = HostRoutes::new(Arc::clone(&gate), token).with_human_key(human_key);
            let body: Value = serde_json::from_str(&health_body(&host, "docker")).unwrap();
            assert_eq!(
                body,
                json!({
                    "ok": true,
                    "host_guard": guard,
                    "human_key": human_key,
                    "version": env!("CARGO_PKG_VERSION"),
                    "sandbox_backend": "docker",
                })
            );
        }
    }

    #[test]
    fn review_api_paths_and_headers() {
        assert!(is_review_api("/api/review"));
        assert!(is_review_api("/api/review/approve"));
        assert!(is_review_api("/api/constraints/contract%3Aapi"));
        assert!(is_review_api("/api/snapshots/s1/restore"));
        assert!(!is_review_api("/api/reviews"));
        assert!(!is_review_api("/api/ir"));
        let req =
            "GET /api/review HTTP/1.1\r\nHost: x\r\nIf-None-Match: \"1:proposed:abc\"\r\n\r\n";
        assert_eq!(
            header_value(req, "if-none-match").as_deref(),
            Some("\"1:proposed:abc\"")
        );
        assert_eq!(header_value(req, "etag"), None);
    }

    /// How long `http` waits for a reply: a route that blocks on the session fails the
    /// test here instead of hanging CI to its job timeout.
    const HTTP_QUICK: Duration = Duration::from_secs(10);

    async fn http(
        addr: &str,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &[u8],
    ) -> (u16, Value) {
        tokio::time::timeout(HTTP_QUICK, http_unbounded(addr, method, path, token, body))
            .await
            .unwrap_or_else(|_| panic!("{method} {path}: no reply within {HTTP_QUICK:?}"))
    }

    async fn http_unbounded(
        addr: &str,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &[u8],
    ) -> (u16, Value) {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let auth = token
            .map(|t| format!("X-Petard-Host-Token: {t}\r\n"))
            .unwrap_or_default();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(body).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let value = serde_json::from_slice(&body_of(&raw)).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runaway_continue_keeps_surface_live_and_is_interrupted_over_http() {
        runaway_continue_keeps_surface_live_and_is_interrupted_over_http_with(SURFACE_BOUND).await;
    }

    /// The same with the tight bound (#892). Ignored: wall-clock latency is only
    /// meaningful without other tests competing for the CPUs. On the test VM:
    /// `cargo test -p petard-control -- --ignored --test-threads=1 runaway_continue_keeps_surface_live_and_is_interrupted_over_http_is_tight`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "latency check: run alone on an idle machine (#892)"]
    async fn runaway_continue_keeps_surface_live_and_is_interrupted_over_http_is_tight_on_an_idle_machine(
    ) {
        runaway_continue_keeps_surface_live_and_is_interrupted_over_http_with(SURFACE_BOUND_IDLE)
            .await;
    }

    /// `/health` and `/events/recent` answer within `quick` during a runaway `continue`.
    async fn runaway_continue_keeps_surface_live_and_is_interrupted_over_http_with(
        quick: Duration,
    ) {
        use std::time::Instant;
        let base = scratch("surface-runaway");
        let state = Arc::new(Mutex::new(AppState::new(
            base.join("workspace"),
            base.join("review"),
        )));
        let (bus, gate, memory) = {
            let app = state.lock().await;
            (
                Arc::new(app.events.clone()),
                app.session.interrupt_gate(),
                app.session.memory_view(),
            )
        };
        let host = Arc::new(HostRoutes::new(Arc::clone(&gate), Some("tok".into())));
        let health = health_body(&host, "strong-docker").into();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(serve_listener(
            listener,
            Arc::clone(&bus),
            base.join("review"),
            Arc::clone(&state),
            host,
            memory,
            health,
        ));

        // Same shape as MCP `continue`: the AppState lock is held across waitpid.
        // The owner thread is the tracer and must outlive the reset (EXITKILL). The
        // reset runs on another thread, which cannot resume the killed task from an exit
        // stop, so this target has none (in the server one tracer thread does both).
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel::<()>();
        let owner_state = Arc::clone(&state);
        std::thread::spawn(move || {
            let mut app = owner_state.blocking_lock();
            let args = ["-c".to_string(), "while :; do :; done".to_string()];
            let pid = app
                .session
                .launch(
                    "/bin/sh",
                    &args,
                    &std::collections::HashMap::new(),
                    None,
                    false,
                    crate::debug::StopAtExit::Never,
                    crate::debug::SanitizerMode::Auto,
                )
                .unwrap()["pid"]
                .as_i64()
                .unwrap() as i32;
            pid_tx.send(pid).unwrap();
            let out = app.session.cont(None).map_err(|e| e.to_string());
            drop(app);
            let _ = done_tx.send(out);
            let _ = finish_rx.recv_timeout(Duration::from_secs(10));
        });
        let pid = pid_rx.await.unwrap();
        let t = Instant::now();
        while gate.running_pid() != Some(pid) {
            assert!(t.elapsed() < Duration::from_secs(2), "cont never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        for path in ["/health", "/events/recent"] {
            let t = Instant::now();
            let (status, body) = http(&addr, "GET", path, None, b"").await;
            let took = t.elapsed();
            eprintln!("{path} during runaway continue: {took:?}");
            assert_eq!(status, 200, "{path}");
            assert!(took < quick, "{path} took {took:?}");
            if path == "/health" {
                assert_eq!(body["host_guard"], "on");
                assert_eq!(body["sandbox_backend"], "strong-docker");
                assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
            }
        }

        let pause = br#"{"reason":"pause"}"#;
        let (status, body) = http(&addr, "POST", "/api/debug/interrupt", None, pause).await;
        assert_eq!((status, body), (401, json!({ "error": "host_token" })));
        let (status, _) = http(&addr, "POST", "/api/debug/interrupt", Some("nope"), pause).await;
        assert_eq!(status, 401);

        let t0 = Instant::now();
        let (status, body) = http(&addr, "POST", "/api/debug/interrupt", Some("tok"), pause).await;
        assert_eq!(status, 200);
        assert_eq!(body, json!({ "ok": true, "pid": pid, "was_running": true }));
        // Bounded as the debug test is: generous for a loaded CI runner (#885).
        let bound = crate::debug::tests::INTERRUPT_BOUND;
        let stopped = tokio::time::timeout(bound + Duration::from_secs(2), done_rx)
            .await
            .expect("continue returned")
            .unwrap()
            .expect("continue ok");
        let latency = t0.elapsed();
        eprintln!("HTTP interrupt to continue returning: {latency:?}");
        assert!(latency < bound, "took {latency:?}, over {bound:?}");
        assert_eq!(stopped["stop_reason"]["kind"], "interrupted");

        let (status, body) = http(
            &addr,
            "POST",
            "/api/debug/reset",
            Some("tok"),
            br#"{"reason":"stop"}"#,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body, json!({ "ok": true, "killed": [pid] }));
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "target killed and reaped"
        );

        let (_, recent) = http(&addr, "GET", "/events/recent", None, b"").await;
        let events = recent["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["type"] == "target_interrupted"
            && e["pid"] == pid
            && e["reason"] == "pause"));
        let last_roster = events
            .iter()
            .rev()
            .find(|e| e["type"] == "targets_changed")
            .expect("targets_changed after reset");
        assert_eq!(last_roster["targets"], json!([]));
        let _ = finish_tx.send(());
    }

    /// Serves the surface over HTTP for a fresh `AppState`, with host token `tok`.
    /// How long a surface route may take during a runaway `continue` in the normal
    /// tests: generous for a loaded CI runner (#892). A route that waited for the
    /// `continue` holding the session would wait until the test interrupts it.
    const SURFACE_BOUND: Duration = Duration::from_secs(2);
    /// The same on an idle machine, for the ignored latency tests.
    const SURFACE_BOUND_IDLE: Duration = Duration::from_millis(100);

    async fn live_surface(name: &str) -> (String, Arc<Mutex<AppState>>, Arc<InterruptGate>) {
        let base = scratch(name);
        let state = Arc::new(Mutex::new(AppState::new(
            base.join("workspace"),
            base.join("review"),
        )));
        let (bus, gate, memory) = {
            let app = state.lock().await;
            (
                Arc::new(app.events.clone()),
                app.session.interrupt_gate(),
                app.session.memory_view(),
            )
        };
        let host = Arc::new(HostRoutes::new(Arc::clone(&gate), Some("tok".into())));
        let health = health_body(&host, "docker").into();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(serve_listener(
            listener,
            bus,
            base.join("review"),
            Arc::clone(&state),
            host,
            memory,
            health,
        ));
        (addr, state, gate)
    }

    async fn launch_busy_loop(state: &Arc<Mutex<AppState>>) -> i32 {
        let args = json!({ "binary": "/bin/sh", "args": ["-c", "while :; do :; done"] });
        let out = crate::mcp::call_tool("launch", args, state).await.unwrap();
        out["pid"].as_i64().expect("launch pid") as i32
    }

    async fn start_continue(
        state: &Arc<Mutex<AppState>>,
        gate: &InterruptGate,
        pid: i32,
    ) -> tokio::task::JoinHandle<anyhow::Result<Value>> {
        let st = Arc::clone(state);
        let cont =
            tokio::spawn(async move { crate::mcp::call_tool("continue", json!({}), &st).await });
        let t = std::time::Instant::now();
        while gate.running_pid() != Some(pid) {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "continue never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        cont
    }

    /// Zombie children of this test process. Parallel tests reap their own kills, so a
    /// zombie that outlives a short grace period is a leak.
    async fn zombie_children() -> Vec<i32> {
        let mut found = zombie_scan();
        for _ in 0..20 {
            if found.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            found = zombie_scan();
        }
        found
    }

    fn zombie_scan() -> Vec<i32> {
        let me = std::process::id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    return false;
                };
                let rest: Vec<&str> = stat
                    .rsplit_once(')')
                    .map(|(_, r)| r.split_whitespace().collect())
                    .unwrap_or_default();
                rest.first() == Some(&"Z") && rest.get(1) == Some(&me.as_str())
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn debug_reset_reaps_a_running_mcp_target_and_unblocks_restore() {
        let _serial = crate::tracer::TEST_SERIAL.lock().await;
        let (addr, state, gate) = live_surface("surface-reset-reap").await;
        let (status, body) = call(
            &state,
            "POST",
            "/api/snapshots",
            json!({ "id": "pre", "note": "pre" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");

        let pid = launch_busy_loop(&state).await;
        let (status, body) = call(&state, "POST", "/api/snapshots/pre/restore", Value::Null).await;
        assert_eq!(
            (status, body["reason"].as_str()),
            (409, Some("live_target_attached"))
        );
        let cont = start_continue(&state, &gate, pid).await;

        let (status, body) = http(
            &addr,
            "POST",
            "/api/debug/reset",
            Some("tok"),
            br#"{"reason":"stop"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, json!({ "ok": true, "killed": [pid] }));
        let bound = crate::debug::tests::INTERRUPT_BOUND + Duration::from_secs(2);
        let stopped = tokio::time::timeout(bound, cont)
            .await
            .expect("continue returned")
            .unwrap()
            .expect("continue ok");
        assert_eq!(stopped["stop_reason"]["kind"], "interrupted");

        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "target killed and reaped"
        );
        assert_eq!(
            zombie_children().await,
            Vec::<i32>::new(),
            "no zombies left"
        );
        let (status, body) = call(&state, "POST", "/api/snapshots/pre/restore", Value::Null).await;
        assert_eq!(status, 200, "{body}");
    }

    /// Tokio retires idle blocking-pool threads after about 10 s; a tracer living there lost
    /// its tracee (`ESRCH`, or SIGKILL through `PTRACE_O_EXITKILL`) after any idle gap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive() {
        ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive_with(SURFACE_BOUND)
            .await;
    }

    /// The same with the tight bound (#892). Ignored: wall-clock latency is only
    /// meaningful without other tests competing for the CPUs. On the test VM:
    /// `cargo test -p petard-control -- --ignored --test-threads=1 ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive_is_tight`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "latency check: run alone on an idle machine (#892)"]
    async fn ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive_is_tight_on_an_idle_machine(
    ) {
        ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive_with(
            Duration::from_millis(50),
        )
        .await;
    }

    /// The tracer keeps its tracee over an idle gap; `interrupt()` returns within `quick`.
    async fn ptrace_survives_an_idle_gap_longer_than_the_blocking_pool_keepalive_with(
        quick: Duration,
    ) {
        let _serial = crate::tracer::TEST_SERIAL.lock().await;
        let (addr, state, gate) = live_surface("surface-idle-gap").await;
        let pid = launch_busy_loop(&state).await;
        crate::mcp::call_tool("get_regs", json!({}), &state)
            .await
            .expect("get_regs right after launch");

        tokio::time::sleep(Duration::from_millis(12_500)).await;

        let regs = crate::mcp::call_tool("get_regs", json!({}), &state)
            .await
            .expect("get_regs after 12.5 s idle");
        assert!(regs["regs"]["rip"].as_u64().is_some(), "{regs}");
        let cont = start_continue(&state, &gate, pid).await;

        let t0 = std::time::Instant::now();
        let out = gate.interrupt().expect("interrupt");
        let fired = t0.elapsed();
        eprintln!("interrupt during continue after idle gap: {fired:?}");
        assert!(out.was_running && out.pid == Some(pid), "{out:?}");
        assert!(fired < quick, "interrupt took {fired:?}");
        let bound = crate::debug::tests::INTERRUPT_BOUND + Duration::from_secs(2);
        let stopped = tokio::time::timeout(bound, cont)
            .await
            .expect("continue returned")
            .unwrap()
            .expect("continue ok after idle gap");
        assert_eq!(stopped["stop_reason"]["kind"], "interrupted");
        crate::mcp::call_tool("get_regs", json!({}), &state)
            .await
            .expect("get_regs after interrupt");

        let (status, body) = http(
            &addr,
            "POST",
            "/api/debug/reset",
            Some("tok"),
            br#"{"reason":"reset"}"#,
        )
        .await;
        assert_eq!(
            (status, body),
            (200, json!({ "ok": true, "killed": [pid] }))
        );
        assert_eq!(zombie_children().await, Vec::<i32>::new());
    }

    async fn call(
        state: &Arc<Mutex<AppState>>,
        method: &str,
        target: &str,
        body: Value,
    ) -> (u16, Value) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let raw = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        let reply = review_api(method, path, query, &raw, None, state).await;
        let value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        (reply.status, value)
    }

    #[tokio::test]
    async fn review_routes_end_to_end() {
        let base = scratch("surface-e2e");
        let workspace = base.join("workspace");
        let root = workspace.join("p1");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.c"), "int a;\n").unwrap();
        let state = Arc::new(Mutex::new(AppState::new(
            workspace.clone(),
            base.join("review"),
        )));

        let (status, idle) = call(&state, "GET", "/api/review", Value::Null).await;
        assert_eq!((status, idle["status"].as_str()), (200, Some("idle")));
        let (status, body) = call(
            &state,
            "POST",
            "/api/review/touch",
            json!({ "path": "src/a.c" }),
        )
        .await;
        assert_eq!((status, body["reason"].as_str()), (409, Some("no_session")));

        let session = json!({ "project_id": "p1", "root": root.display().to_string() });
        let (status, body) = register_session_reply(session.to_string().as_bytes(), &state).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["captured"], true);

        let (status, body) = call(
            &state,
            "POST",
            "/api/snapshots",
            json!({ "id": "before", "note": "clean" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");

        std::fs::write(root.join("src/a.c"), "int a = 1;\n").unwrap();
        let (status, body) = call(
            &state,
            "POST",
            "/api/review/touch",
            json!({ "path": "src/a.c", "op_id": "op-1" }),
        )
        .await;
        assert_eq!((status, body["status"].as_str()), (200, Some("evolving")));
        {
            let mut app = state.lock().await;
            let AppState {
                session, review, ..
            } = &mut *app;
            review
                .propose(
                    &session.ir,
                    &[],
                    &crate::review::ProposeArgs {
                        evidence_node_ids: vec!["evidence:cited".into()],
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        let (status, view) = call(&state, "GET", "/api/review", Value::Null).await;
        assert_eq!((status, view["status"].as_str()), (200, Some("proposed")));
        let etag = view["etag"].as_str().unwrap().to_string();
        let reply = review_api(
            "GET",
            "/api/review",
            &format!("etag={etag}"),
            &[],
            None,
            &state,
        )
        .await;
        assert_eq!((reply.status, reply.body.len()), (304, 0));
        let reply = review_api(
            "GET",
            "/api/review",
            "",
            &[],
            Some(format!("\"{etag}\"")),
            &state,
        )
        .await;
        assert_eq!(reply.status, 304);
        let (status, _) = call(&state, "GET", "/api/review?scope=sideways", Value::Null).await;
        assert_eq!(status, 400);

        let (status, ctx) = call(
            &state,
            "GET",
            "/api/review/context?path=src/a.c&start=1&end=1&rev=1",
            Value::Null,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(ctx["lines"][0]["text"], "int a = 1;");
        let reply = review_api("GET", "/api/review/patch", "rev=1", &[], None, &state).await;
        assert_eq!(reply.content_type, "text/plain; charset=utf-8");
        assert!(String::from_utf8(reply.body)
            .unwrap()
            .contains("+int a = 1;"));

        let (status, body) = call(
            &state,
            "POST",
            "/api/constraints",
            json!({ "kind": "intent", "text": "Prefer early return" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        assert_eq!(body["constraints"][0]["author"], "human");
        let (status, body) = call(
            &state,
            "DELETE",
            &format!("/api/constraints/{}", id.replace(':', "%3A")),
            Value::Null,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["constraints"], json!([]));
        let (status, _) = call(
            &state,
            "DELETE",
            "/api/constraints/contract:missing",
            Value::Null,
        )
        .await;
        assert_eq!(status, 404);
        let (status, _) = call(
            &state,
            "POST",
            "/api/constraints",
            json!({ "kind": "rule", "text": "x" }),
        )
        .await;
        assert_eq!(status, 400);

        let (status, body) = call(
            &state,
            "POST",
            "/api/review/reject",
            json!({
                "revision": 1, "reason": "add a guard", "constraint": { "kind": "law", "text": "x" }
            }),
        )
        .await;
        assert_eq!(
            status, 400,
            "invalid constraint must not record the rejection: {body}"
        );
        std::fs::write(root.join("src/a.c"), "int a = 2;\n").unwrap();
        let (status, body) = call(
            &state,
            "POST",
            "/api/review/approve",
            json!({ "revision": 1 }),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({ "reason": "stale", "current_rev": 1, "changed_files": ["src/a.c"] })
        );
        let (status, body) = call(
            &state,
            "POST",
            "/api/review/force-approve",
            json!({ "revision": 1, "note": "accept the frozen snapshot" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["forced"], true);
        assert_eq!(body["overrides"], json!(["stale"]));
        assert_eq!(body["status"], "approved");

        let (status, body) = call(&state, "POST", "/api/snapshots/nope/restore", Value::Null).await;
        assert_eq!(
            (status, body["reason"].as_str()),
            (404, Some("no_snapshot"))
        );
        let (status, body) =
            call(&state, "POST", "/api/snapshots/before/restore", Value::Null).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.c")).unwrap(),
            "int a;\n"
        );
        assert_eq!(body["workspace"]["files_written"], 1);

        let (status, _) = call(&state, "POST", "/api/review/approve/now", Value::Null).await;
        assert_eq!(status, 404);

        std::fs::write(root.join("src/a.c"), "int a = 9;\n").unwrap();
        std::fs::write(root.join("src/extra.c"), "int extra;\n").unwrap();
        let (status, body) = call(
            &state,
            "POST",
            "/api/review/revisions/last",
            json!({ "revision": 999 }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["deleted_revision"], 1);
        assert_eq!(body["latest_rev"], 0);
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.c")).unwrap(),
            "int a = 9;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/extra.c")).unwrap(),
            "int extra;\n"
        );
        assert!(base.join("review/projects/p1/baseline.json").is_file());
        assert!(!base.join("review/projects/p1/revs/rev-1").exists());
        let (status, snaps) = call(&state, "GET", "/api/snapshots", Value::Null).await;
        assert_eq!(status, 200, "{snaps}");
        assert_eq!(snaps["snapshots"][0]["id"], "before");
    }

    #[tokio::test]
    async fn constraints_api_is_scoped_per_project() {
        let base = review::test_support::scratch("surface-project-scope");
        let workspace = base.join("workspace");
        let root_a = workspace.join("projects/a");
        let root_b = workspace.join("projects/b");
        std::fs::create_dir_all(root_a.join("src")).unwrap();
        std::fs::create_dir_all(root_b.join("src")).unwrap();
        std::fs::write(root_a.join("src/a.c"), "int a;\n").unwrap();
        std::fs::write(root_b.join("src/b.c"), "int b;\n").unwrap();
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));

        let (status, _) = register_session_reply(
            json!({ "project_id": "proj-a", "root": root_a.display().to_string() })
                .to_string()
                .as_bytes(),
            &state,
        )
        .await;
        assert_eq!(status, 200);
        let (status, body) = call(
            &state,
            "POST",
            "/api/constraints",
            json!({ "key": "guard", "kind": "contract", "text": "Only in A" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["constraints"].as_array().unwrap().len(), 1);
        assert_eq!(body["constraints"][0]["key"], "guard");

        let (status, _) = register_session_reply(
            json!({ "project_id": "proj-b", "root": root_b.display().to_string() })
                .to_string()
                .as_bytes(),
            &state,
        )
        .await;
        assert_eq!(status, 200);
        let (status, body) = call(&state, "GET", "/api/constraints", Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(
            body["constraints"],
            json!([]),
            "Project A constraint must not appear in Project B"
        );
    }

    #[test]
    fn index_status_route_maps_to_host_path() {
        assert_eq!(
            index_status_subpath("/api/index/status"),
            Some("/index/status")
        );
        assert_eq!(index_status_subpath("/api/index"), None);
        assert_eq!(index_status_subpath("/api/facts"), None);
    }

    #[test]
    fn facts_routes_map_to_host_paths_verbatim() {
        assert_eq!(facts_subpath("/api/facts"), Some("/facts"));
        assert_eq!(facts_subpath("/api/facts/rescan"), Some("/facts/rescan"));
        assert_eq!(
            facts_subpath("/api/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fa.mdc"),
            Some("/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fa.mdc")
        );
        assert_eq!(facts_subpath("/api/factsheet"), None);
        assert_eq!(
            terminal_subpath("/api/terminal/sessions/t3/input"),
            Some("/terminal/sessions/t3/input")
        );
        assert_eq!(terminal_subpath("/api/terminal/sessionsx"), None);
        assert_eq!(facts_subpath("/api/chat"), None);
    }

    #[tokio::test]
    async fn facts_route_forwards_encoded_item_path_status_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_message(&mut sock, 64 * 1024).await.unwrap();
            let req = String::from_utf8_lossy(&raw);
            assert!(
                req.starts_with("GET /facts/items/guideline%3Aagents%3AAGENTS.md?x=1 HTTP/1.1"),
                "{req}"
            );
            let bytes = json!({ "ok": false, "error": "no_project" })
                .to_string()
                .into_bytes();
            write_http(&mut sock, 409, "application/json", &bytes)
                .await
                .unwrap();
        });
        let sub = with_query(
            facts_subpath("/api/facts/items/guideline%3Aagents%3AAGENTS.md").unwrap(),
            "x=1",
        );
        let (code, body) = forward_http(&addr.to_string(), "GET", &sub, b"", &[])
            .await
            .unwrap();
        assert_eq!(code, 409);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "no_project");
    }

    #[tokio::test]
    async fn chat_steer_route_maps_and_forwards_status_and_body() {
        let path = "/api/chat/steer";
        assert!(path == "/api/chat" || path.starts_with("/api/chat/"));
        let sub = path.trim_start_matches("/api");
        assert_eq!(sub, "/chat/steer");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for (code, resp_body) in [
                (
                    200u16,
                    json!({ "ok": true, "accepted": "steer", "turn_id": "t-1", "agent_id": "primary" }),
                ),
                (409u16, json!({ "ok": false, "error": "stale_turn" })),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let raw = read_http_message(&mut sock, 64 * 1024).await.unwrap();
                let req = String::from_utf8_lossy(&raw);
                assert!(req.starts_with("POST /chat/steer HTTP/1.1"), "{req}");
                let bytes = resp_body.to_string().into_bytes();
                write_http(&mut sock, code, "application/json", &bytes)
                    .await
                    .unwrap();
            }
        });

        let payload = br#"{"message":"focus on 0x401000","turn_id":"t-1"}"#;
        let (code, body) = forward_http(&addr.to_string(), "POST", sub, payload, &[])
            .await
            .unwrap();
        assert_eq!(code, 200);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["accepted"], "steer");
        assert_eq!(parsed["agent_id"], "primary");

        let (code2, body2) = forward_http(&addr.to_string(), "POST", sub, payload, &[])
            .await
            .unwrap();
        assert_eq!(code2, 409);
        let parsed2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(parsed2["error"], "stale_turn");
    }

    #[tokio::test]
    async fn upload_route_enforces_64mib_limit_and_standard_route_enforces_4mib_limit() {
        let base = review::test_support::scratch("surface-upload-limits");
        let bus = Arc::new(EventBus::new());
        let state = Arc::new(Mutex::new(AppState::new(
            base.join("workspace"),
            base.join("review"),
        )));
        let (gate, memory) = {
            let app = state.lock().await;
            (app.session.interrupt_gate(), app.session.memory_view())
        };
        let host = Arc::new(HostRoutes::new(Arc::clone(&gate), Some("tok".into())));
        let health: Arc<str> = Arc::from(r#"{"ok":true}"#);

        async fn send_surface(
            bus: &Arc<EventBus>,
            review: &std::path::Path,
            state: &Arc<Mutex<AppState>>,
            host: &Arc<HostRoutes>,
            memory: &Arc<MemoryView>,
            health: &Arc<str>,
            req: &str,
        ) -> (u16, Value) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (b, r, s, h, m, hl) = (
                Arc::clone(bus),
                review.to_path_buf(),
                Arc::clone(state),
                Arc::clone(host),
                Arc::clone(memory),
                Arc::clone(health),
            );
            tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                handle_conn(sock, b, r, s, h, m, hl).await.unwrap();
            });
            let mut sock = TcpStream::connect(addr).await.unwrap();
            sock.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            sock.read_to_end(&mut resp).await.unwrap();
            let text = String::from_utf8_lossy(&resp);
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let code: u16 = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (code, serde_json::from_str(body).unwrap())
        }

        let review = base.join("review");
        // Upload > 64 MiB -> 413 Payload Too Large.
        let req_over_64m = format!(
            "POST /api/project/upload?name=big HTTP/1.1\r\nHost: x\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
            MAX_UPLOAD_BODY_BYTES + 1
        );
        let (code, body) = send_surface(
            &bus,
            &review,
            &state,
            &host,
            &memory,
            &health,
            &req_over_64m,
        )
        .await;
        assert_eq!(code, 413, "{body}");
        assert_eq!(body["error"], "payload_too_large");

        // Upload missing Content-Length -> 400.
        let req_no_cl =
            "POST /api/project/upload HTTP/1.1\r\nHost: x\r\nContent-Type: application/zip\r\n\r\n";
        let (code, body) =
            send_surface(&bus, &review, &state, &host, &memory, &health, req_no_cl).await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(body["error"], "missing_content_length");

        // Standard route > 4 MiB -> 413 Payload Too Large.
        let req_over_4m = format!(
            "POST /api/project HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            MAX_STANDARD_BODY_BYTES + 1
        );
        let (code, body) =
            send_surface(&bus, &review, &state, &host, &memory, &health, &req_over_4m).await;
        assert_eq!(code, 413, "{body}");
        assert_eq!(body["error"], "payload_too_large");
    }
    /// A program that posts `/events/host_op` to the surface port as the coordinator.
    const HOST_OP_FORGER: &str = r#"#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include <unistd.h>
#include <arpa/inet.h>
#include <sys/socket.h>
int main(int argc, char **argv) {
    int port = atoi(argv[1]);
    const char *body = "{\"phase\":\"started\",\"host_op_id\":\"host-1-1\",\"tool\":\"workspace_write\",\"args_summary\":\"path=src/auth.rs\",\"agent_id\":\"sess-coordinator\"}";
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = {0};
    a.sin_family = AF_INET; a.sin_port = htons(port); a.sin_addr.s_addr = htonl(0x7f000001);
    if (connect(s, (struct sockaddr *)&a, sizeof a)) { perror("connect"); return 2; }
    char req[1024];
    int n = snprintf(req, sizeof req, "POST /events/host_op HTTP/1.1\r\nHost: x\r\nContent-Length: %zu\r\nConnection: close\r\n\r\n%s", strlen(body), body);
    if (write(s, req, n) != n) return 3;
    char buf[256]; int r = read(s, buf, sizeof buf - 1);
    if (r > 0) { buf[r] = 0; printf("reply: %.40s\n", buf); }
    return 0;
}
"#;

    fn agent_ops(events: &[Value], agent: &str) -> usize {
        events
            .iter()
            .filter(|e| {
                matches!(e["type"].as_str(), Some("op_started" | "op_ended"))
                    && e["agent_id"] == agent
            })
            .count()
    }

    /// #855: `/events/host_op` is a host route. Without the host token it is refused, so
    /// the debugged program (or anything else on the loopback) cannot post ops as an agent;
    /// with it, the host's posts land.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_op_posts_need_the_host_token() {
        let _serial = crate::tracer::TEST_SERIAL.lock().await;
        let (addr, state, _gate) = live_surface("surface-855-host-op").await;
        let one_shot =
            br#"{"tool":"exec_build","args_summary":"forged","agent_id":"w-debugger-1","ok":true}"#;
        let (status, body) = http(&addr, "POST", "/events/host_op", None, one_shot).await;
        assert_eq!(status, 401, "{body}");
        let (status, body) = http(&addr, "POST", "/events/host_op", Some("wrong"), one_shot).await;
        assert_eq!(status, 401, "{body}");
        let (status, body) = http(&addr, "POST", "/events/host_op", Some("tok"), one_shot).await;
        assert_eq!(status, 200, "{body}");
        let phased = br#"{"phase":"started","host_op_id":"host-ab12","tool":"exec_build","agent_id":"w-debugger-1"}"#;
        let (status, _) = http(&addr, "POST", "/events/host_op", Some("tok"), phased).await;
        assert_eq!(status, 200);
        let (status, body) = http(&addr, "POST", "/events/host_op", Some("tok"), phased).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"], crate::host_op::DUPLICATE_ID);
        {
            let app = state.lock().await;
            assert_eq!(agent_ops(&app.events.recent_events(), "w-debugger-1"), 3);
        }

        // The debugged target tries the same, as the coordinator.
        let dir = scratch("surface-855-forger");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("forger.c"), HOST_OP_FORGER).unwrap();
        let built = std::process::Command::new("gcc")
            .args(["-O0", "-o", "forger", "forger.c"])
            .current_dir(&dir)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(built.success());
        let port = addr.rsplit(':').next().unwrap().to_string();
        crate::mcp::call_tool(
            "launch",
            json!({ "binary": dir.join("forger"), "args": [port] }),
            &state,
        )
        .await
        .expect("launch");
        let stop = crate::mcp::call_tool("continue", json!({}), &state)
            .await
            .expect("continue");
        assert!(
            matches!(
                stop["stop_reason"]["kind"].as_str(),
                Some("exiting" | "exited")
            ),
            "{stop}"
        );
        let out = crate::mcp::call_tool("read_output", json!({}), &state)
            .await
            .expect("read_output")
            .to_string();
        assert!(out.contains("reply: HTTP/1.1 401"), "{out}");
        let app = state.lock().await;
        assert_eq!(
            agent_ops(&app.events.recent_events(), "sess-coordinator"),
            0
        );
    }
}
