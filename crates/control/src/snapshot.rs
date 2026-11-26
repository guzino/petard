// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Sandbox state snapshots: IR + workspace under review/snapshots/.

use crate::ir::{EdgeKind, IrGraph, NodeKind, Provenance};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub created_at_unix_ms: u64,
    pub note: String,
    pub ir_version: u32,
    pub ir_phase: u32,
    pub active_process_id: Option<String>,
    pub node_count: usize,
    pub edge_count: usize,
    /// Live debuggee is never restored from a snapshot in Phase 2.
    pub restores_live_process: bool,
}

pub struct SnapshotStore {
    root: PathBuf,
    workspace: PathBuf,
}

impl SnapshotStore {
    pub fn new(review: impl Into<PathBuf>, workspace: impl Into<PathBuf>) -> Self {
        Self {
            root: review.into().join("snapshots"),
            workspace: workspace.into(),
        }
    }

    pub fn create(
        &self,
        ir: &mut IrGraph,
        id: Option<&str>,
        note: &str,
    ) -> Result<Value> {
        fs::create_dir_all(&self.root).context("create snapshots dir")?;
        let id = match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => sanitize_id(s)?,
            None => format!("snap-{}", now_ms()),
        };
        let dir = self.root.join(&id);
        if dir.exists() {
            bail!("snapshot already exists: {id}");
        }
        fs::create_dir_all(&dir).context("create snapshot dir")?;

        let ir_json = ir.canonical_json().context("serialize IR")?;
        fs::write(dir.join("ir.json"), &ir_json).context("write snapshot ir.json")?;

        let ws_dir = dir.join("workspace");
        fs::create_dir_all(&ws_dir)?;
        copy_dir_filtered(&self.workspace, &ws_dir)?;

        let meta = SnapshotMeta {
            id: id.clone(),
            created_at_unix_ms: now_ms(),
            note: note.to_string(),
            ir_version: ir.version,
            ir_phase: ir.phase,
            active_process_id: ir.active_process_id.clone(),
            node_count: ir.nodes.len(),
            edge_count: ir.edges.len(),
            restores_live_process: false,
        };
        fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta)?,
        )
        .context("write meta.json")?;

        // Record Snapshot evidence node in the live IR.
        let mut props = BTreeMap::new();
        props.insert("snapshot_id".into(), json!(id));
        props.insert("path".into(), json!(dir.display().to_string()));
        props.insert("note".into(), json!(note));
        props.insert("restores_live_process".into(), json!(false));
        let node_id = ir.upsert_node(
            NodeKind::Snapshot,
            &id,
            format!("snapshot:{id}"),
            props,
            Provenance::system("snapshot_sandbox"),
        );
        if let Some(pid) = ir.active_process_id.clone() {
            ir.upsert_edge(
                EdgeKind::EvidencedBy,
                &pid,
                &node_id,
                BTreeMap::new(),
                Provenance::system("snapshot_sandbox"),
            );
        }

        // Refresh ir.json after recording the Snapshot node.
        let ir_json = ir.canonical_json().context("serialize IR after snapshot node")?;
        fs::write(dir.join("ir.json"), ir_json)?;

        Ok(json!({
            "id": id,
            "path": dir.display().to_string(),
            "meta": meta,
            "snapshot_node_id": node_id,
        }))
    }

    pub fn list(&self) -> Result<Value> {
        let mut items = Vec::new();
        if self.root.exists() {
            let mut entries: Vec<_> = fs::read_dir(&self.root)
                .context("read snapshots")?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let meta_path = entry.path().join("meta.json");
                if meta_path.exists() {
                    let raw = fs::read_to_string(&meta_path)?;
                    if let Ok(meta) = serde_json::from_str::<SnapshotMeta>(&raw) {
                        items.push(json!(meta));
                        continue;
                    }
                }
                items.push(json!({
                    "id": entry.file_name().to_string_lossy(),
                    "path": entry.path().display().to_string(),
                }));
            }
        }
        Ok(json!({
            "snapshots_dir": self.root.display().to_string(),
            "count": items.len(),
            "snapshots": items,
        }))
    }

    /// Replace session IR with the snapshot graph. Does not revive a debuggee.
    pub fn restore(&self, ir: &mut IrGraph, id: &str) -> Result<Value> {
        let id = sanitize_id(id.trim())?;
        let dir = self.root.join(&id);
        if !dir.join("ir.json").exists() {
            bail!("snapshot not found: {id}");
        }
        let raw = fs::read_to_string(dir.join("ir.json")).context("read snapshot ir")?;
        let restored: IrGraph = serde_json::from_str(&raw).context("parse snapshot ir")?;
        let meta = fs::read_to_string(dir.join("meta.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<SnapshotMeta>(&s).ok());

        *ir = restored;
        // Snapshot IR may have recorded a live process; restore never reattaches.
        ir.active_process_id = None;
        for node in ir.nodes.values_mut() {
            if matches!(node.kind, NodeKind::Process) {
                node.props.insert("live".into(), json!(false));
                node.props.insert("state".into(), json!("snapshot_restored"));
                node.provenance.touch();
            }
        }
        ir.phase = 4;
        ir.touch();

        let mut props = BTreeMap::new();
        props.insert("restored_from".into(), json!(id));
        props.insert("restores_live_process".into(), json!(false));
        let node_id = ir.upsert_node(
            NodeKind::Snapshot,
            &format!("restore-{id}"),
            format!("restored:{id}"),
            props,
            Provenance::system("restore_snapshot"),
        );

        Ok(json!({
            "id": id,
            "path": dir.display().to_string(),
            "meta": meta,
            "ir_version": ir.version,
            "nodes": ir.nodes.len(),
            "edges": ir.edges.len(),
            "active_process_id": Value::Null,
            "restores_live_process": false,
            "restore_node_id": node_id,
            "note": "IR and metadata restored; call launch/attach for a live debuggee",
        }))
    }
}

fn sanitize_id(id: &str) -> Result<String> {
    if id.is_empty() || id.len() > 64 {
        bail!("snapshot id must be 1..=64 chars");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("snapshot id must be ascii alphanumeric, '-' or '_'");
    }
    Ok(id.to_string())
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    if !src.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git"
            || name_str == "target"
            || (name_str.starts_with('.') && name_str != ".gitkeep")
        {
            if name_str != ".gitkeep" {
                continue;
            }
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            fs::create_dir_all(&to)?;
            copy_dir_filtered(&from, &to)?;
        } else if from.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
