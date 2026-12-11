// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A parent that waits on a child Petard holds stopped (#468): `continue` returns
//! `blocked_on_stopped_target` instead of hanging, and only then.

use super::*;

/// Forks a child that ticks every millisecond (`child_tick`) until `child_stop` is set
/// or `argv[2]` ms passed (20 s by default), then exits 7. The parent calls `marker`
/// with the child's pid, then by `argv[1]`: `wait4` (waitpid), `waitid` (P_PID),
/// `threaded` (a thread sleeping in nanosleep, then waitpid), `nanosleep` (20 s, no
/// wait), `i386` (the i386 `waitpid`, number 7, by `int 0x80`, #821) or `any2` (a second
/// child, passed to `marker2`, then `waitpid(-1)` for both, #821). The parent exits 42
/// when it reaped the child's exit 7 (each child's, for `any2`).
const BLOCKED_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

volatile int child_stop = 0;
volatile int child_ticks = 0;
__attribute__((noinline)) void child_tick(void) { child_ticks++; }
__attribute__((noinline)) void marker(int child) { __asm__ volatile("" ::"r"(child)); }
__attribute__((noinline)) void marker2(int child) { __asm__ volatile("" ::"r"(child)); }

static long i386_waitpid(long pid) {
    long r;
    __asm__ volatile("int $0x80" : "=a"(r) : "a"(7L), "b"(pid), "c"(0L), "d"(0L) : "memory");
    return r;
}

static void child_loop(int life_ms) {
    struct timespec t = {0, 1000000};
    for (int i = 0; i < life_ms && !child_stop; i++) {
        child_tick();
        nanosleep(&t, 0);
    }
    _exit(7);
}

static void *sleeper(void *a) {
    for (;;) {
        struct timespec t = {0, 50000000};
        nanosleep(&t, 0);
    }
    return a;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "wait4";
    int life_ms = argc > 2 ? atoi(argv[2]) : 20000;
    pid_t c = fork();
    if (c == 0) child_loop(life_ms);
    marker(c);
    if (!strcmp(mode, "i386")) return i386_waitpid(c) == c ? 42 : 2;
    if (!strcmp(mode, "any2")) {
        pid_t c2 = fork();
        if (c2 == 0) child_loop(life_ms);
        marker2(c2);
        int ok = 0;
        for (int i = 0; i < 2; i++) {
            int st = 0;
            if (waitpid(-1, &st, 0) > 0 && WIFEXITED(st) && WEXITSTATUS(st) == 7) ok++;
        }
        return ok == 2 ? 42 : 1;
    }
    if (!strcmp(mode, "nanosleep")) {
        struct timespec t = {20, 0};
        nanosleep(&t, 0);
        return 3;
    }
    if (!strcmp(mode, "threaded")) {
        pthread_t th;
        pthread_create(&th, 0, sleeper, 0);
    }
    if (!strcmp(mode, "waitid")) {
        siginfo_t si;
        memset(&si, 0, sizeof si);
        if (waitid(P_PID, c, &si, WEXITED) != 0) return 2;
        return si.si_status == 7 ? 42 : 1;
    }
    int st = 0;
    if (waitpid(c, &st, 0) != c) return 2;
    return WIFEXITED(st) && WEXITSTATUS(st) == 7 ? 42 : 1;
}
"#;

/// Launch the fixture with `args` and run the parent to `marker`: its child's pid.
async fn to_marker(name: &str, args: &[&str]) -> (Arc<Mutex<AppState>>, i64, i64) {
    let (state, _root) = pthread_state(name, "blocked", BLOCKED_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "blocked", "args": args }),
    )
    .await;
    let parent = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "marker" })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let child = regs["regs"]["rdi"].as_i64().expect("rdi");
    assert!(child > 0, "{regs}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    (state, parent, child)
}

/// Attach the child and run it to `child_tick`: a target of the session, held stopped
/// at a breakpoint between tool calls. Selects the parent again. The breakpoint's id.
async fn hold_child(state: &Arc<Mutex<AppState>>, parent: i64, child: i64) -> Value {
    let attached = tool(state, "attach", json!({ "pid": child })).await;
    assert_eq!(attached["pid"].as_i64(), Some(child), "{attached}");
    tool(state, "select_target", json!({ "pid": child })).await;
    let bp = tool(state, "set_breakpoint", json!({ "addr": "child_tick" })).await;
    let stop = tool(state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    tool(state, "select_target", json!({ "pid": parent })).await;
    bp["id"].clone()
}

/// Kill and forget both targets, whatever state the test left them in.
async fn kill_both(state: &Arc<Mutex<AppState>>, parent: i64, child: i64) {
    for pid in [child, parent] {
        if call_tool("select_target", json!({ "pid": pid }), state)
            .await
            .is_ok()
        {
            let _ = call_tool("reset", json!({}), state).await;
        }
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    unsafe {
        libc::waitpid(parent as i32, std::ptr::null_mut(), libc::WNOHANG);
    }
}

/// The parent waits (`mode`) on its child, held stopped at a breakpoint: `continue`
/// returns `blocked_on_stopped_target` naming the child. Continuing the child to its
/// exit, then the parent, ends the parent normally.
async fn blocked_then_released(name: &str, mode: &str) {
    let (state, parent, child) = to_marker(name, &[mode]).await;
    let child_bp = hold_child(&state, parent, child).await;

    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "blocked_on_stopped_target", "{stop}");
    assert_eq!(reason["signal"], "SIGSTOP", "{stop}");
    assert_eq!(reason["blocked_on"]["child_pid"], child, "{stop}");
    assert_eq!(reason["blocked_on"]["children"], json!([child]), "{stop}");
    assert_eq!(
        reason["blocked_on"]["syscall"],
        mode_syscall(mode),
        "{stop}"
    );
    let note = reason["note"].as_str().unwrap_or_default();
    assert!(note.contains(&format!("select_target {child}")), "{note}");
    // Not "never": a signal may still end the wait (#821).
    assert!(note.contains("unless a signal"), "{note}");
    assert!(elapsed < 3000, "found in {elapsed} ms: {stop}");

    tool(&state, "select_target", json!({ "pid": child })).await;
    tool(&state, "remove_breakpoint", json!({ "id": child_bp })).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "child_stop", "data": "01000000" }),
    )
    .await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 7, "child: {stop}");
    tool(&state, "select_target", json!({ "pid": parent })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "parent: {stop}");
    kill_both(&state, parent, child).await;
}

fn mode_syscall(mode: &str) -> &str {
    match mode {
        "waitid" => "waitid",
        "i386" => "waitpid",
        _ => "wait4",
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_returns_when_parent_waits_on_a_stopped_traced_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    blocked_then_released("debug-468-blocked-wait4", "wait4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_returns_when_parent_waitids_on_a_stopped_traced_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    blocked_then_released("debug-468-blocked-waitid", "waitid").await;
}

// #821: the i386 waitpid (int 0x80, number 7) is found too, and named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_returns_when_parent_waits_in_the_i386_abi() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    blocked_then_released("debug-821-blocked-i386", "i386").await;
}

// #821: a wait for any child names every held child.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_any_child_names_every_held_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-821-any-child", &["any2"]).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "marker2" })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let child2 = regs["regs"]["rdi"].as_i64().expect("rdi");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let bp1 = hold_child(&state, parent, child).await;
    let bp2 = hold_child(&state, parent, child2).await;

    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "blocked_on_stopped_target", "{stop}");
    let mut both = [child, child2];
    both.sort_unstable();
    assert_eq!(reason["blocked_on"]["children"], json!(both), "{stop}");
    assert_eq!(reason["blocked_on"]["child_pid"], both[0], "{stop}");
    let note = reason["note"].as_str().unwrap_or_default();
    assert!(
        note.contains(&format!("any of pids {}, {}", both[0], both[1])),
        "{note}"
    );

    for (c, b) in [(child, bp1), (child2, bp2)] {
        tool(&state, "select_target", json!({ "pid": c })).await;
        tool(&state, "remove_breakpoint", json!({ "id": b })).await;
        tool(
            &state,
            "write_memory",
            json!({ "addr": "child_stop", "data": "01000000" }),
        )
        .await;
        let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
        assert_eq!(stop["stop_reason"]["exit_code"], 7, "child {c}: {stop}");
    }
    tool(&state, "select_target", json!({ "pid": parent })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "parent: {stop}");
    kill_both(&state, parent, child).await;
    unsafe {
        libc::kill(child2 as i32, libc::SIGKILL);
    }
}

/// `continue {timeout_ms: 3000}` on the parent: not a deadlock, so it times out (the
/// check runs about once a second, so it had two chances).
async fn not_blocked(state: &Arc<Mutex<AppState>>) {
    let (stop, _) = timed(state, "continue", json!({ "timeout_ms": 3000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
}

// A parent sleeping in nanosleep, its child held stopped: no wait, no deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_in_nanosleep_is_not_blocked_on_its_stopped_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-468-nanosleep", &["nanosleep"]).await;
    hold_child(&state, parent, child).await;
    not_blocked(&state).await;
    kill_both(&state, parent, child).await;
}

// One thread waits on the held child, another sleeps in nanosleep: not every thread
// is blocked in a wait, so no deadlock is claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_with_a_thread_outside_the_wait_is_not_blocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-468-threaded", &["threaded"]).await;
    hold_child(&state, parent, child).await;
    not_blocked(&state).await;
    kill_both(&state, parent, child).await;
}

// The parent waits on a child that is not a target of the session (never attached):
// the child may exit any time, so no deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_waiting_on_a_child_petard_does_not_hold_is_not_blocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-468-not-a-target", &["wait4"]).await;
    not_blocked(&state).await;
    kill_both(&state, parent, child).await;
}

// The parent waits on a child that runs and exits after 1.5 s: the continue sees the
// check run with nothing to find, and returns when the parent exits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_waiting_on_a_running_child_runs_to_its_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-468-running-child", &["wait4", "1500"]).await;
    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 15000 })).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{stop}");
    assert!(
        elapsed >= 1000,
        "the check had a chance to run: {elapsed} ms"
    );
    kill_both(&state, parent, child).await;
}
