// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Three-mode expandable Human Review shell (`Collapsed` 40 px, `Docked` 390 px, `Expanded` 68%)
//! with 180 ms preset animation, custom drag/double-click splitter, narrow drawer fallback,
//! header switches, provenance & accountability chrome, sticky Steer Bar, and scoped shortcuts.

use crate::icons;
use crate::review::chrome::{draw_accountability_strip, draw_provenance_header};
use crate::review::diff_view::{draw_ir_diff_tab, draw_source_diff, FoldExpandRequest};
use crate::review::feed::{
    fetch_context_lines_async, shows_stored_revision_diff, DiffScope, ProjectionStatus,
    ProjectionViewDto, ReviewFeedState,
};
use crate::review::layout::{
    build_change_units, is_drawer_mode, max_side_panel_width, resolve_diff_layout,
    target_panel_width, CHANGE_STORY_EXPANDED_WIDTH, DOCKED_MAX_WIDTH, DOCKED_MIN_WIDTH,
    MODE_ANIMATION_SECS,
};
use crate::review::navigator::draw_change_story;
use crate::review::steer::{
    draw_steer_action_row, draw_steer_upper_chrome, handle_review_shortcuts,
    steer_action_row_height,
};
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
/// One-line height of the sticky Steer action row. A narrow pane uses
/// `steer_action_row_height`, which is at least this tall.
pub const STEER_ACTION_ROW_HEIGHT: f32 = 40.0;
/// Minimum diff viewport height preserved whenever the panel has room above the sticky action row.
pub const MIN_DIFF_BODY_HEIGHT: f32 = 96.0;

/// Partitions `avail_h` (vertical space below the Review header + provenance block) into:
/// `(body_h, upper_bottom_cap_h, action_row_h)` with the strict invariant:
/// `body_h + upper_bottom_cap_h + action_row_h <= avail_h`.
///
/// The sticky Steer action row receives at least `STEER_ACTION_ROW_HEIGHT`. A narrow pane passes
/// a taller `action_need` so wrapped labels are not clipped. The diff body retains at least
/// `MIN_DIFF_BODY_HEIGHT` whenever possible, and the growable accountability strip gets its
/// last-frame measured height up to the remaining budget.
pub fn split_review_vertical_budget(
    avail_h: f32,
    measured_upper_h: f32,
    action_need: f32,
) -> (f32, f32, f32) {
    let avail = avail_h.max(0.0);
    let action_h = action_need.max(STEER_ACTION_ROW_HEIGHT).min(avail);
    let rem_after_action = (avail - action_h).max(0.0);
    let max_upper = (rem_after_action - MIN_DIFF_BODY_HEIGHT).max(0.0);
    let upper_h = measured_upper_h.max(0.0).min(max_upper);
    let body_h = (rem_after_action - upper_h).max(0.0);
    (body_h, upper_h, action_h)
}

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
    state.drain_action_results(ctx, feed_slot);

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
        if let Some(view) = projection.as_ref() {
            crate::review::steer::draw_publish_modal(ctx, t, view, state, &mut actions);
        }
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

    let outer_r = crate::shell::outer_right_bezel(window_w) as i8;
    let outer_y = crate::shell::SHELL_OUTER_Y as i8;
    let margin = if state.mode == ReviewMode::Collapsed {
        egui::Margin {
            left: 6,
            right: 6,
            top: outer_y,
            bottom: outer_y,
        }
    } else {
        egui::Margin {
            left: crate::shell::SHELL_GUTTER_X as i8,
            right: outer_r,
            top: outer_y,
            bottom: outer_y,
        }
    };

    let resp = egui::SidePanel::right("review")
        .exact_width(panel_w)
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(margin))
        .show(ctx, |ui| {
            if state.mode == ReviewMode::Collapsed {
                // No recessed island: the rail stays clear so the shell shows through.
                draw_collapsed_strip(ui, ctx, t, state, projection.as_ref());
            } else {
                let avail = ui.available_size();
                ui.allocate_ui_with_layout(avail, Layout::top_down(Align::Min), |ui| {
                    ui.set_min_size(avail);
                    ui.set_max_width(avail.x);
                    draw_open_review_body(
                        ui,
                        t,
                        live_target_attached,
                        state,
                        feed_slot,
                        projection.as_ref(),
                        &mut actions,
                    );
                });
            }
        });

    let rect = resp.response.rect;
    state.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));

    if state.mode != ReviewMode::Collapsed {
        handle_splitter(ctx, rect, window_w, nav_width, state);
    } else {
        state.dragging_splitter = false;
    }

    if let Some(view) = projection.as_ref() {
        crate::review::steer::draw_publish_modal(ctx, t, view, state, &mut actions);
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
                .fill(Color32::TRANSPARENT)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    let inner_w = (drawer_w - 12.0).max(200.0);
                    let inner_h = (body_h - 12.0).max(120.0);
                    ui.set_min_size(Vec2::new(inner_w, inner_h));
                    ui.set_max_width(inner_w);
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
    state.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));
}

fn handle_splitter(
    ctx: &egui::Context,
    panel_rect: Rect,
    window_w: f32,
    nav_width: f32,
    state: &mut ReviewViewState,
) {
    let gutter_w = crate::shell::SHELL_GUTTER_X;
    let outer_y = crate::shell::SHELL_OUTER_Y;
    let splitter_rect = Rect::from_min_max(
        Pos2::new(panel_rect.left(), panel_rect.top() + outer_y),
        Pos2::new(
            panel_rect.left() + gutter_w,
            (panel_rect.bottom() - outer_y).max(panel_rect.top() + outer_y + 1.0),
        ),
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
        let cx = panel_rect.left() + gutter_w * 0.5;
        let top = (panel_rect.top() + 12.0).min(panel_rect.center().y);
        let bottom = (panel_rect.bottom() - 12.0).max(panel_rect.center().y);
        let pill = Rect::from_min_max(Pos2::new(cx - 1.0, top), Pos2::new(cx + 1.0, bottom));
        ctx.layer_painter(egui::LayerId::new(
            Order::Foreground,
            Id::new("review_splitter_paint"),
        ))
        .rect_filled(pill, CornerRadius::same(1), t_purple_subtle());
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
        Vec2::new(avail.x.max(24.0), avail.y.max(80.0)),
        Sense::click(),
    );
    let painter = ui.painter();

    if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::same(10), crate::NAV_ITEM_HOVER_FILL);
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
        .filter(|p| shows_stored_revision_diff(p))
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
    let body_w = ui.available_width().max(160.0);
    let island_margin = egui::Margin::symmetric(10, 8);
    let bottom_margin = egui::Margin::symmetric(10, 6);
    let gutter_y = crate::shell::SHELL_GUTTER_Y;
    let gutter_x = crate::shell::SHELL_GUTTER_X;

    state.resolved_split = resolve_diff_layout(
        state.layout_pref,
        (body_w - island_margin.sum().x).max(120.0),
        state.resolved_split,
    );

    let active_view = projection.filter(|p| shows_stored_revision_diff(p));

    // Zero vertical item spacing on the outer transparent column so every gap between borderless
    // islands is an exact `SHELL_GUTTER_Y` (6 pt) silk gutter.
    ui.spacing_mut().item_spacing.y = 0.0;

    // Island 1: Top header + controls (+ provenance header when a projection is active).
    let header_inner_w = (body_w - island_margin.sum().x).max(1.0);
    crate::shell::island_frame(t, island_margin).show(ui, |ui| {
        ui.set_min_width(header_inner_w);
        ui.set_max_width(header_inner_w);
        ui.spacing_mut().item_spacing.y = 4.0;
        draw_header(ui, t, state, feed_slot, projection, actions);
        if let Some(view) = active_view {
            ui.add_space(4.0);
            draw_provenance_header(ui, t, view, state);
        }
    });

    ui.add_space(gutter_y);

    let Some(view) = active_view else {
        // Island 2 (Idle): Empty-state body island filling the remaining viewport height.
        let rem_h = ui.available_height().max(island_margin.sum().y + 1.0);
        let empty_inner_w = (body_w - island_margin.sum().x).max(1.0);
        let empty_inner_h = (rem_h - island_margin.sum().y).max(1.0);
        crate::shell::island_frame(t, island_margin).show(ui, |ui| {
            ui.set_min_size(Vec2::new(empty_inner_w, empty_inner_h));
            ui.set_max_width(empty_inner_w);
            ui.spacing_mut().item_spacing.y = 6.0;
            draw_empty_state(ui, t);
        });
        return;
    };

    // Partition remaining height below the header island + top gutter into exact non-overlapping
    // regions (zero spacing leak):
    //   1) Main diff/projection island(s) (`body_outer_h`)
    //   2) Transparent `SHELL_GUTTER_Y` (6 pt) silk gutter
    //   3) Bottom accountability + Steer island (`bottom_margin.sum().y + upper_cap_h + action_h`)
    let avail_h = ui.available_height();
    let usable_h = (avail_h - gutter_y - bottom_margin.sum().y).max(0.0);
    let bottom_inner_w = (body_w - bottom_margin.sum().x).max(1.0);
    let approved = matches!(
        view.status,
        ProjectionStatus::Approved | ProjectionStatus::Exported
    );
    let show_github = crate::review::steer::offers_github_publish(state.github_backed, view.status);
    let action_need = steer_action_row_height(bottom_inner_w, approved, show_github);
    let (body_outer_h, upper_cap_h, action_h) =
        split_review_vertical_budget(usable_h, state.measured_upper_bottom_h, action_need);

    let mut fold_req: Option<FoldExpandRequest> = None;
    let mut measured_upper_h = 0.0_f32;

    // Island 2 (or 2a + 2b in Expanded Source mode): Main diff / projection body.
    if state.tab == ReviewTab::Ir {
        let ir_inner_w = (body_w - island_margin.sum().x).max(1.0);
        let ir_inner_h = (body_outer_h - island_margin.sum().y).max(1.0);
        crate::shell::island_frame(t, island_margin).show(ui, |ui| {
            ui.set_min_size(Vec2::new(ir_inner_w, ir_inner_h));
            ui.set_max_width(ir_inner_w);
            ui.set_max_height(ir_inner_h);
            ui.set_clip_rect(ui.max_rect());
            ui.spacing_mut().item_spacing.y = 6.0;
            draw_ir_diff_tab(ui, t, view, feed_slot, &mut state.ir_raw_open);
        });
    } else {
        let units = build_change_units(&view.files);
        if state.active_unit_id.is_none() {
            state.active_unit_id = units.first().map(|u| u.id.clone());
        }

        if state.mode == ReviewMode::Expanded {
            let story_outer_w = CHANGE_STORY_EXPANDED_WIDTH.min((body_w * 0.34).max(160.0));
            let diff_outer_w = (body_w - story_outer_w - gutter_x).max(180.0);
            let inner_h = (body_outer_h - island_margin.sum().y).max(1.0);

            ui.allocate_ui_with_layout(
                Vec2::new(body_w, body_outer_h),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.set_min_height(body_outer_h);
                    ui.set_max_height(body_outer_h);

                    // Island 2a: Change Story navigator.
                    ui.allocate_ui_with_layout(
                        Vec2::new(story_outer_w, body_outer_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_size(Vec2::new(story_outer_w, body_outer_h));
                            ui.set_max_size(Vec2::new(story_outer_w, body_outer_h));
                            let story_inner_w = (story_outer_w - island_margin.sum().x).max(1.0);
                            crate::shell::island_frame(t, island_margin).show(ui, |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    Vec2::new(story_inner_w, inner_h),
                                    Sense::hover(),
                                );
                                let mut inner = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(Layout::top_down(Align::Min)),
                                );
                                inner.set_clip_rect(rect);
                                inner.spacing_mut().item_spacing.y = 6.0;
                                let nav = draw_change_story(
                                    &mut inner,
                                    t,
                                    &units,
                                    state.active_unit_id.as_deref(),
                                    &state.reviewed_hunks,
                                    false,
                                    &mut state.docked_story_open,
                                );
                                apply_nav_response(state, nav.jump_to_unit, nav.toggle_reviewed);
                            });
                        },
                    );

                    // Transparent horizontal silk gutter (8 pt) between Change Story and Diff islands.
                    ui.add_space(gutter_x);

                    // Island 2b: Source Diff explorer.
                    ui.allocate_ui_with_layout(
                        Vec2::new(diff_outer_w, body_outer_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_size(Vec2::new(diff_outer_w, body_outer_h));
                            ui.set_max_size(Vec2::new(diff_outer_w, body_outer_h));
                            let diff_inner_w = (diff_outer_w - island_margin.sum().x).max(1.0);
                            crate::shell::island_frame(t, island_margin).show(ui, |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    Vec2::new(diff_inner_w, inner_h),
                                    Sense::hover(),
                                );
                                let mut inner = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(Layout::top_down(Align::Min)),
                                );
                                inner.set_clip_rect(rect);
                                inner.spacing_mut().item_spacing.y = 6.0;
                                let diff_out = draw_source_diff(
                                    &mut inner,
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
                            });
                        },
                    );
                },
            );
        } else {
            // Docked mode: compact collapsible Change Story above the diff viewport inside one
            // recessed matte island separated by breathing space (no 1 px divider line).
            let inner_w = (body_w - island_margin.sum().x).max(1.0);
            let inner_h = (body_outer_h - island_margin.sum().y).max(1.0);
            crate::shell::island_frame(t, island_margin).show(ui, |ui| {
                ui.set_min_size(Vec2::new(inner_w, inner_h));
                ui.set_max_width(inner_w);
                ui.set_max_height(inner_h);
                ui.set_clip_rect(ui.max_rect());
                ui.spacing_mut().item_spacing.y = 6.0;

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
                ui.add_space(4.0);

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
            });
        }
    }

    // Transparent vertical silk gutter (6 pt) above the bottom Accountability + Steer island.
    ui.add_space(gutter_y);

    // Island 3: Bottom Accountability strip + upper Steer chrome + sticky primary Steer row.
    let bottom_inner_h = (upper_cap_h + action_h).max(1.0);
    crate::shell::island_frame(t, bottom_margin).show(ui, |ui| {
        ui.set_min_size(Vec2::new(bottom_inner_w, bottom_inner_h));
        ui.set_max_width(bottom_inner_w);
        ui.spacing_mut().item_spacing.y = 0.0;

        if upper_cap_h > 0.0 {
            ui.allocate_ui_with_layout(
                Vec2::new(bottom_inner_w, upper_cap_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.set_max_height(upper_cap_h);
                    let scroll_out = egui::ScrollArea::vertical()
                        .id_salt("review_bottom_chrome_scroll")
                        .max_height(upper_cap_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            draw_accountability_strip(
                                ui,
                                t,
                                view,
                                state,
                                live_target_attached,
                                actions,
                            );
                            draw_steer_upper_chrome(ui, t, view, state, feed_slot, actions);
                        });
                    measured_upper_h = scroll_out.content_size.y.ceil();
                },
            );
        }

        if action_h > 0.0 {
            ui.allocate_ui_with_layout(
                Vec2::new(bottom_inner_w, action_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.set_min_height(action_h);
                    ui.set_max_height(action_h);
                    draw_steer_action_row(ui, t, view, state, actions);
                },
            );
        }
    });

    if let Some(req) = fold_req {
        trigger_context_expand(state, view.revision, req);
    }

    if (measured_upper_h - state.measured_upper_bottom_h).abs() > 0.5 {
        state.measured_upper_bottom_h = measured_upper_h;
        ui.ctx().request_repaint();
    }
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
    actions: &mut Vec<ReviewAction>,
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

        draw_delete_last_button(ui, t, state, projection);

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

    draw_delete_last_popup(ui, t, state, actions);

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

        if let Some((additions, deletions)) = open_header_totals(view) {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("-{deletions}"))
                        .monospace()
                        .size(11.0)
                        .color(t.danger),
                );
                ui.label(
                    RichText::new(format!("+{additions}"))
                        .monospace()
                        .size(11.0)
                        .color(t.ok),
                );
            });
        }
    });
}

/// Open-header green/red totals. Hidden when there is no stored revision and no diff,
/// matching the collapsed strip.
fn open_header_totals(view: &ProjectionViewDto) -> Option<(usize, usize)> {
    if !shows_stored_revision_diff(view) {
        return None;
    }
    Some((view.stats.additions, view.stats.deletions))
}

fn draw_delete_last_button(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
) {
    let has_revision =
        projection.is_some_and(|v| v.revision > 0 || v.history.iter().any(|h| h.rev > 0));
    let can_delete = has_revision && !state.action_in_flight;
    let button = egui::Button::new(
        RichText::new("Delete last revision")
            .size(11.0)
            .color(if can_delete { t.ink } else { t.muted }),
    )
    .fill(t.bg_elevated)
    .stroke(Stroke::new(
        1.0_f32,
        if can_delete {
            t.border
        } else {
            t.border.gamma_multiply(0.5)
        },
    ))
    .corner_radius(CornerRadius::same(4));
    let resp = ui
        .add_enabled(can_delete, button)
        .on_hover_text("Delete the newest revision stored for this review");
    if resp.clicked() {
        state.close_inline_forms();
        state.confirm_delete_last = true;
    }
    if !can_delete {
        resp.on_disabled_hover_text(if state.action_in_flight {
            "Action in flight"
        } else {
            "No revision to delete"
        });
    }
}

fn draw_delete_last_popup(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    if !state.confirm_delete_last {
        return;
    }
    let mut open = true;
    let mut dismiss = false;
    egui::Window::new("Delete last revision")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .default_width(360.0)
        .open(&mut open)
        .show(ui.ctx(), |ui| {
            ui.label(
                RichText::new(
                    "Delete the latest revision in the review store? Earlier revisions, the session, and the baseline stay. The working tree is not changed.",
                )
                .size(12.0)
                .color(t.ink),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let confirm = ui
                    .add_enabled(
                        !state.action_in_flight,
                        egui::Button::new(
                            RichText::new("Delete revision")
                                .size(12.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(t.danger.gamma_multiply(0.85))
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked();
                if confirm {
                    actions.push(ReviewAction::DeleteLastRevision);
                    dismiss = true;
                }
                if ui
                    .button(RichText::new("Cancel").size(12.0).color(t.muted))
                    .clicked()
                {
                    dismiss = true;
                }
            });
        });
    state.confirm_delete_last = open && !dismiss;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_budget_never_overflows_or_clips_steer_action_row() {
        // Resting docked panel at 1280x800 (~560 px available below header + provenance).
        let (body, upper, action) =
            split_review_vertical_budget(560.0, 96.0, STEER_ACTION_ROW_HEIGHT);
        assert!((body + upper + action - 560.0).abs() < 1e-4);
        assert_eq!(action, STEER_ACTION_ROW_HEIGHT);
        assert_eq!(upper, 96.0);
        assert!(body >= 400.0);

        // Tall expanded bottom chrome (+ Constraint + 2-row evidence + 12 tests = 420 px).
        let (body, upper, action) =
            split_review_vertical_budget(560.0, 420.0, STEER_ACTION_ROW_HEIGHT);
        assert!((body + upper + action - 560.0).abs() < 1e-4);
        assert_eq!(action, STEER_ACTION_ROW_HEIGHT);
        assert!(body >= MIN_DIFF_BODY_HEIGHT);
        assert_eq!(upper, 420.0);

        // Extreme overflow case (650 px measured bottom chrome in a 460 px viewport):
        // upper chrome is capped so diff body keeps MIN_DIFF_BODY_HEIGHT and Steer action row
        // still receives its full STEER_ACTION_ROW_HEIGHT with zero overflow.
        let (body, upper, action) =
            split_review_vertical_budget(460.0, 650.0, STEER_ACTION_ROW_HEIGHT);
        assert!((body + upper + action - 460.0).abs() < 1e-4);
        assert_eq!(action, STEER_ACTION_ROW_HEIGHT);
        assert_eq!(body, MIN_DIFF_BODY_HEIGHT);
        assert_eq!(
            upper,
            460.0 - STEER_ACTION_ROW_HEIGHT - MIN_DIFF_BODY_HEIGHT
        );

        // Very short window (120 px remaining): action row still fits without overflowing.
        let (body, upper, action) =
            split_review_vertical_budget(120.0, 260.0, STEER_ACTION_ROW_HEIGHT);
        assert!(body + upper + action <= 120.0 + 1e-4);
        assert_eq!(action, STEER_ACTION_ROW_HEIGHT);
        assert_eq!(upper, 0.0);
        assert_eq!(body, 80.0);

        let tall = crate::review::steer::steer_action_row_height(300.0, false, false);
        assert!(tall > STEER_ACTION_ROW_HEIGHT);
        let (body, upper, action) = split_review_vertical_budget(560.0, 96.0, tall);
        assert!((body + upper + action - 560.0).abs() < 1e-4);
        assert_eq!(action, tall);
        assert_eq!(upper, 96.0);
    }

    fn sample_active_projection() -> ProjectionViewDto {
        use crate::review::feed::{
            DiffFileDto, DiffHunkDto, DiffLineDto, DiffLineKind, FileChangeKind,
            ProjectionProvenanceDto, RevisionBriefDto,
        };
        ProjectionViewDto {
            revision: 3,
            status: ProjectionStatus::Proposed,
            scope: DiffScope::Cumulative,
            provenance: ProjectionProvenanceDto {
                summary: "Guard null pointer before read".into(),
                ..Default::default()
            },
            files: vec![DiffFileDto {
                path: "src/engine.rs".into(),
                change_kind: FileChangeKind::Modified,
                language: "rust".into(),
                additions: 1,
                deletions: 0,
                hunks: vec![DiffHunkDto {
                    id: "a1b2c3d4e5f6".into(),
                    header: "@@ -10,2 +10,3 @@ fn tick()".into(),
                    symbol: Some("tick".into()),
                    old_start: 10,
                    old_lines: 2,
                    new_start: 10,
                    new_lines: 3,
                    lines: vec![
                        DiffLineDto {
                            kind: DiffLineKind::Ctx,
                            old_line: Some(10),
                            new_line: Some(10),
                            text: "fn tick() {".into(),
                            spans: vec![],
                        },
                        DiffLineDto {
                            kind: DiffLineKind::Add,
                            old_line: None,
                            new_line: Some(11),
                            text: "    if ptr.is_null() { return; }".into(),
                            spans: vec![],
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            history: vec![RevisionBriefDto {
                rev: 3,
                status: ProjectionStatus::Proposed,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn collect_review_islands_and_lines(
        mode: ReviewMode,
        projection: Option<ProjectionViewDto>,
    ) -> (Vec<Rect>, Vec<[Pos2; 2]>) {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0));
        let mut state = ReviewViewState {
            mode,
            ..Default::default()
        };
        let feed_slot = Arc::new(Mutex::new(ReviewFeedState {
            projection,
            ..Default::default()
        }));

        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_review_panel(ctx, &t, 180.0, false, &mut state, &feed_slot);
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                        .show(ctx, |_| {});
                },
            ));
        }

        let mut islands = Vec::new();
        let mut lines = Vec::new();
        let expected_radius = CornerRadius::same(crate::shell::ISLAND_RADIUS);
        for clipped in &out.unwrap().shapes {
            match &clipped.shape {
                egui::epaint::Shape::Rect(rs) => {
                    if rs.fill == t.bg_island
                        && rs.stroke == Stroke::NONE
                        && rs.corner_radius == expected_radius
                        && rs.rect.width() > 100.0
                        && rs.rect.height() > 24.0
                    {
                        islands.push(rs.rect);
                    }
                }
                egui::epaint::Shape::LineSegment { points, stroke }
                    if stroke.width > 0.0 && stroke.color.a() > 0 =>
                {
                    lines.push(*points);
                }
                _ => {}
            }
        }
        (islands, lines)
    }

    #[test]
    fn open_review_idle_renders_two_borderless_islands_with_exact_vertical_gutter() {
        let (mut islands, lines) = collect_review_islands_and_lines(ReviewMode::Docked, None);
        islands.sort_by(|a, b| a.top().total_cmp(&b.top()));
        assert_eq!(
            islands.len(),
            2,
            "idle review should have header + empty-body islands: {islands:?}"
        );
        let gap_y = islands[1].top() - islands[0].bottom();
        assert!(
            (gap_y - crate::shell::SHELL_GUTTER_Y).abs() < 0.75,
            "expected {} pt silk gutter between header and body, got {gap_y}",
            crate::shell::SHELL_GUTTER_Y
        );
        assert!(
            lines.is_empty(),
            "idle review should draw zero 1 px divider lines: {lines:?}"
        );
    }

    #[test]
    fn open_review_docked_renders_three_borderless_islands_with_silk_gutters() {
        let (mut islands, lines) =
            collect_review_islands_and_lines(ReviewMode::Docked, Some(sample_active_projection()));
        islands.sort_by(|a, b| a.top().total_cmp(&b.top()));
        assert_eq!(
            islands.len(),
            3,
            "docked active review should have header, diff body, and bottom steer islands: {islands:?}"
        );
        let top_gap = islands[1].top() - islands[0].bottom();
        let bottom_gap = islands[2].top() - islands[1].bottom();
        assert!(
            (top_gap - crate::shell::SHELL_GUTTER_Y).abs() < 0.75,
            "expected {} pt top silk gutter, got {top_gap}",
            crate::shell::SHELL_GUTTER_Y
        );
        assert!(
            (bottom_gap - crate::shell::SHELL_GUTTER_Y).abs() < 0.75,
            "expected {} pt bottom silk gutter, got {bottom_gap}",
            crate::shell::SHELL_GUTTER_Y
        );
        // No horizontal panel divider lines in the silk gutters between islands.
        let gutter_dividers: Vec<_> = lines
            .iter()
            .filter(|[a, b]| {
                (a.y - b.y).abs() < 0.5
                    && ((a.y >= islands[0].bottom() - 2.0 && a.y <= islands[1].top() + 2.0)
                        || (a.y >= islands[1].bottom() - 2.0 && a.y <= islands[2].top() + 2.0))
            })
            .collect();
        assert!(
            gutter_dividers.is_empty(),
            "unexpected horizontal divider lines in docked review gutters: {gutter_dividers:?}"
        );
    }

    #[test]
    fn open_review_expanded_splits_change_story_and_diff_with_horizontal_silk_gutter() {
        let (islands, lines) = collect_review_islands_and_lines(
            ReviewMode::Expanded,
            Some(sample_active_projection()),
        );
        assert_eq!(
            islands.len(),
            4,
            "expanded active review should have header, change story, diff body, and bottom steer islands: {islands:?}"
        );
        let mut by_top = islands.clone();
        by_top.sort_by(|a, b| a.top().total_cmp(&b.top()));
        let header = by_top[0];
        let mut middle = [by_top[1], by_top[2]];
        middle.sort_by(|a, b| a.left().total_cmp(&b.left()));
        let bottom = by_top[3];

        let horiz_gap = middle[1].left() - middle[0].right();
        assert!(
            (horiz_gap - crate::shell::SHELL_GUTTER_X).abs() < 0.75,
            "expected {} pt horizontal silk gutter between Change Story and Diff, got {horiz_gap}",
            crate::shell::SHELL_GUTTER_X
        );
        let top_gap = middle[0].top() - header.bottom();
        assert!(
            (middle[0].bottom() - middle[1].bottom()).abs() < 0.75,
            "Change Story and Diff islands should align flush at bottom: m0={:?}, m1={:?}",
            middle[0],
            middle[1]
        );
        assert!(
            (middle[1].right() - header.right()).abs() < 0.75,
            "Diff island right edge should align flush with header: header={header:?}, m1={:?}",
            middle[1]
        );
        let bottom_gap = bottom.top() - middle[0].bottom();
        assert!(
            (top_gap - crate::shell::SHELL_GUTTER_Y).abs() < 0.75,
            "expected {} pt top silk gutter in expanded mode, got {top_gap}",
            crate::shell::SHELL_GUTTER_Y
        );
        assert!(
            (bottom_gap - crate::shell::SHELL_GUTTER_Y).abs() < 0.75,
            "expected {} pt bottom silk gutter in expanded mode, got {bottom_gap} (header={header:?}, m0={:?}, m1={:?}, bottom={bottom:?})",
            crate::shell::SHELL_GUTTER_Y,
            middle[0],
            middle[1]
        );

        // No vertical divider line between Change Story and Diff Explorer.
        let vertical_dividers: Vec<_> = lines
            .iter()
            .filter(|[a, b]| {
                (a.x - b.x).abs() < 0.5
                    && a.x >= middle[0].right() - 1.0
                    && a.x <= middle[1].left() + 1.0
            })
            .collect();
        assert!(
            vertical_dividers.is_empty(),
            "unexpected vertical divider line in expanded review gutter: {vertical_dividers:?}"
        );
    }

    #[test]
    fn open_header_hides_totals_when_no_revision_remains() {
        use crate::review::feed::{DiffStatsDto, RevisionBriefDto};

        let cleared = ProjectionViewDto {
            status: ProjectionStatus::Evolving,
            stats: DiffStatsDto {
                additions: 14876,
                deletions: 14123,
                files: 6,
                ..DiffStatsDto::default()
            },
            ..ProjectionViewDto::default()
        };
        assert_eq!(open_header_totals(&cleared), None);

        let stored = ProjectionViewDto {
            revision: 4,
            stats: DiffStatsDto {
                additions: 12,
                deletions: 3,
                ..DiffStatsDto::default()
            },
            history: vec![RevisionBriefDto {
                rev: 4,
                ..RevisionBriefDto::default()
            }],
            ..ProjectionViewDto::default()
        };
        assert_eq!(open_header_totals(&stored), Some((12, 3)));
    }
}
