// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A raw `clone(CLONE_VM)` child kept as a task is in its own thread group (#810):
//! every `tgkill` Petard sends it names that tgid, not the leader's (ESRCH).

use super::*;

/// `cvm <mode>`: the parent clones a child (`CLONE_VM`, exit signal 0: a clone event's
/// child, kept as a task in its own thread group), waits for it (`__WALL`), calls
/// `finish()` and exits 42 when the child ended with 0, else with the child's status.
///
/// Child modes: `sig` calls `probe()`, then waits up to 2 s for one SIGUSR1 and one
/// SIGUSR2 (handlers count them) and ends 0 when each came once; `take` calls `probe()`
/// and ends; `sys` traps `getpid` with seccomp (`SECCOMP_RET_TRAP`) and calls
/// `do_getpid` (its `syscall` at `do_getpid+5`), ending 0 when SIGSYS came once with
/// SYS_SECCOMP; `sleep` sleeps 3 s in `do_nanosleep` (its `syscall` at
/// `do_nanosleep+5`).
const CVM_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

volatile unsigned long usr1s, usr2s, c_sys, sys_code, slept;
static char stack[256 * 1024] __attribute__((aligned(16)));
long do_getpid(void);
long do_nanosleep(const struct timespec *req, struct timespec *rem);
__asm__(".text\n"
        ".globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n"
        " mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n"
        ".globl do_nanosleep\n.type do_nanosleep,@function\ndo_nanosleep:\n"
        " mov $35, %eax\n syscall\n ret\n.size do_nanosleep,.-do_nanosleep\n");

__attribute__((noinline)) void probe(void) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void finish(void) { __asm__ volatile("" ::: "memory"); }

static void on_usr1(int sig) { (void)sig; usr1s++; }
static void on_usr2(int sig) { (void)sig; usr2s++; }
static void on_sys(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    c_sys++;
    sys_code = (unsigned long)(long)si->si_code;
}

static int child_main(void *arg) {
    const char *mode = arg;
    if (!strcmp(mode, "sys")) {
        if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) return 7;
        struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog prog = {4, f};
        if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog)) return 8;
        do_getpid();
        return c_sys == 1 && sys_code == 1 ? 0 : 9;
    }
    if (!strcmp(mode, "sleep")) {
        struct timespec ts = {3, 0}, rem;
        long r;
        while ((r = do_nanosleep(&ts, &rem)) == -4)
            ts = rem;
        slept = 1;
        return r == 0 ? 0 : 9;
    }
    probe();
    if (!strcmp(mode, "sig")) {
        for (int i = 0; i < 2000 && !(usr1s && usr2s); i++)
            usleep(1000);
        return usr1s == 1 && usr2s == 1 ? 0 : 9;
    }
    return 0;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "take";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_flags = SA_RESTART;
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, 0);
    sa.sa_handler = on_usr2;
    sigaction(SIGUSR2, &sa, 0);
    sa.sa_flags = SA_SIGINFO;
    sa.sa_sigaction = on_sys;
    sigaction(SIGSYS, &sa, 0);
    int pid = clone(child_main, stack + sizeof stack, CLONE_VM, (void *)mode);
    if (pid < 0)
        return 2;
    int st = 0;
    if (waitpid(pid, &st, __WALL) != pid)
        return 3;
    int child = WIFEXITED(st) ? WEXITSTATUS(st) : 100 + (st & 0x7f);
    finish();
    return child == 0 ? 42 : child;
}
"#;

/// Launch `cvm <mode>` with a breakpoint on `at`; the child's hit, its tid returned
/// (not the leader's).
async fn child_at(name: &str, mode: &str, at: &str) -> (Arc<Mutex<AppState>>, i64, i64, Value) {
    let (state, _root) = pthread_state(name, "cvm", CVM_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "cvm", "args": [mode] })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": at })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let child = hit["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(child, pid, "the child's hit: {hit}");
    assert_eq!(
        proc_status(child, "Tgid:").map(|t| t.trim().to_string()),
        Some(child.to_string()),
        "the child is in its own thread group"
    );
    (state, pid, child, bp)
}

/// `continue` to the target's exit: every stop's `kind:signal`, the exit's code.
async fn run_to_exit(state: &Arc<Mutex<AppState>>) -> (Vec<String>, Value) {
    let mut seen = Vec::new();
    for _ in 0..10 {
        let stop = cont(state).await;
        let r = &stop["stop_reason"];
        seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
        if r["kind"] == "exiting" {
            return (seen, r["exit_code"].clone());
        }
    }
    (seen, Value::Null)
}

fn sigstop_pending_to(tid: i64) -> bool {
    proc_status(tid, "SigPnd:")
        .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
        .is_some_and(|m| m & (1 << (libc::SIGSTOP - 1)) != 0)
}

// #810: a signal a task took and cannot have delivered on its next resume is queued to
// it again (`requeue_signal_with`, from the holding take of #676, the step-offs of #617,
// the step over a syscall of #657 and more), with its siginfo (`rt_tgsigqueueinfo`) or
// without (`tgkill`). Every caller names the target's leader: a task in another thread
// group is named with its own tgid. With the leader's both calls failed with ESRCH and
// the signal was lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_requeued_to_a_clone_vm_child_is_delivered() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, child, bp) = child_at("debug-810-requeue", "sig", "probe").await;
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1", "SIGUSR2"], "stop": false, "pass": true }),
    )
    .await;
    let c32 = child as i32;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let me = std::process::id() as i32;
    for (sig, si) in [
        (libc::SIGUSR1, None),
        (
            libc::SIGUSR2,
            Some(crate::siginfo::SigInfo::sent_by(libc::SIGUSR2, me, uid)),
        ),
    ] {
        let s = state.clone();
        crate::tracer::run(move || {
            s.blocking_lock()
                .session
                .requeue_signal_for_test(c32, sig, si)
        })
        .await
        .unwrap();
        let pending = proc_status(child, "SigPnd:")
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .unwrap_or(0);
        assert_ne!(
            pending & (1 << (sig - 1)),
            0,
            "signal {sig} not queued to the child"
        );
    }
    let (seen, code) = run_to_exit(&state).await;
    assert_eq!(read_u64_at(&state, "usr1s").await, 1, "{seen:?}");
    assert_eq!(read_u64_at(&state, "usr2s").await, 1, "{seen:?}");
    assert_eq!(code, 42, "{seen:?}");
}

// #810: the step over the child's seccomp-trapped `syscall`, its fallback SIGSTOP forced
// (`SYSCALL_STEP_TRAP_TIMEOUT_FOR`, as in #657), sends that SIGSTOP to the child with its
// own tgid: it is queued to the child, Petard's, and never reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_step_over_a_clone_vm_childs_syscall_stops_it_with_its_tgid() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    struct Unset;
    impl Drop for Unset {
        fn drop(&mut self) {
            *crate::debug::SYSCALL_STEP_TRAP_TIMEOUT_FOR
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _unset = Unset;
    let (state, pid, child, bp) = child_at("debug-810-sysstep", "sys", "do_getpid+5").await;
    *crate::debug::SYSCALL_STEP_TRAP_TIMEOUT_FOR.lock().unwrap() = Some(pid as i32);
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let s = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(s["stop_reason"]["signal"], "SIGSYS", "{s}");
    assert_eq!(s["stop_reason"]["tid"].as_i64(), Some(child), "{s}");
    assert!(
        sigstop_pending_to(child),
        "the fallback's SIGSTOP did not reach the child: {s}"
    );
    let (seen, code) = run_to_exit(&state).await;
    assert!(!seen.iter().any(|s| s.contains("SIGSTOP")), "{seen:?}");
    assert_eq!(read_u64_at(&state, "c_sys").await, 1, "{seen:?}");
    assert_eq!(code, 42, "{seen:?}");
}

// #810: a step of the child bounded by `timeout_ms` over a call that blocks
// (`nanosleep`, 3 s) stops it with a SIGSTOP of Petard's sent with the child's tgid
// (#722): the step ends as a timeout at once, not when the call returns. The call is
// made anew on the next `continue`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bounded_step_of_a_clone_vm_child_stops_it_with_its_tgid() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, child, bp) = child_at("debug-810-stepbound", "sleep", "do_nanosleep+5").await;
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let started = std::time::Instant::now();
    let s = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({ "timeout_ms": 300 })),
    )
    .await
    .expect("step returned");
    let took = started.elapsed();
    assert_eq!(s["stop_reason"]["kind"], "timeout", "{s}");
    assert!(
        took < std::time::Duration::from_millis(2500),
        "the step waited for the call ({took:?}): {s}"
    );
    assert_eq!(read_u64_at(&state, "slept").await, 0, "{s}");
    let (seen, code) = run_to_exit(&state).await;
    assert!(!seen.iter().any(|s| s.contains("SIGSTOP")), "{seen:?}");
    assert_eq!(read_u64_at(&state, "slept").await, 1, "{seen:?}");
    assert_eq!(code, 42, "{seen:?} (child {child})");
}

// #810: the take of a SIGSTOP of Petard's queued to the child prods it with a SIGSTOP of
// its own when it does not stop at once. The prod is sent at once here
// (`SWALLOW_PROD_AT_ONCE`), whether or not the child has stopped by the first look:
// named with the child's tgid, `tgkill` accepts it (with the leader's: ESRCH), and the
// SIGSTOP and the prod are both taken: nothing is left queued, and nothing is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_take_of_a_clone_vm_childs_sigstop_prods_it_with_its_tgid() {
    use std::sync::atomic::Ordering::SeqCst;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    struct Unset;
    impl Drop for Unset {
        fn drop(&mut self) {
            crate::debug::SWALLOW_PROD_AT_ONCE.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _unset = Unset;
    let (state, _pid, child, bp) = child_at("debug-810-take", "take", "probe").await;
    let c32 = child as i32;
    let s = state.clone();
    crate::tracer::run(move || s.blocking_lock().session.queue_own_sigstop_for_test(c32))
        .await
        .unwrap();
    assert!(sigstop_pending_to(child), "queued to the child");
    let prods = crate::debug::SWALLOW_PRODS_SENT.load(SeqCst);
    crate::debug::SWALLOW_PROD_AT_ONCE.store(1, SeqCst);
    let s = state.clone();
    let taken =
        crate::tracer::run(move || s.blocking_lock().session.swallow_own_sigstop_for_test(c32))
            .await
            .unwrap();
    assert_eq!(
        crate::debug::SWALLOW_PROD_AT_ONCE.swap(0, SeqCst),
        0,
        "no prod made"
    );
    assert_eq!(
        crate::debug::SWALLOW_PRODS_SENT.load(SeqCst),
        prods + 1,
        "the prod's tgkill was refused"
    );
    assert!(taken, "the child did not take the SIGSTOP");
    assert!(!sigstop_pending_to(child), "a SIGSTOP is left queued");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (seen, code) = run_to_exit(&state).await;
    assert!(!seen.iter().any(|s| s.contains("SIGSTOP")), "{seen:?}");
    assert_eq!(code, 42, "{seen:?}");
}

// #810: the requeue names a task by its own tgid only when Petard traces it. A tid that
// is not Petard's (here a stranger's `sleep`) keeps the leader's tgid, so `tgkill` fails
// with ESRCH and the stranger is never signalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_requeue_to_a_stranger_tid_signals_no_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, _child, bp) = child_at("debug-810-stranger", "take", "probe").await;
    let mut stranger = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("sleep");
    let sid = stranger.id() as i32;
    let s = state.clone();
    crate::tracer::run(move || {
        s.blocking_lock()
            .session
            .requeue_signal_for_test(sid, libc::SIGUSR1, None)
    })
    .await
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let alive = stranger.try_wait().expect("try_wait").is_none();
    let _ = stranger.kill();
    let _ = stranger.wait();
    assert!(alive, "the stranger {sid} was signalled");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_seen, code) = run_to_exit(&state).await;
    assert_eq!(code, 42);
}

// #810: `send_signal` with the child's tid queues it to the child, named with its own
// tgid (`tgkill`, and `rt_tgsigqueueinfo` with a value).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_signal_reaches_a_clone_vm_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, child, bp) = child_at("debug-810-send", "sig", "probe").await;
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1", "SIGUSR2"], "stop": false, "pass": true }),
    )
    .await;
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGUSR1", "tid": child }),
    )
    .await;
    assert_eq!(sent["queued"], true, "{sent}");
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGUSR2", "tid": child, "value": 7 }),
    )
    .await;
    assert_eq!(sent["queued"], true, "{sent}");
    let (seen, code) = run_to_exit(&state).await;
    assert_eq!(read_u64_at(&state, "usr1s").await, 1, "{seen:?}");
    assert_eq!(read_u64_at(&state, "usr2s").await, 1, "{seen:?}");
    assert_eq!(code, 42, "{seen:?}");
}
