// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 2 projection: IR diffs, evidence, and review dashboard HTML.

use crate::ir::{IrGraph, NodeKind};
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

        let ir_diff = if prev_ir_path.exists() {
            let prev = fs::read_to_string(&prev_ir_path).unwrap_or_default();
            unified_text_diff("ir.prev.json", &prev, "ir.json", &ir_json)
        } else {
            "# first IR projection; no previous ir.json\n".to_string()
        };
        fs::write(self.review.join("DIFF.ir.patch"), &ir_diff)?;
        fs::write(&ir_path, &ir_json).context("write ir.json")?;
        fs::write(&prev_ir_path, &ir_json).ok();

        write_status(ir, &self.review)?;
        write_provenance(ir, &self.review)?;
        write_evidence(ir, &self.review)?;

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
        fs::write(self.review.join("DIFF.patch"), &ir_diff)?;

        if prev.exists() {
            fs::remove_dir_all(&prev).ok();
        }
        copy_dir_filtered(&snapshot_dir, &prev)?;

        let evidence_md = fs::read_to_string(self.review.join("EVIDENCE.md")).unwrap_or_default();
        write_dashboard(ir, &self.review, &ir_diff, &evidence_md)?;

        Ok(json!({
            "review_dir": self.review.display().to_string(),
            "files": [
                "dashboard.html",
                "STATUS.md",
                "PROVENANCE.md",
                "EVIDENCE.md",
                "ir.json",
                "DIFF.patch",
                "DIFF.ir.patch",
                "DIFF.workspace.patch",
                "workspace_snapshot/",
                "snapshots/"
            ],
            "ir_version": ir.version,
            "ir_phase": ir.phase,
            "ir_nodes": ir.nodes.len(),
            "ir_edges": ir.edges.len(),
            "constraints": ir.constraint_nodes().len(),
            "diff_bytes": ir_diff.len(),
            "workspace_diff_bytes": ws_diff.len(),
            "dashboard": "dashboard.html",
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
        .active_process_id
        .as_ref()
        .and_then(|id| ir.nodes.get(id))
        .map(|n| {
            format!(
                "- active process: `{}` label={} state={}",
                n.id,
                n.label,
                n.props
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
            )
        })
        .unwrap_or_else(|| "- active process: (none)".into());

    let body = format!(
        "# petard projection (Phase 4)\n\n\
         Review surface: open `dashboard.html` for diffs + evidence side-by-side.\n\n\
         - IR version: {}\n\
         - phase: {}\n\
         - sandbox_backend: {}\n\
         - updated_at_unix_ms: {}\n\
         - active_process_id: {}\n\
         - nodes: {}\n\
         - edges: {}\n\
         - constraints: {}\n\
         {}\n\n\
         ## Nodes by kind\n\n\
         {}\n\
         ## Files\n\n\
         - `dashboard.html` - human review UI (diffs | evidence)\n\
         - `ir.json` - canonical semantic graph\n\
         - `DIFF.patch` / `DIFF.ir.patch` - IR unified diff\n\
         - `DIFF.workspace.patch` - workspace file diff (secondary)\n\
         - `EVIDENCE.md` - constraints, snapshots, patches, breakpoints\n\
         - `PROVENANCE.md` - authorship summary\n\
         - `snapshots/` - sandbox IR+workspace snapshots\n\
         - `workspace_snapshot/` - copy of `/workspace`\n",
        ir.version,
        ir.phase,
        if ir.sandbox_backend.is_empty() {
            "(unset)"
        } else {
            ir.sandbox_backend.as_str()
        },
        ir.updated_at_unix_ms,
        ir.active_process_id.as_deref().unwrap_or("(none)"),
        ir.nodes.len(),
        ir.edges.len(),
        ir.constraint_nodes().len(),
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
    let mut lines = String::from("# provenance\n\nGraph-level and per-node authorship for Phase 2 review.\n\n");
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

fn write_evidence(ir: &IrGraph, review: &Path) -> Result<()> {
    let mut lines = String::from(
        "# evidence\n\nConstraints, snapshots, and runtime evidence for the review dashboard.\n\n",
    );

    lines.push_str("## Constraints\n\n");
    let constraints = ir.constraint_nodes();
    if constraints.is_empty() {
        lines.push_str("_None yet. Use MCP `apply_constraint`._\n\n");
    } else {
        for n in &constraints {
            let kind = match n.kind {
                NodeKind::Contract => "contract",
                NodeKind::IntentNote => "intent",
                _ => "constraint",
            };
            let text = n
                .props
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target = n
                .props
                .get("target")
                .and_then(|v| v.as_str())
                .unwrap_or("(graph)");
            let expr = n
                .props
                .get("expression")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines.push_str(&format!(
                "- **{kind}** `{id}` target=`{target}`\n  - text: {text}\n",
                kind = kind,
                id = n.id,
                target = target,
                text = text
            ));
            if !expr.is_empty() {
                lines.push_str(&format!("  - expression: `{expr}`\n"));
            }
        }
        lines.push('\n');
    }

    lines.push_str("## Snapshots\n\n");
    let snaps: Vec<_> = ir
        .nodes
        .values()
        .filter(|n| matches!(n.kind, NodeKind::Snapshot))
        .collect();
    if snaps.is_empty() {
        lines.push_str("_None yet. Use MCP `snapshot_sandbox`._\n\n");
    } else {
        for n in snaps {
            let sid = n
                .props
                .get("snapshot_id")
                .or_else(|| n.props.get("restored_from"))
                .and_then(|v| v.as_str())
                .unwrap_or(&n.id);
            let note = n
                .props
                .get("note")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines.push_str(&format!("- `{id}` snapshot_id={sid} {note}\n", id = n.id));
        }
        lines.push('\n');
    }

    lines.push_str("## Runtime evidence\n\n");
    for n in ir.evidence_nodes() {
        if matches!(
            n.kind,
            NodeKind::Contract | NodeKind::IntentNote | NodeKind::Snapshot
        ) {
            continue;
        }
        let kind = serde_json::to_value(n.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "evidence".into());
        lines.push_str(&format!("- `{kind}` `{}` — {}\n", n.id, n.label));
    }

    fs::write(review.join("EVIDENCE.md"), lines)?;
    Ok(())
}

fn write_dashboard(ir: &IrGraph, review: &Path, ir_diff: &str, evidence_md: &str) -> Result<()> {
    let title = format!(
        "petard review — IR v{} phase {}",
        ir.version, ir.phase
    );
    let active = ir
        .active_process_id
        .as_deref()
        .unwrap_or("(none)");
    let constraints = ir.constraint_nodes().len();
    let evidence_count = ir.evidence_nodes().len();

    let html = format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_esc}</title>
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=IBM+Plex+Mono:wght@400;500&family=IBM+Plex+Sans:wght@400;500;600&display=swap" rel="stylesheet">
<style>
:root {{
  --ink: #1a2332;
  --muted: #5a6a7a;
  --paper: #eef2f5;
  --panel: #f7f9fb;
  --line: #c5d0db;
  --accent: #0f6e56;
  --accent-soft: #d7eee6;
  --diff-add: #e6f4ea;
  --diff-del: #fce8e6;
  --shadow: 0 12px 40px rgba(26, 35, 50, 0.08);
}}
* {{ box-sizing: border-box; }}
html, body {{ margin: 0; padding: 0; }}
body {{
  font-family: "IBM Plex Sans", sans-serif;
  color: var(--ink);
  background:
    radial-gradient(1200px 600px at 10% -10%, #d9e7f2 0%, transparent 55%),
    radial-gradient(900px 500px at 100% 0%, #d7eee6 0%, transparent 50%),
    var(--paper);
  min-height: 100vh;
}}
header {{
  padding: 1.75rem 1.5rem 1rem;
  animation: rise 0.5s ease-out both;
}}
header .brand {{
  font-size: 0.8rem;
  letter-spacing: 0.14em;
  text-transform: uppercase;
  color: var(--accent);
  font-weight: 600;
}}
header h1 {{
  margin: 0.35rem 0 0.4rem;
  font-size: clamp(1.4rem, 2.2vw, 1.85rem);
  font-weight: 600;
}}
header .meta {{
  color: var(--muted);
  font-size: 0.95rem;
  display: flex;
  flex-wrap: wrap;
  gap: 0.75rem 1.25rem;
}}
header .meta span {{
  font-family: "IBM Plex Mono", monospace;
  font-size: 0.85rem;
}}
main {{
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 1rem;
  padding: 0 1.5rem 2rem;
  animation: rise 0.65s ease-out 0.08s both;
}}
@media (max-width: 900px) {{
  main {{ grid-template-columns: 1fr; }}
}}
section.panel {{
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: 2px;
  box-shadow: var(--shadow);
  min-height: 60vh;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}}
section.panel h2 {{
  margin: 0;
  padding: 0.85rem 1rem;
  font-size: 0.95rem;
  font-weight: 600;
  border-bottom: 1px solid var(--line);
  background: linear-gradient(90deg, var(--accent-soft), transparent 70%);
}}
pre.diff, pre.evidence {{
  margin: 0;
  padding: 1rem;
  overflow: auto;
  flex: 1;
  font-family: "IBM Plex Mono", monospace;
  font-size: 0.78rem;
  line-height: 1.45;
  white-space: pre-wrap;
  word-break: break-word;
}}
pre.diff .add {{ background: var(--diff-add); }}
pre.diff .del {{ background: var(--diff-del); }}
footer {{
  padding: 0 1.5rem 2rem;
  color: var(--muted);
  font-size: 0.85rem;
  animation: rise 0.7s ease-out 0.15s both;
}}
@keyframes rise {{
  from {{ opacity: 0; transform: translateY(8px); }}
  to {{ opacity: 1; transform: translateY(0); }}
}}
</style>
</head>
<body>
<header>
  <div class="brand">petard</div>
  <h1>{title_esc}</h1>
  <div class="meta">
    <span>active={active_esc}</span>
    <span>nodes={nodes}</span>
    <span>edges={edges}</span>
    <span>constraints={constraints}</span>
    <span>evidence={evidence_count}</span>
  </div>
</header>
<main>
  <section class="panel" aria-label="IR diff">
    <h2>Diff (IR)</h2>
    <pre class="diff" id="diff">{diff_html}</pre>
  </section>
  <section class="panel" aria-label="Evidence">
    <h2>Evidence</h2>
    <pre class="evidence">{evidence_esc}</pre>
  </section>
</main>
<footer>
  Generated by <code>project</code>. Constraints via <code>apply_constraint</code>.
  Sandbox snapshots under <code>snapshots/</code>. Live process is never restored from a snapshot.
</footer>
<script>
(function () {{
  var pre = document.getElementById("diff");
  if (!pre) return;
  var text = pre.textContent || "";
  var lines = text.split("\n");
  pre.innerHTML = lines.map(function (line) {{
    var esc = line
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;");
    if (line.charAt(0) === "+" && line.charAt(1) !== "+") {{
      return '<span class="add">' + esc + "</span>";
    }}
    if (line.charAt(0) === "-" && line.charAt(1) !== "-") {{
      return '<span class="del">' + esc + "</span>";
    }}
    return esc;
  }}).join("\n");
}})();
</script>
</body>
</html>
"##,
        title_esc = html_escape(&title),
        active_esc = html_escape(active),
        nodes = ir.nodes.len(),
        edges = ir.edges.len(),
        constraints = constraints,
        evidence_count = evidence_count,
        diff_html = html_escape(ir_diff),
        evidence_esc = html_escape(evidence_md),
    );
    fs::write(review.join("dashboard.html"), html)?;
    Ok(())
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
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
