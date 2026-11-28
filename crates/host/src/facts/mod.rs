// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts: the project's agent guidelines, rules, commands and skills, auto-detected from
//! repo conventions (`AGENTS.md`, `CLAUDE.md`, `.cursor/`, Copilot, ...) and `.petard/`.
//!
//! H1 serves a read-only index (`GET /facts`, `GET /facts/items/{id}`, `POST
//! /facts/rescan`). Re-indexing compares a stat fingerprint (no file watcher: inotify is
//! unreliable on Docker Desktop bind mounts); any change bumps the host-wide `scan_epoch`
//! and queues `POST /events/facts_changed` for control's `/ws`.

pub mod detect;
pub mod frontmatter;
pub mod index;
pub mod model;
pub mod store;

use crate::{ensure_publisher, query_param, workspace_fs, HostState, Publish};
use index::{ProjectRef, ScanOutcome};
use model::FactsIndex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Background re-check interval while a project is open and no turn is running.
pub const TICK: Duration = Duration::from_secs(5);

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
pub async fn handle(state: &Arc<Mutex<HostState>>, method: &str, path: &str, query: &str) -> Reply {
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
        ("GET", p) if p.starts_with("/facts/items/") => {
            let enc = &p["/facts/items/".len()..];
            let Some(id) = percent_decode(enc).filter(|s| !s.is_empty()) else {
                return err(400, "bad_id", "item id must be percent-encoded UTF-8");
            };
            let idx = match refresh(state, false, "scan").await {
                Ok(idx) => idx,
                Err(reply) => return reply,
            };
            match idx
                .items
                .iter()
                .chain(idx.detected_items.iter())
                .find(|i| i.id == id)
            {
                Some(item) => (
                    200,
                    json!({ "ok": true, "scan_epoch": idx.scan_epoch, "item": item }),
                ),
                None => err(404, "not_found", format!("no Facts item {id}")),
            }
        }
        (_, "/facts") | (_, "/facts/rescan") => {
            err(405, "method_not_allowed", format!("{method} {path}"))
        }
        (_, p) if p.starts_with("/facts/items/") => {
            err(405, "method_not_allowed", format!("{method} {path}"))
        }
        _ => err(404, "not_found", format!("{method} {path}")),
    }
}

fn list_reply(idx: &FactsIndex) -> Reply {
    let mut v = serde_json::to_value(index::list_view(idx)).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("unchanged".into(), json!(false));
    }
    (200, v)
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
