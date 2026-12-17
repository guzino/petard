// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The seam the e2e target (`crates/ui/tests/e2e`, #980) drives the real app through.
//!
//! [`E2eApp`] is `PetardApp` built the way `main` builds it, except that nothing machine-local
//! is read or written: settings stay in memory, recents are not loaded or saved, and model
//! keys never touch the OS secret store. The surface URL goes into those in-memory settings,
//! the same place Settings > Connection writes it, so the app talks to the scenario's
//! in-process fake host and never to a real one. The read-only accessors report app state that
//! AccessKit does not carry; scenarios act only through input, never through these.
//!
//! Not part of the app's API: hidden from docs and used only by the test target.

use crate::app_state::LaunchIntent;
use crate::endpoints::{self, Endpoints};
use crate::settings::SettingsStore;
use crate::{readiness, Boot, PetardApp};
use eframe::egui;

/// The app under test.
pub struct E2eApp {
    app: PetardApp,
}

impl E2eApp {
    /// The app talking to `surface` (`http://127.0.0.1:<port>`), with no direct-host fallback.
    ///
    /// # Panics
    /// If `surface` is not a valid surface URL: the app would fall back to the default
    /// `127.0.0.1:7410`, which may be a real, running stack.
    pub fn new(cc: &eframe::CreationContext<'_>, surface: &str) -> Self {
        let wanted = Endpoints::new(surface, None);
        assert_eq!(
            wanted.surface_base(),
            surface.trim_end_matches('/'),
            "e2e surface must be a valid URL"
        );
        let (mut settings, notice) = SettingsStore::open(None);
        settings.update(|s| {
            s.connection.surface_url = surface.to_string();
            s.connection.direct_host_fallback = false;
        });
        // The pollers start inside `PetardApp::new`, before it applies the settings: point
        // them at the fake host first so not even their first request goes elsewhere.
        endpoints::configure(wanted);
        let boot = Boot {
            recents_path: None,
            key_store: None,
        };
        Self {
            app: PetardApp::with_boot(cc, settings, notice, LaunchIntent::default(), boot),
        }
    }

    /// The Entry (start) screen is showing.
    pub fn on_entry_screen(&self) -> bool {
        matches!(self.app.state.screen, crate::app_state::Screen::Entry)
    }

    /// A project workspace is showing.
    pub fn in_workspace(&self) -> bool {
        self.app.state.is_workspace()
    }

    /// The sandbox status line, as the titlebar and Entry show it.
    pub fn readiness(&self) -> String {
        readiness::classify(&self.app.snapshot(), &self.app.ir_snapshot()).full
    }

    /// Ids of the `+ Agent` tabs, in order.
    pub fn extra_agent_tabs(&self) -> Vec<String> {
        self.app
            .workspace
            .as_ref()
            .map(|ws| {
                ws.chat_view
                    .extra_tabs
                    .iter()
                    .map(|t| t.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The selected agent tab's id (`primary` or an extra tab).
    pub fn active_agent_tab(&self) -> Option<String> {
        self.app
            .workspace
            .as_ref()
            .map(|ws| ws.chat_view.active_tab_id.clone())
    }

    /// The review projection the feed holds: (revision, changed lines in it).
    pub fn review_loaded(&self) -> Option<(u32, usize)> {
        let feed = self.app.review_feed.lock().ok()?;
        let p = feed.projection.as_ref()?;
        let lines = p
            .files
            .iter()
            .flat_map(|f| f.hunks.iter())
            .map(|h| h.lines.len())
            .sum();
        Some((p.revision, lines))
    }

    /// The Review side dock is open (not collapsed to its rail).
    pub fn review_open(&self) -> bool {
        self.app.review_view.dock.is_open()
    }

    /// The diff shows old and new side by side (else unified).
    pub fn review_split(&self) -> bool {
        self.app.review_view.resolved_split
    }

    /// The part of the diff in view, as fractions of its height: `(top, bottom)`.
    pub fn review_viewport(&self) -> (f32, f32) {
        self.app.review_view.cache.last_viewport_frac
    }

    /// How far the split diff's code columns are scrolled sideways, in points.
    pub fn review_h_scroll(&self) -> f32 {
        self.app.review_view.cache.split_h_scroll
    }

    /// The IR canvas: its rect, each card's on-screen rect by id (cards off the canvas
    /// included), and the focus card's id. `None` until the canvas has drawn a graph.
    #[allow(clippy::type_complexity)]
    pub fn ir_canvas(&self) -> Option<(egui::Rect, Vec<(String, egui::Rect)>, Option<String>)> {
        let ws = self.app.workspace.as_ref()?;
        crate::ir_graph::canvas_snapshot(&ws.ir_view)
    }
}

impl eframe::App for E2eApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.app.update(ctx, frame);
    }
}
