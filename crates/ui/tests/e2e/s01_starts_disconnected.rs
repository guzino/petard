// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S01: with nothing listening at the surface, the app lands on the start screen, knows the
//! sandbox is offline, and offers only what works offline.

use crate::support::{self, fake_host, WindowSize};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

fn offline_app(size: WindowSize) -> (fake_host::DeadHost, Harness<'static, E2eApp>) {
    let dead = fake_host::dead_url();
    let mut h = support::app_at(size, &dead.url());
    support::step_until(
        &mut h,
        Duration::from_secs(10),
        "the first status poll",
        |h| h.state().readiness() != "Connecting to sandbox",
    );
    support::settle(&mut h, 10);
    (dead, h)
}

fn starts_disconnected(size: WindowSize) {
    let _serial = support::serial();
    let (_dead, h) = offline_app(size);
    assert!(h.state().on_entry_screen(), "the start screen shows");
    assert!(!h.state().in_workspace());
    assert_eq!(h.state().readiness(), "Sandbox offline - start the stack");
    // The start screen's own text is there for assistive tech.
    for text in ["RECENT PROJECTS", "No recent projects yet."] {
        assert!(
            support::bounds_of(&h, text).is_some(),
            "{text:?} missing; tree: {:?}",
            support::labels(&h)
        );
    }
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    let overlaps = support::overlaps(&h, screen);
    assert!(overlaps.is_empty(), "overlapping text: {overlaps:#?}");
}

/// The offline state reaches AccessKit as text, and the actions that need the sandbox say
/// they are unavailable.
fn offline_state_is_announced(size: WindowSize) {
    let _serial = support::serial();
    let (_dead, h) = offline_app(size);
    let names = support::labels(&h);
    assert!(
        names.iter().any(|n| n.to_lowercase().contains("offline")),
        "no node says the sandbox is offline; tree: {names:?}"
    );
    let new_project = h
        .query_all_by(|n| support::name(n).starts_with("New Project"))
        .find(|n| format!("{:?}", n.role()) == "Button")
        .unwrap_or_else(|| panic!("no New Project button; tree: {names:?}"));
    assert!(new_project.is_disabled(), "New Project needs the sandbox");
}

#[test]
fn s01_starts_disconnected_at_1024x640() {
    starts_disconnected(support::SMALL);
}

#[test]
fn s01_starts_disconnected_at_1440x900() {
    starts_disconnected(support::MEDIUM);
}

#[test]
fn s01_starts_disconnected_at_2560x1440_2x() {
    starts_disconnected(support::LARGE_HIDPI);
}

#[test]
#[ignore = "bug: the offline state is an unnamed icon and dot, and the start-screen actions have no AccessKit names"]
fn s01_offline_state_is_announced_at_1024x640() {
    offline_state_is_announced(support::SMALL);
}

#[test]
#[ignore = "bug: the offline state is an unnamed icon and dot, and the start-screen actions have no AccessKit names"]
fn s01_offline_state_is_announced_at_1440x900() {
    offline_state_is_announced(support::MEDIUM);
}

#[test]
#[ignore = "bug: the offline state is an unnamed icon and dot, and the start-screen actions have no AccessKit names"]
fn s01_offline_state_is_announced_at_2560x1440_2x() {
    offline_state_is_announced(support::LARGE_HIDPI);
}
