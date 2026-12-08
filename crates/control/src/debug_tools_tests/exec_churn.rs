// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Threads Petard was never told about (#656): `execve` under thread creation, and
//! clone events lost with their creator.

use super::*;

/// Four threads each create a thread every 200 µs (half of them create and join one
/// more); a ticker calls `hit()` every 2 ms. After 300 ms the main thread execs the
/// same binary with `again`, which churns the same way but never execs.
const EXEC_CHURN_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
static void *dies(void *a) { return a; }
static void *nested(void *a) {
    pthread_t t;
    if (pthread_create(&t, 0, dies, 0) == 0) pthread_join(t, 0);
    return a;
}
static void *churner(void *a) {
    (void)a;
    for (;;) {
        pthread_t t;
        if (pthread_create(&t, 0, (rand() & 1) ? nested : dies, 0) == 0) pthread_detach(t);
        usleep(200);
    }
}
volatile unsigned long hits;
__attribute__((noinline)) void hit(void) { hits++; __asm__ volatile(""); }
static void *ticker(void *a) {
    (void)a;
    for (;;) { hit(); usleep(2000); }
}
int main(int argc, char **argv) {
    pthread_t t;
    pthread_create(&t, 0, ticker, 0);
    for (int i = 0; i < 4; i++) pthread_create(&t, 0, churner, 0);
    if (argc < 2 || strcmp(argv[1], "again") != 0) {
        usleep(300000);
        char *args[] = {argv[0], "again", 0};
        execv("/proc/self/exe", args);
        perror("execv");
    }
    for (;;) pause();
}
"#;

fn exec_done(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.contains("again"))
}

/// `(tid, state, tracer)` rows of `pid` that are still traced, or stopped.
fn held_threads(pid: i32) -> Vec<(i64, char, i64)> {
    thread_rows(pid)
        .into_iter()
        .filter(|r| r.2 != 0 || matches!(r.1, 't' | 'T'))
        .collect()
}

async fn churn_state(name: &str) -> Arc<Mutex<AppState>> {
    pthread_state(name, "execchurn", EXEC_CHURN_FIXTURE).await.0
}

/// Launch the churning fixture with a breakpoint on `hit` and `continue {timeout_ms:
/// 50}` until `until` holds or 10 s pass. Every call must return in time and none may
/// report the end of the process. Returns the pid and whether `until` held.
async fn churn_until(
    state: &Arc<Mutex<AppState>>,
    until: impl Fn(i32, &Value) -> bool,
) -> (i32, bool) {
    let pid = tool(state, "launch", json!({ "binary": "execchurn" })).await["pid"]
        .as_i64()
        .unwrap() as i32;
    tool(state, "set_breakpoint", json!({ "addr": "hit" })).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let (stop, ms) = timed(state, "continue", json!({ "timeout_ms": 50 })).await;
        let kind = text(&stop["stop_reason"]["kind"]);
        assert!(!matches!(kind, "exited" | "signaled"), "{stop}");
        assert!(
            ms < 2500,
            "continue took {ms} ms: {stop}, threads {:?}",
            held_threads(pid)
        );
        if until(pid, &stop) {
            return (pid, true);
        }
    }
    (pid, false)
}

/// #656: a creator killed by another thread's `execve` before Petard collected its
/// PTRACE_EVENT_CLONE left its new thread traced and unknown, in its exit stop, and
/// `de_thread` waited for it for ever: the leader sat in `D`, and every `continue`
/// timed out. Unknown traced threads are now taken over by the wait loop, so the exec
/// completes and the breakpoint, planted again in the new image, is hit. Three rounds:
/// one alone wedged only about half the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_while_threads_are_created_completes_and_hits_again() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = churn_state("exec-churn-656").await;
    for round in 0..3 {
        let (pid, done) = churn_until(&state, |pid, stop| {
            exec_done(pid) && stop["stop_reason"]["kind"] == "breakpoint"
        })
        .await;
        assert!(
            done,
            "round {round}: no breakpoint after the exec: exec'd {}, threads {:?}",
            exec_done(pid),
            held_threads(pid)
        );
        let (_, ms) = timed(&state, "reset", json!({})).await;
        assert!(ms < 2000, "round {round}: reset took {ms} ms");
        assert!(
            thread_rows(pid).is_empty(),
            "round {round}: {:?}",
            thread_rows(pid)
        );
    }
}

/// #656: `detach` around the exec leaves no thread traced or stopped, and the target
/// goes on to finish its exec.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_during_exec_under_thread_churn_lets_every_thread_go() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = churn_state("exec-churn-656-detach").await;
    let started = std::time::Instant::now();
    let (pid, _) = churn_until(&state, |pid, _| {
        exec_done(pid) || started.elapsed() > std::time::Duration::from_millis(500)
    })
    .await;
    let (_, ms) = timed(&state, "detach", json!({})).await;
    assert!(ms < 3000, "detach took {ms} ms");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while (!held_threads(pid).is_empty() || !exec_done(pid)) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (held, execd) = (held_threads(pid), exec_done(pid));
    kill_and_reap(pid);
    assert!(held.is_empty(), "after detach: {held:?}");
    assert!(execd, "exec never completed: {:?}", thread_rows(pid));
}

/// #656: `reset` around the exec kills and reaps every thread, the unknown ones
/// included: no traced zombie is left, and it does not wait out its reap limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_during_exec_under_thread_churn_reaps_every_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = churn_state("exec-churn-656-reset").await;
    let started = std::time::Instant::now();
    let (pid, _) = churn_until(&state, |pid, _| {
        exec_done(pid) || started.elapsed() > std::time::Duration::from_millis(500)
    })
    .await;
    let (_, ms) = timed(&state, "reset", json!({})).await;
    assert!(ms < 2000, "reset took {ms} ms");
    assert!(
        thread_rows(pid).is_empty(),
        "after reset: {:?}",
        thread_rows(pid)
    );
}

/// The main thread creates a worker, calls `created()`, then exits, or execs itself
/// with `again` (`argv[1] == "exec"`), which exits with 7.
const LOST_CLONE_FIXTURE: &str = r#"#include <pthread.h>
#include <string.h>
#include <unistd.h>
static void *worker(void *a) { for (;;) pause(); return a; }
__attribute__((noinline)) void created(void) { __asm__ volatile(""); }
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "again") == 0) return 7;
    pthread_t t;
    pthread_create(&t, 0, worker, 0);
    created();
    if (argc > 1 && strcmp(argv[1], "exec") == 0) {
        char *args[] = {argv[0], "again", 0};
        execv("/proc/self/exe", args);
    }
    return 0;
}
"#;

/// Launch the lost-clone fixture with `args`, its PTRACE_EVENT_CLONEs ignored as if
/// each creator had been killed before reporting one, and stop at `created()`.
async fn worker_unannounced(name: &str, args: Value) -> (Arc<Mutex<AppState>>, i32) {
    let (state, _root) = pthread_state(name, "lostclone", LOST_CLONE_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "lostclone", "args": args }),
    )
    .await["pid"]
        .as_i64()
        .unwrap() as i32;
    *crate::debug::CLONE_EVENTS_LOST_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(pid);
    tool(&state, "set_breakpoint", json!({ "addr": "created" })).await;
    let stop = bounded(&state, "continue", json!({}), pid).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(thread_rows(pid).len(), 2, "{:?}", thread_rows(pid));
    (state, pid)
}

fn clone_events_found() {
    *crate::debug::CLONE_EVENTS_LOST_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// #656: the process's end waits for every traced thread to be reaped, the unknown
/// one too: it is taken over, and the exit is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unannounced_thread_does_not_hold_up_the_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = worker_unannounced("lost-clone-656-exit", json!([])).await;
    let exiting = bounded(&state, "continue", json!({}), pid).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exited = bounded(&state, "continue", json!({}), pid).await;
    clone_events_found();
    assert_eq!(exited["stop_reason"]["kind"], "exited", "{exited}");
    assert_eq!(exited["stop_reason"]["exit_code"], 0, "{exited}");
}

/// #656: `execve` waits for every other thread to be reaped, the unknown one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unannounced_thread_does_not_hold_up_an_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = worker_unannounced("lost-clone-656-exec", json!(["exec"])).await;
    let mut kinds = Vec::new();
    loop {
        let stop = bounded(&state, "continue", json!({}), pid).await;
        let kind = text(&stop["stop_reason"]["kind"]).to_string();
        kinds.push(kind.clone());
        if matches!(kind.as_str(), "exited" | "signaled") {
            assert_eq!(stop["stop_reason"]["exit_code"], 7, "{stop}");
            break;
        }
        assert!(kinds.len() < 5, "{kinds:?}");
    }
    clone_events_found();
}

/// #656: `detach` lets the unknown thread go too: nothing is left traced or stopped,
/// and the target runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_lets_an_unannounced_thread_go() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = worker_unannounced("lost-clone-656-detach", json!([])).await;
    bounded(&state, "detach", json!({}), pid).await;
    clone_events_found();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !held_threads(pid).is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let held = held_threads(pid);
    kill_and_reap(pid);
    assert!(held.is_empty(), "after detach: {held:?}");
}

/// #656: `reset` kills and reaps the unknown thread with the rest, at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_reaps_an_unannounced_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = worker_unannounced("lost-clone-656-reset", json!([])).await;
    let (_, ms) = timed(&state, "reset", json!({})).await;
    clone_events_found();
    assert!(ms < 2000, "reset took {ms} ms");
    assert!(
        thread_rows(pid).is_empty(),
        "after reset: {:?}",
        thread_rows(pid)
    );
}

/// #664: with every clone event lost, the churning threads come in through the scan
/// for unannounced ones alone. A scan took one of them in, and hundreds stayed out of
/// the table at a stop, listed `traced: false`. Every one is in it at each stop now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_unannounced_thread_is_in_the_table_at_a_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = churn_state("lost-clone-664-churn").await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "execchurn", "args": ["again"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap() as i32;
    *crate::debug::CLONE_EVENTS_LOST_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(pid);
    tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
    let mut checked = 0;
    let mut untraced = Vec::new();
    for _ in 0..40 {
        let (stop, ms) = timed(&state, "continue", json!({ "timeout_ms": 50 })).await;
        let kind = text(&stop["stop_reason"]["kind"]).to_string();
        assert!(matches!(kind.as_str(), "breakpoint" | "timeout"), "{stop}");
        assert!(ms < 2500, "continue took {ms} ms: {stop}");
        if stop["stop_reason"]["unstopped_tids"].is_array() {
            continue;
        }
        checked += 1;
        let threads = tool(&state, "list_threads", json!({})).await;
        untraced.extend(
            threads["threads"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| t["traced"] == false)
                .map(|t| (t["tid"].clone(), t["state"].clone())),
        );
    }
    clone_events_found();
    let (_, ms) = timed(&state, "reset", json!({})).await;
    assert!(ms < 2000, "reset took {ms} ms");
    assert!(checked > 0, "every stop left threads running");
    assert!(untraced.is_empty(), "listed untraced: {untraced:?}");
}
