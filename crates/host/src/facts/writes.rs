// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! File-writing Facts routes: etag-checked content edits, create, delete (unlink or move
//! to `.petard/trash/`) and copy import. Facts is not a general file writer: only paths in
//! the detection matrix are written, never through a symlink, always atomically. Repo files
//! (outside `.petard/`) are reported to Human Review like any agent edit.

use super::detect::{self, Candidate};
use super::edit::{self, FieldWarning};
use super::model::{FactItem, LinkMode};
use super::{active_root, err, find_item, list_reply, refresh, store, write_overrides, Reply};
use crate::HostState;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

fn invalid(warnings: Vec<FieldWarning>) -> Reply {
    let message = warnings
        .first()
        .map(|w| w.message.clone())
        .unwrap_or_else(|| "invalid request".into());
    (
        422,
        json!({ "ok": false, "error": "validation_failed", "message": message, "warnings": warnings }),
    )
}

fn io_refused(rel: &str, e: io::Error) -> Reply {
    if e.kind() == io::ErrorKind::PermissionDenied {
        err(403, "symlink_refused", format!("{rel}: {e}"))
    } else {
        err(500, "write_failed", format!("{rel}: {e}"))
    }
}

fn is_repo_file(rel: &str) -> bool {
    !rel.starts_with(".petard/")
}

fn spec_of(rel: &str) -> Option<detect::Spec> {
    match detect::classify(rel)? {
        Candidate::Fact(s) => Some(s),
        Candidate::McpConfig(_) => None,
    }
}

/// `409 etag_mismatch` with the current item, after a forced re-scan.
async fn mismatch(state: &Arc<Mutex<HostState>>, id: &str) -> Reply {
    let current = refresh(state, true, "conflict")
        .await
        .ok()
        .and_then(|idx| find_item(&idx, id).cloned());
    let (code, mut v) = err(
        409,
        "etag_mismatch",
        "the file changed since it was loaded; reload and retry",
    );
    v["current_etag"] = json!(current.as_ref().map(|i| i.etag.clone()));
    v["current"] = json!(current);
    (code, v)
}

fn expected_etag(v: Option<&Value>) -> Result<String, Reply> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            err(
                400,
                "etag_required",
                "expected_etag (the item's etag when it was loaded) is required",
            )
        })
}

/// The editable item `id`, or why it cannot be written.
fn writable(idx: &super::FactsIndex, id: &str) -> Result<FactItem, Reply> {
    let Some(item) = find_item(idx, id).cloned() else {
        return Err(err(404, "not_found", format!("no Facts item {id}")));
    };
    if spec_of(&item.rel_path).is_none() {
        return Err(err(
            403,
            "path_not_allowed",
            format!("{} is not a Facts path", item.rel_path),
        ));
    }
    if item.read_only {
        let (code, mut v) = err(403, "read_only", format!("{} is read-only", item.rel_path));
        v["read_only_reason"] = json!(item.read_only_reason);
        return Err((code, v));
    }
    Ok(item)
}

enum Content {
    Raw(String),
    Structured(edit::Structured),
}

/// Rewrites the file behind `id` when its bytes still hash to `expected_etag`. Returns the
/// apply mode a structured edit asked for, so the reply can flag a different derivation.
pub(super) async fn put_content(
    state: &Arc<Mutex<HostState>>,
    id: &str,
    body: &Value,
) -> Result<Option<super::model::ApplyMode>, Reply> {
    let idx = refresh(state, false, "scan").await?;
    let item = writable(&idx, id)?;
    if item.link_mode == LinkMode::Detected {
        return Err(err(
            403,
            "not_linked",
            format!("link {} before editing it in Facts", item.rel_path),
        ));
    }
    let expected = expected_etag(body.get("expected_etag"))?;
    let content = match body.get("raw_text") {
        Some(Value::String(raw)) => Content::Raw(raw.clone()),
        Some(_) => return Err(err(400, "bad_request", "raw_text must be a string")),
        None => Content::Structured(edit::structured(&item, body).map_err(invalid)?),
    };
    let asked = match &content {
        Content::Structured(s) => s.apply_mode,
        Content::Raw(_) => None,
    };
    let changed = {
        let st = state.lock().await;
        let root = active_root(&st, &idx.project_id)?;
        let path = store::safe_path(&root, &item.rel_path, false)
            .map_err(|e| io_refused(&item.rel_path, e))?;
        let current = fs::read(&path).ok();
        if current.as_deref().map(detect::etag_of).as_deref() != Some(expected.as_str()) {
            drop(st);
            return Err(mismatch(state, id).await);
        }
        let bytes = current.unwrap_or_default();
        let has_bom = bytes.starts_with(UTF8_BOM);
        let Ok(text) = std::str::from_utf8(&bytes[if has_bom { 3 } else { 0 }..]) else {
            return Err(err(403, "read_only", "file is not valid UTF-8"));
        };
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let new_text = match &content {
            Content::Raw(raw) => edit::normalize_eol(raw, eol),
            Content::Structured(s) => edit::apply_edits(text, &s.edits, s.body.as_deref(), eol)
                .map_err(|m| invalid(vec![edit::warn("rule_meta", "frontmatter_invalid", m)]))?,
        };
        let mut out = if has_bom {
            UTF8_BOM.to_vec()
        } else {
            Vec::new()
        };
        out.extend_from_slice(new_text.as_bytes());
        if let Some(w) = edit::too_large(out.len()) {
            return Err(invalid(vec![w]));
        }
        if out == bytes {
            false
        } else {
            store::write_atomic(&path, &out).map_err(|e| io_refused(&item.rel_path, e))?;
            true
        }
    };
    if changed && is_repo_file(&item.rel_path) {
        crate::review_touch(state, &item.rel_path, None, Some("Facts edit")).await;
    }
    Ok(asked)
}

/// `POST /facts/items`: writes a new file (never over an existing one), links repo-native
/// files, and returns `201 { item }`.
pub(super) async fn create(state: &Arc<Mutex<HostState>>, body: &Value) -> Reply {
    if !body.is_object() {
        return err(400, "bad_request", "body must be a JSON object");
    }
    let plan = match edit::create_plan(body) {
        Ok(p) => p,
        Err(w) => return invalid(w),
    };
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let root: PathBuf = {
        let st = state.lock().await;
        let root = match active_root(&st, &idx.project_id) {
            Ok(r) => r,
            Err(reply) => return reply,
        };
        let path = match store::safe_path(&root, &plan.rel, true) {
            Ok(p) => p,
            Err(e) => return io_refused(&plan.rel, e),
        };
        if fs::symlink_metadata(&path).is_ok() {
            let (code, mut v) = err(
                409,
                "already_exists",
                format!("{} already exists", plan.rel),
            );
            v["rel_path"] = json!(plan.rel);
            return (code, v);
        }
        if let Err(e) = store::write_atomic(&path, plan.text.as_bytes()) {
            return io_refused(&plan.rel, e);
        }
        root
    };
    if is_repo_file(&plan.rel) {
        let rel = plan.rel.clone();
        if let Err(reply) = write_overrides(state, &idx.project_id, |o| o.link(&rel)).await {
            return reply;
        }
        crate::review_touch(state, &plan.rel, None, Some("Facts create")).await;
    } else if let Err(e) = store::ensure_git_exclude(&root) {
        tracing::warn!("facts: could not update .git/info/exclude: {e}");
    }
    let idx = match refresh(state, true, "create").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let item = idx
        .items
        .iter()
        .chain(idx.detected_items.iter())
        .find(|i| i.rel_path == plan.rel);
    (
        201,
        json!({
            "ok": true,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "item": item,
        }),
    )
}

/// `DELETE /facts/items/{id}?mode=unlink|delete_file&expected_etag=..`.
pub(super) async fn delete(state: &Arc<Mutex<HostState>>, id: &str, query: &str) -> Reply {
    let mode = crate::query_param(query, "mode").unwrap_or_else(|| "unlink".into());
    let idx = match refresh(state, false, "scan").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let mut trash_path = None;
    match mode.as_str() {
        "unlink" => {
            let Some(item) = find_item(&idx, id) else {
                return err(404, "not_found", format!("no Facts item {id}"));
            };
            match item.link_mode {
                LinkMode::Linked => {}
                LinkMode::Petard | LinkMode::Copied => {
                    return err(
                        400,
                        "bad_mode",
                        "Petard items live only in .petard/; delete them with mode=delete_file",
                    )
                }
                LinkMode::Detected => {
                    return err(
                        409,
                        "not_linked",
                        format!("{} is not linked", item.rel_path),
                    )
                }
            }
            let rel = item.rel_path.clone();
            let auto = spec_of(&rel).is_some_and(|s| s.auto_link);
            let edit = |o: &mut store::FactsOverrides| {
                if auto {
                    o.ignore(&rel);
                } else {
                    o.linked.retain(|p| p != &rel);
                }
            };
            if let Err(reply) = write_overrides(state, &idx.project_id, edit).await {
                return reply;
            }
        }
        "delete_file" => {
            let item = match writable(&idx, id) {
                Ok(i) => i,
                Err(reply) => return reply,
            };
            let expected = match expected_etag(
                crate::query_param(query, "expected_etag")
                    .map(Value::String)
                    .as_ref(),
            ) {
                Ok(e) => e,
                Err(reply) => return reply,
            };
            let rel = item.rel_path.clone();
            {
                let st = state.lock().await;
                let root = match active_root(&st, &idx.project_id) {
                    Ok(r) => r,
                    Err(reply) => return reply,
                };
                let path = match store::safe_path(&root, &rel, false) {
                    Ok(p) => p,
                    Err(e) => return io_refused(&rel, e),
                };
                let etag = fs::read(&path).ok().map(|b| detect::etag_of(&b));
                if etag.as_deref() != Some(expected.as_str()) {
                    drop(st);
                    return mismatch(state, id).await;
                }
                let dest_rel = format!(".petard/trash/{}/{rel}", crate::project_store::now_ms());
                let dest = match store::safe_path(&root, &dest_rel, true) {
                    Ok(p) => p,
                    Err(e) => return io_refused(&dest_rel, e),
                };
                if let Err(e) = fs::rename(&path, &dest) {
                    return io_refused(&rel, e);
                }
                if let Err(e) = store::ensure_git_exclude(&root) {
                    tracing::warn!("facts: could not update .git/info/exclude: {e}");
                }
                trash_path = Some(dest_rel);
            }
            if let Err((_, v)) =
                write_overrides(state, &idx.project_id, |o| o.forget(&rel, id)).await
            {
                tracing::warn!("facts: deleted {rel} but facts.json was not updated: {v}");
            }
            if is_repo_file(&rel) {
                crate::review_touch(state, &rel, None, Some("Facts delete")).await;
            }
        }
        _ => return err(400, "bad_mode", "mode must be unlink or delete_file"),
    }
    let idx = match refresh(state, true, "delete").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    (
        200,
        json!({
            "ok": true,
            "removed_id": id,
            "scan_epoch": idx.scan_epoch,
            "index_hash": idx.index_hash,
            "trash_path": trash_path,
        }),
    )
}

/// `POST /facts/import { mode: "copy", paths }`: copies each file to `.petard/` (rules
/// rewritten to Petard keys) and records `copies.<to> = { from, from_etag }`. Nothing is
/// written when any destination already exists.
pub(super) async fn copy_import(
    state: &Arc<Mutex<HostState>>,
    idx: &super::FactsIndex,
    paths: &[String],
) -> Reply {
    let mut plans: Vec<(String, String, String, String, Option<String>)> = Vec::new();
    for p in paths {
        let Some(item) = idx
            .items
            .iter()
            .chain(idx.detected_items.iter())
            .find(|i| &i.rel_path == p)
        else {
            return err(
                403,
                "path_not_allowed",
                format!("{p} is not a detected Facts file"),
            );
        };
        if !is_repo_file(p) {
            return err(
                400,
                "already_native",
                format!("{p} already lives in .petard/"),
            );
        }
        let Some(raw) = item.raw_text.as_deref().filter(|_| !item.read_only) else {
            let (code, mut v) = err(403, "read_only", format!("{p} cannot be read for a copy"));
            v["read_only_reason"] = json!(item.read_only_reason);
            return (code, v);
        };
        let (to, text, note) = edit::copy_plan(item, raw);
        if plans.iter().any(|x| x.1 == to) {
            return err(409, "already_exists", format!("two paths copy to {to}"));
        }
        plans.push((p.clone(), to, text, item.etag.clone(), note));
    }
    {
        let st = state.lock().await;
        let root = match active_root(&st, &idx.project_id) {
            Ok(r) => r,
            Err(reply) => return reply,
        };
        let mut targets = Vec::with_capacity(plans.len());
        for (_, to, ..) in &plans {
            let path = match store::safe_path(&root, to, true) {
                Ok(p) => p,
                Err(e) => return io_refused(to, e),
            };
            if fs::symlink_metadata(&path).is_ok() {
                let (code, mut v) = err(409, "already_exists", format!("{to} already exists"));
                v["rel_path"] = json!(to);
                return (code, v);
            }
            targets.push(path);
        }
        for (path, (_, to, text, ..)) in targets.iter().zip(&plans) {
            if let Err(e) = store::write_atomic(path, text.as_bytes()) {
                return io_refused(to, e);
            }
        }
    }
    let edit = |o: &mut store::FactsOverrides| {
        for (from, to, _, etag, _) in &plans {
            o.copies.insert(
                to.clone(),
                store::CopyRecord {
                    from: from.clone(),
                    from_etag: etag.clone(),
                    extra: Default::default(),
                },
            );
        }
    };
    if let Err(reply) = write_overrides(state, &idx.project_id, edit).await {
        return reply;
    }
    let idx = match refresh(state, true, "import").await {
        Ok(idx) => idx,
        Err(reply) => return reply,
    };
    let (code, mut v) = list_reply(state, &idx).await;
    v["copied"] = json!(plans
        .iter()
        .map(|(from, to, _, _, note)| json!({ "from": from, "to": to, "note": note }))
        .collect::<Vec<_>>());
    (code, v)
}
