// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR projection for `project`: canonical `review/ir.json` plus `review/DIFF.ir.patch`
//! against the previous projection. The source-diff review revision lives in `review.rs`.

use crate::diff_engine::{render_patch, PatchPiece};
use crate::ir::IrGraph;
use anyhow::{Context, Result};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

const IR_FILE: &str = "ir.json";
const IR_PATCH_FILE: &str = "DIFF.ir.patch";

pub struct Projector {
    review: PathBuf,
}

impl Projector {
    pub fn new(review: impl Into<PathBuf>) -> Self {
        Self {
            review: review.into(),
        }
    }

    pub fn project(&self, ir: &IrGraph) -> Result<serde_json::Value> {
        fs::create_dir_all(&self.review).context("create review dir")?;

        let ir_json = ir.canonical_json().context("serialize IR")?;
        let ir_path = self.review.join(IR_FILE);
        let ir_diff = match fs::read(&ir_path) {
            Ok(prev) => ir_patch(&prev, ir_json.as_bytes()),
            Err(_) => "# first IR projection; no previous ir.json\n".to_string(),
        };
        fs::write(self.review.join(IR_PATCH_FILE), &ir_diff).context("write DIFF.ir.patch")?;
        fs::write(&ir_path, &ir_json).context("write ir.json")?;

        Ok(json!({
            "review_dir": self.review.display().to_string(),
            "files": [IR_FILE, IR_PATCH_FILE],
            "ir_version": ir.version,
            "ir_phase": ir.phase,
            "ir_nodes": ir.nodes.len(),
            "ir_edges": ir.edges.len(),
            "constraints": ir.constraint_nodes().len(),
            "diff_bytes": ir_diff.len(),
        }))
    }
}

fn ir_patch(prev: &[u8], next: &[u8]) -> String {
    match render_patch(IR_FILE, Some(prev), Some(next), false) {
        PatchPiece::Text(patch) => patch,
        PatchPiece::Unchanged => "# no IR differences\n".into(),
        PatchPiece::Binary => "# previous ir.json is not text; IR diff skipped\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::ConstraintSource;
    use crate::review::test_support::scratch;

    #[test]
    fn project_writes_ir_and_diffs_against_previous_projection() {
        let review = scratch("project");
        let projector = Projector::new(&review);
        let mut ir = IrGraph::new();

        let first = projector.project(&ir).unwrap();
        assert_eq!(first["files"], json!(["ir.json", "DIFF.ir.patch"]));
        let patch = fs::read_to_string(review.join("DIFF.ir.patch")).unwrap();
        assert!(patch.starts_with("# first IR projection"));

        projector.project(&ir).unwrap();
        let patch = fs::read_to_string(review.join("DIFF.ir.patch")).unwrap();
        assert_eq!(patch, "# no IR differences\n");

        ir.apply_constraint(
            "guard",
            "contract",
            "check n",
            None,
            None,
            ConstraintSource::Agent,
            None,
        )
        .unwrap();
        let third = projector.project(&ir).unwrap();
        assert_eq!(third["constraints"], 1);
        let patch = fs::read_to_string(review.join("DIFF.ir.patch")).unwrap();
        assert!(
            patch.starts_with("diff --git a/ir.json b/ir.json\n"),
            "{patch}"
        );
        assert!(
            patch
                .lines()
                .any(|l| l.starts_with('+') && l.contains("check n")),
            "{patch}"
        );
        assert_eq!(
            fs::read_to_string(review.join("ir.json")).unwrap(),
            ir.canonical_json().unwrap()
        );

        let entries: Vec<_> = fs::read_dir(&review)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries.len(), 2, "{entries:?}");
        let _ = fs::remove_dir_all(&review);
    }
}
