// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `focus` on op events (#855): where a memory read, a breakpoint and a stop point, so a
//! follower needs no `args_summary` parsing.

use super::*;

/// `focus_fx`: `marker` holds a known value; `argv[1] == "fault"` stores to NULL+0x10.
const FOCUS_FIXTURE: &str = r#"#include <string.h>
volatile unsigned long marker = 0x5ec2e75ec2e7f0cdUL;
struct rec { long a, b; int c; };
__attribute__((noinline)) void touch(void) { marker++; }
__attribute__((noinline)) void store(struct rec *r) { r->c = 1; }
int main(int argc, char **argv) {
    touch();
    if (argc > 1 && !strcmp(argv[1], "fault")) store(0);
    return 0;
}
"#;

/// The last `op_started` and `op_ended` of `tool`.
async fn op_events(state: &Arc<Mutex<AppState>>, tool: &str) -> (Value, Value) {
    let app = state.lock().await;
    let events = app.events.recent_events();
    let of = |kind: &str| {
        events
            .iter()
            .rev()
            .find(|e| e["type"] == kind && e["tool"] == tool)
            .cloned()
            .unwrap_or_else(|| panic!("no {kind} for {tool}"))
    };
    let (s, e) = (of("op_started"), of("op_ended"));
    assert_eq!(s["op_id"], e["op_id"], "{s} {e}");
    (s, e)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn op_events_carry_focus_for_memory_breakpoints_and_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-855-focus",
        "focus_fx",
        FOCUS_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "focus_fx" })).await;

    // set_breakpoint: the breakpoint id and its IR node on the end.
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "touch" })).await;
    let bp_id = bp["id"].as_u64().expect("breakpoint id");
    let (s, e) = op_events(&state, "set_breakpoint").await;
    assert!(s.get("focus").is_none(), "a symbol is no address yet: {s}");
    assert_eq!(e["focus"]["breakpoint_id"], bp_id, "{e}");
    let node = e["focus"]["ir_node_id"]
        .as_str()
        .expect("ir_node_id")
        .to_string();
    {
        let app = state.lock().await;
        let n = &app.session.ir.nodes[&node];
        assert_eq!(n.props["runtime_id"], bp_id, "{node}");
    }

    // continue to it: pc, tid, the breakpoint and its node.
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let (_, e) = op_events(&state, "continue").await;
    let f = &e["focus"];
    assert_eq!(f["breakpoint_id"], bp_id, "{e}");
    assert_eq!(f["ir_node_id"], node.as_str(), "{e}");
    assert_eq!(f["pc"], stop["stop_reason"]["pc"], "{e}");
    assert_eq!(
        f["pc_hex"].as_str(),
        Some(format!("0x{:x}", f["pc"].as_u64().unwrap()).as_str())
    );
    assert_eq!(f["tid"], stop["stop_reason"]["tid"], "{e}");
    assert!(f.get("fault_addr").is_none(), "{e}");

    // read_memory: addr and len from the arguments at the start; never the bytes.
    let addr = symbol_addr(&state, "marker").await;
    let read = tool(
        &state,
        "read_memory",
        json!({ "addr": format!("0x{addr:x}"), "len": 8 }),
    )
    .await;
    let (s, e) = op_events(&state, "read_memory").await;
    for ev in [&s, &e] {
        assert_eq!(ev["focus"]["addr"], addr, "{ev}");
        assert_eq!(ev["focus"]["addr_hex"], format!("0x{addr:x}"), "{ev}");
        assert_eq!(ev["focus"]["len"], 8, "{ev}");
    }
    let data = read["data_hex"].as_str().expect("data_hex");
    assert!(
        !e.to_string().contains(data),
        "the bytes stay out of events: {e}"
    );

    // A tool with nothing to point at has no focus.
    tool(&state, "get_regs", json!({})).await;
    let (s, e) = op_events(&state, "get_regs").await;
    assert!(
        s.get("focus").is_none() && e.get("focus").is_none(),
        "{s} {e}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_stop_focuses_the_faulting_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-855-fault",
        "focus_fx",
        FOCUS_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(
        &state,
        "launch",
        json!({ "binary": "focus_fx", "args": ["fault"] }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let (_, e) = op_events(&state, "continue").await;
    let f = &e["focus"];
    assert_eq!(f["fault_addr"], 0x10, "{e}");
    assert_eq!(f["fault_addr_hex"], "0x10", "{e}");
    assert_eq!(f["pc"], stop["stop_reason"]["pc"], "{e}");
    assert_eq!(f["tid"], stop["stop_reason"]["tid"], "{e}");
    assert!(f.get("breakpoint_id").is_none(), "{e}");
}
