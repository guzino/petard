// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! One guard for every way out of a session: Close Project, menu Exit, caption X, `Alt+F4`,
//! the titlebar right-click Exit and the taskbar Close.
//!
//! The facts and options are pure (`GuardFacts`, `options`, `default_choice`); `show_dialog`
//! paints the flat confirmation sheet for an active `GuardSession`.

use crate::app_state::{GuardPhase, GuardSession};
use crate::settings::StopBehavior;
use crate::theme::Tokens;
use crate::transport::{HostRunView, RunState, StopTargetOption};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Frame, Id, Margin, Modal, RichText, Sense, Shadow,
    Stroke, Vec2,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardKind {
    CloseProject,
    Exit,
}

/// Everything that can be lost or left running when the session ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardFacts {
    pub turn_busy: bool,
    /// Short host run state for the dialog (`running`, `paused`, ...); empty when idle.
    pub turn_label: String,
    pub pending_memory_write: bool,
    pub live_targets: u32,
    pub live_target_labels: Vec<String>,
    pub queued_messages: usize,
    pub draft_chars: usize,
    pub unsaved_facts_drafts: usize,
    pub proposed_revision: Option<u32>,
    pub stop_behavior: StopBehavior,
}

impl GuardFacts {
    /// A turn, a gated write or a live target: the host needs a Stop before the session ends.
    pub fn stoppable(&self) -> bool {
        self.turn_busy || self.pending_memory_write || self.live_targets > 0
    }

    pub fn needs_dialog(&self, kind: GuardKind) -> bool {
        self.stoppable()
            || self.queued_messages > 0
            || self.draft_chars > 0
            || self.unsaved_facts_drafts > 0
            || (kind == GuardKind::CloseProject && self.proposed_revision.is_some())
    }

    fn turn_active(&self) -> bool {
        self.turn_busy || self.pending_memory_write
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardChoice {
    StopKeep,
    StopKill,
    /// Close / exit without a Stop (targets or the turn keep running in the sandbox).
    Leave,
    /// Nothing to stop; only warnings were shown.
    Proceed,
}

impl GuardChoice {
    pub fn stop_target(self) -> Option<StopTargetOption> {
        match self {
            GuardChoice::StopKeep => Some(StopTargetOption::Keep),
            GuardChoice::StopKill => Some(StopTargetOption::Kill),
            GuardChoice::Leave | GuardChoice::Proceed => None,
        }
    }
}

/// `target_action` of `POST /api/project/close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTargetAction {
    /// The host refuses with `409 live_targets_active` if targets appeared since the check.
    Ask,
    KeepFrozen,
    Kill,
}

impl CloseTargetAction {
    pub fn as_str(self) -> &'static str {
        match self {
            CloseTargetAction::Ask => "ask",
            CloseTargetAction::KeepFrozen => "keep_frozen",
            CloseTargetAction::Kill => "kill",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseRequest {
    pub target_action: CloseTargetAction,
    pub force_stop_turn: bool,
}

/// Body for `POST /api/project/close`. Only a choice the user confirmed may stop or kill;
/// with no dialog (`None`) the host is asked and refuses rather than killing anything.
pub fn close_request(choice: Option<GuardChoice>) -> CloseRequest {
    let (target_action, force_stop_turn) = match choice {
        Some(GuardChoice::StopKeep) => (CloseTargetAction::KeepFrozen, true),
        Some(GuardChoice::StopKill) => (CloseTargetAction::Kill, true),
        Some(GuardChoice::Leave) => (CloseTargetAction::KeepFrozen, false),
        Some(GuardChoice::Proceed) | None => (CloseTargetAction::Ask, false),
    };
    CloseRequest {
        target_action,
        force_stop_turn,
    }
}

/// Options offered for `kind`, in display order.
pub fn options(kind: GuardKind, f: &GuardFacts) -> Vec<GuardChoice> {
    if !f.stoppable() {
        return vec![GuardChoice::Proceed];
    }
    let mut out = Vec::new();
    if f.turn_active() {
        out.push(GuardChoice::StopKeep);
        if f.live_targets > 0 {
            out.push(GuardChoice::StopKill);
        }
        if kind == GuardKind::Exit {
            out.push(GuardChoice::Leave);
        }
    } else {
        out.push(GuardChoice::StopKill);
        out.push(GuardChoice::Leave);
    }
    out
}

/// Preselected option: a Stop that follows Settings > Run > Stop behavior (`Ask` kills).
pub fn default_choice(kind: GuardKind, f: &GuardFacts) -> GuardChoice {
    let opts = options(kind, f);
    let wanted = if f.live_targets > 0 {
        match f.stop_behavior {
            StopBehavior::KeepFrozen if f.turn_active() => GuardChoice::StopKeep,
            StopBehavior::KeepFrozen => GuardChoice::Leave,
            StopBehavior::Ask | StopBehavior::Kill => GuardChoice::StopKill,
        }
    } else {
        GuardChoice::StopKeep
    };
    if opts.contains(&wanted) {
        wanted
    } else {
        opts[0]
    }
}

pub fn choice_label(kind: GuardKind, f: &GuardFacts, choice: GuardChoice) -> String {
    let exit = kind == GuardKind::Exit;
    let base = match choice {
        GuardChoice::StopKeep if f.live_targets > 0 => "Stop the turn and keep targets frozen",
        GuardChoice::StopKeep => "Stop the turn",
        GuardChoice::StopKill if f.turn_active() => "Stop the turn and kill targets",
        GuardChoice::StopKill => "Kill targets",
        GuardChoice::Leave if exit => return "Exit and leave running in the sandbox".into(),
        GuardChoice::Leave => return "Close and leave targets running".into(),
        GuardChoice::Proceed if exit => return "Exit".into(),
        GuardChoice::Proceed => return "Close project".into(),
    };
    if exit {
        format!("{base}, then exit")
    } else {
        base.to_string()
    }
}

pub fn title(kind: GuardKind, project_name: Option<&str>) -> String {
    match (kind, project_name) {
        (GuardKind::Exit, _) => "Exit Petard?".into(),
        (GuardKind::CloseProject, Some(name)) if !name.is_empty() => {
            format!("Close project \"{name}\"?")
        }
        (GuardKind::CloseProject, _) => "Close project?".into(),
    }
}

/// Warning lines, most severe first. `Exit` always ends with the sandbox-keeps-running note.
pub fn lines(kind: GuardKind, f: &GuardFacts) -> Vec<String> {
    let mut out = Vec::new();
    if f.turn_busy {
        if f.turn_label.is_empty() {
            out.push("The agent is running a turn.".to_string());
        } else {
            out.push(format!("The agent is running a turn ({}).", f.turn_label));
        }
    }
    if f.pending_memory_write {
        out.push("A memory write is waiting at the mutation gate.".into());
    }
    if f.live_targets > 0 {
        let noun = if f.live_targets == 1 {
            "live target"
        } else {
            "live targets"
        };
        if f.live_target_labels.is_empty() {
            out.push(format!("{} {noun}.", f.live_targets));
        } else {
            out.push(format!(
                "{} {noun}: {}.",
                f.live_targets,
                f.live_target_labels.join(", ")
            ));
        }
    }
    if f.queued_messages > 0 {
        let noun = if f.queued_messages == 1 {
            "queued message"
        } else {
            "queued messages"
        };
        out.push(format!("{} {noun} will be discarded.", f.queued_messages));
    }
    if f.draft_chars > 0 {
        out.push("Your unsent message will be discarded.".into());
    }
    if f.unsaved_facts_drafts > 0 {
        let noun = if f.unsaved_facts_drafts == 1 {
            "unsaved Facts edit"
        } else {
            "unsaved Facts edits"
        };
        out.push(format!(
            "{} {noun} will be discarded.",
            f.unsaved_facts_drafts
        ));
    }
    if let Some(rev) = f.proposed_revision {
        out.push(format!("Revision #{rev} is waiting for Approve or Reject."));
    }
    if kind == GuardKind::Exit {
        out.push("The sandbox keeps running after Petard exits.".into());
    }
    out
}

/// Collects the host-side guard facts from the shared snapshots. The caller fills
/// `queued_messages`, `draft_chars` (open workspace only) and `stop_behavior`.
pub fn collect_facts(
    run_view: &HostRunView,
    chat_turn_busy: bool,
    host_live_targets: usize,
    live_target_labels: Vec<String>,
    proposed_revision: Option<u32>,
) -> GuardFacts {
    let run = match run_view {
        HostRunView::Live(r) => Some(r.as_ref()),
        _ => None,
    };
    let run_busy = run.is_some_and(|r| r.has_active_turn() || r.state == RunState::Stopping);
    let turn_label = match run.map(|r| r.state) {
        Some(RunState::Running) => "running",
        Some(RunState::Pausing) => "pausing",
        Some(RunState::Paused) => "paused",
        Some(RunState::Stopping) => "stopping",
        _ if chat_turn_busy => "running",
        _ => "",
    };
    let pending_memory_write = run.is_some_and(|r| {
        r.state == RunState::Paused
            && r.pause
                .as_ref()
                .is_some_and(|p| p.reason == crate::transport::PauseReason::MutationGate)
    });
    let live_targets = run
        .map(|r| r.live_targets)
        .unwrap_or(0)
        .max(host_live_targets as u32)
        .max(live_target_labels.len() as u32);
    let turn_busy = run_busy || chat_turn_busy;
    GuardFacts {
        turn_busy,
        turn_label: if turn_busy {
            turn_label.to_string()
        } else {
            String::new()
        },
        pending_memory_write,
        live_targets,
        live_target_labels,
        proposed_revision,
        ..GuardFacts::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAction {
    Choose(GuardChoice),
    Confirm,
    Cancel,
    ForceProceed,
}

const DIALOG_W: f32 = 480.0;

/// Paints the guard sheet (Settings-modal styling). Initial focus is on `Cancel` so Enter never
/// destroys work by accident.
pub fn show_dialog(
    ctx: &egui::Context,
    t: &Tokens,
    session: &GuardSession,
    project_name: Option<&str>,
) -> Option<DialogAction> {
    let mut action = None;
    let width = (ctx.screen_rect().width() - 48.0).clamp(280.0, DIALOG_W);
    let kind = session.kind;
    let f = &session.facts;
    let frame = Frame::NONE
        .fill(t.bg_panel)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(10))
        .shadow(Shadow::NONE)
        .inner_margin(Margin::ZERO);
    let busy = matches!(session.phase, GuardPhase::Stopping { .. });
    let resp = Modal::new(Id::new("close_guard_modal"))
        .backdrop_color(Color32::from_black_alpha(140))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let (hdr, _) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::hover());
            let heading = title(kind, project_name);
            for dx in [0.0, 0.4] {
                ui.painter().text(
                    egui::pos2(hdr.left() + 18.0 + dx, hdr.center().y),
                    egui::Align2::LEFT_CENTER,
                    &heading,
                    egui::FontId::proportional(15.0),
                    t.ink,
                );
            }
            ui.painter().line_segment(
                [
                    egui::pos2(hdr.left(), hdr.bottom() - 0.5),
                    egui::pos2(hdr.right(), hdr.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, t.border),
            );

            Frame::NONE
                .inner_margin(Margin::symmetric(18, 14))
                .show(ui, |ui| {
                    ui.set_width(width - 36.0);
                    for line in lines(kind, f) {
                        let sandbox_note = line.starts_with("The sandbox keeps running");
                        let color = if sandbox_note { t.amber } else { t.ink };
                        ui.label(RichText::new(line).size(13.0).color(color));
                    }
                    let opts = options(kind, f);
                    if opts.len() > 1 {
                        ui.add_space(8.0);
                        let verb = if kind == GuardKind::Exit {
                            "When exiting:"
                        } else {
                            "When closing:"
                        };
                        ui.label(RichText::new(verb).size(12.0).color(t.muted));
                        for opt in opts {
                            let label = choice_label(kind, f, opt);
                            let r = ui.add_enabled(
                                !busy,
                                egui::RadioButton::new(session.choice == opt, label),
                            );
                            if r.clicked() {
                                action = Some(DialogAction::Choose(opt));
                            }
                        }
                    }
                    match &session.phase {
                        GuardPhase::Failed(err) => {
                            ui.add_space(6.0);
                            ui.label(RichText::new(err).size(12.0).color(t.danger));
                        }
                        GuardPhase::Stopping { .. } => {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("Stopping the turn in the sandbox...")
                                    .size(12.0)
                                    .color(t.muted),
                            );
                        }
                        GuardPhase::Asking => {}
                    }
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let primary = match (&session.phase, kind) {
                            (GuardPhase::Stopping { .. }, _) => "Stopping...".to_string(),
                            (_, GuardKind::Exit) => "Exit".to_string(),
                            (_, GuardKind::CloseProject) => "Close project".to_string(),
                        };
                        let p = ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(RichText::new(primary).color(t.ink))
                                    .fill(t.purple_deep)
                                    .min_size(Vec2::new(112.0, 28.0)),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if p.clicked() {
                            action = Some(DialogAction::Confirm);
                        }
                        let cancel = ui.add(
                            egui::Button::new(RichText::new("Cancel").color(t.ink))
                                .min_size(Vec2::new(88.0, 28.0)),
                        );
                        if session.focus_cancel {
                            cancel.request_focus();
                        }
                        if cancel.clicked() {
                            action = Some(DialogAction::Cancel);
                        }
                        if matches!(session.phase, GuardPhase::Failed(_)) {
                            let anyway = if kind == GuardKind::Exit {
                                "Exit anyway"
                            } else {
                                "Close anyway"
                            };
                            if ui
                                .add(egui::Button::new(RichText::new(anyway).color(t.danger)))
                                .clicked()
                            {
                                action = Some(DialogAction::ForceProceed);
                            }
                        }
                    });
                });
        });
    if action.is_none() && resp.should_close() {
        action = Some(DialogAction::Cancel);
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{PauseBoundary, PauseInfo, PauseReason, RunSnapshot};

    fn facts() -> GuardFacts {
        GuardFacts::default()
    }

    #[test]
    fn idle_session_needs_no_dialog_for_close_or_exit() {
        let f = facts();
        assert!(!f.needs_dialog(GuardKind::CloseProject));
        assert!(!f.needs_dialog(GuardKind::Exit));
        assert_eq!(options(GuardKind::Exit, &f), vec![GuardChoice::Proceed]);
    }

    #[test]
    fn proposed_revision_guards_close_but_not_exit() {
        let f = GuardFacts {
            proposed_revision: Some(3),
            ..facts()
        };
        assert!(f.needs_dialog(GuardKind::CloseProject));
        assert!(!f.needs_dialog(GuardKind::Exit));
    }

    #[test]
    fn draft_and_queue_alone_show_a_warning_dialog_without_stop_options() {
        let f = GuardFacts {
            draft_chars: 5,
            queued_messages: 2,
            ..facts()
        };
        assert!(f.needs_dialog(GuardKind::Exit));
        assert_eq!(options(GuardKind::Exit, &f), vec![GuardChoice::Proceed]);
        let l = lines(GuardKind::Exit, &f);
        assert!(l
            .iter()
            .any(|s| s == "2 queued messages will be discarded."));
        assert!(l
            .iter()
            .any(|s| s == "Your unsent message will be discarded."));
    }

    #[test]
    fn busy_turn_with_targets_offers_keep_kill_and_exit_adds_leave() {
        let f = GuardFacts {
            turn_busy: true,
            turn_label: "paused".into(),
            live_targets: 1,
            live_target_labels: vec!["pid 4127 hello".into()],
            ..facts()
        };
        assert_eq!(
            options(GuardKind::CloseProject, &f),
            vec![GuardChoice::StopKeep, GuardChoice::StopKill]
        );
        assert_eq!(
            options(GuardKind::Exit, &f),
            vec![
                GuardChoice::StopKeep,
                GuardChoice::StopKill,
                GuardChoice::Leave
            ]
        );
        let l = lines(GuardKind::CloseProject, &f);
        assert_eq!(l[0], "The agent is running a turn (paused).");
        assert_eq!(l[1], "1 live target: pid 4127 hello.");
    }

    #[test]
    fn targets_without_turn_offer_kill_or_leave() {
        let f = GuardFacts {
            live_targets: 2,
            ..facts()
        };
        assert_eq!(
            options(GuardKind::CloseProject, &f),
            vec![GuardChoice::StopKill, GuardChoice::Leave]
        );
        assert_eq!(
            choice_label(GuardKind::Exit, &f, GuardChoice::StopKill),
            "Kill targets, then exit"
        );
    }

    #[test]
    fn close_request_only_stops_or_kills_on_a_confirmed_choice() {
        let req = |c| {
            let r = close_request(c);
            (r.target_action.as_str(), r.force_stop_turn)
        };
        assert_eq!(req(None), ("ask", false));
        assert_eq!(req(Some(GuardChoice::Proceed)), ("ask", false));
        assert_eq!(req(Some(GuardChoice::Leave)), ("keep_frozen", false));
        assert_eq!(req(Some(GuardChoice::StopKeep)), ("keep_frozen", true));
        assert_eq!(req(Some(GuardChoice::StopKill)), ("kill", true));
    }

    #[test]
    fn default_choice_follows_stop_behavior_and_ask_kills() {
        let mut f = GuardFacts {
            turn_busy: true,
            live_targets: 1,
            ..facts()
        };
        for (behavior, want) in [
            (StopBehavior::Ask, GuardChoice::StopKill),
            (StopBehavior::Kill, GuardChoice::StopKill),
            (StopBehavior::KeepFrozen, GuardChoice::StopKeep),
        ] {
            f.stop_behavior = behavior;
            assert_eq!(
                default_choice(GuardKind::CloseProject, &f),
                want,
                "{behavior:?}"
            );
        }
        f.live_targets = 0;
        assert_eq!(default_choice(GuardKind::Exit, &f), GuardChoice::StopKeep);
        assert_eq!(
            choice_label(GuardKind::Exit, &f, GuardChoice::StopKeep),
            "Stop the turn, then exit"
        );
    }

    #[test]
    fn exit_always_warns_that_the_sandbox_keeps_running() {
        let f = GuardFacts {
            turn_busy: true,
            ..facts()
        };
        let l = lines(GuardKind::Exit, &f);
        assert_eq!(
            l.last().map(String::as_str),
            Some("The sandbox keeps running after Petard exits.")
        );
        assert!(!lines(GuardKind::CloseProject, &f)
            .iter()
            .any(|s| s.contains("keeps running")));
        assert_eq!(
            choice_label(GuardKind::Exit, &f, GuardChoice::Leave),
            "Exit and leave running in the sandbox"
        );
    }

    #[test]
    fn titles_and_all_copy_are_ascii_and_say_petard() {
        assert_eq!(title(GuardKind::Exit, None), "Exit Petard?");
        assert_eq!(
            title(GuardKind::CloseProject, Some("bugsum-demo")),
            "Close project \"bugsum-demo\"?"
        );
        let f = GuardFacts {
            turn_busy: true,
            pending_memory_write: true,
            live_targets: 2,
            queued_messages: 1,
            draft_chars: 3,
            proposed_revision: Some(4),
            ..facts()
        };
        for kind in [GuardKind::Exit, GuardKind::CloseProject] {
            for line in lines(kind, &f) {
                assert!(line.is_ascii(), "{line}");
            }
            for opt in options(kind, &f) {
                assert!(choice_label(kind, &f, opt).is_ascii());
            }
        }
    }

    fn live(state: RunState, live_targets: u32, gate: bool) -> HostRunView {
        HostRunView::Live(Box::new(RunSnapshot {
            state,
            live_targets,
            pause: gate.then(|| PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: None,
                intrusive: true,
                summary: String::new(),
                args_detail: None,
                memory_preview: None,
            }),
            ..serde_json::from_value(serde_json::json!({})).unwrap()
        }))
    }

    #[test]
    fn collect_facts_reads_run_state_gate_and_targets() {
        let f = collect_facts(&live(RunState::Paused, 1, true), false, 0, vec![], None);
        assert!(f.turn_busy && f.pending_memory_write);
        assert_eq!(f.turn_label, "paused");
        assert_eq!(f.live_targets, 1);

        let idle = collect_facts(&live(RunState::Idle, 0, false), false, 2, vec![], Some(7));
        assert!(!idle.turn_busy && !idle.pending_memory_write);
        assert_eq!(idle.live_targets, 2, "host status live_targets also counts");
        assert_eq!(idle.proposed_revision, Some(7));
        assert!(idle.turn_label.is_empty());

        let offline = collect_facts(&HostRunView::default(), true, 0, vec![], None);
        assert!(
            offline.turn_busy,
            "chat busy counts when run control is unavailable"
        );
    }
}
