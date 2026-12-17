// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S04: an IR graph shaped like a real session's (#993). Opened with Ctrl+3, the canvas
//! shows the whole graph or the focus card's neighbourhood: the focus card whole, cards
//! covering a fair share of the canvas, and no card cut by the canvas's bottom edge above the
//! footer's status chip. Snapshot: the opened graph.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

/// Screen width, from the canvas's left edge, kept clear above the status chip; the app's
/// `STATUS_CHIP_ZONE`.
const CHIP_ZONE: f32 = 240.0;

fn open_ir(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>) {
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/ir", fixtures::ir_session_graph());
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the workspace", |h| {
        h.state().in_workspace()
    });
    support::settle(&mut h, 10);
    // Ctrl+3: the third page, IR Graph.
    h.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    support::step_until(&mut h, Duration::from_secs(15), "the graph draws", |h| {
        h.state()
            .ir_canvas()
            .is_some_and(|(_, cards, _)| cards.len() == 44)
    });
    support::settle(&mut h, 10);
    (host, h)
}

fn opens_readable(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = open_ir(size);
    let (canvas, cards, focus) = h.state().ir_canvas().expect("canvas");
    let whole = |r: &egui::Rect| canvas.expand(0.5).contains_rect(*r);
    if cards.iter().all(|(_, r)| whole(r)) {
        support::snapshot(&mut h, "s04-ir-initial", size);
        return;
    }
    let focus = focus.expect("a focus card");
    let f = cards.iter().find(|(id, _)| *id == focus).unwrap().1;
    assert!(
        whole(&f),
        "focus card {focus} at {f:?} is not whole in {canvas:?}"
    );
    let covered: f32 = cards
        .iter()
        .map(|(_, r)| r.intersect(canvas))
        .filter(|r| r.is_positive())
        .map(|r| r.area())
        .sum();
    assert!(
        covered >= canvas.area() * 0.15,
        "cards cover {:.0}% of the canvas",
        covered * 100.0 / canvas.area()
    );
    for (id, r) in &cards {
        let over_chip = r.right() > canvas.left() + 0.5 && r.left() < canvas.left() + CHIP_ZONE;
        assert!(
            !(over_chip && r.top() < canvas.bottom() - 0.5 && r.bottom() > canvas.bottom() + 0.5),
            "{id} is cut by the canvas bottom, over the status chip: {r:?} in {canvas:?}"
        );
    }
    support::snapshot(&mut h, "s04-ir-initial", size);
}

#[test]
fn s04_ir_opens_readable_at_1024x640() {
    opens_readable(support::SMALL);
}

#[test]
fn s04_ir_opens_readable_at_1440x900() {
    opens_readable(support::MEDIUM);
}

#[test]
fn s04_ir_opens_readable_at_2560x1440_2x() {
    opens_readable(support::LARGE_HIDPI);
}
