// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S08 (#1015): re-pinning a review whose base commit can no longer be read.
//! - With `base_unverified` and a `repin_head`, the decision slot offers Continue from last
//!   reviewed content instead of Approve and Force approve.
//! - It asks first, and the confirmation says what happens: review continues from the last
//!   reviewed content and every change since, commits included, is shown. Cancel sends
//!   nothing.
//! - Confirming sends one signed `POST /api/review/base/repin` naming the project and the
//!   HEAD shown.
//!
//! Snapshots: the button, the confirmation.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use petard_ui::e2e_support;
use serde_json::json;
use std::time::Duration;

const REPIN: &str = "/api/review/base/repin";
const LABEL: &str = "Continue from last reviewed content";
const TITLE: &str = "Continue review from last reviewed content";

fn base_sha() -> String {
    "1a2b3c4d5e6f".repeat(4)[..40].to_string()
}

fn head_sha() -> String {
    "b7c8d9e0f1a2".repeat(4)[..40].to_string()
}

fn repin(size: WindowSize) {
    let _serial = support::serial();
    let public = e2e_support::install_signing_key();
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    let mut view = fixtures::long_report_review(20);
    view["base_unverified"] = json!(true);
    view["base_commit"] = json!({ "sha": base_sha(), "subject": "", "repin_head": head_sha() });
    host.route("/api/review", view);
    host.script_post(
        REPIN,
        vec![(
            200,
            json!({
                "ok": true, "project_id": fixtures::PROJECT_ID, "base_commit": null,
                "repinned": {
                    "from": base_sha(), "head": head_sha(), "archived": "p.1",
                    "archived_revisions": 2, "baseline_files": 7,
                },
            }),
        )],
    );
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "review loads", |h| {
        h.state().in_workspace() && h.state().review_loaded().is_some()
    });
    support::settle(&mut h, 20);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.points());
    assert!(
        support::painted_whole_in(&h, LABEL, screen),
        "{LABEL:?} not on screen: {:?}",
        support::painted(&h, "Continue")
    );
    assert!(
        support::painted(&h, "Approve").is_empty(),
        "nothing can be signed against an unreadable base: {:?}",
        support::painted(&h, "Approve")
    );
    let overlaps = support::painted_overlaps(&h, screen);
    assert!(overlaps.is_empty(), "overlapping text: {overlaps:#?}");
    support::snapshot(&mut h, "s08-repin-button", size);

    // It asks first, and says what happens. Cancel sends nothing.
    h.get_by_label(LABEL).click();
    support::settle(&mut h, 6);
    for text in [
        TITLE,
        "Review continues from the last reviewed content",
        "including commits",
    ] {
        assert!(
            support::painted(&h, text)
                .iter()
                .any(|(_, r, _)| screen.contains_rect(*r)),
            "the confirmation says {text:?}; painted: {:?}",
            support::painted(&h, "content")
        );
    }
    support::snapshot(&mut h, "s08-repin-confirm", size);
    h.get_by_label("Cancel").click();
    support::settle(&mut h, 6);
    assert!(host.posted().is_empty(), "Cancel sends nothing");

    // Confirmed: one signed request naming the project and the HEAD shown.
    h.get_by_label(LABEL).click();
    support::settle(&mut h, 6);
    h.get_by_label("Continue review").click();
    support::step_until(&mut h, Duration::from_secs(15), "the re-pin", |h| {
        !h.state().review_busy()
    });
    support::settle(&mut h, 4);
    let posted = host.posted();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].target, REPIN);
    e2e_support::verify_signed(&public, "POST", REPIN, &posted[0].body, |n| {
        posted[0].header(n)
    })
    .unwrap_or_else(|e| panic!("the re-pin is not signed by the app's key: {e}"));
    assert_eq!(
        posted[0].json(),
        json!({ "project_id": fixtures::PROJECT_ID, "head": head_sha() })
    );
}

#[test]
fn s08_review_repin_at_1024x640() {
    repin(support::SMALL);
}

#[test]
fn s08_review_repin_at_1440x900() {
    repin(support::MEDIUM);
}

#[test]
fn s08_review_repin_at_2560x1440_2x() {
    repin(support::LARGE_HIDPI);
}
