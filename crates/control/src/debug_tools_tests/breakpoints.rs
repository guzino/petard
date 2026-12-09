// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Software breakpoint placement and several breakpoints at one site.

use super::*;

/// Line of `g_after = 1;` in `WIDE_FIXTURE`, right after the bytes that desync a sweep
/// of `skewed` from its start (`48 b8` reads as a 10-byte `movabs`).
const SKEWED_LINE: u32 = 13;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_inside_an_instruction_is_refused() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-bp-boundary");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("wide.c"), WIDE_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", "wide", "wide.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "fixture build failed");
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "wide", "cwd": root.display().to_string() }),
    )
    .await;
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "wide", "count": 16 }),
    )
    .await;
    let mov = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["bytes"] == "48 8b 44 24 f8")
        .unwrap_or_else(|| panic!("mov rax,[rsp-0x8] in wide: {dis}"));
    let mov_at = text(&mov["at"]).to_string();
    let mov_addr =
        u64::from_str_radix(text(&mov["addr_hex"]).trim_start_matches("0x"), 16).unwrap();
    let sib = mov_addr + 3;

    let refused = call_tool("set_breakpoint", json!({ "addr": sib }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains(&format!("is inside the instruction at {mov_at} (mov rax,")),
        "{refused}"
    );
    assert!(
        refused.contains(&format!("5 bytes); nearest boundaries: {mov_at}, wide+0x")),
        "{refused}"
    );
    assert!(refused.contains("force: true"), "{refused}");

    // On the boundary, and at the function start: planted as before, no warning.
    for addr in [json!(mov_addr), json!("wide")] {
        let bp = tool(&state, "set_breakpoint", json!({ "addr": addr })).await;
        assert!(
            bp.get("warning").is_none() && bp.get("boundary_check").is_none(),
            "{bp}"
        );
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    }
    // Data embedded in .text desyncs a sweep from the function start; line-table rows
    // resync it, so file:line breakpoints after the data plant as before.
    for line in [SKEWED_LINE, SKEWED_LINE + 1] {
        let bp = tool(
            &state,
            "set_breakpoint",
            json!({ "addr": format!("wide.c:{line}") }),
        )
        .await;
        assert!(bp.get("warning").is_none(), "{bp}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        if line == SKEWED_LINE {
            let inside = bp["addr"].as_u64().unwrap() + 1;
            let refused = call_tool("set_breakpoint", json!({ "addr": inside }), &state).await;
            assert!(
                refused
                    .unwrap_err()
                    .to_string()
                    .contains("is inside the instruction at skewed+0x"),
                "{bp}"
            );
        }
    }

    // A hardware breakpoint there corrupts nothing: planted, with a warning.
    let hw = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": sib, "kind": "hardware" }),
    )
    .await;
    assert!(text(&hw["warning"]).contains("never fires"), "{hw}");
    tool(&state, "remove_breakpoint", json!({ "id": hw["id"] })).await;

    let forced = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": sib, "force": true }),
    )
    .await;
    let id = forced["id"].as_u64().unwrap();
    assert!(
        text(&forced["warning"]).contains("planted with force"),
        "{forced}"
    );
    let crash = tool(&state, "continue", json!({})).await;
    let reason = &crash["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{crash}");
    assert!(
        matches!(text(&reason["signal"]), "SIGSEGV" | "SIGBUS"),
        "{crash}"
    );
    assert_eq!(
        text(&reason["note"]),
        format!(
            "the faulting instruction contains software breakpoint {id} at +0x3; its 0xCC changed this instruction"
        ),
        "{crash}"
    );
}

/// Launch `ticker` (six calls of `tick(1..=6)`). Returns state, pid, `tick` and its
/// first 16 bytes before any breakpoint.
async fn ticker_launched(name: &str) -> (Arc<Mutex<AppState>>, i64, u64, Vec<u8>) {
    let (state, _root) = pthread_state(name, "ticker", TICKER_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let tick = symbol_addr(&state, "tick").await;
    let before = raw_target_bytes(pid, tick, 16).expect("read tick");
    assert_ne!(before[0], 0xCC, "{before:02x?}");
    (state, pid, tick, before)
}

/// `continue` to a clean exit of `ticker`; returns `(breakpoint_id, also_hit)` of each
/// breakpoint stop on the way.
async fn ticker_stops_to_exit(state: &Arc<Mutex<AppState>>) -> Vec<(Value, Value)> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "breakpoint" => {
                stops.push((reason["breakpoint_id"].clone(), reason["also_hit"].clone()))
            }
            "exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= 6, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
    stops
}

/// A shared site evaluates every id's condition (#576): a lower id whose condition is
/// false never hides a higher plain id, and both stopping ids are reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_breakpoint_site_evaluates_each_ids_condition() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, tick, _) = ticker_launched("debug-dup-bp-cond").await;
    let a = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tick", "condition": "rdi == 3" }),
    )
    .await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(b["shares_site_with"], json!([a["id"]]), "{b}");
    let (a, b) = (a["id"].clone(), b["id"].clone());
    let mut want = vec![(b.clone(), Value::Null); 6];
    // tick(3): both hold; the lowest is reported, the other listed.
    want[2] = (a.clone(), json!([b]));
    assert_eq!(ticker_stops_to_exit(&state).await, want);
}

/// A logging id and a stopping id at one address: every hit is logged and stops,
/// whichever of the two ids is lower (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_breakpoint_site_logs_and_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for log_first in [true, false] {
        let name = format!("debug-dup-bp-log-{log_first}");
        let (state, _, tick, _) = ticker_launched(&name).await;
        let log = json!({ "addr": "tick", "action": "log" });
        let stop = json!({ "addr": tick });
        let (first, second) = if log_first { (log, stop) } else { (stop, log) };
        let first = tool(&state, "set_breakpoint", first).await;
        let second = tool(&state, "set_breakpoint", second).await;
        assert_eq!(second["shares_site_with"], json!([first["id"]]), "{second}");
        let (log_id, stop_id) = if log_first {
            (first["id"].clone(), second["id"].clone())
        } else {
            (second["id"].clone(), first["id"].clone())
        };
        assert_eq!(
            ticker_stops_to_exit(&state).await,
            vec![(stop_id, Value::Null); 6],
            "log_first={log_first}"
        );
        let summary = tool(&state, "hit_summary", json!({ "breakpoint_id": log_id })).await;
        assert_eq!(summary["total_hits"], 6, "log_first={log_first}: {summary}");
        let rows = tool(&state, "hit_log", json!({})).await;
        assert!(
            rows.to_string()
                .matches(&format!("\"breakpoint_id\":{log_id}"))
                .count()
                >= 6,
            "log_first={log_first}: {rows}"
        );
    }
}

/// `logged_hits` counts hit_log rows (#579): two logging ids at one site write two rows
/// per hit, and the rows written on the hit that stops count too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_hits_counts_rows_at_a_shared_site() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, tick, _) = ticker_launched("debug-dup-bp-logged").await;
    let log_a = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tick", "action": "log" }),
    )
    .await;
    let log_b = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": tick, "action": "log" }),
    )
    .await;
    let stop = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": tick, "condition": "rdi == 4" }),
    )
    .await;
    assert_eq!(
        stop["shares_site_with"],
        json!([log_a["id"], log_b["id"]]),
        "{stop}"
    );
    let total = |s: Value| s["total_hits"].as_u64().unwrap();

    // tick(1..=3) auto-resume with 2 rows each; tick(4) stops after logging 2 more.
    let first = cont(&state).await;
    let reason = &first["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{first}");
    assert_eq!(reason["breakpoint_id"], stop["id"], "{first}");
    assert_eq!(reason["logged"]["logged_hits"], 8, "{first}");
    assert_eq!(reason["logged"]["condition_false_hits"], 0, "{first}");
    let rows = total(tool(&state, "hit_summary", json!({})).await);
    assert_eq!(rows, 8);

    // tick(5..=6): 4 more rows, then the exit stop.
    let second = cont(&state).await;
    let reason = &second["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{second}");
    assert_eq!(reason["logged"]["logged_hits"], 4, "{second}");
    let after = total(tool(&state, "hit_summary", json!({})).await);
    assert_eq!(after - rows, 4);
    let log = tool(&state, "hit_log", json!({})).await;
    assert_eq!(log["rows"].as_array().map(Vec::len), Some(12), "{log}");
}

/// A thread holding the trap of a shared site keeps it while another id remains there:
/// removing the lower id neither rewinds it nor lifts the int3, and its hit is then
/// reported for the remaining id (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_trap_at_a_shared_site_passes_to_the_remaining_id() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, leader, h, tick, bp) = hold_a_tick_trap("debug-dup-bp-held").await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(b["shares_site_with"], json!([bp]), "{b}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert!(removed.get("rewound_threads").is_none(), "{removed}");
    assert_eq!(raw_target_bytes(leader, tick, 1), Some(vec![0xCC]));
    let (_, held) = thread_pcs(&state).await;
    assert_eq!(held.len(), 1, "{held:?}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], b["id"], "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(h), "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    release_and_exit(&state).await;
}

/// Held trap at a shared site: removing the higher id leaves it held; removing the last
/// one rewinds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_trap_at_a_shared_site_is_rewound_with_the_last_id() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-dup-bp-held-both").await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    let removed = tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    assert!(removed.get("rewound_threads").is_none(), "{removed}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert_eq!(removed["rewound_threads"], json!([h]), "{removed}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");
    release_and_exit(&state).await;
}

/// Two software breakpoints at one address share one int3 site (#576): the second
/// must not record the first one's 0xCC as its original byte, removing either keeps
/// the int3 for the other, and removing both restores the program text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_breakpoints_at_one_address_share_the_original_byte() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, tick, before) = ticker_launched("debug-dup-bp").await;

    let a = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert!(a["id"].is_u64() && b["id"].is_u64(), "{a} / {b}");
    assert_ne!(a["id"], b["id"], "{a} / {b}");
    assert_eq!(b["shares_site_with"], json!([a["id"]]), "{b}");
    assert_eq!(
        raw_target_bytes(pid, tick, 1).expect("read tick"),
        [0xCC],
        "one int3 planted"
    );
    // `read_memory` shows the program text under the shared int3.
    let mem = tool(&state, "read_memory", json!({ "addr": tick, "len": 16 })).await;
    assert_eq!(text(&mem["data_hex"]), hex::encode(&before), "{mem}");

    // The shared site's hits go to the lowest id, and every step-off runs `tick`'s real
    // first instruction.
    for hit in 0..3 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "hit {hit}: {stop}");
        assert_eq!(reason["breakpoint_id"], a["id"], "hit {hit}: {stop}");
    }

    // Removing one keeps the int3 for the other, which takes the next hit.
    tool(&state, "remove_breakpoint", json!({ "id": a["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], b["id"], "{stop}");

    // Removing the last one restores the true program text, not 0xCC.
    tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    assert_eq!(
        raw_target_bytes(pid, tick, 16).expect("read tick"),
        before,
        "original bytes are back"
    );

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
}

/// Hardware breakpoints at one address count each trip for every id, as a software site
/// does (#576, #646): each id's condition and action is evaluated, a lower id whose
/// condition is false never hides a higher plain id, the logging id logs every call,
/// and the lowest stopping id is reported with the others in `also_hit`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoints_at_one_address_each_count_and_evaluate() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, tick, _) = ticker_launched("debug-646-dup-hw").await;
    let mut ids = Vec::new();
    for extra in [
        json!({ "condition": "rdi == 3" }),
        json!({}),
        json!({ "action": "log" }),
    ] {
        let mut args = json!({ "addr": tick, "kind": "hardware" });
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        let bp = tool(&state, "set_breakpoint", args).await;
        ids.push(bp["id"].as_u64().unwrap_or_else(|| panic!("{bp}")));
    }
    let (cond, plain, log) = (ids[0], ids[1], ids[2]);
    let mut stops = Vec::new();
    loop {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        match text(&r["kind"]) {
            "hardware_breakpoint" => {
                stops.push((r["breakpoint_id"].clone(), r["also_hit"].clone()));
                // Every call stops for `plain`: each id has counted each call so far.
                let n = stops.len() as u64;
                assert_eq!(hits_of(&state, (cond, plain)).await, (n, n), "{stop}");
                assert_eq!(hits_of(&state, (log, log)).await, (n, n), "{stop}");
            }
            "exiting" => {}
            "exited" => break,
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= 6, "{stops:?}");
    }
    let mut want = vec![(json!(plain), Value::Null); 6];
    // tick(3): both stopping ids hold; the lowest is reported, the other listed.
    want[2] = (json!(cond), json!([plain]));
    assert_eq!(stops, want);
    let summary = tool(&state, "hit_summary", json!({ "breakpoint_id": log })).await;
    assert_eq!(summary["total_hits"], 6, "{summary}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
}

/// `pick(n, p)` with every combination of `n > 5` and `*p == 0`; `p` is NULL whenever
/// `n <= 5`, so a load of `*p` on those calls would fail.
const PICK_FIXTURE: &str = r#"#include <stdio.h>
static long zero = 0, one = 1;
__attribute__((noinline)) long pick(long n, long *p) {
    return n + (p ? *p : 0);
}
int main(void) {
    long sum = 0;
    sum += pick(3, 0);
    sum += pick(7, &one);
    sum += pick(9, &zero);
    sum += pick(2, 0);
    sum += pick(6, &zero);
    printf("sum=%ld\n", sum);
    return 0;
}
"#;

/// A condition with `&&` stops only on the calls where both sides hold (#441), and its
/// right-hand load is not read on calls where the left side is false (the NULL `p`
/// would otherwise fail to read, and a condition that fails to evaluate stops).
/// `evaluate` takes the same grammar.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditional_breakpoint_with_logical_and_stops_only_on_matching_calls() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-bp-cond-and",
        "pick",
        PICK_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "pick" })).await;
    let bad = call_tool(
        "set_breakpoint",
        json!({ "addr": "pick", "condition": "rdi > 5 &&" }),
        &state,
    )
    .await;
    let bad = bad.unwrap_err().to_string();
    assert!(bad.contains("after `&&` at end of expression"), "{bad}");
    // Raw text is capped (#755): 1 MB of padding is refused with the limit named.
    let huge = format!("rdi > 5 &&{}*(u64)rsi == 0", " ".repeat(1 << 20));
    let err = call_tool(
        "set_breakpoint",
        json!({ "addr": "pick", "condition": huge }),
        &state,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("over the 65536-byte limit"), "{err}");
    assert!(
        err.len() < 512,
        "the padded text is not echoed: {} bytes",
        err.len()
    );
    // Realistic padding still works, and is stored and echoed collapsed.
    let padded = format!(
        "\n\trdi >{}5 &&\r\n{}*(u64)rsi == 0  ",
        " ".repeat(30_000),
        "\t".repeat(30_000)
    );
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "pick", "condition": padded }),
    )
    .await;
    assert_eq!(bp["condition"], "rdi > 5 && *(u64)rsi == 0", "{bp}");
    let mut stopped_on = Vec::new();
    loop {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "breakpoint" => {
                assert_eq!(reason["breakpoint_id"], bp["id"], "{stop}");
                let regs = tool(&state, "get_regs", json!({})).await;
                stopped_on.push(regs["regs"]["rdi"].as_u64().unwrap());
                let both = tool(
                    &state,
                    "evaluate",
                    json!({ "expr": "rdi > 5 && *(u64)rsi == 0 && !(rdi == 7)" }),
                )
                .await;
                assert_eq!(both["value"], 1, "{both}");
                assert_eq!(both["derefs"], 1, "{both}");
                let spaced = tool(
                    &state,
                    "evaluate",
                    json!({ "expr": format!("rdi{}> 5", " ".repeat(60_000)) }),
                )
                .await;
                assert_eq!(spaced["expr"], "rdi > 5", "{spaced}");
                assert_eq!(spaced["value"], 1, "{spaced}");
            }
            "exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stopped_on:?}: {stop}"),
        }
        assert!(stopped_on.len() <= 5, "{stopped_on:?}");
    }
    assert_eq!(stopped_on, vec![9, 6]);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "sum=28\n", "{out}");
}

/// `globals` and two libraries that both define `dup_counter` (#441).
const GLOBALS_MAIN: &str = r#"#include <stdint.h>
#include <stdio.h>
struct holder { uint64_t a, b; uint32_t c, d; };
struct holder g_holder = {1, 2, 3, 0x77};
static void *globalL;
int g_flag;
uint16_t g_small = 0x1234;
__thread long t_counter;
extern char **environ;
int get_a(void);
int get_b(void);
__attribute__((noinline)) uint64_t divu64(uint64_t a, uint64_t b) { return b ? a / b : 0; }
int main(void) {
    const uint64_t big = 0x8000000000000000ull;
    uint64_t s = 0;
    globalL = &g_holder;
    s += divu64(1, 1);
    s += divu64(big, 1);
    s += divu64(1, big);
    g_flag = 1;
    s += divu64(big, big + 2);
    t_counter = (long)s + get_a() + get_b();
    printf("s=%llu env=%d\n", (unsigned long long)s, environ != 0);
    return 0;
}
"#;

/// #441: conditions and `evaluate` name globals by symbol (loaded at their ELF size,
/// `&name` for the address, a function is its address, `module!name` for a library's)
/// next to `&&` / `||` / `!`. Under ASLR the addresses are the live ones. Names that
/// cannot be used (unknown, 24 bytes, thread-local, defined in two libraries, a module
/// not loaded) are refused when the breakpoint is set, also on a short-circuited side.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditions_with_globals_and_logical_ops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-bp-cond-globals");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("globals.c"), GLOBALS_MAIN).unwrap();
    for (lib, value) in [("a", 11), ("b", 22)] {
        std::fs::write(
            root.join(format!("lib{lib}.c")),
            format!("int dup_counter = {value};\nint get_{lib}(void) {{ return dup_counter; }}\n"),
        )
        .unwrap();
    }
    let builds: [&[&str]; 3] = [
        &["-shared", "-fPIC", "-o", "liba.so", "liba.c"],
        &["-shared", "-fPIC", "-o", "libb.so", "libb.c"],
        &[
            "-o",
            "globals",
            "globals.c",
            "-L.",
            "-la",
            "-lb",
            "-Wl,-rpath,$ORIGIN",
        ],
    ];
    for args in builds {
        let status = std::process::Command::new("gcc")
            .args(["-O0", "-g"])
            .args(args)
            .current_dir(&root)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(status.success(), "build {args:?} failed");
    }
    let state = registered_state(&base, &root).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "globals", "aslr": true }),
    )
    .await;
    let not_loaded = refused(
        &state,
        "set_breakpoint",
        json!({ "addr": "divu64", "condition": "rdi > 1 || nosuch.so!x == 1" }),
    )
    .await;
    assert!(
        not_loaded.contains("module nosuch.so is not loaded"),
        "{not_loaded}"
    );
    let both = tool(
        &state,
        "set_breakpoint",
        json!({
            "addr": "divu64",
            "condition": "rdi > 0x7fffffffffffffff && rsi > 0x7fffffffffffffff",
        }),
    )
    .await;
    let flag = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "divu64", "condition": "g_flag == 1 || !(rsi > 1)" }),
    )
    .await;
    assert_eq!(flag["condition"], "g_flag == 1 || !(rsi > 1)", "{flag}");
    let bound = &flag["condition_symbols"][0];
    assert_eq!(bound["symbol"], "g_flag", "{flag}");
    assert_eq!(bound["module"], "globals", "{flag}");
    assert_eq!(bound["size"], 4, "{flag}");
    let mut stops = Vec::new();
    loop {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "breakpoint" => {
                let regs = tool(&state, "get_regs", json!({})).await;
                let rdi = regs["regs"]["rdi"].as_u64().unwrap();
                if stops.is_empty() {
                    check_globals(&state, reason["pc"].as_u64().unwrap()).await;
                }
                stops.push((
                    rdi,
                    reason["breakpoint_id"].clone(),
                    reason["also_hit"].clone(),
                ));
                let either = tool(
                    &state,
                    "evaluate",
                    json!({ "expr": "rdi == 0 || g_flag == 1" }),
                )
                .await;
                assert_eq!(either["value"], u64::from(stops.len() == 3), "{either}");
            }
            "exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= 4, "{stops:?}");
    }
    let big = 0x8000_0000_0000_0000u64;
    let want = vec![
        (1, flag["id"].clone(), Value::Null),
        (big, flag["id"].clone(), Value::Null),
        (big, both["id"].clone(), json!([flag["id"]])),
    ];
    assert_eq!(stops, want);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"], "s=9223372036854775809 env=1\n",
        "{out}"
    );
}

/// `dl <lib>` defines `shared_g = 1` and `shared_f`, dlopens `<lib>` (which defines
/// its own `shared_g = 100` and `shared_f`), lets it increment the `shared_g` it binds
/// to, and prints both views: `main_g`/`main_f` as the program sees them, `lib_g` as the
/// library does, `lib_call`, the `shared_f` the library calls (1: the program's, 100:
/// its own), and `lib_fptr`, its address as the library takes it. `-DALIAS` adds an
/// alias of `shared_g`.
const DL_MAIN: &str = r#"#include <dlfcn.h>
#include <stdio.h>
int shared_g = 1;
#ifdef ALIAS
extern int shared_alias __attribute__((alias("shared_g")));
#endif
int shared_f(void) { return 1; }
__attribute__((noinline)) void after_dlopen(void) { __asm__ volatile(""); }
int main(int argc, char **argv) {
    (void)argc;
    void *h = dlopen(argv[1], RTLD_NOW);
    if (!h) { puts(dlerror()); return 1; }
    void (*inc)(void) = (void (*)(void))dlsym(h, "d_inc");
    int *(*ad)(void) = (int *(*)(void))dlsym(h, "d_addr");
    int (*cf)(void) = (int (*)(void))dlsym(h, "d_callf");
    void *(*fp)(void) = (void *(*)(void))dlsym(h, "d_fptr");
    inc();
    printf("g=%d main_g=%lx lib_g=%lx main_f=%lx lib_call=%d lib_fptr=%lx\n", shared_g,
           (unsigned long)&shared_g, (unsigned long)ad(), (unsigned long)(void *)shared_f,
           cf(), (unsigned long)fp());
    fflush(stdout);
    after_dlopen();
    return 0;
}
"#;

/// The library side of `DL_MAIN`. `-DIFUNC` makes `shared_f` an IFUNC, `-DALIASED` adds
/// a default-visibility alias `shared_z` of `shared_g` (exported alone with a dynamic
/// list), `-DPROT` makes `shared_g` protected with that alias.
const DL_LIB: &str = r#"#ifdef PROT
__attribute__((visibility("protected"))) int shared_g = 100;
#else
int shared_g = 100;
#endif
#if defined(ALIASED) || defined(PROT)
extern int shared_z __attribute__((alias("shared_g"), visibility("default")));
int *d_z(void) { return &shared_z; }
#endif
#ifdef IFUNC
static int impl_f(void) { return 100; }
static void *res_f(void) { return (void *)impl_f; }
int shared_f(void) __attribute__((ifunc("res_f")));
#else
int shared_f(void) { return 100; }
#endif
void d_inc(void) { shared_g++; }
int *d_addr(void) { return &shared_g; }
int d_callf(void) { return shared_f(); }
void *d_fptr(void) { return (void *)shared_f; }
"#;

/// Checks a bare `&name` against what the program and the library use: the program's
/// address when the library uses the program's copy (`shared`), else refused as
/// defined in several modules. `lenient`: a refusal is also right when shared.
async fn check_bare_name(
    state: &Arc<Mutex<AppState>>,
    case: &str,
    name: &str,
    (main_addr, shared, lenient): (u64, bool, bool),
    wrong: &mut Vec<String>,
) {
    let expr = format!("&{name}");
    let got = call_tool("evaluate", json!({ "expr": expr }), state).await;
    let ok = match (&got, shared) {
        (Ok(v), true) => v["value"].as_u64() == Some(main_addr),
        (Err(e), false) => format!("{e:#}").contains("defined in 2 modules"),
        (Err(e), true) => lenient && format!("{e:#}").contains("defined in 2 modules"),
        (Ok(_), false) => false,
    };
    if !ok {
        let got = got.map_err(|e| format!("{e:#}"));
        wrong.push(format!(
            "{case}: {expr}: library uses the program's copy: {shared} \
             (program's at 0x{main_addr:x}), evaluate gave {got:?}"
        ));
    }
}

/// #441: a bare name the program and a library both define. Data means the program's
/// copy only where the library's own relocated slots, read in the live target, hold the
/// program's address; a function defined in several modules is always refused (calls
/// may be bound or inlined inside a module). Each case checks the evaluator against
/// what the program and the library print about the copies they use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_name_means_the_programs_copy_only_where_every_library_binds_to_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-eval-dl-copies");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("dl.c"), DL_MAIN).unwrap();
    std::fs::write(root.join("libd.c"), DL_LIB).unwrap();
    std::fs::write(
        root.join("dl.list"),
        "{ d_inc; d_addr; d_callf; d_fptr; };\n",
    )
    .unwrap();
    std::fs::write(
        root.join("al.list"),
        "{ shared_z; d_z; d_inc; d_addr; d_callf; d_fptr; };\n",
    )
    .unwrap();
    let lib = |out: &'static str, extra: &'static [&'static str]| {
        let mut a = vec!["-shared", "-fPIC"];
        a.extend_from_slice(extra);
        a.extend_from_slice(&["-o", out, "libd.c"]);
        a
    };
    let builds = [
        lib("libd.so", &[]),
        lib("libds.so", &["-Wl,-Bsymbolic"]),
        lib("libdl.so", &["-Wl,--dynamic-list=dl.list"]),
        lib("libdf.so", &["-Wl,-Bsymbolic-functions"]),
        lib("libdn.so", &["-O2", "-fno-semantic-interposition"]),
        lib("libis.so", &["-DIFUNC", "-Wl,-Bsymbolic"]),
        lib("libal.so", &["-DALIASED", "-Wl,--dynamic-list=al.list"]),
        lib("libpa.so", &["-DPROT"]),
        vec!["-o", "dl", "dl.c", "-ldl"],
        vec!["-rdynamic", "-o", "dlx", "dl.c", "-ldl"],
        vec!["-rdynamic", "-DALIAS", "-o", "dla", "dl.c", "-ldl"],
    ];
    for args in builds {
        let status = std::process::Command::new("gcc")
            .args(["-O0", "-g"])
            .args(&args)
            .current_dir(&root)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(status.success(), "build {args:?} failed");
    }
    let state = registered_state(&base, &root).await;
    // (binary, library, the library uses the program's shared_g); None: not pinned down
    // here (the compiler decides), only checked against what the library prints.
    let cases = [
        ("dl", "libd.so", Some(false)),
        ("dlx", "libd.so", Some(true)),
        ("dla", "libd.so", Some(true)),
        ("dlx", "libds.so", Some(false)),
        ("dlx", "libdl.so", Some(false)),
        ("dlx", "libdf.so", Some(true)),
        ("dlx", "libdn.so", None),
        ("dlx", "libis.so", Some(false)),
        ("dlx", "libal.so", Some(false)),
        ("dlx", "libpa.so", Some(false)),
    ];
    let mut wrong = Vec::new();
    for (bin, lib, g_shared) in cases {
        let case = format!("{bin} ./{lib}");
        tool(
            &state,
            "launch",
            json!({ "binary": bin, "args": [format!("./{lib}")] }),
        )
        .await;
        stop_at(&state, json!("after_dlopen"), false).await;
        let out = tool(&state, "read_output", json!({})).await;
        let line = text(&out["stdout"]["text"]).to_string();
        let field = |key: &str| {
            line.split_whitespace()
                .find_map(|w| w.strip_prefix(key))
                .map(|v| u64::from_str_radix(v, 16).unwrap())
                .unwrap_or_else(|| panic!("{case}: no {key} in {line:?}"))
        };
        let main_g = field("main_g=");
        let g_is_main = field("lib_g=") == main_g;
        if g_shared.is_some_and(|w| w != g_is_main) {
            panic!("{case}: fixture: shared_g shared={g_is_main}, want {g_shared:?}: {line}");
        }
        check_bare_name(
            &state,
            &case,
            "shared_g",
            (main_g, g_is_main, false),
            &mut wrong,
        )
        .await;
        // A function defined in both is refused whatever the library binds.
        check_bare_name(
            &state,
            &case,
            "shared_f",
            (field("main_f="), false, false),
            &mut wrong,
        )
        .await;
        cont_to_exit(&state).await;
        tool(&state, "reset", json!({})).await;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The program side for C++ data with vague linkage: an `inline` variable and a
/// template static (`STB_GNU_UNIQUE`), plus a plain namespace global, in the program and
/// in the library it dlopens; prints each copy as both sides use it.
const CPP_MAIN: &str = r#"#include <dlfcn.h>
#include <cstdio>
inline int ivar = 1;
namespace ns { int counter = 1; }
template <class T> struct S { static int s; };
template <class T> int S<T>::s = 1;
int touch() { return ivar + S<int>::s + ns::counter; }
extern "C" __attribute__((noinline)) void after_dlopen(void) { __asm__ volatile(""); }
int main(int argc, char **argv) {
    (void)argc;
    void *h = dlopen(argv[1], RTLD_NOW);
    if (!h) { puts(dlerror()); return 1; }
    auto a = (int *(*)(int))dlsym(h, "lib_addr");
    std::printf("main_ivar=%lx lib_ivar=%lx main_S=%lx lib_S=%lx main_ns=%lx lib_ns=%lx\n",
                (unsigned long)&ivar, (unsigned long)a(0), (unsigned long)&S<int>::s,
                (unsigned long)a(2), (unsigned long)&ns::counter, (unsigned long)a(1));
    std::fflush(stdout);
    after_dlopen();
    return touch() == 0;
}
"#;

const CPP_LIB: &str = r#"inline int ivar = 100;
namespace ns { int counter = 100; }
template <class T> struct S { static int s; };
template <class T> int S<T>::s = 100;
extern "C" int *lib_addr(int i) { return i == 0 ? &ivar : i == 1 ? &ns::counter : &S<int>::s; }
"#;

/// #441: C++ `inline` variables and template statics are unique symbols; a `-Bsymbolic`
/// library keeps relocations for them that bind to its own copies, which the live slot
/// check sees. Each name is checked against the copies both sides print.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpp_unique_data_of_a_bsymbolic_library_is_not_taken_for_the_programs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-eval-cpp-unique");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("cm.cpp"), CPP_MAIN).unwrap();
    std::fs::write(root.join("cl.cpp"), CPP_LIB).unwrap();
    let builds: [&[&str]; 3] = [
        &["-shared", "-fPIC", "-o", "libcl.so", "cl.cpp"],
        &[
            "-shared",
            "-fPIC",
            "-Wl,-Bsymbolic",
            "-o",
            "libcls.so",
            "cl.cpp",
        ],
        &["-rdynamic", "-o", "cm", "cm.cpp", "-ldl"],
    ];
    for args in builds {
        let status = std::process::Command::new("g++")
            .args(["-std=c++17", "-O0", "-g"])
            .args(args)
            .current_dir(&root)
            .status()
            .expect("g++ available (run in the Docker test container)");
        assert!(status.success(), "build {args:?} failed");
    }
    let state = registered_state(&base, &root).await;
    let mut wrong = Vec::new();
    for (lib, bsymbolic) in [("libcl.so", false), ("libcls.so", true)] {
        let case = format!("cm ./{lib}");
        tool(
            &state,
            "launch",
            json!({ "binary": "cm", "args": [format!("./{lib}")] }),
        )
        .await;
        stop_at(&state, json!("after_dlopen"), false).await;
        let out = tool(&state, "read_output", json!({})).await;
        let line = text(&out["stdout"]["text"]).to_string();
        let field = |key: &str| {
            line.split_whitespace()
                .find_map(|w| w.strip_prefix(key))
                .map(|v| u64::from_str_radix(v, 16).unwrap())
                .unwrap_or_else(|| panic!("{case}: no {key} in {line:?}"))
        };
        for (name, key) in [
            ("ivar", "ivar="),
            ("`S<int>::s`", "S="),
            ("ns::counter", "ns="),
        ] {
            let main = field(&format!("main_{key}"));
            let shared = field(&format!("lib_{key}")) == main;
            if bsymbolic && shared {
                panic!("{case}: fixture: {name} is shared under -Bsymbolic: {line}");
            }
            check_bare_name(&state, &case, name, (main, shared, true), &mut wrong).await;
        }
        cont_to_exit(&state).await;
        tool(&state, "reset", json!({})).await;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `evaluate` with globals at the first `divu64(1, 1)` stop (`pc`), libraries loaded.
async fn check_globals(state: &Arc<Mutex<AppState>>, pc: u64) {
    let value = |v: &Value| v["value"].as_u64().unwrap_or_else(|| panic!("{v}"));
    let holder = tool(state, "evaluate", json!({ "expr": "&g_holder" })).await;
    assert_eq!(holder["kind"], "symbol_addr", "{holder}");
    let global = tool(state, "evaluate", json!({ "expr": "globalL" })).await;
    assert_eq!(global["kind"], "symbol", "{global}");
    assert_eq!(global["size"], 8, "{global}");
    // The program's own pointer: the symbol address is the live (ASLR) one.
    assert_eq!(value(&global), value(&holder), "{global} {holder}");
    let addr = tool(state, "evaluate", json!({ "expr": "&globalL" })).await;
    assert_eq!(addr["kind"], "symbol_addr", "{addr}");
    assert_eq!(value(&addr), symbol_addr(state, "globalL").await, "{addr}");
    assert_eq!(addr["addr_hex"], global["addr_hex"], "{addr} {global}");
    for (expr, want) in [
        ("*(u32)(globalL+16)", 3),
        ("*(u32)(globalL + 20) == 0x77", 1),
        ("g_small", 0x1234),
        ("g_flag", 0),
        ("liba.so!dup_counter", 11),
        ("libb.so!dup_counter", 22),
        ("!(rdi == 0) || g_flag == 1", 1),
        ("rdi == 0 || g_flag == 1", 0),
        ("rdi == 1 && g_flag == 0 && *(u32)(globalL+16) == 3", 1),
        ("environ != 0", 1),
        ("divu64", pc),
        ("&divu64", pc),
    ] {
        let got = tool(state, "evaluate", json!({ "expr": expr })).await;
        assert_eq!(value(&got), want, "{expr}: {got}");
    }
    let skipped = tool(
        state,
        "evaluate",
        json!({ "expr": "g_flag == 1 && *(u64)0 == 0" }),
    )
    .await;
    assert_eq!(
        (value(&skipped), skipped["derefs"].as_u64()),
        (0, Some(1)),
        "{skipped}"
    );
    let libc = tool(state, "evaluate", json!({ "expr": "&libc.so.6!environ" })).await;
    assert_eq!(libc["module"], "libc.so.6", "{libc}");
    for (expr, want) in [
        ("nosuch", "unknown register or symbol `nosuch`"),
        ("g_holder", "`g_holder` is 24 bytes"),
        ("t_counter", "thread-local"),
        ("dup_counter", "defined in 2 modules"),
        ("dup_counter", "liba.so!dup_counter at 0x"),
        ("dup_counter", "libb.so!dup_counter at 0x"),
    ] {
        let err = refused(state, "evaluate", json!({ "expr": expr })).await;
        assert!(err.contains(want), "{expr}: {err}");
    }
    // Resolution errors on a short-circuited side are still refused when set.
    for cond in ["rdi == 0 && nosuch == 1", "rdi == 1 || dup_counter == 1"] {
        let err = refused(
            state,
            "set_breakpoint",
            json!({ "addr": "divu64", "condition": cond }),
        )
        .await;
        assert!(err.contains(&format!("condition `{cond}`")), "{err}");
    }
}
