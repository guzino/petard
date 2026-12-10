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
