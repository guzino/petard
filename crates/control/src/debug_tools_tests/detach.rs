// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `detach`: held signals, late threads, watchpoints and the user's SIGSTOP.

use super::*;

/// #604: a thread whose attach stop does not come in time makes attach fail. A killable
/// sleep holds its SIGSTOP, so it is still traced then; it must not stay that way with
/// nobody acting on it: it is detached at its next stop and runs on, and a signal sent
/// to it meanwhile still reaches its handler. The limit is lowered for this target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_timeout_detaches_the_late_thread_at_its_next_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-timeout-late-thread",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((pid, std::time::Duration::from_millis(300)));
    let attached = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await;
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    let err = attached
        .expect("attach returned")
        .expect_err("attach gives up on the worker in vfork");
    assert!(
        format!("{err:#}").contains(&format!("thread {worker} did not take its attach stop")),
        "{err:#}"
    );
    let rows = thread_rows(pid);
    assert!(
        rows.iter().any(|r| r.0 == i64::from(pid) && r.2 == 0),
        "leader let go at once: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.0 == worker && r.2 != 0),
        "worker still traced in vfork: {rows:?}"
    );
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    target.release();
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// #604: a signal a worker takes before its attach SIGSTOP is reported with its tid,
/// not only the leader's, and goes with the detach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_reports_a_workers_held_signal_with_its_tid() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-worker-held-signal",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    // attach waits for the worker's SIGSTOP, which comes once the vfork child is gone.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0) {
        assert!(std::time::Instant::now() < deadline, "worker never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // Lower-numbered than SIGSTOP: dequeued first, once the vfork returns.
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    target.release();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    assert_eq!(
        attached["signals_on_resume_by_thread"],
        json!([{ "tid": worker, "signals": ["SIGUSR1"] }]),
        "{attached}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// Main spins until `go`, then stores through NULL (SIGSEGV) and, if it survives,
/// prints `survived` and runs on. A worker prints `usr1` once its SIGUSR1 handler ran.
const DETACH_SIGNAL_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

volatile int go;
static volatile sig_atomic_t got;
static void on_usr1(int sig) { (void)sig; got = 1; }

static void *worker(void *arg) {
    (void)arg;
    for (;;) {
        if (got) {
            got = 0;
            if (write(1, "usr1\n", 5) != 5) return 0;
        }
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (!go)
        ;
    *(volatile int *)16 = 0;
    if (write(1, "survived\n", 9) != 9) return 1;
    for (;;)
        usleep(2000);
}
"#;

/// A `DETACH_SIGNAL_FIXTURE` target attached and stopped with two held signals: its
/// worker's SIGUSR1 (a reported stop) and main's SIGSEGV, the current thread's. Then
/// `detach` with `args`; `skip_fault` first moves rip past the faulting store.
async fn detach_at_a_fault(name: &str, args: Value, skip_fault: bool) -> (PipedTarget, Value, i32) {
    let (state, root) = pthread_state(name, "dsig", DETACH_SIGNAL_FIXTURE).await;
    let target = PipedTarget::spawn(&root, "dsig");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let worker = thread_rows(pid)
        .into_iter()
        .find(|r| r.0 != i64::from(pid))
        .expect("worker thread")
        .0;
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 10000 }), pid).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"], worker, "{stop}");
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    bounded(&state, "select_thread", json!({ "tid": pid }), pid).await;
    let mut steps = 0;
    let fault = loop {
        let step = bounded(&state, "step", json!({}), pid).await;
        let reason = &step["stop_reason"];
        if reason["kind"] == "signal" && reason["signal"] != "SIGTRAP" {
            break step;
        }
        steps += 1;
        assert!(steps < 500, "main never reached the fault: {step}");
    };
    assert_eq!(fault["stop_reason"]["signal"], "SIGSEGV", "{fault}");
    assert_eq!(fault["stop_reason"]["tid"], pid, "{fault}");
    if skip_fault {
        let next = next_insn(&state).await;
        bounded(&state, "set_regs", json!({ "regs": { "rip": next } }), pid).await;
    }
    let detached = bounded(&state, "detach", args, pid).await;
    (target, detached, pid)
}

/// #604: `detach {signal: "suppress"}` at a SIGSEGV stop, with rip moved past the
/// fault, drops the SIGSEGV: the process lives on, untraced. Only the current thread's
/// signal is dropped: the worker still gets its held SIGUSR1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_with_suppress_at_a_fault_keeps_the_process_alive() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (mut target, detached, pid) = detach_at_a_fault(
        "detach-suppress-fault",
        json!({ "signal": "suppress" }),
        true,
    )
    .await;
    let action = &detached["signal_action"];
    assert_eq!(action["kind"], "signal_suppressed", "{detached}");
    assert_eq!(action["signal"], "SIGSEGV", "{detached}");
    assert_eq!(action["tid"], pid, "{detached}");
    target.expect_lines(&["survived", "usr1"]);
    target.runs_untraced();
}

/// #604: a plain `detach` at a SIGSEGV stop delivers the SIGSEGV, as `continue` would:
/// the real parent sees signal 11. A named signal replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_at_a_fault_delivers_the_held_signal_or_its_replacement() {
    use std::os::unix::process::ExitStatusExt;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (mut target, detached, _) =
        detach_at_a_fault("detach-deliver-fault", json!({}), true).await;
    assert!(detached.get("signal_action").is_none(), "{detached}");
    let status = target.ended();
    assert_eq!(status.signal(), Some(libc::SIGSEGV), "{status:?}");

    let (mut target, detached, _) = detach_at_a_fault(
        "detach-replace-fault",
        json!({ "signal": "SIGTERM" }),
        false,
    )
    .await;
    assert_eq!(
        detached["signal_action"]["kind"], "signal_replaced",
        "{detached}"
    );
    assert_eq!(
        detached["signal_action"]["replacement"], "SIGTERM",
        "{detached}"
    );
    let status = target.ended();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// #613: each worker gets a SIGUSR1 while stopped; a `continue` reports one of those
/// signal stops and holds the others unreported (a second `continue` reports another
/// without resuming). `detach` delivers every one of them exactly once: the reported
/// ones held for the next resume and the unreported held stops alike. With `suppress`
/// only the current thread's is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_delivers_every_threads_held_signal_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-held-stops", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let workers = loop {
        let workers: Vec<i64> = thread_rows(pid)
            .into_iter()
            .map(|r| r.0)
            .filter(|t| *t != i64::from(pid))
            .collect();
        if workers.len() == 3 {
            break workers;
        }
        assert!(std::time::Instant::now() < deadline, "{workers:?}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let mut expected = 0;
    for cycle in 0..6 {
        bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        for w in &workers {
            unsafe { libc::syscall(libc::SYS_tgkill, pid, *w as i32, libc::SIGUSR1) };
        }
        for _ in 0..(1 + cycle % 2) {
            let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
            assert_eq!(
                stop["stop_reason"]["signal"], "SIGUSR1",
                "cycle {cycle}: {stop}"
            );
        }
        let args = if cycle == 5 {
            json!({ "signal": "suppress" })
        } else {
            json!({})
        };
        bounded(&state, "detach", args, pid).await;
        expected += if cycle == 5 { 2 } else { 3 };
        let want = format!("count {expected}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        while seen.last() != Some(&want) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = target
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("cycle {cycle}: no `{want}`; saw {seen:?}"));
            seen.push(line);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(line) = target.lines.try_recv() {
            panic!("cycle {cycle}: a signal delivered twice: {line} after {want}");
        }
        let rows = thread_rows(pid);
        assert!(
            rows.iter().all(|r| r.2 == 0 && !matches!(r.1, 't' | 'T')),
            "cycle {cycle}: {rows:?}"
        );
    }
    target.runs_untraced();
}

/// #613: an attach gives up on a worker in `vfork`, which stays queued to be detached
/// at its next stop. A second attach takes it over instead of leaving it untraced
/// (it would die of the session's first int3): every thread is traced, and the
/// worker's breakpoint hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattach_takes_over_a_thread_an_attach_gave_up_on() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("reattach-late-thread", "wvs", WORKER_VFORK_STDIN_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((pid, std::time::Duration::from_millis(300)));
    let first = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await;
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    let err = first
        .expect("attach returned")
        .expect_err("first attach gives up");
    assert!(format!("{err:#}").contains("within 300ms"), "{err:#}");
    assert!(
        thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0),
        "worker queued, still traced: {:?}",
        thread_rows(pid)
    );
    // The second attach waits for the worker's stop, which comes once its vfork ends.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("second attach");
    let rows = thread_rows(pid);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.2 != 0),
        "every thread traced: {rows:?} after {attached}"
    );
    let listed = bounded(&state, "list_threads", json!({}), pid).await;
    for t in listed["threads"].as_array().expect("threads") {
        assert_ne!(t["traced"], false, "{listed}");
    }
    bounded(&state, "set_breakpoint", json!({ "addr": "on_usr1" }), pid).await;
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    let mut stops = Vec::new();
    loop {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
        let reason = stop["stop_reason"].clone();
        stops.push(reason.to_string());
        match text(&reason["kind"]) {
            "breakpoint" => {
                assert_eq!(reason["tid"], worker, "{stops:?}");
                break;
            }
            "signal" | "timeout" if stops.len() < 4 => {}
            _ => panic!("worker's breakpoint never hit: {stops:?}"),
        }
    }
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// A forked helper process, SIGKILLed and reaped when dropped (a failed assertion
/// included).
struct KilledPid(libc::pid_t);

impl Drop for KilledPid {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

/// #613: a worker another tracer holds cannot be traced: attach fails as a whole and
/// lets go of the threads it did trace, rather than return a session with that worker
/// untraced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_fails_when_a_worker_cannot_be_traced() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-worker-refused", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let worker = thread_rows(pid)
        .into_iter()
        .map(|r| r.0)
        .find(|t| *t != i64::from(pid))
        .expect("a worker");
    // Another tracer: a child that seizes the worker (no stop) and waits to be killed.
    let other = unsafe { libc::fork() };
    assert!(other >= 0, "fork");
    if other == 0 {
        unsafe {
            if libc::ptrace(libc::PTRACE_SEIZE, worker as libc::pid_t, 0, 0) != 0 {
                libc::_exit(1);
            }
            loop {
                libc::pause();
            }
        }
    }
    let other = KilledPid(other);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid)
        .iter()
        .any(|r| r.0 == worker && r.2 == i64::from(other.0))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "worker never seized: {:?}",
            thread_rows(pid)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let out = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await
    .expect("attach returned");
    let rows = thread_rows(pid);
    drop(other);
    let err = out.expect_err("attach must fail with a worker it cannot trace");
    assert!(
        format!("{err:#}").contains(&format!("thread {worker} cannot be traced")),
        "{err:#}"
    );
    assert!(
        rows.iter().all(|r| r.0 == worker || r.2 == 0),
        "every other thread let go: {rows:?}"
    );
    target.runs_untraced();
}

/// Main waits for `go`, parks in `vfork` until its child reads a byte from stdin, then
/// prints `back` and bumps `counter` every 2 ms.
const LEADER_VFORK_COUNTER_FIXTURE: &str = r#"#include <stdio.h>
#include <unistd.h>

volatile int go;
volatile int counter;

int main(void) {
    char c;
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    while (!go)
        usleep(1000);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    printf("back\n");
    for (;;) {
        counter++;
        usleep(2000);
    }
}
"#;

/// A `LEADER_VFORK_COUNTER_FIXTURE` target attached with a write watchpoint on
/// `counter`, then detached while a timed-out `continue` left the leader in `vfork`:
/// the leader is still traced, its DR7 armed, queued to be detached at its next stop.
async fn detached_in_vfork_with_a_watchpoint(
    name: &str,
) -> (Arc<Mutex<AppState>>, PipedTarget, i32) {
    let (state, root) = pthread_state(name, "lvc", LEADER_VFORK_COUNTER_FIXTURE).await;
    let target = PipedTarget::spawn(&root, "lvc");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "set_breakpoint",
        json!({ "addr": "counter", "kind": "watch_write", "len": 4 }),
        pid,
    )
    .await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 500 }), pid).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let detached = bounded(&state, "detach", json!({}), pid).await;
    assert_eq!(detached["detach_pending_tids"], json!([pid]), "{detached}");
    (state, target, pid)
}

/// #613: a thread left traced by a detach (its `continue` timed out in `vfork`) is
/// detached at its next stop with its session's watchpoint disarmed: once the vfork
/// returns it runs on untraced, writing the watched word, and no SIGTRAP kills it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_pending_thread_is_let_go_with_its_watchpoints_disarmed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, mut target, _) = detached_in_vfork_with_a_watchpoint("detach-pending-dr7").await;
    target.release();
    target.expect_lines(&["back"]);
    target.runs_untraced();
    std::thread::sleep(std::time::Duration::from_millis(300));
    target.runs_untraced();
}

/// #613: a re-attach takes over the leader still queued from that detach. The old
/// session's watchpoint must not fire in the new one, nor kill the target after the
/// next detach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_leader_keeps_no_stale_watchpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut target, pid) = detached_in_vfork_with_a_watchpoint("adopted-leader-dr7").await;
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("re-attach");
    assert!(
        thread_rows(pid).iter().all(|r| r.2 != 0),
        "{:?}",
        thread_rows(pid)
    );
    for _ in 0..3 {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 300 }), pid).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "the old watchpoint fired: {stop}"
        );
    }
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #613: a user's SIGSTOP (sent by another process) that a `continue` stops on is the
/// target's, not Petard's: `detach` delivers it, and the process stays stopped until
/// the user's SIGCONT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_a_users_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-user-sigstop", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 5000 }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // From another process: SIGSTOPs from this one are Petard's own.
    let sender = unsafe { libc::fork() };
    assert!(sender >= 0, "fork");
    if sender == 0 {
        unsafe { libc::_exit(libc::kill(pid, libc::SIGSTOP)) };
    }
    let mut sent = -1;
    unsafe { libc::waitpid(sender, &mut sent, 0) };
    assert_eq!(sent, 0, "kill -STOP from the helper");
    let stop = cont.await.unwrap().expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = thread_rows(pid);
        if rows.iter().all(|r| r.1 == 'T' && r.2 == 0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the user's stop was lost: {rows:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(pid, libc::SIGCONT) };
    target.runs_untraced();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_threads_reports_blocking_syscalls_in_a_deadlock() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-threads-blocked", "blocked", BLOCKED_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "blocked" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "all_parked" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let listed = tool(&state, "list_threads", json!({})).await;
    let threads = listed["threads"].as_array().unwrap();
    let named = |name: &str| {
        threads
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("thread named {name}: {listed}"))
    };
    for t in threads {
        for key in ["cpu", "utime_ms", "stime_ms", "voluntary_ctxt_switches"] {
            assert!(t[key].is_u64(), "{key}: {t}");
        }
        assert!(text(&t["sig_blocked"]).starts_with("0x"), "{t}");
        assert!(t.get("unavailable").is_none(), "{t}");
    }

    // Main is on the breakpoint, not in a syscall.
    let main = threads.iter().find(|t| t["tid"] == pid).unwrap();
    assert!(main["syscall"].is_null(), "{main}");

    // Each deadlocked worker waits on the mutex the other holds.
    for (name, waits_on) in [("worker-ab", "lock_b"), ("worker-ba", "lock_a")] {
        let t = named(name);
        let sc = &t["syscall"];
        assert_eq!(sc["name"], "futex", "{t}");
        assert_eq!(sc["interrupted"], true, "{t}");
        assert_eq!(sc["futex"]["op_name"], "FUTEX_WAIT_PRIVATE", "{t}");
        assert!(
            text(&sc["futex"]["uaddr_location"]).starts_with(waits_on),
            "{t}"
        );
        let wchan = &t["wchan_before_stop"];
        assert!(wchan.is_null() || text(wchan).contains("futex"), "{t}");
    }

    let reader = named("reader");
    assert_eq!(reader["syscall"]["name"], "read", "{reader}");
    assert_eq!(reader["syscall"]["interrupted"], true, "{reader}");
    assert!(
        text(&reader["syscall"]["fd"]["target"]).starts_with("pipe:"),
        "{reader}"
    );
    let sleeper = named("sleeper");
    assert_eq!(sleeper["syscall"]["name"], "clock_nanosleep", "{sleeper}");
    assert_eq!(
        sleeper["syscall"]["restart"], "ERESTART_RESTARTBLOCK",
        "{sleeper}"
    );
    assert_eq!(sleeper["syscall"]["restarted"], false, "{sleeper}");
    let spinner = named("spinner");
    assert!(spinner["syscall"].is_null(), "{spinner}");

    // epoll_wait and recv with SO_RCVTIMEO return EINTR to the program instead of
    // restarting.
    let poller = named("poller");
    let sc = &poller["syscall"];
    assert!(text(&sc["name"]).starts_with("epoll_"), "{poller}");
    assert_eq!(sc["interrupted"], true, "{poller}");
    assert!(sc["restart"].is_null(), "{poller}");
    assert!(
        text(&sc["fd"]["target"]).starts_with("anon_inode:"),
        "{poller}"
    );
    let wchan = &poller["wchan_before_stop"];
    // The kernel symbol is `ep_poll` (fs/eventpoll.c); kernels that hide wchan give null.
    assert!(
        wchan.is_null() || ["epoll", "ep_poll"].iter().any(|s| text(wchan).contains(s)),
        "{poller}"
    );
    let receiver = named("receiver");
    let sc = &receiver["syscall"];
    assert_eq!(sc["name"], "recvfrom", "{receiver}");
    assert_eq!(sc["interrupted"], true, "{receiver}");
    assert!(sc["restart"].is_null(), "{receiver}");
    assert!(
        text(&sc["fd"]["target"]).starts_with("socket:"),
        "{receiver}"
    );

    // int 0x80 from a 64-bit thread: i386 numbers and registers.
    let reader32 = named("reader32");
    let sc = &reader32["syscall"];
    assert_eq!(sc["abi"], "i386", "{reader32}");
    assert_eq!(sc["nr"], 3, "{reader32}");
    assert_eq!(sc["name"], "read", "{reader32}");
    assert_eq!(sc["args"][2], 1, "{reader32}");
    assert!(text(&sc["fd"]["target"]).starts_with("pipe:"), "{reader32}");
    assert_eq!(reader["syscall"]["abi"], "x86_64", "{reader}");

    // After a resume the sleeper is in restart_syscall; it still reports its nanosleep.
    let first_sleep = sleeper["syscall"].clone();
    tool(&state, "set_breakpoint", json!({ "addr": "parked_again" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let listed = tool(&state, "list_threads", json!({})).await;
    let threads = listed["threads"].as_array().unwrap();
    let named = |name: &str| {
        threads
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("thread named {name}: {listed}"))
    };
    let sleeper = named("sleeper");
    let sc = &sleeper["syscall"];
    assert_eq!(sc["name"], "clock_nanosleep", "{sleeper}");
    assert_eq!(sc["nr"], first_sleep["nr"], "{sleeper}");
    assert_eq!(sc["args"], first_sleep["args"], "{sleeper}");
    assert_eq!(sc["restarted"], true, "{sleeper}");
    assert_eq!(sc["restart"], "ERESTART_RESTARTBLOCK", "{sleeper}");
    assert_eq!(named("worker-ab")["syscall"]["name"], "futex", "{listed}");
    assert!(named("poller")["syscall"]["restart"].is_null(), "{listed}");
    assert_eq!(named("reader32")["syscall"]["abi"], "i386", "{listed}");

    let reset = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "reset", json!({})),
    )
    .await
    .expect("reset returned");
    assert_eq!(reset["ok"], true, "{reset}");
}
