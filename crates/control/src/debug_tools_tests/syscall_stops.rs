// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoints at syscalls, syscall-entry state and real-time signals.

use super::*;

/// `n` consecutive u64s of the array `name` in the target.
async fn read_u64s_636(state: &Arc<Mutex<AppState>>, name: &str, n: usize) -> Vec<u64> {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 * n })).await;
    hex::decode(text(&read["data_hex"]))
        .unwrap()
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// One stop of `stops_to_exit_636`: kind, signal, `siginfo.value`, `siginfo.code_name`.
type Stop636 = (String, String, Option<u64>, String);

/// From `first`, `continue` until the target is `exiting` (at most `max` stops). Returns
/// every stop and the last one.
async fn stops_to_exit_636(
    state: &Arc<Mutex<AppState>>,
    first: Value,
    max: usize,
) -> (Vec<Stop636>, Value) {
    let mut seen = Vec::new();
    let mut stop = first;
    for _ in 0..max {
        let r = &stop["stop_reason"];
        let kind = text(&r["kind"]).to_string();
        seen.push((
            kind.clone(),
            text(&r["signal"]).to_string(),
            r["siginfo"]["value"].as_u64(),
            text(&r["siginfo"]["code_name"]).to_string(),
        ));
        if matches!(kind.as_str(), "exiting" | "exited" | "signaled") {
            break;
        }
        stop = cont(state).await;
    }
    (seen, stop)
}

/// The real-time signal `SIGRTMIN + n` by name, as Petard reports it.
fn rt_name_636(n: i32) -> String {
    if n == 0 {
        "SIGRTMIN".to_string()
    } else {
        format!("SIGRTMIN+{n}")
    }
}

// #636 (1): thread B stops on a `syscall` breakpoint, and `step` on thread A steps B off
// only up to its syscall-entry stop. B is shown as it is: about to make `getpid`, with
// its number and arguments, not yet executed; not as a call that returned -ENOSYS. A
// write to rax there is flagged (the call overwrites it), and a step of B runs the call.
// A SIGSTOP someone else sends, held at the same kind of stop, is reported with the call
// it is at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_left_at_syscall_entry_shows_the_call_not_yet_made() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-entry", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["thr"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let at = bp["addr"].as_u64().unwrap();
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let b = hit["stop_reason"]["tid"].as_i64().unwrap();
    let threads = tool(&state, "list_threads", json!({})).await;
    let a = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["tid"].as_i64())
        .find(|&t| t != b && t != pid)
        .expect("spinner thread");
    tool(&state, "select_thread", json!({ "tid": a })).await;
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["tid"], a, "{step}");
    assert!(step["stop_reason"].get("syscall_entry").is_none(), "{step}");

    tool(&state, "select_thread", json!({ "tid": b })).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    let entry = &regs["syscall_entry"];
    assert_eq!(entry["name"], "getpid", "{regs}");
    assert_eq!(entry["nr"], 39, "{regs}");
    assert_eq!(entry["abi"], "x86_64", "{regs}");
    assert_eq!(entry["at_entry"], true, "{regs}");
    assert_eq!(entry["executed"], false, "{regs}");
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(at + 2), "{regs}");
    assert_eq!(regs["regs"]["orig_rax"], 39, "{regs}");
    let threads = tool(&state, "list_threads", json!({})).await;
    let row = |tid: i64| {
        threads["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["tid"] == tid)
            .cloned()
            .unwrap_or_else(|| panic!("{tid} in {threads}"))
    };
    let sc = row(b)["syscall"].clone();
    assert_eq!(sc["name"], "getpid", "{threads}");
    assert_eq!(sc["at_entry"], true, "{threads}");
    assert_eq!(sc["executed"], false, "{threads}");
    assert!(sc.get("interrupted").is_none(), "{threads}");
    assert_ne!(row(a)["syscall"]["at_entry"], true, "{threads}");

    // rax is no result yet: a write to it is flagged, and the call overwrites it.
    let w = tool(&state, "set_regs", json!({ "regs": { "rax": 1234 } })).await;
    assert!(text(&w["note"]).contains("syscall-entry"), "{w}");
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rax"].as_i64(), Some(pid), "{regs}");
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(at + 2), "{regs}");
    assert!(regs.get("syscall_entry").is_none(), "{regs}");

    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "thr_calls").await, 5);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);

    // A SIGSTOP from another process, pending at a `syscall` breakpoint: the step-off
    // holds it and enters the call, and the stop is reported at that entry.
    let (state, _root) = pthread_state("debug-636-entry-stop", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    foreign_sigstop(pid as i32, None);
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["signal"], "SIGSTOP", "{stop}");
    assert_eq!(reason["syscall_entry"]["name"], "getpid", "{stop}");
    assert_eq!(reason["syscall_entry"]["executed"], false, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "calls").await, 1);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
}

// #676 (1): an interrupt's SIGSTOP of Petard's still queued for the process is taken by a
// stopped thread resumed with nothing else to take (#675). Thread B, left at its
// syscall-entry stop by a `step` of thread A (#636), was resumed for it with PTRACE_CONT:
// it made the call (`getpid`) first, while the target was meant to be stopped, and
// stopped for the SIGSTOP past it. B now does not take it: it is still about to make
// the call, and A, in a signal-delivery-stop, takes the SIGSTOP instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_at_syscall_entry_does_not_take_a_queued_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-676-entry", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["thr"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let b = hit["stop_reason"]["tid"].as_i64().unwrap();
    let threads = tool(&state, "list_threads", json!({})).await;
    let a = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["tid"].as_i64())
        .find(|&t| t != b && t != pid)
        .expect("spinner thread");
    tool(&state, "select_thread", json!({ "tid": a })).await;
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    tool(&state, "select_thread", json!({ "tid": b })).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["syscall_entry"]["executed"], false, "{regs}");

    // A SIGSTOP of Petard's (sent from this process) queued for the process, as a lost
    // interrupt's is.
    // SAFETY: plain kill(2) to the traced target.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGSTOP) }, 0);
    wait_shared_pending(pid, libc::SIGSTOP);
    let b32 = b as i32;
    let s = state.clone();
    crate::tracer::run(move || s.blocking_lock().session.swallow_owed_sigstop_by(&[b32]))
        .await
        .unwrap();
    let regs = tool(&state, "get_regs", json!({})).await;
    let entry = &regs["syscall_entry"];
    assert_eq!(entry["name"], "getpid", "the call ran: {regs}");
    assert_eq!(entry["at_entry"], true, "{regs}");
    assert_eq!(entry["executed"], false, "{regs}");
    let shd = || {
        proc_status(pid, "ShdPnd:")
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .unwrap_or(0)
    };
    let stop_bit = 1u64 << (libc::SIGSTOP - 1);
    assert_ne!(shd() & stop_bit, 0, "B took the SIGSTOP");
    // A, resumed, must stop within the take's 100 ms grace; on a loaded machine it may
    // not be scheduled that soon (it is then stopped by a SIGSTOP of its own, and the
    // process's stays queued): try again.
    // The first try is made with the tracer late (`SWALLOW_LATE`): A is sent its prod
    // after it took the SIGSTOP. That prod is taken too, not left queued to be reported
    // as a SIGSTOP by the `continue` below (#676).
    crate::debug::SWALLOW_LATE.store(1, std::sync::atomic::Ordering::SeqCst);
    let a32 = a as i32;
    for _ in 0..20 {
        if shd() & stop_bit == 0 {
            break;
        }
        let s = state.clone();
        crate::tracer::run(move || s.blocking_lock().session.swallow_owed_sigstop_by(&[a32]))
            .await
            .unwrap();
    }
    let late_left = crate::debug::SWALLOW_LATE.swap(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(late_left, 0, "A's take was not late");
    assert_eq!(shd() & stop_bit, 0, "A did not take the SIGSTOP");

    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "thr_calls").await, 5);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
}

// #930: a SIGSTOP of Petard's queued to a thread at a syscall-entry stop (the all-stop's,
// sent while the thread was making a call, as thread start-up does) cannot be taken
// there; a `step` of that thread runs the call to its exit, past which it is still
// queued. The step takes it before it reports, as a `continue` does (#676): a user's
// SIGSTOP sent to the thread afterwards is reported, not merged into Petard's and
// swallowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_takes_its_threads_queued_sigstop_of_petards() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-930-step", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["thr"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let b = hit["stop_reason"]["tid"].as_i64().unwrap();
    let threads = tool(&state, "list_threads", json!({})).await;
    let a = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["tid"].as_i64())
        .find(|&t| t != b && t != pid)
        .expect("spinner thread");
    // A step of A first steps B off the breakpoint into its call's entry (#636).
    tool(&state, "select_thread", json!({ "tid": a })).await;
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    tool(&state, "select_thread", json!({ "tid": b })).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["syscall_entry"]["at_entry"], true, "{regs}");

    // The all-stop's SIGSTOP, queued to B at its syscall-entry stop.
    let b32 = b as i32;
    let s = state.clone();
    crate::tracer::run(move || s.blocking_lock().session.queue_own_sigstop_for_test(b32))
        .await
        .unwrap();
    let stop_bit = 1u64 << (libc::SIGSTOP - 1);
    let b_pending = || {
        std::fs::read_to_string(format!("/proc/{pid}/task/{b}/status"))
            .ok()
            .and_then(|st| {
                st.lines()
                    .find_map(|l| l.strip_prefix("SigPnd:"))
                    .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            })
            .unwrap_or(0)
    };
    assert_ne!(b_pending() & stop_bit, 0, "queued to B");
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(b), "{step}");
    assert_eq!(
        b_pending() & stop_bit,
        0,
        "the step left Petard's SIGSTOP queued"
    );

    // A user's SIGSTOP to B now is its own: reported by the next `continue`.
    foreign_sigstop(pid as i32, Some(b));
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(b), "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "thr_calls").await, 5);
}

// #636 (2): `step` from a `syscall` breakpoint runs the call and is reported as a step
// (`kind: "step"`), rip past the `syscall` and rax the call's result. With a second
// breakpoint on the `ret` right after it, the step lands there: that hit is the step's
// stop, and the next `continue` does not report it again. 40 calls, quiet and under a
// 50 µs timer storm.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_from_a_syscall_breakpoint_is_a_step_and_takes_the_next_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-step", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(
        regs["regs"]["rip"].as_u64(),
        bp["addr"].as_u64().map(|a| a + 2)
    );
    assert_eq!(regs["regs"]["rax"].as_i64(), Some(pid), "{regs}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");

    for us in ["0", "50"] {
        let name = format!("debug-636-step-adj-{us}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        tool(
            &state,
            "launch",
            json!({ "binary": "t636", "args": ["calls", us] }),
        )
        .await;
        let a = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
        let b = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+7" })).await;
        let (mut hits_a, mut landed_b) = (0u64, 0u64);
        let mut stop = cont(&state).await;
        for _ in 0..200 {
            let r = &stop["stop_reason"];
            if r["kind"] == "exiting" {
                break;
            }
            let calls = read_u64_at(&state, "calls").await;
            assert_eq!(r["kind"], "breakpoint", "us={us} call {calls}: {stop}");
            assert_eq!(
                r["breakpoint_id"], a["id"],
                "us={us} call {calls}: b repeated: {stop}"
            );
            assert_eq!(calls, hits_a, "us={us}: a repeated: {stop}");
            hits_a += 1;
            let step = within(
                &state,
                std::time::Duration::from_secs(20),
                tool(&state, "step", json!({})),
            )
            .await
            .expect("step returned");
            let s = &step["stop_reason"];
            assert_eq!(s["kind"], "breakpoint", "us={us}: {step}");
            assert_eq!(s["breakpoint_id"], b["id"], "us={us}: {step}");
            let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
            assert_eq!(rip, b["addr"].as_u64(), "us={us}: {step}");
            landed_b += 1;
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "us={us}: {stop}");
        assert_eq!((hits_a, landed_b), (40, 40), "us={us}");
        assert_eq!(read_u64_at(&state, "calls").await, 40);
    }
}

// #636 (3): real-time signals queued with values (`sigqueue`) while the target sits on a
// `syscall` breakpoint (a blocking `read` no signal restarts). `waitpid` used to fail
// with EINVAL on their stops. Each is reported once (`SIGRTMIN`, `SIGRTMIN+1`, with its
// `si_value` and SI_QUEUE) and delivered once with its value; the first interrupts the
// `read` (EINTR), and the hit is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_signals_with_values_at_a_syscall_breakpoint_are_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-sys", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let rt = libc::SIGRTMIN();
    sigqueue_636(pid, rt, 0x1111);
    sigqueue_636(pid, rt, 0x2222);
    sigqueue_636(pid, rt + 1, 0x3333);
    let first = cont(&state).await;
    let (seen, stop) = stops_to_exit_636(&state, first, 20).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
    // Each send once, with its value; one number's sends first in, first out (the
    // handler of SIGRTMIN blocks it, so SIGRTMIN+1 may come between its two).
    let reported: Vec<(String, u64)> = seen
        .iter()
        .filter(|s| s.0 == "signal")
        .map(|s| {
            assert_eq!(s.3, "SI_QUEUE", "{seen:?}");
            (s.1.clone(), s.2.expect("value"))
        })
        .collect();
    let of = |n: i32| -> Vec<u64> {
        reported
            .iter()
            .filter(|r| r.0 == rt_name_636(n))
            .map(|r| r.1)
            .collect()
    };
    assert_eq!(reported.len(), 3, "{seen:?}");
    assert_eq!(of(0), [0x1111, 0x2222], "{seen:?}");
    assert_eq!(of(1), [0x3333], "{seen:?}");
    assert!(seen.iter().all(|s| s.0 != "breakpoint"), "{seen:?}");
    assert_eq!(read_u64_at(&state, "n_rt").await, 3, "{seen:?}");
    let mut vals = read_u64s_636(&state, "rt_val", 3).await;
    vals.sort_unstable();
    assert_eq!(vals, [0x1111, 0x2222, 0x3333]);
    let codes = read_u64s_636(&state, "rt_code", 3).await;
    assert!(
        codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
        "{codes:x?}"
    );
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET);
}

// #636 (3): the same at an ordinary breakpoint (`tick`), quiet and with a 50 µs timer
// storm pending at every step-off (armed again per call and bounded, so the program
// still runs on one CPU, #725). Three values are queued at the first hit and three
// more at the tenth: each is reported once and delivered once with its value, and each
// of the 20 calls hits the breakpoint once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_signals_with_values_at_a_breakpoint_and_its_step_off_are_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let rt = libc::SIGRTMIN();
    for us in ["0", "50"] {
        let name = format!("debug-636-rt-bp-{us}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        let pid = tool(
            &state,
            "launch",
            json!({ "binary": "t636", "args": ["tick", us] }),
        )
        .await["pid"]
            .as_i64()
            .unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let mut stop = cont(&state).await;
        let (mut hits, mut reported) = (0u64, Vec::new());
        for _ in 0..200 {
            let r = &stop["stop_reason"];
            match text(&r["kind"]) {
                "exiting" => break,
                "breakpoint" => {
                    let calls = read_u64_at(&state, "calls").await;
                    assert_eq!(calls, hits, "us={us}: hit repeated: {stop}");
                    hits += 1;
                    if hits == 1 || hits == 10 {
                        let base = if hits == 1 { 0x100 } else { 0x200 };
                        sigqueue_636(pid, rt, base + 1);
                        sigqueue_636(pid, rt + 1, base + 2);
                        sigqueue_636(pid, rt + 2, base + 3);
                    }
                }
                "signal" => {
                    let name = text(&r["signal"]);
                    assert!(name.starts_with("SIGRTMIN"), "us={us}: {stop}");
                    assert_eq!(r["siginfo"]["code_name"], "SI_QUEUE", "{stop}");
                    reported.push(r["siginfo"]["value"].as_u64().expect("value"));
                }
                _ => panic!("us={us}: {stop}"),
            }
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "us={us}: {stop}");
        assert_eq!(hits, 20, "us={us}");
        reported.sort_unstable();
        let want = [0x101, 0x102, 0x103, 0x201, 0x202, 0x203];
        assert_eq!(reported, want, "us={us}");
        assert_eq!(read_u64_at(&state, "n_rt").await, 6, "us={us}");
        let alarms = read_u64_at(&state, "c_alrm").await;
        assert_eq!(alarms > 0, us != "0", "us={us}: {alarms} SIGALRMs");
        let mut vals = read_u64s_636(&state, "rt_val", 6).await;
        vals.sort_unstable();
        assert_eq!(vals, want, "us={us}");
        let codes = read_u64s_636(&state, "rt_code", 6).await;
        assert!(
            codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
            "{codes:x?}"
        );
    }
}

// #636 (3): `signal_policy` and `send_signal` take real-time signals by name
// (`SIGRTMIN+n`, `rtmin+n`, `SIGRTMAX-n`, `SIG<n>`), and their table lists every signal
// up to SIGRTMAX. A pass-through one is delivered without a stop, a sent one with a
// value is reported with it, and both reach the handler once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_and_send_signal_take_rt_signals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-policy", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    let rt = libc::SIGRTMIN();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let p = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["rtmin+1"], "stop": false }),
    )
    .await;
    assert_eq!(p["changed"][0]["signal"], rt_name_636(1), "{p}");
    assert_eq!(p["changed"][0]["signo"], rt + 1, "{p}");
    assert_eq!(p["changes"][rt_name_636(1)]["stop"], false, "{p}");
    let table = p["table"].as_array().unwrap();
    assert_eq!(table.len(), 64, "{p}");
    let row = |name: &str| table.iter().find(|r| r["signal"] == name).cloned();
    assert_eq!(row("SIGRTMAX").unwrap()["signo"], 64, "{p}");
    let rtmin = row("SIGRTMIN").unwrap();
    assert_eq!(
        (rtmin["stop"].clone(), rtmin["pass"].clone()),
        (json!(true), json!(true))
    );
    let err = call_tool(
        "signal_policy",
        json!({ "signals": ["SIGRTMIN+99"], "stop": false }),
        &state,
    )
    .await
    .expect_err("out of range");
    assert!(format!("{err:#}").contains("SIGRTMIN+99"), "{err:#}");
    let parsed = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGRTMAX-1"], "pass": true }),
    )
    .await;
    assert_eq!(parsed["changed"][0]["signo"], 63, "{parsed}");

    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGRTMIN", "value": 0x55 }),
    )
    .await;
    assert_eq!(sent["signal"], "SIGRTMIN", "{sent}");
    assert_eq!(sent["signo"], rt, "{sent}");
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": rt_name_636(1), "tid": pid, "value": 0x66 }),
    )
    .await;
    assert_eq!(sent["policy"]["stop"], false, "{sent}");
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": format!("SIG{}", rt + 2), "tid": pid }),
    )
    .await;
    assert_eq!(sent["signal"], rt_name_636(2), "{sent}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let first = cont(&state).await;
    let (seen, stop) = stops_to_exit_636(&state, first, 20).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
    let signals: Vec<&Stop636> = seen.iter().filter(|s| s.0 == "signal").collect();
    assert_eq!(signals.len(), 2, "SIGRTMIN+1 passes through: {seen:?}");
    assert!(
        signals
            .iter()
            .any(|s| s.1 == "SIGRTMIN" && s.2 == Some(0x55) && s.3 == "SI_QUEUE"),
        "{seen:?}"
    );
    assert!(
        signals
            .iter()
            .any(|s| s.1 == rt_name_636(2) && s.3 == "SI_TKILL"),
        "{seen:?}"
    );
    assert_eq!(read_u64_at(&state, "n_rt").await, 3, "{seen:?}");
    let sigs = read_u64s_636(&state, "rt_sig", 3).await;
    let vals = read_u64s_636(&state, "rt_val", 3).await;
    let mut got: Vec<(u64, u64)> = sigs.into_iter().zip(vals).collect();
    got.sort_unstable();
    let rt = rt as u64;
    assert_eq!(got[0], (rt, 0x55), "{got:x?}");
    assert_eq!(got[1], (rt + 1, 0x66), "{got:x?}");
    assert_eq!(got[2].0, rt + 2, "{got:x?}");
}

// #636 (4): a SIGSEGV (`tgkill`) or SIGBUS (`kill`) sent while the target sits on a
// `syscall` breakpoint is not the instruction's fault. It is reported once, with the
// siginfo it was sent with, and delivered once; the breakpoint's hit is not reported a
// second time for the same call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_fault_at_a_syscall_breakpoint_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (sig, via_kill) in [(libc::SIGSEGV, false), (libc::SIGBUS, true)] {
        let name = format!("debug-636-sent-fault-{sig}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
            .as_i64()
            .unwrap();
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        let rc = if via_kill {
            unsafe { libc::kill(pid as i32, sig) as libc::c_long }
        } else {
            unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) }
        };
        assert_eq!(rc, 0, "send {sig}");
        let first = cont(&state).await;
        let (seen, stop) = stops_to_exit_636(&state, first, 10).await;
        let want = if via_kill { "SI_USER" } else { "SI_TKILL" };
        let name = if via_kill { "SIGBUS" } else { "SIGSEGV" };
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
        assert_eq!(seen.len(), 2, "one signal stop, then the exit: {seen:?}");
        assert_eq!(
            (seen[0].0.as_str(), seen[0].1.as_str()),
            ("signal", name),
            "{seen:?}"
        );
        assert_eq!(seen[0].3, want, "{seen:?}");
        assert_eq!(read_u64_at(&state, "c_segv").await, 1, "{seen:?}");
        let code = if via_kill {
            libc::SI_USER
        } else {
            libc::SI_TKILL
        };
        assert_eq!(read_u64_at(&state, "segv_code").await as i64, code as i64);
        assert_eq!(
            read_u64_at(&state, "segv_pid").await,
            u64::from(std::process::id())
        );
        assert_eq!(read_u64_at(&state, "calls").await, 1);
        assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
        let hits = state
            .lock()
            .await
            .session
            .hit_count(bp["id"].as_u64().unwrap());
        assert_eq!(hits, Some(1), "{seen:?}");
    }
}

// #636 (review): a pass-through real-time signal (`stop: false, pass: true`) queued at an
// ordinary breakpoint. The step-off takes the first one before the instruction runs and
// delivers it on the next resume, from the step's SIGTRAP stop: it must keep the
// siginfo it was sent with (SI_QUEUE, its value), not read as the tracer's SI_USER with
// value 0. All six reach the handler once, in the order they were queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_through_rt_signal_taken_by_a_step_off_keeps_its_value() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-pass", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["tick"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let rt = libc::SIGRTMIN();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGRTMIN"], "stop": false, "pass": true }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut stop = cont(&state).await;
    let mut hits = 0u64;
    for _ in 0..40 {
        match text(&stop["stop_reason"]["kind"]) {
            "exiting" => break,
            "breakpoint" => {
                assert_eq!(read_u64_at(&state, "calls").await, hits, "{stop}");
                hits += 1;
                if hits == 1 {
                    for v in 1..=6 {
                        sigqueue_636(pid, rt, v);
                    }
                }
            }
            _ => panic!("{stop}"),
        }
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(hits, 20);
    assert_eq!(read_u64_at(&state, "n_rt").await, 6);
    let vals = read_u64s_636(&state, "rt_val", 6).await;
    assert_eq!(vals, [1, 2, 3, 4, 5, 6]);
    let codes = read_u64s_636(&state, "rt_code", 6).await;
    assert!(
        codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
        "{codes:x?}"
    );
}

/// `do_getpid` (`syscall` at +5) under a seccomp filter that traps `getpid`
/// (SECCOMP_RET_TRAP: a SIGSYS, the call skipped) three times (`seccomp`), or once with
/// a POSIX timer armed to send SIGSEGV with value 0x642 a second later (`timer`). The
/// handlers record each signal's si_code (and `si_syscall`, `si_value`).
const SYSCALL_642_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stddef.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
volatile unsigned long calls, last_ret, c_sys, sys_code, sys_nr, c_segv, segv_code, segv_val;
long do_getpid(void);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGSYS) {
        c_sys++;
        sys_code = (unsigned long)(long)si->si_code;
        sys_nr = (unsigned long)si->si_syscall;
    } else if (sig == SIGSEGV) {
        c_segv++;
        segv_code = (unsigned long)(long)si->si_code;
        segv_val = (unsigned long)si->si_value.sival_int;
    }
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "seccomp";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSYS, &sa, NULL);
    sigaction(SIGSEGV, &sa, NULL);
    if (!strcmp(mode, "timer")) {
        struct sigevent sev;
        memset(&sev, 0, sizeof sev);
        sev.sigev_notify = SIGEV_SIGNAL;
        sev.sigev_signo = SIGSEGV;
        sev.sigev_value.sival_int = 0x642;
        int id;
        if (syscall(SYS_timer_create, CLOCK_MONOTONIC, &sev, &id)) return 8;
        struct itimerspec its;
        memset(&its, 0, sizeof its);
        its.it_value.tv_sec = 1;
        if (syscall(SYS_timer_settime, id, 0, &its, NULL)) return 9;
        last_ret = (unsigned long)do_getpid();
        calls++;
        return 0;
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) return 7;
    struct sock_filter f[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = {4, f};
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog)) return 8;
    for (int i = 0; i < 3; i++) {
        last_ret = (unsigned long)do_getpid();
        calls++;
    }
    return 0;
}
"#;

// #642 (2): `step` over a `syscall` that seccomp traps ends in the SIGSYS, past the
// instruction. The step's own trap, raised behind that SIGSYS at the call's exit, is
// the step's: the next `continue` runs the handler and stops at the next hit, not at a
// stray `signal SIGTRAP`. The SIGSYS reaches the handler once, with its siginfo. From a
// breakpoint on the `syscall` (stepped off to its syscall-entry stop, then through the
// call) and from one on the instruction before it (a plain step over the `syscall`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_a_seccomp_trapped_syscall_leaves_no_stray_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (at, steps) in [("do_getpid+5", 1), ("do_getpid", 2)] {
        let (state, _root) = pthread_state(
            &format!("debug-642-seccomp-{steps}"),
            "t642",
            SYSCALL_642_FIXTURE,
        )
        .await;
        tool(
            &state,
            "launch",
            json!({ "binary": "t642", "args": ["seccomp"] }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": at })).await;
        let insn = symbol_addr(&state, "do_getpid").await + 5;
        let mut stop = cont(&state).await;
        let mut hits = 0;
        for _ in 0..10 {
            if stop["stop_reason"]["kind"] == "exiting" {
                break;
            }
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{at}: {stop}");
            hits += 1;
            let mut s = Value::Null;
            for _ in 0..steps {
                s = within(
                    &state,
                    std::time::Duration::from_secs(20),
                    tool(&state, "step", json!({})),
                )
                .await
                .expect("step returned");
            }
            let r = &s["stop_reason"];
            assert_eq!(r["kind"], "signal", "{at}: {s}");
            assert_eq!(r["signal"], "SIGSYS", "{at}: {s}");
            assert_eq!(r["siginfo"]["code"], 1, "SYS_SECCOMP: {s}");
            let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
            assert_eq!(rip, Some(insn + 2), "{at}: past the syscall: {s}");
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{at}: {stop}");
        assert_eq!(hits, 3, "{at}");
        assert_eq!(read_u64_at(&state, "calls").await, 3, "{at}");
        assert_eq!(read_u64_at(&state, "c_sys").await, 3, "{at}");
        assert_eq!(
            read_u64_at(&state, "sys_code").await,
            1,
            "{at}: SYS_SECCOMP"
        );
        assert_eq!(
            read_u64_at(&state, "sys_nr").await,
            libc::SYS_getpid as u64,
            "{at}"
        );
    }
}

/// One `do_getpid` under a seccomp filter that traps `getpid` (SIGSYS), then a pause.
/// Exits 42 when the handler ran once, with SYS_SECCOMP.
const SECCOMP_ONCE_657_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stddef.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>
volatile unsigned long c_sys, sys_code;
long do_getpid(void);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
static void on_sys(int sig, siginfo_t *si, void *uc) {
    (void)sig; (void)uc;
    c_sys++;
    sys_code = (unsigned long)(long)si->si_code;
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sys;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSYS, &sa, NULL);
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) return 7;
    struct sock_filter f[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getpid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = {4, f};
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog)) return 8;
    do_getpid();
    usleep(300000);
    return c_sys == 1 && sys_code == 1 ? 42 : 43;
}
"#;

// #657 (4): the step over a seccomp-trapped `syscall` takes the step's trap behind the
// SIGSYS. Its fallback when no trap comes in 2 s, a SIGSTOP of Petard's, is forced here
// (`SYSCALL_STEP_TRAP_TIMEOUT_FOR`): the trap still comes first, and that SIGSTOP stays
// queued. A `detach`, `continue` or `step` after it reports no SIGSTOP, delivers the
// SIGSYS once with SYS_SECCOMP, and does not leave a detached target stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_step_trap_timeout_leaves_no_sigstop_behind() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    struct Unset;
    impl Drop for Unset {
        fn drop(&mut self) {
            *crate::debug::SYSCALL_STEP_TRAP_TIMEOUT_FOR
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _unset = Unset;
    for how in ["detach", "continue", "step"] {
        let (state, _root) = pthread_state(
            &format!("debug-657-step-timeout-{how}"),
            "t657s",
            SECCOMP_ONCE_657_FIXTURE,
        )
        .await;
        let pid = tool(&state, "launch", json!({ "binary": "t657s" })).await["pid"]
            .as_i64()
            .unwrap();
        *crate::debug::SYSCALL_STEP_TRAP_TIMEOUT_FOR.lock().unwrap() = Some(pid as i32);
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{how}: {hit}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        let s = within(
            &state,
            std::time::Duration::from_secs(20),
            tool(&state, "step", json!({})),
        )
        .await
        .expect("step returned");
        assert_eq!(s["stop_reason"]["signal"], "SIGSYS", "{how}: {s}");
        assert_eq!(s["stop_reason"]["siginfo"]["code"], 1, "{how}: {s}");
        // The fallback ran: its SIGSTOP is still queued on the thread.
        let pending = proc_status(pid, "SigPnd:")
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .unwrap_or(0);
        assert_ne!(pending & (1 << (libc::SIGSTOP - 1)), 0, "{how}: {s}");
        if how == "detach" {
            tool(&state, "detach", json!({})).await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut st = String::new();
            while std::time::Instant::now() < deadline {
                st = proc_status(pid, "State:").unwrap_or_default();
                if st.is_empty() || st.starts_with('Z') || st.starts_with('T') {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if st.starts_with('T') {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            let status = detached_exit_status(pid as i32, std::time::Duration::from_secs(10))
                .await
                .unwrap_or(-1);
            assert!(!st.starts_with('T'), "detached target left stopped: {st}");
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 42,
                "SIGSYS delivered once with SYS_SECCOMP: {status:#x}"
            );
            continue;
        }
        let mut stop = tool(&state, how, json!({})).await;
        let mut seen = Vec::new();
        for _ in 0..10 {
            let r = &stop["stop_reason"];
            seen.push(format!("{}:{}", text(&r["kind"]), text(&r["signal"])));
            if r["kind"] == "exiting" {
                break;
            }
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{how}: {seen:?}");
        assert!(
            !seen
                .iter()
                .any(|s| s.contains("SIGSTOP") || s.starts_with("signal:SIGTRAP")),
            "{how}: {seen:?}"
        );
        assert_eq!(read_u64_at(&state, "c_sys").await, 1, "{how}: {seen:?}");
        assert_eq!(stop["stop_reason"]["exit_code"], 42, "{how}: {seen:?}");
    }
}

// #642 (1): a SIGSEGV a POSIX timer sends (SI_TIMER) while the target sits on a
// `syscall` breakpoint is no more the instruction's fault than a `kill`ed one (#636): it
// is reported once, with its siginfo, delivered once, and the hit is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_sent_fault_at_a_syscall_breakpoint_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-642-timer-fault", "t642", SYSCALL_642_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t642", "args": ["timer"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    // The timer fires while the target sits in the breakpoint's stop.
    let segv = 1u64 << (libc::SIGSEGV - 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let pending = || {
        proc_status(pid, "ShdPnd:")
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .is_some_and(|m| m & segv != 0)
    };
    while !pending() {
        assert!(
            std::time::Instant::now() < deadline,
            "the timer never fired"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let first = cont(&state).await;
    let (seen, stop) = stops_to_exit_636(&state, first, 10).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
    assert_eq!(seen.len(), 2, "one signal stop, then the exit: {seen:?}");
    assert_eq!(
        (seen[0].0.as_str(), seen[0].1.as_str()),
        ("signal", "SIGSEGV"),
        "{seen:?}"
    );
    assert_eq!(seen[0].2, Some(0x642), "{seen:?}");
    assert_eq!(seen[0].3, "SI_TIMER", "{seen:?}");
    assert_eq!(read_u64_at(&state, "c_segv").await, 1, "{seen:?}");
    assert_eq!(
        read_u64_at(&state, "segv_code").await as i64,
        libc::SI_TIMER as i64
    );
    assert_eq!(read_u64_at(&state, "segv_val").await, 0x642);
    assert_eq!(read_u64_at(&state, "calls").await, 1);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
    let hits = state
        .lock()
        .await
        .session
        .hit_count(bp["id"].as_u64().unwrap());
    assert_eq!(hits, Some(1), "{seen:?}");
}

/// A hardware breakpoint stop on a `syscall` leaves RF set so the `syscall` runs once
/// without tripping it again (#646). RF must not carry through the call to the `ret`
/// after it: a hardware breakpoint there stops every call too, a step from it also.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_syscall_with_rf_set_fires() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-646-rf-syscall", "t636", SIGNALS_636_FIXTURE).await;
    let launch = json!({ "binary": "t636", "args": ["calls"] });
    let pid = tool(&state, "launch", launch).await["pid"]
        .as_i64()
        .unwrap();
    let mut ids = Vec::new();
    for at in ["do_getpid+5", "do_getpid+7"] {
        let bp = tool(
            &state,
            "set_breakpoint",
            json!({ "addr": at, "kind": "hardware" }),
        )
        .await;
        ids.push(bp["id"].clone());
    }
    for call in 0..4 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], ids[0],
            "call {call}: {stop}"
        );
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_ne!(
            regs["regs"]["eflags"].as_u64().unwrap() & EFLAGS_RF,
            0,
            "{regs}"
        );
        // Odd calls step the `syscall` from the stop; even ones continue.
        let stop = if call % 2 == 1 {
            let step = tool(&state, "step", json!({})).await;
            assert_eq!(step["stop_reason"]["kind"], "step", "call {call}: {step}");
            cont(&state).await
        } else {
            cont(&state).await
        };
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "hardware_breakpoint", "call {call}: {stop}");
        assert_eq!(r["breakpoint_id"], ids[1], "call {call}: {stop}");
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(
            regs["regs"]["rax"].as_i64(),
            Some(pid),
            "call {call}: {regs}"
        );
        assert_eq!(read_u64_at(&state, "calls").await, call, "call {call}");
    }
}

/// Blocks SIGTRAP and raises one (pending, blocked), arms a 2 s ITIMER_REAL (a SIGALRM
/// with SI_KERNEL), opens an empty pipe (`pfd`) and spins. `do_getpid` and `do_read`
/// (`syscall` at +5) are only run by a test that moves RIP onto them.
const BLOCKED_TRAP_650_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>
volatile long pfd;
volatile char rbuf;
volatile int go;
volatile unsigned long c_alrm, alrm_code;
long do_read(int fd, void *buf, unsigned long n);
__asm__(".text\n.globl do_read\n.type do_read,@function\ndo_read:\n mov $0, %eax\n syscall\n ret\n.size do_read,.-do_read\n");
long do_getpid(void);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM) {
        c_alrm++;
        alrm_code = (unsigned long)(long)si->si_code;
    }
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGALRM, &sa, NULL);
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGTRAP);
    sigprocmask(SIG_BLOCK, &s, NULL);
    raise(SIGTRAP);
    struct itimerval it;
    memset(&it, 0, sizeof it);
    it.it_value.tv_sec = 2;
    setitimer(ITIMER_REAL, &it, NULL);
    int p[2];
    if (pipe(p)) return 6;
    pfd = p[0];
    while (!go) {}
    return 0;
}
"#;

// #650 review: `step` with RIP on a `syscall` (`getpid`, or a `read` of an empty pipe
// that would block) while a blocked SIGTRAP the program raised is pending and a kernel
// SIGALRM (SI_KERNEL, `stop: true`) comes first. The step ends in that SIGALRM before
// the call runs, RIP still on the `syscall`; the blocked SIGTRAP is no step trap to
// take, so the step neither runs the call (a `read` would hang the step) nor reports
// the program's SIGTRAP. The SIGALRM keeps its siginfo through to its handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_at_a_syscall_with_a_blocked_sigtrap_reports_the_signal_first() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (nr, func) in [(libc::SYS_getpid as u64, "do_getpid"), (0, "do_read")] {
        let (state, _root) = pthread_state(
            &format!("debug-650-blocked-trap-{nr}"),
            "t650",
            BLOCKED_TRAP_650_FIXTURE,
        )
        .await;
        let pid = tool(&state, "launch", json!({ "binary": "t650" })).await["pid"]
            .as_i64()
            .unwrap();
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGALRM"], "stop": true, "pass": true }),
        )
        .await;
        // Stopped in the spin loop by a timeout (no trap of its own).
        let t = within(
            &state,
            std::time::Duration::from_secs(20),
            tool(&state, "continue", json!({ "timeout_ms": 300 })),
        )
        .await
        .expect("continue returned");
        assert!(
            !matches!(
                text(&t["stop_reason"]["kind"]),
                "exiting" | "exited" | "signaled"
            ),
            "{t}"
        );
        let insn = symbol_addr(&state, func).await + 5;
        let fd = read_u64_at(&state, "pfd").await;
        let buf = symbol_addr(&state, "rbuf").await;
        tool(
            &state,
            "set_regs",
            json!({ "regs": { "rip": insn, "rax": nr, "rdi": fd, "rsi": buf, "rdx": 1 } }),
        )
        .await;
        let alrm = 1u64 << (libc::SIGALRM - 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pending = || {
            proc_status(pid, "ShdPnd:")
                .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
                .is_some_and(|m| m & alrm != 0)
        };
        while !pending() {
            assert!(std::time::Instant::now() < deadline, "no SIGALRM");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let step = within(
            &state,
            std::time::Duration::from_secs(15),
            tool(&state, "step", json!({})),
        )
        .await
        .unwrap_or_else(|| panic!("{func}: the step hung"));
        let r = &step["stop_reason"];
        assert_eq!(r["kind"], "signal", "{func}: {step}");
        assert_eq!(r["signal"], "SIGALRM", "{func}: {step}");
        assert_eq!(r["siginfo"]["code_name"], "SI_KERNEL", "{func}: {step}");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(insn), "{func}: the call has not run: {step}");
        // Taken once, not queued again (as Petard's SI_TKILL); the program's blocked
        // SIGTRAP is left pending as it was.
        let mask = |field: &str| {
            proc_status(pid, field)
                .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
                .unwrap_or(0)
        };
        let pending = mask("SigPnd:") | mask("ShdPnd:");
        assert_eq!(pending & alrm, 0, "{func}: SIGALRM queued again");
        assert_ne!(pending & (1 << (libc::SIGTRAP - 1)), 0, "{func}");
        tool(&state, "reset", json!({})).await;
    }
}
