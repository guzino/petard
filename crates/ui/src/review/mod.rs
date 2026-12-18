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
pub mod selection;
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
const STORAGE_KEY_WRAP: &str = "petard.review.wrap";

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
        /// Snapshot the workspace with the approval (`create_snapshot`, #985 m9).
        snapshot: bool,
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
    /// Discard the named changes of `revision` (#986), signed; with `approve_after`, then
    /// approve the revision the discard froze (Accept selected).
    DiscardHunks {
        revision: u32,
        shown: feed::ShownTree,
        hunk_ids: Vec<String>,
        note: Option<String>,
        approve_after: bool,
    },
    /// Delete the newest revision directory in the review store. No revision id.
    DeleteLastRevision,
    /// Re-pin an unreadable base to the project's HEAD the person confirmed (#1015).
    RepinBase {
        project_id: String,
        head: String,
    },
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
    /// Human Export of an approved revision (#978): pick a folder, then write the patch,
    /// diff, files and signed evidence into a new folder in it. Nothing leaves the machine.
    Export {
        project_id: String,
        revision: u32,
        worktree_hash: String,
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

/// A fetched context gap: the generation of [`ReviewViewState::expanded_gaps`] it was asked
/// for (a result for an older diff is dropped), the gap, and its lines.
type PendingGapResult = (u64, FoldKey, Result<Vec<DiffLineDto>, String>);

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
    /// The checked changes of the revision on screen (#986): hunk ids and whole-file `f-`
    /// ids, for Discard selected and Accept selected. Cleared on another revision.
    pub selection: selection::HunkSelection,
    /// Discard selected (`false`) or Accept selected (`true`) waiting for the person's
    /// confirmation, with what it will send.
    pub pending_discard: Option<DiscardConfirm>,
    /// Why control refused the last discard; shown until dismissed or another revision.
    pub discard_error: Option<String>,
    /// An agent turn runs in this project (set by the app each frame): a discard waits for
    /// it, as control would refuse it.
    pub turn_running: bool,
    pub active_unit_id: Option<String>,
    pub pending_scroll_to_unit: Option<String>,
    pub expanded_gaps: HashMap<FoldKey, ExpandedGapState>,
    pub expanded_rev: u64,
    /// The diff (`revision:etag:scope`) the expanded gaps belong to; another diff clears
    /// them, so context lines never land in another revision's gaps (#985 M4).
    pub expanded_for: String,
    /// Bumped whenever the expanded gaps are cleared; results asked for earlier are dropped.
    pub gap_generation: u64,
    /// Long unified lines wrap (else they scroll sideways, the default; #985 M2).
    pub wrap_lines: bool,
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
    /// The revision the Reject draft was written for. Another revision on screen keeps the
    /// draft but does not send it: the person switches back or moves it (#1018 follow-up).
    pub reject_for: u32,
    pub reject_add_constraint: bool,
    pub reject_constraint_text: String,
    /// Kind of the constraint added with a rejection (#985 m9).
    pub reject_constraint_kind: ConstraintKind,
    /// A rejection was sent; the form keeps its draft until control takes it (#985 m2).
    pub reject_sending: bool,
    /// Constraint the person asked to retire, `(id, text)`, waiting for their confirmation.
    pub pending_retire: Option<(String, String)>,
    /// Note sent with Approve, and whether to snapshot the workspace with it (#985 m9).
    pub approve_note: String,
    pub approve_snapshot: bool,
    pub approve_options_open: bool,
    pub constraint_open: bool,
    pub constraint_kind: ConstraintKind,
    pub constraint_draft: String,
    pub snapshot_open: bool,
    pub snapshot_note: String,
    pub pending_restore_snap: Option<String>,
    /// Confirmation popup for deleting the newest stored revision.
    pub confirm_delete_last: bool,
    /// Confirmation popup for re-pinning an unreadable base: the project and the HEAD
    /// offered (#1015).
    pub confirm_repin: Option<(String, String)>,
    // Mutation status & 409 stale banner.
    pub stale_approve_error: Option<StaleApproveErrorDto>,
    pub action_in_flight: bool,
    pub pending_action_results: Arc<Mutex<Vec<ReviewMutationOutcome>>>,
    /// Measured natural height of the accountability + upper steer chrome from the last frame
    /// (replaces hardcoded height guesses so the sticky Steer action row never clips).
    pub measured_upper_bottom_h: f32,
    /// Measured height of the header island's controls (dock strip, Review header, feed
    /// banner) last frame, without the report; the report's cap is what is left (#985 B1).
    pub measured_header_h: f32,
    /// Evidence chip to highlight (`(revision, op_id)`), set by Memory "Cited in Rev #N".
    pub focused_evidence: Option<(u32, String)>,
    /// Scroll the focused chip into view on the next frame.
    pub scroll_to_evidence: bool,
    /// File to focus once the diff of that revision (any for `None`) is on screen, from
    /// chat's "Open diff" (#982).
    pub pending_diff_focus: Option<(Option<u32>, String)>,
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

/// A discard the person is asked to confirm (#986): what it sends, fixed when the
/// confirmation opened, for the revision and change set then on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardConfirm {
    /// Accept selected: discard the rest, then approve the revision that follows.
    pub accept: bool,
    pub shown: feed::ShownTree,
    /// The ids sent: the selected changes, or for Accept selected the unselected ones.
    pub discard: Vec<String>,
    /// Changes kept, and the files of each side, for the wording.
    pub keep: usize,
    pub discard_files: Vec<String>,
    pub keep_files: Vec<String>,
    /// Each discarded change as the person reads it: its file and lines, in unit order.
    pub items: Vec<String>,
    pub note: String,
    /// Scrolled into view once, when it opened, so its buttons are on screen on a short
    /// window too.
    pub revealed: bool,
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
            selection: Default::default(),
            pending_discard: None,
            discard_error: None,
            turn_running: false,
            active_unit_id: None,
            pending_scroll_to_unit: None,
            expanded_gaps: HashMap::new(),
            expanded_rev: 0,
            expanded_for: String::new(),
            gap_generation: 0,
            wrap_lines: false,
            pending_gap_results: Arc::new(Mutex::new(Vec::new())),
            cache: DiffRenderCache::default(),
            last_seen_proposed_rev: 0,
            announced_proposed_rev: 0,
            unseen_proposed_pulse: false,
            reject_open: false,
            reject_note: String::new(),
            reject_attach_hunk: false,
            reject_for: 0,
            reject_add_constraint: false,
            reject_constraint_text: String::new(),
            reject_constraint_kind: ConstraintKind::Intent,
            reject_sending: false,
            pending_retire: None,
            approve_note: String::new(),
            approve_snapshot: false,
            approve_options_open: false,
            constraint_open: false,
            constraint_kind: ConstraintKind::Contract,
            constraint_draft: String::new(),
            snapshot_open: false,
            snapshot_note: String::new(),
            pending_restore_snap: None,
            confirm_delete_last: false,
            confirm_repin: None,
            stale_approve_error: None,
            action_in_flight: false,
            pending_action_results: Arc::new(Mutex::new(Vec::new())),
            measured_upper_bottom_h: 96.0,
            measured_header_h: 0.0,
            focused_evidence: None,
            scroll_to_evidence: false,
            pending_diff_focus: None,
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
        if let Some(wrap) = storage.get_string(STORAGE_KEY_WRAP) {
            self.wrap_lines = wrap.trim() == "wrap";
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
        storage.set_string(
            STORAGE_KEY_WRAP,
            if self.wrap_lines { "wrap" } else { "scroll" }.into(),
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
            wrap_lines: self.wrap_lines,
            ..Self::default()
        };
        self.set_code_font_size(code_font_size);
    }

    /// Keeps the selection, its confirmation and a discard refusal to the revision on
    /// screen (#986): another revision or project clears all three, so nothing checked on
    /// one revision is ever sent for another.
    pub fn follow_revision(&mut self, project_id: &str, revision: u32) {
        if self.selection.follow(project_id, revision) {
            self.discard_error = None;
        }
        let stale = self
            .pending_discard
            .as_ref()
            .is_some_and(|c| c.shown.project_id != project_id || c.shown.revision != revision);
        if stale {
            self.pending_discard = None;
        }
    }

    /// The checks are frozen while a Discard or Accept confirmation is open (#986): what it
    /// names is what is sent, so nothing may change them under it.
    pub fn selection_frozen(&self) -> bool {
        self.pending_discard.is_some()
    }

    /// Checks or unchecks one change, unless a confirmation is open.
    pub fn toggle_selected(&mut self, id: &str) {
        if !self.selection_frozen() {
            self.selection.toggle(id);
        }
    }

    /// Checks or unchecks every change (All, None), unless a confirmation is open.
    pub fn set_all_selected(&mut self, units: &[layout::ChangeUnit], on: bool) {
        if !self.selection_frozen() {
            self.selection.set_all(units, on);
        }
    }

    /// Checks or unchecks every change of a file (F, Shift+F), unless a confirmation is open.
    pub fn set_file_selected(&mut self, units: &[layout::ChangeUnit], path: &str, on: bool) {
        if !self.selection_frozen() {
            self.selection.set_file(units, path, on);
        }
    }

    pub fn has_inline_form(&self) -> bool {
        self.reject_open
            || self.pending_retire.is_some()
            || self.constraint_open
            || self.snapshot_open
            || self.pending_restore_snap.is_some()
            || self.confirm_delete_last
            || self.confirm_repin.is_some()
            || self.pending_discard.is_some()
    }

    pub fn close_inline_forms(&mut self) {
        self.reject_open = false;
        self.reject_note.clear();
        self.reject_attach_hunk = false;
        self.reject_add_constraint = false;
        self.reject_constraint_text.clear();
        self.reject_sending = false;
        self.pending_retire = None;
        self.constraint_open = false;
        self.constraint_draft.clear();
        self.snapshot_open = false;
        self.snapshot_note.clear();
        self.pending_restore_snap = None;
        self.confirm_delete_last = false;
        self.confirm_repin = None;
        self.pending_discard = None;
    }

    /// Opens the confirmation for Discard selected (`accept == false`) or Accept selected
    /// (#986), fixing what it will send: the changes and the change set on screen now.
    pub fn open_discard_confirm(
        &mut self,
        view: &feed::ProjectionViewDto,
        plan: &selection::SelectionPlan,
        accept: bool,
    ) {
        self.close_inline_forms();
        let (discard, discard_files, keep, keep_files) = if accept {
            (
                plan.unselected.clone(),
                plan.unselected_files.clone(),
                plan.selected.len(),
                plan.selected_files.clone(),
            )
        } else {
            (
                plan.selected.clone(),
                plan.selected_files.clone(),
                plan.unselected.len(),
                plan.unselected_files.clone(),
            )
        };
        let items = selection::change_lines(&view.files, &discard);
        self.pending_discard = Some(DiscardConfirm {
            accept,
            shown: feed::ShownTree::of(view),
            discard,
            keep,
            discard_files,
            keep_files,
            items,
            note: String::new(),
            revealed: false,
        });
    }

    /// Asks before retiring a constraint (#985 m9). Like every inline form it closes the
    /// others first, a Discard or Accept confirmation included, so it is the one on screen.
    pub fn open_retire_confirm(&mut self, id: String, text: String) {
        self.close_inline_forms();
        self.pending_retire = Some((id, text));
    }

    pub fn open_reject_form(&mut self, revision: u32) {
        self.close_inline_forms();
        self.reject_open = true;
        self.reject_for = revision;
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

    /// Chat's "Open diff" (#982 M6): shows the dock's Review tab on the Source view and, once
    /// the diff of revision `rev` (any revision for `None`) is on screen, focuses `path`.
    /// The caller points the feed at `rev` ([`feed::show_revision`]).
    pub fn open_diff(&mut self, rev: Option<u32>, path: Option<String>) {
        self.dock.open_tab(crate::dock::DockTab::Review);
        self.unseen_proposed_pulse = false;
        self.tab = ReviewTab::Source;
        self.pending_diff_focus = path
            .filter(|p| !p.trim().is_empty())
            .map(|path| (rev, path));
    }

    /// Focuses the unit of a pending [`Self::open_diff`] path in `units`, the diff of
    /// revision `view_rev` now on screen (`history`: the revisions stored). Waits while
    /// another revision is on screen; a revision the history no longer holds, or a path the
    /// diff does not name, is dropped, so it cannot fire on a later revision of that number.
    pub fn apply_diff_focus(
        &mut self,
        view_rev: u32,
        history: &[u32],
        units: &[layout::ChangeUnit],
    ) {
        let Some((rev, path)) = self.pending_diff_focus.as_ref() else {
            return;
        };
        if let Some(r) = *rev {
            let latest = history.iter().copied().max().unwrap_or(0);
            if r != view_rev && !history.contains(&r) && r <= latest.max(view_rev) {
                self.pending_diff_focus = None;
                return;
            }
        }
        if rev.is_some_and(|r| r != view_rev) || units.is_empty() {
            return;
        }
        // Best score; the first listed among equals.
        let best = units
            .iter()
            .rev()
            .filter_map(|u| file_match(&u.file_path, path).map(|score| (score, u)))
            .max_by_key(|(score, _)| *score);
        if let Some((_, unit)) = best {
            self.active_unit_id = Some(unit.id.clone());
            self.pending_scroll_to_unit = Some(unit.id.clone());
        }
        self.pending_diff_focus = None;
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
    /// ever forcing the pane open. Read from the history, so a revision the person pinned in
    /// the selector does not hide a newer proposal (#985 M5).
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
        let collapsed = self.dock.mode == ReviewMode::Collapsed;
        let newest = newest_proposed(v).map(|p| p.rev);
        if let Some(rev) = newest.filter(|r| *r > self.last_seen_proposed_rev) {
            if collapsed {
                self.unseen_proposed_pulse = true;
            } else {
                self.last_seen_proposed_rev = rev;
                self.unseen_proposed_pulse = false;
            }
        } else if !collapsed {
            let top = v
                .history
                .iter()
                .map(|h| h.rev)
                .max()
                .unwrap_or(0)
                .max(v.revision);
            if top >= self.last_seen_proposed_rev {
                self.last_seen_proposed_rev = top;
                self.unseen_proposed_pulse = false;
            }
        }
    }

    /// Activity entry for a revision newly proposed for review (once per revision), whichever
    /// revision is on screen.
    pub fn announce_proposal(&mut self, view: Option<&ProjectionViewDto>) -> Option<Activity> {
        let newest = newest_proposed(view?)?;
        if newest.rev <= self.announced_proposed_rev {
            return None;
        }
        self.announced_proposed_rev = newest.rev;
        let detail = match newest.files {
            Some(files) => {
                let noun = if files == 1 { "file" } else { "files" };
                format!(
                    "+{} -{} across {files} {noun}",
                    newest.additions, newest.deletions
                )
            }
            None => format!("+{} -{}", newest.additions, newest.deletions),
        };
        Some(
            Activity::new(
                ActivityKind::Info,
                format!("Rev {} proposed for review", newest.rev),
            )
            .with_detail(detail),
        )
    }

    /// Clears the expanded context gaps when the diff on screen is another one (revision,
    /// etag or scope), so a fold never shows lines fetched for another diff (#985 M4).
    pub fn sync_expanded_gaps(&mut self, view: &ProjectionViewDto) {
        let key = format!("{}:{}:{:?}", view.revision, view.etag, view.scope);
        if self.expanded_for != key {
            self.expanded_for = key;
            if !self.expanded_gaps.is_empty() {
                self.expanded_gaps.clear();
                self.expanded_rev = self.expanded_rev.wrapping_add(1);
            }
            self.gap_generation = self.gap_generation.wrapping_add(1);
        }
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
        for (generation, key, res) in items {
            if generation != self.gap_generation {
                continue;
            }
            let entry = self.expanded_gaps.entry(key).or_default();
            entry.loading = false;
            match res {
                Ok(lines) => {
                    // Gaps above a hunk grow upwards from it (#985 M4): keep file order.
                    entry.lines.extend(lines);
                    entry
                        .lines
                        .sort_by_key(|l| (l.new_line.unwrap_or(0), l.old_line.unwrap_or(0)));
                    entry.lines.dedup_by_key(|l| (l.new_line, l.old_line));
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
                self.discard_error = None;
                Activity::new(ActivityKind::Done, msg)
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
            ReviewMutationOutcome::ToastErr(msg) => {
                // A rejection that did not reach control keeps its draft to send again.
                self.reject_sending = false;
                Activity::new(ActivityKind::Error, msg)
            }
            ReviewMutationOutcome::Rejected(inner) => {
                // Control took the rejection: the draft is done with.
                if self.reject_sending {
                    self.close_inline_forms();
                }
                self.apply_mutation_outcome(*inner, feed)
            }
            ReviewMutationOutcome::DiscardRefused(why) => {
                // The selection stays, so the person can try again or change it.
                self.discard_error = Some(why.clone());
                Activity::new(ActivityKind::Warn, why)
            }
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
                snapshot,
                shown,
            } => {
                self.action_in_flight = true;
                self.approve_note.clear();
                self.approve_snapshot = false;
                self.approve_options_open = false;
                feed::post_approve_async(revision, shown, note, snapshot, Arc::clone(dirty), inbox);
            }
            ReviewAction::ForceApprove { revision, shown } => {
                self.action_in_flight = true;
                feed::post_force_approve_async(revision, shown, Arc::clone(dirty), inbox);
            }
            ReviewAction::DiscardHunks {
                revision,
                shown,
                hunk_ids,
                note,
                approve_after,
            } => {
                self.action_in_flight = true;
                self.discard_error = None;
                feed::post_discard_async(
                    revision,
                    shown,
                    hunk_ids,
                    note,
                    approve_after,
                    Arc::clone(dirty),
                    inbox,
                );
            }
            ReviewAction::DeleteLastRevision => {
                self.action_in_flight = true;
                feed::post_delete_last_revision_async(Arc::clone(dirty), inbox);
            }
            ReviewAction::RepinBase { project_id, head } => {
                self.action_in_flight = true;
                feed::post_repin_base_async(project_id, head, Arc::clone(dirty), inbox);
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

/// The newest revision proposed for review in `v`: from the history, or the view itself
/// when it shows a proposed revision the history does not list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewestProposed {
    pub rev: u32,
    pub additions: usize,
    pub deletions: usize,
    /// Files changed, known when that revision is the one on screen.
    pub files: Option<usize>,
}

pub fn newest_proposed(v: &ProjectionViewDto) -> Option<NewestProposed> {
    let shown =
        (v.status == ProjectionStatus::Proposed && v.revision > 0).then_some(NewestProposed {
            rev: v.revision,
            additions: v.stats.additions,
            deletions: v.stats.deletions,
            files: Some(v.files.len()),
        });
    let listed = v
        .history
        .iter()
        .filter(|h| h.status == ProjectionStatus::Proposed && h.rev > 0)
        .max_by_key(|h| h.rev)
        .map(|h| NewestProposed {
            rev: h.rev,
            additions: h.additions,
            deletions: h.deletions,
            files: None,
        });
    match (shown, listed) {
        (Some(s), Some(l)) if l.rev > s.rev => Some(l),
        (Some(s), _) => Some(s),
        (None, l) => l,
    }
}

/// How well two paths name the same project file: `usize::MAX` when equal, else the length
/// of the shorter one when the longer ends with it at a `/` boundary (chat may name
/// `/workspace/src/a.c` for the diff's `src/a.c`); `None` otherwise. The best score wins, so
/// `lib/src/a.c` is not taken for `src/a.c` (#982).
fn file_match(a: &str, b: &str) -> Option<usize> {
    let (a, b) = (a.trim_start_matches("./"), b.trim_start_matches("./"));
    if a.is_empty() || b.is_empty() {
        return None;
    }
    if a == b {
        return Some(usize::MAX);
    }
    let suffix = |long: &str, short: &str| {
        long.len() > short.len()
            && long.ends_with(short)
            && long.as_bytes()[long.len() - short.len() - 1] == b'/'
    };
    (suffix(a, b) || suffix(b, a)).then(|| a.len().min(b.len()))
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
        s.selection.toggle("h1");
        s.reset_project_state(14.0);
        assert_eq!(s.dock.mode, ReviewMode::Expanded);
        assert_eq!(s.dock.last_open_mode, ReviewMode::Expanded);
        assert_eq!(s.dock.docked_width, 512.0);
        assert_eq!(s.dock.expanded_width, Some(900.0));
        assert_eq!(s.layout_pref, DiffLayoutPref::Split);
        assert_eq!(s.tab, ReviewTab::Source);
        assert!(!s.reject_open && s.reject_note.is_empty());
        assert!(s.selection.ids.is_empty());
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

    fn units_of(paths: &[&str]) -> Vec<layout::ChangeUnit> {
        let files: Vec<feed::DiffFileDto> = paths
            .iter()
            .map(|p| feed::DiffFileDto {
                path: (*p).into(),
                ..Default::default()
            })
            .collect();
        layout::build_change_units(&files)
    }

    fn focused_path(state: &ReviewViewState, units: &[layout::ChangeUnit]) -> Option<String> {
        let id = state.pending_scroll_to_unit.as_ref()?;
        units
            .iter()
            .find(|u| &u.id == id)
            .map(|u| u.file_path.clone())
    }

    /// #982 M6 (tester): with `src/a.c` listed before `lib/src/a.c`, Open diff on either
    /// focuses that file: an exact match first, then the longest suffix.
    #[test]
    fn open_diff_focuses_the_exact_file_then_the_longest_suffix() {
        let units = units_of(&["src/a.c", "lib/src/a.c"]);
        for (asked, want) in [
            ("lib/src/a.c", "lib/src/a.c"),
            ("/workspace/lib/src/a.c", "lib/src/a.c"),
            ("src/a.c", "src/a.c"),
            ("./src/a.c", "src/a.c"),
        ] {
            let mut state = ReviewViewState::default();
            state.open_diff(Some(2), Some(asked.into()));
            state.apply_diff_focus(2, &[1, 2], &units);
            assert_eq!(
                focused_path(&state, &units).as_deref(),
                Some(want),
                "{asked}"
            );
        }
    }

    /// #982 M6 (tester): a `rev N` chip for a revision Review does not hold leaves no
    /// focus pending to fire on a later revision N.
    #[test]
    fn open_diff_for_a_missing_revision_leaves_nothing_pending() {
        let units = units_of(&["src/a.c"]);
        let mut state = ReviewViewState::default();
        state.open_diff(Some(3), Some("src/a.c".into()));
        state.apply_diff_focus(4, &[1, 2, 4], &units);
        assert_eq!(state.pending_diff_focus, None);
        state.apply_diff_focus(3, &[1, 2, 3], &units);
        assert_eq!(
            state.pending_scroll_to_unit, None,
            "fired on a later revision 3"
        );

        let mut feed = feed::ReviewFeedState {
            projection: Some(feed::ProjectionViewDto {
                revision: 4,
                history: [1, 2, 4]
                    .iter()
                    .map(|n| feed::RevisionBriefDto {
                        rev: *n,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!feed::show_revision(&mut feed, 3));
        assert!(!feed.query_dirty, "the pane stays as it is");
        assert!(feed::show_revision(&mut feed, 2));
        assert_eq!(feed.query.rev, Some(2));
    }

    /// #982 M6: "Open diff" from chat shows Review even when the dock is open on another
    /// tab, and focuses the file once that revision's diff is on screen.
    #[test]
    fn open_diff_shows_review_and_focuses_the_file_of_that_revision() {
        let view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let units = layout::build_change_units(&view.files);
        let mut state = ReviewViewState::default();
        state.dock.open_tab(crate::dock::DockTab::Context);
        state.tab = ReviewTab::Ir;
        state.open_diff(Some(3), Some("/workspace/tests/test_sum.c".into()));
        assert_eq!(state.dock.active, crate::dock::DockTab::Review);
        assert_ne!(state.dock.mode, ReviewMode::Collapsed);
        assert_eq!(state.tab, ReviewTab::Source);

        state.apply_diff_focus(2, &[2, 3], &units);
        assert_eq!(state.pending_scroll_to_unit, None, "waits for revision 3");
        state.apply_diff_focus(3, &[2, 3], &units);
        let want = units
            .iter()
            .find(|u| u.file_path == "tests/test_sum.c")
            .map(|u| u.id.clone());
        assert!(want.is_some());
        assert_eq!(state.active_unit_id, want);
        assert_eq!(state.pending_scroll_to_unit, want);
        state.pending_scroll_to_unit = None;
        state.apply_diff_focus(3, &[2, 3], &units);
        assert_eq!(state.pending_scroll_to_unit, None, "focuses once");

        state.collapse();
        state.open_diff(None, None);
        assert_eq!(state.dock.active, crate::dock::DockTab::Review);
        assert_ne!(state.dock.mode, ReviewMode::Collapsed);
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
        state.selection.toggle(&guard_hunk_id);

        let delta_units = layout::build_change_units(&delta.files);
        assert!(
            delta_units
                .iter()
                .any(|u| u.id == guard_hunk_id && state.selection.ids.contains(&u.id)),
            "reviewed checkmark must survive across cumulative -> delta re-diff"
        );
    }

    #[test]
    fn action_results_become_activity_entries() {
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
            ReviewMutationOutcome::ToastErr("Approve failed".into()),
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

    fn brief(rev: u32, status: ProjectionStatus) -> feed::RevisionBriefDto {
        feed::RevisionBriefDto {
            rev,
            status,
            additions: rev as usize,
            deletions: 1,
            ..Default::default()
        }
    }

    /// #985 M5: with revision 1 pinned in the selector, a newer proposal in the history is
    /// announced and pulses the rail; the pinned view no longer hides it.
    #[test]
    fn a_newer_proposal_is_seen_while_an_older_revision_is_pinned() {
        let mut pinned = ProjectionViewDto {
            revision: 1,
            status: ProjectionStatus::NeedsRevision,
            history: vec![brief(1, ProjectionStatus::NeedsRevision)],
            ..Default::default()
        };
        let mut state = ReviewViewState::default();
        state.collapse();
        state.sync_projection_pulse(Some(&pinned));
        assert!(state.announce_proposal(Some(&pinned)).is_none());
        assert!(!state.unseen_proposed_pulse);

        pinned.history.push(brief(2, ProjectionStatus::Proposed));
        state.sync_projection_pulse(Some(&pinned));
        assert!(state.unseen_proposed_pulse, "the rail pulses for rev 2");
        let entry = state
            .announce_proposal(Some(&pinned))
            .expect("rev 2 announced");
        assert_eq!(entry.text, "Rev 2 proposed for review");
        assert_eq!(entry.detail.as_deref(), Some("+2 -1"));
        assert!(state.announce_proposal(Some(&pinned)).is_none(), "once");

        // Shown itself, the files are counted too.
        let mut shown = pinned.clone();
        shown.revision = 3;
        shown.status = ProjectionStatus::Proposed;
        shown.files = vec![feed::DiffFileDto::default()];
        shown.stats.additions = 7;
        let entry = state.announce_proposal(Some(&shown)).expect("rev 3");
        assert_eq!(entry.detail.as_deref(), Some("+7 -0 across 1 file"));
    }

    /// #985 M4: expanded context belongs to the diff it was fetched for. Another revision,
    /// etag or scope clears it, and a fetch answered after the switch is dropped.
    #[test]
    fn expanded_context_never_crosses_to_another_diff() {
        let key = FoldKey {
            path: "src/a.c".into(),
            gap_idx: 0,
        };
        let line = |n: u32| DiffLineDto {
            kind: feed::DiffLineKind::Ctx,
            old_line: Some(n),
            new_line: Some(n),
            text: format!("line {n}"),
            spans: vec![],
        };
        let mut view = ProjectionViewDto {
            revision: 2,
            etag: "2:a".into(),
            ..Default::default()
        };
        let mut state = ReviewViewState::default();
        state.sync_expanded_gaps(&view);
        let asked_at = state.gap_generation;
        // Two answers for the same gap, the later (upper) chunk first: kept in file order.
        state.pending_gap_results.lock().unwrap().extend([
            (asked_at, key.clone(), Ok(vec![line(21), line(22)])),
            (
                asked_at,
                key.clone(),
                Ok(vec![line(19), line(20), line(21)]),
            ),
        ]);
        state.drain_context_results();
        let lines: Vec<u32> = state.expanded_gaps[&key]
            .lines
            .iter()
            .filter_map(|l| l.new_line)
            .collect();
        assert_eq!(lines, vec![19, 20, 21, 22]);

        // The same diff: kept.
        state.sync_expanded_gaps(&view);
        assert!(state.expanded_gaps.contains_key(&key));
        // Another revision: cleared, and a late answer for the old one dropped.
        view.revision = 3;
        let rev_before = state.expanded_rev;
        state.sync_expanded_gaps(&view);
        assert!(state.expanded_gaps.is_empty());
        assert_ne!(state.expanded_rev, rev_before, "rows rebuild");
        state
            .pending_gap_results
            .lock()
            .unwrap()
            .push((asked_at, key.clone(), Ok(vec![line(5)])));
        state.drain_context_results();
        assert!(state.expanded_gaps.is_empty(), "stale answer dropped");
        // Another scope too.
        state.sync_expanded_gaps(&view);
        state.expanded_gaps.insert(key.clone(), Default::default());
        view.scope = feed::DiffScope::Delta;
        state.sync_expanded_gaps(&view);
        assert!(state.expanded_gaps.is_empty());
    }

    /// #985 M6: the feed's last error is shown once a poll failed, never before the first.
    #[test]
    fn feed_errors_are_shown_after_a_failed_poll_only() {
        let mut feed = feed::ReviewFeedState::default();
        assert_eq!(feed.error_to_show(), None, "not polled yet");
        feed.last_error = Some("HTTP 404".into());
        assert_eq!(feed.error_to_show(), Some("HTTP 404"));
        feed.reachable = true;
        assert_eq!(feed.error_to_show(), None);
    }
}
