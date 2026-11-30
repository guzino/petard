// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Sticky Steer Bar (constraints chips, inline Reject / + Constraint / + Snapshot / Restore
//! confirmation forms, Approve rev N with 409 stale banner, Approved -> Export menu) and
//! strictly scoped Review keyboard shortcuts (no single-key Approve shortcut).

use crate::icons;
use crate::review::feed::{
    ConstraintAuthor, ConstraintKind, DiffScope, ProjectionStatus, ProjectionViewDto,
    ReviewFeedState, StaleApproveErrorDto,
};
use crate::review::layout::ChangeUnit;
use crate::review::{
    DiffLayoutPref, ExportMode, NewConstraintRequest, ReviewAction, ReviewMode, ReviewViewState,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Key, Layout, Modifiers, RichText, Stroke, Ui,
    Vec2,
};
use std::sync::{Arc, Mutex};

/// Scoped keyboard commands recognized ONLY when the Human Review pane is hovered/focused and
/// no text input has focus. Explicitly omits any single-key Approve command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewShortcut {
    NextHunk,
    PrevHunk,
    NextUnit,
    PrevUnit,
    CycleLayout,
    ToggleExpanded,
    StepDownMode,
}

/// Pure input snapshot for `decide_review_shortcut` (unit-tested for isolation & safety).
#[derive(Debug, Clone, Copy, Default)]
pub struct ShortcutInput {
    pub pane_active: bool,
    pub wants_keyboard_input: bool,
    pub has_inline_form: bool,
    pub key_j: bool,
    pub key_k: bool,
    pub key_n: bool,
    pub key_p: bool,
    pub key_u: bool,
    pub key_shift_r: bool,
    pub key_esc: bool,
    /// Deliberately included to assert in tests that `A` / `Enter` never trigger Approve.
    pub key_a: bool,
    pub key_enter: bool,
}

/// Pure decision function enforcing strict pane scoping and zero single-key Approve binding.
pub fn decide_review_shortcut(inp: ShortcutInput) -> Option<ReviewShortcut> {
    if !inp.pane_active {
        return None;
    }
    // `Esc` closes an active inline Review form even while typing inside its TextEdit.
    if inp.key_esc && inp.has_inline_form {
        return Some(ReviewShortcut::StepDownMode);
    }
    if inp.wants_keyboard_input {
        return None;
    }
    if inp.key_esc {
        return Some(ReviewShortcut::StepDownMode);
    }
    if inp.key_shift_r {
        return Some(ReviewShortcut::ToggleExpanded);
    }
    if inp.key_j {
        return Some(ReviewShortcut::NextHunk);
    }
    if inp.key_k {
        return Some(ReviewShortcut::PrevHunk);
    }
    if inp.key_n {
        return Some(ReviewShortcut::NextUnit);
    }
    if inp.key_p {
        return Some(ReviewShortcut::PrevUnit);
    }
    if inp.key_u {
        return Some(ReviewShortcut::CycleLayout);
    }
    // `key_a` and `key_enter` intentionally produce `None` (no single-key Approve).
    let _ = (inp.key_a, inp.key_enter);
    None
}

/// Reads scoped keyboard shortcuts when pointer hovers or focus is inside the Review pane,
/// consuming `Esc` when handled so IR Graph never sees a stray Escape.
pub fn handle_review_shortcuts(
    ctx: &egui::Context,
    state: &mut ReviewViewState,
    units: &[ChangeUnit],
) {
    if crate::shortcuts::is_modal_open(ctx) {
        return;
    }
    let has_inline_form = state.has_inline_form();
    let pane_active = state.pane_hovered || has_inline_form;
    let wants_kb = ctx.wants_keyboard_input();

    let mut snap = ShortcutInput {
        pane_active,
        wants_keyboard_input: wants_kb,
        has_inline_form,
        ..Default::default()
    };

    if pane_active {
        ctx.input(|i| {
            let no_ctrl = !i.modifiers.ctrl && !i.modifiers.command && !i.modifiers.alt;
            snap.key_esc = i.key_pressed(Key::Escape);
            if no_ctrl && !i.modifiers.shift {
                snap.key_j = i.key_pressed(Key::J);
                snap.key_k = i.key_pressed(Key::K);
                snap.key_n = i.key_pressed(Key::N);
                snap.key_p = i.key_pressed(Key::P);
                snap.key_u = i.key_pressed(Key::U);
                snap.key_a = i.key_pressed(Key::A);
                snap.key_enter = i.key_pressed(Key::Enter);
            }
            if no_ctrl && i.modifiers.shift {
                snap.key_shift_r = i.key_pressed(Key::R);
            }
        });
    }

    let Some(cmd) = decide_review_shortcut(snap) else {
        return;
    };

    if cmd == ReviewShortcut::StepDownMode {
        ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::Escape);
        });
    }

    apply_shortcut_command(state, units, cmd);
}

pub fn apply_shortcut_command(
    state: &mut ReviewViewState,
    units: &[ChangeUnit],
    cmd: ReviewShortcut,
) {
    match cmd {
        ReviewShortcut::NextHunk => step_unit(state, units, true, true),
        ReviewShortcut::PrevHunk => step_unit(state, units, false, true),
        ReviewShortcut::NextUnit => step_unit(state, units, true, false),
        ReviewShortcut::PrevUnit => step_unit(state, units, false, false),
        ReviewShortcut::CycleLayout => {
            state.layout_pref = match state.layout_pref {
                DiffLayoutPref::Auto => DiffLayoutPref::Unified,
                DiffLayoutPref::Unified => DiffLayoutPref::Split,
                DiffLayoutPref::Split => DiffLayoutPref::Auto,
            };
        }
        ReviewShortcut::ToggleExpanded => state.toggle_docked_expanded(),
        ReviewShortcut::StepDownMode => {
            if state.has_inline_form() {
                state.close_inline_forms();
            } else {
                match state.mode {
                    ReviewMode::Expanded => {
                        state.mode = ReviewMode::Docked;
                        state.last_open_mode = ReviewMode::Docked;
                    }
                    ReviewMode::Docked => state.collapse(),
                    ReviewMode::Collapsed => {}
                }
            }
        }
    }
}

fn step_unit(state: &mut ReviewViewState, units: &[ChangeUnit], forward: bool, hunks_only: bool) {
    let candidates: Vec<&ChangeUnit> = if hunks_only {
        let h: Vec<&ChangeUnit> = units.iter().filter(|u| u.hunk_idx.is_some()).collect();
        if h.is_empty() {
            units.iter().collect()
        } else {
            h
        }
    } else {
        units.iter().collect()
    };
    if candidates.is_empty() {
        return;
    }
    let cur_idx = state
        .active_unit_id
        .as_deref()
        .and_then(|id| candidates.iter().position(|u| u.id == id));
    let next_idx = match (cur_idx, forward) {
        (None, true) => 0,
        (None, false) => candidates.len() - 1,
        (Some(i), true) => (i + 1) % candidates.len(),
        (Some(i), false) => (i + candidates.len() - 1) % candidates.len(),
    };
    let id = candidates[next_idx].id.clone();
    state.active_unit_id = Some(id.clone());
    state.pending_scroll_to_unit = Some(id);
}

/// Renders the growable upper portion of the Steer Bar (active constraint chips, 409 stale
/// banner, inline forms, transient feedback toast). Kept separate from `draw_steer_action_row`
/// so the primary buttons stay pinned at the bottom of the panel regardless of form/list height.
pub fn draw_steer_upper_chrome(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    actions: &mut Vec<ReviewAction>,
) {
    let active_constraints: Vec<_> = view.constraints.iter().filter(|c| c.active).collect();
    let has_upper = !active_constraints.is_empty()
        || view.working_tree_dirty
        || state.stale_approve_error.is_some()
        || state.has_inline_form()
        || state.action_feedback.is_some();

    if !has_upper {
        return;
    }

    ui.add_space(4.0);

    // 1. Active constraint chips (bounded scroll if many constraints wrap).
    if !active_constraints.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt("review_constraints_scroll")
            .max_height(52.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);
                    ui.label(RichText::new("Constraints:").size(10.5).color(t.muted));
                    for c in active_constraints {
                        draw_constraint_chip(ui, t, c, actions);
                    }
                });
            });
        ui.add_space(4.0);
    }

    // 2. Stale working tree / 409 Conflict banner.
    if view.working_tree_dirty || state.stale_approve_error.is_some() {
        draw_stale_banner(ui, t, view, feed_slot, &mut state.stale_approve_error);
        ui.add_space(4.0);
    }

    // 3. Inline forms (mutually exclusive).
    if let Some(snap_id) = state.pending_restore_snap.clone() {
        draw_restore_confirm_form(ui, t, &snap_id, state, actions);
        ui.add_space(4.0);
    } else if state.reject_open {
        draw_reject_form(ui, t, view, state, actions);
        ui.add_space(4.0);
    } else if state.constraint_open {
        draw_constraint_form(ui, t, state, actions);
        ui.add_space(4.0);
    } else if state.snapshot_open {
        draw_snapshot_form(ui, t, state, actions);
        ui.add_space(4.0);
    } else if state.commit_open || state.pr_open {
        if !offers_github_publish(state.github_backed, view.status) {
            state.commit_open = false;
            state.pr_open = false;
        } else if state.commit_open {
            draw_commit_form(ui, t, view, state, actions);
            ui.add_space(4.0);
        } else {
            draw_pr_form(ui, t, view, state, actions);
            ui.add_space(4.0);
        }
    }

    // 4. Transient action feedback toast (if any).
    if let Some((is_err, msg)) = state.action_feedback.clone() {
        ui.horizontal(|ui| {
            let color = if is_err { t.danger } else { t.ok };
            ui.label(RichText::new(msg).size(11.0).color(color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(egui::Button::new(icons::glyph(icons::REJECT, 12.0, t.muted)).frame(false))
                    .clicked()
                {
                    state.action_feedback = None;
                }
            });
        });
        ui.add_space(3.0);
    }
}

/// Island row gap. Same 6 pt as the silk gutter and the accountability strip.
pub const STEER_ROW_GAP: f32 = 6.0;
pub const STEER_BUTTON_H: f32 = 30.0;
/// Widths that hold the full label.
pub const STEER_REJECT_W: f32 = 84.0;
pub const STEER_CONSTRAINT_W: f32 = 108.0;
pub const STEER_FORCE_W: f32 = 128.0;
pub const STEER_APPROVE_W: f32 = 156.0;
pub const STEER_EXPORT_W: f32 = 96.0;
pub const STEER_COMMIT_W: f32 = 84.0;
pub const STEER_PR_W: f32 = 200.0;
pub const STEER_APPROVED_W: f32 = 180.0;

/// GitHub Commit and Commit and Create PR are drawn only while the host will
/// accept them. An exported revision is refused with 409, so it is not offered.
pub fn offers_github_publish(github_backed: bool, status: ProjectionStatus) -> bool {
    github_backed && status == ProjectionStatus::Approved
}
const STEER_ROW_TOP: f32 = 4.0;

/// How many lines the action row needs so every label stays intact at `inner_w`.
pub fn steer_action_row_count(inner_w: f32, approved: bool, show_github: bool) -> u32 {
    let mut widths = vec![STEER_REJECT_W, STEER_CONSTRAINT_W];
    if approved {
        widths.push(STEER_APPROVED_W);
        widths.push(STEER_EXPORT_W);
        if show_github {
            widths.push(STEER_COMMIT_W);
            widths.push(STEER_PR_W);
        }
    } else {
        widths.push(STEER_FORCE_W);
        widths.push(STEER_APPROVE_W);
    }
    if inner_w <= 0.0 {
        return widths.len() as u32;
    }
    let mut rows = 1u32;
    let mut used = 0.0f32;
    for w in widths {
        let gap = if used == 0.0 { 0.0 } else { STEER_ROW_GAP };
        if used > 0.0 && used + gap + w > inner_w + 0.5 {
            rows += 1;
            used = w;
        } else {
            used += gap + w;
        }
    }
    rows
}

/// One line stays 40 px, matching `pane::STEER_ACTION_ROW_HEIGHT`. A narrow pane grows by full
/// button rows plus the 6 pt gap.
pub fn steer_action_row_height(inner_w: f32, approved: bool, show_github: bool) -> f32 {
    let rows = steer_action_row_count(inner_w, approved, show_github).max(1);
    let content = STEER_ROW_TOP
        + STEER_BUTTON_H * rows as f32
        + STEER_ROW_GAP * rows.saturating_sub(1) as f32;
    content.max(40.0)
}

/// Renders the sticky bottom Steer action row (`Reject`, `+ Constraint`,
/// `Force approve`, `Approve rev N`, or `Approved` + `Export` + `Commit` +
/// `Commit and Create PR`). Labels stay whole. A narrow pane wraps onto another
/// line instead of overlapping.
pub fn draw_steer_action_row(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    ui.add_space(STEER_ROW_TOP);

    let busy = state.action_in_flight;
    let is_approved = matches!(
        view.status,
        ProjectionStatus::Approved | ProjectionStatus::Exported
    );
    let show_github = offers_github_publish(state.github_backed, view.status);
    let width = ui.available_width();
    if steer_action_row_count(width, is_approved, show_github) <= 1 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = STEER_ROW_GAP;
            draw_reject_button(ui, t, view, state, busy, is_approved);
            draw_constraint_button(ui, t, state, busy);
            let rest = ui.available_width().max(0.0);
            ui.allocate_ui_with_layout(
                Vec2::new(rest, STEER_BUTTON_H),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = STEER_ROW_GAP;
                    draw_decision_cluster(ui, t, view, state, actions, busy, is_approved);
                },
            );
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(STEER_ROW_GAP, STEER_ROW_GAP);
            draw_reject_button(ui, t, view, state, busy, is_approved);
            draw_constraint_button(ui, t, state, busy);
            draw_decision_cluster_reading_order(ui, t, view, state, actions, busy, is_approved);
        });
    }
}

fn draw_reject_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    busy: bool,
    is_approved: bool,
) {
    let can_reject = !busy && view.revision > 0 && !is_approved;
    let reject_btn = egui::Button::new(
        RichText::new(format!("{}  Reject", icons::REJECT))
            .size(12.5)
            .color(if can_reject { t.ink } else { t.muted }),
    )
    .fill(t.bg_elevated)
    .stroke(Stroke::new(
        1.0_f32,
        if can_reject {
            t.danger.gamma_multiply(0.75)
        } else {
            t.border.gamma_multiply(0.5)
        },
    ))
    .corner_radius(CornerRadius::same(5))
    .min_size(Vec2::new(STEER_REJECT_W, STEER_BUTTON_H));
    if ui.add_enabled(can_reject, reject_btn).clicked() {
        state.open_reject_form();
    }
}

fn draw_constraint_button(ui: &mut Ui, t: &Tokens, state: &mut ReviewViewState, busy: bool) {
    let constraint_btn = egui::Button::new(RichText::new("+ Constraint").size(12.0).color(t.cyan))
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.65)))
        .corner_radius(CornerRadius::same(5))
        .min_size(Vec2::new(STEER_CONSTRAINT_W, STEER_BUTTON_H));
    if ui.add_enabled(!busy, constraint_btn).clicked() {
        state.open_constraint_form();
    }
}

/// Right-to-left: Approve (or Export) is the rightmost control, Force approve sits on its left.
fn draw_decision_cluster(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
    is_approved: bool,
) {
    if is_approved {
        draw_pr_button(ui, t, view, state, busy);
        draw_commit_button(ui, t, view, state, busy);
        draw_export_menu_and_badge(ui, t, view.revision, busy, actions);
    } else {
        draw_approve_button(ui, t, view, state, actions, busy);
        draw_force_button(ui, t, view, state, actions, busy);
    }
}

/// Reading order for a wrapped row: Force approve, then Approve. Export follows the Approved label.
fn draw_decision_cluster_reading_order(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
    is_approved: bool,
) {
    if is_approved {
        ui.allocate_ui(Vec2::new(STEER_APPROVED_W, STEER_BUTTON_H), |ui| {
            ui.label(
                RichText::new(format!("Approved {} rev {}", icons::APPROVE, view.revision))
                    .size(11.5)
                    .strong()
                    .color(t.ok),
            );
        });
        draw_export_button(ui, view.revision, busy, actions);
        draw_commit_button(ui, t, view, state, busy);
        draw_pr_button(ui, t, view, state, busy);
    } else {
        draw_force_button(ui, t, view, state, actions, busy);
        draw_approve_button(ui, t, view, state, actions, busy);
    }
}

fn draw_force_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
) {
    let can_force = force_approve_button_enabled(view, state.stale_approve_error.is_some(), busy);
    let force_btn = egui::Button::new(
        RichText::new("Force approve")
            .size(12.0)
            .color(if can_force { t.ink } else { t.muted }),
    )
    .fill(t.bg_elevated)
    .stroke(Stroke::new(
        1.0_f32,
        if can_force {
            t.border
        } else {
            t.border.gamma_multiply(0.5)
        },
    ))
    .corner_radius(CornerRadius::same(5))
    .min_size(Vec2::new(STEER_FORCE_W, STEER_BUTTON_H));
    let force_resp = ui.add_enabled(can_force, force_btn);
    if force_resp.clicked() {
        actions.push(ReviewAction::ForceApprove {
            revision: view.revision,
        });
    }
    if !can_force {
        force_resp.on_disabled_hover_text(if busy {
            "Action in flight"
        } else if view.revision == 0 {
            "Nothing changed since the review baseline"
        } else {
            "Force approve is for a stale or unproposed tree"
        });
    }
}

fn draw_approve_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
) {
    let can_approve = approve_button_enabled(
        view.revision,
        view.status,
        view.working_tree_dirty,
        state.stale_approve_error.is_some(),
        busy,
    );
    let label = if view.revision > 0 {
        format!("{}  Approve rev {}", icons::APPROVE, view.revision)
    } else {
        format!("{}  Approve", icons::APPROVE)
    };
    let approve_btn = egui::Button::new(
        RichText::new(label)
            .size(12.5)
            .strong()
            .color(if can_approve { Color32::WHITE } else { t.muted }),
    )
    .fill(if can_approve {
        t.purple_deep
    } else {
        t.bg_elevated
    })
    .corner_radius(CornerRadius::same(5))
    .min_size(Vec2::new(STEER_APPROVE_W, STEER_BUTTON_H));
    let resp = ui.add_enabled(can_approve, approve_btn);
    if resp.clicked() {
        actions.push(ReviewAction::Approve {
            revision: view.revision,
            note: None,
        });
    }
    if !can_approve {
        let tip = if view.working_tree_dirty || state.stale_approve_error.is_some() {
            "Working tree changed since proposed revision - review delta first"
        } else if view.status != ProjectionStatus::Proposed {
            "Only a Proposed revision can be approved"
        } else {
            "Action in flight"
        };
        resp.on_disabled_hover_text(tip);
    }
}

/// Pure guard for enabling `Approve rev N`.
pub fn approve_button_enabled(
    revision: u32,
    status: ProjectionStatus,
    working_tree_dirty: bool,
    has_stale_error: bool,
    action_in_flight: bool,
) -> bool {
    revision > 0
        && status == ProjectionStatus::Proposed
        && !working_tree_dirty
        && !has_stale_error
        && !action_in_flight
}

/// Secondary override next to Approve. Enabled only for the cases the normal
/// gate still rejects: a dirty Proposed revision, or a live diff with no revision yet.
pub fn force_approve_button_enabled(
    view: &ProjectionViewDto,
    has_stale_error: bool,
    action_in_flight: bool,
) -> bool {
    if action_in_flight {
        return false;
    }
    let latest = view
        .history
        .iter()
        .map(|h| h.rev)
        .max()
        .unwrap_or(view.revision);
    if view.revision != latest {
        return false;
    }
    if let Some(decision) = view
        .history
        .iter()
        .find(|h| h.rev == latest)
        .map(|h| h.status)
    {
        if decision != ProjectionStatus::Proposed {
            return false;
        }
        return view.working_tree_dirty
            || has_stale_error
            || view.status == ProjectionStatus::Evolving;
    }
    if view.revision > 0 {
        if view.status != ProjectionStatus::Proposed && view.status != ProjectionStatus::Evolving {
            return false;
        }
        return view.working_tree_dirty
            || has_stale_error
            || view.status == ProjectionStatus::Evolving;
    }
    view.status == ProjectionStatus::Evolving
}

fn draw_constraint_chip(
    ui: &mut Ui,
    t: &Tokens,
    c: &crate::review::feed::ConstraintItemDto,
    actions: &mut Vec<ReviewAction>,
) {
    let (fill, border, kind_label) = match c.kind {
        ConstraintKind::Contract => (
            t.purple.gamma_multiply(0.22),
            t.purple.gamma_multiply(0.65),
            "Contract",
        ),
        ConstraintKind::Intent => (t.bg_elevated, t.cyan.gamma_multiply(0.65), "Intent"),
    };
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new(format!("{kind_label}: {}", short_text(&c.text, 34)))
                        .size(10.5)
                        .color(t.ink),
                )
                .on_hover_text(&c.text);
                if c.author == ConstraintAuthor::Agent {
                    ui.label(RichText::new("agent").monospace().size(9.5).color(t.muted))
                        .on_hover_text("Agent-authored constraint (via MCP apply_constraint)");
                }
                let retire = ui
                    .add(egui::Button::new(icons::glyph(icons::REJECT, 11.0, t.muted)).frame(false))
                    .on_hover_text("Retire constraint (DELETE /api/constraints/:id)");
                if retire.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if retire.clicked() {
                    actions.push(ReviewAction::RetireConstraint(c.id.clone()));
                }
            });
        });
}

fn draw_stale_banner(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    feed_slot: &Arc<Mutex<ReviewFeedState>>,
    stale_slot: &mut Option<StaleApproveErrorDto>,
) {
    let changed_files: Vec<String> = stale_slot
        .as_ref()
        .map(|e| e.changed_files.clone())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| view.changed_since_proposed.clone());

    let files_note = if changed_files.is_empty() {
        String::new()
    } else {
        format!(" ({})", changed_files.join(", "))
    };
    let rev = stale_slot
        .as_ref()
        .map(|e| e.current_rev)
        .unwrap_or(view.revision);

    egui::Frame::NONE
        .fill(t.amber.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, t.amber.gamma_multiply(0.60)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Stale (409): working tree changed since rev {rev}{files_note}"
                    ))
                    .size(11.0)
                    .color(t.amber),
                );
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("View delta").size(10.5).strong().color(t.ink),
                        )
                        .fill(t.bg_elevated)
                        .stroke(Stroke::new(1.0_f32, t.amber.gamma_multiply(0.7)))
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    if let Ok(mut g) = feed_slot.lock() {
                        g.query.scope = DiffScope::Delta;
                        g.query.rev = None;
                        g.query_dirty = true;
                    }
                    *stale_slot = None;
                }
            });
        });
}

fn draw_reject_form(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("Reject rev {} (note required)", view.revision))
                    .strong()
                    .size(11.5)
                    .color(t.danger),
            );
            ui.add_space(4.0);
            let edit = ui.add(
                egui::TextEdit::multiline(&mut state.reject_note)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("Describe what the agent should fix... (Ctrl+Enter to submit)"),
            );
            let ctrl_enter = edit.has_focus()
                && ui.input(|i| {
                    (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::Enter)
                });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(hunk_id) = state.active_unit_id.as_deref() {
                    if !hunk_id.starts_with("file:") {
                        ui.checkbox(
                            &mut state.reject_attach_hunk,
                            RichText::new(format!("Attach current hunk ({hunk_id})"))
                                .size(10.5)
                                .color(t.muted),
                        );
                    }
                }
                ui.checkbox(
                    &mut state.reject_add_constraint,
                    RichText::new("Also add as constraint")
                        .size(10.5)
                        .color(t.muted),
                );
            });

            if state.reject_add_constraint {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.reject_constraint_text)
                            .desired_width(ui.available_width())
                            .hint_text("Persistent rule (optional)..."),
                    );
                });
            }

            let trimmed = state.reject_note.trim().to_string();
            let can_submit = !trimmed.is_empty();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let submit_clicked = ui
                    .add_enabled(
                        can_submit,
                        egui::Button::new(
                            RichText::new("Submit Reject")
                                .size(11.5)
                                .strong()
                                .color(if can_submit { Color32::WHITE } else { t.muted }),
                        )
                        .fill(if can_submit {
                            t.danger.gamma_multiply(0.85)
                        } else {
                            t.bg_panel
                        })
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked();
                if (submit_clicked || (ctrl_enter && can_submit)) && can_submit {
                    let hunk_ids = if state.reject_attach_hunk {
                        state
                            .active_unit_id
                            .clone()
                            .filter(|id| !id.starts_with("file:"))
                            .into_iter()
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let constraint = if state.reject_add_constraint {
                        let ctext = state.reject_constraint_text.trim().to_string();
                        (!ctext.is_empty()).then_some(NewConstraintRequest {
                            kind: ConstraintKind::Intent,
                            text: ctext,
                        })
                    } else {
                        None
                    };
                    actions.push(ReviewAction::Reject {
                        revision: view.revision,
                        reason: trimmed,
                        hunk_ids,
                        constraint,
                    });
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_constraint_form(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Add Human Constraint")
                        .strong()
                        .size(11.5)
                        .color(t.cyan),
                );
                ui.add_space(6.0);
                if ui
                    .selectable_label(
                        state.constraint_kind == ConstraintKind::Contract,
                        RichText::new("Contract").size(10.5).color(t.purple),
                    )
                    .clicked()
                {
                    state.constraint_kind = ConstraintKind::Contract;
                }
                if ui
                    .selectable_label(
                        state.constraint_kind == ConstraintKind::Intent,
                        RichText::new("Intent").size(10.5).color(t.cyan),
                    )
                    .clicked()
                {
                    state.constraint_kind = ConstraintKind::Intent;
                }
            });
            ui.add_space(4.0);
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.constraint_draft)
                    .desired_width(f32::INFINITY)
                    .hint_text("Rule injected into IR & agent prompt..."),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let trimmed = state.constraint_draft.trim().to_string();
            let can_apply = !trimmed.is_empty();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let apply_clicked = ui
                    .add_enabled(
                        can_apply,
                        egui::Button::new(
                            RichText::new("Apply")
                                .size(11.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(if can_apply { t.purple_deep } else { t.bg_panel })
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked();
                if (apply_clicked || enter) && can_apply {
                    actions.push(ReviewAction::AddConstraint(NewConstraintRequest {
                        kind: state.constraint_kind,
                        text: trimmed,
                    }));
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_snapshot_form(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new("Create Snapshot")
                    .strong()
                    .size(11.5)
                    .color(t.ink),
            );
            ui.add_space(4.0);
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.snapshot_note)
                    .desired_width(f32::INFINITY)
                    .hint_text("Snapshot note..."),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let save = ui
                    .add(
                        egui::Button::new(RichText::new("Save Snapshot").size(11.0).color(t.ink))
                            .fill(t.purple_deep)
                            .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked();
                if save || enter {
                    let note = state.snapshot_note.trim().to_string();
                    actions.push(ReviewAction::CreateSnapshot { note });
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_restore_confirm_form(
    ui: &mut Ui,
    t: &Tokens,
    snap_id: &str,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.danger.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.65)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Restore snapshot {snap_id}? Current workspace & IR will be reverted."
                ))
                .size(11.5)
                .color(t.ink),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Confirm Restore")
                                .size(11.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(t.danger.gamma_multiply(0.85))
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    actions.push(ReviewAction::RestoreSnapshot(snap_id.to_string()));
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_commit_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    busy: bool,
) {
    if !offers_github_publish(state.github_backed, view.status) {
        return;
    }
    let enabled = !busy && view.revision > 0 && !view.working_tree_dirty;
    let button = egui::Button::new(
        RichText::new("Commit")
            .size(12.0)
            .strong()
            .color(if enabled { Color32::WHITE } else { t.muted }),
    )
    .fill(if enabled {
        t.purple_deep
    } else {
        t.bg_elevated
    })
    .corner_radius(CornerRadius::same(5))
    .min_size(Vec2::new(STEER_COMMIT_W, STEER_BUTTON_H));
    if ui.add_enabled(enabled, button).clicked() {
        state.open_commit_form(view);
    }
}

fn draw_pr_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    busy: bool,
) {
    if !offers_github_publish(state.github_backed, view.status) {
        return;
    }
    let enabled = !busy && view.revision > 0 && !view.working_tree_dirty;
    let button = egui::Button::new(
        RichText::new("Commit and Create PR")
            .size(12.0)
            .strong()
            .color(if enabled { Color32::WHITE } else { t.muted }),
    )
    .fill(if enabled {
        t.purple_deep
    } else {
        t.bg_elevated
    })
    .corner_radius(CornerRadius::same(5))
    .min_size(Vec2::new(STEER_PR_W, STEER_BUTTON_H));
    if ui.add_enabled(enabled, button).clicked() {
        state.open_pr_form(view);
    }
}

fn draw_commit_form(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(RichText::new("Commit").strong().size(11.5).color(t.ink));
            ui.add_space(4.0);
            ui.label(RichText::new("Base branch").size(10.5).color(t.muted));
            ui.add(egui::TextEdit::singleline(&mut state.pr_base).desired_width(f32::INFINITY));
            ui.label(RichText::new("Head branch").size(10.5).color(t.muted));
            ui.add(egui::TextEdit::singleline(&mut state.pr_head).desired_width(f32::INFINITY));
            ui.checkbox(
                &mut state.pr_update_existing,
                RichText::new("Update existing branch (commit to an open PR)")
                    .size(10.5)
                    .color(t.ink),
            );
            ui.label(RichText::new("Commit message").size(10.5).color(t.muted));
            ui.add(
                egui::TextEdit::multiline(&mut state.pr_message)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let ready = !state.pr_base.trim().is_empty()
                    && !state.pr_head.trim().is_empty()
                    && !state.pr_message.trim().is_empty();
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(RichText::new("Commit").size(11.0).color(if ready {
                            Color32::WHITE
                        } else {
                            t.muted
                        }))
                        .fill(if ready { t.purple_deep } else { t.bg_elevated })
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    actions.push(ReviewAction::Commit {
                        project_id: view.project_id.clone(),
                        revision: view.revision,
                        worktree_hash: view.tree_hash.clone(),
                        base_branch: state.pr_base.trim().to_string(),
                        head_branch: state.pr_head.trim().to_string(),
                        commit_message: state.pr_message.clone(),
                        update_existing: state.pr_update_existing,
                    });
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_pr_form(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new("Commit and Create PR")
                    .strong()
                    .size(11.5)
                    .color(t.ink),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("Base branch").size(10.5).color(t.muted));
            ui.add(egui::TextEdit::singleline(&mut state.pr_base).desired_width(f32::INFINITY));
            ui.label(RichText::new("Head branch").size(10.5).color(t.muted));
            ui.add(egui::TextEdit::singleline(&mut state.pr_head).desired_width(f32::INFINITY));
            ui.checkbox(
                &mut state.pr_update_existing,
                RichText::new("Update existing branch if already pushed")
                    .size(10.5)
                    .color(t.ink),
            );
            ui.label(RichText::new("Commit message").size(10.5).color(t.muted));
            ui.add(
                egui::TextEdit::multiline(&mut state.pr_message)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            );
            ui.label(
                RichText::new("Pull request title")
                    .size(10.5)
                    .color(t.muted),
            );
            ui.add(egui::TextEdit::singleline(&mut state.pr_title).desired_width(f32::INFINITY));
            ui.label(RichText::new("Pull request body").size(10.5).color(t.muted));
            ui.add(
                egui::TextEdit::multiline(&mut state.pr_body)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            ui.checkbox(
                &mut state.pr_draft,
                RichText::new("Draft pull request").size(11.0).color(t.ink),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let ready = !state.pr_base.trim().is_empty()
                    && !state.pr_head.trim().is_empty()
                    && !state.pr_message.trim().is_empty()
                    && !state.pr_title.trim().is_empty();
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(
                            RichText::new("Commit and Create PR")
                                .size(11.0)
                                .color(if ready { Color32::WHITE } else { t.muted }),
                        )
                        .fill(if ready { t.purple_deep } else { t.bg_elevated })
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    actions.push(ReviewAction::CreatePr {
                        project_id: view.project_id.clone(),
                        revision: view.revision,
                        worktree_hash: view.tree_hash.clone(),
                        base_branch: state.pr_base.trim().to_string(),
                        head_branch: state.pr_head.trim().to_string(),
                        commit_message: state.pr_message.clone(),
                        title: state.pr_title.trim().to_string(),
                        body: state.pr_body.clone(),
                        draft: state.pr_draft,
                        update_existing: state.pr_update_existing,
                    });
                    state.close_inline_forms();
                }
                if ui
                    .button(RichText::new("Cancel").size(11.0).color(t.muted))
                    .clicked()
                {
                    state.close_inline_forms();
                }
            });
        });
}

fn draw_export_menu_and_badge(
    ui: &mut Ui,
    t: &Tokens,
    revision: u32,
    busy: bool,
    actions: &mut Vec<ReviewAction>,
) {
    draw_export_button(ui, revision, busy, actions);
    ui.allocate_ui(Vec2::new(STEER_APPROVED_W, STEER_BUTTON_H), |ui| {
        ui.label(
            RichText::new(format!("Approved {} rev {revision}", icons::APPROVE))
                .size(11.5)
                .strong()
                .color(t.ok),
        );
    });
}

fn draw_export_button(ui: &mut Ui, revision: u32, busy: bool, actions: &mut Vec<ReviewAction>) {
    ui.add_enabled_ui(!busy, |ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(STEER_EXPORT_W, STEER_BUTTON_H),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.menu_button(
                    RichText::new("Export")
                        .size(12.0)
                        .strong()
                        .color(Color32::WHITE),
                    |ui| {
                        if ui.button("Copy Patch (git apply)").clicked() {
                            actions.push(ReviewAction::CopyPatch { revision });
                            ui.close_menu();
                        }
                        if ui
                            .button("Download Patch (/review/ACCEPTED.rev-N.patch)")
                            .clicked()
                        {
                            actions.push(ReviewAction::Export {
                                revision,
                                mode: ExportMode::Patch,
                            });
                            ui.close_menu();
                        }
                        if ui
                            .button(format!("Commit to Local Branch (petard/rev-{revision})"))
                            .clicked()
                        {
                            actions.push(ReviewAction::Export {
                                revision,
                                mode: ExportMode::Branch,
                            });
                            ui.close_menu();
                        }
                    },
                );
            },
        );
    });
}

fn short_text(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_never_fire_outside_review_pane_or_while_typing() {
        // Inactive pane: nothing fires.
        let inactive = ShortcutInput {
            pane_active: false,
            key_j: true,
            key_esc: true,
            key_shift_r: true,
            ..Default::default()
        };
        assert_eq!(decide_review_shortcut(inactive), None);

        // Typing in a text input: navigation keys do not fire, but Esc closes inline form.
        let typing = ShortcutInput {
            pane_active: true,
            wants_keyboard_input: true,
            has_inline_form: true,
            key_j: true,
            key_u: true,
            ..Default::default()
        };
        assert_eq!(decide_review_shortcut(typing), None);

        let typing_esc = ShortcutInput {
            pane_active: true,
            wants_keyboard_input: true,
            has_inline_form: true,
            key_esc: true,
            ..Default::default()
        };
        assert_eq!(
            decide_review_shortcut(typing_esc),
            Some(ReviewShortcut::StepDownMode)
        );
    }

    #[test]
    fn shortcuts_never_bind_single_key_approve_and_step_down_cleanly() {
        let approve_attempt = ShortcutInput {
            pane_active: true,
            key_a: true,
            key_enter: true,
            ..Default::default()
        };
        assert_eq!(
            decide_review_shortcut(approve_attempt),
            None,
            "Approve must NEVER have a single-key shortcut"
        );

        let mut state = ReviewViewState {
            mode: ReviewMode::Expanded,
            reject_open: true,
            ..Default::default()
        };
        // Step 1: Esc closes inline form first.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert!(!state.reject_open);
        assert_eq!(state.mode, ReviewMode::Expanded);
        // Step 2: Esc steps Expanded -> Docked.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert_eq!(state.mode, ReviewMode::Docked);
        // Step 3: Esc steps Docked -> Collapsed.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert_eq!(state.mode, ReviewMode::Collapsed);
    }

    #[test]
    fn approve_guard_blocks_stale_or_non_proposed_revisions() {
        assert!(approve_button_enabled(
            3,
            ProjectionStatus::Proposed,
            false,
            false,
            false
        ));
        assert!(!approve_button_enabled(
            3,
            ProjectionStatus::Proposed,
            true,
            false,
            false
        ));
        assert!(!approve_button_enabled(
            3,
            ProjectionStatus::Proposed,
            false,
            true,
            false
        ));
        assert!(!approve_button_enabled(
            3,
            ProjectionStatus::Evolving,
            false,
            false,
            false
        ));
        assert!(!approve_button_enabled(
            0,
            ProjectionStatus::Proposed,
            false,
            false,
            false
        ));
    }

    fn brief(rev: u32, status: ProjectionStatus) -> crate::review::feed::RevisionBriefDto {
        crate::review::feed::RevisionBriefDto {
            rev,
            status,
            ..Default::default()
        }
    }

    fn view_at(revision: u32, status: ProjectionStatus) -> ProjectionViewDto {
        ProjectionViewDto {
            revision,
            status,
            ..Default::default()
        }
    }

    #[test]
    fn force_approve_is_only_the_override() {
        let mut stale = view_at(1, ProjectionStatus::Evolving);
        stale.working_tree_dirty = true;
        stale.history = vec![brief(1, ProjectionStatus::Proposed)];
        assert!(force_approve_button_enabled(&stale, false, false));
        assert!(!approve_button_enabled(
            1,
            ProjectionStatus::Evolving,
            true,
            false,
            false
        ));

        let mut clean = view_at(1, ProjectionStatus::Proposed);
        clean.history = vec![brief(1, ProjectionStatus::Proposed)];
        assert!(!force_approve_button_enabled(&clean, false, false));
        assert!(approve_button_enabled(
            1,
            ProjectionStatus::Proposed,
            false,
            false,
            false
        ));

        let mut unproposed = view_at(0, ProjectionStatus::Evolving);
        assert!(force_approve_button_enabled(&unproposed, false, false));
        unproposed.status = ProjectionStatus::Idle;
        assert!(!force_approve_button_enabled(&unproposed, false, false));

        let mut rejected = view_at(1, ProjectionStatus::Evolving);
        rejected.working_tree_dirty = true;
        rejected.history = vec![brief(1, ProjectionStatus::NeedsRevision)];
        assert!(!force_approve_button_enabled(&rejected, false, false));

        let mut older = view_at(1, ProjectionStatus::Proposed);
        older.working_tree_dirty = true;
        older.history = vec![
            brief(1, ProjectionStatus::Proposed),
            brief(2, ProjectionStatus::Proposed),
        ];
        assert!(!force_approve_button_enabled(&older, true, false));
        assert!(!force_approve_button_enabled(&stale, false, true));
    }

    #[test]
    fn steer_row_wraps_on_a_narrow_pane_and_keeps_full_labels() {
        let wide = steer_action_row_count(900.0, false, false);
        assert_eq!(wide, 1);
        assert_eq!(steer_action_row_height(900.0, false, false), 40.0);

        let docked = 300.0;
        let rows = steer_action_row_count(docked, false, false);
        assert!(rows >= 2, "narrow pane should wrap, got {rows} rows");
        assert!(steer_action_row_height(docked, false, false) > 40.0);

        let widths = [
            STEER_REJECT_W,
            STEER_CONSTRAINT_W,
            STEER_FORCE_W,
            STEER_APPROVE_W,
        ];
        for w in widths {
            assert!(
                w <= docked,
                "a single label must fit the narrow pane: {w} > {docked}"
            );
        }
        let mut used = 0.0f32;
        let mut line = 1u32;
        for w in widths {
            let gap = if used == 0.0 { 0.0 } else { STEER_ROW_GAP };
            if used > 0.0 && used + gap + w > docked + 0.5 {
                line += 1;
                used = w;
            } else {
                used += gap + w;
            }
            assert!(used <= docked + 0.5, "line {line} overflowed: {used}");
        }
        assert_eq!(line, rows);
        assert!((STEER_ROW_GAP - 6.0).abs() < f32::EPSILON);
    }

    #[test]
    fn exported_revision_is_not_offered_a_github_commit() {
        assert!(offers_github_publish(true, ProjectionStatus::Approved));
        assert!(!offers_github_publish(true, ProjectionStatus::Exported));
        assert!(!offers_github_publish(true, ProjectionStatus::Proposed));
        assert!(!offers_github_publish(false, ProjectionStatus::Approved));
        let approved = steer_action_row_count(2000.0, true, true);
        let exported = steer_action_row_count(2000.0, true, false);
        assert_eq!(approved, 1);
        assert_eq!(exported, 1);
        assert!(
            steer_action_row_height(360.0, true, true)
                >= steer_action_row_height(360.0, true, false)
        );
    }
}
