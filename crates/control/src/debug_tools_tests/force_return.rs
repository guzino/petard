// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `force_return` across return types and ABIs.

use super::*;

/// Build `src` as `bin` with `flags` in a fresh project root registered as `p1`.
async fn gcc_state(name: &str, bin: &str, src: &str, flags: &[&str]) -> Arc<Mutex<AppState>> {
    cc_state("gcc", "c", name, bin, src, flags).await
}

/// [`gcc_state`] for a C++ source, built with g++.
async fn gxx_state(name: &str, bin: &str, src: &str, flags: &[&str]) -> Arc<Mutex<AppState>> {
    cc_state("g++", "cpp", name, bin, src, flags).await
}

fn hex_u64(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap()
}

/// `function` of every `forced_returns` event on the IR process nodes.
async fn forced_functions(state: &Arc<Mutex<AppState>>) -> Vec<String> {
    let app = state.lock().await;
    app.session
        .ir
        .nodes
        .values()
        .filter_map(|n| n.props.get("forced_returns").and_then(Value::as_array))
        .flatten()
        .filter_map(|e| e["function"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_pops_frame_with_value() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for opt in ["-O0", "-O2"] {
        let state = gcc_state(
            &format!("debug-force-return{opt}"),
            "forced",
            FORCE_RETURN_FIXTURE,
            &[opt],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "forced" })).await;
        let parse = symbol_addr(&state, "parse").await;

        // int return at the entry: parse's body never runs (parse_calls stays 0 for it).
        let bp = stop_at(&state, json!("parse"), true).await;
        let regs = tool(&state, "get_regs", json!({})).await["regs"].clone();
        let sp = regs["rsp"].as_u64().unwrap();
        let ret = tool(&state, "force_return", json!({ "value": -1 })).await;
        assert_eq!(ret["ok"], true, "{opt}: {ret}");
        assert_eq!(ret["returned_from"], "parse", "{opt}: {ret}");
        assert!(text(&ret["to"]).starts_with("main+"), "{opt}: {ret}");
        assert_eq!(ret["popped_frames"], 1, "{opt}: {ret}");
        assert_eq!(ret["exact"], true, "{opt}: {ret}");
        assert_eq!(ret["old"]["pc"].as_u64(), Some(parse), "{opt}: {ret}");
        assert_eq!(hex_u64(&ret["old"]["sp_hex"]), sp, "{opt}: {ret}");
        assert_eq!(hex_u64(&ret["new"]["sp_hex"]), sp + 8, "{opt}: {ret}");
        assert_eq!(ret["value"]["rax_i64"], -1, "{opt}: {ret}");
        assert_eq!(
            ret["value"]["rax_hex"], "0xffffffffffffffff",
            "{opt}: {ret}"
        );
        assert_eq!(
            ret["registers"]["rip"]["old"],
            format!("0x{parse:x}"),
            "{opt}: {ret}"
        );
        // The thread sat on the breakpoint mid step-off: its int3 is back in place.
        assert_eq!(ret["breakpoint_rearmed"], bp["id"], "{opt}: {ret}");
        let now = tool(&state, "get_regs", json!({})).await["regs"].clone();
        assert_eq!(now["rax"].as_u64(), Some(u64::MAX), "{opt}: {now}");
        assert_eq!(now["rip"].as_u64(), ret["new"]["pc"].as_u64(), "{opt}");
        assert_eq!(now["rsp"].as_u64(), Some(sp + 8), "{opt}");
        // The re-planted breakpoint catches the second call; that one runs normally.
        let again = cont(&state).await;
        assert_eq!(
            again["stop_reason"]["breakpoint_id"], bp["id"],
            "{opt}: {again}"
        );
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

        // Pointer return (B-13 step 3): the allocator wrapper returns NULL and the
        // caller's NULL path runs.
        stop_at(&state, json!("xalloc"), false).await;
        let null = tool(&state, "force_return", json!({ "value": 0 })).await;
        assert_eq!(null["returned_from"], "xalloc", "{opt}: {null}");
        assert!(text(&null["to"]).starts_with("make_buf+"), "{opt}: {null}");

        // double return in xmm0; rax is left alone.
        stop_at(&state, json!("ratio"), false).await;
        let f = tool(&state, "force_return", json!({ "float": 2.5 })).await;
        assert_eq!(f["value"]["xmm0"], 2.5, "{opt}: {f}");
        assert_eq!(f["exact"], true, "{opt}: {f}");
        assert!(f["value"].get("rax").is_none(), "{opt}: {f}");

        // Mid-function, past the prologue: stop in clobber right after its first call,
        // then return from it. CFI restores what clobber saved (rbx at -O2, where there
        // is no frame pointer).
        stop_at(&state, json!("leafwork"), false).await;
        stop_at(&state, json!("*(u64)$rsp"), false).await;
        let mid = tool(&state, "force_return", json!({ "value": 5 })).await;
        assert_eq!(mid["returned_from"], "clobber", "{opt}: {mid}");
        assert_eq!(mid["exact"], true, "{opt}: {mid}");
        assert_eq!(mid["popped"][0]["unwound_by"], "cfi", "{opt}: {mid}");
        let restored: Vec<&str> = mid["restored"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let want = if opt == "-O2" { "rbx" } else { "rbp" };
        assert!(restored.contains(&want), "{opt}: {mid}");
        // clobber left at least one of them different from main's value; the printed
        // keep / k2 below prove they were put back.
        assert!(
            restored.iter().any(|r| mid["registers"].get(*r).is_some()),
            "{opt}: {mid}"
        );

        // Nested: from leafwork, pop leafwork and clobber (frame 1) in one call.
        stop_at(&state, json!("leafwork"), false).await;
        let nested = tool(&state, "force_return", json!({ "value": 6, "frame": 1 })).await;
        assert_eq!(nested["popped_frames"], 2, "{opt}: {nested}");
        assert_eq!(nested["returned_from"], "clobber", "{opt}: {nested}");
        assert!(
            text(&nested["popped"][0]["label"]).starts_with("leafwork"),
            "{opt}: {nested}"
        );
        assert!(text(&nested["to"]).starts_with("main+"), "{opt}: {nested}");

        assert_eq!(
            forced_functions(&state).await,
            ["parse", "xalloc", "ratio", "clobber", "clobber"],
            "{opt}: IR process node evidence"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{opt}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(
            out["stdout"]["text"],
            "parse=-1,2 calls=1\nbuf=NULL path allocs=0\nratio=2.50\n\
             clobber=5,6 keep=1007 k2=3022\n",
            "{opt}: {out}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_without_cfi_is_exact_only_at_the_entry() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    // No .eh_frame for the fixture's own functions; rbp is a frame pointer.
    let state = gcc_state(
        "debug-force-return-nocfi",
        "nocfi",
        FORCE_RETURN_FIXTURE,
        &[
            "-O0",
            "-fno-asynchronous-unwind-tables",
            "-fno-unwind-tables",
            "-fno-omit-frame-pointer",
        ],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "nocfi" })).await;

    // At the first instruction nothing is pushed yet: rip = [rsp], rsp += 8 is exact.
    stop_at(&state, json!("parse"), false).await;
    let entry = tool(&state, "force_return", json!({ "value": "-1" })).await;
    assert_eq!(entry["exact"], true, "{entry}");
    assert_eq!(entry["popped"][0]["unwound_by"], "entry", "{entry}");
    assert_eq!(entry["value"]["rax_i64"], -1, "{entry}");

    // Past the prologue (the `parse_calls++` line): refused, and nothing changes.
    stop_at(&state, json!("nocfi.c:6"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let refused = call_tool("force_return", json!({ "value": 7 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.starts_with("unsafe_pop: "), "{refused}");
    assert!(refused.contains("no CFI"), "{refused}");
    assert!(refused.contains("force: true"), "{refused}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");

    // force: true pops through the frame pointer and says it may be inexact.
    let forced = tool(&state, "force_return", json!({ "value": 7, "force": true })).await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert_eq!(
        forced["popped"][0]["unwound_by"], "frame_pointer",
        "{forced}"
    );
    assert!(
        forced["warnings"][0].as_str().unwrap().contains("no CFI"),
        "{forced}"
    );
    assert!(text(&forced["to"]).starts_with("main+"), "{forced}");

    // Other refusals: past the outermost frame, and a non-integer value.
    stop_at(&state, json!("xalloc"), false).await;
    let deep = call_tool("force_return", json!({ "frame": 200 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(deep.starts_with("cannot pop frame 200"), "{deep}");
    let bad = call_tool("force_return", json!({ "value": 1.5 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(bad.contains("not an integer"), "{bad}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    // Neither parse body reached `parse_calls++`.
    assert!(stdout.starts_with("parse=-1,7 calls=0\n"), "{stdout}");
}

/// A hardware breakpoint stop leaves RF set for the instruction it stopped on (the
/// kernel sets it on every vendor). Moving rip by `force_return` or `set_regs` clears it
/// (#646): a hardware breakpoint at the new rip, the return address here, still fires,
/// instead of being skipped by the stale RF.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_at_a_moved_rip_fires_despite_rf() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for how in ["force_return", "set_regs"] {
        let name = format!("debug-646-rf-{how}");
        let state = gcc_state(&name, "forced", FORCE_RETURN_FIXTURE, &["-O0"]).await;
        tool(&state, "launch", json!({ "binary": "forced" })).await;
        let entry = json!({ "addr": "parse", "kind": "hardware" });
        let entry = tool(&state, "set_breakpoint", entry).await;
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "hardware_breakpoint", "{how}: {stop}");
        assert_eq!(r["breakpoint_id"], entry["id"], "{how}: {stop}");
        assert_ne!(
            eflags(&state).await & EFLAGS_RF,
            0,
            "{how}: RF after the hw stop"
        );
        let back = json!({ "addr": "*(u64)$rsp", "kind": "hardware" });
        let back = tool(&state, "set_breakpoint", back).await;
        let to = back["addr"].as_u64().expect("return address");
        if how == "force_return" {
            let ret = tool(&state, "force_return", json!({ "value": -1 })).await;
            assert_eq!(ret["new"]["pc"].as_u64(), Some(to), "{ret}");
        } else {
            let regs = tool(&state, "get_regs", json!({})).await;
            let sp = regs["regs"]["rsp"].as_u64().expect("rsp");
            let set = json!({ "regs": { "rip": to, "rsp": sp + 8, "rax": u64::MAX } });
            tool(&state, "set_regs", set).await;
        }
        assert_eq!(
            eflags(&state).await & EFLAGS_RF,
            0,
            "{how}: RF at the new rip"
        );
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "hardware_breakpoint", "{how}: {stop}");
        assert_eq!(r["breakpoint_id"], back["id"], "{how}: {stop}");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(to), "{how}");
        for bp in [&entry, &back] {
            tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        }
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{how}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert!(
            stdout.starts_with("parse=-1,2 calls=1\n"),
            "{how}: {stdout}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_a_thread_holding_an_unreported_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-force-return-held").await;
    tool(&state, "select_thread", json!({ "tid": h })).await;
    let err = call_tool("force_return", json!({ "value": 0 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not reported"), "{err}");
    let (pcs, held) = thread_pcs(&state).await;
    assert_eq!(held.len(), 1, "the held stop is untouched: {held:?}");
    assert!(pcs.contains(&(h, tick + 1)), "{pcs:?}");
    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    release_and_exit(&state).await;
}

/// Returns `force_return` cannot fill in: a struct over 16 bytes (sret), a `long double`
/// (x87), and a 16-byte struct placed by the ABI's field classification. `half` and
/// `twice` are forced with the value in the wrong register class (#548).
const FORCE_RETURN_TYPES_FIXTURE: &str = r#"#include <stdio.h>
struct big { long a[4]; };
struct pair { long a, b; };
__attribute__((noipa)) struct big mkbig(long x) {
    struct big b = {{x, x + 1, x + 2, x + 3}};
    return b;
}
__attribute__((noipa)) long double ld(int n) { return n / 3.0L; }
__attribute__((noipa)) struct pair mkpair(long x) {
    struct pair p = {x, x * 2};
    return p;
}
__attribute__((noipa)) double half(int n) { return n / 2.0; }
__attribute__((noipa)) long twice(long n) { return n * 2; }
int main(void) {
    struct big b = mkbig(5);
    long double v = ld(3);
    struct pair p = mkpair(4);
    double h1 = half(3);
    double h2 = half(5);
    long t = twice(4);
    (void)h1;
    (void)t;
    printf("big=%ld ld=%.1Lf pair=%ld,%ld half=%.2f\n", b.a[0], v, p.a, p.b, h2);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_sret_and_long_double_returns() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gcc_state(
        "debug-force-return-types",
        "rtypes",
        FORCE_RETURN_TYPES_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "rtypes" })).await;
    let err = |args: Value| {
        let state = Arc::clone(&state);
        async move {
            call_tool("force_return", args, &state)
                .await
                .unwrap_err()
                .to_string()
        }
    };

    // Argument checks come first.
    let bad_frame = err(json!({ "frame": -1 })).await;
    assert!(bad_frame.contains("non-negative integer"), "{bad_frame}");
    let lone_size = err(json!({ "float_size": 4 })).await;
    assert!(lone_size.contains("float_size needs float"), "{lone_size}");

    // sret: refused unless force; forced, it is not exact.
    stop_at(&state, json!("mkbig"), false).await;
    let sret = err(json!({ "value": 0 })).await;
    assert!(sret.starts_with("unsafe_pop: "), "{sret}");
    assert!(sret.contains("sret"), "{sret}");
    // rax must still hold the sret pointer (rdi at entry), which the caller may use.
    let forced = tool(
        &state,
        "force_return",
        json!({ "value": "$rdi", "force": true }),
    )
    .await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert!(text(&forced["warnings"][0]).contains("sret"), "{forced}");
    assert_eq!(
        forced["registers"]["orig_rax"],
        Value::Null,
        "unchanged at a breakpoint"
    );

    // long double: refused, and nothing was written.
    stop_at(&state, json!("ld"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let x87 = err(json!({ "float": 1.0 })).await;
    assert!(x87.contains("long double"), "{x87}");
    assert!(x87.contains("x87"), "{x87}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");

    // A 16-byte struct goes ahead with {rax, rdx}, flagged as not exact.
    stop_at(&state, json!("mkpair"), false).await;
    let pair = tool(
        &state,
        "force_return",
        json!({ "value": { "rax": 7, "rdx": 8 } }),
    )
    .await;
    assert_eq!(pair["exact"], false, "{pair}");
    assert!(text(&pair["warnings"][0]).contains("aggregate"), "{pair}");
    assert_eq!(pair["value"]["rdx"], 8, "{pair}");

    // A double forced with only value: rax is set, but the caller reads xmm0 (#548).
    stop_at(&state, json!("half"), false).await;
    let int_only = tool(&state, "force_return", json!({ "value": 7 })).await;
    assert_eq!(int_only["exact"], false, "{int_only}");
    let why = text(&int_only["warnings"][0]);
    assert!(why.contains("xmm0") && why.contains("float"), "{int_only}");
    // Forced with float, it is exact and the caller prints the value.
    stop_at(&state, json!("half"), false).await;
    let fl = tool(&state, "force_return", json!({ "float": 9.25 })).await;
    assert_eq!(fl["exact"], true, "{fl}");
    assert!(fl.get("warnings").is_none(), "{fl}");
    // An integer forced with only float: the caller reads a stale rax.
    stop_at(&state, json!("twice"), false).await;
    let fl_only = tool(&state, "force_return", json!({ "float": 1.0 })).await;
    assert_eq!(fl_only["exact"], false, "{fl_only}");
    let why = text(&fl_only["warnings"][0]);
    assert!(why.contains("rax") && why.contains("value"), "{fl_only}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    assert!(stdout.ends_with(" ld=1.0 pair=7,8 half=9.25\n"), "{stdout}");
}

/// An 8-byte C++ class with a user destructor is returned through a hidden pointer like
/// an sret struct; an 8-byte trivial one comes back in rax (#548).
const FORCE_RETURN_CPP_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Handle {
    long fd;
    explicit Handle(long f) : fd(f) {}
    ~Handle() { sink = fd; }
};
struct Plain { long a; };
extern "C" __attribute__((noipa)) Handle open_handle(long f) {
    sink = f;
    return Handle(f);
}
extern "C" __attribute__((noipa)) Plain mkplain(long x) {
    sink = x;
    Plain p = {x};
    return p;
}
int main() {
    Handle h1 = open_handle(3);
    Handle h2 = open_handle(4);
    Plain p = mkplain(5);
    std::printf("fd=%ld plain=%ld\n", h2.fd, p.a);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_treats_nontrivial_cpp_class_as_sret() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gxx_state(
        "debug-force-return-cpp",
        "rcpp",
        FORCE_RETURN_CPP_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "rcpp" })).await;

    // Refused unless force, and nothing is written.
    stop_at(&state, json!("open_handle"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("unsafe_pop: "), "{err}");
    assert!(err.contains("sret") && err.contains("non-trivial"), "{err}");
    assert!(err.contains("(8 bytes)"), "{err}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");
    let forced = tool(
        &state,
        "force_return",
        json!({ "value": "$rdi", "force": true }),
    )
    .await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert!(text(&forced["warnings"][0]).contains("sret"), "{forced}");

    // A trivial 8-byte class is a small aggregate in rax, not sret.
    stop_at(&state, json!("mkplain"), false).await;
    let plain = tool(&state, "force_return", json!({ "value": 9 })).await;
    assert_eq!(plain["exact"], false, "{plain}");
    assert!(text(&plain["warnings"][0]).contains("aggregate"), "{plain}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    assert_eq!(stdout, "fd=4 plain=9\n", "{out}");
}

/// `float` and `double` returns forced with and without a matching `float_size` (#552).
const FORCE_RETURN_WIDTH_FIXTURE: &str = r#"#include <stdio.h>
volatile long sink;
__attribute__((noinline)) float fhalf(int n) {
    sink = n;
    return n / 2.0f;
}
__attribute__((noinline)) double dhalf(int n) {
    sink = n;
    return n / 2.0;
}
int main(void) {
    float a = fhalf(1);
    float b = fhalf(2);
    double c = dhalf(3);
    printf("a=%.3f b=%.3f c=%.3f\n", a, b, c);
    return 0;
}
"#;

/// #552: `float` is written at the DWARF return type's width; a `float_size` that
/// disagrees is converted and reported with `exact: false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_converts_float_width_to_the_return_type() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("gcc", "clang") {
        let state = cc_state(
            cc,
            "c",
            &format!("debug-552-width-{cc}"),
            "fw",
            FORCE_RETURN_WIDTH_FIXTURE,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "fw" })).await;

        // No float_size: a float return gets a 4-byte float, exactly.
        stop_at(&state, json!("fhalf"), false).await;
        let exact = tool(&state, "force_return", json!({ "float": 2.5 })).await;
        assert_eq!(exact["exact"], true, "{cc}: {exact}");
        assert_eq!(exact["value"]["float_size"], 4, "{cc}: {exact}");

        // float_size 8 for a float return: converted, not exact.
        stop_at(&state, json!("fhalf"), false).await;
        let wide = tool(
            &state,
            "force_return",
            json!({ "float": 1.5, "float_size": 8 }),
        )
        .await;
        assert_eq!(wide["exact"], false, "{cc}: {wide}");
        let why = text(&wide["warnings"][0]);
        assert!(
            why.contains("float_size 8") && why.contains("4-byte"),
            "{cc}: {wide}"
        );
        assert_eq!(wide["value"]["float_size"], 4, "{cc}: {wide}");

        // float_size 4 for a double return: converted, not exact.
        stop_at(&state, json!("dhalf"), false).await;
        let narrow = tool(
            &state,
            "force_return",
            json!({ "float": 0.75, "float_size": 4 }),
        )
        .await;
        assert_eq!(narrow["exact"], false, "{cc}: {narrow}");
        let why = text(&narrow["warnings"][0]);
        assert!(
            why.contains("float_size 4") && why.contains("8-byte"),
            "{cc}: {narrow}"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "a=2.500 b=1.500 c=0.750\n", "{cc}: {out}");
    }
}

/// Classes that are or are not trivial for the purposes of calls (#552): dynamic ones
/// (a virtual function, an inherited vptr, a virtual base) and one whose copy and move
/// constructors are all deleted go through a hidden pointer; one with a deleted copy and
/// a defaulted move constructor comes back in rax.
const FORCE_RETURN_ITANIUM_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Dyn {
    long a;
    virtual long get() const { return a; }
};
struct DynKid : Dyn {};
struct VBase { long a; };
struct VKid : virtual VBase {};
struct MoveOnly {
    long a;
    explicit MoveOnly(long x) : a(x) {}
    MoveOnly(const MoveOnly &) = delete;
    MoveOnly(MoveOnly &&) = default;
};
struct NoCopy {
    long a;
    explicit NoCopy(long x) : a(x) {}
    NoCopy(const NoCopy &) = delete;
};
extern "C" __attribute__((noinline)) Dyn mkdyn(long x) {
    sink = x;
    Dyn d;
    d.a = x;
    return d;
}
extern "C" __attribute__((noinline)) DynKid mkkid(long x) {
    sink = x;
    DynKid d;
    d.a = x;
    return d;
}
extern "C" __attribute__((noinline)) VKid mkvkid(long x) {
    sink = x;
    VKid v;
    v.a = x;
    return v;
}
extern "C" __attribute__((noinline)) MoveOnly mkmove(long x) {
    sink = x;
    return MoveOnly(x);
}
extern "C" __attribute__((noinline)) NoCopy mknocopy(long x) {
    sink = x;
    return NoCopy(x);
}
int main() {
    Dyn d = mkdyn(1);
    DynKid k = mkkid(2);
    VKid v = mkvkid(3);
    MoveOnly m = mkmove(4);
    NoCopy n = mknocopy(5);
    std::printf("%ld %ld %ld %ld %ld\n", d.get(), k.get(), v.a, m.a, n.a);
    return 0;
}
"#;

/// #552: the Itanium "non-trivial for the purposes of calls" rule for dynamic classes and
/// deleted copy constructors, with g++ (no DW_AT_calling_convention) and clang++.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_applies_itanium_trivial_for_calls_rule() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("g++", "clang++") {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-552-itanium-{cc}"),
            "ita",
            FORCE_RETURN_ITANIUM_FIXTURE,
            &["-O0", "-std=c++17"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "ita" })).await;
        // sret: refused, naming why; the function then runs to its real return.
        // gcc writes no DW_AT_calling_convention, so the reason is Petard's own reading
        // of the class (the vptr of DynKid is Dyn's); clang's attribute decides.
        for (func, class, dynamic) in [
            ("mkdyn", "Dyn", "Dyn is dynamic"),
            ("mkkid", "DynKid", "Dyn is dynamic"),
            ("mkvkid", "VKid", "VKid is dynamic (a virtual base)"),
        ] {
            let why = if cc == "g++" {
                dynamic.to_string()
            } else {
                format!("{class} DW_CC_pass_by_reference")
            };
            stop_at(&state, json!(func), false).await;
            let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("unsafe_pop: "), "{cc} {func}: {err}");
            assert!(
                err.contains(&format!("returns struct {class} (")) && err.contains("sret"),
                "{cc} {func}: {err}"
            );
            assert!(err.contains(&why), "{cc} {func}: {err}");
        }
        // A deleted copy and a defaulted move constructor: trivial for calls, in rax.
        stop_at(&state, json!("mkmove"), false).await;
        let moved = tool(&state, "force_return", json!({ "value": 40 })).await;
        assert_eq!(moved["exact"], false, "{cc}: {moved}");
        let why = text(&moved["warnings"][0]);
        assert!(
            why.contains("aggregate") && !why.contains("sret"),
            "{cc}: {moved}"
        );
        // Only a deleted copy constructor (no move constructor is declared): sret.
        stop_at(&state, json!("mknocopy"), false).await;
        let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("unsafe_pop: "), "{cc}: {err}");
        assert!(
            err.contains("returns struct NoCopy (8 bytes)"),
            "{cc}: {err}"
        );
        if cc == "g++" {
            // gcc writes no DW_AT_calling_convention: Petard's own reading of the class.
            assert!(err.contains("all deleted"), "{cc}: {err}");
        }

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "1 2 3 40 5\n", "{cc}: {out}");
    }
}

/// A defaulted copy constructor, a user-provided one with a compiled body, and a class
/// with none (#552).
const FORCE_RETURN_DWARF4_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Defaulted {
    long a;
    explicit Defaulted(long x) : a(x) {}
    Defaulted(const Defaulted &) = default;
};
struct Provided {
    long a;
    explicit Provided(long x) : a(x) {}
    Provided(const Provided &o) : a(o.a) { sink = o.a; }
};
struct Plain { long a; };
extern "C" __attribute__((noinline)) Defaulted mkdefaulted(long x) {
    sink = x;
    return Defaulted(x);
}
extern "C" __attribute__((noinline)) Provided mkprovided(long x) {
    sink = x;
    return Provided(x);
}
extern "C" __attribute__((noinline)) Plain mkplain(long x) {
    sink = x;
    Plain p = {x};
    return p;
}
int main() {
    Defaulted d = mkdefaulted(1);
    Provided p = mkprovided(2);
    Provided q = p;
    Plain l = mkplain(3);
    std::printf("%ld %ld %ld\n", d.a, q.a, l.a);
    return 0;
}
"#;

/// #552: without DW_AT_calling_convention (gcc) and DW_AT_defaulted (strict DWARF 4), a
/// declared `= default` copy constructor cannot be told from a user-provided one: the
/// class is refused as possibly sret and forced only with `exact: false`. A compiled body
/// still proves a user-provided one. With gcc's DWARF 5 the same class is trivial. clang
/// in strict DWARF 4 also drops DW_AT_calling_convention and is read the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_is_inexact_when_strict_dwarf4_cannot_classify_a_class() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let mut runs = vec![("g++", true), ("g++", false)];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", true));
    }
    for (cc, strict) in runs {
        let flags: &[&str] = if strict {
            &["-O0", "-gdwarf-4", "-gstrict-dwarf"]
        } else {
            &["-O0", "-gdwarf-5"]
        };
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-552-dwarf4-{cc}-{strict}"),
            "d4",
            FORCE_RETURN_DWARF4_FIXTURE,
            flags,
        )
        .await;
        tool(&state, "launch", json!({ "binary": "d4" })).await;

        stop_at(&state, json!("mkdefaulted"), false).await;
        let forced = if strict {
            let err = call_tool("force_return", json!({ "value": 11 }), &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("unsafe_pop: "), "{err}");
            assert!(
                err.contains("may return struct Defaulted (8 bytes)")
                    && err.contains("does not mark = default"),
                "{cc}: {err}"
            );
            let forced = tool(
                &state,
                "force_return",
                json!({ "value": 11, "force": true }),
            )
            .await;
            assert!(
                text(&forced["warnings"][0]).contains("may return"),
                "{cc}: {forced}"
            );
            forced
        } else {
            let forced = tool(&state, "force_return", json!({ "value": 11 })).await;
            assert!(
                text(&forced["warnings"][0]).contains("aggregate"),
                "{cc}: {forced}"
            );
            forced
        };
        assert_eq!(forced["exact"], false, "{cc}: {forced}");

        // A body for the copy constructor in the unit: certainly user-provided.
        stop_at(&state, json!("mkprovided"), false).await;
        let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("returns struct Provided (8 bytes)")
                && err.contains("user-provided copy or move constructor"),
            "{cc} strict={strict}: {err}"
        );

        // No user-declared special members: a small aggregate either way.
        stop_at(&state, json!("mkplain"), false).await;
        let plain = tool(&state, "force_return", json!({ "value": 13 })).await;
        assert!(
            text(&plain["warnings"][0]).contains("aggregate"),
            "{cc}: {plain}"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "11 2 13\n", "{cc} strict={strict}: {out}");
    }
}

/// Classes defined out of line in a second unit (#619): clang's limited debug info leaves
/// only a declaration of them in the unit that returns them.
const FORCE_RETURN_KEY_UNIT: &str = r#"struct Poly { long a; virtual ~Poly(); virtual long get() const; };
Poly::~Poly() {}
long Poly::get() const { return a; }
struct ExtCopy { long a; explicit ExtCopy(long x); ExtCopy(const ExtCopy &o); };
ExtCopy::ExtCopy(long x) : a(x) {}
ExtCopy::ExtCopy(const ExtCopy &o) : a(o.a) {}
"#;

/// Every one of these is returned through a hidden pointer; each hides it behind
/// something the class reader must not give up on as "trivial" (#619): deep nesting,
/// typedef and array hops, a copy constructor with a default argument, a type unit, a
/// class only declared in this unit.
const FORCE_RETURN_HIDDEN_SRET_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct R { long a; ~R() { sink = 1; } };
struct MemDtor { long a; R r; };
struct L9 { R r; }; struct L8 { L9 x; }; struct L7 { L8 x; }; struct L6 { L7 x; };
struct L5 { L6 x; }; struct L4 { L5 x; }; struct L3 { L4 x; }; struct L2 { L3 x; };
struct L1 { L2 x; }; struct Deep { L1 x; };
typedef struct { R r; } TA; typedef const TA TB[1]; typedef struct { TB b; } TC_;
typedef TC_ TD[1]; typedef struct { TD d; } TE; typedef TE TF[1];
typedef struct { TF f; } TypedefNest;
template <class T> struct W { T t; };
using WDeep = W<W<W<W<W<W<W<W<W<R>>>>>>>>>;
struct CopyDefArg {
    long a;
    CopyDefArg(long x) : a(x) {}
    CopyDefArg(const CopyDefArg &o, int = 0) : a(o.a) { sink = 4; }
};
struct Poly { long a; virtual ~Poly(); virtual long get() const; };
struct HoldPoly { Poly p; };
struct ExtCopy { long a; explicit ExtCopy(long x); ExtCopy(const ExtCopy &o); };
// Two copy constructors: a trivial one does not make the other a non-copy one (#620).
struct TwoCopy {
    long a;
    TwoCopy(long x) : a(x) {}
    TwoCopy(const TwoCopy &) = default;
    TwoCopy(TwoCopy &o, long = 0) : a(o.a) { sink = 5; }
};
#define MK(T, name, init) \
    extern "C" __attribute__((noinline)) T name(long x) { sink = x; return init; }
MK(MemDtor, mk_memdtor, (MemDtor{x, {}}))
MK(Deep, mk_deep, Deep{})
MK(TypedefNest, mk_tdnest, TypedefNest{})
MK(WDeep, mk_wdeep, WDeep{})
MK(CopyDefArg, mk_copydefarg, CopyDefArg(x))
MK(HoldPoly, mk_holdpoly, HoldPoly{})
MK(ExtCopy, mk_extcopy, ExtCopy(x))
MK(TwoCopy, mk_twocopy, TwoCopy(x))
int main() {
    mk_memdtor(1); mk_deep(2); mk_tdnest(3); mk_wdeep(4);
    mk_copydefarg(5); mk_holdpoly(6); mk_extcopy(7); mk_twocopy(8);
    std::puts("done");
    return 0;
}
"#;

/// #619: whatever the class reader cannot follow (nesting deeper than its limit, a type
/// unit, a class only declared here, a copy constructor whose extra parameters may have no
/// default) refuses the pop instead of calling the class trivial. g++ with and without
/// -fdebug-types-section, clang++ with its default limited debug info.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_never_pops_a_hidden_sret_return() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let key = std::env::temp_dir().join(format!("petard-619-key-{}.cpp", std::process::id()));
    std::fs::write(&key, FORCE_RETURN_KEY_UNIT).unwrap();
    let key = key.to_str().unwrap().to_string();
    let mut runs = vec![("g++", false), ("g++", true)];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", false));
    }
    for (cc, types) in runs {
        let mut flags = vec!["-O0", "-std=c++17", "-w"];
        if types {
            flags.push("-fdebug-types-section");
        }
        flags.push(&key);
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-619-{cc}-{types}"),
            "hs",
            FORCE_RETURN_HIDDEN_SRET_FIXTURE,
            &flags,
        )
        .await;
        tool(&state, "launch", json!({ "binary": "hs" })).await;
        for func in [
            "mk_memdtor",
            "mk_deep",
            "mk_tdnest",
            "mk_wdeep",
            "mk_copydefarg",
            "mk_holdpoly",
            "mk_extcopy",
            "mk_twocopy",
        ] {
            stop_at(&state, json!(func), false).await;
            let err = call_tool("force_return", json!({ "value": 0 }), &state)
                .await
                .map(|v| v.to_string())
                .expect_err(&format!("{cc} types={types} {func}: popped an sret return"))
                .to_string();
            assert!(
                err.starts_with("unsafe_pop: ") && err.contains("sret"),
                "{cc} types={types} {func}: {err}"
            );
        }
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(text(&out["stdout"]["text"]), "done\n", "{cc}: {out}");
    }
}

/// A `_Float16` return and float values that underflow (#619).
const FORCE_RETURN_HALF_FIXTURE: &str = r#"#include <stdio.h>
volatile long sink;
__attribute__((noinline)) _Float16 h(int n) { sink = n; return (_Float16)(n / 2.0f); }
__attribute__((noinline)) float f(int n) { sink = n; return n / 2.0f; }
int main(void) {
    _Float16 a = h(1);
    float b = f(2);
    float c = f(3);
    printf("a=%.4f b=%g c=%g\n", (double)a, b, c);
    return 0;
}
"#;

/// #619: a float width force_return does not write is refused; a value that underflows a
/// float is inexact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_half_floats_and_flags_float_underflow() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gcc_state("debug-619-half", "hf", FORCE_RETURN_HALF_FIXTURE, &["-O0"]).await;
    tool(&state, "launch", json!({ "binary": "hf" })).await;
    stop_at(&state, json!("h"), false).await;
    let err = call_tool("force_return", json!({ "float": 1.5 }), &state)
        .await
        .map(|v| v.to_string())
        .expect_err("a _Float16 return was popped")
        .to_string();
    assert!(
        err.starts_with("unsafe_pop: ") && err.contains("_Float16 (2 bytes)"),
        "{err}"
    );
    // Underflow to zero, then to a denormal.
    stop_at(&state, json!("f"), false).await;
    let zero = tool(&state, "force_return", json!({ "float": 1e-50 })).await;
    assert_eq!(zero["exact"], false, "{zero}");
    assert!(
        text(&zero["warnings"][0]).contains("below the normal float range"),
        "{zero}"
    );
    stop_at(&state, json!("f"), false).await;
    let denormal = tool(&state, "force_return", json!({ "float": 1e-40 })).await;
    assert_eq!(denormal["exact"], false, "{denormal}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    // The denormal keeps fewer bits: 1e-40 comes back as 9.99995e-41.
    assert_eq!(stdout, "a=0.5000 b=0 c=9.99995e-41\n", "{out}");
}
