// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Signal events and the user's SIGSTOP merged with Petard's own.

use super::*;
use crate::debug::{InterruptAtTrapMode, InterruptAtTrapOutcome};

/// Every thread of `pid` untraced and in a job-control stop, within 5 s: a user's
/// SIGSTOP kept by `detach`. Then the user's SIGCONT.
fn stopped_untraced_then_continued(pid: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = thread_rows(pid);
        if !rows.is_empty() && rows.iter().all(|r| r.1 == 'T' && r.2 == 0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the user's stop was lost: {rows:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(pid, libc::SIGCONT) };
}

/// #614: `detach {signal: "suppress"}` at a user's SIGSTOP drops that stop: the process
/// is let go running, not stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_suppress_drops_a_users_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-suppress-sigstop", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 5000 }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    foreign_sigstop(pid, None);
    let stop = cont.await.unwrap().expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    let detached = bounded(&state, "detach", json!({ "signal": "suppress" }), pid).await;
    assert_eq!(
        detached["signal_action"]["kind"], "signal_suppressed",
        "{detached}"
    );
    assert_eq!(detached["signal_action"]["signal"], "SIGSTOP", "{detached}");
    target.runs_untraced();
}

/// Main waits for a file `usr1-now` in its directory, then raises SIGUSR1 (handled). A
/// worker waits for `go`, then parks in `vfork` until its child reads a byte from
/// stdin, then prints `back`. (While a vfork child shares the memory Petard lifts every
/// int3, so the main thread stops on a signal, not a breakpoint.)
const MERGED_SIGSTOP_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

volatile int go;

static void on_usr1(int sig) { (void)sig; }

static void *worker(void *arg) {
    char c;
    (void)arg;
    while (!go)
        usleep(1000);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    if (write(1, "back\n", 5) != 5) return 0;
    for (;;)
        usleep(2000);
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (access("usr1-now", F_OK) != 0)
        usleep(1000);
    raise(SIGUSR1);
    for (;;)
        usleep(2000);
}
"#;

/// #614: a user's SIGSTOP pending on a thread when Petard sends it its own to stop it
/// with the others: the two merge into one stop, whose siginfo is the user's. It is not
/// taken for Petard's: the next `continue` reports it, and `detach` keeps it.
/// Deterministic: the worker sleeps in `vfork` while both SIGSTOPs are queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_merged_with_petards_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("merged-user-sigstop", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "ms");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    let worker = worker_in_vfork(pid);
    foreign_sigstop(pid, Some(worker));
    // The main thread's SIGUSR1 stop: Petard then SIGSTOPs the worker too, and waits
    // for its stop.
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned once the vfork child exited")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], pid, "{stop}");
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #614: a user's SIGSTOP pending on a thread when it is attached: the attach's own
/// SIGSTOP merges into it, and the attach stop's siginfo is the user's. The first
/// `continue` reports it without resuming anything, and `detach` keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_merged_with_the_attach_stop_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-merged-user-sigstop",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    foreign_sigstop(pid, Some(worker));
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0) {
        assert!(std::time::Instant::now() < deadline, "worker never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    target.release();
    tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// `MERGED_SIGSTOP_FIXTURE` attached, its worker let go (`go`): `(target, pid, worker)`
/// with every thread stopped and the worker not yet in `vfork`.
async fn merged_fixture_attached(
    state: &Arc<Mutex<AppState>>,
    root: &Path,
) -> (PipedTarget, i32, i64) {
    let target = PipedTarget::spawn(root, "ms");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let worker = thread_rows(pid)
        .into_iter()
        .map(|r| r.0)
        .find(|&t| t != i64::from(pid))
        .expect("worker thread");
    (target, pid, worker)
}

/// #628: a stop that is not a timeout's no longer waits without bound for a thread that
/// cannot take its SIGSTOP. The main thread's SIGUSR1 stop comes while the worker sleeps
/// in `vfork` (`D`, its child waiting on stdin): `continue` returns within the 2 s grace
/// with the worker in `unstopped_tids`, the next `continue {timeout_ms}` within its
/// timeout, and once the vfork child exits the stop is collected and the target runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_with_a_thread_in_vfork_returns_in_bounded_time() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bounded-all-stop", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let started = std::time::Instant::now();
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 60000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue wedged on the thread in vfork")
        .unwrap()
        .expect("continue");
    let elapsed = started.elapsed();
    let reason = &stop["stop_reason"];
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"], pid, "{stop}");
    assert_eq!(reason["unstopped_tids"], json!([worker]), "{stop}");
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "{elapsed:?}: {stop}"
    );
    let summary = reason["thread_summary"].as_array().expect("thread_summary");
    let row = summary
        .iter()
        .find(|t| t["tid"] == worker)
        .expect("worker row");
    assert_eq!(row["state"], "D", "{stop}");
    // Still in `vfork`: the next `continue` collects, within its own timeout.
    let (again, ms) = timed(&state, "continue", json!({ "timeout_ms": 300 })).await;
    assert_eq!(again["stop_reason"]["kind"], "timeout", "{again}");
    assert_eq!(
        again["stop_reason"]["unstopped_tids"],
        json!([worker]),
        "{again}"
    );
    assert!(ms < 3000, "{ms} ms: {again}");
    target.release();
    // Out of `vfork` now: its stop is collected and the target runs again, to the
    // timeout, every thread stopped.
    while thread_rows(pid).iter().any(|r| r.1 == 'D') {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let (done, ms) = timed(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(done["stop_reason"]["kind"], "timeout", "{done}");
    assert!(
        done["stop_reason"].get("unstopped_tids").is_none(),
        "{done}"
    );
    assert!(ms < 3000, "{ms} ms: {done}");
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628 (item 4 of #614's follow-ups): the merged-SIGSTOP hold of `absorb_bystander`.
/// The worker's `PTRACE_O_TRACEVFORKDONE` is cleared, as for a thread still under other
/// options, so it leaves `vfork` with no event stop and its first report is the SIGSTOP
/// stop itself, collected while the main thread's SIGUSR1 stop is taken: the user's
/// SIGSTOP, pending first, that Petard's merged into. Held, reported by the next
/// `continue`, and kept by `detach`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_collected_beside_another_stop_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("merged-sigstop-bystander", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let options = nix::sys::ptrace::Options::PTRACE_O_TRACEEXEC
        | nix::sys::ptrace::Options::PTRACE_O_EXITKILL
        | nix::sys::ptrace::Options::PTRACE_O_TRACESYSGOOD
        | nix::sys::ptrace::Options::PTRACE_O_TRACECLONE
        | nix::sys::ptrace::Options::PTRACE_O_TRACEFORK
        | nix::sys::ptrace::Options::PTRACE_O_TRACEVFORK
        | nix::sys::ptrace::Options::PTRACE_O_TRACEEXIT;
    let w = nix::unistd::Pid::from_raw(worker as i32);
    crate::tracer::run(move || nix::sys::ptrace::setoptions(w, options))
        .await
        .unwrap()
        .expect("PTRACE_SETOPTIONS on the worker");
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    foreign_sigstop(pid, Some(worker));
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    // Within the all-stop grace: Petard's SIGSTOP is queued behind the user's by then.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert!(
        stop["stop_reason"].get("unstopped_tids").is_none(),
        "the worker's stop was collected: {stop}"
    );
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    assert_ne!(
        stop["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {stop}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628: the merged-SIGSTOP hold of `single_step_task`. The worker reports `VFORK_DONE`
/// with the user's SIGSTOP and Petard's merged and still queued; a `step` of the worker
/// takes it: the step ends there, reported as the user's SIGSTOP, and `detach` keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_taken_by_a_step_is_reported_and_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("merged-sigstop-step", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    foreign_sigstop(pid, Some(worker));
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    bounded(&state, "select_thread", json!({ "tid": worker }), pid).await;
    // A step from the `VFORK_DONE` stop first ends with its trap at the syscall's
    // return, before any signal is taken; the next one takes the SIGSTOP.
    let mut step = bounded(&state, "step", json!({}), pid).await;
    if step["stop_reason"]["signal"] == "SIGTRAP" {
        step = bounded(&state, "step", json!({}), pid).await;
    }
    assert_eq!(step["stop_reason"]["kind"], "signal", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGSTOP", "{step}");
    assert_eq!(step["stop_reason"]["tid"], worker, "{step}");
    assert_ne!(
        step["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {step}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628: the merged-SIGSTOP hold of a step-off. The thread sits on a breakpoint with the
/// user's SIGSTOP queued and Petard's merged behind it (`queue_own_sigstop_for_test`: the
/// SIGSTOP `stop_other_tasks` leaves queued when the thread traps as it is sent). The
/// step-off takes it: reported once as the user's, the instruction still runs (the hit
/// is not reported again), and no second SIGSTOP stop follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_taken_by_a_step_off_is_reported_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("merged-sigstop-step-off", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t622" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    foreign_sigstop(pid as i32, Some(pid));
    state
        .lock()
        .await
        .session
        .queue_own_sigstop_for_test(pid as i32);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_ne!(
        stop["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_ne!(rip, bp["addr"].as_u64(), "the step-off finished: {stop}");
    let mut reported = 1u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(hits, reported, "report {reported} repeats a hit: {stop}");
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(reported, 3, "{stop}");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
}

/// #637: a SIGCONT discards the SIGSTOP Petard queued for a thread that could not take
/// it (the worker, in `vfork`). Petard still counted it as on its way and never sent
/// another, so every later `continue` handed back with the worker in `unstopped_tids`
/// and never resumed the target. Another SIGSTOP is sent: the worker is collected and
/// the target runs again, every thread stopped at the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unstopped_threads_sigstop_discarded_by_a_sigcont_is_sent_again() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("sigcont-unstopped", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 60000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue wedged")
        .unwrap()
        .expect("continue");
    assert_eq!(
        stop["stop_reason"]["unstopped_tids"],
        json!([worker]),
        "{stop}"
    );
    unsafe { libc::kill(pid, libc::SIGCONT) };
    let sigpnd = proc_status(worker, "SigPnd:").expect("worker status");
    assert_eq!(
        u64::from_str_radix(&sigpnd, 16).unwrap() & (1 << (libc::SIGSTOP - 1)),
        0,
        "the SIGCONT discarded the worker's SIGSTOP"
    );
    target.release();
    // The SIGCONT itself stops a thread once (`signal_policy` stops it by default).
    let mut seen = Vec::new();
    for _ in 0..5 {
        let (s, ms) = timed(&state, "continue", json!({ "timeout_ms": 300 })).await;
        let r = &s["stop_reason"];
        assert!(ms < 3000, "{ms} ms: {s}");
        assert!(
            r["kind"] == "timeout" || r["signal"] == "SIGCONT",
            "{s}, after {seen:?}"
        );
        seen.push((r["kind"].clone(), r["unstopped_tids"].clone(), ms));
    }
    let ran = |(kind, unstopped, ms): &(Value, Value, u64)| {
        kind == "timeout" && unstopped.is_null() && *ms >= 300
    };
    assert!(
        seen[2..].iter().all(ran),
        "the target runs again, every thread stopped at the end: {seen:?}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// Creates and joins four threads, then calls `joined`.
const BORN_FIXTURE: &str = r#"#include <pthread.h>
static void *worker(void *a) { return a; }
__attribute__((noinline)) void joined(void) { __asm__ volatile(""); }
int main(void) {
    for (int i = 0; i < 4; i++) {
        pthread_t t;
        pthread_create(&t, 0, worker, 0);
        pthread_join(t, 0);
    }
    joined();
    return 0;
}
"#;

/// #628 item 5: a thread an attach took over that was born traced under an earlier
/// session's options, kept in another stop with its start-up SIGSTOP still queued
/// (`Task::startup_sigstop_queued`). That SIGSTOP reads as `SI_USER` from pid 0, as one
/// sent from outside the pid namespace would, and Petard shares the target's pid
/// namespace here, so pid 0 is someone else's: it must still be taken as the start-up
/// stop and swallowed, not reported. `BORN_AS_ADOPTED_FOR` enters each new thread in
/// that state; its start-up SIGSTOP is the kernel's real one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_startup_sigstop_of_a_thread_taken_over_is_not_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("startup-sigstop-queued", "born", BORN_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "born" })).await["pid"]
        .as_i64()
        .unwrap() as i32;
    struct Unset;
    impl Drop for Unset {
        fn drop(&mut self) {
            *crate::debug::BORN_AS_ADOPTED_FOR
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _unset = Unset;
    *crate::debug::BORN_AS_ADOPTED_FOR.lock().unwrap() = Some(pid);
    tool(&state, "set_breakpoint", json!({ "addr": "joined" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["threads_created"], 4, "{stop}");
    let stop = cont_to_exit(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// `argv[1]` threads (3 by default) each spin for 10 ms and call `hit()`, all at about
/// the same time, once every thread is started: a barrier, so no thread hits while main
/// is still in `pthread_create` (a clone stop, no trap: #1012). A SIGCONT handler counts
/// into `conts`. With `pass`, main instead runs `tick()` six times with handlers for
/// SIGUSR1, then exits with 0 if exactly one SIGUSR1 came, with `si_value` 0x77.
const TICK_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
volatile unsigned long hits, conts, ticks, usr1s, usr1_value;
__attribute__((noinline)) void hit(void) { hits++; __asm__ volatile(""); }
__attribute__((noinline)) void tick(void) { ticks++; }
static void on_cont(int sig) { (void)sig; conts++; }
static void on_usr1(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    usr1s++;
    usr1_value = (unsigned long)si->si_value.sival_int;
}
static long now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000L + ts.tv_nsec / 1000;
}
static pthread_barrier_t all_started;
static void *spin(void *a) {
    pthread_barrier_wait(&all_started);
    for (;;) { long t = now_us(); while (now_us() - t < 10000) {} hit(); }
    return a;
}
int main(int argc, char **argv) {
    signal(SIGCONT, on_cont);
    if (argc > 1 && strcmp(argv[1], "pass") == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_usr1;
        sa.sa_flags = SA_SIGINFO | SA_RESTART;
        sigaction(SIGUSR1, &sa, 0);
        for (int i = 0; i < 6; i++) tick();
        return usr1s == 1 && usr1_value == 0x77 ? 0 : 3;
    }
    int threads = argc > 1 ? atoi(argv[1]) : 3;
    if (argc > 2 && strcmp(argv[2], "usr1") == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_usr1;
        sa.sa_flags = SA_SIGINFO | SA_RESTART;
        sigaction(SIGUSR1, &sa, 0);
    }
    if (threads < 1) threads = 1;
    pthread_barrier_init(&all_started, 0, (unsigned)threads);
    for (int i = 1; i < threads; i++) { pthread_t t; pthread_create(&t, 0, spin, 0); }
    spin(0);
}
"#;

/// `sig` is pending for the whole process `pid` (`ShdPnd`).
fn shared_pending(pid: i32, sig: i32) -> bool {
    proc_status(pid as i64, "ShdPnd:")
        .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
        .is_some_and(|m| m & (1 << (sig - 1)) != 0)
}

/// Launch `binary` with `args` and a breakpoint on `hit`, then `continue {timeout_ms}`
/// with the timeout's SIGSTOP losing the race to a breakpoint stop: that interrupt is
/// then lost, its SIGSTOP queued for the process until a stopped thread takes it
/// (`OWED_SIGSTOPS_TAKEN`). The race used to be left to chance, a few hundred
/// `timeout_ms: 10` tries, and under load all of them could lose it (#712):
/// `INTERRUPT_AT_TRAP_FOR` now sends that SIGSTOP right after the trap, with every
/// thread trapped.
async fn interrupt_lost_to_a_breakpoint_in(
    state: &Arc<Mutex<AppState>>,
    binary: &str,
    args: Value,
) -> i32 {
    interrupt_lost_at_trap(state, binary, args, InterruptAtTrapMode::EveryThreadTrapped).await
}

/// `INTERRUPT_AT_TRAP_FOR` armed for `pid` with `mode`, cleared on drop, a panic's
/// unwinding included, so no later `continue` of a reused pid finds it set (#717).
struct InterruptAtTrapArmed;

impl InterruptAtTrapArmed {
    fn arm(pid: i32, mode: InterruptAtTrapMode) -> InterruptAtTrapArmed {
        *interrupt_at_trap_hook() = Some(crate::debug::InterruptAtTrap {
            pid,
            mode,
            outcome: None,
        });
        InterruptAtTrapArmed
    }

    fn outcome(&self) -> Option<InterruptAtTrapOutcome> {
        interrupt_at_trap_hook().and_then(|h| h.outcome)
    }
}

impl Drop for InterruptAtTrapArmed {
    fn drop(&mut self) {
        *interrupt_at_trap_hook() = None;
    }
}

fn interrupt_at_trap_hook() -> std::sync::MutexGuard<'static, Option<crate::debug::InterruptAtTrap>>
{
    crate::debug::INTERRUPT_AT_TRAP_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `interrupt_lost_to_a_breakpoint_in`, the other threads in the state `mode` asks for.
/// A try is repeated only when the hook sent nothing (no trap came first, or the threads
/// were not in that state, `NotReached`): such a try loses nothing. Once the SIGSTOP is
/// sent, the state must follow.
async fn interrupt_lost_at_trap(
    state: &Arc<Mutex<AppState>>,
    binary: &str,
    args: Value,
    mode: InterruptAtTrapMode,
) -> i32 {
    let pid = tool(state, "launch", json!({ "binary": binary, "args": args })).await["pid"]
        .as_i64()
        .unwrap() as i32;
    tool(state, "set_breakpoint", json!({ "addr": "hit" })).await;
    let taken = || crate::debug::OWED_SIGSTOPS_TAKEN.load(std::sync::atomic::Ordering::SeqCst);
    let mut seen = Vec::new();
    for _ in 0..10 {
        let before = taken();
        let armed = InterruptAtTrapArmed::arm(pid, mode);
        let stop = bounded(state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
        let outcome = armed.outcome();
        drop(armed);
        if outcome == Some(InterruptAtTrapOutcome::Sent) {
            assert_eq!(
                stop["stop_reason"]["kind"], "breakpoint",
                "{mode:?}: {stop}"
            );
            assert!(
                taken() > before || shared_pending(pid, libc::SIGSTOP),
                "{mode:?}: the SIGSTOP sent at the trap was not left owed: {stop}"
            );
            return pid;
        }
        seen.push(format!("{outcome:?}: {}", stop["stop_reason"]));
    }
    tool(state, "reset", json!({})).await;
    panic!("{mode:?}: no trap with the threads in that state: {seen:?}");
}

/// `interrupt_lost_to_a_breakpoint_in` the tick fixture with `threads` threads.
async fn interrupt_lost_to_a_breakpoint(state: &Arc<Mutex<AppState>>, threads: u32) -> i32 {
    interrupt_lost_to_a_breakpoint_in(state, "tick", json!([threads.to_string()])).await
}

/// #656, #664: a `continue {timeout_ms}` whose SIGSTOP lost the race to a breakpoint
/// leaves it queued for the process. With no other thread to stop, no thread had a
/// SIGSTOP of Petard's to show for it, and `detach` let the target go with it: the
/// target stopped (state T) at once. It now runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_after_an_interrupt_lost_to_a_breakpoint_lets_the_target_run() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("lost-interrupt-detach", "tick", TICK_FIXTURE).await;
    for round in 0..3 {
        let pid = interrupt_lost_to_a_breakpoint(&state, 1).await;
        bounded(&state, "detach", json!({}), pid).await;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        kill_and_reap(pid);
        assert!(
            rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "round {round}: {rows:?}"
        );
    }
}

/// #664: a user's `kill -STOP` sent while the target is stopped stays queued, beside
/// the SIGSTOPs of Petard's that the workers have not taken (they hit the breakpoint
/// too, first). `detach` discarded it with them (SIGCONT), and the target ran on. It
/// is kept: the target is left stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_a_users_sigstop_sent_while_stopped() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("user-sigstop-while-stopped", "tick", TICK_FIXTURE).await;
    for _ in 0..3 {
        let pid = tool(&state, "launch", json!({ "binary": "tick" })).await["pid"]
            .as_i64()
            .unwrap() as i32;
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        let stop = bounded(&state, "continue", json!({}), pid).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        foreign_sigstop(pid, None);
        bounded(&state, "detach", json!({}), pid).await;
        stopped_untraced_then_continued(pid);
        kill_and_reap(pid);
    }
}

/// #664: the same after a `continue {timeout_ms}` whose SIGSTOP lost the race to a
/// breakpoint. That SIGSTOP stayed queued, the user's merged into it (one is queued
/// per signal number), and `detach` discarded both. It is now discarded before the
/// stop is reported, so the user's is queued on its own and kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_a_users_sigstop_sent_after_an_interrupt_lost_to_a_breakpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("user-sigstop-lost-interrupt", "tick", TICK_FIXTURE).await;
    for _ in 0..3 {
        let pid = interrupt_lost_to_a_breakpoint(&state, 3).await;
        foreign_sigstop(pid, None);
        bounded(&state, "detach", json!({}), pid).await;
        stopped_untraced_then_continued(pid);
        kill_and_reap(pid);
    }
}

/// #675: a lost interrupt's SIGSTOP is taken by a stopped thread, not discarded with a
/// SIGCONT: nothing is left queued for the process, and the program's SIGCONT handler
/// never runs, whether a `step` or a `continue` resumes the thread next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_interrupts_sigstop_is_taken_without_a_sigcont() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("lost-interrupt-taken", "tick", TICK_FIXTURE).await;
    let pid = interrupt_lost_to_a_breakpoint(&state, 1).await;
    assert!(
        !shared_pending(pid, libc::SIGSTOP),
        "the SIGSTOP is still queued"
    );
    assert!(!shared_pending(pid, libc::SIGCONT), "a SIGCONT is queued");
    let step = bounded(&state, "step", json!({}), pid).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let stop = bounded(&state, "continue", json!({}), pid).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(read_u64_at(&state, "conts").await, 0);
    tool(&state, "reset", json!({})).await;
}

/// `argv[1]`: a file the SIGCONT handler appends `C` to. `argv[2]` threads (1 by
/// default) each spin for 10 ms and call `hit()`. With `argv[3]` `busy`, one more
/// thread spins without ever calling `hit()`: it is always running. It sets `busy_ran` at
/// each loop, and the others call `hit()` only with it set: a test that clears it while
/// the target is stopped knows that a later hit came after the busy thread ran (#1012).
/// With `argv[3]` `blockusr1`, every thread blocks SIGUSR1 and one is left pending for
/// the process.
const CONT_FILE_FIXTURE: &str = r#"#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
volatile unsigned long hits, busy_loops, busy_ran;
static int busy_mode;
static void *busy(void *a) { for (;;) { busy_loops++; busy_ran = 1; } return a; }
static int fd = -1;
__attribute__((noinline)) void hit(void) { hits++; __asm__ volatile(""); }
static void on_cont(int sig) { (void)sig; if (fd >= 0) write(fd, "C", 1); }
static long now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000L + ts.tv_nsec / 1000;
}
static void *spin(void *a) {
    for (;;) {
        long t = now_us();
        while (now_us() - t < 10000) {}
        if (busy_mode) while (!busy_ran) {}
        hit();
    }
    return a;
}
int main(int argc, char **argv) {
    fd = open(argv[1], O_WRONLY | O_CREAT | O_APPEND, 0644);
    signal(SIGCONT, on_cont);
    int threads = argc > 2 ? atoi(argv[2]) : 1;
    busy_mode = argc > 3 && strcmp(argv[3], "busy") == 0;
    if (argc > 3 && strcmp(argv[3], "blockusr1") == 0) {
        sigset_t s;
        sigemptyset(&s);
        sigaddset(&s, SIGUSR1);
        sigprocmask(SIG_BLOCK, &s, 0);
        kill(getpid(), SIGUSR1);
    }
    for (int i = 1; i < threads; i++) { pthread_t t; pthread_create(&t, 0, spin, 0); }
    if (busy_mode) { pthread_t t; pthread_create(&t, 0, busy, 0); }
    spin(0);
}
"#;

/// Times the SIGCONT handler of `CONT_FILE_FIXTURE` ran.
fn sigconts_handled(file: &std::path::Path) -> usize {
    std::fs::read(file).map(|b| b.len()).unwrap_or(0)
}

/// `kill -CONT` from another process.
fn foreign_sigcont(pid: i32) {
    // SAFETY: the helper only makes a raw syscall and exits.
    let sender = unsafe { libc::fork() };
    assert!(sender >= 0, "fork");
    if sender == 0 {
        unsafe { libc::_exit(libc::kill(pid, libc::SIGCONT)) };
    }
    let mut sent = -1;
    unsafe { libc::waitpid(sender, &mut sent, 0) };
    assert_eq!(sent, 0, "SIGCONT from the helper");
}

/// #675: a user's `kill -CONT` while the target is stopped after a lost interrupt
/// merged into the SIGCONT Petard had queued to discard that interrupt's SIGSTOP, and was
/// taken back as Petard's: never reported, never handled. It is reported and reaches
/// the program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigcont_after_an_interrupt_lost_to_a_breakpoint_reaches_the_program() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("user-sigcont-lost", "conts", CONT_FILE_FIXTURE).await;
    for round in 0..3 {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_to_a_breakpoint_in(
            &state,
            "conts",
            json!([file.to_str().unwrap(), "1"]),
        )
        .await;
        foreign_sigcont(pid);
        let mut seen = Vec::new();
        for _ in 0..4 {
            let stop = bounded(&state, "continue", json!({ "timeout_ms": 100 }), pid).await;
            let r = &stop["stop_reason"];
            seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
        }
        assert!(
            seen.iter().any(|s| s == "signal:SIGCONT"),
            "round {round}: {seen:?}"
        );
        assert_eq!(sigconts_handled(&file), 1, "round {round}: {seen:?}");
        tool(&state, "reset", json!({})).await;
    }
}

/// #675: `detach` after a lost interrupt, with one thread or with workers whose
/// SIGSTOPs of Petard's are still queued behind their breakpoint hits, discarded those
/// with a SIGCONT, whose handler the program ran once let go. They are taken before the
/// detach: the handler runs only for a real SIGCONT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_after_an_interrupt_lost_to_a_breakpoint_runs_no_sigcont_handler() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-no-sigcont", "conts", CONT_FILE_FIXTURE).await;
    for (round, threads) in [1, 3, 1, 3].into_iter().enumerate() {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_to_a_breakpoint_in(
            &state,
            "conts",
            json!([file.to_str().unwrap(), threads.to_string()]),
        )
        .await;
        bounded(&state, "detach", json!({}), pid).await;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        let handled = sigconts_handled(&file);
        if handled == 0 {
            foreign_sigcont(pid);
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let after_real = sigconts_handled(&file);
        kill_and_reap(pid);
        assert!(
            rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "round {round} ({threads} threads): {rows:?}"
        );
        assert_eq!(handled, 0, "round {round} ({threads} threads)");
        assert_eq!(after_real, 1, "round {round}: a real SIGCONT is handled");
    }
}

/// #676 (2): a lost interrupt's SIGSTOP queued for the process beside a signal the
/// program blocks and that is lower-numbered (SIGUSR1, pending for the process) was not
/// taken by a stopped thread: the blocked signal was counted as dequeued first. `detach`
/// then discarded the SIGSTOP with a SIGCONT, whose handler the program ran. A blocked
/// signal is not dequeued: the SIGSTOP is taken, the SIGUSR1 stays pending, and the
/// handler runs only for a real SIGCONT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_interrupts_sigstop_is_taken_past_a_blocked_lower_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("lost-interrupt-blocked", "conts", CONT_FILE_FIXTURE).await;
    for (round, threads) in [1, 3].into_iter().enumerate() {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_to_a_breakpoint_in(
            &state,
            "conts",
            json!([file.to_str().unwrap(), threads.to_string(), "blockusr1"]),
        )
        .await;
        assert!(
            shared_pending(pid, libc::SIGUSR1),
            "round {round} ({threads} threads): the blocked SIGUSR1 is not pending"
        );
        let still_queued = shared_pending(pid, libc::SIGSTOP);
        bounded(&state, "detach", json!({}), pid).await;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        let handled = sigconts_handled(&file);
        if handled == 0 {
            foreign_sigcont(pid);
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let after_real = sigconts_handled(&file);
        kill_and_reap(pid);
        assert!(
            !still_queued,
            "round {round} ({threads} threads): the SIGSTOP is still queued"
        );
        assert!(
            rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "round {round} ({threads} threads): {rows:?}"
        );
        assert_eq!(handled, 0, "round {round} ({threads} threads)");
        assert_eq!(after_real, 1, "round {round}: a real SIGCONT is handled");
    }
}

/// `SWALLOW_LATE` set to `n` takes of a queued SIGSTOP, cleared on drop, a panic's
/// unwinding included.
struct SwallowLate;

impl SwallowLate {
    fn arm(n: usize) -> SwallowLate {
        crate::debug::SWALLOW_LATE.store(n, std::sync::atomic::Ordering::SeqCst);
        SwallowLate
    }

    fn left(&self) -> usize {
        crate::debug::SWALLOW_LATE.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for SwallowLate {
    fn drop(&mut self) {
        crate::debug::SWALLOW_LATE.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// `continue {timeout_ms: 100}` three times: every stop a breakpoint or a timeout, none
/// a SIGSTOP of Petard's reported as a signal.
async fn no_sigstop_reported(state: &Arc<Mutex<AppState>>, pid: i32, what: &str) {
    for _ in 0..3 {
        let stop = bounded(state, "continue", json!({ "timeout_ms": 100 }), pid).await;
        let kind = text(&stop["stop_reason"]["kind"]).to_string();
        assert!(
            matches!(kind.as_str(), "breakpoint" | "timeout"),
            "{what}: {stop}"
        );
    }
}

/// #676: the tracer late in a take of a lost interrupt's SIGSTOP (preempted past the
/// 100 ms grace while the thread it resumed stopped on that SIGSTOP) still sent the
/// thread its prod, and took the stop for the prod's: the SIGSTOP the thread took was
/// not counted, and the prod, still queued to the thread, was no longer Petard's
/// (`sigstop_pending` cleared): a `detach` took it for a user's and left the thread
/// stopped (state T). The take is counted now and the prod taken too: `detach`, at once
/// or after more stops (none of them a SIGSTOP), lets the target run with no SIGCONT
/// handler run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_tracer_takes_a_lost_interrupts_sigstop_and_its_prod() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("late-take-owed", "conts", CONT_FILE_FIXTURE).await;
    let rounds = [(1, false), (3, false), (1, true), (3, true)];
    for (round, (threads, more_stops)) in rounds.into_iter().enumerate() {
        let file = root.join(format!("conts-{round}"));
        let late = SwallowLate::arm(1);
        let pid = interrupt_lost_to_a_breakpoint_in(
            &state,
            "conts",
            json!([file.to_str().unwrap(), threads.to_string()]),
        )
        .await;
        assert_eq!(late.left(), 0, "round {round}: no take was late");
        drop(late);
        let what = format!("round {round} ({threads} threads)");
        assert!(!shared_pending(pid, libc::SIGSTOP), "{what}: still queued");
        if more_stops {
            no_sigstop_reported(&state, pid, &what).await;
        }
        bounded(&state, "detach", json!({}), pid).await;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        let handled = sigconts_handled(&file);
        kill_and_reap(pid);
        assert!(
            rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "{what}: {rows:?}"
        );
        assert_eq!(handled, 0, "{what}");
    }
}

/// #676: the same at `detach`, whose takes of the workers' own SIGSTOPs of Petard's
/// (queued behind their breakpoint hits) were all late: each prod left queued was taken
/// for a user's SIGSTOP, so `detach` kept it and left those threads stopped (state T).
/// The prods are taken too now: every thread runs on, with no SIGCONT handler run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_with_a_late_tracer_lets_every_thread_run() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("late-take-detach", "conts", CONT_FILE_FIXTURE).await;
    for round in 0..3 {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_to_a_breakpoint_in(
            &state,
            "conts",
            json!([file.to_str().unwrap(), "3"]),
        )
        .await;
        let late = SwallowLate::arm(64);
        bounded(&state, "detach", json!({}), pid).await;
        let late_takes = 64 - late.left();
        drop(late);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        let handled = sigconts_handled(&file);
        kill_and_reap(pid);
        assert!(
            rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "round {round} ({late_takes} late takes): {rows:?}"
        );
        assert_eq!(handled, 0, "round {round} ({late_takes} late takes)");
    }
}

/// `interrupt_lost_at_trap` the SIGCONT-file fixture with `threads` threads that hit the
/// breakpoint and one busy thread that never does, still running when the SIGSTOP is
/// sent: it stops on its own SIGSTOP from Petard, the process's left queued (#717).
async fn interrupt_lost_with_a_thread_running(
    state: &Arc<Mutex<AppState>>,
    file: &std::path::Path,
    threads: u32,
) -> i32 {
    interrupt_lost_at_trap(
        state,
        "conts",
        json!([file.to_str().unwrap(), threads.to_string(), "busy"]),
        InterruptAtTrapMode::ThreadsRunning,
    )
    .await
}

/// #717: a lost interrupt whose SIGSTOP was sent while a thread still ran, that thread
/// then stopped by its own SIGSTOP from Petard (a thread takes its own signals before
/// the process's): the process's SIGSTOP is taken from the queue as with every thread
/// trapped, without a SIGCONT. Nothing is left queued, and the next `continue` runs
/// every thread, the busy one included, with no SIGCONT handler run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_lost_with_a_thread_running_is_taken_without_a_sigcont() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("lost-interrupt-running", "conts", CONT_FILE_FIXTURE).await;
    for (round, threads) in [1, 3].into_iter().enumerate() {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_with_a_thread_running(&state, &file, threads).await;
        assert!(
            !shared_pending(pid, libc::SIGSTOP),
            "round {round} ({threads} threads): the SIGSTOP is still queued"
        );
        assert!(
            !shared_pending(pid, libc::SIGCONT),
            "round {round} ({threads} threads): a SIGCONT is queued"
        );
        // Hits the other spinning threads made meanwhile are held and reported first,
        // without a resume: at most one per spinning thread, then every thread runs.
        // `busy_ran` cleared, a hit that comes from a resume waits for the busy thread
        // to run (#1012: a hit right after the resume, before the scheduler ran the busy
        // thread under load, looked like a busy thread left stopped). Not resumed, it
        // never runs: the spinning threads wait, and the `continue` times out.
        let loops = read_u64_at(&state, "busy_loops").await;
        let cleared = tool(
            &state,
            "write_memory",
            json!({ "addr": "busy_ran", "data": "0000000000000000" }),
        )
        .await;
        assert_eq!(cleared["ok"], true, "{cleared}");
        let mut resumed = false;
        for _ in 0..threads {
            let stop = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
            if read_u64_at(&state, "busy_loops").await > loops {
                resumed = true;
                break;
            }
        }
        assert!(
            resumed,
            "round {round} ({threads} threads): the busy thread was not resumed"
        );
        assert_eq!(
            sigconts_handled(&file),
            0,
            "round {round} ({threads} threads)"
        );
        tool(&state, "reset", json!({})).await;
    }
}

/// #717: `detach` after a lost interrupt whose SIGSTOP was sent while a thread still
/// ran (`interrupt_lost_with_a_thread_running`) lets every thread run, and the program's
/// SIGCONT handler runs only for a real SIGCONT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_after_an_interrupt_lost_with_a_thread_running_runs_no_sigcont_handler() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("detach-running-no-sigcont", "conts", CONT_FILE_FIXTURE).await;
    for (round, threads) in [1, 3, 1, 3].into_iter().enumerate() {
        let file = root.join(format!("conts-{round}"));
        let pid = interrupt_lost_with_a_thread_running(&state, &file, threads).await;
        bounded(&state, "detach", json!({}), pid).await;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let rows = thread_rows(pid);
        let handled = sigconts_handled(&file);
        if handled == 0 {
            foreign_sigcont(pid);
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let after_real = sigconts_handled(&file);
        kill_and_reap(pid);
        assert!(
            rows.len() == threads as usize + 1
                && rows.iter().all(|r| matches!(r.1, 'R' | 'S') && r.2 == 0),
            "round {round} ({threads} threads): {rows:?}"
        );
        assert_eq!(handled, 0, "round {round} ({threads} threads)");
        assert_eq!(after_real, 1, "round {round}: a real SIGCONT is handled");
    }
}

/// #665 (N2a): at the stop for a user's SIGSTOP, a pass-through SIGUSR1 (`stop: false`)
/// that a step-off took is held beside it. `detach` let the thread go with the SIGUSR1
/// only: the user's stop was lost and the target ran to its end. Both are kept now: the
/// target is left stopped, and once continued it handles the SIGUSR1, siginfo intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_a_users_sigstop_held_beside_a_pass_through_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("user-sigstop-pass-through", "tick", TICK_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "tick", "args": ["pass"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false, "pass": true }),
    )
    .await;
    // A breakpoint on the store into `ticks`, found with a watchpoint, so its step-off
    // runs with the signals already queued.
    let entry = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "ticks", "kind": "watch_write", "len": 8 }),
    )
    .await;
    let mut store = None;
    for _ in 0..12 {
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        let step = tool(&state, "step", json!({})).await;
        if step["stop_reason"]["kind"] == "watchpoint" {
            store = rip;
            break;
        }
    }
    let store = store.expect("the store into ticks");
    tool(&state, "remove_breakpoint", json!({ "id": entry["id"] })).await;
    tool(&state, "remove_breakpoint", json!({ "id": watch["id"] })).await;
    tool(&state, "set_breakpoint", json!({ "addr": store })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    sigqueue_636(pid, libc::SIGUSR1, 0x77);
    foreign_sigstop(pid as i32, None);
    wait_shared_pending(pid, libc::SIGSTOP);
    wait_shared_pending(pid, libc::SIGUSR1);
    let mut seen = Vec::new();
    loop {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
        if r["kind"] == "signal" && r["signal"] == "SIGSTOP" {
            break;
        }
        assert!(seen.len() < 6 && r["kind"] != "exiting", "{seen:?}");
    }
    bounded(&state, "detach", json!({}), pid as i32).await;
    stopped_untraced_then_continued(pid as i32);
    let status = detached_exit_status(pid as i32, std::time::Duration::from_secs(20))
        .await
        .unwrap_or(-1);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "status {status:#x}: the SIGUSR1 was lost or changed; stops {seen:?}"
    );
}

/// `nthreads` threads in all (read from the file `nthreads`, else 1), each sleeping in
/// a `usleep` loop; `ready` once they are made.
const N_THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <unistd.h>

static void *worker(void *arg) { (void)arg; for (;;) usleep(1000); }

int main(void) {
    pthread_t t;
    int n = 1;
    FILE *f = fopen("nthreads", "r");
    if (f) {
        if (fscanf(f, "%d", &n) != 1) n = 1;
        fclose(f);
    }
    for (int i = 1; i < n; i++)
        pthread_create(&t, 0, worker, 0);
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    for (;;)
        usleep(1000);
}
"#;

/// `N_THREADS_FIXTURE` with `n` threads, attached, stopped at a user's SIGSTOP (sent
/// to the process, or with `to_worker` to a worker with `tgkill`) that a `continue`
/// reported.
async fn at_a_users_sigstop(
    name: &str,
    n: usize,
    to_worker: bool,
) -> (Arc<Mutex<AppState>>, PipedTarget) {
    let (state, root) = pthread_state(name, "nt", N_THREADS_FIXTURE).await;
    std::fs::write(root.join("nthreads"), n.to_string()).unwrap();
    let target = PipedTarget::spawn(&root, "nt");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let worker = thread_rows(pid)
        .iter()
        .map(|r| r.0)
        .find(|&t| t != pid as i64);
    assert_eq!(worker.is_some(), n > 1, "{:?}", thread_rows(pid));
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 5000 }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    foreign_sigstop(pid, worker.filter(|_| to_worker));
    let stop = cont.await.unwrap().expect("continue");
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    (state, target)
}

/// #676: a `continue` from a reported user SIGSTOP ends that stop (a resume does not
/// deliver a SIGSTOP), so a `detach` after it lets the target go running, whatever its
/// thread count and wherever the SIGSTOP was sent; `detach` at the reported stop keeps
/// it, for every thread count too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_continued_past_is_not_kept_by_detach_for_any_thread_count() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for n in [1, 2, 3, 8] {
        for to_worker in [false, true].into_iter().filter(|&w| !w || n > 1) {
            for continues in [0, 1, 3] {
                let name = format!("sigstop-continued-{n}-{to_worker}-{continues}");
                let (state, mut target) = at_a_users_sigstop(&name, n, to_worker).await;
                let pid = target.pid();
                for _ in 0..continues {
                    let more = bounded(&state, "continue", json!({ "timeout_ms": 300 }), pid).await;
                    assert_eq!(more["stop_reason"]["kind"], "timeout", "{more}");
                }
                bounded(&state, "detach", json!({}), pid).await;
                if continues == 0 {
                    stopped_untraced_then_continued(pid);
                }
                target.runs_untraced();
            }
        }
    }
}

/// #676: each user's SIGSTOP is a stop of its own. One sent to a worker while the
/// target is stopped at another (reported) one is reported by the next `continue`, and
/// a `detach` there keeps it: the target is left stopped, every thread of it. So
/// whether `detach` after some `continue`s leaves the target stopped depends on whether
/// the last stop reported was a user's SIGSTOP, not on the thread count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_users_sigstop_is_reported_and_kept_by_detach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut target) = at_a_users_sigstop("sigstop-second", 3, false).await;
    let pid = target.pid();
    let worker = thread_rows(pid)
        .iter()
        .map(|r| r.0)
        .find(|&t| t != pid as i64);
    foreign_sigstop(pid, worker);
    let second = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
    assert_eq!(second["stop_reason"]["kind"], "signal", "{second}");
    assert_eq!(second["stop_reason"]["signal"], "SIGSTOP", "{second}");
    assert_eq!(second["stop_reason"]["tid"].as_i64(), worker, "{second}");
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.runs_untraced();
}

/// Threads of the active target `pid` with a SIGSTOP queued to themselves (`SigPnd`),
/// not to the process, but for one at a syscall-entry stop (a new thread under the mask
/// watch, #719), which keeps Petard's queued while the target stays stopped (#676).
/// With the `list_threads` read.
async fn own_sigstop_queued(state: &Arc<Mutex<AppState>>, pid: i32) -> (Vec<i64>, Value) {
    let listed = tool(state, "list_threads", json!({})).await;
    let queued = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["syscall"]["at_entry"] != true)
        .filter_map(|t| t["tid"].as_i64())
        .filter(|&tid| {
            proc_status(tid, "SigPnd:")
                .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
                .is_some_and(|m| m & (1 << (libc::SIGSTOP - 1)) != 0)
        })
        .collect();
    assert_eq!(listed["pid"].as_i64(), Some(pid as i64), "{listed}");
    (queued, listed)
}

/// A `continue` of the tick fixture with 3 threads whose workers all trap before they
/// take the SIGSTOP of Petard's that stops them with the others
/// (`InterruptAtTrapMode::EveryThreadTrapped`): each holds its trap. Returns the pid
/// and a thread holding its trap that is not the current one.
async fn workers_trapped_first(state: &Arc<Mutex<AppState>>) -> (i32, i64) {
    let pid = interrupt_lost_to_a_breakpoint(state, 3).await;
    let listed = tool(state, "list_threads", json!({})).await;
    let worker = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["current"] == false && !t["held_stop"].is_null())
        .and_then(|t| t["tid"].as_i64())
        .unwrap_or_else(|| panic!("no other thread holds its trap: {listed}"));
    (pid, worker)
}

/// #676 item 3: a thread that trapped before it took the SIGSTOP of Petard's that
/// stops it with the others has that SIGSTOP taken at the stop, not left queued to it
/// until its next resume or `detach`. A user's SIGSTOP sent to it (`tgkill`) while the
/// target was stopped merged into Petard's, was taken for it, and `detach` let the
/// target go running. It is queued on its own now, and kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_to_a_worker_that_trapped_first_is_kept_by_detach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("user-sigstop-trapped-worker", "tick", TICK_FIXTURE).await;
    for _ in 0..3 {
        let (pid, worker) = workers_trapped_first(&state).await;
        foreign_sigstop(pid, Some(worker));
        bounded(&state, "detach", json!({}), pid).await;
        stopped_untraced_then_continued(pid);
        kill_and_reap(pid);
    }
}

/// #676 item 3: taking a trapped thread's SIGSTOP at the stop leaves its trap held as
/// it was: the next `continue`s report each held hit at `hit` without resuming, then
/// the target runs on to further hits, with no SIGSTOP reported and none left queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_trapped_first_keeps_its_hit_once_its_sigstop_is_taken() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("trapped-worker-hit-kept", "tick", TICK_FIXTURE).await;
    let (pid, worker) = workers_trapped_first(&state).await;
    let (queued, listed) = own_sigstop_queued(&state, pid).await;
    assert!(
        queued.is_empty(),
        "SIGSTOPs of Petard's still queued to {queued:?}: {listed}"
    );
    let mut reported = Vec::new();
    let mut stops = Vec::new();
    for _ in 0..6 {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
        stops.push(stop["stop_reason"].clone());
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        assert!(
            text(&stop["stop_reason"]["location"]).starts_with("hit"),
            "{stop}"
        );
        reported.push(stop["stop_reason"]["tid"].as_i64().unwrap_or(0));
    }
    assert!(reported.contains(&worker), "{worker} not in {reported:?}");
    let (queued, listed) = own_sigstop_queued(&state, pid).await;
    assert!(
        queued.is_empty() && !shared_pending(pid, libc::SIGSTOP),
        "a SIGSTOP is queued: own {queued:?}, stops {stops:?}, threads {listed}"
    );
    tool(&state, "reset", json!({})).await;
}

/// `SEND_IN_HOLDING_SWALLOW` armed with `sig` (to the thread, or `to_process`), cleared
/// on drop, a panic's unwinding included.
struct SendInHoldingSwallowArmed;

impl SendInHoldingSwallowArmed {
    fn arm(sig: i32, to_process: bool) -> SendInHoldingSwallowArmed {
        *send_in_holding_swallow_hook() = Some(crate::debug::SendInHoldingSwallow {
            sig,
            to_process,
            sent_to: None,
        });
        SendInHoldingSwallowArmed
    }

    fn sent_to(&self) -> Option<i32> {
        send_in_holding_swallow_hook().and_then(|h| h.sent_to)
    }
}

impl Drop for SendInHoldingSwallowArmed {
    fn drop(&mut self) {
        *send_in_holding_swallow_hook() = None;
    }
}

fn send_in_holding_swallow_hook(
) -> std::sync::MutexGuard<'static, Option<crate::debug::SendInHoldingSwallow>> {
    crate::debug::SEND_IN_HOLDING_SWALLOW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// #676: a user's `kill -STOP` sent while a trapped thread is resumed to take its own
/// SIGSTOP of Petard's, with the interrupt's SIGSTOP still owed for the process, merged
/// into that one and was swallowed with it: `detach` let the target go running. The
/// owed one is taken first now, so the user's is queued on its own and kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_kill_stop_during_a_trapped_threads_take_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("user-kill-stop-in-take", "tick", TICK_FIXTURE).await;
    for round in 0..3 {
        let armed = SendInHoldingSwallowArmed::arm(libc::SIGSTOP, true);
        let pid = interrupt_lost_to_a_breakpoint(&state, 3).await;
        assert!(
            armed.sent_to().is_some(),
            "round {round}: no trapped thread's take"
        );
        drop(armed);
        bounded(&state, "detach", json!({}), pid).await;
        stopped_untraced_then_continued(pid);
        kill_and_reap(pid);
    }
}

/// #676: a signal sent to a trapped thread just as it is resumed to take its own
/// SIGSTOP of Petard's is the one it dequeues first. It already holds its trap, so the
/// signal is queued to it again, not dropped: the program's handler runs for it exactly
/// once, and the thread's held hit is still reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_sent_during_a_trapped_threads_take_is_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("signal-in-take", "tick", TICK_FIXTURE).await;
    let armed = SendInHoldingSwallowArmed::arm(libc::SIGUSR1, false);
    let pid = interrupt_lost_to_a_breakpoint_in(&state, "tick", json!(["3", "usr1"])).await;
    let thread = armed.sent_to().expect("no trapped thread's take") as i64;
    drop(armed);
    let mut stops = Vec::new();
    for _ in 0..8 {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
        stops.push(stop["stop_reason"].clone());
    }
    let held_hit = stops
        .iter()
        .any(|s| s["kind"] == "breakpoint" && s["tid"].as_i64() == Some(thread));
    let usr1_stops = stops.iter().filter(|s| s["signal"] == "SIGUSR1").count();
    assert!(held_hit, "{thread}'s held hit was not reported: {stops:?}");
    assert!(usr1_stops <= 1, "{stops:?}");
    assert_eq!(read_u64_at(&state, "usr1s").await, 1, "{stops:?}");
    tool(&state, "reset", json!({})).await;
}
