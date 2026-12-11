// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `POST /events/host_op`: op events for tools petard-host runs itself (`workspace_*`,
//! `exec_build`, `facts_read`, external MCP tools, ...), which never reach control's MCP.
//! A host route: with `PETARD_HOST_TOKEN` set it needs the host token like the other
//! `/events/*` posts (`crate::host_routes`), so a debugged program on the same loopback
//! cannot post ops as an agent.
//!
//! Two forms:
//! - **Phased (#855):** `{phase: "started", host_op_id, tool, args_summary, agent_id,
//!   focus}` before the tool runs, then `{phase: "ended", host_op_id, agent_id, ok,
//!   error, duration_ms, focus}` after. `op_started` goes out at once, so a long build
//!   shows while it runs. The end pairs with the open op of the same `host_op_id` *and*
//!   `agent_id`, and reuses its `op_id`, tool and agent. A start whose id is already
//!   open is refused (409).
//! - **One-shot** (older hosts, human-started builds, and an end that pairs with no open
//!   op): one post after the tool finished; `op_started` and `op_ended` go out back to
//!   back.
//!
//! `agent_id` is the host's record of which agent called (coordinator or worker), never
//! taken from tool arguments. Text is cleaned of hidden characters and bounded; `error`
//! shows no free text, only the fixed form of `text_guard::error_form` (the host's when
//! it checks out, else one made here, #887); `focus` passes `op_focus::sanitize_host`.

use crate::events::{now_ms, EventBus, OpEnded, OpStarted};
use crate::text_guard::{checked_error_form, clean_text};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Started host ops waiting for their end. Bounded: a host that never ends one (it
/// crashed, or an older build mixed forms) cannot grow it. The oldest goes first, with
/// an `op_ended` of status `evicted`.
const MAX_OPEN: usize = 256;

/// The longest `error` an op event shows.
#[cfg(test)]
const MAX_ERROR: usize = 200;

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

/// Why a post was refused.
pub const DUPLICATE_ID: &str = "duplicate_host_op_id";

fn text(payload: &Value, key: &str, max: usize) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(|s| clean_text(s, max))
        .filter(|s| !s.is_empty())
}

/// The open op `host_op_id` of `agent_id`, taken out of the table.
fn take_open(bus: &EventBus, host_op_id: &str, agent_id: Option<&str>) -> Option<Open> {
    let mut open = bus.host_ops.lock().ok()?;
    let i = open
        .iter()
        .position(|o| o.host_op_id == host_op_id && o.agent_id.as_deref() == agent_id)?;
    open.remove(i)
}

fn end_event(
    open: Open,
    status: &str,
    error: Option<String>,
    focus: Option<Value>,
) -> (OpEnded, Option<Value>) {
    let now = now_ms();
    (
        OpEnded {
            op_id: open.op_id,
            tool: open.tool,
            status: status.into(),
            duration_ms: now.saturating_sub(open.t0),
            press: None,
            stop_reason: None,
            error,
            target_pid: None,
            links: Vec::new(),
            agent_id: open.agent_id,
            t1_unix_ms: now,
        },
        focus,
    )
}

/// Emit the op events one `/events/host_op` body asks for. `Err` names why it was
/// refused (`DUPLICATE_ID`).
pub fn handle(bus: &EventBus, payload: &Value) -> Result<(), &'static str> {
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
            let evicted = {
                let Ok(mut open) = bus.host_ops.lock() else {
                    return Ok(());
                };
                if open.iter().any(|o| o.host_op_id == host_op_id) {
                    return Err(DUPLICATE_ID);
                }
                let evicted = (open.len() >= MAX_OPEN).then(|| open.pop_front()).flatten();
                open.push_back(Open {
                    host_op_id,
                    op_id: op_id.clone(),
                    tool: tool.clone(),
                    agent_id: agent_id.clone(),
                    t0,
                });
                evicted
            };
            if let Some(old) = evicted {
                let (ended, f) = end_event(
                    old,
                    "evicted",
                    Some(format!(
                        "more than {MAX_OPEN} host ops open; no end will show"
                    )),
                    None,
                );
                bus.emit_ended_with_focus(ended, f);
            }
            bus.emit_started_with_focus(
                OpStarted {
                    op_id,
                    tool,
                    args_summary,
                    target_pid: None,
                    press: None,
                    agent_id,
                    t0_unix_ms: t0,
                },
                focus,
            );
            return Ok(());
        }
    }

    let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
    let error = payload
        .get("error")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        // Control's own check of the host's form (#887): the host is not trusted alone.
        .map(|e| checked_error_form(tool.starts_with("mcp__"), e));
    let status = if ok { "done" } else { "error" };
    let started = (phase == Some("ended"))
        .then_some(host_op_id.as_deref())
        .flatten()
        .and_then(|id| take_open(bus, id, agent_id.as_deref()));
    if let Some(open) = started {
        let duration_ms = payload.get("duration_ms").and_then(Value::as_u64);
        let (mut ended, f) = end_event(open, status, error, focus);
        if let Some(d) = duration_ms {
            ended.duration_ms = d;
        }
        bus.emit_ended_with_focus(ended, f);
        return Ok(());
    }
    // One-shot, or an end that pairs with no open op: both events now.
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
    let duration_ms = payload
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    bus.emit_ended_with_focus(
        OpEnded {
            op_id,
            tool,
            status: status.into(),
            duration_ms,
            press: None,
            stop_reason: None,
            error,
            target_pid: None,
            links: Vec::new(),
            agent_id,
            t1_unix_ms: t0.saturating_add(duration_ms),
        },
        focus,
    );
    Ok(())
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

    fn post(bus: &EventBus, v: Value) {
        handle(bus, &v).expect("accepted");
    }

    #[test]
    fn a_phased_host_op_starts_before_it_ends() {
        let bus = EventBus::new();
        post(
            &bus,
            json!({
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
        post(
            &bus,
            json!({
                "phase": "ended", "host_op_id": "h-test-1", "tool": "exec_build",
                "agent_id": "w-debugger-1", "ok": false, "error": "exit 2", "duration_ms": 1500,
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
        // The fixed form of a host-local error (#887).
        assert_eq!(e["error"], "tool error: exit; exit 2 (6 chars)");
        assert_eq!(e["duration_ms"], 1500);
        // Ended once: a repeated end is a one-shot of its own, not a second end of it.
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": "h-test-1", "tool": "exec_build", "agent_id": "w-debugger-1" }),
        );
        let again = ops(&bus);
        assert_eq!(again.len(), 4);
        assert_ne!(again[3]["op_id"], s["op_id"]);
    }

    #[test]
    fn the_one_shot_form_still_works() {
        let bus = EventBus::new();
        post(
            &bus,
            json!({ "tool": "workspace_read", "args_summary": "path=src/a.rs", "ok": true, "duration_ms": 3 }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0]["type"], "op_started");
        assert_eq!(all[1]["type"], "op_ended");
        assert_eq!(all[0]["op_id"], all[1]["op_id"]);
        assert_eq!(all[1]["status"], "done");
        assert_eq!(all[1]["duration_ms"], 3);
        assert!(all[0].get("agent_id").is_none());
        assert!(all[0].get("focus").is_none());
        // An end that pairs with no open op shows both too.
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": "h-unknown", "tool": "sweep", "agent_id": "a" }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 4);
        assert_eq!(all[2]["op_id"], all[3]["op_id"]);
        assert_eq!(all[3]["agent_id"], "a");
    }

    /// An end from another agent cannot close an open op: the real end still pairs.
    #[test]
    fn an_end_from_another_agent_does_not_close_the_op() {
        let bus = EventBus::new();
        post(
            &bus,
            json!({ "phase": "started", "host_op_id": "h-42", "tool": "exec_build", "agent_id": "w-debugger-1" }),
        );
        let start_id = ops(&bus)[0]["op_id"].clone();
        // Same id, another agent; and same id, no agent.
        for forged in [json!("evil"), Value::Null] {
            post(
                &bus,
                json!({ "phase": "ended", "host_op_id": "h-42", "tool": "x", "ok": false,
                        "error": "forged: build failed", "agent_id": forged }),
            );
        }
        let all = ops(&bus);
        assert!(
            all.iter()
                .filter(|e| e["type"] == "op_ended")
                .all(|e| e["op_id"] != start_id),
            "{all:?}"
        );
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": "h-42", "tool": "exec_build", "ok": true, "agent_id": "w-debugger-1" }),
        );
        let all = ops(&bus);
        let real: Vec<&Value> = all
            .iter()
            .filter(|e| e["type"] == "op_ended" && e["op_id"] == start_id)
            .collect();
        assert_eq!(real.len(), 1, "{all:?}");
        assert_eq!(real[0]["status"], "done");
        assert_eq!(real[0]["tool"], "exec_build");
        assert_eq!(real[0]["agent_id"], "w-debugger-1");
    }

    #[test]
    fn a_start_with_an_open_id_is_refused() {
        let bus = EventBus::new();
        post(
            &bus,
            json!({ "phase": "started", "host_op_id": "dup", "tool": "a", "agent_id": "agentA" }),
        );
        for agent in ["agentB", "agentA"] {
            let r = handle(
                &bus,
                &json!({ "phase": "started", "host_op_id": "dup", "tool": "b", "agent_id": agent }),
            );
            assert_eq!(r, Err(DUPLICATE_ID), "{agent}");
        }
        assert_eq!(ops(&bus).len(), 1, "a refused start emits nothing");
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": "dup", "tool": "a", "agent_id": "agentA" }),
        );
        let all = ops(&bus);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[1]["op_id"], all[0]["op_id"]);
        // Ended, the id is free again.
        post(
            &bus,
            json!({ "phase": "started", "host_op_id": "dup", "tool": "c", "agent_id": "agentB" }),
        );
    }

    #[test]
    fn open_host_ops_are_bounded_and_evictions_end() {
        let bus = EventBus::new();
        let n = MAX_OPEN + 10;
        for i in 0..n {
            post(
                &bus,
                json!({ "phase": "started", "host_op_id": format!("h-bound-{i}"), "tool": "t", "agent_id": "a" }),
            );
        }
        {
            let open = bus.host_ops.lock().unwrap();
            assert_eq!(open.len(), MAX_OPEN);
            assert!(!open.iter().any(|o| o.host_op_id == "h-bound-0"));
            assert!(open
                .iter()
                .any(|o| o.host_op_id == format!("h-bound-{}", n - 1)));
        }
        let all = ops(&bus);
        let evicted: Vec<&Value> = all.iter().filter(|e| e["status"] == "evicted").collect();
        assert_eq!(evicted.len(), 10, "one evicted end per op pushed out");
        // The first ten started (op ids count from 1) went first, oldest first.
        assert_eq!(evicted[0]["op_id"], "op-0001");
        assert_eq!(evicted[9]["op_id"], "op-0010");
        assert_eq!(evicted[0]["agent_id"], "a");
        // An evicted op's late end is a one-shot; a kept one's pairs.
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": "h-bound-0", "tool": "t", "agent_id": "a" }),
        );
        post(
            &bus,
            json!({ "phase": "ended", "host_op_id": format!("h-bound-{}", n - 1), "tool": "t", "agent_id": "a" }),
        );
        assert_eq!(bus.host_ops.lock().unwrap().len(), MAX_OPEN - 1);
    }

    #[test]
    fn text_is_cleaned_bounded_and_errors_redacted() {
        let bus = EventBus::new();
        let fake = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        post(
            &bus,
            json!({
                "phase": "started", "host_op_id": "y".repeat(10_000), "tool": "t\u{202e}".repeat(10_000),
                "args_summary": "s\u{1b}[31m".repeat(100_000), "agent_id": "a".repeat(10_000),
            }),
        );
        let s = &ops(&bus)[0];
        assert!(s["tool"].as_str().unwrap().chars().count() <= 131, "{s}");
        assert!(!s["tool"].as_str().unwrap().contains('\u{202e}'));
        assert!(s["args_summary"].as_str().unwrap().chars().count() <= 515);
        assert!(!s["args_summary"].as_str().unwrap().contains('\u{1b}'));
        assert!(s["agent_id"].as_str().unwrap().chars().count() <= 131);
        let bus = EventBus::new();
        post(
            &bus,
            json!({
                "tool": "mcp__gh__issue", "ok": false,
                "error": format!("401: bad credentials for token {fake}\n{}", "x ".repeat(2000)),
            }),
        );
        let e = &ops(&bus)[1];
        let err = e["error"].as_str().unwrap();
        assert!(!err.contains(&fake), "{err}");
        // Control makes its own fixed form of free text (#887).
        assert!(err.starts_with("external tool error 401 ("), "{err}");
        assert!(err.chars().count() <= MAX_ERROR + 3, "{err}");
        assert!(!err.contains('\n'));
    }

    /// #887 item 2: the host's error form passes when every part checks out; anything
    /// else, a forged form too, is made into one here.
    #[test]
    fn host_errors_are_checked_forms() {
        let s = format!("hunter{}pw", 2);
        for (tool, error, want) in [
            (
                "exec_build",
                "tool error: cc failed; exit 1; at src/a.c:3 (48 chars)".to_string(),
                "tool error: cc failed; exit 1; at src/a.c:3 (48 chars)".to_string(),
            ),
            (
                "mcp__gh__issue",
                "external tool error 503: Service Unavailable (23 chars)".into(),
                "external tool error 503: Service Unavailable (23 chars)".into(),
            ),
            (
                "exec_build",
                format!("tool error: password {s} (9 chars)"),
                "tool error: tool error (40 chars)".into(),
            ),
            (
                "exec_build",
                format!("auth_key {s} in src/a.rs:3:1 (exit 2)"),
                "tool error; exit 2; at src/a.rs:3:1 (43 chars)".into(),
            ),
            (
                "mcp__gh__issue",
                // A local form for an external tool: made again, without the place.
                format!("tool error; at src/{s}.rs:1 (1 chars)"),
                "external tool error: tool error (43 chars)".into(),
            ),
        ] {
            let bus = EventBus::new();
            post(
                &bus,
                json!({ "tool": tool, "ok": false, "error": error, "agent_id": "a" }),
            );
            let e = &ops(&bus)[1];
            assert_eq!(e["error"], want.as_str(), "{error}");
        }
    }
}
