// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Left Address Space, Agent Activity, and Guards rail for the Memory tab.
//! Every column body opens with explicit `ui.vertical`, reserves badge widths first,
//! and truncates long labels so narrow/150% DPI widths never wrap into vertical columns.
//! Region group rows encode activity on a full-height left edge bar and log-scaled size
//! on a bottom underline (neutral when untouched, activity-tinted when touched).

use super::feed::{
    format_addr_compact, format_bytes, MemoryModel, MemoryOpItem, MemoryOpKind, MemoryRegionItem,
};
use super::layout::{log_size_fraction, MemoryLayoutReport, RailText, RegionActivity};
use super::ledger::OpFilter;
use super::paint_list_row;
use super::{MemoryAction, MemorySelection, MemoryViewState, RegionFilter};
use crate::chat::palette;
use crate::shell::{self, SegmentOption};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Layout, Pos2, Rect, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};

/// What a rail row's right-click menu can do (#280).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailMenuAction {
    CopyAddress,
    CopyRange,
    GoTo,
    GuardRegion,
    ShowInConsole,
    OpenInReview,
    RemoveGuard,
}

type RailMenuRow = Option<(&'static str, RailMenuAction)>;

/// Menu rows from groups, a separator between non-empty groups.
fn menu_rows(groups: Vec<Vec<(&'static str, RailMenuAction)>>) -> Vec<RailMenuRow> {
    let mut rows = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        if !rows.is_empty() {
            rows.push(None);
        }
        rows.extend(group.into_iter().map(Some));
    }
    rows
}

fn region_menu_rows() -> Vec<RailMenuRow> {
    use RailMenuAction::*;
    menu_rows(vec![
        vec![("Copy address", CopyAddress), ("Copy range", CopyRange)],
        vec![("Go to", GoTo), ("Guard region", GuardRegion)],
    ])
}

fn op_menu_rows(op: &MemoryOpItem) -> Vec<RailMenuRow> {
    use RailMenuAction::*;
    let mut copy = Vec::new();
    let mut nav = Vec::new();
    if op.addr.is_some() {
        copy.push(("Copy address", CopyAddress));
        if op.len.is_some() {
            copy.push(("Copy range", CopyRange));
        }
        nav.push(("Go to", GoTo));
    }
    if op.op_id.is_some() {
        nav.push(("Show in Console", ShowInConsole));
    }
    if op.cited_in_rev.is_some() {
        nav.push(("Open in Review", OpenInReview));
    }
    menu_rows(vec![copy, nav])
}

fn guard_menu_rows(g: &super::feed::MemoryGuardItem, past: bool) -> Vec<RailMenuRow> {
    use RailMenuAction::*;
    if g.memory.is_none() {
        return Vec::new();
    }
    let mut nav = Vec::new();
    if !past {
        nav.push(("Go to", GoTo));
    }
    nav.push(("Remove guard", RemoveGuard));
    menu_rows(vec![
        vec![("Copy address", CopyAddress), ("Copy range", CopyRange)],
        nav,
    ])
}

/// `0x1000-0x1010`: start and exclusive end.
fn range_text(start: u64, len: u64) -> String {
    format!("0x{start:x}-0x{:x}", start.saturating_add(len))
}

/// The shared region menu over a rail row: it adds no click sense, so the row, the `#rev`
/// badge and the guard `x` keep their own clicks.
fn rail_menu(
    ui: &Ui,
    t: &Tokens,
    id: egui::Id,
    rect: Rect,
    rows: &[RailMenuRow],
) -> Option<RailMenuAction> {
    if rows.is_empty() {
        return None;
    }
    let mut picked = None;
    shell::themed_region_menu(ui, id, rect, |ui| {
        for row in rows {
            match row {
                Some((label, action)) => {
                    if shell::themed_menu_item(ui, t, shell::MenuItem::new(label)) {
                        picked = Some(*action);
                    }
                }
                None => shell::themed_menu_separator(ui),
            }
        }
        picked.is_some()
    });
    picked
}

#[allow(clippy::too_many_arguments)]
pub fn draw_left_rail(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    rail_w: f32,
    body_h: f32,
    report: &mut MemoryLayoutReport,
    actions: &mut Vec<MemoryAction>,
) {
    let col_resp = ui.allocate_ui_with_layout(
        Vec2::new(rail_w, body_h),
        Layout::top_down(Align::Min),
        |ui| {
            let col_rect = ui.max_rect();
            report.rail_rect = Some(col_rect);
            crate::shell::island_frame(t, egui::Margin::symmetric(8, 8)).show(ui, |ui| {
                let inner_w = (rail_w - 16.0).max(120.0);
                let inner_h = (body_h - 16.0).max(80.0);
                ui.vertical(|ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.set_clip_rect(ui.max_rect());
                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 6.0);

                    ScrollArea::vertical()
                        .id_salt("memory_rail_scroll")
                        .max_width(inner_w)
                        .max_height(inner_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let content_w = (inner_w - 8.0).max(110.0);
                            ui.vertical(|ui| {
                                ui.set_width(content_w);
                                ui.set_max_width(content_w);
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);

                                draw_regions_section(
                                    ui, t, model, state, content_w, col_rect, report,
                                );
                                ui.add_space(6.0);
                                draw_activity_section(
                                    ui, t, model, state, content_w, col_rect, report, actions,
                                );
                                ui.add_space(6.0);
                                draw_guards_section(
                                    ui, t, model, state, content_w, col_rect, report,
                                );
                            });
                        });
                });
            });
        },
    );
    let _ = col_resp;
}

#[allow(clippy::too_many_arguments)]
fn section_header(
    ui: &mut Ui,
    t: &Tokens,
    title: &str,
    count: usize,
    open: &mut bool,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click());
    shell::paint_row_focus(ui, &resp);
    report.record("rail", col_rect, rect);
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        paint_list_row(ui, rect, false, hovered);
        let fg = if hovered { t.ink } else { t.muted };
        let dir = if *open {
            crate::icons::ChevronDir::Down
        } else {
            crate::icons::ChevronDir::Right
        };
        crate::icons::paint_chevron(
            ui.painter(),
            Pos2::new(rect.left() + 6.5, rect.center().y),
            dir,
            6.8,
            fg,
        );
        ui.painter().text(
            Pos2::new(rect.left() + 15.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            title,
            egui::FontId::proportional(11.0),
            fg,
        );
        ui.painter().text(
            Pos2::new(rect.right() - 4.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            count.to_string(),
            egui::FontId::monospace(10.5),
            t.muted,
        );
    }
    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        *open = !*open;
    }
}

fn draw_regions_section(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    section_header(
        ui,
        t,
        "ADDRESS SPACE",
        model.regions.len(),
        &mut state.rail_regions_open,
        width,
        col_rect,
        report,
    );
    if !state.rail_regions_open {
        return;
    }

    // Filter segments in explicit LTR order (one row; when narrow they scroll inside the track).
    let options: Vec<SegmentOption<'_, RegionFilter>> = RegionFilter::ALL
        .iter()
        .map(|&(flt, label)| SegmentOption::new(flt, label))
        .collect();
    let seg = shell::themed_segmented_control(
        ui,
        t,
        "memory_region_filter",
        &mut state.region_filter,
        &options,
    );
    // As much of each segment as shows: the track is one row, and segments scrolled out of
    // it are clipped to it, never drawn past the column.
    for r in seg.segment_rects {
        let shown = r.intersect(seg.rect);
        if shown.is_positive() {
            report.record("rail", col_rect, shown);
        }
    }

    let live_maps = model.live.as_ref().is_some_and(|l| l.maps_loaded);
    if !model.regions.is_empty() && model.maps_total > model.regions.len() {
        let cap = if live_maps { "" } else { " (IR cap)" };
        let cap_resp = ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Showing {} of {} regions{cap}",
                    model.regions.len(),
                    model.maps_total
                ))
                .size(10.0)
                .color(t.muted),
            )
            .truncate(),
        );
        report.record("rail", col_rect, cap_resp.rect);
    }

    let filtered_groups: Vec<&super::feed::RegionGroup> = model
        .groups
        .iter()
        .filter(|g| g.regions.iter().any(|r| state.region_filter.matches(r)))
        .collect();

    if filtered_groups.is_empty() {
        let empty = ui.add(
            egui::Label::new(
                RichText::new(if model.regions.is_empty() {
                    "No mapped regions yet"
                } else {
                    "No regions match filter"
                })
                .size(11.0)
                .color(t.muted),
            )
            .truncate(),
        );
        report.record("rail", col_rect, empty.rect);
        return;
    }

    let max_size = filtered_groups
        .iter()
        .map(|g| g.total_size)
        .max()
        .unwrap_or(0);

    ui.vertical(|ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = 2.0;

        for group in &filtered_groups {
            let expanded = state.expanded_groups.contains(&group.key);
            let (row_rect, row_resp) =
                ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
            shell::paint_row_focus(ui, &row_resp);
            report.record("rail", col_rect, row_rect);
            let hovered = row_resp.hovered();
            if ui.is_rect_visible(row_rect) {
                paint_list_row(ui, row_rect, false, hovered);

                // Per-row full-height activity bar on the left edge (color = activity).
                let activity = RegionActivity::from_group(group);
                let bar_color = activity_bar_color(t, activity);
                let bar_rect = Rect::from_min_size(
                    Pos2::new(row_rect.left(), row_rect.top()),
                    Vec2::new(4.0, row_rect.height()),
                );
                ui.painter()
                    .rect_filled(bar_rect, CornerRadius::same(2), bar_color);

                let cy = row_rect.center().y - 1.0;

                // Reserve badge width on right first (never wrap mid-word).
                let size_txt = format_bytes(group.total_size);
                let mut right_x = row_rect.right() - 4.0;
                let size_galley =
                    ui.painter()
                        .layout_no_wrap(size_txt, egui::FontId::monospace(10.0), t.muted);
                let size_w = size_galley.size().x;
                ui.painter().galley(
                    Pos2::new(right_x - size_w, cy - size_galley.size().y * 0.5),
                    size_galley,
                    t.muted,
                );
                right_x -= size_w + 4.0;

                if group.rwx {
                    right_x = paint_mini_tag(ui, cy, right_x, "rwx", t.danger);
                } else if group.write_count > 0 {
                    right_x = paint_mini_tag(ui, cy, right_x, "W", t.amber);
                } else if group.read_count > 0 {
                    right_x = paint_mini_tag(ui, cy, right_x, "R", t.cyan);
                } else if group.bp_count > 0 {
                    right_x = paint_mini_tag(ui, cy, right_x, "bp", t.purple);
                }

                let chevron_color = if group.rwx {
                    t.danger
                } else if hovered || expanded {
                    t.ink
                } else {
                    t.muted
                };
                let dir = if expanded {
                    crate::icons::ChevronDir::Down
                } else {
                    crate::icons::ChevronDir::Right
                };
                let chevron_x = row_rect.left() + 10.5;
                crate::icons::paint_chevron(
                    ui.painter(),
                    Pos2::new(chevron_x, cy),
                    dir,
                    6.5,
                    chevron_color,
                );

                let text_x = row_rect.left() + 18.0;
                let band = Rect::from_min_max(
                    Pos2::new(text_x, row_rect.top()),
                    Pos2::new(right_x.max(text_x + 12.0), row_rect.bottom() - 2.0),
                );
                paint_single_line(
                    ui,
                    report,
                    "group",
                    band,
                    &group.key,
                    egui::FontId::proportional(11.5),
                    if group.rwx { t.danger } else { t.ink },
                );

                // Per-row log-scaled size underline along the bottom (length = size;
                // neutral when untouched, activity-tinted when touched).
                let line_left = row_rect.left() + 8.0;
                let line_right = (row_rect.right() - 4.0).max(line_left + 4.0);
                let line_top = row_rect.bottom() - 1.5;
                let track = Rect::from_min_max(
                    Pos2::new(line_left, line_top),
                    Pos2::new(line_right, row_rect.bottom()),
                );
                ui.painter()
                    .rect_filled(track, CornerRadius::ZERO, t.bg_deep);
                let frac = log_size_fraction(group.total_size, max_size);
                let fill_w = (line_right - line_left) * frac;
                if fill_w > 0.0 {
                    let fill = Rect::from_min_max(
                        Pos2::new(line_left, line_top),
                        Pos2::new(line_left + fill_w, row_rect.bottom()),
                    );
                    ui.painter().rect_filled(
                        fill,
                        CornerRadius::ZERO,
                        underline_fill_color(t, activity),
                    );
                }
            }
            let row_resp = row_resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!(
                    "{} ({} segment(s), {}) - bar: activity, underline: size (log scale)",
                    group.key,
                    group.regions.len(),
                    format_bytes(group.total_size)
                ));
            if row_resp.clicked() {
                if expanded {
                    state.expanded_groups.remove(&group.key);
                } else {
                    state.expanded_groups.insert(group.key.clone());
                }
                if let Some(first) = group.regions.first() {
                    state.select_region(first);
                }
            }

            if expanded {
                let active_filter = state.region_filter;
                for seg in group.regions.iter().filter(|r| active_filter.matches(r)) {
                    draw_region_segment_row(ui, t, seg, state, width, max_size, col_rect, report);
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_region_segment_row(
    ui: &mut Ui,
    t: &Tokens,
    seg: &MemoryRegionItem,
    state: &mut MemoryViewState,
    width: f32,
    max_size: u64,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let selected = matches!(&state.selection, MemorySelection::Region(id) if id == &seg.id);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click());
    shell::paint_row_focus(ui, &resp);
    report.record("rail", col_rect, rect);
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        paint_list_row(ui, rect, selected, hovered);

        let cy = rect.center().y - 0.75;

        // Right-aligned size reserved first.
        let size_galley = ui.painter().layout_no_wrap(
            format_bytes(seg.size),
            egui::FontId::monospace(10.0),
            t.muted,
        );
        let right_x = rect.right() - 4.0 - size_galley.size().x;
        ui.painter().galley(
            Pos2::new(right_x, cy - size_galley.size().y * 0.5),
            size_galley,
            t.muted,
        );

        let perms_color = if seg.rwx { t.danger } else { t.cyan };
        let band = Rect::from_min_max(
            Pos2::new(rect.left() + 14.0, rect.top()),
            Pos2::new((right_x - 4.0).max(rect.left() + 16.0), rect.bottom() - 2.0),
        );
        paint_single_line(
            ui,
            report,
            "segment",
            band,
            &format!("{} {}", seg.perms, format_addr_compact(seg.start)),
            egui::FontId::monospace(10.0),
            perms_color,
        );

        let line_left = rect.left() + 14.0;
        let line_right = (rect.right() - 4.0).max(line_left + 4.0);
        let line_top = rect.bottom() - 1.5;
        let track = Rect::from_min_max(
            Pos2::new(line_left, line_top),
            Pos2::new(line_right, rect.bottom()),
        );
        ui.painter()
            .rect_filled(track, CornerRadius::ZERO, t.bg_deep);
        let frac = log_size_fraction(seg.size, max_size);
        let fill_w = (line_right - line_left) * frac;
        if fill_w > 0.0 {
            let fill = Rect::from_min_max(
                Pos2::new(line_left, line_top),
                Pos2::new(line_left + fill_w, rect.bottom()),
            );
            ui.painter().rect_filled(
                fill,
                CornerRadius::ZERO,
                underline_fill_color(t, segment_activity(seg)),
            );
        }
    }
    let tip = format!(
        "{} - {} ({})\nperms: {}\npath: {}",
        format_addr_compact(seg.start),
        format_addr_compact(seg.end),
        format_bytes(seg.size),
        seg.perms,
        if seg.path.is_empty() {
            "<anon>"
        } else {
            &seg.path
        }
    );
    let menu = rail_menu(
        ui,
        t,
        egui::Id::new(("mem_region_menu", &seg.id)),
        rect,
        &region_menu_rows(),
    );
    match menu {
        Some(RailMenuAction::CopyAddress) => ui.ctx().copy_text(format!("0x{:x}", seg.start)),
        Some(RailMenuAction::CopyRange) => ui.ctx().copy_text(range_text(seg.start, seg.size)),
        Some(RailMenuAction::GoTo) => state.select_region(seg),
        Some(RailMenuAction::GuardRegion) => {
            // The whole region (clamped), not the cursor word the jump leaves behind.
            state.select_region(seg);
            state.select_span(seg.start, seg.size.clamp(1, super::guard::MAX_GUARD_LEN));
            state.guard_requested = true;
        }
        _ => {}
    }
    if resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
    {
        state.select_region(seg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_activity_section(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
    actions: &mut Vec<MemoryAction>,
) {
    section_header(
        ui,
        t,
        "AGENT ACTIVITY",
        model.ops.len(),
        &mut state.rail_ops_open,
        width,
        col_rect,
        report,
    );
    if !state.rail_ops_open {
        return;
    }
    if model.ops.is_empty() {
        let empty = ui.add(
            egui::Label::new(
                RichText::new("No memory ops recorded yet")
                    .size(11.0)
                    .color(t.muted),
            )
            .truncate(),
        );
        report.record("rail", col_rect, empty.rect);
        return;
    }

    let options: Vec<SegmentOption<'_, OpFilter>> = OpFilter::ALL
        .iter()
        .map(|&(flt, label)| SegmentOption::new(flt, label))
        .collect();
    let seg =
        shell::themed_segmented_control(ui, t, "memory_op_filter", &mut state.op_filter, &options);
    // As much of each segment as shows: the track is one row, and segments scrolled out of
    // it are clipped to it, never drawn past the column.
    for r in seg.segment_rects {
        let shown = r.intersect(seg.rect);
        if shown.is_positive() {
            report.record("rail", col_rect, shown);
        }
    }

    let filtered = filtered_ops(model, state);
    if filtered.is_empty() {
        let empty = ui.add(
            egui::Label::new(
                RichText::new("No ops match filter")
                    .size(11.0)
                    .color(t.muted),
            )
            .truncate(),
        );
        report.record("rail", col_rect, empty.rect);
        return;
    }
    for op in filtered.into_iter().take(24) {
        draw_op_row(ui, t, op, state, width, col_rect, report, actions);
    }
}

/// Activity rows after the rail filter; `Region` keeps ops inside the region holding the
/// hex cursor (or the selected region).
pub fn filtered_ops<'a>(model: &'a MemoryModel, state: &MemoryViewState) -> Vec<&'a MemoryOpItem> {
    let region = state
        .hex
        .cursor
        .and_then(|c| {
            model
                .regions
                .iter()
                .filter(|r| r.start <= c && c < r.end)
                .min_by_key(|r| r.size)
        })
        .or_else(|| match &state.selection {
            MemorySelection::Region(id) => model.regions.iter().find(|r| &r.id == id),
            _ => None,
        })
        .map(|r| (r.start, r.end));
    model
        .ops
        .iter()
        .filter(|o| {
            let w = match o.kind {
                MemoryOpKind::Read => Some(false),
                MemoryOpKind::Write | MemoryOpKind::Gate => Some(true),
                MemoryOpKind::Breakpoint => None,
            };
            state.op_filter.matches(w, o.addr, region)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn draw_op_row(
    ui: &mut Ui,
    t: &Tokens,
    op: &MemoryOpItem,
    state: &mut MemoryViewState,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
    actions: &mut Vec<MemoryAction>,
) {
    let selected = matches!(&state.selection, MemorySelection::Op(k) if k == &op.key)
        || (op.kind == MemoryOpKind::Gate && state.selection == MemorySelection::PendingGate);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
    shell::paint_row_focus(ui, &resp);
    report.record("rail", col_rect, rect);
    let hovered = resp.hovered();
    let accent = match op.kind {
        MemoryOpKind::Read => t.cyan,
        MemoryOpKind::Write | MemoryOpKind::Gate => t.amber,
        MemoryOpKind::Breakpoint => t.purple,
    };
    // "Cited in Rev #N" badge on the right; its own hit area opens Review.
    let rev_rect = op.cited_in_rev.map(|rev| {
        let txt = format!("#{rev}");
        let w = 8.0 + 6.5 * txt.len() as f32;
        (
            rev,
            txt,
            Rect::from_min_size(
                Pos2::new(rect.right() - 3.0 - w, rect.center().y - 7.0),
                Vec2::new(w, 14.0),
            ),
        )
    });

    if ui.is_rect_visible(rect) {
        paint_list_row(ui, rect, selected, hovered);

        // Fixed-width tag badge on left (never wraps).
        let tag_w = if op.kind == MemoryOpKind::Gate {
            36.0
        } else {
            22.0
        };
        let tag_rect = Rect::from_min_size(
            Pos2::new(rect.left() + 3.0, rect.center().y - 7.5),
            Vec2::new(tag_w, 15.0),
        );
        ui.painter().rect(
            tag_rect,
            CornerRadius::same(3),
            accent.gamma_multiply(0.18),
            Stroke::new(1.0_f32, accent.gamma_multiply(0.6)),
            StrokeKind::Inside,
        );
        ui.painter().text(
            tag_rect.center(),
            egui::Align2::CENTER_CENTER,
            op.kind.short_tag(),
            egui::FontId::monospace(9.5),
            accent,
        );

        let text_left = tag_rect.right() + 5.0;
        let text_right = rev_rect
            .as_ref()
            .map_or(rect.right() - 4.0, |(_, _, r)| r.left() - 3.0);
        let band = Rect::from_min_max(
            Pos2::new(text_left, rect.top()),
            Pos2::new(text_right.max(text_left + 12.0), rect.bottom()),
        );
        paint_single_line(
            ui,
            report,
            "op",
            band,
            &op.summary,
            egui::FontId::monospace(10.5),
            t.ink,
        );
        if let Some((_, txt, r)) = rev_rect.as_ref() {
            let badge_hovered = ui.rect_contains_pointer(*r);
            ui.painter().rect(
                *r,
                palette::R_CHIP,
                if badge_hovered {
                    palette::VIOLET_TINT_HI
                } else {
                    palette::VIOLET_TINT
                },
                Stroke::new(
                    1.0_f32,
                    if badge_hovered {
                        shell::ACCENT_FOCUS
                    } else {
                        shell::ACCENT.gamma_multiply(0.6)
                    },
                ),
                StrokeKind::Inside,
            );
            ui.painter().text(
                r.center(),
                egui::Align2::CENTER_CENTER,
                txt,
                egui::FontId::monospace(9.5),
                palette::VIOLET_TEXT,
            );
        }
    }
    let menu = rail_menu(
        ui,
        t,
        egui::Id::new(("mem_op_menu", &op.key)),
        rect,
        &op_menu_rows(op),
    );
    match menu {
        Some(RailMenuAction::CopyAddress) => {
            if let Some(a) = op.addr {
                ui.ctx().copy_text(format!("0x{a:x}"));
            }
        }
        Some(RailMenuAction::CopyRange) => {
            if let (Some(a), Some(n)) = (op.addr, op.len) {
                ui.ctx().copy_text(range_text(a, n));
            }
        }
        Some(RailMenuAction::GoTo) => state.select_op(op),
        Some(RailMenuAction::ShowInConsole) => {
            if let Some(op_id) = op.op_id.clone() {
                actions.push(MemoryAction::ShowInConsole {
                    op_id,
                    tool: op.tool.clone(),
                });
            }
        }
        Some(RailMenuAction::OpenInReview) => {
            if let Some(revision) = op.cited_in_rev {
                actions.push(MemoryAction::OpenReviewRev {
                    revision,
                    op_id: op.op_id.clone(),
                });
            }
        }
        _ => {}
    }
    if let Some((rev, _, r)) = rev_rect {
        let badge = ui.interact(r, ui.id().with(("mem_op_rev", &op.key)), Sense::click());
        if badge
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(format!("Cited in Rev #{rev}: open Review on this evidence"))
            .clicked()
        {
            actions.push(MemoryAction::OpenReviewRev {
                revision: rev,
                op_id: op.op_id.clone(),
            });
            return;
        }
    }

    let mut tip = format!(
        "{}{}\n{}\nregion: {}",
        op.op_id
            .as_deref()
            .map(|id| format!("{id} "))
            .unwrap_or_default(),
        op.tool,
        op.summary,
        op.region_label
    );
    if let Some(p) = op.prov.as_ref() {
        tip.push_str(&format!("\n{}\n{}", p.correlation(), p.diff_summary()));
    }
    if resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
    {
        state.select_op(op);
    }
}

fn draw_guards_section(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    section_header(
        ui,
        t,
        "GUARDS & WATCHES",
        model.guards.len(),
        &mut state.rail_guards_open,
        width,
        col_rect,
        report,
    );
    if !state.rail_guards_open {
        return;
    }

    let note = ui.add(
        egui::Label::new(
            RichText::new("Advisory (M1) - HW watches in M3")
                .size(10.0)
                .color(t.muted),
        )
        .truncate(),
    );
    report.record("rail", col_rect, note.rect);

    let memory_guards: Vec<String> = model
        .guards
        .iter()
        .filter(|g| g.memory.is_some())
        .map(|g| g.id.clone())
        .collect();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);
        let resp = shell::themed_button_with_icon(
            ui,
            t,
            Some(shell::KitIcon::Plus),
            "Guard (M)",
            shell::ButtonVariant::Secondary,
            true,
        );
        report.record("rail", col_rect, resp.rect);
        if resp
            .on_hover_text("Guard the selection, the cursor word, or the region")
            .clicked()
        {
            state.guard_requested = true;
        }
        if !memory_guards.is_empty() {
            let resp = shell::themed_danger_button(ui, t, "Clear", true);
            report.record("rail", col_rect, resp.rect);
            if resp
                .on_hover_text("Retire every memory guard (DELETE /api/constraints/:id)")
                .clicked()
            {
                state.guard_removals.extend(memory_guards.iter().cloned());
            }
        }
    });
    // A failure is reported in the bottom bar (see `draw_memory_panel_live`), not here.
    if let Some(st) = model
        .live
        .as_ref()
        .and_then(|l| l.guard_status.as_ref())
        .filter(|st| !matches!(st, super::live::GuardStatus::Failed(_)))
    {
        let dismissible = !matches!(st, super::live::GuardStatus::Sending);
        let (txt, color) = match st {
            super::live::GuardStatus::Sending => ("Sending...".to_string(), t.muted),
            super::live::GuardStatus::Added(id) => (format!("Added {id}"), t.ok),
            super::live::GuardStatus::Removed(id) => (format!("Removed {id}"), t.muted),
            super::live::GuardStatus::Failed(e) => (format!("Failed: {e}"), t.danger),
        };
        ui.horizontal(|ui| {
            ui.set_max_width(width);
            ui.spacing_mut().item_spacing.x = 4.0;
            let lbl_w = if dismissible {
                (width - 28.0).max(24.0)
            } else {
                width
            };
            let r = ui.add_sized(
                Vec2::new(lbl_w, 15.0),
                egui::Label::new(RichText::new(&txt).size(10.0).color(color)).truncate(),
            );
            report.record("rail", col_rect, r.rect);
            if dismissible {
                let x = shell::themed_icon_button(ui, t, "Dismiss", true, |p, c, color| {
                    crate::icons::paint_clear_x_icon(p, c, 3.0, color)
                });
                report.record("rail", col_rect, x.rect);
                if x.clicked() {
                    state.dismiss_guard_status = true;
                }
            }
        });
    }

    if model.guards.is_empty() {
        let empty = ui.add(
            egui::Label::new(
                RichText::new("No active constraints")
                    .size(11.0)
                    .color(t.muted),
            )
            .truncate(),
        );
        report.record("rail", col_rect, empty.rect);
        return;
    }

    let current = model.live.as_ref().and_then(|l| l.target_id());
    for g in model.guards.iter().take(16) {
        let past = guard_is_past_target(g, current);
        let ink = if past { t.muted } else { t.ink };
        let accent = if past {
            palette::VIOLET_TEXT.gamma_multiply(0.45)
        } else {
            palette::VIOLET_TEXT
        };
        let selected = matches!(&state.selection, MemorySelection::Guard(id) if id == &g.id);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
        shell::paint_row_focus(ui, &resp);
        let x_rect = g.memory.as_ref().map(|_| {
            Rect::from_min_size(
                Pos2::new(rect.right() - 19.0, rect.center().y - 7.5),
                Vec2::new(16.0, 15.0),
            )
        });
        report.record("rail", col_rect, rect);
        if ui.is_rect_visible(rect) {
            paint_list_row(ui, rect, selected, resp.hovered());
            let badge_rect = Rect::from_min_size(
                Pos2::new(rect.left() + 3.0, rect.center().y - 7.5),
                Vec2::new(18.0, 15.0),
            );
            ui.painter().rect(
                badge_rect,
                CornerRadius::same(3),
                accent.gamma_multiply(0.20),
                Stroke::new(1.0_f32, accent.gamma_multiply(0.6)),
                StrokeKind::Inside,
            );
            ui.painter().text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                "G",
                egui::FontId::monospace(9.5),
                accent,
            );
            let text_left = badge_rect.right() + 5.0;
            let mut text_right = x_rect.map_or(rect.right() - 4.0, |r| r.left() - 3.0);
            if past {
                text_right =
                    paint_mini_tag(ui, rect.center().y, text_right, "past target", t.muted);
            }
            let band = Rect::from_min_max(
                Pos2::new(text_left, rect.top()),
                Pos2::new(text_right.max(text_left + 12.0), rect.bottom()),
            );
            let label = match g.memory.as_ref() {
                Some(m) => format!("{} +{} {}", format_guard_addr(m.addr), m.len, g.text),
                None => g.text.clone(),
            };
            paint_single_line(
                ui,
                report,
                if past { "guard_past" } else { "guard" },
                band,
                &label,
                egui::FontId::proportional(11.0),
                ink,
            );
            if let Some(r) = x_rect {
                let x_hovered = ui.rect_contains_pointer(r);
                if x_hovered {
                    ui.painter().rect_filled(
                        r,
                        CornerRadius::same(shell::CONTROL_RADIUS - 3),
                        shell::CONTROL_HOVER_BG,
                    );
                }
                crate::icons::paint_clear_x_icon(
                    ui.painter(),
                    r.center(),
                    3.0,
                    if x_hovered { t.ink } else { t.muted },
                );
            }
        }
        let menu = rail_menu(
            ui,
            t,
            egui::Id::new(("mem_guard_menu", &g.id)),
            rect,
            &guard_menu_rows(g, past),
        );
        if let (Some(action), Some(m)) = (menu, g.memory.as_ref()) {
            match action {
                RailMenuAction::CopyAddress => ui.ctx().copy_text(format!("0x{:x}", m.addr)),
                RailMenuAction::CopyRange => ui.ctx().copy_text(range_text(m.addr, m.len)),
                RailMenuAction::GoTo => {
                    state.selection = MemorySelection::Guard(g.id.clone());
                    state.select_span(m.addr, m.len.min(1 << 20));
                }
                RailMenuAction::RemoveGuard => state.guard_removals.push(g.id.clone()),
                _ => {}
            }
        }
        if let Some(r) = x_rect {
            let x = ui.interact(r, ui.id().with(("mem_guard_x", &g.id)), Sense::click());
            if x.on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Remove guard")
                .clicked()
            {
                state.guard_removals.push(g.id.clone());
                continue;
            }
        }
        let mut tip = format!("{} ({}, {})\n{}", g.key, g.kind, g.author, g.text);
        if let Some(m) = g.memory.as_ref() {
            tip.push_str(&format!(
                "\n{} +{} B on {} ({})\n{}",
                format_addr_compact(m.addr),
                m.len,
                m.target_id,
                m.rule,
                if past {
                    "Past target: not shown on this target's bytes"
                } else {
                    "Click to jump"
                }
            ));
        }
        if resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip)
            .clicked()
        {
            state.selection = MemorySelection::Guard(g.id.clone());
            if let Some(m) = g.memory.as_ref().filter(|_| !past) {
                state.select_span(m.addr, m.len.min(1 << 20));
            }
        }
    }
}

/// Formats a guard row address without leading-zero padding so narrow past-target rows
/// keep meaningful digits visible instead of truncating to `0x0000...`.
pub fn format_guard_addr(addr: u64) -> String {
    format!("0x{addr:x}")
}

/// A memory guard bound to a target other than the one on screen (an earlier run's pid).
pub fn guard_is_past_target(g: &super::feed::MemoryGuardItem, current: Option<&str>) -> bool {
    g.memory
        .as_ref()
        .is_some_and(|m| current != Some(m.target_id.as_str()))
}

/// Paints `text` on one line, left-aligned and vertically centred in `band`, ending in an
/// ellipsis when it does not fit. The row's hover tooltip carries the full text.
fn paint_single_line(
    ui: &Ui,
    report: &mut MemoryLayoutReport,
    kind: &'static str,
    band: Rect,
    text: &str,
    font: egui::FontId,
    color: Color32,
) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(band.width().max(1.0));
    let galley = ui.fonts(|f| f.layout_job(job));
    let pos = Pos2::new(band.left(), band.center().y - galley.size().y * 0.5);
    report.rail_texts.push(RailText {
        kind,
        text: text.to_string(),
        band,
        painted: Rect::from_min_size(pos, galley.size()),
        rows: galley.rows.len(),
        elided: galley.elided,
    });
    ui.painter().with_clip_rect(band).galley(pos, galley, color);
}

fn paint_mini_tag(ui: &Ui, cy: f32, right_x: f32, text: &str, color: Color32) -> f32 {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), egui::FontId::monospace(9.5), color);
    let w = galley.size().x + 6.0;
    let tag_rect = Rect::from_min_size(Pos2::new(right_x - w, cy - 7.0), Vec2::new(w, 14.0));
    ui.painter().rect(
        tag_rect,
        CornerRadius::same(3),
        color.gamma_multiply(0.16),
        Stroke::new(1.0_f32, color.gamma_multiply(0.55)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        Pos2::new(tag_rect.left() + 3.0, cy - galley.size().y * 0.5),
        galley,
        color,
    );
    tag_rect.left() - 4.0
}

fn segment_activity(seg: &MemoryRegionItem) -> RegionActivity {
    if seg.rwx {
        RegionActivity::Rwx
    } else if seg.write_count > 0 {
        RegionActivity::Write
    } else if seg.bp_count > 0 {
        RegionActivity::Breakpoint
    } else if seg.read_count > 0 {
        RegionActivity::Read
    } else {
        RegionActivity::Untouched
    }
}

fn activity_bar_color(t: &Tokens, activity: RegionActivity) -> Color32 {
    match activity {
        RegionActivity::Rwx => t.danger,
        RegionActivity::Write => t.amber,
        RegionActivity::Breakpoint => t.purple,
        RegionActivity::Read => t.cyan,
        RegionActivity::Untouched => t.border.gamma_multiply(0.85),
    }
}

/// Size underline fill: neutral muted on untouched rows, and dimmed activity color on
/// touched rows so the 4 px left bar remains the stronger mark.
fn underline_fill_color(t: &Tokens, activity: RegionActivity) -> Color32 {
    match activity {
        RegionActivity::Untouched => t.muted.gamma_multiply(0.55),
        touched => activity_bar_color(t, touched).gamma_multiply(0.75),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underline_fill_is_neutral_when_untouched_and_activity_tinted_when_touched() {
        let t = Tokens::default();
        assert_eq!(
            underline_fill_color(&t, RegionActivity::Untouched),
            t.muted.gamma_multiply(0.55)
        );
        assert_eq!(
            underline_fill_color(&t, RegionActivity::Rwx),
            t.danger.gamma_multiply(0.75)
        );
        assert_eq!(
            underline_fill_color(&t, RegionActivity::Write),
            t.amber.gamma_multiply(0.75)
        );
        assert_eq!(
            underline_fill_color(&t, RegionActivity::Breakpoint),
            t.purple.gamma_multiply(0.75)
        );
        assert_eq!(
            underline_fill_color(&t, RegionActivity::Read),
            t.cyan.gamma_multiply(0.75)
        );
    }

    #[test]
    fn segment_activity_matches_group_priority_order() {
        let base = MemoryRegionItem {
            id: "r0".to_string(),
            start: 0x400000,
            end: 0x401000,
            size: 0x1000,
            perms: "r--p".to_string(),
            path: "bin".to_string(),
            offset: 0,
            group: "bin".to_string(),
            rwx: false,
            jit_like: false,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
        };
        assert_eq!(segment_activity(&base), RegionActivity::Untouched);

        let mut s = base.clone();
        s.read_count = 1;
        assert_eq!(segment_activity(&s), RegionActivity::Read);

        s.bp_count = 1;
        assert_eq!(segment_activity(&s), RegionActivity::Breakpoint);

        s.write_count = 1;
        assert_eq!(segment_activity(&s), RegionActivity::Write);

        s.rwx = true;
        assert_eq!(segment_activity(&s), RegionActivity::Rwx);
    }

    fn op(addr: Option<u64>, op_id: Option<&str>, rev: Option<u32>) -> MemoryOpItem {
        MemoryOpItem {
            key: "op-key".into(),
            kind: MemoryOpKind::Write,
            op_id: op_id.map(str::to_string),
            tool: "write_memory".into(),
            addr,
            len: addr.map(|_| 8),
            region_label: "[heap]".into(),
            summary: "write 8 B".into(),
            ir_node_id: None,
            cited_in_rev: rev,
            prov: None,
            target_pid: None,
        }
    }

    fn labels(rows: &[RailMenuRow]) -> Vec<&'static str> {
        rows.iter().map(|r| r.map_or("-", |(l, _)| l)).collect()
    }

    #[test]
    fn rail_menus_offer_only_what_the_row_can_serve() {
        assert_eq!(
            labels(&region_menu_rows()),
            ["Copy address", "Copy range", "-", "Go to", "Guard region"]
        );
        assert_eq!(
            labels(&op_menu_rows(&op(Some(0x4040c0), Some("op-0009"), Some(3)))),
            [
                "Copy address",
                "Copy range",
                "-",
                "Go to",
                "Show in Console",
                "Open in Review"
            ]
        );
        // No address: nothing to copy or go to, and no leading separator.
        assert_eq!(
            labels(&op_menu_rows(&op(None, Some("op-0009"), None))),
            ["Show in Console"]
        );
        assert!(op_menu_rows(&op(None, None, None)).is_empty());
        let guard = |memory: bool| super::super::feed::MemoryGuardItem {
            id: "c1".into(),
            key: "C1".into(),
            kind: "memory".into(),
            text: "keep len".into(),
            author: "human".into(),
            active: true,
            memory: memory.then(|| super::super::ledger::GuardRange {
                id: "c1".into(),
                target_id: "t1".into(),
                addr: 0x1000,
                len: 16,
                rule: "no_write".into(),
                kind: "memory".into(),
            }),
        };
        assert_eq!(
            labels(&guard_menu_rows(&guard(true), false)),
            ["Copy address", "Copy range", "-", "Go to", "Remove guard"]
        );
        assert_eq!(
            labels(&guard_menu_rows(&guard(true), true)),
            ["Copy address", "Copy range", "-", "Remove guard"],
            "a past-target guard has no bytes to go to"
        );
        assert!(guard_menu_rows(&guard(false), false).is_empty());
        assert_eq!(range_text(0x1000, 16), "0x1000-0x1010");
    }

    #[test]
    fn right_click_on_rail_rows_copies_guards_and_links_out() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let seg = MemoryRegionItem {
            id: "r0".into(),
            start: 0x400000,
            end: 0x401000,
            size: 0x1000,
            perms: "rw-p".into(),
            path: "bin".into(),
            offset: 0,
            group: "bin".into(),
            rwx: false,
            jit_like: false,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
        };
        let the_op = op(Some(0x400010), Some("op-0009"), Some(3));
        let mut state = MemoryViewState::default();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, state: &mut MemoryViewState| {
            let mut actions = Vec::new();
            let mut report = MemoryLayoutReport::default();
            frame_no += 1;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 300.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let col = ui.max_rect();
                        draw_region_segment_row(
                            ui,
                            &t,
                            &seg,
                            state,
                            220.0,
                            0x1000,
                            col,
                            &mut report,
                        );
                        draw_op_row(
                            ui,
                            &t,
                            &the_op,
                            state,
                            220.0,
                            col,
                            &mut report,
                            &mut actions,
                        );
                    });
                },
            );
            (out, actions)
        };
        let (out, _) = run(Vec::new(), &mut state);
        let text_at = |out: &egui::FullOutput, needle: &str| {
            out.shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text().contains(needle) => Some(ts.pos),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no {needle}"))
                + Vec2::new(4.0, 5.0)
        };
        let item_at = |out: &egui::FullOutput, label: &str| {
            let update = out.platform_output.accesskit_update.as_ref().unwrap();
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("menu misses {label}"));
            Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
        };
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
        let copied = |out: &egui::FullOutput| {
            out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
        };
        let mut pick = |row: Pos2, label: &str, state: &mut MemoryViewState| {
            // One frame: a headless hover shows the row tooltip at once, and its layer
            // would sit under the pointer by the time a later frame releases.
            // Park the pointer first so the last pick's tooltip is gone.
            for _ in 0..2 {
                run(
                    vec![egui::Event::PointerMoved(Pos2::new(290.0, 290.0))],
                    state,
                );
            }
            run(click(row, egui::PointerButton::Secondary).concat(), state);
            run(Vec::new(), state);
            let (out, _) = run(Vec::new(), state);
            let mut got = (None, Vec::new());
            for e in click(item_at(&out, label), egui::PointerButton::Primary) {
                let (out, actions) = run(e, state);
                got.0 = got.0.or(copied(&out));
                got.1.extend(actions);
            }
            got
        };
        let region_row = text_at(&out, "rw-p");
        let op_row = text_at(&out, "write 8 B");

        let (text, _) = pick(region_row, "Copy range", &mut state);
        assert_eq!(text.as_deref(), Some("0x400000-0x401000"));
        assert_eq!(
            state.selection,
            MemorySelection::None,
            "right-click selects nothing"
        );

        // Guard region selects the whole region and asks for the guard popup.
        pick(region_row, "Guard region", &mut state);
        assert!(state.guard_requested);
        assert_eq!(state.hex.selection(), Some((0x400000, 0x400fff)));

        let (_, actions) = pick(op_row, "Show in Console", &mut state);
        assert!(
            matches!(&actions[..], [MemoryAction::ShowInConsole { op_id, .. }] if op_id == "op-0009")
        );
        let (_, actions) = pick(op_row, "Open in Review", &mut state);
        assert!(matches!(
            &actions[..],
            [MemoryAction::OpenReviewRev { revision: 3, .. }]
        ));
    }

    #[test]
    fn format_guard_addr_drops_leading_zeros_for_narrow_past_target_rows() {
        assert_eq!(format_guard_addr(0x4040c0), "0x4040c0");
        assert_eq!(format_guard_addr(0x7fff_1234_5678), "0x7fff12345678");
        assert_eq!(format_guard_addr(0), "0x0");
    }
}
