// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Line-range selection in the Review diff (#277): click a code line, Shift+click to extend
//! within the same hunk, then Copy, Attach to Chat, or Add constraint for the range.
//!
//! Rows are addressed by their index in the current layout's flattened rows (unified or
//! split), so a selection lives only as long as those rows: a re-diff or fold expansion
//! rebuilds them and drops it.

use crate::review::feed::{DiffLineDto, DiffLineKind};
use crate::review::layout::{SplitRow, UnifiedRow};

/// A selected range of rows in one layout. In split view `new_side` picks the column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSelection {
    pub anchor: usize,
    pub end: usize,
    pub split: bool,
    pub new_side: bool,
}

impl LineSelection {
    pub fn range(&self) -> (usize, usize) {
        (self.anchor.min(self.end), self.anchor.max(self.end))
    }

    pub fn contains(&self, idx: usize) -> bool {
        let (lo, hi) = self.range();
        lo <= idx && idx <= hi
    }
}

/// What a flattened row holds, as far as selection cares.
#[derive(Debug, Clone, Copy)]
pub enum RowInfo<'a> {
    /// A file banner (`hunk: None`) or a hunk header.
    Header { file: usize, hunk: Option<usize> },
    /// A code row; `None` is the empty side of a split pair.
    Line(Option<&'a DiffLineDto>),
    /// A fold gap.
    Other,
}

pub fn unified_info(rows: &[UnifiedRow], idx: usize) -> RowInfo<'_> {
    match rows.get(idx) {
        Some(UnifiedRow::FileBanner { file_idx }) => RowInfo::Header {
            file: *file_idx,
            hunk: None,
        },
        Some(UnifiedRow::HunkHeader { file_idx, hunk_idx }) => RowInfo::Header {
            file: *file_idx,
            hunk: Some(*hunk_idx),
        },
        Some(UnifiedRow::CodeLine { line }) => RowInfo::Line(Some(line)),
        _ => RowInfo::Other,
    }
}

pub fn split_info(rows: &[SplitRow], idx: usize, new_side: bool) -> RowInfo<'_> {
    match rows.get(idx) {
        Some(SplitRow::FileBanner { file_idx }) => RowInfo::Header {
            file: *file_idx,
            hunk: None,
        },
        Some(SplitRow::HunkHeader { file_idx, hunk_idx }) => RowInfo::Header {
            file: *file_idx,
            hunk: Some(*hunk_idx),
        },
        Some(SplitRow::Pair { left, right }) => RowInfo::Line(if new_side {
            right.as_ref()
        } else {
            left.as_ref()
        }),
        _ => RowInfo::Other,
    }
}

/// The `(file, hunk)` a row belongs to: the nearest banner or hunk header at or above it.
pub fn hunk_of<'a>(
    info: impl Fn(usize) -> RowInfo<'a>,
    idx: usize,
) -> Option<(usize, Option<usize>)> {
    (0..=idx).rev().find_map(|i| match info(i) {
        RowInfo::Header { file, hunk } => Some((file, hunk)),
        _ => None,
    })
}

/// The file a row belongs to.
pub fn file_of<'a>(info: impl Fn(usize) -> RowInfo<'a>, idx: usize) -> Option<usize> {
    hunk_of(info, idx).map(|(f, _)| f)
}

/// Applies a click on row `idx`: a code line starts a selection, Shift extends it within
/// the same hunk (a Shift-click in another hunk starts over, so a range never spans lines
/// the diff does not show), anything else clears it.
pub fn click<'a>(
    sel: Option<LineSelection>,
    info: impl Fn(usize) -> RowInfo<'a> + Copy,
    idx: usize,
    shift: bool,
    split: bool,
    new_side: bool,
) -> Option<LineSelection> {
    if !matches!(info(idx), RowInfo::Line(Some(_))) {
        return None;
    }
    let fresh = LineSelection {
        anchor: idx,
        end: idx,
        split,
        new_side,
    };
    match sel {
        Some(s)
            if shift
                && s.split == split
                && s.new_side == new_side
                && hunk_of(info, s.anchor) == hunk_of(info, idx) =>
        {
            Some(LineSelection { end: idx, ..s })
        }
        _ => Some(fresh),
    }
}

/// The selected code lines, in order, skipping headers, folds and empty split sides.
pub fn lines<'a>(sel: LineSelection, info: impl Fn(usize) -> RowInfo<'a>) -> Vec<&'a DiffLineDto> {
    let (lo, hi) = sel.range();
    (lo..=hi)
        .filter_map(|i| match info(i) {
            RowInfo::Line(Some(l)) => Some(l),
            _ => None,
        })
        .collect()
}

/// The lines a selection covers, as numbered in one version of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub first: u32,
    pub last: u32,
    /// Deleted lines only: the numbers are the old file's, which the current file lacks.
    pub old_file: bool,
}

impl Span {
    /// `path:N`, `path:N-M`, with ` (old file)` for deleted lines.
    pub fn location(&self, path: &str) -> String {
        let at = if self.first == self.last {
            format!("{path}:{}", self.first)
        } else {
            format!("{path}:{}-{}", self.first, self.last)
        };
        if self.old_file {
            format!("{at} (old file)")
        } else {
            at
        }
    }
}

/// The span the selection covers: new-side numbers when it has any context or added line,
/// else (deleted lines only) old-side numbers, marked as such.
pub fn span(lines: &[&DiffLineDto]) -> Option<Span> {
    let new: Vec<u32> = lines.iter().filter_map(|l| l.new_line).collect();
    let old_file = new.is_empty();
    let nums = if old_file {
        lines.iter().filter_map(|l| l.old_line).collect()
    } else {
        new
    };
    Some(Span {
        first: *nums.iter().min()?,
        last: *nums.iter().max()?,
        old_file,
    })
}

/// The selected lines as plain code text, one per line (no diff prefixes).
pub fn copy_text(lines: &[&DiffLineDto]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The selected lines with their `+` / `-` / ` ` prefixes, for an excerpt that keeps the
/// change visible.
pub fn excerpt(lines: &[&DiffLineDto]) -> String {
    lines
        .iter()
        .map(|l| {
            let sign = match l.kind {
                DiffLineKind::Ctx => ' ',
                DiffLineKind::Add => '+',
                DiffLineKind::Del => '-',
            };
            format!("{sign}{}", l.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: DiffLineKind, old: Option<u32>, new: Option<u32>, text: &str) -> DiffLineDto {
        DiffLineDto {
            kind,
            old_line: old,
            new_line: new,
            text: text.into(),
            spans: vec![],
        }
    }

    fn rows() -> Vec<UnifiedRow> {
        vec![
            UnifiedRow::FileBanner { file_idx: 0 },
            UnifiedRow::HunkHeader {
                file_idx: 0,
                hunk_idx: 0,
            },
            UnifiedRow::CodeLine {
                line: line(DiffLineKind::Ctx, Some(10), Some(10), "a"),
            },
            UnifiedRow::CodeLine {
                line: line(DiffLineKind::Del, Some(11), None, "b"),
            },
            UnifiedRow::CodeLine {
                line: line(DiffLineKind::Add, None, Some(11), "c"),
            },
            UnifiedRow::FileBanner { file_idx: 1 },
            UnifiedRow::HunkHeader {
                file_idx: 1,
                hunk_idx: 0,
            },
            UnifiedRow::CodeLine {
                line: line(DiffLineKind::Del, Some(3), None, "x"),
            },
        ]
    }

    #[test]
    fn click_and_shift_click_select_a_range_in_one_file() {
        let r = rows();
        let info = |i| unified_info(&r, i);
        let s = click(None, info, 2, false, false, true).unwrap();
        assert_eq!(s.range(), (2, 2));
        let s = click(Some(s), info, 4, true, false, true).unwrap();
        assert_eq!(s.range(), (2, 4));
        let picked = lines(s, info);
        assert_eq!(copy_text(&picked), "a\nb\nc");
        assert_eq!(excerpt(&picked), " a\n-b\n+c");
        let sp = span(&picked).unwrap();
        assert_eq!(
            (sp.first, sp.last, sp.old_file),
            (10, 11, false),
            "new-side numbers"
        );
        assert_eq!(sp.location("a.c"), "a.c:10-11");

        // Shift-click in another file starts over there; a header click clears.
        let other = click(Some(s), info, 7, true, false, true).unwrap();
        assert_eq!(other.range(), (7, 7));
        let sp = span(&lines(other, info)).unwrap();
        assert_eq!(
            (sp.first, sp.last, sp.old_file),
            (3, 3, true),
            "deleted only: old numbers"
        );
        assert_eq!(sp.location("b.c"), "b.c:3 (old file)");
        assert_eq!(click(Some(s), info, 1, false, false, true), None);
        // A plain click restarts; Shift without a selection starts one.
        assert_eq!(
            click(Some(s), info, 3, false, false, true).unwrap().range(),
            (3, 3)
        );
        assert_eq!(
            click(None, info, 3, true, false, true).unwrap().range(),
            (3, 3)
        );
    }

    #[test]
    fn shift_click_stays_in_one_hunk() {
        let mut r = rows();
        // A second hunk in file 0, after the first one's lines.
        r.insert(
            5,
            UnifiedRow::HunkHeader {
                file_idx: 0,
                hunk_idx: 1,
            },
        );
        r.insert(
            6,
            UnifiedRow::CodeLine {
                line: line(DiffLineKind::Ctx, Some(80), Some(80), "far"),
            },
        );
        let info = |i| unified_info(&r, i);
        let s = click(None, info, 2, false, false, true).unwrap();
        let s2 = click(Some(s), info, 6, true, false, true).unwrap();
        assert_eq!(s2.range(), (6, 6), "the other hunk starts over");
        assert_eq!(
            click(Some(s), info, 4, true, false, true).unwrap().range(),
            (2, 4)
        );
    }

    #[test]
    fn split_selection_keeps_to_one_side() {
        let pair =
            |l: Option<DiffLineDto>, r: Option<DiffLineDto>| SplitRow::Pair { left: l, right: r };
        let r = vec![
            SplitRow::FileBanner { file_idx: 0 },
            pair(
                Some(line(DiffLineKind::Del, Some(5), None, "old")),
                Some(line(DiffLineKind::Add, None, Some(5), "new")),
            ),
            pair(None, Some(line(DiffLineKind::Add, None, Some(6), "more"))),
        ];
        let right = |i| split_info(&r, i, true);
        let left = |i| split_info(&r, i, false);
        let s = click(None, right, 1, false, true, true).unwrap();
        let s = click(Some(s), right, 2, true, true, true).unwrap();
        assert_eq!(copy_text(&lines(s, right)), "new\nmore");
        assert_eq!(
            click(None, left, 2, false, true, false),
            None,
            "an empty side"
        );
        // Shift-click on the other side starts over there.
        let l = click(Some(s), left, 1, true, true, false).unwrap();
        assert_eq!((l.range(), l.new_side), ((1, 1), false));
        assert_eq!(copy_text(&lines(l, left)), "old");
    }
}
