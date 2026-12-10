// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `type_layout`, type names and writes to fields by name.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_and_conditional_breakpoints_count_hits_without_stopping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-logbp").await;
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    // Logging breakpoint: both workers' calls are recorded and the program runs to exit.
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "action": "log" }),
    )
    .await;
    assert_eq!(bp["action"], "log");
    // Logging watchpoint on the shared counter.
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "shared", "kind": "watch_write", "len": 4, "action": "log" }),
    )
    .await;
    let exit = cont(&state).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{exit}");
    assert_eq!(reason["logged"]["logged_hits"], 4, "{exit}");
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(summary["total_hits"], 4, "{summary}");
    let sites = summary["sites"].as_array().unwrap();
    let at_bump = sites
        .iter()
        .find(|s| s["breakpoint_id"] == bp["id"])
        .expect("bump site");
    assert_eq!(at_bump["hits"], 2);
    assert_eq!(at_bump["by_tid"].as_array().unwrap().len(), 2, "{summary}");
    // The watch site is the writing line (`shared += id;`), not the line after it.
    let writer = sites
        .iter()
        .find(|s| s["breakpoint_id"] != bp["id"])
        .expect("watch site");
    assert!(text(&writer["at"]).ends_with("threads.c:5)"), "{summary}");
    assert_eq!(
        summary["watch_changes"].as_array().unwrap().len(),
        2,
        "{summary}"
    );

    assert_eq!(summary["run"], "current", "{summary}");
    assert_eq!(summary["started_by"], "launch", "{summary}");
    let first_pid = summary["pid"].clone();
    assert!(first_pid.is_i64(), "{summary}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // #319: a relaunch starts a fresh log; the first run stays readable.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    let fresh = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(fresh["total_hits"], 0, "{fresh}");
    assert_ne!(fresh["pid"], first_pid, "{fresh}");
    assert_eq!(fresh["previous_run"]["total_hits"], 4, "{fresh}");
    assert_eq!(
        fresh["previous_run"]["launch_number"], summary["launch_number"],
        "{fresh}"
    );
    let prev = tool(&state, "hit_summary", json!({ "previous": true })).await;
    assert_eq!(prev["total_hits"], 4, "{prev}");
    assert_eq!(prev["pid"], first_pid, "{prev}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Conditional breakpoint: stops only when bump's argument (rdi) is 2.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "rdi == 2" }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"], 2, "{regs}");
    let bad = call_tool(
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "rdi = 2" }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("condition"));
    // A load from an address that is unmapped right now is still a valid condition:
    // it is only evaluated at hits (planting used to fail with EIO).
    let later = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "*(u16)(0x10+rdi) != 128" }),
    )
    .await;
    assert!(later["id"].is_u64(), "{later}");
    tool(&state, "remove_breakpoint", json!({ "id": later["id"] })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

const TYPE_NAMES_C: &str = r#"struct dims {
    int *const m2[2][3];
    const char *const sarr[2][3];
    int grid[2][3][4];
    const volatile int cvi;
    volatile const unsigned cvu;
} g_dims;
__attribute__((noinline)) int use(void) {
    int *const lm[2][3] = {{0}};
    const volatile int lcv = 3;
    return lcv + (lm[0][0] != 0) + g_dims.grid[1][2][3];
}
int main(void) { return use(); }
"#;

const TYPE_NAMES_CPP: &str = r#"struct Host {
    int x;
    int get() const { return x; }
};
struct Refs {
    int Host::*const pm;
    const int Host::*cpm;
    int (Host::*const pmf)() const;
    const int &cr;
    int *const &pcr;
    int &&rr;
};
int gi = 5;
int *gp = &gi;
Refs g_refs{&Host::x, &Host::x, &Host::get, gi, gp, static_cast<int &&>(gi)};
extern "C" __attribute__((noinline)) int use(const int &r, int &&rv) {
    int Host::*const lpm = &Host::x;
    const volatile int lcv = 1;
    return r + rv + lcv + (lpm != nullptr);
}
int main() { return use(gi, 3) == 0; }
"#;

/// `type`/`size` of each named entry of a `type_layout` (`members`) or `frame_locals`
/// (`vars`) detail result.
fn types_of(out: &Value, list: &str) -> Vec<(String, Value, Value)> {
    out[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list}: {out}"))
        .iter()
        .map(|m| {
            (
                text(&m["name"]).to_string(),
                m["type"].clone(),
                m["size"].clone(),
            )
        })
        .collect()
}

fn assert_types(cc: &str, got: &[(String, Value, Value)], want: &[(&str, &str, u64)]) {
    for (name, ty, size) in want {
        let (_, t, s) = got
            .iter()
            .find(|(n, _, _)| n == name)
            .unwrap_or_else(|| panic!("{cc}: no {name} in {got:?}"));
        assert_eq!(t, ty, "{cc} {name}: {got:?}");
        assert_eq!(s, size, "{cc} {name}: {got:?}");
    }
}

/// #558: every array bound and the full size, canonical qualifier order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_names_show_every_array_bound_and_canonical_qualifier_order() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("gcc", "clang") {
        let state = cc_state(
            cc,
            "c",
            &format!("debug-558-c-{cc}"),
            "tn",
            TYPE_NAMES_C,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tn" })).await;
        let layout = tool(
            &state,
            "type_layout",
            json!({ "type": "dims", "addr": "g_dims", "detail": true }),
        )
        .await;
        assert_types(
            cc,
            &types_of(&layout, "members"),
            &[
                ("m2", "int * const[2][3]", 48),
                ("sarr", "const char * const[2][3]", 48),
                ("grid", "int[2][3][4]", 96),
                ("cvi", "const volatile int", 4),
                ("cvu", "const volatile unsigned int", 4),
            ],
        );
        stop_at(&state, json!("use"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        assert_types(
            cc,
            &types_of(&locals, "vars"),
            &[
                ("lm", "int * const[2][3]", 48),
                ("lcv", "const volatile int", 4),
            ],
        );
    }
}

/// #558: C++ pointers to members and references.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_names_show_cpp_member_pointers_and_references() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("g++", "clang++") {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-558-cpp-{cc}"),
            "tn",
            TYPE_NAMES_CPP,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tn" })).await;
        let layout = tool(
            &state,
            "type_layout",
            json!({ "type": "Refs", "addr": "g_refs", "detail": true }),
        )
        .await;
        assert_types(
            cc,
            &types_of(&layout, "members"),
            &[
                ("pm", "int Host::* const", 8),
                ("cpm", "const int Host::*", 8),
                ("pmf", "function Host::* const", 16),
                ("cr", "const int &", 8),
                ("pcr", "int * const &", 8),
                ("rr", "int &&", 8),
            ],
        );
        stop_at(&state, json!("use"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        assert_types(
            cc,
            &types_of(&locals, "vars"),
            &[
                ("r", "const int &", 8),
                ("rv", "int &&", 8),
                ("lpm", "int Host::* const", 8),
                ("lcv", "const volatile int", 4),
            ],
        );
    }
}

/// Variables whose types live in type units (-fdebug-types-section).
const TYPE_UNIT_LOCALS_CPP: &str = r#"#include <cstdio>
namespace tu {
struct Pt { long x; long y; };
enum class Mode : unsigned char { A = 1, B = 200 };
}
extern "C" __attribute__((noinline)) long use(tu::Pt p, const tu::Pt *pp, tu::Pt &rp, tu::Mode m) {
    tu::Pt local = p;
    local.x += pp->y + rp.x;
    return local.x + (long)m;
}
int main() {
    tu::Pt a{1, 2};
    tu::Pt b{3, 4};
    std::printf("%ld\n", use(a, &a, b, tu::Mode::B));
    return 0;
}
"#;

/// #620: frame_locals names and sizes a type from its type unit (a
/// clang stub has no name, a gcc stub no size; gcc's DWARF 4 refers into .debug_types).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_name_types_from_their_type_units() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let mut runs = vec![("g++", "-gdwarf-4"), ("g++", "-gdwarf-5")];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", "-gdwarf-4"));
        runs.push(("clang++", "-gdwarf-5"));
    }
    for (cc, dwarf) in runs {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-620-tu-{cc}{dwarf}"),
            "tu",
            TYPE_UNIT_LOCALS_CPP,
            &["-O0", "-fdebug-types-section", dwarf],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tu" })).await;
        // The `return` line of `use`, past its prologue.
        stop_at(&state, json!("tu.cpp:9"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        let run = format!("{cc} {dwarf}");
        assert_types(
            &run,
            &types_of(&locals, "vars"),
            &[
                ("p", "struct Pt", 16),
                ("pp", "const struct Pt *", 8),
                ("rp", "struct Pt &", 8),
                ("m", "enum Mode", 1),
                ("local", "struct Pt", 16),
            ],
        );
        let m = locals["vars"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "m")
            .unwrap();
        assert_eq!(m["kind"], "unsigned", "{run}: {m}");
        // By enumerator name (#445); the raw byte stays beside it.
        assert_eq!(m["value"], "B", "{run}: {m}");
        assert_eq!(m["raw_hex"], "0xc8", "{run}: {m}");
        let caller = tool(&state, "frame_locals", json!({ "frame": 1 })).await;
        let caller = caller.to_string();
        assert!(
            caller.contains("local a: struct Pt") && !caller.contains("<anon>"),
            "{run}: {caller}"
        );
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_expands_nested_structs_and_write_memory_sets_fields_by_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-nested");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "cwd": root.display().to_string() }),
    )
    .await;
    // Run to main so ld.so has relocated the PIE's pointer initializers.
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let lines = |v: &Value| -> Vec<String> {
        v["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l.as_str().map(str::to_string))
            .collect()
    };
    let line_of = |lines: &[String], name: &str| -> Option<String> {
        lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .cloned()
    };

    // depth 0: the nested struct is one member; the anonymous union's fields are the
    // holder's own; pointers that land on symbols are labelled.
    let flat = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder" }),
    )
    .await;
    let flat = lines(&flat);
    assert!(line_of(&flat, "hdr").is_some(), "{flat:?}");
    assert!(line_of(&flat, "hdr.b").is_none(), "{flat:?}");
    assert!(
        line_of(&flat, "as_int").unwrap().ends_with(" = 10"),
        "{flat:?}"
    );
    let next = line_of(&flat, "next").unwrap();
    assert!(next.ends_with(" <g_pair>"), "{next}");
    let func = line_of(&flat, "fn").unwrap();
    assert!(func.contains(" <leaf"), "{func}");

    // depth 1: hdr's members, dotted, at offsets from the holder.
    let nested = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder", "depth": 1, "detail": true }),
    )
    .await;
    let field = |name: &str| {
        nested["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {nested}"))
            .clone()
    };
    assert_eq!(field("hdr.a")["value"], 8, "{nested}");
    assert_eq!(field("hdr.b")["value"], 9, "{nested}");
    assert_eq!(
        field("hdr.b")["offset"].as_u64().unwrap(),
        field("hdr")["offset"].as_u64().unwrap() + 8
    );
    assert_eq!(field("next")["points_to"], "g_pair", "{nested}");

    // Field writes go through write_memory with type + field + value.
    let w = tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "hdr.b", "value": -5 }),
    )
    .await;
    assert_eq!(w["field"]["field"], "hdr.b", "{w}");
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": "0x7f" }),
    )
    .await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "ratio", "value": 2.5 }),
    )
    .await;
    let after = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder", "depth": 1 }),
    )
    .await;
    let after = lines(&after);
    assert!(
        line_of(&after, "hdr.b").unwrap().ends_with(" = -5"),
        "{after:?}"
    );
    assert!(
        line_of(&after, "tc").unwrap().ends_with(" = 127"),
        "{after:?}"
    );
    assert!(
        line_of(&after, "ratio").unwrap().ends_with(" = 2.5"),
        "{after:?}"
    );

    // Refusals: out of range, not a scalar, unknown member, data and field together.
    let err = |args: Value| {
        let state = state.clone();
        async move {
            call_tool("write_memory", args, &state)
                .await
                .unwrap_err()
                .to_string()
        }
    };
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": 128 })).await;
    assert!(e.contains("does not fit"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "hdr", "value": 1 })).await;
    assert!(e.contains("not a scalar"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "nope", "value": 1 })).await;
    assert!(e.contains("no member `nope`"), "{e}");
    let e = err(
        json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": 1, "data": "00" }),
    )
    .await;
    assert!(e.contains("not both"), "{e}");
    let e =
        err(json!({ "addr": "g_holder", "type": "holder", "field": "as_float", "value": 1e40 }))
            .await;
    assert!(e.contains("does not fit a 4-byte float"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "value": 1, "data": "00" })).await;
    assert!(e.contains("pass field too"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_logs_stay_with_their_target_across_select_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-logbp-multi").await;
    let a = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let a_pid = a["pid"].as_i64().expect("pid");
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "action": "log" }),
    )
    .await;
    // B launches while A is still stopped at its entry.
    let b = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let b_pid = b["pid"].as_i64().expect("pid");
    assert_ne!(a_pid, b_pid);
    tool(&state, "select_target", json!({ "pid": a_pid })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let a_log = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(a_log["pid"], a_pid, "{a_log}");
    assert_eq!(a_log["total_hits"], 2, "A's hits are A's: {a_log}");
    tool(&state, "select_target", json!({ "pid": b_pid })).await;
    let b_log = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(b_log["pid"], b_pid, "{b_log}");
    assert_eq!(b_log["total_hits"], 0, "{b_log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disassemble_masks_breakpoints_and_annotates_symbols_and_lines() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-disassemble");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "cwd": root.display().to_string() }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "middle" })).await;
    let bp_id = bp["id"].as_u64().expect("breakpoint id");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "middle", "count": 12 }),
    )
    .await;
    let insns = dis["instructions"].as_array().unwrap();
    assert_eq!(insns.len(), 12, "{dis}");
    // The int3 at `middle` reads back as the real first instruction, flagged.
    let first = &insns[0];
    assert_eq!(first["at"], "middle", "{dis}");
    assert_eq!(first["text"], "push rbp", "{dis}");
    assert_eq!(first["breakpoint"].as_u64(), Some(bp_id), "{dis}");
    assert_eq!(first["pc"], true, "stopped on it: {dis}");
    assert_eq!(text(&first["source"]), "projects/p1/fixture.c:6", "{dis}");
    // `middle` calls `leaf`: the call's target is symbolized.
    let call = insns
        .iter()
        .find(|i| i["flow"] == "call")
        .unwrap_or_else(|| panic!("a call in middle: {dis}"));
    assert!(text(&call["target"]).ends_with("<leaf>"), "{call}");
    assert!(text(&insns[1]["at"]).starts_with("middle+0x"), "{dis}");
    // #475: a call through the PLT names the import's stub, and pcs inside it label it.
    let in_main = tool(
        &state,
        "disassemble",
        json!({ "addr": "main", "count": 40 }),
    )
    .await;
    let printf_call = in_main["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["flow"] == "call" && text(&i["target"]).ends_with("<printf@plt>"));
    assert!(printf_call.is_some(), "{in_main}");
    let stub = tool(&state, "lookup_symbol", json!({ "query": "printf@plt" })).await;
    assert_eq!(text(&stub["location"]["symbol"]), "printf@plt", "{stub}");
    let inside = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "printf@plt+0x4" }),
    )
    .await;
    assert_eq!(
        text(&inside["location"]["label"]),
        "printf@plt+0x4",
        "{inside}"
    );

    // #476: register expressions are addresses; no addr defaults to the pc.
    let at_rip = tool(&state, "disassemble", json!({ "addr": "$rip", "count": 1 })).await;
    assert_eq!(at_rip["addr_hex"], dis["addr_hex"], "{at_rip}");
    assert_eq!(at_rip["instructions"][0]["pc"], true, "{at_rip}");
    let default = tool(&state, "disassemble", json!({})).await;
    assert_eq!(
        default["addr_hex"], dis["addr_hex"],
        "pc at symbol start: {default}"
    );
    assert_eq!(default["instructions"][0]["pc"], true, "{default}");
    let stack = tool(&state, "read_memory", json!({ "addr": "$rsp+8", "len": 8 })).await;
    let slot = tool(&state, "evaluate", json!({ "expr": "*(u64)($rsp+8)" })).await;
    let slot_le = slot["value"].as_u64().unwrap().to_le_bytes();
    let slot_hex: String = slot_le.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(text(&stack["data_hex"]), slot_hex, "{stack}");
    let ret_bp = tool(&state, "set_breakpoint", json!({ "addr": "*(u64)$rsp" })).await;
    let ret = tool(&state, "evaluate", json!({ "expr": "*(u64)$rsp" })).await;
    assert_eq!(ret_bp["addr_hex"], ret["value_hex"], "{ret_bp}");
    let caller = tool(
        &state,
        "lookup_symbol",
        json!({ "query": ret["value_hex"] }),
    )
    .await;
    assert_eq!(caller["location"]["symbol"], "main", "{caller}");
    tool(&state, "remove_breakpoint", json!({ "id": ret_bp["id"] })).await;
    let unknown = call_tool("disassemble", json!({ "addr": "no_such_sym" }), &state).await;
    let unknown = unknown.unwrap_err().to_string();
    assert!(
        unknown.contains("unknown symbol `no_such_sym`"),
        "{unknown}"
    );
    let bad_reg = call_tool("disassemble", json!({ "addr": "$nope+1" }), &state).await;
    let bad_reg = bad_reg.unwrap_err().to_string();
    assert!(
        bad_reg.contains("unknown symbol or expression"),
        "{bad_reg}"
    );

    // A breakpoint not yet hit still holds its int3 in memory; it reads back masked.
    let leaf_bp = tool(&state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let at_leaf = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 2 })).await;
    assert_eq!(at_leaf["masked_breakpoints"], 1, "{at_leaf}");
    assert_eq!(at_leaf["instructions"][0]["text"], "push rbp", "{at_leaf}");
    assert_eq!(
        at_leaf["instructions"][0]["breakpoint"], leaf_bp["id"],
        "{at_leaf}"
    );
    assert!(at_leaf["instructions"][0].get("pc").is_none(), "{at_leaf}");

    // A byte range decodes every instruction inside it.
    let ranged = tool(
        &state,
        "disassemble",
        json!({ "addr": "middle", "bytes": 4 }),
    )
    .await;
    let ranged = ranged["instructions"].as_array().unwrap();
    assert!(!ranged.is_empty() && ranged.len() <= 4, "{ranged:?}");
    let unmapped = call_tool("disassemble", json!({ "addr": 16 }), &state).await;
    assert!(unmapped.unwrap_err().to_string().contains("not readable"));
    // The top of the address space errors instead of overflowing.
    let top = call_tool("disassemble", json!({ "addr": u64::MAX - 2 }), &state).await;
    assert!(top.is_err());

    // Patching over an armed breakpoint keeps it armed; removing it keeps the patch.
    let leaf_addr = text(&at_leaf["addr_hex"]).to_string();
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": leaf_addr, "data": "90" }),
    )
    .await;
    assert_eq!(wrote["breakpoints_kept"], json!([leaf_bp["id"]]), "{wrote}");
    let patched = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 1 })).await;
    assert_eq!(patched["masked_breakpoints"], 1, "still armed: {patched}");
    assert_eq!(patched["instructions"][0]["text"], "nop", "{patched}");
    // An int3 written over a breakpoint is not adopted as its original byte.
    tool(
        &state,
        "write_memory",
        json!({ "addr": leaf_addr, "data": "cc" }),
    )
    .await;
    tool(&state, "remove_breakpoint", json!({ "id": leaf_bp["id"] })).await;
    let after = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 1 })).await;
    assert_eq!(after["masked_breakpoints"], 0, "{after}");
    assert_eq!(
        after["instructions"][0]["text"], "nop",
        "patch survives removal: {after}"
    );

    // #476: off the symbol start, the default window leads in from earlier instructions.
    tool(&state, "step", json!({})).await;
    tool(&state, "step", json!({})).await;
    let lead_in = tool(&state, "disassemble", json!({ "count": 4 })).await;
    let rows = lead_in["instructions"].as_array().unwrap();
    assert_eq!(lead_in["addr_hex"], dis["addr_hex"], "{lead_in}");
    assert_eq!(rows[2]["pc"], true, "two instructions in: {lead_in}");
    assert!(crate::mcp::is_debugger_tool("disassemble"), "lease-gated");
}

/// `(name, detail object)` of each `type_layout` member of the `ty` instance at `addr`,
/// expanded one level.
async fn detailed_members(
    state: &Arc<Mutex<AppState>>,
    ty: &str,
    addr: &str,
) -> Vec<(String, Value)> {
    let v = tool(
        state,
        "type_layout",
        json!({ "type": ty, "addr": addr, "depth": 1, "detail": true }),
    )
    .await;
    v["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap().to_string(), m.clone()))
        .collect()
}

/// The test program of [`type_layout_places_virtual_bases_from_the_vtable`]: each virtual
/// base's offset as the program computes it with `static_cast`, a fake `L` holding a
/// `Big`'s vptr (`g_arena`) and one whose vptr points into `Many`'s function slots
/// (`g_fake_fn`), an `LC` under construction inside a `DC`, an `X` whose `L` is not
/// at its start (`g_x`, #718), and a `Z` whose `B` vptr is moved so that its virtual `L`
/// offset slot reads B's own offset-to-top (`g_z2`, and a byte copy of it, #718), and
/// `Y`s in `YBox`es whose `L2` vptr is Y's primary one (`g_yb`) or whose primary vptr is
/// L2's (`g_ya`), each agreeing with itself but not with Y's layout, and `Y` members
/// holding the vptrs of classes derived from `Y` (`g_yw`, `g_yeb`, #718).
const VIRTUAL_BASES_CPP: &str = r#"#include <cstring>
#include <cxxabi.h>
#include <typeinfo>
namespace n1 { typedef struct { int q; } T; }
namespace n2 { typedef struct { int q; } T; }
struct AnonTd : n1::T, n2::T { int at; };
struct V { int v; };
struct L : virtual V { int l; };
struct R : virtual V { int r; };
struct Diamond : L, R { int z; };
struct W { long w; virtual ~W() {} };
struct M1 : virtual W { int m1; };
struct M2 : virtual M1 { int m2; };
struct M3 : M2, virtual V { int m3; };
struct Big : virtual V { char pad[4096]; };
struct Many { virtual void a() {} virtual void b() {} virtual void c() {} virtual void d() {} long m; };
struct NE { virtual void f() {} };
struct P : virtual NE { int p; };
struct MV : virtual V, virtual W { int mv; };
struct Q { long q; virtual ~Q() {} };
struct LC : virtual V { int l; LC(); };
struct DC : Q, LC { int d; };
struct V2 { long big[2]; };
struct A : virtual V2 { int a; };
struct X : A, L { int x; };
struct B : virtual L { long b; };
struct Z : A, B { int z; };
struct L1 : L { int a1; };
struct L2 : L { int a2; };
struct Y : L1, L2 { int y; };
struct YBox { Y y; long after[8]; } g_ya, g_yb, g_yc, g_yw;
struct YW : Y { int w; } g_w;
struct BigY : Y { long pad[4]; } g_bigy;
struct YEnd { long pre; Y y; } g_yeb, g_yend;
struct Outer { int o; YBox inner; } g_outer;
struct Offs { long l_v, di_lv, di_rv, m2_m1, m2_w, m3_m1, m3_w, m3_v, big_v, p_ne, mv_v, mv_w, lc_v, x_lv, z_lv, yc_v, outer_v, yend_v; void *lc_this, *x_l, *yb_l2; };
AnonTd g_anon_td; L g_l; Diamond g_di; M2 g_m2; M3 g_m3; Offs g_offs; X g_x; Z g_z, g_z2;
alignas(16) unsigned char g_zcopy[128];
Big g_big; Many g_many; P g_p; MV g_mv;
n1::T g_t1; n2::T g_t2;
char g_raw[64];
alignas(16) unsigned char g_arena[8192], g_fake_fn[32];
int g_marked;
#define OFF(o, p) ((char *)(p) - (char *)&(o))
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory"); // -O2: the vptrs and offsets are stored before the call
  g_marked++;
}
LC::LC() {
  g_offs.lc_this = this;
  g_offs.lc_v = OFF(*this, static_cast<V *>(this));
  mark();
}
int main() {
  g_offs.l_v = OFF(g_l, static_cast<V *>(&g_l));
  g_offs.di_lv = OFF(g_di, static_cast<V *>(static_cast<L *>(&g_di)));
  g_offs.di_rv = OFF(g_di, static_cast<V *>(static_cast<R *>(&g_di)));
  g_offs.m2_m1 = OFF(g_m2, static_cast<M1 *>(&g_m2));
  g_offs.m2_w = OFF(g_m2, static_cast<W *>(&g_m2));
  g_offs.m3_m1 = OFF(g_m3, static_cast<M1 *>(&g_m3));
  g_offs.m3_w = OFF(g_m3, static_cast<W *>(&g_m3));
  g_offs.m3_v = OFF(g_m3, static_cast<V *>(&g_m3));
  g_offs.big_v = OFF(g_big, static_cast<V *>(&g_big));
  g_offs.p_ne = OFF(g_p, static_cast<NE *>(&g_p));
  g_offs.mv_v = OFF(g_mv, static_cast<V *>(&g_mv));
  g_offs.mv_w = OFF(g_mv, static_cast<W *>(&g_mv));
  g_offs.x_l = static_cast<L *>(&g_x);
  g_offs.x_lv = OFF(*static_cast<L *>(&g_x), static_cast<V *>(&g_x));
  g_offs.z_lv = OFF(g_z, static_cast<V *>(static_cast<L *>(&g_z)));
  // B's vptr moved so that the slot its typeinfo gives for `L` is B's offset-to-top.
  const abi::__vmi_class_type_info *bt = (const abi::__vmi_class_type_info *)&typeid(B);
  long k = 0;
  for (unsigned i = 0; i < bt->__base_count; i++)
    if ((const void *)bt->__base_info[i].__base_type == (const void *)&typeid(L))
      k = bt->__base_info[i].__offset();
  void **bv = (void **)static_cast<B *>(&g_z2);
  *bv = (char *)*bv - 2 * sizeof(void *) - k;
  memcpy(g_zcopy, &g_z2, sizeof(Z));
  g_offs.yc_v = OFF(g_yc, static_cast<V *>(static_cast<L2 *>(&g_yc.y)));
  g_offs.yb_l2 = static_cast<L2 *>(&g_yb.y);
  *(void **)static_cast<L2 *>(&g_yb.y) = *(void **)&g_yb.y;
  *(void **)&g_ya.y = *(void **)static_cast<L2 *>(&g_ya.y);
  g_offs.outer_v = OFF(g_outer, static_cast<V *>(static_cast<L2 *>(&g_outer.inner.y)));
  g_offs.yend_v = OFF(g_yend, static_cast<V *>(static_cast<L2 *>(&g_yend.y)));
  // Genuine vptrs of classes derived from Y, in Y members.
  *(void **)&g_yw.y = *(void **)&g_w;
  *(void **)static_cast<L2 *>(&g_yw.y) = *(void **)static_cast<L2 *>(&g_w);
  *(void **)&g_yeb.y = *(void **)&g_bigy;
  *(void **)static_cast<L2 *>(&g_yeb.y) = *(void **)static_cast<L2 *>(&g_bigy);
  memcpy(g_arena, &g_big, 8);
  char *f = (char *)*(void ***)&g_many + 24;
  memcpy(g_fake_fn, &f, 8);
  DC dc;
  return g_anon_td.at + g_l.v + g_di.v + (int)g_m2.w + (int)g_m3.w + g_raw[0] + dc.d + g_x.x + g_z.z + g_z2.z + g_ya.y.y + g_yb.y.y + g_yc.y.y + g_w.w + g_yw.y.y + g_yeb.y.y + g_outer.o;
}
"#;

/// Needs g++ (clang++ too when installed). Virtual bases of live objects are placed from
/// their vtables (#709): single, diamond, multi-level and multiple virtual inheritance, a
/// base 4 KB in, a nearly empty primary virtual base at 0, and a base under construction
/// (a construction vtable), and an `L` at a secondary address point (inside an `X`), at
/// the offsets the program computes with `static_cast`; their fields are writable by name.
/// Without an instance, on memory that holds no vptr, with a vptr of an unrelated class,
/// one into a vtable's function slots, or one that is the address point of another
/// subobject (an `L` asked for at the `A` starting an `X`, #718), they stay unknown and
/// writes are refused with nothing written. Bases named only by a typedef take its scoped
/// name (`n1::T`) and are writable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_places_virtual_bases_from_the_vtable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = VIRTUAL_BASES_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-4"][..],
            &["-O0", "-gdwarf-5"],
            &["-O0", "-gdwarf-4", "-fdebug-types-section"],
            &["-O2", "-gdwarf-4"],
            &["-O2", "-gdwarf-5"],
            &["-O2", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-709-{cc}-{}", flags.join(""));
            let state = cc_state(cc, "cpp", &name, "vb", src, flags).await;
            tool(&state, "launch", json!({ "binary": "vb" })).await;
            let write = |ty: &str, addr: &str, field: &str, value: i64| {
                let state = state.clone();
                let args = json!({ "addr": addr, "type": ty, "field": field, "value": value });
                async move { call_tool("write_memory", args, &state).await }
            };
            let layout = |ty: &str, addr: &str, member: &str| {
                let state = state.clone();
                let args = json!({ "type": ty, "addr": addr, "depth": 4, "detail": true });
                let member = member.to_string();
                async move {
                    let v = tool(&state, "type_layout", args).await;
                    let m = v["members"].as_array().unwrap().iter();
                    let m = m.clone().find(|m| m["name"] == member.as_str()).cloned();
                    m.unwrap_or_else(|| panic!("no {member} in {v}"))
                }
            };

            // Mid-construction: `LC`'s constructor runs inside a `DC`, its vptr in the
            // construction vtable for LC-in-DC.
            stop_at(
                &state,
                json!(format!("vb.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let offs = detailed_members(&state, "Offs", "g_offs").await;
            let off = |name: &str| -> Value {
                let m = offs.iter().find(|(n, _)| n == name).unwrap();
                m.1["value"].clone()
            };
            let lc = match off("lc_this") {
                Value::String(at) => at,
                at => format!("0x{:x}", at.as_u64().unwrap()),
            };
            let v = layout("LC", &lc, "V").await;
            assert_eq!(v["offset"], off("lc_v"), "{run}: {v}");
            write("LC", &lc, "V.v", 44).await.expect("LC V.v");
            assert_eq!(layout("LC", &lc, "V.v").await["value"], 44, "{run}");

            stop_at(
                &state,
                json!(format!("vb.cpp:{}", line_of("return g_anon_td"))),
                false,
            )
            .await;
            let offs = detailed_members(&state, "Offs", "g_offs").await;
            let off = |name: &str| -> Value {
                let m = offs.iter().find(|(n, _)| n == name).unwrap();
                m.1["value"].clone()
            };
            // `(type, instance, member, the program's offset)`, the members at any depth.
            let want = [
                ("L", "g_l", "V", off("l_v")),
                ("Diamond", "g_di", "L.V", off("di_lv")),
                ("Diamond", "g_di", "R.V", off("di_rv")),
                ("M2", "g_m2", "M1", off("m2_m1")),
                ("M2", "g_m2", "M1.W", off("m2_w")),
                ("M3", "g_m3", "M2.M1", off("m3_m1")),
                ("M3", "g_m3", "M2.M1.W", off("m3_w")),
                ("M3", "g_m3", "V", off("m3_v")),
                ("Big", "g_big", "V", off("big_v")),
                ("P", "g_p", "NE", off("p_ne")),
                ("MV", "g_mv", "V", off("mv_v")),
                ("MV", "g_mv", "W", off("mv_w")),
                ("Z", "g_z", "B.L.V", off("z_lv")),
                ("YBox", "g_yc", "y.L1.L.V", off("yc_v")),
                ("YBox", "g_yc", "y.L2.L.V", off("yc_v")),
                ("Outer", "g_outer", "inner.y.L1.L.V", off("outer_v")),
                ("Outer", "g_outer", "inner.y.L2.L.V", off("outer_v")),
                ("YEnd", "g_yend", "y.L1.L.V", off("yend_v")),
                ("YEnd", "g_yend", "y.L2.L.V", off("yend_v")),
            ];
            for (ty, at, member, offset) in &want {
                let m = layout(ty, at, member).await;
                assert!(offset.as_u64().is_some(), "{run}: {offset}");
                assert_eq!(&m["offset"], offset, "{run}: {ty} {member}: {m}");
                assert_eq!(
                    (&m["virtual"], &m["offset_from_vtable"]),
                    (&json!(true), &json!(true)),
                    "{run}: {m}"
                );
            }
            assert_eq!(off("big_v"), 4104, "{run}");
            // The `L` inside an `X : A, L`, at X's secondary vtable for it (#718).
            let x_l = match off("x_l") {
                Value::String(at) => at,
                at => format!("0x{:x}", at.as_u64().unwrap()),
            };
            let v = layout("L", &x_l, "V").await;
            assert_eq!(v["offset"], off("x_lv"), "{run}: {v}");
            assert_eq!(v["offset_from_vtable"], true, "{run}: {v}");
            // Fields of virtual bases are written by name and read back, the diamond's
            // shared V through either path.
            write("L", "g_l", "V.v", 41).await.expect("L V.v");
            write("Diamond", "g_di", "L.V.v", 42)
                .await
                .expect("Diamond L.V.v");
            write("M3", "g_m3", "M2.M1.W.w", 43)
                .await
                .expect("M3 M2.M1.W.w");
            write("Big", "g_big", "V.v", 45).await.expect("Big V.v");
            assert_eq!(layout("L", "g_l", "V.v").await["value"], 41, "{run}");
            assert_eq!(
                layout("Diamond", "g_di", "R.V.v").await["value"],
                42,
                "{run}"
            );
            assert_eq!(
                layout("M3", "g_m3", "M2.M1.W.w").await["value"],
                43,
                "{run}"
            );
            assert_eq!(layout("Big", "g_big", "V.v").await["value"], 45, "{run}");
            write("L", &x_l, "V.v", 46).await.expect("X's L V.v");
            assert_eq!(layout("L", &x_l, "V.v").await["value"], 46, "{run}");

            // Without an instance: unknown.
            let v = tool(
                &state,
                "type_layout",
                json!({ "type": "Diamond", "depth": 1 }),
            )
            .await;
            assert!(v.to_string().contains("+? L.V: virtual base"), "{run}: {v}");
            // No vptr, a `Big`'s vptr in a fake `L`, a vptr into `Many`'s function slots,
            // an `L` asked for at the start of an `X`, where the vptr is the address point
            // of X's `A` (whose slot holds V2's offset, #718), at the start of a `Z` (or a
            // byte copy) whose `B` vptr is moved to list an `L` at 0, or a `Y` (or its
            // `L1`/`L2`/`L`) whose vptrs were swapped between subobjects, or a `Y` member
            // holding a derived class's vptrs (#718): unknown, and writes refused with
            // nothing written.
            let read = |at: &str, len: u64| {
                let state = state.clone();
                let args = json!({ "addr": at, "len": len });
                async move { tool(&state, "read_memory", args).await["data_hex"].clone() }
            };
            let yb_l2 = match off("yb_l2") {
                Value::String(at) => at,
                at => format!("0x{:x}", at.as_u64().unwrap()),
            };
            for (ty, at, member) in [
                ("Diamond", "g_raw", "L.V"),
                ("L", "g_arena", "V"),
                ("L", "g_fake_fn", "V"),
                ("L", "g_x", "V"),
                ("L", "g_z2", "V"),
                ("L", "g_zcopy", "V"),
                ("Y", "g_yb", "L2.L.V"),
                ("Y", "g_yb", "L1.L.V"),
                ("YBox", "g_yb", "y.L2.L.V"),
                ("L", yb_l2.as_str(), "V"),
                ("L2", yb_l2.as_str(), "L.V"),
                ("Y", "g_ya", "L1.L.V"),
                ("Y", "g_ya", "L2.L.V"),
                ("L", "g_ya", "V"),
                ("L1", "g_ya", "L.V"),
                ("YBox", "g_yw", "y.L1.L.V"),
                ("YBox", "g_yw", "y.L2.L.V"),
                ("YEnd", "g_yeb", "y.L1.L.V"),
                ("YEnd", "g_yeb", "y.L2.L.V"),
            ] {
                let v = layout(ty, at, member).await;
                assert_eq!(v["offset"], Value::Null, "{run}: {ty} at {at}: {v}");
                let before = (read("g_arena", 8192).await, read(at, 128).await);
                let e = write(ty, at, &format!("{member}.v"), 0x41414141)
                    .await
                    .unwrap_err();
                assert!(
                    e.to_string().contains("inside a virtual base"),
                    "{run}: {ty} at {at}: {e}"
                );
                let after = (read("g_arena", 8192).await, read(at, 128).await);
                assert_eq!(before, after, "{run}: {ty} at {at}");
            }

            // Two bases named only by typedefs: each by its namespace, writable by name.
            let two = detailed_members(&state, "AnonTd", "g_anon_td").await;
            let names: Vec<&str> = two.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                names,
                ["n1::T", "n1::T.q", "n2::T", "n2::T.q", "at"],
                "{run}"
            );
            write("AnonTd", "g_anon_td", "n1::T.q", 5)
                .await
                .expect("n1::T.q");
            write("AnonTd", "g_anon_td", "n2::T.q", 6)
                .await
                .expect("n2::T.q");
            let two = detailed_members(&state, "AnonTd", "g_anon_td").await;
            let got = (&two[1].1["value"], &two[3].1["value"]);
            assert_eq!(got, (&json!(5), &json!(6)), "{run}");
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The two translation units of [`type_layout_refuses_same_named_anonymous_namespace_classes`]:
/// each defines its own `(anonymous namespace)::AY : virtual AV`, of one size but with `AV`
/// at different offsets, and the first copies the second's vptr into its `g_aboxf.y`.
const ANON_TU1_CPP: &str = r#"namespace { struct AV { int v; }; struct AY : virtual AV { char c[20]; }; }
struct ABox { AY y; long after[4]; } g_abox, g_aboxf;
struct V { int v; };
struct L : virtual V { int l; };
struct LBox { L l; long after[4]; } g_lbox;
void *tu2_vptr();
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  *(void **)&g_aboxf.y = tu2_vptr();
  mark();
  return g_abox.y.c[0] + g_aboxf.y.c[0] + g_lbox.l.l;
}
"#;
const ANON_TU2_CPP: &str = r#"namespace { struct AV { int v; }; struct AY : virtual AV { char c[4]; int d; long e; }; }
AY g_tu2_ay;
void *tu2_vptr() { return *(void **)&g_tu2_ay; }
"#;

/// Needs g++ (clang++ too when installed). Classes are matched by name, and a class in an
/// anonymous namespace has that name in every translation unit that defines one (#718):
/// another unit's genuine vptr in an `AY` member would place its virtual `AV` at the other
/// class's offset (24, not 28). Virtual bases of anonymous-namespace classes stay unknown
/// and writes are refused with nothing written, even for a genuine object; a named class
/// in the same program is still placed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_refuses_same_named_anonymous_namespace_classes() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = ANON_TU1_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-5"][..],
            &["-O2", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-718-anon-{cc}-{}", flags.join(""));
            let tu2 = scratch(&format!("{name}-tu2")).join("tu2.cpp");
            std::fs::write(&tu2, ANON_TU2_CPP).unwrap();
            let mut all = flags.to_vec();
            all.push(tu2.to_str().unwrap());
            // clang writes a dynamic class's definition only where its vtable is homed
            // (here the other unit), leaving `ABox.y` a declaration without its bases.
            if cc.contains("clang") {
                all.push("-fstandalone-debug");
            }
            let state = cc_state(cc, "cpp", &name, "anon", src, &all).await;
            tool(&state, "launch", json!({ "binary": "anon" })).await;
            stop_at(
                &state,
                json!(format!("anon.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let member = |ty: &str, at: &str, member: &str| {
                let state = state.clone();
                let args = json!({ "type": ty, "addr": at, "depth": 2, "detail": true });
                let member = member.to_string();
                async move {
                    let v = tool(&state, "type_layout", args).await;
                    let m = v["members"].as_array().unwrap().iter();
                    m.clone().find(|m| m["name"] == member.as_str()).cloned()
                }
            };
            // A named class beside them is placed.
            let v = member("LBox", "g_lbox", "l.V").await.expect("l.V");
            assert_eq!(v["offset_from_vtable"], true, "{run}: {v}");
            // clang with type units can leave `ABox.y` a declaration in this unit (no `AY`
            // definition to expand); the write is refused all the same.
            let undescribed = cc.contains("clang") && flags.contains(&"-fdebug-types-section");
            for at in ["g_aboxf", "g_abox"] {
                let v = member("ABox", at, "y.AV").await;
                match &v {
                    Some(v) => assert_eq!(v["offset"], Value::Null, "{run}: {at}: {v}"),
                    None => assert!(undescribed, "{run}: {at}: no y.AV"),
                }
                let read = json!({ "addr": at, "len": 128 });
                let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
                let args =
                    json!({ "addr": at, "type": "ABox", "field": "y.AV.v", "value": 0x41414141 });
                let e = call_tool("write_memory", args, &state).await.unwrap_err();
                assert!(
                    v.is_none() || e.to_string().contains("inside a virtual base"),
                    "{run}: {at}: {e}"
                );
                let after = tool(&state, "read_memory", read).await["data_hex"].clone();
                assert_eq!(before, after, "{run}: {at}");
            }
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program and shared library of [`type_layout_refuses_vtables_of_another_module`]:
/// each defines `SY : virtual SV`, of one size but with `SV` at 28 in the program and 24 in
/// the library (built with hidden visibility, so with its own vtable and typeinfo), and
/// the program copies the library's vptr into its `g_sbf.y`.
const MODULE_MAIN_CPP: &str = r#"struct SV { int v; };
struct SY : virtual SV { char c[20]; };
struct SBox { SY y; long after[4]; } g_sb, g_sbf;
extern "C" void *plug_vptr();
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  *(void **)&g_sbf.y = plug_vptr();
  mark();
  return g_sb.y.c[0] + g_sbf.y.c[0];
}
"#;
const MODULE_PLUG_CPP: &str = r#"struct SV { int v; };
struct SY : virtual SV { char c[4]; int d; long e; };
static SY g_plug_sy;
extern "C" __attribute__((visibility("default"))) void *plug_vptr() { return *(void **)&g_plug_sy; }
"#;

/// Needs g++ (clang++ too when installed). The vtable and typeinfo that place a virtual
/// base must be in the module whose DWARF gives the layout (#718): a shared library's own
/// `SY` (hidden visibility, another layout) copied into the program's `SBox.y` leaves its
/// `SV` unknown and the write refused with nothing written, while the program's genuine
/// `g_sb` is placed at 28.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_refuses_vtables_of_another_module() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = MODULE_MAIN_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-5"][..],
            &["-O2", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-718-module-{cc}-{}", flags.join(""));
            let lib_dir = scratch(&format!("{name}-lib"));
            std::fs::write(lib_dir.join("plug.cpp"), MODULE_PLUG_CPP).unwrap();
            let status = std::process::Command::new(cc)
                .args(flags)
                .args(["-g", "-shared", "-fPIC", "-fvisibility=hidden"])
                .args(["-o", "libplug.so", "plug.cpp"])
                .current_dir(&lib_dir)
                .status()
                .unwrap();
            assert!(status.success(), "{run}: libplug.so build failed");
            let lib = lib_dir.join("libplug.so");
            let rpath = format!("-Wl,-rpath,{}", lib_dir.display());
            let mut all = flags.to_vec();
            all.extend(["-Wl,--no-as-needed", lib.to_str().unwrap(), rpath.as_str()]);
            if cc.contains("clang") {
                all.push("-fstandalone-debug");
            }
            let state = cc_state(cc, "cpp", &name, "mods", src, &all).await;
            tool(&state, "launch", json!({ "binary": "mods" })).await;
            stop_at(
                &state,
                json!(format!("mods.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let member = |at: &str| {
                let state = state.clone();
                let args = json!({ "type": "SBox", "addr": at, "depth": 2, "detail": true });
                async move {
                    let v = tool(&state, "type_layout", args).await;
                    let m = v["members"].as_array().unwrap().iter();
                    let m = m.clone().find(|m| m["name"] == "y.SV").cloned();
                    m.unwrap_or_else(|| panic!("no y.SV in {v}"))
                }
            };
            let v = member("g_sb").await;
            assert_eq!(v["offset"], 28, "{run}: {v}");
            assert_eq!(v["offset_from_vtable"], true, "{run}: {v}");
            let v = member("g_sbf").await;
            assert_eq!(v["offset"], Value::Null, "{run}: {v}");
            let read = json!({ "addr": "g_sbf", "len": 128 });
            let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
            let args =
                json!({ "addr": "g_sbf", "type": "SBox", "field": "y.SV.v", "value": 0x41414141 });
            let e = call_tool("write_memory", args, &state).await.unwrap_err();
            assert!(
                e.to_string().contains("inside a virtual base"),
                "{run}: {e}"
            );
            let after = tool(&state, "read_memory", read).await["data_hex"].clone();
            assert_eq!(before, after, "{run}");
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program of [`type_layout_refuses_writable_vtables`], linked with `-z norelro` so
/// that its vtables stay writable: it rewrites `SY`'s vbase offset for `SV` from 28 to 24,
/// onto `SY::c`.
const WRITABLE_VTABLE_CPP: &str = r#"struct SV { int v; };
struct SY : virtual SV { char c[20]; };
struct SBox { SY y; long after[4]; } g_sb;
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  long *vt = *(long **)&g_sb.y;
  vt[-3] = 24;
  mark();
  return g_sb.y.c[0];
}
"#;

/// Needs g++ (clang++ too when installed). A vtable in a writable mapping is not trusted
/// (#718): with `-z norelro` the program rewrites a vbase offset so that `SV` would land
/// on `SY::c`; `SV` stays unknown and the write is refused with nothing written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_refuses_writable_vtables() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = WRITABLE_VTABLE_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-5"][..],
            &["-O2", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-718-norelro-{cc}-{}", flags.join(""));
            let mut all = flags.to_vec();
            all.push("-Wl,-z,norelro");
            if cc.contains("clang") {
                all.push("-fstandalone-debug");
            }
            let state = cc_state(cc, "cpp", &name, "rw", src, &all).await;
            tool(&state, "launch", json!({ "binary": "rw" })).await;
            stop_at(
                &state,
                json!(format!("rw.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let v = tool(
                &state,
                "type_layout",
                json!({ "type": "SBox", "addr": "g_sb", "depth": 2, "detail": true }),
            )
            .await;
            let m = v["members"].as_array().unwrap().iter();
            let m = m.clone().find(|m| m["name"] == "y.SV").cloned();
            let m = m.unwrap_or_else(|| panic!("{run}: no y.SV in {v}"));
            assert_eq!(m["offset"], Value::Null, "{run}: {m}");
            let read = json!({ "addr": "g_sb", "len": 128 });
            let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
            let args =
                json!({ "addr": "g_sb", "type": "SBox", "field": "y.SV.v", "value": 0x41414141 });
            let e = call_tool("write_memory", args, &state).await.unwrap_err();
            assert!(
                e.to_string().contains("inside a virtual base"),
                "{run}: {e}"
            );
            let after = tool(&state, "read_memory", read).await["data_hex"].clone();
            assert_eq!(before, after, "{run}");
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program of [`type_layout_takes_virtual_bases_from_the_binary`]: classes with
/// virtual bases, each in a `Box` between padding, whose vtables the program rewrites
/// through `mprotect` and then makes read-only again (RELRO stays on), beside untouched
/// twins. Rewritten: `D`'s `V` slot onto `W`, `P2`'s `NE2` (not nearly empty) onto the
/// vptr, `N`'s `V` (in `M`'s slot and in `N`'s own) onto `W`, `DX`'s `X2` onto `X1::v`;
/// two vbase slots swapped in `S1` (`V`/`W`), `S2` (`VA`/`WB`), `S3` (dynamic `X1`/`Xk`)
/// and `S4` (`X1`/`X3`, of other sizes); `W2` moved onto `L0::a` (`DDa`) or the vptr
/// (`DDb`) under a 21-level non-virtual base chain; and `W3` moved onto the virtual
/// `std::runtime_error` (`DEa`, `DEb`). `g_info` holds each object's address and each
/// base's offset as `static_cast` computes it before any rewrite.
const FILE_VBASES_CPP: &str = r#"#include <sys/mman.h>
#include <unistd.h>
#include <stdint.h>
#include <stdexcept>
struct V { int v; };
struct W { int v; };
struct D : virtual V, virtual W { long d; };
struct Dg : virtual V, virtual W { long d; };
struct NE2 { virtual void f() {} int v; };
struct P2 : virtual NE2 { virtual void g() {} };
struct P2g : virtual NE2 { virtual void g() {} };
struct NE { virtual void f() {} };
struct P : virtual NE { virtual void g() {} };
struct M : virtual V { int m; };
struct N : virtual M, virtual W { int n; };
struct Ng : virtual M, virtual W { int n; };
struct TB { TB() {} long x; char c; };
struct TV { char v; };
struct TD : TB, virtual TV { };
struct X1 { virtual void h() {} int v; };
struct X2 { int v; };
struct DX : virtual X1, virtual X2 { long d; };
struct DXg : virtual X1, virtual X2 { long d; };
struct VA { int a; int b; };
struct WB { long x; };
struct Xk { virtual void k() {} int v; };
struct X3 { virtual void m() {} long q; };
struct S1 : virtual V, virtual W { long d; };
struct S2 : virtual VA, virtual WB { long d; };
struct S3 : virtual X1, virtual Xk { long d; };
struct S4 : virtual X1, virtual X3 { long d; };
struct L0 { virtual void f() {} int a; };
struct L1 : L0 {}; struct L2 : L1 {}; struct L3 : L2 {}; struct L4 : L3 {};
struct L5 : L4 {}; struct L6 : L5 {}; struct L7 : L6 {}; struct L8 : L7 {};
struct L9 : L8 {}; struct L10 : L9 {}; struct L11 : L10 {}; struct L12 : L11 {};
struct L13 : L12 {}; struct L14 : L13 {}; struct L15 : L14 {}; struct L16 : L15 {};
struct L17 : L16 {}; struct L18 : L17 {}; struct L19 : L18 {}; struct L20 : L19 {};
struct W2 { int v; };
struct DDa : L20, virtual W2 { int z; };
struct DDb : L20, virtual W2 { int z; };
struct W3 { int v; };
struct DEa : virtual std::runtime_error, virtual W3 { DEa() : std::runtime_error("x") {} long d; };
struct DEb : virtual std::runtime_error, virtual W3 { DEb() : std::runtime_error("x") {} long d; };
template <class T> struct Box { long pre; T t; long after[4]; };
Box<D> g_d; Box<Dg> g_dg; Box<P2> g_p2; Box<P2g> g_p2g; Box<P> g_p;
Box<N> g_n; Box<Ng> g_ng; Box<TD> g_td; Box<DX> g_dx; Box<DXg> g_dxg;
Box<S1> g_s1; Box<S2> g_s2; Box<S3> g_s3; Box<S4> g_s4;
Box<DDa> g_dda; Box<DDb> g_ddb; Box<DEa> g_dea; Box<DEb> g_deb;
#define OFF(o, p) ((long)((char *)(p) - (char *)&(o)))
struct Info {
  void *d, *dg, *p2, *p2g, *p, *n, *ng, *td, *dx, *dxg;
  void *s1, *s2, *s3, *s4, *dda, *ddb, *dea, *deb;
  long d_v, d_w, dg_v, dg_w, p2_v, p2g_v, p_v, n_mv, n_w, ng_mv, ng_w, td_v;
  long dx_x1, dx_x2, dxg_x1, dxg_x2, s1_v, s1_w, s2_va, s2_wb, s3_x1, s3_xk;
  long s4_x1, s4_x3, dd_a, dda_w2, ddb_w2, dea_w3, deb_w3, de_re;
} g_info;
static void poke(long *p, long val) {
  long pg = sysconf(_SC_PAGESIZE);
  void *base = (void *)((uintptr_t)p & ~(uintptr_t)(pg - 1));
  if (mprotect(base, pg, PROT_READ | PROT_WRITE)) __builtin_trap();
  *p = val;
  if (mprotect(base, pg, PROT_READ)) __builtin_trap();
}
// the vbase slot holding `val` (one of vt[-3..-8])
static long *slot(void *sub, long val) {
  long *vt = *(long **)sub;
  for (int k = -3; k >= -8; k--)
    if (vt[k] == val) return &vt[k];
  __builtin_trap();
}
static void repl(void *sub, long from, long to) { poke(slot(sub, from), to); }
static void swap2(void *sub, long a, long b) {
  long *pa = slot(sub, a), *pb = slot(sub, b);
  poke(pa, b);
  poke(pb, a);
}
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  Info &i = g_info;
  i.d = &g_d.t; i.dg = &g_dg.t; i.p2 = &g_p2.t; i.p2g = &g_p2g.t; i.p = &g_p.t;
  i.n = &g_n.t; i.ng = &g_ng.t; i.td = &g_td.t; i.dx = &g_dx.t; i.dxg = &g_dxg.t;
  i.s1 = &g_s1.t; i.s2 = &g_s2.t; i.s3 = &g_s3.t; i.s4 = &g_s4.t;
  i.dda = &g_dda.t; i.ddb = &g_ddb.t; i.dea = &g_dea.t; i.deb = &g_deb.t;
  i.d_v = OFF(g_d.t, static_cast<V *>(&g_d.t)); i.d_w = OFF(g_d.t, static_cast<W *>(&g_d.t));
  i.dg_v = OFF(g_dg.t, static_cast<V *>(&g_dg.t)); i.dg_w = OFF(g_dg.t, static_cast<W *>(&g_dg.t));
  i.p2_v = OFF(g_p2.t, static_cast<NE2 *>(&g_p2.t)); i.p2g_v = OFF(g_p2g.t, static_cast<NE2 *>(&g_p2g.t));
  i.p_v = OFF(g_p.t, static_cast<NE *>(&g_p.t));
  i.n_mv = OFF(g_n.t, static_cast<V *>(static_cast<M *>(&g_n.t)));
  i.n_w = OFF(g_n.t, static_cast<W *>(&g_n.t));
  i.ng_mv = OFF(g_ng.t, static_cast<V *>(static_cast<M *>(&g_ng.t)));
  i.ng_w = OFF(g_ng.t, static_cast<W *>(&g_ng.t));
  i.td_v = OFF(g_td.t, static_cast<TV *>(&g_td.t));
  i.dx_x1 = OFF(g_dx.t, static_cast<X1 *>(&g_dx.t)); i.dx_x2 = OFF(g_dx.t, static_cast<X2 *>(&g_dx.t));
  i.dxg_x1 = OFF(g_dxg.t, static_cast<X1 *>(&g_dxg.t)); i.dxg_x2 = OFF(g_dxg.t, static_cast<X2 *>(&g_dxg.t));
  i.s1_v = OFF(g_s1.t, static_cast<V *>(&g_s1.t)); i.s1_w = OFF(g_s1.t, static_cast<W *>(&g_s1.t));
  i.s2_va = OFF(g_s2.t, static_cast<VA *>(&g_s2.t)); i.s2_wb = OFF(g_s2.t, static_cast<WB *>(&g_s2.t));
  i.s3_x1 = OFF(g_s3.t, static_cast<X1 *>(&g_s3.t)); i.s3_xk = OFF(g_s3.t, static_cast<Xk *>(&g_s3.t));
  i.s4_x1 = OFF(g_s4.t, static_cast<X1 *>(&g_s4.t)); i.s4_x3 = OFF(g_s4.t, static_cast<X3 *>(&g_s4.t));
  i.dd_a = OFF(g_dda.t, &g_dda.t.a);
  i.dda_w2 = OFF(g_dda.t, static_cast<W2 *>(&g_dda.t)); i.ddb_w2 = OFF(g_ddb.t, static_cast<W2 *>(&g_ddb.t));
  i.dea_w3 = OFF(g_dea.t, static_cast<W3 *>(&g_dea.t)); i.deb_w3 = OFF(g_deb.t, static_cast<W3 *>(&g_deb.t));
  i.de_re = OFF(g_dea.t, static_cast<std::runtime_error *>(&g_dea.t));
  M *nm = static_cast<M *>(&g_n.t);
  long nmo = OFF(g_n.t, nm);
  repl(&g_d.t, i.d_v, i.d_w);
  repl(&g_p2.t, i.p2_v, 0);
  repl(nm, i.n_mv - nmo, i.n_w - nmo);
  repl(&g_n.t, i.n_mv, i.n_w);
  repl(&g_dx.t, i.dx_x2, i.dx_x1 + 8);
  swap2(&g_s1.t, i.s1_v, i.s1_w);
  swap2(&g_s2.t, i.s2_va, i.s2_wb);
  swap2(&g_s3.t, i.s3_x1, i.s3_xk);
  swap2(&g_s4.t, i.s4_x1, i.s4_x3);
  repl(&g_dda.t, i.dda_w2, i.dd_a);
  repl(&g_ddb.t, i.ddb_w2, 0);
  repl(&g_dea.t, i.dea_w3, i.de_re);
  repl(&g_deb.t, i.deb_w3, i.de_re + 8);
  mark();
  return g_marked + (int)g_d.t.d + g_n.t.n + (int)g_td.t.x + (int)g_dx.t.d + (int)g_dxg.t.d
      + (int)g_s1.t.d + g_dda.t.z + (int)g_dea.t.d;
}
"#;

/// Needs g++ (clang++ too when installed). Virtual base offsets, offset-to-top and the
/// typeinfo come from the binary on disk, not from the vtable in memory (#718): a vbase
/// slot the program rewrote at runtime (moved onto another base, a member or a vptr, or
/// swapped with another slot, of the same or another size) is ignored, and every virtual
/// base is placed, and written, where `static_cast` put it before the rewrite, under a
/// 21-level non-virtual base chain too. The untouched twins and the nearly empty `NE`
/// sharing `P`'s vptr at 0 are placed as before. A class with a virtual
/// `std::runtime_error`, whose typeinfo libstdc++ holds, is placed alike when the
/// program's DWARF lays that class out (clang's `-fstandalone-debug`, #741), and refused
/// with nothing written when it only declares it (gcc's default). A PIE linked with
/// `-z pack-relative-relocs` (when the linker can) is placed alike from its `DT_RELR`
/// relocations (#741); the file is parsed once for all the calls of a run, and a file
/// swapped in at the binary's path is refused (see [`file_replaced_under_the_target`]),
/// a FIFO there too, at once (#744, [`fifo_at_the_binary_path`]), and a binary replaced
/// while the target runs is reported as such ([`main_binary_replaced_under_the_target`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_takes_virtual_bases_from_the_binary() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = FILE_VBASES_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        let mut variants = vec![
            &["-O0", "-gdwarf-5"][..],
            &["-O2", "-gdwarf-4", "-fdebug-types-section"],
        ];
        // Packed relative relocations (#741): the RTTI and vtable pointers of a PIE are in
        // `.relr.dyn`, not `.rela.dyn`.
        const RELR: &str = "-Wl,-z,pack-relative-relocs";
        if packs_relative_relocs(cc) {
            variants.push(&["-O0", "-gdwarf-5", RELR]);
        } else {
            eprintln!("skip {cc} {RELR}: the linker does not pack relative relocations");
        }
        for (variant, flags) in variants.into_iter().enumerate() {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-718-file-{cc}-{}", flags.join(""));
            let mut all = flags.to_vec();
            if cc.contains("clang") {
                all.push("-fstandalone-debug");
            }
            let state = cc_state(cc, "cpp", &name, "vfile", src, &all).await;
            tool(&state, "launch", json!({ "binary": "vfile" })).await;
            stop_at(
                &state,
                json!(format!("vfile.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let info = detailed_members(&state, "Info", "g_info").await;
            let num = |name: &str| {
                let m = info.iter().find(|(n, _)| n == name);
                let v = &m.unwrap_or_else(|| panic!("{run}: no {name}")).1["value"];
                match v {
                    Value::String(at) => u64::from_str_radix(at.trim_start_matches("0x"), 16)
                        .unwrap_or_else(|_| panic!("{run}: {name} = {v}")),
                    v => v.as_u64().unwrap_or_else(|| panic!("{run}: {name} = {v}")),
                }
            };
            // `std::runtime_error`'s typeinfo is libstdc++'s (#741); its layout is in the
            // program's DWARF with clang's `-fstandalone-debug`, and only declared in gcc's.
            let full_classes = cc.contains("clang");
            // `(type, object, virtual base, field written, offset)`: `None` when refused.
            let cases = [
                ("Dg", "dg", "V", "V.v", Some("dg_v")),
                ("Dg", "dg", "W", "W.v", Some("dg_w")),
                ("D", "d", "V", "V.v", Some("d_v")),
                ("D", "d", "W", "W.v", Some("d_w")),
                ("P2g", "p2g", "NE2", "NE2.v", Some("p2g_v")),
                ("P2", "p2", "NE2", "NE2.v", Some("p2_v")),
                ("P", "p", "NE", "", Some("p_v")),
                ("Ng", "ng", "M.V", "M.V.v", Some("ng_mv")),
                ("Ng", "ng", "W", "W.v", Some("ng_w")),
                ("N", "n", "M.V", "M.V.v", Some("n_mv")),
                ("N", "n", "W", "W.v", Some("n_w")),
                ("TD", "td", "TV", "TV.v", Some("td_v")),
                ("DXg", "dxg", "X1", "X1.v", Some("dxg_x1")),
                ("DXg", "dxg", "X2", "X2.v", Some("dxg_x2")),
                ("DX", "dx", "X1", "X1.v", Some("dx_x1")),
                ("DX", "dx", "X2", "X2.v", Some("dx_x2")),
                ("S1", "s1", "V", "V.v", Some("s1_v")),
                ("S1", "s1", "W", "W.v", Some("s1_w")),
                ("S2", "s2", "VA", "VA.b", Some("s2_va")),
                ("S2", "s2", "WB", "WB.x", Some("s2_wb")),
                ("S3", "s3", "X1", "X1.v", Some("s3_x1")),
                ("S3", "s3", "Xk", "Xk.v", Some("s3_xk")),
                ("S4", "s4", "X1", "X1.v", Some("s4_x1")),
                ("S4", "s4", "X3", "X3.q", Some("s4_x3")),
                ("DDa", "dda", "W2", "W2.v", Some("dda_w2")),
                ("DDb", "ddb", "W2", "W2.v", Some("ddb_w2")),
                ("DEa", "dea", "W3", "W3.v", full_classes.then_some("dea_w3")),
                ("DEb", "deb", "W3", "W3.v", full_classes.then_some("deb_w3")),
            ];
            let module = tool(&state, "type_layout", json!({ "type": "D" })).await["module"]
                .as_str()
                .unwrap()
                .to_string();
            let relr = has_relr(&module);
            assert_eq!(relr, flags.contains(&RELR), "{run}: DT_RELR in {module}");
            for (ty, obj, member, field, want) in cases {
                let at = num(obj);
                let addr = format!("0x{at:x}");
                let v = tool(
                    &state,
                    "type_layout",
                    json!({ "type": ty, "addr": addr, "depth": 3, "detail": true }),
                )
                .await;
                let members = v["members"].as_array().unwrap();
                let find = |name: &str| members.iter().find(|m| m["name"] == name);
                let m = find(member).unwrap_or_else(|| panic!("{run}: no {ty}.{member} in {v}"));
                let want = want.map(num);
                assert_eq!(m["offset"], json!(want), "{run}: {ty}.{member} {m}");
                if field.is_empty() {
                    continue;
                }
                let read = json!({ "addr": format!("0x{:x}", at - 8), "len": 128 });
                let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
                let args = json!({ "addr": addr, "type": ty, "field": field, "value": 0x41 });
                let w = call_tool("write_memory", args, &state).await;
                let after = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
                match want {
                    Some(base) => {
                        let w = w.unwrap_or_else(|e| panic!("{run}: {ty}.{field}: {e}"));
                        let f = find(field).unwrap_or_else(|| panic!("{run}: no {field} in {v}"));
                        let off = f["offset"].as_u64().unwrap();
                        assert!(off >= base, "{run}: {ty}.{field} {f}");
                        assert_eq!(w["field"]["offset"], json!(off), "{run}: {ty}.{field} {w}");
                        let (b, a) = (before.as_str().unwrap(), after.as_str().unwrap());
                        let changed = (0..b.len() / 2)
                            .find(|i| b[2 * i..2 * i + 2] != a[2 * i..2 * i + 2])
                            .map(|i| i as u64);
                        assert_eq!(changed, Some(off + 8), "{run}: {ty}.{field}");
                        let restore = json!({ "addr": format!("0x{:x}", at - 8), "data": before });
                        tool(&state, "write_memory", restore).await;
                    }
                    None => {
                        let e = w.unwrap_err();
                        assert!(
                            e.to_string().contains("inside a virtual base"),
                            "{run}: {e}"
                        );
                        assert_eq!(before, after, "{run}: {ty}.{field}");
                    }
                }
            }
            // The file was read and parsed once for all those calls (#741).
            let parses = || {
                crate::debug::FILE_IMAGE_PARSES
                    .lock()
                    .unwrap()
                    .get(&module)
                    .copied()
            };
            assert_eq!(parses(), Some(1), "{run}: parses of {module}");
            if variant == 0 {
                file_replaced_under_the_target(&state, &run, &module, cc, &num).await;
                assert_eq!(parses(), Some(1), "{run}: parses of {module}");
                fifo_at_the_binary_path(&state, &run, &module, &num).await;
                main_binary_replaced_under_the_target(&state, &run, &module, &num).await;
            }
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// Whether `cc` links a PIE with `-z pack-relative-relocs` into a `.relr.dyn` section
/// (binutils 2.38+, lld 15+); an older GNU ld only warns that it ignores the option.
fn packs_relative_relocs(cc: &str) -> bool {
    let dir = scratch(&format!("debug-741-relr-probe-{cc}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("p.cpp"),
        "int x; int *p = &x; int main() { return *p; }\n",
    )
    .unwrap();
    let built = std::process::Command::new(cc)
        .args([
            "-pie",
            "-fPIE",
            "-Wl,-z,pack-relative-relocs",
            "-o",
            "p",
            "p.cpp",
        ])
        .current_dir(&dir)
        .output()
        .is_ok_and(|o| o.status.success());
    built && has_relr(dir.join("p").to_str().unwrap())
}

/// Whether the ELF file at `path` has a `DT_RELR` table (`.relr.dyn`).
fn has_relr(path: &str) -> bool {
    use object::{Object, ObjectSection};
    let data = std::fs::read(path).unwrap();
    let file = object::File::parse(&*data).unwrap();
    file.section_by_name(".relr.dyn")
        .is_some_and(|s| s.size() > 0)
}

/// The identity check of #741: `vfile` is swapped for another build of it between the
/// maps read and the file read (its directory renamed away, so the mapping keeps a live
/// path, and a new one put in its place), and virtual bases are then refused with the
/// reason, by `type_layout` and `write_memory` alike, with nothing written. Put back,
/// the mapped file is read again (from the cache) and the base placed.
async fn file_replaced_under_the_target(
    state: &Arc<Mutex<AppState>>,
    run: &str,
    module: &str,
    cc: &str,
    num: &dyn Fn(&str) -> u64,
) {
    let dir = Path::new(module).parent().unwrap().to_path_buf();
    let mapped = dir.with_extension("mapped");
    let other = dir.with_extension("other");
    std::fs::create_dir_all(&other).unwrap();
    // Another build of the same program, so the file parses but holds other words.
    let status = std::process::Command::new(cc)
        .args(["-O2", "-g", "-o"])
        .arg(other.join("vfile"))
        .arg(dir.join("vfile.cpp"))
        .status()
        .unwrap();
    assert!(status.success(), "{run}: other build");
    // Run by Petard right before it opens `module`, after it read the maps.
    let swap_in = || {
        let (dir, mapped, other) = (dir.clone(), mapped.clone(), other.clone());
        let hook = move || {
            std::fs::rename(&dir, &mapped).unwrap();
            std::fs::rename(&other, &dir).unwrap();
        };
        *crate::debug::BEFORE_IMAGE_OPEN.lock().unwrap() =
            Some((module.to_string(), Box::new(hook)));
    };
    let swap_back = || {
        let pending = crate::debug::BEFORE_IMAGE_OPEN.lock().unwrap().take();
        assert!(pending.is_none(), "{run}: {module} was not opened");
        std::fs::rename(&dir, &other).unwrap();
        std::fs::rename(&mapped, &dir).unwrap();
    };
    let at = num("d");
    let addr = format!("0x{at:x}");
    let reason = "is not the file the target maps there";

    swap_in();
    let v = tool(
        state,
        "type_layout",
        json!({ "type": "D", "addr": addr, "depth": 3, "detail": true }),
    )
    .await;
    swap_back();
    let members = v["members"].as_array().unwrap();
    let base = members.iter().find(|m| m["name"] == "V").unwrap();
    assert_eq!(base["offset"], Value::Null, "{run}: {v}");
    let why = v["virtual_bases_refused"].as_str().unwrap_or_default();
    assert!(why.contains(reason), "{run}: {v}");

    let read = json!({ "addr": format!("0x{:x}", at - 8), "len": 128 });
    let before = tool(state, "read_memory", read.clone()).await["data_hex"].clone();
    swap_in();
    let args = json!({ "addr": addr, "type": "D", "field": "V.v", "value": 0x41 });
    let w = call_tool("write_memory", args, state).await;
    swap_back();
    let e = w.unwrap_err().to_string();
    assert!(
        e.contains("inside a virtual base") && e.contains(reason),
        "{run}: {e}"
    );
    let after = tool(state, "read_memory", read).await["data_hex"].clone();
    assert_eq!(before, after, "{run}: nothing written");

    // The mapped file back at its path: read again, and the base placed.
    let v = tool(
        state,
        "type_layout",
        json!({ "type": "D", "addr": addr, "depth": 3, "detail": true }),
    )
    .await;
    let members = v["members"].as_array().unwrap();
    let base = members.iter().find(|m| m["name"] == "V").unwrap();
    assert_eq!(base["offset"], json!(num("d_v")), "{run}: {v}");
    assert_eq!(v.get("virtual_bases_refused"), None, "{run}: {v}");
}

/// A FIFO put at the binary's path between the maps read and the open (#744) is refused
/// at once, as not a regular file, without waiting for a writer to open it. A writer comes
/// after 3 s, so that an open that blocks ends, and then late.
async fn fifo_at_the_binary_path(
    state: &Arc<Mutex<AppState>>,
    run: &str,
    module: &str,
    num: &dyn Fn(&str) -> u64,
) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let fifo = Path::new(module).to_path_buf();
    let dir = fifo.parent().unwrap().to_path_buf();
    let mapped = dir.with_extension("fifo-mapped");
    let hook = {
        let (fifo, dir, mapped) = (fifo.clone(), dir.clone(), mapped.clone());
        move || {
            std::fs::rename(&dir, &mapped).unwrap();
            std::fs::create_dir(&dir).unwrap();
            let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: a NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        }
    };
    *crate::debug::BEFORE_IMAGE_OPEN.lock().unwrap() = Some((module.to_string(), Box::new(hook)));
    let writer = {
        let fifo = fifo.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            // Non-blocking: opens only while a reader waits in its open.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo);
        })
    };
    let addr = format!("0x{:x}", num("d"));
    let started = std::time::Instant::now();
    let v = tool(
        state,
        "type_layout",
        json!({ "type": "D", "addr": addr, "depth": 3, "detail": true }),
    )
    .await;
    let took = started.elapsed();
    writer.join().unwrap();
    let pending = crate::debug::BEFORE_IMAGE_OPEN.lock().unwrap().take();
    assert!(pending.is_none(), "{run}: {module} was not opened");
    std::fs::remove_file(&fifo).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    std::fs::rename(&mapped, &dir).unwrap();
    let why = v["virtual_bases_refused"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!("{module} is a FIFO, not a regular file")),
        "{run}: {v}"
    );
    let base = v["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "V");
    assert_eq!(base.unwrap()["offset"], Value::Null, "{run}: {v}");
    assert!(
        took < std::time::Duration::from_secs(1),
        "{run}: took {took:?}"
    );
}

/// A main binary replaced on disk while the target runs (`mv` over it), so that its maps
/// lines name it `(deleted)`, is reported as such (#744), not taken over by the first
/// library mapped: `type_layout` and a write by field name both say so, and nothing is
/// written.
async fn main_binary_replaced_under_the_target(
    state: &Arc<Mutex<AppState>>,
    run: &str,
    module: &str,
    num: &dyn Fn(&str) -> u64,
) {
    let at = num("d");
    let addr = format!("0x{at:x}");
    let read = json!({ "addr": format!("0x{:x}", at - 8), "len": 128 });
    let before = tool(state, "read_memory", read.clone()).await["data_hex"].clone();
    let copy = format!("{module}.744");
    std::fs::copy(module, &copy).unwrap();
    std::fs::rename(&copy, module).unwrap();
    let want = format!("the main binary {module} was replaced or deleted on disk");
    let deleted = format!("`{module} (deleted)`");
    let args = json!({ "type": "D", "addr": addr, "depth": 3, "detail": true });
    let e = call_tool("type_layout", args, state).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(e.contains(&want) && e.contains(&deleted), "{run}: {e}");
    let args = json!({ "addr": addr, "type": "D", "field": "V.v", "value": 0x41 });
    let e = call_tool("write_memory", args, state).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(e.contains(&want), "{run}: {e}");
    let after = tool(state, "read_memory", read).await["data_hex"].clone();
    assert_eq!(before, after, "{run}: nothing written");
}

/// Needs g++. A main binary whose own file name ends in ` (deleted)` is no deleted one
/// (#744): its maps lines and `/proc/<pid>/exe` read like those of a replaced binary,
/// but the file at that path is the one mapped, so its symbols and DWARF load, a
/// `file:line` breakpoint is hit, and a virtual base is placed from its file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_binary_named_deleted_is_not_taken_for_a_deleted_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = "struct V { int v; };\n\
               struct D : virtual V { long d; };\n\
               D g_d;\n\
               int main() {\n\
               g_d.d = 7;\n\
               return (int)g_d.d + g_d.v;\n\
               }\n";
    let state = cc_state("g++", "cpp", "debug-744-literal", "lit", src, &["-O0"]).await;
    // Where the build is, from a first run of it under its plain name.
    let first = tool(&state, "launch", json!({ "binary": "lit" })).await;
    let plain = first["binary"].as_str().unwrap().to_string();
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let literal = format!("{plain} (deleted)");
    std::fs::copy(&plain, &literal).unwrap();

    tool(&state, "launch", json!({ "binary": literal })).await;
    stop_at(&state, json!("lit.cpp:5"), false).await;
    let v = tool(
        &state,
        "type_layout",
        json!({ "type": "D", "addr": "g_d", "depth": 2, "detail": true }),
    )
    .await;
    assert_eq!(v["module"], json!(literal), "{v}");
    assert_eq!(v.get("virtual_bases_refused"), None, "{v}");
    let members = v["members"].as_array().unwrap();
    let base = members.iter().find(|m| m["name"] == "V").unwrap();
    assert!(base["offset"].as_u64().is_some(), "{v}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// Same-named C++ bases stay writable by name (#698): sibling bases that share their
/// unqualified class name (`n1::B`, `n2::B`), or a base named like a member (`::A` beside
/// `int A`), are named with their scopes, and a field inside a virtual base is refused
/// with the reason. Each field reads back the value written to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_memory_reaches_same_named_bases_by_qualified_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = "namespace n1 { struct B { int x; }; }\n\
               namespace n2 { struct B { int x; }; }\n\
               struct TwoB : n1::B, n2::B { int t; };\n\
               struct A { int a; };\n\
               struct SameMember : A { int A; };\n\
               struct V { int v; };\n\
               struct L : virtual V { int l; };\n\
               TwoB g_twob; SameMember g_same; L g_l; char g_raw[32];\n\
               int main() { return g_twob.t + g_same.A + g_l.l + g_raw[0]; }\n";
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-5"][..],
            &["-O0", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-698-{cc}-{}", flags.len());
            let state = cc_state(cc, "cpp", &name, "bases", src, flags).await;
            tool(&state, "launch", json!({ "binary": "bases" })).await;
            let write = |ty: &str, addr: &str, field: &str, value: i64| {
                let state = state.clone();
                let args = json!({ "addr": addr, "type": ty, "field": field, "value": value });
                async move { call_tool("write_memory", args, &state).await }
            };

            // Two bases named B: each by its namespace, at its own offset.
            let two = detailed_members(&state, "TwoB", "g_twob").await;
            let names: Vec<&str> = two.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                names,
                ["n1::B", "n1::B.x", "n2::B", "n2::B.x", "t"],
                "{run}"
            );
            assert_eq!(
                (&two[1].1["offset"], &two[3].1["offset"]),
                (&json!(0), &json!(4))
            );
            assert_eq!(two[2].1["base"], true, "{run}");
            write("TwoB", "g_twob", "n1::B.x", 5)
                .await
                .expect("n1::B.x");
            write("TwoB", "g_twob", "n2::B.x", 6)
                .await
                .expect("n2::B.x");
            let two = detailed_members(&state, "TwoB", "g_twob").await;
            let got = (&two[1].1["value"], &two[3].1["value"]);
            assert_eq!(got, (&json!(5), &json!(6)), "{run}");
            let e = write("TwoB", "g_twob", "B.x", 1).await.unwrap_err();
            let e = e.to_string();
            assert!(
                e.contains("no member `B.x`") && e.contains("n2::B.x"),
                "{run}: {e}"
            );

            // A base named like a member: the base is `::A`, the member keeps `A`.
            let same = detailed_members(&state, "SameMember", "g_same").await;
            let names: Vec<&str> = same.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["::A", "::A.a", "A"], "{run}");
            write("SameMember", "g_same", "A", 7).await.expect("A");
            write("SameMember", "g_same", "::A.a", 8)
                .await
                .expect("::A.a");
            let same = detailed_members(&state, "SameMember", "g_same").await;
            assert_eq!(same[2].1["offset"], 4, "{run}");
            let got = (&same[1].1["value"], &same[2].1["value"]);
            assert_eq!(got, (&json!(8), &json!(7)), "{run}");

            // A field of a virtual base has no fixed offset: on memory whose vptr leads to
            // no vtable it is refused, saying why.
            let e = write("L", "g_raw", "V.v", 1).await.unwrap_err().to_string();
            assert!(e.contains("inside a virtual base"), "{run}: {e}");
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program of [`type_layout_matches_template_spellings`]: template classes with a
/// virtual base, whose names gcc's DWARF (`TB<long int, 2>`, `NT<'a', true>`), clang's
/// and the demangled RTTI (`TB<long, 2>`, `NT<(char)97, true>`) spell differently, and
/// each virtual base's offset as `static_cast` computes it.
const TEMPLATE_SPELLINGS_CPP: &str = r#"struct V { int v; };
template <typename X, int N> struct TB : virtual V { X x; int n[N]; };
template <char C, bool B> struct NT : virtual V { int c = C; };
struct FromTB : TB<unsigned long, 3> { int f; };
TB<long, 2> g_tb; NT<'a', true> g_nt; FromTB g_from;
struct Offs { long tb_v, nt_v, from_v; } g_offs;
#define OFF(o, p) ((char *)(p) - (char *)&(o))
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  g_offs.tb_v = OFF(g_tb, static_cast<V *>(&g_tb));
  g_offs.nt_v = OFF(g_nt, static_cast<V *>(&g_nt));
  g_offs.from_v = OFF(g_from, static_cast<V *>(&g_from));
  mark();
  return g_tb.v + g_nt.v + g_from.v;
}
"#;

/// Needs g++ (clang++ too when installed). Template class names match however their
/// arguments are spelled (#718): `type_layout` finds `TB<long, 2>` (gcc's DWARF says
/// `TB<long int, 2>`), a virtual base of a template class is placed from the vtable
/// although the demangled RTTI name (`NT<(char)97, true>`) differs from the DWARF one
/// (`NT<'a', true>`), and `fields` and `write_memory` fields name a template base either
/// way (`TB<unsigned long, 3>.V.v` for gcc's `TB<long unsigned int, 3>`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_matches_template_spellings() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = TEMPLATE_SPELLINGS_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-O0", "-gdwarf-5"][..],
            &["-O0", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-718-tmpl-{cc}-{}", flags.join(""));
            let state = cc_state(cc, "cpp", &name, "tm", src, flags).await;
            tool(&state, "launch", json!({ "binary": "tm" })).await;
            stop_at(
                &state,
                json!(format!("tm.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let offs = detailed_members(&state, "Offs", "g_offs").await;
            let off = |name: &str| -> Value {
                let m = offs.iter().find(|(n, _)| n == name).unwrap();
                m.1["value"].clone()
            };
            // The one member `field` names, kept by an exact `fields` match.
            let layout = |ty: &str, addr: &str, field: &str| {
                let state = state.clone();
                let args = json!({
                    "type": ty, "addr": addr, "depth": 3, "detail": true, "fields": [field],
                });
                let field = field.to_string();
                async move {
                    let v = tool(&state, "type_layout", args).await;
                    assert_eq!(v["fields"][0]["matched"], "exact", "{field}: {v}");
                    v["members"][0].clone()
                }
            };
            let write = |ty: &str, addr: &str, field: &str, value: i64| {
                let state = state.clone();
                let args = json!({ "addr": addr, "type": ty, "field": field, "value": value });
                async move { call_tool("write_memory", args, &state).await }
            };
            for (ty, at, field, offset, value) in [
                ("TB<long, 2>", "g_tb", "V", off("tb_v"), 51),
                ("TB<long int,2>", "g_tb", "V", off("tb_v"), 52),
                ("NT<'a', true>", "g_nt", "V", off("nt_v"), 53),
                ("NT<(char)97,true>", "g_nt", "V", off("nt_v"), 54),
                (
                    "FromTB",
                    "g_from",
                    "TB<unsigned long, 3>.V",
                    off("from_v"),
                    55,
                ),
                (
                    "FromTB",
                    "g_from",
                    "TB<long unsigned int,3>.V",
                    off("from_v"),
                    56,
                ),
            ] {
                assert!(offset.as_u64().is_some(), "{run}: {offset}");
                let m = layout(ty, at, field).await;
                assert_eq!(m["offset"], offset, "{run}: {ty} {field}: {m}");
                assert_eq!(m["offset_from_vtable"], true, "{run}: {ty} {field}: {m}");
                let field = format!("{field}.v");
                write(ty, at, &field, value)
                    .await
                    .unwrap_or_else(|e| panic!("{run}: {ty} {field}: {e}"));
                let m = layout(ty, at, &field).await;
                assert_eq!(m["value"], value, "{run}: {ty} {field}: {m}");
            }
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program of [`template_classes_gcc_names_alike_are_told_apart`] (#757): gcc names
/// the `int`, `short` and `signed char` 97 of a `template <auto V>` all `A<97>`; `Two`
/// derives virtually from two of them, at the offsets `g_offs` holds.
const ALIKE_NAMES_CPP: &str = r#"template <auto V> struct A { char pad[sizeof(V) * 100]; int x; };
template <> struct A<97> { int x; };
A<97> g_int; A<(signed char)97> g_sc; A<(short)97> g_sh; char g_after[4096];
struct Two : virtual A<(short)97>, virtual A<(signed char)97> { int t; virtual ~Two() {} };
Two g_two;
struct Offs { long sh, sc; } g_offs;
#define OFF(o, p) ((char *)(p) - (char *)&(o))
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  g_offs.sh = OFF(g_two, static_cast<A<(short)97> *>(&g_two));
  g_offs.sc = OFF(g_two, static_cast<A<(signed char)97> *>(&g_two));
  mark();
  return g_int.x + g_sc.x + g_sh.x + g_two.t + g_after[0];
}
"#;

/// Needs g++ (clang++ too when installed). Classes gcc names alike are told apart by
/// their template value parameter (#757): an untyped `A<97>` is refused under gcc, by
/// `type_layout` and by a `write_memory` field write, which leaves memory as it was
/// (the 104-byte `signed char` class's `x` lies 100 bytes past the 4-byte `g_int`); a
/// typed `A<(short)97>` lays out and writes the `short` class; and both virtual bases
/// of `Two` (RTTI `A<(short)97>` and `A<(signed char)97>`) are placed at the offsets the
/// program computes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn template_classes_gcc_names_alike_are_told_apart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = ALIKE_NAMES_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        for flags in [
            &["-std=c++17", "-O0", "-gdwarf-5"][..],
            &["-std=c++17", "-O0", "-gdwarf-4", "-fdebug-types-section"],
        ] {
            let run = format!("{cc} {flags:?}");
            let name = format!("debug-757-alike-{cc}-{}", flags.join(""));
            let state = cc_state(cc, "cpp", &name, "al", src, flags).await;
            tool(&state, "launch", json!({ "binary": "al" })).await;
            stop_at(
                &state,
                json!(format!("al.cpp:{}", line_of("g_marked++"))),
                false,
            )
            .await;
            let offs = detailed_members(&state, "Offs", "g_offs").await;
            let off = |name: &str| -> Value {
                let m = offs.iter().find(|(n, _)| n == name).unwrap();
                m.1["value"].clone()
            };
            // Both virtual bases of `Two`, told apart by size, where the program has them.
            let two = tool(
                &state,
                "type_layout",
                json!({ "type": "Two", "addr": "g_two", "depth": 1, "detail": true }),
            )
            .await;
            for (size, at) in [(204, off("sh")), (104, off("sc"))] {
                assert!(at.as_u64().is_some(), "{run}: {at}");
                let base = two["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["virtual"] == true && m["size"] == size)
                    .unwrap_or_else(|| panic!("{run}: {size}: {two}"));
                assert_eq!(base["offset"], at, "{run}: {size}: {two}");
                assert_eq!(base["offset_from_vtable"], true, "{run}: {size}: {two}");
            }
            // Typed spellings: each its own class.
            for (ty, at, size) in [
                ("A<(short)97>", "g_sh", 204),
                ("A<(signed char)97>", "g_sc", 104),
                ("A<(int)97>", "g_int", 4),
            ] {
                let v = tool(&state, "type_layout", json!({ "type": ty, "addr": at })).await;
                assert_eq!(v["size"], size, "{run}: {ty}: {v}");
            }
            let write = |ty: &str, at: &str, value: i64| {
                let state = state.clone();
                let args = json!({ "addr": at, "type": ty, "field": "x", "value": value });
                async move { call_tool("write_memory", args, &state).await }
            };
            write("A<(short)97>", "g_sh", 61)
                .await
                .unwrap_or_else(|e| panic!("{run}: {e}"));
            let v = tool(
                &state,
                "type_layout",
                json!({ "type": "A<(short)97>", "addr": "g_sh", "detail": true, "fields": ["x"] }),
            )
            .await;
            assert_eq!(v["members"][0]["offset"], 200, "{run}: {v}");
            assert_eq!(v["members"][0]["value"], 61, "{run}: {v}");
            // The untyped name: refused under gcc, listing the classes; clang's is the int.
            let read = json!({ "addr": "g_int", "len": 4096 });
            let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
            let laid = call_tool("type_layout", json!({ "type": "A<97>" }), &state).await;
            let written = write("A<97>", "g_int", 7).await;
            let after = tool(&state, "read_memory", read).await["data_hex"].clone();
            if cc == "g++" {
                let e = laid.expect_err(&run).to_string();
                assert!(e.contains("different types"), "{run}: {e}");
                assert!(e.contains("A<(signed char)97> (104 bytes)"), "{run}: {e}");
                assert!(!e.contains("unreadable"), "{run}: {e}");
                let e = written.expect_err(&run).to_string();
                assert!(e.contains("A<(short)97> (204 bytes)"), "{run}: {e}");
                assert_eq!(before, after, "{run}");
            } else {
                assert_eq!(laid.unwrap()["size"], 4, "{run}");
                written.unwrap_or_else(|e| panic!("{run}: {e}"));
                let x = tool(
                    &state,
                    "type_layout",
                    json!({ "type": "A<97>", "addr": "g_int", "detail": true }),
                )
                .await;
                assert_eq!(x["members"][0]["value"], 7, "{run}: {x}");
            }
            let exit = cont_to_exit(&state).await;
            assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
        }
    }
}

/// The program of [`write_memory_keeps_multi_character_literals_apart`]: `'\0101'` is
/// an `int` of two characters (2097), not the octal escape of `'A'`, so `gmc` is an
/// `A<2097>` of 4 bytes beside the 1804-byte `A<'A'>`.
const MULTI_CHAR_CPP: &str = r#"template <auto V> struct A { int x; };
template <> struct A<'A'> { char big[1800]; int x; };
A<'A'> gA; A<'\0101'> gmc; char g_after[4096];
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  mark();
  return gmc.x + gA.x + g_after[0];
}
"#;

/// Needs g++ (clang++ too when installed). An octal escape has at most 3 digits (#718):
/// `A<'\0101'>` is no `A<'A'>`, so `type_layout` does not lay it out as one and a
/// `write_memory` by field to it writes nothing, rather than 1800 bytes past `gmc`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_memory_keeps_multi_character_literals_apart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = MULTI_CHAR_CPP;
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        let flags = ["-std=c++17", "-O0", "-gdwarf-5", "-Wno-multichar"];
        let run = cc.to_string();
        let name = format!("debug-718-multichar-{cc}");
        let state = cc_state(cc, "cpp", &name, "mc", src, &flags).await;
        tool(&state, "launch", json!({ "binary": "mc" })).await;
        stop_at(
            &state,
            json!(format!("mc.cpp:{}", line_of("g_marked++"))),
            false,
        )
        .await;
        let args = json!({ "type": "A<'\\0101'>", "addr": "gmc" });
        match call_tool("type_layout", args, &state).await {
            Ok(v) => {
                let v = v.to_string();
                assert!(!v.contains("A<'A'>"), "{run}: {v}");
                assert!(!v.contains("1804"), "{run}: {v}");
            }
            Err(e) => assert!(e.to_string().contains("A<'\\0101'>"), "{run}: {e}"),
        }
        let read = json!({ "addr": "gmc", "len": 4096 });
        let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
        let args = json!({ "addr": "gmc", "type": "A<'\\0101'>", "field": "x", "value": 7 });
        let written = call_tool("write_memory", args, &state).await;
        assert!(written.is_err(), "{run}: {written:?}");
        let after = tool(&state, "read_memory", read).await["data_hex"].clone();
        assert_eq!(before, after, "{run}");
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
    }
}

/// The libraries of [`type_layout_places_bases_of_other_modules_and_large_layouts`]:
/// `LB`'s key function, so its vtable and typeinfo, are in `liblb.so`, not in the
/// program; `LB2`'s are in both `liblb.so` and `liblb2.so`.
const OTHER_MODULE_LIB_CPP: &str = r#"struct LB { virtual ~LB(); long lb = 5; };
LB::~LB() {}
struct LB2 { virtual ~LB2(); long lb = 6; };
LB2::~LB2() {}
"#;
const OTHER_MODULE_LIB2_CPP: &str = r#"struct LB2 { virtual ~LB2(); long lb = 6; };
LB2::~LB2() {}
"#;

/// A program whose virtual base `TV` sits under a 200-level base chain (`K200`, its
/// field path `K199.….K0.TV.v`) and under 400 and 600 levels of members (`N400`,
/// `N600`, field paths `m.….m.TV.v`), each object in a `Box` (#741).
fn deep_paths_cpp() -> String {
    let mut s = String::from(
        "struct TV { char v; };\n\
         struct K0 : virtual TV { virtual void f() {} int a; };\n",
    );
    for i in 1..=200 {
        s += &format!("struct K{i} : K{} {{}};\n", i - 1);
    }
    s += "struct N0 : virtual TV { virtual void f() {} int z; };\n";
    for i in 1..=600 {
        s += &format!("struct N{i} {{ N{} m; }};\n", i - 1);
    }
    s += r#"template <class T> struct Box { long pre; T t; long after[4]; };
Box<K200> g_k; Box<N400> g_n400; Box<N600> g_n600;
#define OFF(o, p) ((long)((char *)(p) - (char *)&(o)))
struct Info { void *k, *n400, *n600; long k_tv, n_tv; } g_info;
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  Info &i = g_info;
  i.k = &g_k.t; i.n400 = &g_n400.t; i.n600 = &g_n600.t;
  i.k_tv = OFF(g_k.t, static_cast<TV *>(&g_k.t));
  N0 *n0 = (N0 *)&g_n400.t;
  i.n_tv = OFF(*n0, static_cast<TV *>(n0));
  mark();
  return g_marked;
}
"#;
    s
}

/// The program of [`type_layout_places_bases_of_other_modules_and_large_layouts`]: a
/// virtual `std::runtime_error` (typeinfo in libstdc++), a virtual `LB` (typeinfo in
/// `liblb.so`) and a virtual `LB2` (typeinfo in two libraries), a virtual base in the
/// tail padding of a `[[no_unique_address]]` member of a class that is not POD (`TP`)
/// and past that of a POD one (`TQ`), a class with 70 direct bases (the last one
/// virtual) and one under a 70-level base chain, each in a `Box` between padding. `g_info` holds each
/// object's address and each virtual base's offset as `static_cast` computes it.
fn other_modules_cpp() -> String {
    let mut s = String::from(
        r#"#include <stdexcept>
struct LB { virtual ~LB(); long lb = 5; };
struct LB2 { virtual ~LB2(); long lb = 6; };
struct DE : virtual std::runtime_error { DE() : std::runtime_error("x") {} long d = 1; };
struct DL : virtual LB { long d = 2; };
struct DL2 : virtual LB2 { long d = 3; };
struct TM { TM() {} long a; char c; };
struct TV { char v; };
struct TP : virtual TV { [[no_unique_address]] TM m; };
struct TPod { long a; char c; };
struct TQ : virtual TV { [[no_unique_address]] TPod m; };
"#,
    );
    for i in 0..70 {
        s += &format!("struct B{i} {{ int b{i}; }};\n");
    }
    let direct: Vec<String> = (0..69).map(|i| format!("B{i}")).collect();
    s += &format!(
        "struct MB : {}, virtual B69 {{ long d; }};\n",
        direct.join(", ")
    );
    s += "struct C0 { int c0; };\n";
    for i in 1..=70 {
        s += &format!("struct C{i} : C{} {{}};\n", i - 1);
    }
    s += r#"struct VD { int v; };
struct DD : C70, virtual VD { int z; };
template <class T> struct Box { long pre; T t; long after[4]; };
Box<DE> g_de; Box<DL> g_dl; Box<DL2> g_dl2; Box<TP> g_tp; Box<TQ> g_tq; Box<MB> g_mb;
Box<DD> g_dd;
#define OFF(o, p) ((long)((char *)(p) - (char *)&(o)))
struct Info {
  void *de, *dl, *dl2, *tp, *tq, *mb, *dd;
  long de_re, dl_lb, dl2_lb2, tp_tv, tq_tv, mb_b69, dd_vd;
} g_info;
int g_marked;
__attribute__((noinline)) void mark() {
  asm volatile("" ::: "memory");
  g_marked++;
}
int main() {
  Info &i = g_info;
  i.de = &g_de.t; i.dl = &g_dl.t; i.dl2 = &g_dl2.t; i.tp = &g_tp.t; i.tq = &g_tq.t;
  i.mb = &g_mb.t; i.dd = &g_dd.t;
  i.de_re = OFF(g_de.t, static_cast<std::runtime_error *>(&g_de.t));
  i.dl_lb = OFF(g_dl.t, static_cast<LB *>(&g_dl.t));
  i.dl2_lb2 = OFF(g_dl2.t, static_cast<LB2 *>(&g_dl2.t));
  i.tp_tv = OFF(g_tp.t, static_cast<TV *>(&g_tp.t));
  i.tq_tv = OFF(g_tq.t, static_cast<TV *>(&g_tq.t));
  i.mb_b69 = OFF(g_mb.t, static_cast<B69 *>(&g_mb.t));
  i.dd_vd = OFF(g_dd.t, static_cast<VD *>(&g_dd.t));
  mark();
  return g_marked + (int)g_de.t.d + (int)g_dl.t.d + (int)g_dl2.t.d + g_tp.t.m.c + g_tq.t.m.c
      + (int)g_mb.t.d + g_dd.t.z;
}
"#;
    s
}

/// Needs g++ (clang++ too when installed). Virtual bases that were refused before #741
/// are placed where `static_cast` puts them, and a field written through each changes
/// those bytes only: a virtual `std::runtime_error`, whose typeinfo libstdc++ holds, and
/// a virtual `LB`, whose typeinfo a user library holds (each read from that module's
/// file, with its DWARF layout from the program's own DWARF, so built with
/// `-femit-class-debug-always` / `-fstandalone-debug`); a virtual base in the tail
/// padding of a `[[no_unique_address]]` member of a class that is not POD (measured by
/// its data size, not its sizeof), and one past a POD member, whose tail padding the
/// compiler does not reuse; a class with 70 direct bases; and one under a 70-level base
/// chain. A base whose typeinfo two libraries define (`LB2`) is still refused, with
/// nothing written: Petard does not guess which definition the loader bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_places_bases_of_other_modules_and_large_layouts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = other_modules_cpp();
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        let run = cc.to_string();
        let name = format!("debug-741-other-{cc}");
        let lib_dir = scratch(&format!("{name}-lib"));
        for (lib, src) in [("lb", OTHER_MODULE_LIB_CPP), ("lb2", OTHER_MODULE_LIB2_CPP)] {
            std::fs::write(lib_dir.join(format!("{lib}.cpp")), src).unwrap();
            let status = std::process::Command::new(cc)
                .args(["-O0", "-g", "-shared", "-fPIC", "-o"])
                .args([format!("lib{lib}.so"), format!("{lib}.cpp")])
                .current_dir(&lib_dir)
                .status()
                .unwrap();
            assert!(status.success(), "{run}: lib{lib}.so build failed");
        }
        let lib = lib_dir.join("liblb.so");
        let lib2 = lib_dir.join("liblb2.so");
        let rpath = format!("-Wl,-rpath,{}", lib_dir.display());
        let full = match cc.contains("clang") {
            true => "-fstandalone-debug",
            false => "-femit-class-debug-always",
        };
        let flags = [
            "-std=c++20",
            "-O0",
            "-gdwarf-5",
            full,
            "-Wl,--no-as-needed",
            lib.to_str().unwrap(),
            lib2.to_str().unwrap(),
            rpath.as_str(),
        ];
        let state = cc_state(cc, "cpp", &name, "others", &src, &flags).await;
        tool(&state, "launch", json!({ "binary": "others" })).await;
        stop_at(
            &state,
            json!(format!("others.cpp:{}", line_of("g_marked++"))),
            false,
        )
        .await;
        let info = detailed_members(&state, "Info", "g_info").await;
        let num = |name: &str| {
            let m = info.iter().find(|(n, _)| n == name);
            let v = &m.unwrap_or_else(|| panic!("{run}: no {name}")).1["value"];
            match v {
                Value::String(at) => u64::from_str_radix(at.trim_start_matches("0x"), 16)
                    .unwrap_or_else(|_| panic!("{run}: {name} = {v}")),
                v => v.as_u64().unwrap_or_else(|| panic!("{run}: {name} = {v}")),
            }
        };
        // `(type, object, virtual base, field written, offset)`, `None` when refused; an
        // empty field: the base's first pointer member (`std::runtime_error`'s message).
        let cases = [
            ("DE", "de", "runtime_error", "", Some("de_re")),
            ("DL", "dl", "LB", "LB.lb", Some("dl_lb")),
            ("DL2", "dl2", "LB2", "LB2.lb", None),
            ("TP", "tp", "TV", "TV.v", Some("tp_tv")),
            ("TQ", "tq", "TV", "TV.v", Some("tq_tv")),
            ("MB", "mb", "B69", "B69.b69", Some("mb_b69")),
            ("DD", "dd", "VD", "VD.v", Some("dd_vd")),
        ];
        for (ty, obj, member, field, want) in cases {
            let at = num(obj);
            let addr = format!("0x{at:x}");
            let v = tool(
                &state,
                "type_layout",
                json!({ "type": ty, "addr": addr, "depth": 3, "detail": true }),
            )
            .await;
            let members = v["members"].as_array().unwrap();
            let find = |name: &str| members.iter().find(|m| m["name"] == name);
            let m = find(member).unwrap_or_else(|| panic!("{run}: no {ty}.{member} in {v}"));
            // The whole `Box`: `pre`, the object and `after`.
            let len = v["size"].as_u64().unwrap() + 40;
            let read = json!({ "addr": format!("0x{:x}", at - 8), "len": len });
            let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
            let Some(want) = want else {
                assert_eq!(m["offset"], Value::Null, "{run}: {ty}.{member} {m}");
                let args = json!({ "addr": addr, "type": ty, "field": field, "value": 0x41 });
                let e = call_tool("write_memory", args, &state).await.unwrap_err();
                assert!(
                    e.to_string().contains("inside a virtual base"),
                    "{run}: {e}"
                );
                let after = tool(&state, "read_memory", read).await["data_hex"].clone();
                assert_eq!(before, after, "{run}: {ty}.{field}");
                continue;
            };
            let base = num(want);
            assert_eq!(m["offset"], json!(base), "{run}: {ty}.{member} {m} {v}");
            assert_eq!(m["offset_from_vtable"], true, "{run}: {ty}.{member} {m}");
            let field = match field {
                "" => {
                    let prefix = format!("{member}.");
                    let f = members.iter().find(|f| {
                        let n = f["name"].as_str().unwrap();
                        n.starts_with(&prefix) && !n.contains("_vptr") && f["kind"] == "pointer"
                    });
                    let f = f.unwrap_or_else(|| panic!("{run}: no pointer in {member}: {v}"));
                    f["name"].as_str().unwrap().to_string()
                }
                f => f.to_string(),
            };
            let f = find(&field).unwrap_or_else(|| panic!("{run}: no {field} in {v}"));
            let off = f["offset"].as_u64().unwrap();
            assert!(off >= base, "{run}: {ty}.{field} {f}");
            let args = json!({ "addr": addr, "type": ty, "field": field, "value": 0x41 });
            let w = call_tool("write_memory", args, &state).await;
            let w = w.unwrap_or_else(|e| panic!("{run}: {ty}.{field}: {e}"));
            assert_eq!(w["field"]["offset"], json!(off), "{run}: {ty}.{field} {w}");
            let after = tool(&state, "read_memory", read).await["data_hex"].clone();
            let (b, a) = (before.as_str().unwrap(), after.as_str().unwrap());
            let changed: Vec<u64> = (0..b.len() / 2)
                .filter(|i| b[2 * i..2 * i + 2] != a[2 * i..2 * i + 2])
                .map(|i| i as u64)
                .collect();
            assert_eq!(changed.first(), Some(&(off + 8)), "{run}: {ty}.{field}");
            let width = f["size"].as_u64().unwrap();
            assert!(
                changed
                    .iter()
                    .all(|c| (off + 8..off + 8 + width).contains(c)),
                "{run}: {ty}.{field} changed {changed:?}"
            );
            let restore = json!({ "addr": format!("0x{:x}", at - 8), "data": before });
            tool(&state, "write_memory", restore).await;
        }
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
    }
}

/// Field paths nested deep, through bases or members, to a virtual base (#741): a
/// 200-level base chain and 400 levels of members are placed and written on the
/// tracer thread without running out of stack (a debug build overflowed it before), and
/// a 600-component path is refused with nothing written.
#[tokio::test]
async fn write_memory_places_virtual_bases_under_deep_field_paths() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let src = deep_paths_cpp();
    let line_of = |text: &str| src.lines().position(|l| l.contains(text)).unwrap() + 1;
    for cc in compilers("g++", "clang++") {
        let run = cc.to_string();
        let name = format!("debug-741-deep-{cc}");
        let flags = ["-std=c++20", "-O0", "-gdwarf-5"];
        let state = cc_state(cc, "cpp", &name, "deep", &src, &flags).await;
        tool(&state, "launch", json!({ "binary": "deep" })).await;
        stop_at(
            &state,
            json!(format!("deep.cpp:{}", line_of("g_marked++"))),
            false,
        )
        .await;
        let info = detailed_members(&state, "Info", "g_info").await;
        let num = |name: &str| {
            let m = info.iter().find(|(n, _)| n == name);
            let v = &m.unwrap_or_else(|| panic!("{run}: no {name}")).1["value"];
            match v {
                Value::String(at) => u64::from_str_radix(at.trim_start_matches("0x"), 16)
                    .unwrap_or_else(|_| panic!("{run}: {name} = {v}")),
                v => v.as_u64().unwrap_or_else(|| panic!("{run}: {name} = {v}")),
            }
        };
        let chain: Vec<String> = (0..200).rev().map(|i| format!("K{i}")).collect();
        let k_field = format!("{}.TV.v", chain.join("."));
        let members = |n: usize| format!("{}TV.v", "m.".repeat(n));
        // `(type, object, field, offset)`, `None` when refused.
        let cases = [
            ("K200", "k", k_field, Some(num("k_tv"))),
            ("N400", "n400", members(400), Some(num("n_tv"))),
            ("N600", "n600", members(600), None),
        ];
        for (ty, obj, field, want) in cases {
            let at = num(obj);
            let addr = format!("0x{at:x}");
            let read = json!({ "addr": format!("0x{:x}", at - 8), "len": 64 });
            let before = tool(&state, "read_memory", read.clone()).await["data_hex"].clone();
            let args = json!({ "addr": addr, "type": ty, "field": field, "value": 0x41 });
            let w = call_tool("write_memory", args, &state).await;
            let after = tool(&state, "read_memory", read).await["data_hex"].clone();
            let Some(off) = want else {
                let e = w.unwrap_err().to_string();
                assert!(e.contains("components"), "{run}: {ty}: {e}");
                assert_eq!(before, after, "{run}: {ty}");
                continue;
            };
            let w = w.unwrap_or_else(|e| panic!("{run}: {ty}: {e}"));
            assert_eq!(w["field"]["offset"], json!(off), "{run}: {ty} {w}");
            let (b, a) = (before.as_str().unwrap(), after.as_str().unwrap());
            let changed: Vec<u64> = (0..b.len() / 2)
                .filter(|i| b[2 * i..2 * i + 2] != a[2 * i..2 * i + 2])
                .map(|i| i as u64)
                .collect();
            assert_eq!(changed, vec![off + 8], "{run}: {ty}");
        }
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
    }
}
