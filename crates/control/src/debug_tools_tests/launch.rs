// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `launch` options, sanitizers, runtime detection, ASLR, compressed DWARF and separate
//! debug files.

use super::*;

const ASAN_LEAK_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
void *keep;
int main(void) {
    keep = malloc(64);
    memset(keep, 1, 64);
    keep = 0; /* leaked */
    printf("done\n");
    return 0;
}
"#;

/// Launch `/bin/sh` printing the sanitizer variables the target sees, run it to exit.
async fn sanitizer_env_seen(state: &Arc<Mutex<AppState>>, env: Value) -> (Value, String) {
    let launched = tool(
        state,
        "launch",
        json!({
            "binary": "/bin/sh",
            "args": ["-c", "echo \"$ASAN_OPTIONS|$LSAN_OPTIONS\""],
            "env": env,
        }),
    )
    .await;
    let exit = cont_to_exit(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(state, "read_output", json!({})).await;
    let seen = text(&out["stdout"]["text"]).trim_end();
    (launched, seen.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_target_runs_to_exit_under_launch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-asan");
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
    // Clear what the test process inherited so the defaults are deterministic.
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });

    // #473: the target sees detect_leaks=0, merged with the caller's options.
    let (launched, seen) = sanitizer_env_seen(&state, clear.clone()).await;
    assert_eq!(seen, "detect_leaks=0|detect_leaks=0");
    assert_eq!(launched["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0");
    assert!(launched.get("warnings").is_none(), "{launched}");
    let (_, seen) = sanitizer_env_seen(
        &state,
        json!({ "ASAN_OPTIONS": "abort_on_error=1", "LSAN_OPTIONS": "" }),
    )
    .await;
    assert_eq!(seen, "abort_on_error=1:detect_leaks=0|detect_leaks=0");
    let (launched, seen) = sanitizer_env_seen(
        &state,
        json!({ "ASAN_OPTIONS": "detect_leaks=1", "LSAN_OPTIONS": "" }),
    )
    .await;
    assert_eq!(seen, "detect_leaks=1|");
    assert_eq!(launched["env_defaults"], json!({}));
    assert!(
        text(&launched["warnings"][0]).contains("LeakSanitizer fails under ptrace"),
        "{launched}"
    );

    std::fs::write(root.join("leak.c"), ASAN_LEAK_FIXTURE).unwrap();
    // -no-pie: GCC 12's libasan crashes or spins at startup in about 1 of 10 PIE runs on
    // kernels with 32-bit mmap ASLR (WSL2 6.6), with or without a tracer. A fixed
    // executable base avoids that, so the test checks the LSan trap and nothing else.
    let built = std::process::Command::new("gcc")
        .args([
            "-fsanitize=address",
            "-g",
            "-no-pie",
            "-o",
            "leak",
            "leak.c",
        ])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    if !built.status.success() {
        eprintln!(
            "skipping ASan part: -fsanitize=address does not link here: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return;
    }
    let launched = tool(&state, "launch", json!({ "binary": "leak", "env": clear })).await;
    // #499 adds its stop options for an ASan binary after #473's default.
    let asan_options = "detect_leaks=0:abort_on_error=1:halt_on_error=1";
    assert_eq!(launched["env_defaults"]["ASAN_OPTIONS"], asan_options);
    let exit = cont_to_exit(&state).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exited", "{exit}");
    assert_eq!(reason["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "done\n", "{out}");
    assert!(!out.to_string().contains("LeakSanitizer"), "{out}");
    // The defaults stay on the IR process node as evidence.
    let app = state.lock().await;
    let pid = launched["pid"].as_i64().unwrap().to_string();
    let node = app
        .session
        .ir
        .nodes
        .values()
        .find(|n| n.props.get("pid").map(|p| p.to_string()) == Some(pid.clone()))
        .expect("process node");
    assert_eq!(
        node.props["env_defaults"]["ASAN_OPTIONS"], asan_options,
        "{:?}",
        node.props
    );
}

/// Go runtime markers defined through `__asm__` labels, with a Go string header for
/// `runtime.buildVersion`.
const GO_FIXTURE: &str = r#"#include <stdio.h>
void go_main(void) __asm__("runtime.main");
void go_main(void) {}
void go_exit(void) __asm__("runtime.goexit");
void go_exit(void) {}
struct gostring { const char *p; long n; };
struct gostring build_version __asm__("runtime.buildVersion") = {"go1.22.4", 8};
int main(void) {
    go_main();
    go_exit();
    printf("%s\n", build_version.p);
    return 0;
}
"#;

const LUA_FIXTURE: &str = r#"void lua_newstate(void) {}
int main(void) {
    lua_newstate();
    return 0;
}
"#;

const LUAJIT_FIXTURE: &str = r#"void lua_newstate(void) {}
void luaJIT_setmode(void) {}
int main(void) {
    lua_newstate();
    luaJIT_setmode();
    return 0;
}
"#;

/// Build `src`, stop at `main` (relocations applied) and return `runtime_info`.
async fn runtime_info_of(name: &str, src: &str) -> Value {
    let (state, _root) = pthread_state(name, "rt", src).await;
    tool(&state, "launch", json!({ "binary": "rt" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    tool(&state, "runtime_info", json!({})).await
}

fn hints(info: &Value) -> Vec<&str> {
    info["hints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_info_detects_go_lua_and_luajit_from_symbols() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let go = runtime_info_of("rt-go", GO_FIXTURE).await;
    assert!(hints(&go).contains(&"go"), "{go}");
    assert!(!hints(&go).contains(&"native_or_unknown"), "{go}");
    assert_eq!(
        go["evidence"]["go"],
        "symbols runtime.main and runtime.goexit"
    );
    assert_eq!(go["go_version"], "go1.22.4", "{go}");

    let lua = runtime_info_of("rt-lua", LUA_FIXTURE).await;
    assert!(hints(&lua).contains(&"lua"), "{lua}");
    assert!(!hints(&lua).contains(&"luajit"), "{lua}");
    assert_eq!(lua["evidence"]["lua"], "symbol lua_newstate");
    assert!(lua.get("go_version").is_none(), "{lua}");

    let luajit = runtime_info_of("rt-luajit", LUAJIT_FIXTURE).await;
    assert!(hints(&luajit).contains(&"luajit"), "{luajit}");
    assert!(!hints(&luajit).contains(&"lua"), "{luajit}");
    assert_eq!(luajit["evidence"]["luajit"], "symbol luaJIT_setmode");

    let plain = runtime_info_of("rt-plain", FIXTURE).await;
    assert_eq!(hints(&plain), ["native_or_unknown"], "{plain}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_binary_launches_and_is_detected() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-binary");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/gofixture\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), GO_FIXTURE_MAIN).unwrap();
    // The `go-stable` profile's flags; `-s -w` strips the symbol table and DWARF.
    let go_build = |out: &str, ldflags: &str| {
        let built = std::process::Command::new("go")
            .args(["build", "-gcflags=all=-N -l", ldflags, "-o", out, "."])
            .current_dir(&root)
            .env("GOCACHE", workspace.join(".gocache"))
            .env("GOPATH", workspace.join(".go"))
            .env("GOTOOLCHAIN", "local")
            .env("GOPROXY", "off")
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "go build: {}",
            String::from_utf8_lossy(&built.stderr)
        );
    };
    go_build("gofixture", "-ldflags=");
    go_build("gofixture-stripped", "-ldflags=-s -w");
    let go_version = String::from_utf8(
        std::process::Command::new("go")
            .args(["env", "GOVERSION"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let state = registered_state(&base, &root).await;

    tool(&state, "launch", json!({ "binary": "gofixture" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(hints(&info), ["go"], "{info}");
    assert_eq!(
        info["evidence"]["go"], "symbols runtime.main and runtime.goexit.abi0",
        "{info}"
    );
    assert_eq!(info["go_version"], go_version.trim(), "{info}");

    // Goroutines, timers and the os/exec child all run under ptrace and seccomp, up to
    // the stop at process exit (#529) and on to the reaped exit, with the breakpoint
    // still armed (#581).
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "squares [0 1 4 9]\n", "{out}");

    // Go calls exit_group from any thread, often not the leader, which then ends first
    // (#570): the exit stop is located from the exiting thread, and the armed int3 is
    // rewritten through a thread that still has the memory.
    for run in 0..20 {
        tool(&state, "launch", json!({ "binary": "gofixture" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
        let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "run {run}: {stop}"
        );
        let exiting = cont(&state).await;
        assert_eq!(
            exiting["stop_reason"]["kind"], "exiting",
            "run {run}: {exiting}"
        );
        assert!(
            exiting["stop_reason"]["location"].is_string(),
            "run {run}: {exiting}"
        );
        let exit = cont(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
    }

    tool(&state, "launch", json!({ "binary": "gofixture-stripped" })).await;
    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(hints(&info), ["go"], "{info}");
    assert_eq!(info["evidence"]["go"], "section .go.buildinfo", "{info}");
    assert_eq!(info["go_version"], go_version.trim(), "{info}");
    let (_, exit) = breakpoints_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let _ = std::fs::remove_dir_all(&base);
}

const ASLR_FIXTURE: &str = r#"#include <stdlib.h>
#include <stdio.h>
__attribute__((noinline)) void ready(void *p) { printf("%p\n", p); }
int main(void) {
    void *p = malloc(64);
    ready(p);
    free(p);
    return 0;
}
"#;

/// Start address of the first mapping whose path satisfies `pick`.
fn map_base(maps: &Value, pick: impl Fn(&str) -> bool) -> Option<u64> {
    maps["maps"]
        .as_array()?
        .iter()
        .find(|m| pick(text(&m["path"])))
        .and_then(|m| m["start"].as_u64())
}

/// Launch the ASLR fixture, stop at `ready` (or at `ready_addr` when given) and
/// return the launch result, the bases of binary/heap/libc/stack and `ready`'s address.
async fn aslr_run(
    state: &Arc<Mutex<AppState>>,
    aslr: bool,
    ready_addr: Option<u64>,
) -> (Value, [Option<u64>; 4], u64) {
    // A fresh breakpoint table: the specs kept by the run before (#438) are not this test's.
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "aslr", "aslr": aslr, "breakpoints": "none" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let persona = std::fs::read_to_string(format!("/proc/{pid}/personality")).unwrap();
    let want = if aslr { "00000000" } else { "00040000" };
    assert_eq!(persona.trim(), want, "{launched}");
    let addr = match ready_addr {
        Some(a) => json!(a),
        None => json!("ready"),
    };
    let bp = tool(state, "set_breakpoint", json!({ "addr": addr })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let maps = tool(state, "maps", json!({})).await;
    let bases = [
        map_base(&maps, |p| p.ends_with("/aslr")),
        map_base(&maps, |p| p == "[heap]"),
        map_base(&maps, |p| p.contains("/libc.so") || p.contains("/libc-")),
        map_base(&maps, |p| p == "[stack]"),
    ];
    assert!(bases.iter().all(Option::is_some), "{maps}");
    tool(state, "reset", json!({})).await;
    (launched, bases, bp["addr"].as_u64().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_without_aslr_gives_stable_addresses() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("aslr", "aslr", ASLR_FIXTURE).await;

    let (first, bases, ready) = aslr_run(&state, false, None).await;
    assert_eq!(first["aslr_disabled"], true, "{first}");
    assert_eq!(first["personality"], "0x40000", "{first}");
    assert!(first.get("aslr_error").is_none(), "{first}");
    assert_eq!(text(&first["auxv_random"]).len(), 32, "{first}");
    assert_eq!(text(&first["env_digest"]).len(), 64, "{first}");
    // Run 2 takes run 1's numeric breakpoint address without re-resolving `ready`.
    let (second, again, _) = aslr_run(&state, false, Some(ready)).await;
    assert_eq!(
        bases, again,
        "binary, heap, libc, stack bases with ASLR off"
    );
    assert_eq!(first["env_digest"], second["env_digest"]);
    {
        let app = state.lock().await;
        let pid = second["pid"].to_string();
        let node = app
            .session
            .ir
            .nodes
            .values()
            .find(|n| n.props.get("pid").map(|p| p.to_string()) == Some(pid.clone()))
            .expect("process node");
        assert_eq!(node.props["aslr_disabled"], true, "{:?}", node.props);
    }

    let mut on = Vec::new();
    for _ in 0..3 {
        let (launched, bases, _) = aslr_run(&state, true, None).await;
        assert_eq!(launched["aslr_disabled"], false, "{launched}");
        assert!(launched.get("aslr_error").is_none(), "{launched}");
        on.push(bases);
    }
    let full_randomization = std::fs::read_to_string("/proc/sys/kernel/randomize_va_space")
        .is_ok_and(|v| v.trim() == "2");
    if full_randomization {
        for (i, name) in ["binary", "heap", "libc", "stack"].iter().enumerate() {
            let distinct: std::collections::HashSet<_> = on.iter().map(|b| b[i]).collect();
            assert!(
                distinct.len() > 1,
                "{name} base did not move with ASLR on: {on:?}"
            );
        }
    }
}

/// Runs `cmd args` in `dir`; false when it fails (a toolchain without that option).
fn try_run(dir: &Path, cmd: &str, args: &[&str]) -> bool {
    std::process::Command::new(cmd)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"))
        .success()
}

/// How `bin`'s `.debug_info` is stored: (section name, compression format).
fn debug_info_storage(bin: &Path) -> (String, object::CompressionFormat) {
    use object::{Object, ObjectSection};
    let data = std::fs::read(bin).unwrap();
    let file = object::File::parse(&*data).unwrap();
    let section = file.section_by_name(".debug_info").expect(".debug_info");
    let format = section.compressed_file_range().unwrap().format;
    (section.name().unwrap().to_string(), format)
}

/// A session over `base/workspace` with its own review store, so no breakpoint or target
/// carries over from an earlier launch.
fn fresh_state(base: &Path, name: &str) -> Arc<Mutex<AppState>> {
    let review = base.join(format!("review-{name}"));
    Arc::new(Mutex::new(AppState::new(base.join("workspace"), review)))
}

/// Launches `bin`, stops in `leaf` and returns what the DWARF tools say there: the
/// `lookup_symbol fixture.c:N` result, the `frame_locals` note and the `type_layout` error.
async fn dwarf_report(base: &Path, root: &Path, bin: &str) -> (Value, String, String) {
    let state = &fresh_state(base, bin);
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let lookup = tool(state, "lookup_symbol", json!({ "query": at })).await;
    tool(state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{bin}: {stop}");
    let locals = tool(state, "frame_locals", json!({})).await;
    assert_eq!(locals["vars"], json!([]), "{bin}: {locals}");
    let layout = call_tool("type_layout", json!({ "type": "pair" }), state).await;
    let layout = format!("{:#}", layout.expect_err("no type_layout without DWARF"));
    tool(state, "stop", json!({})).await;
    (lookup, text(&locals["note"]).to_string(), layout)
}

/// What the agent sees of the fixture's DWARF, without runtime addresses: `fixture.c:N`,
/// the backtrace at that line, the locals of leaf and main, and `struct pair`.
async fn dwarf_view(base: &Path, root: &Path, bin: &str) -> Value {
    let state = &fresh_state(base, bin);
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let found = tool(state, "lookup_symbol", json!({ "query": at })).await;
    let loc = &found["location"];
    tool(state, "set_breakpoint", json!({ "addr": at })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{bin}: {stop}");
    let bt = tool(state, "backtrace", json!({ "detail": true })).await;
    let frames: Vec<&Value> = bt["frames"].as_array().unwrap()[..3]
        .iter()
        .map(|f| &f["label"])
        .collect();
    let rows = |out: &Value, keys: &[&str]| -> Vec<Value> {
        let rows = out["vars"].as_array().or(out["members"].as_array());
        let rows = rows.unwrap_or_else(|| panic!("{bin}: {out}"));
        let row = |r: &Value| keys.iter().map(|k| r[*k].clone()).collect::<Value>();
        rows.iter().map(row).collect()
    };
    let leaf = tool(state, "frame_locals", json!({ "detail": true })).await;
    let main = tool(state, "frame_locals", json!({ "frame": 2, "detail": true })).await;
    let pair = tool(
        state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "detail": true }),
    )
    .await;
    tool(state, "stop", json!({})).await;
    json!({
        "lookup": [loc["symbol"], loc["offset"], loc["line"]],
        "frames": frames,
        // leaf's `p` points into the stack, which moves between runs: no values.
        "leaf": [leaf["function"], rows(&leaf, &["name", "type", "role"])],
        "main": [main["function"], rows(&main, &["name", "type", "role", "value"])],
        "pair": [pair["size"], rows(&pair, &["name", "offset", "type", "value"])],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compressed_dwarf_reads_like_plain_dwarf() {
    // #432: SHF_COMPRESSED (zlib, zstd) and GNU .zdebug_* DWARF give the same lines,
    // locals and types as plain DWARF; a binary without DWARF says so.
    use object::CompressionFormat::{None as Plain, Zlib, Zstandard};
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-compressed-dwarf");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let gcc = |out: &str, gz: &str| {
        let args = [
            "-O0",
            "-g",
            gz,
            "-fno-omit-frame-pointer",
            "-o",
            out,
            "fixture.c",
        ];
        try_run(&root, "gcc", &args)
    };
    let objcopy = |mode: &str, out: &str| try_run(&root, "objcopy", &[mode, "fixture", out]);
    let mut variants = vec![("fixture", ".debug_info", Plain)];
    assert!(gcc("gz_zlib", "-gz=zlib"), "gcc -gz=zlib");
    variants.push(("gz_zlib", ".debug_info", Zlib));
    assert!(objcopy("--compress-debug-sections", "objcopy_zlib"));
    variants.push(("objcopy_zlib", ".debug_info", Zlib));
    if gcc("gz_zstd", "-gz=zstd") {
        variants.push(("gz_zstd", ".debug_info", Zstandard));
    } else {
        eprintln!("skipping gcc -gz=zstd: this gcc cannot write zstd DWARF");
    }
    if objcopy("--compress-debug-sections=zstd", "objcopy_zstd") {
        variants.push(("objcopy_zstd", ".debug_info", Zstandard));
    } else {
        eprintln!("skipping objcopy zstd: this objcopy cannot write zstd DWARF");
    }
    if objcopy("--compress-debug-sections=zlib-gnu", "zdebug") {
        variants.push(("zdebug", ".zdebug_info", Zlib));
    } else {
        eprintln!("skipping .zdebug_*: this objcopy cannot write zlib-gnu");
    }

    let plain = dwarf_view(&base, &root, "fixture").await;
    assert_eq!(plain["lookup"][0], "leaf", "{plain}");
    assert_eq!(plain["lookup"][2], LEAF_LINE, "{plain}");
    assert_eq!(
        plain["main"][1][0],
        json!(["x", "int", "local", "41"]),
        "{plain}"
    );
    assert_eq!(plain["pair"][0], 24, "{plain}");
    for (bin, section, format) in &variants {
        assert_eq!(
            debug_info_storage(&root.join(bin)),
            (section.to_string(), *format),
            "{bin}"
        );
        let view = dwarf_view(&base, &root, bin).await;
        assert_eq!(view, plain, "{bin} reads like plain DWARF");
    }

    // A file:line that resolves nowhere says why instead of returning a bare empty search.
    let cwd = root.display().to_string();
    let state = fresh_state(&base, "missing-line");
    tool(&state, "launch", json!({ "binary": "gz_zlib", "cwd": cwd })).await;
    let missing = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "nosuchfile.c:3" }),
    )
    .await;
    assert_eq!(missing["matches"], json!([]), "{missing}");
    let note = text(&missing["note"]);
    assert!(note.starts_with("no code for nosuchfile.c:3"), "{missing}");
    tool(&state, "stop", json!({})).await;

    // Without usable DWARF every DWARF tool names the cause.
    assert!(objcopy("--strip-debug", "stripped"));
    let (lookup, locals, layout) = dwarf_report(&base, &root, "stripped").await;
    let why = "no .debug_line section (stripped or built without -g)";
    let note = text(&lookup["note"]);
    assert!(note.contains(&format!("/p1/stripped: {why}")), "{lookup}");
    // Libraries without DWARF are counted, not listed (with libc6-dbg installed, glibc's
    // come from its debug files, #433).
    assert!(!note.contains("libc.so"), "{lookup}");
    assert!(!note.contains("ld-linux"), "{lookup}");
    let why = "has no DWARF: no .debug_info section (stripped or built without -g)";
    assert!(locals.contains(&format!("/p1/stripped {why}")), "{locals}");
    assert!(layout.contains(why), "{layout}");

    // .gnu_debuglink to a debug file that is gone: the file it names is said.
    assert!(objcopy("--only-keep-debug", "fixture.debug"));
    let args = [
        "--strip-debug",
        "--add-gnu-debuglink=fixture.debug",
        "fixture",
        "linked",
    ];
    assert!(try_run(&root, "objcopy", &args));
    std::fs::rename(root.join("fixture.debug"), root.join("moved.debug")).unwrap();
    let (lookup, locals, layout) = dwarf_report(&base, &root, "linked").await;
    let why = "its debug info is in `fixture.debug` (.gnu_debuglink), which was not found";
    assert!(text(&lookup["note"]).contains(why), "{lookup}");
    assert!(locals.contains(why), "{locals}");
    assert!(layout.contains(why), "{layout}");

    // Split DWARF: lines stay in the binary, types and variables are in a .dwo.
    for (bin, version) in [("split5", "-gdwarf-5"), ("split4", "-gdwarf-4")] {
        let args = [
            "-O0",
            "-g",
            version,
            "-gsplit-dwarf",
            "-o",
            bin,
            "fixture.c",
        ];
        assert!(try_run(&root, "gcc", &args), "{bin}");
        let (lookup, locals, layout) = dwarf_report(&base, &root, bin).await;
        assert_eq!(lookup["location"]["line"], LEAF_LINE, "{bin}: {lookup}");
        for out in [&locals, &layout] {
            assert!(
                out.contains(&format!("/p1/{bin} uses split DWARF ("))
                    && out.contains(".dwo), which is not supported"),
                "{bin}: {out}"
            );
        }
    }

    // A main binary that cannot be parsed (section headers cut off; it still runs) is
    // named as unreadable rather than silently missing from the note.
    let mut elf = std::fs::read(root.join("fixture")).unwrap();
    let shoff = u64::from_le_bytes(elf[0x28..0x30].try_into().unwrap());
    elf.truncate(shoff as usize);
    std::fs::write(root.join("truncated"), elf).unwrap();
    let perms = std::fs::metadata(root.join("fixture"))
        .unwrap()
        .permissions();
    std::fs::set_permissions(root.join("truncated"), perms).unwrap();
    let state = fresh_state(&base, "truncated");
    tool(
        &state,
        "launch",
        json!({ "binary": "truncated", "cwd": cwd }),
    )
    .await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let lookup = tool(&state, "lookup_symbol", json!({ "query": at })).await;
    let note = text(&lookup["note"]);
    assert!(note.contains("/p1/truncated: unreadable ELF"), "{lookup}");
    tool(&state, "stop", json!({})).await;
}

/// The `debug_info_status` row of `bin`'s main module, read at its launch stop.
async fn main_debug_status(base: &Path, root: &Path, bin: &str) -> Value {
    let state = &fresh_state(base, &format!("{bin}-status"));
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let status = tool(state, "debug_info_status", json!({})).await;
    tool(state, "stop", json!({})).await;
    let main = status["modules"][0].clone();
    assert_eq!(main["main"], true, "{bin}: {status}");
    assert!(
        text(&main["path"]).ends_with(&format!("/p1/{bin}")),
        "{bin}: {status}"
    );
    main
}

/// The GNU build-id of the ELF at `path`, hex.
fn build_id_hex(path: &Path) -> String {
    use object::Object;
    let data = std::fs::read(path).unwrap();
    let file = object::File::parse(&*data).unwrap();
    hex::encode(file.build_id().unwrap().expect("gcc links with --build-id"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn separate_debug_file_by_debuglink_and_build_id() {
    // #433: a binary stripped of its DWARF reads it from a separate debug file, found by
    // .gnu_debuglink or by build-id: lines, backtrace, locals and types as unstripped. A
    // debug file whose CRC32 does not match is rejected, and debug_info_status says so.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-separate-file");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let debug_dir = base.join("debug");
    let _dirs = crate::symbols::debug_file::TestDebugDirs::set(&debug_dir.display().to_string());
    let objcopy = |args: &[&str]| assert!(try_run(&root, "objcopy", args), "objcopy {args:?}");
    objcopy(&["--only-keep-debug", "fixture", "fixture.debug"]);
    objcopy(&[
        "--strip-debug",
        "--add-gnu-debuglink=fixture.debug",
        "fixture",
        "linked",
    ]);
    objcopy(&["--strip-debug", "fixture", "bare"]);
    let plain = dwarf_view(&base, &root, "fixture").await;
    assert_eq!(plain["lookup"][2], LEAF_LINE, "{plain}");
    let status = main_debug_status(&base, &root, "fixture").await;
    assert_eq!(status["debug_source"], "inline", "{status}");

    // .gnu_debuglink: fixture.debug beside the binary.
    assert_eq!(dwarf_view(&base, &root, "linked").await, plain);
    let status = main_debug_status(&base, &root, "linked").await;
    assert_eq!(status["debug_source"], "debuglink", "{status}");
    assert!(
        text(&status["debug_file"]).ends_with("/p1/fixture.debug"),
        "{status}"
    );
    assert_eq!(status["has_lines"], true, "{status}");
    assert_eq!(status["has_types"], true, "{status}");
    assert_eq!(status["note"], Value::Null, "{status}");

    // Build-id, no debuglink: nothing until the debug file is at
    // <debug dir>/.build-id/xx/rest.debug, which the note names.
    let id = build_id_hex(&root.join("bare"));
    assert_eq!(id, build_id_hex(&root.join("fixture.debug")));
    let by_id = debug_dir
        .join(".build-id")
        .join(&id[..2])
        .join(format!("{}.debug", &id[2..]));
    let status = main_debug_status(&base, &root, "bare").await;
    assert_eq!(status["debug_source"], "none", "{status}");
    assert_eq!(status["has_lines"], false, "{status}");
    assert!(
        text(&status["note"]).contains(&by_id.display().to_string()),
        "{status}"
    );
    std::fs::create_dir_all(by_id.parent().unwrap()).unwrap();
    std::fs::copy(root.join("fixture.debug"), &by_id).unwrap();
    assert_eq!(dwarf_view(&base, &root, "bare").await, plain);
    let status = main_debug_status(&base, &root, "bare").await;
    assert_eq!(status["debug_source"], "build-id", "{status}");
    assert_eq!(
        status["debug_file"],
        by_id.display().to_string(),
        "{status}"
    );
    assert_eq!(status["build_id"], id, "{status}");

    // Wrong CRC: fixture.debug changed after it was linked (and no build-id copy).
    std::fs::remove_file(&by_id).unwrap();
    let mut debug = std::fs::read(root.join("fixture.debug")).unwrap();
    debug.push(0);
    std::fs::write(root.join("fixture.debug"), debug).unwrap();
    let status = main_debug_status(&base, &root, "linked").await;
    assert_eq!(status["debug_source"], "none", "{status}");
    assert_eq!(status["has_lines"], false, "{status}");
    let rejected = &status["rejected"][0];
    assert!(
        text(&rejected["path"]).ends_with("/p1/fixture.debug"),
        "{status}"
    );
    assert_eq!(rejected["via"], "debuglink", "{status}");
    let crc = "does not match the";
    assert!(
        text(&rejected["reason"]).starts_with("CRC32 0x")
            && text(&rejected["reason"]).contains(crc),
        "{status}"
    );
    assert!(text(&status["note"]).contains("rejected"), "{status}");
    std::fs::copy(root.join("linked"), root.join("badcrc")).unwrap();
    let (lookup, locals, layout) = dwarf_report(&base, &root, "badcrc").await;
    for out in [text(&lookup["note"]), locals.as_str(), layout.as_str()] {
        assert!(out.contains("CRC32 0x") && out.contains(crc), "{out}");
    }
}

/// Makes a FIFO at `path`.
fn mkfifo(path: &Path) {
    let c = std::ffi::CString::new(path.display().to_string()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(c.as_ptr(), 0o644) },
        0,
        "mkfifo {path:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_file_candidates_that_are_fifos_are_refused_without_blocking() {
    // #862 review: a FIFO (or a symlink to one) where a debug file is looked for is
    // refused, not opened: opening a FIFO with no writer blocks, and would wedge the
    // session for good. A debug file whose CRC matches but whose DWARF is corrupt does
    // not claim types.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-separate-fifo");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let debug_dir = base.join("debug");
    let _dirs = crate::symbols::debug_file::TestDebugDirs::set(&debug_dir.display().to_string());
    let objcopy = |args: &[&str]| assert!(try_run(&root, "objcopy", args), "objcopy {args:?}");
    objcopy(&["--only-keep-debug", "fixture", "fixture.debug"]);
    objcopy(&[
        "--strip-debug",
        "--add-gnu-debuglink=fixture.debug",
        "fixture",
        "linked",
    ]);
    objcopy(&["--strip-debug", "fixture", "bare"]);
    let good = std::fs::read(root.join("fixture.debug")).unwrap();
    let id = build_id_hex(&root.join("bare"));
    let by_id = debug_dir
        .join(".build-id")
        .join(&id[..2])
        .join(format!("{}.debug", &id[2..]));
    std::fs::create_dir_all(by_id.parent().unwrap()).unwrap();
    let fifo = base.join("elsewhere.fifo");
    mkfifo(&fifo);
    std::fs::remove_file(root.join("fixture.debug")).unwrap();
    mkfifo(&root.join("fixture.debug"));
    mkfifo(&by_id);
    let fifos = [root.join("fixture.debug"), by_id.clone(), fifo.clone()];
    // A regression blocks in open(2): fail instead of hanging, freeing the opener.
    let status = |bin: &'static str| {
        let (base, root, fifos) = (base.clone(), root.clone(), fifos.clone());
        async move {
            let call = main_debug_status(&base, &root, bin);
            match tokio::time::timeout(std::time::Duration::from_secs(20), call).await {
                Ok(status) => status,
                Err(_) => {
                    for f in &fifos {
                        let _ = std::fs::OpenOptions::new().read(true).write(true).open(f);
                    }
                    panic!("debug_info_status of {bin} blocked on a FIFO");
                }
            }
        }
    };
    let refused = |status: &Value, via: &str, path: &Path| {
        assert_eq!(status["debug_source"], "none", "{status}");
        let row = status["rejected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"] == path.display().to_string())
            .unwrap_or_else(|| panic!("{path:?} not rejected: {status}"));
        assert_eq!(row["via"], via, "{status}");
        assert!(
            text(&row["reason"]).contains("not a regular file"),
            "{status}"
        );
    };

    // .gnu_debuglink beside the binary, and build-id: each a FIFO.
    refused(
        &status("linked").await,
        "debuglink",
        &root.join("fixture.debug"),
    );
    refused(&status("bare").await, "build-id", &by_id);
    // A symlink to a FIFO at the build-id path.
    std::fs::remove_file(&by_id).unwrap();
    std::os::unix::fs::symlink(&fifo, &by_id).unwrap();
    refused(&status("bare").await, "build-id", &by_id);

    // A regular file again is read: the session was never wedged.
    std::fs::remove_file(&by_id).unwrap();
    std::fs::write(&by_id, &good).unwrap();
    let ok = status("bare").await;
    assert_eq!(ok["debug_source"], "build-id", "{ok}");
    assert_eq!(ok["has_types"], true, "{ok}");

    // Found by build-id but its DWARF is corrupt: present, not claimed as types.
    let mut bad = good.clone();
    let at = {
        use object::{Object, ObjectSection};
        let elf = object::File::parse(&*good).unwrap();
        let s = elf.section_by_name(".debug_info").unwrap();
        s.file_range().unwrap().0 as usize
    };
    bad[at..at + 16].fill(0xff);
    std::fs::remove_file(&by_id).unwrap();
    std::fs::write(&by_id, &bad).unwrap();
    let corrupt = status("bare").await;
    assert_eq!(corrupt["debug_source"], "build-id", "{corrupt}");
    assert_eq!(corrupt["has_types"], false, "{corrupt}");
    assert!(
        text(&corrupt["note"]).contains("debug info present but unreadable"),
        "{corrupt}"
    );
}

/// Frees a small block, so `_int_free` runs once after `main` starts.
const FREE_FIXTURE: &str = r#"#include <stdlib.h>
int main(void) {
    void *volatile p = malloc(64);
    free(p);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn glibc_frames_read_libc6_dbg() {
    // #433: with libc6-dbg in the image, glibc's static functions have names (from its
    // debug file's .symtab) and lines in malloc.c.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-libc-dbg",
        "frees",
        FREE_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "frees" })).await;
    stop_at(&state, json!("main"), false).await;
    let status = tool(&state, "debug_info_status", json!({})).await;
    let libc = status["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| text(&m["path"]).contains("/libc.so"))
        .unwrap_or_else(|| panic!("libc is mapped: {status}"))
        .clone();
    assert_eq!(
        libc["debug_source"], "build-id",
        "glibc's debug file (install libc6-dbg: rebuild the sandbox image): {libc}"
    );
    assert!(
        text(&libc["debug_file"]).starts_with("/usr/lib/debug/.build-id/"),
        "{libc}"
    );
    assert_eq!(libc["has_lines"], true, "{libc}");
    stop_at(&state, json!("_int_free"), false).await;
    let bt = tool(&state, "backtrace", json!({})).await;
    // `#0 0x7ffff7e73840 _int_free (./malloc/malloc.c:4417)`, then `free+0x6f (...)`.
    let frames: Vec<&str> = bt["frames"].as_array().unwrap().iter().map(text).collect();
    assert!(
        frames[0].contains(" _int_free (") && frames[0].contains("malloc/malloc.c:"),
        "{bt}"
    );
    assert!(frames[1].contains("malloc/malloc.c:"), "{bt}");
    assert!(frames.iter().any(|f| f.contains(" main+")), "{bt}");
    // Its types too: the compressed DWARF of glibc's debug file names the parameters.
    let locals = tool(&state, "frame_locals", json!({})).await;
    assert_eq!(locals["function"], "_int_free", "{locals}");
    let vars: Vec<&str> = locals["vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect();
    assert!(
        vars.iter().any(|v| v.starts_with("param av: mstate")),
        "{locals}"
    );
    assert!(
        vars.iter().any(|v| v.starts_with("param p: mchunkptr")),
        "{locals}"
    );
    tool(&state, "stop", json!({})).await;
}

/// Prints `parent` and exits; a child it forked writes a euro sign in two parts, 200 ms
/// and 500 ms later, keeping the stdout pipe open past the parent's exit.
const SPLIT_AFTER_EXIT_FIXTURE: &str = r#"#include <unistd.h>
int main(void) {
    if (fork() == 0) {
        usleep(200000);
        write(1, "\xe2\x82", 2);
        usleep(300000);
        write(1, "\xac\n", 2);
        _exit(0);
    }
    write(1, "parent\n", 7);
    return 0;
}
"#;

/// #664: a character a child of the target splits across two writes after the target
/// exited is held for its rest while the pipe is open, as it is before the exit, not
/// reported as U+FFFD.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_character_a_child_splits_after_the_exit_is_not_garbled() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("split-after-exit", "splitter", SPLIT_AFTER_EXIT_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "splitter" })).await;
    let mut reported = String::new();
    loop {
        let stop = cont(&state).await;
        reported.push_str(text(&stop["stop_reason"]["output"]["stdout"]["text"]));
        if matches!(text(&stop["stop_reason"]["kind"]), "exited" | "signaled") {
            break;
        }
    }
    assert!(!reported.contains('\u{fffd}'), "{reported:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let out = tool(&state, "read_output", json!({})).await;
        if out["stdout"]["closed"] == true {
            assert_eq!(out["stdout"]["text"], "parent\n\u{20ac}\n", "{out}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{out}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `bin` with the root DIE of its last compilation unit corrupted (an abbreviation code
/// no table defines), written to `out` (a copy, so it keeps its mode).
fn corrupt_last_unit_root(bin: &Path, out: &Path) {
    use object::{Object, ObjectSection};
    let mut data = std::fs::read(bin).unwrap();
    let (at, info) = {
        let elf = object::File::parse(&*data).unwrap();
        let s = elf.section_by_name(".debug_info").expect(".debug_info");
        assert_eq!(
            s.compressed_file_range().unwrap().format,
            object::CompressionFormat::None
        );
        (
            s.file_range().unwrap().0 as usize,
            s.data().unwrap().to_vec(),
        )
    };
    let debug_info = gimli::DebugInfo::new(&info, gimli::LittleEndian);
    let mut units = debug_info.units();
    let mut roots = Vec::new();
    while let Some(h) = units.next().unwrap() {
        let start = h.offset().to_debug_info_offset(&h).unwrap().0;
        roots.push(start + h.size_of_header());
    }
    assert!(roots.len() >= 2, "two units: {roots:?}");
    data[at + roots[roots.len() - 1]] = 0x7f;
    std::fs::copy(bin, out).unwrap();
    std::fs::write(out, data).unwrap();
}

/// #873: `has_types` holds only when every unit's root DIE reads, so DWARF corrupt past
/// the first unit is not claimed as types; and the answer is kept while the file is the
/// same, and checked again once it is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_info_status_reads_every_unit_and_keeps_its_answer() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-873-units");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.c"), "int helper(int x) { return x + 1; }\n").unwrap();
    std::fs::write(
        root.join("b.c"),
        "int helper(int);\nint main(void) { return helper(-1); }\n",
    )
    .unwrap();
    assert!(try_run(
        &root,
        "gcc",
        &["-g", "-O0", "-o", "two", "a.c", "b.c"]
    ));
    corrupt_last_unit_root(&root.join("two"), &root.join("bad"));
    // Only DWARF read from a file left alone for a moment is kept (#629): a binary
    // written a few milliseconds before the call is read but not cached.
    std::thread::sleep(std::time::Duration::from_millis(200));

    let bad = main_debug_status(&base, &root, "bad").await;
    assert_eq!(bad["has_types"], false, "a later unit is corrupt: {bad}");
    assert!(
        text(&bad["note"]).contains("debug info present but unreadable"),
        "{bad}"
    );

    // An answer is kept only for a file left alone long enough that its stamps tell its
    // bytes apart (#808): read straight after gcc, it is not.
    crate::symbols::wait_settled(&root.join("two"));
    let good = main_debug_status(&base, &root, "two").await;
    assert_eq!(good["has_types"], true, "{good}");
    let hits = crate::symbols::readable_dwarf_hits();
    let again = main_debug_status(&base, &root, "two").await;
    assert_eq!(again["has_types"], true, "{again}");
    assert!(
        crate::symbols::readable_dwarf_hits() > hits,
        "the second call reuses the first's answer"
    );

    // Replaced by the corrupt build (a binary just run cannot be written in place):
    // its kept answer no longer applies.
    std::fs::copy(root.join("bad"), root.join("two.new")).unwrap();
    std::fs::rename(root.join("two.new"), root.join("two")).unwrap();
    let rewritten = main_debug_status(&base, &root, "two").await;
    assert_eq!(rewritten["has_types"], false, "{rewritten}");
}

/// `debug_info_status` of `bin`'s main binary, then `type_layout` of `pair` and of a type
/// the fixture does not have (its error).
async fn dwz_report(base: &Path, root: &Path, bin: &str) -> (Value, Value, String) {
    let status = main_debug_status(base, root, bin).await;
    let state = &fresh_state(base, &format!("{bin}-types"));
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let pair = call_tool("type_layout", json!({ "type": "pair" }), state).await;
    let pair = pair.unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
    let missing = call_tool("type_layout", json!({ "type": "only_in_shared" }), state).await;
    let missing = format!(
        "{:#}",
        missing.expect_err("the fixture has no only_in_shared")
    );
    tool(state, "stop", json!({})).await;
    (status, pair, missing)
}

/// #873: a dwz-compressed binary, whose `.gnu_debugaltlink` names the shared file dwz
/// moved common DWARF to, shows that file in `debug_info_status`, and a type that is not
/// in the binary is reported as possibly in the shared file, which is not loaded, rather
/// than as missing. dwz is not in the image, so the link is added with objcopy;
/// `dwz_output_names_its_shared_file` runs dwz itself where it is installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dwz_alt_link_is_shown_and_explains_misses() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-873-dwz-link");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let alt = "/usr/lib/debug/.dwz/x86_64-linux-gnu/fixture.debug";
    let mut link = format!("{alt}\0").into_bytes();
    link.extend([0x5a; 20]);
    std::fs::write(root.join("altlink"), link).unwrap();
    let section = ".gnu_debugaltlink=altlink";
    let args = ["--add-section", section, "fixture", "dwzlinked"];
    assert!(try_run(&root, "objcopy", &args));
    let shared = format!("{alt} (build-id {})", "5a".repeat(20));

    let (status, pair, missing) = dwz_report(&base, &root, "dwzlinked").await;
    assert_eq!(status["dwz_alt"], json!(shared), "{status}");
    assert_eq!(status["has_types"], true, "{status}");
    let note = text(&status["note"]);
    assert!(
        note.contains(&format!(
            "dwz-compressed: types and names moved to the shared file {shared}"
        )),
        "{status}"
    );
    // What the binary holds itself still reads.
    assert_eq!(pair["size"], 24, "{pair}");
    assert!(
        missing.contains("/p1/dwzlinked uses dwz, which is not supported")
            && missing.contains(&format!("shared file {shared} (.gnu_debugaltlink)")),
        "{missing}"
    );

    // The same binary without the link: no dwz field, note or wording.
    let (status, pair, missing) = dwz_report(&base, &root, "fixture").await;
    assert_eq!(status["dwz_alt"], Value::Null, "{status}");
    assert!(
        !text(&status["note"]).contains("dwz-compressed"),
        "{status}"
    );
    assert_eq!(pair["size"], 24, "{pair}");
    assert!(
        missing.starts_with("no struct, union or typedef `only_in_shared`")
            && !missing.contains("uses dwz"),
        "{missing}"
    );
}

/// #873: real dwz output (`dwz -m` over two copies of the fixture moves their common
/// DWARF to a shared file, referenced with `DW_FORM_GNU_ref_alt` / `DW_FORM_GNU_strp_alt`)
/// reads, names its shared file, and what moved there is reported as not loaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dwz, which the test image does not install and the test does not \
            download; run with --ignored where dwz is on PATH"]
async fn dwz_output_names_its_shared_file() {
    let have_dwz = std::process::Command::new("dwz")
        .arg("--version")
        .output()
        .is_ok();
    if !have_dwz {
        eprintln!("skipping: dwz is not installed");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-873-dwz");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    for copy in ["one", "two"] {
        std::fs::copy(root.join("fixture"), root.join(copy)).unwrap();
    }
    let common = root.join("common.debug").display().to_string();
    let args = ["-m", "common.debug", "-M", &common, "one", "two"];
    assert!(try_run(&root, "dwz", &args), "dwz -m");

    let (status, pair, missing) = dwz_report(&base, &root, "one").await;
    assert!(
        text(&status["dwz_alt"]).starts_with(&format!("{common} (build-id ")),
        "{status}"
    );
    assert!(text(&status["note"]).contains("dwz-compressed"), "{status}");
    // `struct pair` is common to both copies, so dwz may have moved it.
    assert!(
        pair["size"] == 24 || text(&pair["error"]).contains("/p1/one uses dwz"),
        "{pair}"
    );
    assert!(missing.contains("/p1/one uses dwz"), "{missing}");
}

/// #873: glibc's debug file (libc6-dbg) is decompressed for the readability check once;
/// a second `debug_info_status` reuses the answer and is much faster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_info_status_keeps_glibc_readability() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-873-libc",
        "frees",
        FREE_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "frees" })).await;
    stop_at(&state, json!("main"), false).await;
    let libc_row = |status: &Value| {
        status["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| text(&m["path"]).contains("/libc.so"))
            .unwrap_or_else(|| panic!("libc is mapped: {status}"))
            .clone()
    };
    let started = std::time::Instant::now();
    let first = tool(&state, "debug_info_status", json!({})).await;
    let first_took = started.elapsed();
    let libc = libc_row(&first);
    if libc["debug_source"] != "build-id" {
        eprintln!("no libc6-dbg in this image: skipped ({libc})");
        return;
    }
    assert_eq!(libc["has_types"], true, "{libc}");
    let hits = crate::symbols::readable_dwarf_hits();
    let started = std::time::Instant::now();
    let second = tool(&state, "debug_info_status", json!({})).await;
    let second_took = started.elapsed();
    eprintln!("873 debug_info_status: first {first_took:?}, second {second_took:?}");
    assert_eq!(libc_row(&second), libc, "the same answer");
    assert!(
        crate::symbols::readable_dwarf_hits() > hits,
        "the second call reuses the readability answer"
    );
    assert!(
        second_took * 3 < first_took + std::time::Duration::from_millis(30),
        "the second call is much faster: {first_took:?} then {second_took:?}"
    );
    tool(&state, "stop", json!({})).await;
}

/// Sends itself SIGUSR1 with a raw `kill` syscall, so the stop's pc is in `main`.
const SELF_SIGNAL_FIXTURE: &str = r#"#include <signal.h>
#include <unistd.h>
int main(void) {
    long pid = getpid(), r;
    __asm__ volatile("syscall" : "=a"(r) : "0"(62L), "D"(pid), "S"((long)SIGUSR1)
                     : "rcx", "r11", "memory");
    return (int)r;
}
"#;

/// #892: a stop report does not wait for a separate debug file's line table (glibc's
/// takes ~225 ms): while it is still being read, the stop's location has the symbol
/// only, and the table is read on a worker thread for what comes next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The hold is meant to stay held across the awaits: it is what keeps the read going.
#[allow(clippy::await_holding_lock)]
async fn a_stop_report_does_not_wait_for_a_debug_files_line_table() {
    use std::time::Duration;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-892-lines");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("sig.c"), SELF_SIGNAL_FIXTURE).unwrap();
    assert!(try_run(&root, "gcc", &["-g", "-O0", "-o", "full", "sig.c"]));
    let objcopy = |args: &[&str]| assert!(try_run(&root, "objcopy", args), "objcopy {args:?}");
    objcopy(&["--only-keep-debug", "full", "sig.debug"]);
    objcopy(&[
        "--strip-debug",
        "--add-gnu-debuglink=sig.debug",
        "full",
        "linked",
    ]);
    let state = &fresh_state(&base, "linked");
    let cwd = root.display().to_string();

    let hold = crate::symbols::LINE_TABLE_HOLD.lock().unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(10), async {
        tool(state, "launch", json!({ "binary": "linked", "cwd": cwd })).await;
        cont(state).await
    })
    .await;
    drop(hold);
    let stop = stopped.expect("the stop report waited for the debug file's line table");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let location = text(&stop["stop_reason"]["location"]).to_string();
    assert!(location.starts_with("main+"), "{stop}");
    assert!(!location.contains("sig.c"), "no line yet: {stop}");

    // Read meanwhile: the frame has its line now.
    let bt = tool(state, "backtrace", json!({})).await;
    assert!(text(&bt["frames"][0]).contains("sig.c:"), "{bt}");
    tool(state, "stop", json!({})).await;
}

/// The `faults` events on the IR process nodes (#504).
async fn ir_faults(state: &Arc<Mutex<AppState>>) -> Vec<Value> {
    let app = state.lock().await;
    app.session
        .ir
        .nodes
        .values()
        .filter_map(|n| n.props.get("faults").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect()
}

/// #892: a fault stopped while its debug file's line table is still being read keeps
/// its line as evidence: the stop reply has the symbol only, and the IR fault record
/// gets the line once the table is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The hold is meant to stay held across the awaits: it is what keeps the read going.
#[allow(clippy::await_holding_lock)]
async fn a_fault_record_gets_its_line_once_the_line_table_is_read() {
    use std::time::Duration;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-892-fault-lines");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("segv.c"),
        "int main(void) {\n    volatile int *p = 0;\n    *p = 1;\n    return 0;\n}\n",
    )
    .unwrap();
    assert!(try_run(
        &root,
        "gcc",
        &["-g", "-O0", "-o", "full", "segv.c"]
    ));
    let objcopy = |args: &[&str]| assert!(try_run(&root, "objcopy", args), "objcopy {args:?}");
    objcopy(&["--only-keep-debug", "full", "segv.debug"]);
    objcopy(&[
        "--strip-debug",
        "--add-gnu-debuglink=segv.debug",
        "full",
        "linked",
    ]);
    let state = &fresh_state(&base, "linked");
    let cwd = root.display().to_string();

    let hold = crate::symbols::LINE_TABLE_HOLD.lock().unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(10), async {
        tool(state, "launch", json!({ "binary": "linked", "cwd": cwd })).await;
        cont(state).await
    })
    .await;
    drop(hold);
    let stop = stopped.expect("the stop report waited for the debug file's line table");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let location = text(&stop["stop_reason"]["location"]).to_string();
    assert!(location.starts_with("main+"), "{stop}");
    assert!(!location.contains("segv.c"), "no line yet: {stop}");
    let faults = ir_faults(state).await;
    assert_eq!(faults.len(), 1, "{faults:?}");
    assert_eq!(faults[0]["location"], json!(location), "{faults:?}");

    // The next call after the table is read fills the line in.
    let bt = tool(state, "backtrace", json!({})).await;
    assert!(text(&bt["frames"][0]).contains("segv.c:3"), "{bt}");
    let faults = ir_faults(state).await;
    assert_eq!(faults.len(), 1, "{faults:?}");
    assert!(
        text(&faults[0]["location"]).contains("segv.c:3"),
        "the IR fault record has its line: {faults:?}"
    );
    tool(state, "stop", json!({})).await;
}

/// A program that writes through NULL, built with its DWARF in a separate debug file
/// (`.gnu_debuglink`), in `name`'s scratch: its state, and its directory for `cwd`.
fn segv_with_debug_file(name: &str) -> (Arc<Mutex<AppState>>, String) {
    let base = scratch(name);
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("segv.c"),
        "int main(void) {\n    volatile int *p = 0;\n    *p = 1;\n    return 0;\n}\n",
    )
    .unwrap();
    assert!(try_run(
        &root,
        "gcc",
        &["-g", "-O0", "-o", "full", "segv.c"]
    ));
    let objcopy = |args: &[&str]| assert!(try_run(&root, "objcopy", args), "objcopy {args:?}");
    objcopy(&["--only-keep-debug", "full", "segv.debug"]);
    objcopy(&[
        "--strip-debug",
        "--add-gnu-debuglink=segv.debug",
        "full",
        "linked",
    ]);
    (fresh_state(&base, "linked"), root.display().to_string())
}

/// Holds every separate debug file's line table unread (`LINE_TABLE_HOLD`) on a thread
/// of its own: from when this returns until `hold_ms` after the returned sender is
/// sent to (or dropped). The calls in between run while it is held, without the test
/// holding a lock across them.
fn hold_lines(hold_ms: u64) -> std::sync::mpsc::Sender<()> {
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let hold = crate::symbols::LINE_TABLE_HOLD.lock();
        let _ = held_tx.send(());
        let _ = go_rx.recv();
        std::thread::sleep(std::time::Duration::from_millis(hold_ms));
        drop(hold);
    });
    held_rx.recv().expect("the line tables are held");
    go_tx
}

/// Launch the `segv_with_debug_file` program and continue to its fault, its line table
/// held unread (`hold_lines`): the pid and the fault stop, its location without a line.
async fn fault_with_lines_held(state: &Arc<Mutex<AppState>>, launch: Value) -> (i64, Value) {
    use std::time::Duration;
    let stopped = tokio::time::timeout(Duration::from_secs(10), async {
        let launched = tool(state, "launch", launch).await;
        (launched["pid"].as_i64().unwrap(), cont(state).await)
    })
    .await;
    let (pid, stop) = stopped.expect("the stop report waited for the debug file's line table");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let location = text(&stop["stop_reason"]["location"]).to_string();
    assert!(location.starts_with("main+"), "{stop}");
    assert!(!location.contains("segv.c"), "no line yet: {stop}");
    (pid, stop)
}

/// #892 (#895 testing): a fault that kills the process still gets its line in the IR:
/// the target's pending lines are read, waiting, before its slot goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_that_kills_the_process_gets_its_line() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, cwd) = segv_with_debug_file("debug-892-fault-exit");
    let state = &state;
    let launch = json!({ "binary": "linked", "cwd": cwd, "stop_at_exit": "never" });
    let release = hold_lines(500);
    let (_, stop) = fault_with_lines_held(state, launch).await;
    let location = text(&stop["stop_reason"]["location"]).to_string();
    // The table is still unread when the process dies; its line is read then.
    release.send(()).unwrap();
    let died = cont(state).await;
    assert_eq!(died["stop_reason"]["kind"], "signaled", "{died}");
    let faults = ir_faults(state).await;
    assert_eq!(faults.len(), 1, "{faults:?}");
    let filled = text(&faults[0]["location"]);
    assert!(
        filled.starts_with(&format!("{location} (")) && filled.ends_with("segv.c:3)"),
        "the IR fault record has its line: {faults:?}"
    );
}

/// #892 (#895 testing): a pending fault line is read with its own target's module,
/// never the active one's: with another target active, the fault's location is kept,
/// and gets its line, not null.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_line_is_filled_from_its_own_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, cwd) = segv_with_debug_file("debug-892-fault-other");
    let state = &state;
    let launch = json!({ "binary": "linked", "cwd": cwd });
    let release = hold_lines(1000);
    let (a_pid, a) = fault_with_lines_held(state, launch).await;
    let location = text(&a["stop_reason"]["location"]).to_string();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    // Attached while A's table is still unread: the fill at the end of the call runs
    // with the second target active.
    release.send(()).unwrap();
    let attached = call_tool("attach", json!({ "pid": child.id() }), state).await;
    let checked = async {
        attached.expect("attach the second target");
        let faults = ir_faults(state).await;
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert!(
            text(&faults[0]["location"]).starts_with(&location),
            "kept, never replaced: {faults:?}"
        );
        // The line table is read (backtrace waits for it), then filled at the end of
        // a call while the other target is active.
        tool(state, "select_target", json!({ "pid": a_pid })).await;
        let bt = tool(state, "backtrace", json!({})).await;
        assert!(text(&bt["frames"][0]).contains("segv.c:3"), "{bt}");
        tool(state, "select_target", json!({ "pid": child.id() })).await;
        let faults = ir_faults(state).await;
        let filled = text(&faults[0]["location"]);
        assert!(
            filled.starts_with(&format!("{location} (")) && filled.ends_with("segv.c:3)"),
            "the IR fault record has its line: {faults:?}"
        );
    };
    checked.await;
    let _ = call_tool("reset", json!({}), state).await;
    let _ = child.kill();
    let _ = child.wait();
}
