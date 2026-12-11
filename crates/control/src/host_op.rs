// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `POST /events/host_op`: op events for tools petard-host runs itself (`workspace_*`,
//! `exec_build`, `facts_read`, external MCP tools, ...), which never reach control's MCP.
//!
//! Two forms:
//! - **Phased (#855):** `{phase: "started", host_op_id, tool, args_summary, agent_id,
//!   focus}` before the tool runs, then `{phase: "ended", host_op_id, ok, error,
//!   duration_ms, focus}` after. `op_started` goes out at once, so a long build shows
//!   while it runs; the end pairs with it by `host_op_id` and reuses its `op_id`, tool
//!   and agent.
//! - **One-shot** (older hosts, and an end whose start was never seen): one post after
//!   the tool finished; `op_started` and `op_ended` go out back to back.
//!
//! `agent_id` is the host's record of which agent called (coordinator or worker), never
//! taken from tool arguments. `focus` passes `op_focus::sanitize_host`.

use crate::events::{now_ms, EventBus, OpEnded, OpStarted};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Started host ops waiting for their end. Bounded: a host that never ends one (it
/// crashed, or an older build mixed forms) cannot grow it.
const MAX_OPEN: usize = 256;

/// Started host ops waiting for their end, per event bus.
pub(crate) type OpenHostOps = std::sync::Arc<Mutex<VecDeque<Open>>>;

#[derive(Debug, Clone)]
pub(crate) struct Open {
    host_op_id: String,
    op_id: String,
    tool: String,
    agent_id: Option<String>,
    t0: u64,
}

fn text(payload: &Value, key: &str, max: usize) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(max).collect())
}

fn take_open(bus: &EventBus, host_op_id: &str) -> Option<Open> {
    let mut open = bus.host_ops.lock().ok()?;
    let i = open.iter().position(|o| o.host_op_id == host_op_id)?;
    open.remove(i)
}

/// Emit the op events one `/events/host_op` body asks for.
pub fn handle(bus: &EventBus, payload: &Value) {
    let tool = text(payload, "tool", 128).unwrap_or_else(|| "host_op".into());
    let args_summary = text(payload, "args_summary", 512).unwrap_or_else(|| "-".into());
    let agent_id = text(payload, "agent_id", 128);
    let focus = crate::op_focus::sanitize_host(payload.get("focus"));
    let host_op_id = text(payload, "host_op_id", 128);
    let phase = payload.get("phase").and_then(Value::as_str);

    if phase == Some("started") {
        if let Some(host_op_id) = host_op_id {
            let op_id = bus.next_op_id();
            let t0 = now_ms();
            bus.emit_started_with_focus(
                OpStarted {
                    op_id: op_id.clone(),
                    tool: tool.clone(),
                    args_summary,
                    target_pid: None,
                    press: None,
                    agent_id: agent_id.clone(),
                    t0_unix_ms: t0,
                },
                focus,
            );
            if let Ok(mut open) = bus.host_ops.lock() {
                if open.len() >= MAX_OPEN {
                    open.pop_front();
                }
                open.push_back(Open {
                    host_op_id,
                    op_id,
                    tool,
                    agent_id,
                    t0,
                });
            }
            return;
        }
    }

    let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
    let error = text(payload, "error", 2000);
    let status = if ok { "done" } else { "error" }.to_string();
    let started = (phase == Some("ended"))
        .then_some(host_op_id.as_deref())
        .flatten()
        .and_then(|id| take_open(bus, id));
    let (op_id, tool, agent_id, t0, start_focus) = match started {
        Some(open) => (open.op_id, open.tool, open.agent_id, open.t0, None),
        None => {
            // One-shot, or an end whose start this control never saw: both events now.
            let op_id = bus.next_op_id();
            let t0 = now_ms();
            bus.emit_started_with_focus(
                OpStarted {
                    op_id: op_id.clone(),
                    tool: tool.clone(),
                    args_summary,
                    target_pid: None,
                    press: None,
                    agent_id: agent_id.clone(),
                    t0_unix_ms: t0,
                },
                focus.clone(),
            );
            (op_id, tool, agent_id, t0, focus.clone())
        }
    };
    let now = now_ms();
    let duration_ms = payload
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| now.saturating_sub(t0));
    let t1 = if phase == Some("ended") {
        now
    } else {
        t0.saturating_add(duration_ms)
    };
    bus.emit_ended_with_focus(
        OpEnded {
            op_id,
            tool,
            status,
            duration_ms,
            press: None,
            stop_reason: None,
            error,
            target_pid: None,
            links: Vec::new(),
            agent_id,
            t1_unix_ms: t1,
        },
        focus.or(start_focus),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ops(bus: &EventBus) -> Vec<Value> {
        bus.recent_events()
            .into_iter()
            .filter(|e| matches!(e["type"].as_str(), Some("op_started" | "op_ended")))
            .collect()
    }

    #[test]
    fn a_phased_host_op_starts_before_it_ends() {
        let bus = EventBus::new();
        handle(
            &bus,
            &json!({
                "phase": "started", "host_op_id": "h-test-1", "tool": "exec_build",
                "args_summary": "kind=build", "agent_id": "w-debugger-1",
                "focus": { "path": "src/main.c" },
            }),
        );
        let after_start = ops(&bus);
        assert_eq!(after_start.len(), 1, "{after_start:?}");
        let s = &after_start[0];
        assert_eq!(s["type"], "op_started");
        assert_eq!(s["tool"], "exec_build");
        assert_eq!(s["agent_id"], "w-debugger-1");
        assert_eq!(s["focus"]["path"], "src/main.c");
        handle(
            &bus,
            &json!({
                "phase": "ended", "host_op_id": "h-test-1", "tool": "exec_build",
                "ok": false, "error": "exit 2", "duration_ms": 1500,
            }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 2, "{all:?}");
        let e = &all[1];
        assert_eq!(e["type"], "op_ended");
        assert_eq!(e["op_id"], s["op_id"], "paired with its start");
        assert_eq!(e["tool"], "exec_build");
        assert_eq!(e["agent_id"], "w-debugger-1");
        assert_eq!(e["status"], "error");
        assert_eq!(e["duration_ms"], 1500);
        // Ended once: a repeated end is a one-shot of its own, not a second end of it.
        handle(
            &bus,
            &json!({ "phase": "ended", "host_op_id": "h-test-1", "tool": "exec_build" }),
        );
        let again = ops(&bus);
        assert_eq!(again.len(), 4);
        assert_ne!(again[3]["op_id"], s["op_id"]);
    }

    #[test]
    fn the_one_shot_form_still_works() {
        let bus = EventBus::new();
        handle(
            &bus,
            &json!({ "tool": "workspace_read", "args_summary": "path=src/a.rs", "ok": true, "duration_ms": 3 }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0]["type"], "op_started");
        assert_eq!(all[1]["type"], "op_ended");
        assert_eq!(all[0]["op_id"], all[1]["op_id"]);
        assert_eq!(all[1]["status"], "done");
        assert!(all[0].get("agent_id").is_none());
        assert!(all[0].get("focus").is_none());
        // An end whose start this control never saw shows both too.
        handle(
            &bus,
            &json!({ "phase": "ended", "host_op_id": "h-unknown", "tool": "sweep", "agent_id": "a" }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 4);
        assert_eq!(all[2]["op_id"], all[3]["op_id"]);
        assert_eq!(all[3]["agent_id"], "a");
    }

    #[test]
    fn open_host_ops_are_bounded() {
        let bus = EventBus::new();
        for i in 0..(MAX_OPEN + 10) {
            handle(
                &bus,
                &json!({ "phase": "started", "host_op_id": format!("h-bound-{i}"), "tool": "t" }),
            );
        }
        let open = bus.host_ops.lock().unwrap();
        assert!(open.len() <= MAX_OPEN);
        assert!(!open.iter().any(|o| o.host_op_id == "h-bound-0"));
    }
}
