// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S03: a proposed revision whose one hunk has 400 lines, every fourth one far wider than the
//! window. The Review dock loads it; the diff scrolls to its last line; expanded and switched
//! to the side-by-side view (`U`) it scrolls sideways until the scroll stops; and no labelled
//! text in the dock overlaps other text. Snapshots: the top of the diff, then the bottom
//! scrolled right.
//!
//! #985: switching to side by side keeps the lines in view (no jump to the top), and fully
//! scrolled right the long lines end just inside the code column (no column of overshoot).

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

const LINES: usize = 400;

fn open_review(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>) {
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/review", fixtures::long_review(LINES));
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the review loads", |h| {
        h.state().in_workspace() && h.state().review_loaded() == Some((4, LINES))
    });
    support::settle(&mut h, 20);
    assert!(
        host.requests()
            .iter()
            .any(|r| r.starts_with("GET /api/review?")),
        "the review came from the fake host"
    );
    assert!(h.state().review_open(), "the Review dock starts open");
    (host, h)
}

/// A point inside the diff body: under the revision summary, above the steer bar.
fn diff_point(h: &Harness<'_, E2eApp>) -> egui::Pos2 {
    let summary = support::bounds_of(h, "Rebalance scheduler slots")
        .unwrap_or_else(|| panic!("no revision summary; tree: {:?}", support::labels(h)));
    let steer = support::bounds_of(h, "Tests: none")
        .unwrap_or_else(|| panic!("no steer bar; tree: {:?}", support::labels(h)));
    let dock_x = summary.center().x;
    egui::pos2(dock_x, (summary.bottom() + steer.top()) * 0.5)
}

/// The dock's area: from its `Review` header to the bottom of the window, right of the
/// chat.
fn dock_area(h: &Harness<'_, E2eApp>, size: WindowSize) -> egui::Rect {
    let header = support::bounds_of(h, "Review").expect("Review header");
    let screen = size.points();
    egui::Rect::from_min_max(
        egui::pos2(header.left() - 8.0, header.top() - 8.0),
        egui::pos2(screen.x, screen.y),
    )
}

fn scrolls_both_ways(size: WindowSize) {
    let _serial = support::serial();
    let (_host, mut h) = open_review(size);
    let overlaps = support::overlaps(&h, dock_area(&h, size));
    assert!(
        overlaps.is_empty(),
        "overlapping text in the dock: {overlaps:#?}"
    );
    support::snapshot(&mut h, "s03-review-top", size);

    // Down: the wheel reaches the last line.
    let (top, _) = h.state().review_viewport();
    assert!(top <= 0.001, "the diff starts at its top, got {top}");
    let at = diff_point(&h);
    for _ in 0..200 {
        if h.state().review_viewport().1 >= 0.999 {
            break;
        }
        support::wheel(&mut h, at, egui::vec2(0.0, -1500.0), false);
    }
    let (top, bottom) = h.state().review_viewport();
    assert!(
        bottom >= 0.999 && top > 0.5,
        "the wheel should reach the end of the diff; viewport {top}..{bottom}"
    );

    // Sideways: expand the dock and, with the pointer on the diff, press `U` until the
    // layout is side by side (Auto -> Unified -> Split), the view with a horizontal scroll.
    // Auto already picks it when the expanded dock is wide enough.
    h.get_by_label("Expand side panel").click();
    support::settle(&mut h, 20);
    for _ in 0..3 {
        if h.state().review_split() {
            break;
        }
        let at = diff_point(&h);
        support::key_at(&mut h, at, egui::Key::U);
    }
    assert!(
        h.state().review_split(),
        "`U` reaches the side-by-side diff"
    );
    let (top, bottom) = h.state().review_viewport();
    assert!(
        top > 0.5,
        "side by side keeps the end of the diff in view, not its top; viewport {top}..{bottom}"
    );
    let at = diff_point(&h);
    let mut last = -1.0;
    for _ in 0..200 {
        support::wheel(&mut h, at, egui::vec2(0.0, -1500.0), true);
        let x = h.state().review_h_scroll();
        if x == last {
            break;
        }
        last = x;
    }
    assert!(
        last > 100.0,
        "Shift+wheel scrolls the code sideways, got {last}"
    );
    // Fully right: every long line in view ends inside its column, within the end pad.
    let ends = support::painted(&h, &"x".repeat(10));
    assert!(!ends.is_empty(), "no long line in view");
    for (_, text, clip) in &ends {
        assert!(
            text.right() <= clip.right() + 0.5 && text.right() >= clip.right() - 10.0,
            "a long line ends at {} in a column ending at {}",
            text.right(),
            clip.right()
        );
    }
    let overlaps = support::overlaps(&h, dock_area(&h, size));
    assert!(
        overlaps.is_empty(),
        "overlapping text in the dock: {overlaps:#?}"
    );
    support::snapshot(&mut h, "s03-review-scrolled", size);
}

#[test]
fn s03_review_scrolls_both_ways_at_1024x640() {
    scrolls_both_ways(support::SMALL);
}

#[test]
fn s03_review_scrolls_both_ways_at_1440x900() {
    scrolls_both_ways(support::MEDIUM);
}

#[test]
fn s03_review_scrolls_both_ways_at_2560x1440_2x() {
    scrolls_both_ways(support::LARGE_HIDPI);
}
