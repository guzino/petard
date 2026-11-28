// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Chat page diagnostics (`Copy diagnostics` `"chat"` JSON block).
//!
//! Deliberately omits user drafts, message text, API keys, and tokens so copied diagnostics
//! are safe to attach to bug reports.

use serde::Serialize;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ChatDiagnostics {
    pub tier: String,
    pub center_w: f32,
    pub composer_rows: usize,
    pub composer_focused: bool,
    pub busy: bool,
    pub turn_id: Option<String>,
    pub chat_rev: u64,
    pub message_count: usize,
    pub queue_len: usize,
    pub queue_paused: bool,
    pub popover_open: bool,
    pub gate_visible: bool,
    pub chips_count: usize,
    pub reduce_motion: bool,
}

impl ChatDiagnostics {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

fn latest_slot() -> &'static Mutex<Option<ChatDiagnostics>> {
    static SLOT: OnceLock<Mutex<Option<ChatDiagnostics>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Records the most recent rendered Chat frame for `Copy diagnostics`.
pub fn publish(d: ChatDiagnostics) {
    if let Ok(mut g) = latest_slot().lock() {
        *g = Some(d);
    }
}

/// The `"chat"` diagnostics block; `null`-free defaults when the Agents tab has not rendered.
pub fn latest_json() -> serde_json::Value {
    latest_slot()
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| ChatDiagnostics {
            tier: "not_rendered".into(),
            reduce_motion: crate::motion::reduce_motion(),
            ..Default::default()
        })
        .to_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_diagnostics_json_contains_required_keys_and_no_secrets() {
        let d = ChatDiagnostics {
            tier: "wide".into(),
            center_w: 760.0,
            composer_rows: 2,
            composer_focused: true,
            busy: true,
            turn_id: Some("turn-9".into()),
            chat_rev: 14,
            message_count: 6,
            queue_len: 1,
            queue_paused: false,
            popover_open: false,
            gate_visible: true,
            chips_count: 2,
            reduce_motion: false,
        };
        let v = d.to_json();
        for key in [
            "tier",
            "center_w",
            "composer_rows",
            "composer_focused",
            "busy",
            "turn_id",
            "chat_rev",
            "message_count",
            "queue_len",
            "queue_paused",
            "popover_open",
            "gate_visible",
            "chips_count",
        ] {
            assert!(v.get(key).is_some(), "missing chat diagnostics key {key}");
        }
        let serialized = v.to_string();
        assert!(!serialized.contains("api_key"));
        assert!(!serialized.contains("token"));
        assert!(!serialized.contains("secret"));
    }
}
