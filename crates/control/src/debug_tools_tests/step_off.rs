// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Stepping off a breakpoint with signals, faults and timers in flight.

use super::*;

// A pass-through signal (SIGCHLD) taken by the step-off must not leave the thread on the
// breakpoint with int3 re-armed: it would hit the same breakpoint again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-step-off-sigchld").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let tid = hit["stop_reason"]["tid"].as_i64().unwrap() as i32;

    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGCHLD) };
    assert_eq!(r, 0, "tgkill");
    let mut hits_by_tid = 0;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        if stop["stop_reason"]["tid"].as_i64() == Some(tid as i64) {
            hits_by_tid += 1;
        }
        stop = cont(&state).await;
    }
    assert_eq!(hits_by_tid, 0, "the same hit was reported twice");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// The leader calls `bump` `ROUNDS` times while a worker keeps sending it bursts of
/// pass-through signals (handled, so they do not end it), the way the Go runtime's
/// SIGURG preemption does to a cgo program (#561). A short pause between bursts lets
/// the leader make progress under ptrace, where each signal is a stop.
/// `hits` counts the real calls; `handled` the handler runs (SIGUSR1 and SIGUSR2 too).
const STEP_OFF_STORM_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <sys/syscall.h>
#include <unistd.h>
#define ROUNDS 200
volatile unsigned long hits;
volatile unsigned long handled;
volatile int leader;
volatile int done;
static void on_signal(int sig) {
    (void)sig;
    __atomic_add_fetch(&handled, 1, __ATOMIC_SEQ_CST);
}
__attribute__((noinline)) void bump(void) { hits += 1; }
static void *storm(void *arg) {
    static const int sigs[] = {SIGURG, SIGCHLD, SIGWINCH, SIGALRM};
    (void)arg;
    while (!done) {
        for (int i = 0; i < 4; i++) syscall(SYS_tgkill, getpid(), leader, sigs[i]);
        usleep(2000);
    }
    return NULL;
}
int main(void) {
    static const int sigs[] = {SIGURG, SIGCHLD, SIGWINCH, SIGALRM, SIGUSR1, SIGUSR2};
    struct sigaction sa = {0};
    pthread_t t;
    sa.sa_handler = on_signal;
    sa.sa_flags = SA_RESTART;
    for (int i = 0; i < 6; i++) sigaction(sigs[i], &sa, NULL);
    leader = (int)syscall(SYS_gettid);
    pthread_create(&t, NULL, storm, NULL);
    while (!handled) {
    }
    for (int i = 0; i < ROUNDS; i++) bump();
    done = 1;
    pthread_join(t, NULL);
    return 0;
}
"#;

// #561: pass-through signals taken by the step-off one after another (more than one
// pending at the stop) must not leave the thread on the breakpoint with int3 re-armed:
// the next `continue` would report the same hit again without `bump` having run. Each
// stop also gets two different ones queued for certain, besides the worker's bursts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_storm_during_step_off_never_repeats_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-storm", "storm", STEP_OFF_STORM_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "storm" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let (mut reported, mut handled) = (0u64, 0u64);
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        // Stopped on entry to `bump`: every earlier report was a call that ran.
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(
            hits, reported,
            "report {reported} repeats a hit: bump ran {hits} times; {stop}"
        );
        reported += 1;
        handled = read_u64_at(&state, "handled").await;
        for sig in [libc::SIGURG, libc::SIGCHLD] {
            let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
            assert_eq!(r, 0, "tgkill");
        }
        stop = cont(&state).await;
    }
    assert_eq!(reported, 200, "{stop}");
    assert!(handled > 200, "the signals ran their handler: {handled}");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

// #561: two signals to report, both pending when the step-off starts. The first is
// held and reported; the second is not left to end the step-off on the breakpoint (int3
// back under the thread) but queued again and reported by the next `continue`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_reported_signal_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-two", "storm", STEP_OFF_STORM_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "storm" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    for sig in [libc::SIGUSR1, libc::SIGUSR2] {
        let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
        assert_eq!(r, 0, "tgkill");
    }
    let mut seen = Vec::new();
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "signal" {
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_ne!(rip, bp["addr"].as_u64(), "the step-off finished: {stop}");
        seen.push(stop["stop_reason"]["signal"].as_str().unwrap().to_string());
        stop = cont(&state).await;
    }
    seen.sort();
    assert_eq!(seen, ["SIGUSR1", "SIGUSR2"], "both reported: {stop}");
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        read_u64_at(&state, "hits").await,
        1,
        "a new call, not the same hit: {stop}"
    );
    assert!(read_u64_at(&state, "handled").await > 0);
}

/// `SigBlk` of thread `tid` in `/proc`.
fn blocked_mask(tid: i64) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).unwrap();
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("SigBlk:"))
        .expect("SigBlk");
    u64::from_str_radix(line.trim(), 16).unwrap()
}

/// At a stop on a storm fixture's call: true once a SIGALRM is pending for the step-off
/// to meet. While the call's storm has alarms left (`alrm_left`), its ITIMER_REAL runs
/// and the stopped program cannot take the signal, so one is pending within a period
/// (waited for up to 10 s). With none left (the storm spent before the call reached
/// its breakpoint, which needs the program preempted for the whole storm) there is
/// nothing to wait for: false.
async fn storm_pending_at_stop(state: &Arc<Mutex<AppState>>, pid: i64) -> bool {
    if read_u64_at(state, "alrm_left").await == 0 {
        return false;
    }
    wait_shared_pending(pid, libc::SIGALRM);
    true
}

// #622: an ITIMER_REAL faster than a step round trip refills the pending set on every
// step-off retry. Each step-off still runs `bump`'s first instruction (no hit reported
// twice), SIGALRM still reaches its handler, and the mask the retries block with is
// gone again at every stop. The storm is armed again before each call and bounded, so
// the program still runs on one CPU (#732), and a SIGALRM is pending at (nearly) every
// step-off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timer_storm_never_exhausts_the_step_off() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-timer", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t622", "args": ["timer", "50"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let mut reported = 0u64;
    let mut pending = 0u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(
            hits, reported,
            "report {reported} repeats a hit: bump ran {hits} times; {stop}"
        );
        assert_eq!(
            blocked_mask(pid),
            0,
            "the step-off's block is undone: {stop}"
        );
        if storm_pending_at_stop(&state, pid).await {
            pending += 1;
        }
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(reported, 20, "{stop}");
    assert!(
        pending * 2 >= reported,
        "a SIGALRM was pending at only {pending} of {reported} step-offs"
    );
    assert!(read_u64_at(&state, "c_alrm").await > 0);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

// #622: a SIGSTOP another process sends while the target sits on a breakpoint is taken
// by the step-off. It is reported once, as someone else's stop, and the step-off still
// runs the instruction: the next `continue` does not report the same hit again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_sigstop_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-fstop", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t622" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = std::process::Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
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

// #622: the instruction under the breakpoint faults (caught, `siglongjmp`) while SIGUSR1
// and two pass-through signals are pending at the stop. The step-off holds SIGUSR1 and
// reports the fault; the fault keeps its own siginfo, SIGUSR1 is reported once with its
// sender and its handler runs exactly once, as do the others'.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_in_the_step_off_keeps_a_held_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-fault", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t622", "args": ["fault"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let crash = tool(&state, "set_breakpoint", json!({ "addr": "crash" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    for sig in [libc::SIGUSR1, libc::SIGURG, libc::SIGCHLD] {
        let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
        assert_eq!(r, 0, "tgkill");
    }
    let mut seen = Vec::new();
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "signal" {
        let reason = &stop["stop_reason"];
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        match reason["signal"].as_str() {
            Some("SIGSEGV") => {
                assert_eq!(rip, crash["addr"].as_u64(), "{stop}");
                assert_eq!(reason["siginfo"]["code_name"], "SEGV_MAPERR", "{stop}");
                assert_eq!(reason["siginfo"]["addr"], 0, "{stop}");
            }
            Some("SIGUSR1") => {
                assert_eq!(
                    reason["siginfo"]["sender_pid"].as_i64(),
                    Some(std::process::id() as i64),
                    "{stop}"
                );
            }
            _ => panic!("{stop}"),
        }
        seen.push(reason["signal"].as_str().unwrap().to_string());
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{seen:?} {stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_ne!(
        rip,
        crash["addr"].as_u64(),
        "crash hit again: {seen:?} {stop}"
    );
    seen.sort();
    assert_eq!(seen, ["SIGSEGV", "SIGUSR1"], "{stop}");
    for counter in ["c_segv", "c_usr1", "c_urg", "c_chld"] {
        assert_eq!(read_u64_at(&state, counter).await, 1, "{counter}: {seen:?}");
    }
    assert_eq!(read_u64_at(&state, "hits").await, 0);
}

/// System call instructions under a breakpoint (#631): `do_getpid` (`syscall` at +5)
/// 30 times under a 50 µs ITIMER_REAL storm (`storm`, SA_RESTART), or one blocking
/// `read` of an empty pipe by `do_read` (`syscall` at +2) that only a signal ends, with
/// a one-shot 200 ms SIGALRM (`alarm`) or without (`read`). The handlers have no
/// SA_RESTART otherwise, so an interrupted `read` returns -EINTR into `read_ret`. The
/// storm is armed again before each call and ended by the handler after `STORM_ALARMS`
/// alarms, like `STEP_OFF_622_FIXTURE`'s (#732): while `alrm_left` is non-zero a call
/// stopped at its breakpoint has a SIGALRM pending at its step-off, and the program
/// still runs on one CPU.
const STEP_OFF_631_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>
volatile unsigned long calls, c_usr1, c_alrm, read_ret, usr1_code, usr1_pid, alrm_left;
#define STORM_ALARMS 8
long do_getpid(void);
long do_read(int fd, void *buf, long n);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
__asm__(".text\n.globl do_read\n.type do_read,@function\ndo_read:\n xor %eax, %eax\n syscall\n ret\n.size do_read,.-do_read\n");
static void timer_us(long us) {
    struct itimerval it = {{0, us}, {0, us}};
    setitimer(ITIMER_REAL, &it, NULL);
}
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM) {
        c_alrm++;
        if (alrm_left && !--alrm_left) timer_us(0);
    }
    if (sig == SIGUSR1) {
        c_usr1++;
        usr1_code = (unsigned long)(long)si->si_code;
        usr1_pid = (unsigned long)si->si_pid;
    }
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "read";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    if (!strcmp(mode, "storm")) sa.sa_flags |= SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGALRM, &sa, NULL);
    if (!strcmp(mode, "storm")) {
        for (int i = 0; i < 30; i++) {
            alrm_left = STORM_ALARMS;
            timer_us(50);
            do_getpid();
            calls++;
        }
        timer_us(0);
        return 0;
    }
    int p[2];
    char c;
    if (pipe(p)) return 9;
    if (!strcmp(mode, "alarm")) {
        struct itimerval once = {{0, 0}, {0, 200000}};
        setitimer(ITIMER_REAL, &once, NULL);
    }
    read_ret = (unsigned long)do_read(p[0], &c, 1);
    return 0;
}
"#;

// #631: a one-shot SIGALRM is pending at the stop on a blocking `read`'s `syscall`. The
// step-off takes it, gives it back to the kernel and runs the instruction only up to
// its syscall-entry stop, so `continue` does not wait in the step-off: the alarm then
// interrupts the `read` (EINTR) and its handler runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_keeps_a_pending_alarm_for_the_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-alarm", "t631", STEP_OFF_631_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["alarm"] }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    // The alarm fires while the thread sits on the breakpoint.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let stop = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "continue", json!({ "timeout_ms": 10000 })),
    )
    .await
    .expect("continue returned");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_alrm").await, 1, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

// #631: a signal to report is pending at the stop on a blocking `read`'s `syscall`. It
// is reported once, from its own stop after the call entered, with the siginfo it was
// sent with (`tgkill`: SI_TKILL, this process); its handler runs once and the `read`
// it interrupted returns EINTR. The hit is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_reports_a_pending_signal_once_with_its_siginfo() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-sysusr1", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "{stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(
        rip,
        bp["addr"].as_u64().map(|a| a + 2),
        "in the call: {stop}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_usr1").await, 1);
    assert_eq!(
        read_u64_at(&state, "usr1_code").await,
        libc::SI_TKILL as i64 as u64
    );
    assert_eq!(
        read_u64_at(&state, "usr1_pid").await,
        u64::from(std::process::id())
    );
}

// #631: `step` from that stop instead. The step-off enters the call and the step goes on
// through it: the pending signal interrupts the `read`, the step ends past the
// `syscall`, and the signal is reported once, with its siginfo, on the next resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_a_syscall_breakpoint_with_a_pending_signal_enters_the_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-sysusr1", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    // A plain step past the call, which the pending signal interrupted (#636: a step).
    assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGTRAP", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, bp["addr"].as_u64().map(|a| a + 2), "{stop}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_usr1").await, 1);
}

// #631: a `syscall` under a breakpoint and a 50 µs ITIMER_REAL. Each step-off enters the
// call even though a signal is pending on every attempt, so each of the 30 calls is
// reported once (not once per retry bound), SIGALRM reaches its handler, and the
// block is gone again at every stop. The storm is armed again before each call and
// bounded (#732), and a SIGALRM is pending at (nearly) every step-off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_under_a_timer_storm_reports_each_call_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-sysstorm", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["storm"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let mut reported = 0u64;
    let mut pending = 0u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let calls = read_u64_at(&state, "calls").await;
        assert_eq!(calls, reported, "report {reported} repeats a call: {stop}");
        assert_eq!(
            blocked_mask(pid),
            0,
            "the step-off's block is undone: {stop}"
        );
        if storm_pending_at_stop(&state, pid).await {
            pending += 1;
        }
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(reported, 30, "{stop}");
    assert!(
        pending * 2 >= reported,
        "a SIGALRM was pending at only {pending} of {reported} step-offs"
    );
    assert!(read_u64_at(&state, "c_alrm").await > 0);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

const NULL_DEREF_FIXTURE: &str = r#"__attribute__((noinline)) int deref(int *p) {
    return *p;
}
int main(void) { return deref(0); }
"#;

/// `NULL_DEREF_FIXTURE` in a worker thread while the main thread waits in `pthread_join`.
const WORKER_NULL_DEREF_FIXTURE: &str = r#"#include <pthread.h>
__attribute__((noinline)) int deref(int *p) {
    return *p;
}
void *worker(void *arg) { return (void *)(long)deref(arg); }
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    return 0;
}
"#;

/// `NULL_DEREF_FIXTURE` with handlers: exit code 7 once SIGCHLD was delivered before
/// the SIGSEGV handler ran to its end, 8 otherwise.
const HANDLED_NULL_DEREF_FIXTURE: &str = r#"#include <signal.h>
#include <unistd.h>
static volatile sig_atomic_t got_chld;
static void on_chld(int s) { (void)s; got_chld = 1; }
static void on_segv(int s) { (void)s; _exit(got_chld ? 7 : 8); }
__attribute__((noinline)) int deref(int *p) {
    return *p;
}
int main(void) {
    signal(SIGCHLD, on_chld);
    signal(SIGSEGV, on_segv);
    return deref(0);
}
"#;

/// Build `src` as `nullderef`, launch it with a breakpoint on the faulting
/// `mov eax,[rax]` in `deref` and continue to that breakpoint. Returns the state, the
/// pid, the breakpoint address and the hit.
async fn null_deref_at_breakpoint(
    name: &str,
    src: &str,
) -> (Arc<Mutex<AppState>>, i32, u64, Value) {
    let (state, _root) = pthread_state(name, "nullderef", src).await;
    let launched = tool(&state, "launch", json!({ "binary": "nullderef" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "deref", "count": 12 }),
    )
    .await;
    let load = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["bytes"] == "8b 00")
        .unwrap_or_else(|| panic!("mov eax,[rax] in deref: {dis}"));
    let addr = u64::from_str_radix(text(&load["addr_hex"]).trim_start_matches("0x"), 16).unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": addr })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    (state, pid, addr, hit)
}

async fn assert_fault_stop_at(state: &Arc<Mutex<AppState>>, stop: &Value, addr: u64) {
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "reported, not delivered: {stop}");
    assert_eq!(reason["signal"], "SIGSEGV", "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(addr), "{regs}");
    assert_eq!(regs["regs"]["rax"].as_u64(), Some(0), "{regs}");
}

// A fault in the instruction under a breakpoint, raised while stepping off it, is a stop
// at that instruction; the following resume delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_while_stepping_off_a_breakpoint_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for resume in ["continue", "step"] {
        let (state, _, addr, _) = null_deref_at_breakpoint(
            &format!("debug-step-off-fault-{resume}"),
            NULL_DEREF_FIXTURE,
        )
        .await;
        let fault = tool(&state, resume, json!({})).await;
        assert_fault_stop_at(&state, &fault, addr).await;
        assert_killed_by_sigsegv(&state, resume).await;
    }
}

// The same fault in a worker thread: delivering it ends the whole process, which is
// reported as such instead of failing to re-plant int3 in a dead process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_while_stepping_off_a_breakpoint_in_a_worker_ends_the_process() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for resume in ["continue", "step"] {
        let (state, pid, addr, hit) = null_deref_at_breakpoint(
            &format!("debug-step-off-fault-worker-{resume}"),
            WORKER_NULL_DEREF_FIXTURE,
        )
        .await;
        let worker = hit["stop_reason"]["tid"].as_i64();
        assert_ne!(worker, Some(pid as i64), "{hit}");
        let fault = tool(&state, resume, json!({})).await;
        assert_eq!(fault["stop_reason"]["tid"].as_i64(), worker, "{fault}");
        assert_fault_stop_at(&state, &fault, addr).await;
        assert_killed_by_sigsegv(&state, resume).await;
    }
}

// A pass-through signal taken by the faulting step-off is delivered after the fault,
// not dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_survives_a_fault_while_stepping_off() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, addr, _) =
        null_deref_at_breakpoint("debug-step-off-fault-sigchld", HANDLED_NULL_DEREF_FIXTURE).await;
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGCHLD) };
    assert_eq!(r, 0, "tgkill");
    let fault = cont(&state).await;
    assert_fault_stop_at(&state, &fault, addr).await;
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert_eq!(
        end["stop_reason"]["exit_code"], 7,
        "SIGCHLD delivered: {end}"
    );
}

/// `tick` (a store into `ticks`) six times; handlers record the value and si_code of
/// each SIGRTMIN and SIGUSR1 they take.
const PASS_WATCH_645_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
volatile unsigned long ticks, calls, n_rt, c_usr1;
volatile unsigned long rt_val[8], rt_code[8], u_val[8], u_code[8];
__attribute__((noinline)) void tick(void) { ticks++; }
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    volatile unsigned long *n = sig == SIGUSR1 ? &c_usr1 : &n_rt;
    volatile unsigned long *val = sig == SIGUSR1 ? u_val : rt_val;
    volatile unsigned long *code = sig == SIGUSR1 ? u_code : rt_code;
    unsigned long i = (*n)++;
    if (i < 8) {
        val[i] = (unsigned long)si->si_value.sival_int;
        code[i] = (unsigned long)(long)si->si_code;
    }
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGRTMIN, &sa, NULL);
    for (int i = 0; i < 6; i++) {
        tick();
        calls++;
    }
    return 0;
}
"#;

// #645: a pass-through signal (`stop: false, pass: true`) the step-off takes before the
// instruction runs keeps its siginfo for the next resume (#636), also when that
// instruction trips a write watchpoint and the step-off reports the watch stop: the
// handler sees each `sigqueue` value and SI_QUEUE, not the tracer's SI_USER with 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_keeps_its_siginfo_when_the_step_off_trips_a_watchpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (sig, name) in [(libc::SIGRTMIN(), "SIGRTMIN"), (libc::SIGUSR1, "SIGUSR1")] {
        let (state, _root) = pthread_state(
            &format!("debug-645-pass-watch-{sig}"),
            "t645",
            PASS_WATCH_645_FIXTURE,
        )
        .await;
        let pid = tool(&state, "launch", json!({ "binary": "t645" })).await["pid"]
            .as_i64()
            .unwrap();
        tool(
            &state,
            "signal_policy",
            json!({ "signals": [name], "stop": false, "pass": true }),
        )
        .await;
        let entry = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        tool(
            &state,
            "set_breakpoint",
            json!({ "addr": "ticks", "kind": "watch_write", "len": 8 }),
        )
        .await;
        // The store into `ticks`: the instruction whose step trips the watch.
        let mut store = None;
        for _ in 0..12 {
            let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
            let s = tool(&state, "step", json!({})).await;
            if s["stop_reason"]["kind"] == "watchpoint" {
                store = rip;
                break;
            }
        }
        let store = store.expect("the store into ticks");
        tool(&state, "remove_breakpoint", json!({ "id": entry["id"] })).await;
        let at_store = tool(&state, "set_breakpoint", json!({ "addr": store })).await;
        let mut stop = cont(&state).await;
        let (mut queued, mut watches) = (0u64, 0);
        for _ in 0..40 {
            let r = &stop["stop_reason"];
            match text(&r["kind"]) {
                "exiting" => break,
                "breakpoint" => {
                    assert_eq!(r["breakpoint_id"], at_store["id"], "{stop}");
                    if queued < 3 {
                        queued += 1;
                        sigqueue_636(pid, sig, 0x40 + queued);
                    }
                }
                "watchpoint" => watches += 1,
                _ => panic!("{name}: {stop}"),
            }
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{name}: {stop}");
        assert_eq!(watches, 5, "{name}: one watch stop per later call");
        let (n, vals, codes) = if name == "SIGUSR1" {
            ("c_usr1", "u_val", "u_code")
        } else {
            ("n_rt", "rt_val", "rt_code")
        };
        assert_eq!(
            read_u64_at(&state, n).await,
            3,
            "{name}: each delivered once"
        );
        let vals = read_u64s_645(&state, vals, 3).await;
        assert_eq!(vals, [0x41, 0x42, 0x43], "{name}");
        let codes = read_u64s_645(&state, codes, 3).await;
        assert!(
            codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
            "{name}: {codes:x?}"
        );
    }
}

// #657: the step-off takes a pass-through SIGUSR1 (`stop: false`, queued with value
// 0x77) and holds a SIGSTOP another process sent, which the `continue` reports. The
// SIGUSR1's siginfo stays apart from that stop's: the handler gets SI_QUEUE and 0x77
// once, not the tracer's SI_USER with 0. With and without the step-off also tripping a
// write watchpoint (#645). `continue {signal: "suppress"}` at the SIGSTOP stop drops
// that SIGSTOP, not the SIGUSR1 waiting for the same resume (#665).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_keeps_its_siginfo_past_a_held_foreign_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (watch, suppress) in [(false, false), (true, false), (false, true)] {
        let (state, _root) = pthread_state(
            &format!("debug-657-held-sigstop-{watch}-{suppress}"),
            "t645",
            PASS_WATCH_645_FIXTURE,
        )
        .await;
        let pid = tool(&state, "launch", json!({ "binary": "t645" })).await["pid"]
            .as_i64()
            .unwrap();
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "stop": false, "pass": true }),
        )
        .await;
        let entry = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        let w = tool(
            &state,
            "set_breakpoint",
            json!({ "addr": "ticks", "kind": "watch_write", "len": 8 }),
        )
        .await;
        // The store into `ticks`: the instruction whose step-off trips the watch.
        let mut store = None;
        for _ in 0..12 {
            let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
            let s = tool(&state, "step", json!({})).await;
            if s["stop_reason"]["kind"] == "watchpoint" {
                store = rip;
                break;
            }
        }
        let store = store.expect("the store into ticks");
        tool(&state, "remove_breakpoint", json!({ "id": entry["id"] })).await;
        if !watch {
            tool(&state, "remove_breakpoint", json!({ "id": w["id"] })).await;
        }
        tool(&state, "set_breakpoint", json!({ "addr": store })).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        sigqueue_636(pid, libc::SIGUSR1, 0x77);
        foreign_sigstop(pid as i32, None);
        wait_shared_pending(pid, libc::SIGSTOP);
        wait_shared_pending(pid, libc::SIGUSR1);
        let mut stop = cont(&state).await;
        let mut seen = Vec::new();
        for _ in 0..20 {
            let r = &stop["stop_reason"];
            seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
            if r["kind"] == "exiting" {
                break;
            }
            if suppress && r["signal"] == "SIGSTOP" {
                stop = tool(&state, "continue", json!({ "signal": "suppress" })).await;
                let action = &stop["signal_action"];
                assert_eq!(action["kind"], "signal_suppressed", "{stop}");
                assert_eq!(action["signal"], "SIGSTOP", "{stop}");
            } else {
                stop = cont(&state).await;
            }
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{watch}: {seen:?}");
        assert!(
            seen.iter().any(|s| s == "signal:SIGSTOP"),
            "{watch}: the foreign SIGSTOP is reported: {seen:?}"
        );
        assert_eq!(
            read_u64_at(&state, "c_usr1").await,
            1,
            "{watch}: delivered once: {seen:?}"
        );
        let vals = read_u64s_645(&state, "u_val", 1).await;
        assert_eq!(vals, [0x77], "{watch}: {seen:?}");
        let codes = read_u64s_645(&state, "u_code", 1).await;
        assert_eq!(codes[0] as i64, libc::SI_QUEUE as i64, "{watch}: {seen:?}");
    }
}

/// `n` consecutive u64s of the array `name` in the target.
async fn read_u64s_645(state: &Arc<Mutex<AppState>>, name: &str, n: usize) -> Vec<u64> {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 * n })).await;
    hex::decode(text(&read["data_hex"]))
        .unwrap()
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}
