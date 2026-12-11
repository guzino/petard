// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Target stdin (#495): `launch {stdin}` from a text, a project file, a pipe that
//! `write_stdin` feeds, and a pty.

use super::*;

/// `sum`: adds the integers on stdin. `count`: counts stdin's bytes. `parse`: reads a
/// "file format" from stdin and crashes on the `CRSH` magic, after printing the size
/// `lseek` finds. `lines`: hands each line to `got_line` until end of file. `tty`:
/// prints `isatty(0)` and echoes lines back.
const STDIN_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

volatile int sink;
__attribute__((noinline)) void got_line(const char *s) { sink += (int)strlen(s); }

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "sum";
    if (!strcmp(mode, "sum")) {
        long a, t = 0;
        while (scanf("%ld", &a) == 1) t += a;
        printf("sum=%ld\n", t);
        return 0;
    }
    if (!strcmp(mode, "count")) {
        static char buf[65536];
        long n = 0;
        ssize_t r;
        while ((r = read(0, buf, sizeof buf)) > 0) n += r;
        printf("count=%ld\n", n);
        return 0;
    }
    if (!strcmp(mode, "parse")) {
        long size = (long)lseek(0, 0, SEEK_END);
        lseek(0, 0, SEEK_SET);
        printf("size=%ld\n", size);
        fflush(stdout);
        char magic[4] = {0};
        if (read(0, magic, 4) == 4 && !memcmp(magic, "CRSH", 4)) {
            *(volatile int *)0 = 1;
        }
        printf("parsed\n");
        return 0;
    }
    if (!strcmp(mode, "lines")) {
        char buf[256];
        setvbuf(stdout, 0, _IONBF, 0);
        while (fgets(buf, sizeof buf, stdin)) {
            got_line(buf);
            printf("line:%s", buf);
        }
        printf("eof\n");
        return 0;
    }
    char buf[256];
    printf("isatty=%d\n", isatty(0));
    fflush(stdout);
    while (fgets(buf, sizeof buf, stdin)) {
        printf("got:%s", buf);
        fflush(stdout);
    }
    return 0;
}
"#;

fn stdout_of(out: &Value) -> String {
    text(&out["stdout"]["text"]).to_string()
}

/// `continue` until the process is gone; its last stop.
async fn run_to_end(state: &Arc<Mutex<AppState>>) -> Value {
    for _ in 0..6 {
        let stop = cont(state).await;
        if matches!(text(&stop["stop_reason"]["kind"]), "exited" | "signaled") {
            return stop;
        }
    }
    panic!("target did not end");
}

async fn output(state: &Arc<Mutex<AppState>>) -> Value {
    tool(state, "read_output", json!({ "max_bytes": 65536 })).await
}

/// The `stdin` evidence on `pid`'s IR process node.
async fn stdin_prop(state: &Arc<Mutex<AppState>>, pid: &Value) -> Value {
    let app = state.lock().await;
    let pid = pid.as_i64().expect("pid");
    let id = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid.to_string());
    let node = app.session.ir.nodes.get(&id).expect("process node");
    node.props.get("stdin").cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_stdin_text_file_pipe_and_pty() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-495-stdin", "stdin_fx", STDIN_FIXTURE).await;
    let sha = crate::memory::ledger::sha256_hex;

    // text: the target reads it, then end of file, and exits.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["sum"], "stdin": { "text": "1 2\n" } }),
    )
    .await;
    assert_eq!(launched["stdin"]["mode"], "text", "{launched}");
    assert_eq!(launched["stdin"]["bytes"], 4, "{launched}");
    assert_eq!(launched["stdin"]["sha256"], sha(b"1 2\n"), "{launched}");
    let prop = stdin_prop(&state, &launched["pid"]).await;
    assert_eq!(prop["sha256"], sha(b"1 2\n"), "{prop}");
    // Not a pipe: write_stdin is refused.
    let err = call_tool("write_stdin", json!({ "data": "3\n" }), &state)
        .await
        .expect_err("text stdin");
    assert!(format!("{err:#}").contains("write_stdin needs"), "{err:#}");
    let end = run_to_end(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert!(stdout_of(&output(&state).await).contains("sum=3"));

    // A text far larger than a pipe: launch does not wait for it, the target reads it all.
    let big = "a".repeat(3 * 1024 * 1024 + 7);
    let started = std::time::Instant::now();
    tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["count"], "stdin": { "text": big } }),
    )
    .await;
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    run_to_end(&state).await;
    assert!(
        stdout_of(&output(&state).await).contains(&format!("count={}", big.len())),
        "{}",
        output(&state).await
    );

    // file: a project file, seekable; the crash it triggers is reproduced.
    let crash = b"CRSH\x00\x01\x02garbage";
    std::fs::write(root.join("crash.bin"), crash).unwrap();
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["parse"], "stdin": { "file": "crash.bin" } }),
    )
    .await;
    assert_eq!(launched["stdin"]["mode"], "file", "{launched}");
    assert_eq!(launched["stdin"]["sha256"], sha(crash), "{launched}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    assert!(
        stdout_of(&output(&state).await).contains(&format!("size={}", crash.len())),
        "lseek on the file"
    );
    tool(&state, "reset", json!({})).await;
    // Paths outside the project, through a symlink, or missing are refused.
    std::fs::create_dir_all(root.join("../outside")).unwrap();
    std::fs::write(root.join("../outside/secret.bin"), b"CRSH").unwrap();
    std::os::unix::fs::symlink(root.join("../outside"), root.join("linkdir")).unwrap();
    for bad in [
        "../outside/secret.bin",
        "/etc/hostname",
        "linkdir/secret.bin",
        "missing.bin",
        ".",
    ] {
        let err = call_tool(
            "launch",
            json!({ "binary": "stdin_fx", "args": ["parse"], "stdin": { "file": bad } }),
            &state,
        )
        .await
        .expect_err("refused stdin file");
        assert!(format!("{err:#}").contains("stdin file"), "{bad}: {err:#}");
    }

    // pipe: lines written while stopped at a breakpoint, and while blocked in read.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" }),
    )
    .await;
    assert_eq!(launched["stdin"]["mode"], "pipe", "{launched}");
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "got_line" })).await;
    // Nothing to read yet: the target blocks in read(0) until the timeout.
    let idle = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    let w = tool(&state, "write_stdin", json!({ "data": "first\n" })).await;
    assert_eq!(w["written"], 6, "{w}");
    assert_eq!(w["pending"], 0, "{w}");
    assert_eq!(w["record"]["sha256"], sha(b"first\n"), "{w}");
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    // Stopped at the breakpoint after the first read: the next line goes in now.
    tool(
        &state,
        "write_stdin",
        json!({ "data": "6e6578740a", "hex": true }),
    )
    .await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let out = output(&state).await;
    assert!(stdout_of(&out).contains("line:first"), "{out}");
    assert_eq!(out["stdin"]["mode"], "pipe", "{out}");
    assert_eq!(out["stdin"]["accepted"], 11, "{out}");
    assert_eq!(out["stdin"]["pending"], 0, "{out}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let closed = tool(&state, "write_stdin", json!({ "data": "", "eof": true })).await;
    assert_eq!(closed["closed"], true, "{closed}");
    let again = call_tool("write_stdin", json!({ "data": "x" }), &state)
        .await
        .expect_err("closed");
    assert!(
        format!("{again:#}").contains("stdin is closed"),
        "{again:#}"
    );
    run_to_end(&state).await;
    let out = stdout_of(&output(&state).await);
    assert!(out.contains("line:next") && out.ends_with("eof\n"), "{out}");
    let prop = stdin_prop(&state, &launched["pid"]).await;
    assert_eq!(prop["writes"].as_array().map(Vec::len), Some(3), "{prop}");

    // pipe, large: more than the pipe holds is left pending and flushed as the target
    // runs; eof then ends it.
    tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["count"], "stdin": "pipe" }),
    )
    .await;
    let chunk = "b".repeat(1024 * 1024);
    let w1 = tool(&state, "write_stdin", json!({ "data": chunk })).await;
    assert!(w1["pending"].as_u64().unwrap() > 0, "{w1}");
    let w2 = tool(&state, "write_stdin", json!({ "data": chunk, "eof": true })).await;
    assert_eq!(w2["closed"], false, "flushed later: {w2}");
    // The target has not run: most of it waits, nothing is lost.
    let before = output(&state).await;
    assert_eq!(before["stdin"]["accepted"], 2097152, "{before}");
    assert!(before["stdin"]["pending"].as_u64().unwrap() > 0, "{before}");
    let exiting = cont(&state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    // At the exit stop, every byte reached the target and the pipe is closed.
    let out = output(&state).await;
    assert!(stdout_of(&out).contains("count=2097152"), "{out}");
    assert_eq!(out["stdin"]["delivered"], 2097152, "{out}");
    assert_eq!(out["stdin"]["pending"], 0, "{out}");
    assert_eq!(out["stdin"]["closed"], true, "{out}");
    run_to_end(&state).await;

    // reset closes the write end: nothing is left waiting on it.
    tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" }),
    )
    .await;
    tool(&state, "reset", json!({})).await;

    // pty: a terminal for the target; ^C is SIGINT.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["tty"], "stdin": "pty" }),
    )
    .await;
    assert_eq!(launched["stdin"]["mode"], "pty", "{launched}");
    assert!(
        text(&launched["stdin"]["tty"]).starts_with("/dev/pts/"),
        "{launched}"
    );
    let idle = tool(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    assert!(stdout_of(&output(&state).await).contains("isatty=1"));
    tool(&state, "write_stdin", json!({ "data": "hello\n" })).await;
    let idle = tool(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
    assert!(
        stdout_of(&output(&state).await).contains("got:hello"),
        "{}",
        output(&state).await
    );
    tool(&state, "write_stdin", json!({ "data": "\u{3}" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGINT", "{stop}");
    tool(&state, "reset", json!({})).await;
}

/// This process's peak RSS (`VmHWM`) in KiB.
fn vm_hwm_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|st| {
            st.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

// #495: a large stdin file is hashed as a stream: launching it does not raise peak
// memory by anything like its size (it used to read it whole, then copy it to hash).
// Above the 256 MiB cap it is not hashed at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_stdin_file_is_hashed_without_holding_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-495-bigfile", "stdin_fx", STDIN_FIXTURE).await;
    let size: u64 = 96 << 20;
    std::fs::File::create(root.join("big.bin"))
        .unwrap()
        .set_len(size)
        .unwrap();
    // Reset the peak to now (clear_refs 5), so the launch's own peak is measured.
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let before = vm_hwm_kib();
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["count"], "stdin": { "file": "big.bin" } }),
    )
    .await;
    let grew = vm_hwm_kib().saturating_sub(before);
    assert_eq!(launched["stdin"]["bytes"], size, "{launched}");
    assert_eq!(
        launched["stdin"]["sha256"].as_str().map(str::len),
        Some(64),
        "{launched}"
    );
    assert!(
        grew < 40 * 1024,
        "peak RSS grew by {grew} KiB hashing a {} MiB file",
        size >> 20
    );
    run_to_end(&state).await;
    assert!(stdout_of(&output(&state).await).contains(&format!("count={size}")));

    // Above the cap: no hash, a note, and the target still reads all of it.
    let huge: u64 = 300 << 20;
    std::fs::File::create(root.join("huge.bin"))
        .unwrap()
        .set_len(huge)
        .unwrap();
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["count"], "stdin": { "file": "huge.bin" } }),
    )
    .await;
    assert!(launched["stdin"]["sha256"].is_null(), "{launched}");
    assert!(
        text(&launched["stdin"]["note"]).contains("larger than 256 MiB"),
        "{launched}"
    );
    run_to_end(&state).await;
    assert!(stdout_of(&output(&state).await).contains(&format!("count={huge}")));
}

// #495: what write_stdin writes never reaches op events, the timeline or the recent
// snapshot (review summaries read them): only its length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_stdin_data_stays_out_of_events() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-495-events", "stdin_fx", STDIN_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" }),
    )
    .await;
    let marker = "PETARD-SECRET-MARKER-5c1e";
    tool(
        &state,
        "write_stdin",
        json!({ "data": format!("{marker}\n"), "eof": true }),
    )
    .await;
    let hexed = hex::encode(marker);
    tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" }),
    )
    .await;
    tool(&state, "write_stdin", json!({ "data": hexed, "hex": true })).await;
    let app = state.lock().await;
    let events = serde_json::to_string(&app.events.recent_events()).unwrap();
    let snapshot = app.events.recent_snapshot().to_string();
    for (what, s) in [("recent_events", &events), ("recent_snapshot", &snapshot)] {
        assert!(!s.contains(marker), "{what} holds the data: {s}");
        assert!(!s.contains(&hexed[..16]), "{what} holds the hex data: {s}");
    }
    assert!(events.contains("bytes=26 eof"), "{events}");
    assert!(events.contains("bytes=25 hex"), "{events}");
}

/// The MCP server context over `state`, as `McpCtx::new` builds it.
async fn mcp_ctx(state: &Arc<Mutex<AppState>>) -> crate::mcp::McpCtx {
    let app = state.lock().await;
    crate::mcp::McpCtx {
        state: Arc::clone(state),
        gate: app.session.interrupt_gate(),
        events: app.events.clone(),
        debugger_lease: Arc::clone(&app.debugger_lease),
    }
}

// #495: a continue without a timeout on a target blocked in read(0): write_stdin from
// another connection is not refused as target_running, feeds the target at once, and
// the continue returns at the breakpoint after the read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_stdin_feeds_a_target_while_continue_runs() {
    use crate::mcp::test_client::{serve, Client};
    use std::time::{Duration, Instant};
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-495-running", "stdin_fx", STDIN_FIXTURE).await;
    let ctx = mcp_ctx(&state).await;
    let gate = Arc::clone(&ctx.gate);
    let addr = serve(&ctx).await;
    let within = Duration::from_secs(20);
    let mut first = Client::connect(addr).await;
    let args = json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" });
    let pid = first.tool("launch", args, within).await["pid"]
        .as_i64()
        .expect("pid") as i32;
    let bp = first
        .tool("set_breakpoint", json!({ "addr": "got_line" }), within)
        .await;
    let cont = tokio::spawn(async move {
        // No timeout_ms: the default bound (30 s) is far above the test's wait.
        let stop = first
            .tool("continue", json!({}), Duration::from_secs(40))
            .await;
        (first, stop)
    });
    let t = Instant::now();
    while gate.running_pid() != Some(pid) {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "continue never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The target is in read(0) now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        gate.running_pid(),
        Some(pid),
        "nothing to read: still running"
    );
    let mut second = Client::connect(addr).await;
    let t = Instant::now();
    let w = second
        .tool(
            "write_stdin",
            json!({ "data": "fed\n" }),
            Duration::from_secs(5),
        )
        .await;
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "write_stdin waited for the continue"
    );
    assert_eq!(w["while_running"], true, "{w}");
    assert_eq!(w["written"], 4, "{w}");
    assert_eq!(w["record"]["bytes"], 4, "{w}");
    let (mut first, stop) = tokio::time::timeout(Duration::from_secs(20), cont)
        .await
        .expect("continue returned after the write")
        .unwrap();
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let out = first
        .tool("read_output", json!({ "max_bytes": 4096 }), within)
        .await;
    assert_eq!(out["stdin"]["accepted"], 4, "{out}");
    assert_eq!(out["stdin"]["delivered"], 4, "{out}");
    // The write made during the continue is in the evidence like the others.
    let prop = stdin_prop(&state, &json!(pid)).await;
    assert_eq!(prop["writes"].as_array().map(Vec::len), Some(1), "{prop}");
    first.tool("reset", json!({}), within).await;
}

// #842: a stdin file is hashed before `launch` takes the session: while its hash is
// held, another tool call is answered, and the launch then uses the digest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The hash hold is meant to stay held across the awaits: it is what keeps the hash going.
#[allow(clippy::await_holding_lock)]
async fn stdin_file_hash_does_not_hold_the_session() {
    use std::time::Duration;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-842-hash", "stdin_fx", STDIN_FIXTURE).await;
    let data: Vec<u8> = (0..(4u32 << 20)).map(|i| (i % 253) as u8).collect();
    std::fs::write(root.join("mid.bin"), &data).unwrap();
    let hold = crate::target_input::HASH_HOLD.lock().unwrap();
    let launching = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let args =
                json!({ "binary": "stdin_fx", "args": ["count"], "stdin": { "file": "mid.bin" } });
            call_tool("launch", args, &state).await
        })
    };
    // The launch is at its hash now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let other = tokio::time::timeout(
        Duration::from_secs(5),
        call_tool("list_breakpoints", json!({}), &state),
    )
    .await;
    let finished_before_release = launching.is_finished();
    drop(hold);
    let launched = launching.await.unwrap().expect("launch");
    assert!(
        other.is_ok(),
        "list_breakpoints waited for the stdin file's hash"
    );
    assert!(!finished_before_release, "the launch waited for the hash");
    assert_eq!(
        launched["stdin"]["sha256"],
        crate::memory::ledger::sha256_hex(&data),
        "{launched}"
    );
    run_to_end(&state).await;
    assert!(stdout_of(&output(&state).await).contains(&format!("count={}", data.len())));
}

/// `pid`'s state letter and parent, from /proc.
fn state_and_parent(pid: i32) -> Option<(char, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut rest = stat.rsplit_once(')')?.1.split_whitespace();
    let state = rest.next()?.chars().next()?;
    Some((state, rest.next()?.parse().ok()?))
}

// #842: a launched target that exits after `detach` (here at once: detach closes its
// stdin pipe, so its read sees end of file) is reaped, not left a zombie of Petard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_launched_target_that_exits_is_reaped() {
    use std::time::{Duration, Instant};
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-842-reap", "stdin_fx", STDIN_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "stdin_fx", "args": ["lines"], "stdin": "pipe" }),
    )
    .await;
    let pid = launched["pid"].as_i64().expect("pid") as i32;
    tool(&state, "detach", json!({})).await;
    let me = std::process::id() as i32;
    let t = Instant::now();
    let left = loop {
        match state_and_parent(pid) {
            // Gone (reaped), or no longer ours.
            None => break None,
            Some((_, ppid)) if ppid != me => break None,
            Some(other) if t.elapsed() > Duration::from_secs(3) => break Some(other),
            Some(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    assert_eq!(left, None, "target {pid} after detach and exit");
}
