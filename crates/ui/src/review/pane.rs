// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Three-mode expandable Human Review shell (`Collapsed` 40 px, `Docked` 390 px, `Expanded` 68%)
//! with 180 ms preset animation, custom drag/double-click splitter, narrow drawer fallback,
//! header switches, provenance & accountability chrome, sticky Steer Bar, and scoped shortcuts.

use crate::icons;
use crate::review::chrome::{draw_accountability_strip, draw_provenance_header};
use crate::review::diff_view::{draw_ir_diff_tab, draw_source_diff, FoldExpandRequest};
use crate::review::feed::{
    fetch_context_lines_async, DiffScope, ProjectionStatus, ProjectionViewDto, ReviewFeedState,
};
use crate::review::layout::{
    build_change_units, is_drawer_mode, max_side_panel_width, resolve_diff_layout,
    target_panel_width, CHANGE_STORY_EXPANDED_WIDTH, COLLAPSED_WIDTH, DOCKED_MAX_WIDTH,
    DOCKED_MIN_WIDTH, MODE_ANIMATION_SECS,
};
use crate::review::navigator::draw_change_story;
use crate::review::steer::{draw_steer_bar, handle_review_shortcuts};
use crate::review::{DiffLayoutPref, ReviewAction, ReviewMode, ReviewTab, ReviewViewState};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Layout, Order, Pos2,
    Rect, RichText, Sense, Stroke, Ui, Vec2,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOP_BAR_HEIGHT: f32 = 52.0;
const FOOTER_HEIGHT: f32 = 56.0;

/// Renders the right-hand Human Review shell (`Collapsed` | `Docked` | `Expanded`), handling
/// narrow-window overlay drawer fallback (`< 900 px`), animated preset transitions, splitter
/// dragging, diff exploration, accountability strip, sticky steer bar, and scoped shortcuts.
/// Never reads or mutates IR Graph selection state (PR #62 check #27).
pub fn show_review_panel(
    ctx: &egui::Context,
    t: &Tokens,
    nav_width: f32,
    live_target_attached: bool,
    state: &mut ReviewViewState,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
) -> Vec<ReviewAction> {
    state.drain_context_results();
    state.drain_action_results(ctx);

    let projection = feed_slot.lock().ok().and_then(|g| g.projection.clone());
    state.sync_projection_pulse(projection.as_ref());

    // Scoped keyboard shortcuts run before CentralPanel so `Esc` consumed inside Review never
    // leaks to IR Graph, and shortcuts only fire when Review is hovered/focused.
    let units_for_keys = projection
        .as_ref()
        .map(|p| build_change_units(&p.files))
        .unwrap_or_default();
    handle_review_shortcuts(ctx, state, &units_for_keys);

    let screen = ctx.screen_rect();
    let window_w = screen.width();
    let drawer = is_drawer_mode(window_w, state.mode);
    let mut actions = Vec::new();

    if drawer {
        draw_drawer_overlay(
            ctx,
            t,
            screen,
            live_target_attached,
            state,
            feed_slot,
            projection.as_ref(),
            &mut actions,
        );
        return actions;
    }

    let target_w = target_panel_width(
        state.mode,
        state.docked_width,
        state.expanded_width,
        window_w,
        nav_width,
    );
    let anim_secs = if state.dragging_splitter {
        0.0
    } else {
        MODE_ANIMATION_SECS
    };
    let panel_w = ctx.animate_value_with_time(Id::new("review_panel_width"), target_w, anim_secs);

    let bg = if state.mode == ReviewMode::Collapsed {
        t.bg_panel
    } else {
        t.bg_deep
    };
    let margin = if state.mode == ReviewMode::Collapsed {
        egui::Margin::same(0)
    } else {
        egui::Margin::symmetric(10, 8)
    };

    let resp = egui::SidePanel::right("review")
        .exact_width(panel_w)
        .resizable(false)
        .frame(Frame::NONE.fill(bg).inner_margin(margin))
        .show(ctx, |ui| {
            if state.mode == ReviewMode::Collapsed {
                draw_collapsed_strip(ui, ctx, t, state, projection.as_ref());
            } else {
                draw_open_review_body(
                    ui,
                    t,
                    live_target_attached,
                    state,
                    feed_slot,
                    projection.as_ref(),
                    &mut actions,
                );
            }
        });

    let rect = resp.response.rect;
    state.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));

    // Quiet 1 px left hairline separating Human Review from the center canvas.
    ctx.layer_painter(resp.response.layer_id).line_segment(
        [
            Pos2::new(rect.left() + 0.5, rect.top()),
            Pos2::new(rect.left() + 0.5, rect.bottom()),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );

    if state.mode != ReviewMode::Collapsed {
        handle_splitter(ctx, rect, window_w, nav_width, state);
    } else {
        state.dragging_splitter = false;
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn draw_drawer_overlay(
    ctx: &egui::Context,
    t: &Tokens,
    screen: Rect,
    live_target_attached: bool,
    state: &mut ReviewViewState,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    projection: Option<&ProjectionViewDto>,
    actions: &mut Vec<ReviewAction>,
) {
    let drawer_w = target_panel_width(
        state.mode,
        state.docked_width,
        state.expanded_width,
        screen.width(),
        0.0,
    );
    let body_top = screen.top() + TOP_BAR_HEIGHT;
    let body_bottom = (screen.bottom() - FOOTER_HEIGHT).max(body_top + 120.0);
    let body_h = body_bottom - body_top;

    // Scrim covering the left portion behind the drawer; clicking collapses back to 40 px strip.
    let scrim_rect = Rect::from_min_max(
        Pos2::new(screen.left(), body_top),
        Pos2::new((screen.right() - drawer_w).max(screen.left()), body_bottom),
    );
    egui::Area::new(Id::new("review_drawer_scrim"))
        .order(Order::Foreground)
        .fixed_pos(scrim_rect.min)
        .show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(scrim_rect.size(), Sense::click());
            ui.painter()
                .rect_filled(r, 0.0, Color32::from_black_alpha(110));
            if resp.clicked() {
                state.collapse();
            }
        });

    let drawer_pos = Pos2::new(screen.right() - drawer_w, body_top);
    let area_resp = egui::Area::new(Id::new("review_drawer_panel"))
        .order(Order::Foreground)
        .fixed_pos(drawer_pos)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(t.bg_deep)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width((drawer_w - 20.0).max(200.0));
                    ui.set_height((body_h - 16.0).max(120.0));
                    draw_open_review_body(
                        ui,
                        t,
                        live_target_attached,
                        state,
                        feed_slot,
                        projection,
                        actions,
                    );
                });
        });

    let rect = area_resp.response.rect;
    ctx.layer_painter(area_resp.response.layer_id).line_segment(
        [
            Pos2::new(rect.left() + 0.5, rect.top()),
            Pos2::new(rect.left() + 0.5, rect.bottom()),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.65)),
    );
    state.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));
}

fn handle_splitter(
    ctx: &egui::Context,
    panel_rect: Rect,
    window_w: f32,
    nav_width: f32,
    state: &mut ReviewViewState,
) {
    let splitter_rect = Rect::from_min_max(
        Pos2::new(panel_rect.left() - 3.0, panel_rect.top()),
        Pos2::new(panel_rect.left() + 3.0, panel_rect.bottom()),
    );
    let resp = egui::Area::new(Id::new("review_splitter_overlay"))
        .order(Order::Foreground)
        .fixed_pos(splitter_rect.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.allocate_exact_size(splitter_rect.size(), Sense::click_and_drag())
                .1
        })
        .inner;

    if resp.hovered() || resp.dragged() {
        ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
        ctx.layer_painter(egui::LayerId::new(
            Order::Foreground,
            Id::new("review_splitter_paint"),
        ))
        .line_segment(
            [
                Pos2::new(panel_rect.left() + 0.5, panel_rect.top()),
                Pos2::new(panel_rect.left() + 0.5, panel_rect.bottom()),
            ],
            Stroke::new(2.0_f32, t_purple_subtle()),
        );
    }

    if resp.double_clicked() {
        state.toggle_docked_expanded();
        state.dragging_splitter = false;
        return;
    }

    if resp.dragged() {
        state.dragging_splitter = true;
        let dx = -resp.drag_delta().x;
        let cap = max_side_panel_width(window_w, nav_width);
        match state.mode {
            ReviewMode::Docked => {
                let upper = DOCKED_MAX_WIDTH.min(cap);
                let lower = DOCKED_MIN_WIDTH.min(upper);
                state.docked_width = (state.docked_width + dx).clamp(lower, upper);
            }
            ReviewMode::Expanded => {
                let current = state
                    .expanded_width
                    .unwrap_or(panel_rect.width())
                    .clamp(DOCKED_MIN_WIDTH.min(cap), cap);
                state.expanded_width = Some((current + dx).clamp(DOCKED_MIN_WIDTH.min(cap), cap));
            }
            ReviewMode::Collapsed => {}
        }
    } else if state.dragging_splitter {
        state.dragging_splitter = false;
    }
}

fn t_purple_subtle() -> Color32 {
    Color32::from_rgb(0x7C, 0x5C, 0xFF).gamma_multiply(0.75)
}

fn draw_collapsed_strip(
    ui: &mut Ui,
    ctx: &egui::Context,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
) {
    let avail = ui.available_size();
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(COLLAPSED_WIDTH, avail.y.max(80.0)),
        Sense::click(),
    );
    let painter = ui.painter();

    if resp.hovered() {
        painter.rect_filled(rect, 0.0, t.bg_elevated.gamma_multiply(0.7));
        ctx.set_cursor_icon(CursorIcon::PointingHand);
    }

    let cx = rect.center().x;

    // Top expand chevron.
    painter.text(
        Pos2::new(cx, rect.top() + 20.0),
        Align2::CENTER_CENTER,
        icons::CHEVRON_LEFT,
        FontId::proportional(18.0),
        if resp.hovered() { t.ink } else { t.muted },
    );

    // Status dot with soft pulse on unseen Proposed revision (never forces open).
    let status_dot_pos = Pos2::new(cx, rect.top() + 48.0);
    let status = projection
        .map(|p| p.status)
        .unwrap_or(ProjectionStatus::Idle);
    let dot_color = status_color(t, status);

    if state.unseen_proposed_pulse {
        let phase = (ctx.input(|i| i.time) * 3.2).sin() as f32 * 0.5 + 0.5;
        let halo_r = 5.0 + phase * 4.5;
        let halo_alpha = 0.45 * (1.0 - phase * 0.65);
        painter.circle_stroke(
            status_dot_pos,
            halo_r,
            Stroke::new(1.5_f32, t.purple.gamma_multiply(halo_alpha)),
        );
        ctx.request_repaint_after(Duration::from_millis(60));
    }
    painter.circle_filled(status_dot_pos, 4.0, dot_color);

    // `+A` / `-D` mono 11 counters.
    let (adds, dels) = projection
        .map(|p| (p.stats.additions, p.stats.deletions))
        .unwrap_or((0, 0));
    painter.text(
        Pos2::new(cx, rect.top() + 76.0),
        Align2::CENTER_CENTER,
        format!("+{adds}"),
        FontId::monospace(10.5),
        if adds > 0 { t.ok } else { t.muted },
    );
    painter.text(
        Pos2::new(cx, rect.top() + 92.0),
        Align2::CENTER_CENTER,
        format!("-{dels}"),
        FontId::monospace(10.5),
        if dels > 0 { t.danger } else { t.muted },
    );

    // Test summary dot.
    let test_dot_pos = Pos2::new(cx, rect.top() + 122.0);
    let test_color = match projection {
        None => t.muted.gamma_multiply(0.5),
        Some(p) if p.tests.is_empty() => t.muted.gamma_multiply(0.5),
        Some(p) if p.tests.iter().any(|x| x.result == "fail") => t.danger,
        Some(p) if p.tests.iter().all(|x| x.stale) => t.amber,
        Some(_) => t.ok,
    };
    painter.circle_filled(test_dot_pos, 3.5, test_color);

    // Constraint count badge.
    let active_constraints = projection
        .map(|p| p.constraints.iter().filter(|c| c.active).count())
        .unwrap_or(0);
    let badge_rect =
        Rect::from_center_size(Pos2::new(cx, rect.top() + 150.0), Vec2::new(24.0, 18.0));
    painter.rect_stroke(
        badge_rect,
        4.0,
        Stroke::new(1.0_f32, t.border),
        egui::StrokeKind::Inside,
    );
    painter.text(
        badge_rect.center(),
        Align2::CENTER_CENTER,
        active_constraints.to_string(),
        FontId::monospace(10.5),
        if active_constraints > 0 {
            t.cyan
        } else {
            t.muted
        },
    );

    if resp.clicked() {
        state.reopen_from_collapsed();
    }
    resp.on_hover_text(format!(
        "Expand Human Review ({} · +{adds} -{dels} · {active_constraints} constraints)",
        status_label(status)
    ));
}

fn draw_open_review_body(
    ui: &mut Ui,
    t: &Tokens,
    live_target_attached: bool,
    state: &mut ReviewViewState,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    projection: Option<&ProjectionViewDto>,
    actions: &mut Vec<ReviewAction>,
) {
    let pane_inner_w = ui.available_width();
    state.resolved_split =
        resolve_diff_layout(state.layout_pref, pane_inner_w, state.resolved_split);

    draw_header(ui, t, state, feed_slot, projection);

    let Some(view) =
        projection.filter(|p| !(p.status == ProjectionStatus::Idle && p.files.is_empty()))
    else {
        let sep_y = ui.cursor().top() + 2.0;
        ui.painter().line_segment(
            [
                Pos2::new(ui.max_rect().left(), sep_y),
                Pos2::new(ui.max_rect().right(), sep_y),
            ],
            Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
        );
        ui.add_space(6.0);
        draw_empty_state(ui, t);
        return;
    };

    ui.add_space(3.0);
    draw_provenance_header(ui, t, view, state);

    // Quiet 1 px hairline under header + provenance.
    let sep_y = ui.cursor().top() + 2.0;
    ui.painter().line_segment(
        [
            Pos2::new(ui.max_rect().left(), sep_y),
            Pos2::new(ui.max_rect().right(), sep_y),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );
    ui.add_space(5.0);

    // Reserve bottom space for the accountability strip + sticky Steer Bar so the diff viewport
    // never clips or pushes the Approve / Reject controls off-screen.
    let bottom_est = estimate_bottom_chrome_height(view, state);
    let body_h = (ui.available_height() - bottom_est).max(110.0);
    let body_w = ui.available_width().max(160.0);

    let mut fold_req: Option<FoldExpandRequest> = None;

    ui.allocate_ui_with_layout(
        Vec2::new(body_w, body_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_min_height(body_h);
            ui.set_max_height(body_h);
            if state.tab == ReviewTab::Ir {
                draw_ir_diff_tab(ui, t, view, feed_slot, &mut state.ir_raw_open);
                return;
            }

            let units = build_change_units(&view.files);
            if state.active_unit_id.is_none() {
                state.active_unit_id = units.first().map(|u| u.id.clone());
            }

            if state.mode == ReviewMode::Expanded {
                let total_w = ui.available_width();
                let avail_h = ui.available_height().max(90.0);
                let story_w = CHANGE_STORY_EXPANDED_WIDTH.min((total_w * 0.34).max(160.0));
                let diff_w = (total_w - story_w - 9.0).max(180.0);

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.allocate_ui_with_layout(
                        Vec2::new(story_w, avail_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            let nav = draw_change_story(
                                ui,
                                t,
                                &units,
                                state.active_unit_id.as_deref(),
                                &state.reviewed_hunks,
                                false,
                                &mut state.docked_story_open,
                            );
                            apply_nav_response(state, nav.jump_to_unit, nav.toggle_reviewed);
                        },
                    );

                    // Quiet vertical hairline between Change Story and Diff Explorer.
                    let (sep_r, _) =
                        ui.allocate_exact_size(Vec2::new(1.0, avail_h), Sense::hover());
                    ui.painter().line_segment(
                        [sep_r.center_top(), sep_r.center_bottom()],
                        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
                    );

                    ui.allocate_ui_with_layout(
                        Vec2::new(diff_w, avail_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            let diff_out = draw_source_diff(
                                ui,
                                t,
                                view,
                                &units,
                                state.resolved_split,
                                state.active_unit_id.as_deref(),
                                &state.reviewed_hunks,
                                &state.expanded_gaps,
                                state.expanded_rev,
                                &mut state.pending_scroll_to_unit,
                                &mut state.cache,
                            );
                            apply_nav_response(
                                state,
                                diff_out.jump_to_unit,
                                diff_out.toggle_reviewed,
                            );
                            fold_req = diff_out.expand_fold;
                            actions.extend(diff_out.actions);
                        },
                    );
                });
            } else {
                // Docked mode: compact collapsible Change Story (<= 5 rows) above the diff viewport.
                let nav = draw_change_story(
                    ui,
                    t,
                    &units,
                    state.active_unit_id.as_deref(),
                    &state.reviewed_hunks,
                    true,
                    &mut state.docked_story_open,
                );
                apply_nav_response(state, nav.jump_to_unit, nav.toggle_reviewed);

                let y = ui.cursor().top() + 3.0;
                ui.painter().line_segment(
                    [
                        Pos2::new(ui.max_rect().left(), y),
                        Pos2::new(ui.max_rect().right(), y),
                    ],
                    Stroke::new(1.0_f32, t.border.gamma_multiply(0.40)),
                );
                ui.add_space(6.0);

                let diff_out = draw_source_diff(
                    ui,
                    t,
                    view,
                    &units,
                    state.resolved_split,
                    state.active_unit_id.as_deref(),
                    &state.reviewed_hunks,
                    &state.expanded_gaps,
                    state.expanded_rev,
                    &mut state.pending_scroll_to_unit,
                    &mut state.cache,
                );
                apply_nav_response(state, diff_out.jump_to_unit, diff_out.toggle_reviewed);
                fold_req = diff_out.expand_fold;
                actions.extend(diff_out.actions);
            }
        },
    );

    if let Some(req) = fold_req {
        trigger_context_expand(state, view.revision, req);
    }

    // Accountability strip (Evidence deep-links, Tests, Snapshots) + Sticky Steer Bar.
    draw_accountability_strip(ui, t, view, state, live_target_attached, actions);
    draw_steer_bar(ui, t, view, state, feed_slot, actions);
}

fn estimate_bottom_chrome_height(view: &ProjectionViewDto, state: &ReviewViewState) -> f32 {
    let mut h = 76.0_f32; // tests/snapshots row + sticky action row + separators
    if !view.provenance.ir_node_ids.is_empty() || !view.provenance.evidence_ops.is_empty() {
        h += 28.0;
    }
    if state.tests_open && !view.tests.is_empty() {
        h += (view.tests.len().min(5) as f32) * 24.0 + 18.0;
    }
    if view.constraints.iter().any(|c| c.active) {
        h += 30.0;
    }
    if view.working_tree_dirty || state.stale_approve_error.is_some() {
        h += 38.0;
    }
    if state.reject_open {
        h += if state.reject_add_constraint {
            154.0
        } else {
            124.0
        };
    } else if state.constraint_open {
        h += 96.0;
    } else if state.snapshot_open || state.pending_restore_snap.is_some() {
        h += 84.0;
    }
    if state.action_feedback.is_some() {
        h += 22.0;
    }
    h
}

fn apply_nav_response(
    state: &mut ReviewViewState,
    jump_to_unit: Option<String>,
    toggle_reviewed: Option<String>,
) {
    if let Some(id) = toggle_reviewed {
        if !state.reviewed_hunks.remove(&id) {
            state.reviewed_hunks.insert(id);
        }
    }
    if let Some(id) = jump_to_unit {
        state.active_unit_id = Some(id.clone());
        state.pending_scroll_to_unit = Some(id);
    }
}

fn trigger_context_expand(state: &mut ReviewViewState, rev: u32, req: FoldExpandRequest) {
    let entry = state.expanded_gaps.entry(req.gap.key.clone()).or_default();
    if entry.loading {
        return;
    }
    let Some((start, end)) = req.gap.next_fetch_range(entry.lines.len(), req.expand_all) else {
        return;
    };
    entry.loading = true;
    entry.error = None;
    let key = req.gap.key.clone();
    let path = req.gap.key.path.clone();
    let inbox = Arc::clone(&state.pending_gap_results);
    fetch_context_lines_async(path, start, end, rev, move |res| {
        if let Ok(mut q) = inbox.lock() {
            q.push((key, res));
        }
    });
}

fn draw_header(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    projection: Option<&ProjectionViewDto>,
) {
    let status = projection
        .map(|p| p.status)
        .unwrap_or(ProjectionStatus::Idle);
    let rev = projection.map(|p| p.revision).unwrap_or(0);

    // Row 1: Title, status/revision selector, and Expand/Collapse mode buttons.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            RichText::new("HUMAN REVIEW")
                .strong()
                .color(t.ink)
                .size(12.5),
        );

        let badge_text = if rev > 0 {
            format!("{} · rev {rev}", status_label(status))
        } else {
            status_label(status).to_string()
        };
        let badge_color = status_color(t, status);

        if let Some(view) = projection.filter(|v| !v.history.is_empty()) {
            egui::ComboBox::from_id_salt("review_rev_selector")
                .selected_text(
                    RichText::new(badge_text)
                        .size(11.0)
                        .color(badge_color)
                        .strong(),
                )
                .width(126.0)
                .show_ui(ui, |ui| {
                    for h in view.history.iter().rev() {
                        let label = format!(
                            "rev {} · {} (+{} -{})",
                            h.rev,
                            status_label(h.status),
                            h.additions,
                            h.deletions
                        );
                        let selected = h.rev == view.revision;
                        if ui.selectable_label(selected, label).clicked() {
                            if let Ok(mut g) = feed_slot.lock() {
                                g.query.rev = Some(h.rev);
                                g.query_dirty = true;
                            }
                        }
                    }
                });
        } else {
            ui.label(
                RichText::new(badge_text)
                    .size(11.0)
                    .color(badge_color)
                    .strong(),
            );
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let collapse_btn = ui
                .add(
                    egui::Button::new(icons::glyph(icons::CHEVRON_RIGHT, 15.0, t.muted))
                        .fill(t.bg_elevated)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(Vec2::splat(24.0)),
                )
                .on_hover_text("Collapse review to 40 px strip");
            if collapse_btn.clicked() {
                state.collapse();
            }

            let expand_tip = if state.mode == ReviewMode::Expanded {
                "Return to Docked width (390 px)"
            } else {
                "Expand Review (68%, side-by-side)"
            };
            let expand_tint = if state.mode == ReviewMode::Expanded {
                t.purple
            } else {
                t.muted
            };
            let expand_btn = ui
                .add(
                    egui::Button::new(icons::glyph(icons::EXPAND, 14.0, expand_tint))
                        .fill(t.bg_elevated)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(Vec2::splat(24.0)),
                )
                .on_hover_text(expand_tip);
            if expand_btn.clicked() {
                state.toggle_docked_expanded();
            }
        });
    });

    let Some(view) = projection else {
        return;
    };

    // Row 2: Layout (`Auto | U | S`), Scope (`Cumul | Delta`), Tab (`Source | IR`), and stats.
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;

        let auto_label = if state.resolved_split {
            "Auto·S"
        } else {
            "Auto·U"
        };
        if seg_button(ui, t, auto_label, state.layout_pref == DiffLayoutPref::Auto) {
            state.layout_pref = DiffLayoutPref::Auto;
        }
        if seg_button(ui, t, "U", state.layout_pref == DiffLayoutPref::Unified) {
            state.layout_pref = DiffLayoutPref::Unified;
        }
        if seg_button(ui, t, "S", state.layout_pref == DiffLayoutPref::Split) {
            state.layout_pref = DiffLayoutPref::Split;
        }

        ui.add_space(4.0);
        let cur_scope = feed_slot
            .lock()
            .map(|g| g.query.scope)
            .unwrap_or(view.scope);
        if seg_button(ui, t, "Cumul", cur_scope == DiffScope::Cumulative) {
            if let Ok(mut g) = feed_slot.lock() {
                g.query.scope = DiffScope::Cumulative;
                g.query.base = None;
                g.query_dirty = true;
            }
        }
        if seg_button(ui, t, "Delta", cur_scope == DiffScope::Delta) {
            if let Ok(mut g) = feed_slot.lock() {
                g.query.scope = DiffScope::Delta;
                g.query_dirty = true;
            }
        }

        ui.add_space(4.0);
        if seg_button(ui, t, "Source", state.tab == ReviewTab::Source) {
            state.tab = ReviewTab::Source;
        }
        if seg_button(ui, t, "IR", state.tab == ReviewTab::Ir) {
            state.tab = ReviewTab::Ir;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("-{}", view.stats.deletions))
                    .monospace()
                    .size(11.0)
                    .color(t.danger),
            );
            ui.label(
                RichText::new(format!("+{}", view.stats.additions))
                    .monospace()
                    .size(11.0)
                    .color(t.ok),
            );
        });
    });
}

fn seg_button(ui: &mut Ui, t: &Tokens, label: &str, active: bool) -> bool {
    let (fill, text_color) = if active {
        (t.purple.gamma_multiply(0.24), Color32::WHITE)
    } else {
        (t.bg_elevated, t.muted)
    };
    let stroke = if active {
        Stroke::new(1.0_f32, t.purple.gamma_multiply(0.65))
    } else {
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45))
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(10.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(22.0, 20.0)),
    )
    .clicked()
}

fn draw_empty_state(ui: &mut Ui, t: &Tokens) {
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("No projection yet")
                .strong()
                .size(13.0)
                .color(t.ink),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new("Agent edits and proposed revisions will appear here.")
                .size(11.5)
                .color(t.muted),
        );
    });
}

fn status_label(status: ProjectionStatus) -> &'static str {
    match status {
        ProjectionStatus::Idle => "IDLE",
        ProjectionStatus::Evolving => "EVOLVING",
        ProjectionStatus::Proposed => "PROPOSED",
        ProjectionStatus::Approved => "APPROVED",
        ProjectionStatus::NeedsRevision => "NEEDS REV",
        ProjectionStatus::Exported => "EXPORTED",
    }
}

fn status_color(t: &Tokens, status: ProjectionStatus) -> Color32 {
    match status {
        ProjectionStatus::Idle => t.muted,
        ProjectionStatus::Evolving => t.cyan,
        ProjectionStatus::Proposed => t.purple,
        ProjectionStatus::Approved | ProjectionStatus::Exported => t.ok,
        ProjectionStatus::NeedsRevision => t.danger,
    }
}
