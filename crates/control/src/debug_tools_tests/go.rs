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

/// `touch` takes a pointer to a struct of the fixture's own; `pt` is a global of it. Go's
/// linker gives member and parameter types as `DW_FORM_ref_addr` references into the
/// unit holding the types.
const GO_TYPES_MAIN: &str = r#"package main

import "fmt"

type Point struct {
	X    int64
	Y    int32
	Next *Point
	Name string
}

var pt = Point{X: 7, Y: -3, Name: "pt"}

//go:noinline
func touch(p *Point) int64 { return p.X + int64(p.Y) }

func main() {
	fmt.Println(touch(&pt))
}
"#;

// #442: Go's member and parameter types are `DW_FORM_ref_addr` references into another
// unit. `type_layout` names them, sizes them and reads their values (`runtime.g` of the
// main goroutine, at r14, has `goid` 1), and `frame_locals` names a pointer parameter's
// pointee instead of `void *`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_type_layout_and_frame_locals_follow_cross_unit_types() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-cross-unit-types");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    let debug = ["-gcflags=all=-N -l", "-ldflags=-compressdwarf=false"];
    go_build_source(&workspace, &root, GO_TYPES_MAIN, "gotypes", &debug);
    let state = registered_state(&base, &root).await;
    tool(&state, "launch", json!({ "binary": "gotypes" })).await;
    let member = |layout: &Value, name: &str| {
        layout["members"]
            .as_array()
            .unwrap_or_else(|| panic!("no members: {layout}"))
            .iter()
            .find(|m| m["name"] == name)
            .unwrap_or_else(|| panic!("no member {name}: {layout}"))
            .clone()
    };

    // A struct of the fixture's own, read from the global `pt`.
    let pt = tool(&state, "lookup_symbol", json!({ "query": "main.pt" })).await["addr"]
        .as_u64()
        .expect("main.pt");
    let layout = tool(
        &state,
        "type_layout",
        json!({ "type": "main.Point", "addr": pt, "detail": true }),
    )
    .await;
    for (name, ty, offset, size) in [
        ("X", "int64", 0, 8),
        ("Y", "int32", 8, 4),
        ("Next", "main.Point *", 16, 8),
        ("Name", "struct string", 24, 16),
    ] {
        let m = member(&layout, name);
        assert_eq!(m["type"], ty, "{name}: {layout}");
        assert_eq!(m["offset"], offset, "{name}: {layout}");
        assert_eq!(m["size"], size, "{name}: {layout}");
    }
    assert_eq!(member(&layout, "X")["value"], 7, "{layout}");
    assert_eq!(member(&layout, "Y")["value"], -3, "{layout}");
    assert_eq!(member(&layout, "Next")["value"], "0x0", "{layout}");
    assert_eq!(member(&layout, "X")["kind"], "signed", "{layout}");
    assert_eq!(member(&layout, "Next")["kind"], "pointer", "{layout}");

    // `runtime.g` of the main goroutine, which Go's register ABI keeps in r14.
    let stop = stop_at(&state, json!("main.touch"), false).await;
    let g = tool(&state, "get_regs", json!({})).await["regs"]["r14"]
        .as_u64()
        .unwrap_or_else(|| panic!("r14: {stop}"));
    let runtime_g = tool(
        &state,
        "type_layout",
        json!({
            "type": "runtime.g",
            "addr": g,
            "fields": ["goid", "atomicstatus", "stack"],
            "detail": true,
        }),
    )
    .await;
    let goid = member(&runtime_g, "goid");
    assert_eq!(goid["type"], "uint64", "{runtime_g}");
    assert_eq!(goid["kind"], "unsigned", "{runtime_g}");
    assert_eq!(goid["size"], 8, "{runtime_g}");
    assert_eq!(goid["value"], 1, "{runtime_g}");
    let status = member(&runtime_g, "atomicstatus");
    assert!(
        text(&status["type"]).ends_with("atomic.Uint32"),
        "{runtime_g}"
    );
    assert_eq!(status["size"], 4, "{runtime_g}");
    let stack = member(&runtime_g, "stack");
    assert_eq!(stack["type"], "runtime.stack", "{runtime_g}");
    assert_eq!(stack["size"], 16, "{runtime_g}");
    // No member of `runtime.g` is left without a type or size.
    let all = tool(
        &state,
        "type_layout",
        json!({ "type": "runtime.g", "detail": true }),
    )
    .await;
    let unknown: Vec<&Value> = all["members"]
        .as_array()
        .unwrap_or_else(|| panic!("no members: {all}"))
        .iter()
        .filter(|m| m["type"] == "?" || m["size"].is_null())
        .collect();
    assert!(unknown.is_empty(), "{unknown:?}");

    // The pointer parameter names its pointee.
    let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
    let p = locals["vars"]
        .as_array()
        .unwrap_or_else(|| panic!("no vars: {locals}"))
        .iter()
        .find(|v| v["name"] == "p")
        .unwrap_or_else(|| panic!("no p: {locals}"))
        .clone();
    assert_eq!(p["type"], "main.Point *", "{locals}");
    assert_eq!(p["size"], 8, "{locals}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let _ = std::fs::remove_dir_all(&base);
}

const GO_NEST_MAIN: &str = r#"package main

import "os"

//go:noinline
func inner(x int) int {
	s := 0
	for i := 0; i < x; i++ {
		s += i
	}
	return s
}

//go:noinline
func mid(x int) int { return inner(x)*2 + 1 }

//go:noinline
func outer(x int) int { return mid(x) + 100 }

func main() { os.Exit(outer(5) % 256) }
"#;

// #902: a Go function has no CFI and opens with its stack check, then `push rbp; mov
// rbp,rsp`: past that its frame-pointer unwind is its own, so `step_out` (chained, and
// `frame: 1`) leaves Go frames as before the frame-pointer check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_frames_past_the_prologue_step_out() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-902-go-step-out");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/gonest\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), GO_NEST_MAIN).unwrap();
    let built = std::process::Command::new("go")
        .args(["build", "-gcflags=all=-N -l", "-o", "gonest", "."])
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
    let launch = || async {
        tool(
            &state,
            "launch",
            json!({ "binary": "gonest", "breakpoints": "none" }),
        )
        .await;
        stop_at(&state, json!("main.inner"), false).await;
    };

    launch().await;
    let bt = tool(
        &state,
        "backtrace",
        json!({ "detail": true, "max_frames": 6 }),
    )
    .await;
    let frames = bt["frames"].as_array().unwrap();
    assert!(frames.len() >= 3, "{bt}");
    assert!(
        frames[1]["label"]
            .as_str()
            .unwrap_or("")
            .starts_with("main.mid"),
        "{bt}"
    );
    assert!(
        frames[2]["label"]
            .as_str()
            .unwrap_or("")
            .starts_with("main.outer"),
        "{bt}"
    );
    assert_eq!(frames[2]["unwound_by"], "frame_pointer", "{bt}");

    // Chained: inner -> mid -> outer.
    for want in [&frames[1], &frames[2]] {
        let out = tool(&state, "step_out", json!({})).await;
        assert_eq!(out["operation"]["completed"], true, "{out}");
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"], want["pc"], "{regs}");
    }
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 121, "{end}");

    // Straight out of mid from inner.
    launch().await;
    let out = tool(&state, "step_out", json!({ "frame": 1 })).await;
    assert_eq!(out["operation"]["completed"], true, "{out}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"], frames[2]["pc"], "{regs}");
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 121, "{end}");
    tool(&state, "reset", json!({})).await;
    let _ = std::fs::remove_dir_all(&base);
}
