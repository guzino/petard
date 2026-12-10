// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Log and conditional breakpoints and the hit log.

use super::*;

/// A setter and a reader thread in lockstep rounds (a barrier before each round), so
/// both hits of round `i` happen before either hit of round `i + 1`.
const ORDER_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#define ROUNDS 3
volatile int state;
pthread_barrier_t round_start;
__attribute__((noinline)) void set_state(long v) {
    state = (int)v;
}
__attribute__((noinline)) int read_state(long id) {
    return state + (int)id;
}
void *setter(void *arg) {
    (void)arg;
    for (long i = 1; i <= ROUNDS; i++) {
        pthread_barrier_wait(&round_start);
        set_state(i * 10);
    }
    return NULL;
}
void *reader(void *arg) {
    (void)arg;
    for (long i = 1; i <= ROUNDS; i++) {
        pthread_barrier_wait(&round_start);
        read_state(100 + i);
    }
    return NULL;
}
int main(void) {
    pthread_t t[2];
    pthread_barrier_init(&round_start, NULL, 2);
    pthread_create(&t[0], NULL, setter, NULL);
    pthread_create(&t[1], NULL, reader, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("state=%d\n", state);
    return 0;
}
"#;

/// In a freshly launched `order`: log `set_state` and `read_state` with
/// `capture: ["rdi"]`, optionally shrink the ring, and run to exit. Returns the two
/// breakpoint ids.
async fn log_order_run(state: &Arc<Mutex<AppState>>, ring: Option<u64>) -> (Value, Value) {
    let set = tool(
        state,
        "set_breakpoint",
        json!({ "addr": "set_state", "action": "log", "capture": ["rdi"] }),
    )
    .await;
    assert_eq!(set["capture"], json!(["rdi"]), "{set}");
    let read = tool(
        state,
        "set_breakpoint",
        json!({ "addr": "read_state", "action": "log", "capture": ["rdi"] }),
    )
    .await;
    if let Some(rows) = ring {
        let s = tool(state, "hit_summary", json!({ "ring": rows })).await;
        assert_eq!(s["ring"]["max_rows"], rows, "{s}");
    }
    let exiting = cont(state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert_eq!(
        exiting["stop_reason"]["logged"]["logged_hits"], 6,
        "{exiting}"
    );
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    (set["id"].clone(), read["id"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_log_orders_cross_thread_hits_with_captures() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-hit-log", "order", ORDER_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "order" })).await;
    let pid = launched["pid"].as_i64().unwrap();

    // capture is validated when planted: log only, at most 4, grammar checked.
    for (args, why) in [
        (json!({ "addr": "set_state", "capture": ["rdi"] }), "action"),
        (
            json!({ "addr": "set_state", "action": "log", "capture": ["rdi", "rsi", "rdx", "rcx", "r8"] }),
            "at most 4",
        ),
        (
            json!({ "addr": "set_state", "action": "log", "capture": ["rdi +"] }),
            "capture `rdi +`",
        ),
    ] {
        let err = call_tool("set_breakpoint", args.clone(), &state).await;
        let msg = format!("{:#}", err.expect_err(&args.to_string()));
        assert!(msg.contains(why), "{args}: {msg}");
    }

    let (set_id, read_id) = log_order_run(&state, None).await;
    let log = tool(&state, "hit_log", json!({})).await;
    let rows = log["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6, "{log}");
    assert_eq!(log["dropped"], 0, "{log}");
    assert_eq!(log["more"], false, "{log}");
    assert_eq!(log["next_n"], 7, "{log}");
    assert!(log.get("missed").is_none(), "{log}");

    // Sequence numbers in order; a reported (not held) stop is later than every row
    // before it, a held one was seen earlier than its report.
    let mut latest = 0u64;
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["n"], i as u64 + 1, "{log}");
        let t = row["t_ns"].as_u64().expect("t_ns");
        assert!(t > 0, "{log}");
        if row["held"] != true {
            assert!(t > latest, "row {i} t_ns goes back: {log}");
        }
        latest = latest.max(t);
        assert_eq!(row["dt_us_since_prev"].is_null(), i == 0, "{log}");
    }

    // Each round's two hits come before the next round's, one per thread, each with
    // the argument it was called with.
    let (mut setter_tid, mut reader_tid) = (None, None);
    for round in 0..3u64 {
        let pair = &rows[round as usize * 2..round as usize * 2 + 2];
        for row in pair {
            let tid = row["tid"].as_i64().unwrap();
            assert_ne!(tid, pid, "hits are in worker threads: {log}");
            let rdi = text(&row["captures"]["rdi"]).to_string();
            if row["breakpoint_id"] == set_id {
                assert!(text(&row["at"]).starts_with("set_state"), "{log}");
                assert_eq!(rdi, format!("0x{:x}", (round + 1) * 10), "{log}");
                assert_eq!(*setter_tid.get_or_insert(tid), tid, "{log}");
            } else {
                assert_eq!(row["breakpoint_id"], read_id, "{log}");
                assert!(text(&row["at"]).starts_with("read_state"), "{log}");
                assert_eq!(rdi, format!("0x{:x}", 101 + round), "{log}");
                assert_eq!(*reader_tid.get_or_insert(tid), tid, "{log}");
            }
        }
        assert_ne!(pair[0]["breakpoint_id"], pair[1]["breakpoint_id"], "{log}");
    }
    assert_ne!(setter_tid, reader_tid, "{log}");

    // Filters.
    let only_reader = tool(&state, "hit_log", json!({ "tid": reader_tid })).await;
    let reader_rows = only_reader["rows"].as_array().unwrap();
    assert_eq!(reader_rows.len(), 3, "{only_reader}");
    assert!(reader_rows.iter().all(|r| r["breakpoint_id"] == read_id));
    let only_set = tool(&state, "hit_log", json!({ "breakpoint_id": set_id })).await;
    assert_eq!(only_set["rows"].as_array().unwrap().len(), 3, "{only_set}");

    // Paging with since_n = next_n returns every row exactly once.
    let mut seen = Vec::new();
    let mut since = 0u64;
    for _ in 0..10 {
        let page = tool(&state, "hit_log", json!({ "since_n": since, "limit": 4 })).await;
        seen.extend(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["n"].as_u64().unwrap()),
        );
        since = page["next_n"].as_u64().unwrap();
        if page["more"] == false {
            break;
        }
    }
    assert_eq!(seen, vec![1, 2, 3, 4, 5, 6]);
    let empty = tool(&state, "hit_log", json!({ "since_n": since })).await;
    assert!(empty["rows"].as_array().unwrap().is_empty(), "{empty}");
    assert_eq!(empty["next_n"], since, "{empty}");

    // A 4-row ring keeps the last 4 hits and reports the 2 it evicted.
    tool(&state, "launch", json!({ "binary": "order" })).await;
    log_order_run(&state, Some(4)).await;
    let small = tool(&state, "hit_log", json!({})).await;
    let kept: Vec<u64> = small["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["n"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, vec![3, 4, 5, 6], "{small}");
    assert_eq!(small["dropped"], 2, "{small}");
    assert_eq!(small["missed"], 2, "{small}");
    assert_eq!(small["oldest_n"], 3, "{small}");
    assert!(text(&small["note"]).contains("evicted"), "{small}");
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(
        summary["total_hits"], 6,
        "counts are not bounded by the ring: {summary}"
    );
    assert_eq!(summary["ring"]["dropped"], 2, "{summary}");

    // A since_n from an earlier run is not clamped: no rows, and a note naming the run.
    let stale = tool(&state, "hit_log", json!({ "since_n": 50 })).await;
    assert!(stale["rows"].as_array().unwrap().is_empty(), "{stale}");
    assert_eq!(stale["next_n"], 7, "{stale}");
    let note = text(&stale["note"]);
    assert!(
        note.contains("launch_number") && note.contains(&stale["launch_number"].to_string()),
        "{stale}"
    );

    // Out-of-range arguments are refused, not ignored.
    for (name, args) in [
        ("hit_log", json!({ "tid": 1u64 << 40 })),
        ("hit_log", json!({ "tid": -1 })),
        ("hit_log", json!({ "limit": 0 })),
        ("hit_log", json!({ "since_n": "3" })),
        ("hit_summary", json!({ "ring": -3 })),
        ("hit_summary", json!({ "ring": "7" })),
        ("hit_summary", json!({ "ring": 100_001 })),
    ] {
        let r = call_tool(name, args.clone(), &state).await;
        assert!(r.is_err(), "{name} {args} accepted: {r:?}");
    }

    // The run before keeps its full log; record stores a window as a Trace node.
    let prev = tool(
        &state,
        "hit_log",
        json!({ "previous": true, "since_n": 2, "limit": 3, "record": true }),
    )
    .await;
    let prev_n: Vec<u64> = prev["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["n"].as_u64().unwrap())
        .collect();
    assert_eq!(prev_n, vec![2, 3, 4], "{prev}");
    let node = text(&prev["trace_node_id"]).to_string();
    assert!(!node.is_empty(), "{prev}");
    let app = state.lock().await;
    let trace = app
        .session
        .ir
        .nodes
        .get(&node)
        .expect("trace node in the IR");
    assert_eq!(trace.kind, crate::ir::NodeKind::Trace);
    assert_eq!(
        trace.props["events"].as_array().map(Vec::len),
        Some(3),
        "{prev}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_values_follow_typedefs_qualifiers_and_enums() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-values");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "cwd": root.display().to_string() }),
    )
    .await;
    let layout = tool(
        &state,
        "type_layout",
        json!({ "type": "quals", "addr": "g_quals" }),
    )
    .await;
    let lines: Vec<&str> = layout["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let value = |name: &str| {
        let line = lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .unwrap_or_else(|| panic!("{name} in {lines:?}"));
        line.rsplit(" = ").next().unwrap().to_string()
    };
    assert_eq!(value("ll"), "-6", "{lines:?}");
    assert_eq!(value("ci"), "-11", "{lines:?}");
    assert_eq!(value("vi"), "-12", "{lines:?}");
    assert_eq!(value("cd"), "1.5", "{lines:?}");
    assert_eq!(value("pid"), "-7", "{lines:?}");
    // An enum member reads by enumerator name (#445): SAD is -2.
    assert_eq!(value("m"), "SAD", "{lines:?}");
    let union_line = lines.iter().find(|l| l.contains(" u: ")).unwrap();
    assert!(
        !union_line.contains(" = "),
        "aggregates have no scalar value: {union_line}"
    );

    let detail = tool(
        &state,
        "type_layout",
        json!({ "type": "quals", "addr": "g_quals", "detail": true }),
    )
    .await;
    let field = |name: &str| {
        detail["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(field("ll")["value"], -6, "{detail}");
    assert_eq!(field("ll")["kind"], "signed");
    assert_eq!(field("ll")["raw_hex"], "0xfffffffffffffffa");
    assert_eq!(field("cd")["value"], 1.5, "{detail}");
    assert!(field("u").get("value").is_none(), "{detail}");
    // #471: _Atomic and restrict members keep their type name, size and value.
    for (name, ty, size, value) in [
        ("au", "_Atomic unsigned int", 4, Some(json!(13))),
        ("vu", "volatile unsigned int", 4, Some(json!(14))),
        ("ci", "const int", 4, Some(json!(-11))),
        ("rp", "int * restrict", 8, Some(json!("0x0"))),
        ("al", "_Atomic long int[2]", 16, None),
        // #511: a qualifier on the pointer itself goes after the `*`.
        ("api", "int * _Atomic", 8, Some(json!("0x0"))),
        ("pai", "_Atomic int *", 8, Some(json!("0x0"))),
        ("apai", "_Atomic int * _Atomic", 8, Some(json!("0x0"))),
        ("cpc", "const int * const", 8, Some(json!("0x0"))),
        ("cpr", "int * const restrict", 8, Some(json!("0x0"))),
        // gcc repeats an array's qualifier on its element: said once, on the pointer.
        ("arr", "int * const[2]", 16, None),
        ("arr2", "const int * volatile[2]", 16, None),
        ("va", "volatile int[3]", 12, None),
    ] {
        let f = field(name);
        assert_eq!(f["type"], ty, "{name}: {f}");
        assert_eq!(f["size"], size, "{name}: {f}");
        assert_eq!(f.get("value").cloned(), value, "{name}: {f}");
    }
    assert_eq!(field("rp")["kind"], "pointer", "{detail}");
}
