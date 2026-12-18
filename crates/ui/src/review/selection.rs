// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The person's selection of changes in the Review pane (#986): the hunk checks drive
//! Discard selected and Accept selected.
//!
//! A selection belongs to one revision of one project. It survives a refresh of that
//! revision (the ids are content hashes, so they do not move) and is cleared when the pane
//! shows another revision or project, so a check never carries over to changes the person
//! has not looked at. A unit is selectable when it has an id control can discard: a hunk's
//! id, or a whole-file unit's `f-` file id (binary, too large, added, deleted, mode-only).

use crate::review::feed::DiffFileDto;
use crate::review::layout::{build_change_units, ChangeUnit};
use std::collections::{BTreeSet, HashSet};

/// The checked changes, and the revision they belong to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HunkSelection {
    pub ids: HashSet<String>,
    /// `(project_id, revision)` the ids were picked on.
    key: Option<(String, u32)>,
}

/// Why the checks, All, None, Discard selected and Accept selected are disabled while a
/// Discard or Accept confirmation is open (#986).
pub const FROZEN_TIP: &str = "Confirm or cancel the open confirmation first";

/// The checks as the diff and the change story draw them (#986): the checked ids, and
/// whether they can change now. A Discard or Accept confirmation freezes them, so they
/// are drawn disabled.
#[derive(Debug, Clone, Copy)]
pub struct Checks<'a> {
    pub ids: &'a HashSet<String>,
    pub enabled: bool,
}

impl<'a> Checks<'a> {
    pub fn new(ids: &'a HashSet<String>, enabled: bool) -> Self {
        Self { ids, enabled }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

/// A unit control can discard on its own: a hunk, or a whole file named by its file id.
pub fn selectable(unit: &ChangeUnit) -> bool {
    unit.hunk_idx.is_some() || unit.id.starts_with("f-")
}

/// What Discard selected and Accept selected act on, in the pane's unit order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionPlan {
    pub selected: Vec<String>,
    pub unselected: Vec<String>,
    /// Files with a selected change, and files with an unselected one.
    pub selected_files: Vec<String>,
    pub unselected_files: Vec<String>,
}

impl HunkSelection {
    /// Ties the selection to the revision on screen; another revision or project clears
    /// it. `true` when the pane moved from another revision (not on the first one).
    pub fn follow(&mut self, project_id: &str, revision: u32) -> bool {
        let same = self
            .key
            .as_ref()
            .is_some_and(|(p, r)| p == project_id && *r == revision);
        if same {
            return false;
        }
        let moved = self.key.is_some();
        self.ids.clear();
        self.key = Some((project_id.to_string(), revision));
        moved
    }

    /// Checks or unchecks one unit.
    pub fn toggle(&mut self, id: &str) {
        if !self.ids.remove(id) {
            self.ids.insert(id.to_string());
        }
    }

    /// Checks (`on`) or unchecks every selectable unit of `file_path`.
    pub fn set_file(&mut self, units: &[ChangeUnit], file_path: &str, on: bool) {
        for u in units
            .iter()
            .filter(|u| u.file_path == file_path && selectable(u))
        {
            if on {
                self.ids.insert(u.id.clone());
            } else {
                self.ids.remove(&u.id);
            }
        }
    }

    /// Checks or unchecks every selectable unit.
    pub fn set_all(&mut self, units: &[ChangeUnit], on: bool) {
        if on {
            self.ids
                .extend(units.iter().filter(|u| selectable(u)).map(|u| u.id.clone()));
        } else {
            self.ids.clear();
        }
    }

    /// Selected and unselected changes among `units`. An id the units do not hold (a check
    /// made on a delta view of the same revision) is left out: only what is on screen acts.
    pub fn plan(&self, units: &[ChangeUnit]) -> SelectionPlan {
        let mut plan = SelectionPlan::default();
        let (mut sel_files, mut unsel_files) = (BTreeSet::new(), BTreeSet::new());
        let mut seen = HashSet::new();
        for u in units.iter().filter(|u| selectable(u)) {
            if !seen.insert(u.id.as_str()) {
                continue;
            }
            if self.ids.contains(&u.id) {
                plan.selected.push(u.id.clone());
                sel_files.insert(u.file_path.clone());
            } else {
                plan.unselected.push(u.id.clone());
                unsel_files.insert(u.file_path.clone());
            }
        }
        plan.selected_files = sel_files.into_iter().collect();
        plan.unselected_files = unsel_files.into_iter().collect();
        plan
    }
}

/// Checked and checkable changes among `units`, each id counted once, as `plan` counts
/// them: the change story's `n/N` and the confirmation agree when two units share an id.
pub fn checked_counts(units: &[ChangeUnit], checked: &HashSet<String>) -> (usize, usize) {
    let mut seen = HashSet::new();
    let ids: Vec<&str> = units
        .iter()
        .filter(|u| selectable(u) && seen.insert(u.id.as_str()))
        .map(|u| u.id.as_str())
        .collect();
    let n = ids.iter().filter(|id| checked.contains(**id)).count();
    (n, ids.len())
}

/// Each of `ids` as the person reads it in the confirmation (#986): the file, then the
/// hunk's lines on the new side (the old side for a pure removal) and its size, or the
/// whole file. An id two units share is named once, at the first, with the count of the
/// others.
pub fn change_lines(files: &[DiffFileDto], ids: &[String]) -> Vec<String> {
    let units = build_change_units(files);
    ids.iter()
        .map(|id| {
            let mut same = units.iter().filter(|u| &u.id == id);
            let Some(unit) = same.next() else {
                return format!("change {id}");
            };
            let mut line = format!("{}  {}", unit.file_path, where_in_file(files, unit));
            let more = same.count();
            if more > 0 {
                line.push_str(&format!(" (and {more} more with the same id)"));
            }
            line
        })
        .collect()
}

fn where_in_file(files: &[DiffFileDto], unit: &ChangeUnit) -> String {
    let span = |start: u32, n: u32| {
        if n <= 1 {
            format!("line {start}")
        } else {
            format!("lines {start}-{}", start + n - 1)
        }
    };
    let hunk = unit
        .hunk_idx
        .and_then(|h| files.get(unit.file_idx).and_then(|f| f.hunks.get(h)));
    let Some(hunk) = hunk else {
        let what = if unit.is_binary {
            "binary".to_string()
        } else if unit.too_large {
            "too large to show".to_string()
        } else {
            format!("{:?}", unit.change_kind).to_lowercase()
        };
        return format!("whole file ({what})");
    };
    let at = if hunk.new_lines > 0 {
        span(hunk.new_start, hunk.new_lines)
    } else if hunk.old_lines > 0 {
        format!("old {}", span(hunk.old_start, hunk.old_lines))
    } else {
        hunk.header.trim().to_string()
    };
    format!("{at}  +{} -{}", unit.additions, unit.deletions)
}

/// `src/a.c, src/b.c and 3 more`, for the confirmation.
pub fn files_line(files: &[String], max: usize) -> String {
    let shown: Vec<&str> = files.iter().take(max).map(String::as_str).collect();
    let more = files.len().saturating_sub(max);
    if more == 0 {
        shown.join(", ")
    } else {
        format!("{} and {more} more", shown.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::feed::{DiffFileDto, DiffHunkDto, FileChangeKind};
    use crate::review::layout::build_change_units;

    fn hunk(id: &str) -> DiffHunkDto {
        DiffHunkDto {
            id: id.into(),
            header: "@@ -1 +1 @@".into(),
            ..Default::default()
        }
    }

    fn file(path: &str, hunks: &[&str], file_id: &str) -> DiffFileDto {
        DiffFileDto {
            path: path.into(),
            change_kind: FileChangeKind::Modified,
            hunks: hunks.iter().map(|h| hunk(h)).collect(),
            file_id: file_id.into(),
            ..Default::default()
        }
    }

    fn units() -> Vec<ChangeUnit> {
        build_change_units(&[
            file("src/a.c", &["a1", "a2", "a3"], "f-aaaaaaaaaaaa"),
            file("src/b.c", &["b1", "b2"], "f-bbbbbbbbbbbb"),
            // Binary: no hunks, selected through its file id.
            DiffFileDto {
                is_binary: true,
                ..file("img/logo.png", &[], "f-cccccccccccc")
            },
        ])
    }

    #[test]
    fn a_selection_survives_a_refresh_and_clears_on_another_revision() {
        let mut s = HunkSelection::default();
        assert!(!s.follow("p1", 3));
        s.toggle("a1");
        s.toggle("b2");
        assert!(!s.follow("p1", 3), "the same revision keeps it");
        assert!(s.ids.contains("a1") && s.ids.contains("b2"));
        assert!(s.follow("p1", 4), "another revision clears it");
        assert!(s.ids.is_empty());
        s.toggle("a1");
        assert!(s.follow("p2", 4), "another project clears it");
        assert!(!s.follow("p2", 4));
        assert!(s.ids.is_empty());
    }

    #[test]
    fn the_plan_splits_hunks_and_whole_files_in_unit_order() {
        let u = units();
        let mut s = HunkSelection::default();
        s.follow("p1", 3);
        s.toggle("a2");
        s.toggle("f-cccccccccccc");
        s.toggle("a2");
        s.toggle("a3");
        // A check from a delta view of the same revision: not on screen, left out.
        s.toggle("zz-delta-only");
        let plan = s.plan(&u);
        assert_eq!(plan.selected, ["a3", "f-cccccccccccc"]);
        assert_eq!(plan.unselected, ["a1", "a2", "b1", "b2"]);
        assert_eq!(plan.selected_files, ["img/logo.png", "src/a.c"]);
        assert_eq!(plan.unselected_files, ["src/a.c", "src/b.c"]);
        assert_eq!(plan.selected.len() + plan.unselected.len(), 6);
    }

    #[test]
    fn a_file_is_selected_or_cleared_as_a_whole() {
        let u = units();
        let mut s = HunkSelection::default();
        s.set_file(&u, "src/a.c", true);
        assert_eq!(s.plan(&u).selected, ["a1", "a2", "a3"]);
        s.set_file(&u, "img/logo.png", true);
        assert!(s.ids.contains("f-cccccccccccc"));
        s.set_file(&u, "src/a.c", false);
        assert_eq!(s.plan(&u).selected, ["f-cccccccccccc"]);
        s.set_all(&u, true);
        assert!(s.plan(&u).unselected.is_empty(), "everything selected");
        s.set_all(&u, false);
        assert!(s.plan(&u).selected.is_empty(), "nothing selected");
    }

    /// A whole-file unit without a file id (an older control) cannot be discarded alone.
    #[test]
    fn a_file_without_a_file_id_is_not_selectable() {
        let u = build_change_units(&[DiffFileDto {
            is_binary: true,
            ..file("old.bin", &[], "")
        }]);
        assert!(!selectable(&u[0]));
        let mut s = HunkSelection::default();
        s.set_all(&u, true);
        assert_eq!(s.plan(&u), SelectionPlan::default());
    }

    /// #985 m3: two identical edits in one file have distinct ids (`#n`), so each is
    /// checked on its own.
    #[test]
    fn identical_hunks_are_selected_one_at_a_time() {
        let u = build_change_units(&[file("dup.c", &["d0d0d0d0d0d0", "d1d1d1d1d1d1"], "f-dddd")]);
        let mut s = HunkSelection::default();
        s.toggle("d1d1d1d1d1d1");
        let plan = s.plan(&u);
        assert_eq!(plan.selected, ["d1d1d1d1d1d1"]);
        assert_eq!(plan.unselected, ["d0d0d0d0d0d0"]);
    }

    /// A thousand hunks: the plan holds each once, in order, and stays quick enough to run
    /// every frame.
    #[test]
    fn a_thousand_hunks_plan_in_order() {
        let ids: Vec<String> = (0..1000).map(|i| format!("{i:012x}")).collect();
        let files: Vec<DiffFileDto> = (0..10)
            .map(|f| {
                let hs: Vec<&str> = ids[f * 100..(f + 1) * 100]
                    .iter()
                    .map(String::as_str)
                    .collect();
                file(&format!("src/f{f}.c"), &hs, &format!("f-{f:012x}"))
            })
            .collect();
        let u = build_change_units(&files);
        let mut s = HunkSelection::default();
        for id in ids.iter().step_by(2) {
            s.toggle(id);
        }
        let start = std::time::Instant::now();
        let plan = s.plan(&u);
        assert!(start.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(plan.selected.len(), 500);
        assert_eq!(plan.unselected.len(), 500);
        assert_eq!(plan.selected[..2], [ids[0].clone(), ids[2].clone()]);
        assert_eq!(plan.selected_files.len(), 10);
    }

    #[test]
    fn the_files_line_names_a_few_and_counts_the_rest() {
        let f: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        assert_eq!(files_line(&f[..2], 3), "a, b");
        assert_eq!(files_line(&f, 3), "a, b, c and 1 more");
    }
}
