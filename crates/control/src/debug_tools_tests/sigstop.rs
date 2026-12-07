// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Signal events and the user's SIGSTOP merged with Petard's own.

use super::*;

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
