// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoints and watchpoints scoped to threads (#459): `set_breakpoint {threads}`.

use super::*;

const ROUNDS: u64 = 10;

/// Threads A and B start, record their tids and meet main at `started`; main calls
/// `ready(tid_a, tid_b)`, then starts C (a thread created after the breakpoints are set)
/// and all four meet at `go`. A, B and C each call `hot` ROUNDS times, which adds to
/// `counter`; main joins them and calls `done`.
const SCOPE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <sys/syscall.h>
#include <unistd.h>

#define ROUNDS 10
volatile long counter = 0;
static volatile long tids[3];
static pthread_barrier_t started, go;

__attribute__((noinline)) void hot(long who) { counter += who; }
__attribute__((noinline)) void ready(long a, long b) { __asm__ volatile("" ::"r"(a), "r"(b)); }
__attribute__((noinline)) void done(void) { __asm__ volatile(""); }

static void *worker(void *arg) {
    long who = (long)arg;
    tids[who] = syscall(SYS_gettid);
    if (who != 2) pthread_barrier_wait(&started);
    pthread_barrier_wait(&go);
    for (int i = 0; i < ROUNDS; i++) {
        hot(who + 1);
        usleep(1000);
    }
    return 0;
}

int main(void) {
    pthread_t th[3];
    pthread_barrier_init(&started, 0, 3);
    pthread_barrier_init(&go, 0, 4);
    pthread_create(&th[0], 0, worker, (void *)0);
    pthread_create(&th[1], 0, worker, (void *)1);
    pthread_barrier_wait(&started);
    ready(tids[0], tids[1]);
    pthread_create(&th[2], 0, worker, (void *)2);
    pthread_barrier_wait(&go);
    for (int i = 0; i < 3; i++) pthread_join(th[i], 0);
    done();
    return 0;
}
"#;

/// The `breakpoint_limits` row of DR slot holding breakpoint `id`.
fn dr_slot_of(limits: &Value, id: u64) -> Value {
    limits["hardware"]["slots"]
        .as_array()
        .and_then(|s| s.iter().find(|r| r["breakpoint_id"].as_u64() == Some(id)))
        .cloned()
        .unwrap_or_else(|| panic!("no DR slot holds {id}: {limits}"))
}

/// The `breakpoint_limits.thread_scoped` row of breakpoint `id`.
fn scoped_row(limits: &Value, id: u64) -> Value {
    limits["thread_scoped"]
        .as_array()
        .and_then(|s| s.iter().find(|r| r["id"].as_u64() == Some(id)))
        .cloned()
        .unwrap_or_else(|| panic!("{id} not in thread_scoped: {limits}"))
}

// A watch_write scoped to thread B on a counter A, B and C write logs B's writes only:
// its DR slot is armed on B alone (A, main and the later thread C never trap). A
// software breakpoint scoped to A stops only A; B's and C's hits on its int3 are passed
// by uncounted and reported as scoped_skips. Once the threads exit, both are orphaned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_scoped_watchpoint_and_breakpoint_ignore_other_threads() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-thread-scope", "scope", SCOPE_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "scope" })).await;
    let ready = tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let done = tool(&state, "set_breakpoint", json!({ "addr": "done" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], ready["id"], "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let tid_a = regs["regs"]["rdi"].as_i64().expect("rdi");
    let tid_b = regs["regs"]["rsi"].as_i64().expect("rsi");
    assert!(tid_a > 0 && tid_b > 0 && tid_a != tid_b, "{regs}");

    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "counter", "kind": "watch_write", "len": 8, "action": "log", "threads": [tid_b] }),
    )
    .await;
    let watch_id = watch["id"].as_u64().unwrap();
    let soft = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "hot", "threads": [tid_a] }),
    )
    .await;
    let soft_id = soft["id"].as_u64().unwrap();

    // Every hot stop is A's; B's and C's trips over the int3 are only counted as skips.
    let (mut a_stops, mut skips) = (0u64, 0u64);
    let mut checked_slots = false;
    let last = loop {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        skips += reason["logged"]["scoped_skips"].as_u64().unwrap_or(0);
        if reason["breakpoint_id"].as_u64() != Some(soft_id) {
            break stop;
        }
        assert_eq!(reason["tid"].as_i64(), Some(tid_a), "{stop}");
        a_stops += 1;
        if !checked_slots {
            // Main, A and the thread C created after the watchpoint was set are all
            // traced now; only B has the DR slot armed.
            checked_slots = true;
            let threads = tool(&state, "list_threads", json!({})).await;
            let rows = threads["threads"].as_array().cloned().unwrap_or_default();
            assert_eq!(rows.len(), 4, "main, A, B and C: {threads}");
            let limits = tool(&state, "breakpoint_limits", json!({})).await;
            let slot = dr_slot_of(&limits, watch_id);
            assert_eq!(slot["threads"], json!([tid_b]), "{limits}");
            assert_eq!(slot["armed_tids"], json!([tid_b]), "{limits}");
        }
    };
    assert_eq!(
        last["stop_reason"]["breakpoint_id"], done["id"],
        "ran to done: {last}"
    );
    assert_eq!(a_stops, ROUNDS, "A stops once per round");
    assert_eq!(skips, 2 * ROUNDS, "B's and C's hits on hot are skipped");
    // The results echoed the scope.
    assert_eq!(watch["threads"], json!([tid_b]), "{watch}");
    assert_eq!(watch["traps_other_threads"], false, "{watch}");
    assert_eq!(soft["traps_other_threads"], true, "{soft}");
    assert_eq!(soft["orphaned"], false, "{soft}");

    // The watchpoint logged B's writes only.
    let summary = tool(&state, "hit_summary", json!({ "breakpoint_id": watch_id })).await;
    let mut by_tid = std::collections::BTreeMap::<i64, u64>::new();
    for site in summary["sites"].as_array().cloned().unwrap_or_default() {
        for row in site["by_tid"].as_array().cloned().unwrap_or_default() {
            *by_tid.entry(row["tid"].as_i64().unwrap()).or_default() +=
                row["hits"].as_u64().unwrap();
        }
    }
    assert_eq!(
        by_tid,
        [(tid_b, ROUNDS)].into_iter().collect(),
        "only B's writes: {summary}"
    );

    // Hit counts: A's rounds only for hot; B's writes for the watch.
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    let watch_row = scoped_row(&limits, watch_id);
    let soft_row = scoped_row(&limits, soft_id);
    // A, B and C have exited: both scopes are orphaned.
    assert_eq!(watch_row["orphaned"], true, "{limits}");
    assert_eq!(watch_row["live_threads"], json!([]), "{limits}");
    assert_eq!(soft_row["orphaned"], true, "{limits}");
    assert_eq!(dr_slot_of(&limits, watch_id)["orphaned"], true, "{limits}");
    {
        let app = state.lock().await;
        let props = |id: u64| {
            app.session
                .ir
                .nodes
                .values()
                .find(|n| {
                    n.kind == crate::ir::NodeKind::Breakpoint
                        && n.props.get("runtime_id").and_then(Value::as_u64) == Some(id)
                })
                .map(|n| n.props.clone())
                .unwrap_or_else(|| panic!("no IR node for breakpoint {id}"))
        };
        let soft_props = props(soft_id);
        assert_eq!(
            soft_props.get("hit_count"),
            Some(&json!(ROUNDS)),
            "{soft_props:?}"
        );
        assert_eq!(
            soft_props.get("orphaned"),
            Some(&json!(true)),
            "{soft_props:?}"
        );
        let watch_props = props(watch_id);
        assert_eq!(
            watch_props.get("hit_count"),
            Some(&json!(ROUNDS)),
            "{watch_props:?}"
        );
        assert_eq!(
            watch_props.get("threads"),
            Some(&json!([tid_b])),
            "{watch_props:?}"
        );
        assert_eq!(
            watch_props.get("orphaned"),
            Some(&json!(true)),
            "{watch_props:?}"
        );
    }

    // A thread that exited, an empty list and a non-tid are refused before anything is
    // planted.
    for bad in [json!([tid_a]), json!([]), json!(["main"])] {
        let err = refused(
            &state,
            "set_breakpoint",
            json!({ "addr": "hot+1", "kind": "hardware", "threads": bad }),
        )
        .await;
        assert!(err.contains("threads"), "{bad}: {err}");
    }
    let after = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(
        after["hardware"]["used"], 1,
        "a refused scope took a slot: {after}"
    );
    cont_to_exit(&state).await;
}
