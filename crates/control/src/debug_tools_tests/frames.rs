// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `frame_locals` and backtraces through PLT stubs and noreturn calls.

use super::*;

/// `calls_bye` ends in a call to the noreturn `bye`, so its return address is past its end.
const NORETURN_FIXTURE: &str = "#include <stdlib.h>\n\
__attribute__((noreturn, noinline)) void bye(int v) { exit(v); }\n\
__attribute__((noinline)) void calls_bye(int v) {\n\
    bye(v);\n\
}\n\
int next_fn(int v) { return v + 1; }\n\
int main(int argc, char **argv) {\n\
    (void)argv;\n\
    calls_bye(argc + 2);\n\
    return next_fn(argc);\n\
}\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_frame_after_a_noreturn_call_names_the_caller() {
    // #519: the caller frame's symbol comes from the call (pc - 1), not from the return
    // address, which is the next function at -O0 and no symbol at -O2.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for opt in ["-O0", "-O2"] {
        let base = scratch(&format!("debug-noreturn{opt}"));
        let workspace = base.join("workspace");
        let root = workspace.join("projects").join("p1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("noreturn.c"), NORETURN_FIXTURE).unwrap();
        let status = std::process::Command::new("gcc")
            .args([opt, "-g", "-o", "noreturn", "noreturn.c"])
            .current_dir(&root)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(status.success());
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
        tool(
            &state,
            "launch",
            json!({ "binary": "noreturn", "cwd": root.display().to_string() }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "bye" })).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{opt}: {stop}");

        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let caller = &bt["frames"][1];
        let ret = caller["pc"].as_u64().unwrap();
        let offset = ret - symbol_addr(&state, "calls_bye").await;
        let label = text(&caller["label"]);
        assert!(
            label.starts_with(&format!("calls_bye+0x{offset:x} ("))
                && label.ends_with("noreturn.c:4)"),
            "{opt}: {bt}"
        );
        assert_eq!(caller["symbol"], "calls_bye", "{opt}: {bt}");

        let locals = tool(&state, "frame_locals", json!({ "frame": 1 })).await;
        assert_eq!(locals["function"], "calls_bye", "{opt}: {locals}");
        assert_eq!(text(&locals["label"]), label, "{opt}: {locals}");
        assert_eq!(locals["call_line"], true, "{opt}: {locals}");

        // #531: at -O2 main sits in .text.startup right before crt's `_start`, and its
        // line-table sequence ends with a row at main's end. `_start` has no DWARF, so no
        // line; the user frames keep theirs.
        let frames = bt["frames"].as_array().unwrap();
        for (frame, line) in [(0, 2), (1, 4), (2, 9)] {
            assert_eq!(frames[frame]["line"], line, "{opt} frame {frame}: {bt}");
        }
        let start = frames
            .iter()
            .position(|f| f["symbol"] == "_start")
            .unwrap_or_else(|| panic!("{opt}: no _start frame: {bt}"));
        let start_frame = &frames[start];
        assert!(start_frame["file"].is_null(), "{opt}: {bt}");
        assert!(start_frame["line"].is_null(), "{opt}: {bt}");
        assert!(!text(&start_frame["label"]).contains('('), "{opt}: {bt}");
        let start_locals = tool(&state, "frame_locals", json!({ "frame": start })).await;
        assert!(
            start_locals.get("call_line").is_none(),
            "{opt}: {start_locals}"
        );
        tool(&state, "stop", json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_names_an_optimized_out_of_line_instance() {
    // At -O2 gcc inlines `twice` into main and keeps an out-of-line copy for the call
    // through the pointer. That copy's DIEs carry only DW_AT_abstract_origin and their
    // locations: names and types come from the abstract instance.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-origin");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("origin.c"),
        "int g = 1;\nint twice(int v)\n{\n    int w = v * 2 + g;\n    return w;\n}\n\
         int (*volatile fp)(int) = twice;\n\
         int main(void) { return twice(g) + fp(3) - 10; }\n",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O2", "-g", "-o", "origin", "origin.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "origin", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "twice" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(locals["function"], "twice", "{locals}");
    // Everything lives in registers or location lists: nothing is stale at entry.
    assert!(locals["in_prologue"].is_null(), "{locals}");
    let vars = locals["vars"].as_array().unwrap();
    let v = vars
        .iter()
        .find(|x| x["name"] == "v")
        .expect("param v named");
    assert_eq!(v["type"], "int", "{locals}");
    assert_eq!(v["value"], "3", "{locals}");
    assert!(vars.iter().any(|x| x["name"] == "w"), "{locals}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_follows_gcc_lto_origins_across_units() {
    // gcc -flto puts concrete instances in an `<artificial>` unit whose abstract origins
    // and types live in the per-file units (DW_FORM_ref_addr across units).
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-lto");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("a.c"),
        "volatile int sink;\n__attribute__((noinline)) int helper(int x, int y)\n{\n    \
         int r = x * y + sink;\n    return r;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b.c"),
        "int helper(int, int);\nint (*volatile fp)(int, int) = helper;\n\
         int main(void) { return fp(2, 7) - 14; }\n",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-flto", "-O2", "-g", "-o", "lto", "a.c", "b.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "lto", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "helper" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(locals["function"], "helper", "{locals}");
    let vars = locals["vars"].as_array().unwrap();
    let x = vars
        .iter()
        .find(|v| v["name"] == "x")
        .expect("param x named");
    assert_eq!(x["type"], "int", "{locals}");
    assert_eq!(x["value"], "2", "{locals}");
    let y = vars
        .iter()
        .find(|v| v["name"] == "y")
        .expect("param y named");
    assert_eq!(y["value"], "7", "{locals}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_finds_the_body_of_a_one_line_function() {
    // gcc -O0 puts every line row of a one-line function on that line and marks no
    // prologue_end: the body starts at the second statement row.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-oneline");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("one.c"),
        "__attribute__((noinline)) long sink(long v) { return v * 2; }
int main(void) { return (int)sink(3) - 6; }
",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-fno-omit-frame-pointer", "-o", "one", "one.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "one", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "sink" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let entry = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(entry["in_prologue"], true, "{entry}");
    assert!(entry["vars"][0]["value"].is_null(), "{entry}");
    let body = text(&entry["body_start_hex"]).to_string();
    tool(&state, "set_breakpoint", json!({ "addr": body })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let at_body = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(at_body["vars"][0]["value"], "3", "{at_body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_withholds_stack_values_in_the_prologue() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-prologue");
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
    // A breakpoint on the name stops on leaf's first instruction, before `push rbp`.
    tool(&state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let entry = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(entry["in_prologue"], true, "{entry}");
    let p = &entry["vars"][0];
    assert_eq!(p["name"], "p", "{entry}");
    assert!(p["value"].is_null(), "no stale value: {entry}");
    assert_eq!(p["note"], "in prologue: not stored yet", "{entry}");
    let body = text(&entry["body_start_hex"]).to_string();
    assert!(text(&entry["note"]).contains("prologue"), "{entry}");

    // At the body start the parameter is stored and reads as main's &x.
    tool(&state, "set_breakpoint", json!({ "addr": body })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let body = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert!(body.get("in_prologue").is_none(), "{body}");
    assert!(
        text(&body["vars"][0]["value"]).starts_with("0x7f"),
        "p points at main's stack: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_reads_struct_fields_by_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-layout");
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
    let layout = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "detail": true }),
    )
    .await;
    let m = layout["members"].as_array().unwrap();
    let field = |name: &str| m.iter().find(|x| x["name"] == name).unwrap().clone();
    assert_eq!(layout["size"], 24, "{layout}");
    assert_eq!(field("a")["offset"], 0);
    assert_eq!(field("a")["type"], "int");
    assert_eq!(field("a")["value"], 1);
    assert_eq!(field("b")["offset"], 8);
    assert_eq!(field("b")["value"], 2);
    assert_eq!(field("c")["type"], "unsigned char[3]");
    assert_eq!(field("c")["size"], 3);
    assert_eq!(layout["member_count"], 3, "{layout}");
    // #320: compact lines by default, and `fields` narrows a large struct.
    let compact = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "fields": ["B"] }),
    )
    .await;
    let lines = compact["members"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{compact}");
    let line = lines[0].as_str().unwrap();
    assert!(
        line.starts_with("+0x8 b: ") && line.ends_with(" = 2"),
        "{compact}"
    );
    assert!(line.contains(" @0x"), "{compact}");
    assert_eq!(compact["member_count"], 3);
    assert_eq!(compact["members_filtered_out"], 2);
    // #478: `a` names member `a` exactly, also as the last component of `hdr.a`, so it no
    // longer picks every member containing an `a` (as_int, as_float, ratio).
    let one = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "fields": ["a"], "detail": true }),
    )
    .await;
    assert_eq!(one["members"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["members"][0]["name"], "a", "{one}");
    assert_eq!(one["fields"], json!([{ "name": "a", "matched": "exact" }]));
    let nested = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "depth": 1, "fields": ["a"], "detail": true }),
    )
    .await;
    let names: Vec<&str> = nested["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| text(&m["name"]))
        .collect();
    assert_eq!(names, ["hdr.a"], "{nested}");
    // An exact parent path also lists its members, as the substring match did.
    let parent = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "depth": 1, "fields": ["hdr"], "detail": true }),
    )
    .await;
    let names: Vec<&str> = parent["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| text(&m["name"]))
        .collect();
    assert_eq!(names, ["hdr", "hdr.a", "hdr.b", "hdr.c"], "{parent}");
    assert_eq!(parent["fields"][0]["matched"], "exact", "{parent}");
    let flat = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "fields": ["a"], "detail": true }),
    )
    .await;
    assert_eq!(flat["fields"][0]["matched"], "substring", "{flat}");
    assert!(
        flat["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "ratio"),
        "no member `a` without depth: substring match: {flat}"
    );
    let missing = call_tool("type_layout", json!({ "type": "nope" }), &state).await;
    assert!(missing.unwrap_err().to_string().contains("no struct"));
}

const PLT_LIB: &str = r#"#include <unistd.h>
__attribute__((noinline)) int foo(void) {
    return getppid() > 0 ? 0 : 1;
}
"#;

const PLT_MAIN: &str = r#"#include <sys/wait.h>
#include <unistd.h>
int foo(void);
int main(void) {
    int r = foo();
    pid_t child = fork();
    if (child == 0)
        _exit(0);
    waitpid(child, 0, 0);
    return r;
}
"#;

async fn frame_symbols(state: &Arc<Mutex<AppState>>) -> (Vec<String>, Value) {
    let bt = tool(state, "backtrace", json!({ "detail": true })).await;
    let symbols = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| text(&f["symbol"]).to_string())
        .collect();
    (symbols, bt)
}

/// #524: ld describes `.plt` with a CFA expression; stopped in a stub of the program or
/// of a shared library, the caller is still frame 1 (not skipped by the rbp chain).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backtrace_from_plt_stubs_keeps_the_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (layout, link) in [("lazy", "-Wl,-z,lazy"), ("now", "-Wl,-z,now")] {
        let base = scratch(&format!("plt-unwind-{layout}"));
        let workspace = base.join("workspace");
        let root = workspace.join("projects").join("p1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("foo.c"), PLT_LIB).unwrap();
        std::fs::write(root.join("main.c"), PLT_MAIN).unwrap();
        let common = [
            "-O0",
            "-g",
            "-fno-omit-frame-pointer",
            "-fcf-protection=none",
        ];
        for args in [
            &["-shared", "-fPIC", link, "-o", "libfoo.so", "foo.c"][..],
            &[
                link,
                "-o",
                "plt",
                "main.c",
                "-L.",
                "-lfoo",
                "-Wl,-rpath,$ORIGIN",
            ][..],
        ] {
            let status = std::process::Command::new("gcc")
                .args(common)
                .args(args)
                .current_dir(&root)
                .status()
                .expect("gcc available (run in the Docker test container)");
            assert!(status.success(), "{layout}: build {args:?} failed");
        }
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
        {
            let mut app = state.lock().await;
            let AppState {
                session, review, ..
            } = &mut *app;
            review
                .register_session("p1", &root, None, &session.ir)
                .expect("review session");
        }
        tool(&state, "launch", json!({ "binary": "plt" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        tool(&state, "set_breakpoint", json!({ "addr": "getppid@plt" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "fork@plt" })).await;

        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        let (symbols, bt) = frame_symbols(&state).await;
        assert!(
            symbols.starts_with(&["getppid@plt".into(), "foo".into(), "main".into()]),
            "{layout}: {symbols:?} / {bt}"
        );

        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        let (symbols, bt) = frame_symbols(&state).await;
        assert!(
            symbols.starts_with(&["fork@plt".into(), "main".into()]),
            "{layout}: {symbols:?} / {bt}"
        );
        if layout == "lazy" {
            // First call: `jmp *GOT` lands on the stub's `push`, then its `jmp .plt[0]` at
            // +0xb, where the pushed index moves the CFA up by 8.
            tool(&state, "step", json!({})).await;
            let step = tool(&state, "step", json!({})).await;
            let at = text(&step["stop_reason"]["location"]);
            assert!(at.starts_with("fork@plt+0xb"), "{step}");
            let (symbols, bt) = frame_symbols(&state).await;
            assert!(
                symbols.starts_with(&["fork@plt".into(), "main".into()]),
                "{layout}: {symbols:?} / {bt}"
            );
        }
        tool(&state, "reset", json!({})).await;
    }
}
