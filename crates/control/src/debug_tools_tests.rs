// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Symbol-aware debugger tools against a small PIE C fixture: launch in the project
//! root with captured output, symbol and file:line addresses, backtrace, and a data
//! watchpoint. Needs gcc and ptrace (run inside the Docker test container).

use crate::mcp::{call_tool, AppState};
use crate::review::test_support::scratch;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

const FIXTURE: &str = r#"#include <stdio.h>
int counter;
__attribute__((noinline)) void leaf(int *p) {
    *p += 1;
}
__attribute__((noinline)) void middle(int *p) {
    leaf(p);
}
int main(void) {
    int x = 41;
    middle(&x);
    counter = x;
    printf("counter=%d\n", counter);
    fprintf(stderr, "done\n");
    return 3;
}
struct pair {
    int a;
    long b;
    unsigned char c[3];
} g_pair = {1, 2, {3, 4, 5}};
typedef int my_pid;
enum mood { SAD = -2, OK = 0 };
struct quals {
    long long int ll;
    const int ci;
    volatile int vi;
    const double cd;
    my_pid pid;
    enum mood m;
    union { int u_i; float u_f; } u;
} g_quals = {-6, -11, -12, 1.5, -7, SAD, {5}};
"#;
/// Line of `*p += 1;` in `FIXTURE`.
const LEAF_LINE: u32 = 4;

fn build_fixture(root: &Path) {
    std::fs::write(root.join("fixture.c"), FIXTURE).unwrap();
    // Default Debian gcc output is PIE, which is what the PIE-base math must handle.
    let status = std::process::Command::new("gcc")
        .args([
            "-O0",
            "-g",
            "-fno-omit-frame-pointer",
            "-o",
            "fixture",
            "fixture.c",
        ])
        .current_dir(root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "fixture build failed");
}

async fn tool(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> Value {
    call_tool(name, args.clone(), state)
        .await
        .unwrap_or_else(|e| panic!("{name} {args}: {e:#}"))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symbols_backtrace_watchpoint_and_output_on_a_pie_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-tools");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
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

    // #300: a relative binary resolves against the project root, which is the cwd.
    let launched = tool(&state, "launch", json!({ "binary": "fixture" })).await;
    assert_eq!(text(&launched["cwd"]), root.display().to_string());
    assert!(text(&launched["binary"]).ends_with("/p1/fixture"));

    // #297: names, file:line and symbol+off resolve with the PIE base applied.
    let leaf = tool(&state, "lookup_symbol", json!({ "query": "leaf" })).await;
    let leaf_addr = leaf["addr"].as_u64().unwrap();
    assert!(leaf_addr > 0x5000_0000_0000, "PIE runtime address: {leaf}");
    assert_eq!(text(&leaf["location"]["symbol"]), "leaf");
    let plus = tool(&state, "lookup_symbol", json!({ "query": "leaf+0x4" })).await;
    assert_eq!(plus["addr"].as_u64(), Some(leaf_addr + 4));
    let search = tool(&state, "lookup_symbol", json!({ "query": "midd" })).await;
    assert_eq!(text(&search["matches"][0]["name"]), "middle");

    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("fixture.c:{LEAF_LINE}") }),
    )
    .await;
    let label = text(&bp["location"]);
    assert!(label.starts_with("leaf+"), "{bp}");
    assert!(label.ends_with(&format!("fixture.c:{LEAF_LINE})")), "{bp}");

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("leaf+"),
        "{stop}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    assert!(text(&regs["pc_location"]).starts_with("leaf+"), "{regs}");

    // #298: leaf <- middle <- main, symbolized.
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let symbols: Vec<&str> = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    assert!(
        symbols.starts_with(&["leaf", "middle", "main"]),
        "{symbols:?} / {bt}"
    );
    assert_eq!(bt["frames"][1]["line"], 7, "{bt}");
    // #310: the default is one compact line per frame.
    let compact = tool(&state, "backtrace", json!({})).await;
    let lines: Vec<&str> = compact["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().expect("compact frames are strings"))
        .collect();
    assert!(
        lines[0].starts_with("#0 0x") && lines[0].contains(" leaf"),
        "{compact}"
    );
    assert!(
        lines[1].starts_with("#1 0x") && lines[1].contains("fixture.c:7)"),
        "{compact}"
    );

    // #299: a write watchpoint on a global reports old/new bytes and the writer.
    let id = bp["id"].as_u64().unwrap();
    tool(&state, "remove_breakpoint", json!({ "id": id })).await;
    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "counter", "kind": "watch_write", "len": 4 }),
    )
    .await;
    assert_eq!(watch["kind"], "watch_write");
    assert_eq!(watch["current_hex"], "00000000");
    let hit = tool(&state, "continue", json!({})).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "watchpoint", "{hit}");
    assert_eq!(reason["watch"]["old_hex"], "00000000", "{hit}");
    assert_eq!(reason["watch"]["new_hex"], "2a000000", "{hit}");
    assert_eq!(reason["watch"]["changed"], true);
    assert!(
        text(&reason["watch"]["pc_after_location"]).starts_with("main+"),
        "{hit}"
    );
    assert!(
        text(&reason["watch"]["addr_location"]).starts_with("counter"),
        "{hit}"
    );
    let bad = call_tool(
        "set_breakpoint",
        json!({ "addr": "counter+1", "kind": "watch_write", "len": 4 }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("aligned"));

    // #300: stdout and stderr are captured and reported on exit.
    let exit = tool(&state, "continue", json!({})).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exited", "{exit}");
    assert_eq!(reason["exit_code"], 3);
    assert_eq!(reason["output"]["stdout"]["text"], "counter=42\n", "{exit}");
    assert_eq!(reason["output"]["stderr"]["text"], "done\n", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "counter=42\n");
    assert_eq!(out["live"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_cwd_is_relative_to_the_project_root() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-cwd");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(root.join("sub")).unwrap();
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
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "/bin/sh", "args": ["-c", "pwd; echo oops >&2"], "cwd": "sub" }),
    )
    .await;
    assert_eq!(
        text(&launched["cwd"]),
        root.join("sub").display().to_string()
    );
    let exit = tool(&state, "continue", json!({})).await;
    let out = &exit["stop_reason"]["output"];
    assert_eq!(
        text(&out["stdout"]["text"]).trim_end(),
        root.join("sub").display().to_string()
    );
    assert_eq!(out["stderr"]["text"], "oops\n");
    let missing = call_tool("launch", json!({ "binary": "nope" }), &state).await;
    assert!(missing
        .unwrap_err()
        .to_string()
        .contains("relative paths resolve against"));
}

const THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
int shared;
__attribute__((noinline)) void bump(int id) {
    shared += id;
}
void *worker(void *arg) {
    bump((int)(long)arg);
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (long i = 1; i <= 2; i++) pthread_create(&t[i - 1], NULL, worker, (void *)i);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("shared=%d\n", shared);
    return 0;
}
"#;

/// Two workers spinning on a noinline `tick` until the debugger sets `go`; both reach
/// user space (`ready == 2`) before either calls `tick`.
const SPIN_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int go;
volatile int ready;
volatile long ticks;
__attribute__((noinline)) void tick(void) {
    ticks++;
}
void *spinner(void *arg) {
    (void)arg;
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    while (ready < 2) {
    }
    while (!go) tick();
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, spinner, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("done\n");
    return 0;
}
"#;

async fn threads_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    pthread_state(name, "threads", THREADS_FIXTURE).await
}

/// Build `src` as `<bin>` (gcc -pthread) in a fresh project root registered as `p1`.
async fn pthread_state(
    name: &str,
    bin: &str,
    src: &str,
) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let base = scratch(name);
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let file = format!("{bin}.c");
    std::fs::write(root.join(&file), src).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-pthread", "-o", bin, &file])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "{bin} fixture build failed");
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
    (state, root)
}

/// `continue` with a deadline: a hang here is the bug (#312), not a slow test.
async fn cont(state: &Arc<Mutex<AppState>>) -> Value {
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(state, "continue", json!({})),
    )
    .await
    .expect("continue returned (multi-threaded target must not wedge control)")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_and_steps_in_worker_threads_then_clean_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-threads-bp").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;

    let mut tids = Vec::new();
    for hit in 0..2 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "hit {hit}: {stop}");
        let tid = reason["tid"].as_i64().unwrap();
        assert_ne!(tid, pid, "bump runs in a worker thread: {stop}");
        assert!(reason["threads"].as_u64().unwrap_or(1) >= 2, "{stop}");
        assert!(text(&reason["location"]).starts_with("bump"), "{stop}");
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["tid"].as_i64(), Some(tid));
        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let syms: Vec<&str> = bt["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["symbol"].as_str())
            .collect();
        assert!(syms.starts_with(&["bump", "worker"]), "{syms:?}");
        let threads = tool(&state, "list_threads", json!({})).await;
        assert_eq!(threads["current_tid"].as_i64(), Some(tid), "{threads}");
        if hit == 0 {
            // Stepping moves only the current thread.
            let step = tool(&state, "step", json!({})).await;
            assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(tid), "{step}");
        }
        tids.push(tid);
    }
    assert_ne!(tids[0], tids[1], "each worker hit the breakpoint once");

    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0);
    assert_eq!(
        exit["stop_reason"]["output"]["stdout"]["text"],
        "shared=3\n"
    );
}

/// pc of every traced thread, and the threads holding an unreported stop.
async fn thread_pcs(state: &Arc<Mutex<AppState>>) -> (Vec<(i64, u64)>, Vec<(i64, u64, String)>) {
    let threads = tool(state, "list_threads", json!({})).await;
    let mut pcs = Vec::new();
    let mut held = Vec::new();
    for t in threads["threads"].as_array().unwrap() {
        let tid = t["tid"].as_i64().unwrap();
        let pc = t["pc"].as_u64().unwrap_or(0);
        pcs.push((tid, pc));
        if let Some(h) = t["held_stop"].as_str() {
            held.push((tid, pc, h.to_string()));
        }
    }
    (pcs, held)
}

/// Launch `spin` and leave one worker holding the trap of a breakpoint on `tick` (one
/// byte into it) while the other was reported. Returns state, leader, the holding tid,
/// `tick` and the breakpoint id.
async fn hold_a_tick_trap(name: &str) -> (Arc<Mutex<AppState>>, i64, i64, u64, Value) {
    let (state, _root) = pthread_state(name, "spin", SPIN_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "spin" })).await;
    let leader = launched["pid"].as_i64().unwrap();

    // First hit: one worker (x) stops on `tick`, rewound onto it.
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let x = stop["stop_reason"]["tid"].as_i64().unwrap();
    let tick = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

    // Walk the other worker (y) onto `tick` too, so both sit on it when it is re-planted.
    let (pcs, _) = thread_pcs(&state).await;
    let y = pcs
        .iter()
        .map(|(tid, _)| *tid)
        .find(|tid| *tid != x && *tid != leader)
        .expect("second worker is traced");
    tool(&state, "select_thread", json!({ "tid": y })).await;
    for _ in 0..500 {
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
            .as_u64()
            .unwrap();
        if rip == tick {
            break;
        }
        tool(&state, "step", json!({})).await;
    }
    let (pcs, _) = thread_pcs(&state).await;
    assert!(
        pcs.contains(&(x, tick)) && pcs.contains(&(y, tick)),
        "{pcs:?}"
    );

    // Re-plant: both execute the int3 at once. One is reported, the other holds its
    // SIGTRAP one byte into `tick`. (Rarely the second thread is stopped before its
    // int3; then keep going until a run leaves one held.)
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut held = Vec::new();
    for _ in 0..50 {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        held = thread_pcs(&state).await.1;
        if !held.is_empty() {
            break;
        }
    }
    assert_eq!(
        held.len(),
        1,
        "one thread holds the breakpoint's trap: {held:?}"
    );
    let (h, pc, status) = held[0].clone();
    assert_eq!(pc, tick + 1, "{held:?}");
    assert!(status.contains("SIGTRAP"), "{status}");
    (state, leader, h, tick, bp["id"].clone())
}

/// Release the workers: the next stop is a clean exit, never a bare SIGTRAP.
async fn release_and_exit(state: &Arc<Mutex<AppState>>) {
    tool(
        state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    assert_eq!(exit["stop_reason"]["output"]["stdout"]["text"], "done\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_breakpoint_rewinds_threads_holding_its_trap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-trap").await;

    // Removing the breakpoint rewinds the held thread and drops its stale trap.
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert_eq!(removed["rewound_threads"], json!([h]), "{removed}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_on_a_thread_holding_a_trap_reports_that_hit_first() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-step").await;

    // Stepping the holding thread reports its pending hit, rewound onto `tick`, instead
    // of single-stepping from one byte into the instruction.
    tool(&state, "select_thread", json!({ "tid": h })).await;
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "breakpoint", "{step}");
    assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(h), "{step}");
    assert_eq!(step["stop_reason"]["breakpoint_id"], bp, "{step}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");

    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_rewinds_threads_holding_a_trap() {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
    use nix::unistd::Pid;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, leader, _, _, _) = hold_a_tick_trap("debug-threads-held-detach").await;

    // Release the workers, then let the target run free: the holding thread must
    // resume on `tick`, not one byte into it (which skips `push rbp` and crashes).
    tool(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    assert_eq!(tool(&state, "detach", json!({})).await["ok"], true);
    let pid = Pid::from_raw(leader as i32);
    let mut status = WaitStatus::StillAlive;
    for _ in 0..200 {
        status = waitpid(pid, Some(WaitPidFlag::WNOHANG)).expect("detached child");
        if status != WaitStatus::StillAlive {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, WaitStatus::Exited(pid, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchpoint_fires_in_any_thread_and_reset_never_hangs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-threads-watch").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "shared", "kind": "watch_write", "len": 4 }),
    )
    .await;
    let mut seen = 0;
    for _ in 0..2 {
        let hit = cont(&state).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "watchpoint", "{hit}");
        assert_ne!(reason["tid"].as_i64(), Some(pid), "{hit}");
        assert!(
            text(&reason["watch"]["pc_after_location"]).starts_with("bump+"),
            "{hit}"
        );
        seen += 1;
    }
    assert_eq!(seen, 2);

    // A target stopped with live worker threads: reset must reap them all.
    let reset = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "reset", json!({})),
    )
    .await
    .expect("reset returned");
    assert_eq!(reset["ok"], true);

    // Control is still usable afterwards.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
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
    let missing = call_tool("type_layout", json!({ "type": "nope" }), &state).await;
    assert!(missing.unwrap_err().to_string().contains("no struct"));
}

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
    assert_eq!(reason["kind"], "exited", "{exit}");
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
    let exit = cont(&state).await;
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
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_values_follow_typedefs_qualifiers_and_enums() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-values");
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
        json!({ "type": "quals", "addr": "g_quals" }),
    )
    .await;
    let lines: Vec<&str> = layout["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let value = |name: &str| {
        let line = lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .unwrap_or_else(|| panic!("{name} in {lines:?}"));
        line.rsplit(" = ").next().unwrap().to_string()
    };
    assert_eq!(value("ll"), "-6", "{lines:?}");
    assert_eq!(value("ci"), "-11", "{lines:?}");
    assert_eq!(value("vi"), "-12", "{lines:?}");
    assert_eq!(value("cd"), "1.5", "{lines:?}");
    assert_eq!(value("pid"), "-7", "{lines:?}");
    assert_eq!(value("m"), "-2", "{lines:?}");
    let union_line = lines.iter().find(|l| l.contains(" u: ")).unwrap();
    assert!(
        !union_line.contains(" = "),
        "aggregates have no scalar value: {union_line}"
    );

    let detail = tool(
        &state,
        "type_layout",
        json!({ "type": "quals", "addr": "g_quals", "detail": true }),
    )
    .await;
    let field = |name: &str| {
        detail["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(field("ll")["value"], -6, "{detail}");
    assert_eq!(field("ll")["kind"], "signed");
    assert_eq!(field("ll")["raw_hex"], "0xfffffffffffffffa");
    assert_eq!(field("cd")["value"], 1.5, "{detail}");
    assert!(field("u").get("value").is_none(), "{detail}");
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
    let exit = cont(&state).await;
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
    assert!(crate::mcp::is_debugger_tool("disassemble"), "lease-gated");
}
