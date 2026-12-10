// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! AddressSanitizer targets stopped at the bad access (#499).

use super::*;

/// A heap-use-after-free write, or with `overflow` a heap-buffer-overflow read. Prints
/// the heap pointer first so the test knows the bad address.
const ASAN_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int main(int argc, char **argv) {
    int *p = malloc(4 * sizeof(int));
    p[0] = 7;
    printf("p=%p\n", (void *)p);
    fflush(stdout);
    if (argc > 1 && strcmp(argv[1], "overflow") == 0) {
        volatile int v = p[4]; /* OVERFLOW */
        printf("%d\n", v);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "double") == 0) {
        free(p);
        free(p); /* DOUBLE */
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "badfree") == 0) {
        free(p + 1); /* BADFREE */
        return 0;
    }
    free(p); /* FREE */
    p[1] = 42; /* UAF */
    printf("after\n");
    return 0;
}
"#;

/// 1-based line of `marker` in `ASAN_FIXTURE`.
fn fixture_line(marker: &str) -> usize {
    ASAN_FIXTURE
        .lines()
        .position(|l| l.contains(marker))
        .expect("marker in fixture")
        + 1
}

/// The `p=0x...` pointer the fixture printed, from the stop's and earlier output.
async fn printed_pointer(state: &Arc<Mutex<AppState>>) -> u64 {
    let out = tool(state, "read_output", json!({})).await;
    let line = text(&out["stdout"]["text"])
        .lines()
        .find_map(|l| l.strip_prefix("p=0x"))
        .unwrap_or_else(|| panic!("pointer line in {out}"));
    u64::from_str_radix(line.trim(), 16).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_uaf_stops_alive_at_the_bad_access() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-asan-stop");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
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
    std::fs::write(root.join("uaf.c"), ASAN_FIXTURE).unwrap();
    // -no-pie: as in `asan_target_runs_to_exit_under_launch`, GCC 12's libasan can crash
    // at startup of a PIE binary on kernels with 32-bit mmap ASLR (WSL2 6.6).
    let built = std::process::Command::new("gcc")
        .args(["-fsanitize=address", "-g", "-no-pie", "-o", "uaf", "uaf.c"])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    if !built.status.success() {
        eprintln!(
            "skipping: -fsanitize=address does not link here (libasan missing?): {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return;
    }
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });

    // Use after free: stopped in ASan's report function, before the report prints.
    let launched = tool(&state, "launch", json!({ "binary": "uaf", "env": clear })).await;
    let san = &launched["sanitizer"];
    assert_eq!(san["tool"], "asan", "{launched}");
    assert_eq!(san["armed"], true, "{launched}");
    assert_eq!(
        san["report_function"], "__asan::ReportGenericError",
        "{launched}"
    );
    assert_eq!(
        launched["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0:abort_on_error=1:halt_on_error=1",
        "{launched}"
    );
    // The internal breakpoint is not the agent's.
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(limits["software"]["used"], 0, "{limits}");
    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(info["sanitizers"], json!(["asan"]), "{info}");

    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "sanitizer", "{stop}");
    assert!(reason["breakpoint_id"].is_null(), "{stop}");
    let s = &reason["sanitizer"];
    let p = printed_pointer(&state).await;
    assert_eq!(s["type"], "heap-use-after-free", "{stop}");
    assert_eq!(s["addr"], p + 4, "p[1] of p={p:#x}: {stop}");
    assert_eq!(s["access"], "write", "{stop}");
    assert_eq!(s["size"], 4, "{stop}");
    assert_eq!(s["report_text_pending"], true, "{stop}");
    let uaf_line = format!("uaf.c:{})", fixture_line("/* UAF */"));
    assert!(
        text(&s["pc_location"]).starts_with("main+")
            && text(&s["pc_location"]).ends_with(&uaf_line),
        "{stop}"
    );
    // Alive: the freed object reads, and the user frame's locals are there.
    let mem = tool(
        &state,
        "read_memory",
        json!({ "addr": s["addr_hex"].clone(), "len": 4 }),
    )
    .await;
    assert!(!mem.is_null(), "{mem}");
    let frame = s["frame"]
        .as_u64()
        .unwrap_or_else(|| panic!("frame: {stop}"));
    let locals = tool(&state, "frame_locals", json!({ "frame": frame })).await;
    assert!(locals.to_string().contains("local p: int *"), "{locals}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(!out.to_string().contains("AddressSanitizer"), "{out}");

    // Continuing prints the report and aborts: the SIGABRT stop parses it.
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGABRT", "{stop}");
    let s = &reason["sanitizer"];
    assert_eq!(s["type"], "heap-use-after-free", "{stop}");
    assert_eq!(s["access"], "write", "{stop}");
    let has_user_frame = |stack: &Value, line: usize| {
        let want = format!("uaf.c:{line}");
        stack.as_array().is_some_and(|frames| {
            frames
                .iter()
                .any(|f| f["frame"].is_u64() && text(&f["location"]).contains(&want))
        })
    };
    let alloc_line = fixture_line("malloc(");
    let free_line = fixture_line("/* FREE */");
    assert!(has_user_frame(&s["alloc_stack"], alloc_line), "{stop}");
    assert!(has_user_frame(&s["free_stack"], free_line), "{stop}");
    assert!(
        has_user_frame(&s["access_stack"], fixture_line("/* UAF */")),
        "{stop}"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "signaled", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(!out.to_string().contains("LeakSanitizer"), "{out}");
    tool(&state, "reset", json!({})).await;

    // Heap buffer overflow read.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["overflow"], "env": clear }),
    )
    .await;
    assert_eq!(launched["sanitizer"]["armed"], true, "{launched}");
    let stop = cont(&state).await;
    let s = &stop["stop_reason"]["sanitizer"];
    assert_eq!(stop["stop_reason"]["kind"], "sanitizer", "{stop}");
    assert_eq!(s["type"], "heap-buffer-overflow", "{stop}");
    assert_eq!(s["access"], "read", "{stop}");
    assert_eq!(s["addr"], printed_pointer(&state).await + 16, "{stop}");
    let overflow_line = format!("uaf.c:{})", fixture_line("/* OVERFLOW */"));
    assert!(text(&s["pc_location"]).ends_with(&overflow_line), "{stop}");
    tool(&state, "reset", json!({})).await;

    // The caller's keys win.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "env": { "ASAN_OPTIONS": "abort_on_error=0", "LSAN_OPTIONS": "" } }),
    )
    .await;
    assert_eq!(
        launched["env_defaults"]["ASAN_OPTIONS"], "abort_on_error=0:detect_leaks=0:halt_on_error=1",
        "{launched}"
    );
    assert_eq!(
        launched["sanitizer"]["asan_options_added"],
        json!(["halt_on_error=1"]),
        "{launched}"
    );
    tool(&state, "reset", json!({})).await;

    // sanitizer=off: no options beyond detect_leaks=0, nothing planted, ASan exits.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "env": clear, "sanitizer": "off" }),
    )
    .await;
    assert!(launched.get("sanitizer").is_none(), "{launched}");
    assert_eq!(
        launched["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0",
        "{launched}"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert_eq!(end["stop_reason"]["exit_code"], 1, "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(
        text(&out["stderr"]["text"]).contains("heap-use-after-free"),
        "{out}"
    );
    let bad = call_tool(
        "launch",
        json!({ "binary": "uaf", "sanitizer": "on" }),
        &state,
    )
    .await;
    assert!(
        bad.is_err_and(|e| e.to_string().contains("sanitizer must be")),
        "bad sanitizer value refused"
    );
}

/// A session with the ASan fixture built as `uaf` in its project root, or `None` (with
/// a message) when `-fsanitize=address` does not link here.
async fn asan_session(name: &str) -> Option<Arc<Mutex<AppState>>> {
    let base = scratch(name);
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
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
    std::fs::write(root.join("uaf.c"), ASAN_FIXTURE).unwrap();
    let built = std::process::Command::new("gcc")
        .args(["-fsanitize=address", "-g", "-no-pie", "-o", "uaf", "uaf.c"])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    if !built.status.success() {
        eprintln!(
            "skipping: -fsanitize=address does not link here (libasan missing?): {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return None;
    }
    Some(state)
}

/// `continue` until the target is gone, through any stop at exit.
async fn cont_until_gone(state: &Arc<Mutex<AppState>>) -> Value {
    for _ in 0..4 {
        let stop = cont(state).await;
        if matches!(text(&stop["stop_reason"]["kind"]), "exited" | "signaled") {
            return stop;
        }
    }
    panic!("target did not end");
}

/// #499 review: double and bad frees stop live; an agent breakpoint on the report
/// function keeps its hit and hides the internal one; an ASan binary that does not
/// start fails the launch with ASan's reason; `strict` leaves glibc's malloc settings
/// out for an ASan binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_free_errors_breakpoints_and_profiles() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let Some(state) = asan_session("debug-asan-more").await else {
        return;
    };
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });

    // Double free: a live stop at the second free, then the parsed report.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["double"], "env": clear }),
    )
    .await;
    let functions = launched["sanitizer"]["report_functions"].to_string();
    assert!(functions.contains("__asan::ReportDoubleFree"), "{launched}");
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "sanitizer", "{stop}");
    let s = &r["sanitizer"];
    assert_eq!(s["type"], "double-free", "{stop}");
    assert_eq!(s["access"], "free", "{stop}");
    assert_eq!(s["addr"], printed_pointer(&state).await, "{stop}");
    let double_line = format!("uaf.c:{})", fixture_line("/* DOUBLE */"));
    assert!(text(&s["pc_location"]).ends_with(&double_line), "{stop}");
    assert!(s["frame"].is_u64(), "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    let s = &stop["stop_reason"]["sanitizer"];
    assert_eq!(s["type"], "double-free", "{stop}");
    assert!(s["addr_hex"].is_string(), "{stop}");
    tool(&state, "reset", json!({})).await;

    // Free of a pointer malloc never returned.
    tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["badfree"], "env": clear }),
    )
    .await;
    let stop = cont(&state).await;
    let s = &stop["stop_reason"]["sanitizer"];
    assert_eq!(stop["stop_reason"]["kind"], "sanitizer", "{stop}");
    assert_eq!(s["type"], "bad-free", "{stop}");
    assert_eq!(s["addr"], printed_pointer(&state).await + 4, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(
        stop["stop_reason"]["sanitizer"]["type"], "bad-free",
        "{stop}"
    );
    tool(&state, "reset", json!({})).await;

    // An agent breakpoint on the report function: the internal one stays hidden, the
    // agent's is hit and reported, and the stop is still the sanitizer stop.
    tool(&state, "launch", json!({ "binary": "uaf", "env": clear })).await;
    let set = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "__asan::ReportGenericError" }),
    )
    .await;
    assert!(set.get("shares_site_with").is_none(), "{set}");
    assert!(!set.to_string().contains(&u64::MAX.to_string()), "{set}");
    let id = set["id"].as_u64().unwrap();
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(limits["software"]["used"], 1, "{limits}");
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "sanitizer", "{stop}");
    assert_eq!(r["breakpoint_id"], id, "{stop}");
    assert!(r.get("also_hit").is_none(), "{stop}");
    assert_eq!(r["sanitizer"]["type"], "heap-use-after-free", "{stop}");
    assert!(!stop.to_string().contains(&u64::MAX.to_string()), "{stop}");
    tool(&state, "reset", json!({})).await;

    // ASan refuses to start: the launch fails with its reason, and read_output has it.
    let err = call_tool(
        "launch",
        json!({ "binary": "uaf", "env": { "ASAN_OPTIONS": "verbosity=notanumber", "LSAN_OPTIONS": "" } }),
        &state,
    )
    .await
    .expect_err("an ASan binary that does not start fails the launch");
    let msg = format!("{err:#}");
    assert!(msg.contains("ended before its entry point"), "{msg}");
    assert!(msg.contains("notanumber"), "{msg}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stderr"]["text"]).contains("notanumber"), "{out}");

    // strict on an ASan binary: glibc's malloc settings are left out, and it stops.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "env": clear, "memory_profile": "strict" }),
    )
    .await;
    let profile = &launched["profile"];
    assert_eq!(profile["name"], "strict", "{launched}");
    assert!(profile["skipped"].is_array(), "{launched}");
    assert!(
        profile["env_applied"].get("LD_PRELOAD").is_none(),
        "{launched}"
    );
    assert!(
        profile["env_applied"].get("GLIBC_TUNABLES").is_none(),
        "{launched}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "sanitizer", "{stop}");
    tool(&state, "reset", json!({})).await;

    // strict with sanitizer=off: strict applies as on main; when it preloads
    // libc_malloc_debug, ASan refuses to start and the process exit shows why.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "env": clear, "memory_profile": "strict", "sanitizer": "off" }),
    )
    .await;
    assert!(launched["profile"].get("skipped").is_none(), "{launched}");
    let end = cont_until_gone(&state).await;
    let out = tool(&state, "read_output", json!({})).await;
    if launched["profile"]["env_applied"]
        .get("LD_PRELOAD")
        .is_some()
    {
        assert!(
            text(&out["stderr"]["text"]).contains("ASan runtime does not come first"),
            "{end} {out}"
        );
    }
}

/// #493 with #499: an ASan report inside a stepped-over call ends the step_over as a
/// `kind: "sanitizer"` stop (`completed: false`), and a run_to whose internal
/// breakpoint is planted still gets the sanitizer stop; neither leaves its int3 or
/// shows it, and the report stops keep working after the operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_reports_end_step_operations() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let Some(state) = asan_session("debug-asan-steps").await else {
        return;
    };
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });

    // step_over `free(p)` the second time: the double free is reported inside it.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["double"], "env": clear }),
    )
    .await;
    assert_eq!(launched["sanitizer"]["armed"], true, "{launched}");
    let pid = launched["pid"].as_i64().unwrap();
    let double = format!("uaf.c:{}", fixture_line("/* DOUBLE */"));
    let out = tool(&state, "run_to", json!({ "addr": double })).await;
    assert_eq!(out["stop_reason"]["kind"], "run_to", "{out}");
    assert_eq!(out["operation"]["completed"], true, "{out}");
    super::run_to::step_to_call(&state, "free").await;
    let out = tool(&state, "step_over", json!({})).await;
    let r = &out["stop_reason"];
    assert_eq!(r["kind"], "sanitizer", "{out}");
    assert_eq!(r["sanitizer"]["type"], "double-free", "{out}");
    assert!(r["breakpoint_id"].is_null(), "{out}");
    assert!(r["also_hit"].is_null(), "{out}");
    assert_eq!(out["operation"]["kind"], "step_over", "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    let target = out["operation"]["target"].as_u64().unwrap();
    let byte = raw_target_bytes(pid, target, 1).expect("readable");
    assert_ne!(byte[0], 0xCC, "internal int3 left: {out}");
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(limits["software"]["used"], 0, "{limits}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    assert_eq!(
        stop["stop_reason"]["sanitizer"]["type"], "double-free",
        "{stop}"
    );
    tool(&state, "reset", json!({})).await;

    // run_to past the use after free: the sanitizer stop comes first.
    let launched = tool(&state, "launch", json!({ "binary": "uaf", "env": clear })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let after = format!("uaf.c:{}", fixture_line(r#"printf("after"#));
    let out = tool(&state, "run_to", json!({ "addr": after })).await;
    let r = &out["stop_reason"];
    assert_eq!(r["kind"], "sanitizer", "{out}");
    assert_eq!(r["sanitizer"]["type"], "heap-use-after-free", "{out}");
    assert!(r["breakpoint_id"].is_null(), "{out}");
    assert_eq!(out["operation"]["kind"], "run_to", "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    let target = out["operation"]["target"].as_u64().unwrap();
    let byte = raw_target_bytes(pid, target, 1).expect("readable");
    assert_ne!(byte[0], 0xCC, "internal int3 left: {out}");
    // The operation's internal id is no more the agent's than ASan's are.
    let removed = call_tool("remove_breakpoint", json!({ "id": u64::MAX - 8 }), &state)
        .await
        .expect_err("internal ids are not the agent's");
    assert!(
        format!("{removed:#}").contains("unknown breakpoint id"),
        "{removed:#}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    tool(&state, "reset", json!({})).await;
}
