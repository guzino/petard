// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S09: context menus are as wide as their widest row, not as wide as the panel or window
//! they open over. The agent tab's region menu (four short rows) opens at the kit's
//! minimum width; the titlebar's context menu (egui's menu, with shortcut hints) fits its
//! rows too. Both stay inside the window.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

/// The kit's narrowest menu (`widgets::MENU_MIN_W`), in points.
const MENU_MIN_W: f32 = 160.0;

/// Widest a menu of these short rows may be: the minimum plus room for a menu frame's
/// margins. Before the fix the rows filled the window (region menus) or egui's 400 point
/// default menu width (context menus).
const SHORT_MENU_MAX_W: f32 = 220.0;

fn workspace(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>) {
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(2));
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the agent tabs", |h| {
        h.state().in_workspace() && support::button_bounds(h, fixtures::PROJECT_NAME).is_some()
    });
    support::settle(&mut h, 20);
    (host, h)
}

/// The bounds of each of `rows` (menu buttons), which must all be in the tree.
fn row_bounds(h: &Harness<'_, E2eApp>, rows: &[&str]) -> Vec<egui::Rect> {
    rows.iter()
        .map(|r| {
            support::button_bounds(h, r)
                .unwrap_or_else(|| panic!("menu row {r:?}; tree: {:?}", support::labels(h)))
        })
        .collect()
}

/// Every row is as wide as the others (one menu column), between the kit minimum and
/// `max_w`, and inside the window.
fn assert_fits(size: WindowSize, what: &str, rows: &[egui::Rect], max_w: f32) {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    let w = rows[0].width();
    for r in rows {
        assert!(
            (r.width() - w).abs() < 1.0,
            "{what}: rows differ in width: {rows:?}"
        );
        assert!(screen.contains_rect(*r), "{what}: row {r:?} is off screen");
    }
    assert!(
        w >= MENU_MIN_W - 1.0 && w <= max_w,
        "{what}: rows are {w} points wide, want {MENU_MIN_W}..={max_w}: {rows:?}"
    );
}

fn tab_menu_fits_its_rows(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = workspace(size);
    let tab = support::button_bounds(&h, fixtures::PROJECT_NAME).expect("Coordinator tab");
    support::right_click(&mut h, tab.center());
    let rows = ["Close", "Close others", "Close finished", "Copy agent id"];
    let bounds = row_bounds(&h, &rows);
    assert_fits(size, "agent tab menu", &bounds, SHORT_MENU_MAX_W);
    support::snapshot(&mut h, "s09-tab-menu", size);
}

fn titlebar_menu_fits_its_rows(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = workspace(size);
    let menu = support::button_bounds(&h, "Menu (Alt+F)").expect("app menu button");
    // The middle of the title bar, between the navigation buttons and the status icons.
    let at = egui::pos2(size.points().x * 0.5, menu.center().y);
    support::right_click(&mut h, at);
    let rows = ["Copy diagnostics", "Exit"];
    let bounds = row_bounds(&h, &rows);
    assert_fits(size, "titlebar menu", &bounds, 260.0);
}

#[test]
fn s09_tab_menu_fits_its_rows_at_1024x640() {
    tab_menu_fits_its_rows(support::SMALL);
}

#[test]
fn s09_tab_menu_fits_its_rows_at_1440x900() {
    tab_menu_fits_its_rows(support::MEDIUM);
}

#[test]
fn s09_tab_menu_fits_its_rows_at_2560x1440_2x() {
    tab_menu_fits_its_rows(support::LARGE_HIDPI);
}

#[test]
fn s09_titlebar_menu_fits_its_rows_at_1024x640() {
    titlebar_menu_fits_its_rows(support::SMALL);
}

#[test]
fn s09_titlebar_menu_fits_its_rows_at_1440x900() {
    titlebar_menu_fits_its_rows(support::MEDIUM);
}

#[test]
fn s09_titlebar_menu_fits_its_rows_at_2560x1440_2x() {
    titlebar_menu_fits_its_rows(support::LARGE_HIDPI);
}
