// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory guards enforced (#503): guarded writes refused, value checks at stops.

use super::*;
use crate::ir::{ConstraintSource, EdgeKind, MemoryConstraintSpec};
use crate::memory::ledger::{MemOpKind, OpsQuery};

/// `g_q` breaks `count <= cap` and `g_mode` leaves `{1, 2}` between checkpoints 2 and 3,
/// and both are restored by 4. Then the program re-execs itself, stops at checkpoint 10
/// and exits.
const GUARDS_FIXTURE: &str = r#"#include <unistd.h>

struct secret {
    unsigned char before[8];
    unsigned char key[16];
    unsigned char after[8];
};
struct secret g_sec = {
    {0},
    {0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
     0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xf0, 0x01},
    {0},
};
struct queue {
    unsigned count;
    unsigned cap;
};
struct queue g_q = {1, 4};
int g_mode = 1;

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(int argc, char **argv) {
    if (argc > 1) {
        checkpoint(10);
        return 0;
    }
    checkpoint(1);
    g_q.count = 3;
    checkpoint(2);
    g_q.count = 9;
    g_mode = 5;
    checkpoint(3);
    g_q.count = 2;
    g_mode = 1;
    checkpoint(4);
    char *again[] = {argv[0], "again", 0};
    execv("/proc/self/exe", again);
    return 1;
}
"#;

async fn stop_at(state: &Arc<Mutex<AppState>>, n: i64) -> Value {
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"].as_i64(), Some(n), "stop {n}: {stop}");
    stop["stop_reason"].clone()
}

async fn addr_of(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let found = tool(state, "lookup_symbol", json!({ "query": name })).await;
    found["addr"]
        .as_u64()
        .unwrap_or_else(|| panic!("{name}: {found}"))
}

/// A person's guard, as `POST /api/constraints` makes it (project `p1`).
async fn human_guard(
    state: &Arc<Mutex<AppState>>,
    key: &str,
    pid: i64,
    addr: u64,
    len: u64,
    rule: &str,
    expr: Option<String>,
) -> String {
    let spec = MemoryConstraintSpec {
        target_id: format!("pid:{pid}"),
        addr,
        len,
        rule: rule.into(),
        expr,
        region: None,
    };
    let mut app = state.lock().await;
    app.session
        .ir
        .apply_constraint_with_memory(
            key,
            "contract",
            key,
            None,
            None,
            Some(&spec),
            ConstraintSource::Human,
            Some("p1"),
        )
        .unwrap()
        .0
}

/// The guard error of a refused call: its structured `data`.
async fn refused(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> Value {
    let err = call_tool(name, args.clone(), state)
        .await
        .expect_err(&format!("{name} {args} must be refused"));
    let guarded = err
        .downcast_ref::<crate::debug::GuardedWrite>()
        .unwrap_or_else(|| panic!("{name} {args}: not a guarded refusal: {err:#}"));
    assert!(
        guarded.message.starts_with("guarded:"),
        "{}",
        guarded.message
    );
    guarded.data.clone()
}

async fn writes_in_ledger(state: &Arc<Mutex<AppState>>, pid: i64) -> usize {
    let app = state.lock().await;
    app.session
        .memory_view()
        .ledger()
        .query(&OpsQuery {
            pid: Some(pid as i32),
            addr_range: None,
            kind: Some(MemOpKind::Write),
            turn_id: None,
            since_seq: None,
            since_op_id: None,
            limit: 100,
        })
        .total_matched
}

fn rows<'a>(stop: &'a Value, list: &str) -> &'a Vec<Value> {
    stop[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list}: {stop}"))
}

// #503: a person's `no_agent_write` guard refuses `write_memory` into the range (nothing
// written, nothing in the ledger) while writes next to it go through; the agent's own
// guard binds it too and it cannot overwrite or drop either; Petard's int3 in guarded
// code is allowed and listed; an invariant and a value_in guard the program breaks
// between two stops appear in the second stop's `guard_violations` (and on the IR) and
// go away once restored; an exec and the exit make the guards stale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_refuse_writes_and_report_invariant_violations() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-guards", "guards", GUARDS_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "guards", "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;

    let sec = addr_of(&state, "g_sec").await;
    let key = sec + 8;
    let q = addr_of(&state, "g_q").await;
    let mode = addr_of(&state, "g_mode").await;
    let code = addr_of(&state, "checkpoint").await;
    let key_guard = human_guard(&state, "key", pid, key, 16, "no_agent_write", None).await;
    let code_guard = human_guard(&state, "code", pid, code, 8, "no_agent_write", None).await;
    let bound = human_guard(
        &state,
        "q-bound",
        pid,
        q,
        8,
        "invariant",
        Some(format!("*(u32)0x{q:x} <= *(u32)0x{:x}", q + 4)),
    )
    .await;
    let modes = human_guard(
        &state,
        "modes",
        pid,
        mode,
        4,
        "value_in",
        Some("1, 2".into()),
    )
    .await;
    // The agent fences `after` for itself.
    let fence = tool(
        &state,
        "apply_constraint",
        json!({
            "key": "fence",
            "text": "Leave g_sec.after alone",
            "memory": {
                "target_id": format!("pid:{pid}"),
                "addr": sec + 24,
                "len": 8,
                "rule": "no_agent_write",
            },
        }),
    )
    .await;
    let fence = fence["node_id"].as_str().unwrap().to_string();

    // Into the key, straddling its first byte, by field: refused, naming the guard.
    let before = tool(&state, "read_memory", json!({ "addr": key, "len": 16 })).await;
    let data = refused(
        &state,
        "write_memory",
        json!({ "addr": key + 4, "data": "ff" }),
    )
    .await;
    assert_eq!(data["error"], "guarded", "{data}");
    assert_eq!(data["guard_id"], key_guard.as_str(), "{data}");
    assert_eq!(data["key"], "key", "{data}");
    assert_eq!(data["author"], "human", "{data}");
    assert_eq!(data["rule"], "no_agent_write", "{data}");
    assert_eq!(data["range"]["addr_hex"], format!("0x{key:x}"), "{data}");
    assert_eq!(data["range"]["len"], 16, "{data}");
    assert_eq!(
        data["write"]["addr_hex"],
        format!("0x{:x}", key + 4),
        "{data}"
    );
    let data = refused(
        &state,
        "write_memory",
        json!({ "addr": key - 1, "data": "0000" }),
    )
    .await;
    assert_eq!(data["key"], "key", "{data}");
    let data = refused(
        &state,
        "write_memory",
        json!({ "addr": sec + 24, "data": "01" }),
    )
    .await;
    assert_eq!(data["guard_id"], fence.as_str(), "{data}");
    assert_eq!(data["author"], "agent", "{data}");
    let after = tool(&state, "read_memory", json!({ "addr": key, "len": 16 })).await;
    assert_eq!(
        after["data_hex"], before["data_hex"],
        "the key is untouched"
    );
    assert_eq!(
        writes_in_ledger(&state, pid).await,
        0,
        "nothing reached the ledger"
    );

    // Right next to both guards: allowed.
    tool(
        &state,
        "write_memory",
        json!({ "addr": key - 1, "data": "07" }),
    )
    .await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": sec + 32, "data": "00" }),
    )
    .await;
    assert_eq!(writes_in_ledger(&state, pid).await, 2);

    // The agent can neither overwrite the person's guard nor drop or move its own.
    let err = call_tool(
        "apply_constraint",
        json!({ "key": "key", "text": "mine now" }),
        &state,
    )
    .await
    .expect_err("a person's guard");
    assert!(
        format!("{err:#}").contains("written by a person"),
        "{err:#}"
    );
    for memory in [
        Value::Null,
        json!({ "target_id": format!("pid:{pid}"), "addr": sec + 40, "len": 8, "rule": "no_agent_write" }),
    ] {
        let err = call_tool(
            "apply_constraint",
            json!({ "key": "fence", "text": "moved", "memory": memory }),
            &state,
        )
        .await
        .expect_err("the agent's own guard");
        assert!(format!("{err:#}").contains("memory guard"), "{err:#}");
    }

    // Petard's int3 on `checkpoint` sits in the guarded code: allowed, and listed.
    let listed = tool(
        &state,
        "list_memory_guards",
        json!({ "target": format!("pid:{pid}") }),
    )
    .await;
    assert_eq!(listed["count"], 5, "{listed}");
    let code_row = listed["guards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == code_guard.as_str())
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(
        code_row["petard_int3_sites"][0]["breakpoint"], bp["id"],
        "{listed}"
    );

    // Checkpoint 2: both value guards hold.
    let second = stop_at(&state, 2).await;
    assert!(second.get("guard_violations").is_none(), "{second}");
    assert!(second.get("guard_errors").is_none(), "{second}");

    // Checkpoint 3: count 9 > cap 4, and mode 5.
    let third = stop_at(&state, 3).await;
    let violations = rows(&third, "guard_violations");
    assert_eq!(violations.len(), 2, "{third}");
    let inv = violations
        .iter()
        .find(|v| v["guard_id"] == bound.as_str())
        .unwrap_or_else(|| panic!("{third}"));
    assert_eq!(inv["rule"], "invariant", "{third}");
    assert_eq!(inv["key"], "q-bound", "{third}");
    assert_eq!(inv["value"], 0, "{third}");
    assert_eq!(inv["observed_hex"], "0900000004000000", "{third}");
    let vin = violations
        .iter()
        .find(|v| v["guard_id"] == modes.as_str())
        .unwrap_or_else(|| panic!("{third}"));
    assert_eq!(vin["observed"], 5, "{third}");
    assert_eq!(vin["expected"], json!([1, 2]), "{third}");
    {
        let app = state.lock().await;
        let process = app.session.ir.process_node_id().unwrap();
        let edge = app
            .session
            .ir
            .edges
            .values()
            .find(|e| e.kind == EdgeKind::Violates && e.from == bound)
            .unwrap_or_else(|| panic!("no violates edge from {bound}"));
        assert_eq!(edge.to, process);
        assert_eq!(edge.props["rule"], "invariant");
    }

    // Checkpoint 4: restored, nothing to report.
    let fourth = stop_at(&state, 4).await;
    assert!(fourth.get("guard_violations").is_none(), "{fourth}");

    // The re-exec: every guard of the pid goes stale; no_agent_write still refuses.
    let tenth = stop_at(&state, 10).await;
    let stale = rows(&tenth, "guards_stale");
    assert_eq!(stale.len(), 5, "{tenth}");
    assert!(stale.iter().all(|g| g["reason"] == "exec"), "{tenth}");
    assert!(tenth.get("guard_violations").is_none(), "{tenth}");
    let data = refused(&state, "write_memory", json!({ "addr": key, "data": "00" })).await;
    assert_eq!(data["stale"], "exec", "{data}");
    let listed = tool(&state, "list_memory_guards", json!({})).await;
    assert!(
        listed["guards"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| g["stale"] == "exec"),
        "{listed}"
    );

    // The exit: stale for good, said once more.
    let exited = cont(&state).await;
    assert_eq!(exited["stop_reason"]["kind"], "exited", "{exited}");
    let stale = rows(&exited["stop_reason"], "guards_stale");
    assert_eq!(stale.len(), 5, "{exited}");
    assert!(stale.iter().all(|g| g["reason"] == "exited"), "{exited}");
    let listed = tool(&state, "list_memory_guards", json!({})).await;
    assert!(
        listed["guards"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| g["stale"] == "exited"),
        "{listed}"
    );
}
