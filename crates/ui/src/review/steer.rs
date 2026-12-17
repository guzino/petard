// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Sticky Steer Bar (constraints chips, inline Reject / + Constraint / + Snapshot / Restore
//! confirmation forms, Approve rev N with 409 stale banner, Approved -> Export menu) and
//! strictly scoped Review keyboard shortcuts (no single-key Approve shortcut).

use crate::chat::palette::{paint_glyph_icon, GlyphIcon, CODE_TEXT};
use crate::icons;
use crate::review::feed::{
    ConstraintAuthor, ConstraintKind, DiffScope, ProjectionStatus, ProjectionViewDto,
    ReviewFeedState, StaleApproveErrorDto,
};
use crate::review::layout::ChangeUnit;
use crate::review::{
    DiffLayoutPref, NewConstraintRequest, ReviewAction, ReviewMode, ReviewViewState,
};
use crate::shell::{
    self, SegmentOption, TextInputOptions, CONTROL_BG, CONTROL_HEIGHT, CONTROL_RADIUS,
    CONTROL_SELECTED_BG, INPUT_BG, ISLAND_RADIUS, SHELL_GUTTER_X,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Modal,
    Modifiers, Pos2, Rect, RichText, Sense, Shape, Stroke, Ui, UiBuilder, Vec2,
};
use std::hash::Hash;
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
    /// `X`: toggle the reviewed check of the active hunk (#278). Not Approve.
    ToggleReviewed,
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
    pub key_x: bool,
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
    if inp.key_x {
        return Some(ReviewShortcut::ToggleReviewed);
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
    let pane_active = state.dock.pane_hovered || has_inline_form;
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
                snap.key_x = i.key_pressed(Key::X);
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
        ReviewShortcut::ToggleReviewed => toggle_active_reviewed(state, units),
        ReviewShortcut::StepDownMode => {
            if state.has_inline_form() {
                state.close_inline_forms();
            } else {
                match state.dock.mode {
                    ReviewMode::Expanded => {
                        state.dock.mode = ReviewMode::Docked;
                        state.dock.last_open_mode = ReviewMode::Docked;
                    }
                    ReviewMode::Docked => state.collapse(),
                    ReviewMode::Collapsed => {}
                }
            }
        }
    }
}

/// Toggles the reviewed check of the active hunk. A whole-file unit (no hunks) has no check;
/// with no active hunk it does nothing, so `X` never marks something the reviewer has not
/// stepped to.
fn toggle_active_reviewed(state: &mut ReviewViewState, units: &[ChangeUnit]) {
    let Some(id) = state.active_unit_id.as_deref() else {
        return;
    };
    if !units.iter().any(|u| u.id == id && u.hunk_idx.is_some()) {
        return;
    }
    let id = id.to_string();
    if !state.reviewed_hunks.remove(&id) {
        state.reviewed_hunks.insert(id);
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
    let has_inline_steer_form = state.pending_restore_snap.is_some()
        || state.reject_open
        || state.constraint_open
        || state.snapshot_open;
    let has_upper = !active_constraints.is_empty()
        || view.working_tree_dirty
        || state.stale_approve_error.is_some()
        || has_inline_steer_form;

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
    }
}

/// Island row gap. Same 6 pt as the silk gutter and the accountability strip.
pub const STEER_ROW_GAP: f32 = 6.0;
pub const STEER_BUTTON_H: f32 = CONTROL_HEIGHT;
/// Widths that hold the full label.
pub const STEER_REJECT_W: f32 = 84.0;
pub const STEER_CONSTRAINT_W: f32 = 108.0;
pub const STEER_FORCE_W: f32 = 128.0;
pub const STEER_APPROVE_W: f32 = 156.0;
pub const STEER_COMMIT_W: f32 = 84.0;
pub const STEER_PR_W: f32 = 200.0;
pub const STEER_EXPORT_W: f32 = 84.0;

/// GitHub Commit and Commit and Create PR are drawn only while the host will accept them
/// (an approved revision on a GitHub-backed project). Git actions are the only way an
/// approved revision leaves the review store.
pub fn offers_github_publish(github_backed: bool, status: ProjectionStatus) -> bool {
    github_backed && status == ProjectionStatus::Approved
}
const STEER_ROW_TOP: f32 = 4.0;
/// Gap between the action buttons of an inline Steer form.
const FORM_BUTTON_GAP: f32 = 8.0;

/// How many lines the action row needs so every label stays intact at `inner_w`.
pub fn steer_action_row_count(inner_w: f32, approved: bool, show_github: bool) -> u32 {
    let lead = [STEER_REJECT_W, STEER_CONSTRAINT_W];
    // Export (#978) is offered for every signed approved revision, GitHub-backed or not.
    let decision: &[f32] = if approved {
        if show_github {
            // Reading order: the Commit pair first, so a wrap never splits it.
            &[STEER_COMMIT_W, STEER_PR_W, STEER_EXPORT_W]
        } else {
            &[STEER_EXPORT_W]
        }
    } else {
        &[STEER_FORCE_W, STEER_APPROVE_W]
    };
    if inner_w <= 0.0 {
        return (lead.len() + decision.len()) as u32;
    }
    let one_line: f32 = lead.iter().chain(decision).sum::<f32>()
        + STEER_ROW_GAP * (lead.len() + decision.len()).saturating_sub(1) as f32;
    if one_line <= inner_w + 0.5 {
        return 1;
    }
    // Wrapped: the edit actions and the decision cluster each start their own line, so a pair
    // like Commit / Commit and Create PR never splits with one button left behind.
    greedy_rows(&lead, inner_w) + greedy_rows(decision, inner_w)
}

fn greedy_rows(widths: &[f32], inner_w: f32) -> u32 {
    let mut rows = 0u32;
    let mut used = 0.0f32;
    for &w in widths {
        if rows == 0 || used + STEER_ROW_GAP + w > inner_w + 0.5 {
            rows += 1;
            used = w;
        } else {
            used += STEER_ROW_GAP + w;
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
/// `Force approve`, `Approve rev N`, or (once approved) `Commit` +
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
    if let Some(line) = base_commit_line(view) {
        ui.label(RichText::new(line).monospace().size(10.5).color(t.muted))
            .on_hover_text(BASE_COMMIT_TIP);
    }

    let busy = state.action_in_flight;
    // An approval with no valid signature (#782) is not one Commit accepts: offer Approve
    // (of the diff on screen) instead of the git actions.
    let is_approved = view.status == ProjectionStatus::Approved && !approval_unsigned(view);
    let show_github = is_approved && offers_github_publish(state.github_backed, view.status);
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
        // Edit actions on one line, the decision cluster on the next (matching
        // `steer_action_row_count`).
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = STEER_ROW_GAP;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(STEER_ROW_GAP, STEER_ROW_GAP);
                draw_reject_button(ui, t, view, state, busy, is_approved);
                draw_constraint_button(ui, t, state, busy);
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(STEER_ROW_GAP, STEER_ROW_GAP);
                draw_decision_cluster_reading_order(ui, t, view, state, actions, busy, is_approved);
            });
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
    let can_reject =
        !busy && view.revision > 0 && !is_approved && view.status != ProjectionStatus::Approved;
    let label = format!("{}  Reject", icons::REJECT);
    if shell::themed_danger_button(ui, t, &label, can_reject).clicked() {
        state.open_reject_form();
    }
}

fn draw_constraint_button(ui: &mut Ui, t: &Tokens, state: &mut ReviewViewState, busy: bool) {
    if shell::themed_button_with_icon(
        ui,
        t,
        Some(shell::KitIcon::Plus),
        "Constraint",
        shell::ButtonVariant::Secondary,
        !busy,
    )
    .clicked()
    {
        state.open_constraint_form();
    }
}

/// Right-to-left: Approve (or the git actions) is the rightmost control, Force approve sits on its left.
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
        draw_export_button(ui, t, view, state, actions, busy);
    } else {
        draw_approve_button(ui, t, view, state, actions, busy);
        draw_force_button(ui, t, view, state, actions, busy);
    }
}

/// Reading order for a wrapped row: Force approve, then Approve; once approved, the git actions.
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
        draw_commit_button(ui, t, view, state, busy);
        draw_pr_button(ui, t, view, state, busy);
        draw_export_button(ui, t, view, state, actions, busy);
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
    let can_force = force_approve_button_enabled(view, state.stale_approve_error.is_some(), busy)
        && !no_signing(view);
    // Only the whole change set to be signed may be on screen when it is signed (#782): a
    // stale revision N shows the live diff, and a delta hides part of it. The first click
    // shows it; only a click on that screen signs.
    if let Some(query) = can_force.then(|| signing_screen(view)).flatten() {
        let label = if view.frozen || view.revision == 0 {
            "Show full change set to force approve".to_string()
        } else {
            format!("Show rev {} to force approve", view.revision)
        };
        let resp = shell::themed_secondary_button(ui, t, &label, true);
        if resp.clicked() {
            actions.push(ReviewAction::ShowFullChangeSet(query));
        }
        resp.on_hover_text(SHOW_BEFORE_SIGNING_TIP);
        return;
    }
    let partial = not_shown_in_full(view);
    let label = match (partial.len(), partial_ack_pending(view, state)) {
        (0, _) => "Force approve".to_string(),
        (n, true) => format!("Force approve: {n} file(s) not shown in full"),
        (n, false) => format!("I force approve {n} file(s) not shown in full"),
    };
    let force_resp = shell::themed_secondary_button(ui, t, &label, can_force);
    if force_resp.clicked() {
        if partial_ack_pending(view, state) {
            state.partial_ack = Some(view.tree_sha256.clone());
        } else {
            actions.push(ReviewAction::ForceApprove {
                revision: view.revision,
                shown: crate::review::feed::ShownTree::of(view),
            });
        }
    }
    if can_force && !partial.is_empty() {
        force_resp.on_hover_text(partial_files_tip(&partial));
    } else if !can_force {
        force_resp.on_hover_text(if busy {
            "Action in flight"
        } else if no_signing(view) {
            no_signing_tip(view)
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
    let unsigned = approval_unsigned(view);
    // An approval with no valid signature is treated like a proposed revision (#782): the
    // person reviews the diff on screen and approves it if they agree.
    let gate_status = if unsigned {
        ProjectionStatus::Proposed
    } else {
        view.status
    };
    let can_approve = approve_button_enabled(
        view.revision,
        gate_status,
        view.working_tree_dirty,
        state.stale_approve_error.is_some(),
        busy,
    ) && !no_signing(view);
    if let Some(query) = can_approve.then(|| signing_screen(view)).flatten() {
        let label = format!("{}  Show full change set to approve", icons::APPROVE);
        let resp = shell::themed_primary_button(ui, t, &label, true);
        if resp.clicked() {
            actions.push(ReviewAction::ShowFullChangeSet(query));
        }
        resp.on_hover_text(SHOW_BEFORE_SIGNING_TIP);
        return;
    }
    // Files the screen does not show line by line need an explicit second click (#782).
    let partial = not_shown_in_full(view);
    let label = match (partial.len(), partial_ack_pending(view, state)) {
        (0, _) if view.revision > 0 => {
            format!("{}  Approve rev {}", icons::APPROVE, view.revision)
        }
        (0, _) => format!("{}  Approve", icons::APPROVE),
        (n, true) => format!("{}  Approve: {n} file(s) not shown in full", icons::APPROVE),
        (n, false) => format!(
            "{}  I approve {n} file(s) not shown in full",
            icons::APPROVE
        ),
    };
    let resp = shell::themed_primary_button(ui, t, &label, can_approve);
    if resp.clicked() {
        if partial_ack_pending(view, state) {
            state.partial_ack = Some(view.tree_sha256.clone());
        } else {
            actions.push(ReviewAction::Approve {
                revision: view.revision,
                note: None,
                shown: crate::review::feed::ShownTree::of(view),
            });
        }
    }
    if can_approve && !partial.is_empty() {
        resp.on_hover_text(partial_files_tip(&partial));
    } else if can_approve && unsigned {
        resp.on_hover_text(UNSIGNED_APPROVAL_TIP);
    } else if !can_approve {
        let tip = if no_signing(view) {
            no_signing_tip(view)
        } else if view.working_tree_dirty || state.stale_approve_error.is_some() {
            "Working tree changed since proposed revision - review delta first"
        } else if view.status != ProjectionStatus::Proposed {
            "Only a Proposed revision can be approved"
        } else {
            "Action in flight"
        };
        resp.on_hover_text(tip);
    }
}

pub const UNSIGNED_APPROVAL_TIP: &str =
    "This approval has no valid signature. Review the diff and approve if you agree.";

/// The revision on screen is marked approved, but no approval signed by this app's key
/// covers it (#782): Commit and Create PR refuse it until the person approves it.
pub fn approval_unsigned(view: &ProjectionViewDto) -> bool {
    view.history.iter().any(|h| {
        h.rev == view.revision && h.status == ProjectionStatus::Approved && h.signed == Some(false)
    })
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

pub const SHOW_BEFORE_SIGNING_TIP: &str = "An approval signs the whole change set. The \
screen shows part of it (a delta) or the working tree instead of the frozen revision, so the \
whole change set is shown first: review it, then approve.";

pub const BASE_COMMIT_TIP: &str = "Commit and Create PR put this change set onto this \
commit; the diff above is this commit -> the change set. Petard's host refuses them unless \
the commit is the target branch's head or an ancestor of it: a commit made in the project \
that is not on the branch would carry changes this diff does not show.";

/// The base commit the change set is committed onto, shown next to the decision buttons
/// (#782): `Base 1a2b3c4d5e6f  Fix the parser`.
pub fn base_commit_line(view: &ProjectionViewDto) -> Option<String> {
    let base = view.base_commit.as_ref()?;
    let short: String = base.sha.chars().take(12).collect();
    let subject = if base.subject.is_empty() {
        "(not verified)".to_string()
    } else {
        base.subject.chars().take(72).collect()
    };
    Some(format!("Base {short}  {subject}"))
}

pub const GIT_UNAVAILABLE_TIP: &str = "Git could not list the project's files (it failed \
or timed out), so the working tree was read whole, gitignored files included: it cannot be \
approved until git answers again.";

pub const BASE_UNVERIFIED_TIP: &str = "The base commit's files could not be read from git \
and verified, so this diff cannot be shown as the change Commit would make: it cannot be \
approved.";

/// Nothing on this screen may be signed: its files or its base do not verify (#782).
pub fn no_signing(view: &ProjectionViewDto) -> bool {
    view.tree_tampered || view.base_unverified || view.git_unavailable
}

fn no_signing_tip(view: &ProjectionViewDto) -> &'static str {
    if view.tree_tampered {
        TAMPERED_TIP
    } else if view.git_unavailable {
        GIT_UNAVAILABLE_TIP
    } else {
        BASE_UNVERIFIED_TIP
    }
}

/// Files of the change set the screen does not show line by line: binary, or over the
/// changed-line budget (#782).
pub fn not_shown_in_full(view: &ProjectionViewDto) -> Vec<&crate::review::feed::DiffFileDto> {
    view.files
        .iter()
        .filter(|f| f.is_binary || f.too_large)
        .collect()
}

/// The first Approve click on a change set with files not shown in full acknowledges
/// them; only the next click (on the same change set) signs.
pub fn partial_ack_pending(view: &ProjectionViewDto, state: &ReviewViewState) -> bool {
    !not_shown_in_full(view).is_empty()
        && state.partial_ack.as_deref() != Some(view.tree_sha256.as_str())
}

fn partial_files_tip(files: &[&crate::review::feed::DiffFileDto]) -> String {
    let mut tip = String::from(
        "Not shown line by line; approving signs them as they are (check size and SHA-256):",
    );
    for f in files {
        let what = match (f.size, f.sha256.as_deref()) {
            (Some(size), Some(sha)) => format!("{size} bytes, sha256 {sha}"),
            _ => "deleted".to_string(),
        };
        tip.push_str(&format!("\n{}: {what}", f.path));
    }
    tip
}

pub const TAMPERED_TIP: &str = "This revision's frozen files no longer match the fingerprint \
recorded when it was proposed: they changed afterwards, so it cannot be approved.";

/// The query showing the whole change set to be signed, when the screen does not show it
/// (#782): a stale revision N's frozen tree instead of the live diff, or cumulative scope
/// instead of a delta. `None` when this screen can be signed as it is.
pub fn signing_screen(view: &ProjectionViewDto) -> Option<Option<u32>> {
    crate::review::feed::ShownTree::of(view).signing_screen(view.revision)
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
        if decision != ProjectionStatus::Proposed && !approval_unsigned(view) {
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
    // The fill and the kind label tell Contract from Intent; islands carry no border.
    let (fill, kind_label) = match c.kind {
        ConstraintKind::Contract => (CONTROL_SELECTED_BG, "Contract"),
        ConstraintKind::Intent => (CONTROL_BG, "Intent"),
    };
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin {
            left: 8,
            right: 0,
            top: 0,
            bottom: 0,
        })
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
                let retire =
                    close_icon_button(ui, t, "Retire constraint (DELETE /api/constraints/:id)");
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
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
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
                if shell::themed_secondary_button(ui, t, "View delta", true).clicked() {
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
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("Reject rev {} (note required)", view.revision))
                    .strong()
                    .size(11.5)
                    .color(t.danger),
            );
            ui.add_space(4.0);
            let edit = shell::themed_text_area(
                ui,
                t,
                "review_reject_note",
                &mut state.reject_note,
                "Describe what the agent should fix... (Ctrl+Enter to submit)",
                ui.available_width(),
                2,
                false,
            );
            let ctrl_enter = edit.has_focus()
                && ui.input(|i| {
                    (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::Enter)
                });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(hunk_id) = state.active_unit_id.as_deref() {
                    if !hunk_id.starts_with("file:") {
                        let label = format!("Attach current hunk ({hunk_id})");
                        shell::themed_checkbox(ui, t, &mut state.reject_attach_hunk, &label);
                    }
                }
                shell::themed_checkbox(
                    ui,
                    t,
                    &mut state.reject_add_constraint,
                    "Also add as constraint",
                );
            });

            if state.reject_add_constraint {
                ui.add_space(4.0);
                let width = ui.available_width();
                shell::themed_text_input(
                    ui,
                    t,
                    "review_reject_constraint",
                    &mut state.reject_constraint_text,
                    TextInputOptions::new("Persistent rule (optional)...", width),
                );
            }

            let trimmed = state.reject_note.trim().to_string();
            let can_submit = !trimmed.is_empty();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                let submit_clicked =
                    shell::themed_danger_button(ui, t, "Submit Reject", can_submit).clicked();
                if (submit_clicked || ctrl_enter) && can_submit {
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
                if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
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
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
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
                shell::themed_segmented_control(
                    ui,
                    t,
                    "review_constraint_kind",
                    &mut state.constraint_kind,
                    &[
                        SegmentOption::new(ConstraintKind::Contract, "Contract"),
                        SegmentOption::new(ConstraintKind::Intent, "Intent"),
                    ],
                );
            });
            ui.add_space(4.0);
            let width = ui.available_width();
            let edit = shell::themed_text_input(
                ui,
                t,
                "review_constraint_draft",
                &mut state.constraint_draft,
                TextInputOptions::new("Rule injected into IR & agent prompt...", width),
            )
            .text_response;
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let trimmed = state.constraint_draft.trim().to_string();
            let can_apply = !trimmed.is_empty();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                let apply_clicked =
                    shell::themed_primary_button(ui, t, "Apply", can_apply).clicked();
                if (apply_clicked || enter) && can_apply {
                    actions.push(ReviewAction::AddConstraint(NewConstraintRequest {
                        kind: state.constraint_kind,
                        text: trimmed,
                    }));
                    state.close_inline_forms();
                }
                if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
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
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new("Create Snapshot")
                    .strong()
                    .size(11.5)
                    .color(t.ink),
            );
            ui.add_space(4.0);
            let width = ui.available_width();
            let edit = shell::themed_text_input(
                ui,
                t,
                "review_snapshot_note",
                &mut state.snapshot_note,
                TextInputOptions::new("Snapshot note...", width),
            )
            .text_response;
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                let save = shell::themed_primary_button(ui, t, "Save Snapshot", true).clicked();
                if save || enter {
                    let note = state.snapshot_note.trim().to_string();
                    actions.push(ReviewAction::CreateSnapshot { note });
                    state.close_inline_forms();
                }
                if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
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
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Restore snapshot {snap_id}? Current workspace & IR will be reverted."
                ))
                .size(11.5)
                .color(t.ink),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                if shell::themed_danger_button(ui, t, "Confirm Restore", true).clicked() {
                    actions.push(ReviewAction::RestoreSnapshot(snap_id.to_string()));
                    state.close_inline_forms();
                }
                if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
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
    if shell::themed_secondary_button(ui, t, "Commit", enabled).clicked() {
        state.open_commit_form(view);
    }
}

/// Whether Export (#978) can run for `view`: an approved revision whose approval is
/// signed, frozen and clean, with a verified base commit to make the patch against.
pub fn export_enabled(view: &ProjectionViewDto, busy: bool) -> bool {
    !busy
        && view.status == ProjectionStatus::Approved
        && !approval_unsigned(view)
        && view.revision > 0
        && !view.working_tree_dirty
        && !view.tree_tampered
        && !view.base_unverified
        && !view.git_unavailable
        && view.base_commit.is_some()
}

const EXPORT_TIP: &str = "Write the approved revision into a new folder you choose: a .patch for \
     `git am` onto the base commit, a .diff for `git apply`, the changed files and signed \
     evidence. Nothing is sent anywhere.";

fn draw_export_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
) {
    let enabled = export_enabled(view, busy);
    let resp = shell::themed_secondary_button(ui, t, "Export", enabled);
    if resp.clicked() {
        state.export_result = None;
        actions.push(ReviewAction::Export {
            project_id: view.project_id.clone(),
            revision: view.revision,
            worktree_hash: view.tree_hash.clone(),
        });
    }
    resp.on_hover_text(if enabled {
        EXPORT_TIP
    } else if busy {
        "Action in flight"
    } else if view.tree_tampered {
        TAMPERED_TIP
    } else if view.git_unavailable {
        GIT_UNAVAILABLE_TIP
    } else if view.base_unverified {
        BASE_UNVERIFIED_TIP
    } else if view.base_commit.is_none() {
        "No base commit: there is nothing a patch could apply onto"
    } else {
        "Export needs the approved revision, frozen and unchanged"
    });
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
    if shell::themed_primary_button(ui, t, "Commit and Create PR", enabled).clicked() {
        state.open_pr_form(view);
    }
}

const PUBLISH_MODAL_MAX_W: f32 = 560.0;
const PUBLISH_MODAL_MIN_W: f32 = 360.0;
const PUBLISH_BRANCH_COL_GAP: f32 = 12.0;
const PUBLISH_TWO_COL_MIN_W: f32 = 380.0;
const PUBLISH_COMMIT_MSG_H: f32 = 64.0;
const PUBLISH_PR_BODY_H: f32 = 132.0;

/// Renders the centered Obsidian-Silk Islands modal for `Commit` and `Commit and Create PR`.
pub fn draw_publish_modal(
    ctx: &egui::Context,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    draw_export_result_modal(ctx, t, state);
    if !state.commit_open && !state.pr_open {
        return;
    }
    if !offers_github_publish(state.github_backed, view.status) {
        state.commit_open = false;
        state.pr_open = false;
        return;
    }

    let is_pr = state.pr_open;
    let heading = if is_pr {
        "Commit and Create PR"
    } else {
        "Commit"
    };
    let screen = ctx.screen_rect();
    let modal_w = (screen.width() - 48.0).clamp(PUBLISH_MODAL_MIN_W, PUBLISH_MODAL_MAX_W);
    let island_outer_w = (modal_w - SHELL_GUTTER_X * 2.0).max(240.0);
    let content_w = (island_outer_w - 32.0).max(200.0);
    let max_body_h = (screen.height() - 196.0).max(160.0);

    let modal_frame = crate::shell::modal_shell_frame();

    let mut close_requested = false;
    let mut submit_requested = false;

    // No destination, no publish: the signed request must name the repository (#947).
    let ready = !state.pr_repo.trim().is_empty()
        && crate::review::pr::record_warning(&state.pr_repo, &state.record_repo).is_none()
        && if is_pr {
            !state.pr_base.trim().is_empty()
                && !state.pr_head.trim().is_empty()
                && !state.pr_message.trim().is_empty()
                && !state.pr_title.trim().is_empty()
        } else {
            !state.pr_base.trim().is_empty()
                && !state.pr_head.trim().is_empty()
                && !state.pr_message.trim().is_empty()
        };

    let ctrl_enter = ready
        && ctx.input(|i| (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::Enter));

    let modal_resp = Modal::new(Id::new("review_publish_modal"))
        .area(crate::shell::movable_modal_area(
            ctx,
            Id::new("review_publish_modal"),
        ))
        .backdrop_color(crate::shell::MODAL_BACKDROP)
        .frame(modal_frame)
        .show(ctx, |ui| {
            ui.set_width(modal_w);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.set_width(modal_w);

                // 1. The shared 44 pt dialog header, with the revision badge after the title.
                let hdr = crate::shell::modal_header(
                    ui,
                    t,
                    Id::new("review_publish_modal"),
                    heading,
                    modal_w,
                    true,
                    true,
                );
                if hdr.close_clicked {
                    close_requested = true;
                }
                let cy = hdr.rect.center().y;
                if view.revision > 0 {
                    let rev_label = format!("rev {}", view.revision);
                    let rev_font = FontId::monospace(11.0);
                    let rev_text_w = ui.fonts(|f| {
                        f.layout_no_wrap(rev_label.clone(), rev_font.clone(), t.muted)
                            .size()
                            .x
                    });
                    let badge_w = rev_text_w + 12.0;
                    let badge_left = hdr.title_right + 10.0;
                    if badge_left + badge_w + 42.0 < hdr.rect.right() {
                        let badge_rect = Rect::from_min_size(
                            Pos2::new(badge_left, cy - 10.0),
                            Vec2::new(badge_w, 20.0),
                        );
                        ui.painter()
                            .rect_filled(badge_rect, CornerRadius::same(5), CONTROL_BG);
                        ui.painter().text(
                            badge_rect.center(),
                            Align2::CENTER_CENTER,
                            rev_label,
                            rev_font,
                            t.muted,
                        );
                    }
                }

                // 2. Recessed `#09090C` matte content island inset by 8 pt bezel on left/right/bottom.
                let bezel = SHELL_GUTTER_X as i8;
                Frame::NONE
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin {
                        left: bezel,
                        right: bezel,
                        top: 0,
                        bottom: bezel,
                    })
                    .show(ui, |ui| {
                        shell::island_frame(t, Margin::same(16)).show(ui, |ui| {
                            ui.set_width(content_w);
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);

                            egui::ScrollArea::vertical()
                                .id_salt("review_publish_modal_scroll")
                                .max_height(max_body_h)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.set_width(content_w);
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);

                                    if let Some(pin) =
                                        draw_publish_destination(ui, t, state, is_pr, content_w)
                                    {
                                        actions.push(ReviewAction::PinRepo {
                                            project_id: view.project_id.clone(),
                                            repo: pin,
                                            base_branch: state.pr_base.trim().to_string(),
                                        });
                                    }
                                    ui.add_space(12.0);
                                    draw_publish_branch_fields(ui, t, state, content_w);

                                    ui.add_space(10.0);
                                    let update_label = if is_pr {
                                        "Update existing branch if already pushed"
                                    } else {
                                        "Update existing branch (commit to an open PR)"
                                    };
                                    shell::themed_toggle(
                                        ui,
                                        t,
                                        "review_publish_update_existing",
                                        &mut state.pr_update_existing,
                                        update_label,
                                    );

                                    ui.add_space(12.0);
                                    draw_field_label(ui, t, "Commit message");
                                    ui.add_space(4.0);
                                    draw_themed_multiline_input(
                                        ui,
                                        t,
                                        "review_publish_commit_message",
                                        &mut state.pr_message,
                                        content_w,
                                        PUBLISH_COMMIT_MSG_H,
                                        "Commit message",
                                    );

                                    if is_pr {
                                        ui.add_space(12.0);
                                        draw_field_label(ui, t, "Pull request title");
                                        ui.add_space(4.0);
                                        shell::themed_text_input(
                                            ui,
                                            t,
                                            "review_publish_pr_title",
                                            &mut state.pr_title,
                                            TextInputOptions::new(
                                                "Summarize this change",
                                                content_w,
                                            ),
                                        );

                                        ui.add_space(12.0);
                                        draw_field_label(ui, t, "Pull request body");
                                        ui.add_space(4.0);
                                        draw_themed_multiline_input(
                                            ui,
                                            t,
                                            "review_publish_pr_body",
                                            &mut state.pr_body,
                                            content_w,
                                            PUBLISH_PR_BODY_H,
                                            "Describe your changes (Markdown supported)",
                                        );

                                        ui.add_space(10.0);
                                        shell::themed_toggle(
                                            ui,
                                            t,
                                            "review_publish_pr_draft",
                                            &mut state.pr_draft,
                                            "Draft pull request",
                                        );
                                    }
                                });

                            ui.add_space(14.0);
                            draw_publish_footer(
                                ui,
                                t,
                                content_w,
                                heading,
                                ready,
                                &mut submit_requested,
                                &mut close_requested,
                            );
                        });
                    });
            });
        });

    if submit_requested || ctrl_enter {
        if is_pr {
            actions.push(ReviewAction::CreatePr {
                project_id: view.project_id.clone(),
                revision: view.revision,
                worktree_hash: view.tree_hash.clone(),
                repo: state.pr_repo.trim().to_string(),
                base_branch: state.pr_base.trim().to_string(),
                head_branch: state.pr_head.trim().to_string(),
                commit_message: state.pr_message.clone(),
                title: state.pr_title.trim().to_string(),
                body: state.pr_body.clone(),
                draft: state.pr_draft,
                update_existing: state.pr_update_existing,
            });
        } else {
            actions.push(ReviewAction::Commit {
                project_id: view.project_id.clone(),
                revision: view.revision,
                worktree_hash: view.tree_hash.clone(),
                repo: state.pr_repo.trim().to_string(),
                base_branch: state.pr_base.trim().to_string(),
                head_branch: state.pr_head.trim().to_string(),
                commit_message: state.pr_message.clone(),
                update_existing: state.pr_update_existing,
            });
        }
        state.close_inline_forms();
        return;
    }

    if close_requested || modal_resp.should_close() {
        state.close_inline_forms();
    }
}

/// "Exported to …" (#978): where the export went, Open folder, and the commands that
/// apply it. Built from the same modal kit as the publish sheet.
pub fn draw_export_result_modal(ctx: &egui::Context, t: &Tokens, state: &mut ReviewViewState) {
    let Some(result) = state.export_result.clone() else {
        return;
    };
    let screen = ctx.screen_rect();
    let modal_w = (screen.width() - 48.0).clamp(PUBLISH_MODAL_MIN_W, PUBLISH_MODAL_MAX_W);
    let content_w = ((modal_w - SHELL_GUTTER_X * 2.0).max(240.0) - 32.0).max(200.0);
    let id = Id::new("review_export_result_modal");
    let mut close = false;
    let mut open = false;
    let resp = Modal::new(id)
        .area(crate::shell::movable_modal_area(ctx, id))
        .backdrop_color(crate::shell::MODAL_BACKDROP)
        .frame(crate::shell::modal_shell_frame())
        .show(ctx, |ui| {
            ui.set_width(modal_w);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let hdr =
                    crate::shell::modal_header(ui, t, id, "Exported", modal_w, true, true);
                close |= hdr.close_clicked;
                let bezel = SHELL_GUTTER_X as i8;
                Frame::NONE
                    .inner_margin(Margin {
                        left: bezel,
                        right: bezel,
                        top: 0,
                        bottom: bezel,
                    })
                    .show(ui, |ui| {
                        shell::island_frame(t, Margin::same(16)).show(ui, |ui| {
                            ui.set_width(content_w);
                            draw_field_label(ui, t, "Exported to");
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(result.dir.display().to_string())
                                        .monospace()
                                        .size(11.5)
                                        .color(t.ink),
                                )
                                .wrap(),
                            );
                            if let Some(note) = crate::review::export::destination_note() {
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(note).size(11.5).color(t.muted),
                                    )
                                    .wrap(),
                                );
                            }
                            ui.add_space(12.0);
                            draw_field_label(ui, t, "Apply onto the base commit, in its checkout");
                            ui.add_space(4.0);
                            for cmd in crate::review::export::commands(&result.name) {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(cmd).monospace().size(11.5).color(t.ink),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(2.0);
                            }
                            if !result.not_written.is_empty() {
                                ui.add_space(10.0);
                                let names: Vec<&str> =
                                    result.not_written.iter().map(|(p, _)| p.as_str()).collect();
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "Not in files/ (names Windows cannot hold; the .patch and .diff carry them): {}",
                                            names.join(", ")
                                        ))
                                        .size(11.5)
                                        .color(t.danger),
                                    )
                                    .wrap(),
                                );
                            }
                            if let Some(err) = &result.open_error {
                                ui.add_space(8.0);
                                ui.label(RichText::new(err).size(11.5).color(t.danger));
                            }
                            ui.add_space(14.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(content_w, CONTROL_HEIGHT),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if shell::themed_primary_button(ui, t, "Open folder", true)
                                        .clicked()
                                    {
                                        open = true;
                                    }
                                    if shell::themed_secondary_button(ui, t, "Close", true)
                                        .clicked()
                                    {
                                        close = true;
                                    }
                                },
                            );
                        });
                    });
            });
        });
    if open {
        if let Err(e) = crate::review::export::open_folder(&result.dir) {
            if let Some(r) = state.export_result.as_mut() {
                r.open_error = Some(format!("Could not open the folder: {e}"));
            }
        }
    }
    if close || resp.should_close() {
        state.export_result = None;
    }
}

fn draw_field_label(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).size(11.5).color(t.muted));
}

/// The destination, read-only: the repository the person pinned for this project (#965),
/// fixed when the sheet opened; the signed request names exactly it (#947). When the
/// project record (agent-writable) names another repository, a danger line says so and the
/// sheet cannot publish. With no pin, the person types the repository and pins it: the
/// record is shown only for comparison, never prefilled. Returns the repository to pin when
/// the person clicks Pin repository.
fn draw_publish_destination(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    is_pr: bool,
    content_w: f32,
) -> Option<String> {
    use crate::review::pr;
    draw_field_label(ui, t, "Repository");
    ui.add_space(4.0);
    let repo = state.pr_repo.trim().to_string();
    if repo.is_empty() {
        ui.label(
            RichText::new("Not pinned")
                .monospace()
                .size(12.0)
                .color(t.danger),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Petard publishes only to a repository you pin. Type this project's \
                     repository to pin it.",
                )
                .size(11.5)
                .color(t.muted),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        shell::themed_text_input(
            ui,
            t,
            "review_publish_pin_repo",
            &mut state.pin_repo_draft,
            TextInputOptions::new("owner/repo", content_w).monospace(true),
        );
        ui.add_space(4.0);
        let record = state.record_repo.trim();
        let record_text = if record.is_empty() {
            "The project record names no GitHub repository.".to_string()
        } else {
            format!("The project record names {record}. The agent can change it.")
        };
        ui.label(RichText::new(record_text).size(11.5).color(t.muted));
        let typed = pr::parse_owner_repo(&state.pin_repo_draft);
        if let Some(warning) = typed
            .as_deref()
            .and_then(|typed| pr::record_warning(typed, record))
        {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(warning).size(11.5).color(t.danger)).wrap());
        }
        ui.add_space(8.0);
        let clicked =
            shell::themed_secondary_button(ui, t, "Pin repository", typed.is_some()).clicked();
        return typed.filter(|_| clicked);
    }
    ui.label(
        RichText::new(repo.as_str())
            .monospace()
            .size(12.0)
            .color(CODE_TEXT),
    );
    ui.add_space(4.0);
    ui.add(
        egui::Label::new(
            RichText::new(pr::destination_text(
                &repo,
                &state.pr_base,
                &state.pr_head,
                is_pr,
            ))
            .size(11.5)
            .color(t.muted),
        )
        .wrap(),
    );
    if let Some(warning) = pr::record_warning(&repo, &state.record_repo) {
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(warning).size(11.5).color(t.danger)).wrap());
    }
    None
}

fn draw_publish_branch_fields(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    content_w: f32,
) {
    if content_w >= PUBLISH_TWO_COL_MIN_W {
        let col_w = (content_w - PUBLISH_BRANCH_COL_GAP) * 0.5;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(PUBLISH_BRANCH_COL_GAP, 0.0);
            ui.allocate_ui_with_layout(Vec2::new(col_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                draw_field_label(ui, t, "Base branch");
                ui.add_space(4.0);
                shell::themed_text_input(
                    ui,
                    t,
                    "review_publish_base_branch",
                    &mut state.pr_base,
                    TextInputOptions::new("main", col_w).monospace(true),
                );
            });
            ui.allocate_ui_with_layout(Vec2::new(col_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                draw_field_label(ui, t, "Head branch");
                ui.add_space(4.0);
                shell::themed_text_input(
                    ui,
                    t,
                    "review_publish_head_branch",
                    &mut state.pr_head,
                    TextInputOptions::new("petard/rev-1", col_w).monospace(true),
                );
            });
        });
    } else {
        draw_field_label(ui, t, "Base branch");
        ui.add_space(4.0);
        shell::themed_text_input(
            ui,
            t,
            "review_publish_base_branch",
            &mut state.pr_base,
            TextInputOptions::new("main", content_w).monospace(true),
        );
        ui.add_space(10.0);
        draw_field_label(ui, t, "Head branch");
        ui.add_space(4.0);
        shell::themed_text_input(
            ui,
            t,
            "review_publish_head_branch",
            &mut state.pr_head,
            TextInputOptions::new("petard/rev-1", content_w).monospace(true),
        );
    }
}

fn draw_themed_multiline_input(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    value: &mut String,
    width: f32,
    height: f32,
    placeholder: &str,
) {
    let w = width.max(120.0);
    let h = height.max(44.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let bg_idx = ui.painter().add(Shape::Noop);

    let pad_x = 10.0;
    let pad_y = 8.0;
    let inner_rect = Rect::from_min_max(
        Pos2::new(rect.left() + pad_x, rect.top() + pad_y),
        Pos2::new(
            (rect.right() - pad_x).max(rect.left() + pad_x + 16.0),
            (rect.bottom() - pad_y).max(rect.top() + pad_y + 16.0),
        ),
    );
    let edit_id = ui.make_persistent_id(id_salt);
    let mut inner_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(inner_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    inner_ui.set_clip_rect(inner_rect.intersect(ui.clip_rect()));

    let inner_w = inner_rect.width();
    let inner_h = inner_rect.height();
    let edit_resp = egui::ScrollArea::vertical()
        .id_salt(edit_id.with("scroll"))
        .max_height(inner_h)
        .min_scrolled_height(inner_h)
        .auto_shrink([false, false])
        .show(&mut inner_ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(value)
                    .id(edit_id)
                    .frame(false)
                    .font(FontId::proportional(12.5))
                    .text_color(t.ink)
                    .hint_text(
                        RichText::new(placeholder)
                            .size(12.5)
                            .color(t.muted.gamma_multiply(0.85)),
                    )
                    .desired_width(f32::INFINITY)
                    .min_size(Vec2::new(inner_w, inner_h)),
            )
        })
        .inner;

    if outer_resp.clicked() {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }

    let focused = edit_resp.has_focus();
    let hovered = outer_resp.hovered() || edit_resp.hovered() || ui.rect_contains_pointer(rect);
    ui.painter().set(
        bg_idx,
        Shape::rect_filled(rect, CornerRadius::same(CONTROL_RADIUS), INPUT_BG),
    );
    shell::paint_control_border(ui, rect, hovered, focused);
}

fn draw_publish_footer(
    ui: &mut Ui,
    t: &Tokens,
    content_w: f32,
    primary_label: &str,
    ready: bool,
    submit_requested: &mut bool,
    close_requested: &mut bool,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(content_w, CONTROL_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_height(CONTROL_HEIGHT);
            if !ready {
                ui.label(
                    RichText::new("Fill in required fields")
                        .size(11.5)
                        .color(t.muted),
                );
            }
            let rest = ui.available_width().max(0.0);
            ui.allocate_ui_with_layout(
                Vec2::new(rest, CONTROL_HEIGHT),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if shell::themed_primary_button(ui, t, primary_label, ready).clicked() {
                        *submit_requested = true;
                    }
                    if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
                        *close_requested = true;
                    }
                },
            );
        },
    );
}

/// Low-emphasis close / dismiss icon action (chat ghost icon button with the chat close glyph).
fn close_icon_button(ui: &mut Ui, t: &Tokens, tooltip: &str) -> egui::Response {
    shell::themed_icon_button(ui, t, tooltip, true, |p, c, ink| {
        paint_glyph_icon(p, c, GlyphIcon::Close, ink)
    })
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
    use crate::shell::{
        ACCENT, ACCENT_FOCUS, CONTROL_BORDER, CONTROL_BORDER_HOVER, MODAL_HEADER_H, SHELL_BG,
    };

    #[test]
    fn x_toggles_reviewed_on_the_active_hunk_only() {
        let base = ShortcutInput {
            pane_active: true,
            key_x: true,
            ..Default::default()
        };
        assert_eq!(
            decide_review_shortcut(base),
            Some(ReviewShortcut::ToggleReviewed)
        );
        let typing = ShortcutInput {
            wants_keyboard_input: true,
            ..base
        };
        assert_eq!(
            decide_review_shortcut(typing),
            None,
            "typing an x never marks"
        );
        let outside = ShortcutInput {
            pane_active: false,
            ..base
        };
        assert_eq!(decide_review_shortcut(outside), None);

        let unit = |id: &str, hunk: Option<usize>| ChangeUnit {
            id: id.into(),
            file_idx: 0,
            hunk_idx: hunk,
            file_path: "src/a.rs".into(),
            basename: "a.rs".into(),
            symbol: String::new(),
            change_kind: Default::default(),
            category: crate::review::layout::FileCategory::Source,
            additions: 0,
            deletions: 0,
            is_binary: false,
            too_large: false,
            line: None,
        };
        let units = [unit("h1", Some(0)), unit("file:src/b.rs", None)];
        let mut state = ReviewViewState::default();
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(state.reviewed_hunks.is_empty(), "no active hunk: nothing");
        state.active_unit_id = Some("h1".into());
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(state.reviewed_hunks.contains("h1"));
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(!state.reviewed_hunks.contains("h1"), "X again unmarks");
        state.active_unit_id = Some("file:src/b.rs".into());
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(
            state.reviewed_hunks.is_empty(),
            "a whole-file unit has no check"
        );

        // End to end through the key handler: a bare X over the pane marks; Shift+X and an
        // X outside the pane do nothing.
        let ctx = egui::Context::default();
        let press = |state: &mut ReviewViewState, modifiers: Modifiers| {
            let _ = ctx.run(
                egui::RawInput {
                    modifiers,
                    events: vec![egui::Event::Key {
                        key: Key::X,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                },
                |ctx| handle_review_shortcuts(ctx, state, &units),
            );
        };
        state.active_unit_id = Some("h1".into());
        state.dock.pane_hovered = true;
        press(&mut state, Modifiers::NONE);
        assert!(state.reviewed_hunks.contains("h1"), "X over the pane marks");
        press(&mut state, Modifiers::SHIFT);
        assert!(state.reviewed_hunks.contains("h1"), "Shift+X is not X");
        state.dock.pane_hovered = false;
        press(&mut state, Modifiers::NONE);
        assert!(
            state.reviewed_hunks.contains("h1"),
            "outside the pane: nothing"
        );
    }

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
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Expanded,
                ..Default::default()
            },
            reject_open: true,
            ..Default::default()
        };
        // Step 1: Esc closes inline form first.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert!(!state.reject_open);
        assert_eq!(state.dock.mode, ReviewMode::Expanded);
        // Step 2: Esc steps Expanded -> Docked.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert_eq!(state.dock.mode, ReviewMode::Docked);
        // Step 3: Esc steps Docked -> Collapsed.
        apply_shortcut_command(&mut state, &[], ReviewShortcut::StepDownMode);
        assert_eq!(state.dock.mode, ReviewMode::Collapsed);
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

    /// Renders the steer row for `view` and clicks its primary (Approve) button once.
    fn click_primary(view: &ProjectionViewDto, state: &mut ReviewViewState) -> Vec<ReviewAction> {
        fn accent_rects(shapes: &[egui::epaint::Shape], out: &mut Vec<Rect>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Rect(rs) if rs.fill == ACCENT => out.push(rs.rect),
                    egui::epaint::Shape::Vec(v) => accent_rects(v, out),
                    _ => {}
                }
            }
        }
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0));
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &t);
        let mut actions = Vec::new();
        let mut run = |events: Vec<egui::Event>, actions: &mut Vec<ReviewAction>| {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_steer_action_row(ui, &t, view, state, actions);
                    });
                },
            );
            let shapes: Vec<_> = out.shapes.into_iter().map(|c| c.shape).collect();
            let mut rects = Vec::new();
            accent_rects(&shapes, &mut rects);
            rects
        };
        let rects = run(Vec::new(), &mut actions);
        assert_eq!(rects.len(), 1, "one primary button");
        let pos = rects[0].center();
        let ev = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(vec![egui::Event::PointerMoved(pos), ev(true)], &mut actions);
        run(vec![ev(false)], &mut actions);
        actions
    }

    fn signable_view() -> ProjectionViewDto {
        let mut view = view_at(2, ProjectionStatus::Proposed);
        view.project_id = "p1".into();
        view.frozen = true;
        view.tree_sha256 = "c".repeat(64);
        view.history = vec![brief(2, ProjectionStatus::Proposed)];
        view
    }

    /// #782: the commit the change set goes onto is shown above Approve, from the view's
    /// JSON, with its subject (or "(not verified)").
    #[test]
    fn the_base_commit_is_shown_next_to_approve() {
        let mut view = signable_view();
        assert_eq!(base_commit_line(&view), None);
        let json = serde_json::json!({
            "project_id": "p1",
            "base_commit": {
                "sha": "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d",
                "subject": "Tidy the loop bound",
            },
        });
        let parsed: ProjectionViewDto = serde_json::from_value(json).unwrap();
        view.base_commit = parsed.base_commit;
        assert_eq!(
            base_commit_line(&view).as_deref(),
            Some("Base 1a2b3c4d5e6f  Tidy the loop bound")
        );
        view.base_commit.as_mut().unwrap().subject.clear();
        assert_eq!(
            base_commit_line(&view).as_deref(),
            Some("Base 1a2b3c4d5e6f  (not verified)")
        );
        // The pane draws it.
        fn texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.text().to_string()),
                    egui::epaint::Shape::Vec(v) => texts(v, out),
                    _ => {}
                }
            }
        }
        let t = Tokens::default();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &t);
        let mut state = ReviewViewState::default();
        let mut actions = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_steer_action_row(ui, &t, &view, &mut state, &mut actions);
                });
            },
        );
        let shapes: Vec<_> = out.shapes.into_iter().map(|c| c.shape).collect();
        let mut drawn = Vec::new();
        texts(&shapes, &mut drawn);
        assert!(
            drawn
                .iter()
                .any(|s| s == "Base 1a2b3c4d5e6f  (not verified)"),
            "{drawn:?}"
        );
    }

    /// #782: a change set with files not shown line by line (binary, over the budget) is
    /// signed only after an explicit acknowledgement naming them; a view whose base does
    /// not verify signs nothing.
    #[test]
    fn files_not_shown_in_full_need_an_explicit_second_click() {
        let mut view = signable_view();
        view.files = vec![crate::review::feed::DiffFileDto {
            path: "img.bin".into(),
            is_binary: true,
            size: Some(3),
            sha256: Some("d".repeat(64)),
            ..Default::default()
        }];
        let mut state = ReviewViewState::default();
        assert!(
            click_primary(&view, &mut state).is_empty(),
            "first click only acknowledges"
        );
        assert_eq!(
            state.partial_ack.as_deref(),
            Some(view.tree_sha256.as_str())
        );
        let tip = partial_files_tip(&not_shown_in_full(&view));
        assert!(tip.contains("img.bin: 3 bytes, sha256 dddd"), "{tip}");
        let actions = click_primary(&view, &mut state);
        assert!(matches!(
            actions.as_slice(),
            [ReviewAction::Approve { revision: 2, .. }]
        ));

        // Another change set (new fingerprint) needs its own acknowledgement.
        view.tree_sha256 = "e".repeat(64);
        assert!(click_primary(&view, &mut state).is_empty());

        // A base that does not verify: Approve is disabled, nothing is signed.
        let mut unverified = signable_view();
        unverified.base_unverified = true;
        assert!(no_signing(&unverified));
        let mut no_git = signable_view();
        no_git.git_unavailable = true;
        assert!(no_signing(&no_git));
        assert_eq!(no_signing_tip(&no_git), GIT_UNAVAILABLE_TIP);
        assert_eq!(
            crate::review::feed::ShownTree::of(&no_git).approve_body(2, None),
            None
        );
        assert_eq!(
            crate::review::feed::ShownTree::of(&unverified).approve_body(2, None),
            None
        );
    }

    /// #782: the click carries the view the pane rendered (what gets signed), not whatever
    /// the poller has put in the feed since. A delta screen first shows the whole set.
    #[test]
    fn approve_click_signs_the_view_it_rendered() {
        let click = |view: &ProjectionViewDto| click_primary(view, &mut ReviewViewState::default());

        let rendered = signable_view();
        // The poller replaced the feed's view after this frame rendered: irrelevant now.
        let feed = Arc::new(Mutex::new(ReviewFeedState::default()));
        let mut newer = rendered.clone();
        newer.tree_sha256 = "e".repeat(64);
        feed.lock().unwrap().projection = Some(newer);

        let actions = click(&rendered);
        let [ReviewAction::Approve {
            revision: 2,
            note: None,
            shown,
        }] = actions.as_slice()
        else {
            panic!("{actions:?}");
        };
        assert_eq!(*shown, crate::review::feed::ShownTree::of(&rendered));
        let body = shown.approve_body(2, None).unwrap();
        assert_eq!(body["tree_sha256"], "c".repeat(64));

        // In delta scope the click shows the whole change set instead of signing.
        let mut delta = rendered.clone();
        delta.scope = DiffScope::Delta;
        assert_eq!(click(&delta), [ReviewAction::ShowFullChangeSet(Some(2))]);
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
    fn git_actions_are_offered_only_for_an_approved_github_revision() {
        assert!(offers_github_publish(true, ProjectionStatus::Approved));
        assert!(!offers_github_publish(true, ProjectionStatus::Proposed));
        assert!(!offers_github_publish(
            true,
            ProjectionStatus::NeedsRevision
        ));
        assert!(!offers_github_publish(false, ProjectionStatus::Approved));
        let with_git = steer_action_row_count(2000.0, true, true);
        let without_git = steer_action_row_count(2000.0, true, false);
        assert_eq!(with_git, 1);
        assert_eq!(without_git, 1);
        assert!(
            steer_action_row_height(360.0, true, true)
                >= steer_action_row_height(360.0, true, false)
        );
    }

    #[test]
    fn publish_modal_renders_aligned_obsidian_silk_shell_and_closes_on_escape() {
        fn collect_rects<'a>(
            shapes: &'a [egui::epaint::Shape],
            out: &mut Vec<&'a egui::epaint::RectShape>,
        ) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Rect(rs) => out.push(rs),
                    egui::epaint::Shape::Vec(v) => collect_rects(v, out),
                    _ => {}
                }
            }
        }

        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        ctx.style_mut(|s| s.animation_time = 0.0);

        let mut view = view_at(4, ProjectionStatus::Approved);
        view.project_id = "p-test".into();
        view.tree_hash = "abc123".into();
        view.provenance.summary = "Align PR modal layout".into();

        let mut state = ReviewViewState {
            github_backed: true,
            github_repo: "guzino/petard".into(),
            record_repo: "guzino/petard".into(),
            default_base_branch: "main".into(),
            ..Default::default()
        };
        state.open_pr_form(&view);
        assert!(state.pr_open);

        let wide_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0));
        let mut actions = Vec::new();
        let mut out = None;
        for frame in 0..3 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(wide_screen),
                    time: Some(frame as f64),
                    ..Default::default()
                },
                |ctx| {
                    draw_publish_modal(ctx, &t, &view, &mut state, &mut actions);
                },
            ));
        }

        let top_shapes: Vec<_> = out.unwrap().shapes.into_iter().map(|c| c.shape).collect();
        let mut rects = Vec::new();
        collect_rects(&top_shapes, &mut rects);

        let expected_radius = CornerRadius::same(ISLAND_RADIUS);
        let shell_rect = rects
            .iter()
            .find(|rs| {
                rs.fill == SHELL_BG
                    && rs.stroke == Stroke::NONE
                    && rs.corner_radius == expected_radius
                    && rs.rect.width() > 300.0
            })
            .map(|rs| rs.rect)
            .expect("PR modal should paint borderless SHELL_BG outer frame");
        let island_rect = rects
            .iter()
            .find(|rs| {
                rs.fill == t.bg_island
                    && rs.stroke == Stroke::NONE
                    && rs.corner_radius == expected_radius
                    && rs.rect.width() > 300.0
            })
            .map(|rs| rs.rect)
            .expect("PR modal should paint borderless bg_island inner content pane");

        assert!(
            (shell_rect.width() - PUBLISH_MODAL_MAX_W).abs() <= 1.0,
            "wide PR modal should clamp to {PUBLISH_MODAL_MAX_W}, got {}",
            shell_rect.width()
        );
        assert!(
            (island_rect.left() - shell_rect.left() - SHELL_GUTTER_X).abs() <= 1.0
                && (shell_rect.right() - island_rect.right() - SHELL_GUTTER_X).abs() <= 1.0
                && (shell_rect.bottom() - island_rect.bottom() - SHELL_GUTTER_X).abs() <= 1.0,
            "inner island should sit inside exact {SHELL_GUTTER_X}pt bezels (shell={shell_rect:?}, island={island_rect:?})"
        );
        assert!(
            (island_rect.top() - shell_rect.top() - MODAL_HEADER_H).abs() <= 1.0,
            "inner island should begin directly below the {MODAL_HEADER_H}pt header"
        );

        // Verify all form input boxes share exact left/right alignment inside the island.
        let expected_content_w = PUBLISH_MODAL_MAX_W - SHELL_GUTTER_X * 2.0 - 32.0;
        let expected_col_w = (expected_content_w - PUBLISH_BRANCH_COL_GAP) * 0.5;
        let expected_left = island_rect.left() + 16.0;
        let expected_right = island_rect.right() - 16.0;

        // Inputs use the chat control language: `INPUT_BG` body at `CONTROL_RADIUS`, plus a
        // separate 1 pt control border painted over the same rect.
        let control_radius = CornerRadius::same(CONTROL_RADIUS);
        let has_control_border = |r: Rect| {
            rects.iter().any(|rs| {
                rs.rect == r
                    && rs.fill == Color32::TRANSPARENT
                    && rs.corner_radius == control_radius
                    && (rs.stroke.width - 1.0).abs() < f32::EPSILON
                    && [CONTROL_BORDER, CONTROL_BORDER_HOVER, ACCENT_FOCUS]
                        .contains(&rs.stroke.color)
            })
        };
        assert!(
            !rects.iter().any(|rs| rs.fill == CONTROL_BG
                && rs.stroke == Stroke::NONE
                && rs.corner_radius == expected_radius),
            "publish modal inputs must not use the old borderless CONTROL_BG pill"
        );

        let full_width_inputs: Vec<Rect> = rects
            .iter()
            .filter(|rs| {
                rs.fill == INPUT_BG
                    && rs.stroke == Stroke::NONE
                    && rs.corner_radius == control_radius
                    && (rs.rect.width() - expected_content_w).abs() <= 1.0
            })
            .map(|rs| rs.rect)
            .collect();
        assert_eq!(
            full_width_inputs.len(),
            3,
            "expected Commit message, PR title, and PR body to share exact full content width ({expected_content_w}), got {full_width_inputs:?}"
        );
        for r in &full_width_inputs {
            assert!(
                (r.left() - expected_left).abs() <= 1.0 && (r.right() - expected_right).abs() <= 1.0,
                "full-width input misaligned with island padding: {r:?} vs [{expected_left}, {expected_right}]"
            );
            assert!(
                has_control_border(*r),
                "full-width input {r:?} must carry the shared 1 pt control border"
            );
        }
        let single_line: Vec<&Rect> = full_width_inputs
            .iter()
            .filter(|r| (r.height() - CONTROL_HEIGHT).abs() <= 0.5)
            .collect();
        assert_eq!(
            single_line.len(),
            1,
            "PR title should be the one single-line input at CONTROL_HEIGHT, got {full_width_inputs:?}"
        );

        let branch_inputs: Vec<Rect> = rects
            .iter()
            .filter(|rs| {
                rs.fill == INPUT_BG
                    && rs.stroke == Stroke::NONE
                    && rs.corner_radius == control_radius
                    && (rs.rect.width() - expected_col_w).abs() <= 1.0
                    && (rs.rect.height() - CONTROL_HEIGHT).abs() <= 1.0
            })
            .map(|rs| rs.rect)
            .collect();
        assert_eq!(
            branch_inputs.len(),
            2,
            "expected Base branch and Head branch side-by-side at equal width ({expected_col_w}), got {branch_inputs:?}"
        );
        for r in &branch_inputs {
            assert!(
                has_control_border(*r),
                "branch input {r:?} must carry the shared 1 pt control border"
            );
        }
        assert!(
            (branch_inputs[0].top() - branch_inputs[1].top()).abs() <= 0.5,
            "Base and Head branch inputs must share the same vertical top"
        );
        assert!(
            (branch_inputs[0].left() - expected_left).abs() <= 1.0
                && (branch_inputs[1].right() - expected_right).abs() <= 1.0,
            "Base/Head branch row must align flush with left/right edges"
        );

        // Narrow screen clamps cleanly without overflowing viewport.
        let narrow_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 680.0));
        let mut narrow_out = None;
        for frame in 3..5 {
            narrow_out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(narrow_screen),
                    time: Some(frame as f64),
                    ..Default::default()
                },
                |ctx| {
                    draw_publish_modal(ctx, &t, &view, &mut state, &mut actions);
                },
            ));
        }
        let narrow_top: Vec<_> = narrow_out
            .unwrap()
            .shapes
            .into_iter()
            .map(|c| c.shape)
            .collect();
        let mut narrow_rects = Vec::new();
        collect_rects(&narrow_top, &mut narrow_rects);
        let narrow_shell = narrow_rects
            .iter()
            .find(|rs| {
                rs.fill == SHELL_BG
                    && rs.stroke == Stroke::NONE
                    && rs.corner_radius == expected_radius
                    && rs.rect.width() > 300.0
            })
            .map(|rs| rs.rect)
            .expect("narrow PR modal should paint shell");
        assert!(
            narrow_shell.width() <= narrow_screen.width() - 40.0,
            "narrow modal must stay within screen margins, got {}",
            narrow_shell.width()
        );

        // Escape dismisses the modal cleanly.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(wide_screen),
                events: vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                draw_publish_modal(ctx, &t, &view, &mut state, &mut actions);
            },
        );
        assert!(!state.pr_open, "Escape should close the PR modal");
        assert!(!state.commit_open);
    }

    #[test]
    fn steer_row_and_reject_form_use_the_shared_control_kit() {
        fn collect_rects(shapes: &[egui::epaint::Shape], out: &mut Vec<egui::epaint::RectShape>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Rect(rs) => out.push(rs.clone()),
                    egui::epaint::Shape::Vec(v) => collect_rects(v, out),
                    _ => {}
                }
            }
        }

        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        let mut view = view_at(2, ProjectionStatus::Proposed);
        view.history = vec![brief(2, ProjectionStatus::Proposed)];
        let mut state = ReviewViewState {
            reject_open: true,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0));
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let feed = Arc::new(Mutex::new(ReviewFeedState::default()));
                    draw_steer_upper_chrome(ui, &t, &view, &mut state, &feed, &mut actions);
                    draw_steer_action_row(ui, &t, &view, &mut state, &mut actions);
                });
            },
        );
        let shapes: Vec<_> = out.shapes.into_iter().map(|c| c.shape).collect();
        let mut rects = Vec::new();
        collect_rects(&shapes, &mut rects);
        let radius = CornerRadius::same(CONTROL_RADIUS);
        let at_control_height = |rs: &egui::epaint::RectShape| {
            rs.corner_radius == radius && (rs.rect.height() - CONTROL_HEIGHT).abs() <= 0.5
        };

        let approve = rects
            .iter()
            .filter(|rs| at_control_height(rs) && rs.fill == ACCENT)
            .count();
        assert_eq!(approve, 1, "Approve rev N is the single primary action");
        assert!(
            rects
                .iter()
                .any(|rs| at_control_height(rs) && rs.fill == t.danger.gamma_multiply(0.18)),
            "Reject / Submit Reject use the kit danger button"
        );
        let secondary: Vec<Rect> = rects
            .iter()
            .filter(|rs| at_control_height(rs) && rs.fill == CONTROL_BG)
            .map(|rs| rs.rect)
            .collect();
        assert!(
            secondary.len() >= 2,
            "Constraint (plus icon) and Cancel are kit secondary buttons, got {secondary:?}"
        );
        for r in &secondary {
            assert!(
                rects.iter().any(|rs| rs.rect == *r
                    && rs.fill == Color32::TRANSPARENT
                    && rs.stroke.color == CONTROL_BORDER),
                "secondary button {r:?} must carry the control border"
            );
        }
        assert!(
            rects.iter().any(|rs| rs.fill == INPUT_BG
                && rs.corner_radius == radius
                && rs.rect.height() > CONTROL_HEIGHT),
            "reject note is a kit text area on INPUT_BG"
        );
        assert!(
            !rects.iter().any(|rs| rs.fill == t.purple_deep),
            "no Steer control should keep the old purple_deep fill"
        );
    }

    /// #947 / #965: the sheet shows the pinned repository read-only, in the shared
    /// typography (muted field label, monospace `CODE_TEXT` value), says in words where the
    /// click publishes, and the action carries the pin shown when the sheet opened. A project
    /// record that names another repository (a near miss included) shows a danger line and
    /// blocks the publish; a case variant does not. With no pin the sheet offers a pin
    /// form (kit text input and secondary button) and cannot publish.
    #[test]
    fn publish_modal_shows_the_pin_warns_on_the_record_and_pins() {
        fn texts(shapes: &[egui::epaint::Shape], out: &mut Vec<(String, Color32, Rect)>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Text(ts) => {
                        let color = ts
                            .galley
                            .job
                            .sections
                            .first()
                            .map(|s| s.format.color)
                            .unwrap_or(Color32::TRANSPARENT);
                        let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                        out.push((ts.galley.text().replace('\n', " "), color, rect));
                    }
                    egui::epaint::Shape::Vec(v) => texts(v, out),
                    _ => {}
                }
            }
        }
        fn frame(
            ctx: &egui::Context,
            t: &Tokens,
            view: &ProjectionViewDto,
            state: &mut ReviewViewState,
            actions: &mut Vec<ReviewAction>,
            events: Vec<egui::Event>,
            modifiers: Modifiers,
        ) -> Vec<(String, Color32, Rect)> {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| draw_publish_modal(ctx, t, view, state, actions),
            );
            let shapes: Vec<_> = out.shapes.into_iter().map(|c| c.shape).collect();
            let mut found = Vec::new();
            texts(&shapes, &mut found);
            found
        }
        fn settle(
            ctx: &egui::Context,
            t: &Tokens,
            view: &ProjectionViewDto,
            state: &mut ReviewViewState,
            actions: &mut Vec<ReviewAction>,
        ) -> Vec<(String, Color32, Rect)> {
            let mut shown = Vec::new();
            for _ in 0..3 {
                shown = frame(ctx, t, view, state, actions, Vec::new(), Modifiers::NONE);
            }
            shown
        }
        fn submit(
            ctx: &egui::Context,
            t: &Tokens,
            view: &ProjectionViewDto,
            state: &mut ReviewViewState,
            actions: &mut Vec<ReviewAction>,
        ) {
            let enter = egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::CTRL,
            };
            let _ = frame(ctx, t, view, state, actions, vec![enter], Modifiers::CTRL);
        }
        fn click(
            ctx: &egui::Context,
            t: &Tokens,
            view: &ProjectionViewDto,
            state: &mut ReviewViewState,
            actions: &mut Vec<ReviewAction>,
            at: Pos2,
        ) {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            let events = vec![egui::Event::PointerMoved(at), button(true), button(false)];
            let _ = frame(ctx, t, view, state, actions, events, Modifiers::NONE);
        }
        let has = |shown: &[(String, Color32, Rect)], text: &str, color: Color32| {
            shown.iter().any(|(s, c, _)| s == text && *c == color)
        };

        let ctx = egui::Context::default();
        let t = Tokens::default();
        crate::theme::apply(&ctx, &t);
        ctx.style_mut(|s| s.animation_time = 0.0);
        let mut view = view_at(4, ProjectionStatus::Approved);
        view.project_id = "p-965".into();
        view.tree_hash = "abc123".into();
        view.provenance.summary = "Bind the destination".into();

        for is_pr in [true, false] {
            let mut state = ReviewViewState {
                github_backed: true,
                github_repo: "guzino/petard".into(),
                record_repo: "guzino/petard".into(),
                default_base_branch: "main".into(),
                ..Default::default()
            };
            if is_pr {
                state.open_pr_form(&view);
            } else {
                state.open_commit_form(&view);
            }
            assert_eq!(state.pr_repo, "guzino/petard");
            let mut actions = Vec::new();
            let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
            assert!(has(&shown, "Repository", t.muted), "{shown:?}");
            assert!(has(&shown, "guzino/petard", CODE_TEXT), "{shown:?}");
            let sentence = crate::review::pr::destination_text(
                "guzino/petard",
                "main",
                "petard/rev-4-bind-the-destination",
                is_pr,
            );
            assert!(shown.iter().any(|(s, _, _)| *s == sentence), "{sentence:?}");
            assert!(!shown.iter().any(|(_, c, _)| *c == t.danger), "{shown:?}");

            // The agent rewrites the record to a near miss while the sheet is open: a
            // danger line names both, and nothing can be published.
            state.record_repo = "guzlno/petard".into();
            let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
            let warning = crate::review::pr::record_warning("guzino/petard", "guzlno/petard")
                .expect("a near miss warns");
            assert!(has(&shown, &warning, t.danger), "{warning:?} in {shown:?}");
            submit(&ctx, &t, &view, &mut state, &mut actions);
            assert!(actions.is_empty(), "a mismatched record blocks the publish");

            // A record naming no GitHub repository (local, uploaded or deleted) does not
            // warn: the pin decides.
            state.record_repo = String::new();
            let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
            assert!(!shown.iter().any(|(_, c, _)| *c == t.danger), "{shown:?}");

            // A case variant of the pin is the same repository: no warning, and the
            // action carries the pin as shown.
            state.record_repo = "Guzino/Petard".into();
            state.github_repo = "evil/other".into();
            let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
            assert!(!shown.iter().any(|(_, c, _)| *c == t.danger), "{shown:?}");
            submit(&ctx, &t, &view, &mut state, &mut actions);
            let repo = match actions.as_slice() {
                [ReviewAction::CreatePr { repo, .. }] if is_pr => repo.clone(),
                [ReviewAction::Commit { repo, .. }] if !is_pr => repo.clone(),
                other => panic!("one publish action expected, got {} actions", other.len()),
            };
            assert_eq!(repo, "guzino/petard");
        }

        // No pin: the sheet says so, shows the record only for comparison (never
        // prefilled), and offers the pin form; nothing can be published.
        let mut state = ReviewViewState {
            github_backed: true,
            record_repo: "guzlno/petard".into(),
            default_base_branch: "main".into(),
            ..Default::default()
        };
        state.open_pr_form(&view);
        assert_eq!(state.pin_repo_draft, "", "the record is never prefilled");
        let mut actions = Vec::new();
        let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
        assert!(has(&shown, "Not pinned", t.danger), "{shown:?}");
        assert!(
            has(
                &shown,
                "The project record names guzlno/petard. The agent can change it.",
                t.muted
            ),
            "{shown:?}"
        );
        submit(&ctx, &t, &view, &mut state, &mut actions);
        assert!(actions.is_empty(), "no pin, no publish");
        assert!(state.pr_open);

        // The person types the real repository: the record's near miss is called out, and
        // Pin repository pins what they typed.
        state.pin_repo_draft = "guzino/petard".into();
        let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
        let warning = crate::review::pr::record_warning("guzino/petard", "guzlno/petard").unwrap();
        assert!(has(&shown, &warning, t.danger), "{shown:?}");
        let button = shown
            .iter()
            .find(|(s, _, _)| s == "Pin repository")
            .map(|(_, _, r)| r.center())
            .expect("a Pin repository button");
        click(&ctx, &t, &view, &mut state, &mut actions, button);
        match actions.as_slice() {
            [ReviewAction::PinRepo {
                project_id,
                repo,
                base_branch,
            }] => {
                assert_eq!(project_id, "p-965");
                assert_eq!(repo, "guzino/petard");
                assert_eq!(base_branch, "main");
            }
            other => panic!("one pin action expected, got {} actions", other.len()),
        }
        assert_eq!(
            crate::review::pr::pin_request("guzino/petard", "main"),
            serde_json::json!({ "repo": "guzino/petard", "base_branch": "main" })
        );

        // A draft that is not exactly owner/repo cannot be pinned.
        actions.clear();
        state.pin_repo_draft = "https://github.com/guzino/petard".into();
        let shown = settle(&ctx, &t, &view, &mut state, &mut actions);
        let button = shown
            .iter()
            .find(|(s, _, _)| s == "Pin repository")
            .map(|(_, _, r)| r.center())
            .unwrap();
        click(&ctx, &t, &view, &mut state, &mut actions, button);
        assert!(actions.is_empty());
    }

    #[test]
    fn publish_modal_auto_closes_when_revision_is_no_longer_approved() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut view = view_at(2, ProjectionStatus::NeedsRevision);
        view.project_id = "p-test".into();
        let mut state = ReviewViewState {
            github_backed: true,
            pr_open: true,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            draw_publish_modal(ctx, &t, &view, &mut state, &mut actions);
        });
        assert!(!state.pr_open);
        assert!(actions.is_empty());
    }
}
