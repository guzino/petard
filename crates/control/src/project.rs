// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 1 projection: stable IR JSON + IR-focused diffs for human review.

use crate::ir::IrGraph;
use anyhow::{Context, Result};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Projector {
    workspace: PathBuf,
    review: PathBuf,
}

impl Projector {
    pub fn new(workspace: impl Into<PathBuf>, review: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            review: review.into(),
        }
    }

    pub fn project(&self, ir: &IrGraph) -> Result<serde_json::Value> {
        fs::create_dir_all(&self.review).context("create review dir")?;

        let ir_json = ir.canonical_json().context("serialize IR")?;
        let ir_path = self.review.join("ir.json");
        let prev_ir_path = self.review.join("ir.prev.json");

        // IR-only diff first (stable key order -> small, readable patches).
        let ir_diff = if prev_ir_path.exists() {
            let prev = fs::read_to_string(&prev_ir_path).unwrap_or_default();
            unified_text_diff("ir.prev.json", &prev, "ir.json", &ir_json)
        } else {
            "# first IR projection; no previous ir.json\n".to_string()
        };
        fs::write(self.review.join("DIFF.ir.patch"), &ir_diff)?;

        fs::write(&ir_path, &ir_json).context("write ir.json")?;

        // Rotate previous IR after successful write.
        fs::write(&prev_ir_path, &ir_json).ok();

        write_status(ir, &self.review)?;
        write_provenance(ir, &self.review)?;

        // Workspace snapshot remains available but is secondary to IR diffs.
        let snapshot_dir = self.review.join("workspace_snapshot");
        if snapshot_dir.exists() {
            fs::remove_dir_all(&snapshot_dir).ok();
        }
        fs::create_dir_all(&snapshot_dir)?;
        copy_dir_filtered(&self.workspace, &snapshot_dir)?;

        let prev = self.review.join("workspace_snapshot.prev");
        let ws_diff = if prev.exists() {
            run_diff(&prev, &snapshot_dir).unwrap_or_else(|e| format!("# diff failed: {e}\n"))
        } else {
            "# first workspace snapshot; no previous copy\n".to_string()
        };
        fs::write(self.review.join("DIFF.workspace.patch"), &ws_diff)?;
        // Keep DIFF.patch as the IR-focused default for humans/tools.
        fs::write(self.review.join("DIFF.patch"), &ir_diff)?;

        if prev.exists() {
            fs::remove_dir_all(&prev).ok();
        }
        copy_dir_filtered(&snapshot_dir, &prev)?;

        Ok(json!({
            "review_dir": self.review.display().to_string(),
            "files": [
                "STATUS.md",
                "PROVENANCE.md",
                "ir.json",
                "DIFF.patch",
                "DIFF.ir.patch",
                "DIFF.workspace.patch",
                "workspace_snapshot/"
            ],
            "ir_version": ir.version,
            "ir_nodes": ir.nodes.len(),
            "ir_edges": ir.edges.len(),
            "diff_bytes": ir_diff.len(),
            "workspace_diff_bytes": ws_diff.len(),
        }))
    }
}

fn write_status(ir: &IrGraph, review: &Path) -> Result<()> {
    let counts = ir.counts_by_kind();
    let mut count_lines = String::new();
    for (kind, n) in &counts {
        count_lines.push_str(&format!("- {kind}: {n}\n"));
    }
    if count_lines.is_empty() {
        count_lines.push_str("- (empty graph)\n");
    }
    let process = ir
        .nodes
        .values()
        .find(|n| matches!(n.kind, crate::ir::NodeKind::Process))
        .map(|n| {
            format!(
                "- process: `{}` label={} state={}",
                n.id,
                n.label,
                n.props
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
            )
        })
        .unwrap_or_else(|| "- process: (none)".into());

    let body = format!(
        "# petard projection (Phase 1)\n\n\
         Structured IR graph for human review. Prefer `DIFF.patch` (IR) over workspace file noise.\n\n\
         - IR version: {}\n\
         - phase: {}\n\
         - updated_at_unix_ms: {}\n\
         - active_process_id: {}\n\
         - nodes: {}\n\
         - edges: {}\n\
         {}\n\n\
         Runtime graph + Module in Phase 1; Function/Type/Variable/BasicBlock ingestion is deferred.\n\
         MemoryRegion nodes in IR are capped (see process props ir_map_limit); full maps stay on the maps tool.\n\n\
         ## Nodes by kind\n\n\
         {}\n\
         ## Files\n\n\
         - `ir.json` - canonical semantic graph (stable IDs, sorted keys)\n\
         - `DIFF.patch` / `DIFF.ir.patch` - unified diff of IR vs previous projection\n\
         - `DIFF.workspace.patch` - workspace file diff (secondary)\n\
         - `PROVENANCE.md` - authorship summary\n\
         - `workspace_snapshot/` - copy of `/workspace`\n",
        ir.version,
        ir.phase,
        ir.updated_at_unix_ms,
        ir.active_process_id.as_deref().unwrap_or("(none)"),
        ir.nodes.len(),
        ir.edges.len(),
        process,
        count_lines,
    );
    fs::write(review.join("STATUS.md"), body)?;
    Ok(())
}

fn write_provenance(ir: &IrGraph, review: &Path) -> Result<()> {
    let mut by_author: BTreeMapCount = BTreeMapCount::default();
    for n in ir.nodes.values() {
        by_author.bump(&n.provenance.author);
    }
    for e in ir.edges.values() {
        by_author.bump(&e.provenance.author);
    }
    let mut lines = String::from("# provenance\n\nGraph-level and per-node authorship for Phase 1 review.\n\n");
    lines.push_str(&format!(
        "- graph.author: {}\n- graph.tool: {}\n- graph.source: {}\n\n## Counts by author\n\n",
        ir.graph_provenance.author, ir.graph_provenance.tool, ir.graph_provenance.source
    ));
    for (author, n) in by_author.0 {
        lines.push_str(&format!("- {author}: {n}\n"));
    }
    lines.push_str("\n## Node provenance (id -> author/source)\n\n");
    for n in ir.nodes.values() {
        lines.push_str(&format!(
            "- `{}` — author={} source={}\n",
            n.id, n.provenance.author, n.provenance.source
        ));
    }
    fs::write(review.join("PROVENANCE.md"), lines)?;
    Ok(())
}

#[derive(Default)]
struct BTreeMapCount(std::collections::BTreeMap<String, usize>);

impl BTreeMapCount {
    fn bump(&mut self, key: &str) {
        *self.0.entry(key.to_string()).or_insert(0) += 1;
    }
}

fn unified_text_diff(old_name: &str, old: &str, new_name: &str, new: &str) -> String {
    if old == new {
        return "# no IR differences\n".into();
    }
    // Prefer system diff on temp files for a real unified patch.
    let tmp = std::env::temp_dir().join(format!("petard-ir-diff-{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp);
    let a = tmp.join(old_name);
    let b = tmp.join(new_name);
    let _ = fs::write(&a, old);
    let _ = fs::write(&b, new);
    let out = run_diff(&a, &b).unwrap_or_else(|_| {
        format!(
            "--- {old_name}\n+++ {new_name}\n@@\n# fallback: texts differ ({} vs {} bytes)\n",
            old.len(),
            new.len()
        )
    });
    let _ = fs::remove_dir_all(&tmp);
    out
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    if !src.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(src).context("read workspace")? {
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
            fs::copy(&from, &to).with_context(|| format!("copy {}", from.display()))?;
        }
    }
    Ok(())
}

fn run_diff(a: &Path, b: &Path) -> Result<String> {
    let out = Command::new("diff")
        .args(["-ruN", &a.display().to_string(), &b.display().to_string()])
        .output()
        .context("spawn diff")?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.is_empty() && !out.status.success() && out.status.code() != Some(1) {
        text = String::from_utf8_lossy(&out.stderr).into_owned();
    }
    if text.is_empty() {
        text = "# no differences\n".into();
    }
    Ok(text)
}
