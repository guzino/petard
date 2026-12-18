// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Continue timeouts, hung targets and writes refused at the exit stop.

use super::*;

/// `continue {timeout_ms}` on a target that never stops by itself.
async fn cont_timeout(state: &Arc<Mutex<AppState>>, timeout_ms: u64) -> Value {
    let (stop, elapsed) = timed(state, "continue", json!({ "timeout_ms": timeout_ms })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{stop}");
    assert_ne!(reason["stopped"], false, "{stop}");
    assert_eq!(reason["timeout_ms"].as_u64(), Some(timeout_ms), "{stop}");
    assert!(
        elapsed >= timeout_ms && elapsed < timeout_ms + 3000,
        "{elapsed} ms: {stop}"
    );
    stop
}

/// Every thread is in the timeout's `thread_summary`, and every thread is stopped.
async fn assert_all_threads_summarized(state: &Arc<Mutex<AppState>>, stop: &Value) {
    let listed = tool(state, "list_threads", json!({})).await;
    let tids = |v: &Value| -> Vec<i64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|t| t["tid"].as_i64().unwrap())
            .collect()
    };
    let summary = &stop["stop_reason"]["thread_summary"];
    assert_eq!(tids(summary), tids(&listed["threads"]), "{stop}\n{listed}");
    for t in listed["threads"].as_array().unwrap() {
        assert_eq!(t["state"], "t", "traced stop: {listed}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_are_refused_at_the_exit_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-writes", "exits", EXIT_FIXTURE).await;

    // The process stop: no write can cancel the exit, so every one is refused and the
    // exit status stays 3. Reads still work.
    launch_exits(&state, "exit", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let rip = regs["regs"]["rip"].as_u64().expect("rip");
    for (name, args) in [
        ("force_return", json!({ "value": 0 })),
        ("set_regs", json!({ "regs": { "rax": 7 } })),
        (
            "write_memory",
            json!({ "addr": "last_words", "data": "00000000" }),
        ),
    ] {
        let err = refused(&state, name, args).await;
        assert!(
            err.contains("exiting stop") && err.contains("cannot be cancelled"),
            "{name}: {err}"
        );
    }
    let after = tool(&state, "get_regs", json!({})).await;
    assert_eq!(after["regs"]["rip"].as_u64(), Some(rip), "{after}");
    let global = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(global["data_hex"], "0d600000", "{global}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");

    // One thread's stop (`threads`): its registers are refused, but memory is shared
    // with the worker that lives on, so write_memory still works.
    let pid = launch_exits(&state, "leader_pthread_exit", "threads").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "thread_exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    for (name, args) in [
        ("force_return", json!({ "value": 0 })),
        ("set_regs", json!({ "regs": { "rax": 7 } })),
    ] {
        let err = refused(&state, name, args).await;
        assert!(
            err.contains(&format!("thread {pid} is at its exit stop")),
            "{name}: {err}"
        );
    }
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "01000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_eq!(stops[1].2, 9, "{stops:?}");
}

/// The leader's `pthread_exit` leaves it a zombie without memory while the worker runs
/// on (#570): every memory access, symbol lookup and int3 write goes through a thread
/// that still has it, up to the worker's `exit(9)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_stop_after_the_leader_pthread_exit_is_usable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-leader-gone", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{stop}");
    assert!(text(&reason["location"]).starts_with("bump"), "{stop}");
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "the leader is a zombie: {leader}");

    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    assert!(found["addr"].is_u64(), "{found}");
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "41000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let read = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(read["data_hex"], "41000000", "{read}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "bump", "{bt}");
    assert_eq!(bt["frames"][1]["symbol"], "bump_then_exit", "{bt}");
    let info = tool(&state, "addr_info", json!({ "addr": "last_words" })).await;
    assert!(info.to_string().contains("last_words"), "{info}");

    // Popping `bump` reads the frame through the worker; it never increments.
    let popped = tool(&state, "force_return", json!({ "value": 0 })).await;
    assert_eq!(popped["ok"], true, "{popped}");

    let parked = tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let removed = tool(&state, "remove_breakpoint", json!({ "id": parked["id"] })).await;
    assert_eq!(removed["ok"], true, "{removed}");

    // `bump` stays armed: its int3 goes back in through the worker on the way out.
    let exiting = cont(&state).await;
    let reason = &exiting["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{exiting}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{exiting}");
    assert!(reason["location"].is_string(), "{exiting}");
    let read = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(read["data_hex"], "41000000", "bump was popped: {read}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
}

/// The human `/api/memory` view reads through the same live thread as the agent tools
/// once the leader is a zombie (#592): bytes come back without a hole, and the
/// registers are the stopped worker's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_reads_through_the_worker_after_the_leader_pthread_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-leader-gone-view", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    let worker = reason["tid"].as_i64().expect("stop tid");
    assert_ne!(worker, pid, "{stop}");
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "the leader is a zombie: {leader}");

    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    let addr = found["addr"].as_u64().expect("last_words addr");
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "5a5aa5a5" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["tid"].as_i64(), Some(worker), "{regs}");

    let view = state.lock().await.session.memory_view();
    let target = ("target", format!("pid:{pid}"));
    let (status, read) = view_get(
        &view,
        "/api/memory/read",
        &[
            target.clone(),
            ("addr", format!("0x{addr:x}")),
            ("len", "4".into()),
        ],
    );
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["holes"], json!([]), "{read}");
    assert_eq!(read["bytes_hex"], "5a5aa5a5", "{read}");

    let (status, view_regs) = view_get(&view, "/api/memory/regs", &[target]);
    assert_eq!(status, 200, "{view_regs}");
    assert_eq!(view_regs["tid"].as_i64(), Some(worker), "{view_regs}");
    assert_eq!(view_regs["regs"]["rip"], regs["regs"]["rip"], "{view_regs}");
    assert_eq!(view_regs["regs"]["rsp"], regs["regs"]["rsp"], "{view_regs}");

    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let exiting = cont(&state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn threads_mode_gives_no_stop_to_threads_killed_by_exit_group() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-killed", "exits", EXIT_FIXTURE).await;
    // The leader's exit_group kills two workers (blocked in a syscall, or parked): the
    // last of them to go is not a thread ending by itself and makes no stop (#556).
    for how in ["mid_syscall", "threads"] {
        let pid = launch_exits(&state, how, "threads").await;
        let stops = kinds_to_exit(&state, 5).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{how}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(3)),
            "{how}: {stops:?}"
        );
        assert_eq!(stops[1].2, 3, "{how}: {stops:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_sees_the_ia32_exit_group() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-ia32", "exits", EXIT_FIXTURE).await;
    // exit_group through `int 0x80` is syscall 252, not 231. The image has no -m32
    // multilib, so a 64-bit leader takes the compat ABI itself; the parked worker keeps
    // it from being the last thread, which would end the process on its own (#556).
    for mode in ["process", "threads"] {
        let pid = launch_exits(&state, "int80_exit_group", mode).await;
        let stops = kinds_to_exit(&state, 4).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{mode}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(5)),
            "the leader ends the process: {mode}: {stops:?}"
        );
        assert_eq!(stops[1].2, 5, "{mode}: {stops:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_stops_a_spinning_and_a_deadlocked_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout", "hang", HANG_FIXTURE).await;

    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["spin"] }),
    )
    .await;
    let refused = call_tool("continue", json!({ "timeout_ms": 5 }), &state).await;
    assert!(refused.is_err(), "timeout_ms below 10 is refused");
    let stop = cont_timeout(&state, 500).await;
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("spin+"),
        "{stop}"
    );
    assert_all_threads_summarized(&state, &stop).await;
    // Spinning in user code: not idle, and no blocked call to name (#707).
    assert!(stop["stop_reason"].get("idle").is_none(), "{stop}");
    assert!(
        stop["stop_reason"]["thread_summary"][0]
            .get("syscall")
            .is_none(),
        "{stop}"
    );
    // The timeout's SIGSTOP was consumed: the next run is not cut short by it.
    let again = cont_timeout(&state, 300).await;
    assert!(
        text(&again["stop_reason"]["location"]).starts_with("spin+"),
        "{again}"
    );
    tool(&state, "reset", json!({})).await;

    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["deadlock"] }),
    )
    .await;
    let stop = cont_timeout(&state, 500).await;
    assert_eq!(stop["stop_reason"]["threads"].as_u64(), Some(3), "{stop}");
    assert_all_threads_summarized(&state, &stop).await;
    let again = cont_timeout(&state, 200).await;
    assert_all_threads_summarized(&state, &again).await;
    tool(&state, "reset", json!({})).await;
}

// B-27 D2: the parent blocks in `waitpid` on a child that stopped itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_returns_while_the_parent_waits_on_a_stopped_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-fork", "hang", HANG_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["waitpid"] }),
    )
    .await;
    let stop = cont_timeout(&state, 500).await;
    assert_all_threads_summarized(&state, &stop).await;
    let printed = text(&stop["stop_reason"]["output"]["stdout"]["text"]).to_string();
    let child: i32 = printed
        .trim()
        .strip_prefix("child=")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("child pid printed: {stop}"));
    tool(&state, "reset", json!({})).await;
    unsafe { libc::kill(child, libc::SIGKILL) };
}

/// `continue` without `timeout_ms` on a target idle in blocking calls (#654): nothing
/// stops it by itself, so the default bound hands it back as `kind: "timeout"`, all-stop,
/// as an explicit `timeout_ms` does, and it stays under control. The default is
/// shortened here; an explicit `timeout_ms` still wins over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_without_timeout_ms_returns_from_an_idle_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-continue-default-timeout", "hang", HANG_FIXTURE).await;
    let default_ms = 400;
    state.lock().await.continue_default_timeout = std::time::Duration::from_millis(default_ms);
    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["idle"] }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "woke" })).await;

    for args in [json!({}), json!({ "timeout_ms": null })] {
        let (stop, elapsed) = timed(&state, "continue", args).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "timeout", "{stop}");
        assert_ne!(reason["stopped"], false, "{stop}");
        assert!(reason["breakpoint_id"].is_null(), "{stop}");
        assert_eq!(reason["timeout_ms"].as_u64(), Some(default_ms), "{stop}");
        assert!(
            elapsed >= default_ms && elapsed < default_ms + 3000,
            "{elapsed} ms: {stop}"
        );
        assert_eq!(reason["threads"].as_u64(), Some(2), "{stop}");
        assert_all_threads_summarized(&state, &stop).await;
        // Both threads blocked in a call (#707): `read` and `pause`.
        assert_eq!(reason["idle"], true, "{stop}");
        let mut calls: Vec<&str> = reason["thread_summary"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| text(&t["syscall"]))
            .collect();
        calls.sort_unstable();
        assert_eq!(calls, ["pause", "read"], "{stop}");
    }
    // An explicit timeout_ms wins over the default.
    let explicit = cont_timeout(&state, 900).await;
    assert_all_threads_summarized(&state, &explicit).await;

    // Still under control: driven by a signal, it runs on to the breakpoint.
    tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    let sig = cont(&state).await;
    assert_eq!(sig["stop_reason"]["kind"], "signal", "{sig}");
    assert_eq!(sig["stop_reason"]["signal"], "SIGUSR1", "{sig}");
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert!(
        text(&hit["stop_reason"]["location"]).starts_with("woke"),
        "{hit}"
    );
    // Back in its blocking calls, it times out again.
    let idle = cont(&state).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    tool(&state, "reset", json!({})).await;
}

// All-stop after the timeout SIGSTOP is bounded too: a worker in `D` (vfork parent) is
// reported in `unstopped_tids`, and the next `continue` collects its stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_is_bounded_by_a_thread_in_uninterruptible_sleep() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-d", "hang", HANG_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["vfork_worker", "6"] }),
    )
    .await;
    let leader = launched["pid"].as_i64().unwrap();
    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 500 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{stop}");
    assert!(elapsed < 4000, "{elapsed} ms: {stop}");
    let unstopped = reason["unstopped_tids"].as_array().expect("unstopped_tids");
    assert_eq!(unstopped.len(), 1, "{stop}");
    assert_ne!(unstopped[0].as_i64(), Some(leader), "{stop}");
    let worker = reason["thread_summary"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["tid"] == unstopped[0])
        .unwrap_or_else(|| panic!("worker summarized: {stop}"));
    assert_eq!(worker["state"], "D", "{stop}");

    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 15000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert!(
        stop["stop_reason"].get("unstopped_tids").is_none(),
        "{stop}"
    );
    assert!(
        elapsed < 10000,
        "collected once the vfork child exits: {elapsed} ms"
    );
    assert_all_threads_summarized(&state, &stop).await;
    tool(&state, "reset", json!({})).await;
}

// #468: only a `continue` executing right now makes MCP calls fail with
// `target_running`. A timeout whose SIGSTOP went unanswered (`stopped: false`) returns
// with the interrupt gate still armed; calls after it must work, `stop` and `continue`
// among them, and the next `continue` collects the stop once the vfork child exits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_calls_work_after_an_unanswered_timeout() {
    use crate::mcp::test_client::{serve, Client};
    use std::time::Duration;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-468-unanswered-timeout", "hang", HANG_FIXTURE).await;
    let (gate, events, debugger_lease) = {
        let app = state.lock().await;
        (
            app.session.interrupt_gate(),
            app.events.clone(),
            Arc::clone(&app.debugger_lease),
        )
    };
    let addr = serve(&crate::mcp::McpCtx {
        state: Arc::clone(&state),
        gate,
        events,
        debugger_lease,
    })
    .await;
    let mut client = Client::connect(addr).await;
    let within = Duration::from_secs(20);
    let args = json!({ "binary": "hang", "args": ["vfork", "9"] });
    client.tool("launch", args, within).await;
    let stop = client
        .tool("continue", json!({ "timeout_ms": 100 }), within)
        .await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert_eq!(stop["stop_reason"]["stopped"], false, "{stop}");

    let stopped = client.tool("stop", json!({}), within).await;
    assert_eq!(stopped["stop_reason"]["stopped"], false, "{stopped}");
    client.tool("list_targets", json!({}), within).await;
    let stop = client
        .tool("continue", json!({ "timeout_ms": 15000 }), within)
        .await;
    assert_ne!(stop["stop_reason"]["stopped"], false, "collected: {stop}");
    let regs = client.tool("get_regs", json!({}), within).await;
    assert!(regs["regs"]["rip"].is_u64(), "{regs}");
    client.tool("reset", json!({}), within).await;
}

// A target that never took the timeout SIGSTOP (`stopped: false`): `stop` gives up after
// the grace period, and `detach` leaves it running untraced once it leaves `D`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_after_an_unanswered_timeout_leaves_the_target_running_untraced() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-detach", "hang", HANG_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["vfork", "9"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let (stop, _) = timed(&state, "continue", json!({ "timeout_ms": 100 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert_eq!(stop["stop_reason"]["stopped"], false, "{stop}");

    let (stopped, elapsed) = timed(&state, "stop", json!({})).await;
    assert!(elapsed < 4000, "stop is bounded: {elapsed} ms");
    assert_eq!(stopped["stop_reason"]["stopped"], false, "{stopped}");

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["detach_pending_tids"], json!([pid]), "{detached}");
    let started = std::time::Instant::now();
    loop {
        let tracer = proc_status(pid, "TracerPid:");
        let run_state = proc_status(pid, "State:").unwrap_or_default();
        if tracer.as_deref() == Some("0") && run_state.starts_with('S') {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "target still traced or stopped: TracerPid {tracer:?}, State {run_state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
        libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
    }
}

/// Eight threads each create a detached thread every 50 µs, and each of those creates
/// and joins one more (#637).
const CHURN_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <unistd.h>
static void *short_lived(void *a) { return a; }
static void *nested(void *a) {
    pthread_t t;
    if (pthread_create(&t, 0, short_lived, 0) == 0) pthread_join(t, 0);
    return a;
}
static void *churner(void *a) {
    (void)a;
    for (;;) {
        pthread_t t;
        if (pthread_create(&t, 0, nested, 0) == 0) pthread_detach(t);
        usleep(50);
    }
}
int main(void) {
    pthread_t t;
    for (int i = 0; i < 8; i++) pthread_create(&t, 0, churner, 0);
    printf("ready\n");
    fflush(stdout);
    for (;;) pause();
}
"#;

/// #637: under a thread-creation storm `continue {timeout_ms: 20}` never returned: some
/// thread always had a report, so the wait never reached its deadline, and the
/// creating threads starved the rest, which piled up by the thousand in their
/// start-up stops. It now returns within its timeout plus the stop graces, and the
/// thread count stays bounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_with_a_timeout_returns_under_thread_churn() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("churn-637", "churn", CHURN_FIXTURE).await;
    let target = PipedTarget::spawn(&root, "churn");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let mut worst = (std::time::Duration::ZERO, 0);
    for cycle in 0..5 {
        let started = std::time::Instant::now();
        let stop = within(
            &state,
            std::time::Duration::from_secs(30),
            call_tool("continue", json!({ "timeout_ms": 20 }), &state),
        )
        .await
        .unwrap_or_else(|| panic!("cycle {cycle}: continue wedged"))
        .expect("continue");
        let elapsed = started.elapsed();
        let threads = thread_rows(pid).len();
        worst = (worst.0.max(elapsed), worst.1.max(threads));
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "cycle {cycle}");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "cycle {cycle}: {elapsed:?}, {threads} threads"
        );
        assert!(threads < 500, "cycle {cycle}: {threads} threads");
    }
    eprintln!("churn: worst {:?}, at most {} threads", worst.0, worst.1);
    bounded(&state, "detach", json!({}), pid).await;
}

/// Two threads read a pipe through the same `syscall` instruction (`raw_read+5`), each
/// counting a wake-up in `woken` before it reads again (#707).
const RESTART_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>
volatile unsigned long woken, wfd;
int p[2];
__asm__(".text\n.globl raw_read\n.type raw_read,@function\nraw_read:\n mov $0, %eax\n"
        ".globl raw_read_sc\nraw_read_sc:\n syscall\n ret\n");
long raw_read(int fd, void *buf, unsigned long n);
__attribute__((noinline)) void woke(void) { __atomic_fetch_add(&woken, 1, __ATOMIC_SEQ_CST); }
static void *reader(void *a) {
    char c;
    (void)a;
    for (;;) {
        raw_read(p[0], &c, 1);
        woke();
    }
    return NULL;
}
int main(void) {
    pthread_t t;
    if (pipe(p) != 0) return 1;
    wfd = (unsigned long)p[1];
    pthread_create(&t, NULL, reader, NULL);
    reader(NULL);
    return 0;
}
"#;

/// #707: a stop (a timeout's SIGSTOP, the all-stop of another thread's hit) interrupts a
/// thread blocked in `read`; on the next resume the kernel restarts the call by moving
/// RIP back onto its `syscall` instruction. With a breakpoint there, that restart ran
/// the int3 and was reported as a hit the program never made: timeout, breakpoint,
/// timeout, breakpoint... on an idle target, and with two threads blocked there each
/// one's spurious hit interrupted the other's call. The restart is now stepped into the
/// call before the resume: an idle target only times out (`idle: true`, each thread's
/// `syscall` named), and a genuine loop back to the instruction is one hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_syscall_under_a_breakpoint_is_no_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-restart-707", "restart", RESTART_FIXTURE).await;
    let default_ms = 300;
    state.lock().await.continue_default_timeout = std::time::Duration::from_millis(default_ms);
    let launched = tool(&state, "launch", json!({ "binary": "restart" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    // The `syscall` after `mov $0, %eax` (5 bytes).
    let site = symbol_addr(&state, "raw_read").await + 5;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    let id = bp["id"].as_u64().unwrap();
    let hits = || async { state.lock().await.session.hit_count(id).unwrap() };

    // Each thread's first call is a hit; after those, only timeouts.
    let mut kinds = Vec::new();
    for _ in 0..8 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        let kind = text(&reason["kind"]).to_string();
        if kind == "breakpoint" {
            assert_eq!(reason["breakpoint_id"].as_u64(), Some(id), "{stop}");
            assert_eq!(reason["pc"].as_u64(), Some(site), "{stop}");
        } else {
            assert_eq!(kind, "timeout", "{stop}");
            assert_eq!(reason["idle"], true, "{stop}");
            let rows = reason["thread_summary"].as_array().unwrap();
            assert_eq!(rows.len(), 2, "{stop}");
            assert!(rows.iter().all(|t| t["syscall"] == "read"), "{stop}");
        }
        kinds.push(kind);
    }
    let first_hits = kinds.iter().filter(|k| *k == "breakpoint").count();
    assert_eq!(first_hits, 2, "one hit per thread's first call: {kinds:?}");
    assert!(
        kinds[kinds.len() - 4..].iter().all(|k| k == "timeout"),
        "{kinds:?}"
    );
    assert_eq!(hits().await, 2, "{kinds:?}");
    assert_eq!(read_u64_at(&state, "woken").await, 0);

    // One byte wakes one reader: it loops back to the instruction, one genuine hit.
    let wfd = read_u64_at(&state, "wfd").await;
    let path = format!("/proc/{pid}/fd/{wfd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut kinds = Vec::new();
    for _ in 0..6 {
        let stop = cont(&state).await;
        let kind = text(&stop["stop_reason"]["kind"]).to_string();
        assert!(kind == "breakpoint" || kind == "timeout", "{stop}");
        kinds.push(kind);
    }
    assert_eq!(kinds[0], "breakpoint", "{kinds:?}");
    assert!(kinds[1..].iter().all(|k| k == "timeout"), "{kinds:?}");
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    assert_eq!(hits().await, 3, "{kinds:?}");
    tool(&state, "reset", json!({})).await;
}

/// One thread reads a pipe through `raw_read+5`'s `syscall`, counting each return in
/// `woken`. SIGUSR1's handler is installed with `SA_RESTART` (the read restarts when it
/// returns), SIGUSR2's without (the read returns EINTR and the loop reads again) (#722).
const SA_RESTART_FIXTURE: &str = r#"#include <signal.h>
#include <string.h>
#include <unistd.h>
volatile unsigned long woken, wfd, handled, interrupted;
int p[2];
__asm__(".text\n.globl raw_read\n.type raw_read,@function\nraw_read:\n mov $0, %eax\n"
        " syscall\n ret\n");
long raw_read(int fd, void *buf, unsigned long n);
__attribute__((noinline)) void woke(void) { __atomic_fetch_add(&woken, 1, __ATOMIC_SEQ_CST); }
static void on_usr1(int s) { (void)s; handled++; }
static void on_usr2(int s) { (void)s; interrupted++; }
int main(void) {
    struct sigaction sa;
    char c;
    memset(&sa, 0, sizeof sa);
    sigemptyset(&sa.sa_mask);
    sa.sa_handler = on_usr1;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    sa.sa_handler = on_usr2;
    sa.sa_flags = 0;
    sigaction(SIGUSR2, &sa, NULL);
    if (pipe(p) != 0) return 1;
    wfd = (unsigned long)p[1];
    for (;;) {
        raw_read(p[0], &c, 1);
        woke();
    }
    return 0;
}
"#;

/// #722: a signal delivered into an `SA_RESTART` handler while the thread blocks in a
/// `read` whose `syscall` instruction carries a breakpoint. When the handler returns the
/// kernel restarts the call onto the instruction, and its int3 reported a hit the program
/// never made. The restart's trap is now recognized and the call entered: the handler
/// runs once, no breakpoint stop comes and `hit_count` stays. So too for a signal passed
/// through (`stop: false`) while the target runs. Without `SA_RESTART` the read returns
/// EINTR and the loop calls it again: that one is a genuine hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sa_restart_handler_return_onto_a_breakpointed_syscall_is_no_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-sa-restart-722", "sarestart", SA_RESTART_FIXTURE).await;
    let default_ms = 300;
    state.lock().await.continue_default_timeout = std::time::Duration::from_millis(default_ms);
    let launched = tool(&state, "launch", json!({ "binary": "sarestart" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let site = symbol_addr(&state, "raw_read").await + 5;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    let id = bp["id"].as_u64().unwrap();
    let hits = || async { state.lock().await.session.hit_count(id).unwrap() };
    let kind = |stop: &Value| text(&stop["stop_reason"]["kind"]).to_string();

    // The first call is a hit; blocked in it, the target times out.
    let first = cont(&state).await;
    assert_eq!(kind(&first), "breakpoint", "{first}");
    let idle = cont(&state).await;
    assert_eq!(kind(&idle), "timeout", "{idle}");
    assert_eq!(idle["stop_reason"]["idle"], true, "{idle}");

    // SIGUSR1 (SA_RESTART) is reported, then delivered: the handler runs and returns
    // onto the instruction, the read restarts, and the target times out again.
    tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    let sig = cont(&state).await;
    assert_eq!(kind(&sig), "signal", "{sig}");
    assert_eq!(sig["stop_reason"]["signal"], "SIGUSR1", "{sig}");
    let after = cont(&state).await;
    assert_eq!(kind(&after), "timeout", "spurious hit: {after}");
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(hits().await, 1, "{after}");

    // Passed through while the target runs (#722 item 3): the same.
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let sender = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    });
    let passed = cont(&state).await;
    sender.join().unwrap();
    assert_eq!(kind(&passed), "timeout", "spurious hit: {passed}");
    assert_eq!(read_u64_at(&state, "handled").await, 2);
    assert_eq!(hits().await, 1, "{passed}");
    assert_eq!(read_u64_at(&state, "woken").await, 0);

    // SIGUSR2 has no SA_RESTART: the read returns EINTR and the loop calls it again, from
    // the same frame. That call is a hit.
    tool(&state, "send_signal", json!({ "signal": "SIGUSR2" })).await;
    let sig = cont(&state).await;
    assert_eq!(sig["stop_reason"]["signal"], "SIGUSR2", "{sig}");
    let again = cont(&state).await;
    assert_eq!(kind(&again), "breakpoint", "{again}");
    assert_eq!(again["stop_reason"]["pc"].as_u64(), Some(site), "{again}");
    assert_eq!(read_u64_at(&state, "interrupted").await, 1);
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    assert_eq!(hits().await, 2, "{again}");
    let idle = cont(&state).await;
    assert_eq!(kind(&idle), "timeout", "{idle}");

    // A byte wakes the read: the loop's next call is one genuine hit.
    let wfd = read_u64_at(&state, "wfd").await;
    let path = format!("/proc/{pid}/fd/{wfd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    let hit = cont(&state).await;
    assert_eq!(kind(&hit), "breakpoint", "{hit}");
    assert_eq!(read_u64_at(&state, "woken").await, 2);
    assert_eq!(hits().await, 3, "{hit}");
    tool(&state, "reset", json!({})).await;
}

/// Threads blocked in `read` (no timeout), `sleep` (`clock_nanosleep`) and
/// `pthread_cond_timedwait` (a futex wait with a timeout) (#722).
const TIMED_WAIT_FIXTURE: &str = r#"#include <pthread.h>
#include <time.h>
#include <unistd.h>
static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static void *sleeper(void *a) {
    (void)a;
    for (;;) sleep(100);
    return NULL;
}
static void *timed_waiter(void *a) {
    struct timespec until;
    (void)a;
    pthread_mutex_lock(&m);
    for (;;) {
        clock_gettime(CLOCK_REALTIME, &until);
        until.tv_sec += 100;
        pthread_cond_timedwait(&cv, &m, &until);
    }
    return NULL;
}
int main(void) {
    int p[2];
    char c;
    pthread_t t[2];
    pthread_create(&t[0], NULL, sleeper, NULL);
    pthread_create(&t[1], NULL, timed_waiter, NULL);
    if (pipe(p) == 0)
        for (;;) read(p[0], &c, 1);
    return 0;
}
"#;

/// #722: `idle: true` said another `continue` changes nothing, but a thread in a call
/// with a timeout (`nanosleep`, a timed futex wait) wakes by itself. Such a timeout is
/// not `idle`: it carries `wakes_by_itself: true`, and so do those threads' rows, also
/// once the sleep goes on as `restart_syscall`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_with_a_timed_wait_is_not_idle() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-timed-wait-722", "timed", TIMED_WAIT_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "timed" })).await;
    for round in 0..2 {
        let stop = cont_timeout(&state, 400).await;
        let reason = &stop["stop_reason"];
        assert!(reason.get("idle").is_none(), "round {round}: {stop}");
        assert_eq!(reason["wakes_by_itself"], true, "round {round}: {stop}");
        let rows = reason["thread_summary"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{stop}");
        let mut calls: Vec<(String, bool)> = rows
            .iter()
            .map(|t| {
                (
                    text(&t["syscall"]).to_string(),
                    t["wakes_by_itself"] == true,
                )
            })
            .collect();
        calls.sort();
        assert_eq!(
            calls,
            [
                ("clock_nanosleep".to_string(), true),
                ("futex".to_string(), true),
                ("read".to_string(), false),
            ],
            "round {round}: {stop}"
        );
    }
    tool(&state, "reset", json!({})).await;
}

/// One thread reads a pipe through `raw_read+5`'s `syscall`, counting each return in
/// `woken`, with handlers picked by `argv[1]` (#722):
/// - `jmp`: SIGUSR1 (`SA_RESTART`) counts in `handled` and `siglongjmp`s back to the
///   loop, which counts that in `jumped` and reads again from the same frame.
/// - `alt`: SIGUSR1 (`SA_RESTART`) on the thread's stack, SIGUSR2 (no `SA_RESTART`,
///   counted in `interrupted`) on an alternate signal stack.
/// - `altrestart`: SIGUSR1 (`SA_RESTART`) on an alternate signal stack.
/// - `nested`: SIGUSR1's handler (`SA_RESTART`) reads the second pipe through the same
///   instruction before it counts in `handled`.
/// - `pollinf`: no read loop; `poll` with no timeout on the pipe.
/// - `block`: SIGUSR1's handler (`SA_RESTART`) blocks in a C library `read` of the
///   second pipe before it counts in `handled`.
/// - `jmpup`: the loop reads through `deep_read`, whose frame lies below the loop's;
///   SIGUSR1 (`SA_RESTART`) `siglongjmp`s back to the loop's frame, which counts that in
///   `jumped` and blocks in a C library `read` of the second pipe before it reads again.
/// - `nestabove`: the loop reads through `deep_read`; SIGUSR1's handler (`SA_RESTART`)
///   is `block`'s, and SIGUSR2's (`SA_RESTART | SA_ONSTACK`) calls `getpid` and counts
///   in `interrupted` on an alternate signal stack in `main`'s frame, above the call's.
const RESTART_722_FIXTURE: &str = r#"#include <poll.h>
#include <setjmp.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
volatile unsigned long woken, wfd, qfd, handled, interrupted, jumped;
int p[2], q[2];
static sigjmp_buf jb;
__asm__(".text\n.globl raw_read\n.type raw_read,@function\nraw_read:\n mov $0, %eax\n"
        " syscall\n ret\n");
long raw_read(int fd, void *buf, unsigned long n);
static void h_count(int s) { (void)s; handled++; }
static void h_intr(int s) { (void)s; interrupted++; }
static void h_jmp(int s) { (void)s; handled++; siglongjmp(jb, 1); }
static void h_nested(int s) { char c; (void)s; raw_read(q[0], &c, 1); handled++; }
static void h_block(int s) { char c; (void)s; if (read(q[0], &c, 1) == 1) handled++; }
static void h_getpid(int s) { (void)s; getpid(); interrupted++; }
__attribute__((noinline)) static void deep_read(char *c) {
    volatile char pad[4096];
    pad[0] = 0;
    raw_read(p[0], c, 1);
    pad[1] = pad[0];
}
static void on(int sig, void (*h)(int), int flags) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sigemptyset(&sa.sa_mask);
    sa.sa_handler = h;
    sa.sa_flags = flags;
    sigaction(sig, &sa, NULL);
}
static void altstack(void) {
    stack_t ss;
    ss.ss_sp = malloc(1 << 16);
    ss.ss_size = 1 << 16;
    ss.ss_flags = 0;
    sigaltstack(&ss, NULL);
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    char c;
    if (pipe(p) != 0 || pipe(q) != 0) return 1;
    wfd = (unsigned long)p[1];
    qfd = (unsigned long)q[1];
    if (!strcmp(mode, "pollinf")) {
        struct pollfd f = { p[0], POLLIN, 0 };
        for (;;) poll(&f, 1, -1);
    }
    if (!strcmp(mode, "jmp")) on(SIGUSR1, h_jmp, SA_RESTART);
    if (!strcmp(mode, "alt")) {
        altstack();
        on(SIGUSR1, h_count, SA_RESTART);
        on(SIGUSR2, h_intr, SA_ONSTACK);
    }
    if (!strcmp(mode, "altrestart")) {
        altstack();
        on(SIGUSR1, h_count, SA_RESTART | SA_ONSTACK);
    }
    if (!strcmp(mode, "nested")) on(SIGUSR1, h_nested, SA_RESTART);
    if (!strcmp(mode, "block")) on(SIGUSR1, h_block, SA_RESTART);
    if (!strcmp(mode, "nestabove")) {
        volatile char above[1 << 16];
        stack_t ss;
        above[0] = 0;
        ss.ss_sp = (void *)above;
        ss.ss_size = sizeof above;
        ss.ss_flags = 0;
        sigaltstack(&ss, NULL);
        on(SIGUSR1, h_block, SA_RESTART);
        on(SIGUSR2, h_getpid, SA_RESTART | SA_ONSTACK);
        for (;;) {
            deep_read(&c);
            woken++;
        }
    }
    if (!strcmp(mode, "jmpup")) {
        on(SIGUSR1, h_jmp, SA_RESTART);
        if (sigsetjmp(jb, 1)) {
            jumped++;
            if (read(q[0], &c, 1) != 1) return 3;
        }
        for (;;) {
            deep_read(&c);
            woken++;
        }
    }
    if (sigsetjmp(jb, 1)) jumped++;
    for (;;) {
        raw_read(p[0], &c, 1);
        woken++;
    }
    return 0;
}
"#;

/// `RESTART_722_FIXTURE` launched in `mode`, with a breakpoint on `raw_read`'s
/// `syscall`, run to its first (genuine) hit and its first idle timeout: the state, the
/// pid, the site and the breakpoint id.
async fn restart_722(mode: &str) -> (Arc<Mutex<AppState>>, i32, u64, u64) {
    let (state, _root) = pthread_state(
        &format!("debug-restart-722-{mode}"),
        "restart722",
        RESTART_722_FIXTURE,
    )
    .await;
    state.lock().await.continue_default_timeout = std::time::Duration::from_millis(300);
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "restart722", "args": [mode] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let site = symbol_addr(&state, "raw_read").await + 5;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    let id = bp["id"].as_u64().unwrap();
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["kind"], "breakpoint", "{first}");
    let idle = cont(&state).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    (state, pid, site, id)
}

/// `signal` sent to the target (stopped), reported by the next `continue`; the
/// `continue` after it, which delivers it.
async fn deliver_722(state: &Arc<Mutex<AppState>>, signal: &str) -> Value {
    tool(state, "send_signal", json!({ "signal": signal })).await;
    let sig = cont(state).await;
    assert_eq!(sig["stop_reason"]["kind"], "signal", "{sig}");
    assert_eq!(sig["stop_reason"]["signal"], signal, "{sig}");
    cont(state).await
}

/// #722: an `SA_RESTART` handler that leaves by `siglongjmp` never returns onto the
/// instruction, so the loop's next read, from the same frame, is a new call: a hit,
/// not a restart to absorb (it was, while the restart was told from a signal frame left
/// on the stack).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn siglongjmp_out_of_an_sa_restart_handler_then_the_next_call_is_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, site, id) = restart_722("jmp").await;
    let after = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(after["stop_reason"]["kind"], "breakpoint", "{after}");
    assert_eq!(after["stop_reason"]["pc"].as_u64(), Some(site), "{after}");
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(read_u64_at(&state, "jumped").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    let idle = cont(&state).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    tool(&state, "reset", json!({})).await;
}

/// #722: after a restart through an `SA_RESTART` handler, a handler without it, on an
/// alternate signal stack, makes the read return EINTR and the loop read again: that
/// call is a hit (the first handler's frame, still below the stack pointer, was taken
/// for a restart of it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eintr_after_an_earlier_restart_is_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _pid, site, id) = restart_722("alt").await;
    let restarted = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(restarted["stop_reason"]["kind"], "timeout", "{restarted}");
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 1);
    let again = deliver_722(&state, "SIGUSR2").await;
    assert_eq!(again["stop_reason"]["kind"], "breakpoint", "{again}");
    assert_eq!(again["stop_reason"]["pc"].as_u64(), Some(site), "{again}");
    let counts = (
        read_u64_at(&state, "handled").await,
        read_u64_at(&state, "interrupted").await,
        read_u64_at(&state, "woken").await,
    );
    assert_eq!(counts, (1, 1, 1));
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    tool(&state, "reset", json!({})).await;
}

/// #722: an `SA_RESTART` handler on an alternate signal stack returns onto the
/// instruction too: no hit, the read restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sa_restart_handler_on_an_alternate_stack_is_no_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, site, id) = restart_722("altrestart").await;
    let after = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(after["stop_reason"]["kind"], "timeout", "{after}");
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 1);
    write_byte_722(pid, read_u64_at(&state, "wfd").await);
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["pc"].as_u64(), Some(site), "{hit}");
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    tool(&state, "reset", json!({})).await;
}

/// #722: the `SA_RESTART` handler reads through the same instruction (its own hit,
/// genuine), blocks there, and once that read returns it returns onto the instruction:
/// the outer read restarts with no hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_calling_the_same_instruction_keeps_the_outer_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, site, id) = restart_722("nested").await;
    let inner = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(inner["stop_reason"]["kind"], "breakpoint", "{inner}");
    assert_eq!(inner["stop_reason"]["pc"].as_u64(), Some(site), "{inner}");
    let blocked = cont(&state).await;
    assert_eq!(blocked["stop_reason"]["kind"], "timeout", "{blocked}");
    write_byte_722(pid, read_u64_at(&state, "qfd").await);
    let outer = cont(&state).await;
    assert_eq!(outer["stop_reason"]["kind"], "timeout", "{outer}");
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(read_u64_at(&state, "woken").await, 0);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    write_byte_722(pid, read_u64_at(&state, "wfd").await);
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    tool(&state, "reset", json!({})).await;
}

/// #722: an `SA_RESTART` handler blocked in a call across 40 `continue` timeouts. Each
/// timeout's SIGSTOP interrupts that call (its exit stop) and the call restarts (its
/// entry stop): those stops of Petard's spent the watch's 64 syscall stops, so the
/// handler's return was no longer watched and its restart was reported as a hit. They
/// no longer count: once the handler returns, the restart is no hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_blocked_across_many_timeouts_keeps_its_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, site, id) = restart_722("block").await;
    let blocked = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(blocked["stop_reason"]["kind"], "timeout", "{blocked}");
    for round in 0..40 {
        let stop = cont_timeout(&state, 50).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "round {round}: {stop}"
        );
    }
    let watch = state.lock().await.session.restart_watch_of(pid);
    let watch = watch.expect("the handler's return is still watched");
    assert_eq!(watch.site, site);
    assert_eq!(read_u64_at(&state, "handled").await, 0);
    write_byte_722(pid, read_u64_at(&state, "qfd").await);
    let after = cont(&state).await;
    assert_eq!(
        after["stop_reason"]["kind"], "timeout",
        "spurious hit: {after}"
    );
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 1);
    write_byte_722(pid, read_u64_at(&state, "wfd").await);
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["pc"].as_u64(), Some(site), "{hit}");
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    tool(&state, "reset", json!({})).await;
}

/// #722: an `SA_RESTART` handler `siglongjmp`s from a call in `deep_read` to the loop's
/// shallower frame, which blocks in another `read`. The handler never returns, but the
/// watch went on (`PTRACE_SYSCALL`, a stop per call) until it hit the instruction again
/// or spent its 64 syscall stops. It now ends at the first stop above the call's stack
/// pointer, and the loop's next call of the instruction is a genuine hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn siglongjmp_to_a_shallower_frame_ends_the_watch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, site, id) = restart_722("jmpup").await;
    let jumped = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(jumped["stop_reason"]["kind"], "timeout", "{jumped}");
    assert_eq!(
        jumped["stop_reason"]["thread_summary"][0]["syscall"],
        "read"
    );
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(read_u64_at(&state, "jumped").await, 1);
    let watch = state.lock().await.session.restart_watch_of(pid);
    assert_eq!(watch, None, "still watched after the jump");
    write_byte_722(pid, read_u64_at(&state, "qfd").await);
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["pc"].as_u64(), Some(site), "{hit}");
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    let idle = cont(&state).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    assert_eq!(read_u64_at(&state, "woken").await, 0);
    tool(&state, "reset", json!({})).await;
}

/// #722: a handler nested in the watched one runs on an alternate signal stack above
/// the call's frame (`SA_ONSTACK`, a buffer in `main`'s frame). Its stops above the
/// call's stack pointer were taken for a jump out of the call's frame: the watch ended
/// and the outer handler's restart was reported as a hit. Nested handlers are now
/// counted until their `rt_sigreturn`: the restart is no hit, and the next genuine call
/// is one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nested_handler_on_a_stack_above_the_call_keeps_the_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, site, id) = restart_722("nestabove").await;
    let blocked = deliver_722(&state, "SIGUSR1").await;
    assert_eq!(blocked["stop_reason"]["kind"], "timeout", "{blocked}");
    let nested = deliver_722(&state, "SIGUSR2").await;
    assert_eq!(nested["stop_reason"]["kind"], "timeout", "{nested}");
    assert_eq!(read_u64_at(&state, "interrupted").await, 1);
    let watch = state.lock().await.session.restart_watch_of(pid);
    let watch = watch.expect("the outer handler's return is still watched");
    assert_eq!(watch.site, site);
    write_byte_722(pid, read_u64_at(&state, "qfd").await);
    let after = cont(&state).await;
    assert_eq!(
        after["stop_reason"]["kind"], "timeout",
        "spurious hit: {after}"
    );
    assert_eq!(read_u64_at(&state, "handled").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 1);
    write_byte_722(pid, read_u64_at(&state, "wfd").await);
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["pc"].as_u64(), Some(site), "{hit}");
    assert_eq!(read_u64_at(&state, "woken").await, 1);
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 2);
    tool(&state, "reset", json!({})).await;
}

fn write_byte_722(pid: i32, fd: u64) {
    let path = format!("/proc/{pid}/fd/{fd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
}

/// #722: a `poll` with no timeout continues as `restart_syscall` after a stop: it is
/// still a call with no timeout, `idle`, on every timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_with_no_timeout_stays_idle_over_timeouts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-pollinf-722", "restart722", RESTART_722_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "restart722", "args": ["pollinf"] }),
    )
    .await;
    for round in 0..3 {
        let stop = cont_timeout(&state, 300).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["idle"], true, "round {round}: {stop}");
        assert!(
            reason.get("wakes_by_itself").is_none(),
            "round {round}: {stop}"
        );
        let row = &reason["thread_summary"][0];
        assert_eq!(row["syscall"], "poll", "round {round}: {stop}");
        assert!(
            row.get("wakes_by_itself").is_none(),
            "round {round}: {stop}"
        );
    }
    tool(&state, "reset", json!({})).await;
}

/// `raw_nanosleep` sleeps 1 s, then `raw_read` reads one byte of a pipe nobody writes
/// to but the test (`wfd`), each through its own `syscall` instruction (#722).
const STEP_BOUND_FIXTURE: &str = r#"#include <time.h>
#include <unistd.h>
volatile unsigned long wfd;
int p[2];
__asm__(".text\n.globl raw_read\n.type raw_read,@function\nraw_read:\n mov $0, %eax\n"
        " syscall\n ret\n.globl raw_nanosleep\n.type raw_nanosleep,@function\n"
        "raw_nanosleep:\n mov $35, %eax\n syscall\n ret\n");
long raw_read(int fd, void *buf, unsigned long n);
long raw_nanosleep(const struct timespec *req, struct timespec *rem);
int main(void) {
    struct timespec ts = {1, 0};
    char c = 0;
    if (pipe(p) != 0) return 1;
    wfd = (unsigned long)p[1];
    if (raw_nanosleep(&ts, 0) != 0) return 2;
    if (raw_read(p[0], &c, 1) != 1 || c != 'x') return 3;
    return 7;
}
"#;

/// The current thread's rax.
async fn rax(state: &Arc<Mutex<AppState>>) -> u64 {
    let regs = tool(state, "get_regs", json!({})).await;
    regs["regs"]["rax"].as_u64().expect("rax")
}

/// #722 (#707 item 2): a `step` over a `syscall` whose call blocks waited for as long
/// as the call did, a read nobody feeds forever. It is bounded by `timeout_ms` (the
/// default for `step_over`): the stepped thread is stopped and the step reported as a
/// timeout with the call named, `wakes_by_itself` for a sleep and `idle` for the read.
/// The call restarts on the next step, which ends after it as a plain step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_a_blocking_syscall_is_bounded() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-bound-722", "stepbound", STEP_BOUND_FIXTURE).await;
    state.lock().await.continue_default_timeout = std::time::Duration::from_millis(300);
    let launched = tool(&state, "launch", json!({ "binary": "stepbound" })).await;
    let pid = launched["pid"].as_i64().unwrap();

    // The 1 s sleep: stopped at 200 ms, it finishes on the next step.
    let sleep = symbol_addr(&state, "raw_nanosleep").await;
    tool(&state, "set_breakpoint", json!({ "addr": "raw_nanosleep" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let stop = tool(&state, "step", json!({})).await;
    assert_eq!(
        stop["stop_reason"]["pc"].as_u64(),
        Some(sleep + 5),
        "{stop}"
    );
    let (stop, elapsed) = timed(&state, "step", json!({ "timeout_ms": 200 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{elapsed} ms: {stop}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
    assert_eq!(reason["timeout_ms"].as_u64(), Some(200), "{stop}");
    assert!((200..900).contains(&elapsed), "{elapsed} ms: {stop}");
    assert_eq!(reason["wakes_by_itself"], true, "{stop}");
    assert!(reason["idle"].is_null(), "{stop}");
    assert_eq!(
        reason["thread_summary"][0]["syscall"], "nanosleep",
        "{stop}"
    );
    assert!(text(&reason["note"]).contains("made again"), "{stop}");
    assert_eq!(reason["pc"].as_u64(), Some(sleep + 7), "{stop}");
    let (stop, elapsed) = timed(&state, "step", json!({ "timeout_ms": 5000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    assert_eq!(
        stop["stop_reason"]["pc"].as_u64(),
        Some(sleep + 7),
        "{stop}"
    );
    assert!(elapsed < 2000, "{elapsed} ms: {stop}");
    assert_eq!(rax(&state).await, 0, "nanosleep returned 0");

    // The read: `step_over` steps the `syscall` (no call to run over) under the default
    // bound, idle; one byte from the test lets the next step finish it.
    let read = symbol_addr(&state, "raw_read").await;
    tool(&state, "set_breakpoint", json!({ "addr": "raw_read" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let stop = tool(&state, "step", json!({})).await;
    assert_eq!(stop["stop_reason"]["pc"].as_u64(), Some(read + 5), "{stop}");
    let (stop, elapsed) = timed(&state, "step_over", json!({})).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{stop}");
    assert_eq!(reason["timeout_ms"].as_u64(), Some(300), "{stop}");
    assert!((300..3000).contains(&elapsed), "{elapsed} ms: {stop}");
    assert_eq!(reason["idle"], true, "{stop}");
    assert_eq!(reason["thread_summary"][0]["syscall"], "read", "{stop}");
    assert_eq!(stop["operation"]["over"], false, "{stop}");
    let wfd = read_u64_at(&state, "wfd").await;
    let path = format!("/proc/{pid}/fd/{wfd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    let stop = tool(&state, "step", json!({ "timeout_ms": 5000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    assert_eq!(stop["stop_reason"]["pc"].as_u64(), Some(read + 7), "{stop}");
    assert_eq!(rax(&state).await, 1, "read returned one byte");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 7, "{exit}");
}

/// One call through `raw_sc`'s `syscall` that waits for a byte on a pipe
/// only the test writes to (`wfd`), by `argv[1]`: `epoll` (`epoll_wait(-1)`), `poll`
/// (`poll(-1)`), `select` (no timeout) or `read`. `alarm`: an `epoll_wait(-1)` that a
/// SIGALRM 300 ms on interrupts, its handler installed without `SA_RESTART`
/// (`readalarm`: the same around a `read`, which the kernel restarts). `pwait`:
/// glibc's `epoll_pwait(-1)` (#907), its result or -errno. `pwait2000`: one
/// `epoll_pwait(2000)` nothing wakes, exit 20 for its 0 (21 EINTR); `epoll5x300`: five
/// `epoll_wait(300)`, exit 55 when all five return 0 (57 for any EINTR). The raw
/// return goes to `result`; exit 7 when it is 1 (one fd ready, one byte read), 4 for
/// -EINTR, 3 otherwise (#722). With a SIGUSR1 handler (no `SA_RESTART`) counting in
/// `hits`: `usr1` (`epoll_wait(-1)`) and `pause` exit 8 for -EINTR after one handler
/// run; `race` makes six `epoll_wait`s of 400 ms, counting EINTRs, and exits 70 + hits
/// when each EINTR had its handler run, 1 when not (#901).
const STEP_EINTR_FIXTURE: &str = r#"#include <errno.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <poll.h>
#include <sys/time.h>
#include <unistd.h>
volatile unsigned long wfd;
volatile long result = 99;
volatile int hits, eintrs;
int p[2];
__asm__(".text\n.globl raw_sc\n.type raw_sc,@function\nraw_sc:\n mov %rdi, %rax\n"
        " mov %rsi, %rdi\n mov %rdx, %rsi\n mov %rcx, %rdx\n mov %r8, %r10\n"
        " syscall\n ret\n");
long raw_sc(long nr, long a, long b, long c, long d);
static void on_alarm(int s) { (void)s; }
static void on_usr1(int s) { (void)s; hits++; }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "epoll";
    char c = 0;
    long r;
    if (pipe(p) != 0) return 1;
    wfd = (unsigned long)p[1];
    if (!strcmp(mode, "alarm") || !strcmp(mode, "readalarm")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = on_alarm;
        sigaction(SIGALRM, &sa, 0);
        struct itimerval t = {{0, 0}, {0, 300000}};
        setitimer(ITIMER_REAL, &t, 0);
    }
    int usr1 = !strcmp(mode, "usr1") || !strcmp(mode, "pause") || !strcmp(mode, "race");
    if (usr1) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = on_usr1;
        sigaction(SIGUSR1, &sa, 0);
    }
    if (!strcmp(mode, "pause")) {
        r = raw_sc(34, 0, 0, 0, 0);
        return r == -4 && hits == 1 ? 8 : 3;
    }
    if (!strcmp(mode, "race")) {
        int ep = epoll_create1(0);
        struct epoll_event out;
        for (int i = 0; i < 6; i++)
            if (raw_sc(232, ep, (long)&out, 1, 400) == -4) eintrs++;
        return eintrs != hits ? 1 : 70 + hits;
    }
    if (!strcmp(mode, "poll")) {
        struct pollfd f = {p[0], POLLIN, 0};
        r = raw_sc(7, (long)&f, 1, -1, 0);
    } else if (!strcmp(mode, "select")) {
        fd_set s;
        FD_ZERO(&s);
        FD_SET(p[0], &s);
        r = raw_sc(23, p[0] + 1, (long)&s, 0, 0);
    } else if (!strcmp(mode, "read") || !strcmp(mode, "readalarm")) {
        r = raw_sc(0, p[0], (long)&c, 1, 0);
    } else if (!strcmp(mode, "pwait2000") || !strcmp(mode, "epoll5x300")) {
        int ep = epoll_create1(0);
        struct epoll_event ev = {EPOLLIN, {.fd = p[0]}}, out;
        epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
        if (mode[0] == 'p') {
            int n = epoll_pwait(ep, &out, 1, 2000, 0);
            r = n < 0 ? -errno : n;
            return r == 0 ? 20 : r == -4 ? 21 : 22;
        }
        int zeros = 0, eintrs = 0;
        for (int i = 0; i < 5; i++) {
            long x = raw_sc(232, ep, (long)&out, 1, 300);
            zeros += x == 0;
            eintrs += x == -4;
        }
        return eintrs ? 57 : zeros == 5 ? 55 : 56;
    } else if (!strcmp(mode, "pwait")) {
        int ep = epoll_create1(0);
        struct epoll_event ev = {EPOLLIN, {.fd = p[0]}}, out;
        epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
        int n = epoll_pwait(ep, &out, 1, -1, 0);
        r = n < 0 ? -errno : n;
    } else {
        int ep = epoll_create1(0);
        struct epoll_event ev = {EPOLLIN, {.fd = p[0]}}, out;
        epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
        r = raw_sc(232, ep, (long)&out, 1, -1);
    }
    result = r;
    if (!strcmp(mode, "usr1")) return r == -4 && hits == 1 ? 8 : r == 1 ? 7 : 3;
    return r == 1 ? 7 : r == -4 ? 4 : 3;
}
"#;

/// Launch the fixture in `mode` and step its thread onto `raw_sc`'s `syscall`: the pid
/// and that address.
async fn onto_raw_syscall(state: &Arc<Mutex<AppState>>, mode: &str) -> (i64, u64) {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "stepintr", "args": [mode] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(state, "set_breakpoint", json!({ "addr": "raw_sc" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{mode}: {stop}");
    tool(state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    for _ in 0..8 {
        let stop = tool(state, "step", json!({})).await;
        if stop["instruction"]["text"] == "syscall" {
            return (pid, stop["stop_reason"]["pc"].as_u64().expect("pc"));
        }
    }
    panic!("{mode}: never reached raw_sc's syscall");
}

/// #722 (#901 review): Petard's SIGSTOP at a step's bound interrupts the call; one the
/// kernel does not restart after a signal (`epoll_wait`) returned EINTR to the program,
/// and the step came back as a plain step with rax -4. Each of these calls now times
/// out, and once the test writes the byte the program gets the real result (1), never
/// EINTR.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bounded_step_never_hands_the_program_an_eintr() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-eintr-722", "stepintr", STEP_EINTR_FIXTURE).await;
    for mode in ["epoll", "poll", "select", "read"] {
        let (pid, insn) = onto_raw_syscall(&state, mode).await;
        let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "timeout", "{mode}: {stop}");
        assert_eq!(reason["idle"], true, "{mode}: {stop}");
        // And again: still waiting in the call made anew.
        let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "{mode}: {stop}");
        let wfd = read_u64_at(&state, "wfd").await;
        let path = format!("/proc/{pid}/fd/{wfd}");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let stop = tool(&state, "step", json!({ "timeout_ms": 5000 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "step", "{mode}: {stop}");
        assert_eq!(
            stop["stop_reason"]["pc"].as_u64(),
            Some(insn + 2),
            "{mode}: {stop}"
        );
        assert_eq!(rax(&state).await, 1, "{mode}: the call's real result");
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["exit_code"], 7, "{mode}: {exit}");
    }
}

/// #722: an EINTR the program's own signal causes (a SIGALRM whose handler has no
/// `SA_RESTART`) is the program's: within the bound the step ends as a plain step with
/// rax -4, and the program sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_signals_eintr_is_still_a_plain_step() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-own-eintr-722", "stepintr", STEP_EINTR_FIXTURE).await;
    // SIGALRM passes through by default (no stop).
    let (_pid, insn) = onto_raw_syscall(&state, "alarm").await;
    let stop = tool(&state, "step", json!({ "timeout_ms": 5000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    assert_eq!(stop["stop_reason"]["pc"].as_u64(), Some(insn + 2), "{stop}");
    assert_eq!(rax(&state).await as i64, -4, "EINTR");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 4, "{exit}");
}

/// #901 (B1): a signal of the program's that comes while Petard holds a thread whose
/// `epoll_wait` a step's bound interrupted runs its handler, and the call returns EINTR,
/// as natively: the call is not made anew behind the handler's back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_signal_after_a_step_timeout_still_ends_the_call_with_eintr() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-usr1-901", "stepintr", STEP_EINTR_FIXTURE).await;
    let (pid, _insn) = onto_raw_syscall(&state, "usr1").await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    unsafe {
        libc::kill(pid as i32, libc::SIGUSR1);
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(
        exit["stop_reason"]["exit_code"], 8,
        "EINTR after one handler run: {exit}"
    );
}

/// #901 (B1): SIGUSR1s sent around a 100 ms step bound over `epoll_wait(400)`: every
/// EINTR the program sees had its handler run, and every handler run ended its call
/// with EINTR (exit 70 + hits, never 1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn program_signals_around_a_step_bound_match_native_eintrs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-race-901", "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["race"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    for i in 0..6u64 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], bp["id"],
            "call {i}: {stop}"
        );
        let delay = 85 + (i * 7) % 40;
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            unsafe { libc::kill(pid, libc::SIGUSR1) };
        });
        tool(&state, "step", json!({ "timeout_ms": 100 })).await;
        sender.join().unwrap();
    }
    let id = bp["id"].as_u64().unwrap();
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 6);
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let exit = cont_to_exit(&state).await;
    let code = exit["stop_reason"]["exit_code"].as_i64().unwrap_or(-1);
    assert!(
        (70..=76).contains(&code),
        "an EINTR without its handler, or one lost: {exit}"
    );
}

/// #1012: the program's next `epoll_wait(400)`, made from the same frame with the same
/// arguments (a loop's) once the one a step's bound stopped had ended, was taken for that
/// one restarted (#907): its timeout counted from the first call's stop. A second bound
/// stop then found it "past its timeout" about 50 ms into its own 400 and ended it with 0,
/// though a SIGUSR1 had come meanwhile: the handler ran and the call returned no EINTR
/// (exit 1). Each call's timeout is its own now: the second call returns EINTR too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loops_next_call_is_not_taken_for_the_restart_of_the_last() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-next-call-1012", "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["race"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    // Call 1: stopped by the bound, then held 300 ms; its SIGUSR1 ends it with EINTR.
    // Call 2: stopped by the bound 100 ms in, held 50 ms more, its SIGUSR1 sent meanwhile.
    // Counted from call 1's stop its timeout has passed (450 ms or more); from its own
    // stop it has not (about 50 ms of 400).
    for (call, hold) in [(1, 300), (2, 50)] {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], bp["id"],
            "call {call}: {stop}"
        );
        let stop = tool(&state, "step", json!({ "timeout_ms": 100 })).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "call {call}: {stop}"
        );
        std::thread::sleep(std::time::Duration::from_millis(hold));
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    }
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    // Calls 3 to 6 time out on their own, with no signal.
    let exit = cont_to_exit(&state).await;
    assert_eq!(
        exit["stop_reason"]["exit_code"], 72,
        "both EINTRs with their handlers (1: one without): {exit}"
    );
}
/// #901 (B2): a breakpoint (`kind`) on the `syscall` of a call a step's bound
/// interrupted counts one hit per call: the kernel's restart onto the instruction is
/// no hit, whether the next resume is a `continue` or a `step`.
async fn one_hit_per_call(mode: &str, kind: &str) {
    let name = format!("debug-step-bp-901-{mode}-{kind}");
    let (state, _root) = pthread_state(&name, "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": [mode] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}"), "kind": kind }),
    )
    .await;
    let id = bp["id"].as_u64().unwrap();
    let hits = || async { state.lock().await.session.hit_count(id).unwrap() };
    let stop = cont(&state).await;
    assert_eq!(
        stop["stop_reason"]["breakpoint_id"], bp["id"],
        "{mode}/{kind}: {stop}"
    );
    // The step off the site, into the call, ends at its bound.
    let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
    assert_eq!(
        stop["stop_reason"]["kind"], "timeout",
        "{mode}/{kind}: {stop}"
    );
    // A step resumes it: the call is made anew, and times out again.
    let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
    assert_eq!(
        stop["stop_reason"]["kind"], "timeout",
        "{mode}/{kind}: {stop}"
    );
    // So does a continue, then a step and a continue again (a `continue`'s own SIGSTOP
    // ends `epoll_wait` with EINTR too, #907).
    for (name, ms) in [("continue", 300), ("step", 200), ("continue", 300)] {
        let stop = tool(&state, name, json!({ "timeout_ms": ms })).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "{mode}/{kind} {name}: {stop}"
        );
    }
    assert_eq!(hits().await, 1, "{mode}/{kind}");
    let code = if mode == "pause" {
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "stop": false }),
        )
        .await;
        unsafe {
            libc::kill(pid as i32, libc::SIGUSR1);
        }
        8
    } else {
        let wfd = read_u64_at(&state, "wfd").await;
        let path = format!("/proc/{pid}/fd/{wfd}");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        7
    };
    let exit = cont_to_exit(&state).await;
    assert_eq!(
        exit["stop_reason"]["exit_code"], code,
        "{mode}/{kind}: {exit}"
    );
    // `cont_to_exit` checks the next stop is `exiting`: no hit on the way out.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_software_breakpoint_on_a_bounded_syscall_is_one_hit_per_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    one_hit_per_call("epoll", "software").await;
    one_hit_per_call("pause", "software").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hardware_breakpoint_on_a_bounded_syscall_is_one_hit_per_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    one_hit_per_call("epoll", "hardware").await;
    one_hit_per_call("pause", "hardware").await;
}

/// #907: a timed-out `continue` stops a thread blocked in a call with Petard's own
/// SIGSTOP; one the kernel does not restart after a signal (`epoll_wait`) returned EINTR
/// to the program on the next resume. Over each call, two timeouts, then the byte: the
/// program gets the real result (1) and exits 7, never 4 (EINTR).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_continue_never_hands_the_program_an_eintr() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-continue-eintr-907", "stepintr", STEP_EINTR_FIXTURE).await;
    for mode in ["epoll", "pwait", "poll", "select", "read"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "stepintr", "args": [mode] }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        for _ in 0..2 {
            let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
            let reason = &stop["stop_reason"];
            assert_eq!(reason["kind"], "timeout", "{mode}: {stop}");
            assert_eq!(reason["idle"], true, "{mode}: {stop}");
        }
        let wfd = read_u64_at(&state, "wfd").await;
        let path = format!("/proc/{pid}/fd/{wfd}");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["exit_code"], 7, "{mode}: {exit}");
    }
}

/// `waiter` blocks in `epoll_wait(-1)` (`raw_sc`) on a pipe only the test writes to
/// (`wfd`) and stores the raw return in `result`; `main` calls `tick` every millisecond
/// until it has one, then exits 7 for 1 (the fd ready), 4 for -EINTR, 3 otherwise
/// (#907).
const BYSTANDER_EINTR_FIXTURE: &str = r#"#include <pthread.h>
#include <sys/epoll.h>
#include <unistd.h>
volatile unsigned long wfd;
volatile long result = 99;
volatile int waiting;
int p[2], ep;
__asm__(".text\n.globl raw_sc\n.type raw_sc,@function\nraw_sc:\n mov %rdi, %rax\n"
        " mov %rsi, %rdi\n mov %rdx, %rsi\n mov %rcx, %rdx\n mov %r8, %r10\n"
        " syscall\n ret\n");
long raw_sc(long nr, long a, long b, long c, long d);
__attribute__((noinline)) void tick(void) { __asm__ volatile(""); }
static void *waiter(void *x) {
    struct epoll_event out;
    waiting = 1;
    result = raw_sc(232, ep, (long)&out, 1, -1);
    return x;
}
int main(void) {
    pthread_t t;
    if (pipe(p) != 0) return 1;
    wfd = (unsigned long)p[1];
    ep = epoll_create1(0);
    struct epoll_event ev = {EPOLLIN, {.fd = p[0]}};
    epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
    pthread_create(&t, 0, waiter, 0);
    while (!waiting) usleep(1000);
    usleep(50000);
    while (result == 99) {
        tick();
        usleep(1000);
    }
    pthread_join(t, 0);
    return result == 1 ? 7 : result == -4 ? 4 : 3;
}
"#;

/// #907: a thread blocked in `epoll_wait` while another hits a breakpoint is stopped by
/// the all-stop's SIGSTOP of Petard's; resumed, it got EINTR. Over several hits it
/// stays in its wait, and gets the real result once the byte is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bystander_in_epoll_wait_never_gets_an_eintr() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-bystander-eintr-907",
        "bystander",
        BYSTANDER_EINTR_FIXTURE,
    )
    .await;
    let launched = tool(&state, "launch", json!({ "binary": "bystander" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    for _ in 0..4 {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    }
    assert_eq!(read_u64_at(&state, "result").await, 99, "still waiting");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let wfd = read_u64_at(&state, "wfd").await;
    let path = format!("/proc/{pid}/fd/{wfd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 7, "{exit}");
}

/// #907: an EINTR the program's own signal causes is left to it, though Petard stops on
/// that signal (`signal_policy` stop) and the call's stop looks like any interrupted
/// one: the SIGALRM is delivered, its handler (no `SA_RESTART`) runs and `epoll_wait`
/// returns EINTR (exit 4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_signals_eintr_survives_a_stop_on_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-own-eintr-907", "stepintr", STEP_EINTR_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["alarm"] }),
    )
    .await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGALRM"], "stop": true }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGALRM", "{stop}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 4, "{exit}");
}

/// #907: a call Petard's SIGSTOP ended with EINTR, under a breakpoint on its `syscall`, is made
/// anew past the int3, as a restarted call is (#707): one genuine hit, then only
/// timeouts, then the real result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_eintr_call_under_a_breakpoint_is_no_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-rewound-bp-907", "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["epoll"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    // Five 3-byte register moves, then the `syscall`.
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    assert_eq!(stop["stop_reason"]["pc"].as_u64(), Some(site), "{stop}");
    for _ in 0..3 {
        let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    }
    let id = bp["id"].as_u64().unwrap();
    assert_eq!(state.lock().await.session.hit_count(id).unwrap(), 1);
    let wfd = read_u64_at(&state, "wfd").await;
    let path = format!("/proc/{pid}/fd/{wfd}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 7, "{exit}");
}

/// #907: a signal of the program's that comes while Petard holds a thread whose
/// `epoll_wait` a timed-out `continue` interrupted runs its handler, and the call
/// returns EINTR, as natively (exit 8): Petard's restart gives way to the handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_signal_after_a_continue_timeout_still_ends_the_call_with_eintr() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-continue-usr1-907", "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["usr1"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    unsafe {
        libc::kill(pid, libc::SIGUSR1);
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(
        exit["stop_reason"]["exit_code"], 8,
        "EINTR after one handler run: {exit}"
    );
}

/// #901 (B3): a program signal sent while a thread is stopped in a call that a timeout
/// interrupted, with a breakpoint (`kind`) on its `syscall`: the `step` that follows
/// (`first` the timed-out command) reports that signal once, the restart is no second
/// hit, and the handler runs once (exit 8: EINTR after one handler run).
async fn a_signal_before_a_restart_is_reported_once(first: &str, kind: &str) {
    let name = format!("debug-step-sig-901-{first}-{kind}");
    let (state, _root) = pthread_state(&name, "stepintr", STEP_EINTR_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["usr1"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}"), "kind": kind }),
    )
    .await;
    let id = bp["id"].as_u64().unwrap();
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    if first == "continue" {
        // Off the site first, so the continue's own timeout interrupts the call.
        let stop = tool(&state, "step", json!({ "timeout_ms": 200 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    }
    let stop = tool(&state, first, json!({ "timeout_ms": 300 })).await;
    assert_eq!(
        stop["stop_reason"]["kind"], "timeout",
        "{first}/{kind}: {stop}"
    );
    unsafe {
        libc::kill(pid, libc::SIGUSR1);
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let stop = tool(&state, "step", json!({ "timeout_ms": 5000 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(
        (reason["kind"].as_str(), reason["signal"].as_str()),
        (Some("signal"), Some("SIGUSR1")),
        "{first}/{kind}: {stop}"
    );
    assert_eq!(
        state.lock().await.session.hit_count(id),
        Some(1),
        "{first}/{kind}"
    );
    let exit = cont_to_exit(&state).await;
    assert_eq!(
        exit["stop_reason"]["exit_code"], 8,
        "{first}/{kind}: one signal stop, one handler run: {exit}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_before_a_restart_onto_a_breakpoint_is_reported_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for first in ["step", "continue"] {
        for kind in ["software", "hardware"] {
            a_signal_before_a_restart_is_reported_once(first, kind).await;
        }
    }
}

/// #901: a pass-through signal (SIGALRM) that interrupts a `read` stepped from a
/// breakpoint on its `syscall` is still reported as a `signal` stop by a step, as
/// before the restart was stepped into first, and the handler then ends the call with
/// EINTR (exit 4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_signal_during_a_restart_is_still_a_signal_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-alarm-901", "stepintr", STEP_EINTR_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["readalarm"] }),
    )
    .await;
    let site = symbol_addr(&state, "raw_sc").await + 15;
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("{site:#x}") }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let mut kinds = vec![];
    for _ in 0..2 {
        let stop = tool(&state, "step", json!({ "timeout_ms": 5000 })).await;
        let reason = &stop["stop_reason"];
        kinds.push(format!("{}/{}", reason["kind"], reason["signal"]));
        if reason["kind"] == "signal" {
            break;
        }
    }
    assert_eq!(
        kinds.last().map(String::as_str),
        Some(r#""signal"/"SIGALRM""#),
        "{kinds:?}"
    );
    let id = bp["id"].as_u64().unwrap();
    assert_eq!(state.lock().await.session.hit_count(id), Some(1));
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 4, "{exit}");
}

/// `continue {timeout_ms}` until the target is exiting (at most `max` times): the
/// number of timeouts and the `exiting` stop.
async fn continue_until_exiting(
    state: &Arc<Mutex<AppState>>,
    timeout_ms: u64,
    max: usize,
) -> (usize, Value) {
    let mut timeouts = 0;
    for _ in 0..max {
        let stop = tool(state, "continue", json!({ "timeout_ms": timeout_ms })).await;
        match stop["stop_reason"]["kind"].as_str() {
            Some("timeout") => timeouts += 1,
            _ => return (timeouts, stop),
        }
    }
    panic!("still running after {max} continues of {timeout_ms} ms");
}

/// #907 (B4): a call made anew after Petard's own stop starts its timeout again, so an
/// `epoll_pwait(2000)` under `continue {300}` never returned. Its timeout is measured
/// from Petard's first stop of it: it returns 0 (exit 20, never EINTR) after about
/// 2 s of running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_epoll_pwait_returns_under_repeated_continue_timeouts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-continue-pwait-907", "stepintr", STEP_EINTR_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["pwait2000"] }),
    )
    .await;
    let started = std::time::Instant::now();
    let (timeouts, exiting) = continue_until_exiting(&state, 300, 40).await;
    let took = started.elapsed();
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert_eq!(exiting["stop_reason"]["exit_code"], 20, "{exiting}");
    assert!(
        (2..=12).contains(&timeouts),
        "{timeouts} timeouts in {took:?}"
    );
    assert!(
        took >= std::time::Duration::from_millis(1900),
        "{timeouts} timeouts in {took:?}"
    );
    cont(&state).await;
}

/// #907 (B4): five `epoll_wait(300)` under `continue {70}` each time out once their
/// 300 ms have passed since Petard first stopped them, and none sees EINTR (exit 55).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_timed_epoll_waits_complete_under_short_continue_timeouts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-continue-epoll5-907", "stepintr", STEP_EINTR_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "stepintr", "args": ["epoll5x300"] }),
    )
    .await;
    let (timeouts, exiting) = continue_until_exiting(&state, 70, 200).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert_eq!(
        exiting["stop_reason"]["exit_code"], 55,
        "after {timeouts} timeouts: {exiting}"
    );
    cont(&state).await;
}

/// A `ppoll` with a 2 s timeout made through a raw `syscall` (`restart_sys_insn`), so a
/// breakpoint sits on the call's own instruction (and one can on the `ret` after it,
/// `restart_sys_ret`). Mode `ign`: SIGUSR1 is ignored. Exit 100 when the call timed out,
/// 150 when it ended with EINTR, +1 per SIGUSR1 handler run, +10 per SIGUSR2 one.
const RESTART_SIGNAL_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <time.h>
__asm__(".text\n.globl restart_sys\n.type restart_sys,@function\nrestart_sys:\n"
        " mov %rdi, %rax\n mov %rsi, %rdi\n mov %rdx, %rsi\n mov %rcx, %rdx\n"
        " mov %r8, %r10\n xor %r8d, %r8d\n xor %r9d, %r9d\n"
        ".globl restart_sys_insn\n.type restart_sys_insn,@function\n"
        "restart_sys_insn:\n syscall\n"
        ".globl restart_sys_ret\n.type restart_sys_ret,@function\n"
        "restart_sys_ret:\n ret\n");
long restart_sys(long nr, long a, long b, long c, long d);
volatile int h1, h2;
static void on1(int s) { (void)s; h1++; }
static void on2(int s) { (void)s; h2++; }
int main(int argc, char **argv) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on1;
    sigaction(SIGUSR1, &sa, 0);
    sa.sa_handler = on2;
    sigaction(SIGUSR2, &sa, 0);
    if (argc > 1 && !strcmp(argv[1], "ign")) signal(SIGUSR1, SIG_IGN);
    struct timespec ts = {2, 0};
    long r = restart_sys(271, 0, 0, (long)&ts, 0);
    return 100 + h1 + 10 * h2 + (r == -4 ? 50 : r == 0 ? 0 : 100);
}
"#;

/// #901 (B4, B5): signals sent from outside while a thread is held after a timed-out
/// `first` (`step` or `continue`) over a restarted `ppoll`, with a breakpoint (`kinds`:
/// software, hardware, or both on the same instruction) on its `syscall`, then `then`. Every signal stop a native run shows (`want`) is
/// reported, a SIGSTOP included, the restart is no second hit, and the call runs out
/// its timeout (exit 100). `cont_after`: SIGCONT is sent once `then` returned.
async fn outside_signals_while_held(
    sigs: &[libc::c_int],
    mode: &str,
    want: &[&str],
    cont_after: bool,
) {
    // One session for every case, reset between them, as a user would.
    let (state, _root) =
        pthread_state("debug-held-sig-901", "restartsig", RESTART_SIGNAL_FIXTURE).await;
    let both: &[&str] = &["software", "hardware"];
    for kinds in [&["software"][..], &["hardware"], both] {
        for (first, then) in [("step", "step"), ("continue", "step"), ("step", "continue")] {
            let ctx = format!("{sigs:?}/{mode}/{kinds:?}/{first}->{then}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "restartsig", "args": [mode] }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap() as i32;
            let mut ids = vec![];
            for kind in kinds {
                let bp = tool(
                    &state,
                    "set_breakpoint",
                    json!({ "addr": "restart_sys_insn", "kind": kind }),
                )
                .await;
                ids.push(bp["id"].as_u64().unwrap_or_else(|| panic!("{ctx}: {bp}")));
            }
            let stop = cont(&state).await;
            let hit = |kind: &str| kind == "breakpoint" || kind == "hardware_breakpoint";
            assert!(
                hit(stop["stop_reason"]["kind"].as_str().unwrap_or_default()),
                "{ctx}: {stop}"
            );
            let stop = tool(&state, first, json!({ "timeout_ms": 300 })).await;
            assert_eq!(stop["stop_reason"]["kind"], "timeout", "{ctx}: {stop}");
            for &sig in sigs {
                unsafe {
                    libc::kill(pid, sig);
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut stops = vec![tool(&state, then, json!({ "timeout_ms": 5000 })).await];
            if cont_after {
                unsafe {
                    libc::kill(pid, libc::SIGCONT);
                }
            }
            for _ in 0..6 {
                let kind = stops.last().unwrap()["stop_reason"]["kind"].clone();
                if kind == "exiting" || kind == "exited" {
                    break;
                }
                stops.push(tool(&state, "continue", json!({ "timeout_ms": 5000 })).await);
            }
            let reasons: Vec<String> = stops
                .iter()
                .map(|s| {
                    let r = &s["stop_reason"];
                    match r["kind"].as_str() {
                        Some("signal") => r["signal"].as_str().unwrap_or("?").to_string(),
                        Some(k) => k.to_string(),
                        None => format!("{s}"),
                    }
                })
                .collect();
            // A step that ran the call to its end is a step stop: not a signal.
            let signals: Vec<&str> = reasons
                .iter()
                .map(String::as_str)
                .filter(|r| r.starts_with("SIG"))
                .collect();
            assert_eq!(signals, want, "{ctx}: {reasons:?}");
            assert!(
                !reasons.iter().any(|r| hit(r)),
                "{ctx}: no second hit: {reasons:?}"
            );
            for &id in &ids {
                assert_eq!(
                    state.lock().await.session.hit_count(id),
                    Some(1),
                    "{ctx}: breakpoint {id}: {reasons:?}"
                );
            }
            let last = stops.last().unwrap();
            assert_eq!(last["stop_reason"]["kind"], "exiting", "{ctx}: {reasons:?}");
            assert_eq!(last["stop_reason"]["exit_code"], 100, "{ctx}: {reasons:?}");
            for &id in &ids {
                tool(&state, "remove_breakpoint", json!({ "id": id })).await;
            }
            tool(&state, "reset", json!({})).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outside_sigstop_while_held_over_a_restart_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    outside_signals_while_held(&[libc::SIGSTOP], "", &["SIGSTOP", "SIGCONT"], true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_and_cont_while_held_over_a_restart_are_no_second_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    outside_signals_while_held(&[libc::SIGSTOP, libc::SIGCONT], "", &["SIGCONT"], false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ignored_signal_while_held_over_a_restart_is_no_second_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    outside_signals_while_held(&[libc::SIGUSR1], "ign", &["SIGUSR1"], false).await;
}

/// #901: a handler run for a signal sent while a thread is held after a timed-out
/// `first` over the `ppoll` ends the call with EINTR, and the `ret` after it is the next
/// instruction run. A hardware breakpoint there is hit, as natively: RF, set for a
/// restart of the call onto the hardware breakpoint on its `syscall`, is not left in the
/// handler's frame, which `rt_sigreturn` restores. Breakpoints of `kind` on the
/// `syscall` and the `ret`; every `first`/`then` path; `exit`: the fixture's code.
async fn handler_ends_the_call_while_held(sigs: &[libc::c_int], mode: &str, exit: i64) {
    let (state, _root) =
        pthread_state("debug-held-eintr-901", "restartsig", RESTART_SIGNAL_FIXTURE).await;
    for kind in ["hardware", "software"] {
        for (first, then) in [
            ("step", "step"),
            ("continue", "step"),
            ("step", "continue"),
            ("continue", "continue"),
        ] {
            let ctx = format!("{sigs:?}/{mode}/{kind}/{first}->{then}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "restartsig", "args": [mode] }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap() as i32;
            let mut ids = vec![];
            for at in ["restart_sys_insn", "restart_sys_ret"] {
                let bp = tool(
                    &state,
                    "set_breakpoint",
                    json!({ "addr": at, "kind": kind }),
                )
                .await;
                ids.push(bp["id"].as_u64().unwrap_or_else(|| panic!("{ctx}: {bp}")));
            }
            let hit = |kind: &str| kind == "breakpoint" || kind == "hardware_breakpoint";
            let stop = cont(&state).await;
            assert!(
                hit(stop["stop_reason"]["kind"].as_str().unwrap_or_default()),
                "{ctx}: {stop}"
            );
            let stop = tool(&state, first, json!({ "timeout_ms": 300 })).await;
            assert_eq!(stop["stop_reason"]["kind"], "timeout", "{ctx}: {stop}");
            for &sig in sigs {
                unsafe {
                    libc::kill(pid, sig);
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut stops = vec![tool(&state, then, json!({ "timeout_ms": 5000 })).await];
            for _ in 0..8 {
                let kind = stops.last().unwrap()["stop_reason"]["kind"].clone();
                if kind == "exiting" || kind == "exited" {
                    break;
                }
                stops.push(tool(&state, "continue", json!({ "timeout_ms": 5000 })).await);
            }
            let reasons: Vec<String> = stops
                .iter()
                .map(|s| {
                    let r = &s["stop_reason"];
                    format!(
                        "{}/{}/{}",
                        text(&r["kind"]),
                        text(&r["signal"]),
                        r["pc_hex"]
                    )
                })
                .collect();
            let counts = {
                let app = state.lock().await;
                (app.session.hit_count(ids[0]), app.session.hit_count(ids[1]))
            };
            assert_eq!(
                counts,
                (Some(1), Some(1)),
                "{ctx}: syscall, ret: {reasons:?}"
            );
            let last = stops.last().unwrap();
            assert_eq!(last["stop_reason"]["kind"], "exiting", "{ctx}: {reasons:?}");
            assert_eq!(last["stop_reason"]["exit_code"], exit, "{ctx}: {reasons:?}");
            for &id in &ids {
                tool(&state, "remove_breakpoint", json!({ "id": id })).await;
            }
            tool(&state, "reset", json!({})).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hardware_hit_after_a_handler_ends_a_held_call_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    handler_ends_the_call_while_held(&[libc::SIGUSR1], "", 151).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hardware_hit_after_an_ignored_then_a_handled_signal_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    handler_ends_the_call_while_held(&[libc::SIGUSR1, libc::SIGUSR2], "ign", 160).await;
    handler_ends_the_call_while_held(&[libc::SIGSTOP, libc::SIGCONT, libc::SIGUSR2], "ign", 160)
        .await;
}
