// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory tab diagnostics (Copy diagnostics `"memory"` block), frame timing, and motion
//! policy (`PETARD_UI_REDUCE_MOTION=1`, throttled pulse repaints).

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const REDUCE_MOTION_ENV: &str = "PETARD_UI_REDUCE_MOTION";
/// Pulse animations repaint at ~30 Hz instead of every vsync.
pub const PULSE_REPAINT: Duration = Duration::from_millis(33);
const FRAME_RING: usize = 120;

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

/// Pulse alpha in `[0.45, 1.0]` with a 1.6 s period; constant when motion is reduced.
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

#[derive(Debug, Clone, Default)]
pub struct FrameStats {
    ring: VecDeque<f32>,
}

impl FrameStats {
    pub fn push(&mut self, ms: f32) {
        if self.ring.len() >= FRAME_RING {
            self.ring.pop_front();
        }
        self.ring.push_back(ms);
    }

    pub fn p95(&self) -> Option<f32> {
        if self.ring.is_empty() {
            return None;
        }
        let mut v: Vec<f32> = self.ring.iter().copied().collect();
        v.sort_by(f32::total_cmp);
        let idx = ((v.len() as f32 * 0.95).ceil() as usize).clamp(1, v.len()) - 1;
        Some(v[idx])
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MemoryDiagnostics {
    pub tier: String,
    pub center_w: f32,
    pub bytes_per_row: usize,
    pub drawer_placement: String,
    pub cursor: Option<String>,
    pub selection: Option<String>,
    pub epoch_rendered: Option<u64>,
    pub pending_fetches: usize,
    pub cache_bytes: usize,
    pub frame_ms_p95: Option<f32>,
    pub settled: bool,
    pub target_id: Option<String>,
    pub source: String,
    pub torn: bool,
    pub reduce_motion: bool,
    pub last_fetch_ms: Option<u64>,
    pub last_error: Option<String>,
}

impl MemoryDiagnostics {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

fn latest_slot() -> &'static Mutex<Option<MemoryDiagnostics>> {
    static SLOT: OnceLock<Mutex<Option<MemoryDiagnostics>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Records the last rendered Memory frame for Copy diagnostics.
pub fn publish(d: MemoryDiagnostics) {
    if let Ok(mut g) = latest_slot().lock() {
        *g = Some(d);
    }
}

/// The `"memory"` diagnostics block; `null`-free defaults when the tab was never shown.
pub fn latest_json() -> serde_json::Value {
    latest_slot()
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| MemoryDiagnostics {
            tier: "not_rendered".into(),
            drawer_placement: "none".into(),
            source: "none".into(),
            reduce_motion: reduce_motion(),
            ..Default::default()
        })
        .to_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduce_motion_env_values() {
        assert!(reduce_motion_from(Some("1")));
        assert!(reduce_motion_from(Some(" TRUE ")));
        assert!(!reduce_motion_from(Some("0")));
        assert!(!reduce_motion_from(None));
        assert_eq!(pulse_alpha(0.4, true), 1.0);
        let a = pulse_alpha(0.4, false);
        assert!((0.45..=1.0).contains(&a));
        assert!(PULSE_REPAINT >= Duration::from_millis(30));
    }

    #[test]
    fn frame_p95_uses_the_recent_ring() {
        let mut f = FrameStats::default();
        assert_eq!(f.p95(), None);
        for i in 1..=100 {
            f.push(i as f32);
        }
        assert_eq!(f.p95(), Some(95.0));
        for _ in 0..200 {
            f.push(1.0);
        }
        assert_eq!(f.p95(), Some(1.0));
    }

    #[test]
    fn diagnostics_block_has_every_required_key() {
        let v = MemoryDiagnostics::default().to_json();
        for key in [
            "tier",
            "center_w",
            "bytes_per_row",
            "drawer_placement",
            "cursor",
            "selection",
            "epoch_rendered",
            "pending_fetches",
            "cache_bytes",
            "frame_ms_p95",
            "settled",
        ] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
        assert!(latest_json().get("settled").is_some());
    }
}
