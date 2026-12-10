// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Siginfo on signal stops, signal policy and `send_signal`.

use super::*;

/// Launch `sig` with `mode` in a fresh project and continue to its first stop.
async fn siginfo_stop(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, i64, Value) {
    let (state, _root) = pthread_state(name, "sig", SIGINFO_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sig", "args": [mode] })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    (state, pid, stop)
}

// #488: a signal stop says who raised it and why; `continue {signal}` can drop a fault
// after the agent repaired it in memory, or hand the target a different signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stops_carry_siginfo_and_can_be_suppressed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let me = std::process::id() as i64;

    // NULL->value: an unmapped address, the field offset.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-null", "null").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["name"], "SIGSEGV", "{stop}");
    assert_eq!(si["code_name"], "SEGV_MAPERR", "{stop}");
    assert_eq!(si["addr"], 0x10, "{stop}");
    assert_eq!(si["addr_hex"], "0x10", "{stop}");
    assert!(si.get("sender_pid").is_none(), "{stop}");
    // Delivered as before when nothing else is asked.
    assert_killed_by_sigsegv(&state, "continue").await;

    // Repair in memory: skip the faulting load, drop the SIGSEGV, run to a clean exit.
    let (state, pid2, stop) = siginfo_stop("debug-siginfo-repair", "null").await;
    assert_ne!(pid, pid2);
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    let next = next_insn(&state).await;
    assert!(next > rip, "{stop}");
    tool(&state, "set_regs", json!({ "regs": { "rip": next } })).await;
    let end = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "continue", json!({ "signal": "suppress" })),
    )
    .await
    .expect("continue returned");
    // The repaired run ends: its exit stop (#490) carries the signal_action.
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(end["stop_reason"]["exit_code"], 0, "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"], "survived 1\n",
        "{end}"
    );
    let action = &end["signal_action"];
    assert_eq!(action["kind"], "signal_suppressed", "{end}");
    assert_eq!(action["signal"], "SIGSEGV", "{end}");
    assert_eq!(action["code_name"], "SEGV_MAPERR", "{end}");
    assert_eq!(action["addr"], 0x10, "{end}");
    assert_eq!(action["fault_pc"].as_u64(), Some(rip), "{end}");
    assert_eq!(action["pc"].as_u64(), Some(next), "{end}");
    {
        let app = state.lock().await;
        let id = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid2.to_string());
        let node = app.session.ir.nodes.get(&id).expect("process node");
        let events = node.props.get("signal_events").cloned().unwrap_or_default();
        assert_eq!(events[0]["kind"], "signal_suppressed", "{events}");
        assert_eq!(events[0]["signo"], libc::SIGSEGV, "{events}");
    }
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");

    // A write to .rodata: mapped, but not writable.
    let (state, _, stop) = siginfo_stop("debug-siginfo-rodata", "rodata").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SEGV_ACCERR", "{stop}");
    let ro = symbol_addr(&state, "ro_value").await;
    assert_eq!(si["addr"].as_u64(), Some(ro), "{stop}");
    tool(&state, "reset", json!({})).await;

    // kill() from another process: SI_USER with that process as the sender.
    let (state, _root) = pthread_state("debug-siginfo-kill", "sig", SIGINFO_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sig" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) }, 0, "kill");
    let stop = cont(&state).await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(si["code_name"], "SI_USER", "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(me), "{stop}");
    assert_eq!(
        si["sender_uid"].as_u64(),
        Some(unsafe { libc::getuid() } as u64),
        "{stop}"
    );
    assert!(si.get("addr").is_none(), "{stop}");
    // Dropped, SIGUSR1's default action (terminate) never runs.
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(end["stop_reason"]["output"]["stdout"]["text"], "idle\n");
    assert_eq!(end["signal_action"]["kind"], "signal_suppressed", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // pthread_kill: tgkill from the target itself.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-tkill", "tkill").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(pid), "{stop}");
    // Dropped: the target runs on to its exit.
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Replace: the target's handler sees SIGTERM, sent by Petard, instead of SIGUSR1.
    let (state, _, stop) = siginfo_stop("debug-siginfo-replace", "replace").await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let end = tool(&state, "continue", json!({ "signal": "SIGTERM" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"],
        format!("handled SIGTERM code={} pid={me}\n", libc::SI_USER),
        "{end}"
    );
    assert_eq!(end["signal_action"]["kind"], "signal_replaced", "{end}");
    assert_eq!(end["signal_action"]["replacement"], "SIGTERM", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

// SI_KERNEL faults and traps leave si_addr 0, and a ptrace notification holds a pid
// there: none of them report an `addr` that would read as a NULL dereference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn siginfo_reports_no_addr_for_si_kernel_and_ptrace_notifications() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;

    // #GP from a non-canonical pointer: SIGSEGV SI_KERNEL.
    let (state, _, stop) = siginfo_stop("debug-siginfo-noncanon", "noncanon").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["name"], "SIGSEGV", "{stop}");
    assert_eq!(si["code_name"], "SI_KERNEL", "{stop}");
    assert!(si.get("addr").is_none(), "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    let next = next_insn(&state).await;
    tool(&state, "set_regs", json!({ "regs": { "rip": next } })).await;
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let action = &end["signal_action"];
    assert_eq!(action["code_name"], "SI_KERNEL", "{end}");
    assert!(action["addr"].is_null(), "{end}");
    assert_eq!(action["fault_pc"].as_u64(), Some(rip), "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // The program's own int3: SIGTRAP SI_KERNEL, never pending, so `signal` is refused.
    let (state, _, stop) = siginfo_stop("debug-siginfo-int3", "int3").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(stop["stop_reason"]["signal"], "SIGTRAP", "{stop}");
    assert_eq!(si["code_name"], "SI_KERNEL", "{stop}");
    assert!(si.get("addr").is_none(), "{stop}");
    let err = call_tool("continue", json!({ "signal": "suppress" }), &state)
        .await
        .expect_err("nothing pending at a SIGTRAP stop");
    assert!(format!("{err:#}").contains("SIGTRAP"), "{err:#}");
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"],
        "after int3\n"
    );
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // `step` from a signal stop into its handler: the kernel's ptrace notification.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-handler", "handler").await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let step = tool(&state, "step", json!({})).await;
    let si = &step["stop_reason"]["siginfo"];
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{step}");
    assert_eq!(si["code_name"], "PTRACE_NOTIFY", "{step}");
    assert_eq!(si["sender_pid"].as_i64(), Some(pid), "{step}");
    assert!(si.get("addr").is_none(), "{step}");
    tool(&state, "reset", json!({})).await;
}

// `signal` is checked before anything resumes: unknown names, the debugger's own
// signals, and a thread with no pending signal are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_signal_argument_is_validated() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-siginfo-args", "sig", SIGINFO_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "sig" })).await;
    for (args, needle) in [
        (json!({ "signal": "SIGNOPE" }), "signal name"),
        (json!({ "signal": "SIGSTOP" }), "debugger's own"),
        (json!({ "signal": "suppress" }), "no pending signal"),
        (json!({ "signal": "SIGTERM" }), "no pending signal"),
    ] {
        let err = call_tool("continue", args.clone(), &state)
            .await
            .expect_err("refused");
        assert!(format!("{err:#}").contains(needle), "{args}: {err:#}");
    }
    let err = call_tool("step", json!({ "signal": "suppress" }), &state)
        .await
        .expect_err("refused");
    assert!(format!("{err:#}").contains("no pending signal"), "{err:#}");
    // Still stopped at the start: a plain continue runs it to the end.
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "idle\n", "{out}");
}

fn table_row<'a>(out: &'a Value, signal: &str) -> &'a Value {
    out["table"]
        .as_array()
        .and_then(|t| t.iter().find(|r| r["signal"] == signal))
        .unwrap_or_else(|| panic!("{signal} in {out}"))
}

// #489 acceptance: a configurable stop/pass table, a send-signal tool, and delivery of
// a SIGTRAP the program raises itself (with breakpoints still stopping as breakpoints).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_send_signal_and_program_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let me = std::process::id() as i64;

    // SIGALRM passes through by default; with stop=true, alarm(1) stops continue.
    let (state, pid) = signal_policy_target("debug-sigpol-alarm", "alarm").await;
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(table_row(&read, "SIGALRM")["stop"], false, "{read}");
    assert_eq!(read["changes"], json!({}), "{read}");
    assert!(read.get("changed").is_none(), "{read}");
    let set = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGALRM"], "stop": true }),
    )
    .await;
    assert_eq!(
        set["changed"],
        json!([{ "signal": "SIGALRM", "signo": libc::SIGALRM, "stop": true, "pass": true }]),
        "{set}"
    );
    let row = table_row(&set, "SIGALRM");
    assert_eq!(
        (row["stop"].clone(), row["default"].clone()),
        (json!(true), json!(false))
    );
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGALRM", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_KERNEL", "{stop}");
    // Delivered on the next continue: the handler runs.
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("alarm handled code={}\n", libc::SI_KERNEL),
        "{out}"
    );
    let (events, policy) = process_signal_props(&state, pid).await;
    assert_eq!(policy, json!({ "SIGALRM": { "stop": true, "pass": true } }));
    assert_eq!(
        events,
        json!([{ "kind": "signal_policy", "signals": ["SIGALRM"], "stop": true }])
    );
    tool(&state, "reset", json!({})).await;

    // SIGPIPE stops by default; with stop=false pass=true the handler takes it and
    // write gets EPIPE without a stop. A new launch starts from the default table.
    let (state, _) = signal_policy_target("debug-sigpol-pipe", "pipe").await;
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(table_row(&read, "SIGALRM")["stop"], false, "{read}");
    assert_eq!(table_row(&read, "SIGPIPE")["stop"], true, "{read}");
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["PIPE"], "stop": false, "pass": true }),
    )
    .await;
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "write=-1 EPIPE handled=1\n", "{out}");
    tool(&state, "reset", json!({})).await;
    // pass=false too: dropped, the handler never runs, write still fails with EPIPE.
    let (state, _) = signal_policy_target("debug-sigpol-pipe-drop", "pipe").await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGPIPE"], "stop": false, "pass": false }),
    )
    .await;
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "write=-1 EPIPE handled=0\n", "{out}");
    tool(&state, "reset", json!({})).await;

    // send_signal while stopped at a breakpoint: queued; the next continue reports it
    // from Petard's pid, the one after delivers it to the handler.
    let (state, pid) = signal_policy_target("debug-sigpol-send", "usr1").await;
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    assert_eq!(
        sent["status"], "queued; delivered on next continue",
        "{sent}"
    );
    assert_eq!(sent["directed"], "process", "{sent}");
    assert_eq!(sent["code_name"], "SI_USER", "{sent}");
    assert_eq!(sent["sender_pid"].as_i64(), Some(me), "{sent}");
    assert_eq!(sent["blocked"], false, "{sent}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_USER", "{stop}");
    assert_eq!(reason["siginfo"]["sender_pid"].as_i64(), Some(me), "{stop}");
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("usr1 code={} pid={me} value=0\n", libc::SI_USER),
        "{out}"
    );
    // To the thread, with a value: SI_QUEUE through rt_tgsigqueueinfo.
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "usr1", "tid": pid, "value": 42 }),
    )
    .await;
    assert_eq!(sent["directed"], "thread", "{sent}");
    assert_eq!(sent["code_name"], "SI_QUEUE", "{sent}");
    let stop = cont(&state).await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SI_QUEUE", "{stop}");
    assert_eq!(si["value"], 42, "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(me), "{stop}");
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(
        text(&out["stdout"]["text"])
            .ends_with(&format!("usr1 code={} pid={me} value=42\n", libc::SI_QUEUE)),
        "{out}"
    );
    let (events, _) = process_signal_props(&state, pid).await;
    let sent: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "signal_sent")
        .collect();
    assert_eq!(sent.len(), 2, "{events}");
    assert_eq!(sent[0]["signal"], "SIGUSR1", "{events}");
    assert!(sent[0]["tid"].is_null(), "{events}");
    assert_eq!(sent[1]["tid"].as_i64(), Some(pid), "{events}");
    assert_eq!(sent[1]["value"], 42, "{events}");
    tool(&state, "reset", json!({})).await;

    // raise(SIGTRAP) with a handler: reported as a signal and delivered; the int3
    // breakpoints around it still stop as breakpoints.
    let (state, pid) = signal_policy_target("debug-sigpol-trap", "trap").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bp_site" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGTRAP", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(pid),
        "{stop}"
    );
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("trap handled=1 code={}\n", libc::SI_TKILL),
        "{out}"
    );
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).ends_with("done\n"), "{out}");
}

// #489: a pass=false signal is dropped on resume; an explicit `continue {signal}` wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_pass_false_drops_unless_continue_says_deliver() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-nopass", "usr1").await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "pass": false }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    assert!(text(&sent["status"]).contains("dropped"), "{sent}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    // "deliver" overrides pass=false for this stop: the handler runs.
    let hit = tool(
        &state,
        "continue",
        json!({ "signal": "deliver", "timeout_ms": 20000 }),
    )
    .await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["signal_action"]["kind"], "signal_delivered", "{hit}");
    assert_eq!(hit["signal_action"]["signal"], "SIGUSR1", "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).starts_with("usr1 "), "{out}");
    // Without `signal` the policy drops it: the target waits on, never handling it.
    tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGUSR1", "tid": pid }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    let waited = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(waited["stop_reason"]["kind"], "timeout", "{waited}");
    assert!(waited.get("signal_action").is_none(), "{waited}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        text(&out["stdout"]["text"]).matches("usr1 ").count(),
        1,
        "{out}"
    );
    let (_, policy) = process_signal_props(&state, pid).await;
    assert_eq!(
        policy,
        json!({ "SIGUSR1": { "stop": true, "pass": false } })
    );
    tool(&state, "reset", json!({})).await;
}

// #489: `signal_policy` and `send_signal` refuse what they cannot do, before anything
// changes or is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_and_send_signal_validate_arguments() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-args", "usr1").await;
    for (name, args, needle) in [
        (
            "signal_policy",
            json!({ "signals": ["SIGKILL"], "stop": true }),
            "SIGKILL",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGSTOP"], "pass": true }),
            "SIGSTOP",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGNOPE"], "stop": true }),
            "SIGNOPE",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGUSR1"] }),
            "stop and/or pass",
        ),
        (
            "signal_policy",
            json!({ "stop": true }),
            "signals is required",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGSEGV"], "stop": false, "pass": false }),
            "forever",
        ),
        ("send_signal", json!({ "signal": "SIGSTOP" }), "stop"),
        ("send_signal", json!({ "signal": "SIGKILL" }), "reset"),
        (
            "send_signal",
            json!({ "signal": "SIGUSR1", "tid": 1 }),
            "list_threads",
        ),
        ("send_signal", json!({}), "signal required"),
    ] {
        let err = call_tool(name, args.clone(), &state)
            .await
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains(needle),
            "{name} {args}: {err:#}"
        );
    }
    // Nothing was changed or recorded.
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(read["changes"], json!({}), "{read}");
    let (events, _) = process_signal_props(&state, pid).await;
    assert!(events.is_null(), "{events}");
    // Nothing was sent: the target runs to its first `ready` and waits there.
    let waited = tool(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(waited["stop_reason"]["kind"], "timeout", "{waited}");
    tool(&state, "reset", json!({})).await;
}

/// Spins until `go`, then raises SIGTRAP; its handler prints `trap`.
const DETACH_TRAP_FIXTURE: &str = r#"#include <signal.h>
#include <unistd.h>
volatile int go;
static volatile sig_atomic_t traps;
static void on_trap(int sig) { (void)sig; traps++; }
int main(void) {
    signal(SIGTRAP, on_trap);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (!go)
        ;
    raise(SIGTRAP);
    if (traps && write(1, "trap\n", 5) != 5) return 1;
    for (;;)
        usleep(2000);
}
"#;

// #489: a program-raised SIGTRAP pending at `detach` is the target's: it goes with the
// detach (its handler runs), not dropped as the debugger's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_delivers_a_program_raised_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-program-trap", "dtrap", DETACH_TRAP_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "dtrap");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 10000 }), pid).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGTRAP", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["trap"]);
    target.runs_untraced();
}

/// #617 (tester): handlers count SIGUSR1 and SIGCHLD; `ready` is the breakpoint site.
const ADV617B: &str = r#"#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
static volatile sig_atomic_t usr1s, chlds;
static void on_usr1(int s) { (void)s; usr1s++; }
static void on_chld(int s) { (void)s; chlds++; }
__attribute__((noinline)) void ready(void) { __asm__ volatile("" ::: "memory"); }
int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    signal(SIGUSR1, on_usr1);
    signal(SIGCHLD, on_chld);
    ready();
    for (int i = 0; i < 300 && !usr1s; i++) usleep(1000);
    printf("usr1=%d chld=%d\n", (int)usr1s, (int)chlds);
    return 0;
}
"#;

// #617: a stop signal held by a breakpoint step-off while a pass-through signal
// (SIGCHLD) taken by the same step-off waits for the resume. `continue {signal}` acts on
// the reported signal (and `"deliver"` overrides its pass=false), and the pass-through
// signal is never lost: it is queued again. Also with pass=true and no `signal`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t617_deliver_after_step_off_with_quiet_signal_pending() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (action, pass, want, acted_on) in [
        ("deliver", false, "usr1=1 chld=1", Some("signal_delivered")),
        (
            "suppress",
            false,
            "usr1=0 chld=1",
            Some("signal_suppressed"),
        ),
        ("", true, "usr1=1 chld=1", None),
    ] {
        let name = format!("t617-wh-{action}-{pass}");
        let (state, _root) = pthread_state(&name, "advb", ADV617B).await;
        tool(&state, "launch", json!({ "binary": "advb" })).await;
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "pass": pass }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        tool(&state, "send_signal", json!({ "signal": "SIGCHLD" })).await;
        tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
        let r = cont(&state).await;
        assert_eq!(r["stop_reason"]["signal"], "SIGUSR1", "{r}");
        let mut args = json!({ "timeout_ms": 5000 });
        if !action.is_empty() {
            args["signal"] = json!(action);
        }
        let r = within(
            &state,
            std::time::Duration::from_secs(20),
            call_tool("continue", args, &state),
        )
        .await
        .expect("returned")
        .expect("continue");
        match acted_on {
            Some(kind) => {
                assert_eq!(r["signal_action"]["kind"], kind, "{r}");
                assert_eq!(r["signal_action"]["signal"], "SIGUSR1", "{r}");
            }
            None => assert!(r.get("signal_action").is_none(), "{r}"),
        }
        let o = tool(&state, "read_output", json!({})).await;
        let out = text(&o["stdout"]["text"]).to_string();
        tool(&state, "reset", json!({})).await;
        assert!(
            out.contains(want),
            "{action} pass={pass}: want {want}, got {out:?}"
        );
    }
}

/// `blocked`: raises SIGTRAP with it blocked (pending), calls `tick` three times, records
/// whether SIGTRAP is still pending and blocked, installs its handler again (a trap
/// that met the blocked SIGTRAP reset it) and unblocks it. `storm`: a POSIX timer sends
/// SIGTRAP every millisecond; `tick` (a 1-byte `push rbp` first) runs 100 times, then
/// the loop spins until the handler ran 200 times, then `finish`. Exits 42 when the
/// handler saw what it should.
const TRAP_657_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
volatile unsigned long ticks, c_trap, trap_code, bad_code, pend, blk, work, done;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void finish(void) { done = 1; }
static void on_trap(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    c_trap++;
    trap_code = (unsigned long)(long)si->si_code;
    if (si->si_code > 0) bad_code = trap_code;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "blocked";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_trap;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGTRAP, &sa, NULL);
    if (!strcmp(mode, "storm")) {
        struct sigevent sev;
        memset(&sev, 0, sizeof sev);
        sev.sigev_notify = SIGEV_SIGNAL;
        sev.sigev_signo = SIGTRAP;
        int id;
        if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &id)) return 8;
        struct itimerspec its;
        memset(&its, 0, sizeof its);
        its.it_value.tv_nsec = 1000000;
        its.it_interval.tv_nsec = 1000000;
        if (syscall(SYS_timer_settime, id, 0, &its, NULL)) return 9;
        for (int i = 0; i < 100; i++) {
            tick();
            for (int j = 0; j < 20000; j++) work++;
        }
        while (c_trap < 200) work++;
        syscall(SYS_timer_delete, id);
        finish();
        return trap_code == (unsigned long)(long)SI_TIMER && ticks == 100 && !bad_code ? 42 : 43;
    }
    sigset_t s, p, cur;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, NULL);
    raise(SIGTRAP);
    for (int i = 0; i < 3; i++) tick();
    sigpending(&p);
    sigprocmask(SIG_BLOCK, NULL, &cur);
    pend = sigismember(&p, SIGTRAP);
    blk = sigismember(&cur, SIGTRAP);
    sigaction(SIGTRAP, &sa, NULL);
    sigprocmask(SIG_UNBLOCK, &s, NULL);
    return c_trap == 1 && pend && blk ? 42 : 43;
}
"#;

// #657 (2): with the program's SIGTRAP blocked and pending, the kernel merges each int3
// hit into it (and unblocks it, resetting its handler): the stop reads as the program's
// SI_TKILL one past the site. Each hit is still the breakpoint's, rewound and counted;
// the program's SIGTRAP is not delivered by the resume (SIG_DFL would kill the target)
// but stays pending and blocked. Once the program unblocks it, it is its own signal,
// reported and delivered to its handler once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_pending_program_sigtrap_does_not_hide_breakpoint_hits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-657-blocked-trap", "t657", TRAP_657_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "t657", "args": ["blocked"] }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let tick = symbol_addr(&state, "tick").await;
    for i in 0..3 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "breakpoint", "hit {i}: {stop}");
        assert_eq!(r["breakpoint_id"], bp["id"], "hit {i}: {stop}");
        assert!(text(&r["note"]).contains("SIG_DFL"), "hit {i}: {stop}");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(tick), "hit {i}: rewound onto the site");
    }
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(
        (text(&r["kind"]), text(&r["signal"])),
        ("signal", "SIGTRAP"),
        "{stop}"
    );
    assert!(
        r["siginfo"]["code"].as_i64().is_some_and(|c| c <= 0),
        "{stop}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{stop}");
    assert_eq!(read_u64_at(&state, "ticks").await, 3);
    assert_eq!(read_u64_at(&state, "c_trap").await, 1);
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(3));
}

// #657 (3): `signal_policy` SIGTRAP `stop: false` lets a 1 ms timer's SIGTRAP storm
// (SI_TIMER) through to the handler without a stop, so `continue` makes progress; a
// breakpoint still stops, and the debugger's traps are never delivered. Each hit of a
// breakpoint on a 1-byte instruction (`push rbp`) is reported: the storm's SIGTRAP taken
// one past the site, where its step-off left the thread, passes through (#661 B1). The
// handler never sees a debugger trap's si_code (a step-off's `TRAP_TRACE`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigtrap_storm_passes_through_with_stop_false() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-657-trap-storm", "t657", TRAP_657_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "t657", "args": ["storm"] }),
    )
    .await;
    let policy = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP"], "stop": false }),
    )
    .await;
    assert_eq!(
        policy["changes"],
        json!({ "SIGTRAP": { "stop": false, "pass": true } }),
        "{policy}"
    );
    let bt = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    for i in 0..100 {
        let stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", json!({ "timeout_ms": 30000 })),
        )
        .await
        .expect("continue returned");
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "breakpoint", "tick hit {i}: {stop}");
        assert_eq!(r["breakpoint_id"], bt["id"], "tick hit {i}: {stop}");
    }
    tool(&state, "remove_breakpoint", json!({ "id": bt["id"] })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = within(
        &state,
        std::time::Duration::from_secs(60),
        tool(&state, "continue", json!({ "timeout_ms": 30000 })),
    )
    .await
    .expect("continue returned");
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    assert!(read_u64_at(&state, "c_trap").await >= 200);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "SI_TIMER: {stop}");
}

/// Continue until the target is exiting (at most `n` times): each stop as
/// `kind:signal:breakpoint_id`, and the last stop.
async fn stops_to_exit(state: &Arc<Mutex<AppState>>, n: usize) -> (Vec<String>, Value) {
    let mut seen = Vec::new();
    let mut stop = Value::Null;
    for _ in 0..n {
        stop = cont(state).await;
        let r = &stop["stop_reason"];
        seen.push(format!(
            "{}:{}:{}",
            text(&r["kind"]),
            text(&r["signal"]),
            r["breakpoint_id"]
        ));
        if r["kind"] == "exiting" || r["kind"] == "exited" {
            break;
        }
    }
    (seen, stop)
}

/// `tick1` starts with a 1-byte `nop`: its step-off leaves the thread one past the site.
/// Called once with SIGTRAP unblocked, then twice with it blocked and raised (pending).
const ONE_BYTE_657_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
volatile unsigned long ticks, pend, blk;
__asm__(".text\n.globl tick1\n.type tick1,@function\ntick1:\n nop\n lock incq ticks(%rip)\n ret\n.size tick1,.-tick1\n");
void tick1(void);
int main(void) {
    tick1();
    sigset_t s, p, cur;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, 0);
    raise(SIGTRAP);
    tick1();
    tick1();
    sigpending(&p);
    sigprocmask(SIG_BLOCK, 0, &cur);
    pend = sigismember(&p, SIGTRAP);
    blk = sigismember(&cur, SIGTRAP);
    return ticks == 3 && pend && blk ? 42 : 43;
}
"#;

/// `continue` stops one past the breakpoint `bp` on 1-byte `site` with an ambiguous
/// SIGTRAP that met SIGTRAP reset by the kernel (#661, #665), not rewound; resolved as its
/// `note` says (`set_regs rip=site`, `continue {signal: "suppress"}`), `bp` reports the hit.
async fn resolve_ambiguous_merge_as_hit(
    state: &Arc<Mutex<AppState>>,
    site: u64,
    bp: &Value,
    i: usize,
) {
    let stop = cont(state).await;
    let r = &stop["stop_reason"];
    assert_eq!(
        (text(&r["kind"]), text(&r["signal"])),
        ("signal", "SIGTRAP"),
        "merge {i}: {stop}"
    );
    let note = text(&r["note"]);
    assert!(note.contains("cannot tell"), "merge {i}: {stop}");
    assert!(note.contains("blocks SIGTRAP again"), "merge {i}: {stop}");
    let rip = tool(state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(site + 1), "merge {i}: not rewound: {stop}");
    tool(state, "set_regs", json!({ "regs": { "rip": site } })).await;
    let stop = within(
        state,
        std::time::Duration::from_secs(20),
        tool(state, "continue", json!({ "signal": "suppress" })),
    )
    .await
    .expect("continue returned");
    assert_eq!(
        stop["stop_reason"]["breakpoint_id"], *bp,
        "merge {i}: {stop}"
    );
}

// #661: the second hit merges into the program's blocked SIGTRAP one past the 1-byte
// `nop` site, the RIP the previous continue resumed from with SIGTRAP unblocked. Nothing
// proves it a hit (a handler's return lands there too), so it is reported as the
// program's SIGTRAP, not rewound, with a `note`. Resolved as the note says (RIP back on
// the site, the signal suppressed), the breakpoint reports the hit and the target runs
// on. The kernel had reset SIGTRAP: Petard blocks it again and gives the program its
// SIGTRAP back, blocked and pending (#665), so the third hit merges into it too and is
// resolved the same way: three hits, `tick1` run three times, and the target exits 42
// (it used to see SIGTRAP neither pending nor blocked, and exit 43).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unprovable_merge_one_past_a_one_byte_site_is_reported_with_a_note() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-661-one-byte", "t661a", ONE_BYTE_657_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "t661a" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick1" })).await;
    let site = symbol_addr(&state, "tick1").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    for i in 0..2 {
        resolve_ambiguous_merge_as_hit(&state, site, &bp["id"], i).await;
    }
    let (seen, stop) = stops_to_exit(&state, 8).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "ticks").await, 3, "{seen:?}");
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(3), "{seen:?}");
}

/// `tf` (`push rbx`) entered through `ttc`, a tail call (`jmp tf`), from `tw`, which
/// leaves rbx equal to the return address of its `call ttc` and, in the slot above it,
/// one of a (never run) direct `call tf`. Called once with SIGTRAP blocked and pending.
const TAIL_CALL_PROGRAM_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
volatile unsigned long ticks, pend, blk;
__asm__(".text\n"
        ".globl tf\n.type tf,@function\ntf:\n push %rbx\n lock incq ticks(%rip)\n pop %rbx\n ret\n.size tf,.-tf\n"
        ".globl ttc\n.type ttc,@function\nttc:\n jmp tf\n.size ttc,.-ttc\n"
        ".globl tw\n.type tw,@function\ntw:\n push %rbx\n lea 2f(%rip), %rax\n push %rax\n"
        " lea 1f(%rip), %rbx\n call ttc\n1:\n pop %rax\n pop %rbx\n ret\n call tf\n2:\n ud2\n"
        ".size tw,.-tw\n");
void tw(void);
int main(void) {
    sigset_t s, p, cur;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, 0);
    raise(SIGTRAP);
    tw();
    sigpending(&p);
    sigprocmask(SIG_BLOCK, 0, &cur);
    pend = sigismember(&p, SIGTRAP);
    blk = sigismember(&cur, SIGTRAP);
    return ticks == 1 && pend && blk ? 42 : 43;
}
"#;

// #674: the hit at `tf`'s entry push merges into the program's blocked SIGTRAP. `tf` was
// entered by a tail call, so `[rsp]` is the return address of a call of `ttc`, which rbx
// equals, and the slot above is one of a direct call of `tf`: what the push leaves once
// it has run. That a call of another function is on top proves nothing either way (it
// used to prove the push had run: the hit was delivered as the program's SIG_DFL
// SIGTRAP, ending the target). Ambiguous, resolved as a hit, the target exits 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tail_called_entry_hit_is_never_the_programs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-674-tail-program", "t674p", TAIL_CALL_PROGRAM_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "t674p" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tf" })).await;
    let site = symbol_addr(&state, "tf").await;
    resolve_ambiguous_merge_as_hit(&state, site, &bp["id"], 0).await;
    let (seen, stop) = stops_to_exit(&state, 8).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "ticks").await, 1, "{seen:?}");
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(1), "{seen:?}");
}

/// A process-directed SIGTRAP (`kill`) pending and blocked while `tick` runs three times.
const PROC_TRAP_657_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <unistd.h>
volatile unsigned long ticks, pend, blk;
__attribute__((noinline)) void tick(void) { ticks++; }
int main(void) {
    sigset_t s, p, cur;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, 0);
    kill(getpid(), SIGTRAP);
    for (int i = 0; i < 3; i++) tick();
    sigpending(&p);
    sigprocmask(SIG_BLOCK, 0, &cur);
    pend = sigismember(&p, SIGTRAP);
    blk = sigismember(&cur, SIGTRAP);
    return ticks == 3 && pend && blk ? 42 : 43;
}
"#;

// #661 N1: an int3 does not merge into a SIGTRAP pending for the process, but its
// `force_sig` still unblocks SIGTRAP and resets it to SIG_DFL. Each hit is reported
// and SIGTRAP is blocked again at once, so neither the step-off nor the continue takes
// the program's SIGTRAP (SIG_DFL would kill the target).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_directed_blocked_sigtrap_stays_blocked_past_hits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-661-proc-trap", "t661b", PROC_TRAP_657_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "t661b" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let (seen, stop) = stops_to_exit(&state, 8).await;
    let want = format!("breakpoint:SIGTRAP:{}", bp["id"]);
    assert_eq!(
        seen.iter().filter(|s| **s == want).count(),
        3,
        "{seen:?} {stop}"
    );
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
}

/// `tick` (1-byte `push rbp` first) runs twice. The SIGUSR1 handler, with SIGTRAP in its
/// `sa_mask`, raises SIGTRAP: it is delivered as the handler returns, at the RIP the
/// handler interrupted. With `h`, a SIGTRAP handler counts it; with `spin`, the SIGUSR1
/// handler then spins (so a `continue` timeout stops the thread inside it).
const USR1_RAISES_661_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
volatile unsigned long ticks, c_trap, c_usr1, spin, spins;
__attribute__((noinline)) void tick(void) { ticks++; }
static void on_trap(int s) { (void)s; c_trap++; }
__attribute__((noinline)) void on_usr1(int s) {
    (void)s;
    c_usr1++;
    raise(SIGTRAP);
    for (spin = 0; spin < spins; spin++) ;
}
int main(int argc, char **argv) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    int handled = argc > 1 && strchr(argv[1], 'h');
    if (argc > 1 && strstr(argv[1], "spin")) spins = 1500000000UL;
    if (handled) {
        sa.sa_handler = on_trap;
        sigaction(SIGTRAP, &sa, 0);
    }
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigaddset(&sa.sa_mask, SIGTRAP);
    sigaction(SIGUSR1, &sa, 0);
    tick();
    tick();
    return ticks == 2 && c_trap == (handled ? 1 : 0) ? 42 : 43;
}
"#;

// #661 B4: at the `tick` hit, SIGUSR1 is sent and passed (stop: false); the continue's
// step-off leaves the thread one past the 1-byte site, and the handler's SIGTRAP (SIG_DFL,
// `stop: false, pass: false`) lands there, at the RIP the continue resumed from. `push
// rbp` ran: it is the program's, dropped. Never rewound onto the site (which would run
// `push rbp` twice and crash the target).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_sigtrap_at_the_resume_rip_past_a_site_is_not_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-661-b4", "t661c", USR1_RAISES_661_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "t661c", "args": ["d"] }),
    )
    .await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP"], "stop": false, "pass": false }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    let (seen, stop) = stops_to_exit(&state, 8).await;
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(2), "{seen:?}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
}

// #661 B3: as above with a SIGTRAP handler, and a `continue` timeout stopping the thread
// inside the SIGUSR1 handler, so the next resume is from there. The handler's SIGTRAP
// lands one past `tick`'s site as it returns (`push rbp` ran), neither at `tick`'s entry
// nor at the resume RIP: the program's, reported (or passed with `stop: false`) and
// delivered to its handler once. Never rewound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_sigtrap_past_a_site_after_a_handler_returns_is_not_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for trap_stop in [true, false] {
        let (state, _root) = pthread_state(
            &format!("debug-661-b3-{trap_stop}"),
            "t661d",
            USR1_RAISES_661_FIXTURE,
        )
        .await;
        tool(
            &state,
            "launch",
            json!({ "binary": "t661d", "args": ["h-spin"] }),
        )
        .await;
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "stop": false }),
        )
        .await;
        if !trap_stop {
            tool(
                &state,
                "signal_policy",
                json!({ "signals": ["SIGTRAP"], "stop": false }),
            )
            .await;
        }
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
        tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
        let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "{trap_stop}: {stop}"
        );
        let (seen, stop) = stops_to_exit(&state, 8).await;
        let hits = state
            .lock()
            .await
            .session
            .hit_count(bp["id"].as_u64().unwrap());
        assert_eq!(hits, Some(2), "{trap_stop}: {seen:?}");
        assert_eq!(
            stop["stop_reason"]["exit_code"], 42,
            "{trap_stop}: {seen:?} {stop}"
        );
    }
}

/// `f15` saves `r14`, then `rbp` (a prologue's second push, `f15+2`), and is called with
/// `r14 == rbp`: before that push runs, the top of the stack already equals `rbp`. Called
/// once with SIGTRAP unblocked, then twice with it blocked and raised (pending).
const PUSH_RBP_MID_PROLOGUE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
volatile unsigned long ticks, pend, blk;
__asm__(".text\n.globl f15\n.type f15,@function\nf15:\n push %r14\n push %rbp\n lock incq ticks(%rip)\n pop %rbp\n pop %r14\n ret\n.size f15,.-f15\n");
void f15(void);
__attribute__((noinline)) static void call_f15(void) {
    __asm__ volatile("mov %%rbp, %%r14\n call f15" ::: "r14", "memory");
}
int main(void) {
    call_f15();
    sigset_t s, p, cur;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, 0);
    raise(SIGTRAP);
    call_f15();
    call_f15();
    sigpending(&p);
    sigprocmask(SIG_BLOCK, 0, &cur);
    pend = sigismember(&p, SIGTRAP);
    blk = sigismember(&cur, SIGTRAP);
    return ticks == 3 && pend && blk ? 42 : 43;
}
"#;

// #665 N9: hits 2 and 3 of a breakpoint on the `push rbp` at `f15+2` merge into the
// program's blocked, pending SIGTRAP. `[rsp] == rbp` there proves nothing (the push has
// not run; the top of the stack is the saved `r14`): only at a function's entry is the
// top known to be the return address. Each is reported as an ambiguous SIGTRAP with a
// `note`, never as the program's own (whose delivery at SIG_DFL killed the target).
// Resolved as the note says, SIGTRAP is blocked again and the program's SIGTRAP given
// back (N10): three hits, and the target ends 42 with it still pending and blocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_rbp_mid_prologue_with_rbp_on_top_of_the_stack_is_ambiguous() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-665-mid-prologue",
        "t665a",
        PUSH_RBP_MID_PROLOGUE_FIXTURE,
    )
    .await;
    tool(&state, "launch", json!({ "binary": "t665a" })).await;
    let site = symbol_addr(&state, "f15").await + 2;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": site })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    for i in 0..2 {
        resolve_ambiguous_merge_as_hit(&state, site, &bp["id"], i).await;
    }
    let (seen, stop) = stops_to_exit(&state, 8).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "ticks").await, 3, "{seen:?}");
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(3), "{seen:?}");
}

/// A thread-directed SIGTRAP timer every 200 us while `tickb` (`push rbx` first) and
/// `tickc` (`endbr64`, then `push rbp`) run 40 times each; the handler counts. Exits 42
/// when both ran 40 times and the handler never saw a debugger trap's si_code.
///
/// The storm is bounded (#749, as #745 bounded the loop-head one): it is armed again
/// before each pass, and after `STORM_TRAPS` SIGTRAPs the handler holds it off for
/// `STORM_GAP_NS`, then the next burst starts. Unbounded, a period shorter than the
/// tracer's round trip for one pass-through SIGTRAP (on one CPU) starved the program
/// (up to 27 s a run). Pass `QUIET_AT` is quiet: `quiet` is 1, the timer is off and no
/// SIGTRAP is pending when `tickb` is called, so a test can send one of its own past
/// each entry push and know it is the only one.
const ENTRY_PUSH_STORM_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
volatile unsigned long ticks, c_trap, bad_code, work, trap_left, quiet;
static int storm_id;
#define STORM_TRAPS 4
#define STORM_GAP_NS 250000
#define QUIET_AT 20
__asm__(".text\n.globl tickb\n.type tickb,@function\ntickb:\n push %rbx\n lock incq ticks(%rip)\n pop %rbx\n ret\n.size tickb,.-tickb\n"
        ".globl tickc\n.type tickc,@function\ntickc:\n endbr64\n push %rbp\n lock incq ticks(%rip)\n pop %rbp\n ret\n.size tickc,.-tickc\n");
void tickb(void);
void tickc(void);
static int storm_after(long first_ns) {
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = first_ns;
    its.it_interval.tv_nsec = first_ns ? 200000 : 0;
    return (int)syscall(SYS_timer_settime, storm_id, 0, &its, NULL);
}
static void on_trap(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    c_trap++;
    if (si->si_code > 0) bad_code = (unsigned long)si->si_code;
    if (trap_left && !--trap_left) {
        trap_left = STORM_TRAPS;
        storm_after(STORM_GAP_NS);
    }
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_trap;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGTRAP, &sa, NULL);
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = SIGTRAP;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &storm_id)) return 8;
    for (int i = 0; i < 40; i++) {
        quiet = i == QUIET_AT;
        if (quiet) {
            /* No burst re-arms the timer once it is off; each syscall's return takes a
               SIGTRAP still pending, until none is. */
            trap_left = 0;
            if (storm_after(0)) return 9;
            sigset_t p;
            do sigpending(&p); while (sigismember(&p, SIGTRAP));
        } else {
            trap_left = STORM_TRAPS;
            if (storm_after(200000)) return 9;
        }
        tickb();
        tickc();
        for (int j = 0; j < 100000; j++) work++;
    }
    syscall(SYS_timer_delete, storm_id);
    return bad_code ? 43 : (ticks == 80 ? 42 : 44);
}
"#;

// #665 N8: under a thread-directed SIGTRAP storm with SIGTRAP `stop: false`, a 1-byte
// `push rbx`, or a `push rbp` after `endbr64`, at a function's entry proves each sent
// SIGTRAP one past it: the program's (the push ran: passed through without a stop) or a
// merged hit (the return address still on top: rewound). No ambiguous stop, no hit lost
// (nor reported twice after a step-off the storm outlasted, #693).
//
// The bounded storm (#749) meets a thread one past a push only by chance, so in the
// fixture's quiet pass each resume one past a push (after its hit's step-off) meets one
// SIGTRAP sent as the timer sends it, after the debugger read SIGTRAP's state for the
// resume (`signals::SIGTRAP_AT_RESUME_PC_FOR_TEST`): the push has run and nothing else is
// pending, so only the proof from the stack tells it is the program's. The next stop must
// be the next hit, that SIGTRAP passed through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigtrap_storm_past_entry_pushes_is_never_ambiguous() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-665-entry-push-storm",
        "t665b",
        ENTRY_PUSH_STORM_FIXTURE,
    )
    .await;
    let pid = tool(&state, "launch", json!({ "binary": "t665b" })).await["pid"]
        .as_i64()
        .unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP"], "stop": false }),
    )
    .await;
    let bb = tool(&state, "set_breakpoint", json!({ "addr": "tickb" })).await;
    let tickc = symbol_addr(&state, "tickc").await;
    let bc = tool(&state, "set_breakpoint", json!({ "addr": tickc + 4 })).await;
    let (mut hits_b, mut hits_c, mut unfinished, mut other) = (0, 0, 0, Vec::new());
    // The pc one past the push a quiet pass's next resume is sent a SIGTRAP at, and the
    // pushes that got one.
    let (mut send_at, mut sent) = (None::<u64>, Vec::new());
    let mut stop = Value::Null;
    for _ in 0..400 {
        let armed = send_at.map(|pc| (pc, SigtrapAtResumePc::set(pc, pid)));
        stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", json!({ "timeout_ms": 30000 })),
        )
        .await
        .expect("continue returned");
        let r = &stop["stop_reason"];
        if let Some((pc, armed)) = armed {
            let log = armed.take_log();
            drop(armed);
            let next = if pc == tickc + 5 { &bb } else { &bc };
            assert!(
                log.iter().any(|l| l.contains("queued a SIGTRAP"))
                    && r["breakpoint_id"] == next["id"],
                "the SIGTRAP sent one past the push at {:#x} is not passed through to the \
                 next hit; resumes: {log:?}: {stop}",
                pc - 1
            );
            sent.push(pc - 1);
        }
        send_at = None;
        if r["kind"] == "exiting" || r["kind"] == "exited" {
            break;
        }
        if r["breakpoint_id"] == bb["id"] {
            hits_b += 1;
            if read_u64_at(&state, "quiet").await == 1 {
                send_at = bb["addr"].as_u64().map(|a| a + 1);
            }
        } else if r["breakpoint_id"] == bc["id"] {
            hits_c += 1;
            if read_u64_at(&state, "quiet").await == 1 {
                send_at = Some(tickc + 5);
            }
        } else if unfinished_step_off(r) {
            // The storm outlasted a step-off's retries (#693): its handler takes no
            // SIGTRAP while they run, so nothing bounds the storm then. Stepped off again
            // by the next `continue`; the hit is not reported twice.
            unfinished += 1;
        } else {
            other.push(r.to_string());
        }
    }
    assert!(other.is_empty(), "no other stop: {other:?}");
    assert_eq!((hits_b, hits_c), (40, 40), "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{stop}");
    let traps = read_u64_at(&state, "c_trap").await;
    eprintln!(
        "entry pushes: {hits_b} + {hits_c} hits, {unfinished} unfinished step-offs, \
         SIGTRAPs sent past {sent:x?}, {traps} SIGTRAPs handled"
    );
    let tickb = bb["addr"].as_u64().expect("tickb");
    assert_eq!(
        sent,
        [tickb, tickc + 4],
        "a SIGTRAP sent past each push: {stop}"
    );
}

/// A stop reported in place of a step-off that a signal storm kept from running its
/// instruction (#693): the breakpoint stays lifted, and `continue` steps off again.
fn unfinished_step_off(r: &Value) -> bool {
    r["kind"] == "signal" && text(&r["note"]).contains("step-off of breakpoint")
}

/// The thread-directed 200 us SIGTRAP timer of `ENTRY_PUSH_STORM_FIXTURE`, a handler
/// counting, around `body`, which calls a function with a breakpoint on its entry five
/// times. Exits 42 when all five calls returned.
///
/// The storm is bounded (#742, as #725 and #732 bounded their ITIMER_REAL storms): it is
/// armed again before each `body`, and after `STORM_TRAPS` SIGTRAPs the handler holds
/// it off for `STORM_GAP_NS`, then the next burst starts. Unbounded, a period shorter
/// than the tracer's round trip for one pass-through SIGTRAP (on one CPU) starves the
/// program: the next SIGTRAP is pending again when the handler returns, and `body` never
/// runs. A burst rather than a one-off bound per call keeps SIGTRAPs coming through each
/// whole call of the function, a second one in the same `body` (`k`'s sibling call)
/// included, and the timer is never off, so a thread stopped at a hit always has a
/// SIGTRAP pending within a gap. `c_trap` counts every SIGTRAP the handler took. A test
/// can quiet the storm for a moment: with `storm_hold` set, the next SIGTRAP's handler
/// disarms the timer and sets `storm_off` (until the next `body` arms it again).
fn loop_head_storm_fixture(prelude: &str, body: &str) -> String {
    format!(
        r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
volatile unsigned long c_trap, calls, trap_left, storm_hold, storm_off;
static int storm_id;
#define STORM_TRAPS 4
#define STORM_GAP_NS 250000
{prelude}
static int storm_after(long first_ns) {{
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = first_ns;
    its.it_interval.tv_nsec = 200000;
    return (int)syscall(SYS_timer_settime, storm_id, 0, &its, NULL);
}}
static void on_trap(int s, siginfo_t *si, void *u) {{
    (void)s; (void)si; (void)u;
    c_trap++;
    if (storm_hold) {{
        struct itimerspec off;
        memset(&off, 0, sizeof off);
        syscall(SYS_timer_settime, storm_id, 0, &off, NULL);
        storm_off = 1;
        return;
    }}
    if (trap_left && !--trap_left) {{
        trap_left = STORM_TRAPS;
        storm_after(STORM_GAP_NS);
    }}
}}
static int storm(void) {{
    storm_off = 0;
    trap_left = STORM_TRAPS;
    return storm_after(200000);
}}
int main(void) {{
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_trap;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGTRAP, &sa, NULL);
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = SIGTRAP;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &storm_id)) return 8;
    for (int i = 0; i < 5; i++) {{
        if (storm()) return 9;
        {body}
    }}
    syscall(SYS_timer_delete, storm_id);
    return calls == 5 ? 42 : 43;
}}
"#
    )
}

/// `f16`: `push rbx`, then a loop whose head is `f16+1`, counting rbx up to rdi. Called
/// past the red zone with rsp aligned as the ABI calls a function.
const LOOP_HEAD_ASM_PRELUDE: &str = r#"__asm__(".text\n.globl f16\n.type f16,@function\nf16:\n push %rbx\n1:\n add $1, %rbx\n cmp %rdi, %rbx\n jb 1b\n pop %rbx\n ret\n.size f16,.-f16\n");
void f16(unsigned long n);
__attribute__((noinline)) static void call_f16(unsigned long n) {
    __asm__ volatile("xor %%ebx, %%ebx\n mov %0, %%rdi\n push %%rbp\n mov %%rsp, %%rbp\n sub $128, %%rsp\n and $-16, %%rsp\n call f16\n mov %%rbp, %%rsp\n pop %%rbp" :: "r"(n) : "rbx", "rdi", "memory", "cc");
    calls++;
}"#;

/// `f` at -O1: gcc emits `push rbx` (or `push rbp`), then the loop head `call g` at f+1.
const LOOP_HEAD_O1_PRELUDE: &str = r#"volatile unsigned long sink;
volatile long cnt;
__attribute__((noinline)) long g(void) { return --cnt > 0 ? cnt : 0; }
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void f(void) { long x; do { x = g(); h(x); } while (x); }"#;

// #674: a function's entry `push rbx` whose next instruction is a loop head. Once the
// push has run, the loop changes rbx, so a storm SIGTRAP taken at the loop head finds
// `[rsp]` (rbx as pushed) unequal to rbx: no proof the push has not run (the top of the
// stack is no return address). It is reported as ambiguous, never rewound onto the push
// (which ran it twice and corrupted the stack): one hit per call, and the target ends 42.
// Each ambiguous stop is the program's here, so `continue` delivers it to its handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_storm_at_a_loop_head_after_an_entry_push_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    loop_head_storm("asm", "f16", LOOP_HEAD_ASM_PRELUDE, "call_f16(2000000UL);").await;
}

// #674: as above, from C at -O1 (`push rbx; 1: call g; ...; jne 1b`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_storm_at_an_o1_loop_head_after_an_entry_push_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    loop_head_storm(
        "o1",
        "f",
        LOOP_HEAD_O1_PRELUDE,
        "cnt = 1000000; f(); calls++;",
    )
    .await;
}

/// `LOOP_HEAD_O1_PRELUDE`'s `f`, called by `gtrace` through a function pointer; `gtrace`
/// keeps its own return address (right after an indirect `call`) in rbx across the call.
const SAVED_RETURN_ADDRESS_PRELUDE: &str = r#"volatile unsigned long sink;
void *volatile sinkp;
volatile long cnt;
__attribute__((noinline)) long g(void) { return --cnt > 0 ? cnt : 0; }
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void f(void) { long x; do { x = g(); h(x); } while (x); }
__attribute__((noinline, optimize("O1"))) void gtrace(void) { void *ra = __builtin_return_address(0); f(); sinkp = ra; calls++; }
void (*volatile gp)(void) = gtrace;"#;

// #674: as above, with the rbx that `f`'s entry push saves being a return address (after
// an indirect call), which a top-of-stack check alone takes for the push not having run.
// The slot above it (`f`'s own return address) shows the push has run: never a hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_register_holding_a_return_address_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    loop_head_storm(
        "saved-ra",
        "f",
        SAVED_RETURN_ADDRESS_PRELUDE,
        "cnt = 1000000; gp();",
    )
    .await;
}

/// `SAVED_RETURN_ADDRESS_PRELUDE` with `gtrace` reaching `f` through `tc`, a tail call
/// (`jmp f`): written as gcc -O2 emits it (`asm`), or left to gcc's sibling-call
/// optimization.
fn tail_call_prelude(asm: bool) -> String {
    let tc = if asm {
        r#"__asm__(".text\n.globl tc\n.type tc,@function\ntc:\n jmp f\n.size tc,.-tc\n");
void tc(void);"#
    } else {
        r#"__attribute__((noinline, optimize("O1", "optimize-sibling-calls"))) void tc(void) { f(); }"#
    };
    format!(
        r#"volatile unsigned long sink;
void *volatile sinkp;
volatile long cnt;
__attribute__((noinline)) long g(void) {{ return --cnt > 0 ? cnt : 0; }}
__attribute__((noinline)) void h(long x) {{ sink += x; }}
__attribute__((noinline, optimize("O1"))) void f(void) {{ long x; do {{ x = g(); h(x); }} while (x); }}
{tc}
__attribute__((noinline, optimize("O1"))) void gtrace(void) {{ void *ra = __builtin_return_address(0); tc(); sinkp = ra; calls++; }}
void (*volatile gp)(void) = gtrace;"#
    )
}

// #674: as above with `f` entered by a tail call. Once the push has run, the top of the
// stack is a return address after an indirect call and the slot above it one after a
// call of `tc`, neither of them a direct call of `f`: never a hit. No return address
// proves a hit either, so a hit merged with a storm SIGTRAP is an ambiguous stop too,
// resolved as the note says (the push has not run: rsp is still 8 mod 16).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tail_called_entry_push_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let prelude = tail_call_prelude(true);
    loop_head_storm_resolving("tail-asm", "f", &prelude, "cnt = 1000000; gp();", true, 1).await;
}

// #674: as above, the tail call from gcc's sibling-call optimization.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sibling_called_entry_push_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let prelude = tail_call_prelude(false);
    loop_head_storm_resolving("tail-c", "f", &prelude, "cnt = 1000000; gp();", true, 1).await;
}

/// `f` (-O1: `push rbx`, the loop head at f+1) returns its own return address. `k` keeps
/// what its direct `call f` returns, the address right after that call, live in rbx,
/// then reaches `f` again through `tc`, a sibling call (`jmp f`): two calls of `f` per
/// `k`. `RA_OFFSET` is added to the address `k` keeps.
const SAVED_DIRECT_RETURN_PRELUDE: &str = r#"volatile unsigned long sink;
void *volatile sinkp;
volatile long cnt;
__attribute__((noinline)) long g(void) { return --cnt > 0 ? cnt : 0; }
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void *f(void) { long x; do { x = g(); h(x); } while (x); return __builtin_return_address(0); }
__attribute__((noinline, optimize("O1", "optimize-sibling-calls"))) void tc(void) { f(); }
__attribute__((noinline, optimize("O1"))) void k(void) { char *ra = (char *)f() + RA_OFFSET; cnt = 1000000; tc(); sinkp = ra; calls++; }"#;

// #674: in the tail-called `f`, once its push has run, `[rsp]` is the saved rbx: the
// return address of `k`'s direct `call f`. The slot above is `f`'s own return address,
// after the `call tc` of another function. That pair, a direct call of `f` on top and a
// call of another function above, is also what a hit leaves at an entry reached by a
// direct call whose caller's slot holds a return address: it proves nothing, never a
// hit (it was one: the push ran twice and the target died of SIGSEGV). Ambiguous,
// resolved as a hit only where the push has not run: ten hits, exit 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_direct_return_address_under_a_tail_call_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let prelude = format!("#define RA_OFFSET 0\n{SAVED_DIRECT_RETURN_PRELUDE}");
    loop_head_storm_resolving("ra-tail", "f", &prelude, "cnt = 1000000; k();", true, 2).await;
}

// #674: control for the above, rbx one byte past that return address (no return address
// at all): ten hits, exit 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_non_return_address_under_a_tail_call_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let prelude = format!("#define RA_OFFSET 1\n{SAVED_DIRECT_RETURN_PRELUDE}");
    loop_head_storm_resolving("ra-tail-1", "f", &prelude, "cnt = 1000000; k();", true, 2).await;
}

/// Tests only: the step-off's retry cap forced to `n` passes until dropped (#693).
struct StepOffCap;

impl StepOffCap {
    fn set(n: usize) -> Self {
        crate::debug::STEP_OFF_PASSES_FOR_TEST.store(n, std::sync::atomic::Ordering::SeqCst);
        StepOffCap
    }
}

impl Drop for StepOffCap {
    fn drop(&mut self) {
        crate::debug::STEP_OFF_PASSES_FOR_TEST.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Tests only: the next `n` step-off retries wait for a SIGTRAP to be pending before
/// their step (#729), until dropped.
struct RetriesAwaitingSigtrap;

impl RetriesAwaitingSigtrap {
    fn set(n: usize) -> Self {
        crate::debug::STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST
            .store(n, std::sync::atomic::Ordering::SeqCst);
        RetriesAwaitingSigtrap
    }
}

impl Drop for RetriesAwaitingSigtrap {
    fn drop(&mut self) {
        crate::debug::STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Wait up to 10 s for SIGTRAP to be pending on thread `tid` (`SigPnd`).
fn wait_thread_sigtrap_pending(tid: i64) {
    let bit = 1u64 << (libc::SIGTRAP - 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pending = proc_status(tid, "SigPnd:")
            .and_then(|m| u64::from_str_radix(&m, 16).ok())
            .unwrap_or(0);
        if pending & bit != 0 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "SIGTRAP never pending on {tid}"
        );
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
}

/// How many of the latest stops `storm_with_unfinished_step_offs` reports with an
/// unexpected one.
const RECENT_STOPS: usize = 20;

/// An unexpected stop of `storm_with_unfinished_step_offs`, with what #812 needs to tell
/// how the thread got there: the stops before it (oldest first, this one last; each
/// ambiguous one with its rsp and whether the test rewound it as a hit), the
/// stopped thread's rip, rsp and the two words at rsp, and `f`'s breakpoint address.
/// Read while the thread is still stopped, before the next `continue` delivers the signal.
async fn unexpected_stop_report(
    state: &Arc<Mutex<AppState>>,
    bp: &Value,
    reason: &Value,
    recent: &std::collections::VecDeque<String>,
) -> String {
    // `call_tool`, not `tool`: a failed read (no target, a target gone, an unreadable
    // stack) goes into the report instead of panicking over the stop it is reporting.
    let hex = |v: Option<u64>| v.map_or_else(|| "?".to_string(), |v| format!("{v:#x}"));
    let (rip, rsp, stack) = match call_tool("get_regs", json!({}), state).await {
        Err(e) => (None, None, format!("get_regs failed: {e:#}")),
        Ok(regs) => {
            let (rip, rsp) = (regs["regs"]["rip"].as_u64(), regs["regs"]["rsp"].as_u64());
            let stack = match rsp {
                None => format!("no rsp: {regs}"),
                Some(sp) => {
                    let args = json!({ "addr": sp, "len": 16 });
                    match call_tool("read_memory", args, state).await {
                        Err(e) => format!("[rsp] unreadable: {e:#}"),
                        Ok(read) => match hex::decode(text(&read["data_hex"])) {
                            Ok(b) if b.len() == 16 => {
                                let word =
                                    |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
                                format!("[rsp] {:#x}, [rsp+8] {:#x}", word(0), word(8))
                            }
                            _ => format!("[rsp] unreadable: {read}"),
                        },
                    }
                }
            };
            (rip, rsp, stack)
        }
    };
    let mut report = format!(
        "unexpected stop {reason}\n  rip {}, rsp {}, {stack}; f's breakpoint at {}\n  \
         last {} stops, oldest first:",
        hex(rip),
        hex(rsp),
        hex(bp["addr"].as_u64()),
        recent.len(),
    );
    for (i, r) in recent.iter().enumerate() {
        report.push_str(&format!("\n  {i:2}: {r}"));
    }
    report
}

// #812: the unexpected-stop report keeps the stop and the stops before it when the
// thread's registers cannot be read (here: no target at all) instead of panicking with
// the read's error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_unexpected_stop_report_survives_a_failed_register_read() {
    let base = scratch("debug-812-report-no-target");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let state = registered_state(&base, &root).await;
    let reason = json!({ "kind": "signal", "signal": "SIGSEGV", "pc_hex": "0x7fffffffe4e8" });
    let earlier = json!({ "kind": "breakpoint", "breakpoint_id": 1 }).to_string();
    let recent = std::collections::VecDeque::from(vec![earlier.clone(), reason.to_string()]);
    let report = unexpected_stop_report(&state, &json!({ "addr": 0x1234 }), &reason, &recent).await;
    assert!(
        report.starts_with(&format!("unexpected stop {reason}")),
        "{report}"
    );
    assert!(report.contains("get_regs failed: "), "{report}");
    assert!(report.contains("f's breakpoint at 0x1234"), "{report}");
    assert!(report.contains("last 2 stops, oldest first:"), "{report}");
    assert!(report.contains(&format!("\n   0: {earlier}")), "{report}");
    assert!(report.contains(&format!("\n   1: {reason}")), "{report}");
}

/// What `storm_with_unfinished_step_offs` saw: the breakpoint's hits, the stops reported
/// for unfinished step-offs, the ambiguous stops, and the final stop.
struct UnfinishedRun {
    state: Arc<Mutex<AppState>>,
    hits: u64,
    unfinished: u64,
    ambiguous: u64,
    stop: Value,
}

/// Launch `source` as `binary`, make `signals` `stop: false`, break on `f` and continue
/// to the end. Unfinished step-offs (#693) are continued; ambiguous stops where `f`'s
/// push has not run (rsp 8 mod 16) are resolved as hits; anything else fails the test.
///
/// The storm (a thread-directed SIGTRAP timer) outlasts a step-off forced to one pass
/// only if it stops both the first attempt and the retry. Left to timing, a retry meets
/// a SIGTRAP only when the timer fires within the tracer's round trip from the attempt
/// before, and on a fast runner none did in a whole run (#729). So until one has been
/// unfinished, each hit waits for a SIGTRAP to be pending before `continue` (the first
/// attempt takes it), and the first retry waits for the next one: that step-off is
/// unfinished, whatever the timing. The rest are left to the storm.
async fn storm_with_unfinished_step_offs(
    name: &str,
    binary: &str,
    source: &str,
    signals: &[&str],
) -> UnfinishedRun {
    let (state, _root) = pthread_state(name, binary, source).await;
    let pid = tool(&state, "launch", json!({ "binary": binary })).await["pid"]
        .as_i64()
        .unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": signals, "stop": false }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "f" })).await;
    let _await = RetriesAwaitingSigtrap::set(1);
    let (mut hits, mut unfinished, mut ambiguous, mut other) = (0u64, 0u64, 0u64, Vec::new());
    // The last stops, for the report of an unexpected one (#812).
    let mut recent = std::collections::VecDeque::with_capacity(RECENT_STOPS);
    let mut awaited = false;
    let mut stop = Value::Null;
    let mut args = json!({ "timeout_ms": 30000 });
    for _ in 0..20000 {
        stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", args),
        )
        .await
        .expect("continue returned");
        args = json!({ "timeout_ms": 30000 });
        let r = &stop["stop_reason"];
        if recent.len() == RECENT_STOPS {
            recent.pop_front();
        }
        recent.push_back(r.to_string());
        // The step-off after the first hit met a SIGTRAP on its attempt and its retry.
        assert!(
            !awaited || unfinished_step_off(r),
            "{name}: the awaited storm left a step-off finished: {stop}"
        );
        awaited = false;
        if r["kind"] == "exiting" || r["kind"] == "exited" || r["kind"] == "signaled" {
            break;
        }
        if r["breakpoint_id"] == bp["id"] {
            hits += 1;
            if unfinished == 0 {
                wait_thread_sigtrap_pending(pid);
                awaited = true;
            }
        } else if unfinished_step_off(r) {
            unfinished += 1;
        } else if r["kind"] == "signal" && text(&r["note"]).contains("cannot tell") {
            ambiguous += 1;
            let regs = tool(&state, "get_regs", json!({})).await;
            let (rip, rsp) = (regs["regs"]["rip"].as_u64(), regs["regs"]["rsp"].as_u64());
            let rewound = rsp.is_some_and(|sp| sp % 16 == 8);
            if rewound {
                let site = rip.expect("rip") - 1;
                tool(&state, "set_regs", json!({ "regs": { "rip": site } })).await;
                args = json!({ "timeout_ms": 30000, "signal": "suppress" });
            }
            if let Some(last) = recent.back_mut() {
                let rsp = rsp.map_or_else(|| "?".to_string(), |sp| format!("{sp:#x}"));
                let action = if rewound {
                    "the test rewound it to the breakpoint, signal suppressed"
                } else {
                    "the test delivered the SIGTRAP"
                };
                last.push_str(&format!(" (rsp {rsp}: {action})"));
            }
        } else {
            other.push(unexpected_stop_report(&state, &bp, r, &recent).await);
        }
    }
    assert!(other.is_empty(), "{name}: {}", other.join("\n"));
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{name}: {stop}");
    UnfinishedRun {
        state,
        hits,
        unfinished,
        ambiguous,
        stop,
    }
}

// #693: the above with the step-off's retry cap forced down to one pass, so the 200 us
// SIGTRAP storm often outlasts it with `f`'s `push rbx` not run yet. int3 must not go
// back under the thread then: the storm's handler would return onto it and the same
// entry would be reported again (11, 22, 29 hits for 10 entries). The step-off is left
// pending and the signal stop reported instead, noted as such; `continue` steps off
// again. Every entry is one hit, exit 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_off_a_storm_outlasts_never_reports_the_entry_twice() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let _cap = StepOffCap::set(1);
    let prelude = format!("#define RA_OFFSET 1\n{SAVED_DIRECT_RETURN_PRELUDE}");
    let source = loop_head_storm_fixture(&prelude, "cnt = 1000000; k();");
    let run = storm_with_unfinished_step_offs(
        "debug-693-unfinished-step-off",
        "t693",
        &source,
        &["SIGTRAP"],
    )
    .await;
    let UnfinishedRun {
        hits,
        unfinished,
        ambiguous,
        ref stop,
        ..
    } = run;
    // `k` calls `f` twice: directly, then through the sibling call.
    let entries = 2 * read_u64_at(&run.state, "calls").await;
    let traps = read_u64_at(&run.state, "c_trap").await;
    eprintln!(
        "unfinished step-off: {hits} hits, {entries} entries, {unfinished} unfinished \
         step-offs, {ambiguous} ambiguous stops, {traps} storm SIGTRAPs handled"
    );
    assert_eq!(hits, entries, "{unfinished} unfinished step-offs: {stop}");
    assert_eq!(entries, 10, "{stop}");
    // The storm outlasted the one pass at least once: the path under test ran.
    assert!(unfinished > 0, "{hits} hits: {stop}");
}

/// `f` (`sub rsp, 8`, 4 bytes, then a loop calling `g` at f+4) called twenty times under
/// two thread-directed timers, each with its own `sigev_value`: SIGTRAP every 200 us and
/// SIGUSR1 every 1 ms. A 4-byte entry leaves no stop one byte past it ambiguous. The
/// handlers count every signal whose siginfo is not the timer's own (`SI_TIMER` and that
/// value): a kernel trap code (`TRAP_TRACE` of a step), a tracer's `SI_USER` or a
/// `tgkill`'s `SI_TKILL`. Exits 42 once `f` returned twenty times.
const TIMER_SIGINFO_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
volatile unsigned long calls, c_trap, c_usr1, bad_trap, bad_usr1;
volatile long bad_trap_code, bad_usr1_code;
volatile unsigned long sink;
volatile long cnt;
__attribute__((noinline)) long g(void) { sink++; return --cnt > 0 ? cnt : 0; }
__asm__(".text\n.globl f\n.type f,@function\nf:\n sub $8, %rsp\n1:\n call g\n test %rax, %rax\n jne 1b\n add $8, %rsp\n ret\n.size f,.-f\n");
void f(void);
static void on_trap(int s, siginfo_t *si, void *u) {
    (void)s; (void)u; c_trap++;
    if (si->si_code != SI_TIMER || si->si_value.sival_int != 0x693) { bad_trap++; bad_trap_code = si->si_code; }
}
static void on_usr1(int s, siginfo_t *si, void *u) {
    (void)s; (void)u; c_usr1++;
    if (si->si_code != SI_TIMER || si->si_value.sival_int != 0x694) { bad_usr1++; bad_usr1_code = si->si_code; }
}
static int mk_timer(int signo, int value, long ns) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = signo == SIGTRAP ? on_trap : on_usr1;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(signo, &sa, NULL);
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = signo;
    sev.sigev_value.sival_int = value;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    int id;
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &id)) return -1;
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = ns;
    its.it_interval.tv_nsec = ns;
    if (syscall(SYS_timer_settime, id, 0, &its, NULL)) return -1;
    return id;
}
int main(void) {
    int t1 = mk_timer(SIGTRAP, 0x693, 200000), t2 = mk_timer(SIGUSR1, 0x694, 1000000);
    if (t1 < 0 || t2 < 0) return 9;
    for (int i = 0; i < 20; i++) { cnt = 20000; f(); calls++; }
    syscall(SYS_timer_delete, t1);
    syscall(SYS_timer_delete, t2);
    return calls == 20 ? 42 : 43;
}
"#;

// #693: signals an unfinished step-off kept (the stop it reported, a pass-through one its
// retries took) reach the program's handlers with the siginfo they were sent with: never
// the step's TRAP_TRACE (#657), nor a re-queue's SI_TKILL in place of the timer's
// SI_TIMER and value. Retry cap forced to one pass, SIGTRAP and SIGUSR1 timer storms,
// both `stop: false`. One hit per entry, exit 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_an_unfinished_step_off_kept_keep_their_siginfo() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let _cap = StepOffCap::set(1);
    let run = storm_with_unfinished_step_offs(
        "debug-693-unfinished-siginfo",
        "t693s",
        TIMER_SIGINFO_FIXTURE,
        &["SIGTRAP", "SIGUSR1"],
    )
    .await;
    let UnfinishedRun {
        hits,
        unfinished,
        ambiguous,
        ref stop,
        ..
    } = run;
    let mut seen = Vec::new();
    for name in [
        "calls",
        "c_trap",
        "c_usr1",
        "bad_trap",
        "bad_usr1",
        "bad_trap_code",
        "bad_usr1_code",
    ] {
        seen.push((name, read_u64_at(&run.state, name).await));
    }
    let get = |n: &str| seen.iter().find(|(k, _)| *k == n).map_or(0, |(_, v)| *v);
    eprintln!(
        "unfinished siginfo: {hits} hits, {} entries, {unfinished} unfinished step-offs, \
         {ambiguous} ambiguous stops, {seen:?}",
        get("calls")
    );
    assert_eq!(hits, get("calls"), "{seen:?}: {stop}");
    assert_eq!(get("calls"), 20, "{stop}");
    assert!(get("c_trap") > 0 && get("c_usr1") > 0, "{seen:?}");
    assert_eq!((get("bad_trap"), get("bad_usr1")), (0, 0), "{seen:?}");
    assert!(unfinished > 0, "{hits} hits: {stop}");
}

/// `f` (`sub rsp, 8`, 4 bytes, then `add rsp, 8; ret`) called twice, no timers: the test
/// queues each signal at a breakpoint stop, so the step-off takes them in a known order.
/// One handler for SIGRTMIN, SIGSYS and SIGUSR1 counts each and keeps the `si_code` and
/// `si_value` of its last delivery. Exits 42 once `f` returned twice.
const KEPT_SIGNAL_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
volatile unsigned long calls, n_rt, n_sys, n_usr1;
volatile long rt_code, rt_value, sys_code, sys_value;
__asm__(".text\n.globl f\n.type f,@function\nf:\n sub $8, %rsp\n add $8, %rsp\n ret\n.size f,.-f\n");
void f(void);
static void on_sig(int s, siginfo_t *si, void *u) {
    (void)u;
    if (s == SIGRTMIN) { n_rt++; rt_code = si->si_code; rt_value = si->si_value.sival_int; }
    else if (s == SIGSYS) { n_sys++; sys_code = si->si_code; sys_value = si->si_value.sival_int; }
    else if (s == SIGUSR1) n_usr1++;
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGRTMIN, &sa, NULL);
    sigaction(SIGSYS, &sa, NULL);
    sigaction(SIGUSR1, &sa, NULL);
    for (int i = 0; i < 2; i++) { f(); calls++; }
    return calls == 2 ? 42 : 43;
}
"#;

/// Queue `sig` with `si_value` `value` to thread `tid` of `pid`, as `pthread_sigqueue(3)`
/// does: `SI_QUEUE` from this process, pending for that thread alone.
fn thread_sigqueue(pid: i64, tid: i64, sig: i32, value: u64) {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let info = crate::siginfo::SigInfo::queued(sig, std::process::id() as i32, uid, value).raw();
    // SAFETY: plain integers and a valid siginfo_t that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_tgsigqueueinfo,
            pid,
            tid,
            sig,
            &info as *const libc::siginfo_t,
        )
    };
    assert_eq!(rc, 0, "rt_tgsigqueueinfo {sig}");
}

/// Launch `KEPT_SIGNAL_FIXTURE` as `name`, make `signals` `stop: false` and continue to
/// the first hit of `f`. Returns the state, the pid and the breakpoint.
async fn kept_signal_first_hit(name: &str, signals: &[&str]) -> (Arc<Mutex<AppState>>, i64, Value) {
    let (state, _root) = pthread_state(name, "t701", KEPT_SIGNAL_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t701" })).await["pid"]
        .as_i64()
        .unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": signals, "stop": false }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "f" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    (state, pid, bp)
}

// #701: signals other than SIGTRAP that an unfinished step-off (#693) kept reach the
// program with the siginfo they were sent with. Retry cap one pass. At the first hit a
// SIGRTMIN (value 0x7011) is queued to the thread and a SIGSYS (value 0x7012) to the
// process: the first attempt takes the thread's SIGRTMIN (its own queue comes first),
// the blocked retry is stopped by the SIGSYS (which the retries cannot block), and that
// ends the retries. The SIGRTMIN they kept is queued again (`report_unfinished_step_off`)
// and the SIGSYS stop reported. The next `continue` steps off with the SIGSYS kept from
// that stop, its siginfo read from the task before the step clears it. Both handlers
// see `SI_QUEUE` and their value: a re-queue without the siginfo made the SIGRTMIN
// `SI_TKILL`, and without the task's the SIGSYS read as Petard's `SI_USER`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_step_off_keeps_the_siginfo_of_signals_besides_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let _cap = StepOffCap::set(1);
    let (state, pid, bp) =
        kept_signal_first_hit("debug-701-kept-siginfo", &["SIGRTMIN", "SIGSYS"]).await;
    thread_sigqueue(pid, pid, libc::SIGRTMIN(), 0x7011);
    sigqueue_636(pid, libc::SIGSYS, 0x7012);
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert!(unfinished_step_off(r), "{stop}");
    assert_eq!(r["signal"], "SIGSYS", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, bp["addr"].as_u64(), "still on the site: {stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    assert_eq!(read_u64_at(&state, "calls").await, 1, "{stop}");
    let mut seen = Vec::new();
    for name in [
        "n_rt",
        "rt_code",
        "rt_value",
        "n_sys",
        "sys_code",
        "sys_value",
    ] {
        seen.push((name, read_u64_at(&state, name).await as i64));
    }
    let si_queue = i64::from(libc::SI_QUEUE);
    assert_eq!(
        seen,
        [
            ("n_rt", 1),
            ("rt_code", si_queue),
            ("rt_value", 0x7011),
            ("n_sys", 1),
            ("sys_code", si_queue),
            ("sys_value", 0x7012),
        ],
        "{stop}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{stop}");
}

// #701: a SIGSTOP of Petard's own does not count against the step-off's retry cap. Cap
// one pass; at the first hit a SIGUSR1 (`stop: false`) and then a SIGSTOP from this
// process (Petard's) are sent to the thread: the first attempt takes the SIGUSR1, the
// retry is stopped by the SIGSTOP. Counted, that ended the retries on the site and
// `continue` reported an unfinished step-off as a SIGSTOP signal stop, a signal that is
// never delivered. Now the step is retried, the instruction runs, and `continue` goes on
// to the next hit, the SIGUSR1 delivered once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn petards_own_sigstop_never_ends_a_step_off_at_its_cap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let _cap = StepOffCap::set(1);
    let (state, pid, bp) = kept_signal_first_hit("debug-701-own-sigstop", &["SIGUSR1"]).await;
    for sig in [libc::SIGUSR1, libc::SIGSTOP] {
        // SAFETY: tgkill takes plain integers.
        let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
        assert_eq!(r, 0, "tgkill {sig}");
    }
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    assert_eq!(read_u64_at(&state, "calls").await, 1, "{stop}");
    assert_eq!(read_u64_at(&state, "n_usr1").await, 1, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
}

/// `k1` calls `f` (-O1: `push rbx`, the loop head at f+1), which returns its own return
/// address, right after `k1`'s `call f`. `k2`, alone on its page, keeps that (plus
/// `RA_OFFSET`) live in rbx and calls `f` again; through `g`, that `f` makes `k2`'s page
/// `PROT_READ` from its first loop pass (`flipped` 1) until near its end, as W^X code
/// patching does, and executable again before it returns. A storm of SIGTRAPs; exit 42
/// after 5 runs of `k2` with 5 flips.
///
/// The storm is bounded as `loop_head_storm_fixture`'s is (#749): armed again before each
/// `k2`, `STORM_TRAPS` SIGTRAPs, then a `STORM_GAP_NS` gap. Unbounded, it starved the
/// program on one CPU (up to 19 s a run). It quiets as that one's does (`storm_hold`,
/// `storm_off`), but only while `k2`'s page is not executable, so `storm_to_exit` forces
/// its loop-head stop in the call of `f` this fixture is about.
const RETURN_PAGE_FLIP_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
volatile unsigned long c_trap, calls, sink, flips, trap_left, storm_hold, storm_off;
void *volatile sinkp;
volatile long cnt;
volatile int flip, flipped;
volatile uintptr_t kpage;
static int storm_id;
#define STORM_TRAPS 4
#define STORM_GAP_NS 250000
__attribute__((noinline)) long g(void) {
    long c = --cnt;
    if (flip) {
        if (c == 999999) { mprotect((void *)kpage, 4096, PROT_READ); flipped = 1; flips++; }
        else if (c == 1000) { flipped = 0; mprotect((void *)kpage, 4096, PROT_READ | PROT_EXEC); }
    }
    return c > 0 ? c : 0;
}
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void *f(void) { long x; do { x = g(); h(x); } while (x); return __builtin_return_address(0); }
__attribute__((noinline, optimize("O1"))) void *k1(void) { void *r = f(); sink++; return r; }
static int storm_after(long first_ns) {
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = first_ns;
    its.it_interval.tv_nsec = 200000;
    return (int)syscall(SYS_timer_settime, storm_id, 0, &its, NULL);
}
static void on_trap(int s, siginfo_t *si, void *u) {
    (void)s; (void)si; (void)u;
    c_trap++;
    if (storm_hold && flipped) {
        struct itimerspec off;
        memset(&off, 0, sizeof off);
        syscall(SYS_timer_settime, storm_id, 0, &off, NULL);
        storm_off = 1;
        return;
    }
    if (trap_left && !--trap_left) {
        trap_left = STORM_TRAPS;
        storm_after(STORM_GAP_NS);
    }
}
static int storm(void) {
    storm_off = 0;
    trap_left = STORM_TRAPS;
    return storm_after(200000);
}
__attribute__((noinline, aligned(4096), optimize("O1"))) void k2(void) { char *ra = (char *)k1() + RA_OFFSET; cnt = 1000000; flip = 1; f(); flip = 0; sinkp = ra; calls++; }
int main(void) {
    kpage = (uintptr_t)k2 & ~(uintptr_t)4095;
    uintptr_t others[] = { (uintptr_t)g, (uintptr_t)h, (uintptr_t)f, (uintptr_t)k1, (uintptr_t)on_trap, (uintptr_t)mprotect, (uintptr_t)storm_after, (uintptr_t)storm };
    for (unsigned i = 0; i < sizeof others / sizeof others[0]; i++)
        if ((others[i] & ~(uintptr_t)4095) == kpage) return 7;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_trap;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGTRAP, &sa, NULL);
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = SIGTRAP;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &storm_id)) return 8;
    for (int i = 0; i < 5; i++) { cnt = 0; if (storm()) return 9; k2(); }
    syscall(SYS_timer_delete, storm_id);
    return calls == 5 && flips == 5 ? 42 : 43;
}
"#;

// #674: in `k2`'s call of `f`, once the push has run, `[rsp]` is the saved rbx, the
// return address of `k1`'s direct `call f`, and the slot above, `f`'s own return address
// into `k2`, is not code while `k2`'s page is `PROT_READ`. The push having run leaves rsp
// 0 mod 16: never a hit (it was one: the push ran twice and the target died of SIGSEGV).
// Two hits per `k2`, ten in all, exit 42. The stop at the loop head with the page
// `PROT_READ` is forced once (`storm_to_exit`), so it is checked on every run (#749).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_page_made_non_executable_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let source = format!("#define RA_OFFSET 0\n{RETURN_PAGE_FLIP_FIXTURE}");
    storm_to_exit("flip", "f", &source, true, 2, true).await;
}

// #674: control for the above, rbx one byte past that return address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_page_made_non_executable_without_a_saved_return_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let source = format!("#define RA_OFFSET 1\n{RETURN_PAGE_FLIP_FIXTURE}");
    storm_to_exit("flip-1", "f", &source, true, 2, true).await;
}

/// `f` (-O1: `push rbx`, the loop head at f+1) is a SIGUSR1 handler and is called
/// directly too, returning its own return address, and counts its runs in `entries` as it
/// leaves. `k` keeps what its direct `call f` returned, plus `RA_OFFSET`, live in rbx
/// while it spins on: each time `cnt` is counted down (by the direct call first, then by
/// a SIGUSR1 run of `f`), `k` sets it again, `SPINS` times, and returns once the last is
/// counted down. So `f` runs at least `SPINS` + 1 times; how many more SIGUSR1 runs land
/// depends on the timing. A storm of SIGTRAPs, with SIGUSR1 masked in their handler.
/// `entries` is counted with one atomic add: a SIGUSR1 run of `f` landing inside a plain
/// `entries++` (load, add, store) of the direct call would lose a count.
///
/// The storm is bounded as `loop_head_storm_fixture`'s is (#749): `STORM_TRAPS` SIGTRAPs,
/// then a `STORM_GAP_NS` gap. Unbounded, it starved the program on one CPU (up to 60 s a
/// run). It quiets as that one's does (`storm_hold`, `storm_off`), but only once `k` has
/// set `cnt` (no longer in the direct call: the next loop that runs is a SIGUSR1 run of
/// `f`), so `LoopHeadForce` forces its loop-head stop in a signal handler. `g` arms the
/// storm again once `storm_hold` is cleared.
const SIGNAL_HANDLER_ENTRY_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
volatile unsigned long c_trap, sink, spins, entries, trap_left, storm_hold, storm_off;
void *volatile sinkp;
volatile long cnt;
static int storm_id;
#define STORM_TRAPS 4
#define STORM_GAP_NS 250000
static int storm_after(long first_ns) {
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = first_ns;
    its.it_interval.tv_nsec = 200000;
    return (int)syscall(SYS_timer_settime, storm_id, 0, &its, NULL);
}
static int storm(void) {
    storm_off = 0;
    trap_left = STORM_TRAPS;
    return storm_after(200000);
}
__attribute__((noinline)) long g(void) {
    if (storm_off && !storm_hold) storm();
    return --cnt > 0 ? cnt : 0;
}
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void *f(int s) { long x; do { x = g(); h(x); } while (x); __atomic_add_fetch(&entries, 1, __ATOMIC_RELAXED); return __builtin_return_address(0); }
__attribute__((noinline, optimize("O1"))) int k(void) {
    char *ra = (char *)f(0) + RA_OFFSET;
    for (;;) { h(0); if (cnt <= 0) { if (++spins > SPINS) break; cnt = 100000; } }
    sinkp = ra;
    return ra != 0;
}
static void on_trap(int s, siginfo_t *si, void *u) {
    (void)s; (void)si; (void)u;
    c_trap++;
    if (storm_hold && cnt > 0) {
        struct itimerspec off;
        memset(&off, 0, sizeof off);
        syscall(SYS_timer_settime, storm_id, 0, &off, NULL);
        storm_off = 1;
        return;
    }
    if (trap_left && !--trap_left) {
        trap_left = STORM_TRAPS;
        storm_after(STORM_GAP_NS);
    }
}
static int mk_timer(int signo, long ns) {
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = signo;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    int id;
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &id)) return -1;
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = ns;
    its.it_interval.tv_nsec = ns;
    if (syscall(SYS_timer_settime, id, 0, &its, NULL)) return -1;
    return id;
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_trap;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaddset(&sa.sa_mask, SIGUSR1);
    sigaction(SIGTRAP, &sa, NULL);
    struct sigaction su;
    memset(&su, 0, sizeof su);
    su.sa_handler = (void (*)(int))f;
    su.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &su, NULL);
    trap_left = STORM_TRAPS;
    int t1 = mk_timer(SIGTRAP, 200000), t2 = mk_timer(SIGUSR1, 20000000);
    if (t1 < 0 || t2 < 0) return 9;
    storm_id = t1;
    int r = k();
    syscall(SYS_timer_delete, t1);
    syscall(SYS_timer_delete, t2);
    return r ? 42 : 43;
}
"#;

/// Run `SIGNAL_HANDLER_ENTRY_FIXTURE` with `RA_OFFSET` and `SPINS` under a breakpoint on
/// `f`, SIGTRAP and SIGUSR1 `stop: false`, to its end. Ambiguous stops where `f`'s push
/// has not run (rsp 8 mod 16, as at a call's or a handler's entry) are resolved as hits.
/// Every entry is one hit: as many hits as the target counted runs of `f` (`entries`:
/// the direct call and at least `spins` handler runs, however many more the timing lets
/// in), nothing else stops but a step-off the storm outlasted (#693), exit 42. One stop
/// at `f`'s loop head past its push, in a SIGUSR1 run of `f`, is forced and must be
/// ambiguous (`LoopHeadForce`, #749).
async fn signal_handler_entry_storm(name: &str, ra_offset: u32, spins: u64) {
    let (state, _root) = pthread_state(
        &format!("debug-674-handler-{name}"),
        "t674h",
        &format!(
            "#define RA_OFFSET {ra_offset}\n#define SPINS {spins}\n{SIGNAL_HANDLER_ENTRY_FIXTURE}"
        ),
    )
    .await;
    let pid = tool(&state, "launch", json!({ "binary": "t674h" })).await["pid"]
        .as_i64()
        .unwrap();
    let dis = tool(&state, "disassemble", json!({ "addr": "f", "count": 2 })).await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP", "SIGUSR1"], "stop": false, "pass": true }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "f" })).await;
    let mut force = LoopHeadForce::new(&state, name, "f", pid).await;
    let (mut ambiguous, mut resolved, mut other) = (0, 0, Vec::new());
    let mut stop = Value::Null;
    let mut args = json!({ "timeout_ms": 30000 });
    for _ in 0..100000 {
        let armed = force.arm();
        stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", args),
        )
        .await
        .expect("continue returned");
        let log = armed.as_ref().map(SigtrapAtResumePc::take_log);
        drop(armed);
        if force.forced {
            // `k` has set `cnt`: past the direct call, so this run of `f` is a handler's.
            let spun = read_u64_at(&state, "spins").await;
            assert!(
                spun >= 1,
                "{name}: the forced stop is in the direct call: {stop}"
            );
        }
        force.check(&state, &stop, log).await;
        args = json!({ "timeout_ms": 30000 });
        let r = &stop["stop_reason"];
        if r["kind"] == "exiting" || r["kind"] == "exited" || r["kind"] == "signaled" {
            break;
        }
        if force.edge_hit(&state, r).await
            || r["breakpoint_id"] == bp["id"]
            || unfinished_step_off(r)
        {
            continue;
        }
        if r["kind"] == "signal" && text(&r["note"]).contains("cannot tell") {
            ambiguous += 1;
            let regs = tool(&state, "get_regs", json!({})).await;
            let (rip, rsp) = (regs["regs"]["rip"].as_u64(), regs["regs"]["rsp"].as_u64());
            if rsp.is_some_and(|sp| sp % 16 == 8) {
                let site = rip.expect("rip") - 1;
                tool(&state, "set_regs", json!({ "regs": { "rip": site } })).await;
                args = json!({ "timeout_ms": 30000, "signal": "suppress" });
                resolved += 1;
            }
        } else {
            // A fault or a timeout: the target is broken, stop here.
            other.push(r.to_string());
            break;
        }
    }
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap())
        .unwrap_or(0);
    let entries = read_u64_at(&state, "entries").await;
    eprintln!(
        "{name}: {hits} hits, {entries} entries, {ambiguous} ambiguous stops ({resolved} \
         resolved as hits), entry {dis}"
    );
    assert!(other.is_empty(), "{name}: {other:?}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{name}: {stop}");
    assert!(entries > spins, "{name}: {entries} runs of f: {stop}");
    // One hit per run: none lost, and none reported twice by a step-off that a 200 us
    // SIGTRAP storm keeps from running the push (#677, #693).
    assert_eq!(
        hits, entries,
        "{name}: {hits} hits, {entries} runs of f: {stop}"
    );
    force.assert_checked(&stop);
}

// #674: `f` entered by SIGUSR1's delivery returns to `__restore_rt`, which glibc pads:
// no call before it. Once `f`'s push has run, `[rsp]` is the saved rbx, the return
// address of `k`'s direct `call f`, and the slot above is `__restore_rt`: code, so never
// a hit (it was one: the push ran twice and the target died of SIGSEGV).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_direct_return_address_in_a_signal_handler_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    signal_handler_entry_storm("ra", 0, 10).await;
}

// #674: control for the above, rbx one byte past that return address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_non_return_address_in_a_signal_handler_is_never_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    signal_handler_entry_storm("ra-1", 1, 3).await;
}

/// Run `loop_head_storm_fixture(prelude, body)` with a breakpoint on `func` and SIGTRAP
/// `stop: false` to its end: one hit per call (five), only ambiguous stops besides,
/// exit 42.
async fn loop_head_storm(name: &str, func: &str, prelude: &str, body: &str) {
    loop_head_storm_resolving(name, func, prelude, body, false, 1).await;
}

/// `loop_head_storm` with `entries_per_call` entries of `func` per counted call (hits
/// expected: that times `calls`); with `resolve_entry_hits`, an ambiguous stop whose rsp
/// is 8 mod 16 (`func` entered by a call, its entry push not run) is resolved as the hit
/// it is.
async fn loop_head_storm_resolving(
    name: &str,
    func: &str,
    prelude: &str,
    body: &str,
    resolve_entry_hits: bool,
    entries_per_call: u64,
) {
    let source = loop_head_storm_fixture(prelude, body);
    storm_to_exit(
        name,
        func,
        &source,
        resolve_entry_hits,
        entries_per_call,
        true,
    )
    .await;
}

/// Tests only: the next resume of a thread at `pc` meets a SIGTRAP queued as a timer
/// sends it (`signals::SIGTRAP_AT_RESUME_PC_FOR_TEST`, #742), until dropped. `take_log`
/// returns what each resume did meanwhile.
struct SigtrapAtResumePc;

impl SigtrapAtResumePc {
    fn set(pc: u64, tgid: i64) -> Self {
        crate::signals::RESUME_LOG_FOR_TEST.lock().unwrap().clear();
        crate::signals::SIGTRAP_AT_RESUME_TGID_FOR_TEST
            .store(tgid as i32, std::sync::atomic::Ordering::SeqCst);
        crate::signals::SIGTRAP_AT_RESUME_PC_FOR_TEST
            .store(pc, std::sync::atomic::Ordering::SeqCst);
        SigtrapAtResumePc
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut *crate::signals::RESUME_LOG_FOR_TEST.lock().unwrap())
    }
}

impl Drop for SigtrapAtResumePc {
    fn drop(&mut self) {
        crate::signals::SIGTRAP_AT_RESUME_PC_FOR_TEST.store(0, std::sync::atomic::Ordering::SeqCst);
        crate::signals::SIGTRAP_AT_RESUME_TGID_FOR_TEST
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// SIGTRAP pending on thread `tid` or its process (`SigPnd`, `ShdPnd`).
fn sigtrap_pending(tid: i64) -> bool {
    let bit = 1u64 << (libc::SIGTRAP - 1);
    ["SigPnd:", "ShdPnd:"].iter().any(|f| {
        proc_status(tid, f)
            .and_then(|m| u64::from_str_radix(&m, 16).ok())
            .is_some_and(|m| m & bit != 0)
    })
}

/// The first conditional branch in `func`'s first 32 instructions: the loop's back edge
/// in every `loop_head_storm_fixture` prelude, `RETURN_PAGE_FLIP_FIXTURE` and
/// `SIGNAL_HANDLER_ENTRY_FIXTURE` (`jb` / `jne` back to `func+1`).
async fn loop_back_edge(state: &Arc<Mutex<AppState>>, func: &str) -> u64 {
    let dis = tool(state, "disassemble", json!({ "addr": func, "count": 32 })).await;
    let insns = dis["instructions"].as_array().cloned().unwrap_or_default();
    let edge = insns.iter().find(|i| {
        let t = text(&i["text"]);
        t.starts_with('j') && !t.starts_with("jmp")
    });
    let hex = text(&edge.unwrap_or_else(|| panic!("no back edge in {dis}"))["addr_hex"]);
    u64::from_str_radix(hex.trim_start_matches("0x"), 16).expect("addr_hex")
}

/// Forces one stop at `func`'s loop head past its entry push (#742), which a storm makes
/// only by chance: on a fast runner a whole run can go without it. The fixture quiets
/// its storm while `storm_hold` is set (its handler then disarms the timer and sets
/// `storm_off`), and lets it go again once `storm_hold` is cleared.
///
/// The loop's back edge gets a temporary breakpoint. At its first hit the storm is told
/// to quiet down (`storm_hold`); the loop runs on from hit to hit until the handler has
/// disarmed the timer (`storm_off`) and no SIGTRAP is pending. Then the breakpoint goes,
/// the thread is put on the loop head as the taken branch would (the loop has run: the
/// pushed register is changed), and its resume there meets one SIGTRAP sent as the
/// storm's timer sends it (`signals::SIGTRAP_AT_RESUME_PC_FOR_TEST`), with nothing else
/// pending to be taken first. The very next stop must be that SIGTRAP, reported as
/// ambiguous one past `func`'s entry with rsp 0 mod 16: never a hit (#674). Then
/// `storm_hold` is cleared.
struct LoopHeadForce {
    name: String,
    pid: i64,
    loop_head: u64,
    edge_bp: Value,
    edge_hits: u32,
    forced: bool,
    checked: bool,
}

impl LoopHeadForce {
    async fn new(state: &Arc<Mutex<AppState>>, name: &str, func: &str, pid: i64) -> Self {
        let loop_head = symbol_addr(state, func).await + 1;
        let edge = loop_back_edge(state, func).await;
        let edge_bp = tool(state, "set_breakpoint", json!({ "addr": edge })).await;
        LoopHeadForce {
            name: name.to_string(),
            pid,
            loop_head,
            edge_bp,
            edge_hits: 0,
            forced: false,
            checked: false,
        }
    }

    /// Before a `continue`: the SIGTRAP at the loop head, if this resume is forced.
    fn arm(&self) -> Option<SigtrapAtResumePc> {
        self.forced
            .then(|| SigtrapAtResumePc::set(self.loop_head, self.pid))
    }

    /// After that `continue`, stopped at `stop`: if it was forced, `stop` must be the
    /// ambiguous stop at the loop head (`log`: what each resume did); the storm is let go.
    async fn check(
        &mut self,
        state: &Arc<Mutex<AppState>>,
        stop: &Value,
        log: Option<Vec<String>>,
    ) {
        if !self.forced {
            return;
        }
        let (name, loop_head) = (&self.name, self.loop_head);
        self.forced = false;
        self.checked = true;
        let r = &stop["stop_reason"];
        let regs = tool(state, "get_regs", json!({})).await;
        let rsp = regs["regs"]["rsp"].as_u64().expect("rsp");
        eprintln!(
            "{name}: forced after {} back-edge hits, resumes: {log:?}",
            self.edge_hits
        );
        assert!(
            r["kind"] == "signal"
                && text(&r["note"]).contains("cannot tell")
                && r["pc"].as_u64() == Some(loop_head)
                && rsp % 16 == 0,
            "{name}: the SIGTRAP at the loop head past the entry push ({loop_head:#x}) \
             is not the ambiguous stop; resumes: {log:?}: {stop}"
        );
        let hold = json!({ "addr": "storm_hold", "data": "0000000000000000" });
        tool(state, "write_memory", hold).await;
    }

    /// Whether `r` is a hit of the back edge (handled here): the first sets `storm_hold`;
    /// the first with the storm off and no SIGTRAP pending forces the next resume.
    async fn edge_hit(&mut self, state: &Arc<Mutex<AppState>>, r: &Value) -> bool {
        if self.edge_bp.is_null() || r["breakpoint_id"] != self.edge_bp["id"] {
            return false;
        }
        if self.edge_hits == 0 {
            let hold = json!({ "addr": "storm_hold", "data": "0100000000000000" });
            tool(state, "write_memory", hold).await;
        }
        self.edge_hits += 1;
        if read_u64_at(state, "storm_off").await == 1 && !sigtrap_pending(self.pid) {
            tool(
                state,
                "remove_breakpoint",
                json!({ "id": self.edge_bp["id"] }),
            )
            .await;
            self.edge_bp = Value::Null;
            let rip = json!({ "regs": { "rip": self.loop_head } });
            tool(state, "set_regs", rip).await;
            self.forced = true;
        } else {
            assert!(
                self.edge_hits < 1000,
                "{}: the storm never quieted: {r}",
                self.name
            );
        }
        true
    }

    /// At the end: the forced stop was checked.
    fn assert_checked(&self, stop: &Value) {
        assert!(
            self.checked,
            "{}: the loop's back edge was never reached: {stop}",
            self.name
        );
    }
}

/// `loop_head_storm_resolving` for a whole fixture, `source`, that exits 42.
///
/// With `force_loop_head`, one stop at `func`'s loop head past its entry push is forced
/// and checked (`LoopHeadForce`, #742). The storm is let go again after it (and is armed
/// again before the next `body`).
async fn storm_to_exit(
    name: &str,
    func: &str,
    source: &str,
    resolve_entry_hits: bool,
    entries_per_call: u64,
    force_loop_head: bool,
) {
    let (state, _root) =
        pthread_state(&format!("debug-674-loop-head-{name}"), "t674", source).await;
    let pid = tool(&state, "launch", json!({ "binary": "t674" })).await["pid"]
        .as_i64()
        .unwrap();
    let dis = tool(&state, "disassemble", json!({ "addr": func, "count": 2 })).await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP"], "stop": false }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": func })).await;
    let mut force = None;
    if force_loop_head {
        force = Some(LoopHeadForce::new(&state, name, func, pid).await);
    }
    let (mut hits, mut ambiguous, mut resolved, mut other) = (0, 0, 0, Vec::new());
    let mut past_push = 0u64;
    let mut stop = Value::Null;
    let mut args = json!({ "timeout_ms": 30000 });
    for _ in 0..20000 {
        let armed = force.as_ref().and_then(LoopHeadForce::arm);
        stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", args),
        )
        .await
        .expect("continue returned");
        let log = armed.as_ref().map(SigtrapAtResumePc::take_log);
        drop(armed);
        if let Some(force) = force.as_mut() {
            force.check(&state, &stop, log).await;
        }
        args = json!({ "timeout_ms": 30000 });
        let r = &stop["stop_reason"];
        if r["kind"] == "exiting" || r["kind"] == "exited" || r["kind"] == "signaled" {
            break;
        }
        let at_edge = match force.as_mut() {
            Some(force) => force.edge_hit(&state, r).await,
            None => false,
        };
        if at_edge {
            // The back edge, while a stop at the loop head is being forced.
        } else if r["breakpoint_id"] == bp["id"] {
            hits += 1;
        } else if unfinished_step_off(r) {
            // Stepped off again by the next `continue`.
        } else if r["kind"] == "signal" && text(&r["note"]).contains("cannot tell") {
            ambiguous += 1;
            let regs = tool(&state, "get_regs", json!({})).await;
            let (rip, rsp) = (regs["regs"]["rip"].as_u64(), regs["regs"]["rsp"].as_u64());
            if rsp.is_some_and(|sp| sp % 16 == 0) {
                past_push += 1;
            }
            if resolve_entry_hits && rsp.is_some_and(|sp| sp % 16 == 8) {
                let site = rip.expect("rip") - 1;
                tool(&state, "set_regs", json!({ "regs": { "rip": site } })).await;
                args = json!({ "timeout_ms": 30000, "signal": "suppress" });
                resolved += 1;
            }
        } else {
            other.push(r.to_string());
        }
    }
    // Every fixture here exits 42 only once `calls` is 5.
    let entries = entries_per_call * read_u64_at(&state, "calls").await;
    let traps = read_u64_at(&state, "c_trap").await;
    eprintln!(
        "{name}: {hits} hits, {entries} entries, {ambiguous} ambiguous stops ({resolved} \
         resolved as hits, {past_push} past the entry push), {traps} storm SIGTRAPs \
         handled, entry {dis}"
    );
    assert!(other.is_empty(), "{name}: {other:?}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{name}: {stop}");
    // One hit per entry: none lost, none reported twice (#693).
    assert_eq!(
        hits, entries,
        "{name}: {hits} hits, {entries} entries, {ambiguous} ambiguous: {stop}"
    );
    if let Some(force) = &force {
        force.assert_checked(&stop);
    }
}

/// `pthread_create` (glibc blocks every signal around its `clone`, then restores the
/// mask), then `tick`, whose hit is the main thread's first stop since the clone event's,
/// then the SIGTRAP bit of its mask is recorded in `blk`. `free`: SIGTRAP never blocked;
/// a handler is installed afterwards and `raise(SIGTRAP)` must reach it. `handled`:
/// SIGTRAP has a handler and is blocked before the thread is created. `blocked`: SIGTRAP
/// at SIG_DFL is blocked, and a SIGUSR1 stops the main thread after the thread is
/// created, before `tick`. Exits 42 when the program saw its own mask.
const PTHREAD_TRAP_719_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <string.h>
volatile unsigned long ticks, c_trap, blk;
__attribute__((noinline)) void tick(void) { ticks++; }
static void on_trap(int s) { (void)s; c_trap++; }
static void *idle(void *a) { (void)a; return NULL; }
static unsigned long trap_blocked(void) {
    sigset_t s;
    pthread_sigmask(SIG_BLOCK, NULL, &s);
    return (unsigned long)sigismember(&s, SIGTRAP);
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "free";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_trap;
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    if (!strcmp(mode, "handled")) sigaction(SIGTRAP, &sa, NULL);
    if (strcmp(mode, "free")) pthread_sigmask(SIG_BLOCK, &s, NULL);
    pthread_t t;
    if (pthread_create(&t, NULL, idle, NULL)) return 7;
    if (!strcmp(mode, "blocked")) raise(SIGUSR1);
    tick();
    blk = trap_blocked();
    pthread_join(t, NULL);
    if (strcmp(mode, "free")) return blk == 1 && ticks == 1 ? 42 : 43;
    sigaction(SIGTRAP, &sa, NULL);
    raise(SIGTRAP);
    return blk == 0 && c_trap == 1 && ticks == 1 ? 42 : 43;
}
"#;

/// Launch the #719 fixture in `mode` (SIGTRAP `stop: false`, SIGUSR1 `stop: true, pass:
/// false`) with a breakpoint on `tick` and continue to its hit. Returns the state and
/// whether SIGTRAP is in the main thread's `SigBlk` then.
async fn pthread_trap_719_hit(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, bool) {
    let (state, _root) = pthread_state(name, "t719", PTHREAD_TRAP_719_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "t719", "args": [mode] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP"], "stop": false }),
    )
    .await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": true, "pass": false }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    if mode == "blocked" {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(
            (text(&r["kind"]), text(&r["signal"])),
            ("signal", "SIGUSR1"),
            "{stop}"
        );
    }
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "breakpoint", "{mode}: {stop}");
    assert_eq!(r["breakpoint_id"], bp["id"], "{mode}: {stop}");
    let sigblk = proc_status(pid, "SigBlk:").expect("SigBlk");
    let mask = u64::from_str_radix(&sigblk, 16).expect("SigBlk hex");
    (state, mask & (1 << (libc::SIGTRAP - 1)) != 0)
}

// #719: glibc's `pthread_create` blocks every signal around `clone`, so the resume from
// the clone event stop sees SIGTRAP blocked; the program's restore of its mask unblocks
// it again before the `tick` hit. That trap's `force_sig` found SIGTRAP unblocked, so
// nothing is blocked again: SIGTRAP stays out of the program's mask, and the SIGTRAP it
// raises later (`stop: false`) reaches its handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hit_after_pthread_create_leaves_sigtrap_unblocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, blocked) = pthread_trap_719_hit("debug-719-free", "free").await;
    assert!(
        !blocked,
        "SIGTRAP left blocked in the program's mask at the hit"
    );
    let (seen, stop) = stops_to_exit(&state, 4).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?} {stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "blk").await, 0, "{seen:?}");
    assert_eq!(read_u64_at(&state, "c_trap").await, 1, "{seen:?}");
}

// #719 beside #657: a program that blocked SIGTRAP keeps it blocked past a hit after
// `pthread_create`. With a handler, `force_sig` resetting it proves SIGTRAP was blocked
// at the trap. At SIG_DFL, a stop after the thread's creation (SIGUSR1) resumes the
// thread with its own mask back, which loses nothing but SIGTRAP at the trap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hit_after_pthread_create_keeps_a_blocked_sigtrap_blocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["handled", "blocked"] {
        let (state, blocked) = pthread_trap_719_hit(&format!("debug-719-{mode}"), mode).await;
        assert!(blocked, "{mode}: SIGTRAP left unblocked at the hit");
        let (seen, stop) = stops_to_exit(&state, 4).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "exiting",
            "{mode}: {seen:?} {stop}"
        );
        assert_eq!(
            stop["stop_reason"]["exit_code"], 42,
            "{mode}: {seen:?} {stop}"
        );
        assert_eq!(read_u64_at(&state, "blk").await, 1, "{mode}: {seen:?}");
        tool(&state, "reset", json!({})).await;
    }
}

/// A program that blocked SIGTRAP itself, with no stop since. `thread` and `spawn`: the
/// block-all idiom of a program that waits for signals in one thread (`sigfillset`, so
/// SIGTRAP too, but not glibc's internal 32 and 33). `minus_usr1`: every signal but
/// SIGUSR1. `dfl`: SIGTRAP alone, at SIG_DFL. `handler`: SIGTRAP alone, with a handler
/// (the first trap in the process resets it for every thread). `spawn`: then
/// `posix_spawn` of `/bin/true` (the C library blocks every signal around its `clone`
/// too), `tick`, and the child is reaped. The others: then `pthread_create`, `tick` on
/// the main thread and `wtick` first thing on the new one, each recording SIGTRAP's bit
/// of its own mask after (`blk`, `wblk`). Exits 42 when every thread still had SIGTRAP
/// blocked.
const BLOCK_ALL_719_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <string.h>
#include <sys/wait.h>
extern char **environ;
volatile unsigned long ticks, wticks, blk, wblk;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void wtick(void) { wticks++; }
static unsigned long trap_blocked(void) {
    sigset_t s;
    pthread_sigmask(SIG_BLOCK, NULL, &s);
    return (unsigned long)sigismember(&s, SIGTRAP);
}
static void on_trap(int s) { (void)s; }
static void *worker(void *a) { (void)a; wtick(); wblk = trap_blocked(); return NULL; }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "thread";
    sigset_t s;
    sigfillset(&s);
    if (!strcmp(mode, "minus_usr1")) sigdelset(&s, SIGUSR1);
    if (!strcmp(mode, "dfl") || !strcmp(mode, "handler")) {
        sigemptyset(&s);
        sigaddset(&s, SIGTRAP);
    }
    if (!strcmp(mode, "handler")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = on_trap;
        sigaction(SIGTRAP, &sa, NULL);
    }
    pthread_sigmask(SIG_BLOCK, &s, NULL);
    if (!strcmp(mode, "spawn")) {
        pid_t child;
        char *args[] = {"true", NULL};
        if (posix_spawn(&child, "/bin/true", NULL, NULL, args, environ)) return 7;
        tick();
        blk = trap_blocked();
        waitpid(child, NULL, 0);
        return blk == 1 && ticks == 1 ? 42 : 43;
    }
    pthread_t t;
    if (pthread_create(&t, NULL, worker, NULL)) return 7;
    tick();
    blk = trap_blocked();
    pthread_join(t, NULL);
    return blk == 1 && wblk == 1 && ticks == 1 && wticks == 1 ? 42 : 43;
}
"#;

// #719 tester: a program that blocked SIGTRAP itself keeps it blocked past the first hit
// since the resume from a clone (or vfork) event stop, on the creating thread, and on
// the new thread at its first hit. The mask at those resumes is the C library's own
// block-all, not the program's: the thread is watched to its syscall stops until the
// program's mask is back, whether that blocks everything, all but SIGUSR1, or SIGTRAP
// alone (with a handler, which the first trap resets for both threads, or without).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hit_after_a_block_all_clone_keeps_sigtrap_blocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let both = &["tick", "wtick"][..];
    let mut failed = Vec::new();
    for (mode, sites) in [
        ("thread", both),
        ("spawn", &["tick"][..]),
        ("minus_usr1", both),
        ("dfl", both),
        ("handler", both),
    ] {
        let (state, _root) = pthread_state(
            &format!("debug-719-all-{mode}"),
            "t719a",
            BLOCK_ALL_719_FIXTURE,
        )
        .await;
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "t719a", "args": [mode] }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        for site in sites {
            tool(&state, "set_breakpoint", json!({ "addr": site })).await;
        }
        let mut seen = Vec::new();
        let mut lost = false;
        for _ in sites {
            let stop = cont(&state).await;
            let r = &stop["stop_reason"];
            assert_eq!(r["kind"], "breakpoint", "{mode}: {seen:?} {stop}");
            let tid = r["tid"].as_i64().expect("tid");
            let status = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/status"))
                .expect("task status");
            let sigblk = status
                .lines()
                .find_map(|l| l.strip_prefix("SigBlk:"))
                .expect("SigBlk")
                .trim()
                .to_string();
            let mask = u64::from_str_radix(&sigblk, 16).expect("SigBlk hex");
            seen.push(format!("{}@{tid}:{sigblk}", text(&r["location"])));
            lost |= mask & (1 << (libc::SIGTRAP - 1)) == 0;
        }
        let (more, stop) = stops_to_exit(&state, 4).await;
        let exit = &stop["stop_reason"]["exit_code"];
        if lost || stop["stop_reason"]["kind"] != "exiting" || exit != 42 {
            failed.push(format!("{mode}: hits {seen:?}, then {more:?}, exit {exit}"));
        }
        tool(&state, "reset", json!({})).await;
    }
    assert!(failed.is_empty(), "SIGTRAP lost: {failed:#?}");
}

/// A program that blocked SIGTRAP alone (and took a SIGUSR1 stop since, so a resume
/// records that), then a block-all of its own with raw `rt_sigprocmask` (signals 32 and
/// 33 too, as the C library's): a hit on `inner` there resumes the thread watched to its
/// syscall stops, and 40 `getppid` calls spend every one of them. Its mask is put back
/// with no stop since, then two `pthread_create` calls in a row, `tick`, and SIGTRAP's
/// bit of the mask is recorded in `blk`. Exits 42 when SIGTRAP was still blocked.
const BUDGET_734_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <sys/syscall.h>
#include <unistd.h>
volatile unsigned long ticks, inners, blk;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void inner(void) { inners++; }
static void *idle(void *a) { (void)a; return NULL; }
static unsigned long trap_blocked(void) {
    sigset_t s;
    pthread_sigmask(SIG_BLOCK, NULL, &s);
    return (unsigned long)sigismember(&s, SIGTRAP);
}
int main(void) {
    unsigned long trap = 1UL << (SIGTRAP - 1), all = ~0UL, old = 0;
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &trap, NULL, 8);
    raise(SIGUSR1);
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &all, &old, 8);
    inner();
    for (int i = 0; i < 40; i++) syscall(SYS_getppid);
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &old, NULL, 8);
    pthread_t a, b;
    if (pthread_create(&a, NULL, idle, NULL) || pthread_create(&b, NULL, idle, NULL)) return 7;
    tick();
    blk = trap_blocked();
    pthread_join(a, NULL);
    pthread_join(b, NULL);
    return blk == 1 && ticks == 1 && inners == 1 ? 42 : 43;
}
"#;

// #734: the watch of a block-all has its own budget. One block-all (the program's own,
// around 40 syscalls) spends all of the watch's stops; the thread then restores its
// mask with no stop, so nothing reset the spent budget before #734, and the C library's
// block-alls of the next two `pthread_create` calls went unwatched: the `tick` hit after
// them compared against the block-all mask and left the program's SIGTRAP unblocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_mask_watch_does_not_carry_into_the_next_block_all() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-734-budget", "t734", BUDGET_734_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "t734" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": true, "pass": false }),
    )
    .await;
    let inner = tool(&state, "set_breakpoint", json!({ "addr": "inner" })).await;
    let tick = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(
        (text(&r["kind"]), text(&r["signal"])),
        ("signal", "SIGUSR1"),
        "{stop}"
    );
    for bp in [&inner, &tick] {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "breakpoint", "{stop}");
        assert_eq!(r["breakpoint_id"], bp["id"], "{stop}");
    }
    let sigblk = proc_status(pid, "SigBlk:").expect("SigBlk");
    let mask = u64::from_str_radix(&sigblk, 16).expect("SigBlk hex");
    let (seen, stop) = stops_to_exit(&state, 4).await;
    assert!(
        mask & (1 << (libc::SIGTRAP - 1)) != 0,
        "SIGTRAP unblocked at the hit after the pthread_creates: SigBlk {sigblk}, then {seen:?}"
    );
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?} {stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "blk").await, 1, "{seen:?}");
}

/// A program that blocked SIGTRAP alone (and took a SIGUSR1 stop since, so a resume
/// records that), then a block-all of its own with raw `rt_sigprocmask` (signals 32 and
/// 33 too), a hit on `inner` there, and an `rt_sigprocmask(SIG_SETMASK)` whose set is a
/// `PROT_NONE` page: the call fails with EFAULT and the block-all stays. Then `tick`, and
/// SIGTRAP's bit of the mask is recorded in `blk`. Exits 42 when SIGTRAP was still
/// blocked and the call failed.
const EFAULT_740_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>
volatile unsigned long ticks, inners, blk, err;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void inner(void) { inners++; }
static unsigned long trap_blocked(void) {
    unsigned long m = 0;
    syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, &m, 8);
    return (m >> (SIGTRAP - 1)) & 1;
}
int main(void) {
    unsigned long trap = 1UL << (SIGTRAP - 1), all = ~0UL, zero = 0;
    void *none = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (none == MAP_FAILED) return 7;
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &trap, NULL, 8);
    raise(SIGUSR1);
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &all, NULL, 8);
    inner();
    if (syscall(SYS_rt_sigprocmask, SIG_SETMASK, none, NULL, 8) == 0) return 8;
    err = errno;
    tick();
    blk = trap_blocked();
    syscall(SYS_rt_sigprocmask, SIG_SETMASK, &zero, NULL, 8);
    return blk == 1 && err == EFAULT && ticks == 1 && inners == 1 ? 42 : 43;
}
"#;

// #740 tester: the watch works out a mask restore's new mask at its entry stop from the
// set it points to. Read with a forced access (`PTRACE_PEEKDATA`), a `PROT_NONE` set
// read as zeros, while the call itself fails with EFAULT: the thread was taken to have
// left its block-all with SIGTRAP unblocked, and the `tick` hit left the program's
// SIGTRAP unblocked. Read as the call reads it, the failed read keeps the thread watched
// to the call's exit stop, which shows the block-all still in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mask_restore_that_faults_keeps_the_thread_watched() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-740-efault", "t740", EFAULT_740_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "t740" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": true, "pass": false }),
    )
    .await;
    let inner = tool(&state, "set_breakpoint", json!({ "addr": "inner" })).await;
    let tick = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(
        (text(&r["kind"]), text(&r["signal"])),
        ("signal", "SIGUSR1"),
        "{stop}"
    );
    for bp in [&inner, &tick] {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "breakpoint", "{stop}");
        assert_eq!(r["breakpoint_id"], bp["id"], "{stop}");
    }
    let sigblk = proc_status(pid, "SigBlk:").expect("SigBlk");
    let mask = u64::from_str_radix(&sigblk, 16).expect("SigBlk hex");
    let (seen, stop) = stops_to_exit(&state, 4).await;
    assert!(
        mask & (1 << (libc::SIGTRAP - 1)) != 0,
        "SIGTRAP unblocked at the hit after the failed restore: SigBlk {sigblk}, then {seen:?}"
    );
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?} {stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "blk").await, 1, "{seen:?}");
}

/// `f` (an entry `push`) run as SIGUSR1's handler 20 times, with SIGTRAP blocked all
/// along and a thread-directed SIGTRAP timer posting every 50 us: SIGTRAP is pending
/// again within each stop (#677 N16, the P22 shape: a SIGTRAP storm whose handler a
/// signal running `f` interrupted, here with SIGTRAP blocked throughout). A handler's
/// entry returns to `__restore_rt`, which follows no call: each hit that merges into the
/// pending SIGTRAP is ambiguous.
const BLOCKED_TRAP_TIMER_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif
#define RUNS 20
volatile unsigned long sink, entries;
volatile long cnt;
__attribute__((noinline)) long g(void) { return --cnt > 0 ? cnt : 0; }
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void f(int s) { long x; (void)s; cnt = 1000; do { x = g(); h(x); } while (x); entries++; }
int main(void) {
    struct sigaction su;
    memset(&su, 0, sizeof su);
    su.sa_handler = f;
    sigaction(SIGUSR1, &su, NULL);
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, NULL);
    struct sigevent sev;
    memset(&sev, 0, sizeof sev);
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = SIGTRAP;
    sev.sigev_notify_thread_id = syscall(SYS_gettid);
    int id;
    if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &id)) return 8;
    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = 50000;
    its.it_interval.tv_nsec = 50000;
    if (syscall(SYS_timer_settime, id, 0, &its, NULL)) return 9;
    for (int i = 0; i < RUNS; i++) raise(SIGUSR1);
    syscall(SYS_timer_delete, id);
    return entries == RUNS ? 42 : 43;
}
"#;

/// Breakpoint on `f` of a fixture launched in `state`, with SIGTRAP and SIGUSR1 passed
/// through (`stop: false`). Asserts its site holds the entry `push`.
async fn entry_push_breakpoint(state: &Arc<Mutex<AppState>>) -> (Value, u64) {
    tool(
        state,
        "signal_policy",
        json!({ "signals": ["SIGTRAP", "SIGUSR1"], "stop": false, "pass": true }),
    )
    .await;
    let bp = tool(state, "set_breakpoint", json!({ "addr": "f" })).await;
    let site = bp["addr"].as_u64().unwrap_or_else(|| panic!("{bp}"));
    let dis = tool(state, "disassemble", json!({ "addr": site, "count": 1 })).await;
    let first = text(&dis["instructions"][0]["text"]).to_string();
    assert!(first.starts_with("push"), "f's site holds {first}: {dis}");
    (bp, site)
}

/// An ambiguous stop one past `site`, an entry `push` reached as SIGUSR1's handler: its
/// `note` gives the alignment hint (#677 N13), and RSP is 8 mod 16 (the push has not
/// run). Resolved as the note says: RIP back on the site; returns the arguments of the
/// `continue` that ends it, `{signal: "suppress"}`.
async fn resolve_handler_entry_merge(
    state: &Arc<Mutex<AppState>>,
    site: u64,
    stop: &Value,
) -> Value {
    let note = text(&stop["stop_reason"]["note"]);
    assert!(
        note.contains("rsp 8 mod 16 here means the push has not run")
            && note.contains("does not hold for a function entered with a misaligned stack"),
        "no alignment hint: {stop}"
    );
    let regs = tool(state, "get_regs", json!({})).await;
    let (rip, rsp) = (regs["regs"]["rip"].as_u64(), regs["regs"]["rsp"].as_u64());
    assert_eq!(rip, Some(site + 1), "not one past the site: {stop}");
    assert_eq!(rsp.map(|sp| sp % 16), Some(8), "the push has run: {stop}");
    tool(state, "set_regs", json!({ "regs": { "rip": site } })).await;
    json!({ "timeout_ms": 30000, "signal": "suppress" })
}

// #677 N16: an ambiguous stop resolved as the hit (RIP back on the site, the signal
// suppressed) resumes the thread onto the site's `int3` with SIGTRAP blocked and nothing
// delivered, so that `int3` is the first instruction to run. A timer posting SIGTRAP
// again during the stop made the `int3` merge into it once more: the same ambiguous stop
// came back after every resolution, forever (one run did 49,999 rounds with one hit).
// That first stop one past the site, RSP unchanged, is now the hit: one ambiguous stop
// at most per run of `f`, one hit per run, and the target exits 42.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolved_merge_is_the_hit_under_a_blocked_sigtrap_timer() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-677-blocked-timer",
        "t677t",
        BLOCKED_TRAP_TIMER_FIXTURE,
    )
    .await;
    tool(&state, "launch", json!({ "binary": "t677t" })).await;
    let (bp, site) = entry_push_breakpoint(&state).await;
    let (mut ambiguous, mut in_a_row, mut seen) = (0u32, 0u32, Vec::new());
    let mut args = json!({ "timeout_ms": 30000 });
    let mut stop = Value::Null;
    for _ in 0..2000 {
        stop = within(
            &state,
            std::time::Duration::from_secs(60),
            tool(&state, "continue", args),
        )
        .await
        .expect("continue returned");
        args = json!({ "timeout_ms": 30000 });
        let r = &stop["stop_reason"];
        seen.push(format!("{}:{}", text(&r["kind"]), r["breakpoint_id"]));
        if r["kind"] == "exiting" || r["kind"] == "exited" || r["kind"] == "signaled" {
            break;
        }
        if r["breakpoint_id"] == bp["id"] {
            in_a_row = 0;
            continue;
        }
        if unfinished_step_off(r) {
            continue;
        }
        assert!(
            r["kind"] == "signal" && text(&r["note"]).contains("cannot tell"),
            "{seen:?}: {stop}"
        );
        ambiguous += 1;
        in_a_row += 1;
        // Bounded: the resolution's own `int3` used to merge again every time.
        assert!(
            in_a_row < 3,
            "{in_a_row} ambiguous stops in a row: the resolution's int3 merged into the \
             timer's SIGTRAP again ({ambiguous} ambiguous stops in all): {stop}"
        );
        args = resolve_handler_entry_merge(&state, site, &stop).await;
    }
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap())
        .unwrap_or(0);
    let entries = read_u64_at(&state, "entries").await;
    eprintln!("{hits} hits, {entries} runs of f, {ambiguous} ambiguous stops");
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?}: {stop}");
    assert!(ambiguous > 0, "no merge to resolve: {seen:?}");
    assert_eq!((hits, entries), (20, 20), "{seen:?}");
}

/// `f` (an entry `push`) run once as SIGUSR1's handler with SIGTRAP blocked and pending
/// (`raise`): its hit merges into that SIGTRAP. Then the program installs its SIGTRAP
/// handler again (the merge reset it to SIG_DFL, the kernel's doing, #665) and unblocks
/// SIGTRAP: the handler counts the SIGTRAPs it takes.
const BLOCKED_TRAP_ONCE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
volatile unsigned long sink, entries, c_trap;
volatile long cnt;
static struct sigaction trap_sa;
__attribute__((noinline)) long g(void) { return --cnt > 0 ? cnt : 0; }
__attribute__((noinline)) void h(long x) { sink += x; }
__attribute__((noinline, optimize("O1"))) void f(int s) { long x; (void)s; cnt = 1000; do { x = g(); h(x); } while (x); entries++; }
static void on_trap(int s, siginfo_t *si, void *u) { (void)s; (void)si; (void)u; c_trap++; }
int main(void) {
    trap_sa.sa_sigaction = on_trap;
    trap_sa.sa_flags = SA_SIGINFO;
    sigaction(SIGTRAP, &trap_sa, NULL);
    struct sigaction su;
    memset(&su, 0, sizeof su);
    su.sa_handler = f;
    sigaction(SIGUSR1, &su, NULL);
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, NULL);
    raise(SIGTRAP);
    raise(SIGUSR1);
    sigaction(SIGTRAP, &trap_sa, NULL);
    sigprocmask(SIG_UNBLOCK, &s, NULL);
    return entries == 1 && c_trap == 1 ? 42 : 43;
}
"#;

// #677 N16: a SIGTRAP of the program's sent while an ambiguous stop is being resolved
// (as a timer's lands during the stop) is pending, blocked, when the resolution resumes
// the thread onto the site's `int3`: the `int3` merges into it. That stop is the hit
// (it used to come back as the same ambiguous stop), and the SIGTRAP it merged into goes
// back to the program, blocked and pending, never swallowed: once the program unblocks
// SIGTRAP its handler takes it exactly once (the SIGTRAP the first merge took and the
// one sent meanwhile are one, as the kernel keeps one pending SIGTRAP).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_sigtrap_sent_during_a_resolution_is_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-677-sent-once", "t677o", BLOCKED_TRAP_ONCE_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t677o" })).await["pid"]
        .as_i64()
        .unwrap();
    let (bp, site) = entry_push_breakpoint(&state).await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert!(
        r["kind"] == "signal" && text(&r["note"]).contains("blocks SIGTRAP again"),
        "the hit did not merge: {stop}"
    );
    let args = resolve_handler_entry_merge(&state, site, &stop).await;
    thread_sigqueue(pid, pid, libc::SIGTRAP, 677);
    let stop = within(
        &state,
        std::time::Duration::from_secs(60),
        tool(&state, "continue", args),
    )
    .await
    .expect("continue returned");
    assert_eq!(
        stop["stop_reason"]["breakpoint_id"], bp["id"],
        "the resolution's int3 is not the hit: {stop}"
    );
    let (seen, stop) = stops_to_exit(&state, 8).await;
    assert_eq!(stop["stop_reason"]["exit_code"], 42, "{seen:?} {stop}");
    assert_eq!(read_u64_at(&state, "c_trap").await, 1, "{seen:?}");
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(1), "{seen:?}");
}
