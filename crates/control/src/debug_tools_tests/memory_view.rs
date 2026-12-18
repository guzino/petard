// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The memory view across stops, exits and targets.

use super::*;

fn view_eval(view: &crate::memory::MemoryView, pid: i64, expr: &str) -> (u16, Value) {
    let body = json!({ "target": format!("pid:{pid}"), "expr": expr }).to_string();
    crate::memory::handle_with_body(
        view,
        "POST",
        "/api/memory/eval",
        &std::collections::BTreeMap::new(),
        body.as_bytes(),
    )
}

fn view_read(view: &crate::memory::MemoryView, pid: i64, addr: u64, live: bool) -> (u16, Value) {
    let mut p = vec![
        ("target", format!("pid:{pid}")),
        ("addr", format!("0x{addr:x}")),
        ("len", "4".to_string()),
    ];
    if live {
        p.push(("live", "1".to_string()));
    }
    view_get(view, "/api/memory/read", &p)
}

async fn last_words_addr(state: &Arc<Mutex<AppState>>) -> u64 {
    let found = tool(state, "lookup_symbol", json!({ "query": "last_words" })).await;
    found["addr"].as_u64().expect("last_words addr")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_on_a_leader_stop_and_after_the_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-live", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "exit", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    let addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "11223344" }),
    )
    .await;
    let view = state.lock().await.session.memory_view();
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!(
        (s, r["bytes_hex"].clone(), r["holes"].clone()),
        (200, json!("11223344"), json!([])),
        "{r}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    let tgt = ("target", format!("pid:{pid}"));
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(s, 200, "{vr}");
    assert_eq!(vr["tid"].as_i64(), Some(pid), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", pid.to_string())],
    );
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(pid)), "{vr}");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", "999999".into())],
    );
    assert_eq!(
        (s, vr["reason"].clone()),
        (404, json!("tid_not_captured")),
        "{vr}"
    );
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", "abc".into())],
    );
    assert_eq!((s, vr["error"].clone()), (400, json!("bad_tid")), "{vr}");
    let (s, e) = view_eval(&view, pid, &format!("*(u32)0x{addr:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0x44332211)),
        "{e}"
    );
    let (s, e) = view_eval(&view, pid, "*(u64)$rsp");
    assert_eq!(s, 200, "{e}");
    tool(&state, "set_regs", json!({ "regs": { "r12": 0x594 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r12"].as_u64()),
        (200, Some(pid), Some(0x594)),
        "{vr}"
    );

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_read(&view, pid, addr, true);
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_eval(&view, pid, "$rip");
    assert_eq!(s, 409, "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_follows_a_worker_stop_with_a_live_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-worker", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "join_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(!leader.contains(") Z "), "{leader}");
    let addr = last_words_addr(&state).await;
    let view = state.lock().await.session.memory_view();
    let tgt = ("target", format!("pid:{pid}"));
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["tid"].as_i64(), Some(w), "{regs}");
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!((s, r["holes"].clone()), (200, json!([])), "{r}");

    // set_regs on the worker: recorded under the worker, leader's real regs untouched.
    tool(&state, "select_thread", json!({ "tid": pid })).await;
    let lregs = tool(&state, "get_regs", json!({})).await;
    tool(&state, "select_thread", json!({ "tid": w })).await;
    tool(&state, "set_regs", json!({ "regs": { "r12": 0x5940 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r12"].as_u64()),
        (200, Some(w), Some(0x5940)),
        "{vr}"
    );
    tool(&state, "select_thread", json!({ "tid": pid })).await;
    let lregs2 = tool(&state, "get_regs", json!({})).await;
    assert_eq!(lregs["regs"], lregs2["regs"], "leader regs untouched");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", pid.to_string())],
    );
    assert_eq!(
        (s, vr["reason"].as_str()),
        (404, Some("tid_not_captured")),
        "{vr}"
    );
    // set_regs on the leader while the worker is the stop thread.
    let r13 = lregs["regs"]["r13"].as_u64().unwrap();
    tool(&state, "set_regs", json!({ "regs": { "r13": r13 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r13"].as_u64()),
        (200, Some(pid), Some(r13)),
        "{vr}"
    );
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", w.to_string())],
    );
    assert_eq!(
        (s, vr["reason"].as_str()),
        (404, Some("tid_not_captured")),
        "{vr}"
    );
    tool(&state, "select_thread", json!({ "tid": w })).await;
    let popped = tool(&state, "force_return", json!({ "value": 0 })).await;
    assert_eq!(popped["ok"], true, "{popped}");
    let wregs = tool(&state, "get_regs", json!({})).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    assert_eq!(vr["regs"]["rip"], wregs["regs"]["rip"], "{vr}");
    assert_eq!(vr["regs"]["rsp"], wregs["regs"]["rsp"], "{vr}");

    // Torn read while running after the stop worker has exited, leader still alive.
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let st = Arc::clone(&state);
    let h = tokio::spawn(async move { cont(&st).await });
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let wgone = !std::path::Path::new(&format!("/proc/{pid}/task/{w}")).exists();
    let (s, r) = view_read(&view, pid, addr, true);
    let exiting = h.await.unwrap();
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    assert!(wgone, "worker had exited");
    assert_eq!(
        (s, r["holes"].clone()),
        (200, json!([])),
        "torn read with a live leader: {r}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_follows_a_worker_exec_after_the_leader_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-exec", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump_exec", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "{leader}");
    let addr = last_words_addr(&state).await;
    let view = state.lock().await.session.memory_view();
    let tgt = ("target", format!("pid:{pid}"));
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "a1a2a3a4" }),
    )
    .await;
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a2a3a4")), "{r}");
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    let addr2 = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "77665544" }),
    )
    .await;
    let (s, r) = view_read(&view, pid, addr2, false);
    assert_eq!(
        (s, r["bytes_hex"].clone(), r["holes"].clone()),
        (200, json!("77665544"), json!([])),
        "{r}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(pid)), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, e) = view_eval(&view, pid, &format!("*(u32)0x{addr2:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0x44556677)),
        "{e}"
    );
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_keeps_two_targets_apart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-two", "exits", EXIT_FIXTURE).await;
    let a = launch_exits(&state, "leader_gone_bump", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    let a_addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "a1a1a1a1" }),
    )
    .await;
    let a_regs = tool(&state, "get_regs", json!({})).await;

    let b = launch_exits(&state, "exit", "process").await;
    assert_ne!(a, b);
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let b_addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "b2b2b2b2" }),
    )
    .await;
    let view = state.lock().await.session.memory_view();
    let (s, r) = view_read(&view, a, a_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a1a1a1")), "{r}");
    let (s, r) = view_read(&view, b, b_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("b2b2b2b2")), "{r}");
    let (s, vr) = view_get(&view, "/api/memory/regs", &[("target", format!("pid:{a}"))]);
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    let (s, vr) = view_get(&view, "/api/memory/regs", &[("target", format!("pid:{b}"))]);
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(b)), "{vr}");
    // eval on the zombie-leader target: registers are the worker's, memory via the worker.
    let (s, e) = view_eval(&view, a, "$rsp");
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, a_regs["regs"]["rsp"].as_u64()),
        "{e}"
    );
    let (s, e) = view_eval(&view, a, "*(u64)$rsp");
    assert_eq!(s, 200, "{e}");
    let (s, e) = view_eval(&view, a, &format!("*(u32)0x{a_addr:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0xa1a1a1a1)),
        "{e}"
    );
    tool(&state, "select_target", json!({ "pid": a })).await;
    let (s, r) = view_read(&view, a, a_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a1a1a1")), "{r}");
    tool(&state, "select_target", json!({ "pid": b })).await;
    let (s, r) = view_read(&view, b, b_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("b2b2b2b2")), "{r}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    tool(&state, "select_target", json!({ "pid": a })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
    let (s, r) = view_read(&view, a, a_addr, true);
    assert_eq!(s, 409, "{r}");
}

/// Live (`live=1`) read while running, after the worker that took the last stop has
/// exited; the leader is alive throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_torn_read_after_the_stop_worker_exits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-torn", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "join_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    let addr = found["addr"].as_u64().unwrap();
    let view = state.lock().await.session.memory_view();
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let st = Arc::clone(&state);
    let h = tokio::spawn(async move { cont(&st).await });
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let wgone = !std::path::Path::new(&format!("/proc/{pid}/task/{w}")).exists();
    let params = [
        ("target".to_string(), format!("pid:{pid}")),
        ("addr".to_string(), format!("0x{addr:x}")),
        ("len".to_string(), "4".to_string()),
        ("live".to_string(), "1".to_string()),
    ]
    .into_iter()
    .collect();
    let (s, r) = crate::memory::handle_with_body(&view, "GET", "/api/memory/read", &params, &[]);
    let exiting = h.await.unwrap();
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    assert!(wgone);
    assert_eq!(r["state"], "running", "{r}");
    assert_eq!((s, r["holes"].clone()), (200, json!([])), "{r}");
    assert_eq!(r["bytes_hex"], "01000000", "{r}");
}

// #589: a fatal signal with no handler, sent from outside while the threads sit at a
// breakpoint, must end the process in every mode. The thread that takes it makes the
// exit stop; the other one, running, dies without one, and `continue` once waited forever
// for that zombie leader to take a SIGSTOP. Each call is bounded, so a wedge fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_fatal_signal_without_handler_never_wedges_continue() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-fatal-nohandler", "wl", WAIT_LOOP_FIXTURE).await;
    let sigs = [
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
    ];
    let modes = ["process", "threads", "never"];
    let limit = std::time::Duration::from_secs(4);
    let mut failures = Vec::new();
    for run in 0..200 {
        let (sig, name) = sigs[run % sigs.len()];
        let mode = modes[(run / sigs.len()) % modes.len()];
        let what = format!("run {run}/{name}/{mode}");
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["slow_hits"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        match wait_loop_run_out_within(&state, pid, Some((3, sig)), &what, limit).await {
            Ok(seen) => {
                let has = |kind: &str| seen.contains(&format!("{kind}:{name}"));
                let ended = seen.last() == Some(&format!("signaled:{name}"));
                if ended && has("signal") && has("exiting") == (mode != "never") {
                    assert_reaped(pid, &what);
                } else {
                    failures.push(format!("{what}: {seen:?}"));
                }
            }
            Err(e) => {
                failures.push(format!("{e}; tasks {:?}", task_states(pid)));
                wait_loop_abandon(&state, pid).await;
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// #1012: a target is launched with every signal at its default action, whatever
/// petard-control ignores. Run as a background job (the sandbox entrypoint's, or a
/// test script's `&`), petard-control ignores SIGINT and SIGQUIT, and the target
/// inherited that across exec: a user's `kill -INT` was reported and delivered, and the
/// target ran on (`external_fatal_signal_without_handler_never_wedges_continue`: "run
/// 1/SIGINT/process: never ended"). This process ignores both for the launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_gives_the_target_default_signal_actions() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("launch-signal-defaults", "wl", WAIT_LOOP_FIXTURE).await;
    struct Restore([libc::sighandler_t; 2]);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: puts back the actions `signal` returned.
            unsafe {
                libc::signal(libc::SIGINT, self.0[0]);
                libc::signal(libc::SIGQUIT, self.0[1]);
            }
        }
    }
    // SAFETY: plain disposition changes, undone by `Restore` once the target is launched.
    let ignored = Restore(unsafe {
        [
            libc::signal(libc::SIGINT, libc::SIG_IGN),
            libc::signal(libc::SIGQUIT, libc::SIG_IGN),
        ]
    });
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "wl", "args": ["slow_hits"] }),
    )
    .await;
    drop(ignored);
    let pid = launched["pid"].as_i64().expect("pid");
    let ign = proc_status(pid, "SigIgn:")
        .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
        .expect("SigIgn");
    // None at all: also not 32, which glibc's `signal` cannot reset and the test
    // container ignores.
    assert_eq!(ign, 0, "the target ignores signals: SigIgn {ign:016x}");
    tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    unsafe { libc::kill(pid as i32, libc::SIGINT) };
    let mut seen = Vec::new();
    for _ in 0..20 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
        if r["kind"] == "signaled" || r["kind"] == "exited" {
            break;
        }
    }
    assert_eq!(
        seen.last().map(String::as_str),
        Some("signaled:SIGINT"),
        "{seen:?}"
    );
    assert_reaped(pid, "kill -INT");
}

/// `tid:state` of every task of `pid` in /proc.
fn task_states(pid: i64) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    dir.flatten()
        .map(|t| {
            let tid = t.file_name().to_string_lossy().into_owned();
            let stat = std::fs::read_to_string(t.path().join("stat")).unwrap_or_default();
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next());
            format!("{tid}:{}", state.unwrap_or('?'))
        })
        .collect()
}
