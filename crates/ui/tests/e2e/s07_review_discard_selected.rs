// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! S07 (#986): partial accept and discard of checked changes in the Review pane.
//! - Space checks the active change and J moves to the next; Discard selected appears once a
//!   change is checked and asks first, naming the counts and the files.
//! - A `409 stale` refusal shows its reason and keeps the selection; nothing else is sent.
//! - Discard sends one signed `POST /api/review/hunks/discard` with exactly the checked ids.
//! - Rev 3 on screen clears the checks. Accept selected sends the discard of the unchecked
//!   changes first, then the signed approve of the revision it made, in that order.
//! - A superseded revision shows a SUPERSEDED pill and no selection actions.
//! - The confirmation lists each change by file and lines, and freezes the checks: Space,
//!   X, F, Shift+F, All and None change nothing until it closes (#1038).
//!
//! Snapshots: the confirmation, the stale refusal, the superseded revision.

use crate::support::{self, fake_host::FakeHost, fixtures, WindowSize};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::{self, E2eApp};
use serde_json::json;
use std::time::Duration;

const DISCARD: &str = "/api/review/hunks/discard";
const APPROVE: &str = "/api/review/approve";
const A: &str = "src/sched/slots.c";
const B: &str = "src/sched/queue.c";
const FA: &str = "f-a1a1a1a1a1a1";
const FB: &str = "f-b2b2b2b2b2b2";

fn rev2() -> serde_json::Value {
    fixtures::selectable_review(
        2,
        "proposed",
        &[(A, FA, &[1, 2, 3]), (B, FB, &[4, 5])],
        &[(1, "needs_revision"), (2, "proposed")],
    )
}

/// Rev 3: rev 2 without hunks 2 and 4.
fn rev3(status: &str) -> serde_json::Value {
    fixtures::selectable_review(
        3,
        status,
        &[(A, FA, &[1, 3]), (B, FB, &[5])],
        &[(1, "needs_revision"), (2, "superseded"), (3, status)],
    )
}

fn screen(size: WindowSize) -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, size.points())
}

/// A point inside the Review pane, for its keyboard shortcuts.
fn in_pane(h: &Harness<'_, E2eApp>) -> egui::Pos2 {
    let story = support::painted(h, "Change story")
        .into_iter()
        .next()
        .expect("the change story is on screen");
    story.1.center()
}

fn key(h: &mut Harness<'_, E2eApp>, key: egui::Key) {
    let at = in_pane(h);
    support::key_at(h, at, key);
}

fn click(h: &mut Harness<'_, E2eApp>, label: &str) {
    h.get_by_label(label).click();
    support::settle(h, 4);
}

fn wait_idle(h: &mut Harness<'_, E2eApp>, what: &str) {
    support::step_until(h, Duration::from_secs(15), what, |h| {
        !h.state().review_busy()
    });
    support::settle(h, 4);
}

fn assert_signed(public: &str, p: &support::fake_host::Posted, path: &str) {
    assert_eq!(p.target, path);
    e2e_support::verify_signed(public, "POST", path, &p.body, |n| p.header(n))
        .unwrap_or_else(|e| panic!("{path} is not signed by the app's key: {e}"));
}

fn discard_selected(size: WindowSize) {
    let _serial = support::serial();
    let public = e2e_support::install_signing_key();
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/review", rev2());
    host.script_post(
        DISCARD,
        vec![
            (
                409,
                json!({ "ok": false, "reason": "stale", "error": "revision 2 is not the latest" }),
            ),
            (
                200,
                json!({
                    "ok": true, "revision": 3, "from_rev": 2, "status": "proposed",
                    "tree_sha256": "3".repeat(64), "feedback": {},
                    "host_feedback": { "delivered": true },
                }),
            ),
        ],
    );
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "rev 2 loads", |h| {
        h.state().in_workspace() && h.state().review_loaded() == Some((2, 15))
    });
    support::settle(&mut h, 20);
    let screen = screen(size);
    assert!(
        support::painted(&h, "Discard selected").is_empty(),
        "no selection actions before a change is checked"
    );

    // Check hunks 2 and 4 from the keyboard: J moves, Space checks.
    let ids = |ns: &[u32]| ns.iter().map(|&n| fixtures::hunk_id(n)).collect::<Vec<_>>();
    let mut checked = Vec::new();
    for _ in 0..5 {
        key(&mut h, egui::Key::J);
        if checked.len() == 2 {
            break;
        }
        // Read the active change from what Space toggles: check, keep 2 and 4, uncheck others.
        key(&mut h, egui::Key::Space);
        let now = h.state().review_selection();
        let added: Vec<_> = now
            .iter()
            .filter(|i| !checked.contains(*i))
            .cloned()
            .collect();
        assert_eq!(added.len(), 1, "Space checks one change: {now:?}");
        if ids(&[2, 4]).contains(&added[0]) {
            checked.push(added[0].clone());
        } else {
            key(&mut h, egui::Key::Space);
        }
    }
    assert_eq!(h.state().review_selection(), ids(&[2, 4]));
    for label in ["Discard selected (2)", "Accept selected (2)"] {
        assert!(
            support::painted_whole_in(&h, label, screen),
            "{label:?} not on screen: {:?}",
            support::painted(&h, "selected")
        );
    }

    // The confirmation names the counts and both files; the first answer is a 409 stale.
    click(&mut h, "Discard selected (2)");
    assert!(
        !support::painted(&h, "Discard 2 change(s)").is_empty(),
        "the confirmation asks first; painted: {:?}",
        support::painted(&h, "Discard")
    );
    assert!(!support::painted(&h, A).is_empty() && !support::painted(&h, B).is_empty());
    for item in [
        format!("{A}  lines 20-22  +1 -0"),
        format!("{B}  lines 40-42  +1 -0"),
    ] {
        assert!(
            !support::painted(&h, &item).is_empty(),
            "the confirmation lists {item:?}; painted: {:?}",
            support::painted(&h, "lines")
        );
    }
    assert!(
        host.posted().is_empty(),
        "nothing is sent before the confirmation"
    );
    support::snapshot(&mut h, "s07-discard-confirm", size);
    click(&mut h, "Discard 2 change(s)");
    wait_idle(&mut h, "the stale refusal");
    let why = h.state().review_discard_error().expect("the refusal shows");
    assert!(why.contains("no longer the latest"), "{why}");
    assert_eq!(
        h.state().review_selection(),
        ids(&[2, 4]),
        "a refusal keeps the selection"
    );
    let posted = host.posted();
    assert_eq!(posted.len(), 1, "one request: {posted:?}");
    assert_signed(&public, &posted[0], DISCARD);
    assert!(
        support::painted(&h, "no longer the latest")
            .iter()
            .any(|(_, r, _)| screen.contains_rect(*r)),
        "the reason is on screen"
    );
    support::snapshot(&mut h, "s07-discard-stale", size);

    // Again: one signed request with exactly the checked ids, then rev 3 is proposed.
    click(&mut h, "Discard selected (2)");
    click(&mut h, "Discard 2 change(s)");
    wait_idle(&mut h, "the discard");
    let posted = host.posted();
    assert_eq!(posted.len(), 2, "exactly one more request: {posted:?}");
    assert_signed(&public, &posted[1], DISCARD);
    assert_eq!(
        posted[1].json(),
        json!({
            "project_id": fixtures::PROJECT_ID, "revision": 2,
            "tree_sha256": "2".repeat(64), "hunk_ids": ids(&[2, 4]), "note": null,
        })
    );
    assert!(h.state().review_discard_error().is_none());

    // Rev 3 on screen: the checks are gone. Check hunk 1 and accept it alone.
    host.route("/api/review", rev3("proposed"));
    support::step_until(&mut h, Duration::from_secs(15), "rev 3 loads", |h| {
        h.state().review_loaded() == Some((3, 9))
    });
    support::settle(&mut h, 6);
    assert!(
        h.state().review_selection().is_empty(),
        "a new revision clears the checks"
    );
    host.script_post(
        DISCARD,
        vec![(
            200,
            json!({
                "ok": true, "revision": 4, "from_rev": 3, "status": "proposed",
                "tree_sha256": "4".repeat(64), "feedback": {},
                "host_feedback": { "delivered": true },
            }),
        )],
    );
    host.script_post(
        APPROVE,
        vec![(
            200,
            json!({ "ok": true, "host_feedback": { "delivered": true } }),
        )],
    );
    key(&mut h, egui::Key::J);
    key(&mut h, egui::Key::Space);
    let first = h.state().review_selection();
    assert_eq!(first.len(), 1);
    click(&mut h, "Accept selected (1)");
    assert!(
        !support::painted(&h, "Discard 2 and approve rev 4").is_empty(),
        "painted: {:?}",
        support::painted(&h, "approve")
    );
    click(&mut h, "Discard 2 and approve rev 4");
    wait_idle(&mut h, "accept selected");
    let posted = host.posted();
    assert_eq!(posted.len(), 4, "a discard, then an approve: {posted:?}");
    assert_signed(&public, &posted[2], DISCARD);
    assert_signed(&public, &posted[3], APPROVE);
    let mut unchecked = ids(&[1, 3, 5]);
    unchecked.retain(|i| !first.contains(i));
    assert_eq!(posted[2].json()["hunk_ids"], json!(unchecked));
    assert_eq!(posted[2].json()["revision"], json!(3));
    assert_eq!(posted[2].json()["tree_sha256"], json!("3".repeat(64)));
    let approve = posted[3].json();
    assert_eq!(approve["revision"], json!(4));
    assert_eq!(approve["tree_sha256"], json!("4".repeat(64)));

    // Rev 3 as it is now: superseded, with its pill and no selection actions.
    host.route("/api/review", rev3("superseded"));
    support::step_until(&mut h, Duration::from_secs(15), "rev 3 superseded", |h| {
        !support::painted(h, "SUPERSEDED").is_empty()
    });
    support::settle(&mut h, 6);
    key(&mut h, egui::Key::J);
    key(&mut h, egui::Key::Space);
    assert!(
        support::painted(&h, "Discard selected").is_empty(),
        "a superseded revision cannot be changed"
    );
    let overlaps = support::painted_overlaps(&h, screen);
    assert!(overlaps.is_empty(), "overlapping text: {overlaps:#?}");
    support::snapshot(&mut h, "s07-superseded", size);
    assert_eq!(host.posted().len(), 4, "nothing else was sent");
}

#[test]
fn s07_review_discard_selected_at_1024x640() {
    discard_selected(support::SMALL);
}

#[test]
fn s07_review_discard_selected_at_1440x900() {
    discard_selected(support::MEDIUM);
}

#[test]
fn s07_review_discard_selected_at_2560x1440_2x() {
    discard_selected(support::LARGE_HIDPI);
}

/// #1038, failing first: with the confirmation open, no key or button changes the checks
/// (the confirmation would still name the old ones), and it sends what it names.
#[test]
fn s07_the_checks_freeze_while_the_confirmation_is_open() {
    let _serial = support::serial();
    let size = support::MEDIUM;
    let _public = e2e_support::install_signing_key();
    let host = FakeHost::start();
    host.route("/api/host/status", fixtures::host_status(0));
    host.route("/api/review", rev2());
    host.script_post(
        DISCARD,
        vec![(
            200,
            json!({
                "ok": true, "revision": 3, "from_rev": 2, "status": "proposed",
                "tree_sha256": "3".repeat(64), "feedback": {},
                "host_feedback": { "delivered": true },
            }),
        )],
    );
    let mut h = support::app_at(size, &host.url());
    support::step_until(&mut h, Duration::from_secs(15), "rev 2 loads", |h| {
        h.state().in_workspace() && h.state().review_loaded() == Some((2, 15))
    });
    support::settle(&mut h, 20);
    key(&mut h, egui::Key::J);
    key(&mut h, egui::Key::Space);
    let checked = h.state().review_selection();
    assert_eq!(checked.len(), 1, "{checked:?}");
    click(&mut h, "Discard selected (1)");
    assert!(!support::painted(&h, "Discard 1 change(s)").is_empty());

    // Everything that edits the checks is drawn disabled while it is open.
    let disabled = |h: &Harness<'_, E2eApp>| {
        let checks: Vec<bool> = h
            .query_all_by_role(egui::accesskit::Role::CheckBox)
            // The change checks, not the Wrap switch beside them.
            .filter(|n| n.label().is_some_and(|l| l.starts_with("Check ")))
            .map(|n| n.is_disabled())
            .collect();
        let buttons: Vec<(&str, bool)> =
            ["All", "None", "Discard selected (1)", "Accept selected (1)"]
                .into_iter()
                .map(|l| (l, h.get_by_label(l).is_disabled()))
                .collect();
        (checks, buttons)
    };
    let (checks, buttons) = disabled(&h);
    assert!(
        checks.len() >= 5 && checks.iter().all(|d| *d),
        "the checks in the diff and the change story: {checks:?}"
    );
    assert!(buttons.iter().all(|(_, d)| *d), "{buttons:?}");
    support::snapshot(&mut h, "s07-confirm-freezes-checks", size);

    // Uncheck it, check the next one in the same file, check or clear the file: nothing.
    for k in [egui::Key::Space, egui::Key::X, egui::Key::F] {
        key(&mut h, k);
    }
    let at = in_pane(&h);
    h.input_mut().events.push(egui::Event::PointerMoved(at));
    h.press_key_modifiers(egui::Modifiers::SHIFT, egui::Key::F);
    support::settle(&mut h, 2);
    key(&mut h, egui::Key::J);
    key(&mut h, egui::Key::Space);
    for label in ["None", "All"] {
        if let Some(b) = h.query_all_by_label(label).next() {
            b.click();
        }
        support::settle(&mut h, 4);
    }
    assert_eq!(
        h.state().review_selection(),
        checked,
        "the checks moved under the confirmation"
    );
    assert!(
        !support::painted(&h, "Discard 1 change(s)").is_empty(),
        "the confirmation stays open"
    );
    click(&mut h, "Discard 1 change(s)");
    wait_idle(&mut h, "the discard");
    let posted = host.posted();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].json()["hunk_ids"], json!(checked));
}
