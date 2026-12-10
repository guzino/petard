// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoints and steps in worker threads, thread listing and held traps.

use super::*;

const SPAWNER_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    ticks += i;
}
int main(void) {
    int ok = 0;
    for (int i = 0; i < 3; i++) {
        tick(i);
        /* glibc runs system() through posix_spawn: a CLONE_VM|CLONE_VFORK child. */
        if (system("exit 7") == 7 << 8) {
            ok++;
        }
    }
    printf("ok=%d\n", ok);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_survive_system_and_posix_spawn_vfork_children() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-vfork", "spawner", SPAWNER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "spawner" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;

    // Before the fix the vfork child's "restore original bytes" wrote into the shared
    // memory, so every hit after the first system() call was lost.
    for hit in 0..3 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "hit {hit}: {stop}"
        );
        assert!(
            text(&stop["stop_reason"]["location"]).starts_with("tick"),
            "hit {hit}: {stop}"
        );
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0);
    // The children ran free of int3 and returned their status every time.
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=3\n", "{out}");
}

/// A child process killed and reaped when the test lets go of it, panicking or not.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_to_a_running_descendant_then_detach_leaves_it_running() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-attach", "spawner", SPAWNER_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    // Killed and reaped on every way out, a failed assert's included: the `sleep 30` left
    // with PPID 1 after one run (#807) was this child, abandoned by a panic.
    let mut child = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&root)
            .spawn()
            .expect("spawn sleep"),
    );
    let child = &mut child.0;
    let pid = child.id() as i64;
    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["pid"].as_i64(), Some(pid), "{attached}");
    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(pid), "{threads}");
    tool(&state, "detach", json!({})).await;
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "detach must leave the process running"
    );
    let _ = child.kill();
    let _ = child.wait();

    // pid 1 is never a descendant: the refusal names the cause and the remedy.
    let refused = call_tool("attach", json!({ "pid": 1 }), &state).await;
    let err = format!("{:#}", refused.expect_err("attach to pid 1 must fail"));
    assert!(
        !err.contains("EPERM")
            || (err.contains("ptrace attach 1:")
                && err.contains("ptrace_scope=")
                && err.contains("launch")),
        "EPERM must explain Yama and point to launch: {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_breakpoint_rewinds_threads_holding_its_trap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-trap").await;

    // Removing the breakpoint rewinds the held thread and drops its stale trap.
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert_eq!(removed["rewound_threads"], json!([h]), "{removed}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_on_a_thread_holding_a_trap_reports_that_hit_first() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-step").await;

    // Stepping the holding thread reports its pending hit, rewound onto `tick`, instead
    // of single-stepping from one byte into the instruction.
    tool(&state, "select_thread", json!({ "tid": h })).await;
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "breakpoint", "{step}");
    assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(h), "{step}");
    assert_eq!(step["stop_reason"]["breakpoint_id"], bp, "{step}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");

    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_rewinds_threads_holding_a_trap() {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
    use nix::unistd::Pid;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, leader, _, _, _) = hold_a_tick_trap("debug-threads-held-detach").await;

    // Release the workers, then let the target run free: the holding thread must
    // resume on `tick`, not one byte into it (which skips `push rbp` and crashes).
    tool(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    assert_eq!(tool(&state, "detach", json!({})).await["ok"], true);
    let pid = Pid::from_raw(leader as i32);
    let mut status = WaitStatus::StillAlive;
    for _ in 0..200 {
        status = waitpid(pid, Some(WaitPidFlag::WNOHANG)).expect("detached child");
        if status != WaitStatus::StillAlive {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, WaitStatus::Exited(pid, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_sent_during_breakpoint_step_off_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-step-off-signal").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let tid = hit["stop_reason"]["tid"].as_i64().unwrap() as i32;

    // Queued while the thread sits on the breakpoint, the signal is taken on the very
    // next resume: the single step that moves it off the restored `bump` instruction.
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(
        reason["kind"], "signal",
        "reported, not delivered silently: {stop}"
    );
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(tid as i64), "{stop}");
    // Held across the step-off retry: the siginfo is the one read when the stop was seen.
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "{stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    assert_ne!(
        Some(rip),
        bp["addr"].as_u64(),
        "the step-off finished, so this thread does not hit the breakpoint again"
    );

    // Continuing delivers it: SIGUSR1's default action ends the target (the other
    // worker may still hit `bump` first).
    let mut gone = cont(&state).await;
    if gone["stop_reason"]["kind"] == "breakpoint" {
        assert_ne!(
            gone["stop_reason"]["tid"].as_i64(),
            Some(tid as i64),
            "{gone}"
        );
        gone = cont(&state).await;
    }
    assert_eq!(gone["stop_reason"]["kind"], "exiting", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGUSR1", "{gone}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGUSR1", "{gone}");
}

/// A worker that ends itself with a raw `SYS_exit` from `worker_exit`, an asm symbol
/// (#691), while the leader waits for it in `pthread_join`. The worker sleeps first so
/// the leader is already in that wait when the worker reaches the symbol.
const THREAD_EXIT_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

__asm__(
    ".text\n"
    ".globl worker_exit\n"
    ".type worker_exit,@function\n"
    "worker_exit:\n"
    "  mov $60, %eax\n"
    "  xor %edi, %edi\n"
    "  syscall\n"
    "  ud2\n"
    ".size worker_exit, .-worker_exit\n");

void worker_exit(void);

static void *worker(void *arg) {
    (void)arg;
    usleep(200000);
    worker_exit();
    return 0;
}

int main(void) {
    pthread_t t;
    if (pthread_create(&t, 0, worker, 0) != 0) return 2;
    pthread_join(t, 0);
    return 0;
}
"#;

// #691: three steps from `worker_exit` run its `SYS_exit`, and the stop is
// `thread_exited` with no `location`, `pc` or `instruction` (#689: the thread is gone,
// and another thread's position is not its own). The next `step` steps the leader out of
// its `pthread_join` futex wait, and the process then exits cleanly.
//
// That step's `TRAP_BRKPT` is its own trap, not a stale siginfo: the leader was stopped
// in the futex call with ERESTARTSYS, so the step restarts the call (RIP back on its
// `syscall`), the call returns at once with EAGAIN (the worker's tid word is cleared),
// and the kernel reports a step over a system call at the call's return as TRAP_BRKPT,
// with `si_addr` that return address: the same pc the stop had before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_through_a_worker_sys_exit_reports_thread_exited_then_steps_the_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-thread-exited", "texit", THREAD_EXIT_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "texit" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    stop_at(&state, json!("worker_exit"), false).await;
    let mut stop = Value::Null;
    for _ in 0..3 {
        stop = tool(&state, "step", json!({})).await;
    }
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "thread_exited", "{stop}");
    let worker = reason["tid"].as_i64();
    assert!(worker.is_some_and(|t| t != pid), "{stop}");
    for absent in ["location", "pc", "pc_hex"] {
        assert!(reason.get(absent).is_none(), "{absent}: {stop}");
    }
    assert!(stop.get("instruction").is_none(), "{stop}");

    // The selection moved to the leader, waiting in `pthread_join`.
    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(pid), "{threads}");
    let rows = threads["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{threads}");
    assert_eq!(rows[0]["syscall"]["name"], "futex", "{threads}");
    assert_eq!(rows[0]["syscall"]["restart"], "ERESTARTSYS", "{threads}");
    let before = tool(&state, "get_regs", json!({})).await;
    let wait_pc = before["regs"]["rip"].as_u64().unwrap();

    let leader = tool(&state, "step", json!({})).await;
    let reason = &leader["stop_reason"];
    assert_eq!(reason["kind"], "step", "{leader}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{leader}");
    assert_eq!(reason["pc"].as_u64(), Some(wait_pc), "{leader}");
    assert_eq!(reason["siginfo"]["code_name"], "TRAP_BRKPT", "{leader}");
    assert_eq!(
        reason["siginfo"]["addr"].as_u64(),
        Some(wait_pc),
        "{leader}"
    );
    // The restarted futex call ran and returned EAGAIN.
    let after = tool(&state, "get_regs", json!({})).await;
    assert_eq!(after["regs"]["orig_rax"].as_u64(), Some(202), "{after}");
    assert_eq!(
        after["regs"]["rax"].as_u64(),
        Some(-(libc::EAGAIN as i64) as u64),
        "{after}"
    );
    let (_, gone) = breakpoints_to_exit(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "exited", "{gone}");
    assert_eq!(gone["stop_reason"]["exit_code"], 0, "{gone}");
}

/// `nthreads` threads in all (read from the file `nthreads`), each idle in `pause`
/// on a 64 KiB stack; `ready` once they are made.
const IDLE_THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <unistd.h>

static void *worker(void *arg) { (void)arg; for (;;) pause(); }

int main(void) {
    int n = 1;
    FILE *f = fopen("nthreads", "r");
    if (f) {
        if (fscanf(f, "%d", &n) != 1) n = 1;
        fclose(f);
    }
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, 64 * 1024);
    for (int i = 1; i < n; i++) {
        pthread_t t;
        if (pthread_create(&t, &attr, worker, 0) != 0) return 2;
    }
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    for (;;)
        pause();
}
"#;

/// #676 item 5, a measurement, not a check: what a `continue {timeout_ms: 500}` of an
/// idle target costs past its timeout (resume, all-stop, `thread_summary`), and a
/// `list_threads`, at 100, 500 and 2000 threads. Run with `--ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement: run with --ignored --nocapture"]
async fn all_stop_cost_by_thread_count() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let median = |mut v: Vec<f64>| {
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    };
    for n in [100usize, 500, 2000] {
        let (state, root) =
            pthread_state(&format!("all-stop-cost-{n}"), "idle", IDLE_THREADS_FIXTURE).await;
        std::fs::write(root.join("nthreads"), n.to_string()).unwrap();
        let target = PipedTarget::spawn(&root, "idle");
        let pid = target.pid();
        target.expect_lines(&["ready"]);
        let started = std::time::Instant::now();
        bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        let attach = ms(started.elapsed());
        let (mut over, mut listed) = (Vec::new(), Vec::new());
        for _ in 0..7 {
            let started = std::time::Instant::now();
            let stop = bounded(&state, "continue", json!({ "timeout_ms": 500 }), pid).await;
            over.push(ms(started.elapsed()) - 500.0);
            assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
            assert_eq!(stop["stop_reason"]["threads"].as_u64(), Some(n as u64));
            let started = std::time::Instant::now();
            let threads = tool(&state, "list_threads", json!({})).await;
            listed.push(ms(started.elapsed()));
            assert_eq!(threads["threads"].as_array().map(Vec::len), Some(n));
        }
        eprintln!(
            "ALL-STOP-COST threads={n} attach_ms={attach:.0} continue_past_timeout_ms \
             median={:.0} all={over:.0?} list_threads_ms median={:.0}",
            median(over.clone()),
            median(listed.clone()),
        );
        bounded(&state, "detach", json!({}), pid).await;
    }
}
