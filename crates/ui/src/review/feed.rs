// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review feed DTOs matching `docs/host-surface-api.md` (`/api/review*`).
//!
//! PR 0 locks down the JSON contract and fixture parse invariants; Wave 1 (`PR B1`) wires live
//! polling and WebSocket invalidation into `ReviewFeedState`.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionStatus {
    #[default]
    Idle,
    Evolving,
    Proposed,
    Approved,
    NeedsRevision,
    Exported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    #[default]
    Cumulative,
    Delta,
    SinceRev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationBadge {
    Verified,
    Failing,
    Stale,
    #[default]
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceFlow {
    #[default]
    Logic,
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    #[default]
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    #[default]
    Ctx,
    Add,
    Del,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    #[default]
    Contract,
    Intent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintAuthor {
    #[default]
    Human,
    Agent,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStatsDto {
    #[serde(default)]
    pub files: usize,
    #[serde(default)]
    pub hunks: usize,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceChipDto {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub flow: EvidenceFlow,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpChipDto {
    pub op_id: String,
    pub tool: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionProvenanceDto {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub verification: VerificationBadge,
    #[serde(default)]
    pub verification_basis: String,
    #[serde(default)]
    pub model_confidence: Option<String>,
    #[serde(default)]
    pub ir_node_ids: Vec<EvidenceChipDto>,
    #[serde(default)]
    pub evidence_ops: Vec<OpChipDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLineDto {
    #[serde(default)]
    pub kind: DiffLineKind,
    #[serde(default)]
    pub old_line: Option<u32>,
    #[serde(default)]
    pub new_line: Option<u32>,
    #[serde(default)]
    pub text: String,
    /// Intraline highlight byte ranges `[start, end]` on valid UTF-8 char boundaries.
    #[serde(default)]
    pub spans: Vec<[usize; 2]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunkDto {
    /// 12-char lowercase hex content hash over `path` + every line's kind and text (both sides).
    pub id: String,
    pub header: String,
    #[serde(default)]
    pub symbol: Option<String>,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    #[serde(default)]
    pub hidden_before: u32,
    #[serde(default)]
    pub hidden_after: u32,
    #[serde(default)]
    pub lines: Vec<DiffLineDto>,
    #[serde(default)]
    pub ir_node_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFileDto {
    pub path: String,
    #[serde(default)]
    pub old_path: Option<String>,
    #[serde(default)]
    pub change_kind: FileChangeKind,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    #[serde(default)]
    pub is_binary: bool,
    #[serde(default)]
    pub too_large: bool,
    #[serde(default)]
    pub hunks: Vec<DiffHunkDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrDiffSummaryDto {
    #[serde(default)]
    pub added_nodes: usize,
    #[serde(default)]
    pub removed_nodes: usize,
    #[serde(default)]
    pub changed_nodes: usize,
    #[serde(default)]
    pub raw_patch_href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResultItemDto {
    pub id: String,
    pub name: String,
    pub result: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub rev: u32,
    #[serde(default)]
    pub tree_hash: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Mirrors `crates/control/src/snapshot.rs::SnapshotMeta`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMetaDto {
    pub id: String,
    #[serde(default)]
    pub created_at_unix_ms: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub ir_version: u32,
    #[serde(default)]
    pub ir_phase: u32,
    #[serde(default)]
    pub active_process_id: Option<String>,
    #[serde(default)]
    pub node_count: usize,
    #[serde(default)]
    pub edge_count: usize,
    #[serde(default)]
    pub restores_live_process: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstraintItemDto {
    pub id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub kind: ConstraintKind,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub author: ConstraintAuthor,
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionBriefDto {
    pub rev: u32,
    #[serde(default)]
    pub status: ProjectionStatus,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub at_ms: u64,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionViewDto {
    pub project_id: String,
    #[serde(default)]
    pub revision: u32,
    #[serde(default)]
    pub status: ProjectionStatus,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub updated_at_unix_ms: u64,
    #[serde(default)]
    pub ir_version: u32,
    #[serde(default)]
    pub tree_hash: String,
    #[serde(default)]
    pub working_tree_dirty: bool,
    #[serde(default)]
    pub changed_since_proposed: Vec<String>,
    #[serde(default)]
    pub scope: DiffScope,
    #[serde(default)]
    pub base_rev: Option<u32>,
    #[serde(default)]
    pub stats: DiffStatsDto,
    #[serde(default)]
    pub provenance: ProjectionProvenanceDto,
    #[serde(default)]
    pub files: Vec<DiffFileDto>,
    #[serde(default)]
    pub ir_diff_summary: IrDiffSummaryDto,
    #[serde(default)]
    pub tests: Vec<TestResultItemDto>,
    #[serde(default)]
    pub snapshots: Vec<SnapshotMetaDto>,
    #[serde(default)]
    pub constraints: Vec<ConstraintItemDto>,
    #[serde(default)]
    pub history: Vec<RevisionBriefDto>,
}

/// Response body for `GET /api/review/context`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextLinesResponseDto {
    #[serde(default)]
    pub lines: Vec<DiffLineDto>,
}

/// Response body for `409 Conflict` from `POST /api/review/approve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleApproveErrorDto {
    pub reason: String,
    pub current_rev: u32,
    #[serde(default)]
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ReviewFeedState {
    pub projection: Option<ProjectionViewDto>,
    pub reachable: bool,
    pub last_error: Option<String>,
    pub fetched_at: Instant,
    pub etag_seen: String,
}

impl Default for ReviewFeedState {
    fn default() -> Self {
        Self {
            projection: None,
            reachable: false,
            last_error: Some("not polled yet".into()),
            fetched_at: Instant::now(),
            etag_seen: String::new(),
        }
    }
}

/// Deterministic 12-char lowercase hex content hash over `path` + every hunk line's kind and
/// text (both sides, so pure-deletion hunks stay distinct). Matches the FNV-1a 64-bit contract in
/// `docs/host-surface-api.md`.
pub fn hunk_content_id(path: &str, lines: &[DiffLineDto]) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    let mut feed_bytes = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };

    feed_bytes(path.as_bytes());
    feed_bytes(b"\0");
    for line in lines {
        let prefix: &[u8] = match line.kind {
            DiffLineKind::Ctx => b" ",
            DiffLineKind::Add => b"+",
            DiffLineKind::Del => b"-",
        };
        feed_bytes(prefix);
        feed_bytes(line.text.as_bytes());
        feed_bytes(b"\n");
    }

    let full = format!("{hash:016x}");
    full[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV3_JSON: &str = include_str!("../../../../fixtures/review/projection-rev3.json");
    const REV3_DELTA_JSON: &str =
        include_str!("../../../../fixtures/review/projection-rev3-delta.json");

    #[test]
    fn parses_cumulative_rev3_fixture_and_invariants() {
        let view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");

        assert_eq!(view.project_id, "proj-bugsum");
        assert_eq!(view.revision, 3);
        assert_eq!(view.status, ProjectionStatus::Proposed);
        assert_eq!(view.scope, DiffScope::Cumulative);
        assert_eq!(view.base_rev, None);
        assert_eq!(view.provenance.verification, VerificationBadge::Verified);

        // 3 diffed source/test/config files + 1 binary + 1 too_large = 5 files
        assert_eq!(view.files.len(), 5);
        assert_eq!(view.stats.files, 5);
        assert_eq!(view.files.iter().filter(|f| f.is_binary).count(), 1);
        assert_eq!(view.files.iter().filter(|f| f.too_large).count(), 1);
        assert_eq!(view.files.iter().filter(|f| !f.hunks.is_empty()).count(), 3);

        // Every hunk ID matches the 12-char content-hash formula across both sides,
        // and every intraline span lands on valid UTF-8 char boundaries.
        let mut saw_intraline_utf8 = false;
        let mut saw_hidden_gap = false;
        let mut total_hunks = 0usize;
        for file in &view.files {
            for hunk in &file.hunks {
                total_hunks += 1;
                assert_eq!(hunk.id.len(), 12);
                assert_eq!(
                    hunk.id,
                    hunk_content_id(&file.path, &hunk.lines),
                    "hunk id mismatch in {}",
                    file.path
                );
                if hunk.hidden_before > 0 && hunk.hidden_after > 0 {
                    saw_hidden_gap = true;
                }
                for line in &hunk.lines {
                    for &[start, end] in &line.spans {
                        assert!(start < end, "empty or inverted span in {}", file.path);
                        assert!(end <= line.text.len(), "span OOB in {}", file.path);
                        assert!(
                            line.text.is_char_boundary(start) && line.text.is_char_boundary(end),
                            "span not on UTF-8 boundary in {:?}",
                            line.text
                        );
                        if !line.text.is_ascii() {
                            saw_intraline_utf8 = true;
                        }
                    }
                }
            }
        }
        assert_eq!(total_hunks, view.stats.hunks);
        assert!(
            saw_intraline_utf8,
            "expected non-ASCII UTF-8 intraline span"
        );
        assert!(
            saw_hidden_gap,
            "expected hidden_before and hidden_after gaps"
        );

        // Stale test stamped with older tree_hash and rev
        let stale_tests: Vec<_> = view.tests.iter().filter(|t| t.stale).collect();
        assert_eq!(stale_tests.len(), 1);
        assert_ne!(stale_tests[0].tree_hash, view.tree_hash);
        assert!(stale_tests[0].rev < view.revision);
        assert!(view
            .tests
            .iter()
            .any(|t| !t.stale && t.tree_hash == view.tree_hash && t.rev == view.revision));

        // Both human and agent constraints present
        assert_eq!(view.constraints.len(), 2);
        assert!(view
            .constraints
            .iter()
            .any(|c| c.author == ConstraintAuthor::Human && c.kind == ConstraintKind::Contract));
        assert!(view
            .constraints
            .iter()
            .any(|c| c.author == ConstraintAuthor::Agent && c.kind == ConstraintKind::Intent));

        // 2 revisions in history, evidence chips covering logic + memory + console ops, snapshot
        assert_eq!(view.history.len(), 2);
        assert!(view
            .provenance
            .ir_node_ids
            .iter()
            .any(|c| c.flow == EvidenceFlow::Logic));
        assert!(view
            .provenance
            .ir_node_ids
            .iter()
            .any(|c| c.flow == EvidenceFlow::Memory));
        assert!(!view.provenance.evidence_ops.is_empty());
        assert!(!view.snapshots.is_empty());

        // Round-trip serialization preserves equality
        let reencoded = serde_json::to_string(&view).expect("serialize ProjectionViewDto");
        let reparsed: ProjectionViewDto =
            serde_json::from_str(&reencoded).expect("re-parse ProjectionViewDto");
        assert_eq!(reparsed, view);
    }

    #[test]
    fn parses_delta_rev3_fixture_and_preserves_hunk_ids() {
        let cumulative: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let delta: ProjectionViewDto =
            serde_json::from_str(REV3_DELTA_JSON).expect("parse projection-rev3-delta.json");

        assert_eq!(delta.revision, 3);
        assert_eq!(delta.scope, DiffScope::Delta);
        assert_eq!(delta.base_rev, Some(2));
        assert_eq!(delta.tree_hash, cumulative.tree_hash);
        assert_eq!(delta.files.len(), 2);

        // Shared hunk in src/bugsum.c keeps identical content-hash ID across cumulative and delta
        let delta_bugsum = delta
            .files
            .iter()
            .find(|f| f.path == "src/bugsum.c")
            .expect("delta bugsum.c");
        let cumul_bugsum = cumulative
            .files
            .iter()
            .find(|f| f.path == "src/bugsum.c")
            .expect("cumulative bugsum.c");
        assert_eq!(delta_bugsum.hunks.len(), 1);
        let shared_id = &delta_bugsum.hunks[0].id;
        assert_eq!(
            shared_id,
            &hunk_content_id(&delta_bugsum.path, &delta_bugsum.hunks[0].lines)
        );
        assert!(
            cumul_bugsum.hunks.iter().any(|h| &h.id == shared_id),
            "delta hunk id {shared_id} must match cumulative hunk id for checkmark stability"
        );
    }
}
