// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fork, vfork, exec and clone events on stops.

use super::*;

/// Launch `pe <mode>` with a breakpoint on `tick` and continue to it.
async fn proc_events_to_tick(dir: &str, mode: &str) -> (Arc<Mutex<AppState>>, Value, Value) {
    let (state, _root) = pthread_state(dir, "pe", PROC_EVENTS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "pe", "args": [mode] })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    (state, launched, stop)
}

/// The fork event names the child `tick` got, and the exit stop does not repeat it.
async fn assert_fork_reported(state: &Arc<Mutex<AppState>>, pid: i64, stop: &Value) {
    let forks = events_of(stop, "fork");
    assert_eq!(forks.len(), 1, "{stop}");
    assert_eq!(forks[0]["tid"].as_i64(), Some(pid), "{stop}");
    assert!(
        text(&forks[0]["at"]).to_ascii_lowercase().contains("fork"),
        "{stop}"
    );
    assert!(
        text(&forks[0]["caller"]).starts_with("fork_and_reap+"),
        "{stop}"
    );
    let child = tool(state, "get_regs", json!({})).await["regs"]["rdi"].clone();
    assert_eq!(forks[0]["child_pid"], child, "{stop}");
    // Launched: through the exiting stop (#490); attached: straight to the exit.
    let mut exit = cont(state).await;
    if exit["stop_reason"]["kind"] == "exiting" {
        assert!(exit["stop_reason"].get("events").is_none(), "{exit}");
        exit = cont(state).await;
    }
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert!(exit["stop_reason"].get("events").is_none(), "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_events_are_reported_and_listed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) = proc_events_to_tick("proc-events-fork", "fork").await;
    let pid = launched["pid"].as_i64().unwrap();
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(listed["targets"][0]["pid"].as_i64(), Some(pid), "{listed}");
    assert_eq!(
        listed["targets"][0]["parent_pid"].as_u64(),
        Some(u64::from(std::process::id())),
        "a launched target is a child of petard-control: {listed}"
    );
    assert_fork_reported(&state, pid, &stop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_reports_the_vfork_but_not_the_released_childs_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) = proc_events_to_tick("proc-events-system", "system").await;
    let vforks = events_of(&stop, "vfork");
    assert_eq!(vforks.len(), 1, "{stop}");
    assert_eq!(vforks[0]["tid"], launched["pid"], "{stop}");
    assert!(vforks[0]["child_pid"].as_i64().unwrap() > 0, "{stop}");
    assert!(vforks[0].get("caller").is_none(), "{stop}");
    assert!(events_of(&stop, "exec").is_empty(), "{stop}");
    assert!(events_of(&stop, "fork").is_empty(), "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(
        regs["regs"]["rdi"], 0,
        "system(\"true\") returned 0: {regs}"
    );
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// The vfork of `posix_spawn` stops in glibc's `clone`, which ends the unwind: no
/// caller, rather than a data pointer read off the stack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posix_spawn_vfork_has_no_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _launched, stop) = proc_events_to_tick("proc-events-spawn", "spawn").await;
    let vforks = events_of(&stop, "vfork");
    assert_eq!(vforks.len(), 1, "{stop}");
    assert!(vforks[0]["at"].is_string(), "{stop}");
    assert!(vforks[0].get("caller").is_none(), "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"], 0, "posix_spawn of true: {regs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_self_is_reported_on_the_exit_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("proc-events-exec", "pe", PROC_EVENTS_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "pe", "args": ["exec"] }),
    )
    .await;
    // The exec is reported on the next stop: the exiting stop (#490).
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exiting", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "exited", "{gone}");
    assert!(gone["stop_reason"].get("events").is_none(), "{gone}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "mode=after\n", "{out}");
    let execs = events_of(&exit, "exec");
    assert_eq!(execs.len(), 1, "{exit}");
    assert_eq!(execs[0]["tid"], launched["pid"], "{exit}");
    let binary = std::fs::canonicalize(root.join("pe")).unwrap();
    assert_eq!(
        text(&execs[0]["path"]),
        binary.display().to_string(),
        "{exit}"
    );
    assert!(execs[0].get("former_tid").is_none(), "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pthread_create_is_counted_not_listed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, _launched, stop) = proc_events_to_tick("proc-events-thread", "thread").await;
    assert_eq!(stop["stop_reason"]["threads_created"], 1, "{stop}");
    assert!(stop["stop_reason"].get("events").is_none(), "{stop}");
}

/// A thread pool must not push the fork out of the bounded event list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_after_many_threads_keeps_its_row() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) =
        proc_events_to_tick("proc-events-threads-fork", "threads_then_fork").await;
    assert_eq!(stop["stop_reason"]["threads_created"], 40, "{stop}");
    assert!(
        stop["stop_reason"].get("events_dropped").is_none(),
        "{stop}"
    );
    assert_eq!(
        stop["stop_reason"]["events"].as_array().map(Vec::len),
        Some(1)
    );
    assert_fork_reported(&state, launched["pid"].as_i64().unwrap(), &stop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_beyond_the_per_stop_cap_are_counted_as_dropped() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, _launched, stop) = proc_events_to_tick("proc-events-many", "many").await;
    let forks = events_of(&stop, "fork");
    assert_eq!(forks.len(), 32, "{stop}");
    assert_eq!(
        stop["stop_reason"]["events_dropped"],
        json!({ "fork": 8 }),
        "{stop}"
    );
    let children: std::collections::HashSet<i64> = forks
        .iter()
        .map(|e| e["child_pid"].as_i64().unwrap())
        .collect();
    assert_eq!(children.len(), 32, "one row per child: {stop}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_events_are_reported_under_attach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("proc-events-attach", "pe", PROC_EVENTS_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    let mut child = std::process::Command::new(root.join("pe"))
        .arg("attach")
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn pe");
    let pid = child.id() as i64;
    tool(&state, "attach", json!({ "pid": pid })).await;
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(
        listed["targets"][0]["parent_pid"].as_u64(),
        Some(u64::from(std::process::id())),
        "{listed}"
    );
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_fork_reported(&state, pid, &stop).await;
    let _ = child.wait();
}
