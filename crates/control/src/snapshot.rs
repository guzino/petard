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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Latest review revision when the snapshot was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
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
        revision: Option<u32>,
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
            revision,
        };
        fs::write(dir.join("meta.json"), serde_json::to_string_pretty(&meta)?)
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
        let ir_json = ir
            .canonical_json()
            .context("serialize IR after snapshot node")?;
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

    /// Snapshots with readable metadata, oldest first.
    pub fn list_meta(&self) -> Result<Vec<SnapshotMeta>> {
        let mut metas = Vec::new();
        if !self.root.exists() {
            return Ok(metas);
        }
        for entry in fs::read_dir(&self.root)
            .context("read snapshots")?
            .flatten()
        {
            let Ok(raw) = fs::read_to_string(entry.path().join("meta.json")) else {
                continue;
            };
            if let Ok(meta) = serde_json::from_str::<SnapshotMeta>(&raw) {
                metas.push(meta);
            }
        }
        metas.sort_by(|a, b| (a.created_at_unix_ms, &a.id).cmp(&(b.created_at_unix_ms, &b.id)));
        Ok(metas)
    }

    pub fn exists(&self, id: &str) -> bool {
        sanitize_id(id.trim()).is_ok_and(|id| self.root.join(id).join("ir.json").is_file())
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
                node.props
                    .insert("state".into(), json!("snapshot_restored"));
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

    /// The agent's MCP `restore_snapshot`: [`Self::restore`], then every human-authored
    /// constraint in the graph before the restore is put back as it was (added later,
    /// retired later, or unchanged), with its `ConstrainedBy` edges whose ends still exist,
    /// and a human constraint the snapshot holds that is gone from the graph stays gone.
    /// A rollback by the agent never drops or revives a person's constraint (#778).
    pub fn restore_keeping_human_constraints(&self, ir: &mut IrGraph, id: &str) -> Result<Value> {
        // A person's constraints, and every memory guard whoever set it: a guard binds the
        // agent, so its own rollback cannot drop one (#845).
        let kept_constraint = |n: &crate::ir::Node| {
            matches!(n.kind, NodeKind::Contract | NodeKind::IntentNote)
                && (n.provenance.author == "human" || n.props.contains_key("memory"))
        };
        let human: Vec<_> = ir
            .nodes
            .values()
            .filter(|n| kept_constraint(n))
            .cloned()
            .collect();
        let agent_guards = human
            .iter()
            .filter(|n| n.provenance.author != "human")
            .count();
        let edges: Vec<_> = ir
            .edges
            .values()
            .filter(|e| human.iter().any(|n| n.id == e.to || n.id == e.from))
            .cloned()
            .collect();
        // The evidence of guard violations stays too, with the process nodes it names.
        let violations: Vec<_> = ir
            .edges
            .values()
            .filter(|e| e.kind == crate::ir::EdgeKind::Violates)
            .cloned()
            .collect();
        let violated: Vec<_> = ir
            .nodes
            .values()
            .filter(|n| violations.iter().any(|e| e.to == n.id))
            .cloned()
            .collect();
        // So does the sandbox audit's evidence (#492): Petard's own record of the syscalls
        // the sandbox denied, with the edges to it and the processes they come from. A
        // rollback by the agent must not be a way to erase it.
        let denials: Vec<_> = ir
            .nodes
            .values()
            .filter(|n| is_sandbox_denials(n))
            .cloned()
            .collect();
        let denial_edges: Vec<_> = ir
            .edges
            .values()
            .filter(|e| denials.iter().any(|n| n.id == e.to || n.id == e.from))
            .cloned()
            .collect();
        let denial_ends: Vec<_> = ir
            .nodes
            .values()
            .filter(|n| denial_edges.iter().any(|e| e.from == n.id || e.to == n.id))
            .filter(|n| !is_sandbox_denials(n))
            .cloned()
            .collect();
        let mut out = self.restore(ir, id)?;
        let kept = human.len();
        // A human constraint the snapshot holds but the graph no longer does (the person
        // rolled it back since) stays gone: the agent's rollback leaves the person's set as
        // it is, neither dropping nor reviving one.
        let stale: Vec<_> = ir
            .nodes
            .values()
            .filter(|n| kept_constraint(n) && !human.iter().any(|h| h.id == n.id))
            .map(|n| n.id.clone())
            .collect();
        for gone in &stale {
            ir.nodes.remove(gone);
        }
        ir.edges
            .retain(|_, e| !stale.contains(&e.from) && !stale.contains(&e.to));
        for node in human {
            ir.nodes.insert(node.id.clone(), node);
        }
        for node in violated {
            ir.nodes.entry(node.id.clone()).or_insert(node);
        }
        let denials_kept = denials.len();
        // The live record is the latest: it replaces the snapshot's older copy.
        for node in denials {
            ir.nodes.insert(node.id.clone(), node);
        }
        for node in denial_ends {
            ir.nodes.entry(node.id.clone()).or_insert(node);
        }
        let violations_kept = violations.len();
        for edge in edges.into_iter().chain(violations).chain(denial_edges) {
            if ir.nodes.contains_key(&edge.from) && ir.nodes.contains_key(&edge.to) {
                ir.edges.insert(edge.id.clone(), edge);
            }
        }
        ir.touch();
        out["human_constraints_kept"] = json!(kept - agent_guards);
        out["agent_guards_kept"] = json!(agent_guards);
        out["guard_violations_kept"] = json!(violations_kept);
        out["sandbox_denials_kept"] = json!(denials_kept);
        Ok(out)
    }

    /// Mirror the snapshot's copy of `target_root` back onto disk. Paths skipped at
    /// capture time (dotfiles, `.git`, `target`) are left alone on both sides.
    pub fn restore_workspace(&self, id: &str, target_root: &Path) -> Result<Value> {
        let id = sanitize_id(id.trim())?;
        let dir = self.root.join(&id);
        if !dir.join("ir.json").exists() {
            bail!("snapshot not found: {id}");
        }
        let rel = target_root
            .strip_prefix(&self.workspace)
            .context("project root is outside the workspace")?;
        let src = dir.join("workspace").join(rel);
        if !src.is_dir() {
            bail!("snapshot {id} has no copy of {}", target_root.display());
        }
        let mut stats = MirrorStats::default();
        mirror_dir(&src, target_root, &mut stats)?;
        Ok(json!({
            "id": id,
            "root": target_root.display().to_string(),
            "files_written": stats.written,
            "paths_removed": stats.removed,
        }))
    }
}

/// The sandbox audit's evidence node (#492): a `Trace` Petard wrote (`system`,
/// `sandbox_audit`) under the audit's reserved key: `sys:sandbox_denials` (#866), or the
/// key it had before the system namespace, still read.
fn is_sandbox_denials(n: &crate::ir::Node) -> bool {
    let key = n.id.strip_prefix("trace:").unwrap_or("");
    n.kind == NodeKind::Trace
        && n.provenance.author == "system"
        && n.provenance.source == "sandbox_audit"
        && (key.starts_with(crate::ir::SANDBOX_DENIALS_KEY_PREFIX)
            || key.starts_with(crate::ir::LEGACY_SANDBOX_DENIALS_KEY_PREFIX))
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

fn skipped(name: &str) -> bool {
    name == ".git" || name == "target" || (name.starts_with('.') && name != ".gitkeep")
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    if !src.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if skipped(&name.to_string_lossy()) {
            continue;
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

#[derive(Default)]
struct MirrorStats {
    written: usize,
    removed: usize,
}

fn mirror_dir(src: &Path, dst: &Path, stats: &mut MirrorStats) -> Result<()> {
    if dst.is_file() || dst.is_symlink() {
        fs::remove_file(dst)?;
        stats.removed += 1;
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(dst)? {
        let entry = entry?;
        let name = entry.file_name();
        if skipped(&name.to_string_lossy()) || src.join(&name).exists() {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        stats.removed += 1;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            mirror_dir(&from, &to, stats)?;
            continue;
        }
        if to.is_dir() && !to.is_symlink() {
            fs::remove_dir_all(&to)?;
            stats.removed += 1;
        }
        if fs::read(&to).ok() != Some(fs::read(&from)?) {
            fs::copy(&from, &to)?;
            stats.written += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-snap-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The agent's `restore_snapshot` rolls the IR back but not a person's constraints: one
    /// added after the snapshot stays, one retired after it stays retired, and the agent's
    /// own later constraint goes with the rollback (#778).
    #[test]
    fn agent_restore_keeps_every_human_constraint() {
        use crate::ir::ConstraintSource;
        let base = scratch("human-constraints");
        let workspace = base.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let store = SnapshotStore::new(base.join("review"), &workspace);
        let mut ir = IrGraph::default();
        let apply = |ir: &mut IrGraph, key: &str, source| {
            ir.apply_constraint(key, "contract", "text", None, None, source, Some("p1"))
                .unwrap()
                .0
        };
        let retired_later = apply(&mut ir, "old", ConstraintSource::Human);
        store.create(&mut ir, Some("s1"), "before", None).unwrap();

        let added_later = apply(&mut ir, "new", ConstraintSource::Human);
        let agent_later = apply(&mut ir, "mine", ConstraintSource::Agent);
        ir.retire_constraint(&retired_later).unwrap();

        // The plain restore (what the human HTTP restore and this tool used to do) drops
        // the person's later constraint and revives the one they retired.
        let mut plain = ir.clone();
        store.restore(&mut plain, "s1").unwrap();
        assert!(!plain.nodes.contains_key(&added_later));
        assert_eq!(plain.nodes[&retired_later].props["active"], true);

        let out = store
            .restore_keeping_human_constraints(&mut ir, "s1")
            .unwrap();
        assert_eq!(out["human_constraints_kept"], 2);
        assert_eq!(ir.nodes[&added_later].provenance.author, "human");
        assert_eq!(ir.nodes[&added_later].props["active"], true);
        assert_eq!(ir.nodes[&retired_later].props["active"], false);
        assert!(!ir.nodes.contains_key(&agent_later));

        // The person rolls back to a point before "new" existed (their own restore drops
        // it); a later agent restore to a snapshot that still holds "new" does not revive it.
        store.create(&mut ir, Some("s2"), "with new", None).unwrap();
        store.restore(&mut ir, "s1").unwrap();
        assert!(!ir.nodes.contains_key(&added_later));
        store
            .restore_keeping_human_constraints(&mut ir, "s2")
            .unwrap();
        assert!(!ir.nodes.contains_key(&added_later), "revived by the agent");
        assert!(ir
            .edges
            .values()
            .all(|e| e.to != added_later && e.from != added_later));
    }

    #[test]
    fn restore_workspace_mirrors_project_files() {
        let base = scratch("mirror");
        let workspace = base.join("workspace");
        let project = workspace.join("p1");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("src/a.c"), "int a;\n").unwrap();
        fs::write(project.join("keep.txt"), "keep\n").unwrap();
        fs::write(project.join(".env"), "SECRET=1\n").unwrap();

        let store = SnapshotStore::new(base.join("review"), &workspace);
        let mut ir = IrGraph::default();
        store
            .create(&mut ir, Some("s1"), "before edits", Some(2))
            .unwrap();
        let metas = store.list_meta().unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].revision, Some(2));
        assert!(store.exists("s1"));
        assert!(!store.exists("s2"));
        assert!(!store.exists("../s1"));

        fs::write(project.join("src/a.c"), "int a = 1;\n").unwrap();
        fs::write(project.join("src/new.c"), "int b;\n").unwrap();
        fs::remove_file(project.join("keep.txt")).unwrap();
        fs::create_dir_all(project.join("junk")).unwrap();
        fs::write(project.join("junk/x"), "x").unwrap();
        fs::write(project.join(".env"), "SECRET=2\n").unwrap();

        let out = store.restore_workspace("s1", &project).unwrap();
        assert_eq!(
            fs::read_to_string(project.join("src/a.c")).unwrap(),
            "int a;\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("keep.txt")).unwrap(),
            "keep\n"
        );
        assert!(!project.join("src/new.c").exists());
        assert!(!project.join("junk").exists());
        assert_eq!(
            fs::read_to_string(project.join(".env")).unwrap(),
            "SECRET=2\n"
        );
        assert_eq!(out["files_written"], 2);
        assert_eq!(out["paths_removed"], 2);

        assert!(store.restore_workspace("missing", &project).is_err());
        assert!(store.restore_workspace("s1", &base).is_err());
    }

    #[test]
    fn meta_without_revision_still_parses() {
        let raw = r#"{"id":"old","created_at_unix_ms":1,"note":"","ir_version":1,"ir_phase":2,
            "active_process_id":null,"node_count":0,"edge_count":0,"restores_live_process":false}"#;
        let meta: SnapshotMeta = serde_json::from_str(raw).unwrap();
        assert_eq!(meta.revision, None);
        assert!(!serde_json::to_value(&meta)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("revision"));
    }
}

#[cfg(test)]
mod system_trace_tests {
    use super::*;

    /// #866: the audit's trace is told by namespace and author; its key from before the
    /// namespace is still read, and an agent trace under either key never counts.
    #[test]
    fn sandbox_denials_are_told_by_namespace_and_author() {
        let mut g = IrGraph::new();
        let new = g.record_sandbox_denials("sys:sandbox_denials:pid1:1", "1 denied", json!({}));
        let old = g.record_sandbox_denials("sandbox_denials:pid1:0", "1 denied", json!({}));
        let forged = g.upsert_node(
            NodeKind::Trace,
            "sys:sandbox_denials:pid1:2",
            "trace:sys:sandbox_denials:pid1:2".to_string(),
            BTreeMap::new(),
            Provenance::agent("record_trace"),
        );
        assert!(is_sandbox_denials(&g.nodes[&new]));
        assert!(is_sandbox_denials(&g.nodes[&old]));
        assert!(!is_sandbox_denials(&g.nodes[&forged]));
    }
}
