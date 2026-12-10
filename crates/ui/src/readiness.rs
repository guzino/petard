// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host and sandbox readiness, shared by the Entry pill and the titlebar sandbox chip.

use crate::ir_graph::IrFeedState;
use crate::StatusSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessState {
    Connecting,
    Offline,
    Degraded,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub state: ReadinessState,
    pub full: String,
    pub compact: &'static str,
    pub tooltip: String,
}

/// Sandbox backend and host guard as reported by `/health` and `/status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardInfo {
    pub reachable: bool,
    pub backend: Option<String>,
    pub effective_guard: Option<String>,
    pub guard_on: bool,
    pub guard_mismatch: bool,
    pub health_guard: Option<String>,
    pub run_guard: Option<String>,
}

impl GuardInfo {
    pub fn backend_label(&self) -> &str {
        self.backend.as_deref().unwrap_or("sandbox")
    }
}

fn trimmed(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

pub fn guard_info(snap: &StatusSnapshot, ir_feed: &IrFeedState) -> GuardInfo {
    let host = snap.host.as_ref();
    let backend = trimmed(ir_feed.graph.as_ref().map(|g| g.sandbox_backend.as_str()))
        .or_else(|| trimmed(snap.health_sandbox_backend.as_deref()));
    let health_guard = trimmed(snap.health_host_guard.as_deref());
    let run_guard = trimmed(
        host.and_then(|h| h.run.as_ref())
            .and_then(|r| r.guard.as_deref()),
    );
    let guard_mismatch = match (&health_guard, &run_guard) {
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        _ => false,
    };
    let effective_guard = health_guard.clone().or_else(|| run_guard.clone());
    let guard_on = effective_guard
        .as_deref()
        .is_some_and(|g| g.eq_ignore_ascii_case("on") || g.eq_ignore_ascii_case("enabled"));
    GuardInfo {
        reachable: snap.error.is_none() && host.is_some(),
        backend,
        effective_guard,
        guard_on,
        guard_mismatch,
        health_guard,
        run_guard,
    }
}

pub const OFFLINE_HINT: &str = "Start the stack with: docker compose up -d";

pub fn classify(snap: &StatusSnapshot, ir_feed: &IrFeedState) -> Readiness {
    let g = guard_info(snap, ir_feed);
    let host = snap.host.as_ref();
    let mut tip = vec![format!(
        "Surface: {}",
        if snap.source.is_empty() {
            "-"
        } else {
            snap.source.as_str()
        }
    )];

    if snap.error.as_deref() == Some(crate::NOT_POLLED) {
        tip.push("Waiting for the first status poll.".into());
        return Readiness {
            state: ReadinessState::Connecting,
            full: "Connecting to sandbox".into(),
            compact: "Connecting",
            tooltip: tip.join("\n"),
        };
    }
    let Some(host) = host.filter(|_| g.reachable) else {
        if let Some(e) = &snap.error {
            tip.push(format!("Last error: {e}"));
        }
        tip.push(OFFLINE_HINT.into());
        tip.push("Click to open Settings > Connection.".into());
        return Readiness {
            state: ReadinessState::Offline,
            full: "Sandbox offline - start the stack".into(),
            compact: "Offline",
            tooltip: tip.join("\n"),
        };
    };

    let provider = if host.provider.is_empty() {
        "-"
    } else {
        host.provider.as_str()
    };
    tip.push(format!("Backend: {} (PETARD_SANDBOX)", g.backend_label()));
    tip.push(format!(
        "Host guard: {}",
        g.effective_guard.as_deref().unwrap_or("unknown")
    ));
    if g.guard_mismatch {
        tip.push(format!(
            "Warning: /health guard ({}) differs from status.run.guard ({})",
            g.health_guard.as_deref().unwrap_or("-"),
            g.run_guard.as_deref().unwrap_or("-")
        ));
    }
    tip.push(format!(
        "Provider: {provider}{}",
        if host.provider_ready {
            ""
        } else {
            " (not configured)"
        }
    ));
    if !host.model.is_empty() {
        tip.push(format!("Model: {}", host.model));
    }
    if !host.reasoning_effort.trim().is_empty() {
        tip.push(format!("Reasoning: {}", host.reasoning_effort.trim()));
    }
    if !host.control.is_empty() {
        tip.push(format!("Control MCP: {}", host.control));
    }
    let versions: Vec<String> = [
        snap.health_version
            .as_deref()
            .map(|v| format!("surface {v}")),
        Some(host.version.as_str())
            .filter(|v| !v.is_empty())
            .map(|v| format!("host {v}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !versions.is_empty() {
        tip.push(format!("Versions: {}", versions.join(", ")));
    }
    if let Some(e) = host.last_error.as_deref().filter(|e| !e.is_empty()) {
        tip.push(format!("Last host error: {e}"));
    }
    tip.push("Click to open Settings > Connection.".into());

    let degraded = if !host.provider_ready {
        Some("Sandbox ready - provider not configured".to_string())
    } else if g.guard_mismatch {
        Some("Sandbox ready - guard mismatch".to_string())
    } else if !g.guard_on {
        Some("Sandbox ready - guard off".to_string())
    } else {
        None
    };
    let (state, full, compact) = match degraded {
        Some(full) => (ReadinessState::Degraded, full, "Degraded"),
        None => {
            let mut full = format!("Sandbox ready - {}", g.backend_label());
            if !host.model.is_empty() {
                full.push_str(&format!(" - {}", host.model));
            }
            (ReadinessState::Ready, full, "Ready")
        }
    };
    Readiness {
        state,
        full,
        compact,
        tooltip: tip.join("\n"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{HostRunInfo, HostStatus};

    pub(crate) fn snap(guard: &str, provider_ready: bool) -> StatusSnapshot {
        StatusSnapshot {
            source: "http://127.0.0.1:7410".into(),
            host: Some(HostStatus {
                provider: "openai".into(),
                model: "gpt-test".into(),
                provider_ready,
                run: Some(HostRunInfo {
                    guard: Some(guard.into()),
                    live_targets: 0,
                }),
                ..Default::default()
            }),
            error: None,
            health_host_guard: Some(guard.into()),
            surface_latency_ms: Some(3),
            health_version: Some("0.1.0".into()),
            health_sandbox_backend: Some("gvisor".into()),
            health_human_key: None,
        }
    }

    #[test]
    fn e5_readiness_classify_offline_connecting_degraded_ready() {
        let ir = IrFeedState::default();
        let connecting = classify(&StatusSnapshot::default(), &ir);
        assert_eq!(connecting.state, ReadinessState::Connecting);
        assert_eq!(connecting.full, "Connecting to sandbox");

        let offline = StatusSnapshot {
            error: Some("connection refused".into()),
            host: None,
            ..snap("on", true)
        };
        let r = classify(&offline, &ir);
        assert_eq!(r.state, ReadinessState::Offline);
        assert_eq!(r.full, "Sandbox offline - start the stack");
        assert_eq!(r.compact, "Offline");
        assert!(r.tooltip.contains("connection refused") && r.tooltip.contains(OFFLINE_HINT));

        let r = classify(&snap("off", true), &ir);
        assert_eq!(
            (r.state, r.full.as_str()),
            (ReadinessState::Degraded, "Sandbox ready - guard off")
        );
        let r = classify(&snap("on", false), &ir);
        assert_eq!(r.full, "Sandbox ready - provider not configured");
        let mut mismatch = snap("on", true);
        mismatch.health_host_guard = Some("off".into());
        assert_eq!(classify(&mismatch, &ir).state, ReadinessState::Degraded);

        let r = classify(&snap("on", true), &ir);
        assert_eq!(r.state, ReadinessState::Ready);
        assert_eq!(r.full, "Sandbox ready - gvisor - gpt-test");
        assert_eq!(r.compact, "Ready");
        assert!(r.tooltip.contains("Versions: surface 0.1.0"));
    }
}
