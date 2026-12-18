// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Sticky Steer Bar (constraints chips, inline Reject / + Constraint / + Snapshot / Restore
//! confirmation forms, Approve rev N with 409 stale banner, Approved -> Export) and
//! strictly scoped Review keyboard shortcuts (no single-key Approve shortcut).

use crate::chat::palette::{paint_glyph_icon, GlyphIcon};
use crate::icons;
use crate::review::feed::{
    ConstraintAuthor, ConstraintKind, DiffScope, ProjectionStatus, ProjectionViewDto,
    ReviewFeedState, StaleApproveErrorDto,
};
use crate::review::layout::{build_change_units, ChangeUnit};
use crate::review::selection::{files_line, selectable, SelectionPlan, FROZEN_TIP};
use crate::review::{
    DiffLayoutPref, NewConstraintRequest, ReviewAction, ReviewMode, ReviewViewState,
};
use crate::shell::{
    self, SegmentOption, TextInputOptions, CONTROL_BG, CONTROL_HEIGHT, CONTROL_RADIUS,
    CONTROL_SELECTED_BG, ISLAND_RADIUS, SHELL_GUTTER_X,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, CornerRadius, Frame, Id, Key, Layout, Margin, Modal, Modifiers, RichText, Stroke,
    Ui, Vec2,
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
    /// `X` or `Space`: check or uncheck the active change (#278, #986). Not Approve.
    ToggleReviewed,
    /// `F`: check every change of the active change's file (#986).
    SelectFile,
    /// `Shift+F`: uncheck every change of the active change's file (#986).
    ClearFile,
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
    pub key_space: bool,
    pub key_f: bool,
    pub key_shift_f: bool,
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
    if inp.key_x || inp.key_space {
        return Some(ReviewShortcut::ToggleReviewed);
    }
    if inp.key_shift_f {
        return Some(ReviewShortcut::ClearFile);
    }
    if inp.key_f {
        return Some(ReviewShortcut::SelectFile);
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
                snap.key_space = i.key_pressed(Key::Space);
                snap.key_f = i.key_pressed(Key::F);
                snap.key_a = i.key_pressed(Key::A);
                snap.key_enter = i.key_pressed(Key::Enter);
            }
            if no_ctrl && i.modifiers.shift {
                snap.key_shift_r = i.key_pressed(Key::R);
                snap.key_shift_f = i.key_pressed(Key::F);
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
        ReviewShortcut::SelectFile => set_active_file(state, units, true),
        ReviewShortcut::ClearFile => set_active_file(state, units, false),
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

/// Checks or unchecks the active change. A whole-file unit has a check when control gave
/// its file id (#986); with no active change it does nothing, so `X` and `Space` never
/// check something the reviewer has not stepped to.
fn toggle_active_reviewed(state: &mut ReviewViewState, units: &[ChangeUnit]) {
    let Some(id) = state.active_unit_id.as_deref() else {
        return;
    };
    if !units.iter().any(|u| u.id == id && selectable(u)) {
        return;
    }
    let id = id.to_string();
    state.toggle_selected(&id);
}

/// Checks (`on`) or unchecks every change of the active change's file (#986).
fn set_active_file(state: &mut ReviewViewState, units: &[ChangeUnit], on: bool) {
    let Some(path) = state
        .active_unit_id
        .as_deref()
        .and_then(|id| units.iter().find(|u| u.id == id))
        .map(|u| u.file_path.clone())
    else {
        return;
    };
    state.set_file_selected(units, &path, on);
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
        || state.pending_retire.is_some()
        || state.reject_open
        || state.constraint_open
        || state.snapshot_open;
    let approvable = approve_enabled(view, state) && signing_screen(view).is_none();
    let has_upper = !active_constraints.is_empty()
        || view.working_tree_dirty
        || state.stale_approve_error.is_some()
        || state.discard_error.is_some()
        || state.pending_discard.is_some()
        || has_inline_steer_form
        || approvable;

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
                        if let Some((id, text)) = draw_constraint_chip(ui, t, c) {
                            state.open_retire_confirm(id, text);
                        }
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

    // A refused discard (#986): control's reason, until dismissed or another revision.
    if state.discard_error.is_some() {
        draw_discard_refusal(ui, t, state);
        ui.add_space(4.0);
    }

    // 3. Inline forms (mutually exclusive).
    if state.pending_discard.is_some() {
        draw_discard_confirm(ui, t, view, state, actions);
        ui.add_space(4.0);
    } else if let Some(snap_id) = state.pending_restore_snap.clone() {
        draw_restore_confirm_form(ui, t, &snap_id, state, actions);
        ui.add_space(4.0);
    } else if let Some((id, text)) = state.pending_retire.clone() {
        draw_retire_confirm_form(ui, t, &id, &text, state, actions);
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
    } else if approvable {
        draw_approve_options(ui, t, state);
        ui.add_space(4.0);
    }
}

/// Approval note and "snapshot first" (#985 m9): both go with the signed approve request.
/// Folded by default to one line, so the diff keeps its room.
fn draw_approve_options(ui: &mut Ui, t: &Tokens, state: &mut ReviewViewState) {
    let preview = if state.approve_note.trim().is_empty() && !state.approve_snapshot {
        "Approval note and snapshot".to_string()
    } else {
        let mut bits = Vec::new();
        if !state.approve_note.trim().is_empty() {
            bits.push(format!(
                "Note: {}",
                short_text(state.approve_note.trim(), 40)
            ));
        }
        if state.approve_snapshot {
            bits.push("snapshot first".to_string());
        }
        bits.join(" · ")
    };
    if icons::disclosure_button(
        ui,
        state.approve_options_open,
        RichText::new(preview).size(11.0).color(t.muted),
        t.muted,
        t.ink,
    )
    .clicked()
    {
        state.approve_options_open = !state.approve_options_open;
    }
    if !state.approve_options_open {
        return;
    }
    ui.add_space(4.0);
    let width = ui.available_width();
    shell::themed_text_input(
        ui,
        t,
        "review_approve_note",
        &mut state.approve_note,
        TextInputOptions::new("Note kept with the approval (optional)", width),
    );
    ui.add_space(4.0);
    shell::themed_checkbox(
        ui,
        t,
        &mut state.approve_snapshot,
        "Snapshot the workspace when approving",
    );
}

/// Island row gap. Same 6 pt as the silk gutter and the accountability strip.
pub const STEER_ROW_GAP: f32 = 6.0;
pub const STEER_BUTTON_H: f32 = CONTROL_HEIGHT;
const STEER_ROW_TOP: f32 = 4.0;
/// Gap between the action buttons of an inline Steer form.
const FORM_BUTTON_GAP: f32 = 8.0;
const CONSTRAINT_LABEL: &str = "Constraint";
const EXPORT_LABEL: &str = "Export";
/// Size of the `Base <sha>  subject` line above the buttons.
const BASE_LINE_SIZE: f32 = 10.5;

/// The action row's buttons at the widths their labels need (measured with the kit's
/// button metrics, never guessed), and the `Base` line above them.
#[derive(Debug, Clone, PartialEq)]
pub struct SteerRowWidths {
    /// Reject, + Constraint.
    pub lead: Vec<f32>,
    /// Force approve and Approve; Export once approved (#978).
    pub decision: Vec<f32>,
    /// Height of the `Base <sha>` line plus its gap; 0 without a base commit (#782).
    pub base_line_h: f32,
}

/// Measures the action row `view` would draw now.
pub fn steer_row_widths(
    ui: &Ui,
    view: &ProjectionViewDto,
    state: &ReviewViewState,
) -> SteerRowWidths {
    let w = |label: &str, icon: bool| shell::themed_button_width(ui, label, icon);
    let mut lead = vec![w(&reject_label(), false)];
    let plan = selection_plan(view, state);
    if shows_selection_actions(view, &plan) {
        lead.push(w(&discard_label(&plan), false));
        lead.push(w(&accept_label(&plan), false));
    }
    lead.push(w(CONSTRAINT_LABEL, true));
    let decision = if repin_offer(view).is_some() {
        vec![w(REPIN_LABEL, false)]
    } else if shows_export(view) {
        vec![w(EXPORT_LABEL, false)]
    } else {
        vec![
            w(&force_label(view, state), false),
            w(&approve_label(view, state), false),
        ]
    };
    let base_line_h = if base_commit_line(view).is_some() {
        ui.fonts(|f| f.row_height(&egui::FontId::monospace(BASE_LINE_SIZE))) + STEER_ROW_GAP
    } else {
        0.0
    };
    SteerRowWidths {
        lead,
        decision,
        base_line_h,
    }
}

/// Widths close to the kit's for the default labels, for tests that need no fonts.
#[cfg(test)]
pub fn sample_row_widths(approved: bool) -> SteerRowWidths {
    SteerRowWidths {
        lead: vec![84.0, 108.0],
        decision: if approved {
            vec![84.0]
        } else {
            vec![128.0, 156.0]
        },
        base_line_h: 0.0,
    }
}

/// An approved revision with a valid signature offers Export instead of the approvals.
fn shows_export(view: &ProjectionViewDto) -> bool {
    view.status == ProjectionStatus::Approved && !approval_unsigned(view)
}

/// How many button lines the action row needs so every label stays whole at `inner_w`.
pub fn steer_action_row_count(inner_w: f32, widths: &SteerRowWidths) -> u32 {
    let (lead, decision) = (&widths.lead, &widths.decision);
    if inner_w <= 0.0 {
        return (lead.len() + decision.len()) as u32;
    }
    let one_line: f32 = lead.iter().chain(decision).sum::<f32>()
        + STEER_ROW_GAP * (lead.len() + decision.len()).saturating_sub(1) as f32;
    if one_line <= inner_w + 0.5 {
        return 1;
    }
    // Wrapped: the edit actions and the decision cluster each start their own line, so
    // Force approve / Approve never split with one button left behind.
    greedy_rows(lead, inner_w) + greedy_rows(decision, inner_w)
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

/// One line of buttons stays 40 px, matching `pane::STEER_ACTION_ROW_HEIGHT`. A narrow pane
/// grows by full button rows plus the 6 pt gap, and the `Base` line adds its own height
/// (#985 M7: it used to be drawn inside the row without being budgeted).
pub fn steer_action_row_height(inner_w: f32, widths: &SteerRowWidths) -> f32 {
    let rows = steer_action_row_count(inner_w, widths).max(1);
    let content = STEER_ROW_TOP
        + widths.base_line_h
        + STEER_BUTTON_H * rows as f32
        + STEER_ROW_GAP * rows.saturating_sub(1) as f32;
    content.max(40.0)
}

/// Renders the sticky bottom Steer action row (`Reject`, `+ Constraint`,
/// `Force approve`, `Approve rev N`; an approved revision offers Export, the only way out of
/// the review store).
/// Labels stay whole. A narrow pane wraps onto another
/// line instead of overlapping.
pub fn draw_steer_action_row(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    let widths = steer_row_widths(ui, view, state);
    ui.spacing_mut().item_spacing.y = STEER_ROW_GAP;
    ui.add_space(STEER_ROW_TOP);
    if let Some(line) = base_commit_line(view) {
        let width = ui.available_width();
        ui.add_sized(
            Vec2::new(width, widths.base_line_h - STEER_ROW_GAP),
            egui::Label::new(
                RichText::new(line)
                    .monospace()
                    .size(BASE_LINE_SIZE)
                    .color(t.muted),
            )
            .truncate(),
        )
        .on_hover_text(BASE_COMMIT_TIP);
    }

    let busy = state.action_in_flight;
    // An approval with no valid signature (#782) does not count: offer Approve (of the
    // diff on screen) again.
    let is_approved = shows_export(view);
    let width = ui.available_width();
    if steer_action_row_count(width, &widths) <= 1 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = STEER_ROW_GAP;
            draw_reject_button(ui, t, view, state, busy);
            draw_selection_buttons(ui, t, view, state, actions);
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
                draw_reject_button(ui, t, view, state, busy);
                draw_selection_buttons(ui, t, view, state, actions);
                draw_constraint_button(ui, t, state, busy);
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(STEER_ROW_GAP, STEER_ROW_GAP);
                draw_decision_cluster_reading_order(ui, t, view, state, actions, busy, is_approved);
            });
        });
    }
}

/// Discard selected and Accept selected show on a proposed revision once a change is
/// checked (#986), so the action row keeps its size, and the diff its room, until then.
pub fn shows_selection_actions(view: &ProjectionViewDto, plan: &SelectionPlan) -> bool {
    view.revision > 0
        && view.status == ProjectionStatus::Proposed
        && !shows_export(view)
        && !plan.selected.is_empty()
}

/// The checked and unchecked changes of the revision on screen.
pub fn selection_plan(view: &ProjectionViewDto, state: &ReviewViewState) -> SelectionPlan {
    state.selection.plan(&build_change_units(&view.files))
}

fn discard_label(plan: &SelectionPlan) -> String {
    format!("Discard selected ({})", plan.selected.len())
}

fn accept_label(plan: &SelectionPlan) -> String {
    format!("Accept selected ({})", plan.selected.len())
}

const TURN_RUNNING_TIP: &str =
    "An agent turn is running: stop the agent or wait for its turn to end";

pub const SELECT_HINT: &str =
    "Check the changes first: X or Space checks the active change, F a whole file, Shift+F clears it";

/// Why Discard selected (`accept == false`) or Accept selected cannot run now; `Ok` when
/// it can. Both act on the latest proposed revision only, as an approval does.
pub fn selection_gate(
    view: &ProjectionViewDto,
    state: &ReviewViewState,
    plan: &SelectionPlan,
    accept: bool,
) -> Result<(), &'static str> {
    if state.action_in_flight {
        return Err("Action in flight");
    }
    if state.selection_frozen() {
        return Err(FROZEN_TIP);
    }
    if state.turn_running {
        return Err(TURN_RUNNING_TIP);
    }
    if no_signing(view) {
        return Err(no_signing_tip(view));
    }
    if view.working_tree_dirty || state.stale_approve_error.is_some() {
        return Err("Working tree changed since proposed revision - review delta first");
    }
    let latest = view
        .history
        .iter()
        .map(|h| h.rev)
        .max()
        .unwrap_or(view.revision);
    if view.revision != latest {
        return Err("Only the latest revision can be changed");
    }
    if plan.selected.is_empty() {
        return Err(SELECT_HINT);
    }
    if plan.unselected.is_empty() {
        return Err(if accept {
            "Every change is checked: Approve the revision instead"
        } else {
            "Every change is checked: Reject the revision instead"
        });
    }
    Ok(())
}

fn draw_selection_buttons(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    let plan = selection_plan(view, state);
    if !shows_selection_actions(view, &plan) {
        return;
    }
    for accept in [false, true] {
        let label = if accept {
            accept_label(&plan)
        } else {
            discard_label(&plan)
        };
        let gate = selection_gate(view, state, &plan, accept);
        let resp = shell::themed_secondary_button(ui, t, &label, gate.is_ok());
        // The ids name hunks of the whole frozen change set: show it first, as Approve does.
        if let (Ok(()), Some(query)) = (gate, signing_screen(view)) {
            if resp.clicked() {
                actions.push(ReviewAction::ShowFullChangeSet(query));
            }
            resp.on_hover_text(SHOW_BEFORE_DISCARD_TIP);
            continue;
        }
        if resp.clicked() {
            state.open_discard_confirm(view, &plan, accept);
        }
        match gate {
            Err(why) => resp.on_hover_text(why),
            Ok(()) if accept => resp.on_hover_text(
                "Discard the unchecked changes, then approve the revision that holds the checked ones",
            ),
            Ok(()) => resp.on_hover_text(
                "Put the checked changes back to the base; the rest becomes the next revision",
            ),
        };
    }
}

pub const SHOW_BEFORE_DISCARD_TIP: &str = "Discarding names changes of the whole frozen \
change set, so it is shown first: check the changes there, then discard or accept.";

/// Confirms a discard (#986), naming the counts and the files, with an optional note to
/// the agent. Sends nothing unless the revision on screen is still the one it was opened
/// for; the confirmation closes as it sends, so a second click cannot send it again.
fn draw_discard_confirm(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    let Some(confirm) = state.pending_discard.clone() else {
        return;
    };
    let rev = confirm.shown.revision;
    let n = confirm.discard.len();
    let total = n + confirm.keep;
    let (title, body, go) = if confirm.accept {
        (
            format!("Accept {} of {total} changes from rev {rev}?", confirm.keep),
            format!(
                "The {n} unchecked change(s) in {} go back to the base in the working tree. \
                 The {} checked change(s) are frozen as rev {}, which is then approved with \
                 your signature; rev {rev} becomes superseded.",
                files_line(&confirm.discard_files, 3),
                confirm.keep,
                rev + 1
            ),
            format!("Discard {n} and approve rev {}", rev + 1),
        )
    } else {
        (
            format!("Discard {n} of {total} changes from rev {rev}?"),
            format!(
                "The {n} checked change(s) in {} go back to the base in the working tree. \
                 The other {} are frozen as rev {}, proposed; rev {rev} becomes superseded. \
                 The agent is told what was discarded.",
                files_line(&confirm.discard_files, 3),
                confirm.keep,
                rev + 1
            ),
            format!("Discard {n} change(s)"),
        )
    };
    let mut note = confirm.note.clone();
    let mut close = false;
    let mut send = false;
    let framed = egui::Frame::NONE
        .fill(t.danger.gamma_multiply(0.14))
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(RichText::new(title).strong().size(11.5).color(t.ink));
            ui.add_space(2.0);
            ui.label(RichText::new(body).size(11.0).color(t.muted));
            ui.add_space(4.0);
            draw_discard_items(ui, t, &confirm);
            ui.add_space(4.0);
            let width = ui.available_width();
            shell::themed_text_input(
                ui,
                t,
                "review_discard_note",
                &mut note,
                TextInputOptions::new("Note to the agent (optional)...", width),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                let busy = state.action_in_flight;
                let resp = if confirm.accept {
                    shell::themed_primary_button(ui, t, &go, !busy)
                } else {
                    shell::themed_danger_button(ui, t, &go, !busy)
                };
                send = resp.clicked();
                close = shell::themed_secondary_button(ui, t, "Cancel", true).clicked();
            });
        });
    if let Some(c) = state.pending_discard.as_mut() {
        c.note = note;
        if !c.revealed {
            c.revealed = true;
            // At once: an animated scroll would leave the buttons off screen for a moment.
            framed.response.scroll_to_me_animation(
                Some(egui::Align::Max),
                egui::style::ScrollAnimation::none(),
            );
        }
    }
    if close {
        state.pending_discard = None;
    } else if send {
        submit_discard(view, state, actions);
    }
}

/// The changes the confirmation discards, one per line, so the person sees exactly what
/// is signed. A long list scrolls inside a bounded box.
fn draw_discard_items(ui: &mut Ui, t: &Tokens, confirm: &crate::review::DiscardConfirm) {
    let heading = if confirm.accept {
        "Unchecked, put back:"
    } else {
        "Checked, put back:"
    };
    ui.label(RichText::new(heading).size(10.5).color(t.muted));
    egui::ScrollArea::vertical()
        .id_salt("review_discard_items")
        .max_height(DISCARD_ITEMS_MAX_H)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for item in &confirm.items {
                ui.add(
                    egui::Label::new(RichText::new(item).monospace().size(10.5).color(t.ink))
                        .wrap(),
                );
            }
        });
}

const DISCARD_ITEMS_MAX_H: f32 = 96.0;

/// Why a confirmed discard must not be sent now, checked at the click: another revision or
/// tree on screen, a revision that is no longer the latest proposed one, an agent turn
/// running, or checks that no longer match what the confirmation named.
fn discard_still_valid(
    view: &ProjectionViewDto,
    state: &ReviewViewState,
    confirm: &crate::review::DiscardConfirm,
) -> Result<(), String> {
    if crate::review::feed::ShownTree::of(view) != confirm.shown {
        return Err(
            "Not sent: the revision on screen changed before you confirmed. Check \
             the changes again."
                .into(),
        );
    }
    let latest = view
        .history
        .iter()
        .map(|h| h.rev)
        .max()
        .unwrap_or(view.revision);
    if view.status != ProjectionStatus::Proposed || view.revision != latest {
        return Err(format!(
            "Not sent: rev {} is no longer the latest proposed revision. Review the latest \
             one and check the changes again.",
            view.revision
        ));
    }
    if state.turn_running {
        return Err(
            "Not sent: an agent turn is running in this project. Stop the agent or \
             wait for its turn to end, then confirm again."
                .into(),
        );
    }
    let plan = selection_plan(view, state);
    let (discard, keep) = if confirm.accept {
        (plan.unselected, plan.selected.len())
    } else {
        (plan.selected, plan.unselected.len())
    };
    if discard != confirm.discard || keep != confirm.keep {
        return Err(
            "Not sent: the selection changed after the confirmation opened. Check \
             the changes and confirm again."
                .into(),
        );
    }
    Ok(())
}

/// Sends the confirmed discard, once, only if it is still what the person confirmed on
/// the revision on screen (see `discard_still_valid`); otherwise it sends nothing and
/// says why, keeping the checks.
pub fn submit_discard(
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    let Some(confirm) = state.pending_discard.take() else {
        return;
    };
    if state.action_in_flight {
        return;
    }
    if let Err(why) = discard_still_valid(view, state, &confirm) {
        state.discard_error = Some(why);
        return;
    }
    let note = confirm.note.trim();
    actions.push(ReviewAction::DiscardHunks {
        revision: confirm.shown.revision,
        shown: confirm.shown.clone(),
        hunk_ids: confirm.discard,
        note: (!note.is_empty()).then(|| note.to_string()),
        approve_after: confirm.accept,
    });
    // Set here too, not only when the action is dispatched: nothing else may start first.
    state.action_in_flight = true;
}

fn draw_discard_refusal(ui: &mut Ui, t: &Tokens, state: &mut ReviewViewState) {
    let Some(why) = state.discard_error.clone() else {
        return;
    };
    egui::Frame::NONE
        .fill(t.amber.gamma_multiply(0.16))
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 28.0).max(40.0);
                ui.add_sized(
                    Vec2::new(w, 0.0),
                    egui::Label::new(RichText::new(why).size(11.0).color(t.ink)).wrap(),
                );
                if close_icon_button(ui, t, "Dismiss").clicked() {
                    state.discard_error = None;
                }
            });
        });
}

fn reject_label() -> String {
    format!("{}  Reject", icons::REJECT)
}

/// Only a proposed revision can be rejected: control answers `409 not_proposed` for any
/// other status (#985 m2).
pub fn reject_button_enabled(view: &ProjectionViewDto, busy: bool) -> bool {
    !busy
        && view.revision > 0
        && view.status == ProjectionStatus::Proposed
        && !approval_unsigned(view)
}

fn draw_reject_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    busy: bool,
) {
    let can_reject = reject_button_enabled(view, busy);
    let resp = shell::themed_danger_button(ui, t, &reject_label(), can_reject);
    if resp.clicked() {
        state.open_reject_form(view.revision);
    }
    if !can_reject {
        resp.on_hover_text(if busy {
            "Action in flight"
        } else {
            "Only a Proposed revision can be rejected"
        });
    }
}

fn draw_constraint_button(ui: &mut Ui, t: &Tokens, state: &mut ReviewViewState, busy: bool) {
    if shell::themed_button_with_icon(
        ui,
        t,
        Some(shell::KitIcon::Plus),
        CONSTRAINT_LABEL,
        shell::ButtonVariant::Secondary,
        !busy,
    )
    .clicked()
    {
        state.open_constraint_form();
    }
}

/// Right-to-left: Approve (or, once approved, Export) is the rightmost control, Force approve
/// sits on its left.
fn draw_decision_cluster(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
    is_approved: bool,
) {
    if repin_offer(view).is_some() {
        draw_repin_button(ui, t, view, state, busy);
    } else if is_approved {
        draw_export_button(ui, t, view, state, actions, busy);
    } else {
        draw_approve_button(ui, t, view, state, actions, busy);
        draw_force_button(ui, t, view, state, actions, busy);
    }
}

pub const REPIN_LABEL: &str = "Continue from last reviewed content";
/// The confirmation's title (#1015 round 9).
pub const REPIN_TITLE: &str = "Continue review from last reviewed content";

const REPIN_TIP: &str = "The base commit cannot be read and verified any more (removed, or \
a tree git rejects), so nothing can be proposed or approved against it. This continues \
the review from the last reviewed content: every change since then, including commits, is \
shown. This review's revisions are archived, not deleted, and nothing is approved by it.";

/// The HEAD control offers for a re-pin: only while the base cannot be read and verified
/// (#1015 round 7).
pub fn repin_offer(view: &ProjectionViewDto) -> Option<&str> {
    if !view.base_unverified {
        return None;
    }
    view.base_commit.as_ref()?.repin_head.as_deref()
}

fn draw_repin_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    busy: bool,
) {
    let Some(head) = repin_offer(view) else {
        return;
    };
    let resp = shell::themed_secondary_button(ui, t, REPIN_LABEL, !busy);
    if resp.clicked() {
        state.close_inline_forms();
        state.confirm_repin = Some((view.project_id.clone(), head.to_string()));
    }
    resp.on_hover_text(if busy { "Action in flight" } else { REPIN_TIP });
}

/// Confirms a re-pin (#1015 round 7): the person signs it, naming the HEAD shown here.
pub fn draw_repin_popup(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    let Some((project_id, head)) = state.confirm_repin.clone() else {
        return;
    };
    let can_confirm = !state.action_in_flight;
    let short: String = head.chars().take(12).collect();
    let modal = shell::themed_modal(ui.ctx(), t, "review_repin_base", REPIN_TITLE, 460.0, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "The base commit of this review cannot be read and verified any more. \
                     Review continues from the last reviewed content; every change since \
                     then, including commits (HEAD is now {short}), will be shown. Every \
                     revision of this review, approved ones included, is archived in the \
                     review store (kept, not deleted). Nothing is approved, and the working \
                     tree is not changed."
                ))
                .size(12.5)
                .color(t.ink),
            )
            .wrap(),
        );
        ui.add_space(12.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let mut dismiss = false;
            if shell::themed_danger_button(ui, t, "Continue review", can_confirm).clicked() {
                actions.push(ReviewAction::RepinBase {
                    project_id: project_id.clone(),
                    head: head.clone(),
                });
                dismiss = true;
            }
            if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
                dismiss = true;
            }
            dismiss
        })
        .inner
    });
    if modal.inner || modal.close {
        state.confirm_repin = None;
    }
}

/// Reading order for a wrapped row: Force approve, then Approve; once approved, Export.
fn draw_decision_cluster_reading_order(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    busy: bool,
    is_approved: bool,
) {
    if repin_offer(view).is_some() {
        draw_repin_button(ui, t, view, state, busy);
    } else if is_approved {
        draw_export_button(ui, t, view, state, actions, busy);
    } else {
        draw_force_button(ui, t, view, state, actions, busy);
        draw_approve_button(ui, t, view, state, actions, busy);
    }
}

fn force_enabled(view: &ProjectionViewDto, state: &ReviewViewState) -> bool {
    force_approve_button_enabled(
        view,
        state.stale_approve_error.is_some(),
        state.action_in_flight,
    ) && !no_signing(view)
}

/// The Force approve label: it first shows the whole change set when the screen does not
/// (#782), and names the files not shown in full.
fn force_label(view: &ProjectionViewDto, state: &ReviewViewState) -> String {
    if force_enabled(view, state) && signing_screen(view).is_some() {
        return if view.frozen || view.revision == 0 {
            "Show full change set to force approve".to_string()
        } else {
            format!("Show rev {} to force approve", view.revision)
        };
    }
    match (
        not_shown_in_full(view).len(),
        partial_ack_pending(view, state),
    ) {
        (0, _) => "Force approve".to_string(),
        (n, true) => format!("Force approve: {n} file(s) not shown in full"),
        (n, false) => format!("I force approve {n} file(s) not shown in full"),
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
    let can_force = force_enabled(view, state);
    let label = force_label(view, state);
    // Only the whole change set to be signed may be on screen when it is signed (#782): a
    // stale revision N shows the live diff, and a delta hides part of it. The first click
    // shows it; only a click on that screen signs.
    if let Some(query) = can_force.then(|| signing_screen(view)).flatten() {
        let resp = shell::themed_secondary_button(ui, t, &label, true);
        if resp.clicked() {
            actions.push(ReviewAction::ShowFullChangeSet(query));
        }
        resp.on_hover_text(SHOW_BEFORE_SIGNING_TIP);
        return;
    }
    let partial = not_shown_in_full(view);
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

/// An approval with no valid signature is treated like a proposed revision (#782): the
/// person reviews the diff on screen and approves it if they agree.
fn approve_enabled(view: &ProjectionViewDto, state: &ReviewViewState) -> bool {
    let gate_status = if approval_unsigned(view) {
        ProjectionStatus::Proposed
    } else {
        view.status
    };
    approve_button_enabled(
        view.revision,
        gate_status,
        view.working_tree_dirty,
        state.stale_approve_error.is_some(),
        state.action_in_flight,
    ) && !no_signing(view)
}

fn approve_label(view: &ProjectionViewDto, state: &ReviewViewState) -> String {
    if approve_enabled(view, state) && signing_screen(view).is_some() {
        return format!("{}  Show full change set to approve", icons::APPROVE);
    }
    // Files the screen does not show line by line need an explicit second click (#782).
    match (
        not_shown_in_full(view).len(),
        partial_ack_pending(view, state),
    ) {
        (0, _) if view.revision > 0 => {
            format!("{}  Approve rev {}", icons::APPROVE, view.revision)
        }
        (0, _) => format!("{}  Approve", icons::APPROVE),
        (n, true) => format!("{}  Approve: {n} file(s) not shown in full", icons::APPROVE),
        (n, false) => format!(
            "{}  I approve {n} file(s) not shown in full",
            icons::APPROVE
        ),
    }
}

fn draw_approve_button(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
    _busy: bool,
) {
    let unsigned = approval_unsigned(view);
    let can_approve = approve_enabled(view, state);
    let label = approve_label(view, state);
    if let Some(query) = can_approve.then(|| signing_screen(view)).flatten() {
        let resp = shell::themed_primary_button(ui, t, &label, true);
        if resp.clicked() {
            actions.push(ReviewAction::ShowFullChangeSet(query));
        }
        resp.on_hover_text(SHOW_BEFORE_SIGNING_TIP);
        return;
    }
    let partial = not_shown_in_full(view);
    let resp = shell::themed_primary_button(ui, t, &label, can_approve);
    if resp.clicked() {
        if partial_ack_pending(view, state) {
            state.partial_ack = Some(view.tree_sha256.clone());
        } else {
            let note = state.approve_note.trim();
            actions.push(ReviewAction::Approve {
                revision: view.revision,
                note: (!note.is_empty()).then(|| note.to_string()),
                snapshot: state.approve_snapshot,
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
/// covers it (#782): it does not count until the person approves it.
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

pub const BASE_COMMIT_TIP: &str = "The change set was made on this commit; the diff above \
is this commit -> the change set.";

/// The base commit the change set is committed onto, shown next to the decision buttons
/// (#782): `Base 1a2b3c4d5e6f  Fix the parser`.
pub fn base_commit_line(view: &ProjectionViewDto) -> Option<String> {
    let base = view.base_commit.as_ref()?;
    let short: String = base.sha.chars().take(12).collect();
    let subject = if base.continued {
        "(unreadable) - diffed from the last reviewed content".to_string()
    } else if base.subject.is_empty() {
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
and verified, so this diff cannot be shown as the change the revision makes: it cannot be \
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
) -> Option<(String, String)> {
    let mut retire_asked = None;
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
                // Retiring asks first (#985 m9): the rule stops reaching the agent.
                let retire = close_icon_button(ui, t, "Retire constraint");
                if retire.clicked() {
                    retire_asked = Some((c.id.clone(), c.text.clone()));
                }
            });
        });
    retire_asked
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

/// Points a kept Reject draft at `revision`: the note stays, the attached hunks do not,
/// since they were another revision's.
pub fn move_reject_draft(state: &mut ReviewViewState, revision: u32) {
    state.reject_for = revision;
    state.reject_attach_hunk = false;
}

/// The Reject to send for the draft, or `None`: an empty note, a send already in flight,
/// or a draft written for another revision than the one on screen. Attached hunks are the
/// checked changes when there are some, else the active hunk, all of the revision shown.
pub fn reject_submission(
    view: &ProjectionViewDto,
    state: &ReviewViewState,
) -> Option<ReviewAction> {
    let reason = state.reject_note.trim().to_string();
    if reason.is_empty() || state.reject_sending || state.reject_for != view.revision {
        return None;
    }
    let units = build_change_units(&view.files);
    let hunk_ids = if !state.reject_attach_hunk {
        Vec::new()
    } else {
        let checked = state.selection.plan(&units).selected;
        if checked.is_empty() {
            state
                .active_unit_id
                .iter()
                .filter(|id| units.iter().any(|u| &u.id == *id && u.hunk_idx.is_some()))
                .cloned()
                .collect()
        } else {
            checked
        }
    };
    let constraint = if state.reject_add_constraint {
        let ctext = state.reject_constraint_text.trim().to_string();
        (!ctext.is_empty()).then_some(NewConstraintRequest {
            kind: state.reject_constraint_kind,
            text: ctext,
        })
    } else {
        None
    };
    Some(ReviewAction::Reject {
        revision: view.revision,
        reason,
        hunk_ids,
        constraint,
    })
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
            let elsewhere = (state.reject_for != view.revision).then_some(state.reject_for);
            ui.label(
                RichText::new(format!("Reject rev {} (note required)", state.reject_for))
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

            if let Some(written_for) = elsewhere {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Draft written for rev {written_for}. Switch back, or move it to rev {}.",
                        view.revision
                    ))
                    .size(11.0)
                    .color(t.amber),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                    if shell::themed_secondary_button(
                        ui,
                        t,
                        &format!("Show rev {written_for}"),
                        true,
                    )
                    .clicked()
                    {
                        actions.push(ReviewAction::ShowFullChangeSet(Some(written_for)));
                    }
                    if shell::themed_secondary_button(
                        ui,
                        t,
                        &format!("Move draft to rev {}", view.revision),
                        view.status == ProjectionStatus::Proposed,
                    )
                    .clicked()
                    {
                        move_reject_draft(state, view.revision);
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let units = build_change_units(&view.files);
                let checked = state.selection.plan(&units).selected.len();
                if elsewhere.is_some() {
                    // The hunks on screen are another revision's: nothing to attach here.
                } else if checked > 0 {
                    let label = format!("Attach the {checked} checked change(s)");
                    shell::themed_checkbox(ui, t, &mut state.reject_attach_hunk, &label);
                } else if let Some(hunk_id) = state.active_unit_id.as_deref() {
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
                // Contract or Intent, as in + Constraint (#985 m9: it was always Intent).
                shell::themed_segmented_control(
                    ui,
                    t,
                    "review_reject_constraint_kind",
                    &mut state.reject_constraint_kind,
                    &[
                        SegmentOption::new(ConstraintKind::Contract, "Contract"),
                        SegmentOption::new(ConstraintKind::Intent, "Intent"),
                    ],
                );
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
            // The draft stays until control takes the rejection (#985 m2): a refused or lost
            // request leaves it here to send again.
            let sending = state.reject_sending;
            let can_submit = !trimmed.is_empty() && !sending && elsewhere.is_none();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                let submit_label = if sending {
                    "Sending..."
                } else {
                    "Submit Reject"
                };
                let submit_clicked =
                    shell::themed_danger_button(ui, t, submit_label, can_submit).clicked();
                if submit_clicked || ctrl_enter {
                    if let Some(action) = reject_submission(view, state) {
                        actions.push(action);
                        state.reject_sending = true;
                    }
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

/// Confirms retiring a constraint (#985 m9): it stops reaching the IR and the agent.
fn draw_retire_confirm_form(
    ui: &mut Ui,
    t: &Tokens,
    id: &str,
    text: &str,
    state: &mut ReviewViewState,
    actions: &mut Vec<ReviewAction>,
) {
    egui::Frame::NONE
        .fill(t.danger.gamma_multiply(0.14))
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(ISLAND_RADIUS))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Retire constraint \"{}\"? The agent and the IR stop seeing it.",
                        short_text(text, 80)
                    ))
                    .size(11.5)
                    .color(t.ink),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = FORM_BUTTON_GAP;
                if shell::themed_danger_button(ui, t, "Retire", true).clicked() {
                    actions.push(ReviewAction::RetireConstraint(id.to_string()));
                    state.close_inline_forms();
                }
                if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
                    state.close_inline_forms();
                }
            });
        });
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

const MODAL_MAX_W: f32 = 560.0;
const MODAL_MIN_W: f32 = 360.0;

/// "Exported to …" (#978): where the export went, Open folder, and the commands that
/// apply it. Built from the shared modal kit.
pub fn draw_export_result_modal(ctx: &egui::Context, t: &Tokens, state: &mut ReviewViewState) {
    let Some(result) = state.export_result.clone() else {
        return;
    };
    let screen = ctx.screen_rect();
    let modal_w = (screen.width() - 48.0).clamp(MODAL_MIN_W, MODAL_MAX_W);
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
    use crate::shell::{ACCENT, CONTROL_BORDER, INPUT_BG};
    use eframe::egui::{Color32, Pos2, Rect};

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
        assert!(state.selection.ids.is_empty(), "no active hunk: nothing");
        state.active_unit_id = Some("h1".into());
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(state.selection.ids.contains("h1"));
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(!state.selection.ids.contains("h1"), "X again unmarks");
        state.active_unit_id = Some("file:src/b.rs".into());
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert!(
            state.selection.ids.is_empty(),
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
        assert!(state.selection.ids.contains("h1"), "X over the pane marks");
        press(&mut state, Modifiers::SHIFT);
        assert!(state.selection.ids.contains("h1"), "Shift+X is not X");
        state.dock.pane_hovered = false;
        press(&mut state, Modifiers::NONE);
        assert!(
            state.selection.ids.contains("h1"),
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

    /// #1015 round 7: Re-pin is offered only while control says the base cannot be read
    /// and verified and names the HEAD to re-pin to; it then takes the decision slot
    /// (Approve and Force approve cannot sign anything there).
    #[test]
    fn repin_is_offered_only_for_an_unverified_base_with_a_head() {
        let mut view = signable_view();
        view.base_commit = Some(crate::review::feed::BaseCommitDto {
            sha: "a".repeat(40),
            subject: String::new(),
            repin_head: Some("b".repeat(40)),
            continued: false,
        });
        assert_eq!(
            repin_offer(&view),
            None,
            "a readable base is never re-pinned"
        );
        view.base_unverified = true;
        let head = "b".repeat(40);
        assert_eq!(repin_offer(&view), Some(head.as_str()));
        view.base_commit.as_mut().unwrap().repin_head = None;
        assert_eq!(repin_offer(&view), None);
        let dto: crate::review::feed::BaseCommitDto =
            serde_json::from_value(serde_json::json!({"sha": "a", "subject": ""})).unwrap();
        assert_eq!(dto.repin_head, None);
    }

    /// #1015 round 9: after the re-pin the review continues from its last reviewed
    /// content; control names the commit it continued from, which cannot be read. The base
    /// line says so, and an approved revision can be exported (its patch applies onto
    /// that commit).
    #[test]
    fn a_continued_review_names_its_base_and_can_be_exported() {
        let mut view = signable_view();
        view.status = ProjectionStatus::Approved;
        view.base_commit = serde_json::from_value(serde_json::json!({
            "sha": "c".repeat(40), "subject": "", "continued": true,
        }))
        .unwrap();
        let line = base_commit_line(&view).unwrap();
        assert!(
            line.starts_with(&format!("Base {}", "c".repeat(12))),
            "{line}"
        );
        assert!(line.contains("last reviewed content"), "{line}");
        assert_eq!(repin_offer(&view), None);
        assert!(export_enabled(&view, false));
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

    /// #979: Export is the only way an approved revision leaves the review store. The action
    /// row of an approved, signed revision offers Export and nothing that writes to a VCS; a
    /// proposed revision offers neither. Checked on one line and wrapped.
    #[test]
    fn approved_row_offers_export_and_nothing_that_writes_to_vcs() {
        fn texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.text().to_string()),
                    egui::epaint::Shape::Vec(v) => texts(v, out),
                    _ => {}
                }
            }
        }
        fn row_texts(view: &ProjectionViewDto, width: f32) -> Vec<String> {
            let t = Tokens::default();
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx, &t);
            let mut state = ReviewViewState::default();
            let mut actions = Vec::new();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_steer_action_row(ui, &t, view, &mut state, &mut actions);
                    });
                },
            );
            assert!(actions.is_empty(), "nothing is posted without a click");
            let shapes: Vec<_> = out.shapes.into_iter().map(|c| c.shape).collect();
            let mut drawn = Vec::new();
            texts(&shapes, &mut drawn);
            drawn
        }
        const VCS_WRITE: &[&str] = &["Commit", "Create PR", "Push", "Publish", "Pin"];

        let mut approved = signable_view();
        approved.status = ProjectionStatus::Approved;
        approved.history = vec![crate::review::feed::RevisionBriefDto {
            signed: Some(true),
            ..brief(2, ProjectionStatus::Approved)
        }];
        let parsed: ProjectionViewDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "base_commit": { "sha": "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d", "subject": "s" },
        }))
        .unwrap();
        approved.base_commit = parsed.base_commit;
        assert!(export_enabled(&approved, false));
        let proposed = signable_view();

        for width in [900.0, 300.0] {
            let drawn = row_texts(&approved, width);
            assert!(drawn.iter().any(|s| s == "Export"), "{width}: {drawn:?}");
            let drawn_proposed = row_texts(&proposed, width);
            assert!(
                !drawn_proposed.iter().any(|s| s == "Export"),
                "{width}: {drawn_proposed:?}"
            );
            for row in [&drawn, &drawn_proposed] {
                for label in VCS_WRITE {
                    assert!(
                        !row.iter().any(|s| s.contains(label)),
                        "{width}: {label} offered: {row:?}"
                    );
                }
            }
        }
        assert_eq!(steer_action_row_count(2000.0, &sample_row_widths(true)), 1);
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
            snapshot: false,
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

    /// The row widths `view` would draw, measured with the app's fonts.
    fn measured_widths(view: &ProjectionViewDto, state: &ReviewViewState) -> SteerRowWidths {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, &Tokens::default());
        let mut widths = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                widths = Some(steer_row_widths(ui, view, state));
            });
        });
        widths.expect("measured")
    }

    #[test]
    fn steer_row_wraps_on_a_narrow_pane_and_keeps_full_labels() {
        let view = signable_view();
        let state = ReviewViewState::default();
        let widths = measured_widths(&view, &state);
        let wide = steer_action_row_count(900.0, &widths);
        assert_eq!(wide, 1);
        assert_eq!(steer_action_row_height(900.0, &widths), 40.0);
        assert_eq!(steer_action_row_count(2000.0, &sample_row_widths(true)), 1);

        let docked = 300.0;
        let rows = steer_action_row_count(docked, &widths);
        assert!(rows >= 2, "narrow pane should wrap, got {rows} rows");
        assert!(steer_action_row_height(docked, &widths) > 40.0);

        let all: Vec<f32> = widths
            .lead
            .iter()
            .chain(&widths.decision)
            .copied()
            .collect();
        for w in &all {
            assert!(
                *w <= docked,
                "a single label must fit the narrow pane: {w} > {docked}"
            );
        }
        let lines = greedy_rows(&widths.lead, docked) + greedy_rows(&widths.decision, docked);
        assert_eq!(lines, rows);
        assert!((STEER_ROW_GAP - 6.0).abs() < f32::EPSILON);
    }

    /// #985 m1 / M7: the row is sized from the labels it draws, not fixed guesses, so a long
    /// label ("I force approve 3 file(s) not shown in full") wraps instead of being cut, and
    /// the Base line is budgeted, so the buttons stay inside the row.
    #[test]
    fn long_labels_and_the_base_line_stay_whole_inside_the_row() {
        fn texts(shapes: &[egui::epaint::Shape], out: &mut Vec<(String, Rect)>) {
            for shape in shapes {
                match shape {
                    egui::epaint::Shape::Text(ts) => out.push((
                        ts.galley.text().to_string(),
                        ts.galley.rect.translate(ts.pos.to_vec2()),
                    )),
                    egui::epaint::Shape::Vec(v) => texts(v, out),
                    _ => {}
                }
            }
        }
        let mut view = signable_view();
        view.working_tree_dirty = true;
        view.status = ProjectionStatus::Evolving;
        view.files = (0..3)
            .map(|i| crate::review::feed::DiffFileDto {
                path: format!("blob{i}.bin"),
                is_binary: true,
                size: Some(3),
                sha256: Some("d".repeat(64)),
                ..Default::default()
            })
            .collect();
        let parsed: ProjectionViewDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "base_commit": { "sha": "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d", "subject": "Tidy the loop bound" },
        }))
        .unwrap();
        view.base_commit = parsed.base_commit;
        // Acknowledged once: the longest label, the one that signs.
        let state = ReviewViewState {
            partial_ack: Some(view.tree_sha256.clone()),
            ..Default::default()
        };
        let force = force_label(&view, &state);
        assert_eq!(force, "I force approve 3 file(s) not shown in full");
        let widths = measured_widths(&view, &state);
        assert!(widths.base_line_h > 10.0, "{widths:?}");
        assert!(widths.decision[0] > 200.0, "{widths:?}");

        for width in [520.0_f32, 560.0, 600.0, 620.0] {
            let t = Tokens::default();
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx, &t);
            let row_h = steer_action_row_height(width, &widths);
            let mut state = ReviewViewState {
                partial_ack: Some(view.tree_sha256.clone()),
                ..Default::default()
            };
            let mut actions = Vec::new();
            let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, row_h));
            // A new area is laid out unseen on its first frame: draw the second.
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::Area::new(Id::new("row"))
                            .fixed_pos(Pos2::ZERO)
                            .show(ctx, |ui| {
                                ui.set_width(width);
                                ui.set_max_width(width);
                                ui.allocate_ui_with_layout(
                                    area.size(),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        draw_steer_action_row(
                                            ui,
                                            &t,
                                            &view,
                                            &mut state,
                                            &mut actions,
                                        )
                                    },
                                );
                            });
                    },
                ));
            }
            let shapes: Vec<_> = out
                .expect("ran")
                .shapes
                .into_iter()
                .map(|c| c.shape)
                .collect();
            let mut drawn = Vec::new();
            texts(&shapes, &mut drawn);
            for label in [force.as_str(), "Base 1a2b3c4d5e6f  Tidy the loop bound"] {
                let (_, rect) = drawn
                    .iter()
                    .find(|(s, _)| s == label)
                    .unwrap_or_else(|| panic!("{width}: {label:?} not drawn whole: {drawn:?}"));
                assert!(
                    area.expand(0.5).contains_rect(*rect),
                    "{width}: {label:?} at {rect:?} outside the row {area:?}"
                );
            }
        }
    }

    /// #985 m2: Reject only for a proposed revision (control refuses the rest with 409), and a
    /// sent rejection keeps its draft until control takes it.
    #[test]
    fn reject_is_offered_for_proposed_revisions_and_keeps_its_draft_until_taken() {
        let proposed = signable_view();
        assert!(reject_button_enabled(&proposed, false));
        assert!(!reject_button_enabled(&proposed, true));
        for status in [
            ProjectionStatus::Evolving,
            ProjectionStatus::NeedsRevision,
            ProjectionStatus::Approved,
            ProjectionStatus::Idle,
        ] {
            let mut v = signable_view();
            v.status = status;
            assert!(!reject_button_enabled(&v, false), "{status:?}");
        }

        let mut state = ReviewViewState::default();
        state.open_reject_form(2);
        state.reject_note = "add a guard".into();
        state.reject_sending = true;
        // Refused: the draft stays to send again.
        let _ = state.apply_mutation_outcome(
            crate::review::feed::ReviewMutationOutcome::ToastErr(
                "Reject refused (not_proposed): revision 2 is not proposed".into(),
            ),
            None,
        );
        assert!(state.reject_open && !state.reject_sending);
        assert_eq!(state.reject_note, "add a guard");
        // Taken: the form closes.
        state.reject_sending = true;
        let entry = state.apply_mutation_outcome(
            crate::review::feed::ReviewMutationOutcome::Rejected(Box::new(
                crate::review::feed::ReviewMutationOutcome::ToastOk("Rejected rev 2".into()),
            )),
            None,
        );
        assert!(!state.reject_open && state.reject_note.is_empty());
        assert_eq!(entry.text, "Rejected rev 2");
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

    /// A proposed revision `rev` with five hunks over two files and a binary file, as the
    /// whole frozen change set on screen (#986).
    fn five_hunk_view(rev: u32) -> ProjectionViewDto {
        use crate::review::feed::{DiffFileDto, DiffHunkDto};
        let mut view = signable_view();
        view.revision = rev;
        view.history = vec![brief(rev, ProjectionStatus::Proposed)];
        let hunk = |id: &str| DiffHunkDto {
            id: id.into(),
            header: "@@ -1 +1 @@".into(),
            ..Default::default()
        };
        view.files = vec![
            DiffFileDto {
                path: "src/a.c".into(),
                hunks: ["a1", "a2", "a3"].iter().map(|h| hunk(h)).collect(),
                file_id: "f-aaaaaaaaaaaa".into(),
                ..Default::default()
            },
            DiffFileDto {
                path: "src/b.c".into(),
                hunks: ["b1", "b2"].iter().map(|h| hunk(h)).collect(),
                file_id: "f-bbbbbbbbbbbb".into(),
                ..Default::default()
            },
        ];
        view
    }

    /// #1018 follow-up, failing first: a Reject draft kept after a failed send does not
    /// follow the selector to a newer revision. It is not sent for rev 3 while rev 3 is on
    /// screen and the draft was written for rev 2; moved, it goes to rev 3 without the old
    /// revision's hunk.
    #[test]
    fn a_reject_draft_stays_with_the_revision_it_was_written_for() {
        let mut state = ReviewViewState::default();
        let rev2 = five_hunk_view(2);
        state.open_reject_form(2);
        state.reject_note = "the guard is off by one".into();
        state.reject_attach_hunk = true;
        state.active_unit_id = Some("a2".into());
        let Some(ReviewAction::Reject {
            revision, hunk_ids, ..
        }) = reject_submission(&rev2, &state)
        else {
            panic!("the draft goes to the revision it was written for");
        };
        assert_eq!((revision, hunk_ids), (2, vec!["a2".to_string()]));

        // A new proposal moves Latest to rev 3: the draft is kept and not sent.
        let mut rev3 = five_hunk_view(3);
        rev3.files[0].hunks[1].id = "a2-rev3".into();
        assert!(
            reject_submission(&rev3, &state).is_none(),
            "a draft for rev 2 is never sent as a rejection of rev 3"
        );
        assert_eq!(state.reject_note, "the guard is off by one");
        // Moved explicitly: rev 3, the note, and none of rev 2's hunks.
        move_reject_draft(&mut state, 3);
        let Some(ReviewAction::Reject {
            revision,
            reason,
            hunk_ids,
            ..
        }) = reject_submission(&rev3, &state)
        else {
            panic!("a moved draft is sent");
        };
        assert_eq!((revision, reason.as_str()), (3, "the guard is off by one"));
        assert!(hunk_ids.is_empty(), "{hunk_ids:?}");
    }

    /// #986: Reject attaches every checked change of the revision on screen.
    #[test]
    fn reject_attaches_the_checked_changes() {
        let view = five_hunk_view(2);
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        state.open_reject_form(2);
        state.reject_note = "no".into();
        state.reject_attach_hunk = true;
        state.selection.toggle("b2");
        state.selection.toggle("a1");
        let Some(ReviewAction::Reject { hunk_ids, .. }) = reject_submission(&view, &state) else {
            panic!("sent");
        };
        assert_eq!(hunk_ids, ["a1", "b2"]);
    }

    /// #986: Discard selected and Accept selected need a split selection on the latest
    /// proposed revision, with nothing in flight.
    #[test]
    fn the_selection_buttons_wait_for_a_split_selection_on_the_latest_revision() {
        let view = five_hunk_view(2);
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        let gate = |state: &ReviewViewState, view: &ProjectionViewDto, accept| {
            selection_gate(view, state, &selection_plan(view, state), accept)
        };
        assert_eq!(gate(&state, &view, false), Err(SELECT_HINT));
        state.selection.toggle("a2");
        state.selection.toggle("b1");
        assert_eq!(gate(&state, &view, false), Ok(()));
        assert_eq!(gate(&state, &view, true), Ok(()));
        let units = build_change_units(&view.files);
        state.selection.set_all(&units, true);
        assert!(gate(&state, &view, false).unwrap_err().contains("Reject"));
        assert!(gate(&state, &view, true).unwrap_err().contains("Approve"));
        state.selection.set_file(&units, "src/b.c", false);
        state.action_in_flight = true;
        assert_eq!(gate(&state, &view, false), Err("Action in flight"));
        state.action_in_flight = false;
        let mut older = view.clone();
        older.history.push(brief(3, ProjectionStatus::Proposed));
        assert_eq!(
            gate(&state, &older, false),
            Err("Only the latest revision can be changed")
        );
        let mut dirty = view.clone();
        dirty.working_tree_dirty = true;
        assert!(gate(&state, &dirty, true).is_err());
    }

    /// #986: the confirmation fixes what it sends; one click sends it once, Accept sends the
    /// unchecked changes, and a confirmation opened for another revision or tree sends
    /// nothing. Another revision on screen clears the selection and the confirmation.
    #[test]
    fn a_confirmed_discard_is_sent_once_and_never_for_another_revision() {
        let view = five_hunk_view(2);
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        state.selection.toggle("a2");
        state.selection.toggle("b1");
        let plan = selection_plan(&view, &state);
        state.open_discard_confirm(&view, &plan, false);
        let mut actions = Vec::new();
        submit_discard(&view, &mut state, &mut actions);
        submit_discard(&view, &mut state, &mut actions);
        let [ReviewAction::DiscardHunks {
            revision,
            hunk_ids,
            approve_after,
            ..
        }] = actions.as_slice()
        else {
            panic!("exactly one request: {actions:?}");
        };
        assert_eq!((*revision, *approve_after), (2, false));
        assert_eq!(hunk_ids, &["a2", "b1"]);
        assert!(state.action_in_flight);

        // Accept selected discards the unchecked ones.
        state.action_in_flight = false;
        state.open_discard_confirm(&view, &plan, true);
        let mut actions = Vec::new();
        submit_discard(&view, &mut state, &mut actions);
        let [ReviewAction::DiscardHunks {
            hunk_ids,
            approve_after: true,
            ..
        }] = actions.as_slice()
        else {
            panic!("{actions:?}");
        };
        assert_eq!(hunk_ids, &["a1", "a3", "b2"]);

        // The tree moved after the confirmation opened: nothing is sent, the reason shows.
        state.action_in_flight = false;
        state.open_discard_confirm(&view, &plan, false);
        let mut moved = view.clone();
        moved.tree_sha256 = "d".repeat(64);
        let mut actions = Vec::new();
        submit_discard(&moved, &mut state, &mut actions);
        assert!(actions.is_empty());
        assert!(state
            .discard_error
            .as_deref()
            .unwrap()
            .starts_with("Not sent"));
        assert!(state.selection.ids.contains("a2"), "the selection stays");

        // A new revision on screen: the selection, a confirmation and the refusal go.
        state.open_discard_confirm(&view, &plan, false);
        state.follow_revision("p1", 3);
        assert!(state.pending_discard.is_none());
        assert!(state.selection.ids.is_empty());
        assert!(state.discard_error.is_none());
    }

    /// #1038, failing first: while a Discard or Accept confirmation is open the checks are
    /// frozen. Space, X, F, Shift+F, a check in the diff or the story, All and None change
    /// nothing, and the confirmation sends exactly what it names.
    #[test]
    fn the_checks_freeze_while_a_confirmation_is_open() {
        let view = five_hunk_view(2);
        let units = build_change_units(&view.files);
        for (accept, sent) in [(false, vec!["a2", "b1"]), (true, vec!["a1", "a3", "b2"])] {
            let mut state = ReviewViewState::default();
            state.follow_revision("p1", 2);
            state.toggle_selected("a2");
            state.toggle_selected("b1");
            let plan = selection_plan(&view, &state);
            state.open_discard_confirm(&view, &plan, accept);
            let before = state.selection.clone();
            // Discard selected and Accept selected are drawn disabled while it is open.
            let plan_now = selection_plan(&view, &state);
            for which in [false, true] {
                assert_eq!(
                    selection_gate(&view, &state, &plan_now, which),
                    Err(FROZEN_TIP)
                );
            }
            state.active_unit_id = Some("a2".into());
            for cmd in [
                ReviewShortcut::ToggleReviewed,
                ReviewShortcut::ClearFile,
                ReviewShortcut::SelectFile,
            ] {
                apply_shortcut_command(&mut state, &units, cmd);
            }
            state.toggle_selected("a3");
            state.set_file_selected(&units, "src/b.c", true);
            state.set_all_selected(&units, false);
            state.set_all_selected(&units, true);
            assert_eq!(state.selection, before, "accept={accept}: the checks moved");
            let mut actions = Vec::new();
            submit_discard(&view, &mut state, &mut actions);
            let [ReviewAction::DiscardHunks { hunk_ids, .. }] = actions.as_slice() else {
                panic!("accept={accept}: {actions:?} {:?}", state.discard_error);
            };
            assert_eq!(hunk_ids, &sent, "accept={accept}");
            // Closed, the checks move again.
            state.action_in_flight = false;
            state.toggle_selected("a3");
            assert!(state.selection.ids.contains("a3"));
        }
    }

    /// #1038, failing first: a selection that changed under the confirmation anyway is not
    /// sent, for Discard and Accept, whether a change was unchecked (the counts move) or
    /// swapped for another in the same file (the counts and files read the same).
    #[test]
    fn a_selection_changed_under_the_confirmation_is_not_sent() {
        let view = five_hunk_view(2);
        type Edit = fn(&mut crate::review::selection::HunkSelection);
        let unchecked: Edit = |s| s.toggle("a2");
        let swapped: Edit = |s| {
            s.toggle("a2");
            s.toggle("a3");
        };
        for accept in [false, true] {
            for (what, edit) in [("unchecked", unchecked), ("swapped", swapped)] {
                let mut state = ReviewViewState::default();
                state.follow_revision("p1", 2);
                state.toggle_selected("a2");
                state.toggle_selected("b1");
                let plan = selection_plan(&view, &state);
                state.open_discard_confirm(&view, &plan, accept);
                edit(&mut state.selection);
                let now = state.selection.clone();
                let mut actions = Vec::new();
                submit_discard(&view, &mut state, &mut actions);
                assert!(actions.is_empty(), "accept={accept} {what}: {actions:?}");
                let why = state.discard_error.clone().unwrap_or_default();
                assert!(
                    why.starts_with("Not sent: the selection changed"),
                    "accept={accept} {what}: {why}"
                );
                assert!(state.pending_discard.is_none());
                assert!(!state.action_in_flight);
                assert_eq!(state.selection, now, "the checks stay as they are");
            }
        }
    }

    /// #986 polish 2: retiring a constraint while a Discard or Accept confirmation is open
    /// closes the confirmation, as every other inline form does, so the retire question
    /// is the one on screen.
    #[test]
    fn retiring_a_constraint_closes_an_open_confirmation() {
        use crate::review::feed::{ConstraintAuthor, ConstraintItemDto, ConstraintKind};
        let mut view = five_hunk_view(2);
        view.constraints = vec![ConstraintItemDto {
            id: "c1".into(),
            kind: ConstraintKind::Contract,
            text: "slots stay bounded".into(),
            author: ConstraintAuthor::Human,
            active: true,
            ..Default::default()
        }];
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        state.toggle_selected("a2");
        let plan = selection_plan(&view, &state);
        state.open_discard_confirm(&view, &plan, false);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let feed = Arc::new(Mutex::new(ReviewFeedState::default()));
        let mut actions = Vec::new();
        let mut frame = |state: &mut ReviewViewState, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_steer_upper_chrome(ui, &t, &view, state, &feed, &mut actions);
                    });
                },
            )
        };
        let out = frame(&mut state, Vec::new());
        let update = out.platform_output.accesskit_update.expect("accesskit");
        let retire = update
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.label() == Some("Retire constraint"))
            .and_then(|n| n.bounds())
            .expect("the chip's retire button");
        let at = Pos2::new(
            ((retire.x0 + retire.x1) / 2.0) as f32,
            ((retire.y0 + retire.y1) / 2.0) as f32,
        );
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut state, vec![egui::Event::PointerMoved(at)]);
        frame(&mut state, vec![press(true), press(false)]);
        assert_eq!(
            state.pending_retire,
            Some(("c1".to_string(), "slots stay bounded".to_string()))
        );
        assert!(
            state.pending_discard.is_none(),
            "the confirmation closes for the retire question"
        );
        assert!(actions.is_empty(), "nothing is sent: {actions:?}");
        assert!(state.selection.ids.contains("a2"), "the checks stay");
    }

    /// #1038: at submit the revision must still be the latest proposed one, and no agent
    /// turn may run; otherwise nothing is sent and the reason shows.
    #[test]
    fn a_discard_is_sent_only_for_the_latest_proposed_revision_with_no_turn_running() {
        let view = five_hunk_view(2);
        let open = |state: &mut ReviewViewState| {
            state.follow_revision("p1", 2);
            state.toggle_selected("a2");
            let plan = selection_plan(&view, state);
            state.open_discard_confirm(&view, &plan, false);
        };
        let mut newer = view.clone();
        newer.history.push(brief(3, ProjectionStatus::Proposed));
        let mut not_proposed = view.clone();
        not_proposed.status = ProjectionStatus::Superseded;
        for (what, shown, turn, needle) in [
            ("newer", &newer, false, "no longer the latest proposed"),
            (
                "superseded",
                &not_proposed,
                false,
                "no longer the latest proposed",
            ),
            ("turn", &view, true, "agent turn is running"),
        ] {
            let mut state = ReviewViewState::default();
            open(&mut state);
            state.turn_running = turn;
            let mut actions = Vec::new();
            submit_discard(shown, &mut state, &mut actions);
            assert!(actions.is_empty(), "{what}: {actions:?}");
            let why = state.discard_error.clone().unwrap_or_default();
            assert!(
                why.starts_with("Not sent") && why.contains(needle),
                "{what}: {why}"
            );
            assert!(
                state.selection.ids.contains("a2"),
                "{what}: the checks stay"
            );
        }
        let mut state = ReviewViewState {
            turn_running: true,
            ..Default::default()
        };
        state.follow_revision("p1", 2);
        state.toggle_selected("a2");
        let plan = selection_plan(&view, &state);
        assert!(selection_gate(&view, &state, &plan, false).is_err());
    }

    /// #1038: the confirmation lists each change it discards, by file and lines, not just
    /// the counts.
    #[test]
    fn the_confirmation_lists_each_discarded_change() {
        let mut view = five_hunk_view(2);
        for (i, h) in view.files[0].hunks.iter_mut().enumerate() {
            h.new_start = 10 * (i as u32 + 1);
            h.new_lines = 4;
        }
        view.files[1].hunks[0].old_start = 7;
        view.files[1].hunks[0].old_lines = 2;
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        state.toggle_selected("a2");
        state.toggle_selected("b1");
        let plan = selection_plan(&view, &state);
        state.open_discard_confirm(&view, &plan, false);
        let items = &state.pending_discard.as_ref().unwrap().items;
        assert_eq!(
            items,
            &[
                "src/a.c  lines 20-23  +0 -0",
                "src/b.c  old lines 7-8  +0 -0"
            ]
        );
        state.open_discard_confirm(&view, &plan, true);
        let items = &state.pending_discard.as_ref().unwrap().items;
        assert_eq!(items.len(), 3, "Accept lists the unchecked ones: {items:?}");
        assert!(items[0].starts_with("src/a.c  lines 10-13"), "{items:?}");
    }

    /// #986: a refused discard keeps the selection and shows the reason until another
    /// revision or a successful action.
    #[test]
    fn a_refused_discard_keeps_the_selection() {
        let mut state = ReviewViewState::default();
        state.follow_revision("p1", 2);
        state.selection.toggle("a2");
        state.action_in_flight = true;
        let why = crate::review::feed::discard_refusal(
            409,
            &serde_json::json!({ "reason": "agent_turn_running", "run_state": "running" }),
        );
        let entry = state.apply_mutation_outcome(
            crate::review::feed::ReviewMutationOutcome::DiscardRefused(why.clone()),
            None,
        );
        assert!(!state.action_in_flight);
        assert!(state.selection.ids.contains("a2"));
        assert_eq!(state.discard_error.as_deref(), Some(why.as_str()));
        assert!(
            entry.text.contains("agent turn is running"),
            "{}",
            entry.text
        );
        state.follow_revision("p1", 2);
        assert!(state.discard_error.is_some(), "a refresh keeps it");
    }

    /// Space toggles like X; F and Shift+F check or clear the active change's file. A and
    /// Enter still do nothing.
    #[test]
    fn space_and_f_select_changes_and_never_approve() {
        let pane = ShortcutInput {
            pane_active: true,
            ..Default::default()
        };
        let pick = |f: fn(&mut ShortcutInput)| {
            let mut i = pane;
            f(&mut i);
            decide_review_shortcut(i)
        };
        assert_eq!(
            pick(|i| i.key_space = true),
            Some(ReviewShortcut::ToggleReviewed)
        );
        assert_eq!(pick(|i| i.key_f = true), Some(ReviewShortcut::SelectFile));
        assert_eq!(
            pick(|i| i.key_shift_f = true),
            Some(ReviewShortcut::ClearFile)
        );
        assert_eq!(pick(|i| i.key_a = true), None);
        let view = five_hunk_view(2);
        let units = build_change_units(&view.files);
        let mut state = ReviewViewState {
            active_unit_id: Some("a2".into()),
            ..Default::default()
        };
        apply_shortcut_command(&mut state, &units, ReviewShortcut::SelectFile);
        assert_eq!(selection_plan(&view, &state).selected, ["a1", "a2", "a3"]);
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ToggleReviewed);
        assert_eq!(selection_plan(&view, &state).selected, ["a1", "a3"]);
        apply_shortcut_command(&mut state, &units, ReviewShortcut::ClearFile);
        assert!(selection_plan(&view, &state).selected.is_empty());
    }
}
