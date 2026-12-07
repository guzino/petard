// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Go binaries: detection and function breakpoint placement.

use super::*;

// #622: a breakpoint on a Go function's name goes past its stack-check prologue, which a
// goroutine runs again after `morestack` or a preemption there (a second stop for one
// call). `name+0` still stops at the entry itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_function_breakpoint_goes_past_the_stack_check() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-prologue");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/goprologue\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), GO_FIXTURE_MAIN).unwrap();
    let built = std::process::Command::new("go")
        .args(["build", "-gcflags=all=-N -l", "-o", "goprologue", "."])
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
    let state = registered_state(&base, &root).await;
    tool(&state, "launch", json!({ "binary": "goprologue" })).await;
    let entry = tool(&state, "lookup_symbol", json!({ "query": "main.main" })).await["addr"]
        .as_u64()
        .unwrap();
    let exact = tool(&state, "set_breakpoint", json!({ "addr": "main.main+0" })).await;
    assert_eq!(exact["addr"].as_u64(), Some(entry), "{exact}");
    assert!(exact.get("placement").is_none(), "{exact}");
    tool(
        &state,
        "remove_breakpoint",
        json!({ "id": exact["id"].as_u64().unwrap() }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
    let at = bp["addr"].as_u64().unwrap();
    assert!(at > entry && at < entry + 64, "past the prologue: {bp}");
    assert_eq!(bp["function_entry_hex"], format!("0x{entry:x}"), "{bp}");
    assert!(text(&bp["placement"]).contains("stack check"), "{bp}");
    // The instructions skipped are the stack check and its branch to morestack.
    let dis = tool(&state, "disassemble", json!({ "addr": entry, "count": 8 })).await;
    let skipped: Vec<String> = dis["instructions"]
        .as_array()
        .expect("instructions")
        .iter()
        .filter(|i| {
            let hex = text(&i["addr_hex"]).trim_start_matches("0x");
            u64::from_str_radix(hex, 16).is_ok_and(|a| a < at)
        })
        .map(|i| text(&i["text"]).to_string())
        .collect();
    assert!(
        skipped.iter().any(|i| i.contains("r14")),
        "the stack check reads g from r14: {skipped:?}"
    );
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(at), "{stop}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `leaf` has no stack check once optimized (a frameless leaf); `wrap` calls it, so it
/// has one. Prints `3 10`, or what `force_return` made `wrap` return.
const GO_PLACEMENT_MAIN: &str = r#"package main

import "fmt"

//go:noinline
func leaf(x int) int {
	if x > 0 {
		return 1
	}
	return 2
}

//go:noinline
func wrap(x int) int { return leaf(x) * 10 }

func main() {
	fmt.Println(leaf(1)+leaf(-1), wrap(1))
}
"#;

/// Build `GO_PLACEMENT_MAIN` as `bin` in `root` with `flags`.
fn go_build_placement(workspace: &Path, root: &Path, bin: &str, flags: &[&str]) {
    go_build_source(workspace, root, GO_PLACEMENT_MAIN, bin, flags);
}

/// Build the Go program `source` as `bin` in `root` with `flags`.
fn go_build_source(workspace: &Path, root: &Path, source: &str, bin: &str, flags: &[&str]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/goplace\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), source).unwrap();
    let built = std::process::Command::new("go")
        .arg("build")
        .args(flags)
        .args(["-o", bin, "."])
        .current_dir(root)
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
}

// #622: a Go function-name breakpoint moves only past a real stack check. An optimized
// leaf without one stays on its entry and stops on every call (a line-table guess would
// land inside one branch). Past the check the frame is still the entry's, so
// `force_return` pops it exactly (Go has no `.eh_frame`) and its stack slots are
// withheld as in a prologue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_function_breakpoint_placement_keeps_calls_and_force_return() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-placement");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    go_build_placement(&workspace, &root, "goplace-opt", &[]);
    go_build_placement(&workspace, &root, "goplace-dbg", &["-gcflags=all=-N -l"]);
    let state = registered_state(&base, &root).await;

    // Optimized: `leaf` has no check and stays on its entry, hit by every call.
    tool(&state, "launch", json!({ "binary": "goplace-opt" })).await;
    let entry = tool(&state, "lookup_symbol", json!({ "query": "main.leaf" })).await["addr"]
        .as_u64()
        .unwrap();
    let leaf = tool(&state, "set_breakpoint", json!({ "addr": "main.leaf" })).await;
    assert_eq!(leaf["addr"].as_u64(), Some(entry), "{leaf}");
    assert!(leaf.get("placement").is_none(), "{leaf}");
    let wrap = tool(&state, "set_breakpoint", json!({ "addr": "main.wrap" })).await;
    assert!(text(&wrap["placement"]).contains("stack check"), "{wrap}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    let ids: Vec<u64> = hits
        .iter()
        .filter_map(|h| h["stop_reason"]["breakpoint_id"].as_u64())
        .collect();
    let leaf_id = leaf["id"].as_u64().unwrap();
    let wrap_id = wrap["id"].as_u64().unwrap();
    assert_eq!(
        ids.iter().filter(|&&i| i == leaf_id).count(),
        3,
        "leaf(1), leaf(-1) and wrap's leaf(1) each stop: {hits:?}"
    );
    assert_eq!(ids.iter().filter(|&&i| i == wrap_id).count(), 1, "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Unoptimized: stopped right after `wrap`'s check, the frame is the entry's.
    tool(&state, "launch", json!({ "binary": "goplace-dbg" })).await;
    let wrap = tool(&state, "set_breakpoint", json!({ "addr": "main.wrap" })).await;
    let at = wrap["addr"].as_u64().unwrap();
    assert!(text(&wrap["placement"]).contains("stack check"), "{wrap}");
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(at), "{stop}");
    let locals = tool(&state, "frame_locals", json!({})).await;
    assert_eq!(locals["in_prologue"], true, "{locals}");
    let bt = tool(&state, "backtrace", json!({ "max_frames": 4 })).await;
    assert!(bt.to_string().contains("main.main"), "{bt}");
    let popped = tool(&state, "force_return", json!({ "value": 40 })).await;
    assert_eq!(popped["ok"], true, "{popped}");
    assert_eq!(popped["exact"], true, "{popped}");
    assert_eq!(popped["popped"][0]["unwound_by"], "entry", "{popped}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "3 40\n", "{out}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `huge`'s frame is larger than the stack guard, so its stack check is the
/// `mov r12,rsp; sub r12,N; jb` form. Prints `10`, or what `force_return` made it return.
const GO_HUGE_MAIN: &str = r#"package main

import "fmt"

//go:noinline
func huge(n int) int {
	var a [20000]int
	for i := range a {
		a[i] = i + n
	}
	return a[n%20000]
}

func main() {
	fmt.Println(huge(5))
}
"#;

// #631: with `name+0` set too, the int3 on the entry is read back as the original byte
// when the stack check is matched, so at the moved stop the frame is still the entry's:
// the backtrace keeps the caller and `force_return` pops exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_moved_breakpoint_with_entry_breakpoint_keeps_caller_and_force_return() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-entry-and-moved");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    let debug = ["-gcflags=all=-N -l"];
    go_build_source(&workspace, &root, GO_HUGE_MAIN, "gohuge-opt", &[]);
    go_build_source(&workspace, &root, GO_HUGE_MAIN, "gohuge-dbg", &debug);
    let state = registered_state(&base, &root).await;
    for bin in ["gohuge-opt", "gohuge-dbg"] {
        tool(&state, "launch", json!({ "binary": bin })).await;
        let entry = tool(&state, "lookup_symbol", json!({ "query": "main.huge" })).await["addr"]
            .as_u64()
            .unwrap();
        let exact = tool(&state, "set_breakpoint", json!({ "addr": "main.huge+0" })).await;
        assert_eq!(exact["addr"].as_u64(), Some(entry), "{bin}: {exact}");
        let moved = tool(&state, "set_breakpoint", json!({ "addr": "main.huge" })).await;
        let at = moved["addr"].as_u64().unwrap();
        assert!(
            text(&moved["placement"]).contains("stack check"),
            "{bin}: {moved}"
        );
        let first = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            first["stop_reason"]["breakpoint_id"], exact["id"],
            "{bin}: {first}"
        );
        let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], moved["id"],
            "{bin}: {stop}"
        );
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(at), "{bin}: {stop}");
        let bt = tool(&state, "backtrace", json!({ "max_frames": 4 })).await;
        let frames = bt["frames"].as_array().expect("frames");
        assert!(text(&frames[0]).contains("main.huge"), "{bin}: {bt}");
        assert!(text(&frames[1]).contains("main.main"), "{bin}: {bt}");
        let popped = tool(&state, "force_return", json!({ "value": 40 })).await;
        assert_eq!(popped["ok"], true, "{bin}: {popped}");
        assert_eq!(popped["exact"], true, "{bin}: {popped}");
        assert_eq!(
            popped["popped"][0]["unwound_by"], "entry",
            "{bin}: {popped}"
        );
        let (hits, exit) = breakpoints_to_exit(&state).await;
        assert!(hits.is_empty(), "{bin}: {hits:?}");
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{bin}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(out["stdout"]["text"], "40\n", "{bin}: {out}");
    }
    let _ = std::fs::remove_dir_all(&base);
}
