// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The thread atoms of breakpoint conditions (#458): `tid`, `thread_name` and `caller()`.

use super::*;

/// `hot` is called from `from_other` and `from_finishset` on the main thread (3 times
/// each, alternating), then 3 times on a thread named `worker`, then twice more on main.
const COND_ATOMS_FIXTURE: &str = r#"
#define _GNU_SOURCE
#include <pthread.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

volatile long total;
volatile long worker_tid;

__attribute__((noinline)) void hot(long v) { total += v; }
__attribute__((noinline)) void from_finishset(long v) { hot(v); }
__attribute__((noinline)) void from_other(long v) { hot(v); }

static void *work(void *arg) {
    (void)arg;
    pthread_setname_np(pthread_self(), "worker");
    worker_tid = syscall(SYS_gettid);
    for (int i = 0; i < 3; i++)
        hot(100);
    return NULL;
}

int main(void) {
    for (long i = 1; i <= 3; i++) {
        from_other(i);
        from_finishset(10 * i);
    }
    pthread_t t;
    pthread_create(&t, NULL, work, NULL);
    pthread_join(t, NULL);
    for (int i = 0; i < 2; i++)
        hot(1000);
    printf("total=%ld\n", total);
    return 0;
}
"#;

fn false_hits(stop: &Value) -> u64 {
    stop["stop_reason"]["logged"]["condition_false_hits"]
        .as_u64()
        .unwrap_or(0)
}

async fn value(state: &Arc<Mutex<AppState>>, expr: &str) -> u64 {
    let v = tool(state, "evaluate", json!({ "expr": expr })).await;
    v["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("evaluate {expr}: {v}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditions_filter_by_thread_and_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-cond-atoms", "condatoms", COND_ATOMS_FIXTURE).await;

    // caller(): the hot function stops only when called from from_finishset (B-13).
    tool(&state, "launch", json!({ "binary": "condatoms" })).await;
    let err = call_tool(
        "set_breakpoint",
        json!({ "addr": "hot", "condition": "rdi != 0 && caller(\"no_such_fn\")" }),
        &state,
    )
    .await
    .expect_err("an unknown caller() function is refused when planted");
    assert!(
        format!("{err:#}").contains("caller(\"no_such_fn\"): unknown function"),
        "{err:#}"
    );
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "hot", "condition": "rdi != 0 && caller(\"from_finishset\")" }),
    )
    .await;
    for want in [10, 20, 30] {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
        assert_eq!(value(&state, "rdi").await, want, "{stop}");
        // from_other(i) ran first and was evaluated false.
        assert_eq!(false_hits(&stop), 1, "{stop}");
        assert_eq!(value(&state, "caller(\"from_finishset\", 1)").await, 1);
        assert_eq!(value(&state, "caller(\"from_other\")").await, 0);
        assert_eq!(value(&state, "caller(\"main\", 1)").await, 0);
        assert_eq!(value(&state, "caller(\"main\", 2)").await, 1);
    }
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_, end) = breakpoints_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");

    // thread_name: only the worker's calls stop; main's six evaluate false.
    let pid = tool(&state, "launch", json!({ "binary": "condatoms" })).await["pid"]
        .as_i64()
        .unwrap();
    let named = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "hot", "condition": "thread_name == \"worker\"" }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], named["id"], "{stop}");
    assert_eq!(false_hits(&stop), 6, "{stop}");
    let worker = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(worker, pid, "{stop}");
    assert_eq!(value(&state, "worker_tid").await, worker as u64);
    assert_eq!(value(&state, "rdi").await, 100);
    assert_eq!(value(&state, "tid").await, worker as u64);
    assert_eq!(value(&state, "$tid").await, worker as u64);
    assert_eq!(value(&state, "thread_name == \"worker\"").await, 1);
    assert_eq!(value(&state, "thread_name != \"worker\"").await, 0);
    tool(&state, "remove_breakpoint", json!({ "id": named["id"] })).await;

    // tid: the worker's calls evaluate false; main's next call stops.
    let main_only = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "hot", "condition": format!("tid == {pid}") }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(
        stop["stop_reason"]["breakpoint_id"], main_only["id"],
        "{stop}"
    );
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    // The worker sits on `hot` (the new breakpoint takes that call as a hit when it
    // resumes), then calls it twice more: 3 false hits, all on the worker.
    assert_eq!(false_hits(&stop), 3, "{stop}");
    assert_eq!(value(&state, "rdi").await, 1000);
    assert_eq!(value(&state, "thread_name == \"worker\"").await, 0);
    tool(
        &state,
        "remove_breakpoint",
        json!({ "id": main_only["id"] }),
    )
    .await;
    let (_, end) = breakpoints_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "total=2366\n", "{out}");
}
