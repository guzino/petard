// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! AddressSanitizer targets stopped at the bad access (#499), their shadow memory read
//! and poisoned (#500), and the `asan` memory profile (#506).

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
    if (argc > 1 && strcmp(argv[1], "shadow") == 0) {
        struct pair { long a; long b; } *s = calloc(1, sizeof *s);
        char *odd = malloc(13);
        free(p);
        printf("s=%p odd=%p\n", (void *)s, (void *)odd);
        fflush(stdout);
        s->a = 1; /* SHADOW */
        volatile long v = s->b; /* POISONED */
        printf("%ld %p\n", v, (void *)odd);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "unpoison") == 0) {
        char *b = malloc(64);
        free(p);
        printf("b=%p\n", (void *)b);
        fflush(stdout);
        b[0] = 1; /* UNPOISON */
        volatile char c = b[13];
        printf("%d\n", c);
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

/// A session with the ASan fixture built as `uaf` (and without ASan as `plain`) in its
/// project root, or `None` (with a message) when `-fsanitize=address` does not link here.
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
    // The same program without ASan, as `plain`.
    let plain = std::process::Command::new("gcc")
        .args(["-g", "-no-pie", "-o", "plain", "uaf.c"])
        .current_dir(&root)
        .output()
        .expect("gcc");
    assert!(
        plain.status.success(),
        "plain build: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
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

/// The `name=0x...` pointer the shadow fixture printed.
async fn printed_named(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let out = tool(state, "read_output", json!({})).await;
    let key = format!("{name}=0x");
    let hex = text(&out["stdout"]["text"])
        .split_whitespace()
        .find_map(|w| w.strip_prefix(key.as_str()))
        .unwrap_or_else(|| panic!("{name} pointer in {out}"));
    u64::from_str_radix(hex, 16).unwrap()
}

/// #500: shadow names live, freed, partial and redzone bytes; a manually poisoned field
/// stops the next access as use-after-poison; both tools refuse a non-ASan target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_shadow_names_freed_and_redzone_bytes_and_poison_traps_next_access() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let Some(state) = asan_session("debug-asan-shadow").await else {
        return;
    };
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });
    tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["shadow"], "env": clear }),
    )
    .await;
    let at = format!("uaf.c:{}", fixture_line("/* SHADOW */"));
    tool(&state, "set_breakpoint", json!({ "addr": at })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let p = printed_pointer(&state).await;
    let s = printed_named(&state, "s").await;
    let odd = printed_named(&state, "odd").await;

    // A live object: addressable, and the map brackets its granule.
    let live = tool(&state, "asan_shadow", json!({ "addr": s, "len": 16 })).await;
    assert_eq!(live["addressable"], true, "{live}");
    assert!(live.get("first_bad").is_none(), "{live}");
    assert_eq!(live["region"]["class"], "addressable (00)", "{live}");
    assert!(live["map"].to_string().contains("[00]"), "{live}");
    assert_eq!(
        live["shadow_offset_source"], "__asan_shadow_memory_dynamic_address",
        "{live}"
    );
    // A freed one.
    let freed = tool(&state, "asan_shadow", json!({ "addr": p })).await;
    assert_eq!(freed["addressable"], false, "{freed}");
    assert_eq!(freed["first_bad"], format!("0x{p:x}"), "{freed}");
    assert_eq!(freed["reason"], "freed heap (fd)", "{freed}");
    // One past malloc(13): a partial granule 05, then the redzone.
    let tail = tool(&state, "asan_shadow", json!({ "addr": odd + 8, "len": 16 })).await;
    assert_eq!(tail["first_bad"], format!("0x{:x}", odd + 13), "{tail}");
    assert_eq!(
        tail["reason"], "partial: first 5 of 8 bytes addressable (05)",
        "{tail}"
    );
    let rz = tool(&state, "asan_shadow", json!({ "addr": odd + 16 })).await;
    assert_eq!(rz["reason"], "heap redzone (fa)", "{rz}");

    // Poisoning: granule-aligned only, the error names the aligned ranges.
    let bad = call_tool("asan_poison", json!({ "addr": s + 4, "len": 4 }), &state)
        .await
        .expect_err("unaligned poison refused");
    let msg = format!("{bad:#}");
    assert!(msg.contains("not 8-byte aligned"), "{msg}");
    assert!(msg.contains(&format!("0x{s:x}")), "{msg}");
    // Poison s->b: a ledger write of its shadow byte.
    let poisoned = tool(
        &state,
        "asan_poison",
        json!({ "addr": format!("0x{:x}", s + 8), "len": 8 }),
    )
    .await;
    assert_eq!(poisoned["ok"], true, "{poisoned}");
    assert_eq!(poisoned["shadow_before"], "00", "{poisoned}");
    assert_eq!(poisoned["shadow_after"], "f7", "{poisoned}");
    assert_eq!(poisoned["addr"], s + 8, "{poisoned}");
    assert_eq!(poisoned["addr_hex"], format!("0x{:x}", s + 8), "{poisoned}");
    assert_eq!(
        poisoned["shadow_addr"],
        ((s + 8) >> 3) + 0x7fff_8000,
        "{poisoned}"
    );
    let shown = tool(&state, "asan_shadow", json!({ "addr": s, "len": 16 })).await;
    assert_eq!(shown["first_bad"], format!("0x{:x}", s + 8), "{shown}");
    assert_eq!(shown["reason"], "user poisoned (f7)", "{shown}");
    {
        use crate::memory::ledger::{MemOpKind, OpsQuery};
        let app = state.lock().await;
        let page = app.session.memory_view().ledger().query(&OpsQuery {
            pid: None,
            addr_range: None,
            kind: Some(MemOpKind::Write),
            turn_id: None,
            since_seq: None,
            since_op_id: None,
            limit: 50,
        });
        assert!(
            page.ops.iter().any(|o| o.tool == "asan_poison"),
            "asan_poison recorded as a ledger write: {:?}",
            page.ops
        );
    }
    // The IR Patch node is named for the tool that wrote.
    let ir = tool(&state, "snapshot_ir", json!({})).await.to_string();
    assert!(
        ir.contains("asan_poison@0x"),
        "asan_poison patch node in the IR"
    );
    // The next access is ASan's.
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "sanitizer", "{stop}");
    assert_eq!(r["sanitizer"]["type"], "use-after-poison", "{stop}");
    assert_eq!(r["sanitizer"]["addr"], s + 8, "{stop}");
    let poisoned_line = format!("uaf.c:{})", fixture_line("/* POISONED */"));
    assert!(
        text(&r["sanitizer"]["pc_location"]).ends_with(&poisoned_line),
        "{stop}"
    );
    tool(&state, "reset", json!({})).await;

    // #832 review: unpoisoning 12 bytes of addressable memory changes nothing, so the
    // read of b[13] is not a false report; unpoisoning freed memory warns.
    tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["unpoison"], "env": clear }),
    )
    .await;
    let at = format!("uaf.c:{}", fixture_line("/* UNPOISON */"));
    tool(&state, "set_breakpoint", json!({ "addr": at })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let b = printed_named(&state, "b").await;
    let p = printed_pointer(&state).await;
    let un = tool(
        &state,
        "asan_poison",
        json!({ "addr": b, "len": 12, "unpoison": true }),
    )
    .await;
    assert_eq!(un["shadow_before"], "0000", "{un}");
    assert_eq!(un["shadow_after"], "0000", "{un}");
    // `addr` and `addr_hex` name the same application address; the shadow's is apart.
    assert_eq!(un["addr"].as_u64(), Some(b), "{un}");
    assert_eq!(un["addr_hex"], format!("0x{b:x}"), "{un}");
    let shadow = un["shadow_addr"].as_u64().expect("shadow_addr");
    assert_eq!(un["shadow_addr_hex"], format!("0x{shadow:x}"), "{un}");
    assert_eq!(shadow, (b >> 3) + 0x7fff_8000, "{un}");
    assert!(un.get("warning").is_none(), "{un}");
    let still = tool(&state, "asan_shadow", json!({ "addr": b, "len": 64 })).await;
    assert_eq!(still["addressable"], true, "{still}");
    let freed = tool(
        &state,
        "asan_poison",
        json!({ "addr": p, "len": 16, "unpoison": true }),
    )
    .await;
    assert_eq!(freed["shadow_after"], "0000", "{freed}");
    assert!(
        text(&freed["warning"]).contains("freed heap (fd) x2"),
        "{freed}"
    );
    let end = cont_until_gone(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert_eq!(end["stop_reason"]["exit_code"], 0, "{end}");
    tool(&state, "reset", json!({})).await;

    // A target without ASan: both tools refuse.
    tool(&state, "launch", json!({ "binary": "plain" })).await;
    for (name, args) in [
        ("asan_shadow", json!({ "addr": "main" })),
        ("asan_poison", json!({ "addr": "main", "len": 8 })),
    ] {
        let err = call_tool(name, args, &state)
            .await
            .expect_err("refused without ASan");
        assert!(
            format!("{err:#}").contains("needs an AddressSanitizer target"),
            "{name}: {err:#}"
        );
    }
    tool(&state, "reset", json!({})).await;
}

/// #850 item 6: a `no_agent_write` guard over ASan shadow bytes refuses `asan_poison`
/// there (nothing written), and the refusal names `asan_poison`, not `write_memory`;
/// poisoning a granule whose shadow byte is outside the guard goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_poison_is_refused_by_a_guard_over_the_shadow_and_names_itself() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let Some(state) = asan_session("debug-asan-guard").await else {
        return;
    };
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "args": ["shadow"], "env": clear }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let at = format!("uaf.c:{}", fixture_line("/* SHADOW */"));
    tool(&state, "set_breakpoint", json!({ "addr": at })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let s = printed_named(&state, "s").await;
    // The shadow byte of s->b's granule (x86-64 default offset, as the poison result
    // reports it in the test above).
    let shadow = ((s + 8) >> 3) + 0x7fff_8000;
    let fence = tool(
        &state,
        "apply_constraint",
        json!({
            "key": "shadow-fence",
            "text": "Leave s->b's shadow alone",
            "memory": {
                "target_id": format!("pid:{pid}"),
                "addr": shadow,
                "len": 1,
                "rule": "no_agent_write",
            },
        }),
    )
    .await;
    assert!(fence["node_id"].is_string(), "{fence}");

    let err = call_tool(
        "asan_poison",
        json!({ "addr": format!("0x{:x}", s + 8), "len": 8 }),
        &state,
    )
    .await
    .expect_err("asan_poison into a guarded shadow byte must be refused");
    let guarded = err
        .downcast_ref::<crate::debug::GuardedWrite>()
        .unwrap_or_else(|| panic!("not a guarded refusal: {err:#}"));
    assert!(
        guarded.message.starts_with("guarded: asan_poison of "),
        "{}",
        guarded.message
    );
    assert_eq!(guarded.data["tool"], "asan_poison", "{}", guarded.data);
    assert_eq!(guarded.data["key"], "shadow-fence", "{}", guarded.data);
    assert_eq!(
        guarded.data["write"]["addr_hex"],
        format!("0x{shadow:x}"),
        "{}",
        guarded.data
    );
    // Nothing was written: s->b is still addressable.
    let shown = tool(&state, "asan_shadow", json!({ "addr": s, "len": 16 })).await;
    assert_eq!(shown["addressable"], true, "{shown}");
    // A direct write to the same byte is refused as write_memory's.
    let err = call_tool(
        "write_memory",
        json!({ "addr": shadow, "data": "f7" }),
        &state,
    )
    .await
    .expect_err("write_memory into the guard");
    let guarded = err
        .downcast_ref::<crate::debug::GuardedWrite>()
        .unwrap_or_else(|| panic!("not a guarded refusal: {err:#}"));
    assert_eq!(guarded.data["tool"], "write_memory", "{}", guarded.data);
    // s->a's granule has its own shadow byte, outside the guard.
    let ok = tool(
        &state,
        "asan_poison",
        json!({ "addr": format!("0x{s:x}"), "len": 8 }),
    )
    .await;
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["shadow_after"], "f7", "{ok}");
    tool(&state, "reset", json!({})).await;
}

/// #506: `memory_profile: "asan"` sets exactly #473's and #499's ASan options, the
/// caller's keys winning, also with `sanitizer: "off"`, and refuses a non-ASan binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_memory_profile_sets_the_asan_options_and_the_caller_wins() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let Some(state) = asan_session("debug-asan-profile").await else {
        return;
    };
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "uaf", "env": clear, "memory_profile": "asan", "sanitizer": "off" }),
    )
    .await;
    let profile = &launched["profile"];
    assert_eq!(profile["name"], "asan", "{launched}");
    assert_eq!(
        profile["env_applied"],
        json!({
            "ASAN_OPTIONS": "detect_leaks=0:abort_on_error=1:halt_on_error=1",
            "LSAN_OPTIONS": "detect_leaks=0",
        }),
        "{launched}"
    );
    assert_eq!(
        launched["env_defaults"], profile["env_applied"],
        "{launched}"
    );
    // Nothing planted with sanitizer=off, but abort_on_error=1 took effect: SIGABRT
    // instead of ASan's exit code 1.
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    tool(&state, "reset", json!({})).await;

    // The caller's halt_on_error=0 wins; the profile adds only the other keys.
    let launched = tool(
        &state,
        "launch",
        json!({
            "binary": "uaf",
            "env": { "ASAN_OPTIONS": "halt_on_error=0", "LSAN_OPTIONS": "" },
            "memory_profile": ["asan", "deterministic"],
        }),
    )
    .await;
    let profile = &launched["profile"];
    assert_eq!(profile["name"], "deterministic+asan", "{launched}");
    assert_eq!(
        profile["env_applied"]["ASAN_OPTIONS"], "halt_on_error=0:detect_leaks=0:abort_on_error=1",
        "{launched}"
    );
    assert_eq!(profile["env_applied"]["LC_ALL"], "C", "{launched}");
    tool(&state, "reset", json!({})).await;

    // A binary without ASan: refused, naming why.
    let err = call_tool(
        "launch",
        json!({ "binary": "plain", "memory_profile": "asan" }),
        &state,
    )
    .await
    .expect_err("asan profile refused for a non-ASan binary");
    let msg = format!("{err:#}");
    assert!(msg.contains("needs an AddressSanitizer build"), "{msg}");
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
