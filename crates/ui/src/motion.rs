// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Shared motion and reduced-motion policy (`PETARD_UI_REDUCE_MOTION=1`) used across
//! Memory and Chat surfaces (throttled pulse repaints and deterministic alpha).

use std::sync::OnceLock;
use std::time::Duration;

pub const REDUCE_MOTION_ENV: &str = "PETARD_UI_REDUCE_MOTION";
/// Pulse animations repaint at ~30 Hz instead of every vsync.
pub const PULSE_REPAINT: Duration = Duration::from_millis(33);

pub fn reduce_motion_from(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn reduce_motion() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| reduce_motion_from(std::env::var(REDUCE_MOTION_ENV).ok().as_deref()))
}

/// Pulse alpha in `[0.45, 1.0]` with a 1.6 s period; constant `1.0` when motion is reduced.
pub fn pulse_alpha(time_s: f64, reduce: bool) -> f32 {
    if reduce {
        return 1.0;
    }
    let phase = (time_s * std::f64::consts::TAU / 1.6).sin() as f32;
    0.725 + 0.275 * phase
}

/// Schedules the next pulse frame (throttled), or nothing when motion is reduced.
pub fn schedule_pulse(ctx: &eframe::egui::Context, reduce: bool) {
    if !reduce {
        ctx.request_repaint_after(PULSE_REPAINT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduce_motion_parses_truthy_env_and_clamps_pulse_alpha() {
        assert!(reduce_motion_from(Some("1")));
        assert!(reduce_motion_from(Some("true")));
        assert!(reduce_motion_from(Some(" YES ")));
        assert!(reduce_motion_from(Some("on")));
        assert!(!reduce_motion_from(Some("0")));
        assert!(!reduce_motion_from(Some("false")));
        assert!(!reduce_motion_from(None));

        for t in [0.0, 0.2, 0.4, 0.8, 1.2, 1.6] {
            assert_eq!(pulse_alpha(t, true), 1.0);
            let a = pulse_alpha(t, false);
            assert!((0.449..=1.001).contains(&a), "alpha out of range: {a}");
        }
        assert!(PULSE_REPAINT >= Duration::from_millis(30));
    }
}
