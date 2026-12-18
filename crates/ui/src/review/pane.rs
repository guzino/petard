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
    steer_action_row_height, steer_row_widths,
};
use crate::review::{DiffLayoutPref, ReviewAction, ReviewMode, ReviewTab, ReviewViewState};
use crate::shell::{
    themed_danger_button, themed_dropdown, themed_ghost_button, themed_secondary_button,
    themed_segmented_control, DropdownOption, SegmentOption,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Layout, Order, Pos2, Rect,
    RichText, Sense, Ui, Vec2,
};
use std::sync::{Arc, Mutex};

const TOP_BAR_HEIGHT: f32 = 52.0;
const FOOTER_HEIGHT: f32 = 56.0;
/// One-line height of the sticky Steer action row. A narrow pane uses
/// `steer_action_row_height`, which is at least this tall.
pub const STEER_ACTION_ROW_HEIGHT: f32 = 40.0;
/// Minimum diff viewport height preserved whenever the panel has room above the sticky action row.
pub const MIN_DIFF_BODY_HEIGHT: f32 = 96.0;
/// The report (summary, resolution, rationale) never takes more than this share of the pane;
/// longer reports scroll inside it (#985 B1: a long report pushed the diff and Approve off
/// screen).
pub const REPORT_MAX_FRAC: f32 = 0.30;
/// The docked Change Story above the diff (its header and one row) when the report's cap
/// leaves the diff its minimum.
const DOCKED_STORY_RESERVE: f32 = 60.0;
/// Room the report keeps even on a short pane: its summary line and a little more.
const REPORT_MIN_H: f32 = 40.0;

/// Height the report may take: at most [`REPORT_MAX_FRAC`] of `pane_h`, and never so much
/// that the header, the minimum diff and the action row (`reserved`) stop fitting.
pub fn report_height_cap(pane_h: f32, reserved: f32) -> f32 {
    (pane_h * REPORT_MAX_FRAC)
        .min(pane_h - reserved)
        .max(REPORT_MIN_H)
}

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
    if let Some(p) = projection.as_ref() {
        state.follow_revision(&p.project_id, p.revision);
    }
    if let Some(entry) = state.announce_proposal(projection.as_ref()) {
        crate::activity::post(ctx, entry);
    }

    // Scoped keyboard shortcuts run before CentralPanel so `Esc` consumed inside Review never
    // leaks to IR Graph, and shortcuts only fire when Review is hovered/focused.
    let units_for_keys = projection
        .as_ref()
        .map(|p| build_change_units(&p.files))
        .unwrap_or_default();
    handle_review_shortcuts(ctx, state, &units_for_keys);

    let screen = ctx.screen_rect();
    let window_w = screen.width();
    let drawer = is_drawer_mode(window_w, state.dock.mode);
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
        crate::review::steer::draw_export_result_modal(ctx, t, state);
        return actions;
    }

    let target_w = target_panel_width(
        state.dock.mode,
        state.dock.docked_width,
        state.dock.expanded_width,
        window_w,
        nav_width,
    );
    let anim_secs = if state.dock.dragging_splitter {
        0.0
    } else {
        MODE_ANIMATION_SECS
    };
    let panel_w = ctx.animate_value_with_time(Id::new("review_panel_width"), target_w, anim_secs);

    let outer_r = crate::shell::outer_right_bezel(window_w) as i8;
    let outer_y = crate::shell::SHELL_OUTER_Y as i8;
    let margin = if state.dock.mode == ReviewMode::Collapsed {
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
            if state.dock.mode == ReviewMode::Collapsed {
                // No recessed island: the rail stays clear so the shell shows through.
                let badges = review_rail_badges(state, projection.as_ref());
                let context = context_rail_badges(&state.context);
                let terminal = terminal_rail_badges(&state.terminal);
                let action = crate::dock::draw_rail(ui, t, &state.dock, &|tab| match tab {
                    crate::dock::DockTab::Review => badges.clone(),
                    crate::dock::DockTab::Context => context.clone(),
                    crate::dock::DockTab::Terminal => terminal.clone(),
                });
                if let Some(a) = action {
                    apply_dock_action(state, a);
                }
            } else {
                let avail = ui.available_size();
                ui.allocate_ui_with_layout(avail, Layout::top_down(Align::Min), |ui| {
                    ui.set_min_size(avail);
                    ui.set_max_width(avail.x);
                    // The header sits inside the top island, like the page headers.
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if state.dock.active == crate::dock::DockTab::Context {
                        draw_open_context_body(ui, t, state, projection.as_ref(), &mut actions);
                    } else if state.dock.active == crate::dock::DockTab::Terminal {
                        draw_open_terminal_body(ui, t, state, projection.as_ref());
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
            }
        });

    let rect = resp.response.rect;
    state.dock.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));

    if state.dock.mode != ReviewMode::Collapsed {
        handle_splitter(ctx, rect, window_w, nav_width, state);
    } else {
        state.dock.dragging_splitter = false;
    }

    crate::review::steer::draw_export_result_modal(ctx, t, state);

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
        state.dock.mode,
        state.dock.docked_width,
        state.dock.expanded_width,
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
                .rect_filled(r, 0.0, crate::shell::MODAL_BACKDROP);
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
                    // Never below the body: the footer stays visible (#985 m7).
                    ui.set_max_height(inner_h);
                    ui.set_clip_rect(Rect::from_min_size(
                        ui.cursor().min,
                        Vec2::new(inner_w, inner_h),
                    ));
                    ui.spacing_mut().item_spacing.y = 0.0;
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
    state.dock.pane_hovered = ctx.pointer_hover_pos().is_some_and(|p| rect.contains(p));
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
        state.dock.dragging_splitter = false;
        return;
    }

    if resp.dragged() {
        state.dock.dragging_splitter = true;
        let dx = -resp.drag_delta().x;
        let cap = max_side_panel_width(window_w, nav_width);
        match state.dock.mode {
            ReviewMode::Docked => {
                let upper = DOCKED_MAX_WIDTH.min(cap);
                let lower = DOCKED_MIN_WIDTH.min(upper);
                state.dock.docked_width = (state.dock.docked_width + dx).clamp(lower, upper);
            }
            ReviewMode::Expanded => {
                let current = state
                    .dock
                    .expanded_width
                    .unwrap_or(panel_rect.width())
                    .clamp(DOCKED_MIN_WIDTH.min(cap), cap);
                state.dock.expanded_width =
                    Some((current + dx).clamp(DOCKED_MIN_WIDTH.min(cap), cap));
            }
            ReviewMode::Collapsed => {}
        }
    } else if state.dock.dragging_splitter {
        state.dock.dragging_splitter = false;
    }
}

fn t_purple_subtle() -> Color32 {
    Color32::from_rgb(0x7C, 0x5C, 0xFF).gamma_multiply(0.75)
}

/// Review's badges on the collapsed dock rail: status dot (with a soft pulse for an unseen
/// proposed revision, never forcing the dock open), `+A` / `-D`, the test summary dot, and the
/// active constraint count.
fn review_rail_badges(
    state: &ReviewViewState,
    projection: Option<&ProjectionViewDto>,
) -> crate::dock::RailBadges {
    let status = projection
        .map(|p| p.status)
        .unwrap_or(ProjectionStatus::Idle);
    let waiting = status == ProjectionStatus::Proposed;
    let tooltip = if waiting {
        "Review: changes waiting for your review".to_string()
    } else {
        format!("Review ({})", status_label(status))
    };
    crate::dock::RailBadges {
        attention: waiting.then_some(crate::shell::ACCENT),
        pulse: waiting && state.unseen_proposed_pulse,
        tooltip,
    }
}

/// Dock header row at the top of the open tab's top island (status dot on the Review tab),
/// padded like the chat header so the two rows line up.
fn draw_dock_tab_strip(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
) {
    let status = projection
        .map(|p| p.status)
        .unwrap_or(ProjectionStatus::Idle);
    let review_dot = status_color(t, status);
    let context_dot = state
        .context
        .near_limit()
        .then_some(crate::chat::palette::AMBER_TEXT);
    let terminal_dot = state
        .terminal
        .attention()
        .map(crate::terminal_tab::Status::color);
    let terminal_open = state.dock.active == crate::dock::DockTab::Terminal;
    let terminal = &mut state.terminal;
    let action = Frame::NONE
        .inner_margin(crate::shell::island_header_margin())
        .show(ui, |ui| {
            crate::dock::draw_tab_strip(
                ui,
                t,
                &state.dock,
                &|tab| match tab {
                    crate::dock::DockTab::Review => Some(review_dot),
                    crate::dock::DockTab::Context => context_dot,
                    crate::dock::DockTab::Terminal => terminal_dot,
                },
                terminal_open,
                &mut |ui, slot| {
                    if terminal_open {
                        crate::terminal_tab::header_controls(ui, t, terminal, slot);
                    }
                },
            )
        })
        .inner;
    if let Some(a) = action {
        apply_dock_action(state, a);
    }
}

/// Body margin under the header row inside a dock tab's single island.
const DOCK_BODY_MARGIN: egui::Margin = egui::Margin {
    left: 14,
    right: 14,
    top: 4,
    bottom: 12,
};

/// The Context tab on the collapsed rail: an amber dot near the auto-summarize limit.
fn context_rail_badges(context: &crate::context_tab::ContextTabState) -> crate::dock::RailBadges {
    let near = context.near_limit();
    let pct = context
        .view
        .as_ref()
        .and_then(crate::context_tab::ContextView::limit_percent);
    crate::dock::RailBadges {
        attention: near.then_some(crate::shell::ATTENTION_WARN),
        pulse: false,
        tooltip: match pct {
            Some(p) => format!("Context ({p}% of the auto-summarize limit)"),
            None => "Context".into(),
        },
    }
}

/// The Terminal tab on the collapsed rail: an amber dot while a command waits for input,
/// breathing when only a person may answer it.
fn terminal_rail_badges(
    terminal: &crate::terminal_tab::TerminalTabState,
) -> crate::dock::RailBadges {
    use crate::terminal_tab::Status;
    let status = terminal.attention();
    let waiting = matches!(status, Some(Status::Waiting | Status::NeedsYou));
    crate::dock::RailBadges {
        attention: waiting.then_some(crate::shell::ATTENTION_WARN),
        pulse: status == Some(Status::NeedsYou),
        tooltip: match (status, terminal.waiting_session()) {
            (Some(Status::NeedsYou), Some(s)) => format!("Terminal: {} needs you", s.command),
            (Some(Status::Waiting), Some(s)) => format!("Terminal: {} waits for input", s.command),
            (Some(Status::Running), _) => "Terminal (a command is running)".into(),
            _ => "Terminal".into(),
        },
    }
}

/// The open Terminal tab: header and body in one island (#293).
fn draw_open_terminal_body(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
) {
    let avail = ui.available_size();
    crate::shell::island_frame(t, egui::Margin::ZERO).show(ui, |ui| {
        ui.set_min_size(avail);
        ui.set_max_size(avail);
        ui.spacing_mut().item_spacing.y = 0.0;
        draw_dock_tab_strip(ui, t, state, projection);
        Frame::NONE.inner_margin(DOCK_BODY_MARGIN).show(ui, |ui| {
            let body = ui.available_size();
            ui.set_min_size(body);
            ui.set_max_size(body);
            crate::terminal_tab::show(ui, t, &mut state.terminal);
        });
    });
}

/// The open Context tab: header and body in one island (#266).
fn draw_open_context_body(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
    actions: &mut Vec<ReviewAction>,
) {
    let avail = ui.available_size();
    crate::shell::island_frame(t, egui::Margin::ZERO).show(ui, |ui| {
        ui.set_min_size(avail);
        ui.set_max_width(avail.x);
        ui.spacing_mut().item_spacing.y = 0.0;
        draw_dock_tab_strip(ui, t, state, projection);
        Frame::NONE.inner_margin(DOCK_BODY_MARGIN).show(ui, |ui| {
            let body = ui.available_size();
            ui.set_min_size(body);
            ui.set_max_width(body.x);
            egui::ScrollArea::vertical()
                .id_salt("dock_context")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if let Some(a) = crate::context_tab::show(ui, t, &mut state.context) {
                        actions.push(ReviewAction::Context(a));
                    }
                });
        });
    });
}

/// Applies a dock rail / strip action; opening the Review tab also clears its unseen pulse.
fn apply_dock_action(state: &mut ReviewViewState, action: crate::dock::DockAction) {
    crate::dock::apply(&mut state.dock, action);
    if state.dock.is_open() && state.dock.active == crate::dock::DockTab::Review {
        state.unseen_proposed_pulse = false;
    }
    // Opening the Terminal tab shows the session that waits for input.
    if state.dock.is_open() && state.dock.active == crate::dock::DockTab::Terminal {
        if let Some(id) = state.terminal.waiting_session().map(|s| s.id.clone()) {
            state.terminal.select(&id);
        }
    }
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
    let pane_h = ui.available_height();
    let island_margin = egui::Margin::symmetric(10, 8);
    let bottom_margin = egui::Margin::symmetric(10, 6);
    let gutter_y = crate::shell::SHELL_GUTTER_Y;
    let gutter_x = crate::shell::SHELL_GUTTER_X;

    let active_view = projection.filter(|p| shows_stored_revision_diff(p));
    if let Some(view) = active_view {
        state.sync_expanded_gaps(view);
    }

    // Expanded Source shows the Change Story beside the diff: Auto picks Split from the diff
    // column's own width, not the whole pane's (#985 M3).
    let story_outer_w = CHANGE_STORY_EXPANDED_WIDTH.min((body_w * 0.34).max(160.0));
    let diff_outer_w = (body_w - story_outer_w - gutter_x).max(180.0);
    let expanded_source = state.dock.mode == ReviewMode::Expanded && state.tab == ReviewTab::Source;
    let layout_w = if expanded_source {
        diff_outer_w
    } else {
        body_w
    };
    state.resolved_split = resolve_diff_layout(
        state.layout_pref,
        (layout_w - island_margin.sum().x).max(120.0),
        state.resolved_split,
    );

    // The action row is reserved before anything above it is laid out (#985 B1).
    let bottom_inner_w = (body_w - bottom_margin.sum().x).max(1.0);
    let action_need = active_view
        .map(|v| steer_action_row_height(bottom_inner_w, &steer_row_widths(ui, v, state)))
        .unwrap_or(0.0);

    // Zero vertical item spacing on the outer transparent column so every gap between borderless
    // islands is an exact `SHELL_GUTTER_Y` (6 pt) silk gutter.
    ui.spacing_mut().item_spacing.y = 0.0;

    // Island 1: the dock header row, then the Review header + controls (+ the report when a
    // projection is active, in a scroll capped at `REPORT_MAX_FRAC` of the pane).
    let header_inner_w = (body_w - island_margin.sum().x).max(1.0);
    let mut header_h = 0.0_f32;
    crate::shell::island_frame(t, egui::Margin::ZERO).show(ui, |ui| {
        ui.set_min_width(body_w);
        ui.set_max_width(body_w);
        ui.spacing_mut().item_spacing.y = 0.0;
        let island_top = ui.cursor().top();
        draw_dock_tab_strip(ui, t, state, projection);
        let below_header = egui::Margin {
            top: 4,
            ..island_margin
        };
        Frame::NONE.inner_margin(below_header).show(ui, |ui| {
            ui.set_min_width(header_inner_w);
            ui.set_max_width(header_inner_w);
            ui.spacing_mut().item_spacing.y = 4.0;
            draw_header(ui, t, state, feed_slot, projection, actions);
            draw_feed_error_banner(ui, t, feed_slot, projection.is_some());
            header_h = ui.cursor().top() - island_top + below_header.bottom as f32;
            if let Some(view) = active_view {
                ui.add_space(4.0);
                let story_reserve =
                    if state.dock.mode == ReviewMode::Expanded || state.tab == ReviewTab::Ir {
                        0.0
                    } else {
                        DOCKED_STORY_RESERVE
                    };
                let reserved = state.measured_header_h
                    + 4.0
                    + gutter_y * 2.0
                    + island_margin.sum().y
                    + MIN_DIFF_BODY_HEIGHT
                    + story_reserve
                    + bottom_margin.sum().y
                    + action_need;
                let cap = report_height_cap(pane_h, reserved);
                egui::ScrollArea::vertical()
                    .id_salt("review_report_scroll")
                    .max_height(cap)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0;
                        draw_provenance_header(ui, t, view, state);
                    });
            }
        });
    });
    if (header_h - state.measured_header_h).abs() > 0.5 {
        state.measured_header_h = header_h;
        ui.ctx().request_repaint();
    }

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
            draw_empty_state(ui, t, projection.is_some());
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
    let (body_outer_h, upper_cap_h, action_h) =
        split_review_vertical_budget(usable_h, state.measured_upper_bottom_h, action_need);

    let mut fold_req: Option<FoldExpandRequest> = None;
    let mut measured_upper_h = 0.0_f32;

    // Island 2 (or 2a + 2b in Expanded Source mode): Main diff / projection body, held to
    // exactly `body_outer_h`: content that cannot fit is clipped, never pushing the action
    // row below the window (#985 B1).
    let body_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(body_w, body_outer_h));
    {
        let mut body_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(body_rect)
                .layout(*ui.layout()),
        );
        body_ui.set_clip_rect(body_rect.intersect(ui.clip_rect()));
        body_ui.spacing_mut().item_spacing.y = 0.0;
        let ui = &mut body_ui;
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
            let history: Vec<u32> = view.history.iter().map(|h| h.rev).collect();
            state.apply_diff_focus(view.revision, &history, &units);
            if state.active_unit_id.is_none() {
                state.active_unit_id = units.first().map(|u| u.id.clone());
            }

            if state.dock.mode == ReviewMode::Expanded {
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
                                let story_inner_w =
                                    (story_outer_w - island_margin.sum().x).max(1.0);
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
                                        crate::review::selection::Checks::new(
                                            &state.selection.ids,
                                            !state.selection_frozen(),
                                        ),
                                        false,
                                        &mut state.docked_story_open,
                                    );
                                    apply_nav_response(
                                        state,
                                        nav.jump_to_unit,
                                        nav.toggle_reviewed,
                                    );
                                    if let Some(on) = nav.select_all {
                                        state.set_all_selected(&units, on);
                                    }
                                    actions.extend(nav.actions);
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
                                        crate::review::selection::Checks::new(
                                            &state.selection.ids,
                                            !state.selection_frozen(),
                                        ),
                                        &state.expanded_gaps,
                                        state.expanded_rev,
                                        &mut state.pending_scroll_to_unit,
                                        &mut state.cache,
                                        state.wrap_lines,
                                    );
                                    apply_nav_response(
                                        state,
                                        diff_out.jump_to_unit,
                                        diff_out.toggle_reviewed,
                                    );
                                    activate_unit(state, diff_out.activate_unit);
                                    open_constraint_for(state, diff_out.constraint_for);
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
                        crate::review::selection::Checks::new(
                            &state.selection.ids,
                            !state.selection_frozen(),
                        ),
                        true,
                        &mut state.docked_story_open,
                    );
                    apply_nav_response(state, nav.jump_to_unit, nav.toggle_reviewed);
                    if let Some(on) = nav.select_all {
                        state.set_all_selected(&units, on);
                    }
                    actions.extend(nav.actions);
                    ui.add_space(4.0);

                    let diff_out = draw_source_diff(
                        ui,
                        t,
                        view,
                        &units,
                        state.resolved_split,
                        state.active_unit_id.as_deref(),
                        crate::review::selection::Checks::new(
                            &state.selection.ids,
                            !state.selection_frozen(),
                        ),
                        &state.expanded_gaps,
                        state.expanded_rev,
                        &mut state.pending_scroll_to_unit,
                        &mut state.cache,
                        state.wrap_lines,
                    );
                    apply_nav_response(state, diff_out.jump_to_unit, diff_out.toggle_reviewed);
                    activate_unit(state, diff_out.activate_unit);
                    open_constraint_for(state, diff_out.constraint_for);
                    fold_req = diff_out.expand_fold;
                    actions.extend(diff_out.actions);
                });
            }
        }
    }
    ui.advance_cursor_after_rect(body_rect);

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

/// Marks a hunk active (so `X` and J / K continue from it) without scrolling to it.
/// Opens the constraint form prefilled with a line range picked in the diff (#277).
fn open_constraint_for(state: &mut ReviewViewState, draft: Option<String>) {
    if let Some(draft) = draft {
        state.open_constraint_form();
        state.constraint_draft = draft;
    }
}

fn activate_unit(state: &mut ReviewViewState, id: Option<String>) {
    if let Some(id) = id {
        state.active_unit_id = Some(id);
    }
}

fn apply_nav_response(
    state: &mut ReviewViewState,
    jump_to_unit: Option<String>,
    toggle_reviewed: Option<String>,
) {
    if let Some(id) = toggle_reviewed {
        state.toggle_selected(&id);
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
    let generation = state.gap_generation;
    let inbox = Arc::clone(&state.pending_gap_results);
    fetch_context_lines_async(path, start, end, rev, move |res| {
        if let Ok(mut q) = inbox.lock() {
            q.push((generation, key, res));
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
    let mut compact_delete_out = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = HEADER_GAP;
        // The dock tab strip above names the tab and carries Expand / Collapse, so this row
        // is just the revision selector and Delete.
        // Approved without a valid signature (#782): say so, never show the check.
        let unsigned = projection.is_some_and(crate::review::steer::approval_unsigned);
        let badge_text = if unsigned {
            format!("NO VALID SIGNATURE · rev {rev}")
        } else if rev > 0 {
            format!("{} · rev {rev}", status_label(status))
        } else {
            status_label(status).to_string()
        };
        let badge_color = if unsigned {
            t.danger
        } else {
            status_color(t, status)
        };

        if let Some(view) = projection.filter(|v| !v.history.is_empty()) {
            if status == ProjectionStatus::Approved && !unsigned {
                approved_check(ui, t, view.revision);
            } else if status == ProjectionStatus::Superseded {
                superseded_pill(ui, t, view);
            } else {
                icons::status_dot(ui, badge_color);
            }
            let pinned = feed_slot.lock().ok().and_then(|g| g.query.rev);
            let entries = revision_selector_entries(view, &badge_text, pinned);
            let options: Vec<DropdownOption<'_>> = entries
                .iter()
                .map(|(value, label)| DropdownOption::new(value, label))
                .collect();
            // Fit the row to the pane: the selector shrinks toward the kit minimum first, then
            // Delete drops to its icon. A row wider than the pane would widen the side panel
            // past the window edge.
            let avail = ui.available_width() - HEADER_GAP;
            let full_delete_w = delete_label_width(ui);
            let compact_delete = avail < REV_SELECTOR_MIN_W + full_delete_w + HEADER_GAP;
            let delete_w = if compact_delete {
                COMPACT_DELETE_W
            } else {
                full_delete_w
            };
            let rev_w = (avail - delete_w - HEADER_GAP).clamp(REV_SELECTOR_MIN_W, REV_SELECTOR_W);
            compact_delete_out = compact_delete;
            let mut selected = match pinned {
                Some(rev) => rev.to_string(),
                None => LATEST.to_string(),
            };
            let picked =
                themed_dropdown(ui, t, "review_rev_selector", &mut selected, &options, rev_w);
            if picked.changed {
                if let Ok(mut g) = feed_slot.lock() {
                    // "Latest" follows new revisions; a number pins that one (#985 M5).
                    g.query.rev = selected.parse::<u32>().ok();
                    if g.query.scope == DiffScope::SinceRev
                        && g.query.base.zip(g.query.rev).is_some_and(|(b, r)| b >= r)
                    {
                        g.query.base = None;
                        g.query.scope = DiffScope::Cumulative;
                    }
                    g.query_dirty = true;
                }
            }
        } else {
            ui.label(
                RichText::new(badge_text)
                    .size(11.0)
                    .color(badge_color)
                    .strong(),
            );
        }

        draw_delete_last_button(ui, t, state, projection, compact_delete_out);
    });

    draw_delete_last_popup(ui, t, state, actions);
    crate::review::steer::draw_repin_popup(ui, t, state, actions);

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
        themed_segmented_control(
            ui,
            t,
            "review_layout_pref",
            &mut state.layout_pref,
            &[
                SegmentOption::new(DiffLayoutPref::Auto, auto_label),
                SegmentOption::new(DiffLayoutPref::Unified, "U").tooltip("Unified diff"),
                SegmentOption::new(DiffLayoutPref::Split, "S").tooltip("Side-by-side diff"),
            ],
        );

        ui.add_space(4.0);
        let (mut scope, query_base) = feed_slot
            .lock()
            .map(|g| (g.query.scope, g.query.base))
            .unwrap_or((view.scope, None));
        let bases = since_bases(view);
        let mut scope_options = vec![
            SegmentOption::new(DiffScope::Cumulative, "Cumul"),
            SegmentOption::new(DiffScope::Delta, "Delta"),
        ];
        // Since rev K (#985 m9): what changed after an earlier revision.
        if !bases.is_empty() {
            scope_options.push(
                SegmentOption::new(DiffScope::SinceRev, "Since")
                    .tooltip("Changes since an earlier revision"),
            );
        }
        let scope_pick =
            themed_segmented_control(ui, t, "review_diff_scope", &mut scope, &scope_options);
        if scope_pick.changed {
            if let Ok(mut g) = feed_slot.lock() {
                g.query.scope = scope;
                g.query.base = match scope {
                    DiffScope::SinceRev => bases.first().copied(),
                    _ => None,
                };
                g.query_dirty = true;
            }
        }
        if scope == DiffScope::SinceRev && !bases.is_empty() {
            let values: Vec<(String, String)> = bases
                .iter()
                .map(|b| (b.to_string(), format!("since rev {b}")))
                .collect();
            let options: Vec<DropdownOption<'_>> = values
                .iter()
                .map(|(v, l)| DropdownOption::new(v, l))
                .collect();
            let mut selected = query_base.or(view.base_rev).unwrap_or(bases[0]).to_string();
            if themed_dropdown(ui, t, "review_since_base", &mut selected, &options, 110.0).changed {
                if let (Ok(base), Ok(mut g)) = (selected.parse::<u32>(), feed_slot.lock()) {
                    g.query.base = Some(base);
                    g.query_dirty = true;
                }
            }
        }

        ui.add_space(4.0);
        themed_segmented_control(
            ui,
            t,
            "review_tab",
            &mut state.tab,
            &[
                SegmentOption::new(ReviewTab::Source, "Source"),
                SegmentOption::new(ReviewTab::Ir, "IR"),
            ],
        );

        // Wrap long lines, or scroll them sideways (the default, #985 M2). Split always scrolls.
        if state.tab == ReviewTab::Source && !state.resolved_split {
            ui.add_space(4.0);
            crate::shell::themed_toggle(ui, t, "review_wrap_lines", &mut state.wrap_lines, "Wrap")
                .on_hover_text("Wrap long lines instead of scrolling them sideways");
        }

        if let Some((additions, deletions)) = open_header_totals(view) {
            // Right-aligned in what is left of the row; when that is narrower than the totals
            // they move to their own line instead of painting over the Source / IR toggle.
            let totals_w = ui.fonts(|f| {
                [format!("+{additions}"), format!("-{deletions}")]
                    .into_iter()
                    .map(|s| {
                        f.layout_no_wrap(s, FontId::monospace(11.0), Color32::WHITE)
                            .size()
                            .x
                    })
                    .sum::<f32>()
            }) + ui.spacing().item_spacing.x * 2.0;
            if ui.available_size_before_wrap().x < totals_w {
                ui.end_row();
            }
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

const DELETE_LAST_LABEL: &str = "Delete last revision";
/// Horizontal gap between header row 1 controls.
const HEADER_GAP: f32 = 6.0;
/// Icon-only Delete (kit icon button width).
const COMPACT_DELETE_W: f32 = 24.0;
/// `themed_dropdown` never draws narrower than this.
const REV_SELECTOR_MIN_W: f32 = 96.0;

/// Width of the full-label Delete ghost button (kit: text + 16 pt padding).
fn delete_label_width(ui: &Ui) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(
            DELETE_LAST_LABEL.to_string(),
            FontId::proportional(12.0),
            Color32::WHITE,
        )
        .size()
        .x
    }) + 16.0
}

fn draw_delete_last_button(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    projection: Option<&ProjectionViewDto>,
    compact: bool,
) {
    let has_revision =
        projection.is_some_and(|v| v.revision > 0 || v.history.iter().any(|h| h.rev > 0));
    let can_delete = has_revision && !state.action_in_flight;
    let tip = if can_delete {
        "Delete the newest revision stored for this review"
    } else if state.action_in_flight {
        "Action in flight"
    } else {
        "No revision to delete"
    };
    let resp = if compact {
        let tooltip = format!("{DELETE_LAST_LABEL}: {tip}");
        crate::widgets::themed_icon_button(ui, t, &tooltip, can_delete, |p, c, ink| {
            crate::widgets::paint_kit_icon(p, c, crate::widgets::KitIcon::Trash, ink);
        })
    } else {
        themed_ghost_button(ui, t, DELETE_LAST_LABEL, can_delete).on_hover_text(tip)
    };
    if resp.clicked() {
        state.close_inline_forms();
        state.confirm_delete_last = true;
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
    let can_confirm = !state.action_in_flight;
    let modal = crate::shell::themed_modal(
        ui.ctx(),
        t,
        "review_delete_last",
        "Delete last revision",
        420.0,
        |ui| {
            ui.add(
            egui::Label::new(
                RichText::new(
                    "Delete the latest revision in the review store? Earlier revisions, the session, and the baseline stay. The working tree is not changed.",
                )
                .size(12.5)
                .color(t.ink),
            )
            .wrap(),
        );
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let mut dismiss = false;
                if themed_danger_button(ui, t, "Delete revision", can_confirm).clicked() {
                    actions.push(ReviewAction::DeleteLastRevision);
                    dismiss = true;
                }
                if themed_secondary_button(ui, t, "Cancel", true).clicked() {
                    dismiss = true;
                }
                dismiss
            })
            .inner
        },
    );
    state.confirm_delete_last = !(modal.inner || modal.close);
}

/// Green check in front of the revision selector while the shown revision is approved; the
/// tooltip says what that means and where it goes next.
fn approved_check(ui: &mut Ui, t: &Tokens, revision: u32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        icons::paint_check_icon(ui.painter(), rect.center(), t.ok);
    }
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Revision approved")
    });
    resp.on_hover_text(format!(
        "Revision {revision} approved
Frozen for review; ready for Export."
    ));
}

/// Width of the header revision selector.
const REV_SELECTOR_W: f32 = 200.0;
/// The selector's value for "follow the latest revision" (`rev` not pinned, #985 M5).
const LATEST: &str = "latest";

/// Earlier revisions the diff can be shown since (`scope=since_rev&base=K`), newest first:
/// every stored revision before the one on screen.
fn since_bases(view: &ProjectionViewDto) -> Vec<u32> {
    let mut bases: Vec<u32> = view
        .history
        .iter()
        .map(|h| h.rev)
        .filter(|r| *r > 0 && *r < view.revision)
        .collect();
    bases.sort_unstable_by(|a, b| b.cmp(a));
    bases.dedup();
    bases
}

/// `(value, label)` rows for the header revision selector: "Latest" first (follows new
/// revisions; #985 M5: picking a revision used to pin the view for good), then each stored
/// revision newest first. A newer proposal than the pinned one is called out on "Latest".
fn revision_selector_entries(
    view: &ProjectionViewDto,
    current_badge: &str,
    pinned: Option<u32>,
) -> Vec<(String, String)> {
    let newest = view.history.iter().max_by_key(|h| h.rev);
    let latest_label = match (pinned, newest) {
        (None, _) => format!("Latest: {current_badge}"),
        (Some(p), Some(h)) if h.rev > p && h.status == ProjectionStatus::Proposed => {
            format!("Latest: rev {} proposed (new)", h.rev)
        }
        (Some(_), Some(h)) => format!("Latest: {} · rev {}", status_label(h.status), h.rev),
        (Some(_), None) => "Latest".to_string(),
    };
    let mut entries: Vec<(String, String)> = view
        .history
        .iter()
        .rev()
        .map(|h| {
            (
                h.rev.to_string(),
                format!(
                    "rev {} · {}{} (+{} -{})",
                    h.rev,
                    status_label(h.status),
                    if h.signed == Some(false) {
                        ", no valid signature"
                    } else {
                        ""
                    },
                    h.additions,
                    h.deletions
                ),
            )
        })
        .collect();
    entries.insert(0, (LATEST.to_string(), latest_label));
    entries
}

/// The body with no diff: nothing heard from the review yet, or a review with no change
/// (the live diff shows here as soon as the working tree differs, #985 m5).
fn draw_empty_state(ui: &mut Ui, t: &Tokens, has_projection: bool) {
    let (title, body) = if has_projection {
        (
            "No changes yet",
            "The working tree matches the review baseline. The agent's edits show here as a live diff, then as revisions it proposes.",
        )
    } else {
        (
            "No projection yet",
            "Agent edits and proposed revisions will appear here.",
        )
    };
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(title).strong().size(13.0).color(t.ink));
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(body).size(11.5).color(t.muted)).wrap());
    });
}

/// Amber banner when the review feed's last poll failed (#985 M6): what failed, and Retry.
/// The pane keeps the last review it received, and says so.
fn draw_feed_error_banner(
    ui: &mut Ui,
    t: &Tokens,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    has_projection: bool,
) {
    let Some(err) = feed_slot
        .lock()
        .ok()
        .and_then(|g| g.error_to_show().map(str::to_string))
    else {
        return;
    };
    let text = if has_projection {
        format!("Review feed unavailable ({err}). Showing the last review received.")
    } else {
        format!("Review feed unavailable ({err}).")
    };
    ui.add_space(2.0);
    Frame::NONE
        .fill(t.amber.gamma_multiply(0.14))
        .corner_radius(CornerRadius::same(crate::shell::ISLAND_RADIUS))
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.add(egui::Label::new(RichText::new(text).size(11.0).color(t.amber)).wrap());
                if themed_secondary_button(ui, t, "Retry", true).clicked() {
                    if let Ok(mut g) = feed_slot.lock() {
                        g.etag_seen.clear();
                        g.query_dirty = true;
                    }
                }
            });
        });
}

/// What a superseded revision is (#986), for the pill's tooltip: the revision that
/// followed it when the history lists one.
pub fn superseded_tip(view: &ProjectionViewDto) -> String {
    let next = view
        .history
        .iter()
        .map(|h| h.rev)
        .filter(|r| *r > view.revision)
        .min();
    let after = match next {
        Some(n) => format!("rev {n} holds the rest"),
        None => "the next revision holds the rest".to_string(),
    };
    format!(
        "Rev {} was superseded: changes were discarded from it and {after}. It can no longer \
         be approved or rejected; review the latest revision.",
        view.revision
    )
}

/// A muted `SUPERSEDED` pill in place of the status dot (#986).
fn superseded_pill(ui: &mut Ui, t: &Tokens, view: &ProjectionViewDto) {
    egui::Frame::NONE
        .fill(crate::shell::CONTROL_BG)
        .corner_radius(crate::chat::palette::R_CHIP)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new("SUPERSEDED")
                    .monospace()
                    .size(9.5)
                    .color(t.muted),
            );
        })
        .response
        .on_hover_text(superseded_tip(view));
}

fn status_label(status: ProjectionStatus) -> &'static str {
    match status {
        ProjectionStatus::Idle => "IDLE",
        ProjectionStatus::Evolving => "EVOLVING",
        ProjectionStatus::Proposed => "PROPOSED",
        ProjectionStatus::Approved => "APPROVED",
        ProjectionStatus::NeedsRevision => "NEEDS REV",
        ProjectionStatus::Superseded => "SUPERSEDED",
        ProjectionStatus::Unknown => "UNKNOWN STATUS",
    }
}

fn status_color(t: &Tokens, status: ProjectionStatus) -> Color32 {
    match status {
        ProjectionStatus::Idle => t.muted,
        ProjectionStatus::Evolving => t.cyan,
        ProjectionStatus::Proposed => t.purple,
        ProjectionStatus::Approved => t.ok,
        ProjectionStatus::NeedsRevision => t.danger,
        ProjectionStatus::Superseded | ProjectionStatus::Unknown => t.muted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Stroke;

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

        let tall = crate::review::steer::steer_action_row_height(
            300.0,
            &crate::review::steer::sample_row_widths(false),
        );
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
            frozen: true,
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

    fn review_labels(projection: ProjectionViewDto) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut state = ReviewViewState::default();
        let feed_slot = Arc::new(Mutex::new(ReviewFeedState {
            projection: Some(projection),
            ..Default::default()
        }));
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_review_panel(ctx, &t, 180.0, false, &mut state, &feed_slot);
                    egui::CentralPanel::default().show(ctx, |_| {});
                },
            ));
        }
        crate::chat::palette::accessible_labels(&out.unwrap())
    }

    #[test]
    fn approved_revision_shows_a_check_in_front_of_the_revision_selector() {
        let mut approved = sample_active_projection();
        approved.status = ProjectionStatus::Approved;
        approved.history[0].status = ProjectionStatus::Approved;
        let labels = review_labels(approved);
        assert!(
            labels.iter().any(|l| l == "Revision approved"),
            "{labels:?}"
        );
        let labels = review_labels(sample_active_projection());
        assert!(!labels.iter().any(|l| l == "Revision approved"));
    }

    #[test]
    fn resolution_shows_cause_and_ground_truth_first() {
        use crate::review::feed::ResolutionDto;
        let mut view = sample_active_projection();
        view.provenance.resolution = Some(ResolutionDto {
            cause: "count follows the caller's chunk size".into(),
            ground_truth: "11 corrupt blocks from the input diff".into(),
            before_after: vec!["chunk 4096: 101 -> 11".into()],
            ruled_out: vec!["threads: no effect at fixed chunk".into()],
            notes: String::new(),
        });
        let (_, shapes) = render_review_shapes(1400.0, 460.0, view);
        for want in [
            "Cause",
            "count follows the caller's chunk size",
            "Ground truth",
            "11 corrupt blocks from the input diff",
            "Evidence: 1 before/after, 1 ruled out",
        ] {
            assert!(find_text(&shapes, want).is_some(), "missing `{want}`");
        }
        let (_, plain) = render_review_shapes(1400.0, 460.0, sample_active_projection());
        assert!(find_text(&plain, "Cause").is_none());
    }

    #[test]
    fn expanded_resolution_caps_rows_and_keeps_the_action_bar_visible() {
        use crate::review::feed::ResolutionDto;
        let mut view = sample_active_projection();
        view.provenance.resolution = Some(ResolutionDto {
            cause: "cause".into(),
            ground_truth: "truth".into(),
            before_after: (1..=9)
                .map(|i| format!("row {i}: a long before and after measurement line that has to wrap inside the dock"))
                .collect(),
            ruled_out: vec!["threads".into()],
            notes: "notes".into(),
        });
        let (_, shapes) = render_review_shapes_with(1400.0, 460.0, view, |s| {
            s.resolution_open = true;
        });
        assert!(find_text(&shapes, "+5 more (copy to read all)").is_some());
        assert!(shapes
            .iter()
            .any(|(_, _, w)| w.starts_with("a11y:Copy resolution")));
        for i in 1..=4 {
            assert!(
                shapes
                    .iter()
                    .any(|(_, _, w)| w.contains(&format!("row {i}:"))),
                "row {i} missing"
            );
        }
        assert!(!shapes.iter().any(|(_, _, w)| w.contains("row 5:")));
        let approve = find_text(&shapes, "Approve rev 3").expect("Approve stays painted");
        assert!(
            approve.bottom() <= 900.0,
            "Approve pushed off screen: {approve:?}"
        );
    }

    /// #985 B1 / M7: a long report (cause, ground truth, every evidence list open, notes,
    /// rationale) on a git-backed project, docked at 390 pt in windows 700-900 tall: the
    /// report scrolls inside its cap, and Approve and a code line stay on screen.
    #[test]
    fn a_long_report_never_pushes_the_diff_or_approve_off_screen() {
        use crate::review::feed::ResolutionDto;
        let para = "The scheduler kept the caller's chunk size across the retry, so every \
            refill after the first read past the slot table; measured with the watchpoint on \
            slots[n] and confirmed by the golden run. ";
        let mut view = sample_active_projection();
        view.provenance.rationale = para.repeat(6);
        view.provenance.resolution = Some(ResolutionDto {
            cause: para.repeat(3),
            ground_truth: para.repeat(2),
            before_after: (1..=4).map(|i| format!("{i}: {para}")).collect(),
            ruled_out: (1..=4).map(|i| format!("{i}: {para}")).collect(),
            notes: para.repeat(4),
        });
        let parsed: ProjectionViewDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "base_commit": { "sha": "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d", "subject": "Tidy the loop bound" },
        }))
        .unwrap();
        view.base_commit = parsed.base_commit;
        for h in [700.0_f32, 800.0, 900.0] {
            let (_, shapes) = render_review_shapes_at(1400.0, h, 390.0, view.clone(), |s| {
                s.resolution_open = true;
                s.rationale_open = true;
            });
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, h));
            let visible = |want: &str| {
                shapes.iter().any(|(r, clip, text)| {
                    text.contains(want)
                        && screen.contains_rect(*r)
                        && clip.intersects(*r)
                        && clip.intersect(*r).height() >= r.height() - 1.0
                })
            };
            assert!(visible("Approve rev 3"), "{h}: Approve is off screen");
            assert!(
                visible("Base 1a2b3c4d5e6f"),
                "{h}: the Base line is clipped"
            );
            assert!(visible("if ptr.is_null()"), "{h}: no code line on screen");
        }
        assert!((report_height_cap(700.0, 200.0) - 210.0).abs() < 0.01);
        assert!((report_height_cap(700.0, 600.0) - 100.0).abs() < 0.01);
        assert!((report_height_cap(300.0, 400.0) - REPORT_MIN_H).abs() < 0.01);
    }

    /// #985 M3: Expanded with the Change Story beside the diff, Auto picks the layout from
    /// the diff column's width: at a 1200 pt window that column is too narrow for Split.
    #[test]
    fn expanded_auto_layout_follows_the_diff_column_width() {
        for (window_w, want_split) in [(1200.0_f32, false), (2400.0, true)] {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(window_w, 900.0));
            let mut state = ReviewViewState {
                dock: crate::dock::DockLayout {
                    mode: ReviewMode::Expanded,
                    ..Default::default()
                },
                ..Default::default()
            };
            let feed_slot = Arc::new(Mutex::new(ReviewFeedState {
                projection: Some(sample_active_projection()),
                ..Default::default()
            }));
            for _ in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        let _ = show_review_panel(ctx, &t, 60.0, false, &mut state, &feed_slot);
                        egui::CentralPanel::default()
                            .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                            .show(ctx, |_| {});
                    },
                );
            }
            assert_eq!(state.resolved_split, want_split, "window {window_w}");
        }
    }

    /// #985 M5: the selector starts with "Latest", which follows new revisions; a pinned
    /// revision shows a newer proposal on it.
    #[test]
    fn the_revision_selector_offers_latest_and_names_a_newer_proposal() {
        use crate::review::feed::RevisionBriefDto;
        let mut view = sample_active_projection();
        view.revision = 1;
        view.history = vec![
            RevisionBriefDto {
                rev: 1,
                status: ProjectionStatus::NeedsRevision,
                ..Default::default()
            },
            RevisionBriefDto {
                rev: 2,
                status: ProjectionStatus::Proposed,
                ..Default::default()
            },
        ];
        let entries = revision_selector_entries(&view, "NEEDS REV · rev 1", Some(1));
        assert_eq!(entries[0].0, LATEST);
        assert_eq!(entries[0].1, "Latest: rev 2 proposed (new)");
        assert_eq!(entries[1].0, "2");
        let following = revision_selector_entries(&view, "PROPOSED · rev 2", None);
        assert_eq!(following[0].1, "Latest: PROPOSED · rev 2");
        assert_eq!(
            since_bases(&ProjectionViewDto {
                revision: 2,
                ..view
            }),
            vec![1]
        );
    }

    /// #985 self-attack: very long and non-ASCII paths, a 10k-line hunk, 60 files, CRLF
    /// and tab text, binary files and an empty report, in a narrow dock and a short window:
    /// the decision and a code line stay painted on screen.
    #[test]
    fn hostile_reviews_keep_the_decision_and_code_on_screen() {
        use crate::review::feed::{DiffFileDto, DiffHunkDto, DiffLineDto, DiffLineKind};
        let line = |n: u32, text: String| DiffLineDto {
            kind: if n.is_multiple_of(2) {
                DiffLineKind::Add
            } else {
                DiffLineKind::Ctx
            },
            old_line: (!n.is_multiple_of(2)).then_some(n),
            new_line: Some(n),
            text,
            spans: vec![],
        };
        let deep = format!(
            "src/{}/файл_ünïcode_文件.c",
            "very_long_directory_name/".repeat(20)
        );
        let mut view = sample_active_projection();
        view.provenance.summary = String::new();
        view.provenance.rationale = String::new();
        view.files = (0..60)
            .map(|i| DiffFileDto {
                path: if i == 0 {
                    deep.clone()
                } else {
                    format!("src/m{i}/ß{i}.c")
                },
                is_binary: i % 7 == 3,
                hunks: if i % 7 == 3 {
                    vec![]
                } else {
                    vec![DiffHunkDto {
                        id: format!("{i:012x}"),
                        header: "@@".into(),
                        new_start: 1,
                        lines: (1..=if i == 0 { 10_000 } else { 3 })
                            .map(|n| line(n, format!("\tcall(ctx, {n});\r")))
                            .collect(),
                        ..Default::default()
                    }]
                },
                ..Default::default()
            })
            .collect();
        for (w, h, dock) in [(1400.0_f32, 520.0_f32, 320.0_f32), (1400.0, 900.0, 390.0)] {
            let (_, shapes) = render_review_shapes_at(w, h, dock, view.clone(), |_| {});
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let on_screen = |want: &str| {
                shapes.iter().any(|(r, clip, text)| {
                    text.contains(want) && screen.contains_rect(*r) && clip.intersects(*r)
                })
            };
            assert!(on_screen("Reject"), "{w}x{h}: no Reject");
            assert!(
                on_screen("approve") || on_screen("Approve"),
                "{w}x{h}: no Approve"
            );
            assert!(
                on_screen("call(ctx, 1);"),
                "{w}x{h}: no code line: {:?}",
                shapes
                    .iter()
                    .filter(|(r, _, _)| screen.contains_rect(*r))
                    .map(|(r, c, t)| format!("{t:.30} {r:?} {c:?}"))
                    .collect::<Vec<_>>()
            );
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
            dock: crate::dock::DockLayout {
                mode,
                ..Default::default()
            },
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
        // Icon strokes (tab icon, expand arrows) are short; a divider would span the pane.
        let dividers: Vec<_> = lines
            .iter()
            .filter(|l| (l[0] - l[1]).length() > 24.0)
            .collect();
        assert!(
            dividers.is_empty(),
            "idle review should draw zero 1 px divider lines: {dividers:?}"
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

    /// Realistic narrow-pane fixture: long title, evidence chips, a snapshot, revision history.
    fn sample_busy_projection() -> ProjectionViewDto {
        use crate::review::feed::{EvidenceChipDto, OpChipDto, RevisionBriefDto, SnapshotMetaDto};
        let mut view = sample_active_projection();
        view.revision = 1;
        view.status = ProjectionStatus::Approved;
        view.provenance.summary =
            "[Petard UI] Add open-project loading island, non-blocking project switch".into();
        view.provenance.ir_node_ids = vec![EvidenceChipDto {
            id: "n1".into(),
            kind: "fn".into(),
            label: "ui::open_project".into(),
            ..Default::default()
        }];
        view.provenance.evidence_ops = [
            "record_test",
            "workspace_read",
            "exec_test",
            "record_snapshot",
        ]
        .iter()
        .enumerate()
        .map(|(n, tool)| OpChipDto {
            op_id: format!("op-00{}", 49 + n),
            tool: (*tool).into(),
            summary: "evidence".into(),
        })
        .collect();
        view.snapshots = vec![SnapshotMetaDto {
            id: "phase2-smoke".into(),
            ..Default::default()
        }];
        view.history = vec![RevisionBriefDto {
            rev: 1,
            status: ProjectionStatus::Approved,
            ..Default::default()
        }];
        view
    }

    /// Renders the open pane at `screen_w` x 900 with the docked width at `docked_w` and returns
    /// the pane's islands plus every painted rect / text shape (full extent, clip rect).
    fn render_review_shapes(
        screen_w: f32,
        docked_w: f32,
        projection: ProjectionViewDto,
    ) -> (Vec<Rect>, Vec<(Rect, Rect, String)>) {
        render_review_shapes_with(screen_w, docked_w, projection, |_| {})
    }

    fn render_review_shapes_with(
        screen_w: f32,
        docked_w: f32,
        projection: ProjectionViewDto,
        tweak: impl FnOnce(&mut ReviewViewState),
    ) -> (Vec<Rect>, Vec<(Rect, Rect, String)>) {
        render_review_shapes_at(screen_w, 900.0, docked_w, projection, tweak)
    }

    fn render_review_shapes_at(
        screen_w: f32,
        screen_h: f32,
        docked_w: f32,
        projection: ProjectionViewDto,
        tweak: impl FnOnce(&mut ReviewViewState),
    ) -> (Vec<Rect>, Vec<(Rect, Rect, String)>) {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(screen_w, screen_h));
        let mut state = ReviewViewState {
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Docked,
                docked_width: docked_w,
                ..Default::default()
            },
            ..Default::default()
        };
        tweak(&mut state);
        let feed_slot = Arc::new(Mutex::new(ReviewFeedState {
            projection: Some(projection),
            ..Default::default()
        }));
        ctx.enable_accesskit();
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_review_panel(ctx, &t, 60.0, false, &mut state, &feed_slot);
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                        .show(ctx, |_| {});
                },
            ));
        }
        let out = out.unwrap();
        let mut islands = Vec::new();
        let mut shapes = Vec::new();
        // Labeled widgets (icon buttons) by their accessibility bounds, as `a11y:<label>`.
        if let Some(update) = out.platform_output.accesskit_update.as_ref() {
            for (_, node) in &update.nodes {
                if let (Some(label), Some(b)) = (node.label(), node.bounds()) {
                    let r = Rect::from_min_max(
                        Pos2::new(b.x0 as f32, b.y0 as f32),
                        Pos2::new(b.x1 as f32, b.y1 as f32),
                    );
                    shapes.push((r, Rect::EVERYTHING, format!("a11y:{label}")));
                }
            }
        }
        for c in &out.shapes {
            match &c.shape {
                egui::epaint::Shape::Rect(rs) => {
                    if rs.fill == t.bg_island && rs.rect.width() > 100.0 && rs.rect.height() > 24.0
                    {
                        islands.push(rs.rect);
                    } else {
                        shapes.push((rs.rect, c.clip_rect, format!("rect fill={:?}", rs.fill)));
                    }
                }
                egui::epaint::Shape::Text(ts) => {
                    shapes.push((
                        ts.visual_bounding_rect(),
                        c.clip_rect,
                        ts.galley.text().to_string(),
                    ));
                }
                _ => {}
            }
        }
        (islands, shapes)
    }

    fn find_text<'a>(shapes: &'a [(Rect, Rect, String)], text: &str) -> Option<&'a Rect> {
        // Labels may carry a leading icon glyph (`✕  Reject`).
        shapes
            .iter()
            .find(|(_, _, w)| w.trim() == text || w.ends_with(&format!("  {text}")))
            .map(|(r, _, _)| r)
    }

    #[test]
    fn review_controls_stay_inside_the_pane_at_min_and_medium_widths() {
        // A header row wider than the pane (title + 126 pt selector + "Delete last revision" +
        // icons, ~386 pt) made egui widen the side panel past the window edge, clipping
        // Delete, the Source/IR toggle and the verification pill.
        let screen_w = 1400.0;
        for docked_w in [DOCKED_MIN_WIDTH, 360.0, 390.0] {
            let (islands, shapes) =
                render_review_shapes(screen_w, docked_w, sample_busy_projection());
            assert_eq!(islands.len(), 3, "{docked_w}: header, diff, steer islands");
            let pane_l = islands
                .iter()
                .map(|r| r.left())
                .fold(f32::INFINITY, f32::min);
            let pane_r = islands
                .iter()
                .map(|r| r.right())
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(
                pane_r <= screen_w + 0.5,
                "{docked_w}: pane runs past the window edge ({pane_r} > {screen_w})"
            );
            assert!(
                pane_r - pane_l <= docked_w + 0.5,
                "{docked_w}: pane widened to {}",
                pane_r - pane_l
            );
            for (r, clip, what) in &shapes {
                // Skip content clipped by its own scroll area (diff lines scroll horizontally).
                let in_inner_scroll = clip.right() < pane_r - 1.0;
                if in_inner_scroll || r.left() < pane_l - 1.0 || r.left() >= pane_r {
                    continue;
                }
                assert!(
                    r.right() <= pane_r + 0.5,
                    "{docked_w}: `{what}` at x {:.0}..{:.0} runs past the pane edge {pane_r:.0}",
                    r.left(),
                    r.right()
                );
            }
            let tab = find_text(&shapes, "Review")
                .unwrap_or_else(|| panic!("{docked_w}: dock tab `Review` not painted"));
            assert!(tab.left() >= pane_l - 0.5 && tab.right() <= pane_r + 0.5);
            for label in [
                "Source",
                "IR",
                "Unverified",
                "Reject",
                "Constraint",
                "Restore",
            ] {
                let r = find_text(&shapes, label)
                    .unwrap_or_else(|| panic!("{docked_w}: `{label}` not painted"));
                assert!(r.left() >= pane_l - 0.5 && r.right() <= pane_r + 0.5);
            }
        }
    }

    /// #984: forty revisions in a short window. The revision selector's popup stays on the
    /// screen and the oldest revision can be scrolled to and picked.
    #[test]
    fn revision_selector_reaches_the_oldest_of_many_revisions_on_a_short_window() {
        use crate::review::feed::RevisionBriefDto;
        let mut view = sample_active_projection();
        view.revision = 40;
        view.history = (1..=40)
            .map(|rev| RevisionBriefDto {
                rev,
                status: ProjectionStatus::Proposed,
                additions: 3,
                deletions: 1,
                ..Default::default()
            })
            .collect();
        for (docked_w, h) in [(DOCKED_MIN_WIDTH, 420.0_f32), (390.0, 360.0)] {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, h));
            let mut state = ReviewViewState {
                dock: crate::dock::DockLayout {
                    mode: ReviewMode::Docked,
                    docked_width: docked_w,
                    ..Default::default()
                },
                ..Default::default()
            };
            let feed_slot = Arc::new(Mutex::new(ReviewFeedState {
                projection: Some(view.clone()),
                ..Default::default()
            }));
            crate::widgets::overlay_test::pick_last_dropdown_option(
                screen,
                "Latest",
                "rev 1 ",
                |events| {
                    ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            let _ = show_review_panel(ctx, &t, 60.0, false, &mut state, &feed_slot);
                            egui::CentralPanel::default()
                                .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                                .show(ctx, |_| {});
                        },
                    )
                },
            );
            assert_eq!(
                feed_slot.lock().unwrap().query.rev,
                Some(1),
                "{docked_w}x{h}: picking the oldest revision asks for it"
            );
        }
    }

    /// #984: twenty terminal sessions in a short, narrow dock (also at 1.5x zoom) keep the
    /// prompt and the secret input inside the dock's island.
    #[test]
    fn terminal_answer_stays_inside_the_dock_with_twenty_sessions() {
        use crate::terminal_tab::{SessionSummary, Transcript};
        for ppp in [1.0_f32, 1.5] {
            for docked_w in [320.0_f32, 390.0] {
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(ppp);
                let t = Tokens::default();
                let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 600.0));
                let mut state = ReviewViewState {
                    dock: crate::dock::DockLayout {
                        mode: ReviewMode::Docked,
                        docked_width: docked_w,
                        active: crate::dock::DockTab::Terminal,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut sessions: Vec<SessionSummary> = (1..20)
                    .map(|i| SessionSummary {
                        id: format!("t{i}"),
                        command: format!("cargo test -p crate-{i}"),
                        exit_code: Some(0),
                        started_unix_ms: i,
                        ..Default::default()
                    })
                    .collect();
                sessions.push(SessionSummary {
                    id: "t20".into(),
                    command: "ssh-add".into(),
                    running: true,
                    waiting_for_input: true,
                    needs_human: Some("secret".into()),
                    prompt: Some("Enter passphrase:".into()),
                    ..Default::default()
                });
                state.terminal.sessions = sessions;
                state.terminal.selected = Some("t20".into());
                let mut tr = Transcript::default();
                tr.push("stdout", "loading key\nEnter passphrase:");
                state.terminal.transcripts.insert("t20".into(), tr);
                let feed_slot = Arc::new(Mutex::new(ReviewFeedState::default()));
                let mut out = None;
                for _ in 0..3 {
                    out = Some(ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| {
                            let _ = show_review_panel(ctx, &t, 60.0, false, &mut state, &feed_slot);
                            egui::CentralPanel::default()
                                .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                                .show(ctx, |_| {});
                        },
                    ));
                }
                let out = out.unwrap();
                let island = crate::widgets::overlay_test::shapes(&out)
                    .into_iter()
                    .find_map(|s| match s {
                        egui::epaint::Shape::Rect(r)
                            if r.fill == t.bg_island && r.rect.width() > 100.0 =>
                        {
                            Some(r.rect)
                        }
                        _ => None,
                    })
                    .expect("the terminal island is painted");
                let texts = crate::widgets::overlay_test::clipped_texts(&out);
                for want in ["Waiting for input", "Secret (hidden, not kept)", "Send"] {
                    let r = texts
                        .iter()
                        .find(|(_, _, s)| s.starts_with(want))
                        .unwrap_or_else(|| panic!("{ppp}x {docked_w}: `{want}` not painted"))
                        .0;
                    assert!(
                        island.expand(0.5).contains_rect(r),
                        "{ppp}x {docked_w}: `{want}` at {r:?} lies outside the island {island:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn narrow_review_header_buttons_never_overlap() {
        // The dock strip (tab, Expand, Collapse) and the review header row never overlap,
        // and every control stays inside the pane down to the minimum width.
        for docked_w in [DOCKED_MIN_WIDTH, 340.0, 360.0, 390.0, 460.0] {
            let (islands, shapes) =
                render_review_shapes(1400.0, docked_w, sample_busy_projection());
            let pane_r = islands
                .iter()
                .map(|r| r.right())
                .fold(f32::NEG_INFINITY, f32::max);
            let button = |prefix: &str| {
                shapes
                    .iter()
                    .find(|(_, _, w)| w.starts_with(&format!("a11y:{prefix}")))
                    .map(|(r, _, _)| *r)
                    .unwrap_or_else(|| panic!("{docked_w}: no `{prefix}` button"))
            };
            let delete = shapes
                .iter()
                .find(|(_, _, w)| {
                    w.starts_with("a11y:Delete last revision") || w.trim() == "Delete last revision"
                })
                .map(|(r, _, _)| *r)
                .unwrap_or_else(|| panic!("{docked_w}: no Delete control"));
            // Expand / Collapse moved to the dock tab strip, a row above Delete.
            let expand = button("Expand side panel");
            let collapse = button("Collapse side panel");
            let tab = find_text(&shapes, "Review").copied().unwrap();
            assert!(
                expand.bottom() <= delete.top() + 0.5,
                "{docked_w}: strip {expand:?} overlaps the header row {delete:?}"
            );
            assert!(expand.right() <= collapse.left() + 0.5);
            assert!(
                tab.right() <= expand.left(),
                "{docked_w}: tab overlaps Expand"
            );
            assert!(delete.right() <= pane_r + 0.5);
            assert!(collapse.right() <= pane_r + 0.5);
        }
    }

    #[test]
    fn header_totals_never_paint_over_the_toggles() {
        let mut view = sample_busy_projection();
        view.stats.additions = 1772;
        view.stats.deletions = 201;
        let mut w = DOCKED_MIN_WIDTH;
        while w <= 480.0 {
            let (_, shapes) = render_review_shapes(1400.0, w, view.clone());
            let totals: Vec<Rect> = ["+1772", "-201"]
                .iter()
                .map(|s| *find_text(&shapes, s).unwrap_or_else(|| panic!("{w}: {s} missing")))
                .collect();
            for toggle in ["Source", "IR", "Delta", "S"] {
                let r = find_text(&shapes, toggle).unwrap();
                for tr in &totals {
                    assert!(
                        !r.expand(2.0).intersects(*tr),
                        "{w}: totals {tr:?} overlap `{toggle}` {r:?}"
                    );
                }
            }
            w += 4.0;
        }
    }

    #[test]
    fn narrow_review_wraps_button_pairs_together_inside_the_steer_island() {
        let (mut islands, shapes) =
            render_review_shapes(1400.0, DOCKED_MIN_WIDTH, sample_busy_projection());
        islands.sort_by(|a, b| a.top().total_cmp(&b.top()));
        let steer = *islands.last().unwrap();
        let row_y = |label: &str| find_text(&shapes, label).unwrap().center().y;
        assert!(
            (row_y("Reject") - row_y("Constraint")).abs() < 2.0,
            "Reject and Constraint stay on one line"
        );
        assert!(
            (row_y("Snap") - row_y("Restore")).abs() < 2.0,
            "+ Snap and Restore must wrap together"
        );
        let last = find_text(&shapes, "Constraint").unwrap();
        assert!(
            last.bottom() <= steer.bottom() + 0.5,
            "wrapped Steer row must fit its island: {last:?} vs {steer:?}"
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
