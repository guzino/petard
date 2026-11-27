// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human Review panel: 3-mode expandable shell, semantic Change Story navigator,
//! virtualized Unified & Side-by-Side diff explorer, and live feed/WS wiring.

pub mod diff_view;
pub mod feed;
pub mod layout;
pub mod navigator;
pub mod pane;

pub use feed::{spawn_review_poller, ReviewFeedState};
pub use layout::should_collapse_nav;
pub use pane::show_review_panel;

use diff_view::DiffRenderCache;
use feed::{DiffLineDto, ProjectionStatus, ProjectionViewDto};
use layout::{ExpandedGapState, FoldKey, DOCKED_DEFAULT_WIDTH, DOCKED_MAX_WIDTH, DOCKED_MIN_WIDTH};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

const STORAGE_KEY_MODE: &str = "petard.review.mode";
const STORAGE_KEY_DOCKED_WIDTH: &str = "petard.review.docked_width";
const STORAGE_KEY_LAYOUT_PREF: &str = "petard.review.layout_pref";

/// Right-hand Human Review viewport mode (Focus ~92% intentionally omitted in v1 so live agent
/// control always remains visible).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewMode {
    /// 40 px vertical edge status strip; pulses on new proposed revision without forcing open.
    Collapsed,
    /// 390 px default (draggable 320..=620 px) alongside IR Graph / Agents / Console.
    #[default]
    Docked,
    /// 68% default (draggable up to leaving >= 360 px center column); 220 px Change Story + diff.
    Expanded,
}

impl ReviewMode {
    fn as_storage_str(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Docked => "docked",
            Self::Expanded => "expanded",
        }
    }

    fn from_storage_str(s: &str) -> Option<Self> {
        match s.trim() {
            "collapsed" => Some(Self::Collapsed),
            "docked" => Some(Self::Docked),
            "expanded" => Some(Self::Expanded),
            _ => None,
        }
    }
}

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

/// Export mode requested after approving a revision (wired in Wave 2 PR B2).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Patch,
    Branch,
}

/// Payload for creating a human-authored constraint from the Review steer bar (wired in PR B2).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConstraintRequest {
    pub kind: feed::ConstraintKind,
    pub text: String,
}

/// Cross-surface and HTTP actions emitted by the Human Review panel (wired in Wave 2 PR B2).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAction {
    JumpToIrNode(String),
    JumpToConsoleOp(String),
    Approve {
        revision: u32,
        note: Option<String>,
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
    Export {
        revision: u32,
        mode: ExportMode,
    },
    Refresh,
}

type PendingGapResult = (FoldKey, Result<Vec<DiffLineDto>, String>);

/// Interactive UI state for the Human Review pane.
#[derive(Debug)]
pub struct ReviewViewState {
    pub mode: ReviewMode,
    pub last_open_mode: ReviewMode,
    pub docked_width: f32,
    pub expanded_width: Option<f32>,
    pub layout_pref: DiffLayoutPref,
    pub resolved_split: bool,
    pub tab: ReviewTab,
    pub docked_story_open: bool,
    pub ir_raw_open: bool,
    /// Per-hunk reviewed checkmarks keyed by content-hash `DiffHunk.id` (survives re-diffs).
    pub reviewed_hunks: HashSet<String>,
    pub active_unit_id: Option<String>,
    pub pending_scroll_to_unit: Option<String>,
    pub expanded_gaps: HashMap<FoldKey, ExpandedGapState>,
    pub expanded_rev: u64,
    pub pending_gap_results: Arc<Mutex<Vec<PendingGapResult>>>,
    pub cache: DiffRenderCache,
    pub dragging_splitter: bool,
    pub last_seen_proposed_rev: u32,
    pub unseen_proposed_pulse: bool,
    pub pane_hovered: bool,
}

impl Default for ReviewViewState {
    fn default() -> Self {
        Self {
            mode: ReviewMode::Docked,
            last_open_mode: ReviewMode::Docked,
            docked_width: DOCKED_DEFAULT_WIDTH,
            expanded_width: None,
            layout_pref: DiffLayoutPref::Auto,
            resolved_split: false,
            tab: ReviewTab::Source,
            docked_story_open: true,
            ir_raw_open: false,
            reviewed_hunks: HashSet::new(),
            active_unit_id: None,
            pending_scroll_to_unit: None,
            expanded_gaps: HashMap::new(),
            expanded_rev: 0,
            pending_gap_results: Arc::new(Mutex::new(Vec::new())),
            cache: DiffRenderCache::default(),
            dragging_splitter: false,
            last_seen_proposed_rev: 0,
            unseen_proposed_pulse: false,
            pane_hovered: false,
        }
    }
}

impl ReviewViewState {
    pub fn load_from_storage(&mut self, storage: &dyn eframe::Storage) {
        if let Some(m) = storage
            .get_string(STORAGE_KEY_MODE)
            .and_then(|s| ReviewMode::from_storage_str(&s))
        {
            self.mode = m;
            if m != ReviewMode::Collapsed {
                self.last_open_mode = m;
            }
        }
        if let Some(w) = storage
            .get_string(STORAGE_KEY_DOCKED_WIDTH)
            .and_then(|s| s.parse::<f32>().ok())
        {
            self.docked_width = w.clamp(DOCKED_MIN_WIDTH, DOCKED_MAX_WIDTH);
        }
        if let Some(pref) = storage
            .get_string(STORAGE_KEY_LAYOUT_PREF)
            .and_then(|s| DiffLayoutPref::from_storage_str(&s))
        {
            self.layout_pref = pref;
        }
    }

    pub fn save_to_storage(&self, storage: &mut dyn eframe::Storage) {
        storage.set_string(STORAGE_KEY_MODE, self.mode.as_storage_str().into());
        storage.set_string(
            STORAGE_KEY_DOCKED_WIDTH,
            format!("{:.1}", self.docked_width),
        );
        storage.set_string(
            STORAGE_KEY_LAYOUT_PREF,
            self.layout_pref.as_storage_str().into(),
        );
    }

    pub fn collapse(&mut self) {
        if self.mode != ReviewMode::Collapsed {
            self.last_open_mode = self.mode;
            self.mode = ReviewMode::Collapsed;
        }
    }

    pub fn reopen_from_collapsed(&mut self) {
        let target = match self.last_open_mode {
            ReviewMode::Collapsed => ReviewMode::Docked,
            other => other,
        };
        self.mode = target;
        self.unseen_proposed_pulse = false;
    }

    pub fn toggle_docked_expanded(&mut self) {
        match self.mode {
            ReviewMode::Expanded => {
                self.mode = ReviewMode::Docked;
                self.last_open_mode = ReviewMode::Docked;
            }
            ReviewMode::Docked | ReviewMode::Collapsed => {
                self.mode = ReviewMode::Expanded;
                self.last_open_mode = ReviewMode::Expanded;
                self.unseen_proposed_pulse = false;
            }
        }
    }

    /// Updates pulse state when a new `Proposed` revision arrives while `Collapsed` without
    /// ever forcing the pane open.
    pub fn sync_projection_pulse(&mut self, view: Option<&ProjectionViewDto>) {
        let Some(v) = view else {
            return;
        };
        if v.status == ProjectionStatus::Proposed && v.revision > self.last_seen_proposed_rev {
            if self.mode == ReviewMode::Collapsed {
                self.unseen_proposed_pulse = true;
            } else {
                self.last_seen_proposed_rev = v.revision;
                self.unseen_proposed_pulse = false;
            }
        } else if self.mode != ReviewMode::Collapsed && v.revision >= self.last_seen_proposed_rev {
            self.last_seen_proposed_rev = v.revision;
            self.unseen_proposed_pulse = false;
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
}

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
    fn mode_and_width_persist_through_eframe_storage() {
        let mut storage = MemStorage::default();
        let s1 = ReviewViewState {
            mode: ReviewMode::Expanded,
            docked_width: 472.5,
            layout_pref: DiffLayoutPref::Split,
            ..Default::default()
        };
        s1.save_to_storage(&mut storage);

        let mut s2 = ReviewViewState::default();
        s2.load_from_storage(&storage);
        assert_eq!(s2.mode, ReviewMode::Expanded);
        assert_eq!(s2.last_open_mode, ReviewMode::Expanded);
        assert!((s2.docked_width - 472.5).abs() < 0.2);
        assert_eq!(s2.layout_pref, DiffLayoutPref::Split);
    }

    #[test]
    fn proposed_revision_while_collapsed_pulses_without_forcing_open() {
        let view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let mut state = ReviewViewState::default();
        state.collapse();
        assert_eq!(state.mode, ReviewMode::Collapsed);

        state.sync_projection_pulse(Some(&view));
        assert_eq!(
            state.mode,
            ReviewMode::Collapsed,
            "new proposed revision must never force-open collapsed review"
        );
        assert!(state.unseen_proposed_pulse);

        state.reopen_from_collapsed();
        assert_eq!(state.mode, ReviewMode::Docked);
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
}
