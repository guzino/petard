// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Hardware and software breakpoints at one address, and steps landing on them.

use super::*;

/// One breakpoint stop on `tick` with a hardware and a software breakpoint there (#578):
/// kind, breakpoint_id, also_hit, tid and the (hardware, software) hit counts at the stop.
#[derive(Debug)]
struct SiteStop {
    kind: String,
    id: Value,
    also_hit: Value,
    tid: i64,
    hits: (u64, u64),
}

/// `continue` to a clean exit; every breakpoint stop must sit on `tick` (RIP on it).
async fn site_stops_to_exit(
    state: &Arc<Mutex<AppState>>,
    tick: u64,
    (hw, sw): (u64, u64),
    stdout: &str,
    most: usize,
) -> Vec<SiteStop> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            kind @ ("breakpoint" | "hardware_breakpoint") => {
                let regs = tool(state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{stop}");
                let hits = {
                    let app = state.lock().await;
                    let count = |id| app.session.hit_count(id).expect("breakpoint exists");
                    (count(hw), count(sw))
                };
                stops.push(SiteStop {
                    kind: kind.to_string(),
                    id: reason["breakpoint_id"].clone(),
                    also_hit: reason["also_hit"].clone(),
                    tid: reason["tid"].as_i64().unwrap_or_default(),
                    hits,
                });
            }
            "exiting" | "thread_exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= most, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], stdout, "{out}");
    stops
}

/// `(kind, breakpoint_id, also_hit, hits)` of each stop.
fn site_rows(stops: &[SiteStop]) -> Vec<(&str, Value, Value, (u64, u64))> {
    stops
        .iter()
        .map(|s| (s.kind.as_str(), s.id.clone(), s.also_hit.clone(), s.hits))
        .collect()
}

/// Launch `bin` built from `src` with `stop_at_exit`, then plant a hardware and a
/// software breakpoint on `tick` in the given order. Returns state, `tick` and the
/// (hardware, software) ids.
async fn hw_and_sw_on_tick(
    name: &str,
    (bin, src): (&str, &str),
    stop_at_exit: &str,
    hw_first: bool,
    hw_condition: Option<&str>,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, bin, src).await;
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": stop_at_exit }),
    )
    .await;
    let tick = symbol_addr(&state, "tick").await;
    let mut hw_args = json!({ "addr": "tick", "kind": "hardware" });
    if let Some(cond) = hw_condition {
        hw_args["condition"] = json!(cond);
    }
    let sw_args = json!({ "addr": tick });
    let (hw, sw) = if hw_first {
        let hw = tool(&state, "set_breakpoint", hw_args).await;
        (hw, tool(&state, "set_breakpoint", sw_args).await)
    } else {
        let sw = tool(&state, "set_breakpoint", sw_args).await;
        (tool(&state, "set_breakpoint", hw_args).await, sw)
    };
    assert_eq!(hw["kind"], "hardware", "{hw}");
    assert_eq!(sw["kind"], "software", "{sw}");
    let ids = (hw["id"].as_u64().unwrap(), sw["id"].as_u64().unwrap());
    (state, tick, ids)
}

/// A hardware and a software breakpoint at one address (#578): each trip through the
/// site is one stop on it, reporting the lower id with the other in `also_hit`, and
/// counts one hit for each. The step-off runs the real instruction with the hardware
/// slot masked, so the target runs all six ticks to a clean exit, in every
/// `stop_at_exit` mode and whichever breakpoint was set first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_share_an_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads", "never"] {
        for hw_first in [true, false] {
            let name = format!("debug-hw-sw-{mode}-{hw_first}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, mode, hw_first, None).await;
            let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 6).await;
            let (kind, id, other) = if hw_first {
                ("hardware_breakpoint", hw, sw)
            } else {
                ("breakpoint", sw, hw)
            };
            let want: Vec<_> = (1..=6u64)
                .map(|n| (kind, json!(id), json!([other]), (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{mode} hw_first={hw_first}");
        }
    }
}

/// The hardware id's condition is its own (#578): a false one leaves the software id to
/// report the stop, and both still count every trip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_conditions_at_one_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let fixture = ("ticker", TICKER_FIXTURE);
    let cond = Some("rdi == 3");
    let (state, tick, (hw, sw)) =
        hw_and_sw_on_tick("debug-hw-sw-cond", fixture, "process", true, cond).await;
    let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 6).await;
    let want: Vec<_> = (1..=6u64)
        .map(|n| match n {
            3 => ("hardware_breakpoint", json!(hw), json!([sw]), (n, n)),
            _ => ("breakpoint", json!(sw), Value::Null, (n, n)),
        })
        .collect();
    assert_eq!(site_rows(&stops), want);
}

/// Two threads through a site with a hardware and a software breakpoint (#578): twelve
/// stops, six per worker, each counting one hit for both ids, and a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_share_an_address_across_threads() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-hw-sw-mt-{mode}");
        let fixture = ("tickers", TWO_TICKERS_FIXTURE);
        let (state, tick, (hw, sw)) = hw_and_sw_on_tick(&name, fixture, mode, true, None).await;
        let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=42\n", 12).await;
        let want: Vec<_> = (1..=12u64)
            .map(|n| ("hardware_breakpoint", json!(hw), json!([sw]), (n, n)))
            .collect();
        assert_eq!(site_rows(&stops), want, "{mode}");
        let mut per_tid = std::collections::BTreeMap::<i64, usize>::new();
        for s in &stops {
            *per_tid.entry(s.tid).or_default() += 1;
        }
        let per_tid: Vec<usize> = per_tid.into_values().collect();
        assert_eq!(per_tid, [6, 6], "{mode}: {stops:?}");
    }
}

/// `step` until the current thread's RIP is back on `tick` (#596), at most 200 times;
/// every step before that must be a plain one. Returns the step that landed there.
async fn step_back_onto(state: &Arc<Mutex<AppState>>, tick: u64) -> Value {
    for _ in 0..200 {
        let step = tool(state, "step", json!({})).await;
        let regs = tool(state, "get_regs", json!({})).await;
        if regs["regs"]["rip"].as_u64() == Some(tick) {
            return step;
        }
        let reason = &step["stop_reason"];
        let plain = match text(&reason["kind"]) {
            "step" => true,
            "signal" => reason["signal"] == "SIGTRAP",
            _ => false,
        };
        assert!(plain, "{step}");
    }
    panic!("200 steps never came back to tick");
}

/// Leave the stop a step made on `tick`. `step` runs the instruction there (`push
/// rbp`) once, without a hit: RIP one byte on. `continue` stops on the next call's pass
/// (`rdi` 3), never on the same one again.
async fn leave_landing(state: &Arc<Mutex<AppState>>, tick: u64, by_step: bool) -> Value {
    if by_step {
        let step = tool(state, "step", json!({})).await;
        assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
        let regs = tool(state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
        step
    } else {
        let stop = cont(state).await;
        let regs = tool(state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{stop} {regs}");
        assert_eq!(regs["regs"]["rdi"].as_u64(), Some(3), "{stop} {regs}");
        stop
    }
}

/// A `step` that lands on an armed software breakpoint (#596): from the hit on `tick`,
/// step until RIP is back on `tick` (the `call` of the next tick). That step is a hit
/// of the breakpoint, counted once, with RIP on `tick` (no rewind). The next `step`
/// runs `push rbp` once without counting again; or `continue` stops on the third call.
/// The target then runs to a clean exit with `ticks=21`: before the fix the `push` ran
/// twice and `tick`'s `ret` jumped into libc (SIGSEGV).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_software_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for by_step in [true, false] {
            let ctx = format!("{mode} by_step={by_step}");
            let name = format!("debug-step-onto-sw-{mode}-{by_step}");
            let (state, tick) = sw_on_tick(&name, ("ticker", TICKER_FIXTURE), mode).await;
            let first = cont(&state).await;
            assert_eq!(first["stop_reason"]["kind"], "breakpoint", "{ctx}: {first}");
            let id = first["stop_reason"]["breakpoint_id"].as_u64().expect("id");
            assert_eq!(hits_of(&state, (id, id)).await, (1, 1), "{ctx}");
            let landed = step_back_onto(&state, tick).await;
            let reason = &landed["stop_reason"];
            assert_eq!(reason["kind"], "breakpoint", "{ctx}: {landed}");
            assert_eq!(reason["breakpoint_id"], id, "{ctx}: {landed}");
            assert_eq!(reason["also_hit"], Value::Null, "{ctx}: {landed}");
            assert_eq!(hits_of(&state, (id, id)).await, (2, 2), "{ctx}");
            let left = leave_landing(&state, tick, by_step).await;
            let (from, most) = if by_step {
                assert_eq!(hits_of(&state, (id, id)).await, (2, 2), "{ctx}: {left}");
                (3, 4)
            } else {
                assert_eq!(left["stop_reason"]["kind"], "breakpoint", "{ctx}: {left}");
                assert_eq!(hits_of(&state, (id, id)).await, (3, 3), "{ctx}: {left}");
                (4, 3)
            };
            let stops = site_stops_to_exit(&state, tick, (id, id), "ticks=21\n", most).await;
            let want: Vec<_> = (from..=6u64)
                .map(|n| ("breakpoint", json!(id), Value::Null, (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{ctx}");
        }
    }
}

/// The same with a hardware execute breakpoint on `tick` too (#596 on #578's site): the
/// landing step is one hit of both ids, reported as a stop on that site under
/// `continue` is (the lower id, the other in `also_hit`). The next `step` runs `push
/// rbp` once with the DR slot masked, and the target runs to a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_hardware_and_software_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for hw_first in [true, false] {
            let ctx = format!("{mode} hw_first={hw_first}");
            let name = format!("debug-step-onto-hw-sw-{mode}-{hw_first}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, mode, hw_first, None).await;
            let (kind, id, other) = if hw_first {
                ("hardware_breakpoint", hw, sw)
            } else {
                ("breakpoint", sw, hw)
            };
            let first = cont(&state).await;
            assert_eq!(first["stop_reason"]["kind"], kind, "{ctx}: {first}");
            assert_eq!(hits_of(&state, (hw, sw)).await, (1, 1), "{ctx}");
            let landed = step_back_onto(&state, tick).await;
            let reason = &landed["stop_reason"];
            assert_eq!(reason["kind"], kind, "{ctx}: {landed}");
            assert_eq!(reason["breakpoint_id"], id, "{ctx}: {landed}");
            assert_eq!(reason["also_hit"], json!([other]), "{ctx}: {landed}");
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            leave_landing(&state, tick, true).await;
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 4).await;
            let want: Vec<_> = (3..=6u64)
                .map(|n| (kind, json!(id), json!([other]), (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{ctx}");
        }
    }
}

/// The hit counts of `ids` and the number of `log`'s hit_log rows.
async fn counts_and_log_rows(state: &Arc<Mutex<AppState>>, ids: &[u64], log: u64) -> Vec<u64> {
    let mut counts = Vec::new();
    for &id in ids {
        counts.push(hits_of(state, (id, id)).await.0);
    }
    let rows = tool(state, "hit_log", json!({ "breakpoint_id": log })).await;
    counts.push(rows["rows"].as_array().map_or(0, |r| r.len() as u64));
    counts
}

/// Three hardware ids on `tick` (a false condition, the lowest; a plain one; a `log`
/// one) and a software breakpoint there (#646, #652): a step landing on the site is one
/// hit of every id, reported as `continue` reports the site (the plain hardware id,
/// the software one in `also_hit`), and the log id writes one row per hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_several_hw_ids_and_a_sw_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-652-step-onto-hw-ids", "ticker", TICKER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let tick = symbol_addr(&state, "tick").await;
    let mut ids = Vec::new();
    for extra in [
        json!({ "kind": "hardware", "condition": "rdi == 100" }),
        json!({ "kind": "hardware" }),
        json!({ "kind": "hardware", "action": "log" }),
        json!({}),
    ] {
        let mut args = json!({ "addr": tick });
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        let bp = tool(&state, "set_breakpoint", args).await;
        ids.push(bp["id"].as_u64().unwrap_or_else(|| panic!("{bp}")));
    }
    let (plain, log, sw) = (ids[1], ids[2], ids[3]);
    let assert_site_stop = |stop: &Value, ctx: &str| {
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "hardware_breakpoint", "{ctx}: {stop}");
        assert_eq!(r["breakpoint_id"], plain, "{ctx}: {stop}");
        assert_eq!(r["also_hit"], json!([sw]), "{ctx}: {stop}");
    };
    let first = cont(&state).await;
    assert_site_stop(&first, "first");
    assert_eq!(counts_and_log_rows(&state, &ids, log).await, [1; 5]);
    let landed = step_back_onto(&state, tick).await;
    assert_site_stop(&landed, "landing");
    assert_eq!(counts_and_log_rows(&state, &ids, log).await, [2; 5]);
    leave_landing(&state, tick, true).await;
    assert_eq!(counts_and_log_rows(&state, &ids, log).await, [2; 5]);
    for n in 3..=6u64 {
        let stop = cont(&state).await;
        assert_site_stop(&stop, &format!("call {n}"));
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{stop}");
        assert_eq!(
            counts_and_log_rows(&state, &ids, log).await,
            [n; 5],
            "call {n}"
        );
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
}

/// A step that lands on a site whose ids would not stop there (#596): a false
/// condition and a `log` action. The hit is counted and logged, the step is reported
/// as a plain step (with `logged`), and the next `step` runs `push rbp` once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_conditional_breakpoint_counts_without_stopping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-onto-cond", "ticker", TICKER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let tick = symbol_addr(&state, "tick").await;
    let cond = json!({ "addr": tick, "condition": "rdi != 2" });
    let id = tool(&state, "set_breakpoint", cond).await["id"]
        .as_u64()
        .expect("id");
    let log = json!({ "addr": tick, "action": "log" });
    let log = tool(&state, "set_breakpoint", log).await["id"]
        .as_u64()
        .expect("log id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["breakpoint_id"], id, "{first}");
    assert_eq!(hits_of(&state, (id, log)).await, (1, 1));
    let landed = step_back_onto(&state, tick).await;
    let reason = &landed["stop_reason"];
    assert_eq!(reason["kind"], "step", "{landed}");
    assert_eq!(reason["signal"], "SIGTRAP", "{landed}");
    assert_eq!(reason["breakpoint_id"], Value::Null, "{landed}");
    assert_eq!(reason["logged"]["logged_hits"], 1, "{landed}");
    assert_eq!(hits_of(&state, (id, log)).await, (2, 2));
    leave_landing(&state, tick, true).await;
    assert_eq!(hits_of(&state, (id, log)).await, (2, 2));
    let stops = site_stops_to_exit(&state, tick, (id, log), "ticks=21\n", 4).await;
    let want: Vec<_> = (3..=6u64)
        .map(|n| ("breakpoint", json!(id), Value::Null, (n, n)))
        .collect();
    assert_eq!(site_rows(&stops), want);
}

/// `continue` to a clean exit printing `stdout`, at most `most` stops; returns the hit
/// counts of `ids` at the last stop before the exit.
async fn hits_at_exit(
    state: &Arc<Mutex<AppState>>,
    ids: &[u64],
    stdout: &str,
    most: usize,
) -> Vec<u64> {
    let mut last = Vec::new();
    for _ in 0..most {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                let out = tool(state, "read_output", json!({})).await;
                assert_eq!(out["stdout"]["text"], stdout, "{out}");
                return last;
            }
            "breakpoint" | "hardware_breakpoint" | "watchpoint" | "exiting" => {}
            _ => panic!("unexpected stop: {stop}"),
        }
        let app = state.lock().await;
        last = ids
            .iter()
            .map(|id| app.session.hit_count(*id).expect("breakpoint exists"))
            .collect();
    }
    panic!("no exit within {most} stops");
}

/// A hardware and a software breakpoint on `tick`, a step lands on it (#596), then
/// one of them is removed. The landing counted the hardware hit and left RF set, as
/// the CPU does after that breakpoint's own trap: with the software id (and its
/// step-off) gone, the next `step` or `continue` runs `push rbp` without tripping the
/// hardware slot again on the same pass. Either way the kept id counts six hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_hardware_and_software_breakpoint_then_remove_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for remove_sw in [true, false] {
        for by_step in [true, false] {
            let ctx = format!("remove_sw={remove_sw} by_step={by_step}");
            let name = format!("debug-step-onto-hw-sw-rm-{remove_sw}-{by_step}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, "process", true, None).await;
            cont(&state).await;
            step_back_onto(&state, tick).await;
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            let (gone, kept) = if remove_sw { (sw, hw) } else { (hw, sw) };
            tool(&state, "remove_breakpoint", json!({ "id": gone })).await;
            // With the software ids gone there is no step-off: a plain step.
            let left = if by_step && remove_sw {
                let step = tool(&state, "step", json!({})).await;
                assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{ctx}: {step}");
                assert_eq!(step["stop_reason"]["breakpoint_id"], Value::Null, "{step}");
                let regs = tool(&state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
                step
            } else {
                leave_landing(&state, tick, by_step).await
            };
            let want = if by_step { 2 } else { 3 };
            assert_eq!(hits_of(&state, (kept, kept)).await.0, want, "{ctx}: {left}");
            let last = hits_at_exit(&state, &[kept], "ticks=21\n", 8).await;
            assert_eq!(last, [6], "{ctx}");
        }
    }
}

/// A breakpoint's step-off that lands on the next armed site (#596): breakpoints on
/// `tick` and `tick+1`. The `step` off `tick` is a hit of `tick+1`, counted once; the
/// next `step` runs that instruction once, and both count six hits by the exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_landing_on_the_next_site_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-land", "ticker", TICKER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let tick = symbol_addr(&state, "tick").await;
    let b1 = tool(&state, "set_breakpoint", json!({ "addr": tick })).await["id"]
        .as_u64()
        .expect("id");
    let b2 = tool(&state, "set_breakpoint", json!({ "addr": tick + 1 })).await["id"]
        .as_u64()
        .expect("id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["breakpoint_id"], b1, "{first}");
    let step = tool(&state, "step", json!({})).await;
    let reason = &step["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{step}");
    assert_eq!(reason["breakpoint_id"], b2, "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
    assert_eq!(hits_of(&state, (b1, b2)).await, (1, 1));
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_ne!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
    assert_eq!(hits_of(&state, (b1, b2)).await, (1, 1));
    let last = hits_at_exit(&state, &[b1, b2], "ticks=21\n", 12).await;
    assert_eq!(last, [6, 6]);
}

const SIGNAL_HANDLER_FIXTURE: &str = r#"#include <signal.h>
#include <stdio.h>
#include <unistd.h>
volatile int handled;
void on_usr1(int s) { (void)s; handled++; }
int main(void) {
    signal(SIGUSR1, on_usr1);
    kill(getpid(), SIGUSR1);
    kill(getpid(), SIGUSR1);
    printf("handled=%d\n", handled);
    return 0;
}
"#;

/// A `step` from a signal stop enters the handler (#596): with a breakpoint on the
/// handler, that is a hit of it, though the trap is not a TRAP_TRACE one. The next
/// `step` runs the handler's first instruction once, and the second signal's handler
/// run hits it again: two hits and `handled=2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_into_signal_handler_onto_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-sig-land", "sig", SIGNAL_HANDLER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "sig" })).await;
    let handler = symbol_addr(&state, "on_usr1").await;
    let id = tool(&state, "set_breakpoint", json!({ "addr": handler })).await["id"]
        .as_u64()
        .expect("id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["signal"], "SIGUSR1", "{first}");
    let step = tool(&state, "step", json!({})).await;
    let reason = &step["stop_reason"];
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(handler), "{step} {regs}");
    assert_eq!(reason["kind"], "breakpoint", "{step}");
    assert_eq!(reason["breakpoint_id"], id, "{step}");
    assert_eq!(hits_of(&state, (id, id)).await, (1, 1));
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(handler + 1), "{regs}");
    let mut last = Vec::new();
    for _ in 0..6 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            // The second SIGUSR1 stop, then its handler's hit.
            "signal" => assert_eq!(reason["signal"], "SIGUSR1", "{stop}"),
            "exiting" => {}
            "breakpoint" => last.push(hits_of(&state, (id, id)).await.0),
            _ => panic!("unexpected stop: {stop}"),
        }
    }
    assert_eq!(last, [2]);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "handled=2\n", "{out}");
}

/// A `step` that both trips a data watchpoint and lands on an armed site (#596): the
/// `call` into `tick` writes the watched return-address slot. The watchpoint is the
/// stop reported, with the breakpoint in `also_hit` and its hit counted; the next
/// `step` (or `continue`) runs `push rbp` once, and `tick` counts six hits by the exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_breakpoint_that_trips_a_watchpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for by_step in [true, false] {
        let name = format!("debug-step-watch-land-{by_step}");
        let (state, tick) = sw_on_tick(&name, ("ticker", TICKER_FIXTURE), "process").await;
        let first = cont(&state).await;
        let id = first["stop_reason"]["breakpoint_id"].as_u64().expect("id");
        let regs = tool(&state, "get_regs", json!({})).await;
        let rsp = regs["regs"]["rsp"].as_u64().expect("rsp");
        let w = json!({ "addr": rsp, "kind": "watch_write", "len": 8 });
        let w = tool(&state, "set_breakpoint", w).await["id"]
            .as_u64()
            .expect("watch id");
        let landed = step_back_onto(&state, tick).await;
        let reason = &landed["stop_reason"];
        assert_eq!(reason["kind"], "watchpoint", "{landed}");
        assert_eq!(reason["breakpoint_id"], w, "{landed}");
        assert_eq!(reason["also_hit"], json!([id]), "{landed}");
        assert_eq!(hits_of(&state, (id, w)).await, (2, 1));
        if by_step {
            leave_landing(&state, tick, true).await;
            assert_eq!(hits_of(&state, (id, w)).await, (2, 1));
        }
        let last = hits_at_exit(&state, &[id], "ticks=21\n", 200).await;
        assert_eq!(last, [6], "by_step={by_step}");
    }
}

/// What `push_watch_to_exit` saw: breakpoint stops per tid, and each watchpoint stop as
/// `(tid, old_hex, new_hex)`.
#[derive(Debug, Default)]
struct PushWatch {
    breakpoint_stops: std::collections::BTreeMap<i64, usize>,
    watch_hits: Vec<(i64, Value, Value)>,
}

/// `continue` to a clean exit through breakpoint stops on `tick` (#598). At the first
/// one, a write watchpoint goes on `[rsp-8]`: the slot the stopped thread's `push rbp`
/// at `tick` writes, which is the instruction the breakpoint's step-off runs. From then
/// on, the stop after each of that thread's breakpoint stops must be the watch hit, with
/// `pc_after` one byte into `tick` and the thread's `rbp` as the new value. After six
/// hits the watchpoint is removed (the exit path writes that stack slot as well).
async fn push_watch_to_exit(
    state: &Arc<Mutex<AppState>>,
    tick: u64,
    stop_kind: &str,
    also_hit: Value,
    stdout: &str,
) -> PushWatch {
    let mut seen = PushWatch::default();
    // (watch id, watched tid, the bytes the next hit must report as old).
    let mut watch: Option<(u64, i64, Value)> = None;
    // The watched thread's `rbp` at its last breakpoint stop, while its hit is due.
    let mut due: Option<u64> = None;
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        let kind = text(&reason["kind"]);
        let tid = reason["tid"].as_i64().unwrap_or_default();
        if let Some(rbp) = due.take() {
            let (id, watched, old) = watch.as_mut().expect("a hit is due on a watch");
            assert_eq!(kind, "watchpoint", "after {seen:?}: {stop}");
            assert_eq!(tid, *watched, "{stop}");
            let w = &reason["watch"];
            assert_eq!(reason["breakpoint_id"], *id, "{stop}");
            assert_eq!(w["pc_after"].as_u64(), Some(tick + 1), "{stop}");
            assert_eq!(w["old_hex"], *old, "{stop}");
            let n = seen.watch_hits.len() as u64 + 1;
            assert_eq!(w["hit_count"].as_u64(), Some(n), "{stop}");
            let new = json!(hex::encode(rbp.to_le_bytes()));
            assert_eq!(w["new_hex"], new, "{stop}");
            let regs = tool(state, "get_regs", json!({})).await;
            assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
            seen.watch_hits
                .push((tid, w["old_hex"].clone(), w["new_hex"].clone()));
            *old = new;
            if seen.watch_hits.len() == 6 {
                let id = *id;
                tool(state, "remove_breakpoint", json!({ "id": id })).await;
            }
            continue;
        }
        match kind {
            k if k == stop_kind => {
                assert_eq!(reason["also_hit"], also_hit, "{stop}");
                let regs = tool(state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{regs}");
                *seen.breakpoint_stops.entry(tid).or_default() += 1;
                if watch.is_none() {
                    let rsp = regs["regs"]["rsp"].as_u64().expect("rsp");
                    let w = tool(
                        state,
                        "set_breakpoint",
                        json!({ "addr": rsp - 8, "kind": "watch_write", "len": 8 }),
                    )
                    .await;
                    assert_eq!(w["kind"], "watch_write", "{w}");
                    let id = w["id"].as_u64().expect("watch id");
                    watch = Some((id, tid, w["current_hex"].clone()));
                }
                let watched = watch.as_ref().map(|w| w.1);
                if watched == Some(tid) && seen.watch_hits.len() < 6 {
                    due = regs["regs"]["rbp"].as_u64();
                    assert!(due.is_some(), "{regs}");
                }
            }
            "exiting" | "thread_exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {seen:?}: {stop}"),
        }
        let total: usize = seen.breakpoint_stops.values().sum();
        assert!(total <= 12, "{seen:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], stdout, "{out}");
    seen
}

/// Launch `bin` built from `src` with `stop_at_exit` and a software breakpoint on
/// `tick`. Returns state and `tick`.
async fn sw_on_tick(
    name: &str,
    (bin, src): (&str, &str),
    stop_at_exit: &str,
) -> (Arc<Mutex<AppState>>, u64) {
    let (state, _root) = pthread_state(name, bin, src).await;
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": stop_at_exit }),
    )
    .await;
    let tick = symbol_addr(&state, "tick").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(bp["kind"], "software", "{bp}");
    (state, tick)
}

/// The six hits of the watchpoint, all on one thread: the first old value is what the
/// slot held when the watchpoint was set, every later one the previous hit's new value.
fn assert_six_push_hits(seen: &PushWatch, ctx: &str) {
    assert_eq!(seen.watch_hits.len(), 6, "{ctx}: {seen:?}");
    for pair in seen.watch_hits.windows(2) {
        assert_eq!(pair[0].0, pair[1].0, "{ctx}: {seen:?}");
        assert_eq!(pair[1].1, pair[0].2, "{ctx}: {seen:?}");
    }
}

/// A software breakpoint's step-off that writes a watched address (#598): `push rbp` at
/// `tick` under the int3, `watch_write` on `[rsp-8]`. Each pass reports the breakpoint
/// and then the watch hit, with `pc_after` past the `push` and the right old and new
/// bytes; int3 is back after it, so the next pass stops on it again, and the target
/// runs all six ticks to a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_step_off_reports_its_watchpoint_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-sw-watch-{mode}");
        let fixture = ("ticker", TICKER_FIXTURE);
        let (state, tick) = sw_on_tick(&name, fixture, mode).await;
        let seen = push_watch_to_exit(&state, tick, "breakpoint", Value::Null, "ticks=21\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}

/// The same with a hardware execute breakpoint on `tick` too (#578's path): its stop
/// takes the int3 hit, and the step-off, run with that DR slot masked, reports the
/// watch hit instead of losing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_step_off_reports_its_watchpoint_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-hw-sw-watch-{mode}");
        let fixture = ("ticker", TICKER_FIXTURE);
        let (state, tick, (_, sw)) = hw_and_sw_on_tick(&name, fixture, mode, true, None).await;
        let kind = "hardware_breakpoint";
        let seen = push_watch_to_exit(&state, tick, kind, json!([sw]), "ticks=21\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}

/// Two workers through a software breakpoint, one worker's `push` slot watched (#598):
/// six watch hits on that worker, six breakpoint stops on each, and a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_step_off_reports_its_watchpoint_hit_across_threads() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-sw-watch-mt-{mode}");
        let fixture = ("tickers", TWO_TICKERS_FIXTURE);
        let (state, tick) = sw_on_tick(&name, fixture, mode).await;
        let seen = push_watch_to_exit(&state, tick, "breakpoint", Value::Null, "ticks=42\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6, 6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}
