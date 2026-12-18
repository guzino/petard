// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic Change Story navigator (no file tree) and 6 px right-edge Change Ribbon minimap.

use crate::icons;
use crate::review::feed::FileChangeKind;
use crate::review::layout::{
    ChangeUnit, RibbonMark, CHANGE_RIBBON_WIDTH, CHANGE_STORY_DOCKED_MAX_ROWS,
};
use crate::review::selection::{Checks, FROZEN_TIP};
use crate::shell::{
    ACCENT, ACCENT_HOVER, CONTROL_BG, CONTROL_BORDER, CONTROL_BORDER_HOVER, CONTROL_SELECTED_BG,
    INPUT_BG,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Painter, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};

/// Output signals from the Change Story navigator or Change Ribbon.
#[derive(Debug, Default)]
pub struct NavResponse {
    pub jump_to_unit: Option<String>,
    pub toggle_reviewed: Option<String>,
    /// All (`true`) or None in the header: check or uncheck every change (#986).
    pub select_all: Option<bool>,
    /// Row menu picks the app handles (open, reveal, attach).
    pub actions: Vec<crate::review::ReviewAction>,
}

/// What a Change Story row's right-click menu can do (#276).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowMenuAction {
    OpenFile,
    CopyPath,
    CopySymbol,
    ToggleReviewed,
    AttachToChat,
    ShowInExplorer,
}

/// The row menu as `(label, action, enabled)`, `None` for a separator. A deleted file has
/// nothing on disk to open or show.
fn row_menu_rows(
    unit: &ChangeUnit,
    reviewed: bool,
    checks_enabled: bool,
) -> Vec<Option<(&'static str, RowMenuAction, bool)>> {
    let on_disk = unit.change_kind != FileChangeKind::Deleted;
    // A whole-file unit is checked by its file id; without one it has no check (#986).
    let checkable = crate::review::selection::selectable(unit);
    vec![
        Some(("Open file", RowMenuAction::OpenFile, on_disk)),
        Some(("Show in Explorer", RowMenuAction::ShowInExplorer, on_disk)),
        None,
        Some(("Copy path", RowMenuAction::CopyPath, true)),
        Some(("Copy symbol", RowMenuAction::CopySymbol, true)),
        None,
        Some((
            if reviewed {
                "Deselect change"
            } else {
                "Select change"
            },
            RowMenuAction::ToggleReviewed,
            checkable && checks_enabled,
        )),
        Some(("Attach to Chat", RowMenuAction::AttachToChat, true)),
    ]
}

fn apply_row_menu(ui: &Ui, unit: &ChangeUnit, action: RowMenuAction, out: &mut NavResponse) {
    use crate::review::ReviewAction;
    match action {
        RowMenuAction::OpenFile => out.actions.push(ReviewAction::OpenFile {
            path: unit.file_path.clone(),
            line: unit.line,
        }),
        RowMenuAction::ShowInExplorer => {
            out.actions
                .push(ReviewAction::RevealFile(unit.file_path.clone()));
        }
        RowMenuAction::CopyPath => ui.ctx().copy_text(unit.file_path.clone()),
        RowMenuAction::CopySymbol => ui.ctx().copy_text(unit.symbol.clone()),
        RowMenuAction::ToggleReviewed => out.toggle_reviewed = Some(unit.id.clone()),
        RowMenuAction::AttachToChat => out
            .actions
            .push(ReviewAction::AttachFileToChat(unit.file_path.clone())),
    }
}

/// Paints the semantic Change Story list (`symbol @ basename`, `+A -D`, neutral muted dot for
/// modified / green added / red deleted, per-hunk reviewed checkmark).
///
/// - In `Expanded` mode (`compact == false`), renders as a full-height 220 px column.
/// - In `Docked` mode (`compact == true`), renders as a collapsible strip capped at 5 rows.
pub fn draw_change_story(
    ui: &mut Ui,
    t: &Tokens,
    units: &[ChangeUnit],
    active_unit_id: Option<&str>,
    reviewed_hunks: Checks<'_>,
    compact: bool,
    docked_open: &mut bool,
) -> NavResponse {
    let mut resp = NavResponse::default();
    // n/N: checked among the changes that have a check (#986), each id once, as the
    // confirmation counts them.
    let (reviewed_count, checkable) =
        crate::review::selection::checked_counts(units, reviewed_hunks.ids);

    if compact {
        ui.horizontal(|ui| {
            let header = format!(
                "Change story - {} units ({reviewed_count}/{checkable})",
                units.len(),
            );
            if crate::icons::disclosure_button(
                ui,
                *docked_open,
                RichText::new(header).size(11.0).color(t.muted).strong(),
                t.muted,
                t.ink,
            )
            .clicked()
            {
                *docked_open = !*docked_open;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                select_all_buttons(
                    ui,
                    t,
                    reviewed_count,
                    checkable,
                    reviewed_hunks.enabled,
                    &mut resp,
                );
            });
        });
        if !*docked_open {
            return resp;
        }
    } else {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("CHANGE STORY")
                    .strong()
                    .size(10.5)
                    .color(t.muted),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                select_all_buttons(
                    ui,
                    t,
                    reviewed_count,
                    checkable,
                    reviewed_hunks.enabled,
                    &mut resp,
                );
                ui.label(
                    RichText::new(format!("{reviewed_count}/{checkable}"))
                        .monospace()
                        .size(10.5)
                        .color(t.muted),
                )
                .on_hover_text("Checked changes: Discard selected and Accept selected act on them");
            });
        });
        ui.add_space(4.0);
    }

    let row_h = if compact { 24.0 } else { 30.0 };
    let max_h = if compact {
        // At most five rows, and never more than a third of the island: the diff below it
        // keeps its room on a short pane (#985 B1).
        let rows = units.len().min(CHANGE_STORY_DOCKED_MAX_ROWS) as f32 * row_h;
        rows.min(ui.available_height() / 3.0).max(row_h)
    } else {
        ui.available_height().max(row_h)
    };

    egui::ScrollArea::vertical()
        .id_salt(if compact {
            "review_story_docked"
        } else {
            "review_story_expanded"
        })
        .auto_shrink([false, compact])
        .max_height(max_h)
        // egui's default 64 pt floor would outgrow a short island.
        .min_scrolled_height(max_h.min(64.0))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for unit in units {
                let is_active = active_unit_id == Some(unit.id.as_str());
                let is_reviewed = reviewed_hunks.contains(&unit.id);
                draw_change_unit_row(
                    ui,
                    t,
                    unit,
                    is_active,
                    is_reviewed,
                    reviewed_hunks.enabled,
                    compact,
                    row_h,
                    &mut resp,
                );
            }
        });

    resp
}

/// `None` and `All` (right to left): uncheck or check every change (#986).
fn select_all_buttons(
    ui: &mut Ui,
    t: &Tokens,
    checked: usize,
    total: usize,
    enabled: bool,
    out: &mut NavResponse,
) {
    // Frozen, they say why (design guidelines §10).
    let tip = |live: &'static str| if enabled { live } else { FROZEN_TIP };
    if crate::shell::themed_ghost_button(ui, t, "None", enabled && checked > 0)
        .on_hover_text(tip("Uncheck every change"))
        .clicked()
    {
        out.select_all = Some(false);
    }
    if crate::shell::themed_ghost_button(ui, t, "All", enabled && checked < total)
        .on_hover_text(tip("Check every change"))
        .clicked()
    {
        out.select_all = Some(true);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_change_unit_row(
    ui: &mut Ui,
    t: &Tokens,
    unit: &ChangeUnit,
    is_active: bool,
    is_reviewed: bool,
    checks_enabled: bool,
    compact: bool,
    row_h: f32,
    out: &mut NavResponse,
) {
    let width = ui.available_width().max(120.0);
    let (rect, row_resp) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::click());
    crate::shell::paint_row_focus(ui, &row_resp);
    if !ui.is_rect_visible(rect) {
        return;
    }

    let check_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 22.0, rect.center().y - 9.0),
        Vec2::new(18.0, 18.0),
    );
    let checkable = unit.hunk_idx.is_some();
    let mut check_resp = ui.interact(
        check_rect,
        ui.id().with(("review_chk", &unit.id)),
        if checkable && checks_enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if checkable && !checks_enabled {
        check_resp = check_resp.on_hover_text(FROZEN_TIP);
    }
    if checkable {
        check_resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Checkbox,
                checks_enabled,
                is_reviewed,
                format!("Check {}", unit.symbol),
            )
        });
    }

    let painter = ui.painter();
    if is_active {
        painter.rect_filled(rect, 0.0, CONTROL_SELECTED_BG);
        painter.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())),
            0.0,
            ACCENT,
        );
    } else if row_resp.hovered() {
        painter.rect_filled(rect, 0.0, CONTROL_BG);
    }

    // Status dot: green added, red deleted, neutral muted hollow ring for modified/renamed.
    let dot_center = Pos2::new(rect.left() + 11.0, rect.center().y);
    match unit.change_kind {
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

    if checkable {
        paint_reviewed_check(
            painter,
            check_rect,
            is_reviewed,
            checks_enabled && check_resp.hovered(),
            checks_enabled,
        );
    }

    // Stats `+A -D` or binary/large badge just left of checkmark.
    let stats_right = check_rect.left() - 5.0;
    let stats_x = if unit.is_binary {
        let g = painter.layout_no_wrap("bin".into(), FontId::monospace(10.0), t.muted);
        let x = stats_right - g.size().x;
        painter.galley(Pos2::new(x, rect.center().y - g.size().y * 0.5), g, t.muted);
        x
    } else if unit.too_large {
        let g = painter.layout_no_wrap("large".into(), FontId::monospace(10.0), t.muted);
        let x = stats_right - g.size().x;
        painter.galley(Pos2::new(x, rect.center().y - g.size().y * 0.5), g, t.muted);
        x
    } else {
        let del_str = if unit.deletions > 0 {
            format!("-{}", unit.deletions)
        } else {
            String::new()
        };
        let add_str = if unit.additions > 0 {
            format!("+{}", unit.additions)
        } else {
            String::new()
        };
        let mut cursor_x = stats_right;
        if !del_str.is_empty() {
            let g = painter.layout_no_wrap(del_str, FontId::monospace(10.5), t.danger);
            cursor_x -= g.size().x;
            painter.galley(
                Pos2::new(cursor_x, rect.center().y - g.size().y * 0.5),
                g,
                t.danger,
            );
            cursor_x -= 4.0;
        }
        if !add_str.is_empty() {
            let g = painter.layout_no_wrap(add_str, FontId::monospace(10.5), t.ok);
            cursor_x -= g.size().x;
            painter.galley(
                Pos2::new(cursor_x, rect.center().y - g.size().y * 0.5),
                g,
                t.ok,
            );
            cursor_x -= 4.0;
        }
        cursor_x
    };

    // Label: `symbol @ basename` clipped cleanly before stats.
    let label_left = rect.left() + 21.0;
    let label_max_w = (stats_x - label_left - 4.0).max(20.0);
    let label_clip = Rect::from_min_max(
        Pos2::new(label_left, rect.top()),
        Pos2::new(label_left + label_max_w, rect.bottom()),
    );
    let clipped = painter.with_clip_rect(label_clip);
    let sym_color = if is_reviewed {
        t.muted
    } else if is_active {
        Color32::WHITE
    } else {
        t.ink
    };

    if compact {
        let text = if unit.symbol == unit.basename {
            unit.basename.clone()
        } else {
            format!("{} @ {}", unit.symbol, unit.basename)
        };
        let g = clipped.layout_no_wrap(text, FontId::proportional(11.5), sym_color);
        clipped.galley(
            Pos2::new(label_left, rect.center().y - g.size().y * 0.5),
            g,
            sym_color,
        );
    } else {
        let sym_g =
            clipped.layout_no_wrap(unit.symbol.clone(), FontId::proportional(11.5), sym_color);
        let top_y = rect.top() + 3.0;
        clipped.galley(Pos2::new(label_left, top_y), sym_g, sym_color);
        let file_g =
            clipped.layout_no_wrap(unit.basename.clone(), FontId::monospace(10.0), t.muted);
        clipped.galley(Pos2::new(label_left, top_y + 13.5), file_g, t.muted);
    }

    if checks_enabled && check_resp.clicked() {
        out.toggle_reviewed = Some(unit.id.clone());
    } else if row_resp.clicked() {
        out.jump_to_unit = Some(unit.id.clone());
    }
    // Right-click: the shared region menu, so the row and its checkbox keep their clicks.
    let mut picked = None;
    crate::shell::themed_region_menu(
        ui,
        egui::Id::new(("review_row_menu", &unit.id)),
        rect,
        |ui| {
            for row in row_menu_rows(unit, is_reviewed, checks_enabled) {
                match row {
                    Some((label, action, enabled)) => {
                        let item = crate::shell::MenuItem::new(label).enabled(enabled);
                        if crate::shell::themed_menu_item(ui, t, item) {
                            picked = Some(action);
                        }
                    }
                    None => crate::shell::themed_menu_separator(ui),
                }
            }
            picked.is_some()
        },
    );
    if let Some(action) = picked {
        apply_row_menu(ui, unit, action, out);
    }
    if row_resp.hovered() || (checkable && checks_enabled && check_resp.hovered()) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    row_resp.on_hover_text(format!(
        "{} ({})\n+{} -{}",
        unit.symbol, unit.file_path, unit.additions, unit.deletions
    ));
}

/// Kit checkbox look for the per-hunk "reviewed" mark: a 14 pt `INPUT_BG` box with the control
/// border at rest, violet fill and white check when reviewed. Centered in `hit_rect`.
/// Disabled (`enabled == false`, a confirmation is open), it takes the kit's disabled
/// colours: a dimmed violet with a muted check, or `CONTROL_DISABLED_BG` with the full
/// `CONTROL_BORDER` (design guidelines §4).
pub(crate) fn paint_reviewed_check(
    painter: &Painter,
    hit_rect: Rect,
    reviewed: bool,
    hovered: bool,
    enabled: bool,
) {
    let box_rect = Rect::from_center_size(hit_rect.center(), Vec2::splat(14.0));
    let radius = CornerRadius::same(4);
    if !enabled {
        if reviewed {
            painter.rect_filled(box_rect, radius, ACCENT.gamma_multiply(0.22));
            icons::paint_check_icon(
                painter,
                box_rect.center(),
                Color32::WHITE.gamma_multiply(0.45),
            );
        } else {
            painter.rect_filled(box_rect, radius, crate::shell::CONTROL_DISABLED_BG);
            painter.rect_stroke(
                box_rect,
                radius,
                Stroke::new(1.0_f32, CONTROL_BORDER),
                StrokeKind::Inside,
            );
        }
        return;
    }
    if reviewed {
        let fill = if hovered { ACCENT_HOVER } else { ACCENT };
        painter.rect_filled(box_rect, radius, fill);
        icons::paint_check_icon(painter, box_rect.center(), Color32::WHITE);
    } else {
        painter.rect_filled(box_rect, radius, INPUT_BG);
        let border = if hovered {
            CONTROL_BORDER_HOVER
        } else {
            CONTROL_BORDER
        };
        painter.rect_stroke(
            box_rect,
            radius,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
    }
}

/// Paints the `6 px` vertical Change Ribbon minimap on the right edge of the diff viewport.
/// Green/red marks show hunk distribution; active hunk is the violet accent; clicking jumps straight to it.
pub fn draw_change_ribbon(
    ui: &mut Ui,
    t: &Tokens,
    marks: &[RibbonMark],
    active_unit_id: Option<&str>,
    viewport_frac: (f32, f32),
) -> Option<String> {
    let height = ui.available_height().max(40.0);
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(CHANGE_RIBBON_WIDTH, height),
        Sense::click_and_drag(),
    );
    if !ui.is_rect_visible(rect) {
        return None;
    }

    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, t.bg_panel);

    // Subtle viewport window indicator.
    let (v0, v1) = (
        viewport_frac.0.clamp(0.0, 1.0),
        viewport_frac.1.clamp(0.0, 1.0),
    );
    if v1 > v0 {
        let thumb = Rect::from_min_max(
            Pos2::new(rect.left(), rect.top() + v0 * rect.height()),
            Pos2::new(rect.right(), rect.top() + v1 * rect.height()),
        );
        painter.rect_filled(thumb, 0.0, t.ink.gamma_multiply(0.10));
    }

    for m in marks {
        let y0 = rect.top() + m.y_frac * rect.height();
        let h = (m.h_frac * rect.height()).max(3.0);
        let mark_rect = Rect::from_min_max(
            Pos2::new(rect.left() + 1.0, y0),
            Pos2::new(rect.right() - 1.0, (y0 + h).min(rect.bottom())),
        );
        let is_active = active_unit_id == Some(m.unit_id.as_str());
        if is_active {
            painter.rect_filled(mark_rect, 1.0, ACCENT);
        } else if m.additions > 0 && m.deletions > 0 {
            let mid_x = mark_rect.center().x;
            painter.rect_filled(
                Rect::from_min_max(mark_rect.min, Pos2::new(mid_x, mark_rect.max.y)),
                0.0,
                t.danger.gamma_multiply(0.85),
            );
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(mid_x, mark_rect.min.y), mark_rect.max),
                0.0,
                t.ok.gamma_multiply(0.85),
            );
        } else if m.deletions > 0 {
            painter.rect_filled(mark_rect, 0.0, t.danger.gamma_multiply(0.85));
        } else {
            painter.rect_filled(mark_rect, 0.0, t.ok.gamma_multiply(0.85));
        }
    }

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if (resp.clicked() || resp.dragged()) && !marks.is_empty() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let click_frac = ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
            let best = marks.iter().min_by(|a, b| {
                let da = ((a.y_frac + a.h_frac * 0.5) - click_frac).abs();
                let db = ((b.y_frac + b.h_frac * 0.5) - click_frac).abs();
                da.total_cmp(&db)
            });
            return best.map(|m| m.unit_id.clone());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn painted_rects(reviewed: bool) -> Vec<egui::epaint::RectShape> {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let hit = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::splat(18.0));
                paint_reviewed_check(ui.painter(), hit, reviewed, false, true);
            });
        });
        out.shapes
            .into_iter()
            .filter_map(|c| match c.shape {
                egui::epaint::Shape::Rect(rs) => Some(rs),
                _ => None,
            })
            .collect()
    }

    /// #986 polish 2: a disabled unchecked box keeps the full `CONTROL_BORDER` (design
    /// guidelines §4) on `CONTROL_DISABLED_BG`; only the fill says it is disabled.
    #[test]
    fn a_disabled_unchecked_box_keeps_the_full_control_border() {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let hit = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::splat(18.0));
                paint_reviewed_check(ui.painter(), hit, false, false, false);
            });
        });
        let rects: Vec<_> = out
            .shapes
            .into_iter()
            .filter_map(|c| match c.shape {
                egui::epaint::Shape::Rect(rs) => Some(rs),
                _ => None,
            })
            .collect();
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == crate::shell::CONTROL_DISABLED_BG),
            "{rects:?}"
        );
        assert!(
            rects
                .iter()
                .any(|rs| rs.stroke.color == CONTROL_BORDER && rs.stroke.width == 1.0),
            "the border stays CONTROL_BORDER: {rects:?}"
        );
    }

    /// #986 polish 2: frozen, All, None and the change checks say why on hover (design
    /// guidelines §10): "Confirm or cancel the open confirmation first".
    #[test]
    fn frozen_checks_and_all_none_say_why() {
        let t = Tokens::default();
        let units = vec![
            unit("a", "src/a.c", FileChangeKind::Modified),
            unit("b", "src/b.c", FileChangeKind::Modified),
        ];
        let reviewed: HashSet<String> = ["a".to_string()].into();
        // The text a hover at `at` shows, after a few frames with no tooltip delay.
        let tip_at = |enabled: bool, at: Option<Pos2>| -> (Vec<String>, Vec<(String, Pos2)>) {
            let ctx = egui::Context::default();
            ctx.style_mut(|s| s.interaction.tooltip_delay = 0.0);
            let mut open = true;
            let mut texts = Vec::new();
            let mut labels = Vec::new();
            for frame in 0..4 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                        time: Some(frame as f64 * 0.5),
                        events: at
                            .map(|p| vec![egui::Event::PointerMoved(p)])
                            .unwrap_or_default(),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            draw_change_story(
                                ui,
                                &t,
                                &units,
                                None,
                                Checks::new(&reviewed, enabled),
                                false,
                                &mut open,
                            );
                        });
                    },
                );
                texts.clear();
                labels.clear();
                for c in &out.shapes {
                    if let egui::Shape::Text(ts) = &c.shape {
                        texts.push(ts.galley.text().to_string());
                        labels.push((ts.galley.text().to_string(), ts.pos));
                    }
                }
            }
            (texts, labels)
        };
        let (_, labels) = tip_at(false, None);
        let all = labels
            .iter()
            .find(|(l, _)| l == "All")
            .map(|(_, p)| *p + Vec2::new(4.0, 6.0))
            .expect("All is painted");
        let row_b = labels
            .iter()
            .find(|(l, _)| l == "b_fn")
            .map(|(_, p)| *p)
            .expect("row b is painted");
        // The check sits at the row's right edge, 22 pt in, centred on the row.
        let check_b = Pos2::new(400.0 - 8.0 - 22.0 + 9.0, row_b.y + 6.0);
        for (what, at) in [("All", all), ("check", check_b)] {
            let (frozen, _) = tip_at(false, Some(at));
            assert!(
                frozen.iter().any(|t| t == FROZEN_TIP),
                "{what}: frozen says why; painted {frozen:?}"
            );
            let (live, _) = tip_at(true, Some(at));
            assert!(
                !live.iter().any(|t| t == FROZEN_TIP),
                "{what}: live does not; painted {live:?}"
            );
        }
    }

    fn unit(id: &str, path: &str, kind: FileChangeKind) -> ChangeUnit {
        ChangeUnit {
            id: id.into(),
            file_idx: 0,
            hunk_idx: Some(0),
            file_path: path.into(),
            basename: path.rsplit('/').next().unwrap().into(),
            symbol: format!("{id}_fn"),
            change_kind: kind,
            category: crate::review::layout::FileCategory::Source,
            additions: 2,
            deletions: 1,
            is_binary: false,
            too_large: false,
            line: Some(42),
        }
    }

    #[test]
    fn row_menu_disables_disk_actions_for_deleted_files() {
        let labels = |u: &ChangeUnit, reviewed| -> Vec<(String, bool)> {
            row_menu_rows(u, reviewed, true)
                .into_iter()
                .flatten()
                .map(|(l, _, on)| (l.to_string(), on))
                .collect()
        };
        let live = labels(&unit("a", "src/a.c", FileChangeKind::Modified), false);
        assert_eq!(
            live.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
            [
                "Open file",
                "Show in Explorer",
                "Copy path",
                "Copy symbol",
                "Select change",
                "Attach to Chat"
            ]
        );
        assert!(live.iter().all(|(_, on)| *on));
        let gone = labels(&unit("b", "src/b.c", FileChangeKind::Deleted), true);
        assert_eq!(gone[0], ("Open file".to_string(), false));
        assert_eq!(gone[1], ("Show in Explorer".to_string(), false));
        assert_eq!(gone[4], ("Deselect change".to_string(), true));
    }

    /// #986 polish: while a confirmation freezes the checks, the change story draws them,
    /// All and None disabled (the kit's disabled state), and a click on a check changes
    /// nothing. Enabled again, they are live.
    #[test]
    fn frozen_checks_are_drawn_disabled() {
        use egui::accesskit::Role;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let units = vec![
            unit("a", "src/a.c", FileChangeKind::Modified),
            unit("b", "src/b.c", FileChangeKind::Modified),
        ];
        let reviewed: HashSet<String> = ["a".to_string()].into();
        let mut open = true;
        let mut run = |enabled: bool, events: Vec<egui::Event>| {
            let mut nav = NavResponse::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        nav = draw_change_story(
                            ui,
                            &t,
                            &units,
                            None,
                            Checks::new(&reviewed, enabled),
                            false,
                            &mut open,
                        );
                    });
                },
            );
            (out, nav)
        };
        for enabled in [false, true] {
            let (out, _) = run(enabled, Vec::new());
            let update = out.platform_output.accesskit_update.expect("accesskit");
            let nodes: Vec<_> = update.nodes.iter().map(|(_, n)| n).collect();
            let checks: Vec<_> = nodes
                .iter()
                .filter(|n| n.role() == Role::CheckBox)
                .collect();
            assert_eq!(checks.len(), 2, "enabled={enabled}");
            assert!(
                checks.iter().all(|n| n.is_disabled() != enabled),
                "enabled={enabled}: the checks say so"
            );
            for name in ["All", "None"] {
                let b = nodes
                    .iter()
                    .find(|n| n.label() == Some(name))
                    .unwrap_or_else(|| panic!("{name}"));
                assert_eq!(b.is_disabled(), !enabled, "{name} enabled={enabled}");
            }
        }
        // A click on a frozen check is not a toggle.
        let (out, _) = run(false, Vec::new());
        let check_b = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(rs) if rs.rect.width() == 14.0 => Some(rs.rect.center()),
                _ => None,
            })
            .nth(1)
            .expect("the second check is painted");
        let click = |pressed| egui::Event::PointerButton {
            pos: check_b,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(false, vec![egui::Event::PointerMoved(check_b)]);
        let (_, nav) = run(false, vec![click(true), click(false)]);
        assert!(nav.toggle_reviewed.is_none(), "a frozen check toggled");
        run(true, vec![egui::Event::PointerMoved(check_b)]);
        let (_, nav) = run(true, vec![click(true), click(false)]);
        assert_eq!(
            nav.toggle_reviewed.as_deref(),
            Some("b"),
            "a live check toggles"
        );
    }

    #[test]
    fn right_click_on_a_change_row_opens_its_menu_without_jumping() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let units = vec![
            unit("a", "src/a.c", FileChangeKind::Modified),
            unit("b", "src/b.c", FileChangeKind::Modified),
        ];
        let reviewed = HashSet::new();
        let mut open = true;
        let mut run = |events: Vec<egui::Event>| {
            let mut nav = NavResponse::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        nav = draw_change_story(
                            ui,
                            &t,
                            &units,
                            None,
                            Checks::new(&reviewed, true),
                            false,
                            &mut open,
                        );
                    });
                },
            );
            (out, nav)
        };
        let (out, _) = run(Vec::new());
        let row_b = out
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if ts.galley.text() == "b_fn" => Some(ts.pos),
                _ => None,
            })
            .expect("row b painted")
            + Vec2::new(10.0, 6.0);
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
        let mut jumped = false;
        for e in click(row_b, egui::PointerButton::Secondary) {
            jumped |= run(e).1.jump_to_unit.is_some();
        }
        run(Vec::new());
        let (out, _) = run(Vec::new());
        assert!(!jumped, "right-click does not jump");
        let item = |label: &str| {
            let update = out.platform_output.accesskit_update.as_ref().unwrap();
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("menu misses {label}"));
            Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
        };
        let open_at = item("Open file");
        let mut actions = Vec::new();
        for e in click(open_at, egui::PointerButton::Primary) {
            actions.extend(run(e).1.actions);
        }
        assert!(
            matches!(&actions[..], [crate::review::ReviewAction::OpenFile { path, line: Some(42) }]
                if path == "src/b.c"),
            "{actions:?}"
        );
    }

    #[test]
    fn reviewed_check_uses_kit_checkbox_look() {
        let open = painted_rects(false);
        let body = open
            .iter()
            .find(|rs| rs.fill == INPUT_BG)
            .expect("unreviewed box sits on INPUT_BG");
        assert!((body.rect.width() - 14.0).abs() < 0.01);
        assert!(open
            .iter()
            .any(|rs| rs.rect == body.rect && rs.stroke.color == CONTROL_BORDER));

        let done = painted_rects(true);
        assert!(done.iter().any(|rs| rs.fill == ACCENT));
        assert!(!done.iter().any(|rs| rs.fill == INPUT_BG));
    }
}
