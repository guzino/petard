// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review feed DTOs matching `docs/host-surface-api.md` (`/api/review*`).
//!
//! PR 0 locks down the JSON contract and fixture parse invariants; Wave 1 (`PR B1`) wires live
//! polling and WebSocket invalidation into `ReviewFeedState`.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::endpoints::surface;

const REVIEW_PATH: &str = "/api/review";
const REVIEW_CONTEXT_PATH: &str = "/api/review/context";
const REVIEW_APPROVE_PATH: &str = "/api/review/approve";
const REVIEW_FORCE_APPROVE_PATH: &str = "/api/review/force-approve";
const REVIEW_DELETE_LAST_PATH: &str = "/api/review/revisions/last";
const REVIEW_REPIN_PATH: &str = "/api/review/base/repin";
const REVIEW_REJECT_PATH: &str = "/api/review/reject";
const REVIEW_DISCARD_PATH: &str = "/api/review/hunks/discard";
const CONSTRAINTS_PATH: &str = "/api/constraints";
const SNAPSHOTS_PATH: &str = "/api/snapshots";
const POLL_FALLBACK_MS: u64 = 2000;
const POLL_WAKE_MS: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionStatus {
    #[default]
    Idle,
    Evolving,
    Proposed,
    /// `"exported"` came from the removed export action; it reads back as approved.
    #[serde(alias = "exported")]
    Approved,
    NeedsRevision,
    /// The person discarded some of its hunks, which froze the next revision (#986).
    Superseded,
    /// A status this build does not know: shown as "Unknown status", neutral, so a newer
    /// control never breaks the whole view or files a revision under the wrong status.
    #[serde(other)]
    Unknown,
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
    /// The agent's conclusion: cause, ground truth, before/after, ruled out.
    #[serde(default)]
    pub resolution: Option<ResolutionDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionDto {
    #[serde(default)]
    pub cause: String,
    #[serde(default)]
    pub ground_truth: String,
    #[serde(default)]
    pub before_after: Vec<String>,
    #[serde(default)]
    pub ruled_out: Vec<String>,
    #[serde(default)]
    pub notes: String,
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
    /// `f-` and 12 hex: names the whole file in a discard (#986), which is how a binary,
    /// added, deleted or mode-only change is selected. Empty from an older control.
    #[serde(default)]
    pub file_id: String,
    /// `100755` or `120000` (a symlink; its content shown is the target) when the change
    /// set gives the path a mode other than a plain file's, or changes it (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Size and SHA-256 of a file not shown line by line (binary or over the line budget).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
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
    /// Address range a memory-scoped constraint guards (`/api/constraints` `memory`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryConstraintDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryConstraintDto {
    pub target_id: String,
    pub addr: u64,
    pub len: u64,
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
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
    /// Fingerprint of the revision's frozen change set; the app signs it on approve (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha256: Option<String>,
    /// For an approved revision: whether a stored approval signed by this app's key covers
    /// it. `Some(false)`: the approval has no valid signature (made before approvals were
    /// signed, or forged, or its proof is gone), so it does not count until the person
    /// reviews the diff and approves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseCommitDto {
    pub sha: String,
    /// First line of its message; empty when control could not verify the commit.
    #[serde(default)]
    pub subject: String,
    /// The project's HEAD control offers for a re-pin while this base cannot be read and
    /// verified (#1015 round 7).
    #[serde(default)]
    pub repin_head: Option<String>,
    /// The review continued from its last reviewed content after a re-pin (#1015 round
    /// 9): `sha` cannot be read; the old side is the verified baseline copy, and Export's
    /// patch applies onto `sha`.
    #[serde(default)]
    pub continued: bool,
}

/// What control's live scan left out under build-output names (`target/`, `build/`,
/// `node_modules/`, ...) (#987).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPathsDto {
    /// Files in a git project (untracked, unignored); directories without git.
    #[serde(default)]
    pub count: usize,
    /// The first of them in path order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
    /// They are directories (a project without git).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dirs: bool,
    /// The working tree has changes there the review does not show: the evidence was
    /// built with unreviewed changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreviewed_changes: bool,
}

impl SkippedPathsDto {
    pub fn is_empty(&self) -> bool {
        self.count == 0 && !self.unreviewed_changes
    }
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
    /// Fingerprint of the change set on screen (the working tree's at revision 0),
    /// computed by control from the same bytes as this diff (#782).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tree_sha256: String,
    /// The diff is a stored revision's frozen tree (`false`: the working tree).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub frozen: bool,
    /// The revision's frozen files no longer match the fingerprint recorded when it was
    /// proposed: nothing about it is signed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree_tampered: bool,
    /// The old side could not be read from the base commit's verified git objects:
    /// nothing is signed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_unverified: bool,
    /// The working tree was read without git's list of paths (gitignored files may be
    /// in it): nothing is signed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub git_unavailable: bool,
    /// The commit this change set was made on (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<BaseCommitDto>,
    /// Paths the review left out under build-output names (#987).
    #[serde(default, skip_serializing_if = "SkippedPathsDto::is_empty")]
    pub skipped: SkippedPathsDto,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewQuery {
    pub scope: DiffScope,
    pub rev: Option<u32>,
    pub base: Option<u32>,
}

impl ReviewQuery {
    pub fn build_url(&self, etag: Option<&str>) -> String {
        let scope_str = match self.scope {
            DiffScope::Cumulative => "cumulative",
            DiffScope::Delta => "delta",
            DiffScope::SinceRev => "since_rev",
        };
        let mut url = format!("{}?scope={scope_str}", surface(REVIEW_PATH));
        if let Some(rev) = self.rev {
            url.push_str(&format!("&rev={rev}"));
        }
        if let Some(base) = self.base {
            url.push_str(&format!("&base={base}"));
        }
        if let Some(tag) = etag.filter(|s| !s.is_empty()) {
            url.push_str("&etag=");
            url.push_str(&percent_encode(tag));
        }
        url
    }
}

#[derive(Debug, Clone)]
pub struct ReviewFeedState {
    pub projection: Option<ProjectionViewDto>,
    pub reachable: bool,
    pub last_error: Option<String>,
    pub fetched_at: Instant,
    pub etag_seen: String,
    pub query: ReviewQuery,
    pub query_dirty: bool,
    pub ir_raw_patch: Option<String>,
    pub ir_raw_patch_loading: bool,
    pub ir_raw_patch_error: Option<String>,
    /// What the raw IR patch above was fetched for (`revision:etag:href`): another revision
    /// fetches it again instead of showing a stale one (#985 m4).
    pub ir_raw_patch_for: String,
}

/// `last_error` before the first poll answered: not an error to show.
pub const NOT_POLLED_YET: &str = "not polled yet";

impl ReviewFeedState {
    /// The feed's error to show in the pane (#985 M6): the last poll failed. `None` while it
    /// answers, and before the first poll has.
    pub fn error_to_show(&self) -> Option<&str> {
        if self.reachable {
            return None;
        }
        self.last_error
            .as_deref()
            .filter(|e| *e != NOT_POLLED_YET && !e.trim().is_empty())
    }
}

impl Default for ReviewFeedState {
    fn default() -> Self {
        Self {
            projection: None,
            reachable: false,
            last_error: Some(NOT_POLLED_YET.into()),
            fetched_at: Instant::now(),
            etag_seen: String::new(),
            query: ReviewQuery::default(),
            query_dirty: false,
            ir_raw_patch: None,
            ir_raw_patch_loading: false,
            ir_raw_patch_error: None,
            ir_raw_patch_for: String::new(),
        }
    }
}

/// Optional fixture preload via `PETARD_UI_REVIEW_FIXTURE` (`cumulative` | `delta` | path) for
/// deterministic offline UI testing. Returns `None` in normal live mode.
fn fixture_override_from_env() -> Option<ProjectionViewDto> {
    let val = std::env::var("PETARD_UI_REVIEW_FIXTURE").ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "cumulative" | "rev3" => {
            serde_json::from_str(include_str!("../../fixtures/review/projection-rev3.json")).ok()
        }
        "delta" | "rev3-delta" => serde_json::from_str(include_str!(
            "../../fixtures/review/projection-rev3-delta.json"
        ))
        .ok(),
        _ => std::fs::read_to_string(trimmed)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok()),
    }
}

/// Background poller driven by WS `review_dirty` invalidation plus a 2 s ETag fallback poll.
pub fn spawn_review_poller(slot: Arc<Mutex<ReviewFeedState>>, dirty: Arc<AtomicBool>) {
    if let Some(fixture) = fixture_override_from_env() {
        if let Ok(mut g) = slot.lock() {
            g.etag_seen = fixture.etag.clone();
            g.projection = Some(fixture);
            g.reachable = true;
            g.last_error = None;
            g.fetched_at = Instant::now();
        }
        return;
    }

    std::thread::Builder::new()
        .name("petard-review-poll".into())
        .spawn(move || {
            let mut last_poll = Instant::now()
                .checked_sub(Duration::from_millis(POLL_FALLBACK_MS))
                .unwrap_or_else(Instant::now);
            loop {
                let ws_dirty = dirty.swap(false, Ordering::AcqRel);
                let (query, query_dirty, etag_seen) = slot
                    .lock()
                    .map(|mut g| {
                        let qd = g.query_dirty;
                        g.query_dirty = false;
                        (g.query, qd, g.etag_seen.clone())
                    })
                    .unwrap_or_default();

                let due = ws_dirty
                    || query_dirty
                    || last_poll.elapsed() >= Duration::from_millis(POLL_FALLBACK_MS);

                if due {
                    last_poll = Instant::now();
                    // Omit ETag when query parameters changed so we never accept a stale 304.
                    let send_etag = (!query_dirty && !ws_dirty).then_some(etag_seen.as_str());
                    // Held through the fetch, so a park waits for this poll (see `hold`).
                    let _held = crate::endpoints::hold();
                    let url = query.build_url(send_etag);
                    match fetch_review_url(&url) {
                        FetchOutcome::Updated(view) => {
                            if let Ok(mut g) = slot.lock() {
                                g.etag_seen = view.etag.clone();
                                g.projection = Some(*view);
                                g.reachable = true;
                                g.last_error = None;
                                g.fetched_at = Instant::now();
                            }
                        }
                        FetchOutcome::NotModified => {
                            if let Ok(mut g) = slot.lock() {
                                g.reachable = true;
                                g.last_error = None;
                                g.fetched_at = Instant::now();
                            }
                        }
                        FetchOutcome::Error(err) => {
                            if let Ok(mut g) = slot.lock() {
                                // A pinned revision that is gone (deleted here before the
                                // selection moved, or by another client) falls back to the
                                // latest instead of sticking on HTTP 404.
                                if err == "HTTP 404" && retarget_missing_revision(&mut g, query) {
                                    continue;
                                }
                                g.reachable = false;
                                g.last_error = Some(err);
                                g.fetched_at = Instant::now();
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(POLL_WAKE_MS));
            }
        })
        .ok();
}

enum FetchOutcome {
    Updated(Box<ProjectionViewDto>),
    NotModified,
    Error(String),
}

fn fetch_review_url(url: &str) -> FetchOutcome {
    match ureq::get(url).timeout(Duration::from_millis(1200)).call() {
        Ok(resp) => {
            if resp.status() == 304 {
                return FetchOutcome::NotModified;
            }
            match resp.into_json::<ProjectionViewDto>() {
                Ok(view) => FetchOutcome::Updated(Box::new(view)),
                Err(e) => FetchOutcome::Error(format!("bad review json: {e}")),
            }
        }
        Err(ureq::Error::Status(304, _)) => FetchOutcome::NotModified,
        Err(ureq::Error::Status(code, _)) => FetchOutcome::Error(format!("HTTP {code}")),
        Err(e) => FetchOutcome::Error(format!("{e}")),
    }
}

/// Fetches folded context lines on demand from `GET /api/review/context`.
pub fn fetch_context_lines_async(
    path: String,
    start: u32,
    end: u32,
    rev: u32,
    on_done: impl FnOnce(Result<Vec<DiffLineDto>, String>) + Send + 'static,
) {
    std::thread::Builder::new()
        .name("petard-review-ctx".into())
        .spawn(move || {
            let _held = crate::endpoints::hold();
            let url = format!(
                "{}?path={}&start={start}&end={end}&rev={rev}",
                surface(REVIEW_CONTEXT_PATH),
                percent_encode(&path)
            );
            let res = match ureq::get(&url).timeout(Duration::from_millis(1200)).call() {
                Ok(resp) => resp
                    .into_json::<ContextLinesResponseDto>()
                    .map(|r| r.lines)
                    .map_err(|e| format!("bad context json: {e}")),
                Err(ureq::Error::Status(code, _)) => Err(format!("context HTTP {code}")),
                Err(_) => Err("context unavailable (offline)".into()),
            };
            on_done(res);
        })
        .ok();
}

/// Fetches raw `/review/DIFF.ir.patch` text on demand when the user opens the IR patch disclosure.
pub fn fetch_raw_ir_patch_async(href: String, key: String, slot: Arc<Mutex<ReviewFeedState>>) {
    if let Ok(mut g) = slot.lock() {
        if g.ir_raw_patch_loading {
            return;
        }
        g.ir_raw_patch_loading = true;
        g.ir_raw_patch_error = None;
        g.ir_raw_patch = None;
        g.ir_raw_patch_for = key.clone();
    }
    std::thread::Builder::new()
        .name("petard-review-ir-patch".into())
        .spawn(move || {
            let _held = crate::endpoints::hold();
            let url = if href.starts_with("http://") || href.starts_with("https://") {
                href
            } else if href.starts_with('/') {
                surface(&href)
            } else {
                surface(&format!("/{href}"))
            };
            let res = match ureq::get(&url).timeout(Duration::from_millis(1200)).call() {
                Ok(resp) => resp
                    .into_string()
                    .map_err(|e| format!("read patch failed: {e}")),
                Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
                Err(_) => Err("raw IR patch unavailable (offline)".into()),
            };
            if let Ok(mut g) = slot.lock() {
                g.ir_raw_patch_loading = false;
                if g.ir_raw_patch_for != key {
                    return;
                }
                match res {
                    Ok(text) => {
                        g.ir_raw_patch = Some(text);
                        g.ir_raw_patch_error = None;
                    }
                    Err(err) => {
                        g.ir_raw_patch_error = Some(err);
                    }
                }
            }
        })
        .ok();
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Async result delivered back to `ReviewViewState` after a human-only HTTP mutation completes.
#[derive(Debug, Clone)]
pub enum ReviewMutationOutcome {
    ToastOk(String),
    ToastErr(String),
    /// Control took a rejection (its own toast inside): the form's draft is done with.
    Rejected(Box<ReviewMutationOutcome>),
    /// An Export finished writing (#978).
    Exported(crate::review::export::Written),
    StaleApprove(StaleApproveErrorDto),
    /// Control refused a discard (#986): the reason, in words. The selection stays.
    DiscardRefused(String),
    /// The newest stored revision was deleted. `latest` is 0 when none remain.
    DeletedLast {
        deleted: u32,
        latest: u32,
    },
}

fn push_outcome(
    inbox: &Arc<Mutex<Vec<ReviewMutationOutcome>>>,
    dirty: Option<&Arc<AtomicBool>>,
    outcome: ReviewMutationOutcome,
) {
    if let Some(flag) = dirty {
        flag.store(true, Ordering::Release);
    }
    if let Ok(mut q) = inbox.lock() {
        q.push(outcome);
    }
}

/// What the person has on screen when they approve. The app signs the project, the
/// revision and the fingerprint of that change set, and control keeps the signed request
/// as the proof of what was approved (#782).
///
/// It is taken from the very view the pane rendered (carried in the action), never from a
/// newer poll result that may have replaced it since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShownTree {
    pub project_id: String,
    pub revision: u32,
    pub tree_hash: String,
    pub tree_sha256: String,
    /// The diff is revision `revision`'s frozen tree (not the working tree).
    pub frozen: bool,
    /// The whole change set is on screen (cumulative scope), not a delta of it.
    pub whole: bool,
    pub tampered: bool,
}

impl ShownTree {
    pub fn of(view: &ProjectionViewDto) -> Self {
        Self {
            project_id: view.project_id.clone(),
            revision: view.revision,
            tree_hash: view.tree_hash.clone(),
            tree_sha256: view.tree_sha256.clone(),
            frozen: view.frozen,
            whole: view.scope == DiffScope::Cumulative,
            tampered: view.tree_tampered || view.base_unverified || view.git_unavailable,
        }
    }

    /// The fingerprint to sign for `revision`, only while that whole change set is the
    /// one on screen: the working tree at revision 0; else revision N's frozen tree (not
    /// the live diff of a stale N), in cumulative scope. `None` otherwise, when control
    /// did not report one, or when the revision was tampered with: nothing is signed.
    pub fn tree_sha256_for(&self, revision: u32) -> Option<String> {
        let on_screen = self.revision == revision
            && self.whole
            && !self.tampered
            && (revision == 0 || self.frozen)
            && self.tree_sha256.len() == 64;
        on_screen.then(|| self.tree_sha256.clone())
    }

    /// The screen to show before `revision` can be signed (`Some(rev query)`): its whole
    /// change set, frozen for a stored revision. `None` when this screen is it, or when no
    /// screen would do (another revision, tampered, no fingerprint).
    pub fn signing_screen(&self, revision: u32) -> Option<Option<u32>> {
        if self.revision != revision || self.tampered {
            return None;
        }
        if revision == 0 {
            return (!self.whole).then_some(None);
        }
        (!self.frozen || !self.whole).then_some(Some(revision))
    }

    /// Body of `POST /api/review/approve`.
    #[cfg(test)]
    pub fn approve_body(&self, revision: u32, note: Option<&str>) -> Option<serde_json::Value> {
        self.approve_body_with(revision, note, false)
    }

    /// Body of `POST /api/review/approve` with `create_snapshot` (#985 m9).
    pub fn approve_body_with(
        &self,
        revision: u32,
        note: Option<&str>,
        snapshot: bool,
    ) -> Option<serde_json::Value> {
        let sha = self.tree_sha256_for(revision)?;
        let mut extra = serde_json::json!({ "tree_hash": self.tree_hash, "note": note });
        if snapshot {
            extra["create_snapshot"] = serde_json::Value::Bool(true);
        }
        Some(crate::human_sig::approval_body(
            &self.project_id,
            revision,
            &sha,
            extra,
        ))
    }

    /// Body of `POST /api/review/hunks/discard` (#986): only while the whole frozen change
    /// set of `revision` is the one on screen, as for an approval, since the ids name hunks
    /// of that change set. `None` otherwise: nothing is sent.
    pub fn discard_body(
        &self,
        revision: u32,
        hunk_ids: &[String],
        note: Option<&str>,
    ) -> Option<serde_json::Value> {
        let sha = self.tree_sha256_for(revision)?;
        if revision == 0 || hunk_ids.is_empty() {
            return None;
        }
        // The fingerprint of the revision on screen: control discards only from that tree.
        Some(serde_json::json!({
            "project_id": self.project_id,
            "revision": revision,
            "tree_sha256": sha,
            "hunk_ids": hunk_ids,
            "note": note,
        }))
    }

    /// Body of `POST /api/review/force-approve`.
    pub fn force_approve_body(&self, revision: u32) -> Option<serde_json::Value> {
        let sha = self.tree_sha256_for(revision)?;
        Some(crate::human_sig::approval_body(
            &self.project_id,
            revision,
            &sha,
            serde_json::Value::Null,
        ))
    }
}

/// Points the review pane at the whole change set to be signed (cumulative scope): revision
/// `rev`'s frozen tree, or the working tree for `None` (#782).
pub fn show_full_change_set(feed: &mut ReviewFeedState, rev: Option<u32>) {
    feed.query.rev = rev;
    feed.query.scope = DiffScope::Cumulative;
    feed.query.base = None;
    feed.query_dirty = true;
}

/// Points the review pane at stored revision `rev` in the current scope (chat's `rev N`
/// chips, #982). `false`, and the pane left as it is, when the history on screen does not
/// hold `rev` (deleted, or another review's).
pub fn show_revision(feed: &mut ReviewFeedState, rev: u32) -> bool {
    let known = feed
        .projection
        .as_ref()
        .is_none_or(|v| v.history.iter().any(|h| h.rev == rev));
    if known && feed.query.rev != Some(rev) {
        feed.query.rev = Some(rev);
        feed.query_dirty = true;
    }
    known
}

const NO_FINGERPRINT: &str =
    "Not approved: petard-control did not report the tree's fingerprint (update the stack)";

/// A `409` other than `stale` (`tree_changed`, `wrong_project`, `not_proposed`) is a toast
/// with control's own words; nothing was approved.
fn conflict_outcome(what: &str, body: serde_json::Value) -> ReviewMutationOutcome {
    let reason = body["reason"].as_str().unwrap_or("conflict");
    let detail = body["error"].as_str().unwrap_or(reason);
    ReviewMutationOutcome::ToastErr(format!("{what} refused ({reason}): {detail}"))
}

pub fn post_approve_async(
    revision: u32,
    shown: ShownTree,
    note: Option<String>,
    snapshot: bool,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-approve".into())
        .spawn(move || {
            let Some(body) = shown.approve_body_with(revision, note.as_deref(), snapshot) else {
                push_outcome(
                    &inbox,
                    Some(&dirty),
                    ReviewMutationOutcome::ToastErr(NO_FINGERPRINT.into()),
                );
                return;
            };
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(REVIEW_APPROVE_PATH)).timeout(Duration::from_millis(2500)),
                &body,
            ) {
                Ok(resp) => decided(resp, format!("Approved rev {revision}")),
                Err(ureq::Error::Status(409, resp)) => {
                    let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
                    match serde_json::from_value::<StaleApproveErrorDto>(body.clone()) {
                        Ok(parsed) if parsed.reason == "stale" => {
                            ReviewMutationOutcome::StaleApprove(parsed)
                        }
                        _ if body["reason"].is_string() && body["reason"] != "stale" => {
                            conflict_outcome("Approve", body)
                        }
                        _ => ReviewMutationOutcome::StaleApprove(StaleApproveErrorDto {
                            reason: "stale".into(),
                            current_rev: revision,
                            changed_files: Vec::new(),
                        }),
                    }
                }
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Approve failed (HTTP {code})"))
                }
                Err(_) => {
                    ReviewMutationOutcome::ToastErr("Approve failed (surface offline)".into())
                }
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

/// Export (#978): the person picks a folder, petard-host builds the export (signed
/// `POST /projects/:id/export`), and this app writes it into a new folder there.
pub fn post_export_async(
    project_id: String,
    revision: u32,
    worktree_hash: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-export".into())
        .spawn(move || {
            let outcome = export_outcome(&project_id, revision, &worktree_hash);
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

fn export_outcome(project_id: &str, revision: u32, worktree_hash: &str) -> ReviewMutationOutcome {
    let parent = match crate::review::export::pick_parent() {
        Ok(Some(parent)) => parent,
        Ok(None) => return ReviewMutationOutcome::ToastOk("Export cancelled".into()),
        Err(err) => return ReviewMutationOutcome::ToastErr(format!("Export failed: {err}")),
    };
    // The app checks petard-host's answer against its own key before signing anything.
    let public_key = match crate::human_key::status().public_key {
        Ok(key) => key,
        Err(err) => {
            return ReviewMutationOutcome::ToastErr(format!(
                "Export failed: the signing key is not usable: {err}"
            ))
        }
    };
    let payload = serde_json::json!({ "revision": revision, "worktree_hash": worktree_hash });
    let export = match post_host_signed(project_id, "export", payload) {
        Ok(value) => value,
        Err(err) => return ReviewMutationOutcome::ToastErr(host_failure("Export", err)),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match crate::review::export::write_export(
        &parent,
        &export,
        &crate::review::export::Expect {
            project_id,
            revision,
            public_key: &public_key,
        },
        crate::human_key::sign_evidence,
        env!("CARGO_PKG_VERSION"),
        &rfc3339(now),
    ) {
        Ok(written) => ReviewMutationOutcome::Exported(written),
        Err(err) => ReviewMutationOutcome::ToastErr(err),
    }
}

/// RFC 3339 UTC, `1970-01-01T00:00:00Z`.
fn rfc3339(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

enum HostPostError {
    Status(u16, String),
    Offline,
    Unreadable,
}

/// A signed `POST /projects/:id/<tail>` to petard-host (through control's proxy when the
/// host is not reachable directly). The only such action is Export (#978); Petard holds no
/// VCS write credential and posts no commit, pull request or pin (#979).
fn post_host_signed(
    project_id: &str,
    tail: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, HostPostError> {
    let _held = crate::endpoints::hold();
    let endpoints = crate::endpoints::current();
    let host_path = format!("/projects/{project_id}/{tail}");
    let url = endpoints
        .host(&host_path)
        .unwrap_or_else(|| endpoints.surface(&format!("/api/projects/{project_id}/{tail}")));
    let sent =
        crate::human_key::send_json(ureq::post(&url).timeout(Duration::from_secs(120)), &payload);
    match sent {
        Ok(resp) => resp
            .into_json::<serde_json::Value>()
            .map_err(|_| HostPostError::Unreadable),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err(HostPostError::Status(code, text))
        }
        Err(_) => Err(HostPostError::Offline),
    }
}

fn host_failure(label: &str, err: HostPostError) -> String {
    match err {
        HostPostError::Unreadable => format!("{label} returned an unreadable response"),
        HostPostError::Offline => format!("{label} failed (surface offline)"),
        HostPostError::Status(code, text) => {
            if text.contains("ghp_") || text.contains("github_pat_") {
                return format!("{label} failed (HTTP {code})");
            }
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(|item| item.as_str())
                        .map(str::to_string)
                })
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| format!("{label} failed (HTTP {code})"))
        }
    }
}

/// The decision is recorded once control answers 2xx, but the agent only hears of it when
/// petard-host took the feedback (`host_feedback.delivered`). Say so when it did not, so
/// a refused or lost delivery never looks like success (#778).
fn decided(resp: ureq::Response, ok_msg: String) -> ReviewMutationOutcome {
    let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
    match undelivered_reason(&body) {
        None => ReviewMutationOutcome::ToastOk(ok_msg),
        Some(why) => {
            ReviewMutationOutcome::ToastErr(format!("{ok_msg}, but the agent was not told ({why})"))
        }
    }
}

/// `Some(reason)` when the reply says petard-host did not take the review feedback.
fn undelivered_reason(body: &serde_json::Value) -> Option<String> {
    let fb = &body["host_feedback"];
    match fb["delivered"].as_bool() {
        Some(true) => return None,
        Some(false) => {}
        // A reply without the field (or one that did not parse) proves nothing.
        None => return Some("no delivery report from petard-control".to_string()),
    }
    Some(
        match (
            fb["status"].as_u64(),
            fb["error"].as_str(),
            fb["reason"].as_str(),
        ) {
            (Some(status), _, Some(reason)) => format!("host HTTP {status}: {reason}"),
            (Some(status), _, None) => format!("host HTTP {status}"),
            (None, Some(e), _) => e.to_string(),
            _ => "host unreachable".to_string(),
        },
    )
}

/// What a refused discard says to the person (#986). Each reason control gives gets the
/// next step in words; one this build does not know carries control's own.
pub fn discard_refusal(status: u16, body: &serde_json::Value) -> String {
    let reason = body["reason"].as_str().unwrap_or("");
    let detail = body["error"].as_str().filter(|e| !e.is_empty());
    let why = match reason {
        "stale" => "this revision is no longer the latest, or the working tree moved since it \
            was proposed; nothing was discarded. Review the latest revision."
            .to_string(),
        "drifted" => "the working tree changed while the changes were put back, so petard-control \
            restored every file it wrote; nothing was discarded. Try again."
            .to_string(),
        "agent_turn_running" => "an agent turn is running in this project; nothing was \
            discarded. Stop the agent or wait for its turn to end, then discard again."
            .to_string(),
        "empty_diff" => "that would discard every change; Reject the revision instead.".to_string(),
        "tree_changed" => "the revision is not the one on screen any more; nothing was \
            discarded. Review it again."
            .to_string(),
        "base_unverified" => "there is no verified base commit to put the changes back to; \
            nothing was discarded. Reject the revision with a note instead."
            .to_string(),
        "ambiguous_hunk" => {
            let paths: Vec<&str> = body["paths"]
                .as_array()
                .map(|p| p.iter().filter_map(|p| p.as_str()).collect())
                .unwrap_or_default();
            let place = if paths.is_empty() {
                String::new()
            } else {
                format!(" in {}", paths.join(", "))
            };
            format!(
                "two changes{place} are identical, so petard-control cannot tell which one to \
                 put back; nothing was discarded. Uncheck them, or Reject the revision with a \
                 note instead."
            )
        }
        "unknown_hunk" => "the revision no longer holds one of the checked changes; nothing \
            was discarded. Review the latest revision and check the changes again."
            .to_string(),
        "not_discardable" => {
            let paths: Vec<&str> = body["paths"]
                .as_array()
                .map(|p| p.iter().filter_map(|p| p.as_str()).collect())
                .unwrap_or_default();
            let place = if paths.is_empty() {
                "one of the checked changes".to_string()
            } else {
                paths.join(", ")
            };
            // Control says why (a submodule, a link target it will not write, or a
            // directory and a link swapping places); without it, the general reason.
            let why = detail
                .and_then(|e| e.split(';').next())
                .unwrap_or("it is not one file to put back");
            format!(
                "{place} cannot be put back here: {why}. Nothing was discarded. Uncheck it \
                 and restore it by hand, or Reject the revision with a note instead."
            )
        }
        _ => match (reason.is_empty(), detail) {
            (false, Some(e)) => format!("{reason}: {e}"),
            (false, None) => reason.to_string(),
            (true, Some(e)) => format!("HTTP {status}: {e}"),
            (true, None) => format!("HTTP {status}"),
        },
    };
    format!("Discard refused: {why}")
}

/// Discards `hunk_ids` of `revision` (signed `POST /api/review/hunks/discard`, #986) and,
/// for Accept selected, then approves the revision it froze, signing the `tree_sha256`
/// control answered. A refused discard sends no approve.
pub fn post_discard_async(
    revision: u32,
    shown: ShownTree,
    hunk_ids: Vec<String>,
    note: Option<String>,
    approve_after: bool,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-discard".into())
        .spawn(move || {
            let outcome =
                discard_outcome(revision, &shown, &hunk_ids, note.as_deref(), approve_after);
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

fn discard_outcome(
    revision: u32,
    shown: &ShownTree,
    hunk_ids: &[String],
    note: Option<&str>,
    approve_after: bool,
) -> ReviewMutationOutcome {
    let Some(body) = shown.discard_body(revision, hunk_ids, note) else {
        return ReviewMutationOutcome::DiscardRefused(
            "Discard refused: the whole change set of this revision is not the one on screen"
                .into(),
        );
    };
    let n = hunk_ids.len();
    let _held = crate::endpoints::hold();
    let reply =
        match crate::human_key::send_json(
            ureq::post(&surface(REVIEW_DISCARD_PATH)).timeout(Duration::from_secs(15)),
            &body,
        ) {
            Ok(resp) => resp.into_json::<serde_json::Value>().unwrap_or_default(),
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
                return ReviewMutationOutcome::DiscardRefused(discard_refusal(code, &body));
            }
            Err(_) => return ReviewMutationOutcome::DiscardRefused(
                "Discard failed: petard-control did not answer; nothing is known to be discarded"
                    .into(),
            ),
        };
    let next = reply["revision"].as_u64().map(|r| r as u32);
    let sha = reply["tree_sha256"].as_str().unwrap_or("");
    let (Some(next), true) = (next, sha.len() == 64) else {
        return ReviewMutationOutcome::ToastErr(format!(
            "Discarded {n} change(s) of rev {revision}, but petard-control's reply named no \
             new revision; nothing was approved"
        ));
    };
    let discarded = format!("Discarded {n} change(s) of rev {revision}; rev {next} is proposed");
    if !approve_after {
        return match undelivered_reason(&reply) {
            None => ReviewMutationOutcome::ToastOk(discarded),
            Some(why) => ReviewMutationOutcome::ToastErr(format!(
                "{discarded}, but the agent was not told ({why})"
            )),
        };
    }
    let approve = crate::human_sig::approval_body(
        &shown.project_id,
        next,
        sha,
        serde_json::json!({ "note": note }),
    );
    let _held = crate::endpoints::hold();
    match crate::human_key::send_json(
        ureq::post(&surface(REVIEW_APPROVE_PATH)).timeout(Duration::from_millis(2500)),
        &approve,
    ) {
        Ok(resp) => decided(
            resp,
            format!("Accepted the selected changes: rev {next} approved ({n} discarded from rev {revision})"),
        ),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
            let why = body["reason"]
                .as_str()
                .or(body["error"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {code}"));
            ReviewMutationOutcome::ToastErr(format!(
                "{discarded}, but it was not approved ({why}); review it and approve"
            ))
        }
        Err(_) => ReviewMutationOutcome::ToastErr(format!(
            "{discarded}, but the approve did not reach petard-control; review it and approve"
        )),
    }
}

pub fn post_force_approve_async(
    revision: u32,
    shown: ShownTree,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-force-approve".into())
        .spawn(move || {
            let Some(body) = shown.force_approve_body(revision) else {
                push_outcome(
                    &inbox,
                    Some(&dirty),
                    ReviewMutationOutcome::ToastErr(NO_FINGERPRINT.into()),
                );
                return;
            };
            let ok_msg = if revision == 0 {
                "Force approved the working tree".to_string()
            } else {
                format!("Force approved rev {revision}")
            };
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(REVIEW_FORCE_APPROVE_PATH))
                    .timeout(Duration::from_millis(2500)),
                &body,
            ) {
                Ok(resp) => decided(resp, ok_msg),
                Err(ureq::Error::Status(409, resp)) => conflict_outcome(
                    "Force approve",
                    resp.into_json::<serde_json::Value>().unwrap_or_default(),
                ),
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Force approve failed (HTTP {code})"))
                }
                Err(_) => {
                    ReviewMutationOutcome::ToastErr("Force approve failed (surface offline)".into())
                }
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

/// The person's signed re-pin of an unreadable base to the HEAD they confirmed (#1015
/// round 7): control archives the review's revisions and starts a new review there.
pub fn post_repin_base_async(
    project_id: String,
    head: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-repin".into())
        .spawn(move || {
            let body = serde_json::json!({ "project_id": project_id, "head": head });
            let short: String = head.chars().take(12).collect();
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(REVIEW_REPIN_PATH)).timeout(Duration::from_millis(15000)),
                &body,
            ) {
                Ok(resp) => {
                    let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
                    let archived = body["repinned"]["archived_revisions"].as_u64().unwrap_or(0);
                    ReviewMutationOutcome::ToastOk(format!(
                        "Review continues from the last reviewed content (HEAD {short} not \
                         adopted); {archived} earlier revision(s) archived"
                    ))
                }
                Err(ureq::Error::Status(409, resp)) => conflict_outcome(
                    "Continue review",
                    resp.into_json::<serde_json::Value>().unwrap_or_default(),
                ),
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Continue review failed (HTTP {code})"))
                }
                Err(_) => ReviewMutationOutcome::ToastErr(
                    "Continue review failed (surface offline)".into(),
                ),
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

pub fn post_delete_last_revision_async(
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-delete-last".into())
        .spawn(move || {
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(REVIEW_DELETE_LAST_PATH)).timeout(Duration::from_millis(4000)),
                &serde_json::json!({}),
            ) {
                Ok(resp) => match resp.into_json::<serde_json::Value>() {
                    Ok(body) => ReviewMutationOutcome::DeletedLast {
                        deleted: body["deleted_revision"].as_u64().unwrap_or(0) as u32,
                        latest: body["latest_rev"].as_u64().unwrap_or(0) as u32,
                    },
                    Err(_) => {
                        ReviewMutationOutcome::ToastErr("Delete failed (bad response)".into())
                    }
                },
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Delete failed (HTTP {code})"))
                }
                Err(_) => ReviewMutationOutcome::ToastErr("Delete failed (surface offline)".into()),
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

/// The pane shows a diff when the projection still names a stored revision, or holds the
/// live diff of the working tree before the first proposal (revision 0 with files, #985
/// m5: it used to stay hidden until the first `project`, leaving Force approve unreachable).
/// An empty history with no files is a cleared review: no selector entry, no diff.
pub fn shows_stored_revision_diff(view: &ProjectionViewDto) -> bool {
    view.history.iter().any(|h| h.rev > 0) || (view.revision == 0 && !view.files.is_empty())
}

/// Where the selector points after the newest stored revision is deleted.
///
/// A selection that named the deleted revision, or any number that no longer
/// exists, moves to the new latest. No revisions left clears the selection.
/// An earlier revision that is still stored stays selected.
pub fn selection_after_deleted_revision(
    selected: Option<u32>,
    deleted: u32,
    latest: u32,
) -> Option<u32> {
    let still_there = selected.is_some_and(|n| n > 0 && n != deleted && n <= latest);
    if still_there {
        return selected;
    }
    if latest == 0 {
        None
    } else {
        Some(latest)
    }
}

/// `GET /api/review` answered 404 for `asked`: the pinned revision (or base) no longer exists.
/// Unless the selection already moved on, drop the pin so the next poll shows the latest.
/// Returns false when there was nothing pinned, so a real 404 still surfaces.
pub fn retarget_missing_revision(feed: &mut ReviewFeedState, asked: ReviewQuery) -> bool {
    if asked.rev.is_none() && asked.base.is_none() {
        return false;
    }
    if feed.query == asked {
        feed.query.rev = None;
        feed.query.base = None;
        if feed.query.scope == DiffScope::SinceRev {
            feed.query.scope = DiffScope::Cumulative;
        }
    }
    feed.etag_seen.clear();
    feed.query_dirty = true;
    true
}

/// Point the feed at the revision that should be on screen after a delete,
/// and drop a projection that still describes the deleted revision.
pub fn apply_deleted_revision(feed: &mut ReviewFeedState, deleted: u32, latest: u32) {
    feed.query.rev = selection_after_deleted_revision(feed.query.rev, deleted, latest);
    if feed.query.base.is_some_and(|b| b == deleted || b > latest) {
        feed.query.base = None;
        if feed.query.scope == DiffScope::SinceRev {
            feed.query.scope = DiffScope::Cumulative;
        }
    }
    feed.etag_seen.clear();
    feed.query_dirty = true;
    let Some(view) = feed.projection.as_mut() else {
        return;
    };
    view.history.retain(|h| h.rev != deleted && h.rev <= latest);
    let showing_deleted = view.revision == deleted || view.revision > latest || latest == 0;
    if latest == 0 || view.history.is_empty() {
        view.history.clear();
        view.revision = 0;
        view.files.clear();
        view.stats = DiffStatsDto::default();
    } else if showing_deleted {
        view.revision = latest;
        view.files.clear();
        view.stats = DiffStatsDto::default();
    }
}

pub fn post_reject_async(
    revision: u32,
    reason: String,
    hunk_ids: Vec<String>,
    constraint: Option<(ConstraintKind, String)>,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-reject".into())
        .spawn(move || {
            let constraint_val = constraint.map(|(kind, text)| {
                serde_json::json!({
                    "kind": kind,
                    "text": text,
                })
            });
            let body = serde_json::json!({
                "revision": revision,
                "reason": reason,
                "hunk_ids": hunk_ids,
                "constraint": constraint_val,
            });
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(REVIEW_REJECT_PATH)).timeout(Duration::from_millis(2500)),
                &body,
            ) {
                Ok(resp) => ReviewMutationOutcome::Rejected(Box::new(decided(
                    resp,
                    format!("Rejected rev {revision} - feedback sent to agent"),
                ))),
                // Control's reason (`not_proposed`, ...) reaches the person (#985 m2).
                Err(ureq::Error::Status(409, resp)) => conflict_outcome(
                    "Reject",
                    resp.into_json::<serde_json::Value>().unwrap_or_default(),
                ),
                Err(ureq::Error::Status(code, resp)) => {
                    let body = resp.into_json::<serde_json::Value>().unwrap_or_default();
                    match body["error"].as_str().filter(|e| !e.is_empty()) {
                        Some(e) => ReviewMutationOutcome::ToastErr(format!(
                            "Reject failed (HTTP {code}): {e}"
                        )),
                        None => {
                            ReviewMutationOutcome::ToastErr(format!("Reject failed (HTTP {code})"))
                        }
                    }
                }
                Err(_) => ReviewMutationOutcome::ToastErr("Reject failed (surface offline)".into()),
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

pub fn post_add_constraint_async(
    kind: ConstraintKind,
    text: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-constraint-add".into())
        .spawn(move || {
            let body = serde_json::json!({
                "kind": kind,
                "text": text,
            });
            let _held = crate::endpoints::hold();
            let outcome = match crate::human_key::send_json(
                ureq::post(&surface(CONSTRAINTS_PATH)).timeout(Duration::from_millis(2000)),
                &body,
            ) {
                Ok(_) => ReviewMutationOutcome::ToastOk("Constraint applied to IR & agent".into()),
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Add constraint failed (HTTP {code})"))
                }
                Err(_) => ReviewMutationOutcome::ToastErr(
                    "Add constraint failed (surface offline)".into(),
                ),
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

pub fn delete_constraint_async(
    id: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-constraint-del".into())
        .spawn(move || {
            let _held = crate::endpoints::hold();
            let url = format!("{}/{}", surface(CONSTRAINTS_PATH), percent_encode(&id));
            let outcome = match crate::human_key::call(
                ureq::delete(&url).timeout(Duration::from_millis(2000)),
            ) {
                Ok(_) => ReviewMutationOutcome::ToastOk(format!("Retired constraint {id}")),
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Retire failed (HTTP {code})"))
                }
                Err(_) => ReviewMutationOutcome::ToastErr("Retire failed (surface offline)".into()),
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

pub fn post_create_snapshot_async(
    note: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-snap-add".into())
        .spawn(move || {
            let body = serde_json::json!({ "note": note });
            let _held = crate::endpoints::hold();
            let outcome = match ureq::post(&surface(SNAPSHOTS_PATH))
                .timeout(Duration::from_millis(3000))
                .send_json(body)
            {
                Ok(_) => ReviewMutationOutcome::ToastOk("Snapshot created".into()),
                Err(ureq::Error::Status(code, _)) => {
                    ReviewMutationOutcome::ToastErr(format!("Snapshot failed (HTTP {code})"))
                }
                Err(_) => {
                    ReviewMutationOutcome::ToastErr("Snapshot failed (surface offline)".into())
                }
            };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

pub fn post_restore_snapshot_async(
    id: String,
    dirty: Arc<AtomicBool>,
    inbox: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
) {
    std::thread::Builder::new()
        .name("petard-review-snap-restore".into())
        .spawn(move || {
            let _held = crate::endpoints::hold();
            let url = format!(
                "{}/{}/restore",
                surface(SNAPSHOTS_PATH),
                percent_encode(&id)
            );
            let outcome =
                match crate::human_key::call(ureq::post(&url).timeout(Duration::from_millis(4000)))
                {
                    Ok(_) => ReviewMutationOutcome::ToastOk(format!("Restored snapshot {id}")),
                    Err(ureq::Error::Status(409, _)) => ReviewMutationOutcome::ToastErr(
                        "Cannot restore snapshot while live target is attached (409)".into(),
                    ),
                    Err(ureq::Error::Status(code, _)) => {
                        ReviewMutationOutcome::ToastErr(format!("Restore failed (HTTP {code})"))
                    }
                    Err(_) => {
                        ReviewMutationOutcome::ToastErr("Restore failed (surface offline)".into())
                    }
                };
            push_outcome(&inbox, Some(&dirty), outcome);
        })
        .ok();
}

/// Deterministic 12-char lowercase hex content hash over `path` + every hunk line's kind and
/// text (both sides, so pure-deletion hunks stay distinct). Matches the FNV-1a 64-bit contract in
/// `docs/host-surface-api.md`.
#[cfg(test)]
pub fn hunk_content_id(path: &str, lines: &[DiffLineDto]) -> String {
    hunk_content_id_nth(path, lines, 0)
}

/// [`hunk_content_id`] of the `nth` repeat of the same lines in one file (#985 m3):
/// `"\0#" + nth` is hashed after the lines for `nth > 0`.
#[cfg(test)]
pub fn hunk_content_id_nth(path: &str, lines: &[DiffLineDto], nth: u32) -> String {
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
    if nth > 0 {
        feed_bytes(format!("\0#{nth}").as_bytes());
    }

    let full = format!("{hash:016x}");
    full[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decision petard-host refused (401) or never got is not reported as plain success.
    #[test]
    fn undelivered_review_feedback_is_reported() {
        use serde_json::json;
        assert_eq!(
            undelivered_reason(&json!({ "ok": true })),
            Some("no delivery report from petard-control".into())
        );
        assert!(undelivered_reason(&serde_json::Value::Null).is_some());
        assert_eq!(
            undelivered_reason(&json!({ "host_feedback": { "delivered": true, "status": 200 } })),
            None
        );
        assert_eq!(
            undelivered_reason(&json!({ "host_feedback": { "delivered": false, "status": 401 } })),
            Some("host HTTP 401".into())
        );
        assert_eq!(
            undelivered_reason(&json!({
                "host_feedback": { "delivered": false, "status": 409, "reason": "project_mismatch" }
            })),
            Some("host HTTP 409: project_mismatch".into())
        );
        assert_eq!(
            undelivered_reason(&json!({
                "host_feedback": { "delivered": false, "error": "timed out" }
            })),
            Some("timed out".into())
        );
    }

    #[test]
    fn provenance_parses_the_resolution_from_control() {
        let v: ProjectionProvenanceDto = serde_json::from_str(
            r#"{"summary":"s","resolution":{"cause":"c","ground_truth":"g","before_after":["a"],"ruled_out":[],"notes":"n"}}"#,
        )
        .unwrap();
        let r = v.resolution.unwrap();
        assert_eq!((r.cause.as_str(), r.ground_truth.as_str()), ("c", "g"));
        assert_eq!(r.before_after, vec!["a".to_string()]);
        let old: ProjectionProvenanceDto = serde_json::from_str(r#"{"summary":"s"}"#).unwrap();
        assert!(old.resolution.is_none());
    }

    const REV3_JSON: &str = include_str!("../../fixtures/review/projection-rev3.json");
    const REV3_DELTA_JSON: &str = include_str!("../../fixtures/review/projection-rev3-delta.json");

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

    #[test]
    fn review_query_url_encodes_scope_rev_and_etag() {
        let q = ReviewQuery {
            scope: DiffScope::Delta,
            rev: Some(3),
            base: Some(2),
        };
        let url = q.build_url(Some("3:proposed:a94f1c2e7b08"));
        assert!(url.contains("scope=delta"));
        assert!(url.contains("&rev=3"));
        assert!(url.contains("&base=2"));
        assert!(url.contains("&etag=3%3Aproposed%3Aa94f1c2e7b08"));
    }

    fn view_of(rev: u32, history: &[u32], path: &str) -> ProjectionViewDto {
        ProjectionViewDto {
            revision: rev,
            status: ProjectionStatus::Evolving,
            stats: DiffStatsDto {
                files: 6,
                ..DiffStatsDto::default()
            },
            files: vec![DiffFileDto {
                path: path.into(),
                ..DiffFileDto::default()
            }],
            history: history
                .iter()
                .map(|n| RevisionBriefDto {
                    rev: *n,
                    ..RevisionBriefDto::default()
                })
                .collect(),
            ..ProjectionViewDto::default()
        }
    }

    #[test]
    fn selection_follows_the_new_latest_and_clears_when_none_remain() {
        assert_eq!(selection_after_deleted_revision(Some(5), 5, 4), Some(4));
        assert_eq!(selection_after_deleted_revision(Some(3), 5, 4), Some(3));
        assert_eq!(selection_after_deleted_revision(Some(5), 5, 0), None);
        assert_eq!(selection_after_deleted_revision(None, 5, 4), Some(4));
        assert_eq!(selection_after_deleted_revision(None, 1, 0), None);
    }

    #[test]
    fn a_404_for_a_deleted_revision_falls_back_to_the_latest() {
        let pinned = ReviewQuery {
            scope: DiffScope::SinceRev,
            rev: Some(5),
            base: Some(3),
        };
        let mut feed = ReviewFeedState {
            query: pinned,
            etag_seen: "5:proposed:abc".into(),
            ..ReviewFeedState::default()
        };
        assert!(retarget_missing_revision(&mut feed, pinned));
        assert_eq!(feed.query.rev, None);
        assert_eq!(feed.query.base, None);
        assert_eq!(feed.query.scope, DiffScope::Cumulative);
        assert!(feed.query_dirty);
        assert!(feed.etag_seen.is_empty());

        // The in-app delete already moved the selection: keep it, just poll again.
        let mut moved = ReviewFeedState {
            query: ReviewQuery {
                rev: Some(4),
                ..ReviewQuery::default()
            },
            ..ReviewFeedState::default()
        };
        assert!(retarget_missing_revision(&mut moved, pinned));
        assert_eq!(moved.query.rev, Some(4));
        assert!(moved.query_dirty);

        // Nothing pinned: a 404 is a real error.
        let mut latest = ReviewFeedState::default();
        assert!(!retarget_missing_revision(
            &mut latest,
            ReviewQuery::default()
        ));
        assert!(!latest.query_dirty);
    }

    #[test]
    fn deleting_the_selected_revision_drops_its_diff_and_points_at_the_new_latest() {
        let mut feed = ReviewFeedState {
            projection: Some(view_of(5, &[1, 5], ".env.example")),
            query: ReviewQuery {
                rev: Some(5),
                ..ReviewQuery::default()
            },
            etag_seen: "5:evolving:abc".into(),
            ..ReviewFeedState::default()
        };
        apply_deleted_revision(&mut feed, 5, 4);
        assert_eq!(feed.query.rev, Some(4));
        assert!(feed.query_dirty);
        assert!(feed.etag_seen.is_empty());
        let view = feed.projection.expect("projection");
        assert_eq!(view.revision, 4);
        assert!(view.files.is_empty());
        assert_eq!(view.stats.files, 0);
        assert_eq!(
            view.history.iter().map(|h| h.rev).collect::<Vec<_>>(),
            vec![1]
        );
        assert!(shows_stored_revision_diff(&view));
    }

    #[test]
    fn deleting_the_last_revision_clears_the_diff_and_file_list() {
        let mut feed = ReviewFeedState {
            projection: Some(view_of(5, &[5], ".env.example")),
            query: ReviewQuery {
                rev: Some(5),
                ..ReviewQuery::default()
            },
            ..ReviewFeedState::default()
        };
        apply_deleted_revision(&mut feed, 5, 0);
        assert_eq!(feed.query.rev, None);
        let view = feed.projection.expect("projection");
        assert!(view.history.is_empty());
        assert!(view.files.is_empty());
        assert_eq!(view.revision, 0);
        assert_eq!(view.stats.files, 0);
        assert!(!shows_stored_revision_diff(&view));

        // #985 m5: the working tree's live diff before the first proposal is shown (Force
        // approve works on it); a revision 0 with no change is not.
        let live = view_of(0, &[], ".env.example");
        assert!(shows_stored_revision_diff(&live));
        let mut empty = live.clone();
        empty.files.clear();
        assert!(!shows_stored_revision_diff(&empty));
    }

    /// #985 m3: the n-th repeat of a hunk's lines hashes `"\0#n"` too, as control does.
    #[test]
    fn repeated_hunks_hash_their_occurrence() {
        let lines = vec![DiffLineDto {
            kind: DiffLineKind::Add,
            old_line: None,
            new_line: Some(3),
            text: "x".into(),
            spans: vec![],
        }];
        let first = hunk_content_id("a.c", &lines);
        assert_eq!(first, hunk_content_id_nth("a.c", &lines, 0));
        let second = hunk_content_id_nth("a.c", &lines, 1);
        assert_ne!(first, second);
        assert_ne!(second, hunk_content_id_nth("a.c", &lines, 2));
        assert_eq!(second.len(), 12);
    }

    /// #986: a revision the person discarded hunks of is `superseded`; a status this build
    /// does not know is `Unknown` (never Superseded), so the view still loads and every
    /// other revision keeps its own status.
    #[test]
    fn superseded_and_unknown_statuses_load_apart() {
        let s: ProjectionStatus = serde_json::from_str("\"superseded\"").unwrap();
        assert_eq!(s, ProjectionStatus::Superseded);
        let s: ProjectionStatus = serde_json::from_str("\"archived_by_a_newer_control\"").unwrap();
        assert_eq!(s, ProjectionStatus::Unknown);
        let view: ProjectionViewDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "revision": 3,
            "status": "proposed",
            "history": [
                { "rev": 1, "status": "needs_revision" },
                { "rev": 2, "status": "superseded" },
                { "rev": 3, "status": "proposed" },
                { "rev": 4, "status": "some_future_status" },
            ],
        }))
        .expect("a view with an unknown status still loads");
        let statuses: Vec<ProjectionStatus> = view.history.iter().map(|h| h.status).collect();
        assert_eq!(
            statuses,
            [
                ProjectionStatus::NeedsRevision,
                ProjectionStatus::Superseded,
                ProjectionStatus::Proposed,
                ProjectionStatus::Unknown,
            ]
        );
        assert_eq!(view.status, ProjectionStatus::Proposed);
        assert_eq!(
            serde_json::to_string(&ProjectionStatus::Superseded).unwrap(),
            "\"superseded\""
        );
    }

    #[test]
    fn legacy_exported_status_reads_back_as_approved() {
        let s: ProjectionStatus = serde_json::from_str("\"exported\"").unwrap();
        assert_eq!(s, ProjectionStatus::Approved);
    }

    /// Signs `body` as `send_json` does and returns what control stores for it.
    fn signed_and_stored(url: &str, target: &str, body: &serde_json::Value) -> serde_json::Value {
        let bytes = serde_json::to_vec(body).unwrap();
        let req = crate::human_key::sign_with(
            &crate::human_sig::test_keys::human(),
            ureq::post(url),
            &bytes,
        );
        crate::human_sig::stored_approval(
            "POST",
            target,
            &String::from_utf8(bytes).unwrap(),
            |name| req.header(name).map(str::to_string),
        )
    }

    /// #782: the approve the app signs names the project, the revision and the fingerprint
    /// of the tree on screen, and the signed request is one petard-host can check
    /// for exactly that tree.
    #[test]
    fn approve_signs_the_fingerprint_of_the_tree_on_screen() {
        let human = crate::human_sig::Verifier::new(Some(&crate::human_sig::public_key_hex(
            &crate::human_sig::test_keys::human(),
        )));
        let frozen = "a".repeat(64);
        let live = "b".repeat(64);
        let mut view = ProjectionViewDto {
            project_id: "p1".into(),
            revision: 3,
            status: ProjectionStatus::Proposed,
            tree_hash: "5fbd6dc6aa6b".into(),
            tree_sha256: frozen.clone(),
            frozen: true,
            history: vec![RevisionBriefDto {
                rev: 3,
                status: ProjectionStatus::Proposed,
                tree_sha256: Some(frozen.clone()),
                ..RevisionBriefDto::default()
            }],
            ..ProjectionViewDto::default()
        };

        let shown = ShownTree::of(&view);
        let body = shown.approve_body(3, Some("lgtm")).unwrap();
        assert_eq!(body["project_id"], "p1");
        assert_eq!(body["revision"], 3);
        assert_eq!(body["tree_sha256"], frozen.as_str());
        assert_eq!(body["note"], "lgtm");
        let stored = signed_and_stored(
            "http://127.0.0.1:7410/api/review/approve",
            REVIEW_APPROVE_PATH,
            &body,
        );
        assert_eq!(
            human.verify_stored_approval(&stored, "p1", 3, &frozen),
            Ok(())
        );
        for (project, rev, tree) in [("p2", 3, &frozen), ("p1", 4, &frozen), ("p1", 3, &live)] {
            assert!(
                human
                    .verify_stored_approval(&stored, project, rev, tree)
                    .is_err(),
                "{project} {rev} {tree}"
            );
        }

        // A stale rev 3 whose screen shows the live diff: nothing is signed (neither the
        // live tree nor rev 3's frozen one, which is not on screen). Force approve first
        // shows rev 3's frozen diff; on that screen it signs the frozen tree.
        view.status = ProjectionStatus::Evolving;
        view.working_tree_dirty = true;
        view.frozen = false;
        view.tree_sha256 = live.clone();
        assert_eq!(ShownTree::of(&view).force_approve_body(3), None);
        assert_eq!(ShownTree::of(&view).approve_body(3, None), None);
        assert_eq!(crate::review::steer::signing_screen(&view), Some(Some(3)));
        assert!(crate::review::steer::force_approve_button_enabled(
            &view, false, false
        ));
        // The first click asks control for rev 3's frozen tree, whole.
        let mut feed = ReviewFeedState::default();
        feed.query.scope = DiffScope::Delta;
        show_full_change_set(&mut feed, Some(3));
        assert_eq!(
            (feed.query.rev, feed.query.scope, feed.query_dirty),
            (Some(3), DiffScope::Cumulative, true)
        );
        // Control answers with rev 3 as frozen: its status, its frozen fingerprint.
        view.status = ProjectionStatus::Proposed;
        view.frozen = true;
        view.tree_sha256 = frozen.clone();
        assert_eq!(crate::review::steer::signing_screen(&view), None);
        assert!(crate::review::steer::force_approve_button_enabled(
            &view, false, false
        ));
        let body = ShownTree::of(&view).force_approve_body(3).unwrap();
        assert_eq!(body["tree_sha256"], frozen.as_str());
        // Another revision's screen signs nothing for rev 3.
        let other = ProjectionViewDto {
            revision: 2,
            ..view.clone()
        };
        assert_eq!(ShownTree::of(&other).force_approve_body(3), None);

        // At revision 0 the working tree on screen is signed; it counts for revision 1.
        let working = ProjectionViewDto {
            project_id: "p1".into(),
            revision: 0,
            status: ProjectionStatus::Evolving,
            tree_sha256: live.clone(),
            ..ProjectionViewDto::default()
        };
        let body = ShownTree::of(&working).force_approve_body(0).unwrap();
        assert_eq!(body["revision"], 0);
        assert_eq!(body["tree_sha256"], live.as_str());
        let stored = signed_and_stored(
            "http://127.0.0.1:7410/api/review/force-approve",
            REVIEW_FORCE_APPROVE_PATH,
            &body,
        );
        assert_eq!(
            human.verify_stored_approval(&stored, "p1", 1, &live),
            Ok(())
        );

        // A control that reports no fingerprint gets no approval at all.
        let blind = ProjectionViewDto {
            tree_sha256: String::new(),
            history: vec![RevisionBriefDto {
                rev: 3,
                ..RevisionBriefDto::default()
            }],
            ..view
        };
        assert_eq!(ShownTree::of(&blind).approve_body(3, None), None);
        assert_eq!(ShownTree::of(&working).approve_body(3, None), None);
    }

    /// #782: only the whole change set is signed. A delta (or since-rev) screen shows part
    /// of it, so Approve and Force approve first switch to cumulative scope; a revision
    /// whose frozen files no longer match its recorded fingerprint is never signed.
    #[test]
    fn signing_needs_the_whole_change_set_on_screen() {
        use crate::review::steer::signing_screen;
        let sha = "c".repeat(64);
        let mut view = ProjectionViewDto {
            project_id: "p1".into(),
            revision: 3,
            status: ProjectionStatus::Proposed,
            tree_sha256: sha.clone(),
            frozen: true,
            scope: DiffScope::Delta,
            ..ProjectionViewDto::default()
        };
        for scope in [DiffScope::Delta, DiffScope::SinceRev] {
            view.scope = scope;
            assert_eq!(
                ShownTree::of(&view).approve_body(3, None),
                None,
                "{scope:?}"
            );
            assert_eq!(
                ShownTree::of(&view).force_approve_body(3),
                None,
                "{scope:?}"
            );
            assert_eq!(signing_screen(&view), Some(Some(3)), "{scope:?}");
        }
        let mut feed = ReviewFeedState::default();
        feed.query.scope = DiffScope::Delta;
        feed.query.base = Some(1);
        show_full_change_set(&mut feed, Some(3));
        assert_eq!(
            (feed.query.rev, feed.query.scope, feed.query.base),
            (Some(3), DiffScope::Cumulative, None)
        );
        view.scope = DiffScope::Cumulative;
        assert_eq!(signing_screen(&view), None);
        assert!(ShownTree::of(&view).approve_body(3, None).is_some());

        // The working tree (revision 0) in delta scope: show it whole, still live.
        let mut working = ProjectionViewDto {
            revision: 0,
            tree_sha256: sha.clone(),
            scope: DiffScope::Delta,
            ..ProjectionViewDto::default()
        };
        assert_eq!(ShownTree::of(&working).force_approve_body(0), None);
        assert_eq!(signing_screen(&working), Some(None));
        working.scope = DiffScope::Cumulative;
        assert!(ShownTree::of(&working).force_approve_body(0).is_some());

        // Tampered: nothing is signed, and no screen would make it signable.
        view.tree_tampered = true;
        assert_eq!(ShownTree::of(&view).approve_body(3, None), None);
        assert_eq!(signing_screen(&view), None);

        // Control's view JSON carries the fields the rule reads, and a file's mode.
        let json = serde_json::json!({
            "project_id": "p1", "revision": 3, "status": "proposed", "etag": "e",
            "tree_hash": "h", "tree_sha256": sha, "frozen": true, "tree_tampered": true,
            "scope": "cumulative",
            "files": [{"path": "src/ln.c", "change_kind": "added", "mode": "120000"}],
        });
        let parsed: ProjectionViewDto = serde_json::from_value(json).unwrap();
        assert!(parsed.frozen && parsed.tree_tampered);
        assert_eq!(parsed.files[0].mode.as_deref(), Some("120000"));
    }

    /// #782 migration: an approval control cannot show as signed is offered for review and
    /// approval again (in neutral words: it may be forged).
    #[test]
    fn an_unsigned_approval_offers_approve_again() {
        let tip = crate::review::steer::UNSIGNED_APPROVAL_TIP;
        assert!(tip.contains("no valid signature") && tip.contains("Review the diff"));
        assert!(!tip.contains("before approvals were signed"), "{tip}");
        use crate::review::steer::approval_unsigned;
        let mut view = ProjectionViewDto {
            project_id: "p1".into(),
            revision: 2,
            status: ProjectionStatus::Approved,
            history: vec![RevisionBriefDto {
                rev: 2,
                status: ProjectionStatus::Approved,
                signed: Some(false),
                ..RevisionBriefDto::default()
            }],
            ..ProjectionViewDto::default()
        };
        assert!(approval_unsigned(&view));
        let row: serde_json::Value = serde_json::from_str(
            r#"{"rev":2,"status":"approved","summary":"","at_ms":0,"additions":0,"deletions":0,"signed":false}"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_value::<RevisionBriefDto>(row).unwrap(),
            view.history[0]
        );
        view.history[0].signed = Some(true);
        assert!(!approval_unsigned(&view));
    }

    /// #986: a discard is signed only for the whole frozen change set on screen, and names
    /// the project, the revision and the exact ids.
    #[test]
    fn a_discard_body_needs_the_whole_frozen_change_set() {
        let shown = ShownTree {
            project_id: "p1".into(),
            revision: 3,
            tree_hash: "th".into(),
            tree_sha256: "e".repeat(64),
            frozen: true,
            whole: true,
            tampered: false,
        };
        let ids = vec!["a1b2c3d4e5f6".to_string(), "f-0123456789ab".to_string()];
        assert_eq!(
            shown.discard_body(3, &ids, Some("not this")).unwrap(),
            serde_json::json!({ "project_id": "p1", "revision": 3, "tree_sha256": "e".repeat(64),
                                "hunk_ids": ids, "note": "not this" })
        );
        assert!(
            shown.discard_body(2, &ids, None).is_none(),
            "another revision"
        );
        assert!(shown.discard_body(3, &[], None).is_none(), "no ids");
        for broken in [
            ShownTree {
                whole: false,
                ..shown.clone()
            },
            ShownTree {
                frozen: false,
                ..shown.clone()
            },
            ShownTree {
                tampered: true,
                ..shown.clone()
            },
        ] {
            assert!(broken.discard_body(3, &ids, None).is_none(), "{broken:?}");
        }
    }

    #[test]
    fn a_refused_discard_says_what_to_do_next() {
        let r = |reason: &str| discard_refusal(409, &serde_json::json!({ "reason": reason }));
        assert!(r("stale").contains("no longer the latest"));
        assert!(r("drifted").contains("restored every file"));
        assert!(r("agent_turn_running").contains("Stop the agent"));
        assert!(r("empty_diff").contains("Reject"));
        assert!(r("tree_changed").contains("Review it again"));
        assert!(r("base_unverified").contains("no verified base commit"));
        // Control's ids and wording never show raw: a sentence, naming the files it gives.
        let unknown = discard_refusal(
            400,
            &serde_json::json!({ "reason": "unknown_hunk", "error": "no such hunk" }),
        );
        assert!(
            unknown.contains("no longer holds one of the checked changes")
                && !unknown.contains("unknown_hunk"),
            "{unknown}"
        );
        let swapped = discard_refusal(
            409,
            &serde_json::json!({
                "reason": "not_discardable",
                "error": "a directory and a link swap places here; nothing was discarded",
                "paths": ["src/t.h"],
            }),
        );
        assert!(
            swapped.contains("src/t.h cannot be put back here")
                && swapped.contains("a directory and a link swap places here")
                && swapped.contains("Uncheck it")
                && !swapped.contains("not_discardable"),
            "{swapped}"
        );
        let twins = discard_refusal(
            400,
            &serde_json::json!({
                "reason": "ambiguous_hunk", "error": "identical hunks share these ids",
                "ids": ["00e2e0000002"], "paths": ["src/a.c"],
            }),
        );
        assert!(
            twins.contains("two changes in src/a.c are identical")
                && twins.contains("Reject the revision")
                && !twins.contains("ambiguous_hunk"),
            "{twins}"
        );
        assert_eq!(
            discard_refusal(
                400,
                &serde_json::json!({ "reason": "newer_reason", "error": "no such thing" })
            ),
            "Discard refused: newer_reason: no such thing"
        );
        assert_eq!(
            discard_refusal(500, &serde_json::json!({})),
            "Discard refused: HTTP 500"
        );
    }
}
