// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S05: the Facts page's kit controls are in the accessibility tree by name (#993 M1): New,
//! Rescan, the search field, the source and state dropdowns, and every kind chip, at every
//! window size. Before, kit buttons, fields and dropdowns painted with no AccessKit node.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use std::time::Duration;

fn controls_are_named(size: WindowSize) {
    let _serial = support::serial();
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/facts", fixtures::empty_facts());
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the workspace", |h| {
        h.state().in_workspace()
    });
    support::settle(&mut h, 10);
    // Ctrl+4: the fourth page, Facts.
    h.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Num4);
    support::step_until(&mut h, Duration::from_secs(15), "the Facts header", |h| {
        h.query_by_label("Rescan").is_some()
    });
    support::settle(&mut h, 10);
    let role = |label: &str| {
        h.query_all_by_label(label)
            .map(|n| format!("{:?}", n.role()))
            .collect::<Vec<_>>()
    };
    let tree = support::labels(&h);
    for (label, want) in [
        ("New", "Button"),
        ("Rescan", "Button"),
        ("Search Facts...", "TextInput"),
        ("Source: All", "ComboBox"),
        ("State: All", "ComboBox"),
        ("All", "Button"),
        ("Guidelines", "Button"),
        ("Rules", "Button"),
        ("Commands", "Button"),
        ("Agents", "Button"),
        ("Docs", "Button"),
        ("Tools", "Button"),
    ] {
        let roles = role(label);
        assert!(
            roles.iter().any(|r| r == want),
            "{label:?} is not a named {want} (roles {roles:?}); tree: {tree:?}"
        );
    }
}

#[test]
fn s05_facts_controls_are_named_at_1024x640() {
    controls_are_named(support::SMALL);
}

#[test]
fn s05_facts_controls_are_named_at_1440x900() {
    controls_are_named(support::MEDIUM);
}

#[test]
fn s05_facts_controls_are_named_at_2560x1440_2x() {
    controls_are_named(support::LARGE_HIDPI);
}
