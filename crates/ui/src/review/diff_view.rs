// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Virtualized Unified and Side-by-Side diff explorer with intraline UTF-8 byte spans,
//! opaque 2 px gutter bars, hatched split fillers, context folding, and IR diff tab.

use crate::icons;
use crate::review::feed::{
    DiffFileDto, DiffHunkDto, DiffLineDto, DiffLineKind, FileChangeKind, ProjectionViewDto,
    ReviewFeedState,
};
use crate::review::layout::{
    build_ribbon_marks, build_split_rows, build_unified_rows, ChangeUnit, CodeMetrics,
    ExpandedGapState, FoldKey, GapSpec, SplitRow, UnifiedRow, VirtualMetrics, CHANGE_RIBBON_WIDTH,
};
use crate::review::navigator::draw_change_ribbon;
use crate::review::ReviewAction;
use crate::theme::Tokens;
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

const UNIFIED_GUTTER_W: f32 = 74.0; // old(32) + new(32) + bar(2) + sign(8)
const SPLIT_GUTTER_W: f32 = 46.0; // line(34) + bar(2) + sign(10)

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
    pub last_viewport_frac: (f32, f32),
    pub code: CodeMetrics,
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
            self.rows_key = key;
        }
    }

    fn ensure_unified_metrics(&mut self, view: &ProjectionViewDto, text_col_w: f32) {
        let bucket = (text_col_w / 4.0).round() as i32;
        if self.unified_metrics.cache_key != self.rows_key
            || self.unified_metrics.width_bucket != bucket
        {
            self.unified_metrics = VirtualMetrics::build_unified(
                &view.files,
                &self.unified_rows,
                text_col_w,
                self.code,
                self.rows_key.clone(),
            );
        }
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
    reviewed_hunks: &HashSet<String>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    expanded_rev: u64,
    pending_scroll_to: &mut Option<String>,
    cache: &mut DiffRenderCache,
) -> DiffViewOutput {
    let mut out = DiffViewOutput::default();
    cache.ensure_rows(view, expanded, expanded_rev);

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
                        cache,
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

#[allow(clippy::too_many_arguments)]
fn draw_unified_diff(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    reviewed_hunks: &HashSet<String>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    pending_scroll_to: &mut Option<String>,
    cache: &mut DiffRenderCache,
    out: &mut DiffViewOutput,
) {
    let content_w = ui.available_width().max(140.0);
    let text_col_w = (content_w - UNIFIED_GUTTER_W - 14.0).max(80.0);
    cache.ensure_unified_metrics(view, text_col_w);

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("review_diff_unified", view.revision, view.scope as u8))
        .auto_shrink([false, false]);

    if let Some(target_id) = pending_scroll_to.take() {
        if let Some(&y) = cache.unified_metrics.anchor_y.get(&target_id) {
            scroll = scroll.vertical_scroll_offset(y);
        }
    }

    let total_h = cache.unified_metrics.total_height().max(1.0);
    let metrics = &cache.unified_metrics;
    let rows = &cache.unified_rows;
    let mut frac = (0.0_f32, 1.0_f32);

    scroll.show_viewport(ui, |ui, viewport| {
        frac = (
            (viewport.min.y / total_h).clamp(0.0, 1.0),
            (viewport.max.y / total_h).clamp(0.0, 1.0),
        );
        let (canvas_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_w, total_h), Sense::hover());
        ui.painter().rect_filled(canvas_rect, 0.0, t.bg_elevated);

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
                    paint_unified_code_line(ui, t, row_rect, line, text_col_w, cache.code);
                }
            }
        }
    });
    cache.last_viewport_frac = frac;
}

#[allow(clippy::too_many_arguments)]
fn draw_split_diff(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    reviewed_hunks: &HashSet<String>,
    expanded: &HashMap<FoldKey, ExpandedGapState>,
    pending_scroll_to: &mut Option<String>,
    cache: &mut DiffRenderCache,
    out: &mut DiffViewOutput,
) {
    let content_w = ui.available_width().max(240.0);
    let side_w = ((content_w - 1.0) * 0.5).floor();
    let code_col_w = (side_w - SPLIT_GUTTER_W - 8.0).max(40.0);
    let max_code_w = (cache.split_metrics.max_line_chars as f32 * cache.code.char_width()) + 24.0;
    let max_h_scroll = (max_code_w - code_col_w).max(0.0);
    cache.split_h_scroll = cache.split_h_scroll.clamp(0.0, max_h_scroll);

    // Reserve 10 px at bottom when horizontal overflow exists for a synchronized scrollbar.
    let show_hbar = max_h_scroll > 1.0;
    let scroll_h = (ui.available_height() - if show_hbar { 14.0 } else { 0.0 }).max(40.0);

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("review_diff_split", view.revision, view.scope as u8))
        .max_height(scroll_h)
        .auto_shrink([false, false]);

    if let Some(target_id) = pending_scroll_to.take() {
        if let Some(&y) = cache.split_metrics.anchor_y.get(&target_id) {
            scroll = scroll.vertical_scroll_offset(y);
        }
    }

    let total_h = cache.split_metrics.total_height().max(1.0);
    let metrics = &cache.split_metrics;
    let rows = &cache.split_rows;
    let code = cache.code;
    let split_h = code.split_line_height();
    let mut h_scroll = cache.split_h_scroll;
    let mut frac = (0.0_f32, 1.0_f32);

    scroll.show_viewport(ui, |ui, viewport| {
        frac = (
            (viewport.min.y / total_h).clamp(0.0, 1.0),
            (viewport.max.y / total_h).clamp(0.0, 1.0),
        );
        let (canvas_rect, resp) =
            ui.allocate_exact_size(Vec2::new(content_w, total_h), Sense::hover());
        ui.painter().rect_filled(canvas_rect, 0.0, t.bg_elevated);

        // Synchronized horizontal scroll via trackpad horizontal delta or Shift+wheel.
        if resp.hovered() && show_hbar {
            let (raw_x, shift_y) = ui.input(|i| {
                let dx = i.smooth_scroll_delta.x;
                let dy = if i.modifiers.shift {
                    i.smooth_scroll_delta.y
                } else {
                    0.0
                };
                (dx, dy)
            });
            let delta = raw_x + shift_y;
            if delta.abs() > 0.1 {
                h_scroll = (h_scroll - delta).clamp(0.0, max_h_scroll);
            }
        }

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
                    paint_split_cell(ui, t, left_rect, left.as_ref(), true, h_scroll, code);
                    paint_split_cell(ui, t, right_rect, right.as_ref(), false, h_scroll, code);
                }
            }
        }
    });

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

    let badge = if file.is_binary {
        "Binary file - diff omitted".to_string()
    } else if file.too_large {
        format!(
            "Large diff omitted (+{} -{})",
            file.additions, file.deletions
        )
    } else {
        format!("+{} -{}", file.additions, file.deletions)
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
    reviewed_hunks: &HashSet<String>,
    out: &mut DiffViewOutput,
) {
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
    let chk_resp = ui.interact(
        chk_rect,
        ui.id().with(("hunk_hdr_chk", &hunk.id)),
        Sense::click(),
    );
    let is_reviewed = reviewed_hunks.contains(&hunk.id);
    let chk_stroke = if is_reviewed {
        t.ok.gamma_multiply(0.85)
    } else if chk_resp.hovered() {
        t.ink.gamma_multiply(0.6)
    } else {
        t.border
    };
    painter.rect_stroke(
        chk_rect.shrink(1.5),
        2.5,
        Stroke::new(1.0_f32, chk_stroke),
        egui::StrokeKind::Inside,
    );
    if is_reviewed {
        painter.text(
            chk_rect.center(),
            Align2::CENTER_CENTER,
            icons::APPROVE,
            FontId::proportional(11.0),
            t.ok,
        );
    }
    if chk_resp.clicked() {
        out.toggle_reviewed = Some(hunk.id.clone());
    }
    if chk_resp.hovered() {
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
        let fill = if pill_resp.hovered() {
            t.purple.gamma_multiply(0.35)
        } else {
            t.purple.gamma_multiply(0.20)
        };
        painter.rect_filled(pill_rect, 3.0, fill);
        painter.text(
            pill_rect.center(),
            Align2::CENTER_CENTER,
            "IR",
            FontId::monospace(10.0),
            t.ink,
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

fn paint_unified_code_line(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    line: &DiffLineDto,
    text_col_w: f32,
    code: CodeMetrics,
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

    let line_font = FontId::monospace(10.5);
    let num_y = rect.top() + code.line_height() * 0.5;
    if let Some(old_n) = line.old_line {
        painter.text(
            Pos2::new(rect.left() + 32.0, num_y),
            Align2::RIGHT_CENTER,
            old_n.to_string(),
            line_font.clone(),
            t.muted.gamma_multiply(0.75),
        );
    }
    if let Some(new_n) = line.new_line {
        painter.text(
            Pos2::new(rect.left() + 64.0, num_y),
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
    painter.text(
        Pos2::new(rect.left() + 72.0, num_y),
        Align2::CENTER_CENTER,
        sign,
        FontId::monospace(code.font_size),
        sign_color,
    );

    let job = build_code_layout_job(line, t, text_col_w, code.font_size);
    let galley = ui.fonts(|f| f.layout_job(job));
    let code_clip = Rect::from_min_max(
        Pos2::new(rect.left() + UNIFIED_GUTTER_W + 6.0, rect.top()),
        Pos2::new(rect.right() - 4.0, rect.bottom()),
    );
    painter.with_clip_rect(code_clip).galley(
        Pos2::new(code_clip.left(), rect.top() + 2.0),
        galley,
        t.ink,
    );
}

fn paint_split_cell(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    line: Option<&DiffLineDto>,
    is_left: bool,
    h_scroll: f32,
    code: CodeMetrics,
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
            Pos2::new(rect.left() + 34.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            FontId::monospace(10.5),
            t.muted.gamma_multiply(0.75),
        );
    }

    let (sign, sign_color) = match line.kind {
        DiffLineKind::Add => ("+", t.ok),
        DiffLineKind::Del => ("-", t.danger),
        DiffLineKind::Ctx => (" ", t.muted),
    };
    painter.text(
        Pos2::new(rect.left() + 42.0, rect.center().y),
        Align2::CENTER_CENTER,
        sign,
        FontId::monospace(code.font_size),
        sign_color,
    );

    let code_clip = Rect::from_min_max(
        Pos2::new(rect.left() + SPLIT_GUTTER_W + 4.0, rect.top()),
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

    let arrow = if *raw_open { "v" } else { ">" };
    let href = if summary.raw_patch_href.is_empty() {
        "/review/DIFF.ir.patch"
    } else {
        summary.raw_patch_href.as_str()
    };
    if ui
        .add(
            egui::Button::new(
                RichText::new(format!("{arrow} Raw DIFF.ir.patch ({href})"))
                    .monospace()
                    .size(11.5)
                    .color(t.ink),
            )
            .frame(false),
        )
        .clicked()
    {
        *raw_open = !*raw_open;
        if *raw_open {
            let needs_fetch = feed_slot
                .lock()
                .map(|g| g.ir_raw_patch.is_none() && !g.ir_raw_patch_loading)
                .unwrap_or(false);
            if needs_fetch {
                crate::review::feed::fetch_raw_ir_patch_async(
                    href.to_string(),
                    Arc::clone(feed_slot),
                );
            }
        }
    }

    if *raw_open {
        let (raw, loading, err) = feed_slot
            .lock()
            .map(|g| {
                (
                    g.ir_raw_patch.clone(),
                    g.ir_raw_patch_loading,
                    g.ir_raw_patch_error.clone(),
                )
            })
            .unwrap_or((None, false, None));

        ui.add_space(4.0);
        egui::Frame::NONE
            .fill(t.bg_elevated)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt("review_raw_ir_patch")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if loading {
                            ui.label(
                                RichText::new("Loading raw IR patch...")
                                    .monospace()
                                    .color(t.muted),
                            );
                        } else if let Some(text) = raw {
                            ui.label(RichText::new(text).monospace().size(11.5).color(t.ink));
                        } else if let Some(e) = err {
                            ui.label(RichText::new(e).monospace().size(11.5).color(t.muted));
                        } else {
                            ui.label(
                                RichText::new("No raw DIFF.ir.patch available yet.")
                                    .monospace()
                                    .size(11.5)
                                    .color(t.muted),
                            );
                        }
                    });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
