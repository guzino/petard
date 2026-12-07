// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The wait loop: exits, execs and external signals during steps and continues.

use super::*;

/// `name` on the target, as a failure message instead of a hang (8 s) or a panic.
async fn wait_loop_call(
    state: &Arc<Mutex<AppState>>,
    name: &str,
    args: Value,
    what: &str,
) -> Result<Value, String> {
    wait_loop_call_within(state, name, args, what, std::time::Duration::from_secs(8)).await
}

/// Continue until the process ends; returns every stop's `kind` (with its signal or
/// exit code). With `kill`, that signal is sent to the process after that many stops.
async fn wait_loop_run_out(
    state: &Arc<Mutex<AppState>>,
    pid: i64,
    kill: Option<(usize, i32)>,
    what: &str,
) -> Result<Vec<String>, String> {
    let limit = std::time::Duration::from_secs(8);
    wait_loop_run_out_within(state, pid, kill, what, limit).await
}

/// A stop's kind, `step` for a plain single-step's SIGTRAP (`kind: "signal"`) too.
fn step_kind(reason: &Value) -> &str {
    match text(&reason["kind"]) {
        "signal" if reason["signal"] == "SIGTRAP" => "step",
        kind => kind,
    }
}

/// `step` until `exited` (at most 6 steps); the kinds seen and the last stop.
async fn steps_to_exit(state: &Arc<Mutex<AppState>>, pid: i64, what: &str) -> (Vec<String>, Value) {
    let mut kinds = Vec::new();
    loop {
        let w = format!("{what} after {kinds:?}");
        let stop = match wait_loop_call(state, "step", json!({}), &w).await {
            Ok(stop) => stop,
            Err(e) => {
                wait_loop_abandon(state, pid).await;
                panic!("{e}");
            }
        };
        let reason = stop["stop_reason"].clone();
        kinds.push(step_kind(&reason).to_string());
        if reason["kind"] == "exited" || kinds.len() >= 6 {
            return (kinds, reason);
        }
    }
}

// #541: a timed-out `continue` leaves a vforking worker in `D`, never stopped. Stepping
// the leader over exit_group kills it; its end (and so the leader's) must be reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_exit_group_reaps_a_worker_a_timeout_left_running() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-vfork-d", "wl", WAIT_LOOP_FIXTURE).await;
    for mode in ["never", "process", "threads"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["vfork_worker"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "{mode}: {stop}");
        assert_eq!(
            stop["stop_reason"]["unstopped_tids"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "{mode}: the vforking worker is in D: {stop}"
        );
        tool(&state, "select_thread", json!({ "tid": pid })).await;
        let quit = tool(&state, "lookup_symbol", json!({ "query": "quit" })).await;
        tool(
            &state,
            "set_regs",
            json!({ "regs": { "rip": quit["addr"] } }),
        )
        .await;
        let (kinds, end) = steps_to_exit(&state, pid, mode).await;
        let want: &[&str] = match mode {
            "never" => &["step", "step", "exited"],
            _ => &["step", "step", "exiting", "exited"],
        };
        assert_eq!(kinds, want, "{mode}: {end}");
        assert_eq!(end["exit_code"], 5, "{mode}: {end}");
        assert_reaped(pid, mode);
    }
}

// #541: a worker's exit_group run by a `step` ends the process; without an exit stop
// (`never`) the worker's death came first and was taken for a lone thread's exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_of_a_worker_over_exit_group_reports_the_process_end() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-worker-quit", "wl", WAIT_LOOP_FIXTURE).await;
    for mode in ["never", "process"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["hits"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        let worker = loop {
            let stop = cont(&state).await;
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{mode}: {stop}");
            let tid = stop["stop_reason"]["tid"].as_i64().unwrap();
            if tid != pid {
                break tid;
            }
        };
        // Off the breakpoint first: the step-off is not what this is about.
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        tool(&state, "select_thread", json!({ "tid": worker })).await;
        let quit = tool(&state, "lookup_symbol", json!({ "query": "quit" })).await;
        tool(
            &state,
            "set_regs",
            json!({ "regs": { "rip": quit["addr"] } }),
        )
        .await;
        let (kinds, end) = steps_to_exit(&state, pid, mode).await;
        let want: &[&str] = match mode {
            "never" => &["step", "step", "exited"],
            _ => &["step", "step", "exiting", "exited"],
        };
        assert_eq!(kinds, want, "{mode}: {end}");
        assert_eq!(end["exit_code"], 5, "{mode}: {end}");
        assert_reaped(pid, mode);
    }
}

// #541: a worker's raw execve, run by a `step` or by a breakpoint's step-off, takes
// over the leader's pid. The step reports the new image on the leader, as `continue`
// reports an exec, instead of `waitpid <tid>: ECHILD`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_execve_during_a_step_is_reported_on_the_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-worker-exec", "wl", WAIT_LOOP_FIXTURE).await;
    for (at, steps) in [("exec_insn", 1), ("raw_execve", 2)] {
        for mode in ["process", "never"] {
            let what = format!("{at}/{mode}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "wl", "args": ["worker_exec"], "stop_at_exit": mode }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap();
            let bp = tool(&state, "set_breakpoint", json!({ "addr": at })).await;
            let stop = cont(&state).await;
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{what}: {stop}");
            let worker = stop["stop_reason"]["tid"].as_i64().unwrap();
            assert_ne!(worker, pid, "{what}: {stop}");
            let mut last = stop;
            for _ in 0..steps {
                last = match wait_loop_call(&state, "step", json!({}), &what).await {
                    Ok(stop) => stop,
                    Err(e) => {
                        wait_loop_abandon(&state, pid).await;
                        panic!("{e}");
                    }
                };
            }
            let reason = &last["stop_reason"];
            assert_eq!(step_kind(reason), "step", "{what}: {last}");
            assert_eq!(reason["tid"].as_i64(), Some(pid), "{what}: {last}");
            let exec = events_of(&last, "exec");
            assert_eq!(exec.len(), 1, "{what}: {last}");
            assert_eq!(
                exec[0]["former_tid"].as_i64(),
                Some(worker),
                "{what}: {last}"
            );
            let threads = tool(&state, "list_threads", json!({})).await;
            assert_eq!(
                threads["threads"].as_array().map(Vec::len),
                Some(1),
                "{what}: {threads}"
            );
            tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
            let seen = wait_loop_run_out(&state, pid, None, &what)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(
                seen.last().map(String::as_str),
                Some("exited:0"),
                "{what}: {seen:?}"
            );
            assert_reaped(pid, &what);
        }
    }
}

// #575: a worker keeps hitting a breakpoint while main execs. `de_thread` waits for the
// worker to die, so a worker held in its exit stop (or never collected) wedged
// `continue` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_never_wedges_when_main_execs_under_breakpoint_hits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-spin-exec", "wl", WAIT_LOOP_FIXTURE).await;
    let mut failures = Vec::new();
    for run in 0..50 {
        let mode = ["process", "threads", "never"][run % 3];
        let what = format!("run {run}/{mode}");
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["spin_exec"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        match wait_loop_run_out(&state, pid, None, &what).await {
            Ok(seen) if seen.last().map(String::as_str) == Some("exited:0") => {
                assert_reaped(pid, &what)
            }
            Ok(seen) => failures.push(format!("{what}: {seen:?}")),
            Err(e) => {
                failures.push(e);
                wait_loop_abandon(&state, pid).await;
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Three threads at breakpoints on `hit`; after six stops `sig` comes from outside.
/// `continue` must reach the process's end, with `want` as the last stop.
async fn external_signal_runs(sig: i32, modes: &[&str], runs: usize, want: &str) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let dir = format!("wait-loop-external-{sig}");
    let (state, _root) = pthread_state(&dir, "wl", WAIT_LOOP_FIXTURE).await;
    let mut failures = Vec::new();
    'runs: for run in 0..runs {
        for mode in modes {
            let what = format!("run {run}/{mode}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "wl", "args": ["hits"], "stop_at_exit": mode }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap();
            tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
            match wait_loop_run_out(&state, pid, Some((6, sig)), &what).await {
                Ok(seen) if seen.last().map(String::as_str) == Some(want) => {
                    assert_reaped(pid, &what)
                }
                Ok(seen) => failures.push(format!("{what}: {seen:?}")),
                Err(e) => {
                    failures.push(e);
                    wait_loop_abandon(&state, pid).await;
                    break 'runs;
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// #582: the step-off steps the leader with the SIGSEGV, a worker's exit stop claims the
// process exit, and the leader must not be stepped on into a zombie nobody reaps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_sigsegv_at_breakpoints_ends_the_process() {
    external_signal_runs(libc::SIGSEGV, &["process"], 50, "signaled:SIGSEGV").await;
}

// #582: SIGKILL from outside while every thread sits in a breakpoint stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_sigkill_at_breakpoints_ends_the_process_in_every_mode() {
    external_signal_runs(
        libc::SIGKILL,
        &["process", "threads", "never"],
        10,
        "signaled:SIGKILL",
    )
    .await;
}
