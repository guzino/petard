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
/// child, passed to `marker2`, then `waitpid(-1)` for both, #821). Process groups and
/// pidfds (#897): a second child in the parent's group goes to `marker2`; with `pgid`,
/// `pgidw` and `zero` the first child is in a group of its own, and the parent waits
/// with `waitpid(-first)`, `waitid(P_PGID, first)` or `waitpid(0)` (the second child);
/// with `pidfd` it waits with `waitid(P_PIDFD)` on a pidfd of the first child. The
/// parent exits 42 when it reaped the exit 7 of the child (each child, for `any2`) it
/// waited for.
const BLOCKED_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif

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

static int ok7(int st) { return WIFEXITED(st) && WEXITSTATUS(st) == 7; }

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "wait4";
    int life_ms = argc > 2 ? atoi(argv[2]) : 20000;
    int group = !strcmp(mode, "pgid") || !strcmp(mode, "pgidw") || !strcmp(mode, "zero");
    pid_t c = fork();
    if (c == 0) {
        if (group) setpgid(0, 0);
        child_loop(life_ms);
    }
    if (group) setpgid(c, c);
    marker(c);
    if (group || !strcmp(mode, "pidfd")) {
        pid_t c2 = fork();
        if (c2 == 0) child_loop(life_ms);
        marker2(c2);
        int st = 0;
        siginfo_t si;
        memset(&si, 0, sizeof si);
        if (!strcmp(mode, "pgid")) return waitpid(-c, &st, 0) == c && ok7(st) ? 42 : 2;
        if (!strcmp(mode, "zero")) return waitpid(0, &st, 0) == c2 && ok7(st) ? 42 : 2;
        if (!strcmp(mode, "pgidw")) {
            if (waitid(P_PGID, c, &si, WEXITED) != 0) return 2;
        } else {
            int fd = (int)syscall(SYS_pidfd_open, c, 0);
            if (fd < 0) return 4;
            if (waitid((idtype_t)3 /* P_PIDFD */, fd, &si, WEXITED) != 0) return 2;
        }
        return si.si_pid == c && si.si_status == 7 ? 42 : 1;
    }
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
    blocked_on_then_released(&state, parent, child, child_bp, mode_syscall(mode)).await;
    kill_both(&state, parent, child).await;
}

/// The parent's `continue` returns `blocked_on_stopped_target` naming `child` alone
/// (held at breakpoint `child_bp`), the wait `syscall`. Continuing the child to its
/// exit 7, then the parent, ends the parent with 42.
async fn blocked_on_then_released(
    state: &Arc<Mutex<AppState>>,
    parent: i64,
    child: i64,
    child_bp: Value,
    syscall: &str,
) {
    let state = state.clone();
    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "blocked_on_stopped_target", "{stop}");
    assert_eq!(reason["signal"], "SIGSTOP", "{stop}");
    assert_eq!(reason["blocked_on"]["child_pid"], child, "{stop}");
    assert_eq!(reason["blocked_on"]["children"], json!([child]), "{stop}");
    assert_eq!(reason["blocked_on"]["syscall"], syscall, "{stop}");
    let note = reason["note"].as_str().unwrap_or_default();
    assert!(note.contains(&format!("select_target {child}")), "{note}");
    // Not "never": a signal or a timer may still end the wait (#821).
    assert!(
        note.contains("blocked on a held child; only a signal or a timer can end this wait"),
        "{note}"
    );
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
}

fn mode_syscall(mode: &str) -> &str {
    match mode {
        "waitid" | "pgidw" | "pidfd" => "waitid",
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

/// Run the parent on to `marker2`: its second child's pid.
async fn to_marker2(state: &Arc<Mutex<AppState>>) -> i64 {
    let bp = tool(state, "set_breakpoint", json!({ "addr": "marker2" })).await;
    let stop = tool(state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    tool(state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    regs["regs"]["rdi"].as_i64().expect("rdi")
}

/// #897: a wait on a process group (`mode`) is for that group's children only. The
/// child outside the group held alone: no deadlock. The waited child held too, the other
/// one held or not: blocked on the waited child alone, never sent to the other.
async fn group_wait(name: &str, mode: &str) {
    let (state, parent, first) = to_marker(name, &[mode]).await;
    let second = to_marker2(&state).await;
    let (waited, other) = if mode == "zero" {
        (second, first)
    } else {
        (first, second)
    };
    let other_bp = hold_child(&state, parent, other).await;
    not_blocked(&state).await;
    let bp = hold_child(&state, parent, waited).await;
    blocked_on_then_released(&state, parent, waited, bp, mode_syscall(mode)).await;
    tool(&state, "select_target", json!({ "pid": other })).await;
    tool(&state, "remove_breakpoint", json!({ "id": other_bp })).await;
    kill_both(&state, parent, waited).await;
    kill_both(&state, other, other).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_another_process_group_is_blocked_on_its_child_only() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    group_wait("debug-897-pgid", "pgid").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waitid_for_a_process_group_is_blocked_on_its_child_only() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    group_wait("debug-897-pgidw", "pgidw").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_the_own_process_group_is_blocked_on_its_child_only() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    group_wait("debug-897-zero", "zero").await;
}

// #897: waitid(P_PIDFD) waits for the pidfd's child, found through fdinfo; the second
// child runs on, unheld.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waitid_on_a_pidfd_is_blocked_on_its_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, parent, child) = to_marker("debug-897-pidfd", &["pidfd"]).await;
    let second = to_marker2(&state).await;
    let bp = hold_child(&state, parent, child).await;
    blocked_on_then_released(&state, parent, child, bp, "waitid").await;
    kill_both(&state, parent, child).await;
    unsafe {
        libc::kill(second as i32, libc::SIGKILL);
    }
}

/// A 32-bit static parent (no libc): it forks a child that ticks (`child_tick`) until
/// `child_stop` is set, then exits 7; it stores the child's pid in `kid`, calls
/// `marker`, and waits with the i386 `waitpid` (7), through the vDSO's
/// `__kernel_vsyscall` (`sysenter` on Intel) when there is one, else `int 0x80`. It
/// exits 42 when it reaped the child's 7.
const M32_PARENT_FIXTURE: &str = r#"typedef unsigned int u32;
static u32 vsyscall;
volatile int kid = 0;
volatile int child_stop = 0;
volatile int child_ticks = 0;
__asm__(".text\n.globl _start\n_start:\n\tmov %esp, %eax\n\tand $-16, %esp\n\tsub $12, %esp\n"
        "\tpush %eax\n\tcall c_start\n\thlt\n");
static int sys3(int nr, int a, int b, int c) {
    int r;
    if (vsyscall)
        __asm__ volatile("call *%[vs]" : "=a"(r) : "a"(nr), "b"(a), "c"(b), "d"(c), [vs] "m"(vsyscall) : "memory");
    else
        __asm__ volatile("int $0x80" : "=a"(r) : "a"(nr), "b"(a), "c"(b), "d"(c) : "memory");
    return r;
}
__attribute__((noinline, used)) void child_tick(void) { child_ticks++; }
__attribute__((noinline, used)) void marker(int c) { __asm__ volatile("" ::"r"(c)); }
__attribute__((used)) void c_start(u32 *sp) {
    u32 argc = sp[0];
    u32 *p = sp + 1 + argc + 1;
    while (*p) p++;
    for (p++; p[0]; p += 2)
        if (p[0] == 32) vsyscall = p[1];
    int c = sys3(2, 0, 0, 0);
    if (c == 0) {
        while (!child_stop) {
            child_tick();
            for (volatile int j = 0; j < 200000; j++) {}
        }
        sys3(1, 7, 0, 0);
    }
    kid = c;
    marker(c);
    int st = 0;
    int r = sys3(7, c, (int)&st, 0);
    sys3(1, (r == c && ((st >> 8) & 0xff) == 7) ? 42 : 2, 0, 0);
}
"#;

// #821, #897: a 32-bit parent (an ELF32 process, its wait by the i386 number) blocked on
// its held child, end to end; its registers are read through the 64-bit view (#894).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_32_bit_parent_waiting_on_its_held_child_is_blocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-897-m32-parent");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("m32.c"), M32_PARENT_FIXTURE).unwrap();
    let out = std::process::Command::new("gcc")
        .args([
            "-m32",
            "-static",
            "-nostdlib",
            "-ffreestanding",
            "-fno-pic",
            "-fno-stack-protector",
            "-O0",
            "-g",
            "-o",
            "m32",
            "m32.c",
        ])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    assert!(
        out.status.success(),
        "m32 fixture build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = registered_state(&base, &root).await;
    let launched = tool(&state, "launch", json!({ "binary": "m32" })).await;
    let parent = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "marker" })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let mem = tool(&state, "read_memory", json!({ "addr": "kid", "len": 4 })).await;
    let hex = mem["data_hex"].as_str().expect("data_hex");
    let child = i64::from(
        u32::from_str_radix(
            &(0..4)
                .rev()
                .map(|i| &hex[2 * i..2 * i + 2])
                .collect::<String>(),
            16,
        )
        .expect("kid"),
    );
    assert!(child > 0, "{mem}");
    let child_bp = hold_child(&state, parent, child).await;
    blocked_on_then_released(&state, parent, child, child_bp, "waitpid").await;
    kill_both(&state, parent, child).await;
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
