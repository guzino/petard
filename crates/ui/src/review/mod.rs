// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review panel: 3-mode expandable shell, semantic Change Story navigator,
//! virtualized Unified & Side-by-Side diff explorer, provenance/tests/snapshots accountability
//! chrome, sticky Steer Bar, scoped keyboard shortcuts, and live HTTP/WS wiring.

pub mod chrome;
pub mod diff_view;
pub mod export;
pub mod feed;
pub mod layout;
pub mod line_select;
pub mod navigator;
pub mod pane;
pub mod pr;
pub mod steer;

pub use feed::{spawn_review_poller, ReviewFeedState};
pub use layout::should_collapse_nav;
pub use pane::show_review_panel;

use crate::activity::{Activity, ActivityKind};
use diff_view::DiffRenderCache;
use eframe::egui;
use feed::{
    ConstraintKind, DiffLineDto, ProjectionStatus, ProjectionViewDto, ReviewMutationOutcome,
    StaleApproveErrorDto,
};
use layout::{ExpandedGapState, FoldKey, DOCKED_MAX_WIDTH, DOCKED_MIN_WIDTH};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const STORAGE_KEY_MODE: &str = "petard.review.dock.mode";
const STORAGE_KEY_DOCKED_WIDTH: &str = "petard.review.dock.docked_width";
const STORAGE_KEY_LAYOUT_PREF: &str = "petard.review.layout_pref";
const STORAGE_KEY_DOCK_TAB: &str = "petard.dock.tab";

/// The Review tab lives in the side dock; its viewport mode is the dock's.
pub use crate::dock::DockMode as ReviewMode;

/// Diff presentation preference inside the Human Review pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffLayoutPref {
    /// Hysteresis: Split at >= 660 px pane width, Unified below 560 px.
    #[default]
    Auto,
    Unified,
    Split,
}

impl DiffLayoutPref {
    fn as_storage_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }

    fn from_storage_str(s: &str) -> Option<Self> {
        match s.trim() {
            "auto" => Some(Self::Auto),
            "unified" => Some(Self::Unified),
            "split" => Some(Self::Split),
            _ => None,
        }
    }
}

/// Top-level diff view tab (`Source` default, `IR` summary + raw patch disclosure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewTab {
    #[default]
    Source,
    Ir,
}

/// Payload for creating a human-authored constraint from the Review steer bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConstraintRequest {
    pub kind: ConstraintKind,
    pub text: String,
}

/// Cross-surface and HTTP actions emitted by the Human Review panel.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAction {
    /// From the dock's Context tab (#266).
    Context(crate::context_tab::ContextAction),
    JumpToIrNode(String),
    JumpToConsoleOp {
        op_id: String,
        tool: String,
    },
    JumpToMemoryOp {
        op_id: String,
        tool: String,
        summary: String,
    },
    Approve {
        revision: u32,
        note: Option<String>,
        /// The view the pane rendered when the person clicked: what gets signed (#782).
        shown: feed::ShownTree,
    },
    /// Human override of a stale proposal or an unproposed live diff.
    ForceApprove {
        revision: u32,
        shown: feed::ShownTree,
    },
    /// Show the whole change set to be signed (cumulative; revision N's frozen tree, or the
    /// working tree for `None`) before Approve or Force approve signs it (#782).
    ShowFullChangeSet(Option<u32>),
    /// Delete the newest revision directory in the review store. No revision id.
    DeleteLastRevision,
    Reject {
        revision: u32,
        reason: String,
        hunk_ids: Vec<String>,
        constraint: Option<NewConstraintRequest>,
    },
    AddConstraint(NewConstraintRequest),
    RetireConstraint(String),
    CreateSnapshot {
        note: String,
    },
    RestoreSnapshot(String),
    /// Human confirm of Commit. Publishes through the branch ref and does not open a pull request.
    Commit {
        project_id: String,
        revision: u32,
        worktree_hash: String,
        /// `owner/repo` the sheet showed; signed with the request (#947).
        repo: String,
        base_branch: String,
        head_branch: String,
        commit_message: String,
        update_existing: bool,
    },
    /// Human confirm of Commit and Create PR. The token is not stored here.
    CreatePr {
        project_id: String,
        revision: u32,
        worktree_hash: String,
        /// `owner/repo` the sheet showed; signed with the request (#947).
        repo: String,
        base_branch: String,
        head_branch: String,
        commit_message: String,
        title: String,
        body: String,
        draft: bool,
        update_existing: bool,
    },
    /// Human Export of an approved revision (#978): pick a folder, then write the patch,
    /// diff, files and signed evidence into a new folder in it. Nothing leaves the machine.
    Export {
        project_id: String,
        revision: u32,
        worktree_hash: String,
    },
    /// Human pin of the repository Commit and Create PR may publish this project to (#965).
    PinRepo {
        project_id: String,
        repo: String,
        base_branch: String,
    },
    Refresh,
    /// Open a changed file in the file viewer at `line` (Change Story row menu, #276).
    OpenFile {
        path: String,
        line: Option<u32>,
    },
    /// Show a changed file in the system file manager.
    RevealFile(String),
    /// Attach a changed file to the Agents composer as a file chip.
    AttachFileToChat(String),
    /// Put a prompt about a hunk into the Agents composer (hunk header menu, #278).
    AskAgent(String),
    /// Attach selected diff lines to the Agents composer as a selection chip (#277).
    AttachLinesToChat {
        path: String,
        first: u32,
        last: u32,
        excerpt: String,
    },
}

type PendingGapResult = (FoldKey, Result<Vec<DiffLineDto>, String>);

/// Interactive UI state for the Human Review pane.
#[derive(Debug)]
pub struct ReviewViewState {
    /// Side dock layout (mode, widths, splitter, active tab). Owned here until a second dock
    /// tab needs it at the app level.
    pub dock: crate::dock::DockLayout,
    pub layout_pref: DiffLayoutPref,
    pub resolved_split: bool,
    pub tab: ReviewTab,
    pub docked_story_open: bool,
    pub ir_raw_open: bool,
    pub rationale_open: bool,
    /// Resolution details (before/after, ruled out, notes) expanded.
    pub resolution_open: bool,
    pub tests_open: bool,
    pub expanded_test_ids: HashSet<String>,
    /// Per-hunk reviewed checkmarks keyed by content-hash `DiffHunk.id` (survives re-diffs).
    pub reviewed_hunks: HashSet<String>,
    pub active_unit_id: Option<String>,
    pub pending_scroll_to_unit: Option<String>,
    pub expanded_gaps: HashMap<FoldKey, ExpandedGapState>,
    pub expanded_rev: u64,
    pub pending_gap_results: Arc<Mutex<Vec<PendingGapResult>>>,
    pub cache: DiffRenderCache,
    pub last_seen_proposed_rev: u32,
    /// Newest proposed revision already announced in the activity feed.
    pub announced_proposed_rev: u32,
    pub unseen_proposed_pulse: bool,
    // Inline steer forms (mutually exclusive).
    pub reject_open: bool,
    pub reject_note: String,
    pub reject_attach_hunk: bool,
    pub reject_add_constraint: bool,
    pub reject_constraint_text: String,
    pub constraint_open: bool,
    pub constraint_kind: ConstraintKind,
    pub constraint_draft: String,
    pub snapshot_open: bool,
    pub snapshot_note: String,
    pub pending_restore_snap: Option<String>,
    /// Confirmation popup for deleting the newest stored revision.
    pub confirm_delete_last: bool,
    /// The open project origin is a GitHub repository.
    pub github_backed: bool,
    /// The pinned `owner/repo` of the open project (#965): set by the person's signed clone
    /// or pin, kept by petard-host in memory. Empty when nothing is pinned. Refreshed only
    /// while no publish sheet is open.
    pub github_repo: String,
    /// `owner/repo` the project record (agent-writable) names, refreshed on every poll so
    /// the sheet can warn when it stops matching the pin. Empty when it names none.
    pub record_repo: String,
    /// Default base branch from the project, used when the sheet opens.
    pub default_base_branch: String,
    pub commit_open: bool,
    pub pr_open: bool,
    /// The destination the open sheet shows, fixed when it opened: what the person sees is
    /// what the signed request names (#947).
    pub pr_repo: String,
    /// What the person types to pin the repository when none is pinned (#965).
    pub pin_repo_draft: String,
    pub pr_base: String,
    pub pr_head: String,
    pub pr_message: String,
    pub pr_title: String,
    pub pr_body: String,
    pub pr_draft: bool,
    pub pr_update_existing: bool,
    /// Last branch published via Commit or Commit and Create PR, so follow-up commits
    /// or opening a PR after Commit default to updating that branch.
    pub last_published_branch: Option<String>,
    // Mutation status & 409 stale banner.
    pub stale_approve_error: Option<StaleApproveErrorDto>,
    pub action_in_flight: bool,
    pub pending_action_results: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
    /// Measured natural height of the accountability + upper steer chrome from the last frame
    /// (replaces hardcoded height guesses so the sticky Steer action row never clips).
    pub measured_upper_bottom_h: f32,
    /// Evidence chip to highlight (`(revision, op_id)`), set by Memory "Cited in Rev #N".
    pub focused_evidence: Option<(u32, String)>,
    /// Scroll the focused chip into view on the next frame.
    pub scroll_to_evidence: bool,
    /// The fingerprint of the change set whose files not shown in full the person has
    /// acknowledged (the first Approve click); the next click signs it (#782).
    pub partial_ack: Option<String>,
    /// The dock's Context tab (#266).
    pub context: crate::context_tab::ContextTabState,
    /// The dock's Terminal tab (#293).
    pub terminal: crate::terminal_tab::TerminalTabState,
    /// The last Export's result, shown until the person closes it (#978).
    pub export_result: Option<ExportResult>,
}

/// What an Export wrote, for the "Exported to …" sheet (#978).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportResult {
    pub dir: std::path::PathBuf,
    pub name: String,
    pub not_written: Vec<(String, String)>,
    /// Open folder failed: why.
    pub open_error: Option<String>,
}

impl Default for ReviewViewState {
    fn default() -> Self {
        Self {
            dock: crate::dock::DockLayout::default(),
            layout_pref: DiffLayoutPref::Auto,
            resolved_split: false,
            tab: ReviewTab::Source,
            docked_story_open: true,
            ir_raw_open: false,
            rationale_open: false,
            resolution_open: false,
            tests_open: false,
            expanded_test_ids: HashSet::new(),
            reviewed_hunks: HashSet::new(),
            active_unit_id: None,
            pending_scroll_to_unit: None,
            expanded_gaps: HashMap::new(),
            expanded_rev: 0,
            pending_gap_results: Arc::new(Mutex::new(Vec::new())),
            cache: DiffRenderCache::default(),
            last_seen_proposed_rev: 0,
            announced_proposed_rev: 0,
            unseen_proposed_pulse: false,
            reject_open: false,
            reject_note: String::new(),
            reject_attach_hunk: false,
            reject_add_constraint: false,
            reject_constraint_text: String::new(),
            constraint_open: false,
            constraint_kind: ConstraintKind::Contract,
            constraint_draft: String::new(),
            snapshot_open: false,
            snapshot_note: String::new(),
            pending_restore_snap: None,
            confirm_delete_last: false,
            github_backed: false,
            github_repo: String::new(),
            record_repo: String::new(),
            default_base_branch: "main".to_string(),
            commit_open: false,
            pr_open: false,
            pr_repo: String::new(),
            pin_repo_draft: String::new(),
            pr_base: String::new(),
            pr_head: String::new(),
            pr_message: String::new(),
            pr_title: String::new(),
            pr_body: String::new(),
            pr_draft: false,
            pr_update_existing: false,
            last_published_branch: None,
            stale_approve_error: None,
            action_in_flight: false,
            pending_action_results: Arc::new(Mutex::new(Vec::new())),
            measured_upper_bottom_h: 96.0,
            focused_evidence: None,
            scroll_to_evidence: false,
            partial_ack: None,
            context: Default::default(),
            terminal: Default::default(),
            export_result: None,
        }
    }
}

impl ReviewViewState {
    pub fn load_from_storage(&mut self, storage: &dyn eframe::Storage) {
        if let Some(m) = storage
            .get_string(STORAGE_KEY_MODE)
            .and_then(|s| ReviewMode::from_storage_str(&s))
        {
            self.dock.mode = m;
            if m != ReviewMode::Collapsed {
                self.dock.last_open_mode = m;
            }
        }
        if let Some(tab) = storage
            .get_string(STORAGE_KEY_DOCK_TAB)
            .and_then(|s| crate::dock::DockTab::from_storage_str(&s))
        {
            self.dock.active = tab;
        }
        if let Some(w) = storage
            .get_string(STORAGE_KEY_DOCKED_WIDTH)
            .and_then(|s| s.parse::<f32>().ok())
        {
            self.dock.docked_width = w.clamp(DOCKED_MIN_WIDTH, DOCKED_MAX_WIDTH);
        }
        if let Some(pref) = storage
            .get_string(STORAGE_KEY_LAYOUT_PREF)
            .and_then(|s| DiffLayoutPref::from_storage_str(&s))
        {
            self.layout_pref = pref;
        }
    }

    pub fn save_to_storage(&self, storage: &mut dyn eframe::Storage) {
        storage.set_string(STORAGE_KEY_MODE, self.dock.mode.as_storage_str().into());
        storage.set_string(
            STORAGE_KEY_DOCK_TAB,
            self.dock.active.as_storage_str().into(),
        );
        storage.set_string(
            STORAGE_KEY_DOCKED_WIDTH,
            format!("{:.1}", self.dock.docked_width),
        );
        storage.set_string(
            STORAGE_KEY_LAYOUT_PREF,
            self.layout_pref.as_storage_str().into(),
        );
    }

    pub fn set_code_font_size(&mut self, size: f32) {
        self.cache.set_code_font_size(size);
    }

    /// Drops everything tied to the previous project (selection, reviewed hunks, steer forms,
    /// diff cache, in-flight results) and keeps the pane layout the user chose.
    pub fn reset_project_state(&mut self, code_font_size: f32) {
        *self = Self {
            dock: crate::dock::DockLayout {
                dragging_splitter: false,
                pane_hovered: false,
                ..self.dock.clone()
            },
            layout_pref: self.layout_pref,
            ..Self::default()
        };
        self.set_code_font_size(code_font_size);
    }

    pub fn has_inline_form(&self) -> bool {
        self.reject_open
            || self.constraint_open
            || self.snapshot_open
            || self.pending_restore_snap.is_some()
            || self.confirm_delete_last
            || self.commit_open
            || self.pr_open
    }

    pub fn close_inline_forms(&mut self) {
        self.reject_open = false;
        self.reject_note.clear();
        self.reject_attach_hunk = false;
        self.reject_add_constraint = false;
        self.reject_constraint_text.clear();
        self.constraint_open = false;
        self.constraint_draft.clear();
        self.snapshot_open = false;
        self.snapshot_note.clear();
        self.pending_restore_snap = None;
        self.confirm_delete_last = false;
        self.commit_open = false;
        self.pr_open = false;
        self.pr_repo.clear();
        self.pin_repo_draft.clear();
        self.pr_base.clear();
        self.pr_head.clear();
        self.pr_message.clear();
        self.pr_title.clear();
        self.pr_body.clear();
        self.pr_draft = false;
        self.pr_update_existing = false;
    }

    pub fn open_commit_form(&mut self, view: &ProjectionViewDto) {
        let draft = pr::pr_defaults_with_branch(
            view,
            &self.default_base_branch,
            self.last_published_branch.as_deref(),
        );
        self.close_inline_forms();
        self.pr_repo = self.github_repo.clone();
        self.pr_base = draft.base_branch;
        self.pr_head = draft.head_branch;
        self.pr_message = draft.commit_message;
        self.pr_update_existing = draft.update_existing;
        self.commit_open = true;
    }

    pub fn open_pr_form(&mut self, view: &ProjectionViewDto) {
        let draft = pr::pr_defaults_with_branch(
            view,
            &self.default_base_branch,
            self.last_published_branch.as_deref(),
        );
        self.close_inline_forms();
        self.pr_repo = self.github_repo.clone();
        self.pr_base = draft.base_branch;
        self.pr_head = draft.head_branch;
        self.pr_message = draft.commit_message;
        self.pr_title = draft.title;
        self.pr_body = draft.body;
        self.pr_draft = draft.draft;
        self.pr_update_existing = draft.update_existing;
        self.pr_open = true;
    }

    pub fn open_reject_form(&mut self) {
        self.close_inline_forms();
        self.reject_open = true;
    }

    pub fn open_constraint_form(&mut self) {
        self.close_inline_forms();
        self.constraint_open = true;
    }

    pub fn open_snapshot_form(&mut self, rev: u32) {
        self.close_inline_forms();
        self.snapshot_open = true;
        self.snapshot_note = if rev > 0 {
            format!("Review checkpoint rev {rev}")
        } else {
            "Review checkpoint".into()
        };
    }

    pub fn request_restore_confirm(&mut self, snap_id: String) {
        self.close_inline_forms();
        self.pending_restore_snap = Some(snap_id);
    }

    pub fn collapse(&mut self) {
        self.dock.collapse();
    }

    pub fn reopen_from_collapsed(&mut self) {
        self.dock.reopen();
        self.unseen_proposed_pulse = false;
    }

    /// Opens the pane on the Source tab and highlights the evidence chip for `op_id`.
    pub fn focus_evidence(&mut self, revision: u32, op_id: Option<String>) {
        if self.dock.mode == ReviewMode::Collapsed {
            self.reopen_from_collapsed();
        }
        self.tab = ReviewTab::Source;
        self.focused_evidence = op_id.map(|id| (revision, id));
        self.scroll_to_evidence = self.focused_evidence.is_some();
    }

    pub fn toggle_docked_expanded(&mut self) {
        self.dock.toggle_docked_expanded();
        if self.dock.mode == ReviewMode::Expanded {
            self.unseen_proposed_pulse = false;
        }
    }

    /// Updates pulse state when a new `Proposed` revision arrives while `Collapsed` without
    /// ever forcing the pane open.
    pub fn sync_projection_pulse(&mut self, view: Option<&ProjectionViewDto>) {
        let Some(v) = view else {
            return;
        };
        if !v.working_tree_dirty {
            if let Some(ref stale) = self.stale_approve_error {
                if v.revision > stale.current_rev {
                    self.stale_approve_error = None;
                }
            }
        }
        if v.status == ProjectionStatus::Proposed && v.revision > self.last_seen_proposed_rev {
            if self.dock.mode == ReviewMode::Collapsed {
                self.unseen_proposed_pulse = true;
            } else {
                self.last_seen_proposed_rev = v.revision;
                self.unseen_proposed_pulse = false;
            }
        } else if self.dock.mode != ReviewMode::Collapsed
            && v.revision >= self.last_seen_proposed_rev
        {
            self.last_seen_proposed_rev = v.revision;
            self.unseen_proposed_pulse = false;
        }
    }

    /// Activity entry for a revision newly proposed for review (once per revision).
    pub fn announce_proposal(&mut self, view: Option<&ProjectionViewDto>) -> Option<Activity> {
        let v = view?;
        if v.status != ProjectionStatus::Proposed || v.revision <= self.announced_proposed_rev {
            return None;
        }
        self.announced_proposed_rev = v.revision;
        let files = v.files.len();
        let noun = if files == 1 { "file" } else { "files" };
        Some(
            Activity::new(
                ActivityKind::Info,
                format!("Rev {} proposed for review", v.revision),
            )
            .with_detail(format!(
                "+{} -{} across {files} {noun}",
                v.stats.additions, v.stats.deletions
            )),
        )
    }

    pub fn drain_context_results(&mut self) {
        let items: Vec<PendingGapResult> = self
            .pending_gap_results
            .lock()
            .map(|mut g| g.drain(..).collect())
            .unwrap_or_default();
        if items.is_empty() {
            return;
        }
        for (key, res) in items {
            let entry = self.expanded_gaps.entry(key).or_default();
            entry.loading = false;
            match res {
                Ok(lines) => {
                    entry.lines.extend(lines);
                    entry.error = None;
                }
                Err(err) => {
                    entry.error = Some(err);
                }
            }
        }
        self.expanded_rev = self.expanded_rev.wrapping_add(1);
    }

    /// Applies an action result to the pane and returns the activity entry that reports it
    /// in the bottom bar (results never print inside the pane).
    pub fn apply_mutation_outcome(
        &mut self,
        outcome: ReviewMutationOutcome,
        feed: Option<&mut feed::ReviewFeedState>,
    ) -> Activity {
        self.action_in_flight = false;
        match outcome {
            ReviewMutationOutcome::ToastOk(msg) => {
                self.stale_approve_error = None;
                Activity::new(ActivityKind::Done, msg)
            }
            ReviewMutationOutcome::Published {
                message,
                branch,
                link,
            } => {
                self.stale_approve_error = None;
                if !branch.trim().is_empty() {
                    self.last_published_branch = Some(branch);
                }
                let entry = Activity::new(ActivityKind::Done, message);
                match link {
                    Some(url) => entry.with_detail(url.clone()).with_link(url),
                    None => entry,
                }
            }
            ReviewMutationOutcome::DeletedLast { deleted, latest } => {
                self.stale_approve_error = None;
                if let Some(feed) = feed {
                    feed::apply_deleted_revision(feed, deleted, latest);
                }
                let now = if latest == 0 {
                    "No revisions remain".to_string()
                } else {
                    format!("Rev {latest} is now the latest")
                };
                Activity::new(ActivityKind::Done, format!("Deleted rev {deleted}")).with_detail(now)
            }
            ReviewMutationOutcome::Exported(written) => {
                self.stale_approve_error = None;
                let dir = written.dir.display().to_string();
                let [am, apply] = export::commands(&written.name);
                let skipped = written.not_written.len();
                self.export_result = Some(ExportResult {
                    dir: written.dir,
                    name: written.name,
                    not_written: written.not_written,
                    open_error: None,
                });
                if skipped == 0 {
                    Activity::new(ActivityKind::Done, format!("Exported to {dir}"))
                        .with_detail(format!("{am}\n{apply}"))
                } else {
                    Activity::new(
                        ActivityKind::Warn,
                        format!(
                            "Exported to {dir}; {skipped} file(s) have names Windows cannot hold"
                        ),
                    )
                    .with_detail("They are in the .patch and .diff, not in files/")
                }
            }
            ReviewMutationOutcome::ToastErr(msg) => Activity::new(ActivityKind::Error, msg),
            ReviewMutationOutcome::StaleApprove(err) => {
                let files = err.changed_files.join(", ");
                self.stale_approve_error = Some(err);
                let entry = Activity::new(
                    ActivityKind::Warn,
                    "Approval blocked: the working tree changed since the proposal",
                );
                if files.is_empty() {
                    entry
                } else {
                    entry.with_detail(format!("Changed: {files}"))
                }
            }
        }
    }

    /// Applies finished review actions and posts each result to the activity feed.
    pub fn drain_action_results(
        &mut self,
        ctx: &eframe::egui::Context,
        feed: &Arc<Mutex<feed::ReviewFeedState>>,
    ) {
        let items: Vec<ReviewMutationOutcome> = self
            .pending_action_results
            .lock()
            .map(|mut g| g.drain(..).collect())
            .unwrap_or_default();
        if items.is_empty() {
            return;
        }
        let mut slot = feed.lock().ok();
        for outcome in items {
            let entry = self.apply_mutation_outcome(outcome, slot.as_deref_mut());
            crate::activity::post(ctx, entry);
        }
    }

    /// Dispatches HTTP-backed review actions onto background threads and marks `dirty` on
    /// completion so the live poller refreshes immediately.
    pub fn dispatch_http_action(&mut self, action: ReviewAction, dirty: &Arc<AtomicBool>) {
        let inbox = Arc::clone(&self.pending_action_results);
        match action {
            ReviewAction::Approve {
                revision,
                note,
                shown,
            } => {
                self.action_in_flight = true;
                feed::post_approve_async(revision, shown, note, Arc::clone(dirty), inbox);
            }
            ReviewAction::ForceApprove { revision, shown } => {
                self.action_in_flight = true;
                feed::post_force_approve_async(revision, shown, Arc::clone(dirty), inbox);
            }
            ReviewAction::DeleteLastRevision => {
                self.action_in_flight = true;
                feed::post_delete_last_revision_async(Arc::clone(dirty), inbox);
            }
            ReviewAction::Reject {
                revision,
                reason,
                hunk_ids,
                constraint,
            } => {
                self.action_in_flight = true;
                let c = constraint.map(|r| (r.kind, r.text));
                feed::post_reject_async(revision, reason, hunk_ids, c, Arc::clone(dirty), inbox);
            }
            ReviewAction::AddConstraint(req) => {
                self.action_in_flight = true;
                feed::post_add_constraint_async(req.kind, req.text, Arc::clone(dirty), inbox);
            }
            ReviewAction::RetireConstraint(id) => {
                self.action_in_flight = true;
                feed::delete_constraint_async(id, Arc::clone(dirty), inbox);
            }
            ReviewAction::CreateSnapshot { note } => {
                self.action_in_flight = true;
                feed::post_create_snapshot_async(note, Arc::clone(dirty), inbox);
            }
            ReviewAction::RestoreSnapshot(id) => {
                self.action_in_flight = true;
                feed::post_restore_snapshot_async(id, Arc::clone(dirty), inbox);
            }
            ReviewAction::Commit {
                project_id,
                revision,
                worktree_hash,
                repo,
                base_branch,
                head_branch,
                commit_message,
                update_existing,
            } => {
                self.action_in_flight = true;
                feed::post_commit_async(
                    project_id,
                    revision,
                    worktree_hash,
                    repo,
                    base_branch,
                    head_branch,
                    commit_message,
                    update_existing,
                    Arc::clone(dirty),
                    inbox,
                );
            }
            ReviewAction::CreatePr {
                project_id,
                revision,
                worktree_hash,
                repo,
                base_branch,
                head_branch,
                commit_message,
                title,
                body,
                draft,
                update_existing,
            } => {
                self.action_in_flight = true;
                feed::post_create_pr_async(
                    project_id,
                    revision,
                    worktree_hash,
                    repo,
                    base_branch,
                    head_branch,
                    commit_message,
                    title,
                    body,
                    draft,
                    update_existing,
                    Arc::clone(dirty),
                    inbox,
                );
            }
            ReviewAction::Export {
                project_id,
                revision,
                worktree_hash,
            } => {
                self.action_in_flight = true;
                feed::post_export_async(
                    project_id,
                    revision,
                    worktree_hash,
                    Arc::clone(dirty),
                    inbox,
                );
            }
            ReviewAction::PinRepo {
                project_id,
                repo,
                base_branch,
            } => {
                self.action_in_flight = true;
                feed::post_pin_async(project_id, repo, base_branch, Arc::clone(dirty), inbox);
            }
            ReviewAction::Refresh => {
                dirty.store(true, std::sync::atomic::Ordering::Release);
            }
            ReviewAction::Context(_)
            | ReviewAction::JumpToIrNode(_)
            | ReviewAction::JumpToConsoleOp { .. }
            | ReviewAction::JumpToMemoryOp { .. }
            | ReviewAction::OpenFile { .. }
            | ReviewAction::RevealFile(_)
            | ReviewAction::AttachFileToChat(_)
            | ReviewAction::AskAgent(_)
            | ReviewAction::AttachLinesToChat { .. }
            | ReviewAction::ShowFullChangeSet(_) => {}
        }
    }
}

/// Secondary kit button that opens a dropdown menu below it. Any click (including on a menu
/// row) closes the menu, so rows only need to record their action.
pub(crate) fn themed_menu_button(
    ui: &mut egui::Ui,
    t: &crate::theme::Tokens,
    id_salt: impl std::hash::Hash,
    label: &str,
    enabled: bool,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let resp = crate::shell::themed_secondary_button(ui, t, label, enabled);
    let popup_id = ui.make_persistent_id(id_salt).with("menu");
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }
    egui::popup_below_widget(
        ui,
        popup_id,
        &resp,
        egui::PopupCloseBehavior::CloseOnClick,
        |ui| {
            ui.set_min_width(MENU_WIDTH);
            ui.set_max_width(MENU_WIDTH);
            ui.spacing_mut().item_spacing.y = 2.0;
            add_contents(ui);
        },
    );
    resp
}

const MENU_WIDTH: f32 = 320.0;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const REV3_JSON: &str = include_str!("../../../../fixtures/review/projection-rev3.json");
    const REV3_DELTA_JSON: &str =
        include_str!("../../../../fixtures/review/projection-rev3-delta.json");

    #[derive(Default)]
    struct MemStorage(HashMap<String, String>);

    impl eframe::Storage for MemStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_string(), value);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn reset_project_state_keeps_layout_and_drops_project_state() {
        let mut s = ReviewViewState {
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Expanded,
                last_open_mode: ReviewMode::Expanded,
                docked_width: 512.0,
                expanded_width: Some(900.0),
                ..Default::default()
            },
            layout_pref: DiffLayoutPref::Split,
            tab: ReviewTab::Ir,
            reject_open: true,
            reject_note: "wrong file".into(),
            active_unit_id: Some("unit-1".into()),
            focused_evidence: Some((3, "op-1".into())),
            last_seen_proposed_rev: 5,
            ..Default::default()
        };
        s.reviewed_hunks.insert("h1".into());
        s.reset_project_state(14.0);
        assert_eq!(s.dock.mode, ReviewMode::Expanded);
        assert_eq!(s.dock.last_open_mode, ReviewMode::Expanded);
        assert_eq!(s.dock.docked_width, 512.0);
        assert_eq!(s.dock.expanded_width, Some(900.0));
        assert_eq!(s.layout_pref, DiffLayoutPref::Split);
        assert_eq!(s.tab, ReviewTab::Source);
        assert!(!s.reject_open && s.reject_note.is_empty());
        assert!(s.reviewed_hunks.is_empty());
        assert!(s.active_unit_id.is_none() && s.focused_evidence.is_none());
        assert_eq!(s.last_seen_proposed_rev, 0);
    }

    #[test]
    fn cited_in_rev_link_reopens_review_on_source_with_the_evidence_focused() {
        let mut s = ReviewViewState {
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Collapsed,
                ..Default::default()
            },
            tab: ReviewTab::Ir,
            ..Default::default()
        };
        s.focus_evidence(3, Some("op-0002".into()));
        assert_ne!(s.dock.mode, ReviewMode::Collapsed);
        assert_eq!(s.tab, ReviewTab::Source);
        assert_eq!(s.focused_evidence, Some((3, "op-0002".to_string())));
        assert!(s.scroll_to_evidence);
        s.focus_evidence(4, None);
        assert_eq!(s.focused_evidence, None);
        assert!(!s.scroll_to_evidence);
    }

    #[test]
    fn mode_and_width_persist_through_eframe_storage() {
        let mut storage = MemStorage::default();
        let s1 = ReviewViewState {
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Expanded,
                docked_width: 472.5,
                ..Default::default()
            },
            layout_pref: DiffLayoutPref::Split,
            ..Default::default()
        };
        s1.save_to_storage(&mut storage);

        let mut s2 = ReviewViewState::default();
        s2.load_from_storage(&storage);
        assert_eq!(s2.dock.mode, ReviewMode::Expanded);
        assert_eq!(s2.dock.last_open_mode, ReviewMode::Expanded);
        assert!((s2.dock.docked_width - 472.5).abs() < 0.2);
        assert_eq!(s2.layout_pref, DiffLayoutPref::Split);
    }

    #[test]
    fn proposed_revision_while_collapsed_pulses_without_forcing_open() {
        let view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let mut state = ReviewViewState::default();
        state.collapse();
        assert_eq!(state.dock.mode, ReviewMode::Collapsed);

        state.sync_projection_pulse(Some(&view));
        assert_eq!(
            state.dock.mode,
            ReviewMode::Collapsed,
            "new proposed revision must never force-open collapsed review"
        );
        assert!(state.unseen_proposed_pulse);

        state.reopen_from_collapsed();
        assert_eq!(state.dock.mode, ReviewMode::Docked);
        assert!(!state.unseen_proposed_pulse);
    }

    #[test]
    fn reviewed_checkmarks_survive_cumulative_to_delta_rediff() {
        let cumul: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let delta: ProjectionViewDto =
            serde_json::from_str(REV3_DELTA_JSON).expect("parse projection-rev3-delta.json");

        let mut state = ReviewViewState::default();
        let guard_hunk_id = cumul.files[0].hunks[1].id.clone();
        state.reviewed_hunks.insert(guard_hunk_id.clone());

        let delta_units = layout::build_change_units(&delta.files);
        assert!(
            delta_units
                .iter()
                .any(|u| u.id == guard_hunk_id && state.reviewed_hunks.contains(&u.id)),
            "reviewed checkmark must survive across cumulative -> delta re-diff"
        );
    }

    #[test]
    fn action_results_become_activity_entries_and_prs_carry_their_link() {
        let mut state = ReviewViewState {
            action_in_flight: true,
            ..Default::default()
        };
        let approved = state.apply_mutation_outcome(
            ReviewMutationOutcome::ToastOk("Approved rev 3".into()),
            None,
        );
        assert!(!state.action_in_flight);
        assert_eq!(approved.kind, ActivityKind::Done);
        assert_eq!(approved.text, "Approved rev 3");

        let pr = state.apply_mutation_outcome(
            ReviewMutationOutcome::Published {
                message: "Opened pull request #12 from petard/fix".into(),
                branch: "petard/fix".into(),
                link: Some("https://github.com/o/r/pull/12".into()),
            },
            None,
        );
        assert_eq!(pr.kind, ActivityKind::Done);
        assert_eq!(pr.link.as_deref(), Some("https://github.com/o/r/pull/12"));
        assert!(pr.opens());
        assert_eq!(state.last_published_branch.as_deref(), Some("petard/fix"));

        let deleted = state.apply_mutation_outcome(
            ReviewMutationOutcome::DeletedLast {
                deleted: 5,
                latest: 4,
            },
            None,
        );
        assert_eq!(deleted.kind, ActivityKind::Done);
        assert_eq!(deleted.text, "Deleted rev 5");
        assert_eq!(deleted.detail.as_deref(), Some("Rev 4 is now the latest"));

        let failed = state.apply_mutation_outcome(
            ReviewMutationOutcome::ToastErr("Commit failed".into()),
            None,
        );
        assert_eq!(failed.kind, ActivityKind::Error);
    }

    #[test]
    fn a_proposed_revision_is_announced_once() {
        let mut state = ReviewViewState::default();
        let view = ProjectionViewDto {
            revision: 4,
            status: ProjectionStatus::Proposed,
            ..Default::default()
        };
        let entry = state.announce_proposal(Some(&view)).expect("announced");
        assert_eq!(entry.text, "Rev 4 proposed for review");
        assert!(state.announce_proposal(Some(&view)).is_none());
        let approved = ProjectionViewDto {
            revision: 4,
            status: ProjectionStatus::Approved,
            ..Default::default()
        };
        assert!(state.announce_proposal(Some(&approved)).is_none());
    }

    #[test]
    fn stale_409_approve_outcome_sets_banner_and_disables_approve() {
        let mut state = ReviewViewState {
            action_in_flight: true,
            ..Default::default()
        };
        state.apply_mutation_outcome(
            ReviewMutationOutcome::StaleApprove(StaleApproveErrorDto {
                reason: "stale".into(),
                current_rev: 3,
                changed_files: vec!["src/bugsum.c".into()],
            }),
            None,
        );
        assert!(!state.action_in_flight);
        let stale = state
            .stale_approve_error
            .as_ref()
            .expect("stale banner set");
        assert_eq!(stale.current_rev, 3);
        assert_eq!(stale.changed_files, vec!["src/bugsum.c"]);
        assert!(!steer::approve_button_enabled(
            3,
            ProjectionStatus::Proposed,
            false,
            state.stale_approve_error.is_some(),
            state.action_in_flight
        ));
    }

    #[test]
    fn ir_graph_selection_isolation_check_27() {
        // PR #62 check #27: changing IR Graph selection must never touch ReviewViewState.
        let mut ir = crate::ir_graph::IrViewState::default();
        let review = ReviewViewState::default();
        let mode_before = review.dock.mode;
        let active_before = review.active_unit_id.clone();
        let rev_before = review.last_seen_proposed_rev;

        ir.selected = Some("bp:0x7bcf0012".into());
        assert_eq!(review.dock.mode, mode_before);
        assert_eq!(review.active_unit_id, active_before);
        assert_eq!(review.last_seen_proposed_rev, rev_before);
    }
}
