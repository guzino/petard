// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The few harness steps the Layer 2 scenarios share with `tests/e2e/support`, kept here so
//! this target does not compile (and run again) that harness's own tests.

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use std::net::TcpListener;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The app's endpoints and signing key are process-wide: one scenario at a time. A failed
/// scenario poisons nothing.
pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sets the parking surface the app's pollers move to once a stack is gone: a loopback
/// port held for the life of the process, which closes every connection unanswered.
pub fn park_pollers() {
    static PARKING: OnceLock<String> = OnceLock::new();
    let url = PARKING.get_or_init(|| {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind the parking port");
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for conn in l.incoming() {
                drop(conn);
            }
        });
        url
    });
    petard_ui::e2e_support::set_parking_surface(url);
}

/// Steps frames, in real time so the app's pollers run, until `done` holds or `timeout`.
pub fn step_until(
    h: &mut Harness<'_, E2eApp>,
    timeout: Duration,
    what: &str,
    done: impl Fn(&Harness<'_, E2eApp>) -> bool,
) {
    let start = Instant::now();
    loop {
        h.step();
        if done(h) {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {timeout:?} waiting for: {what}; tree: {:?}",
            labels(h)
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Steps `n` frames with no input.
pub fn settle(h: &mut Harness<'_, E2eApp>, n: usize) {
    for _ in 0..n {
        h.step();
    }
}

/// The visible name of an AccessKit node: its label, else its value.
pub fn name(n: &egui_kittest::kittest::Node<'_>) -> String {
    n.label().or(n.value()).unwrap_or_default().to_string()
}

/// Every named AccessKit node as `Role:name`, for failure messages.
pub fn labels(h: &Harness<'_, E2eApp>) -> Vec<String> {
    h.query_all_by(|_| true)
        .filter(|n| format!("{:?}", n.role()) != "TextRun")
        .map(|n| format!("{:?}:{}", n.role(), name(&n)))
        .filter(|s| !s.ends_with(':'))
        .collect()
}
