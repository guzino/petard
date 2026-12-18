// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S02: 30 agent tabs (the Coordinator plus 29 spawned agents the host reports) in the Agents
//! page's tab strip. The selected tab is on screen; every tab can be reached, with
//! Ctrl+PageDown and with the mouse wheel over the one-row strip (tabs that do not fit
//! scroll sideways; there is no overflow menu or scroll bar), and each one selected is on
//! screen; the strip's tabs never overlap, and it has no `+`.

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

/// The tab button named `title` is in the AccessKit tree with a box inside the window, and
/// its title is painted whole there. (Tabs scrolled out of the strip keep their AccessKit
/// node, so the box alone does not say the tab shows. A selected agent's chat also shows its
/// name, as a plain label.)
fn on_screen(h: &Harness<'_, E2eApp>, size: WindowSize, title: &str) -> bool {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    support::button_bounds(h, title).is_some_and(|r| {
        r.width() > 4.0 && screen.contains_rect(r) && support::painted_whole_in(h, title, r)
    })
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
    // What shows: tabs scrolled out of the strip keep AccessKit nodes with their full boxes
    // (for keyboard focus), so compare the painted, clipped titles, not the node boxes.
    let overlaps = support::painted_overlaps(&h, strip);
    assert!(overlaps.is_empty(), "overlapping tabs: {overlaps:#?}");
    assert!(
        support::button_bounds(&h, "New Agent").is_none(),
        "agent tabs have no backend yet, so the strip has no `+` (#982)"
    );
}

/// Moves the pointer to `at` and clicks the primary button there.
fn click_at(h: &mut Harness<'_, E2eApp>, at: egui::Pos2) {
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    h.input_mut().events.push(egui::Event::PointerMoved(at));
    h.input_mut().events.push(button(true));
    h.step();
    h.input_mut().events.push(button(false));
    h.step();
    support::settle(h, 6);
}

/// The tabs that do not fit scroll sideways: the wheel over the strip brings each one on
/// screen, all on the Coordinator tab's row, where a click selects it. There is no overflow
/// menu.
fn every_tab_is_reachable_with_the_wheel(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = with_tabs(size);
    assert!(
        support::button_bounds(&h, "More agent tabs").is_none(),
        "no overflow menu"
    );
    let first = support::button_bounds(&h, fixtures::PROJECT_NAME).expect("Coordinator tab");
    let over = first.center();
    let mut scrolled = 0;
    for i in 1..=SPAWNED {
        let want = worker(i);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
        for _ in 0..60 {
            // Whole, not cut at the strip's edge.
            if support::painted_whole_in(&h, &want, screen) {
                break;
            }
            support::wheel(&mut h, over, egui::vec2(0.0, -40.0), false);
            scrolled += 1;
        }
        let r = support::button_bounds(&h, &want)
            .filter(|r| r.width() > 4.0)
            .unwrap_or_else(|| panic!("the wheel never brings {want} on screen"));
        assert!(
            (r.center().y - first.center().y).abs() < 1.0,
            "{want} is on the strip's one row: {r:?} vs {first:?}"
        );
        click_at(&mut h, r.center());
        assert_eq!(
            h.state().active_agent_tab().as_deref(),
            Some(want.as_str()),
            "clicking {want} selects it"
        );
        assert!(
            on_screen(&h, size, &want),
            "{want} is on screen once picked"
        );
    }
    assert!(
        scrolled > 0 || size.points().x > 2000.0,
        "30 tabs scroll at {}",
        size.tag()
    );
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
fn s02_every_tab_reachable_at_1024x640() {
    every_tab_is_reachable(support::SMALL);
}

#[test]
fn s02_every_tab_reachable_at_1440x900() {
    every_tab_is_reachable(support::MEDIUM);
}

#[test]
fn s02_every_tab_reachable_at_2560x1440_2x() {
    every_tab_is_reachable(support::LARGE_HIDPI);
}

#[test]
fn s02_every_tab_reachable_with_the_wheel_at_1024x640() {
    every_tab_is_reachable_with_the_wheel(support::SMALL);
}

#[test]
fn s02_every_tab_reachable_with_the_wheel_at_1440x900() {
    every_tab_is_reachable_with_the_wheel(support::MEDIUM);
}

#[test]
fn s02_every_tab_reachable_with_the_wheel_at_2560x1440_2x() {
    every_tab_is_reachable_with_the_wheel(support::LARGE_HIDPI);
}
