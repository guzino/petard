// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S02: 30 agent tabs (the Coordinator plus 29 spawned agents the host reports) in the Agents
//! page's tab strip. The selected tab is on screen; every tab can be reached, here with
//! Ctrl+PageDown, and each one it selects is on screen; the strip's tabs never overlap.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

const SPAWNED: usize = 29;

fn worker(i: usize) -> String {
    format!("worker-{i:02}")
}

fn with_tabs(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>) {
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(SPAWNED));
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the agent tabs", |h| {
        h.state().in_workspace() && support::button_bounds(h, &worker(1)).is_some()
    });
    support::settle(&mut h, 20);
    (host, h)
}

/// The tab button named `title` is in the AccessKit tree with a box inside the window. (A
/// selected agent's chat also shows its name, as a plain label.)
fn on_screen(h: &Harness<'_, E2eApp>, size: WindowSize, title: &str) -> bool {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    support::button_bounds(h, title).is_some_and(|r| r.width() > 4.0 && screen.contains_rect(r))
}

fn the_selected_tab_shows(size: WindowSize) {
    let _serial = support::serial();
    let (host, h) = with_tabs(size);
    assert!(
        host.requests().iter().any(|r| r == "GET /api/host/status"),
        "the app polls the fake host"
    );
    assert_eq!(h.state().active_agent_tab().as_deref(), Some("primary"));
    assert!(
        on_screen(&h, size, fixtures::PROJECT_NAME),
        "the selected Coordinator tab is on screen; tree: {:?}",
        support::labels(&h)
    );
    // The strip: from the Coordinator tab's row, across the chat column.
    let first = support::button_bounds(&h, fixtures::PROJECT_NAME).expect("Coordinator tab");
    let strip = egui::Rect::from_min_max(
        egui::pos2(0.0, first.top() - 6.0),
        egui::pos2(size.points().x, first.bottom() + 6.0),
    );
    let overlaps = support::overlaps(&h, strip);
    assert!(overlaps.is_empty(), "overlapping tabs: {overlaps:#?}");
}

fn every_tab_is_reachable(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = with_tabs(size);
    let mut hidden = Vec::new();
    for i in 1..=SPAWNED {
        h.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::PageDown);
        support::settle(&mut h, 10);
        let want = worker(i);
        assert_eq!(
            h.state().active_agent_tab().as_deref(),
            Some(want.as_str()),
            "Ctrl+PageDown selects the next tab"
        );
        if !on_screen(&h, size, &want) {
            hidden.push(want);
        }
    }
    assert!(
        hidden.is_empty(),
        "{} of {SPAWNED} selected tabs were not on screen: {hidden:?}",
        hidden.len()
    );
}

#[test]
fn s02_selected_tab_shows_at_1024x640() {
    the_selected_tab_shows(support::SMALL);
}

#[test]
fn s02_selected_tab_shows_at_1440x900() {
    the_selected_tab_shows(support::MEDIUM);
}

#[test]
fn s02_selected_tab_shows_at_2560x1440_2x() {
    the_selected_tab_shows(support::LARGE_HIDPI);
}

#[test]
#[ignore = "bug: the agent tab strip drops tabs that do not fit (no scroll, no overflow menu, and the + goes too); Ctrl+PageDown selects them off screen"]
fn s02_every_tab_reachable_at_1024x640() {
    every_tab_is_reachable(support::SMALL);
}

#[test]
#[ignore = "bug: the agent tab strip drops tabs that do not fit (no scroll, no overflow menu, and the + goes too); Ctrl+PageDown selects them off screen"]
fn s02_every_tab_reachable_at_1440x900() {
    every_tab_is_reachable(support::MEDIUM);
}

#[test]
#[ignore = "bug: the agent tab strip drops tabs that do not fit (no scroll, no overflow menu, and the + goes too); Ctrl+PageDown selects them off screen"]
fn s02_every_tab_reachable_at_2560x1440_2x() {
    every_tab_is_reachable(support::LARGE_HIDPI);
}
