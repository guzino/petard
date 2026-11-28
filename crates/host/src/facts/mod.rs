// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts: the project's agent guidelines, rules, commands and skills, auto-detected from
//! repo conventions (`AGENTS.md`, `CLAUDE.md`, `.cursor/`, Copilot, ...) and `.petard/`.
//!
//! Routes: `GET /facts`, `GET /facts/items/{id}`, `POST /facts/rescan`, `GET
//! /facts/compiled`, `POST /facts/import` and override-only `PUT /facts/items/{id}`.
//! Re-indexing compares a stat fingerprint (no file watcher: inotify is unreliable on Docker
//! Desktop bind mounts); any change bumps the host-wide `scan_epoch` and queues `POST
//! /events/facts_changed` for control's `/ws`. Turns get the compiled section at start,
//! `facts_read`, scoped attachments and a change nudge through the `turn_*` helpers.

pub mod compile;
pub mod detect;
pub mod frontmatter;
pub mod glob;
pub mod index;
pub mod model;
pub mod store;

pub use compile::TurnFacts;

use crate::{ensure_publisher, query_param, workspace_fs, HostState, Publish};
use index::{ProjectRef, ScanOutcome};
use model::{FactItem, FactsIndex};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use store::{FactsOverrides, Patch};
use tokio::sync::Mutex;

/// Background re-check interval while a project is open and no turn is running.
pub const TICK: Duration = Duration::from_secs(5);
/// Numeric precedence overrides outside this range are rejected.
pub const PRECEDENCE_LIMIT: i64 = 10_000;
const MAX_IMPORT_PATHS: usize = 400;
/// `PUT` fields that edit file content; those land with etag-checked editing (H4).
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
    match (method, path) {
        ("GET", "/facts") => {
            let since = query_param(query, "since_epoch").and_then(|s| s.parse::<u64>().ok());
            match refresh(state, false, "scan").await {
                Ok(idx) if since == Some(idx.scan_epoch) => (
                    200,
                    json!({ "ok": true, "unchanged": true, "scan_epoch": idx.scan_epoch }),
                ),
                Ok(idx) => list_reply(&idx),
                Err(reply) => reply,
            }
        }
        ("POST", "/facts/rescan") => match refresh(state, true, "rescan").await {
            Ok(idx) => list_reply(&idx),
            Err(reply) => reply,
        },
        ("GET", "/facts/compiled") => compiled_reply(state, query).await,
        ("POST", "/facts/import") => import(state, body).await,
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
        (_, "/facts" | "/facts/rescan" | "/facts/compiled" | "/facts/import") => {
            err(405, "method_not_allowed", format!("{method} {path}"))
        }
        (_, p) if p.starts_with(ITEMS) => {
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

fn list_reply(idx: &FactsIndex) -> Reply {
    let mut v = serde_json::to_value(index::list_view(idx)).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("unchanged".into(), json!(false));
    }
    (200, v)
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

/// `POST /facts/import { mode, paths }` with `mode` = `link` | `ignore` | `unignore`, or
/// `{ mode: "trust_repo", trusted? }`. Only paths the index knows are accepted.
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
    if !matches!(mode, "link" | "ignore" | "unignore") {
        return match mode {
            "copy" => err(
                400,
                "unsupported_mode",
                "copy import lands with Facts editing; use link to index the file in place",
            ),
            _ => err(
                400,
                "bad_mode",
                "mode must be link, ignore, unignore or trust_repo",
            ),
        };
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
        Ok(idx) => list_reply(&idx),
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

/// Override-only `PUT /facts/items/{id}`: `enabled`, `precedence` (`null` clears either)
/// and `ignored`. No etag: the repo file is not touched.
async fn put_item(state: &Arc<Mutex<HostState>>, id: &str, body: &Value) -> Reply {
    if !body.is_object() {
        return err(400, "bad_request", "body must be a JSON object");
    }
    if let Some(k) = CONTENT_FIELDS.iter().find(|k| body.get(**k).is_some()) {
        return err(
            400,
            "content_edit_unsupported",
            format!(
                "`{k}` edits file content; only enabled, precedence and ignored are accepted here"
            ),
        );
    }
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
    if enabled == Patch::Keep && precedence == Patch::Keep && ignored.is_none() {
        return err(
            400,
            "bad_request",
            "expected at least one of enabled, precedence or ignored",
        );
    }
    let idx = match refresh(state, false, "scan").await {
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
    let idx = match refresh(state, true, "override").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    match find_item(&idx, id) {
        Some(item) => (
            200,
            json!({
                "ok": true,
                "scan_epoch": idx.scan_epoch,
                "index_hash": idx.index_hash,
                "item": item,
            }),
        ),
        None => err(404, "not_found", format!("no Facts item {id}")),
    }
}

/// Load, edit and atomically save `.petard/facts.json` under the state lock (one writer at a
/// time), then make sure `.petard/` stays out of `git status` (D3).
async fn write_overrides(
    state: &Arc<Mutex<HostState>>,
    project_id: &str,
    edit: impl FnOnce(&mut FactsOverrides),
) -> Result<(), Reply> {
    let st = state.lock().await;
    let root = workspace_fs::require_project_root(st.project.as_ref())
        .map_err(|e| err(409, "no_project", e.to_string()))?;
    if st.project.as_ref().map(|p| p.id.as_str()) != Some(project_id) {
        return Err(err(
            409,
            "project_changed",
            "active project changed during the request",
        ));
    }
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
    st.facts = FactsCache {
        project_id: index.project_id.clone(),
        fingerprint,
        index: Some(Arc::clone(&index)),
    };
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
    match refresh(state, false, "turn_start").await {
        Ok(idx) => {
            let section = compile::compile(&idx.items, idx.budget.cap_chars as usize).section;
            (TurnFacts::new(Some(idx)), section)
        }
        Err(_) => (TurnFacts::default(), String::new()),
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
