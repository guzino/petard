// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A launched target whose main thread called `pthread_exit` while a worker runs on
//! (#525): the thread-group leader is a zombie the kernel keeps until the last thread
//! ends, with no memory and refusing every ptrace request that needs a stopped task.

use super::*;

/// The worker waits until `main`'s `pthread_exit` has made the leader a zombie, then
/// calls `tick` in a loop: `ROUNDS` times before `exit(7)` (`loop`), twice before
/// exec'ing itself as `done` (`exec`: the new image's `main` calls `tick` once and
/// returns 5), or forever (`forever`, 2 ms apart). `race` does not wait: its `ROUNDS`
/// calls, 1 ms apart, meet the leader's exit wherever it falls.
const ZOMBIE_LEADER_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#define ROUNDS 5
volatile int ticks;
__attribute__((noinline)) void tick(void) { ticks++; }
static pid_t leader;
static int leader_is_zombie(void) {
    char path[64], stat[512];
    snprintf(path, sizeof path, "/proc/self/task/%d/stat", (int)leader);
    FILE *f = fopen(path, "r");
    if (!f) return 1;
    size_t n = fread(stat, 1, sizeof stat - 1, f);
    fclose(f);
    stat[n] = 0;
    char *close = strrchr(stat, ')');
    return close && (close[2] == 'Z' || close[2] == 'X');
}
static void *worker(void *arg) {
    const char *how = arg;
    if (!strcmp(how, "race")) {
        for (int i = 0; i < ROUNDS; i++) {
            tick();
            usleep(1000);
        }
        exit(7);
    }
    while (!leader_is_zombie()) usleep(1000);
    if (!strcmp(how, "forever")) {
        for (;;) {
            tick();
            usleep(2000);
        }
    }
    int rounds = strcmp(how, "exec") ? ROUNDS : 2;
    for (int i = 0; i < rounds; i++) tick();
    if (!strcmp(how, "exec")) {
        execl("/proc/thread-self/exe", "zleader", "done", (char *)NULL);
        exit(99);
    }
    exit(7);
}
int main(int argc, char **argv) {
    const char *how = argc > 1 ? argv[1] : "loop";
    if (!strcmp(how, "done")) {
        tick();
        return 5;
    }
    leader = getpid();
    pthread_t t;
    pthread_create(&t, NULL, worker, (void *)how);
    pthread_exit(NULL);
}
"#;

/// `continue {timeout_ms}` bounded twice: a wedge shows as `kind: "timeout"` or, when
/// even the timeout cannot bring the target back, as the outer deadline.
async fn cont_within(state: &Arc<Mutex<AppState>>) -> Value {
    let (stop, _) = timed(state, "continue", json!({ "timeout_ms": 8000 })).await;
    assert_ne!(stop["stop_reason"]["kind"], "timeout", "wedged: {stop}");
    stop
}

async fn launch_zleader(state: &Arc<Mutex<AppState>>, how: &str, stop_at_exit: &str) -> i64 {
    let launched = tool(
        state,
        "launch",
        // Each case sets its own breakpoints: none kept from the one before (#438).
        json!({ "binary": "zleader", "args": [how], "stop_at_exit": stop_at_exit, "breakpoints": "none" }),
    )
    .await;
    launched["pid"].as_i64().expect("pid")
}

/// Continues to the process's end, which must be `exited` with `code`, with at most
/// one `exiting` stop (`stop_at_exit: process`) on the way.
async fn run_to_exit(state: &Arc<Mutex<AppState>>, code: i64) -> Value {
    let mut exiting = 0;
    loop {
        let stop = cont_within(state).await;
        match text(&stop["stop_reason"]["kind"]) {
            "exiting" => {
                exiting += 1;
                assert_eq!(stop["stop_reason"]["exit_code"], code, "{stop}");
                assert_eq!(exiting, 1, "one exit stop: {stop}");
            }
            "exited" => {
                assert_eq!(stop["stop_reason"]["exit_code"], code, "{stop}");
                return stop;
            }
            _ => panic!("expected the process's end: {stop}"),
        }
    }
}

fn leader_state(pid: i64) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

/// A hit of `tick` in the worker, with the leader a zombie.
fn assert_worker_hit(stop: &Value, pid: i64) -> i64 {
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    assert!(text(&reason["location"]).starts_with("tick"), "{stop}");
    let tid = reason["tid"].as_i64().expect("tid");
    assert_ne!(tid, pid, "hit in the worker: {stop}");
    assert_eq!(leader_state(pid), Some('Z'), "the leader is a zombie");
    tid
}

/// Every `tick` call is a hit in the worker; each continue steps off the breakpoint
/// and plants it again through the worker, and the run ends `exited` 7.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zombie_leader_continue_hits_every_tick_and_exits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("zombie-leader-loop", "zleader", ZOMBIE_LEADER_FIXTURE).await;
    let pid = launch_zleader(&state, "loop", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut worker = None;
    for round in 0..5 {
        let stop = cont_within(&state).await;
        let tid = assert_worker_hit(&stop, pid);
        assert_eq!(*worker.get_or_insert(tid), tid, "round {round}: {stop}");
        let read = tool(&state, "read_memory", json!({ "addr": "ticks", "len": 4 })).await;
        assert_eq!(
            read["data_hex"],
            format!("{round:02x}000000"),
            "round {round}: {read}"
        );
    }
    run_to_exit(&state, 7).await;
    assert_eq!(leader_state(pid), None, "the process is reaped");
}

/// `step` and `step_over` off the breakpoint in the worker, with the leader a zombie:
/// the int3 goes back in through the worker, so the next call is a hit again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zombie_leader_step_off_replants_through_the_worker() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("zombie-leader-step-off", "zleader", ZOMBIE_LEADER_FIXTURE).await;
    let pid = launch_zleader(&state, "loop", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont_within(&state).await;
    let worker = assert_worker_hit(&stop, pid);
    for name in ["step", "step_over"] {
        let (stepped, _) = timed(&state, name, json!({})).await;
        let reason = &stepped["stop_reason"];
        assert_eq!(reason["kind"], "step", "{name}: {stepped}");
        assert_eq!(reason["tid"].as_i64(), Some(worker), "{name}: {stepped}");
        assert!(text(&reason["location"]).starts_with("tick+"), "{stepped}");
    }
    for _ in 1..5 {
        let stop = cont_within(&state).await;
        assert_eq!(assert_worker_hit(&stop, pid), worker, "{stop}");
    }
    run_to_exit(&state, 7).await;
}

/// The worker execs after the leader's exit: the kernel makes it the leader, under the
/// leader's pid. `tick` is planted again in the new image and hit there by that pid,
/// and the new image's `return 5` ends the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zombie_leader_worker_exec_becomes_the_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("zombie-leader-exec", "zleader", ZOMBIE_LEADER_FIXTURE).await;
    let pid = launch_zleader(&state, "exec", "never").await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    for _ in 0..2 {
        let stop = cont_within(&state).await;
        assert_worker_hit(&stop, pid);
    }
    let mut hit_after_exec = false;
    let mut exit = Value::Null;
    for _ in 0..6 {
        let stop = cont_within(&state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "breakpoint" => {
                assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
                assert!(text(&reason["location"]).starts_with("tick"), "{stop}");
                let read = tool(&state, "read_memory", json!({ "addr": "ticks", "len": 4 })).await;
                assert_eq!(read["data_hex"], "00000000", "the new image: {read}");
                hit_after_exec = true;
            }
            "exited" | "signaled" => {
                exit = stop;
                break;
            }
            _ => {}
        }
    }
    assert!(hit_after_exec, "tick hit in the new image");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 5, "{exit}");
}

/// `detach` at a worker's hit with the leader a zombie: the breakpoint is lifted, the
/// worker runs on untraced, and the session is free for the next target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zombie_leader_detach_lets_the_worker_run_on() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("zombie-leader-detach", "zleader", ZOMBIE_LEADER_FIXTURE).await;
    let pid = launch_zleader(&state, "forever", "never").await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont_within(&state).await;
    let worker = assert_worker_hit(&stop, pid);
    let again = cont_within(&state).await;
    assert_eq!(assert_worker_hit(&again, pid), worker, "{again}");

    let detached = bounded(&state, "detach", json!({}), pid as i32).await;
    assert_eq!(detached["ok"], true, "{detached}");
    // Untraced and running (no int3 left to kill it).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = thread_rows(pid as i32);
        let w = rows.iter().find(|r| r.0 == worker);
        if w.is_some_and(|r| r.2 == 0 && matches!(r.1, 'S' | 'R')) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker runs untraced after detach: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let rows = thread_rows(pid as i32);
    assert!(
        rows.iter().any(|r| r.0 == worker && r.2 == 0 && r.1 != 't'),
        "still running untraced: {rows:?}"
    );
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    // The session took no harm: a fresh launch runs to its exit.
    let pid = launch_zleader(&state, "loop", "never").await;
    run_to_exit(&state, 7).await;
    assert_eq!(leader_state(pid), None);
}

/// The leader's `pthread_exit` lands among the worker's hits, under every
/// `stop_at_exit` mode: each `tick` is one hit in the worker, the leader's own end is a
/// `thread_exiting` stop only under `threads`, and the run ends `exited` 7.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zombie_leader_exit_among_the_workers_hits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("zombie-leader-race", "zleader", ZOMBIE_LEADER_FIXTURE).await;
    for mode in ["never", "process", "threads"] {
        let pid = launch_zleader(&state, "race", mode).await;
        tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let (mut hits, mut leader_ends, mut exiting) = (0, 0, 0);
        let end = loop {
            let stop = cont_within(&state).await;
            let reason = &stop["stop_reason"];
            match text(&reason["kind"]) {
                "breakpoint" => {
                    assert_ne!(reason["tid"].as_i64(), Some(pid), "{mode}: {stop}");
                    hits += 1;
                }
                "thread_exiting" => {
                    assert_eq!(reason["tid"].as_i64(), Some(pid), "{mode}: {stop}");
                    leader_ends += 1;
                }
                "exiting" => exiting += 1,
                "exited" => break stop,
                _ => panic!("{mode}: {stop}"),
            }
        };
        assert_eq!(hits, 5, "{mode}");
        assert_eq!(leader_ends, i32::from(mode == "threads"), "{mode}");
        assert_eq!(exiting, i32::from(mode != "never"), "{mode}");
        assert_eq!(end["stop_reason"]["exit_code"], 7, "{mode}: {end}");
    }
}
