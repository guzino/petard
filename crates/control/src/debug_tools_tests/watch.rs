// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Watchpoints hit by wide stores and beside hardware breakpoints.

use super::*;

/// `movaps %xmm0, gh(%rip)`: `0f 29 05` and a 32-bit displacement.
const MOVAPS_LEN: u64 = 7;

/// `set_breakpoint` with `args`; returns the new id.
async fn set_breakpoint_id(state: &Arc<Mutex<AppState>>, args: Value) -> u64 {
    let bp = tool(state, "set_breakpoint", args).await;
    bp["id"].as_u64().unwrap_or_else(|| panic!("{bp}"))
}

/// Launch the wide-store fixture with `stop_at_exit` and put an 8-byte `watch_write` on
/// `gh.a` and on `gh.b`, `a_extra` and `b_extra` merged into their arguments. Returns
/// state, `store16` and the (a, b) watch ids.
async fn wide_store_watched(
    name: &str,
    stop_at_exit: &str,
    a_extra: Value,
    b_extra: Value,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, "wide", WIDE_STORE_FIXTURE).await;
    let launch = json!({ "binary": "wide", "stop_at_exit": stop_at_exit });
    tool(&state, "launch", launch).await;
    let store16 = symbol_addr(&state, "store16").await;
    let mut ids = Vec::new();
    for (addr, extra) in [("gh", a_extra), ("gh+8", b_extra)] {
        let mut args = json!({ "addr": addr, "kind": "watch_write", "len": 8 });
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        ids.push(set_breakpoint_id(&state, args).await);
    }
    (state, store16, (ids[0], ids[1]))
}

/// What sits on `store16` besides the watchpoints: nothing (the plain watch trap), a
/// software breakpoint (the watch trap comes from its step-off), or a hardware and a
/// software one (#578: the hardware stop takes the int3 hit, the step-off is masked).
#[derive(Clone, Copy, Debug)]
enum WideSite {
    Plain,
    Software,
    HardwareAndSoftware,
}

/// Plant `site` on `store16`; returns the breakpoint stop it makes there:
/// `(kind, breakpoint_id, also_hit)`.
async fn plant_wide_site(
    state: &Arc<Mutex<AppState>>,
    store16: u64,
    site: WideSite,
) -> Option<(&'static str, u64, Value)> {
    match site {
        WideSite::Plain => None,
        WideSite::Software => {
            let sw = set_breakpoint_id(state, json!({ "addr": store16 })).await;
            Some(("breakpoint", sw, Value::Null))
        }
        WideSite::HardwareAndSoftware => {
            let hw = json!({ "addr": store16, "kind": "hardware" });
            let hw = set_breakpoint_id(state, hw).await;
            let sw = set_breakpoint_id(state, json!({ "addr": store16 })).await;
            Some(("hardware_breakpoint", hw, json!([sw])))
        }
    }
}

/// One stop of the wide-store fixture: its stop reason, the (a, b) watch hit counts and
/// RIP at that stop.
#[derive(Debug)]
struct WideStop {
    reason: Value,
    hits: (u64, u64),
    rip: u64,
}

/// `continue` to a clean exit printing `a=6 b=106`, at most `most` stops besides the
/// exit stops.
async fn wide_stops_to_exit(
    state: &Arc<Mutex<AppState>>,
    watches: (u64, u64),
    most: usize,
) -> Vec<WideStop> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = stop["stop_reason"].clone();
        match text(&reason["kind"]) {
            "exiting" | "thread_exiting" => continue,
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => {}
        }
        let regs = tool(state, "get_regs", json!({})).await;
        let rip = regs["regs"]["rip"].as_u64().expect("rip");
        let hits = hits_of(state, watches).await;
        stops.push(WideStop { reason, hits, rip });
        assert!(stops.len() <= most, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "a=6 b=106\n", "{out}");
    stops
}

/// A field of the wide-store fixture after pass `n` (0: before the first pass), as a
/// watch reports its bytes.
fn wide_field(base: u64, n: u64) -> Value {
    let v = if n == 0 { 0 } else { base + n };
    json!(hex::encode(v.to_le_bytes()))
}

/// `w` is pass `n`'s write of watch `id` on the field at `base` (`a`: 0, `b`: 100):
/// its own old and new bytes, `hit_count` `n` and `pc_after` past the store.
fn assert_wide_detail(w: &Value, (id, base): (u64, u64), n: u64, store16: u64, ctx: &str) {
    assert_eq!(w["breakpoint_id"], id, "{ctx}: {w}");
    assert_eq!(w["old_hex"], wide_field(base, n - 1), "{ctx} pass {n}: {w}");
    assert_eq!(w["new_hex"], wide_field(base, n), "{ctx} pass {n}: {w}");
    assert_eq!(w["changed"], true, "{ctx}: {w}");
    assert_eq!(w["hit_count"], n, "{ctx}: {w}");
    let pc_after = Some(store16 + MOVAPS_LEN);
    assert_eq!(w["pc_after"].as_u64(), pc_after, "{ctx}: {w}");
}

/// The watchpoint stops among `stops`.
fn watch_stops(stops: &[WideStop]) -> Vec<&WideStop> {
    stops
        .iter()
        .filter(|s| s.reason["kind"] == "watchpoint")
        .collect()
}

/// A 16-byte store over two watched fields (#602) is one stop per pass, plain or from
/// a breakpoint's step-off (with a hardware breakpoint there too): the lower id is
/// reported with the other in `also_hit`, both count every pass, and `watch` and
/// `watches` carry each id's own old and new bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_over_two_watchpoints_is_one_stop_counting_both() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let sites = [
        WideSite::Plain,
        WideSite::Software,
        WideSite::HardwareAndSoftware,
    ];
    for mode in ["process", "threads"] {
        for site in sites {
            let ctx = format!("{mode} {site:?}");
            let name = format!("debug-wide-{mode}-{site:?}").to_lowercase();
            let (state, store16, (a, b)) =
                wide_store_watched(&name, mode, json!({}), json!({})).await;
            let bp = plant_wide_site(&state, store16, site).await;
            let stops = wide_stops_to_exit(&state, (a, b), 12).await;
            let mut n = 0;
            for s in &stops {
                let r = &s.reason;
                if r["kind"] != "watchpoint" {
                    let Some((kind, id, also_hit)) = &bp else {
                        panic!("{ctx}: {s:?}");
                    };
                    assert_eq!(r["kind"], *kind, "{ctx}: {s:?}");
                    assert_eq!(r["breakpoint_id"], *id, "{ctx}: {s:?}");
                    assert_eq!(r["also_hit"], *also_hit, "{ctx}: {s:?}");
                    assert_eq!(s.rip, store16, "{ctx}: {s:?}");
                    assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                    continue;
                }
                n += 1;
                assert_eq!(r["breakpoint_id"], a, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([b]), "{ctx}: {s:?}");
                assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (a, 0), n, store16, &ctx);
                let all = r["watches"].as_array().expect("watches");
                assert_eq!(all.len(), 2, "{ctx}: {s:?}");
                assert_wide_detail(&all[0], (a, 0), n, store16, &ctx);
                assert_wide_detail(&all[1], (b, 100), n, store16, &ctx);
            }
            assert_eq!(n, 6, "{ctx}: {stops:?}");
            let want = if bp.is_some() { 12 } else { 6 };
            assert_eq!(stops.len(), want, "{ctx}: {stops:?}");
        }
    }
}

/// Each watchpoint's condition is its own (#602): `a`'s holds on pass 3 only, so `b`
/// reports the other passes alone; with `b`'s holding on pass 5 only, passes 1, 2, 4
/// and 6 resume by themselves. Both ids count every pass either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_evaluates_each_watchpoints_condition() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for site in [WideSite::Plain, WideSite::Software] {
        let ctx = format!("one false {site:?}");
        let name = format!("debug-wide-cond-{site:?}").to_lowercase();
        let a_cond = json!({ "condition": "rdi == 3" });
        let (state, store16, (a, b)) =
            wide_store_watched(&name, "process", a_cond, json!({})).await;
        plant_wide_site(&state, store16, site).await;
        let stops = wide_stops_to_exit(&state, (a, b), 12).await;
        let hits = watch_stops(&stops);
        assert_eq!(hits.len(), 6, "{ctx}: {stops:?}");
        for (s, n) in hits.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            if n == 3 {
                assert_eq!(r["breakpoint_id"], a, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([b]), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (a, 0), n, store16, &ctx);
                let all = r["watches"].as_array().expect("watches");
                assert_wide_detail(&all[1], (b, 100), n, store16, &ctx);
            } else {
                assert_eq!(r["breakpoint_id"], b, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (b, 100), n, store16, &ctx);
            }
        }

        let ctx = format!("both false {site:?}");
        let name = format!("debug-wide-cond2-{site:?}").to_lowercase();
        let a_cond = json!({ "condition": "rdi == 3" });
        let b_cond = json!({ "condition": "rdi == 5" });
        let (state, store16, (a, b)) = wide_store_watched(&name, "process", a_cond, b_cond).await;
        plant_wide_site(&state, store16, site).await;
        let stops = wide_stops_to_exit(&state, (a, b), 12).await;
        let hits = watch_stops(&stops);
        assert_eq!(hits.len(), 2, "{ctx}: {stops:?}");
        let want = [(3, a, 0, 2), (5, b, 100, 1)];
        for (s, (n, id, base, skipped)) in hits.iter().zip(want) {
            let r = &s.reason;
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], id, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (id, base), n, store16, &ctx);
            if matches!(site, WideSite::Plain) {
                let skips = &r["logged"]["condition_false_hits"];
                assert_eq!(*skips, skipped, "{ctx}: {s:?}");
            }
        }
    }
}

/// A logging watchpoint on `gh.a` beside a stopping one on `gh.b` (#602): every pass
/// stops on `b` alone and logs `a`'s hit with `a`'s own bytes. With both logging, no
/// pass stops on them and each id logs six rows of its own field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_logs_a_watchpoint_beside_a_stopping_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for site in [WideSite::Plain, WideSite::Software] {
        for both_log in [false, true] {
            let ctx = format!("{site:?} both_log={both_log}");
            let name = format!("debug-wide-log-{site:?}-{both_log}").to_lowercase();
            let log = json!({ "action": "log" });
            let b_extra = if both_log { log.clone() } else { json!({}) };
            let (state, store16, (a, b)) = wide_store_watched(&name, "process", log, b_extra).await;
            plant_wide_site(&state, store16, site).await;
            let stops = wide_stops_to_exit(&state, (a, b), 12).await;
            let hits = watch_stops(&stops);
            let want = if both_log { 0 } else { 6 };
            assert_eq!(hits.len(), want, "{ctx}: {stops:?}");
            for (s, n) in hits.iter().zip(1u64..) {
                let r = &s.reason;
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_eq!(r["breakpoint_id"], b, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["logged"]["logged_hits"], 1, "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (b, 100), n, store16, &ctx);
            }
            let logging = if both_log {
                vec![(a, 0), (b, 100)]
            } else {
                vec![(a, 0)]
            };
            let all = tool(&state, "hit_log", json!({})).await;
            let total = all["rows"].as_array().map(Vec::len);
            assert_eq!(total, Some(6 * logging.len()), "{ctx}: {all}");
            for (id, base) in logging {
                let log = tool(&state, "hit_log", json!({ "breakpoint_id": id })).await;
                let rows = log["rows"].as_array().expect("rows");
                assert_eq!(rows.len(), 6, "{ctx}: {log}");
                for (row, n) in rows.iter().zip(1u64..) {
                    assert_eq!(row["old_hex"], wide_field(base, n - 1), "{ctx}: {row}");
                    assert_eq!(row["new_hex"], wide_field(base, n), "{ctx}: {row}");
                }
            }
        }
    }
}

/// A `step` off a breakpoint on the store that hits both watchpoints and lands on the
/// armed `ret` site (#602 with #596): one watchpoint stop on the lower id, the other
/// watch and the `ret` breakpoint in `also_hit`, every id counting once per pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_onto_a_breakpoint_over_two_watchpoints_is_one_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-step-{mode}");
        let (state, store16, (a, b)) = wide_store_watched(&name, mode, json!({}), json!({})).await;
        let entry = set_breakpoint_id(&state, json!({ "addr": store16 })).await;
        let ret = json!({ "addr": store16 + MOVAPS_LEN });
        let ret = set_breakpoint_id(&state, ret).await;
        for n in 1..=6u64 {
            let stop = cont(&state).await;
            assert_eq!(
                stop["stop_reason"]["breakpoint_id"], entry,
                "{mode}: {stop}"
            );
            let step = tool(&state, "step", json!({})).await;
            let r = &step["stop_reason"];
            assert_eq!(r["kind"], "watchpoint", "{mode}: {step}");
            assert_eq!(r["breakpoint_id"], a, "{mode}: {step}");
            assert_eq!(r["also_hit"], json!([b, ret]), "{mode}: {step}");
            assert_wide_detail(&r["watch"], (a, 0), n, store16, mode);
            let all = r["watches"].as_array().expect("watches");
            assert_eq!(all.len(), 2, "{mode}: {step}");
            assert_wide_detail(&all[1], (b, 100), n, store16, mode);
            let regs = tool(&state, "get_regs", json!({})).await;
            let rip = regs["regs"]["rip"].as_u64();
            assert_eq!(rip, Some(store16 + MOVAPS_LEN), "{mode}: {regs}");
            assert_eq!(hits_of(&state, (a, b)).await, (n, n), "{mode}");
            assert_eq!(hits_of(&state, (entry, ret)).await, (n, n), "{mode}");
        }
        let rest = wide_stops_to_exit(&state, (a, b), 0).await;
        assert!(rest.is_empty(), "{mode}: {rest:?}");
    }
}

/// Launch the wide-store fixture with `stop_at_exit` `mode`, a `watch_write` on `gh.a`
/// and a hardware execute breakpoint (with `hw_extra`) on the `ret` after the store,
/// in that order or (`hw_first`) the other. Returns state, `store16` and the (watch,
/// hardware) ids.
async fn watch_and_hw_on_ret(
    name: &str,
    mode: &str,
    hw_first: bool,
    hw_extra: Value,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, "wide", WIDE_STORE_FIXTURE).await;
    let launch = json!({ "binary": "wide", "stop_at_exit": mode });
    tool(&state, "launch", launch).await;
    let store16 = symbol_addr(&state, "store16").await;
    let watch = json!({ "addr": "gh", "kind": "watch_write", "len": 8 });
    let mut hw = json!({ "addr": store16 + MOVAPS_LEN, "kind": "hardware" });
    for (k, v) in hw_extra.as_object().into_iter().flatten() {
        hw[k] = v.clone();
    }
    let ids = if hw_first {
        let h = set_breakpoint_id(&state, hw).await;
        (set_breakpoint_id(&state, watch).await, h)
    } else {
        let w = set_breakpoint_id(&state, watch).await;
        (w, set_breakpoint_id(&state, hw).await)
    };
    (state, store16, ids)
}

/// A hardware execute breakpoint on the instruction after a watched store (#607) trips
/// in the watch's own trap (on Intel DR6 names both and the kernel sets RF; on AMD it
/// names only the watch and Petard takes the hit and sets RF, #643): one stop per pass that
/// reports both ids, the lower as `breakpoint_id`, each counting every pass, in either
/// set order and both stop modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_is_one_stop_with_the_watch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for hw_first in [false, true] {
            let ctx = format!("{mode} hw_first={hw_first}");
            let name = format!("debug-wide-hw-ret-{mode}-{hw_first}");
            let (state, store16, (w, hw)) =
                watch_and_hw_on_ret(&name, mode, hw_first, json!({})).await;
            let (kind, first, other) = if hw_first {
                ("hardware_breakpoint", hw, w)
            } else {
                ("watchpoint", w, hw)
            };
            let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
            assert_eq!(stops.len(), 6, "{ctx}: {stops:?}");
            for (s, n) in stops.iter().zip(1u64..) {
                let r = &s.reason;
                assert_eq!(r["kind"], kind, "{ctx}: {s:?}");
                assert_eq!(r["breakpoint_id"], first, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([other]), "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
            }
        }
    }
}

/// The hardware breakpoint after the store with a false condition (#607): every pass
/// still stops on the watch alone, and the breakpoint's hit is counted each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_with_a_false_condition_still_counts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for hw_first in [false, true] {
        let ctx = format!("hw_first={hw_first}");
        let name = format!("debug-wide-hw-ret-cond-{hw_first}");
        let cond = json!({ "condition": "rdi == 100" });
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, "process", hw_first, cond).await;
        let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
        assert_eq!(stops.len(), 6, "{ctx}: {stops:?}");
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
        }
    }
}

/// A hardware and a software breakpoint on the `ret` after a watched store (#607): the
/// watch trap takes both hits, so each pass is one stop naming all three ids, and the
/// next resume steps off the `ret` without a second stop or count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_and_sw_breakpoint_after_a_watched_store_count_once_each() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-hwsw-ret-{mode}");
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, mode, false, json!({})).await;
        let sw = json!({ "addr": store16 + MOVAPS_LEN });
        let sw = set_breakpoint_id(&state, sw).await;
        // `hits`: the breakpoints'; the watch's own is in its detail.
        let stops = wide_stops_to_exit(&state, (hw, sw), 6).await;
        assert_eq!(stops.len(), 6, "{mode}: {stops:?}");
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{mode}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{mode}: {s:?}");
            assert_eq!(r["also_hit"], json!([hw, sw]), "{mode}: {s:?}");
            assert_eq!(s.rip, store16 + MOVAPS_LEN, "{mode}: {s:?}");
            assert_eq!(s.hits, (n, n), "{mode}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, mode);
        }
    }
}

/// Three hardware breakpoints on the `ret` after a watched store (a false condition,
/// the lowest; a plain one; a `log` one, #646, #652, #662), filling the DR slots with
/// the watch: the watch trap takes every id's hit, so each pass is one watch stop
/// listing the plain id in `also_hit`, every id counts exactly one hit per pass, and
/// the log id writes one row per hit at the `ret`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoints_after_a_watched_store_each_count_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let cond = json!({ "condition": "rdi == 100" });
    let (state, store16, (w, cond)) =
        watch_and_hw_on_ret("debug-652-watch-hw-ids", "process", false, cond).await;
    let hw = json!({ "addr": store16 + MOVAPS_LEN, "kind": "hardware" });
    let plain = set_breakpoint_id(&state, hw).await;
    let hw = json!({ "addr": store16 + MOVAPS_LEN, "kind": "hardware", "action": "log" });
    let log = set_breakpoint_id(&state, hw).await;
    for n in 1..=6u64 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "watchpoint", "pass {n}: {stop}");
        assert_eq!(r["breakpoint_id"], w, "pass {n}: {stop}");
        assert_eq!(r["also_hit"], json!([plain]), "pass {n}: {stop}");
        assert_wide_detail(&r["watch"], (w, 0), n, store16, "multi hw");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(store16 + MOVAPS_LEN), "pass {n}: {stop}");
        assert_eq!(hits_of(&state, (w, cond)).await, (n, n), "pass {n}");
        assert_eq!(hits_of(&state, (plain, log)).await, (n, n), "pass {n}");
        let rows = tool(&state, "hit_log", json!({ "breakpoint_id": log })).await;
        let rows = rows["rows"].as_array().expect("rows").clone();
        assert_eq!(rows.len() as u64, n, "pass {n}: {rows:?}");
        let at = text(&rows[rows.len() - 1]["at"]);
        assert!(at.starts_with("store16+0x7"), "pass {n}: {rows:?}");
    }
    let rest = wide_stops_to_exit(&state, (w, cond), 0).await;
    assert!(rest.is_empty(), "{rest:?}");
}

/// A `step` off a breakpoint on the store onto a hardware breakpoint on the `ret`
/// (#607 with #596 and #598): the single-step trap names the watch alone (DR6.BS and
/// its B<n>, no RF), so the step reports the watchpoint and the hardware breakpoint
/// fires once on the next `continue`; each counts once per pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_a_watched_store_onto_a_hw_breakpoint_is_one_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-hw-step-{mode}");
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, mode, false, json!({})).await;
        let entry = set_breakpoint_id(&state, json!({ "addr": store16 })).await;
        for n in 1..=6u64 {
            let stop = cont(&state).await;
            let r = &stop["stop_reason"];
            assert_eq!(r["breakpoint_id"], entry, "{mode} pass {n}: {stop}");
            let step = tool(&state, "step", json!({})).await;
            let r = &step["stop_reason"];
            assert_eq!(r["kind"], "watchpoint", "{mode} pass {n}: {step}");
            assert_eq!(r["breakpoint_id"], w, "{mode} pass {n}: {step}");
            assert_eq!(r["also_hit"], Value::Null, "{mode} pass {n}: {step}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, mode);
            assert_eq!(
                hits_of(&state, (w, hw)).await,
                (n, n - 1),
                "{mode} pass {n}"
            );
            let stop = cont(&state).await;
            let r = &stop["stop_reason"];
            assert_eq!(r["kind"], "hardware_breakpoint", "{mode} pass {n}: {stop}");
            assert_eq!(r["breakpoint_id"], hw, "{mode} pass {n}: {stop}");
            assert_eq!(hits_of(&state, (w, hw)).await, (n, n), "{mode} pass {n}");
        }
        let rest = wide_stops_to_exit(&state, (w, hw), 0).await;
        assert!(rest.is_empty(), "{mode}: {rest:?}");
    }
}

/// The watch stop that takes the hit of a hardware breakpoint on the `ret` leaves RF set
/// for the `ret` (the kernel on Intel, Petard on AMD, #643). `set_regs` moving rip back
/// to the store clears it (#646): a hardware breakpoint on the store fires there, and
/// the rerun store and the `ret` stop again for the watch and the breakpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_at_a_rip_set_after_a_watch_stop_fires() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, store16, (w, hw)) =
        watch_and_hw_on_ret("debug-646-rf-watch", "process", false, json!({})).await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "watchpoint", "{stop}");
    assert_eq!(r["also_hit"], json!([hw]), "{stop}");
    assert_ne!(
        eflags(&state).await & EFLAGS_RF,
        0,
        "RF after the watch stop"
    );
    let again = json!({ "addr": store16, "kind": "hardware" });
    let again = set_breakpoint_id(&state, again).await;
    tool(&state, "set_regs", json!({ "regs": { "rip": store16 } })).await;
    assert_eq!(eflags(&state).await & EFLAGS_RF, 0, "RF at the new rip");
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "hardware_breakpoint", "{stop}");
    assert_eq!(r["breakpoint_id"], again, "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(store16), "{stop}");
    // The rerun store writes pass 1's values again: one stop, both hits counted.
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "watchpoint", "{stop}");
    assert_eq!(r["also_hit"], json!([hw]), "{stop}");
    assert_eq!(hits_of(&state, (w, hw)).await, (2, 2), "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": again })).await;
    let rest = wide_stops_to_exit(&state, (w, hw), 5).await;
    assert_eq!(rest.len(), 5, "{rest:?}");
}

/// A logging hardware breakpoint on the `ret` after a watched store (#607) logs its own
/// hits: at `store16+0x7`, without the watch's bytes or a `watch_changes` entry. The
/// watch's rows (when it logs too) keep the store's pc and their own bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_logs_its_own_rows() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for watch_logs in [false, true] {
        let ctx = format!("watch_logs={watch_logs}");
        let log = json!({ "action": "log" });
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(
            &format!("debug-wide-hw-log-{watch_logs}"),
            "process",
            false,
            log.clone(),
        )
        .await;
        if watch_logs {
            tool(&state, "remove_breakpoint", json!({ "id": w })).await;
        }
        let w = if watch_logs {
            let watch = json!({ "addr": "gh", "kind": "watch_write", "len": 8, "action": "log" });
            set_breakpoint_id(&state, watch).await
        } else {
            w
        };
        let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
        assert_eq!(
            stops.len(),
            if watch_logs { 0 } else { 6 },
            "{ctx}: {stops:?}"
        );
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(r["logged"]["logged_hits"], 1, "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
        }
        let rows = tool(&state, "hit_log", json!({ "breakpoint_id": hw })).await;
        let rows = rows["rows"].as_array().expect("rows").clone();
        assert_eq!(rows.len(), 6, "{ctx}: {rows:?}");
        for row in &rows {
            assert!(text(&row["at"]).starts_with("store16+0x7"), "{ctx}: {row}");
            assert_eq!(row["old_hex"], Value::Null, "{ctx}: {row}");
            assert_eq!(row["new_hex"], Value::Null, "{ctx}: {row}");
        }
        let summary = tool(&state, "hit_summary", json!({})).await;
        let changes = summary["watch_changes"].as_array().expect("watch_changes");
        let ids: Vec<&Value> = changes.iter().map(|c| &c["breakpoint_id"]).collect();
        assert!(ids.iter().all(|id| **id == w), "{ctx}: {summary}");
        assert_eq!(
            changes.len(),
            if watch_logs { 6 } else { 0 },
            "{ctx}: {summary}"
        );
        if watch_logs {
            let log = tool(&state, "hit_log", json!({ "breakpoint_id": w })).await;
            let rows = log["rows"].as_array().expect("rows");
            assert_eq!(rows.len(), 6, "{ctx}: {log}");
            for (row, n) in rows.iter().zip(1u64..) {
                assert!(text(&row["at"]).starts_with("store16+0x6"), "{ctx}: {row}");
                assert_eq!(row["old_hex"], wide_field(0, n - 1), "{ctx}: {row}");
                assert_eq!(row["new_hex"], wide_field(0, n), "{ctx}: {row}");
            }
        }
    }
}

// #618: `signal_events` on the IR process node keeps the last 64 events, as
// `forced_returns` does, however often the agent changes the policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_events_keep_the_last_64() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-cap", "usr1").await;
    for i in 0..70 {
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "stop": i % 2 == 0 }),
        )
        .await;
    }
    let (events, _) = process_signal_props(&state, pid).await;
    let events = events.as_array().expect("signal_events");
    assert_eq!(events.len(), 64, "{events:?}");
    // The oldest six went: the last kept is the 70th change (i = 69, stop=false), the
    // first kept the 7th (i = 6, stop=true).
    assert_eq!(events[63]["stop"], false, "{events:?}");
    assert_eq!(events[0]["stop"], true, "{events:?}");
    tool(&state, "reset", json!({})).await;
}
