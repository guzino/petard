// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Loopback client for control's review surface (`:7410`): project session, write
//! touches, and active constraints. Also the review feedback body control sends to
//! host `POST /review/feedback`.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// Baseline capture copies or archives the project tree, so session gets longer.
const SESSION_TIMEOUT: Duration = Duration::from_secs(15);
/// Export snapshots scan the working tree and transfer up to 25 MiB of base64 files.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Where control's surface listens: `PETARD_SURFACE_URL`, else `:7410` on loopback.
///
/// Tests never use either: a developer's own control usually listens on `:7410`, and test
/// turns must not post board events or agent state to it. They get the discard port, which
/// refuses connections; tests that want a surface set `HostState::surface_url` to a fake.
pub fn surface_url_from_env() -> String {
    if cfg!(test) {
        return TEST_SURFACE_URL.to_string();
    }
    std::env::var("PETARD_SURFACE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:7410".to_string())
}

/// What tests get from [`surface_url_from_env`]: nothing listens there.
pub const TEST_SURFACE_URL: &str = "http://127.0.0.1:9";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ConstraintMemory {
    pub target_id: String,
    pub addr: u64,
    pub len: u64,
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub region: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Constraint {
    pub id: String,
    #[serde(default)]
    pub key: String,
    pub kind: String,
    pub text: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default = "default_active")]
    pub active: bool,
    #[serde(default)]
    pub memory: Option<ConstraintMemory>,
}

fn default_author() -> String {
    "agent".into()
}

fn default_active() -> bool {
    true
}

impl Constraint {
    pub fn is_contract(&self) -> bool {
        self.kind == "contract"
    }
}

/// `GET /api/constraints` body. `hash` changes whenever a constraint is added or retired.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ConstraintSet {
    pub hash: String,
    #[serde(default)]
    pub constraints: Vec<Constraint>,
}

impl ConstraintSet {
    pub fn active(&self) -> impl Iterator<Item = &Constraint> {
        self.constraints.iter().filter(|c| c.active)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Reject,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
        }
    }
}

/// Body of host `POST /review/feedback`, as forwarded by control after a human decision.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReviewFeedback {
    #[serde(default)]
    pub project_id: Option<String>,
    decision: String,
    pub revision: u32,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub hunk_ids: Vec<String>,
    #[serde(default)]
    pub constraint_id: Option<String>,
}

impl ReviewFeedback {
    pub fn parse(body: &Value) -> Result<(Self, Decision)> {
        let fb: Self =
            serde_json::from_value(body.clone()).context("invalid review feedback body")?;
        let decision = match fb.decision.trim().to_ascii_lowercase().as_str() {
            "approve" | "approved" => Decision::Approve,
            "reject" | "rejected" | "needs_revision" => Decision::Reject,
            other => bail!("decision must be approve or reject, got {other:?}"),
        };
        Ok((fb, decision))
    }

    pub fn project_id(&self) -> Option<&str> {
        self.project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn note(&self) -> Option<&str> {
        self.note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

pub fn session_payload(project_id: &str, root: &str, kind: &str, git_head: Option<&str>) -> Value {
    let mut body = json!({ "project_id": project_id, "root": root, "kind": kind });
    if let Some(head) = git_head {
        body["git_head"] = json!(head);
    }
    body
}

pub fn touch_payload(path: &str, op_id: Option<&str>, rationale: Option<&str>) -> Value {
    let mut body = json!({ "path": path, "op_id": op_id });
    if let Some(r) = rationale.map(str::trim).filter(|s| !s.is_empty()) {
        body["rationale"] = json!(r);
    }
    body
}

/// MCP `record_test` arguments for a golden or plain `run_binary` outcome; control
/// stamps `rev` and `tree_hash`.
pub fn record_test_args(source: &str, run_args: &Value, result: &Value) -> Value {
    let path = run_args.get("path").and_then(|v| v.as_str()).unwrap_or("-");
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut detail = match result.get("exit_code").and_then(|v| v.as_i64()) {
        Some(code) => format!("exit={code}"),
        None => result
            .get("error")
            .and_then(|v| v.as_str())
            .map(|e| format!("error={e}"))
            .unwrap_or_else(|| "exit=?".into()),
    };
    if let Some(line) = result
        .get("stderr")
        .and_then(|v| v.as_str())
        .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
    {
        detail.push_str(&format!(
            " stderr: {}",
            line.chars().take(160).collect::<String>()
        ));
    }
    let key = if source == "golden" {
        "golden".to_string()
    } else {
        format!("run-{path}")
    };
    json!({
        "key": key,
        "name": format!("{source} {path}"),
        "result": if ok { "pass" } else { "fail" },
        "detail": detail,
        "source": source,
    })
}

/// Max chars of the `detail` line on an `exec_test` Test node.
pub const EXEC_TEST_DETAIL_MAX: usize = 400;

/// Stable per-check key: re-running the same check updates its Test node in place.
fn exec_test_key(toolchain: &str, kind: &str, args: &Value) -> String {
    let prefix = match toolchain {
        "python3" => "python",
        "node22" => "node",
        _ => "cargo",
    };
    match kind {
        "test" => {
            let filter = args
                .get("filter")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("all");
            format!("{prefix}-test:{filter}")
        }
        other => format!("{prefix}-{other}"),
    }
}

/// MCP `record_test` arguments for an `exec_test` run; control stamps `rev` and `tree_hash`.
pub fn record_exec_test_args(args: &Value, result: &Value) -> Value {
    let toolchain = result
        .get("toolchain")
        .and_then(|v| v.as_str())
        .unwrap_or("rust-stable");
    let kind = result
        .get("kind")
        .or_else(|| args.get("kind"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("test");
    let name = result
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("exec_test {kind}"));
    let exit = result.get("exit_code").and_then(|v| v.as_i64());
    let pass = exit == Some(0) && result.get("ok").and_then(|v| v.as_bool()) != Some(false);

    let mut detail = if result.get("timed_out").and_then(|v| v.as_bool()) == Some(true) {
        format!(
            "timed out after {}s",
            result
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        )
    } else {
        match exit {
            Some(code) => format!("exit={code}"),
            None => result
                .get("error")
                .and_then(|v| v.as_str())
                .map(|e| format!("error={e}"))
                .unwrap_or_else(|| "exit=?".into()),
        }
    };
    let count = |k: &str| result.get(k).and_then(|v| v.as_u64());
    if let (Some(p), Some(f), Some(i)) = (count("passed"), count("failed"), count("ignored")) {
        detail.push_str(&format!(" ({p} passed, {f} failed, {i} ignored)"));
    }
    if let Some(ms) = count("duration_ms") {
        detail.push_str(&format!(" in {:.1}s", ms as f64 / 1000.0));
    }
    if let Some(first) = result
        .get("first_failure")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        detail.push_str(&format!("; {first}"));
    }
    if detail.chars().count() > EXEC_TEST_DETAIL_MAX {
        detail = detail.chars().take(EXEC_TEST_DETAIL_MAX - 3).collect();
        detail.push_str("...");
    }
    json!({
        "key": exec_test_key(toolchain, kind, args),
        "name": name,
        "result": if pass { "pass" } else { "fail" },
        "detail": detail,
        "source": "exec_test",
    })
}

/// `POST /api/review/session`, a host route of control's (#1015): it carries the host
/// token, so with `PETARD_HOST_TOKEN` set an agent command cannot re-register.
pub async fn register_session(base: &str, payload: &Value, token: Option<&str>) -> Result<Value> {
    expect_ok(
        request_json(
            base,
            "POST",
            "/api/review/session",
            Some(payload),
            SESSION_TIMEOUT,
            token,
        )
        .await?,
    )
}

pub async fn clear_session(base: &str, token: Option<&str>) -> Result<Value> {
    let empty = json!({});
    expect_ok(
        request_json(
            base,
            "POST",
            "/api/review/session/clear",
            Some(&empty),
            REQUEST_TIMEOUT,
            token,
        )
        .await?,
    )
}

pub async fn touch(base: &str, payload: &Value) -> Result<Value> {
    expect_ok(
        request_json(
            base,
            "POST",
            "/api/review/touch",
            Some(payload),
            REQUEST_TIMEOUT,
            None,
        )
        .await?,
    )
}

/// Approved file snapshot from control. The VM reply has no GitHub token.
#[cfg(test)]
pub async fn fetch_export_files(
    base: &str,
    project_id: &str,
    revision: u32,
    worktree_hash: &str,
) -> Result<Value> {
    expect_ok(fetch_export_files_response(base, project_id, revision, worktree_hash).await?)
}

/// Approved revision view. The request carries no GitHub token.
pub async fn fetch_review_view(base: &str, revision: u32) -> Result<(u16, Value)> {
    let path = format!("/api/review?scope=cumulative&rev={revision}");
    request_json(base, "GET", &path, None, SESSION_TIMEOUT, None).await
}

/// Approved file snapshot, including a non-2xx status. The request carries no GitHub token.
pub async fn fetch_export_files_response(
    base: &str,
    project_id: &str,
    revision: u32,
    worktree_hash: &str,
) -> Result<(u16, Value)> {
    let path = format!(
        "/review/revisions/{revision}/export-files?project_id={project_id}&worktree_hash={worktree_hash}"
    );
    request_json(base, "GET", &path, None, EXPORT_TIMEOUT, None).await
}

/// Export's snapshot (#978): `fetch_export_files_response` plus the base commit's side of
/// each changed path (`base_files`, `base_subject`). The request carries no GitHub token.
pub async fn fetch_export_with_base_response(
    base: &str,
    project_id: &str,
    revision: u32,
    worktree_hash: &str,
) -> Result<(u16, Value)> {
    let path = format!(
        "/review/revisions/{revision}/export-files?project_id={project_id}&worktree_hash={worktree_hash}&with_base=1"
    );
    request_json(base, "GET", &path, None, EXPORT_TIMEOUT, None).await
}

pub async fn fetch_constraints(base: &str) -> Result<ConstraintSet> {
    let body = expect_ok(
        request_json(base, "GET", "/api/constraints", None, REQUEST_TIMEOUT, None).await?,
    )?;
    serde_json::from_value(body).context("parse /api/constraints")
}

const PREVIEW_TIMEOUT: Duration = Duration::from_millis(800);
const PREVIEW_MAX_BYTES: usize = 4096;

/// Lock-free query of control's `/api/memory/targets` roster for live (`stopped` | `running`) targets.
pub async fn fetch_live_targets(base: &str) -> Option<(u32, Vec<String>)> {
    let (status, body) = request_json(
        base,
        "GET",
        "/api/memory/targets",
        None,
        PREVIEW_TIMEOUT,
        None,
    )
    .await
    .ok()?;
    if status != 200 {
        return None;
    }
    let targets = body.get("targets")?.as_array()?;
    let mut ids = Vec::new();
    for t in targets {
        let state = t.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "stopped" | "running") {
            if let Some(id) = t.get("target_id").and_then(Value::as_str) {
                ids.push(id.to_string());
            }
        }
    }
    Some((ids.len() as u32, ids))
}

fn parse_addr_value(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Fault-safe structured preview for a gated `write_memory` call (M1.4).
/// Never errors: on timeout, 409/404, unmapped holes, or malformed args, returns a
/// preview with `proposed_hex` and `before_error` populated so the Mutation Gate always pauses.
pub async fn fetch_memory_preview(
    base: &str,
    target_hint: Option<u64>,
    args: &Value,
) -> crate::run_control::MemoryPreview {
    let addr_opt = parse_addr_value(args.get("addr"));
    let addr = addr_opt.unwrap_or(0);
    let addr_hex = format!("0x{addr:x}");
    let raw_hex = args
        .get("data")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches("0x").trim_start_matches("0X"))
        .unwrap_or("")
        .to_ascii_lowercase();
    let total_len = raw_hex.len() / 2;
    let is_truncated = total_len > PREVIEW_MAX_BYTES;
    let read_len = total_len.min(PREVIEW_MAX_BYTES);
    let proposed_hex = if is_truncated {
        raw_hex.chars().take(PREVIEW_MAX_BYTES * 2).collect()
    } else {
        raw_hex.clone()
    };

    let target = if let Some(pid) = target_hint {
        format!("pid:{pid}")
    } else if let Some((_, ids)) = fetch_live_targets(base).await {
        ids.into_iter().next().unwrap_or_else(|| "unknown".into())
    } else {
        "unknown".into()
    };

    let mut preview = crate::run_control::MemoryPreview {
        target: target.clone(),
        addr,
        addr_hex,
        len: total_len,
        proposed_hex,
        before_hex: None,
        before_error: None,
        truncated: is_truncated.then_some(true),
        region: None,
        perms: None,
        guard_hits: Vec::new(),
    };

    if addr_opt.is_none() {
        preview.before_error = Some("invalid_addr".into());
        return preview;
    }
    if target == "unknown" {
        preview.before_error = Some("no_live_target".into());
        return preview;
    }
    if read_len == 0 {
        preview.before_error = Some("empty_write".into());
        return preview;
    }

    // 1. Lock-free before-bytes read.
    let read_path = format!("/api/memory/read?target={target}&addr=0x{addr:x}&len={read_len}");
    match request_json(base, "GET", &read_path, None, PREVIEW_TIMEOUT, None).await {
        Ok((200, body)) => {
            let bytes_hex = body
                .get("bytes_hex")
                .and_then(Value::as_str)
                .map(str::to_string);
            let holes = body
                .get("holes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if holes.is_empty() {
                preview.before_hex = bytes_hex;
            } else {
                let hole_len: u64 = holes
                    .iter()
                    .filter_map(|h| h.get("len").and_then(Value::as_u64))
                    .sum();
                let first_reason = holes[0]
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unreadable");
                if hole_len >= read_len as u64 {
                    preview.before_error = Some(first_reason.to_string());
                } else {
                    preview.before_hex = bytes_hex;
                    preview.before_error = Some(format!("partial_holes:{first_reason}"));
                }
            }
        }
        Ok((status, body)) => {
            let reason = body
                .get("reason")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("http_{status}"));
            preview.before_error = Some(reason);
        }
        Err(e) => {
            preview.before_error = Some(format!("preview_read_failed: {e}"));
        }
    }

    // 2. Best-effort containing region + perms from lock-free /api/memory/maps.
    let maps_path = format!("/api/memory/maps?target={target}&q=0x{addr:x}&limit=1");
    if let Ok((200, body)) =
        request_json(base, "GET", &maps_path, None, PREVIEW_TIMEOUT, None).await
    {
        if let Some(first) = body
            .get("regions")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            let path = first.get("path").and_then(Value::as_str).unwrap_or("");
            let group = first.get("group").and_then(Value::as_str).unwrap_or("");
            let label = if !path.is_empty() { path } else { group };
            if !label.is_empty() {
                preview.region = Some(label.to_string());
            }
            if let Some(perms) = first.get("perms").and_then(Value::as_str) {
                preview.perms = Some(perms.to_string());
            }
        }
    }

    // 3. Best-effort guard overlap check from /api/constraints.
    if let Ok((200, body)) =
        request_json(base, "GET", "/api/constraints", None, PREVIEW_TIMEOUT, None).await
    {
        if let Ok(set) = serde_json::from_value::<ConstraintSet>(body) {
            let write_end = addr.saturating_add(total_len.max(1) as u64);
            for c in set.active() {
                if let Some(ref mem) = c.memory {
                    if mem.target_id == target {
                        let mem_end = mem.addr.saturating_add(mem.len.max(1));
                        if addr < mem_end && mem.addr < write_end {
                            preview.guard_hits.push(c.id.clone());
                        }
                    }
                }
            }
        }
    }

    preview
}

pub const HOST_TOKEN_HEADER: &str = "X-Petard-Host-Token";

pub fn host_token_from_env() -> Option<String> {
    // Sealed out of the process environment at startup (#772); EnvSource still has it.
    crate::env_source::EnvSource::process()
        .var("PETARD_HOST_TOKEN")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// POST to a guarded host route on control (`/api/debug/interrupt`, `/api/debug/reset`,
/// `/events/agent_state`). Returns the raw status: an older control answers 404.
pub async fn post_host_route(
    base: &str,
    path: &str,
    body: &Value,
    token: Option<&str>,
) -> Result<(u16, Value)> {
    request_json(base, "POST", path, Some(body), REQUEST_TIMEOUT, token).await
}

/// `host_guard` from control `/health`. A control without the field predates the guard.
pub async fn fetch_host_guard(base: &str) -> Result<String> {
    let body = expect_ok(request_json(base, "GET", "/health", None, REQUEST_TIMEOUT, None).await?)?;
    Ok(body
        .get("host_guard")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_string())
}

/// Non-2xx reply from the control surface.
#[derive(Debug)]
pub struct SurfaceError {
    pub status: u16,
    pub body: Value,
}

impl std::fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "control surface returned {}: {}", self.status, self.body)
    }
}

impl std::error::Error for SurfaceError {}

/// Control has no review session yet (it restarted, or was down when the project mounted).
pub fn is_no_session(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SurfaceError>()
        .is_some_and(|e| e.status == 409 && e.body["reason"] == "no_session")
}

fn expect_ok((status, body): (u16, Value)) -> Result<Value> {
    if (200..300).contains(&status) {
        Ok(body)
    } else {
        Err(SurfaceError { status, body }.into())
    }
}

fn surface_addr(base: &str) -> Result<String> {
    let rest = base
        .trim_end_matches('/')
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("PETARD_SURFACE_URL must be http://host:port, got {base}"))?;
    Ok(rest
        .split_once('/')
        .map(|(a, _)| a)
        .unwrap_or(rest)
        .to_string())
}

/// Plain HTTP/1.1 on loopback (no proxy env), JSON in and out.
async fn request_json(
    base: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
    token: Option<&str>,
) -> Result<(u16, Value)> {
    let addr = surface_addr(base)?;
    let payload = match body {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };
    let auth = token
        .map(|t| format!("{HOST_TOKEN_HEADER}: {t}\r\n"))
        .unwrap_or_default();
    let exchange = async {
        let mut stream = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("connect control surface at {addr}"))?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}Connection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&payload).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        parse_response(&raw)
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| anyhow!("{method} {path} timed out after {}s", timeout.as_secs()))?
}

fn parse_response(raw: &[u8]) -> Result<(u16, Value)> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("response missing header terminator"))?;
    let status = std::str::from_utf8(&raw[..sep])
        .ok()
        .and_then(|h| h.lines().next())
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("response missing status line"))?;
    let body = serde_json::from_slice(&raw[sep + 4..]).unwrap_or(Value::Null);
    Ok((status, body))
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    /// Fake control surface: answers each request from `route(method, path)` and reports
    /// `(method, path, body)` for every request it saw.
    pub async fn fake_surface<F>(
        route: F,
    ) -> (String, mpsc::UnboundedReceiver<(String, String, String)>)
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some(sep) = text.find("\r\n\r\n") {
                        let len = text[..sep]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().to_string())
                            })
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= sep + 4 + len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let mut first = text.lines().next().unwrap_or("").split_whitespace();
                let method = first.next().unwrap_or("").to_string();
                let path = first.next().unwrap_or("").to_string();
                let body = text
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_default();
                let (status, reply) = route(&method, &path);
                let _ = tx.send((method, path, body));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (base, rx)
    }

    /// Base URL of a loopback port with nothing listening.
    pub async fn closed_surface() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        base
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::fake_surface;
    use super::*;

    /// Test turns never reach a developer's live control on :7410, whatever the
    /// environment says: board events and agent state go to a port nothing listens on.
    #[test]
    fn tests_never_post_to_the_live_surface() {
        assert_eq!(surface_url_from_env(), TEST_SURFACE_URL);
        let st = crate::HostState::new(
            "127.0.0.1:1".into(),
            std::env::temp_dir(),
            crate::provider::ModelConfig::scripted(Vec::new()),
        );
        assert_eq!(st.surface_url, TEST_SURFACE_URL);
    }

    #[test]
    fn session_payload_matches_control_contract() {
        let with_head = session_payload(
            "proj-1",
            "/workspace/projects/proj-1",
            "github",
            Some("0123abcd"),
        );
        assert_eq!(
            with_head,
            json!({ "project_id": "proj-1", "root": "/workspace/projects/proj-1", "kind": "github", "git_head": "0123abcd" })
        );
        let no_head = session_payload("proj-2", "/workspace/projects/proj-2", "chat", None);
        assert!(no_head.get("git_head").is_none());
        assert_eq!(no_head["kind"], "chat");
    }

    #[test]
    fn touch_payload_carries_path_op_and_optional_rationale() {
        assert_eq!(
            touch_payload("src/a.c", Some("call_7"), Some("  add NULL guard ")),
            json!({ "path": "src/a.c", "op_id": "call_7", "rationale": "add NULL guard" })
        );
        assert_eq!(
            touch_payload("a.c", None, Some("  ")),
            json!({ "path": "a.c", "op_id": null })
        );
    }

    #[test]
    fn feedback_parses_control_bodies_and_aliases() {
        let (fb, d) = ReviewFeedback::parse(&json!({
            "decision": "reject", "revision": 3, "note": "Add NULL guard",
            "hunk_ids": ["a1b2c3d4e5f6"], "constraint_id": "contract:null-guard"
        }))
        .unwrap();
        assert_eq!(d, Decision::Reject);
        assert_eq!((fb.revision, fb.note()), (3, Some("Add NULL guard")));
        assert_eq!(fb.hunk_ids, vec!["a1b2c3d4e5f6".to_string()]);

        let (fb, d) = ReviewFeedback::parse(&json!({
            "decision": "approve", "revision": 2, "note": null, "hunk_ids": [], "constraint_id": null
        }))
        .unwrap();
        assert_eq!(
            (d, fb.note(), fb.constraint_id.as_deref()),
            (Decision::Approve, None, None)
        );

        let (_, d) =
            ReviewFeedback::parse(&json!({ "decision": "needs_revision", "revision": 1 })).unwrap();
        assert_eq!(d, Decision::Reject);
        assert!(ReviewFeedback::parse(&json!({ "decision": "maybe", "revision": 1 })).is_err());
        assert!(ReviewFeedback::parse(&json!({ "decision": "approve" })).is_err());
        assert!(ReviewFeedback::parse(&Value::Null).is_err());
    }

    #[test]
    fn record_test_args_split_golden_and_run_binary() {
        let golden = record_test_args(
            "golden",
            &json!({ "path": "bugsum" }),
            &json!({ "ok": true, "exit_code": 0, "stderr": "" }),
        );
        assert_eq!(
            golden,
            json!({ "key": "golden", "name": "golden bugsum", "result": "pass", "detail": "exit=0", "source": "golden" })
        );
        let run = record_test_args(
            "run_binary",
            &json!({ "path": "bugsum" }),
            &json!({ "ok": false, "exit_code": 139, "stderr": "\nSegmentation fault\n" }),
        );
        assert_eq!(run["key"], "run-bugsum");
        assert_eq!(run["result"], "fail");
        assert_eq!(run["detail"], "exit=139 stderr: Segmentation fault");
    }

    #[test]
    fn record_exec_test_args_keys_names_and_details() {
        let pass = record_exec_test_args(
            &json!({ "kind": "test", "lib": true, "skip": ["modules::blocktank"] }),
            &json!({
                "ok": true, "toolchain": "rust-stable", "kind": "test", "exit_code": 0,
                "command": ["cargo", "test", "--lib", "--", "--skip", "modules::blocktank"],
                "passed": 42, "failed": 0, "ignored": 3, "duration_ms": 18_400
            }),
        );
        assert_eq!(
            pass,
            json!({
                "key": "cargo-test:all",
                "name": "cargo test --lib -- --skip modules::blocktank",
                "result": "pass",
                "detail": "exit=0 (42 passed, 0 failed, 3 ignored) in 18.4s",
                "source": "exec_test"
            })
        );

        let fail = record_exec_test_args(
            &json!({ "filter": "modules::wake" }),
            &json!({
                "ok": false, "toolchain": "rust-stable", "kind": "test", "exit_code": 101,
                "command": ["cargo", "test", "modules::wake"],
                "passed": 3, "failed": 1, "ignored": 0, "duration_ms": 900,
                "first_failure": "modules::wake::tests::times_out"
            }),
        );
        assert_eq!(fail["key"], "cargo-test:modules::wake");
        assert_eq!(fail["result"], "fail");
        assert_eq!(
            fail["detail"],
            "exit=101 (3 passed, 1 failed, 0 ignored) in 0.9s; modules::wake::tests::times_out"
        );

        let fmt = record_exec_test_args(
            &json!({ "kind": "fmt" }),
            &json!({ "ok": true, "kind": "fmt", "exit_code": 0,
                     "command": ["cargo", "fmt", "--all", "--", "--check"] }),
        );
        assert_eq!(
            (
                fmt["key"].as_str(),
                fmt["name"].as_str(),
                fmt["result"].as_str()
            ),
            (
                Some("cargo-fmt"),
                Some("cargo fmt --all -- --check"),
                Some("pass")
            )
        );
        let clippy = record_exec_test_args(
            &json!({ "kind": "clippy" }),
            &json!({ "ok": false, "kind": "clippy", "exit_code": 101, "command": [],
                     "first_failure": format!("error: {}", "x".repeat(600)) }),
        );
        assert_eq!(clippy["key"], "cargo-clippy");
        assert_eq!(clippy["name"], "exec_test clippy");
        let detail = clippy["detail"].as_str().unwrap();
        assert_eq!(detail.chars().count(), EXEC_TEST_DETAIL_MAX);
        assert!(detail.starts_with("exit=101; error: x") && detail.ends_with("..."));

        let timed_out = record_exec_test_args(
            &json!({}),
            &json!({ "ok": false, "toolchain": "python3", "kind": "test", "exit_code": -1,
                     "timed_out": true, "timeout_secs": 900 }),
        );
        assert_eq!(timed_out["key"], "python-test:all");
        assert_eq!(timed_out["result"], "fail");
        assert_eq!(timed_out["detail"], "timed out after 900s");
    }

    /// #1015: registering the review session is a host route of control's; the host's
    /// call carries its token.
    #[tokio::test]
    async fn register_session_sends_the_host_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&raw).contains("\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let body = r#"{"ok":true}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&raw).into_owned()
        });
        register_session(
            &base,
            &session_payload("p1", "/workspace/projects/p1", "chat", None),
            Some("tok-1015"),
        )
        .await
        .unwrap();
        let head = server.await.unwrap();
        assert!(head.starts_with("POST /api/review/session "), "{head}");
        assert!(
            head.lines()
                .any(|l| l.eq_ignore_ascii_case(&format!("{HOST_TOKEN_HEADER}: tok-1015"))),
            "{head}"
        );
    }

    #[tokio::test]
    async fn session_touch_and_constraints_hit_control_routes() {
        let (base, mut seen) = fake_surface(|method, path| match (method, path) {
            ("GET", "/api/constraints") => (
                200,
                r#"{"hash":"h1","constraints":[{"id":"contract:api","key":"api","kind":"contract","text":"Keep API","author":"human","active":true}]}"#.into(),
            ),
            ("POST", "/api/review/touch") => (409, r#"{"reason":"no_session"}"#.into()),
            _ => (200, r#"{"ok":true,"captured":true}"#.into()),
        })
        .await;

        let out = register_session(
            &base,
            &session_payload("p1", "/workspace/projects/p1", "chat", None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["captured"], true);
        let (method, path, body) = seen.recv().await.unwrap();
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("POST", "/api/review/session")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["project_id"],
            "p1"
        );

        let err = touch(&base, &touch_payload("a.c", Some("op-1"), None))
            .await
            .unwrap_err();
        assert!(is_no_session(&err), "{err:#}");
        let (_, path, body) = seen.recv().await.unwrap();
        assert_eq!(path, "/api/review/touch");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "path": "a.c", "op_id": "op-1" })
        );

        let set = fetch_constraints(&base).await.unwrap();
        assert_eq!(set.hash, "h1");
        assert!(set.constraints[0].is_contract());
        assert_eq!(set.constraints[0].author, "human");
    }

    /// One-shot server that answers `reply` and returns the raw request it saw.
    async fn raw_once(reply: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&raw).contains("}") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let resp =
                format!("HTTP/1.1 {reply}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            sock.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&raw).into_owned()
        });
        (base, task)
    }

    #[tokio::test]
    async fn host_routes_carry_the_token_and_surface_404() {
        let (base, seen) = raw_once("204 No Content").await;
        let (status, _) = post_host_route(
            &base,
            "/events/agent_state",
            &json!({"run": {}}),
            Some("s3cret"),
        )
        .await
        .unwrap();
        assert_eq!(status, 204);
        let raw = seen.await.unwrap();
        assert!(
            raw.starts_with("POST /events/agent_state HTTP/1.1"),
            "{raw}"
        );
        assert!(raw.contains("X-Petard-Host-Token: s3cret\r\n"), "{raw}");

        let (base, seen) = raw_once("404 Not Found").await;
        let (status, _) = post_host_route(
            &base,
            "/api/debug/interrupt",
            &json!({"reason": "pause"}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(status, 404, "older control: caller decides");
        assert!(!seen.await.unwrap().contains("X-Petard-Host-Token"));
    }

    #[tokio::test]
    async fn host_guard_reads_health_and_defaults_off() {
        let (base, _) = fake_surface(|_, _| (200, r#"{"ok":true,"host_guard":"on"}"#.into())).await;
        assert_eq!(fetch_host_guard(&base).await.unwrap(), "on");
        let (old, _) = fake_surface(|_, _| (200, r#"{"ok":true}"#.into())).await;
        assert_eq!(fetch_host_guard(&old).await.unwrap(), "off");
    }

    #[tokio::test]
    async fn unreachable_surface_is_an_error_not_a_hang() {
        let base = super::test_support::closed_surface().await;
        assert!(fetch_constraints(&base).await.is_err());
        assert!(fetch_constraints("https://surface").await.is_err());
    }

    #[tokio::test]
    async fn fetch_export_files_reads_the_vm_snapshot_without_a_token() {
        let (base, mut seen) = fake_surface(|method, path| {
            assert_eq!(method, "GET");
            assert!(path.starts_with("/review/revisions/7/export-files?"));
            assert!(path.contains("project_id=p1"));
            assert!(path.contains("worktree_hash=5f0f6552049b"));
            (
                200,
                r#"{"ok":true,"revision":7,"worktree_hash":"5f0f6552049b","files":[],"deleted":[]}"#
                    .into(),
            )
        })
        .await;
        let body = fetch_export_files(&base, "p1", 7, "5f0f6552049b")
            .await
            .unwrap();
        assert_eq!(body["revision"], 7);
        assert!(body.get("token").is_none());
        let (method, path, raw_body) = seen.recv().await.unwrap();
        assert_eq!(method, "GET");
        assert!(path.contains("/review/revisions/7/export-files"));
        assert!(raw_body.is_empty());
        let names: Vec<String> = crate::provider::host_local_tool_schemas()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
            .collect();
        assert!(!names
            .iter()
            .any(|name| name == "export-files" || name == "create_pr" || name == "github_commit"));
    }
}
