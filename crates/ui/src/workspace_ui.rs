// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Per-project UI state. One `WorkspaceUi` exists exactly while a project is open; closing or
//! switching projects drops it, so no IR selection, Memory target, chat draft, queued message,
//! transport popover or Console flash survives into the next project.
//!
//! App-global state (settings, pollers, shared feeds, sidebar preference, Review pane layout)
//! stays on `PetardApp`.

use crate::app_state::{Banner, ProjectRef};
use crate::console::{ConsoleFlash, ConsoleViewState};
use crate::facts::{self, FactsViewState};
use crate::ir_graph::IrViewState;
use crate::memory::{self, MemoryViewState};
use crate::settings::UiSettings;
use crate::theme::Tokens;
use crate::transport::BottomBarState;
use crate::{chat, NavId};
use eframe::egui::{self, Frame, RichText, Stroke};

pub struct WorkspaceUi {
    pub project: ProjectRef,
    pub nav: NavId,
    /// Where the last page change this frame came from, for the page-change log (#305).
    pub nav_cause: Option<&'static std::panic::Location<'static>>,
    /// Back / forward over pages (`crate::nav_history`).
    pub nav_history: crate::nav_history::NavHistory<NavId>,
    pub ir_view: IrViewState,
    pub memory_view: MemoryViewState,
    pub memory_live: memory::live::LiveFeed,
    pub facts_view: FactsViewState,
    pub facts_live: facts::live::FactsLiveFeed,
    pub transport_ui: BottomBarState,
    pub chat_view: chat::ChatViewState,
    pub chat_draft: String,
    pub focus_chat_composer: bool,
    pub console_flash: Option<ConsoleFlash>,
    /// Console filter, clear point and row menu (per project).
    pub console_view: ConsoleViewState,
}

impl WorkspaceUi {
    pub fn new(
        project: ProjectRef,
        nav: NavId,
        memory_live: memory::live::LiveFeed,
        prefs: &UiSettings,
    ) -> Self {
        let facts_live = facts::live::FactsLiveFeed::new(
            std::sync::Arc::new(facts::api::UreqFactsApi),
            facts::live::Spawner::Thread,
            None,
            project.id.clone(),
        );
        let mut ws = Self {
            project,
            nav,
            nav_cause: None,
            nav_history: Default::default(),
            ir_view: IrViewState::default(),
            memory_view: MemoryViewState::default(),
            memory_live,
            facts_view: FactsViewState::default(),
            facts_live,
            transport_ui: BottomBarState::default(),
            chat_view: chat::ChatViewState::default(),
            chat_draft: String::new(),
            focus_chat_composer: false,
            console_flash: None,
            console_view: ConsoleViewState::default(),
        };
        ws.apply_prefs(prefs);
        ws
    }

    /// Switches the page and records the call site, so the page-change log names what fired
    /// a switch (#305).
    #[track_caller]
    pub fn go_to(&mut self, page: NavId) {
        if page != self.nav {
            self.nav_cause = Some(std::panic::Location::caller());
        }
        self.nav = page;
    }

    /// The page-change log line for this frame, or `None` when the page stayed. Clears the
    /// recorded cause.
    pub fn take_page_change(&mut self, was: NavId) -> Option<String> {
        let cause = self.nav_cause.take();
        (was != self.nav).then(|| match cause {
            Some(at) => format!(
                "page {was:?} -> {:?} (from {}:{})",
                self.nav,
                at.file(),
                at.line()
            ),
            None => format!("page {was:?} -> {:?} (no recorded cause)", self.nav),
        })
    }

    pub fn production(
        ctx: &egui::Context,
        project: ProjectRef,
        nav: NavId,
        prefs: &UiSettings,
    ) -> Self {
        let project_id = project.id.clone();
        let mut ws = Self::new(
            project,
            nav,
            memory::live::LiveFeed::production(ctx.clone()),
            prefs,
        );
        ws.facts_live = facts::live::FactsLiveFeed::production(ctx.clone(), project_id);
        ws
    }

    pub fn apply_prefs(&mut self, prefs: &UiSettings) {
        self.ir_view
            .apply_prefs(prefs.display.show_derived_edges, prefs.display.auto_fit);
        self.transport_ui.stop_behavior = prefs.run.stop_behavior;
    }

    /// Queued follow-ups and the unsent draft, for the close guard.
    pub fn unsent_work(&self) -> (usize, usize) {
        (
            self.chat_view.queue.len(),
            self.chat_draft.trim().chars().count(),
        )
    }

    /// Number of dirty unsaved drafts in the Facts inline editor, for the close guard.
    pub fn unsaved_facts_drafts(&self) -> usize {
        self.facts_view.dirty_draft_count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftAction {
    Follow,
    BackToStart,
}

pub const DRIFT_BANNER_H: f32 = 32.0;

pub fn drift_message(banner: &Banner) -> Option<String> {
    match banner {
        Banner::ProjectVanished(_) => Some("The sandbox no longer has this project open.".into()),
        Banner::ProjectSwitched(p) => {
            Some(format!("The sandbox switched to {}.", p.display_name()))
        }
        Banner::HostHasProject(_) => None,
    }
}

/// Non-modal 32 pt notice under the titlebar when the host project drifts away from the open
/// workspace. Never switches screens on its own.
pub fn show_drift_banner(ctx: &egui::Context, t: &Tokens, banner: &Banner) -> Option<DriftAction> {
    let msg = drift_message(banner)?;
    let follow = matches!(banner, Banner::ProjectSwitched(_));
    let mut action = None;
    let _resp = egui::TopBottomPanel::top("workspace_drift_banner")
        .exact_height(DRIFT_BANNER_H + crate::shell::SHELL_GUTTER_Y)
        .show_separator_line(false)
        .frame(
            Frame::NONE
                .fill(egui::Color32::TRANSPARENT)
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 10,
                    top: 0,
                    bottom: crate::shell::SHELL_GUTTER_Y as i8,
                }),
        )
        .show(ctx, |ui| {
            Frame::NONE
                .fill(t.bg_island)
                .corner_radius(egui::CornerRadius::same(crate::shell::ISLAND_RADIUS))
                .stroke(Stroke::new(1.0_f32, t.amber.gamma_multiply(0.40)))
                .inner_margin(egui::Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    ui.set_min_height(DRIFT_BANNER_H - 2.0);
                    ui.horizontal_centered(|ui| {
                        ui.label(RichText::new(msg).size(12.0).color(t.amber));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if crate::shell::themed_ghost_button(ui, t, "Back to start", true)
                                .clicked()
                            {
                                action = Some(DriftAction::BackToStart);
                            }
                            if follow
                                && crate::shell::themed_secondary_button(ui, t, "Follow", true)
                                    .clicked()
                            {
                                action = Some(DriftAction::Follow);
                            }
                        });
                    });
                });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct NullApi;

    impl memory::api::MemoryApi for NullApi {
        fn get(&self, _path: &str) -> Result<(u16, String), String> {
            Err("offline".into())
        }
        fn post(&self, _path: &str, _body: &Value) -> Result<(u16, String), String> {
            Err("offline".into())
        }
        fn delete(&self, _path: &str) -> Result<(u16, String), String> {
            Err("offline".into())
        }
    }

    fn proj(id: &str) -> ProjectRef {
        ProjectRef {
            id: id.into(),
            name: String::new(),
        }
    }

    fn workspace() -> WorkspaceUi {
        let api = std::sync::Arc::new(NullApi);
        WorkspaceUi::new(
            proj("p1"),
            NavId::Agents,
            memory::live::LiveFeed::new(api, memory::live::Spawner::Inline, None),
            &UiSettings::default(),
        )
    }

    #[test]
    fn fresh_workspace_has_no_per_project_leftovers() {
        let ws = workspace();
        assert_eq!(ws.nav, NavId::Agents);
        assert_eq!(ws.unsent_work(), (0, 0));
        assert!(ws.console_flash.is_none());
        assert!(!ws.focus_chat_composer);
        assert!(ws.memory_view.chosen_target.is_none());
    }

    #[test]
    fn a_page_change_logs_the_line_that_made_it() {
        let mut ws = workspace();
        let from = ws.nav;
        ws.go_to(NavId::IrGraph);
        let at = line!() + 1;
        ws.go_to(NavId::Console);
        let line = ws.take_page_change(from).unwrap();
        assert!(line.contains("-> Console (from "), "{line}");
        assert!(
            line.ends_with(&format!(":{at})")),
            "the caller's line: {line}"
        );
        assert_eq!(ws.take_page_change(NavId::Console), None, "the page stayed");
        ws.nav = NavId::Facts;
        let line = ws.take_page_change(NavId::Console).unwrap();
        assert!(line.ends_with("(no recorded cause)"), "{line}");
    }

    #[test]
    fn rebuilding_the_workspace_drops_draft_queue_and_selection() {
        let mut ws = workspace();
        ws.chat_draft = "half-typed question".into();
        ws.chat_view.queue.push("queued follow-up");
        ws.memory_view.chosen_target = Some("pid:4127".into());
        ws.console_flash = Some(ConsoleFlash::new("op-1".into(), "read_memory".into()));
        ws.nav = NavId::Memory;
        assert_eq!(ws.unsent_work(), (1, 19));
        ws = workspace();
        assert_eq!(ws.unsent_work(), (0, 0));
        assert!(ws.memory_view.chosen_target.is_none());
        assert!(ws.console_flash.is_none());
        assert_eq!(ws.nav, NavId::Agents);
    }

    #[test]
    fn drift_copy_is_ascii_and_entry_banner_is_not_a_drift() {
        assert_eq!(
            drift_message(&Banner::ProjectSwitched(ProjectRef {
                id: "p2".into(),
                name: "fw".into()
            }))
            .as_deref(),
            Some("The sandbox switched to fw.")
        );
        assert!(drift_message(&Banner::ProjectVanished(proj("p1")))
            .unwrap()
            .is_ascii());
        assert!(drift_message(&Banner::HostHasProject(proj("p1"))).is_none());
    }
}
