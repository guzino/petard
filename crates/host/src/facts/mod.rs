// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts: the project's agent guidelines, rules, commands and skills, auto-detected from
//! repo conventions (`AGENTS.md`, `CLAUDE.md`, `.cursor/`, Copilot, ...) and `.petard/`.
//!
//! Routes: `GET /facts`, `POST /facts/rescan`, `GET /facts/compiled`, `POST /facts/import`
//! (`link` | `ignore` | `unignore` | `copy` | `trust_repo`), `GET|PUT|DELETE
//! /facts/items/{id}`, `POST /facts/items`, `GET /facts/tools` and `PATCH
//! /facts/tools/{name}`. Re-indexing compares a stat fingerprint (no file watcher: inotify
//! is unreliable on Docker Desktop bind mounts); any change bumps the host-wide
//! `scan_epoch` and queues `POST /events/facts_changed` for control's `/ws`. Turns get the
//! compiled section at start, `facts_read`, scoped attachments, a change nudge and the
//! detached-tool filter through the `turn_*` / `*_tool*` helpers.

pub mod agents;
pub mod commands;
pub mod compile;
pub mod detect;
pub mod edit;
pub mod frontmatter;
pub mod glob;
pub mod index;
pub mod model;
pub mod store;
pub mod tools;
mod writes;

pub use compile::TurnFacts;

use crate::{ensure_publisher, query_param, workspace_fs, HostState, Publish};
use index::{ProjectRef, ScanOutcome};
use model::{FactItem, FactsIndex};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use store::{FactsOverrides, Patch};
use tokio::sync::Mutex;

/// Background re-check interval while a project is open and no turn is running.
pub const TICK: Duration = Duration::from_secs(5);
/// Numeric precedence overrides outside this range are rejected.
pub const PRECEDENCE_LIMIT: i64 = 10_000;
const MAX_IMPORT_PATHS: usize = 400;
const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// `PUT` fields that edit file content (etag-checked, see `writes.rs`).
const CONTENT_FIELDS: [&str; 6] = [
    "raw_text",
    "body",
    "title",
    "rule_meta",
    "command_meta",
    "description",
];

/// Host-wide and monotonic across project switches, so a client can always drop a
/// response older than one it already applied.
static SCAN_EPOCH: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default)]
pub struct FactsCache {
    project_id: String,
    fingerprint: u64,
    index: Option<Arc<FactsIndex>>,
    /// Control's last `tools/list`; independent of the project.
    pub(crate) mcp: Option<tools::McpSnapshot>,
}

type Reply = (u16, Value);

fn err(status: u16, code: &str, message: impl Into<String>) -> Reply {
    (
        status,
        json!({ "ok": false, "error": code, "message": message.into() }),
    )
}

pub fn is_route(path: &str) -> bool {
    path == "/facts" || path.starts_with("/facts/")
}

/// Serves every `/facts*` route (control proxies `/api/facts*` here verbatim).
pub async fn handle(
    state: &Arc<Mutex<HostState>>,
    method: &str,
    path: &str,
    query: &str,
    body: &Value,
) -> Reply {
    const ITEMS: &str = "/facts/items/";
    const TOOLS: &str = "/facts/tools/";
    const SERVERS: &str = "/facts/mcp/servers/";
    match (method, path) {
        ("GET", "/facts") => {
            let since = query_param(query, "since_epoch").and_then(|s| s.parse::<u64>().ok());
            match refresh(state, false, "scan").await {
                Ok(idx) if since == Some(idx.scan_epoch) => (
                    200,
                    json!({ "ok": true, "unchanged": true, "scan_epoch": idx.scan_epoch }),
                ),
                Ok(idx) => list_reply(state, &idx).await,
                Err(reply) => reply,
            }
        }
        ("POST", "/facts/rescan") => match refresh(state, true, "rescan").await {
            Ok(idx) => list_reply(state, &idx).await,
            Err(reply) => reply,
        },
        ("GET", "/facts/compiled") => compiled_reply(state, query).await,
        ("POST", "/facts/import") => import(state, body).await,
        ("POST", "/facts/items") => writes::create(state, body).await,
        ("GET", "/facts/tools") => tools_get(state).await,
        ("GET", "/facts/mcp/servers") => match refresh(state, false, "scan").await {
            Ok(idx) => (200, servers_view(state, &idx).await),
            Err(reply) => reply,
        },
        ("POST", p) if p.starts_with(SERVERS) => {
            server_post(state, &p[SERVERS.len()..], body).await
        }
        ("PATCH", p) if p.starts_with(TOOLS) => tools_patch(state, &p[TOOLS.len()..], body).await,
        ("DELETE", p) if p.starts_with(ITEMS) => match item_id(&p[ITEMS.len()..]) {
            Some(id) => writes::delete(state, &id, query).await,
            None => bad_id(),
        },
        ("GET", p) if p.starts_with(ITEMS) => {
            let Some(id) = item_id(&p[ITEMS.len()..]) else {
                return bad_id();
            };
            let idx = match refresh(state, false, "scan").await {
                Ok(idx) => idx,
                Err(reply) => return reply,
            };
            match find_item(&idx, &id) {
                Some(item) => (
                    200,
                    json!({ "ok": true, "scan_epoch": idx.scan_epoch, "item": item }),
                ),
                None => err(404, "not_found", format!("no Facts item {id}")),
            }
        }
        ("PUT", p) if p.starts_with(ITEMS) => match item_id(&p[ITEMS.len()..]) {
            Some(id) => put_item(state, &id, body).await,
            None => bad_id(),
        },
        (
            _,
            "/facts" | "/facts/rescan" | "/facts/compiled" | "/facts/import" | "/facts/items"
            | "/facts/tools" | "/facts/mcp/servers",
        ) => err(405, "method_not_allowed", format!("{method} {path}")),
        (_, p) if p.starts_with(ITEMS) || p.starts_with(TOOLS) || p.starts_with(SERVERS) => {
            err(405, "method_not_allowed", format!("{method} {path}"))
        }
        _ => err(404, "not_found", format!("{method} {path}")),
    }
}

fn item_id(enc: &str) -> Option<String> {
    percent_decode(enc).filter(|s| !s.is_empty())
}

fn bad_id() -> Reply {
    err(400, "bad_id", "item id must be percent-encoded UTF-8")
}

fn find_item<'a>(idx: &'a FactsIndex, id: &str) -> Option<&'a FactItem> {
    idx.items
        .iter()
        .chain(idx.detected_items.iter())
        .find(|i| i.id == id)
}

/// The index plus the tool catalog from the cached control tool list (no network).
async fn list_reply(state: &Arc<Mutex<HostState>>, idx: &FactsIndex) -> Reply {
    let (tools, _) = tools_now(state, idx).await;
    let mut v = serde_json::to_value(index::list_view(idx)).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("unchanged".into(), json!(false));
        let agents = agents::catalog(&tools, crate::multiagent::multiagent_enabled());
        obj.insert("agents".into(), json!(agents));
        obj.insert("tools".into(), json!(tools));
    }
    (200, v)
}

async fn tools_now(
    state: &Arc<Mutex<HostState>>,
    idx: &FactsIndex,
) -> (Vec<tools::ToolEntry>, Value) {
    let (snap, started) = {
        let st = state.lock().await;
        (st.facts.mcp.clone(), started_view(&st))
    };
    let cat = tools::catalog_with(
        snap.as_ref(),
        &idx.detached_tools,
        &idx.mcp_servers,
        &started,
    );
    let control = match &snap {
        None => json!({ "health": "offline", "error": "control MCP not reached yet" }),
        Some(s) => json!({
            "health": if s.error.is_some() { "offline" } else { "ready" },
            "error": s.error,
            "age_ms": s.at.elapsed().as_millis() as u64,
        }),
    };
    (cat, control)
}

fn started_view(st: &HostState) -> Vec<tools::Started> {
    st.mcp_ext
        .servers
        .iter()
        .map(|(name, s)| tools::Started {
            server: name.clone(),
            tools: s.tools.clone(),
            error: s.error.clone(),
        })
        .collect()
}

/// The external MCP servers (#165): every configured one (secrets redacted, env names only)
/// with whether a person started it, then every running one whose config entry is gone or
/// renamed, so a running server can always be seen and stopped.
async fn servers_view(state: &Arc<Mutex<HostState>>, idx: &FactsIndex) -> Value {
    let st = state.lock().await;
    let mut servers: Vec<Value> = idx
        .mcp_servers
        .iter()
        .map(|s| {
            let run = st
                .mcp_ext
                .servers
                .get(&s.name)
                .filter(|r| r.spec.rel_path == s.rel_path);
            let mut v = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
            run_fields(&mut v, run);
            v["in_config"] = json!(true);
            v["config_changed"] = json!(run.is_some_and(|r| r.spec.fingerprint() != s.fingerprint));
            v["startable"] = json!(!s.fingerprint.is_empty());
            v
        })
        .collect();
    for (name, r) in &st.mcp_ext.servers {
        let listed = idx
            .mcp_servers
            .iter()
            .any(|s| &s.name == name && s.rel_path == r.spec.rel_path);
        if listed {
            continue;
        }
        let mut v = json!({
            "id": format!("mcp:running:{name}"),
            "name": name,
            "rel_path": r.spec.rel_path,
            "transport": "stdio",
            "command": r.spec.command,
            "args": index::redact_args(&r.spec.args),
            "env_keys": r.spec.env.keys().collect::<Vec<_>>(),
            "fingerprint": r.spec.fingerprint(),
            "in_config": false,
            "config_changed": true,
            "startable": false,
        });
        run_fields(&mut v, Some(r));
        servers.push(v);
    }
    json!({ "ok": true, "servers": servers })
}

fn run_fields(v: &mut Value, run: Option<&crate::mcp_ext::Server>) {
    let tools: Vec<&str> = run
        .map(|r| {
            r.tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    v["started"] = json!(run.is_some());
    v["health"] = json!(match run {
        None => "not_started",
        Some(r) if r.error.is_some() => "error",
        Some(_) => "running",
    });
    v["error"] = json!(run.and_then(|r| r.error.clone()));
    v["tools"] = json!(tools);
}

/// `POST /facts/mcp/servers/{name} { enabled, fingerprint, rel_path? }`: a person starts or
/// stops a project's MCP server (#165). HTTP only, never an agent tool.
///
/// Stopping works on the running server whatever its config says now. Starting needs the
/// `fingerprint` the person was shown: if the config changed since (409 `config_changed`),
/// nothing runs until they look again. The process runs what was approved, and nothing
/// restarts on its own.
async fn server_post(state: &Arc<Mutex<HostState>>, enc: &str, body: &Value) -> Reply {
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return err(400, "bad_request", "enabled must be a boolean");
    };
    let Some(name) = item_id(enc) else {
        return bad_id();
    };
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    if !enabled {
        // Dropping the server kills its process at once, even mid-call.
        let stopped = state.lock().await.mcp_ext.servers.remove(&name).is_some();
        let known = stopped || idx.mcp_servers.iter().any(|s| s.name == name);
        if !known {
            return err(404, "unknown_server", format!("no MCP server {name}"));
        }
        return (200, servers_view(state, &idx).await);
    }
    let want_path = body.get("rel_path").and_then(Value::as_str);
    let Some(entry) = idx
        .mcp_servers
        .iter()
        .find(|s| s.name == name && want_path.is_none_or(|p| p == s.rel_path))
    else {
        return err(
            404,
            "unknown_server",
            format!("no MCP server {name} in the project's configs"),
        );
    };
    if state.lock().await.mcp_ext.servers.contains_key(&name) {
        return (200, servers_view(state, &idx).await);
    }
    let Some(seen) = body.get("fingerprint").and_then(Value::as_str) else {
        return err(
            400,
            "bad_request",
            "fingerprint is required: start the server you were shown",
        );
    };
    let root = std::path::PathBuf::from(&idx.project_root);
    let spec = match crate::mcp_ext::load_spec(&root, &entry.rel_path, &name) {
        Ok(s) => s,
        Err(e) => return err(400, "not_startable", e),
    };
    if spec.fingerprint() != seen {
        let (code, mut v) = err(
            409,
            "config_changed",
            format!(
                "{} changed since it was shown; review it again",
                entry.rel_path
            ),
        );
        v["servers"] = servers_view(state, &idx).await["servers"].clone();
        return (code, v);
    }
    let server = match crate::mcp_ext::start(spec, &root).await {
        Ok(s) => s,
        Err(e) => return err(502, "start_failed", e),
    };
    {
        let mut st = state.lock().await;
        let same_project = st.project.as_ref().is_some_and(|p| p.id == idx.project_id);
        if !same_project {
            return err(
                409,
                "project_changed",
                "the project changed while the server started",
            );
        }
        st.mcp_ext.project_id = Some(idx.project_id.clone());
        st.mcp_ext.servers.insert(name, server);
    }
    (200, servers_view(state, &idx).await)
}

/// Records control's tool list from a turn handshake.
pub async fn remember_mcp_tools(state: &Arc<Mutex<HostState>>, tools: &Value) {
    state.lock().await.facts.mcp = Some(tools::McpSnapshot {
        at: Instant::now(),
        tools: tools.clone(),
        error: None,
    });
}

/// Re-lists control's tools when the cached list is missing or older than `MCP_TTL`.
pub(crate) async fn ensure_mcp(state: &Arc<Mutex<HostState>>) {
    let (control, stale) = {
        let st = state.lock().await;
        let stale = st
            .facts
            .mcp
            .as_ref()
            .is_none_or(|s| s.at.elapsed() > tools::MCP_TTL);
        (st.control.clone(), stale)
    };
    if !stale {
        return;
    }
    let res =
        tokio::time::timeout(MCP_LIST_TIMEOUT, crate::turn::list_control_tools(&control)).await;
    let mut st = state.lock().await;
    let old = st.facts.mcp.take().map(|s| s.tools).unwrap_or(Value::Null);
    let (tools, error) = match res {
        Ok(Ok(v)) => (v, None),
        Ok(Err(e)) => (old, Some(format!("{e:#}"))),
        Err(_) => (old, Some("tools/list timed out".to_string())),
    };
    st.facts.mcp = Some(tools::McpSnapshot {
        at: Instant::now(),
        tools,
        error,
    });
}

/// `GET /facts/tools`: the catalog with a fresh (<= 30 s) control tool list.
async fn tools_get(state: &Arc<Mutex<HostState>>) -> Reply {
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    ensure_mcp(state).await;
    let (tools, control) = tools_now(state, &idx).await;
    (
        200,
        json!({
            "ok": true,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "tools": tools,
            "detached_tools": idx.detached_tools,
            "control": control,
        }),
    )
}

/// `PATCH /facts/tools/{name or tool:<provider>:<name>} { attached }`.
async fn tools_patch(state: &Arc<Mutex<HostState>>, enc: &str, body: &Value) -> Reply {
    let Some(attached) = body.get("attached").and_then(Value::as_bool) else {
        return err(400, "bad_request", "attached must be a boolean");
    };
    let Some(raw) = item_id(enc) else {
        return bad_id();
    };
    let name = match raw.strip_prefix("tool:") {
        Some(rest) => rest
            .split_once(':')
            .map(|(_, n)| n)
            .unwrap_or(rest)
            .to_string(),
        None => raw.clone(),
    };
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let mut cat = tools_now(state, &idx).await.0;
    if !cat.iter().any(|t| t.name == name) {
        ensure_mcp(state).await;
        cat = tools_now(state, &idx).await.0;
    }
    let Some(tool) = cat.into_iter().find(|t| t.name == name) else {
        return err(404, "unknown_tool", format!("no tool named {name}"));
    };
    if tools::is_locked(&name) {
        let (code, mut v) = err(409, "locked", format!("{name} cannot be detached"));
        v["lock_reason"] = json!(tools::LOCK_REASON);
        v["tool"] = json!(tool);
        return (code, v);
    }
    if !tool.toggleable {
        let (code, mut v) = err(409, "not_toggleable", format!("{name} cannot be attached"));
        v["lock_reason"] = json!(tool.lock_reason);
        v["tool"] = json!(tool);
        return (code, v);
    }
    if let Err(reply) = write_overrides(state, &idx.project_id, |o| {
        o.set_tool_attached(&name, attached)
    })
    .await
    {
        return reply;
    }
    let idx = match refresh(state, true, "tools").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let tool = tools_now(state, &idx)
        .await
        .0
        .into_iter()
        .find(|t| t.name == name);
    (
        200,
        json!({
            "ok": true,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "tool": tool,
            "detached_tools": idx.detached_tools,
        }),
    )
}

/// Whether the active project's Facts detach `name` (cached index; no re-scan).
pub fn is_tool_detached(st: &HostState, name: &str) -> bool {
    let active = st.project.as_ref().map(|p| p.id.as_str());
    st.facts
        .index
        .as_ref()
        .filter(|i| Some(i.project_id.as_str()) == active)
        .is_some_and(|i| i.detached_tools.iter().any(|d| d == name))
}

/// `GET /facts/compiled?paths=a,b`: the exact section a turn would get, plus what would
/// attach for `paths`. Also the golden-test seam.
async fn compiled_reply(state: &Arc<Mutex<HostState>>, query: &str) -> Reply {
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let paths: Vec<String> = query_param(query, "paths")
        .unwrap_or_default()
        .split(',')
        .filter_map(compile::normalize_rel)
        .collect();
    let c = compile::compile(&idx.items, idx.budget.cap_chars as usize);
    let mut turn = TurnFacts::new(Some(Arc::clone(&idx)));
    let attachment_text = turn.attach(&paths);
    let attached: Vec<&str> = turn.attached_ids().collect();
    let attached_for_paths: Vec<Value> = compile::scoped_matches(&idx.items, &paths)
        .into_iter()
        .map(|(i, matched)| {
            json!({
                "id": i.id,
                "rel_path": i.rel_path,
                "matched_path": matched,
                "attached": attached.contains(&i.id.as_str()),
            })
        })
        .collect();
    let chars = c.section.chars().count();
    (
        200,
        json!({
            "ok": true,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "title": compile::SECTION_TITLE,
            "system_section": c.section,
            "chars": chars,
            "token_estimate": chars.div_ceil(4),
            "budget_chars": c.budget_chars,
            "item_cap_chars": compile::ITEM_MAX_CHARS,
            "always_chars": c.always_chars,
            "included_ids": c.included,
            "demoted_ids": c.demoted.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            "demoted": c.demoted,
            "on_request_ids": c.on_request,
            "paths": paths,
            "attached_for_paths": attached_for_paths,
            "attachment_text": attachment_text,
        }),
    )
}

/// `POST /facts/import { mode, paths }` with `mode` = `link` | `ignore` | `unignore` |
/// `copy`, or `{ mode: "trust_repo", trusted? }`. Only paths the index knows are accepted.
async fn import(state: &Arc<Mutex<HostState>>, body: &Value) -> Reply {
    let mode = body.get("mode").and_then(Value::as_str).unwrap_or("");
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    if mode == "trust_repo" {
        let trusted = match body.get("trusted") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return err(400, "bad_request", "trusted must be a boolean"),
        };
        if let Err(reply) =
            write_overrides(state, &idx.project_id, |o| o.trust_repo = Some(trusted)).await
        {
            return reply;
        }
        return reindex_reply(state, "trust").await;
    }
    if !matches!(mode, "link" | "ignore" | "unignore" | "copy") {
        return err(
            400,
            "bad_mode",
            "mode must be link, copy, ignore, unignore or trust_repo",
        );
    }
    let Some(list) = body.get("paths").and_then(Value::as_array) else {
        return err(400, "bad_request", "paths must be an array of repo paths");
    };
    if list.is_empty() || list.len() > MAX_IMPORT_PATHS {
        return err(
            400,
            "bad_request",
            format!("paths must list 1..={MAX_IMPORT_PATHS} entries"),
        );
    }
    let mut paths = Vec::with_capacity(list.len());
    for v in list {
        let Some(p) = v.as_str() else {
            return err(400, "bad_request", "paths must be strings");
        };
        let known = idx
            .items
            .iter()
            .chain(idx.detected_items.iter())
            .any(|i| i.rel_path == p);
        if !known {
            let (code, mut v) = err(
                403,
                "path_not_allowed",
                format!("{p} is not a detected Facts file"),
            );
            v["path"] = json!(p);
            return (code, v);
        }
        paths.push(p.to_string());
    }
    if mode == "copy" {
        return writes::copy_import(state, &idx, &paths).await;
    }
    let edit = |o: &mut FactsOverrides| {
        for p in &paths {
            match mode {
                "link" => o.link(p),
                "ignore" => o.ignore(p),
                _ => o.unignore(p),
            }
        }
    };
    if let Err(reply) = write_overrides(state, &idx.project_id, edit).await {
        return reply;
    }
    reindex_reply(state, "import").await
}

async fn reindex_reply(state: &Arc<Mutex<HostState>>, reason: &str) -> Reply {
    match refresh(state, true, reason).await {
        Ok(idx) => list_reply(state, &idx).await,
        Err(reply) => reply,
    }
}

fn patch_field<T>(
    body: &Value,
    key: &str,
    parse: impl Fn(&Value) -> Option<T>,
) -> Result<Patch<T>, Reply> {
    match body.get(key) {
        None => Ok(Patch::Keep),
        Some(Value::Null) => Ok(Patch::Clear),
        Some(v) => parse(v)
            .map(Patch::Set)
            .ok_or_else(|| err(400, "bad_request", format!("invalid {key}"))),
    }
}

/// `PUT /facts/items/{id}`. Content (`raw_text`, or structured `body` / `title` /
/// `description` / `rule_meta` / `command_meta`) needs `expected_etag` and rewrites the
/// file; `enabled`, `precedence` (`null` clears either) and `ignored` are overrides in
/// `facts.json` and need no etag. Both may come in one request.
async fn put_item(state: &Arc<Mutex<HostState>>, id: &str, body: &Value) -> Reply {
    if !body.is_object() {
        return err(400, "bad_request", "body must be a JSON object");
    }
    let content = CONTENT_FIELDS.iter().any(|k| body.get(*k).is_some());
    let enabled = match patch_field(body, "enabled", Value::as_bool) {
        Ok(p) => p,
        Err(reply) => return reply,
    };
    let precedence = match patch_field(body, "precedence", |v| {
        v.as_i64()
            .filter(|n| n.abs() <= PRECEDENCE_LIMIT)
            .map(|n| n as i32)
    }) {
        Ok(p) => p,
        Err(reply) => return reply,
    };
    let ignored = match body.get("ignored") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return err(400, "bad_request", "ignored must be a boolean"),
    };
    let overrides = enabled != Patch::Keep || precedence != Patch::Keep || ignored.is_some();
    if !content && !overrides {
        return err(
            400,
            "bad_request",
            "expected content (raw_text, body, ...) or enabled, precedence or ignored",
        );
    }
    let mut asked_mode = None;
    if content {
        asked_mode = match writes::put_content(state, id, body).await {
            Ok(m) => m,
            Err(reply) => return reply,
        };
    }
    if overrides {
        let idx = match refresh(state, content, "scan").await {
            Ok(idx) => idx,
            Err(reply) => return reply,
        };
        let Some(rel) = find_item(&idx, id).map(|i| i.rel_path.clone()) else {
            return err(404, "not_found", format!("no Facts item {id}"));
        };
        let edit = |o: &mut FactsOverrides| {
            o.patch_item(id, enabled, precedence);
            if let Some(ig) = ignored {
                o.set_ignored(&rel, ig);
            }
        };
        if let Err(reply) = write_overrides(state, &idx.project_id, edit).await {
            return reply;
        }
    }
    let reason = if content { "edit" } else { "override" };
    let idx = match refresh(state, true, reason).await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let Some(item) = find_item(&idx, id) else {
        return err(404, "not_found", format!("no Facts item {id}"));
    };
    let mut warnings = Vec::new();
    if let Some(mode) = asked_mode.filter(|m| *m != item.apply_mode) {
        warnings.push(edit::warn(
            "rule_meta.apply_mode",
            "apply_mode_derived",
            format!(
                "asked for {mode:?} but the file now reads as {:?}",
                item.apply_mode
            ),
        ));
    }
    (
        200,
        json!({
            "ok": true,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "item": item,
            "warnings": warnings,
        }),
    )
}

/// The active project's root, or an error when the project changed under the request.
fn active_root(st: &HostState, project_id: &str) -> Result<PathBuf, Reply> {
    let root = workspace_fs::require_project_root(st.project.as_ref())
        .map_err(|e| err(409, "no_project", e.to_string()))?;
    if st.project.as_ref().map(|p| p.id.as_str()) != Some(project_id) {
        return Err(err(
            409,
            "project_changed",
            "active project changed during the request",
        ));
    }
    Ok(root)
}

/// Load, edit and atomically save `.petard/facts.json` under the state lock (one writer at a
/// time), then make sure `.petard/` stays out of `git status` (D3).
async fn write_overrides(
    state: &Arc<Mutex<HostState>>,
    project_id: &str,
    edit: impl FnOnce(&mut FactsOverrides),
) -> Result<(), Reply> {
    let st = state.lock().await;
    let root = active_root(&st, project_id)?;
    let (mut overrides, _, diag) = store::load(&root);
    if let Some(d) = diag {
        return Err(err(
            409,
            "facts_json_invalid",
            format!("{}; fix or remove it before changing Facts", d.message),
        ));
    }
    edit(&mut overrides);
    store::save(&root, &overrides).map_err(|e| {
        let status = if e.kind() == std::io::ErrorKind::PermissionDenied {
            403
        } else {
            500
        };
        err(status, "write_failed", format!(".petard/facts.json: {e}"))
    })?;
    if let Err(e) = store::ensure_git_exclude(&root) {
        tracing::warn!("facts: could not update .git/info/exclude: {e}");
    }
    Ok(())
}

/// Re-checks the active project and returns the current index. Parsing runs off the async
/// threads and only when the fingerprint moved (or `force`).
pub async fn refresh(
    state: &Arc<Mutex<HostState>>,
    force: bool,
    reason: &str,
) -> Result<Arc<FactsIndex>, Reply> {
    let (project, prev) = {
        let st = state.lock().await;
        let root = workspace_fs::require_project_root(st.project.as_ref())
            .map_err(|e| err(409, "no_project", e.to_string()))?;
        let Some(p) = st.project.as_ref() else {
            return Err(err(409, "no_project", "no active project"));
        };
        let prev = (st.facts.project_id == p.id && st.facts.index.is_some())
            .then_some(st.facts.fingerprint);
        (
            ProjectRef {
                id: p.id.clone(),
                kind: p.kind.clone(),
                root,
            },
            prev,
        )
    };
    let pid = project.id.clone();
    let outcome = tokio::task::spawn_blocking(move || index::scan(&project, prev, force))
        .await
        .map_err(|e| err(500, "scan_failed", e.to_string()))?;
    let mut st = state.lock().await;
    if st.project.as_ref().map(|p| p.id.as_str()) != Some(pid.as_str()) {
        return Err(err(
            409,
            "project_changed",
            "active project changed during the scan",
        ));
    }
    Ok(apply(&mut st, outcome, reason))
}

fn apply(st: &mut HostState, outcome: ScanOutcome, reason: &str) -> Arc<FactsIndex> {
    let (fingerprint, mut index) = match outcome {
        ScanOutcome::Unchanged => return st.facts.index.clone().unwrap_or_default(),
        ScanOutcome::Built { fingerprint, index } => (fingerprint, index),
    };
    if let Some(old) = st
        .facts
        .index
        .as_ref()
        .filter(|o| o.project_id == index.project_id)
    {
        index.scan_epoch = old.scan_epoch;
        index.scanned_at_unix = old.scanned_at_unix;
        if **old == *index {
            st.facts.fingerprint = fingerprint;
            return Arc::clone(old);
        }
    }
    index.scan_epoch = SCAN_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    index.scanned_at_unix = crate::project_store::now_ms() / 1000;
    let index = Arc::new(*index);
    st.facts.project_id = index.project_id.clone();
    st.facts.fingerprint = fingerprint;
    st.facts.index = Some(Arc::clone(&index));
    publish_facts_changed(st, &index, reason);
    index
}

/// Queues `POST /events/facts_changed` so control broadcasts `{type:"facts_changed"}`.
fn publish_facts_changed(st: &mut HostState, idx: &FactsIndex, reason: &str) {
    let body = json!({
        "project_id": idx.project_id,
        "scan_epoch": idx.scan_epoch,
        "index_hash": idx.index_hash,
        "reason": reason,
    });
    ensure_publisher(st);
    if let Some(tx) = &st.publisher {
        let _ = tx.send(Publish {
            path: "/events/facts_changed",
            body,
            ack: None,
        });
    }
}

/// Turn start: re-checks Facts and returns the per-turn tracker plus the compiled system
/// prompt section (empty without a project or without applicable items).
pub async fn turn_start(state: &Arc<Mutex<HostState>>) -> (TurnFacts, String) {
    let (turn, compiled) = turn_start_compiled(state).await;
    (turn, compiled.section)
}

/// `turn_start` with the whole compile result: the section and its per-entry sizes.
pub async fn turn_start_compiled(state: &Arc<Mutex<HostState>>) -> (TurnFacts, compile::Compiled) {
    match refresh(state, false, "turn_start").await {
        Ok(idx) => {
            let compiled = compile::compile(&idx.items, idx.budget.cap_chars as usize);
            (TurnFacts::new(Some(idx)), compiled)
        }
        Err(_) => (TurnFacts::default(), compile::Compiled::default()),
    }
}

/// Before each model round: picks up edits made during the turn (on disk, in Facts, or by
/// the agent itself) and returns the `[Facts - Guidelines changed]` nudge when needed.
pub async fn turn_checkpoint(
    state: &Arc<Mutex<HostState>>,
    turn: &mut TurnFacts,
) -> Option<String> {
    let idx = refresh(state, false, "disk_change").await.ok()?;
    turn.observe(idx)
}

/// `POST /chat` command expansion. `command: { id, args? }` must name an enabled command
/// (else 404 `unknown_command`); without it, a leading `/token args` that matches one is
/// expanded and anything else is sent verbatim (`Ok(None)`).
pub async fn resolve_command(
    state: &Arc<Mutex<HostState>>,
    message: Option<&str>,
    command: Option<&Value>,
) -> Result<Option<commands::Expansion>, Reply> {
    let leading = message.and_then(commands::parse_leading);
    if let Some(c) = command {
        let Some(id) = c
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(err(
                400,
                "bad_request",
                "command.id must be a Facts command id",
            ));
        };
        let args = match c.get("args") {
            None | Some(Value::Null) => leading.map(|(_, a)| a).unwrap_or("").to_string(),
            Some(Value::String(s)) => s.trim().to_string(),
            Some(_) => return Err(err(400, "bad_request", "command.args must be a string")),
        };
        let idx = refresh(state, false, "command").await?;
        let Some((item, inv)) = commands::find_by_id(&idx, id) else {
            let (code, mut v) = err(
                404,
                "unknown_command",
                format!("{id} is not a linked, enabled Facts command"),
            );
            v["id"] = json!(id);
            return Err((code, v));
        };
        return Ok(Some(commands::expand(item, &inv, &args)));
    }
    let Some((token, args)) = leading else {
        return Ok(None);
    };
    let Ok(idx) = refresh(state, false, "command").await else {
        return Ok(None);
    };
    Ok(commands::find_by_invocation(&idx, token)
        .map(|(item, inv)| commands::expand(item, &inv, args)))
}

/// Host-local `facts_read { id }`.
pub async fn read_tool(state: &Arc<Mutex<HostState>>, args: &Value) -> anyhow::Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("id required"))?;
    let idx = refresh(state, false, "facts_read")
        .await
        .map_err(|(_, v)| {
            anyhow::anyhow!(
                "{}",
                v.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Facts unavailable")
            )
        })?;
    Ok(compile::read(&idx, id))
}

/// Picks up edits made outside Petard (the user's IDE on the bind mount) every `TICK`.
pub fn spawn_ticker(state: Arc<Mutex<HostState>>) {
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(TICK);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            iv.tick().await;
            let idle = {
                let st = state.lock().await;
                st.project.is_some() && !st.is_turn_busy()
            };
            if idle {
                let _ = refresh(&state, false, "disk_change").await;
            }
        }
    });
}

/// Strict `%XX` decoding for path segments (`+` stays `+`).
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests;
