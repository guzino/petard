// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Exit stops (`stop_at_exit`) and process ends with other threads stopped.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_keeps_state_readable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit", "exits", EXIT_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "exits" })).await;
    assert_eq!(
        launched["stop_at_exit"], "process",
        "launch default: {launched}"
    );
    let pid = launched["pid"].as_i64().unwrap();

    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{stop}");
    assert_eq!(reason["exit_code"], 3, "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let syms: Vec<&str> = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    let finish = syms
        .iter()
        .position(|s| *s == "finish")
        .unwrap_or_else(|| panic!("finish frame: {bt}"));
    assert_eq!(syms.get(finish + 1), Some(&"main"), "{syms:?}");
    assert!(
        syms[..finish]
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("exit")),
        "exit above finish: {syms:?}"
    );
    let global = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(global["data_hex"], "0d600000", "{global}");
    {
        let app = state.lock().await;
        let node = app
            .session
            .ir
            .nodes
            .values()
            .find(|n| n.props.get("pid").and_then(Value::as_i64) == Some(pid))
            .expect("process node");
        let final_state = &node.props["final_state"];
        assert_eq!(final_state["exit_code"], 3, "{final_state}");
        assert_eq!(final_state["tid"].as_i64(), Some(pid), "{final_state}");
        assert!(final_state["pc"].is_u64(), "{final_state}");
    }

    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");

    // A fatal signal: first the signal stop, then the exit stop naming it.
    launch_exits(&state, "abort", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    assert!(stop["stop_reason"]["exit_code"].is_null(), "{stop}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGABRT", "{gone}");

    // A raw exit_group never passes through libc's exit.
    launch_exits(&state, "exit_group", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 5, "{stop}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 5, "{exit}");

    let bad = call_tool(
        "launch",
        json!({ "binary": "exits", "stop_at_exit": "sometimes" }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("stop_at_exit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_of_a_threaded_process_names_the_leader_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-threads", "exits", EXIT_FIXTURE).await;

    // The workers' own exit events never stop `continue`, and stepping the exiting
    // leader (reported only after every thread is reaped) does not hang.
    for finish_with in ["continue", "step"] {
        let pid = launch_exits(&state, "threads", "process").await;
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "exiting", "{stop}");
        assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tool(&state, finish_with, json!({})),
        )
        .await
        .expect("returned");
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{finish_with}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    }

    // `threads`: worker exits may stop too, but the process stop comes exactly once.
    let pid = launch_exits(&state, "threads", "threads").await;
    let mut kinds = Vec::new();
    while kinds.last().is_none_or(|k| k != "exited") && kinds.len() < 6 {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "thread_exiting" {
            assert_ne!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        }
        kinds.push(stop["stop_reason"]["kind"].as_str().unwrap().to_string());
    }
    let (last, before) = kinds.split_last().unwrap();
    assert_eq!(last, "exited", "{kinds:?}");
    assert_eq!(
        before.iter().filter(|k| *k == "exiting").count(),
        1,
        "{kinds:?}"
    );
    assert!(
        before
            .iter()
            .all(|k| k == "exiting" || k == "thread_exiting"),
        "{kinds:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_at_the_exiting_stop_returns_and_launch_still_works() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-reset", "exits", EXIT_FIXTURE).await;
    // The process is already exiting, so the kernel drops reset's SIGKILL: every task
    // parked at its exit stop must be resumed, not waited on.
    for (mode, how) in [
        ("process", "mid_syscall"),
        ("threads", "mid_syscall"),
        ("process", "exit"),
    ] {
        let pid = launch_exits(&state, how, mode).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{mode}: {stop}");
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        let started = std::time::Instant::now();
        let reset = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tool(&state, "reset", json!({})),
        )
        .await
        .expect("reset at the exiting stop returned");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{mode}: reset took {:?}",
            started.elapsed()
        );
        assert_eq!(reset["killed"], json!([pid]), "{reset}");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "{mode}: {pid} reaped"
        );
    }
    launch_exits(&state, "exit", "process").await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_names_the_thread_that_ends_the_process() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-who", "exits", EXIT_FIXTURE).await;

    // The leader's pthread_exit ends one thread, not the process: the only exit stop
    // is the worker's exit(9).
    let pid = launch_exits(&state, "leader_pthread_exit", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    assert_eq!(stops.len(), 2, "{stops:?}");
    assert_eq!(stops[0].0, "exiting", "{stops:?}");
    assert_ne!(stops[0].1, pid, "the worker ends the process: {stops:?}");
    assert_eq!(stops[0].2, 9, "{stops:?}");
    assert_eq!((stops[1].0.as_str(), &stops[1].2), ("exited", &json!(9)));

    // `threads`: the leader's own end is a thread_exiting stop, then the worker's.
    let pid = launch_exits(&state, "leader_pthread_exit", "threads").await;
    let stops = kinds_to_exit(&state, 5).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["thread_exiting", "exiting", "exited"], "{stops:?}");
    assert_eq!((stops[0].1, &stops[0].2), (pid, &json!(0)), "{stops:?}");
    assert_ne!(stops[1].1, pid, "{stops:?}");
    assert_eq!(stops[1].2, 9, "{stops:?}");

    // The last thread leaving ends the process too.
    let pid = launch_exits(&state, "last_thread", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_ne!(stops[0].1, pid, "{stops:?}");
    assert_eq!(stops[0].2, 0, "{stops:?}");

    // Two workers ending at the same moment: an exit stop seen while the other thread
    // is being stopped is held and reported, never lost.
    let pid = launch_exits(&state, "threads_exit_together", "threads").await;
    let stops = kinds_to_exit(&state, 6).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(
        kinds,
        ["thread_exiting", "thread_exiting", "exiting", "exited"],
        "{stops:?}"
    );
    assert!(stops[0].1 != pid && stops[1].1 != pid && stops[0].1 != stops[1].1);
    assert_eq!((stops[2].1, &stops[2].2), (pid, &json!(3)), "{stops:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_through_exec_fork_vfork_and_odd_statuses() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-cases", "exits", EXIT_FIXTURE).await;

    // A worker execs: the threads execve kills are no process exit; the new image's
    // exit_group(5) is.
    let pid = launch_exits(&state, "exec_worker", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_eq!((stops[0].1, &stops[0].2), (pid, &json!(5)), "{stops:?}");
    assert_eq!(stops[1].2, 5, "{stops:?}");

    // A forked child's exit and a still-running vfork child are not this process.
    for how in ["fork", "vfork"] {
        let pid = launch_exits(&state, how, "process").await;
        let stops = kinds_to_exit(&state, 4).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{how}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(3)),
            "{how}: {stops:?}"
        );
        assert_eq!(stops[1].2, 3, "{how}: {stops:?}");
    }

    // exit(300) is reported as the kernel keeps it: 300 & 0xff.
    launch_exits(&state, "exit300", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    assert_eq!(stops[0].0, "exiting", "{stops:?}");
    assert_eq!(stops[0].2, 44, "{stops:?}");
    assert_eq!((stops[1].0.as_str(), &stops[1].2), ("exited", &json!(44)));

    // A core-dumping signal.
    launch_exits(&state, "segv", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{gone}");
}

/// Wait until `pid` (just spawned) sits in its `sleep`. `Command::spawn` returns once
/// the child's execve is past the point of no return, not once it is done. An attach
/// that lands mid-exec gets the legacy post-exec SIGTRAP (PTRACE_O_TRACEEXEC is not
/// set yet) as its first stop, so the attach's own SIGSTOP stays pending and is
/// reported later as an extra `signal` stop in the loader.
async fn wait_until_sleeping(pid: i32) {
    let sleeping = [libc::SYS_clock_nanosleep, libc::SYS_nanosleep].map(|n| n.to_string());
    let started = std::time::Instant::now();
    loop {
        let syscall = std::fs::read_to_string(format!("/proc/{pid}/syscall")).unwrap_or_default();
        let nr = syscall.split_whitespace().next().unwrap_or_default();
        if sleeping.iter().any(|s| s == nr) {
            return;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "pid {pid} never reached its sleep: {syscall:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_detach_and_attach_around_the_exiting_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-stop-at-exit-step", "exits", EXIT_FIXTURE).await;

    // step / step_over at the exit stop finish the exit, from the leader or a worker.
    for (how, tool_name, code) in [
        ("exit", "step", 3),
        ("exit", "step_over", 3),
        ("leader_pthread_exit", "step", 9),
    ] {
        launch_exits(&state, how, "process").await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{how}: {stop}");
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tool(&state, tool_name, json!({})),
        )
        .await
        .expect("returned");
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{how} {tool_name}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], code, "{exit}");
    }

    // Detached at the exit stop, the process ends with its own status for its parent.
    let pid = launch_exits(&state, "exit", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    tool(&state, "detach", json!({})).await;
    let status = detached_exit_status(pid as i32, std::time::Duration::from_secs(5))
        .await
        .expect("detached process never ended");
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 3,
        "{status:#x}"
    );

    // attach defaults to never; asked, it stops at the exit as launch does.
    for (asked, kinds) in [
        (None, vec!["exited"]),
        (Some("process"), vec!["exiting", "exited"]),
    ] {
        let mut child = std::process::Command::new(root.join("exits"))
            .arg("sleep")
            .current_dir(&root)
            .spawn()
            .expect("spawn exits");
        wait_until_sleeping(child.id() as i32).await;
        let mut args = json!({ "pid": child.id() as i64 });
        if let Some(mode) = asked {
            args["stop_at_exit"] = json!(mode);
        }
        let attached = tool(&state, "attach", args).await;
        assert_eq!(
            attached["stop_at_exit"],
            asked.unwrap_or("never"),
            "{attached}"
        );
        let stops = kinds_to_exit(&state, 4).await;
        let got: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(got, kinds, "{asked:?}: {stops:?}");
        assert_eq!(stops.last().unwrap().2, 3, "{stops:?}");
        // Already reaped by the tracer: this only settles the handle.
        let _ = child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_reports_exit_when_main_returns_past_stopped_threads() {
    // #535: main returning (exit_group) kills threads still in their ptrace stop. They
    // become zombies only the tracer reaps, and the leader's exit waits on them: dropping
    // them unreaped hung `continue` forever. Whether exit_group beats the resume of the
    // other threads is a race, so loop.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-exit-stuck-threads",
        "stuck",
        EXIT_WITH_STUCK_THREADS_FIXTURE,
    )
    .await;
    let cont_within = |secs: u64| {
        let state = state.clone();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(secs),
                tool(&state, "continue", json!({})),
            )
            .await
        }
    };

    // Without a breakpoint the fixture simply exits.
    tool(&state, "launch", json!({ "binary": "stuck" })).await;
    let exit = cont_within(10).await.expect("continue to exit returned");
    assert_eq!(exit["stop_reason"]["kind"], "exiting", "{exit}");
    let exit = cont_within(10).await.expect("continue to exit returned");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");

    // Every other run without the exit stop (#490), the way it ran before it.
    for run in 0..30 {
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        tool(
            &state,
            "launch",
            json!({ "binary": "stuck", "stop_at_exit": stop_at_exit }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "quit" })).await;
        let stop = cont_within(10)
            .await
            .unwrap_or_else(|_| panic!("run {run}: continue to quit returned"));
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "run {run}: {stop}"
        );
        assert!(
            stop["stop_reason"]["threads"].as_u64().unwrap_or(1) >= 4,
            "run {run}: {stop}"
        );
        let mut exit = cont_within(5)
            .await
            .unwrap_or_else(|_| panic!("run {run}: continue past exit_group hung"));
        if stop_at_exit == "process" {
            assert_eq!(exit["stop_reason"]["kind"], "exiting", "run {run}: {exit}");
            assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
            exit = cont_within(5)
                .await
                .unwrap_or_else(|_| panic!("run {run}: continue past exiting hung"));
        }
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
    }
}

/// `name` (no arguments) with a deadline: a hang is the bug, not a slow test.
async fn tool_within(state: &Arc<Mutex<AppState>>, name: &str, secs: u64, what: &str) -> Value {
    let limit = std::time::Duration::from_secs(secs);
    within(state, limit, tool(state, name, json!({})))
        .await
        .unwrap_or_else(|| panic!("{what}: {name} hung"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_and_continue_over_exit_group_with_other_threads_stopped() {
    // #535: a breakpoint on main's exit_group `syscall`, every other thread stopped. The
    // step-off (from `continue`) or a `step` runs exit_group, which kills the stopped
    // threads in their ptrace stop; the leader's exit is reported only once they are
    // reaped, so a blocking wait on the stepped leader alone never returned.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-step-exit-group",
        "stuck",
        EXIT_WITH_STUCK_THREADS_FIXTURE,
    )
    .await;
    for run in 0..20 {
        let what = format!("run {run}");
        // Step and continue, each with and without the exit stop (#490).
        let stop_at_exit = if run % 4 < 2 { "process" } else { "never" };
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "stuck", "stop_at_exit": stop_at_exit }),
        )
        .await;
        let leader = launched["pid"].as_i64().unwrap();
        // `mov $231, %eax` (5 bytes) and `xor %edi, %edi` (2) come first.
        tool(&state, "set_breakpoint", json!({ "addr": "quit+7" })).await;
        let stop = tool_within(&state, "continue", 10, &what).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{what}: {stop}");
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(leader), "{stop}");
        assert!(
            stop["stop_reason"]["threads"].as_u64().unwrap_or(1) >= 4,
            "{what}: {stop}"
        );
        let over = if run % 2 == 0 { "step" } else { "continue" };
        let mut exit = tool_within(&state, over, 5, &what).await;
        if stop_at_exit == "process" {
            // The step-off ran exit_group: the leader's exit stop.
            let reason = &exit["stop_reason"];
            assert_eq!(reason["kind"], "exiting", "{what} {over}: {exit}");
            assert_eq!(reason["tid"].as_i64(), Some(leader), "{exit}");
            assert_eq!(reason["exit_code"], 0, "{what} {over}: {exit}");
            exit = tool_within(&state, over, 5, &what).await;
        }
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{what} {over}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "{what} {over}: {exit}");
    }
}

/// Four workers keep hitting `hit` while main, once 40 hits are in, calls exit_group:
/// sooner or later it does so while a worker sits in its breakpoint stop.
const EXIT_DURING_HITS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
void *worker(void *arg) {
    (void)arg;
    for (;;) hit();
}
int main(void) {
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, worker, NULL);
    while (hits < 40) {
    }
    _exit(0);
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_reports_exit_when_main_exits_as_a_worker_reports_a_breakpoint() {
    // #535: a worker reports its breakpoint stop, then main runs exit_group before its
    // SIGSTOP lands. That kills the reporting worker in its ptrace stop; unreaped, it
    // held back the leader's exit while all-stop waited on the leader forever.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-exit-during-hits", "hits", EXIT_DURING_HITS_FIXTURE).await;
    for run in 0..6 {
        // Every other run without the exit stop (#490), the way it ran before it.
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        tool(
            &state,
            "launch",
            json!({ "binary": "hits", "stop_at_exit": stop_at_exit }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        let mut stops = 0;
        let mut exiting = 0;
        let exit = loop {
            let what = format!("run {run} continue {stops}");
            let stop = tool_within(&state, "continue", 5, &what).await;
            match stop["stop_reason"]["kind"].as_str() {
                Some("breakpoint") => stops += 1,
                Some("exiting") => {
                    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{what}: {stop}");
                    exiting += 1;
                }
                _ => break stop,
            }
            assert!(stops < 1000, "run {run}: main never exited");
        };
        let want = if stop_at_exit == "process" { 1 } else { 0 };
        assert_eq!(exiting, want, "run {run}: exit stops");
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
        assert!(stops >= 30, "run {run}: {stops} hits before the exit");
    }
}

/// The leader and one worker keep hitting `hit`; the other worker spins until five hits
/// are in, then writes through NULL. It is stopped with the others at each breakpoint
/// stop, so it faults right as the threads are resumed from one.
const SEGV_DURING_RESUME_FIXTURE: &str = r#"#include <pthread.h>
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
void *hitter(void *arg) {
    (void)arg;
    for (;;) hit();
}
void *faulter(void *arg) {
    (void)arg;
    while (hits < 5) {
    }
    *(volatile int *)0 = 1;
    return NULL;
}
int main(void) {
    pthread_t t[2];
    pthread_create(&t[0], NULL, hitter, NULL);
    pthread_create(&t[1], NULL, faulter, NULL);
    for (;;) hit();
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segv_in_a_worker_as_threads_resume_is_delivered_and_ends_the_process() {
    // #540: a worker faults while the threads are resumed from a breakpoint stop. After
    // the SIGSEGV stop, the next `continue` reported a phantom SIGTRAP on the leader and
    // the one after failed with `PTRACE_POKEDATA failed: ESRCH` instead of reporting the
    // process killed. The fault racing the other threads' breakpoint hits is the point,
    // so loop.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-segv-during-resume",
        "segv",
        SEGV_DURING_RESUME_FIXTURE,
    )
    .await;
    for run in 0..20 {
        // Every other run without the exit stop (#490), the way the issue was found.
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "segv", "stop_at_exit": stop_at_exit }),
        )
        .await;
        let leader = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        // `kind:signal`, with `@L` for a stop of the leader.
        let mut seen: Vec<String> = Vec::new();
        let gone = loop {
            let what = format!("run {run} ({stop_at_exit}) after {seen:?}");
            let stop = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                call_tool("continue", json!({}), &state),
            )
            .await
            .unwrap_or_else(|_| panic!("{what}: continue hung"))
            .unwrap_or_else(|e| panic!("{what}: continue failed: {e:#}"));
            let r = &stop["stop_reason"];
            let kind = text(&r["kind"]);
            let on_leader = if r["tid"].as_i64() == Some(leader) {
                "@L"
            } else {
                ""
            };
            seen.push(format!("{kind}:{}{on_leader}", text(&r["signal"])));
            if !matches!(kind, "breakpoint" | "signal" | "exiting") {
                break stop;
            }
            assert!(seen.len() < 200, "{what}: the worker never faulted");
        };
        let what = format!("run {run} ({stop_at_exit}): {seen:?}");
        assert_eq!(gone["stop_reason"]["kind"], "signaled", "{what}: {gone}");
        assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{what}: {gone}");
        // Breakpoint stops, the worker's fault, then nothing but breakpoint stops taken
        // before the fault was delivered, the exit stop (`process`) and the end. No
        // SIGTRAP signal stop.
        let fault = seen
            .iter()
            .position(|s| s == "signal:SIGSEGV")
            .unwrap_or_else(|| panic!("{what}: no SIGSEGV stop of the worker"));
        let bp = |s: &String| s.starts_with("breakpoint:SIGTRAP");
        assert!(seen[..fault].iter().all(bp), "{what}");
        let mut tail = seen.len() - 1;
        if stop_at_exit == "process" {
            tail -= 1;
            assert_eq!(
                seen[tail].trim_end_matches("@L"),
                "exiting:SIGSEGV",
                "{what}"
            );
        }
        assert!(seen[fault + 1..tail].iter().all(bp), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchpoint_fires_in_any_thread_and_reset_never_hangs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-threads-watch").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "shared", "kind": "watch_write", "len": 4 }),
    )
    .await;
    let mut seen = 0;
    for _ in 0..2 {
        let hit = cont(&state).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "watchpoint", "{hit}");
        assert_ne!(reason["tid"].as_i64(), Some(pid), "{hit}");
        assert!(
            text(&reason["watch"]["pc_after_location"]).starts_with("bump+"),
            "{hit}"
        );
        seen += 1;
    }
    assert_eq!(seen, 2);

    // A target stopped with live worker threads: reset must reap them all.
    let reset = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "reset", json!({})),
    )
    .await
    .expect("reset returned");
    assert_eq!(reset["ok"], true);

    // Control is still usable afterwards; the watchpoint's spec is not planted again
    // (#438).
    tool(
        &state,
        "launch",
        json!({ "binary": "threads", "breakpoints": "none" }),
    )
    .await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

// #997: a session dropped with a live target (a test that failed mid-run) kills and
// reaps it, at a breakpoint with its worker threads alive and parked at its exit stop
// alike. Left traced by nobody, it stayed in its stop for good, and the next tests
// counting their own zombie children found it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_session_kills_and_reaps_its_targets() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for stop_at in ["breakpoint", "exiting"] {
        let (state, _root) = threads_state(&format!("debug-997-drop-{stop_at}")).await;
        let pid = tool(&state, "launch", json!({ "binary": "threads" })).await["pid"]
            .as_i64()
            .unwrap();
        if stop_at == "breakpoint" {
            tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
        }
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], stop_at, "{stop}");
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        drop(state);
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "{stop_at}: target {pid} outlived its session"
        );
    }
}
