// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `thread_census` (#456): lock owners and wait-for cycles across threads.

use super::*;

/// `worker_a` and `worker_b` deadlock ABBA on `g_a` and `g_b`. `spinner` holds `g_c` and
/// spins; `contender` waits for `g_c` (contended, not deadlocked). `cond_waiter` waits
/// on `g_cond` forever; `reader` blocks in `read` on an empty pipe. `main` joins
/// `worker_a`, which never ends.
const CENSUS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

pthread_mutex_t g_a = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_b = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_c = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_cm = PTHREAD_MUTEX_INITIALIZER;
pthread_cond_t g_cond = PTHREAD_COND_INITIALIZER;
volatile int c_held = 0;
volatile unsigned long spins = 0;
int fds[2];

static void *worker_a(void *x) {
    pthread_mutex_lock(&g_a);
    usleep(100000);
    pthread_mutex_lock(&g_b);
    return x;
}

static void *worker_b(void *x) {
    pthread_mutex_lock(&g_b);
    usleep(100000);
    pthread_mutex_lock(&g_a);
    return x;
}

static void *spinner(void *x) {
    pthread_mutex_lock(&g_c);
    c_held = 1;
    for (;;) spins++;
    return x;
}

static void *contender(void *x) {
    while (!c_held) usleep(1000);
    pthread_mutex_lock(&g_c);
    return x;
}

static void *cond_waiter(void *x) {
    pthread_mutex_lock(&g_cm);
    pthread_cond_wait(&g_cond, &g_cm);
    return x;
}

static void *reader(void *x) {
    char c;
    read(fds[0], &c, 1);
    return x;
}

int main(void) {
    pthread_t a, b, s, c, w, r;
    pipe(fds);
    pthread_create(&a, 0, worker_a, 0);
    pthread_create(&b, 0, worker_b, 0);
    pthread_create(&s, 0, spinner, 0);
    pthread_create(&c, 0, contender, 0);
    pthread_create(&w, 0, cond_waiter, 0);
    pthread_create(&r, 0, reader, 0);
    usleep(300000);
    pthread_join(a, 0);
    return 0;
}
"#;

/// The census row whose `at` (first frame outside libc) is in `function`.
fn row_in<'a>(census: &'a Value, function: &str) -> &'a Value {
    census["threads"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r["at"].as_str().is_some_and(|at| at.starts_with(function)))
        })
        .unwrap_or_else(|| panic!("no thread at {function}: {census}"))
}

fn tid_of(row: &Value) -> i64 {
    row["tid"].as_i64().expect("tid")
}

// #456: one call names every wait and its owner, finds the ABBA cycle and nothing
// else, tells a contended lock held by a running thread from a deadlock, and names a
// condvar wait, a join (with the joined tid) and a read on a pipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_census_finds_abba_cycle_and_names_waits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-thread-census", "census", CENSUS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "census" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");

    let census = tool(&state, "thread_census", json!({})).await;
    let a = row_in(&census, "worker_a");
    let b = row_in(&census, "worker_b");
    let (ta, tb) = (tid_of(a), tid_of(b));

    // ABBA: both waits, both owners and the one cycle.
    for (row, lock, owner) in [(a, "g_b", tb), (b, "g_a", ta)] {
        assert_eq!(row["blocked_in"], "futex", "{census}");
        assert_eq!(row["primitive"], "mutex", "{census}");
        assert!(
            row["on"]
                .as_str()
                .is_some_and(|on| on.starts_with(&format!("mutex {lock} "))),
            "{census}"
        );
        assert_eq!(row["owner_tid"].as_i64(), Some(owner), "{census}");
    }
    let mut cycle = vec![ta, tb];
    cycle.sort_unstable();
    assert_eq!(
        census["cycles"],
        json!([cycle]),
        "only the ABBA cycle: {census}"
    );
    assert_eq!(census["deadlocked"], true, "{census}");
    assert_eq!(census["runtime"], "native", "{census}");

    // A contended lock whose owner runs: waits_on_running, no cycle.
    let spinner = row_in(&census, "spinner");
    let contender = row_in(&census, "contender");
    assert_eq!(spinner["running"], true, "{census}");
    assert!(spinner["blocked_in"].is_null(), "{census}");
    assert_eq!(contender["primitive"], "mutex", "{census}");
    assert!(
        contender["on"]
            .as_str()
            .is_some_and(|on| on.starts_with("mutex g_c ")),
        "{census}"
    );
    assert_eq!(
        contender["owner_tid"].as_i64(),
        Some(tid_of(spinner)),
        "{census}"
    );
    assert_eq!(contender["waits_on_running"], true, "{census}");
    assert_eq!(
        census["waits_on_running"],
        json!([tid_of(contender)]),
        "{census}"
    );

    // A condvar wait (no owner), a join on worker_a, a read on a pipe.
    let waiter = row_in(&census, "cond_waiter");
    assert_eq!(waiter["primitive"], "condvar", "{census}");
    assert!(
        waiter["on"]
            .as_str()
            .is_some_and(|on| on.contains("g_cond")),
        "{census}"
    );
    assert!(waiter["owner_tid"].is_null(), "{census}");
    let main = census["threads"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["tid"].as_i64() == Some(pid)))
        .unwrap_or_else(|| panic!("main thread: {census}"));
    assert_eq!(main["primitive"], "pthread_join", "{census}");
    assert_eq!(main["on"], format!("thread {ta}"), "{census}");
    assert_eq!(main["owner_tid"].as_i64(), Some(ta), "{census}");
    let reader = row_in(&census, "reader");
    assert_eq!(reader["blocked_in"], "read", "{census}");
    assert!(
        reader["on"]
            .as_str()
            .is_some_and(|on| on.starts_with("fd ") && on.contains("pipe:")),
        "{census}"
    );

    // tids limits the rows, not the graph; an unknown tid is refused.
    let one = tool(&state, "thread_census", json!({ "tids": [ta] })).await;
    assert_eq!(one["threads"].as_array().map(Vec::len), Some(1), "{one}");
    assert_eq!(one["cycles"], json!([cycle]), "{one}");
    let err = call_tool("thread_census", json!({ "tids": [999_999_999] }), &state)
        .await
        .expect_err("unknown tid");
    assert!(format!("{err:#}").contains("999999999"), "{err:#}");
    // frames: a non-integer or negative value is refused, a large one clamped.
    for bad in [json!(-1), json!("x"), json!(2.5)] {
        let err = call_tool("thread_census", json!({ "frames": bad }), &state)
            .await
            .expect_err("bad frames");
        assert!(
            format!("{err:#}").contains("frames must be"),
            "{bad}: {err:#}"
        );
    }
    let wide = tool(&state, "thread_census", json!({ "frames": 1000 })).await;
    assert_eq!(wide["cycles"], json!([cycle]), "{wide}");
    tool(&state, "reset", json!({})).await;
}
