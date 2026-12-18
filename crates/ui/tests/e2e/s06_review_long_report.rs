// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S06 (#985): revision 4 with a report far taller than the window, on a git-backed project,
//! after revision 3 was sent back.
//! - B1 / M7: with the whole report open, Approve, the Base commit line and code lines stay
//!   on screen and whole; the report scrolls inside its cap.
//! - m1: the action row's labels are painted whole, never cut.
//! - M5: the revision selector starts with "Latest", following new revisions.
//! - M2: long lines scroll sideways by default; Wrap folds them inside the code column.
//! - M6: when the review feed fails, an amber banner names the error and Retry brings the
//!   review back.
//!
//! Snapshots: the open report, then the feed banner.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::time::Duration;

const LINES: usize = 60;
/// The decision button: revision 4 is signed from the whole change set, so first it asks
/// for it on screen.
const APPROVE: &str = "Show full change set to approve";

fn open(size: WindowSize) -> (FakeHost, Harness<'static, E2eApp>) {
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/review", fixtures::long_report_review(LINES));
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "the review loads", |h| {
        h.state().in_workspace() && h.state().review_loaded() == Some((4, LINES))
    });
    h.state_mut().review_open_report();
    support::settle(&mut h, 20);
    assert!(h.state().review_open(), "the Review dock starts open");
    (host, h)
}

fn screen(size: WindowSize) -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, size.points())
}

fn long_report(size: WindowSize) {
    let _serial = support::serial();
    let (host, mut h) = open(size);
    let screen = screen(size);

    // B1 / M7 / m1: the decision, the Base line and the code are all on screen, whole.
    for label in [
        APPROVE,
        "Reject",
        "Base 1a2b3c4d5e6f",
        "run_slot(ctx, 000);",
    ] {
        assert!(
            support::painted_whole_in(&h, label, screen),
            "{label:?} is not painted whole on screen: {:?}",
            support::painted(&h, label)
        );
    }
    // The report is open (its resolution notes painted) but scrolls: its end is not shown.
    assert!(
        !support::painted(&h, "Cause").is_empty(),
        "the resolution is open"
    );

    // M5: the selector follows the latest revision.
    assert!(
        !support::painted(&h, "Latest: PROPOSED").is_empty(),
        "no Latest entry on the revision selector; painted: {:?}",
        support::painted(&h, "rev 4")
    );

    // M2: no wrap by default; the long lines run past the column, to be scrolled to.
    assert!(!h.state().review_wrap());
    let long = "scheduler_trace(ctx, \"slot 003\"";
    let (_, r, clip) = support::painted(&h, long)
        .into_iter()
        .next()
        .expect("the first long line is in view");
    assert!(
        r.right() > clip.right(),
        "unwrapped, the long line runs past its column"
    );
    assert!(r.height() < 24.0, "unwrapped, one row: {r:?}");
    h.get_by_label("Wrap").click();
    support::settle(&mut h, 10);
    assert!(h.state().review_wrap(), "Wrap turns wrapping on");
    let (_, r, clip) = support::painted(&h, long)
        .into_iter()
        .next()
        .expect("the first long line is in view");
    assert!(
        r.right() <= clip.right() + 0.5,
        "wrapped, the long line stays in its column: {r:?} in {clip:?}"
    );
    assert!(r.height() > 24.0, "wrapped, several rows: {r:?}");
    assert!(
        support::painted_whole_in(&h, APPROVE, screen),
        "Approve stays on screen with wrapping"
    );
    let overlaps = support::painted_overlaps(&h, screen);
    assert!(overlaps.is_empty(), "overlapping text: {overlaps:#?}");
    support::snapshot(&mut h, "s06-review-long-report", size);
    h.get_by_label("Wrap").click();
    support::settle(&mut h, 10);
    assert!(!h.state().review_wrap(), "Wrap turns back off");

    // M6: the feed fails; the banner names the error and keeps the last review.
    host.unroute("/api/review");
    support::step_until(
        &mut h,
        Duration::from_secs(15),
        "the feed error shows",
        |h| h.state().review_feed_error().is_some(),
    );
    support::settle(&mut h, 4);
    let banner = "Review feed unavailable (HTTP 404)";
    assert!(
        support::painted_whole_in(&h, banner, screen),
        "no banner; painted: {:?}",
        support::painted(&h, "Review feed")
    );
    assert!(
        support::painted_whole_in(&h, APPROVE, screen),
        "the last review stays, with its actions"
    );
    support::snapshot(&mut h, "s06-review-feed-error", size);
    host.route("/api/review", fixtures::long_report_review(LINES));
    h.get_by_label("Retry").click();
    support::step_until(&mut h, Duration::from_secs(15), "the feed recovers", |h| {
        h.state().review_feed_error().is_none()
    });
    support::settle(&mut h, 4);
    assert!(
        support::painted(&h, banner).is_empty(),
        "the banner goes once the feed answers"
    );
}

#[test]
fn s06_review_long_report_at_1024x640() {
    long_report(support::SMALL);
}

#[test]
fn s06_review_long_report_at_1440x900() {
    long_report(support::MEDIUM);
}

#[test]
fn s06_review_long_report_at_2560x1440_2x() {
    long_report(support::LARGE_HIDPI);
}
