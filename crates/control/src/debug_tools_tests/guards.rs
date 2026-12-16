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
pub(super) async fn human_guard(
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
    let id = app
        .session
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
        .0;
    app.session.guard_applied(&id);
    id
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

/// `g_open` is unguarded data the program writes between checkpoints 1 and 2; `g_q`
/// breaks `count == 1` from the start. Three checkpoints, then the exit.
const BYPASS_FIXTURE: &str = r#"unsigned char g_key[16] = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16};
unsigned char g_open[16];
struct queue {
    unsigned count;
    unsigned cap;
};
struct queue g_q = {9, 4};

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(void) {
    checkpoint(1);
    g_open[0] = 0x55;
    checkpoint(2);
    checkpoint(3);
    checkpoint(4);
    return 0;
}
"#;

/// An agent guard over MCP, as `apply_constraint` makes it.
async fn agent_guard(
    state: &Arc<Mutex<AppState>>,
    key: &str,
    pid: i64,
    addr: u64,
    len: u64,
    rule: &str,
    expr: Option<&str>,
) {
    let mut memory =
        json!({ "target_id": format!("pid:{pid}"), "addr": addr, "len": len, "rule": rule });
    if let Some(expr) = expr {
        memory["expr"] = expr.into();
    }
    tool(
        state,
        "apply_constraint",
        json!({ "key": key, "text": key, "memory": memory }),
    )
    .await;
}

fn keys_of(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .filter_map(|r| r["key"].as_str().map(str::to_string))
        .collect()
}

// #845, the tester's blockers at dba8ff0:
// 1. an int3 in guarded data is refused, and removing one from unguarded data the
//    program wrote since leaves the program's byte;
// 2. 32 agent invariants keyed before a person's value guard do not crowd it out;
// 6. `run_to` from the current pc keeps the guard errors of its internal step;
// 3. a person re-applying a guard key for the relaunched pid binds it again;
// 4. `restore_snapshot` keeps the agent's guard and the violation evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_hold_against_breakpoints_caps_reuse_and_restore() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-guards-845", "bypass", BYPASS_FIXTURE).await;
    let snap = tool(&state, "snapshot_sandbox", json!({ "id": "before-guards" })).await;
    assert!(snap.get("id").is_some() || snap.is_object(), "{snap}");
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "bypass", "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;
    let key = addr_of(&state, "g_key").await;
    let open = addr_of(&state, "g_open").await;
    let q = addr_of(&state, "g_q").await;
    human_guard(&state, "key", pid, key, 16, "no_agent_write", None).await;

    // 1. No int3 in guarded data; one in unguarded data never undoes the program.
    let data = refused(&state, "set_breakpoint", json!({ "addr": key + 4 })).await;
    assert_eq!(data["key"], "key", "{data}");
    assert!(
        data["why"]
            .as_str()
            .unwrap_or_default()
            .contains("not code"),
        "{data}"
    );
    let before = tool(&state, "read_memory", json!({ "addr": key, "len": 16 })).await;
    assert_eq!(
        before["data_hex"], "0102030405060708090a0b0c0d0e0f10",
        "{before}"
    );
    let data_bp = tool(&state, "set_breakpoint", json!({ "addr": open })).await;
    stop_at(&state, 2).await;
    let removed = tool(&state, "remove_breakpoint", json!({ "id": data_bp["id"] })).await;
    assert_eq!(
        removed["original_not_restored"]["found_hex"], "55",
        "{removed}"
    );
    let now = tool(&state, "read_memory", json!({ "addr": open, "len": 1 })).await;
    assert_eq!(now["data_hex"], "55", "the program's write stays: {now}");

    // 2. A person's value guard is checked before 32 of the agent's.
    for i in 0..32 {
        agent_guard(
            &state,
            &format!("a{i:02}"),
            pid,
            open + 8,
            4,
            "invariant",
            Some("1"),
        )
        .await;
    }
    human_guard(&state, "q-bound", pid, q, 4, "value_eq", Some("1".into())).await;
    let third = stop_at(&state, 3).await;
    let violated = keys_of(rows(&third, "guard_violations"));
    assert_eq!(violated, ["q-bound"], "{third}");

    // 6. A guard that cannot be evaluated is reported on the stop run_to hands back,
    // though its internal step off the current pc saw it first.
    human_guard(
        &state,
        "broken",
        pid,
        q,
        4,
        "invariant",
        Some("*(u32)0x8".into()),
    )
    .await;
    let ran = tool(&state, "run_to", json!({ "addr": "checkpoint" })).await;
    let errors = keys_of(rows(&ran["stop_reason"], "guard_errors"));
    assert_eq!(errors, ["broken"], "{ran}");

    // 3. The exit makes the guards stale; the person applies "key" again for the new
    // pid, and it binds that one.
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let relaunched = tool(
        &state,
        "launch",
        json!({ "binary": "bypass", "stop_at_exit": "never" }),
    )
    .await;
    let pid2 = relaunched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;
    human_guard(&state, "key", pid2, key, 16, "no_agent_write", None).await;
    human_guard(&state, "q-bound", pid2, q, 4, "value_eq", Some("1".into())).await;
    let data = refused(&state, "write_memory", json!({ "addr": key, "data": "00" })).await;
    assert_eq!(data["target_id"], format!("pid:{pid2}"), "{data}");
    assert!(data.get("stale").is_none(), "{data}");
    let second = stop_at(&state, 2).await;
    assert!(
        keys_of(rows(&second, "guard_violations")).contains(&"q-bound".to_string()),
        "{second}"
    );

    // 4. The agent's own guard and the violation evidence survive its rollback.
    agent_guard(&state, "mine", pid2, open, 8, "no_agent_write", None).await;
    tool(&state, "reset", json!({})).await;
    let restored = tool(&state, "restore_snapshot", json!({ "id": "before-guards" })).await;
    assert!(restored.is_object(), "{restored}");
    let listed = tool(&state, "list_memory_guards", json!({})).await;
    let keys = keys_of(listed["guards"].as_array().unwrap());
    for k in ["key", "q-bound", "mine", "a00"] {
        assert!(keys.contains(&k.to_string()), "{k} survives: {listed}");
    }
    let app = state.lock().await;
    let evidence = app
        .session
        .ir
        .edges
        .values()
        .filter(|e| e.kind == EdgeKind::Violates)
        .count();
    assert!(evidence >= 2, "violations kept: {evidence}");
}

/// Two `MAP_SHARED` views of one memfd page, and a `clone(CLONE_VM | SIGCHLD)` child
/// that shares the address space and waits to be killed.
const ALIAS_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

char *g_a;
char *g_b;
int g_child;
static char stack[65536];

static int child_fn(void *arg) {
    for (;;) pause();
    return 0;
}

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(void) {
    int fd = memfd_create("guarded", 0);
    ftruncate(fd, 4096);
    g_a = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    g_b = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    g_child = clone(child_fn, stack + sizeof stack, CLONE_VM | SIGCHLD, 0);
    usleep(100000);
    checkpoint(1);
    kill(g_child, SIGKILL);
    waitpid(g_child, 0, 0);
    return 0;
}
"#;

async fn ptr_at(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 })).await;
    let bytes = hex::decode(read["data_hex"].as_str().unwrap()).unwrap();
    u64::from_le_bytes(bytes.try_into().unwrap())
}

// #845, 5: a guard holds through an alias. The other `MAP_SHARED` view of the guarded
// memfd page is refused at the guarded file offsets (and not next to them), and so is a
// write through a `CLONE_VM` child attached on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_hold_through_shared_mappings_and_shared_address_spaces() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-guards-alias", "alias", ALIAS_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "alias", "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;
    let a = ptr_at(&state, "g_a").await;
    let b = ptr_at(&state, "g_b").await;
    let child = tool(
        &state,
        "read_memory",
        json!({ "addr": "g_child", "len": 4 }),
    )
    .await;
    let child = i64::from(u32::from_le_bytes(
        hex::decode(child["data_hex"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    ));
    assert!(child > 0, "clone failed");
    human_guard(&state, "page", pid, a, 16, "no_agent_write", None).await;

    // The other view of the same file pages.
    let data = refused(
        &state,
        "write_memory",
        json!({ "addr": b + 8, "data": "ff" }),
    )
    .await;
    assert_eq!(data["key"], "page", "{data}");
    assert!(
        data["via"]
            .as_str()
            .unwrap_or_default()
            .contains("same file pages"),
        "{data}"
    );
    tool(
        &state,
        "write_memory",
        json!({ "addr": b + 64, "data": "ff" }),
    )
    .await;
    let page = tool(&state, "read_memory", json!({ "addr": a, "len": 16 })).await;
    assert_eq!(page["data_hex"], "00".repeat(16), "{page}");

    // Through the child that shares the address space.
    tool(&state, "attach", json!({ "pid": child })).await;
    let data = refused(&state, "write_memory", json!({ "addr": a, "data": "ff" })).await;
    assert!(
        data["via"]
            .as_str()
            .unwrap_or_default()
            .contains("shares the address space")
            || data["via"]
                .as_str()
                .unwrap_or_default()
                .contains("cannot tell"),
        "{data}"
    );
    tool(&state, "detach", json!({})).await;
    tool(&state, "select_target", json!({ "pid": pid })).await;
    let page = tool(&state, "read_memory", json!({ "addr": a, "len": 16 })).await;
    assert_eq!(page["data_hex"], "00".repeat(16), "{page}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// RWX memory, a data page the program made executable, and a memfd mapped
/// `MAP_SHARED` and `MAP_PRIVATE` whose first private page the program copied on write
/// (its second it only read). `g_q` breaks `count == 1` throughout. `guarded_fn` runs
/// once before checkpoint 2, then three times after the program made its page RWX, then
/// checkpoint 3.
const FOLLOWUPS_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sys/mman.h>
#include <unistd.h>

unsigned char g_open[16];
char *g_rwx;
char *g_mx;
char *g_s;
char *g_p;
struct queue {
    unsigned count;
    unsigned cap;
};
struct queue g_q = {9, 4};

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

__attribute__((noinline)) int guarded_fn(int x) {
    __asm__ volatile("" : : "r"(x) : "memory");
    return x * 3 + 1;
}

int main(void) {
    g_rwx = mmap(0, 4096, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_mx = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_mx[0] = 1;
    mprotect(g_mx, 4096, PROT_READ | PROT_EXEC);
    int fd = memfd_create("cow", 0);
    ftruncate(fd, 8192);
    g_s = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    g_p = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    g_p[0] = 1;
    volatile char c = g_p[4096];
    (void)c;
    checkpoint(1);
    volatile int sum = guarded_fn(7);
    checkpoint(2);
    long pg = sysconf(_SC_PAGESIZE);
    mprotect((void *)((unsigned long)guarded_fn & ~(pg - 1)), pg,
             PROT_READ | PROT_WRITE | PROT_EXEC);
    for (int i = 0; i < 3; i++)
        sum += guarded_fn(i);
    checkpoint(3);
    return 0;
}
"#;

/// `FOLLOWUPS_FIXTURE` launched under `name` and stopped at checkpoint 1: its state, the
/// root to keep, its pid and the checkpoint breakpoint's id.
async fn followups_at_1(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf, i64, Value) {
    let (state, root) = pthread_state(name, "followups", FOLLOWUPS_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "followups", "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;
    (state, root, pid, bp["id"].clone())
}

/// Runs the followups fixture from checkpoint 2 to its exit.
async fn followups_exit(state: &Arc<Mutex<AppState>>, bp: Value) {
    tool(state, "remove_breakpoint", json!({ "id": bp })).await;
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

// #850, 1: a guard applied over a Petard int3 already planted in data warns of it; one
// over code holding Petard's int3 does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guard_over_a_planted_int3_in_data_warns() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root, pid, bp) = followups_at_1("debug-guards-850-int3").await;
    let open = addr_of(&state, "g_open").await;
    let data_bp = tool(&state, "set_breakpoint", json!({ "addr": open })).await;
    let applied = tool(
        &state,
        "apply_constraint",
        json!({
            "key": "open",
            "text": "open",
            "memory": { "target_id": format!("pid:{pid}"), "addr": open, "len": 16,
                        "rule": "no_agent_write" },
        }),
    )
    .await;
    assert_eq!(
        applied["petard_int3_in_data"][0]["breakpoint"], data_bp["id"],
        "{applied}"
    );
    assert!(applied["warning"].as_str().is_some(), "{applied}");
    tool(&state, "remove_breakpoint", json!({ "id": data_bp["id"] })).await;
    // A guard over code holding Petard's int3 does not warn.
    let checkpoint = addr_of(&state, "checkpoint").await;
    let code = tool(
        &state,
        "apply_constraint",
        json!({
            "key": "code",
            "text": "code",
            "memory": { "target_id": format!("pid:{pid}"), "addr": checkpoint, "len": 4,
                        "rule": "no_agent_write" },
        }),
    )
    .await;
    assert!(code.get("petard_int3_in_data").is_none(), "{code}");
    stop_at(&state, 2).await;
    followups_exit(&state, bp).await;
}

// #850, 2: RWX memory and a data page the program made executable are no code for an
// int3 in a guarded range.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_refuse_int3s_in_rwx_memory_and_data_made_executable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root, pid, bp) = followups_at_1("debug-guards-850-rwx").await;
    let rwx = ptr_at(&state, "g_rwx").await;
    let mx = ptr_at(&state, "g_mx").await;
    human_guard(&state, "rwx", pid, rwx, 16, "no_agent_write", None).await;
    human_guard(&state, "mx", pid, mx, 16, "no_agent_write", None).await;
    let data = refused(&state, "set_breakpoint", json!({ "addr": rwx + 4 })).await;
    assert_eq!(data["key"], "rwx", "{data}");
    assert!(
        data["why"]
            .as_str()
            .unwrap_or_default()
            .contains("writable and executable"),
        "{data}"
    );
    let data = refused(&state, "set_breakpoint", json!({ "addr": mx })).await;
    assert_eq!(data["key"], "mx", "{data}");
    assert!(
        data["why"]
            .as_str()
            .unwrap_or_default()
            .contains("no function symbol"),
        "{data}"
    );
    stop_at(&state, 2).await;
    followups_exit(&state, bp).await;
}

// #850, 3: a guarded `MAP_PRIVATE` view stays the file's even where the program copied
// it on write: it can drop its copy (`MADV_DONTNEED`, or unmap and map again) and read the
// file page again. So a write through the `MAP_SHARED` view is refused for the copied page
// as for the page only read, saying the guarded range is a private mapping of the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_refuse_writes_through_a_shared_view_of_a_private_guarded_mapping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root, pid, bp) = followups_at_1("debug-guards-850-cow").await;
    let s = ptr_at(&state, "g_s").await;
    let p = ptr_at(&state, "g_p").await;
    human_guard(&state, "cow", pid, p, 16, "no_agent_write", None).await;
    human_guard(&state, "read", pid, p + 4096, 16, "no_agent_write", None).await;
    for (key, at) in [("cow", s + 8), ("read", s + 4096 + 8)] {
        let data = refused(&state, "write_memory", json!({ "addr": at, "data": "ff" })).await;
        assert_eq!(data["key"], key, "{data}");
        let via = data["via"].as_str().unwrap_or_default();
        assert!(
            via.contains("same file pages")
                && via.contains("a private mapping of this file")
                && via.contains("a write through another view could reach it"),
            "{data}"
        );
        let shared = tool(&state, "read_memory", json!({ "addr": at, "len": 1 })).await;
        assert_eq!(shared["data_hex"], "00", "{shared}");
    }
    // Outside the guarded file offsets the shared view is written.
    tool(
        &state,
        "write_memory",
        json!({ "addr": s + 64, "data": "ff" }),
    )
    .await;
    stop_at(&state, 2).await;
    followups_exit(&state, bp).await;
}

// #850: an int3 allowed in guarded code is not put back by the step-off once the program
// made the page writable (`mprotect` RWX): the breakpoint is disabled, its original byte
// stays, and the next stop says so in `breakpoint_disabled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_do_not_replant_an_int3_in_code_made_writable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root, pid, bp) = followups_at_1("debug-guards-850-replant").await;
    let f = addr_of(&state, "guarded_fn").await;
    human_guard(&state, "fn", pid, f, 32, "no_agent_write", None).await;
    let fn_bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
    let rip = |v: &Value| v["regs"]["rip"].as_u64();
    // While the page is code, the step-off re-plants as usual.
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], fn_bp["id"], "{hit}");
    let second = stop_at(&state, 2).await;
    assert!(second.get("breakpoint_disabled").is_none(), "{second}");
    // Made RWX: one hit, then the step-off leaves the original byte in place, and the
    // two later calls run without stopping (the next stop is checkpoint 3).
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], fn_bp["id"], "{hit}");
    assert_eq!(rip(&tool(&state, "get_regs", json!({})).await), Some(f));
    let third = stop_at(&state, 3).await;
    let disabled = rows(&third, "breakpoint_disabled");
    assert_eq!(disabled.len(), 1, "{third}");
    assert_eq!(disabled[0]["id"], fn_bp["id"], "{third}");
    let why = disabled[0]["why"].as_str().unwrap_or_default();
    assert!(why.contains("writable and executable"), "{third}");
    let byte = raw_target_bytes(pid, f, 1).unwrap();
    assert_ne!(byte[0], 0xCC, "int3 re-planted at guarded_fn");
    followups_exit(&state, bp).await;
}

// #850, 4: 70 of a person's value guards, the last one failing, and 33 of the agent's:
// every one of the person's is checked, and the agent's left out are named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_check_every_human_guard_and_name_the_skipped() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root, pid, bp) = followups_at_1("debug-guards-850-cap").await;
    let open = addr_of(&state, "g_open").await;
    let q = addr_of(&state, "g_q").await;
    for i in 0..69 {
        human_guard(
            &state,
            &format!("h{i:02}"),
            pid,
            q,
            4,
            "invariant",
            Some("1".into()),
        )
        .await;
    }
    human_guard(&state, "h69", pid, q, 4, "value_eq", Some("1".into())).await;
    for i in 0..33 {
        agent_guard(
            &state,
            &format!("a{i:02}"),
            pid,
            open + 8,
            4,
            "invariant",
            Some("1"),
        )
        .await;
    }
    let second = stop_at(&state, 2).await;
    assert_eq!(
        keys_of(rows(&second, "guard_violations")),
        ["h69"],
        "{second}"
    );
    assert_eq!(second["guard_checks_skipped"], 1, "{second}");
    let skipped = second["guard_checks_skipped_keys"]
        .as_array()
        .unwrap_or_else(|| panic!("{second}"));
    assert_eq!(skipped.len(), 1, "{second}");
    assert!(skipped[0].as_str().unwrap().starts_with('a'), "{second}");
    followups_exit(&state, bp).await;
}

/// #878: `guarded_fn` and `guarded_fn2` share one page, which the program makes RWX
/// (`make_rwx`) inside a run, after Petard planted its int3s there while it was code.
/// Default mode: both are called right after, then checkpoint 2. `vfork`: a vfork after
/// `make_rwx`, then checkpoint 2. `runto`: checkpoint 2 after `make_rwx`, then
/// `guarded_fn`, then checkpoint 3. `clobber`: after `make_rwx` the program writes 0xCC
/// over `guarded_fn2`'s first byte itself, checkpoint 2, reads it back into `g_byte`,
/// checkpoint 3. `clobber_trap`: the same with a SIGTRAP handler, and `guarded_fn2` is
/// called after checkpoint 2: its 0xCC traps into the handler, which jumps out; exit 0
/// when it ran and the site still held 0xCC. `loop`: 200 calls of `hot`, then checkpoint
/// 2; `hotloop`: 200 calls of `guarded_fn`, then checkpoint 2. `copyback`: no handler;
/// after `make_rwx` the program writes `guarded_fn2`'s first byte back as it reads it
/// (Petard's 0xCC), checkpoint 2, calls `guarded_fn2(3)`, checkpoint 3; exit 0 when
/// the call returned its result. `nowrite` / `otherwrite`:
/// `make_rwx` (and a write elsewhere on the page), checkpoint 2, two calls of
/// `guarded_fn`, the site's byte into `g_byte`, checkpoint 3.
const REPLANT_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>
volatile unsigned g_x;
volatile unsigned char g_byte;
static sigjmp_buf jb;
static volatile int g_trapped;
static void on_trap(int s) { (void)s; g_trapped = 1; siglongjmp(jb, 1); }
__attribute__((noinline)) void hot(int i) { g_x += i; }
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" : : "r"(n) : "memory"); }
__attribute__((noinline, aligned(4096))) int guarded_fn(int a) { g_x += a; return (int)g_x; }
__attribute__((noinline)) int guarded_fn2(int a) { g_x += 2 * a; return (int)g_x; }
__attribute__((noinline)) void make_rwx(void) {
    mprotect((void *)((uintptr_t)guarded_fn & ~(uintptr_t)4095), 4096,
             PROT_READ | PROT_WRITE | PROT_EXEC);
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    checkpoint(1);
    if (!strcmp(mode, "vfork")) {
        make_rwx();
        pid_t c = vfork();
        if (c == 0) _exit(0);
        waitpid(c, 0, 0);
        checkpoint(2);
        return 0;
    }
    if (!strcmp(mode, "clobber")) {
        make_rwx();
        ((volatile unsigned char *)guarded_fn2)[0] = 0xCC;
        checkpoint(2);
        g_byte = ((volatile unsigned char *)guarded_fn2)[0];
        checkpoint(3);
        return 0;
    }
    if (!strcmp(mode, "clobber_trap")) {
        signal(SIGTRAP, on_trap);
        make_rwx();
        ((volatile unsigned char *)guarded_fn2)[0] = 0xCC;
        checkpoint(2);
        if (!sigsetjmp(jb, 1)) guarded_fn2(1);
        g_byte = ((volatile unsigned char *)guarded_fn2)[0];
        checkpoint(3);
        return g_trapped && g_byte == 0xCC ? 0 : 4;
    }
    if (!strcmp(mode, "loop")) {
        for (int i = 0; i < 200; i++) hot(i);
        checkpoint(2);
        return 0;
    }
    if (!strcmp(mode, "copyback")) {
        make_rwx();
        volatile unsigned char *p = (volatile unsigned char *)guarded_fn2;
        p[0] = p[0];
        checkpoint(2);
        g_x = 0;
        int r = guarded_fn2(3);
        checkpoint(3);
        return r == 6 ? 0 : 5;
    }
    if (!strcmp(mode, "hotloop")) {
        for (int i = 0; i < 200; i++) guarded_fn(i);
        checkpoint(2);
        return 0;
    }
    if (!strcmp(mode, "nowrite") || !strcmp(mode, "otherwrite")) {
        make_rwx();
        /* otherwrite: a program write elsewhere on the page (guarded_fn2 is not run). */
        if (mode[0] == 'o') ((volatile unsigned char *)guarded_fn2)[0] = 0xC3;
        checkpoint(2);
        g_x = 0;
        int r = guarded_fn(5);
        r = guarded_fn(0);
        g_byte = ((volatile unsigned char *)guarded_fn)[0];
        checkpoint(3);
        return r == 5 ? 0 : 3;
    }
    if (!strcmp(mode, "runto")) {
        make_rwx();
        checkpoint(2);
        guarded_fn(1);
        checkpoint(3);
        return 0;
    }
    make_rwx();
    int r = guarded_fn(1);
    r += guarded_fn2(2);
    checkpoint(2);
    return r & 1;
}
"#;

/// Launch `replant [mode]` to checkpoint 1, with a person's `no_agent_write` guard over
/// `guarded_fn`'s page. Returns the state, pid and the two functions' addresses.
async fn replant_at_1(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, i64, u64, u64) {
    let (state, _root) = pthread_state(name, "replant", REPLANT_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "replant", "args": [mode], "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    stop_at(&state, 1).await;
    let f = addr_of(&state, "guarded_fn").await;
    let f2 = addr_of(&state, "guarded_fn2").await;
    assert_eq!(f / 4096, f2 / 4096, "one page");
    human_guard(&state, "page", pid, f, 4096, "no_agent_write", None).await;
    (state, pid, f, f2)
}

fn disabled_ids(stop: &Value) -> Vec<u64> {
    stop["breakpoint_disabled"]
        .as_array()
        .map(|a| a.iter().filter_map(|r| r["id"].as_u64()).collect())
        .unwrap_or_default()
}

// #878 item 1: applying a person's `no_agent_write` guard looks at that guard alone, not
// at every guard: with 1000 value guards in place, 500 of them apply in well under a
// second (1000 took 11 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_apply_many_write_guards_in_linear_time() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, f, _) = replant_at_1("debug-guards-878-apply", "").await;
    for i in 0..1000 {
        human_guard(
            &state,
            &format!("v{i:04}"),
            pid,
            f,
            4,
            "invariant",
            Some("1".into()),
        )
        .await;
    }
    let t = std::time::Instant::now();
    for i in 0..500 {
        human_guard(
            &state,
            &format!("w{i:03}"),
            pid,
            f + i,
            1,
            "no_agent_write",
            None,
        )
        .await;
    }
    let took = t.elapsed();
    assert!(
        took < std::time::Duration::from_millis(1500),
        "500 no_agent_write guards took {took:?}"
    );
    let _ = call_tool("reset", json!({}), &state).await;
}

// #878 item 2: a breakpoint hit in guarded code the program made writable during the
// run: `force_return` does not put its int3 back (the original byte stays) and the next
// stop names it in `breakpoint_disabled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_force_return_does_not_replant_in_code_made_writable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, f, _) = replant_at_1("debug-guards-878-fr", "").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let fr = tool(&state, "force_return", json!({ "value": 0 })).await;
    assert_ne!(
        raw_target_bytes(pid, f, 1).unwrap()[0],
        0xCC,
        "int3 put back into writable guarded code: {fr}"
    );
    let next = stop_at(&state, 2).await;
    assert!(
        disabled_ids(&next).contains(&bp["id"].as_u64().unwrap()),
        "{next}"
    );
    let _ = call_tool("reset", json!({}), &state).await;
}

// #878 item 2: `step` plants every other breakpoint first; one in guarded code the
// program made writable is disabled instead. The first step is the step-off of the hit
// (#867 disables that one); the second is the plant pass. The step-off wrote the page, so
// who wrote it since the plant cannot be told, and that counts as the program's (#880):
// `guarded_fn2`'s 0xCC stays with Petard's record of its byte, and its call stops as the
// breakpoint and is stepped over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_step_does_not_plant_other_int3s_in_code_made_writable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, _, f2) = replant_at_1("debug-guards-878-step", "").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
    let bp2 = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let mut disabled = Vec::new();
    let mut steps = Vec::new();
    for _ in 0..2 {
        let step = tool(&state, "step", json!({})).await;
        disabled.extend(disabled_ids(&step["stop_reason"]));
        steps.push(step);
    }
    assert_eq!(
        raw_target_bytes(pid, f2, 1).unwrap()[0],
        0xCC,
        "the site is left as it is: {steps:?}"
    );
    assert!(disabled.contains(&bp2["id"].as_u64().unwrap()), "{steps:?}");
    let why = steps
        .iter()
        .filter_map(|s| s["stop_reason"]["breakpoint_disabled"].as_array())
        .flatten()
        .find(|r| r["id"] == bp2["id"])
        .map(|r| text(&r["why"]))
        .unwrap_or_default();
    assert!(why.contains("cannot be told"), "{steps:?}");
    let list = tool(&state, "list_breakpoints", json!({})).await;
    let row = list["breakpoints"]
        .as_array()
        .and_then(|a| a.iter().find(|b| b["id"] == bp2["id"]).cloned())
        .unwrap_or_else(|| panic!("{list}"));
    assert_eq!(row["enabled"], false, "{list}");
    let hit2 = cont(&state).await;
    assert_eq!(hit2["stop_reason"]["kind"], "breakpoint", "{hit2}");
    assert_eq!(hit2["stop_reason"]["breakpoint_id"], bp2["id"], "{hit2}");
    // The verdict survives the hit: the step-off's writes do not make the site Petard's.
    let second = stop_at(&state, 2).await;
    assert_eq!(raw_target_bytes(pid, f2, 1).unwrap()[0], 0xCC, "{second}");
    let _ = call_tool("reset", json!({}), &state).await;
}

// #878 item 2: the end of a vfork puts int3s back; one in guarded code the program made
// writable before the vfork is disabled instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_vfork_end_does_not_replant_in_code_made_writable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, f, _) = replant_at_1("debug-guards-878-vfork", "vfork").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
    let next = stop_at(&state, 2).await;
    assert_ne!(raw_target_bytes(pid, f, 1).unwrap()[0], 0xCC, "{next}");
    assert!(
        disabled_ids(&next).contains(&bp["id"].as_u64().unwrap()),
        "{next}"
    );
    let _ = call_tool("reset", json!({}), &state).await;
}

// #878 item 2: `run_to` into guarded code that is writable is refused, as
// `set_breakpoint` is: its internal int3 would be written into memory the program can
// write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_refuse_run_to_into_writable_guarded_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, f, _) = replant_at_1("debug-guards-878-runto", "runto").await;
    stop_at(&state, 2).await;
    let err = call_tool("run_to", json!({ "addr": "guarded_fn" }), &state)
        .await
        .expect_err("run_to into writable guarded code");
    let msg = format!("{err:#}");
    assert!(msg.contains("guarded"), "{msg}");
    assert!(msg.contains("writable and executable"), "{msg}");
    assert_ne!(raw_target_bytes(pid, f, 1).unwrap()[0], 0xCC);
    stop_at(&state, 3).await;
    let _ = call_tool("reset", json!({}), &state).await;
}

// #880: in guarded memory the program's bytes win. Petard planted int3 on `guarded_fn2`
// while its page was code; the program then made the page RWX and wrote 0xCC there
// itself: the same bytes, told from Petard's by the page's soft-dirty bit. The plant pass
// before the next resume refuses the site and writes nothing: the program reads back the
// 0xCC it wrote (restoring the old original byte would have undone its write), and the
// breakpoint is listed with its 0xCC taken for the program's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_leave_a_site_the_program_wrote_as_it_is() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, _, f2) = replant_at_1("debug-guards-880-clobber", "clobber").await;
    let bp2 = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn2" })).await;
    stop_at(&state, 2).await;
    let third = stop_at(&state, 3).await;
    let rows = third["breakpoint_disabled"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("{third}"));
    let row = rows
        .iter()
        .find(|r| r["id"] == bp2["id"])
        .unwrap_or_else(|| panic!("{third}"));
    let why = text(&row["why"]);
    assert!(
        why.contains("page became writable") && why.contains("taken for the program's own"),
        "{third}"
    );
    let g_byte = tool(&state, "read_memory", json!({ "addr": "g_byte", "len": 1 })).await;
    assert_eq!(
        g_byte["data_hex"], "cc",
        "the program reads its own write: {g_byte}"
    );
    assert_eq!(raw_target_bytes(pid, f2, 1).unwrap()[0], 0xCC);
    // Removing it writes nothing back either: the 0xCC may be the program's.
    tool(&state, "remove_breakpoint", json!({ "id": bp2["id"] })).await;
    assert_eq!(raw_target_bytes(pid, f2, 1).unwrap()[0], 0xCC);
    let _ = call_tool("reset", json!({}), &state).await;
}

// #880: a plant pass reads the write guards once, not once per breakpoint, and only
// breakpoints inside a guarded range take the full check. 1000 guards elsewhere cost the
// 200 auto-resumed hits of a conditional breakpoint little over none (before: seconds).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_many_write_guards_keep_breakpoint_hits_cheap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let mut took = Vec::new();
    for n in [0u64, 1000] {
        let (state, pid, _, _) = replant_at_1(&format!("debug-guards-880-perf-{n}"), "loop").await;
        let g = addr_of(&state, "g_x").await;
        for i in 0..n {
            human_guard(
                &state,
                &format!("w{i:04}"),
                pid,
                g + 64 + (i % 8) * 8,
                4,
                "no_agent_write",
                None,
            )
            .await;
        }
        tool(
            &state,
            "set_breakpoint",
            json!({ "addr": "hot", "condition": "0" }),
        )
        .await;
        let t = std::time::Instant::now();
        stop_at(&state, 2).await;
        took.push(t.elapsed());
        let _ = call_tool("reset", json!({}), &state).await;
    }
    let (none, many) = (took[0], took[1]);
    assert!(
        many < none * 3 + std::time::Duration::from_millis(1500),
        "200 hits: {none:?} with no write guard, {many:?} with 1000"
    );
}

/// The exit code of `replant` run on to its end from a stop.
async fn exit_code(state: &Arc<Mutex<AppState>>) -> Value {
    for _ in 0..6 {
        let s = cont(state).await;
        if s["stop_reason"]["kind"] == "exited" || !s["stop_reason"]["exit_code"].is_null() {
            return s["stop_reason"]["exit_code"].clone();
        }
        assert_ne!(s["stop_reason"]["kind"], "signal", "{s}");
    }
    panic!("replant did not exit");
}

// #880: an int3 Petard planted while the page was code, the page then made RWX with no
// program write on it. The plant pass before the call refuses the site; the page holds
// the bytes Petard left, so the int3 is Petard's and is taken out. The function runs
// whole and the program exits 0 (before: the 0xCC stayed with no record, its trap was a
// bare SIGTRAP resumed one byte into the function, and the program crashed). #878: the
// same with `dirty_pages` armed before the breakpoint is set: Petard's int3 write is its
// own, so the int3 is still taken out (before, the page's writer was unknown and the
// 0xCC stayed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_take_out_their_own_int3_from_a_page_made_writable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for armed in [false, true] {
        let name = format!("debug-guards-880-nowrite-{}", u8::from(armed));
        let (state, pid, f, _) = replant_at_1(&name, "nowrite").await;
        if armed {
            tool(&state, "dirty_pages", json!({ "arm": true })).await;
        }
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
        stop_at(&state, 2).await;
        let third = stop_at(&state, 3).await;
        let row = third["breakpoint_disabled"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["id"] == bp["id"]).cloned())
            .unwrap_or_else(|| panic!("armed {armed}: {third}"));
        assert!(
            text(&row["why"]).contains("taken out"),
            "armed {armed}: {third}"
        );
        assert_ne!(
            raw_target_bytes(pid, f, 1).unwrap()[0],
            0xCC,
            "armed {armed}"
        );
        assert_eq!(exit_code(&state).await, 0, "armed {armed}");
        let _ = call_tool("reset", json!({}), &state).await;
    }
}

// #880: the same, but the program wrote another byte of the page, so the 0xCC at the site
// cannot be told Petard's: it stays, and Petard keeps its record of the original byte. Each
// call traps there: reported as the breakpoint (with a `breakpoint_disabled` note), RIP on
// the site, and stepped over with the original byte on resume. The verdict holds after a
// hit: the step-off's own writes do not turn the site back into Petard's (before, the
// second pass restored the original byte and the second call ran past). The program reads
// the site's 0xCC and exits 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_take_a_hit_at_a_site_left_with_its_int3() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, f, _) = replant_at_1("debug-guards-880-otherwrite", "otherwrite").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn" })).await;
    let second = stop_at(&state, 2).await;
    for call in 0..2 {
        let hit = cont(&state).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "call {call}: {second} {hit}");
        assert_eq!(reason["breakpoint_id"], bp["id"], "call {call}: {hit}");
        assert!(
            disabled_ids(reason).contains(&bp["id"].as_u64().unwrap()),
            "call {call}: {hit}"
        );
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(f), "call {call}: {regs}");
        // Stopped there, the site holds the original byte, as at any hit.
        assert_ne!(raw_target_bytes(pid, f, 1).unwrap()[0], 0xCC);
    }
    stop_at(&state, 3).await;
    let g_byte = tool(&state, "read_memory", json!({ "addr": "g_byte", "len": 1 })).await;
    assert_eq!(g_byte["data_hex"], "cc", "{g_byte}");
    assert_eq!(raw_target_bytes(pid, f, 1).unwrap()[0], 0xCC);
    assert_eq!(exit_code(&state).await, 0);
    let _ = call_tool("reset", json!({}), &state).await;
}

// #880: the program installs a SIGTRAP handler, makes the page RWX and writes 0xCC over
// `guarded_fn2`'s first byte, where Petard planted int3 while the page was code: the page
// holds the bytes Petard left, but its soft-dirty bit (or, with `dirty_pages` armed, a
// soft-dirty page with no Petard write recorded since the arm) says the program wrote
// them. That 0xCC is the program's own: its trap is reported as a SIGTRAP signal stop and
// delivered to the program, whose handler runs; the site keeps its 0xCC. Before, the trap
// was taken as the breakpoint, stepped over, and the next pass put the old original byte
// back. #878: the same with `dirty_pages` armed before the breakpoint is set, whose int3
// write the record holds as Petard's (before, that write's soft-dirty bit made the page's
// writer unknown: the trap was stepped over and the handler never ran). Armed, the
// report still lists the program's later write of `g_byte`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_deliver_the_trap_of_the_programs_own_int3() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (n, armed) in [
        "not armed",
        "armed after the plant",
        "armed before the plant",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("debug-guards-880-trap-{n}");
        let (state, pid, _, f2) = replant_at_1(&name, "clobber_trap").await;
        if n == 2 {
            tool(&state, "dirty_pages", json!({ "arm": true })).await;
        }
        let bp2 = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn2" })).await;
        if n == 1 {
            tool(&state, "dirty_pages", json!({ "arm": true })).await;
        }
        stop_at(&state, 2).await;
        let trap = cont(&state).await;
        let reason = &trap["stop_reason"];
        assert_eq!(reason["kind"], "signal", "armed {armed}: {trap}");
        assert_eq!(reason["signal"], "SIGTRAP", "armed {armed}: {trap}");
        assert!(reason["breakpoint_id"].is_null(), "armed {armed}: {trap}");
        assert!(
            disabled_ids(reason).contains(&bp2["id"].as_u64().unwrap()),
            "armed {armed}: {trap}"
        );
        assert_eq!(raw_target_bytes(pid, f2, 1).unwrap()[0], 0xCC);
        stop_at(&state, 3).await;
        let g_byte = tool(&state, "read_memory", json!({ "addr": "g_byte", "len": 1 })).await;
        assert_eq!(g_byte["data_hex"], "cc", "{armed}: {g_byte}");
        if n > 0 {
            let report = tool(&state, "dirty_pages", json!({})).await;
            let at = addr_of(&state, "g_byte").await;
            let listed = report["regions"].as_array().is_some_and(|rs| {
                rs.iter()
                    .flat_map(|r| r["ranges"].as_array().into_iter().flatten())
                    .any(|g| {
                        let hex = |v: &Value| {
                            u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap()
                        };
                        hex(&g["start_hex"]) <= at && at < hex(&g["end_hex"])
                    })
            });
            assert!(listed, "{armed}: g_byte's page not written: {report}");
        }
        assert_eq!(
            exit_code(&state).await,
            0,
            "{armed}: the handler ran and the site held 0xCC"
        );
        let _ = call_tool("reset", json!({}), &state).await;
    }
}

// #880: the same bytes rewritten, site included, may be a copy of the page with Petard's
// int3 in it (code copying a function onto itself), not a 0xCC of the program's own. With
// no SIGTRAP handler installed, delivering the SIGTRAP would kill a program that runs
// fine natively: the trap is taken as the breakpoint and stepped over with the original
// byte, and the program completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_step_over_a_copied_int3_without_a_sigtrap_handler() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, _, f2) = replant_at_1("debug-guards-880-copyback", "copyback").await;
    let bp2 = tool(&state, "set_breakpoint", json!({ "addr": "guarded_fn2" })).await;
    stop_at(&state, 2).await;
    let hit = cont(&state).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{hit}");
    assert_eq!(reason["breakpoint_id"], bp2["id"], "{hit}");
    let noted = reason["breakpoint_disabled"].as_array().is_some_and(|a| {
        a.iter()
            .any(|r| r["id"] == bp2["id"] && text(&r["why"]).contains("no SIGTRAP handler"))
    });
    assert!(noted, "{hit}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(f2), "{regs}");
    stop_at(&state, 3).await;
    assert_eq!(raw_target_bytes(pid, f2, 1).unwrap()[0], 0xCC);
    assert_eq!(exit_code(&state).await, 0);
    let _ = call_tool("reset", json!({}), &state).await;
}

// #880: a breakpoint hit again and again inside a guarded page costs no soft-dirty clear
// per hit: the page is copied and the bits cleared when its site is first planted, not at
// each re-plant (a clear of a 2 GB process takes milliseconds, and write-protects it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_guards_clear_soft_dirty_bits_only_at_a_first_plant() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, _, _) = replant_at_1("debug-guards-880-clears", "hotloop").await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "guarded_fn", "condition": "0" }),
    )
    .await;
    let before = crate::debug::int3_soft_dirty_clears();
    stop_at(&state, 2).await;
    let clears = crate::debug::int3_soft_dirty_clears() - before;
    assert!(
        (1..=2).contains(&clears),
        "{clears} clears for 200 auto-resumed hits"
    );
    let _ = call_tool("reset", json!({}), &state).await;
}
