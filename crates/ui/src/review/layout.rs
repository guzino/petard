// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure geometry, hysteresis, virtualization, side-by-side alignment, context-gap math,
//! and semantic Change Story ordering for the Human Review pane.

use crate::review::feed::{DiffFileDto, DiffLineDto, DiffLineKind, FileChangeKind};
use crate::review::{DiffLayoutPref, ReviewMode};
use std::collections::HashMap;
use std::ops::Range;

pub const COLLAPSED_WIDTH: f32 = 40.0;
pub const DOCKED_DEFAULT_WIDTH: f32 = 390.0;
pub const DOCKED_MIN_WIDTH: f32 = 320.0;
pub const DOCKED_MAX_WIDTH: f32 = 620.0;
pub const EXPANDED_DEFAULT_FRAC: f32 = 0.68;
pub const CENTER_MIN_WIDTH: f32 = 360.0;
pub const NAV_BASE_AUTO_COLLAPSE_WIDTH: f32 = 1020.0;
pub const NAV_EXPANDED_AUTO_COLLAPSE_WIDTH: f32 = 1400.0;
pub const DRAWER_WINDOW_THRESHOLD: f32 = 900.0;
pub const HYSTERESIS_SPLIT_ENTER: f32 = 660.0;
pub const HYSTERESIS_UNIFIED_ENTER: f32 = 560.0;
pub const MODE_ANIMATION_SECS: f32 = 0.18;
pub const CHANGE_STORY_EXPANDED_WIDTH: f32 = 220.0;
pub const CHANGE_STORY_DOCKED_MAX_ROWS: usize = 5;
pub const CHANGE_RIBBON_WIDTH: f32 = 6.0;
pub const CONTEXT_EXPAND_STEP: u32 = 20;

pub const FILE_BANNER_HEIGHT: f32 = 26.0;
pub const HUNK_HEADER_HEIGHT: f32 = 28.0;
pub const FOLD_GAP_HEIGHT: f32 = 24.0;
pub const CODE_LINE_HEIGHT: f32 = 19.0;
pub const SPLIT_LINE_HEIGHT: f32 = 20.0;
pub const CODE_FONT_DEFAULT: f32 = 12.0;
pub const CODE_FONT_MIN: f32 = 11.0;
pub const CODE_FONT_MAX: f32 = 16.0;
/// Estimated monospace advance per point of font size (the Memory layout's tests size rows
/// with it; the diff measures its text).
#[cfg(test)]
const CHAR_WIDTH_PER_PT: f32 = 7.25 / CODE_FONT_DEFAULT;

/// Diff monospace size and the row metrics derived from it (12 pt gives 19 / 20 px rows).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CodeMetrics {
    pub font_size: f32,
}

impl CodeMetrics {
    pub fn new(font_size: f32) -> Self {
        let font_size = if font_size.is_finite() {
            font_size.clamp(CODE_FONT_MIN, CODE_FONT_MAX)
        } else {
            CODE_FONT_DEFAULT
        };
        Self { font_size }
    }

    pub fn line_height(self) -> f32 {
        self.font_size + (CODE_LINE_HEIGHT - CODE_FONT_DEFAULT)
    }

    pub fn split_line_height(self) -> f32 {
        self.font_size + (SPLIT_LINE_HEIGHT - CODE_FONT_DEFAULT)
    }

    #[cfg(test)]
    pub fn char_width(self) -> f32 {
        self.font_size * CHAR_WIDTH_PER_PT
    }
}

impl Default for CodeMetrics {
    fn default() -> Self {
        Self::new(CODE_FONT_DEFAULT)
    }
}

/// Returns whether the left navigation rail should collapse to `60 px`.
/// Manual user preference (`Some(v)`) always wins over responsive rules.
pub fn should_collapse_nav(manual_pref: Option<bool>, window_w: f32, mode: ReviewMode) -> bool {
    manual_pref.unwrap_or_else(|| {
        window_w < NAV_BASE_AUTO_COLLAPSE_WIDTH
            || (mode == ReviewMode::Expanded && window_w < NAV_EXPANDED_AUTO_COLLAPSE_WIDTH)
    })
}

/// Below `900 px` window width, open Review modes render as an overlay drawer with scrim so the
/// center page is never squeezed below `CENTER_MIN_WIDTH`.
pub fn is_drawer_mode(window_w: f32, mode: ReviewMode) -> bool {
    window_w < DRAWER_WINDOW_THRESHOLD && mode != ReviewMode::Collapsed
}

/// Maximum docked/expanded side-panel width that still leaves `>= 360 px` for the center column.
pub fn max_side_panel_width(window_w: f32, nav_w: f32) -> f32 {
    (window_w - nav_w - CENTER_MIN_WIDTH).max(COLLAPSED_WIDTH)
}

/// Computes the target Review panel width for the active mode, respecting drag bounds and the
/// `>= 360 px` center floor.
pub fn target_panel_width(
    mode: ReviewMode,
    docked_width: f32,
    expanded_width: Option<f32>,
    window_w: f32,
    nav_w: f32,
) -> f32 {
    match mode {
        ReviewMode::Collapsed => COLLAPSED_WIDTH,
        ReviewMode::Docked => {
            if is_drawer_mode(window_w, mode) {
                let max_drawer = (window_w - 48.0).max(DOCKED_MIN_WIDTH);
                docked_width.clamp(DOCKED_MIN_WIDTH, DOCKED_MAX_WIDTH.min(max_drawer))
            } else {
                let cap = max_side_panel_width(window_w, nav_w);
                let upper = DOCKED_MAX_WIDTH.min(cap);
                let lower = DOCKED_MIN_WIDTH.min(upper);
                docked_width.clamp(lower, upper)
            }
        }
        ReviewMode::Expanded => {
            if is_drawer_mode(window_w, mode) {
                (window_w - 48.0).max(DOCKED_MIN_WIDTH)
            } else {
                let cap = max_side_panel_width(window_w, nav_w);
                let desired = expanded_width.unwrap_or(window_w * EXPANDED_DEFAULT_FRAC);
                let lower = DOCKED_MIN_WIDTH.min(cap);
                desired.clamp(lower, cap)
            }
        }
    }
}

/// Resolves whether the diff pane should render side-by-side (`true`) or unified (`false`).
/// In `Auto` mode, hysteresis avoids flicker between `560 px` and `660 px`.
pub fn resolve_diff_layout(pref: DiffLayoutPref, diff_pane_w: f32, currently_split: bool) -> bool {
    match pref {
        DiffLayoutPref::Unified => false,
        DiffLayoutPref::Split => true,
        DiffLayoutPref::Auto => {
            if currently_split {
                diff_pane_w >= HYSTERESIS_UNIFIED_ENTER
            } else {
                diff_pane_w >= HYSTERESIS_SPLIT_ENTER
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileCategory {
    Source = 0,
    Tests = 1,
    Config = 2,
}

pub fn classify_file_category(path: &str) -> FileCategory {
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    if lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || basename.starts_with("test_")
        || basename.contains("_test.")
        || basename.contains(".test.")
        || basename.contains(".spec.")
    {
        return FileCategory::Tests;
    }
    if matches!(
        basename,
        "makefile"
            | "dockerfile"
            | "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "cmakelists.txt"
            | ".gitignore"
    ) || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".json")
        || lower.ends_with(".md")
        || lower.ends_with(".mk")
        || lower.ends_with(".ini")
        || lower.ends_with(".cfg")
    {
        return FileCategory::Config;
    }
    FileCategory::Source
}

/// Compact symbol identifier extracted from a hunk's enclosing `func_header` for Change Story.
pub fn compact_symbol_label(symbol: Option<&str>, basename: &str) -> String {
    let Some(raw) = symbol.map(str::trim).filter(|s| !s.is_empty()) else {
        return basename.to_string();
    };
    // Prefer identifier immediately preceding `(` when present (e.g. `int sum_array(...)` -> `sum_array`).
    if let Some(paren) = raw.find('(') {
        let head = raw[..paren].trim();
        if let Some(ident) = head
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
            .rfind(|s| !s.is_empty())
        {
            return ident.to_string();
        }
    }
    raw.trim_end_matches(['{', ':']).trim().to_string()
}

pub fn path_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Semantic change unit shown in the flat Change Story navigator (no file tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeUnit {
    pub id: String,
    pub file_idx: usize,
    pub hunk_idx: Option<usize>,
    pub file_path: String,
    pub basename: String,
    pub symbol: String,
    pub change_kind: FileChangeKind,
    pub category: FileCategory,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub too_large: bool,
    /// First changed line on the new side (1-based), for "Open file"; `None` for a whole-file
    /// unit with no hunks.
    pub line: Option<u32>,
}

/// Flattens `files` into semantic change units ordered Source -> Tests -> Config.
pub fn build_change_units(files: &[DiffFileDto]) -> Vec<ChangeUnit> {
    let mut indexed: Vec<(FileCategory, usize, ChangeUnit)> = Vec::new();
    let mut seq = 0usize;
    for (file_idx, file) in files.iter().enumerate() {
        let category = classify_file_category(&file.path);
        let basename = path_basename(&file.path).to_string();
        if file.hunks.is_empty() {
            indexed.push((
                category,
                seq,
                ChangeUnit {
                    // The file id when control gives one: a whole-file unit is then
                    // selected and discarded by it (#986).
                    id: if file.file_id.starts_with("f-") {
                        file.file_id.clone()
                    } else {
                        format!("file:{}", file.path)
                    },
                    file_idx,
                    hunk_idx: None,
                    file_path: file.path.clone(),
                    basename: basename.clone(),
                    symbol: basename,
                    change_kind: file.change_kind,
                    category,
                    additions: file.additions,
                    deletions: file.deletions,
                    is_binary: file.is_binary,
                    too_large: file.too_large,
                    line: None,
                },
            ));
            seq += 1;
        } else {
            for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
                let adds = hunk
                    .lines
                    .iter()
                    .filter(|l| l.kind == DiffLineKind::Add)
                    .count();
                let dels = hunk
                    .lines
                    .iter()
                    .filter(|l| l.kind == DiffLineKind::Del)
                    .count();
                indexed.push((
                    category,
                    seq,
                    ChangeUnit {
                        id: hunk.id.clone(),
                        file_idx,
                        hunk_idx: Some(hunk_idx),
                        file_path: file.path.clone(),
                        basename: basename.clone(),
                        symbol: compact_symbol_label(hunk.symbol.as_deref(), &basename),
                        change_kind: file.change_kind,
                        category,
                        additions: adds,
                        deletions: dels,
                        is_binary: false,
                        too_large: false,
                        line: Some(first_changed_line(hunk)),
                    },
                ));
                seq += 1;
            }
        }
    }
    indexed.sort_by_key(|(cat, ord, _)| (*cat, *ord));
    indexed.into_iter().map(|(_, _, u)| u).collect()
}

/// The new-side line of a hunk's first added or deleted line (a deletion maps to the line
/// that follows it), else the hunk start.
fn first_changed_line(hunk: &crate::review::feed::DiffHunkDto) -> u32 {
    let first_change = hunk
        .lines
        .iter()
        .position(|l| l.kind != DiffLineKind::Ctx)
        .unwrap_or(0);
    hunk.lines[first_change..]
        .iter()
        .find_map(|l| l.new_line)
        .unwrap_or(hunk.new_start)
        .max(1)
}

/// Identifies a foldable unchanged context gap in a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FoldKey {
    pub path: String,
    /// `0` = before hunk 0, `k` = between hunk `k-1` and `k`, `hunks.len()` = after last hunk.
    pub gap_idx: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapSpec {
    pub key: FoldKey,
    pub file_idx: usize,
    pub start_line: u32,
    pub end_line: u32,
    pub total_hidden: u32,
    /// The gap sits above a hunk: it opens upwards from the hunk, so the lines next to the
    /// change show first (#985 M4). The gap after the last hunk opens downwards.
    pub from_end: bool,
}

impl GapSpec {
    pub fn remaining(&self, loaded_count: usize) -> u32 {
        self.total_hidden.saturating_sub(loaded_count as u32)
    }

    /// Computes the next inclusive 1-based `(start, end)` line range to fetch from
    /// `/api/review/context`, expanding by `CONTEXT_EXPAND_STEP` (20) lines on normal click or
    /// the entire remaining gap on Shift+click, from the end next to the hunk.
    pub fn next_fetch_range(&self, already_loaded: usize, expand_all: bool) -> Option<(u32, u32)> {
        let rem = self.remaining(already_loaded);
        if rem == 0 {
            return None;
        }
        let take = if expand_all {
            rem
        } else {
            rem.min(CONTEXT_EXPAND_STEP)
        };
        if self.from_end {
            let fetch_end = self.end_line.saturating_sub(already_loaded as u32);
            let fetch_start = fetch_end
                .saturating_sub(take.saturating_sub(1))
                .max(self.start_line);
            return Some((fetch_start, fetch_end));
        }
        let fetch_start = self.start_line.saturating_add(already_loaded as u32);
        let fetch_end = fetch_start.saturating_add(take).saturating_sub(1);
        Some((fetch_start, fetch_end.min(self.end_line)))
    }
}

pub fn gap_before_hunk(file: &DiffFileDto, file_idx: usize, hunk_idx: usize) -> Option<GapSpec> {
    let hunk = file.hunks.get(hunk_idx)?;
    if hunk.hidden_before == 0 {
        return None;
    }
    let (start_line, end_line) = if hunk_idx == 0 {
        let end = hunk.new_start.saturating_sub(1).max(1);
        let start = hunk.new_start.saturating_sub(hunk.hidden_before).max(1);
        (start, end.max(start))
    } else {
        let prev = &file.hunks[hunk_idx - 1];
        let start = prev.new_start.saturating_add(prev.new_lines).max(1);
        let end = start
            .saturating_add(hunk.hidden_before)
            .saturating_sub(1)
            .max(start);
        (start, end)
    };
    Some(GapSpec {
        key: FoldKey {
            path: file.path.clone(),
            gap_idx: hunk_idx,
        },
        file_idx,
        start_line,
        end_line,
        total_hidden: hunk.hidden_before,
        from_end: true,
    })
}

pub fn gap_after_last_hunk(file: &DiffFileDto, file_idx: usize) -> Option<GapSpec> {
    let last = file.hunks.last()?;
    if last.hidden_after == 0 {
        return None;
    }
    let start = last.new_start.saturating_add(last.new_lines).max(1);
    let end = start
        .saturating_add(last.hidden_after)
        .saturating_sub(1)
        .max(start);
    Some(GapSpec {
        key: FoldKey {
            path: file.path.clone(),
            gap_idx: file.hunks.len(),
        },
        file_idx,
        start_line: start,
        end_line: end,
        total_hidden: last.hidden_after,
        from_end: false,
    })
}

/// Pairs deletions and additions inside a hunk for side-by-side alignment.
/// Contiguous `Del` followed by `Add` blocks are zipped row-by-row with `None` padding on the
/// shorter side so the UI can paint aligned hatched filler rows.
pub fn pair_hunk_lines(lines: &[DiffLineDto]) -> Vec<(Option<DiffLineDto>, Option<DiffLineDto>)> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        match lines[i].kind {
            DiffLineKind::Ctx => {
                out.push((Some(lines[i].clone()), Some(lines[i].clone())));
                i += 1;
            }
            DiffLineKind::Del => {
                let del_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Del {
                    i += 1;
                }
                let del_end = i;
                let add_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Add {
                    i += 1;
                }
                let add_end = i;
                let dels = &lines[del_start..del_end];
                let adds = &lines[add_start..add_end];
                let count = dels.len().max(adds.len());
                for k in 0..count {
                    out.push((dels.get(k).cloned(), adds.get(k).cloned()));
                }
            }
            DiffLineKind::Add => {
                out.push((None, Some(lines[i].clone())));
                i += 1;
            }
        }
    }
    out
}

/// Flattened row for virtualized Unified rendering.
#[derive(Debug, Clone)]
pub enum UnifiedRow {
    FileBanner { file_idx: usize },
    HunkHeader { file_idx: usize, hunk_idx: usize },
    FoldGap { gap: GapSpec, remaining: u32 },
    CodeLine { line: DiffLineDto },
}

/// Flattened row for virtualized Side-by-Side rendering.
#[derive(Debug, Clone)]
pub enum SplitRow {
    FileBanner {
        file_idx: usize,
    },
    HunkHeader {
        file_idx: usize,
        hunk_idx: usize,
    },
    FoldGap {
        gap: GapSpec,
        remaining: u32,
    },
    Pair {
        left: Option<DiffLineDto>,
        right: Option<DiffLineDto>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ExpandedGapState {
    pub lines: Vec<DiffLineDto>,
    pub loading: bool,
    pub error: Option<String>,
}

/// Builds flattened Unified rows in semantic Change Story file order (Source -> Tests -> Config),
/// interleaving any expanded `/api/review/context` lines and remaining fold gap separators.
pub fn build_unified_rows(
    files: &[DiffFileDto],
    expanded: &HashMap<FoldKey, ExpandedGapState>,
) -> Vec<UnifiedRow> {
    let file_order = sorted_file_indices(files);
    let mut rows = Vec::new();
    for file_idx in file_order {
        let file = &files[file_idx];
        if file.hunks.is_empty() {
            rows.push(UnifiedRow::FileBanner { file_idx });
            continue;
        }
        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            if let Some(gap) = gap_before_hunk(file, file_idx, hunk_idx) {
                push_unified_gap(&mut rows, gap, expanded);
            }
            rows.push(UnifiedRow::HunkHeader { file_idx, hunk_idx });
            for line in &hunk.lines {
                rows.push(UnifiedRow::CodeLine { line: line.clone() });
            }
        }
        if let Some(gap) = gap_after_last_hunk(file, file_idx) {
            push_unified_gap(&mut rows, gap, expanded);
        }
    }
    rows
}

fn push_unified_gap(
    rows: &mut Vec<UnifiedRow>,
    gap: GapSpec,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
) {
    let loaded = expanded
        .get(&gap.key)
        .map(|s| s.lines.as_slice())
        .unwrap_or(&[]);
    let rem = gap.remaining(loaded.len());
    // A gap above a hunk keeps its fold row on top, the loaded lines next to the hunk.
    let fold_first = gap.from_end;
    let fold = (rem > 0).then_some(UnifiedRow::FoldGap {
        gap,
        remaining: rem,
    });
    if fold_first {
        rows.extend(fold.clone());
    }
    for line in loaded {
        rows.push(UnifiedRow::CodeLine { line: line.clone() });
    }
    if !fold_first {
        rows.extend(fold);
    }
}

/// Builds flattened Side-by-Side rows in semantic Change Story file order.
pub fn build_split_rows(
    files: &[DiffFileDto],
    expanded: &HashMap<FoldKey, ExpandedGapState>,
) -> Vec<SplitRow> {
    let file_order = sorted_file_indices(files);
    let mut rows = Vec::new();
    for file_idx in file_order {
        let file = &files[file_idx];
        if file.hunks.is_empty() {
            rows.push(SplitRow::FileBanner { file_idx });
            continue;
        }
        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            if let Some(gap) = gap_before_hunk(file, file_idx, hunk_idx) {
                push_split_gap(&mut rows, gap, expanded);
            }
            rows.push(SplitRow::HunkHeader { file_idx, hunk_idx });
            for (left, right) in pair_hunk_lines(&hunk.lines) {
                rows.push(SplitRow::Pair { left, right });
            }
        }
        if let Some(gap) = gap_after_last_hunk(file, file_idx) {
            push_split_gap(&mut rows, gap, expanded);
        }
    }
    rows
}

fn push_split_gap(
    rows: &mut Vec<SplitRow>,
    gap: GapSpec,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
) {
    let loaded = expanded
        .get(&gap.key)
        .map(|s| s.lines.as_slice())
        .unwrap_or(&[]);
    let rem = gap.remaining(loaded.len());
    let fold_first = gap.from_end;
    let fold = (rem > 0).then_some(SplitRow::FoldGap {
        gap,
        remaining: rem,
    });
    if fold_first {
        rows.extend(fold.clone());
    }
    for line in loaded {
        rows.push(SplitRow::Pair {
            left: Some(line.clone()),
            right: Some(line.clone()),
        });
    }
    if !fold_first {
        rows.extend(fold);
    }
}

pub fn sorted_file_indices(files: &[DiffFileDto]) -> Vec<usize> {
    let mut order: Vec<(FileCategory, usize)> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (classify_file_category(&f.path), i))
        .collect();
    order.sort_by_key(|&(cat, idx)| (cat, idx));
    order.into_iter().map(|(_, idx)| idx).collect()
}

/// Columns a code line takes once tabs are expanded (4 columns each).
pub fn display_chars(text: &str) -> usize {
    text.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// Prefix-sum vertical layout index enabling \(O(\log N)\) viewport slicing on large diffs.
#[derive(Debug, Clone, Default)]
pub struct VirtualMetrics {
    pub width_bucket: i32,
    pub cache_key: String,
    pub row_heights: Vec<f32>,
    /// `prefix_sums.len() == row_heights.len() + 1`, with `prefix_sums[0] == 0.0`.
    pub prefix_sums: Vec<f32>,
    pub anchor_y: HashMap<String, f32>,
}

impl VirtualMetrics {
    pub fn total_height(&self) -> f32 {
        self.prefix_sums.last().copied().unwrap_or(0.0)
    }

    pub fn row_top(&self, idx: usize) -> f32 {
        self.prefix_sums.get(idx).copied().unwrap_or(0.0)
    }

    pub fn row_height(&self, idx: usize) -> f32 {
        self.row_heights
            .get(idx)
            .copied()
            .unwrap_or(CODE_LINE_HEIGHT)
    }

    /// Returns the half-open row index range intersecting `[min_y, max_y]`, plus `overscan` rows.
    pub fn visible_range(&self, min_y: f32, max_y: f32, overscan: usize) -> Range<usize> {
        let n = self.row_heights.len();
        if n == 0 || max_y <= 0.0 {
            return 0..0;
        }
        // First row whose bottom (`prefix_sums[i + 1]`) exceeds `min_y`.
        let first = self.prefix_sums[1..].partition_point(|&bottom| bottom <= min_y);
        // First row whose top (`prefix_sums[i]`) is at or past `max_y`.
        let end = self.prefix_sums[..n].partition_point(|&top| top < max_y);
        let start = first.saturating_sub(overscan);
        let stop = (end + overscan).min(n);
        start..stop
    }

    /// The row at content `y` (clamped to the last row); `None` with no rows.
    pub fn row_at(&self, y: f32) -> Option<usize> {
        let n = self.row_heights.len();
        if n == 0 {
            return None;
        }
        Some(
            self.prefix_sums[1..]
                .partition_point(|&bottom| bottom <= y)
                .min(n - 1),
        )
    }

    /// Unified rows that never wrap: every code line is one `line_height` row, and long
    /// lines scroll sideways (#985 M2).
    pub fn build_unified(
        files: &[DiffFileDto],
        rows: &[UnifiedRow],
        text_col_width: f32,
        code: CodeMetrics,
        cache_key: String,
    ) -> Self {
        Self::build_unified_with(files, rows, text_col_width, cache_key, |_| {
            code.line_height()
        })
    }

    /// Unified rows that wrap at `text_col_width`: `row_height` gives each code line's
    /// height from its laid-out text, never a character-count estimate (#985 M2: rows were
    /// guessed at 19 px per wrapped line against real 14 px rows).
    pub fn build_unified_wrapped(
        files: &[DiffFileDto],
        rows: &[UnifiedRow],
        text_col_width: f32,
        cache_key: String,
        row_height: impl Fn(&DiffLineDto) -> f32,
    ) -> Self {
        Self::build_unified_with(files, rows, text_col_width, cache_key, row_height)
    }

    fn build_unified_with(
        files: &[DiffFileDto],
        rows: &[UnifiedRow],
        text_col_width: f32,
        cache_key: String,
        row_height: impl Fn(&DiffLineDto) -> f32,
    ) -> Self {
        let width_bucket = (text_col_width / 4.0).round() as i32;
        let mut row_heights = Vec::with_capacity(rows.len());
        let mut prefix_sums = Vec::with_capacity(rows.len() + 1);
        let mut anchor_y = HashMap::new();
        let mut y = 0.0_f32;
        prefix_sums.push(0.0);

        for row in rows {
            let h = match row {
                UnifiedRow::FileBanner { file_idx } => {
                    if let Some(f) = files.get(*file_idx) {
                        anchor_y.entry(format!("file:{}", f.path)).or_insert(y);
                    }
                    FILE_BANNER_HEIGHT
                }
                UnifiedRow::HunkHeader { file_idx, hunk_idx } => {
                    if let Some(hunk) = files.get(*file_idx).and_then(|f| f.hunks.get(*hunk_idx)) {
                        anchor_y.insert(hunk.id.clone(), y);
                    }
                    HUNK_HEADER_HEIGHT
                }
                UnifiedRow::FoldGap { .. } => FOLD_GAP_HEIGHT,
                UnifiedRow::CodeLine { line } => row_height(line),
            };
            row_heights.push(h);
            y += h;
            prefix_sums.push(y);
        }

        Self {
            width_bucket,
            cache_key,
            row_heights,
            prefix_sums,
            anchor_y,
        }
    }

    /// The change unit (hunk id or `file:path`) whose anchor is the last at or above `y`, and
    /// `y`'s distance below it. Used to keep the same place on screen across layouts.
    pub fn anchor_at(&self, y: f32) -> Option<(&str, f32)> {
        self.anchor_y
            .iter()
            .filter(|(_, &top)| top <= y + 0.5)
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(id, &top)| (id.as_str(), (y - top).max(0.0)))
    }

    pub fn build_split(
        files: &[DiffFileDto],
        rows: &[SplitRow],
        code: CodeMetrics,
        cache_key: String,
    ) -> Self {
        let mut row_heights = Vec::with_capacity(rows.len());
        let mut prefix_sums = Vec::with_capacity(rows.len() + 1);
        let mut anchor_y = HashMap::new();
        let mut y = 0.0_f32;
        prefix_sums.push(0.0);

        for row in rows {
            let h = match row {
                SplitRow::FileBanner { file_idx } => {
                    if let Some(f) = files.get(*file_idx) {
                        anchor_y.entry(format!("file:{}", f.path)).or_insert(y);
                    }
                    FILE_BANNER_HEIGHT
                }
                SplitRow::HunkHeader { file_idx, hunk_idx } => {
                    if let Some(hunk) = files.get(*file_idx).and_then(|f| f.hunks.get(*hunk_idx)) {
                        anchor_y.insert(hunk.id.clone(), y);
                    }
                    HUNK_HEADER_HEIGHT
                }
                SplitRow::FoldGap { .. } => FOLD_GAP_HEIGHT,
                SplitRow::Pair { .. } => code.split_line_height(),
            };
            row_heights.push(h);
            y += h;
            prefix_sums.push(y);
        }

        Self {
            width_bucket: 0,
            cache_key,
            row_heights,
            prefix_sums,
            anchor_y,
        }
    }
}

/// Entry for painting a mark on the `6 px` right-edge Change Ribbon minimap.
#[derive(Debug, Clone)]
pub struct RibbonMark {
    pub unit_id: String,
    pub y_frac: f32,
    pub h_frac: f32,
    pub additions: usize,
    pub deletions: usize,
}

/// Computes proportional vertical marks for the `6 px` Change Ribbon.
pub fn build_ribbon_marks(units: &[ChangeUnit], metrics: &VirtualMetrics) -> Vec<RibbonMark> {
    let total = metrics.total_height().max(1.0);
    let mut marks = Vec::with_capacity(units.len());
    for (idx, u) in units.iter().enumerate() {
        let y = metrics.anchor_y.get(&u.id).copied().unwrap_or(0.0);
        let next_y = units
            .get(idx + 1)
            .and_then(|n| metrics.anchor_y.get(&n.id).copied())
            .unwrap_or(total);
        let span = (next_y - y).max(CODE_LINE_HEIGHT);
        marks.push(RibbonMark {
            unit_id: u.id.clone(),
            y_frac: (y / total).clamp(0.0, 1.0),
            h_frac: (span / total).clamp(0.015, 1.0),
            additions: u.additions,
            deletions: u.deletions,
        });
    }
    marks
}

/// Helper to build a synthetic `n`-line diff file for virtualization stress tests.
#[cfg(test)]
fn synthetic_large_file(line_count: usize) -> DiffFileDto {
    use crate::review::feed::DiffHunkDto;
    let mut lines = Vec::with_capacity(line_count);
    for i in 0..line_count {
        let kind = match i % 5 {
            0 => DiffLineKind::Add,
            1 => DiffLineKind::Del,
            _ => DiffLineKind::Ctx,
        };
        lines.push(DiffLineDto {
            kind,
            old_line: (kind != DiffLineKind::Add).then_some((i + 1) as u32),
            new_line: (kind != DiffLineKind::Del).then_some((i + 1) as u32),
            text: format!("    int value_{i} = compute_step(state, {i}); // row {i}"),
            spans: Vec::new(),
        });
    }
    DiffFileDto {
        path: "src/large.c".into(),
        old_path: None,
        change_kind: FileChangeKind::Modified,
        language: "c".into(),
        additions: line_count / 5,
        deletions: line_count / 5,
        is_binary: false,
        too_large: false,
        file_id: String::new(),
        mode: None,
        size: None,
        sha256: None,
        hunks: vec![DiffHunkDto {
            id: "deadbeef0001".into(),
            header: format!("@@ -1,{line_count} +1,{line_count} @@"),
            symbol: Some("void big_fn(void)".into()),
            old_start: 1,
            old_lines: line_count as u32,
            new_start: 1,
            new_lines: line_count as u32,
            hidden_before: 0,
            hidden_after: 0,
            lines,
            ir_node_ids: Vec::new(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::feed::ProjectionViewDto;

    const REV3_JSON: &str = include_str!("../../../../fixtures/review/projection-rev3.json");

    #[test]
    fn change_units_point_open_file_at_the_first_changed_line() {
        use crate::review::feed::DiffHunkDto;
        let line = |kind, old: Option<u32>, new: Option<u32>| DiffLineDto {
            kind,
            old_line: old,
            new_line: new,
            text: String::new(),
            spans: Vec::new(),
        };
        let hunk = DiffHunkDto {
            id: "h1".into(),
            new_start: 10,
            lines: vec![
                line(DiffLineKind::Ctx, Some(10), Some(10)),
                line(DiffLineKind::Ctx, Some(11), Some(11)),
                // A deletion has no new line: it maps to the line that follows it.
                line(DiffLineKind::Del, Some(12), None),
                line(DiffLineKind::Add, None, Some(12)),
            ],
            ..Default::default()
        };
        let file = DiffFileDto {
            path: "src/parse.c".into(),
            hunks: vec![hunk],
            ..Default::default()
        };
        let deleted_only = DiffFileDto {
            path: "src/gone.c".into(),
            ..Default::default()
        };
        let units = build_change_units(&[file, deleted_only]);
        let by_path = |p: &str| units.iter().find(|u| u.file_path == p).unwrap().line;
        assert_eq!(by_path("src/parse.c"), Some(12));
        assert_eq!(
            by_path("src/gone.c"),
            None,
            "a file with no hunks opens at the top"
        );
    }

    #[test]
    fn auto_layout_hysteresis_prevents_boundary_oscillation() {
        // Starting in Unified: stays Unified up to 659, enters Split at 660.
        assert!(!resolve_diff_layout(DiffLayoutPref::Auto, 559.0, false));
        assert!(!resolve_diff_layout(DiffLayoutPref::Auto, 600.0, false));
        assert!(!resolve_diff_layout(DiffLayoutPref::Auto, 659.9, false));
        assert!(resolve_diff_layout(DiffLayoutPref::Auto, 660.0, false));

        // Starting in Split: stays Split down to 560, drops to Unified below 560.
        assert!(resolve_diff_layout(DiffLayoutPref::Auto, 660.0, true));
        assert!(resolve_diff_layout(DiffLayoutPref::Auto, 600.0, true));
        assert!(resolve_diff_layout(DiffLayoutPref::Auto, 560.0, true));
        assert!(!resolve_diff_layout(DiffLayoutPref::Auto, 559.9, true));

        // Manual overrides ignore width.
        assert!(!resolve_diff_layout(DiffLayoutPref::Unified, 1200.0, true));
        assert!(resolve_diff_layout(DiffLayoutPref::Split, 320.0, false));
    }

    #[test]
    fn viewport_width_always_preserves_360px_center_floor() {
        for window_w in [920.0_f32, 1024.0, 1280.0, 1440.0, 1920.0] {
            for nav_w in [60.0_f32, 160.0] {
                let expanded =
                    target_panel_width(ReviewMode::Expanded, 390.0, Some(2000.0), window_w, nav_w);
                let center_w = window_w - nav_w - expanded;
                assert!(
                    center_w >= CENTER_MIN_WIDTH - 0.01,
                    "expanded violated center floor at win={window_w}, nav={nav_w}: center={center_w}"
                );

                let docked = target_panel_width(ReviewMode::Docked, 620.0, None, window_w, nav_w);
                let docked_center = window_w - nav_w - docked;
                assert!(
                    docked_center >= CENTER_MIN_WIDTH - 0.01,
                    "docked violated center floor at win={window_w}, nav={nav_w}: center={docked_center}"
                );
            }
        }
        assert_eq!(
            target_panel_width(ReviewMode::Collapsed, 390.0, None, 1280.0, 160.0),
            COLLAPSED_WIDTH
        );
    }

    #[test]
    fn expanded_auto_collapses_nav_below_1400_respecting_manual_pref() {
        assert!(should_collapse_nav(None, 1399.0, ReviewMode::Expanded));
        assert!(!should_collapse_nav(None, 1400.0, ReviewMode::Expanded));
        assert!(!should_collapse_nav(None, 1280.0, ReviewMode::Docked));
        assert!(should_collapse_nav(None, 1019.0, ReviewMode::Docked));
        // Manual override always wins.
        assert!(!should_collapse_nav(
            Some(false),
            1280.0,
            ReviewMode::Expanded
        ));
        assert!(should_collapse_nav(Some(true), 1600.0, ReviewMode::Docked));
        // Narrow drawer threshold.
        assert!(is_drawer_mode(899.0, ReviewMode::Docked));
        assert!(!is_drawer_mode(900.0, ReviewMode::Docked));
        assert!(!is_drawer_mode(800.0, ReviewMode::Collapsed));
    }

    #[test]
    fn split_pairing_aligns_del_add_blocks_with_none_fillers() {
        let lines = vec![
            DiffLineDto {
                kind: DiffLineKind::Ctx,
                old_line: Some(1),
                new_line: Some(1),
                text: "ctx".into(),
                spans: vec![],
            },
            DiffLineDto {
                kind: DiffLineKind::Del,
                old_line: Some(2),
                new_line: None,
                text: "old1".into(),
                spans: vec![],
            },
            DiffLineDto {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(2),
                text: "new1".into(),
                spans: vec![],
            },
            DiffLineDto {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(3),
                text: "new2".into(),
                spans: vec![],
            },
            DiffLineDto {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(4),
                text: "new3".into(),
                spans: vec![],
            },
            DiffLineDto {
                kind: DiffLineKind::Ctx,
                old_line: Some(3),
                new_line: Some(5),
                text: "tail".into(),
                spans: vec![],
            },
        ];

        let paired = pair_hunk_lines(&lines);
        assert_eq!(paired.len(), 5);
        assert!(paired[0].0.is_some() && paired[0].1.is_some()); // ctx
        assert_eq!(paired[1].0.as_ref().unwrap().text, "old1");
        assert_eq!(paired[1].1.as_ref().unwrap().text, "new1");
        assert!(paired[2].0.is_none()); // filler on left
        assert_eq!(paired[2].1.as_ref().unwrap().text, "new2");
        assert!(paired[3].0.is_none()); // filler on left
        assert_eq!(paired[3].1.as_ref().unwrap().text, "new3");
        assert_eq!(paired[4].0.as_ref().unwrap().text, "tail");
        assert_eq!(paired[4].1.as_ref().unwrap().text, "tail");
    }

    #[test]
    fn context_gap_steps_by_20_and_supports_expand_all() {
        let gap = GapSpec {
            key: FoldKey {
                path: "src/bugsum.c".into(),
                gap_idx: 1,
            },
            file_idx: 0,
            start_line: 18,
            end_line: 62,
            total_hidden: 45,
            from_end: false,
        };
        assert_eq!(gap.next_fetch_range(0, false), Some((18, 37)));
        assert_eq!(gap.next_fetch_range(20, false), Some((38, 57)));
        assert_eq!(gap.next_fetch_range(40, false), Some((58, 62)));
        assert_eq!(gap.next_fetch_range(45, false), None);
        // Shift+click expands entire remaining range at once.
        assert_eq!(gap.next_fetch_range(0, true), Some((18, 62)));
        assert_eq!(gap.next_fetch_range(20, true), Some((38, 62)));

        // #985 M4: a gap above a hunk opens from its hunk end, upwards.
        let above = GapSpec {
            from_end: true,
            ..gap
        };
        assert_eq!(above.next_fetch_range(0, false), Some((43, 62)));
        assert_eq!(above.next_fetch_range(20, false), Some((23, 42)));
        assert_eq!(above.next_fetch_range(40, false), Some((18, 22)));
        assert_eq!(above.next_fetch_range(45, false), None);
        assert_eq!(above.next_fetch_range(20, true), Some((18, 42)));
    }

    /// #985 M4: lines loaded into a gap above a hunk sit right above it, under the fold row.
    #[test]
    fn loaded_context_sits_next_to_its_hunk() {
        let file = synthetic_large_file(4);
        let mut file = file;
        file.hunks[0].hidden_before = 30;
        file.hunks[0].new_start = 31;
        file.hunks[0].old_start = 31;
        let gap = gap_before_hunk(&file, 0, 0).expect("gap");
        assert!(gap.from_end);
        assert_eq!((gap.start_line, gap.end_line), (1, 30));
        let mut expanded = HashMap::new();
        let ctx = |n: u32| DiffLineDto {
            kind: DiffLineKind::Ctx,
            old_line: Some(n),
            new_line: Some(n),
            text: format!("ctx {n}"),
            spans: vec![],
        };
        expanded.insert(
            gap.key.clone(),
            ExpandedGapState {
                lines: (11..=30).map(ctx).collect(),
                ..Default::default()
            },
        );
        let rows = build_unified_rows(std::slice::from_ref(&file), &expanded);
        assert!(matches!(rows[0], UnifiedRow::FoldGap { remaining: 10, .. }));
        assert!(matches!(&rows[1], UnifiedRow::CodeLine { line } if line.new_line == Some(11)));
        assert!(matches!(&rows[20], UnifiedRow::CodeLine { line } if line.new_line == Some(30)));
        assert!(matches!(rows[21], UnifiedRow::HunkHeader { .. }));
        let split = build_split_rows(std::slice::from_ref(&file), &expanded);
        assert!(matches!(split[0], SplitRow::FoldGap { remaining: 10, .. }));
        assert!(matches!(split[21], SplitRow::HunkHeader { .. }));
    }

    #[test]
    fn virtualization_prefix_sums_slice_5000_line_diff_accurately() {
        let files = vec![synthetic_large_file(5000)];
        let expanded = HashMap::new();
        let rows = build_unified_rows(&files, &expanded);
        assert_eq!(rows.len(), 5001); // 1 hunk header + 5000 lines

        let metrics = VirtualMetrics::build_unified(
            &files,
            &rows,
            420.0,
            CodeMetrics::default(),
            "stress".into(),
        );
        assert_eq!(metrics.prefix_sums.len(), rows.len() + 1);
        assert!(metrics.total_height() > 5000.0 * CODE_LINE_HEIGHT - 1.0);

        // A 600 px viewport midway down the 5,000-line file renders only ~35 rows + overscan.
        let mid_y = metrics.total_height() * 0.5;
        let vis = metrics.visible_range(mid_y, mid_y + 600.0, 2);
        assert!(
            vis.len() < 45,
            "expected virtualized slice, got {}",
            vis.len()
        );
        assert!(metrics.row_top(vis.start) <= mid_y);
        assert!(metrics.row_top(vis.end) >= mid_y + 600.0);
    }

    #[test]
    fn change_units_sort_source_tests_config_from_rev3_fixture() {
        let view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");
        let units = build_change_units(&view.files);
        assert_eq!(units.len(), 6); // 2 bugsum hunks + 1 binary + 1 too_large + 1 test + 1 Makefile

        // Source units first, then Tests, then Config.
        let categories: Vec<FileCategory> = units.iter().map(|u| u.category).collect();
        let mut sorted = categories.clone();
        sorted.sort();
        assert_eq!(categories, sorted);
        assert_eq!(units[0].symbol, "sum_array");
        assert_eq!(units[0].basename, "bugsum.c");
        assert_eq!(units[1].symbol, "guard_null");
        assert_eq!(units[4].category, FileCategory::Tests);
        assert_eq!(units[4].symbol, "test_golden_sum");
        assert_eq!(units[5].category, FileCategory::Config);
        assert_eq!(units[5].basename, "Makefile");

        // Ribbon marks map every unit into [0.0, 1.0].
        let expanded = HashMap::new();
        let rows = build_unified_rows(&view.files, &expanded);
        let metrics = VirtualMetrics::build_unified(
            &view.files,
            &rows,
            360.0,
            CodeMetrics::default(),
            "rev3".into(),
        );
        let marks = build_ribbon_marks(&units, &metrics);
        assert_eq!(marks.len(), units.len());
        assert!(marks.iter().all(|m| (0.0..=1.0).contains(&m.y_frac)));
    }

    #[test]
    fn code_font_size_scales_row_heights_and_clamps() {
        let base = CodeMetrics::default();
        assert_eq!(base.line_height(), CODE_LINE_HEIGHT);
        assert_eq!(base.split_line_height(), SPLIT_LINE_HEIGHT);
        let big = CodeMetrics::new(14.0);
        assert_eq!(big.line_height(), 21.0);
        assert_eq!(big.split_line_height(), 22.0);
        assert!(big.char_width() > base.char_width());
        assert_eq!(CodeMetrics::new(40.0).font_size, CODE_FONT_MAX);
        assert_eq!(CodeMetrics::new(2.0).font_size, CODE_FONT_MIN);
        assert_eq!(CodeMetrics::new(f32::NAN).font_size, CODE_FONT_DEFAULT);

        let files = vec![synthetic_large_file(100)];
        let rows = build_split_rows(&files, &HashMap::new());
        let small = VirtualMetrics::build_split(&files, &rows, base, "a".into());
        let large = VirtualMetrics::build_split(&files, &rows, big, "a".into());
        assert!(large.total_height() > small.total_height() + 100.0 * 1.5);
    }
}
