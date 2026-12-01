// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic Change Story navigator (no file tree) and 6 px right-edge Change Ribbon minimap.

use crate::icons;
use crate::review::feed::FileChangeKind;
use crate::review::layout::{
    ChangeUnit, RibbonMark, CHANGE_RIBBON_WIDTH, CHANGE_STORY_DOCKED_MAX_ROWS,
};
use crate::shell::{
    ACCENT, ACCENT_HOVER, CONTROL_BG, CONTROL_BORDER, CONTROL_BORDER_HOVER, CONTROL_SELECTED_BG,
    INPUT_BG,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Painter, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};
use std::collections::HashSet;

/// Output signals from the Change Story navigator or Change Ribbon.
#[derive(Debug, Default)]
pub struct NavResponse {
    pub jump_to_unit: Option<String>,
    pub toggle_reviewed: Option<String>,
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
    reviewed_hunks: &HashSet<String>,
    compact: bool,
    docked_open: &mut bool,
) -> NavResponse {
    let mut resp = NavResponse::default();
    let reviewed_count = units
        .iter()
        .filter(|u| reviewed_hunks.contains(&u.id))
        .count();

    if compact {
        ui.horizontal(|ui| {
            let header = format!(
                "Change story - {} units ({reviewed_count}/{})",
                units.len(),
                units.len()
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
                ui.label(
                    RichText::new(format!("{reviewed_count}/{}", units.len()))
                        .monospace()
                        .size(10.5)
                        .color(t.muted),
                );
            });
        });
        ui.add_space(4.0);
    }

    let row_h = if compact { 24.0 } else { 30.0 };
    let max_h = if compact {
        (units.len().min(CHANGE_STORY_DOCKED_MAX_ROWS) as f32 * row_h).max(row_h)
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
                    compact,
                    row_h,
                    &mut resp,
                );
            }
        });

    resp
}

#[allow(clippy::too_many_arguments)]
fn draw_change_unit_row(
    ui: &mut Ui,
    t: &Tokens,
    unit: &ChangeUnit,
    is_active: bool,
    is_reviewed: bool,
    compact: bool,
    row_h: f32,
    out: &mut NavResponse,
) {
    let width = ui.available_width().max(120.0);
    let (rect, row_resp) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::click());
    if !ui.is_rect_visible(rect) {
        return;
    }

    let check_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 22.0, rect.center().y - 9.0),
        Vec2::new(18.0, 18.0),
    );
    let check_resp = ui.interact(
        check_rect,
        ui.id().with(("review_chk", &unit.id)),
        Sense::click(),
    );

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

    paint_reviewed_check(painter, check_rect, is_reviewed, check_resp.hovered());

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

    if check_resp.clicked() {
        out.toggle_reviewed = Some(unit.id.clone());
    } else if row_resp.clicked() {
        out.jump_to_unit = Some(unit.id.clone());
    }
    if row_resp.hovered() || check_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    row_resp.on_hover_text(format!(
        "{} ({})\n+{} -{}",
        unit.symbol, unit.file_path, unit.additions, unit.deletions
    ));
}

/// Kit checkbox look for the per-hunk "reviewed" mark: a 14 pt `INPUT_BG` box with the control
/// border at rest, violet fill and white check when reviewed. Centered in `hit_rect`.
pub(crate) fn paint_reviewed_check(
    painter: &Painter,
    hit_rect: Rect,
    reviewed: bool,
    hovered: bool,
) {
    let box_rect = Rect::from_center_size(hit_rect.center(), Vec2::splat(14.0));
    let radius = CornerRadius::same(4);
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

    fn painted_rects(reviewed: bool) -> Vec<egui::epaint::RectShape> {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let hit = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::splat(18.0));
                paint_reviewed_check(ui.painter(), hit, reviewed, false);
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
