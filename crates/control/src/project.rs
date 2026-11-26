// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Naive projection: dump IR + workspace snapshot into review/.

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

        let ir_path = self.review.join("ir.json");
        fs::write(&ir_path, serde_json::to_string_pretty(ir)?)
            .context("write ir.json")?;

        let snapshot_dir = self.review.join("workspace_snapshot");
        if snapshot_dir.exists() {
            fs::remove_dir_all(&snapshot_dir).ok();
        }
        fs::create_dir_all(&snapshot_dir)?;
        copy_dir_filtered(&self.workspace, &snapshot_dir)?;

        let status_md = self.review.join("STATUS.md");
        let process_line = match &ir.process {
            Some(p) => format!(
                "- process: pid={} binary=`{}` state={}",
                p.pid, p.binary, p.state
            ),
            None => "- process: (none)".to_string(),
        };
        let body = format!(
            "# petard projection\n\n\
             Naive Phase 0 dump for human review.\n\n\
             - IR version: {}\n\
             - updated_at_unix_ms: {}\n\
             {}\n\
             - breakpoints: {}\n\
             - memory_notes: {}\n\n\
             Files:\n\
             - `ir.json` — control-process IR snapshot\n\
             - `workspace_snapshot/` — copy of `/workspace`\n\
             - `DIFF.patch` — unified diff vs previous snapshot when available\n",
            ir.version,
            ir.updated_at_unix_ms,
            process_line,
            ir.breakpoints.len(),
            ir.memory_notes.len()
        );
        fs::write(&status_md, body)?;

        let diff_path = self.review.join("DIFF.patch");
        let prev = self.review.join("workspace_snapshot.prev");
        let diff_text = if prev.exists() {
            run_diff(&prev, &snapshot_dir).unwrap_or_else(|e| format!("# diff failed: {e}\n"))
        } else {
            "# first projection; no previous snapshot\n".to_string()
        };
        fs::write(&diff_path, &diff_text)?;

        // Rotate snapshot for next diff.
        if prev.exists() {
            fs::remove_dir_all(&prev).ok();
        }
        // Keep current as .prev by copying (snapshot_dir stays for humans).
        copy_dir_filtered(&snapshot_dir, &prev)?;

        Ok(json!({
            "review_dir": self.review.display().to_string(),
            "files": ["STATUS.md", "ir.json", "DIFF.patch", "workspace_snapshot/"],
            "ir_version": ir.version,
            "diff_bytes": diff_text.len(),
        }))
    }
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
        if name_str == ".git" || name_str == "target" || name_str.starts_with('.') && name_str != ".gitkeep" {
            // Keep .gitkeep; skip heavy/hidden noise except placeholders.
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
    // diff returns 1 when files differ; that is success for us.
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.is_empty() && !out.status.success() && out.status.code() != Some(1) {
        text = String::from_utf8_lossy(&out.stderr).into_owned();
    }
    if text.is_empty() {
        text = "# no differences\n".into();
    }
    Ok(text)
}
