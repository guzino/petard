// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S10: the Terminal panel with thirty sessions.
//! - Header: the `Terminal` title, the session tabs, the settings gear, Expand and Collapse.
//!   The tabs stay on one row (no second row, no scroll bar), scroll sideways with the
//!   mouse wheel (vertical, Shift and horizontal alike) while hovered, and a session that
//!   becomes the selected one scrolls into view.
//! - The status line under the header: exit status and command left, Find, Copy, Clear
//!   right.
//! - The gear opens the prompt policy in a movable window: it drags by its header, closes
//!   with Esc or its X, and opens again where it was moved. Save sends one signed request
//!   naming the project.
//!
//! Snapshots: the panel, the policy window.

use crate::s10_terminal_fixture as fx;
use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::{self, E2eApp};
use serde_json::json;
use std::time::Duration;

const GEAR: &str = "Terminal settings";
const POLICY_TITLE: &str = "Terminal prompt policy";

/// Each session tab's bounds, by session number, for the tabs in the tree.
fn tabs(h: &Harness<'_, E2eApp>) -> Vec<(usize, egui::Rect)> {
    (1..=fx::SESSIONS)
        .filter_map(|i| {
            let prefix = fx::title_prefix(i);
            h.query_all_by(move |n| support::name(n).starts_with(&prefix))
                .find_map(|n| n.raw_bounds())
                .map(|r| (i, support::rect(r)))
        })
        .collect()
}

/// Where the strip shows tabs: from the `Terminal` title to the gear.
fn strip(h: &Harness<'_, E2eApp>) -> egui::Rect {
    let gear = support::button_bounds(h, GEAR).expect("the settings gear");
    // The compact title: the Terminal icon, named in the AccessKit tree.
    let title = h
        .query_all_by(|n| support::name(n) == "Terminal")
        .filter_map(|n| n.raw_bounds().map(support::rect))
        .find(|r| (r.center().y - gear.center().y).abs() < 6.0)
        .expect("the Terminal title in the header");
    egui::Rect::from_min_max(
        egui::pos2(title.right(), gear.top()),
        egui::pos2(gear.left(), gear.bottom()),
    )
}

fn shown(h: &Harness<'_, E2eApp>, i: usize) -> bool {
    let s = strip(h).expand2(egui::vec2(0.5, 4.0));
    tabs(h).iter().any(|(n, r)| *n == i && s.contains_rect(*r))
}

fn open_terminal(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>, String) {
    let public = e2e_support::install_signing_key();
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route(fx::LIST, fx::list(&fx::all_sessions()));
    host.route(
        &format!("{}/{}", fx::LIST, fx::id(fx::SESSIONS)),
        fx::detail(fx::SESSIONS, false),
    );
    host.route(fx::POLICY, fx::policy(false, &["deploy"]));
    host.script_post(fx::POLICY, vec![(200, fx::policy(true, &["deploy"]))]);
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the workspace", |h| {
        h.state().in_workspace()
    });
    support::settle(&mut h, 10);
    h.get_by_label("Show Terminal (Ctrl+Alt+B)").click();
    support::step_until(
        &mut h,
        Duration::from_secs(15),
        "the terminal output",
        |h| !support::painted(h, "case_05").is_empty(),
    );
    support::settle(&mut h, 20);
    (host, h, public)
}

fn tabs_one_row_wheel_and_reveal(size: WindowSize) {
    let _serial = support::serial();
    let (host, mut h, _) = open_terminal(size);
    let all = tabs(&h);
    assert_eq!(all.len(), fx::SESSIONS, "every session has a tab");
    let row = all[0].1.center().y;
    for (i, r) in &all {
        assert!(
            (r.center().y - row).abs() < 0.5,
            "tab {i} is off the row: {r:?}"
        );
    }
    let s = strip(&h);
    assert!(
        shown(&h, fx::SESSIONS),
        "the selected (newest) tab is in view"
    );
    assert!(!shown(&h, 1), "thirty tabs do not fit the dock");
    let in_view = (1..=fx::SESSIONS).filter(|&i| shown(&h, i)).count();
    let want = if size.points().x >= 1400.0 { 3 } else { 2 };
    assert!(
        in_view >= want,
        "{in_view} session tabs in view at {}, want {want}",
        size.tag()
    );

    // No scroll bar: nothing small is painted in the band under the tabs.
    let band = egui::Rect::from_min_max(
        egui::pos2(s.left(), s.bottom()),
        egui::pos2(s.right(), s.bottom() + 8.0),
    );
    for c in &h.output().shapes {
        let b = c.shape.visual_bounding_rect().intersect(c.clip_rect);
        assert!(
            !(b.is_positive() && b.intersects(band) && b.height() < 12.0),
            "something small (a scroll bar?) under the tabs: {:?}",
            c.shape
        );
    }

    // The status line: exit status and command left, Find, Copy, Clear right.
    let status = support::painted(&h, "running")
        .into_iter()
        .map(|(_, r, _)| r)
        .find(|r| r.top() > s.bottom())
        .expect("the status");
    let mut last = status.right();
    for label in ["Find", "Copy", "Clear"] {
        let b = support::button_bounds(&h, label).unwrap_or_else(|| panic!("{label}"));
        assert!(
            (b.center().y - status.center().y).abs() < 4.0 && b.left() > last,
            "{label} sits right on the status line: {b:?} after {last}"
        );
        last = b.right();
    }
    support::snapshot(&mut h, "s10-terminal-tabs", size);

    // The wheel scrolls the strip sideways: vertical, Shift and horizontal alike.
    let x = |h: &Harness<'_, E2eApp>| {
        tabs(h)
            .iter()
            .find(|(i, _)| *i == fx::SESSIONS)
            .unwrap()
            .1
            .left()
    };
    for (delta, shift) in [
        (egui::vec2(0.0, -120.0), false),
        (egui::vec2(0.0, -120.0), true),
        (egui::vec2(-120.0, 0.0), false),
    ] {
        let before = x(&h);
        support::wheel(&mut h, s.center(), delta, shift);
        support::settle(&mut h, 10);
        assert!(
            x(&h) < before - 20.0,
            "{delta:?} shift={shift}: {before} -> {}",
            x(&h)
        );
    }
    for _ in 0..30 {
        support::wheel(&mut h, s.center(), egui::vec2(0.0, -400.0), false);
    }
    assert!(shown(&h, 1), "the wheel reaches the oldest tab");
    assert!(!shown(&h, fx::SESSIONS), "the newest is scrolled out");

    // The selected session goes away and an old one waits for input: it is selected, and
    // its tab scrolls into view. Back at the start first, so it is out of view.
    for _ in 0..30 {
        support::wheel(&mut h, s.center(), egui::vec2(0.0, 400.0), false);
    }
    assert!(!shown(&h, 2));
    let mut next: Vec<_> = (1..fx::SESSIONS).map(|i| fx::session(i, false)).collect();
    next[1] = fx::session(2, true);
    host.route(fx::LIST, fx::list(&next));
    host.route(&format!("{}/{}", fx::LIST, fx::id(2)), fx::detail(2, true));
    support::step_until(
        &mut h,
        Duration::from_secs(15),
        "the waiting tab in view",
        |h| shown(h, 2),
    );
}

fn policy_window(size: WindowSize) {
    let _serial = support::serial();
    let (host, mut h, public) = open_terminal(size);
    assert!(
        support::button_bounds(&h, "Policy").is_none(),
        "no Policy button in the tab row"
    );
    let gear = support::button_bounds(&h, GEAR).expect("the settings gear");
    h.get_by_label(GEAR).click();
    support::step_until(&mut h, Duration::from_secs(15), "the policy loads", |h| {
        !support::painted(h, POLICY_TITLE).is_empty() && !support::painted(h, "deploy").is_empty()
    });
    support::settle(&mut h, 10);
    let title = |h: &Harness<'_, E2eApp>| {
        support::painted(h, POLICY_TITLE)
            .first()
            .map(|(_, r, _)| *r)
    };
    let at = title(&h).expect("the window's title");
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    assert!(screen.contains_rect(at));
    support::snapshot(&mut h, "s10-terminal-policy", size);

    // It drags by its header.
    let from = at.center();
    let to = from + egui::vec2(-160.0, 60.0);
    let press = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    h.input_mut().events.push(egui::Event::PointerMoved(from));
    h.step();
    h.input_mut().events.push(press(from, true));
    h.step();
    for k in 1..=8 {
        let p = from + (to - from) * (k as f32 / 8.0);
        h.input_mut().events.push(egui::Event::PointerMoved(p));
        h.step();
    }
    h.input_mut().events.push(press(to, false));
    h.step();
    support::settle(&mut h, 6);
    let moved = title(&h).expect("still open");
    assert!(
        (moved.center() - to).length() < 6.0,
        "dragged to {to:?}, title at {:?}",
        moved.center()
    );

    // Esc closes it; the gear opens it again where it was moved.
    h.press_key(egui::Key::Escape);
    support::settle(&mut h, 6);
    assert!(title(&h).is_none(), "Esc closes it");
    h.get_by_label(GEAR).click();
    support::settle(&mut h, 10);
    let again = title(&h).expect("the gear opens it again");
    assert!(
        (again.center() - moved.center()).length() < 1.0,
        "it opens where it was moved: {again:?} vs {moved:?}"
    );

    // Save sends the person's policy, signed, naming the project.
    h.get_by_label("Every prompt needs you").click();
    support::settle(&mut h, 4);
    h.get_by_label("Save").click();
    support::step_until(&mut h, Duration::from_secs(15), "the save", |h| {
        !support::painted(h, "Saved for this project.").is_empty()
    });
    let posted = host.posted();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].target, fx::POLICY);
    e2e_support::verify_signed(&public, "POST", fx::POLICY, &posted[0].body, |n| {
        posted[0].header(n)
    })
    .unwrap_or_else(|e| panic!("the policy save is not signed by the app's key: {e}"));
    assert_eq!(
        posted[0].json(),
        json!({ "project_id": fixtures::PROJECT_ID, "all_prompts": true, "phrases": ["deploy"] })
    );

    // Its X closes it.
    h.get_by_label("Close").click();
    support::settle(&mut h, 6);
    assert!(title(&h).is_none(), "the X closes it");
    assert!(support::button_bounds(&h, GEAR)
        .is_some_and(|g| (g.center() - gear.center()).length() < 1.0));
}

#[test]
fn s10_terminal_tabs_at_1024x640() {
    tabs_one_row_wheel_and_reveal(support::SMALL);
}

#[test]
fn s10_terminal_tabs_at_1440x900() {
    tabs_one_row_wheel_and_reveal(support::MEDIUM);
}

#[test]
fn s10_terminal_tabs_at_2560x1440_2x() {
    tabs_one_row_wheel_and_reveal(support::LARGE_HIDPI);
}

#[test]
fn s10_terminal_policy_window_at_1024x640() {
    policy_window(support::SMALL);
}

#[test]
fn s10_terminal_policy_window_at_1440x900() {
    policy_window(support::MEDIUM);
}

#[test]
fn s10_terminal_policy_window_at_2560x1440_2x() {
    policy_window(support::LARGE_HIDPI);
}
