// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Virtualized Unified and Side-by-Side diff explorer with intraline UTF-8 byte spans,
//! opaque 2 px gutter bars, hatched split fillers, context folding, and IR diff tab.

use crate::chat::palette::VIOLET_TEXT;
use crate::review::feed::{
    DiffFileDto, DiffHunkDto, DiffLineDto, DiffLineKind, FileChangeKind, ProjectionViewDto,
    ReviewFeedState,
};
use crate::review::layout::{
    build_ribbon_marks, build_split_rows, build_unified_rows, ChangeUnit, CodeMetrics,
    ExpandedGapState, FoldKey, GapSpec, SplitRow, UnifiedRow, VirtualMetrics, CHANGE_RIBBON_WIDTH,
};
use crate::review::line_select::{self, LineSelection, RowInfo};
use crate::review::navigator::{draw_change_ribbon, paint_reviewed_check};
use crate::review::selection::Checks;
use crate::review::ReviewAction;
use crate::shell::{paint_control_border, CONTROL_BG, CONTROL_HOVER_BG, CONTROL_RADIUS};
use crate::theme::Tokens;
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Stroke,
    Ui, Vec2,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Line-number font of the gutters.
const LINE_NUMBER_SIZE: f32 = 10.5;
/// Fewest digits a gutter column is sized for, so the common case never jitters.
const MIN_LINE_DIGITS: usize = 3;
/// Room right of the widest line when scrolled fully right.
const H_SCROLL_END_PAD: f32 = 8.0;

/// Gutter geometry sized for the widest line number in the diff (#985 m6: a fixed 32 px
/// column let 5-6 digit numbers run into each other).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Gutter {
    /// One line-number column, numbers right-aligned in it.
    num_w: f32,
}

impl Gutter {
    fn new(ui: &Ui, digits: usize) -> Self {
        let digit_w = ui.fonts(|f| f.glyph_width(&FontId::monospace(LINE_NUMBER_SIZE), '0'));
        let digits = digits.max(MIN_LINE_DIGITS) as f32;
        Self {
            num_w: (digits * digit_w + 8.0).max(32.0),
        }
    }

    /// Unified: old number, new number, then the 2 px bar and the sign.
    fn unified_w(self) -> f32 {
        self.num_w * 2.0 + 10.0
    }

    fn unified_sign_x(self) -> f32 {
        self.num_w * 2.0 + 8.0
    }

    /// Split: one number, then the bar and the sign.
    fn split_w(self) -> f32 {
        self.num_w + 12.0
    }

    fn split_sign_x(self) -> f32 {
        self.num_w + 8.0
    }
}

fn add_wash() -> Color32 {
    Color32::from_rgba_unmultiplied(0x3D, 0xDC, 0x97, 26)
}

fn add_intraline() -> Color32 {
    Color32::from_rgba_unmultiplied(0x3D, 0xDC, 0x97, 72)
}

fn del_wash() -> Color32 {
    Color32::from_rgba_unmultiplied(0xE8, 0x5D, 0x5D, 28)
}

fn del_intraline() -> Color32 {
    Color32::from_rgba_unmultiplied(0xE8, 0x5D, 0x5D, 78)
}

/// Request emitted when the user clicks a `... N unchanged lines ...` fold row.
#[derive(Debug, Clone)]
pub struct FoldExpandRequest {
    pub gap: GapSpec,
    pub expand_all: bool,
}

/// Events emitted by the diff viewport for the parent pane state to handle.
#[derive(Debug, Default)]
pub struct DiffViewOutput {
    pub toggle_reviewed: Option<String>,
    /// Make this hunk the active unit without scrolling to it (a right-click on its header).
    pub activate_unit: Option<String>,
    /// Open the constraint form with this draft (a line range's "Add constraint", #277).
    pub constraint_for: Option<String>,
    pub expand_fold: Option<FoldExpandRequest>,
    pub jump_to_unit: Option<String>,
    pub actions: Vec<ReviewAction>,
}

/// Cached unified/split layout state kept on `ReviewViewState` to maintain >= 60 fps on 5k+ lines.
#[derive(Debug, Default)]
pub struct DiffRenderCache {
    pub unified_rows: Vec<UnifiedRow>,
    pub unified_metrics: VirtualMetrics,
    pub split_rows: Vec<SplitRow>,
    pub split_metrics: VirtualMetrics,
    pub rows_key: String,
    pub split_h_scroll: f32,
    /// Sideways scroll of the unified view when lines do not wrap (#985 M2).
    pub unified_h_scroll: f32,
    pub last_viewport_frac: (f32, f32),
    pub code: CodeMetrics,
    /// Selected code lines (#277); dropped whenever the rows are rebuilt.
    pub line_sel: Option<LineSelection>,
    /// Width in points of the widest code line, laid out with the code font (not estimated
    /// from a character count), for the end of the sideways scroll.
    pub max_code_px: f32,
    max_code_px_key: String,
    /// Digits of the largest line number in the diff, for the gutter width.
    pub line_digits: usize,
    /// The wrap width the unified rows were measured at (lines are painted at it too).
    pub unified_wrap_w: f32,
    /// What is at the top of the diff on screen: the unit above it and how many code
    /// lines below that unit's anchor. Switching unified / split keeps it (#980 S03).
    pub view_anchor: Option<(String, f32)>,
    /// The layout drawn last frame (`Some(true)` split).
    pub last_split: Option<bool>,
    /// The layout and parent ui the diff was drawn with last frame.
    last_place: Option<(bool, egui::Id)>,
    /// Viewport of the code column on screen, for the e2e seam: its clip rect.
    pub code_clip: Option<Rect>,
}

impl DiffRenderCache {
    /// Changing the size drops cached metrics so the next frame re-measures every row.
    pub fn set_code_font_size(&mut self, size: f32) {
        let code = CodeMetrics::new(size);
        if code != self.code {
            self.code = code;
            self.rows_key.clear();
            self.unified_metrics.cache_key.clear();
        }
    }

    fn ensure_rows(
        &mut self,
        view: &ProjectionViewDto,
        expanded: &HashMap<FoldKey, ExpandedGapState>,
        expanded_rev: u64,
    ) {
        let key = format!(
            "{}:{}:{:?}:{expanded_rev}",
            view.revision, view.etag, view.scope
        );
        if self.rows_key != key {
            self.unified_rows = build_unified_rows(&view.files, expanded);
            self.split_rows = build_split_rows(&view.files, expanded);
            self.split_metrics =
                VirtualMetrics::build_split(&view.files, &self.split_rows, self.code, key.clone());
            self.unified_metrics.cache_key.clear();
            self.line_digits = self
                .unified_rows
                .iter()
                .filter_map(|r| match r {
                    UnifiedRow::CodeLine { line } => line.old_line.max(line.new_line),
                    _ => None,
                })
                .max()
                .map(|n| n.to_string().len())
                .unwrap_or(1);
            self.rows_key = key;
            self.line_sel = None;
        }
    }

    /// Unified metrics for `text_col_w`. Without wrapping every line is one row; with it each
    /// line is laid out at the wrap width and its real height kept (#985 M2).
    fn ensure_unified_metrics(
        &mut self,
        ui: &Ui,
        t: &Tokens,
        view: &ProjectionViewDto,
        text_col_w: f32,
        wrap: bool,
    ) {
        let key = format!("{}:{}", self.rows_key, if wrap { "wrap" } else { "nowrap" });
        // Wrapped rows are re-measured per 16 pt of width; unwrapped rows do not depend on it.
        let bucket = if wrap {
            (text_col_w / 16.0).floor() as i32
        } else {
            0
        };
        if self.unified_metrics.cache_key == key && self.unified_metrics.width_bucket == bucket {
            return;
        }
        let code = self.code;
        self.unified_metrics = if wrap {
            let wrap_w = (bucket as f32 * 16.0).max(40.0);
            self.unified_wrap_w = wrap_w;
            let font = FontId::monospace(code.font_size);
            let one_row = ui.fonts(|f| f.row_height(&font));
            let pad = (code.line_height() - one_row).max(0.0);
            let mut m = VirtualMetrics::build_unified_wrapped(
                &view.files,
                &self.unified_rows,
                wrap_w,
                key,
                |line| {
                    let job = build_code_layout_job(line, t, wrap_w, code.font_size);
                    let h = ui.fonts(|f| f.layout_job(job)).size().y;
                    (h + pad).max(code.line_height())
                },
            );
            m.width_bucket = bucket;
            m
        } else {
            self.unified_wrap_w = f32::INFINITY;
            let mut m = VirtualMetrics::build_unified(
                &view.files,
                &self.unified_rows,
                text_col_w,
                code,
                key,
            );
            m.width_bucket = bucket;
            m
        };
    }

    /// Lays out the widest lines once per diff to find where the sideways scroll ends. The
    /// candidates are every line at least half as many columns as the longest (a wide
    /// character takes at most two columns), at most 256 of them.
    fn ensure_max_code_px(&mut self, ui: &Ui) {
        let key = format!("{}:{}", self.rows_key, self.code.font_size);
        if self.max_code_px_key == key {
            return;
        }
        let mut lines: Vec<(usize, &str)> = self
            .unified_rows
            .iter()
            .filter_map(|r| match r {
                UnifiedRow::CodeLine { line } => Some((
                    crate::review::layout::display_chars(&line.text),
                    line.text.as_str(),
                )),
                _ => None,
            })
            .collect();
        let longest = lines.iter().map(|l| l.0).max().unwrap_or(0);
        lines.retain(|l| l.0 * 2 >= longest);
        lines.sort_by_key(|l| std::cmp::Reverse(l.0));
        lines.truncate(256);
        let font = FontId::monospace(self.code.font_size);
        let widest = ui.fonts(|f| {
            lines
                .iter()
                .map(|(_, text)| {
                    f.layout_no_wrap(expand_tabs(text), font.clone(), Color32::WHITE)
                        .size()
                        .x
                })
                .fold(0.0_f32, f32::max)
        });
        self.max_code_px = widest;
        self.max_code_px_key = key;
    }
}

/// Builds a `LayoutJob` for a single diff line, slicing UTF-8 byte-range intraline `spans`
/// safely and expanding tabs *within each slice* so byte offsets remain exact.
pub fn build_code_layout_job(
    line: &DiffLineDto,
    t: &Tokens,
    wrap_width: f32,
    font_size: f32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    if wrap_width.is_finite() && wrap_width > 0.0 {
        job.wrap.max_width = wrap_width;
    } else {
        job.wrap.max_width = f32::INFINITY;
    }

    let font = FontId::monospace(font_size);
    let fg = match line.kind {
        DiffLineKind::Ctx => t.ink.gamma_multiply(0.82),
        DiffLineKind::Add | DiffLineKind::Del => t.ink,
    };
    let span_bg = match line.kind {
        DiffLineKind::Add => add_intraline(),
        DiffLineKind::Del => del_intraline(),
        DiffLineKind::Ctx => Color32::TRANSPARENT,
    };

    let base_fmt = TextFormat {
        font_id: font.clone(),
        color: fg,
        background: Color32::TRANSPARENT,
        ..Default::default()
    };
    let hi_fmt = TextFormat {
        font_id: font,
        color: Color32::WHITE,
        background: span_bg,
        ..Default::default()
    };

    let text = line.text.as_str();
    if line.spans.is_empty() || span_bg == Color32::TRANSPARENT {
        job.append(&expand_tabs(text), 0.0, base_fmt);
        return job;
    }

    let mut cursor = 0usize;
    let len = text.len();
    for &[raw_s, raw_e] in &line.spans {
        let s = raw_s.min(len);
        let e = raw_e.min(len);
        if s < cursor || s >= e || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        if s > cursor {
            job.append(&expand_tabs(&text[cursor..s]), 0.0, base_fmt.clone());
        }
        job.append(&expand_tabs(&text[s..e]), 0.0, hi_fmt.clone());
        cursor = e;
    }
    if cursor < len {
        job.append(&expand_tabs(&text[cursor..]), 0.0, base_fmt);
    }
    job
}

fn expand_tabs(s: &str) -> String {
    if s.contains('\t') {
        s.replace('\t', "    ")
    } else {
        s.to_string()
    }
}

/// Renders either the virtualized Unified diff or Side-by-Side diff paired with the `6 px`
/// right-edge Change Ribbon.
#[allow(clippy::too_many_arguments)]
pub fn draw_source_diff(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    units: &[ChangeUnit],
    use_split: bool,
    active_unit_id: Option<&str>,
    reviewed_hunks: Checks<'_>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    expanded_rev: u64,
    pending_scroll_to: &mut Option<String>,
    cache: &mut DiffRenderCache,
    wrap: bool,
) -> DiffViewOutput {
    let mut out = DiffViewOutput::default();
    cache.ensure_rows(view, expanded, expanded_rev);
    cache.ensure_max_code_px(ui);
    // Switching unified / split, or moving the diff to another place (the dock expanded or
    // docked: a new scroll area), keeps the code at the top of the view (#980 S03: it jumped
    // back to the top of the diff).
    let place = (use_split, ui.id());
    let restore = if cache.last_split.is_some() && cache.last_place != Some(place) {
        cache.view_anchor.clone()
    } else {
        None
    };
    cache.last_split = Some(use_split);
    cache.last_place = Some(place);

    let total_w = ui.available_width().max(120.0);
    let diff_w = (total_w - CHANGE_RIBBON_WIDTH - 2.0).max(100.0);
    let avail_h = ui.available_height().max(80.0);

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.allocate_ui_with_layout(
            Vec2::new(diff_w, avail_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                if use_split {
                    draw_split_diff(
                        ui,
                        t,
                        view,
                        reviewed_hunks,
                        expanded,
                        pending_scroll_to,
                        restore,
                        cache,
                        &mut out,
                    );
                } else {
                    draw_unified_diff(
                        ui,
                        t,
                        view,
                        reviewed_hunks,
                        expanded,
                        pending_scroll_to,
                        restore,
                        cache,
                        wrap,
                        &mut out,
                    );
                }
            },
        );

        let metrics = if use_split {
            &cache.split_metrics
        } else {
            &cache.unified_metrics
        };
        let marks = build_ribbon_marks(units, metrics);
        if let Some(target) =
            draw_change_ribbon(ui, t, &marks, active_unit_id, cache.last_viewport_frac)
        {
            out.jump_to_unit = Some(target);
        }
    });

    out
}

/// The scroll offset that puts `anchor` (a unit and code lines below it) at the top, in
/// `metrics` whose code rows are `line_h` tall.
fn restored_offset(metrics: &VirtualMetrics, anchor: &(String, f32), line_h: f32) -> Option<f32> {
    let top = metrics.anchor_y.get(&anchor.0)?;
    Some(
        (top + anchor.1 * line_h)
            .min(metrics.total_height())
            .max(0.0),
    )
}

/// Shift+wheel or a horizontal trackpad delta over `resp` moves `h_scroll`.
fn take_sideways_scroll(ui: &Ui, resp: &egui::Response, h_scroll: &mut f32, max: f32) {
    if !resp.hovered() || max <= 1.0 {
        return;
    }
    let delta = ui.input(|i| {
        let dx = i.smooth_scroll_delta.x;
        let dy = if i.modifiers.shift {
            i.smooth_scroll_delta.y
        } else {
            0.0
        };
        dx + dy
    });
    if delta.abs() > 0.1 {
        *h_scroll = (*h_scroll - delta).clamp(0.0, max);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_unified_diff(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    reviewed_hunks: Checks<'_>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    pending_scroll_to: &mut Option<String>,
    restore: Option<(String, f32)>,
    cache: &mut DiffRenderCache,
    wrap: bool,
    out: &mut DiffViewOutput,
) {
    let content_w = ui.available_width().max(1.0);
    let gutter = Gutter::new(ui, cache.line_digits);
    // The code clip runs from `gutter + 6` to 4 pt short of the right edge.
    let code_col_w = (content_w - gutter.unified_w() - 10.0).max(1.0);
    cache.ensure_unified_metrics(ui, t, view, code_col_w, wrap);
    let wrap_w = cache.unified_wrap_w;

    let max_h_scroll = if wrap {
        0.0
    } else {
        (cache.max_code_px + H_SCROLL_END_PAD - code_col_w).max(0.0)
    };
    cache.unified_h_scroll = cache.unified_h_scroll.clamp(0.0, max_h_scroll);
    let show_hbar = max_h_scroll > 1.0;
    let scroll_h = (ui.available_height() - if show_hbar { 14.0 } else { 0.0 }).max(40.0);

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("review_diff_unified", view.revision, view.scope as u8))
        .max_height(scroll_h)
        .auto_shrink([false, false]);

    let line_h = cache.code.line_height();
    if let Some(target_id) = pending_scroll_to.take() {
        if let Some(&y) = cache.unified_metrics.anchor_y.get(&target_id) {
            scroll = scroll.vertical_scroll_offset(y);
        }
    } else if let Some(y) = restore
        .as_ref()
        .and_then(|a| restored_offset(&cache.unified_metrics, a, line_h))
    {
        scroll = scroll.vertical_scroll_offset(y);
    }

    let total_h = cache.unified_metrics.total_height().max(1.0);
    let metrics = &cache.unified_metrics;
    let rows = &cache.unified_rows;
    let code = cache.code;
    let mut h_scroll = cache.unified_h_scroll;
    let mut frac = (0.0_f32, 1.0_f32);
    let mut top_y = 0.0_f32;
    let mut code_clip = None;
    let mut sel = cache.line_sel.filter(|s| !s.split);
    let mut menu = None;

    let scroll_out = scroll.show_viewport(ui, |ui, viewport| {
        frac = (
            (viewport.min.y / total_h).clamp(0.0, 1.0),
            (viewport.max.y / total_h).clamp(0.0, 1.0),
        );
        top_y = viewport.min.y;
        let (canvas_rect, canvas_resp) =
            ui.allocate_exact_size(Vec2::new(content_w, total_h), Sense::click());
        let info = |i| line_select::unified_info(rows, i);
        if let Some(idx) = clicked_row(&canvas_resp, canvas_rect, metrics) {
            sel = apply_row_click(ui, &canvas_resp, sel, info, idx, false, true);
        }
        ui.painter().rect_filled(canvas_rect, 0.0, t.bg_elevated);
        take_sideways_scroll(ui, &canvas_resp, &mut h_scroll, max_h_scroll);
        code_clip = Some(Rect::from_min_max(
            Pos2::new(
                canvas_rect.left() + gutter.unified_w() + 6.0,
                canvas_rect.top() + viewport.min.y,
            ),
            Pos2::new(
                canvas_rect.right() - 4.0,
                canvas_rect.top() + viewport.max.y,
            ),
        ));

        let vis = metrics.visible_range(viewport.min.y, viewport.max.y, 2);
        for idx in vis {
            let y0 = canvas_rect.top() + metrics.row_top(idx);
            let h = metrics.row_height(idx);
            let row_rect =
                Rect::from_min_size(Pos2::new(canvas_rect.left(), y0), Vec2::new(content_w, h));
            match &rows[idx] {
                UnifiedRow::FileBanner { file_idx } => {
                    if let Some(file) = view.files.get(*file_idx) {
                        paint_file_banner(ui, t, row_rect, file);
                    }
                }
                UnifiedRow::HunkHeader { file_idx, hunk_idx } => {
                    if let Some((file, hunk)) = view
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.hunks.get(*hunk_idx).map(|h| (f, h)))
                    {
                        paint_hunk_header(ui, t, row_rect, file, hunk, reviewed_hunks, out);
                    }
                }
                UnifiedRow::FoldGap { gap, remaining } => {
                    let st = expanded.get(&gap.key);
                    paint_fold_gap(ui, t, row_rect, gap, *remaining, st, out);
                }
                UnifiedRow::CodeLine { line } => {
                    paint_unified_code_line(ui, t, row_rect, line, wrap_w, h_scroll, code, gutter);
                    if sel.is_some_and(|s| s.contains(idx)) {
                        paint_line_selected(ui, row_rect);
                    }
                }
            }
        }
        menu = line_menu(t, &canvas_resp, sel);
    });
    crate::shell::middle_autoscroll(ui, &scroll_out);
    cache.last_viewport_frac = frac;
    cache.code_clip = code_clip;
    cache.view_anchor = cache
        .unified_metrics
        .anchor_at(top_y)
        .map(|(id, dy)| (id.to_string(), dy / line_h));
    if let Some(s) = sel {
        let unified_rows = &cache.unified_rows;
        let info = move |i| line_select::unified_info(unified_rows, i);
        apply_line_menu(ui, view, s, info, menu, &scroll_out, out);
    }
    cache.line_sel = sel;

    if show_hbar {
        let visible = code_col_w / (cache.max_code_px + H_SCROLL_END_PAD).max(1.0);
        draw_sync_hbar(ui, t, content_w, max_h_scroll, visible, &mut h_scroll);
    }
    cache.unified_h_scroll = h_scroll;
}

/// The row under a primary or secondary click on the diff canvas.
fn clicked_row(
    resp: &egui::Response,
    canvas_rect: Rect,
    metrics: &VirtualMetrics,
) -> Option<usize> {
    if !(resp.clicked() || resp.secondary_clicked()) {
        return None;
    }
    let p = resp.interact_pointer_pos()?;
    metrics.row_at(p.y - canvas_rect.top())
}

/// A primary click (re)selects or, with Shift, extends; a right-click outside the selection
/// selects the clicked line so the menu acts on it.
fn apply_row_click<'a>(
    ui: &Ui,
    resp: &egui::Response,
    sel: Option<LineSelection>,
    info: impl Fn(usize) -> RowInfo<'a> + Copy,
    idx: usize,
    split: bool,
    new_side: bool,
) -> Option<LineSelection> {
    if resp.clicked() {
        let shift = ui.input(|i| i.modifiers.shift);
        line_select::click(sel, info, idx, shift, split, new_side)
    } else if sel.is_some_and(|s| s.contains(idx) && s.new_side == new_side && s.split == split) {
        sel
    } else {
        line_select::click(None, info, idx, false, split, new_side).or(sel)
    }
}

/// Selected-line wash over a code row (or one side of a split pair).
fn paint_line_selected(ui: &Ui, rect: Rect) {
    ui.painter()
        .rect_filled(rect, 0.0, crate::shell::ACCENT_FOCUS.gamma_multiply(0.16));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineMenuAction {
    Copy,
    AttachToChat,
    AddConstraint,
}

/// The selected lines' right-click menu.
fn line_menu(
    t: &Tokens,
    resp: &egui::Response,
    sel: Option<LineSelection>,
) -> Option<LineMenuAction> {
    use crate::shell::{themed_menu_item as item, MenuItem};
    let (lo, hi) = sel?.range();
    // `context_menu` re-registers a click sense over the whole canvas, which would sit on top
    // of the hunk headers drawn after it; attach the menu only when the canvas itself got the
    // right-click (a header keeps its own), or while the menu is already open.
    if !resp.secondary_clicked() && !resp.context_menu_opened() {
        return None;
    }
    let mut picked = None;
    let n = hi - lo + 1;
    crate::shell::themed_context_menu(resp, |ui| {
        let copy = if n == 1 { "Copy line" } else { "Copy lines" };
        if item(ui, t, MenuItem::new(copy).shortcut("Ctrl+C")) {
            picked = Some(LineMenuAction::Copy);
        }
        if item(ui, t, MenuItem::new("Attach to Chat")) {
            picked = Some(LineMenuAction::AttachToChat);
        }
        if item(ui, t, MenuItem::new("Add constraint for these lines")) {
            picked = Some(LineMenuAction::AddConstraint);
        }
    });
    picked
}

/// Runs a line menu pick, or Ctrl+C over the diff while lines are selected.
fn apply_line_menu<'a, R>(
    ui: &Ui,
    view: &ProjectionViewDto,
    sel: LineSelection,
    info: impl Fn(usize) -> RowInfo<'a> + Copy,
    menu: Option<LineMenuAction>,
    scroll_out: &egui::scroll_area::ScrollAreaOutput<R>,
    out: &mut DiffViewOutput,
) {
    let ctrl_c = ui.rect_contains_pointer(scroll_out.inner_rect)
        && !crate::shortcuts::text_input_focused(ui.ctx())
        && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
    let Some(action) = menu.or(ctrl_c.then_some(LineMenuAction::Copy)) else {
        return;
    };
    let lines = line_select::lines(sel, info);
    let Some(file) = line_select::file_of(info, sel.range().0).and_then(|f| view.files.get(f))
    else {
        return;
    };
    let Some(span) = line_select::span(&lines) else {
        return;
    };
    let (first, last) = (span.first, span.last);
    match action {
        LineMenuAction::Copy => ui.ctx().copy_text(line_select::copy_text(&lines)),
        LineMenuAction::AttachToChat => out.actions.push(ReviewAction::AttachLinesToChat {
            path: file.path.clone(),
            first,
            last,
            excerpt: if span.old_file {
                // The numbers name lines the current file no longer has.
                format!(
                    "(deleted lines; numbered as in the old file)\n{}",
                    line_select::excerpt(&lines)
                )
            } else {
                line_select::excerpt(&lines)
            },
        }),
        LineMenuAction::AddConstraint => {
            out.constraint_for = Some(format!("{}: ", span.location(&file.path)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_split_diff(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    reviewed_hunks: Checks<'_>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    pending_scroll_to: &mut Option<String>,
    restore: Option<(String, f32)>,
    cache: &mut DiffRenderCache,
    out: &mut DiffViewOutput,
) {
    // The canvas is never wider than the island (#985 m6: a forced Split in a narrow dock
    // drew 240 pt and clipped its right column).
    let content_w = ui.available_width().max(1.0);
    let side_w = ((content_w - 1.0) * 0.5).floor().max(1.0);
    let gutter = Gutter::new(ui, cache.line_digits);
    // The code clip runs from `split_w + 4` to 2 pt short of the side's right edge.
    let code_col_w = (side_w - gutter.split_w() - 6.0).max(1.0);
    // Scrolled fully right, the widest line ends just inside its column (#980 S03: the end
    // was estimated from a character count and overshot by about a column).
    let max_code_w = cache.max_code_px + H_SCROLL_END_PAD;
    let max_h_scroll = (max_code_w - code_col_w).max(0.0);
    cache.split_h_scroll = cache.split_h_scroll.clamp(0.0, max_h_scroll);

    // Reserve 10 px at bottom when horizontal overflow exists for a synchronized scrollbar.
    let show_hbar = max_h_scroll > 1.0;
    let scroll_h = (ui.available_height() - if show_hbar { 14.0 } else { 0.0 }).max(40.0);

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("review_diff_split", view.revision, view.scope as u8))
        .max_height(scroll_h)
        .auto_shrink([false, false]);

    let split_h = cache.code.split_line_height();
    if let Some(target_id) = pending_scroll_to.take() {
        if let Some(&y) = cache.split_metrics.anchor_y.get(&target_id) {
            scroll = scroll.vertical_scroll_offset(y);
        }
    } else if let Some(y) = restore
        .as_ref()
        .and_then(|a| restored_offset(&cache.split_metrics, a, split_h))
    {
        scroll = scroll.vertical_scroll_offset(y);
    }

    let total_h = cache.split_metrics.total_height().max(1.0);
    let metrics = &cache.split_metrics;
    let rows = &cache.split_rows;
    let code = cache.code;
    let mut h_scroll = cache.split_h_scroll;
    let mut frac = (0.0_f32, 1.0_f32);
    let mut top_y = 0.0_f32;
    let mut code_clip = None;
    let mut sel = cache.line_sel.filter(|s| s.split);
    let mut menu = None;

    let scroll_out = scroll.show_viewport(ui, |ui, viewport| {
        frac = (
            (viewport.min.y / total_h).clamp(0.0, 1.0),
            (viewport.max.y / total_h).clamp(0.0, 1.0),
        );
        top_y = viewport.min.y;
        let (canvas_rect, resp) =
            ui.allocate_exact_size(Vec2::new(content_w, total_h), Sense::click());
        if let Some(idx) = clicked_row(&resp, canvas_rect, metrics) {
            // The column under the click picks the side.
            let new_side = resp
                .interact_pointer_pos()
                .is_some_and(|p| p.x > canvas_rect.left() + side_w);
            let info = move |i| line_select::split_info(rows, i, new_side);
            sel = apply_row_click(ui, &resp, sel, info, idx, true, new_side);
        }
        ui.painter().rect_filled(canvas_rect, 0.0, t.bg_elevated);

        // Synchronized horizontal scroll via trackpad horizontal delta or Shift+wheel.
        take_sideways_scroll(ui, &resp, &mut h_scroll, max_h_scroll);
        // The new (right) side's code column, for the e2e seam.
        code_clip = Some(Rect::from_min_max(
            Pos2::new(
                canvas_rect.left() + side_w + 1.0 + gutter.split_w() + 4.0,
                canvas_rect.top() + viewport.min.y,
            ),
            Pos2::new(
                canvas_rect.left() + side_w * 2.0 + 1.0 - 2.0,
                canvas_rect.top() + viewport.max.y,
            ),
        ));

        // Center 1 px divider between old and new columns.
        let mid_x = canvas_rect.left() + side_w + 0.5;
        ui.painter().line_segment(
            [
                Pos2::new(mid_x, canvas_rect.top() + viewport.min.y),
                Pos2::new(mid_x, canvas_rect.top() + viewport.max.y),
            ],
            Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
        );

        let vis = metrics.visible_range(viewport.min.y, viewport.max.y, 2);
        for idx in vis {
            let y0 = canvas_rect.top() + metrics.row_top(idx);
            let h = metrics.row_height(idx);
            let row_rect =
                Rect::from_min_size(Pos2::new(canvas_rect.left(), y0), Vec2::new(content_w, h));
            match &rows[idx] {
                SplitRow::FileBanner { file_idx } => {
                    if let Some(file) = view.files.get(*file_idx) {
                        paint_file_banner(ui, t, row_rect, file);
                    }
                }
                SplitRow::HunkHeader { file_idx, hunk_idx } => {
                    if let Some((file, hunk)) = view
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.hunks.get(*hunk_idx).map(|h| (f, h)))
                    {
                        paint_hunk_header(ui, t, row_rect, file, hunk, reviewed_hunks, out);
                    }
                }
                SplitRow::FoldGap { gap, remaining } => {
                    let st = expanded.get(&gap.key);
                    paint_fold_gap(ui, t, row_rect, gap, *remaining, st, out);
                }
                SplitRow::Pair { left, right } => {
                    let left_rect = Rect::from_min_size(row_rect.min, Vec2::new(side_w, split_h));
                    let right_rect = Rect::from_min_size(
                        Pos2::new(row_rect.left() + side_w + 1.0, row_rect.top()),
                        Vec2::new(side_w, split_h),
                    );
                    paint_split_cell(
                        ui,
                        t,
                        left_rect,
                        left.as_ref(),
                        true,
                        h_scroll,
                        code,
                        gutter,
                    );
                    paint_split_cell(
                        ui,
                        t,
                        right_rect,
                        right.as_ref(),
                        false,
                        h_scroll,
                        code,
                        gutter,
                    );
                    if let Some(s) = sel.filter(|s| s.contains(idx)) {
                        let (side, line) = if s.new_side {
                            (right_rect, right)
                        } else {
                            (left_rect, left)
                        };
                        if line.is_some() {
                            paint_line_selected(ui, side);
                        }
                    }
                }
            }
        }
        menu = line_menu(t, &resp, sel);
    });
    crate::shell::middle_autoscroll(ui, &scroll_out);
    cache.code_clip = code_clip;
    cache.view_anchor = cache
        .split_metrics
        .anchor_at(top_y)
        .map(|(id, dy)| (id.to_string(), dy / split_h));
    if let Some(s) = sel {
        let split_rows = &cache.split_rows;
        let info = move |i| line_select::split_info(split_rows, i, s.new_side);
        apply_line_menu(ui, view, s, info, menu, &scroll_out, out);
    }
    cache.line_sel = sel;

    if show_hbar {
        draw_sync_hbar(
            ui,
            t,
            content_w,
            max_h_scroll,
            code_col_w / max_code_w,
            &mut h_scroll,
        );
    }

    cache.split_h_scroll = h_scroll;
    cache.last_viewport_frac = frac;
}

fn draw_sync_hbar(
    ui: &mut Ui,
    t: &Tokens,
    width: f32,
    max_scroll: f32,
    visible_ratio: f32,
    scroll: &mut f32,
) {
    let sb = t.scrollbar;
    let track_h = (sb.bar_width + 4.0).max(10.0);
    let (track, resp) = ui.allocate_exact_size(Vec2::new(width, track_h), Sense::click_and_drag());
    let painter = ui.painter();
    painter.rect_filled(track, 0.0, sb.track);
    let thumb_w = (track.width() * visible_ratio.clamp(0.12, 0.9)).max(sb.handle_min_length);
    let usable = (track.width() - thumb_w).max(1.0);
    let frac = (*scroll / max_scroll.max(1.0)).clamp(0.0, 1.0);
    let pad_y = (track_h - sb.bar_width) * 0.5;
    let thumb = Rect::from_min_size(
        Pos2::new(track.left() + frac * usable, track.top() + pad_y),
        Vec2::new(thumb_w, sb.bar_width),
    );
    let color = if resp.dragged() {
        sb.handle_active
    } else if resp.hovered() {
        sb.handle_hover
    } else {
        sb.handle_idle
    };
    painter.rect_filled(thumb, sb.bar_width * 0.5, color);
    if resp.dragged() {
        let delta_frac = resp.drag_delta().x / usable;
        *scroll = (*scroll + delta_frac * max_scroll).clamp(0.0, max_scroll);
    } else if resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let target = ((pos.x - track.left() - thumb_w * 0.5) / usable).clamp(0.0, 1.0);
            *scroll = target * max_scroll;
        }
    }
}

fn paint_file_banner(ui: &mut Ui, t: &Tokens, rect: Rect, file: &DiffFileDto) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, t.bg_panel);
    painter.line_segment(
        [rect.left_top(), rect.right_top()],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );

    let dot_center = Pos2::new(rect.left() + 12.0, rect.center().y);
    match file.change_kind {
        FileChangeKind::Added => {
            painter.circle_filled(dot_center, 3.2, t.ok);
        }
        FileChangeKind::Deleted => {
            painter.circle_filled(dot_center, 3.2, t.danger);
        }
        FileChangeKind::Modified | FileChangeKind::Renamed => {
            painter.circle_stroke(dot_center, 3.2, Stroke::new(1.2_f32, t.muted));
        }
    }

    // A file not shown line by line names its size and SHA-256, so a swap shows (#782).
    let held = match (file.size, file.sha256.as_deref()) {
        (Some(size), Some(sha)) => format!("  ·  {size} bytes  ·  sha256 {sha}"),
        _ => String::new(),
    };
    let badge = if file.is_binary {
        format!("Binary file - diff omitted{held}")
    } else if file.too_large {
        format!(
            "Large diff omitted (+{} -{}){held}",
            file.additions, file.deletions
        )
    } else {
        format!("+{} -{}", file.additions, file.deletions)
    };
    // The mode is part of what an approval signs (#782): a symlink shows its target.
    let badge = match file.mode.as_deref() {
        Some("120000") => format!("symlink (mode 120000)  ·  {badge}"),
        Some(mode) => format!("mode {mode}  ·  {badge}"),
        None => badge,
    };
    let text = format!("{}  ·  {badge}", file.path);
    let clipped = painter.with_clip_rect(rect.shrink2(Vec2::new(22.0, 0.0)));
    clipped.text(
        Pos2::new(rect.left() + 22.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::monospace(11.0),
        t.muted,
    );
}

fn paint_hunk_header(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    file: &DiffFileDto,
    hunk: &DiffHunkDto,
    reviewed_hunks: Checks<'_>,
    out: &mut DiffViewOutput,
) {
    // The whole header carries the hunk menu; the checkbox and IR pill sit on top of it.
    let hdr_resp = ui.interact(rect, ui.id().with(("hunk_hdr", &hunk.id)), Sense::click());
    let is_reviewed = reviewed_hunks.contains(&hunk.id);
    hunk_header_menu(
        t,
        &hdr_resp,
        file,
        hunk,
        is_reviewed,
        reviewed_hunks.enabled,
        out,
    );
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, t.purple.gamma_multiply(0.10));
    painter.line_segment(
        [rect.left_top(), rect.right_top()],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.35)),
    );

    // Reviewed toggle checkbox on left.
    let chk_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 6.0, rect.center().y - 8.0),
        Vec2::new(16.0, 16.0),
    );
    let enabled = reviewed_hunks.enabled;
    let mut chk_resp = ui.interact(
        chk_rect,
        ui.id().with(("hunk_hdr_chk", &hunk.id)),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if !enabled {
        chk_resp = chk_resp.on_hover_text(crate::review::selection::FROZEN_TIP);
    }
    chk_resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            enabled,
            is_reviewed,
            format!("Check hunk {}", hunk.header),
        )
    });
    paint_reviewed_check(
        painter,
        chk_rect,
        is_reviewed,
        enabled && chk_resp.hovered(),
        enabled,
    );
    if enabled && chk_resp.clicked() {
        out.toggle_reviewed = Some(hunk.id.clone());
    }
    if enabled && chk_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    // Optional `IR` jump pill on far right.
    let mut right_limit = rect.right() - 8.0;
    if let Some(first_ir) = hunk.ir_node_ids.first() {
        let pill_rect = Rect::from_min_size(
            Pos2::new(rect.right() - 38.0, rect.center().y - 9.0),
            Vec2::new(30.0, 18.0),
        );
        let pill_resp = ui.interact(
            pill_rect,
            ui.id().with(("hunk_ir_pill", &hunk.id)),
            Sense::click(),
        );
        let hovered = pill_resp.hovered();
        let fill = if hovered {
            CONTROL_HOVER_BG
        } else {
            CONTROL_BG
        };
        painter.rect_filled(pill_rect, CornerRadius::same(CONTROL_RADIUS), fill);
        paint_control_border(ui, pill_rect, hovered, pill_resp.has_focus());
        painter.text(
            pill_rect.center(),
            Align2::CENTER_CENTER,
            "IR",
            FontId::monospace(10.0),
            if hovered { t.ink } else { VIOLET_TEXT },
        );
        if pill_resp.clicked() {
            out.actions
                .push(ReviewAction::JumpToIrNode(first_ir.clone()));
        }
        if pill_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        pill_resp.on_hover_text(format!("Linked IR node: {first_ir}"));
        right_limit = pill_rect.left() - 8.0;
    }

    let text_left = chk_rect.right() + 8.0;
    let text_clip = Rect::from_min_max(
        Pos2::new(text_left, rect.top()),
        Pos2::new(right_limit.max(text_left + 10.0), rect.bottom()),
    );
    let clipped = painter.with_clip_rect(text_clip);
    let sym = hunk.symbol.as_deref().unwrap_or(&file.path);
    let sym_g = clipped.layout_no_wrap(sym.to_string(), FontId::proportional(11.5), t.ink);
    let sym_w = sym_g.size().x;
    clipped.galley(
        Pos2::new(text_left, rect.center().y - sym_g.size().y * 0.5),
        sym_g,
        t.ink,
    );

    let meta = format!("  {}  {}", file.path, hunk.header);
    let meta_g = clipped.layout_no_wrap(meta, FontId::monospace(10.5), t.muted);
    clipped.galley(
        Pos2::new(
            text_left + sym_w + 4.0,
            rect.center().y - meta_g.size().y * 0.5,
        ),
        meta_g,
        t.muted,
    );
}

/// Right-click menu on a hunk header (#278): Select change, Copy hunk, Ask Agent, Reveal IR.
fn hunk_header_menu(
    t: &Tokens,
    resp: &egui::Response,
    file: &DiffFileDto,
    hunk: &DiffHunkDto,
    is_reviewed: bool,
    checks_enabled: bool,
    out: &mut DiffViewOutput,
) {
    use crate::shell::{themed_menu_item as item, MenuItem};
    crate::shell::themed_context_menu(resp, |ui| {
        let mark = if is_reviewed {
            "Deselect change"
        } else {
            "Select change"
        };
        if item(
            ui,
            t,
            MenuItem::new(mark).shortcut("X").enabled(checks_enabled),
        ) {
            out.toggle_reviewed = Some(hunk.id.clone());
        }
        if item(ui, t, MenuItem::new("Copy hunk")) {
            ui.ctx().copy_text(hunk_patch_text(file, hunk));
        }
        if item(ui, t, MenuItem::new("Ask Agent about this hunk")) {
            out.actions
                .push(ReviewAction::AskAgent(hunk_ask_prompt(file, hunk)));
        }
        let first_ir = hunk.ir_node_ids.first();
        if item(
            ui,
            t,
            MenuItem::new("Reveal IR node").enabled(first_ir.is_some()),
        ) {
            if let Some(id) = first_ir {
                out.actions.push(ReviewAction::JumpToIrNode(id.clone()));
            }
        }
    });
    // Right-click also makes this the active hunk, so `X` and J / K continue from it.
    if resp.secondary_clicked() {
        out.activate_unit = Some(hunk.id.clone());
    }
}

/// The hunk as a unified-diff patch (`---` / `+++` file lines, the `@@` header, and every
/// line with its ` ` / `+` / `-` prefix).
pub fn hunk_patch_text(file: &DiffFileDto, hunk: &DiffHunkDto) -> String {
    // An added file has no old side and a deleted one no new side: `/dev/null`, as git
    // writes it, so the copied patch applies.
    let old = match file.change_kind {
        FileChangeKind::Added => "/dev/null".to_string(),
        _ => format!("a/{}", file.old_path.as_deref().unwrap_or(&file.path)),
    };
    let new = match file.change_kind {
        FileChangeKind::Deleted => "/dev/null".to_string(),
        _ => format!("b/{}", file.path),
    };
    let mut s = format!("--- {old}\n+++ {new}\n{}\n", hunk.header);
    for l in &hunk.lines {
        s.push(match l.kind {
            DiffLineKind::Ctx => ' ',
            DiffLineKind::Add => '+',
            DiffLineKind::Del => '-',
        });
        s.push_str(&l.text);
        s.push('\n');
    }
    s
}

/// Lines of a hunk put into an Ask Agent prompt; longer hunks are cut with a note.
const ASK_HUNK_LINES: usize = 80;

/// The Ask Agent prompt for a hunk: where it is, then the patch (capped).
pub fn hunk_ask_prompt(file: &DiffFileDto, hunk: &DiffHunkDto) -> String {
    let mut at = match hunk.symbol.as_deref() {
        Some(sym) => format!("`{sym}` in `{}`", file.path),
        None => format!("`{}`", file.path),
    };
    if let Some(old) = file.old_path.as_deref().filter(|o| *o != file.path) {
        at.push_str(&format!(" (renamed from `{old}`)"));
    }
    let patch = hunk_patch_text(file, hunk);
    let mut lines: Vec<&str> = patch.lines().collect();
    let body_cap = ASK_HUNK_LINES + 3;
    let cut = lines.len().saturating_sub(body_cap);
    lines.truncate(body_cap);
    let body = lines.join("\n");
    let fence = fence_for(&body);
    let mut s = format!("[Review] About this hunk of {at}:\n{fence}diff\n{body}\n");
    if cut > 0 {
        s.push_str(&format!("... {cut} more line(s)\n"));
    }
    s.push_str(&fence);
    s.push('\n');
    s
}

/// A backtick fence longer than any backtick run in `body`, so a code line holding a fence
/// never closes the block early.
fn fence_for(body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

fn paint_fold_gap(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    gap: &GapSpec,
    remaining: u32,
    state: Option<&ExpandedGapState>,
    out: &mut DiffViewOutput,
) {
    let id = ui.id().with(("fold_gap", &gap.key.path, gap.key.gap_idx));
    let resp = ui.interact(rect, id, Sense::click());
    let painter = ui.painter();

    let bg = if resp.hovered() {
        t.bg_panel.gamma_multiply(1.25)
    } else {
        t.bg_panel
    };
    painter.rect_filled(rect, 0.0, bg);
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.30)),
    );

    let label = if state.is_some_and(|s| s.loading) {
        format!("... loading {remaining} unchanged lines ...")
    } else if let Some(err) = state.and_then(|s| s.error.as_deref()) {
        format!("... {remaining} unchanged lines ({err} - click to retry) ...")
    } else {
        format!("... {remaining} unchanged lines ...  (click +20 · Shift+click all)")
    };

    let color = if resp.hovered() { t.ink } else { t.muted };
    painter
        .with_clip_rect(rect.shrink2(Vec2::new(8.0, 0.0)))
        .text(
            Pos2::new(rect.left() + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::monospace(10.5),
            color,
        );

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if resp.clicked() && !state.is_some_and(|s| s.loading) {
        let expand_all = ui.input(|i| i.modifiers.shift);
        out.expand_fold = Some(FoldExpandRequest {
            gap: gap.clone(),
            expand_all,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_unified_code_line(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    line: &DiffLineDto,
    wrap_w: f32,
    h_scroll: f32,
    code: CodeMetrics,
    gutter: Gutter,
) {
    let painter = ui.painter();
    match line.kind {
        DiffLineKind::Add => {
            painter.rect_filled(rect, 0.0, add_wash());
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
                0.0,
                t.ok,
            );
        }
        DiffLineKind::Del => {
            painter.rect_filled(rect, 0.0, del_wash());
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
                0.0,
                t.danger,
            );
        }
        DiffLineKind::Ctx => {}
    }

    let line_font = FontId::monospace(LINE_NUMBER_SIZE);
    let num_y = rect.top() + code.line_height() * 0.5;
    if let Some(old_n) = line.old_line {
        painter.text(
            Pos2::new(rect.left() + gutter.num_w, num_y),
            Align2::RIGHT_CENTER,
            old_n.to_string(),
            line_font.clone(),
            t.muted.gamma_multiply(0.75),
        );
    }
    if let Some(new_n) = line.new_line {
        painter.text(
            Pos2::new(rect.left() + gutter.num_w * 2.0, num_y),
            Align2::RIGHT_CENTER,
            new_n.to_string(),
            line_font,
            t.muted.gamma_multiply(0.75),
        );
    }

    let (sign, sign_color) = match line.kind {
        DiffLineKind::Add => ("+", t.ok),
        DiffLineKind::Del => ("-", t.danger),
        DiffLineKind::Ctx => (" ", t.muted),
    };
    let sign_x = rect.left() + gutter.unified_sign_x();
    painter.text(
        Pos2::new(sign_x, num_y),
        Align2::CENTER_CENTER,
        sign,
        FontId::monospace(code.font_size),
        sign_color,
    );

    let job = build_code_layout_job(line, t, wrap_w, code.font_size);
    let galley = ui.fonts(|f| f.layout_job(job));
    let code_clip = Rect::from_min_max(
        Pos2::new(rect.left() + gutter.unified_w() + 6.0, rect.top()),
        Pos2::new(rect.right() - 4.0, rect.bottom()),
    );
    let origin = Pos2::new(code_clip.left() - h_scroll, rect.top() + 2.0);
    // A wrapped line marks each continuation row with a return hook in the sign column, so
    // it never reads as a new line (#985 M2).
    let hook = t.muted.gamma_multiply(0.6);
    for row in galley.rows.iter().skip(1) {
        let y = origin.y + row.rect.center().y;
        let x = sign_x - 3.0;
        let stroke = Stroke::new(1.0_f32, hook);
        painter.line_segment([Pos2::new(x, y - 4.0), Pos2::new(x, y)], stroke);
        painter.line_segment([Pos2::new(x, y), Pos2::new(x + 5.0, y)], stroke);
        painter.line_segment([Pos2::new(x + 5.0, y), Pos2::new(x + 3.0, y - 2.0)], stroke);
        painter.line_segment([Pos2::new(x + 5.0, y), Pos2::new(x + 3.0, y + 2.0)], stroke);
    }
    painter
        .with_clip_rect(code_clip)
        .galley(origin, galley, t.ink);
}

#[allow(clippy::too_many_arguments)]
fn paint_split_cell(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    line: Option<&DiffLineDto>,
    is_left: bool,
    h_scroll: f32,
    code: CodeMetrics,
    gutter: Gutter,
) {
    let painter = ui.painter();
    let Some(line) = line else {
        // Aligned hatched bg_elevated filler row.
        painter.rect_filled(rect, 0.0, t.bg_deep.gamma_multiply(0.75));
        let clipped = painter.with_clip_rect(rect);
        let stroke = Stroke::new(1.0_f32, t.border.gamma_multiply(0.28));
        let step = 10.0_f32;
        let mut x = rect.left() - rect.height();
        while x < rect.right() {
            clipped.line_segment(
                [
                    Pos2::new(x, rect.bottom()),
                    Pos2::new(x + rect.height(), rect.top()),
                ],
                stroke,
            );
            x += step;
        }
        return;
    };

    match line.kind {
        DiffLineKind::Add => {
            painter.rect_filled(rect, 0.0, add_wash());
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
                0.0,
                t.ok,
            );
        }
        DiffLineKind::Del => {
            painter.rect_filled(rect, 0.0, del_wash());
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
                0.0,
                t.danger,
            );
        }
        DiffLineKind::Ctx => {}
    }

    let line_num = if is_left {
        line.old_line
    } else {
        line.new_line
    };
    if let Some(n) = line_num {
        painter.text(
            Pos2::new(rect.left() + gutter.num_w, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            FontId::monospace(LINE_NUMBER_SIZE),
            t.muted.gamma_multiply(0.75),
        );
    }

    let (sign, sign_color) = match line.kind {
        DiffLineKind::Add => ("+", t.ok),
        DiffLineKind::Del => ("-", t.danger),
        DiffLineKind::Ctx => (" ", t.muted),
    };
    painter.text(
        Pos2::new(rect.left() + gutter.split_sign_x(), rect.center().y),
        Align2::CENTER_CENTER,
        sign,
        FontId::monospace(code.font_size),
        sign_color,
    );

    let code_clip = Rect::from_min_max(
        Pos2::new(rect.left() + gutter.split_w() + 4.0, rect.top()),
        Pos2::new(rect.right() - 2.0, rect.bottom()),
    );
    let job = build_code_layout_job(line, t, f32::INFINITY, code.font_size);
    let galley = ui.fonts(|f| f.layout_job(job));
    painter.with_clip_rect(code_clip).galley(
        Pos2::new(code_clip.left() - h_scroll, rect.top() + 2.5),
        galley,
        t.ink,
    );
}

/// Renders the `IR` tab (`ir_diff_summary` counts + raw `DIFF.ir.patch` behind a disclosure).
pub fn draw_ir_diff_tab(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    raw_open: &mut bool,
) {
    let summary = &view.ir_diff_summary;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("IR DIFF SUMMARY")
                .strong()
                .size(11.0)
                .color(t.muted),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!("+{} added", summary.added_nodes))
                .monospace()
                .size(11.5)
                .color(t.ok),
        );
        ui.label(
            RichText::new(format!("~{} changed", summary.changed_nodes))
                .monospace()
                .size(11.5)
                .color(t.purple),
        );
        ui.label(
            RichText::new(format!("-{} removed", summary.removed_nodes))
                .monospace()
                .size(11.5)
                .color(t.danger),
        );
    });
    ui.add_space(8.0);
    ui.label(
        RichText::new(format!(
            "IR version v{} · {} linked evidence node(s)",
            view.ir_version,
            view.provenance.ir_node_ids.len()
        ))
        .size(12.0)
        .color(t.muted),
    );
    ui.add_space(10.0);

    let href = if summary.raw_patch_href.is_empty() {
        "/review/DIFF.ir.patch"
    } else {
        summary.raw_patch_href.as_str()
    };
    if crate::icons::disclosure_button(
        ui,
        *raw_open,
        RichText::new(format!("Raw DIFF.ir.patch ({href})"))
            .monospace()
            .size(11.5)
            .color(t.ink),
        t.muted,
        t.ink,
    )
    .clicked()
    {
        *raw_open = !*raw_open;
    }

    if !*raw_open {
        return;
    }
    // Fetched for the revision on screen; another revision fetches it again (#985 m4: the
    // first one fetched was shown forever).
    let key = raw_patch_key(view, href);
    let (raw, loading, err, fetched_for) = feed_slot
        .lock()
        .map(|g| {
            (
                g.ir_raw_patch.clone(),
                g.ir_raw_patch_loading,
                g.ir_raw_patch_error.clone(),
                g.ir_raw_patch_for.clone(),
            )
        })
        .unwrap_or((None, false, None, String::new()));
    if fetched_for != key && !loading {
        crate::review::feed::fetch_raw_ir_patch_async(
            href.to_string(),
            key.clone(),
            Arc::clone(feed_slot),
        );
    }
    let current = fetched_for == key;

    ui.add_space(4.0);
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            let note = |ui: &mut Ui, text: &str| {
                ui.label(RichText::new(text).monospace().size(11.5).color(t.muted));
            };
            match (raw.filter(|_| current), err.filter(|_| current)) {
                _ if loading || !current => note(ui, "Loading raw IR patch..."),
                (Some(text), _) => draw_raw_patch_lines(ui, t, &text),
                (None, Some(e)) => note(ui, &e),
                (None, None) => note(ui, "No raw DIFF.ir.patch available yet."),
            }
        });
}

/// What a raw IR patch is fetched for: the diff on screen and the patch's address.
pub fn raw_patch_key(view: &ProjectionViewDto, href: &str) -> String {
    format!("{}:{}:{href}", view.revision, view.etag)
}

/// The raw patch one row per line, only the rows in view laid out (#985 m4: it was one
/// label holding the whole patch).
fn draw_raw_patch_lines(ui: &mut Ui, t: &Tokens, text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    let font = FontId::monospace(11.5);
    let row_h = ui.fonts(|f| f.row_height(&font));
    egui::ScrollArea::both()
        .id_salt("review_raw_ir_patch")
        .auto_shrink([false, false])
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for line in &lines[range] {
                ui.add(
                    egui::Label::new(RichText::new(*line).font(font.clone()).color(t.ink)).extend(),
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A view whose one hunk holds `n` lines, every third far wider than any dock, with line
    /// numbers from `first`.
    fn wide_view(n: u32, first: u32) -> ProjectionViewDto {
        let lines = (0..n)
            .map(|i| DiffLineDto {
                kind: DiffLineKind::Ctx,
                old_line: Some(first + i),
                new_line: Some(first + i),
                text: if i.is_multiple_of(3) {
                    format!("    call_{i}(ctx, {});", "argument_value, ".repeat(12))
                } else {
                    format!("    short_{i}();")
                },
                spans: vec![],
            })
            .collect();
        ProjectionViewDto {
            revision: 2,
            etag: "2:w".into(),
            files: vec![DiffFileDto {
                path: "src/wide.c".into(),
                change_kind: FileChangeKind::Modified,
                hunks: vec![DiffHunkDto {
                    id: "0123456789ab".into(),
                    header: "@@".into(),
                    lines,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Draws the unified diff of `view` in a `width` x 600 pane (a few frames), returning the
    /// cache and the painted shapes.
    fn draw_unified_at(
        view: &ProjectionViewDto,
        width: f32,
        wrap: bool,
        split: bool,
    ) -> (DiffRenderCache, Vec<egui::epaint::ClippedShape>) {
        let t = Tokens::default();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &t);
        let units = crate::review::layout::build_change_units(&view.files);
        let mut cache = DiffRenderCache::default();
        let mut shapes = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut pending = None;
                        let _ = draw_source_diff(
                            ui,
                            &t,
                            view,
                            &units,
                            split,
                            None,
                            Checks::new(&HashSet::new(), true),
                            &HashMap::new(),
                            0,
                            &mut pending,
                            &mut cache,
                            wrap,
                        );
                    });
                },
            );
            shapes = out.shapes;
        }
        (cache, shapes)
    }

    /// #985 M2: wrapped rows are as tall as their laid-out text (never a 19 px-per-row
    /// guess), and each continuation row is marked; unwrapped, every line is one row and the
    /// widest one ends just inside the code column when scrolled fully right.
    #[test]
    fn unified_rows_match_their_laid_out_text() {
        let t = Tokens::default();
        let view = wide_view(30, 1);
        let (cache, _) = draw_unified_at(&view, 390.0, true, false);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &t);
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let code = cache.code;
        let wrap_w = cache.unified_wrap_w;
        assert!(wrap_w.is_finite() && wrap_w > 40.0, "{wrap_w}");
        let mut wrapped_rows = 0;
        for (idx, row) in cache.unified_rows.iter().enumerate() {
            let UnifiedRow::CodeLine { line } = row else {
                continue;
            };
            let galley = ctx
                .fonts(|f| f.layout_job(build_code_layout_job(line, &t, wrap_w, code.font_size)));
            let h = cache.unified_metrics.row_height(idx);
            assert!(
                h + 0.01 >= galley.size().y,
                "row {idx}: {h} < laid-out {}",
                galley.size().y
            );
            if galley.rows.len() > 1 {
                wrapped_rows += 1;
                // Never the old estimate of a full 19 px line per wrapped row.
                assert!(
                    h < galley.rows.len() as f32 * code.line_height(),
                    "row {idx}: {h} for {} rows",
                    galley.rows.len()
                );
            }
        }
        assert!(wrapped_rows >= 5, "the long lines wrap at 390 pt");

        let (nowrap, shapes) = draw_unified_at(&view, 390.0, false, false);
        assert!(nowrap
            .unified_metrics
            .row_heights
            .iter()
            .all(|h| *h <= HUNK_ROW_MAX));
        // Fully right: the widest line ends inside the code column, not a column past it.
        let clip = nowrap.code_clip.expect("code clip");
        let longest = ctx.fonts(|f| {
            view.files[0].hunks[0]
                .lines
                .iter()
                .map(|l| {
                    f.layout_no_wrap(
                        expand_tabs(&l.text),
                        FontId::monospace(code.font_size),
                        Color32::WHITE,
                    )
                    .size()
                    .x
                })
                .fold(0.0_f32, f32::max)
        });
        assert!((nowrap.max_code_px - longest).abs() < 0.5);
        let max_scroll = nowrap.max_code_px + H_SCROLL_END_PAD - clip.width();
        assert!(max_scroll > 100.0, "{max_scroll}");
        let end_at_full_scroll = clip.left() - max_scroll + longest;
        assert!(
            end_at_full_scroll <= clip.right()
                && end_at_full_scroll >= clip.right() - H_SCROLL_END_PAD - 1.0,
            "line end {end_at_full_scroll} vs column {clip:?}"
        );
        assert!(!shapes.is_empty());
    }

    /// Unwrapped unified rows are one code line, or a header / fold row, tall.
    const HUNK_ROW_MAX: f32 = 28.0;

    /// #985 m6: six-digit line numbers widen the gutter instead of running into each other,
    /// and a forced Split in a narrow island stays inside it.
    #[test]
    fn wide_line_numbers_widen_the_gutter_and_split_fits_a_narrow_island() {
        fn texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
            let mut out = Vec::new();
            for c in shapes {
                if let egui::epaint::Shape::Text(ts) = &c.shape {
                    out.push((
                        ts.galley.text().to_string(),
                        ts.galley.rect.translate(ts.pos.to_vec2()),
                    ));
                }
            }
            out
        }
        let view = wide_view(12, 999_995);
        let (_, shapes) = draw_unified_at(&view, 390.0, false, false);
        let drawn = texts(&shapes);
        let old = drawn
            .iter()
            .find(|(s, _)| s == "999995")
            .map(|(_, r)| *r)
            .expect("old number");
        let numbers: Vec<Rect> = drawn
            .iter()
            .filter(|(s, _)| s == "999995")
            .map(|(_, r)| *r)
            .collect();
        assert_eq!(numbers.len(), 2, "old and new columns");
        assert!(
            numbers[0].right() < numbers[1].left() || numbers[1].right() < numbers[0].left(),
            "the old and new numbers overlap: {numbers:?}"
        );
        assert!(old.left() >= 0.0);

        let (cache, shapes) = draw_unified_at(&view, 200.0, false, true);
        let panel_right = 200.0;
        for c in &shapes {
            if let egui::epaint::Shape::Text(ts) = &c.shape {
                let r = ts
                    .galley
                    .rect
                    .translate(ts.pos.to_vec2())
                    .intersect(c.clip_rect);
                assert!(
                    r.width() <= 0.0 || r.right() <= panel_right + 0.5,
                    "{:?} drawn past the island at {r:?}",
                    ts.galley.text()
                );
            }
        }
        assert!(cache.code_clip.expect("clip").right() <= panel_right);
    }

    fn menu_view() -> ProjectionViewDto {
        let line = |kind, old_line, new_line, text: &str| DiffLineDto {
            kind,
            old_line,
            new_line,
            text: text.into(),
            spans: vec![],
        };
        ProjectionViewDto {
            revision: 3,
            files: vec![DiffFileDto {
                path: "src/engine.rs".into(),
                change_kind: FileChangeKind::Modified,
                additions: 1,
                deletions: 1,
                hunks: vec![DiffHunkDto {
                    id: "a1b2c3d4e5f6".into(),
                    header: "@@ -10,2 +10,2 @@ fn tick()".into(),
                    symbol: Some("tick".into()),
                    old_start: 10,
                    old_lines: 2,
                    new_start: 10,
                    new_lines: 2,
                    lines: vec![
                        line(DiffLineKind::Ctx, Some(10), Some(10), "fn tick() {"),
                        line(DiffLineKind::Del, Some(11), None, "    read(ptr);"),
                        line(
                            DiffLineKind::Add,
                            None,
                            Some(11),
                            "    if !ptr.is_null() { read(ptr); }",
                        ),
                    ],
                    ir_node_ids: vec!["patch:rev3:tick".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn hunk_patch_and_ask_prompt_carry_the_whole_hunk() {
        let view = menu_view();
        let (file, hunk) = (&view.files[0], &view.files[0].hunks[0]);
        assert_eq!(
            hunk_patch_text(file, hunk),
            "--- a/src/engine.rs\n+++ b/src/engine.rs\n@@ -10,2 +10,2 @@ fn tick()\n fn tick() {\n-    read(ptr);\n+    if !ptr.is_null() { read(ptr); }\n"
        );
        let ask = hunk_ask_prompt(file, hunk);
        assert!(
            ask.starts_with("[Review] About this hunk of `tick` in `src/engine.rs`:\n```diff\n")
        );
        assert!(
            ask.contains("\n-    read(ptr);\n") && ask.ends_with("```\n"),
            "{ask}"
        );

        let mut long = hunk.clone();
        long.lines = (0..200)
            .map(|i| DiffLineDto {
                kind: DiffLineKind::Add,
                new_line: Some(i),
                text: format!("l{i}"),
                ..Default::default()
            })
            .collect();
        let ask = hunk_ask_prompt(file, &long);
        assert!(
            ask.contains("\n+l79\n") && !ask.contains("+l80\n"),
            "capped at 80 lines"
        );
        assert!(ask.contains("... 120 more line(s)\n```\n"));

        // Added / deleted files use /dev/null; a rename names both paths.
        let mut added = file.clone();
        added.change_kind = FileChangeKind::Added;
        assert!(hunk_patch_text(&added, hunk).starts_with("--- /dev/null\n+++ b/src/engine.rs\n"));
        let mut deleted = file.clone();
        deleted.change_kind = FileChangeKind::Deleted;
        assert!(hunk_patch_text(&deleted, hunk).starts_with("--- a/src/engine.rs\n+++ /dev/null\n"));
        let mut renamed = file.clone();
        renamed.change_kind = FileChangeKind::Renamed;
        renamed.old_path = Some("src/old.rs".into());
        assert!(
            hunk_patch_text(&renamed, hunk).starts_with("--- a/src/old.rs\n+++ b/src/engine.rs\n")
        );
        assert!(hunk_ask_prompt(&renamed, hunk).contains("(renamed from `src/old.rs`)"));

        // A code line that is itself a fence gets a longer fence around it.
        let mut fenced = hunk.clone();
        fenced.lines[0].text = "``".into();
        fenced.lines[1].text = "```".into();
        let ask = hunk_ask_prompt(file, &fenced);
        assert!(
            ask.contains(":\n````diff\n") && ask.ends_with("\n````\n"),
            "{ask}"
        );
    }

    /// Click / Shift+click selects diff lines in both layouts; the right-click menu copies
    /// them, attaches them to Chat, or opens a constraint for the range (#277).
    #[test]
    fn diff_lines_select_copy_attach_and_constrain() {
        for split in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let t = Tokens::default();
            let view = menu_view();
            let units = crate::review::layout::build_change_units(&view.files);
            let cache = std::cell::RefCell::new(DiffRenderCache::default());
            let reviewed = HashSet::new();
            let expanded = HashMap::new();
            let run = |events: Vec<egui::Event>| -> (egui::FullOutput, DiffViewOutput) {
                let modifiers = events
                    .iter()
                    .find_map(|e| match e {
                        egui::Event::PointerButton { modifiers, .. } => Some(*modifiers),
                        _ => None,
                    })
                    .unwrap_or_default();
                let mut out = DiffViewOutput::default();
                let full = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0))),
                        modifiers,
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let mut pending = None;
                            out = draw_source_diff(
                                ui,
                                &t,
                                &view,
                                &units,
                                split,
                                None,
                                Checks::new(&reviewed, true),
                                &expanded,
                                0,
                                &mut pending,
                                &mut cache.borrow_mut(),
                                false,
                            );
                        });
                    },
                );
                (full, out)
            };
            let (first, _) = run(Vec::new());
            // The rightmost copy of a line's text: the new side in split view.
            let at = |needle: &str| {
                first
                    .shapes
                    .iter()
                    .filter_map(|c| match &c.shape {
                        egui::Shape::Text(ts) if ts.galley.text().trim() == needle.trim() => {
                            Some(ts.pos)
                        }
                        _ => None,
                    })
                    .max_by(|a, b| a.x.total_cmp(&b.x))
                    .unwrap_or_else(|| panic!("no {needle:?} (split {split})"))
                    + Vec2::new(4.0, 4.0)
            };
            let click = |pos: Pos2, button, modifiers| {
                let ev = |pressed| egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                };
                [
                    vec![egui::Event::PointerMoved(pos), ev(true)],
                    vec![ev(false)],
                ]
            };
            let none = egui::Modifiers::NONE;
            let top = at("fn tick() {");
            let bottom = at("    if !ptr.is_null() { read(ptr); }");
            for e in click(top, egui::PointerButton::Primary, none) {
                run(e);
            }
            for e in click(bottom, egui::PointerButton::Primary, egui::Modifiers::SHIFT) {
                run(e);
            }
            let s = cache.borrow().line_sel.expect("a selection");
            assert_eq!(s.split, split);
            assert!(s.new_side, "the right column");

            let pick = |label: &str| {
                for e in click(top, egui::PointerButton::Secondary, none) {
                    run(e);
                }
                let (out, _) = run(Vec::new());
                let update = out.platform_output.accesskit_update.as_ref().unwrap();
                let b = update
                    .nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .unwrap_or_else(|| panic!("menu misses {label} (split {split})"));
                let item = Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
                let mut got = DiffViewOutput::default();
                let mut copied = None;
                for e in click(item, egui::PointerButton::Primary, none) {
                    let (full, o) = run(e);
                    copied =
                        copied.or(full.platform_output.commands.iter().find_map(|c| match c {
                            egui::OutputCommand::CopyText(s) => Some(s.clone()),
                            _ => None,
                        }));
                    got.actions.extend(o.actions);
                    got.constraint_for = got.constraint_for.or(o.constraint_for);
                }
                (got, copied)
            };

            let (_, copied) = pick("Copy lines");
            let want = if split {
                "fn tick() {\n    if !ptr.is_null() { read(ptr); }"
            } else {
                "fn tick() {\n    read(ptr);\n    if !ptr.is_null() { read(ptr); }"
            };
            assert_eq!(copied.as_deref(), Some(want), "split {split}");
            assert!(
                cache.borrow().line_sel.is_some(),
                "a right-click inside keeps the range"
            );

            let (got, _) = pick("Attach to Chat");
            match &got.actions[..] {
                [ReviewAction::AttachLinesToChat {
                    path,
                    first,
                    last,
                    excerpt,
                }] => {
                    assert_eq!((path.as_str(), *first, *last), ("src/engine.rs", 10, 11));
                    assert!(excerpt.starts_with(" fn tick() {\n") && excerpt.contains("\n+    if"));
                }
                other => panic!("{other:?}"),
            }

            let (got, _) = pick("Add constraint for these lines");
            assert_eq!(got.constraint_for.as_deref(), Some("src/engine.rs:10-11: "));

            // A plain click on one line narrows the selection to it.
            for e in click(bottom, egui::PointerButton::Primary, none) {
                run(e);
            }
            let s = cache.borrow().line_sel.unwrap();
            assert_eq!(s.range().0, s.range().1);

            // With lines selected, the hunk header keeps its own controls: the checkbox
            // toggles on every click and a right-click opens the hunk menu, not the line menu.
            let tick = at("tick");
            let checkbox = Pos2::new(22.0, tick.y + 2.0);
            let mut toggles = 0;
            for _ in 0..2 {
                for e in click(checkbox, egui::PointerButton::Primary, none) {
                    toggles += usize::from(run(e).1.toggle_reviewed.is_some());
                }
            }
            assert_eq!(toggles, 2, "both checkbox clicks toggle (split {split})");
            assert!(cache.borrow().line_sel.is_some());
            for e in click(tick, egui::PointerButton::Secondary, none) {
                run(e);
            }
            let (out, _) = run(Vec::new());
            let labels: Vec<String> = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .filter_map(|(_, n)| n.label().map(str::to_string))
                .collect();
            assert!(labels.iter().any(|l| l == "Copy hunk"), "{labels:?}");
            assert!(!labels.iter().any(|l| l == "Copy line"), "{labels:?}");
        }
    }

    /// Right-click on a hunk header in both layouts: Select change, Copy hunk, Ask Agent and
    /// Reveal IR node each do their part (#278).
    #[test]
    fn hunk_header_menu_marks_copies_asks_and_reveals() {
        for split in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let t = Tokens::default();
            let view = menu_view();
            let units = crate::review::layout::build_change_units(&view.files);
            let mut cache = DiffRenderCache::default();
            let mut reviewed = HashSet::new();
            let expanded = HashMap::new();
            let mut run = |events: Vec<egui::Event>,
                           reviewed: &HashSet<String>|
             -> (egui::FullOutput, DiffViewOutput) {
                let mut out = DiffViewOutput::default();
                let full = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let mut pending = None;
                            let o = draw_source_diff(
                                ui,
                                &t,
                                &view,
                                &units,
                                split,
                                None,
                                Checks::new(reviewed, true),
                                &expanded,
                                0,
                                &mut pending,
                                &mut cache,
                                false,
                            );
                            // A frame can run twice (a menu that resizes redraws the frame);
                            // the pane applies each pass's output, so keep them all.
                            out.toggle_reviewed = out.toggle_reviewed.take().or(o.toggle_reviewed);
                            out.activate_unit = out.activate_unit.take().or(o.activate_unit);
                            out.jump_to_unit = out.jump_to_unit.take().or(o.jump_to_unit);
                            out.actions.extend(o.actions);
                        });
                    },
                );
                (full, out)
            };
            let (first, _) = run(Vec::new(), &reviewed);
            let header = first
                .shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == "tick" => Some(ts.pos),
                    _ => None,
                })
                .expect("hunk header symbol")
                + Vec2::new(6.0, 5.0);
            let click = |pos: Pos2, button| {
                let ev = |pressed| egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                [
                    vec![egui::Event::PointerMoved(pos), ev(true)],
                    vec![ev(false)],
                ]
            };
            let mut pick = |label: &str, reviewed: &HashSet<String>| {
                run(
                    vec![egui::Event::PointerMoved(Pos2::new(880.0, 490.0))],
                    reviewed,
                );
                let mut got = DiffViewOutput::default();
                for e in click(header, egui::PointerButton::Secondary) {
                    let (_, o) = run(e, reviewed);
                    got.activate_unit = got.activate_unit.or(o.activate_unit);
                    assert_eq!(o.jump_to_unit, None, "a right-click never scrolls");
                }
                assert_eq!(
                    got.activate_unit.as_deref(),
                    Some("a1b2c3d4e5f6"),
                    "right-click activates"
                );
                let (out, _) = run(Vec::new(), reviewed);
                let update = out.platform_output.accesskit_update.as_ref().unwrap();
                let b = update
                    .nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .unwrap_or_else(|| panic!("menu misses {label} (split {split})"));
                let item = Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
                let mut copied = None;
                for e in click(item, egui::PointerButton::Primary) {
                    let (full, o) = run(e, reviewed);
                    copied =
                        copied.or(full.platform_output.commands.iter().find_map(|c| match c {
                            egui::OutputCommand::CopyText(s) => Some(s.clone()),
                            _ => None,
                        }));
                    got.toggle_reviewed = got.toggle_reviewed.or(o.toggle_reviewed);
                    got.actions.extend(o.actions);
                }
                (got, copied)
            };

            let (got, _) = pick("Select change", &reviewed);
            assert_eq!(got.toggle_reviewed.as_deref(), Some("a1b2c3d4e5f6"));
            reviewed.insert("a1b2c3d4e5f6".to_string());
            let (got, _) = pick("Deselect change", &reviewed);
            assert_eq!(got.toggle_reviewed.as_deref(), Some("a1b2c3d4e5f6"));

            let (_, copied) = pick("Copy hunk", &reviewed);
            let (file, hunk) = (&view.files[0], &view.files[0].hunks[0]);
            assert_eq!(copied, Some(hunk_patch_text(file, hunk)));

            let (got, _) = pick("Ask Agent about this hunk", &reviewed);
            assert!(
                matches!(&got.actions[..], [ReviewAction::AskAgent(p)] if p == &hunk_ask_prompt(file, hunk))
            );

            let (got, _) = pick("Reveal IR node", &reviewed);
            assert!(
                matches!(&got.actions[..], [ReviewAction::JumpToIrNode(id)] if id == "patch:rev3:tick")
            );
        }
    }

    #[test]
    fn intraline_layout_job_preserves_multibyte_utf8_and_tabs() {
        let t = Tokens::default();
        let line = DiffLineDto {
            kind: DiffLineKind::Del,
            old_line: Some(14),
            new_line: None,
            text: "    // sum α..ω bounds — inclusive".into(),
            spans: vec![[29, 38]],
        };
        let job = build_code_layout_job(&line, &t, 400.0, 12.0);
        assert_eq!(job.text, "    // sum α..ω bounds — inclusive");
        assert_eq!(job.sections.len(), 2);
        assert_eq!(job.sections[0].format.background, Color32::TRANSPARENT);
        assert_eq!(job.sections[1].format.background, del_intraline());

        // Tab expansion inside slices must not corrupt byte spans on Makefile lines.
        let mk = DiffLineDto {
            kind: DiffLineKind::Del,
            old_line: Some(9),
            new_line: None,
            text: "\t$(CC) -O2 src/bugsum.c -o build/bugsum".into(),
            spans: vec![[7, 10], [33, 39]],
        };
        let mk_job = build_code_layout_job(&mk, &t, 400.0, 12.0);
        assert_eq!(mk_job.text, "    $(CC) -O2 src/bugsum.c -o build/bugsum");
        assert_eq!(mk_job.sections.len(), 4);
        assert_eq!(&mk_job.text[mk_job.sections[1].byte_range.clone()], "-O2");
        assert_eq!(
            &mk_job.text[mk_job.sections[3].byte_range.clone()],
            "bugsum"
        );
        assert_eq!(add_wash().a(), 26);
        assert_eq!(del_wash().a(), 28);
    }
}
