// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fixtures and helpers shared by the debugger tool tests.

use super::*;

/// Line of `*p += 1;` in `FIXTURE`.
pub(super) const LEAF_LINE: u32 = 4;

pub(super) fn build_fixture(root: &Path) {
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

pub(super) async fn tool(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> Value {
    call_tool(name, args.clone(), state)
        .await
        .unwrap_or_else(|e| panic!("{name} {args}: {e:#}"))
}

pub(super) fn text(v: &Value) -> &str {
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
    // `never`: the last continue reports `exited` directly, as before #490.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "stop_at_exit": "never" }),
    )
    .await;
    assert_eq!(text(&launched["cwd"]), root.display().to_string());
    assert!(text(&launched["binary"]).ends_with("/p1/fixture"));
    assert_eq!(launched["stop_at_exit"], "never", "{launched}");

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

/// Reverse `lookup_symbol` of `addr` must name `symbol` at `offset`.
pub(super) async fn assert_reverse_lookup(
    state: &Arc<Mutex<AppState>>,
    addr: u64,
    symbol: &str,
    offset: u64,
) {
    let hex = format!("0x{addr:x}");
    let found = tool(state, "lookup_symbol", json!({ "query": hex })).await;
    assert_eq!(text(&found["location"]["symbol"]), symbol, "{hex}: {found}");
    assert_eq!(found["location"]["offset"], offset, "{hex}: {found}");
}

pub(super) async fn symbol_addr(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let found = tool(state, "lookup_symbol", json!({ "query": name })).await;
    found["addr"]
        .as_u64()
        .unwrap_or_else(|| panic!("{name}: {found}"))
}

pub(super) async fn threads_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    pthread_state(name, "threads", THREADS_FIXTURE).await
}

/// Build `src` as `<bin>` (gcc -pthread) in a fresh project root registered as `p1`.
pub(super) async fn pthread_state(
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
    (registered_state(&base, &root).await, root)
}

/// App state over `base/workspace` with project `p1` at `root` registered for review.
pub(super) async fn registered_state(base: &Path, root: &Path) -> Arc<Mutex<AppState>> {
    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", root, None, &session.ir)
            .expect("review session");
    }
    state
}

/// `continue` with a deadline: a hang here is the bug (#312), not a slow test. The
/// deadline is above the call's own bound (`continue_default_timeout`, 30 s unless the
/// test shortens it, and the stop graces after it, #707): a target idle for the whole
/// default comes back as `kind: "timeout"`, not as a wedge.
pub(super) async fn cont(state: &Arc<Mutex<AppState>>) -> Value {
    // Not `lock().await`: a call wedged earlier may still hold the state (`within`).
    let default = state
        .try_lock()
        .map_or(crate::mcp::DEFAULT_CONTINUE_TIMEOUT, |app| {
            app.continue_default_timeout
        });
    let limit = cont_guard(default);
    within(state, limit, tool(state, "continue", json!({})))
        .await
        .expect("continue returned (multi-threaded target must not wedge control)")
}

/// `cont`'s deadline for a `continue {}` bounded by `default`: that bound, the 2 s for
/// the timeout's SIGSTOP and the 2 s all-stop grace after it, and slack for a loaded CI
/// runner, never below the 20 s the helper always allowed.
pub(super) fn cont_guard(default: std::time::Duration) -> std::time::Duration {
    let graces = std::time::Duration::from_secs(4);
    let slack = std::time::Duration::from_secs(10);
    (default + graces + slack).max(std::time::Duration::from_secs(20))
}

/// #707: a `continue {}` on a target idle for the whole production default times out
/// before the helper's guard calls it a wedge.
#[test]
fn cont_guard_outlasts_the_continue_default() {
    let default = crate::mcp::DEFAULT_CONTINUE_TIMEOUT;
    let grace = 2 * crate::debug::TIMEOUT_STOP_GRACE_FOR_TEST;
    assert!(cont_guard(default) > default + grace);
    let short = std::time::Duration::from_millis(400);
    assert_eq!(cont_guard(short), std::time::Duration::from_secs(20));
}

/// `call`, a debugger call on `state`, with a deadline (`None` once it passed). A call
/// that wedges keeps the one tracer thread busy, and every later test's debugger call
/// would queue behind it until the outer timeout (#589). So the active target is killed
/// then and the wedged wait loop told to give up (`ABANDON_WAIT`), and the tracer gets a
/// few seconds to come free before the caller fails. A target in its exit stop does not
/// die of SIGKILL: the kill alone does not end such a wedge.
pub(super) async fn within<T>(
    state: &Arc<Mutex<AppState>>,
    limit: std::time::Duration,
    call: impl std::future::Future<Output = T>,
) -> Option<T> {
    // Not `lock().await`: a call wedged earlier on the tracer still holds the state.
    let pid = state
        .try_lock()
        .ok()
        .and_then(|app| app.session.active_pid());
    match tokio::time::timeout(limit, call).await {
        Ok(out) => Some(out),
        Err(_) => {
            if let Some(pid) = pid {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            use std::sync::atomic::Ordering;
            crate::debug::ABANDON_WAIT.store(true, Ordering::SeqCst);
            let drained = crate::tracer::run(|| ());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), drained).await;
            crate::debug::ABANDON_WAIT.store(false, Ordering::SeqCst);
            None
        }
    }
}

/// `continue` through the stop at process exit (#490) to `exited` or `signaled`.
pub(super) async fn cont_to_exit(state: &Arc<Mutex<AppState>>) -> Value {
    let exiting = cont(state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    cont(state).await
}

/// `continue` until the target is gone (`exited` or `signaled`), passing at most one
/// stop at process exit (#490), so it works with any `stop_at_exit` except `threads`.
/// Returns the breakpoint stops on the way and the final stop; any other stop fails.
/// Check output with `read_output`: each stop carries only what the capture threads
/// drained so far, so the last write can land on `exiting` or on the final stop.
pub(super) async fn breakpoints_to_exit(state: &Arc<Mutex<AppState>>) -> (Vec<Value>, Value) {
    let mut hits = Vec::new();
    let mut exiting = false;
    loop {
        let stop = cont(state).await;
        match text(&stop["stop_reason"]["kind"]) {
            "breakpoint" if !exiting => hits.push(stop),
            "exiting" if !exiting => exiting = true,
            "exited" | "signaled" => return (hits, stop),
            _ => panic!("unexpected stop after {} hits: {stop}", hits.len()),
        }
    }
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

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "shared=3\n", "{out}");
}

/// A spawned child, killed and reaped when dropped, a failed assertion included: one
/// left running would outlive the test run. The reap is bounded: a child whose threads
/// a failed test left traced cannot be reaped until the session lets them go.
pub(super) struct KilledOnDrop(pub(super) std::process::Child);

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(self.0.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// State letter of thread `tid` of `pid` (`None` once it is gone).
pub(super) fn thread_state(pid: u32, tid: i64) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

/// `(tid, state, TracerPid)` of every thread of `pid` still in /proc.
pub(super) fn thread_rows(pid: i32) -> Vec<(i64, char, i64)> {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut rows: Vec<(i64, char, i64)> = dir
        .flatten()
        .filter_map(|t| {
            let tid: i64 = t.file_name().to_str()?.parse().ok()?;
            let state = thread_state(pid as u32, tid)?;
            let status = std::fs::read_to_string(t.path().join("status")).ok()?;
            let tracer = status
                .lines()
                .find_map(|l| l.strip_prefix("TracerPid:"))?
                .trim()
                .parse()
                .ok()?;
            Some((tid, state, tracer))
        })
        .collect();
    rows.sort_unstable();
    rows
}

/// A debugger call that must return within 20 s (a wedged tracer fails the test
/// instead of hanging it) and succeed.
pub(super) async fn bounded(
    state: &Arc<Mutex<AppState>>,
    name: &str,
    args: Value,
    pid: i32,
) -> Value {
    let limit = std::time::Duration::from_secs(20);
    within(state, limit, call_tool(name, args.clone(), state))
        .await
        .unwrap_or_else(|| panic!("{name} {args} wedged: threads {:?}", thread_rows(pid)))
        .unwrap_or_else(|e| panic!("{name} {args}: {e:#} threads {:?}", thread_rows(pid)))
}

/// `bin` in `root`, a child of this process (so Yama allows the attach and the test is
/// its real parent), with its stdout lines on a channel and its stdin kept open.
pub(super) struct PipedTarget {
    pub(super) child: KilledOnDrop,
    pub(super) stdin: Option<std::process::ChildStdin>,
    pub(super) lines: std::sync::mpsc::Receiver<String>,
}

impl PipedTarget {
    pub(super) fn spawn(root: &Path, bin: &str) -> PipedTarget {
        use std::io::BufRead;
        let mut child = std::process::Command::new(root.join(bin))
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {bin}: {e}"));
        let stdin = child.stdin.take();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        PipedTarget {
            child: KilledOnDrop(child),
            stdin,
            lines,
        }
    }

    pub(super) fn pid(&self) -> i32 {
        self.child.0.id() as i32
    }

    /// Every line of `want`, in any order, within 10 s.
    pub(super) fn expect_lines(&self, want: &[&str]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut missing: Vec<&str> = want.to_vec();
        let mut seen = Vec::new();
        while !missing.is_empty() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| {
                panic!(
                    "no {missing:?} from {} ({e}); saw {seen:?}, threads {:?}",
                    self.pid(),
                    thread_rows(self.pid())
                )
            });
            missing.retain(|w| *w != line);
            seen.push(line);
        }
    }

    /// Let a `WORKER_VFORK_STDIN_FIXTURE` vfork child exit.
    pub(super) fn release(&mut self) {
        use std::io::Write;
        self.stdin
            .take()
            .expect("released once")
            .write_all(b"g")
            .expect("write stdin");
    }

    /// The status the real parent sees once the target ends, within 10 s.
    pub(super) fn ended(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.0.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{} still running: {:?}",
                self.pid(),
                thread_rows(self.pid())
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Every thread untraced and out of any stop, the process alive, and its threads
    /// still running a moment later.
    pub(super) fn runs_untraced(&mut self) {
        let pid = self.pid();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let rows = thread_rows(pid);
            if !rows.is_empty() && rows.iter().all(|r| r.2 == 0 && !matches!(r.1, 't' | 'T')) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a thread still traced or stopped: {rows:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let switches = |pid: i32| -> Vec<u64> {
            thread_rows(pid)
                .iter()
                .map(|r| {
                    std::fs::read_to_string(format!("/proc/{pid}/task/{}/status", r.0))
                        .unwrap_or_default()
                        .lines()
                        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0)
                })
                .collect()
        };
        let before = switches(pid);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let after = switches(pid);
        assert_eq!(before.len(), after.len(), "{before:?} {after:?}");
        assert!(
            before.iter().zip(&after).all(|(b, a)| a > b),
            "every thread runs on: {before:?} then {after:?}"
        );
        assert!(
            self.child.0.try_wait().expect("try_wait").is_none(),
            "target alive"
        );
    }
}

/// The non-leader thread of `pid` once it sleeps in `vfork` (state `D`).
pub(super) fn worker_in_vfork(pid: i32) -> i64 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(r) = thread_rows(pid)
            .into_iter()
            .find(|r| r.0 != i64::from(pid) && r.1 == 'D')
        {
            return r.0;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker never in vfork"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// pc of every traced thread, and the threads holding an unreported stop.
pub(super) async fn thread_pcs(
    state: &Arc<Mutex<AppState>>,
) -> (Vec<(i64, u64)>, Vec<(i64, u64, String)>) {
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
pub(super) async fn hold_a_tick_trap(name: &str) -> (Arc<Mutex<AppState>>, i64, i64, u64, Value) {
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
pub(super) async fn release_and_exit(state: &Arc<Mutex<AppState>>) {
    tool(
        state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    let exit = cont_to_exit(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "done\n", "{out}");
}

/// -EINTR as `read_ret` holds it.
pub(super) const EINTR_RET: u64 = (-(libc::EINTR as i64)) as u64;

pub(super) async fn launch_exits(
    state: &Arc<Mutex<AppState>>,
    how: &str,
    stop_at_exit: &str,
) -> i64 {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "exits", "args": [how], "stop_at_exit": stop_at_exit }),
    )
    .await;
    assert_eq!(launched["stop_at_exit"], stop_at_exit, "{launched}");
    launched["pid"].as_i64().unwrap()
}

/// The `kind`s `continue` reports until the process is gone (at most `max` stops),
/// with the tid and exit code of each.
pub(super) async fn kinds_to_exit(
    state: &Arc<Mutex<AppState>>,
    max: usize,
) -> Vec<(String, i64, Value)> {
    let mut stops = Vec::new();
    while stops.len() < max {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        let kind = reason["kind"].as_str().unwrap_or_default().to_string();
        let done = kind == "exited" || kind == "signaled";
        stops.push((
            kind,
            reason["tid"].as_i64().unwrap_or(0),
            reason["exit_code"].clone(),
        ));
        if done {
            break;
        }
    }
    stops
}

/// Run `name` and return its result and how long it took, in ms.
pub(super) async fn timed(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> (Value, u64) {
    let started = std::time::Instant::now();
    let limit = std::time::Duration::from_secs(20);
    let out = within(state, limit, tool(state, name, args))
        .await
        .unwrap_or_else(|| panic!("{name} returned"));
    (out, started.elapsed().as_millis() as u64)
}

/// The error a state-changing tool gives at an exit stop (#556).
pub(super) async fn refused(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> String {
    let err = call_tool(name, args, state)
        .await
        .expect_err(&format!("{name} refused at the exit stop"));
    format!("{err:#}")
}

pub(super) fn proc_status(pid: i64, field: &str) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| Some(l.strip_prefix(field)?.trim().to_string()))
}

/// The delivered fault ends the process: its exit stop (#490), then `signaled`.
pub(super) async fn assert_killed_by_sigsegv(state: &Arc<Mutex<AppState>>, resume: &str) {
    let exiting = tool(state, resume, json!({})).await;
    assert_eq!(
        exiting["stop_reason"]["kind"], "exiting",
        "{resume}: {exiting}"
    );
    assert_eq!(exiting["stop_reason"]["signal"], "SIGSEGV", "{exiting}");
    let gone = tool(state, resume, json!({})).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{gone}");
}

/// Address of the instruction after the one at rip.
pub(super) async fn next_insn(state: &Arc<Mutex<AppState>>) -> u64 {
    let dis = tool(state, "disassemble", json!({ "addr": "$rip", "count": 2 })).await;
    let second = &dis["instructions"][1]["addr_hex"];
    u64::from_str_radix(text(second).trim_start_matches("0x"), 16)
        .unwrap_or_else(|_| panic!("second instruction: {dis}"))
}

/// Launch `SIGNAL_POLICY_FIXTURE` with `mode` in a fresh project.
pub(super) async fn signal_policy_target(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, i64) {
    let (state, _root) = pthread_state(name, "sigpol", SIGNAL_POLICY_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "sigpol", "args": [mode] }),
    )
    .await;
    (state, launched["pid"].as_i64().unwrap())
}

/// The IR process node of `pid`: its `signal_events` and `signal_policy`.
pub(super) async fn process_signal_props(state: &Arc<Mutex<AppState>>, pid: i64) -> (Value, Value) {
    let app = state.lock().await;
    let id = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid.to_string());
    let node = app.session.ir.nodes.get(&id).expect("process node");
    (
        node.props.get("signal_events").cloned().unwrap_or_default(),
        node.props.get("signal_policy").cloned().unwrap_or_default(),
    )
}

/// The u64 stored at symbol `name` in the target.
pub(super) async fn read_u64_at(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 })).await;
    let bytes = hex::decode(text(&read["data_hex"])).unwrap();
    u64::from_le_bytes(bytes.try_into().unwrap())
}

/// gcc always (the test image's compiler); clang too when it is installed.
pub(super) fn compilers(gcc: &'static str, clang: &'static str) -> Vec<&'static str> {
    let mut found = vec![gcc];
    if std::process::Command::new(clang)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        found.push(clang);
    } else {
        eprintln!("skip {clang}: not installed, checking {gcc} only");
    }
    found
}

/// Target bytes as they are, int3s included (`read_memory` shows planted ones as the
/// original byte). The test process is the tracer, so it may read the tracee's memory.
pub(super) fn raw_target_bytes(pid: i64, addr: u64, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mem = std::fs::File::open(format!("/proc/{pid}/mem")).ok()?;
    let mut buf = vec![0u8; len];
    mem.read_exact_at(&mut buf, addr).ok()?;
    Some(buf)
}

pub(super) async fn cc_state(
    cc: &str,
    ext: &str,
    name: &str,
    bin: &str,
    src: &str,
    flags: &[&str],
) -> Arc<Mutex<AppState>> {
    let base = scratch(name);
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let file = format!("{bin}.{ext}");
    std::fs::write(root.join(&file), src).unwrap();
    let status = std::process::Command::new(cc)
        .args(flags)
        .args(["-g", "-o", bin, &file])
        .current_dir(&root)
        .status()
        .unwrap_or_else(|e| panic!("{cc} available (run in the Docker test container): {e}"));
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
    state
}

/// Plant a breakpoint at `addr` and run to it; removed after the hit unless `keep`.
pub(super) async fn stop_at(state: &Arc<Mutex<AppState>>, addr: Value, keep: bool) -> Value {
    let bp = tool(state, "set_breakpoint", json!({ "addr": addr })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{addr}: {stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    if !keep {
        tool(state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    }
    bp
}

pub(super) fn events_of<'a>(stop: &'a Value, kind: &str) -> Vec<&'a Value> {
    stop["stop_reason"]["events"]
        .as_array()
        .map(|a| a.iter().filter(|e| e["kind"] == kind).collect())
        .unwrap_or_default()
}

/// `wait_loop_call` with its own limit.
pub(super) async fn wait_loop_call_within(
    state: &Arc<Mutex<AppState>>,
    name: &str,
    args: Value,
    what: &str,
    limit: std::time::Duration,
) -> Result<Value, String> {
    match within(state, limit, call_tool(name, args, state)).await {
        None => Err(format!("{what}: {name} hung")),
        Some(Err(e)) => Err(format!("{what}: {name} failed: {e:#}")),
        Some(Ok(v)) => Ok(v),
    }
}

/// `wait_loop_run_out` with `limit` on each `continue`.
pub(super) async fn wait_loop_run_out_within(
    state: &Arc<Mutex<AppState>>,
    pid: i64,
    kill: Option<(usize, i32)>,
    what: &str,
    limit: std::time::Duration,
) -> Result<Vec<String>, String> {
    let mut seen: Vec<String> = Vec::new();
    while seen.len() < 4000 {
        if let Some((after, sig)) = kill {
            if seen.len() == after {
                unsafe { libc::kill(pid as i32, sig) };
            }
        }
        let w = format!("{what} after {seen:?}");
        let stop = wait_loop_call_within(state, "continue", json!({}), &w, limit).await?;
        let r = &stop["stop_reason"];
        let kind = text(&r["kind"]).to_string();
        let detail = match kind.as_str() {
            "exited" => r["exit_code"].to_string(),
            _ => text(&r["signal"]).to_string(),
        };
        seen.push(format!("{kind}:{detail}"));
        if kind == "exited" || kind == "signaled" {
            return Ok(seen);
        }
        if !matches!(
            kind.as_str(),
            "breakpoint" | "signal" | "exiting" | "thread_exiting"
        ) {
            return Err(format!("{w}: unexpected stop {stop}"));
        }
    }
    Err(format!("{what}: never ended: {seen:?}"))
}

/// Nothing of `pid` is left in /proc: the process and every thread of it were reaped.
pub(super) fn assert_reaped(pid: i64, what: &str) {
    let started = std::time::Instant::now();
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{what}: {pid} left unreaped, state {:?}",
            crate::debug::tests::proc_state(pid as i32)
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// After a failed run: reset (bounded) and kill the target so the next test starts clean.
pub(super) async fn wait_loop_abandon(state: &Arc<Mutex<AppState>>, pid: i64) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_tool("reset", json!({}), state),
    )
    .await;
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

pub(super) fn view_get(
    view: &crate::memory::MemoryView,
    path: &str,
    pairs: &[(&str, String)],
) -> (u16, Value) {
    let params = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    crate::memory::handle_with_body(view, "GET", path, &params, &[])
}

/// The hit counts of breakpoints `a` and `b` on the active target.
pub(super) async fn hits_of(state: &Arc<Mutex<AppState>>, (a, b): (u64, u64)) -> (u64, u64) {
    let app = state.lock().await;
    let count = |id| app.session.hit_count(id).expect("breakpoint exists");
    (count(a), count(b))
}

/// EFLAGS.RF: the next instruction does not trip a hardware execute breakpoint.
pub(super) const EFLAGS_RF: u64 = 1 << 16;

/// The current thread's EFLAGS.
pub(super) async fn eflags(state: &Arc<Mutex<AppState>>) -> u64 {
    let regs = tool(state, "get_regs", json!({})).await;
    regs["regs"]["eflags"].as_u64().expect("eflags")
}

/// `kill -STOP` from another process: SIGSTOPs from this one are Petard's own. With
/// `tid`, to that thread (`tgkill`).
pub(super) fn foreign_sigstop(pid: i32, tid: Option<i64>) {
    // SAFETY: the helper only makes a raw syscall and exits.
    let sender = unsafe { libc::fork() };
    assert!(sender >= 0, "fork");
    if sender == 0 {
        let rc = match tid {
            Some(tid) => unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGSTOP) },
            None => unsafe { libc::kill(pid, libc::SIGSTOP) as libc::c_long },
        };
        unsafe { libc::_exit(rc as i32) };
    }
    let mut sent = -1;
    unsafe { libc::waitpid(sender, &mut sent, 0) };
    assert_eq!(sent, 0, "SIGSTOP from the helper");
}

/// Queue real-time (or any) signal `sig` with `si_value` `value` to process `pid`, as
/// `sigqueue(3)` does: `SI_QUEUE` from this process.
pub(super) fn sigqueue_636(pid: i64, sig: i32, value: u64) {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let info = crate::siginfo::SigInfo::queued(sig, std::process::id() as i32, uid, value).raw();
    // SAFETY: plain integers and a valid siginfo_t that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_sigqueueinfo,
            pid,
            sig,
            &info as *const libc::siginfo_t,
        )
    };
    assert_eq!(rc, 0, "rt_sigqueueinfo {sig}");
}

/// Wait (up to 10 s) until signal `sig` is pending on process `pid` (`ShdPnd`).
pub(super) fn wait_shared_pending(pid: i64, sig: i32) {
    let bit = 1u64 << (sig - 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pending = proc_status(pid, "ShdPnd:")
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .unwrap_or(0);
        if pending & bit != 0 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "signal {sig} never pending on {pid}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The raw wait status of `pid`, a launched target the session detached from, once it
/// has ended: reaped here, or by Petard's reaper of detached targets (#842), whichever
/// comes first. `None` if it has not ended within `limit`.
pub(super) async fn detached_exit_status(pid: i32, limit: std::time::Duration) -> Option<i32> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        let mut status = 0;
        // SAFETY: `status` is writable.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::__WALL) };
        if r == pid {
            return Some(status);
        }
        if let Some(status) = crate::debug::reaped_status(pid) {
            return Some(status);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Kill a target the session let go of and reap it: launched, it is this process's
/// child, and a zombie left behind fails the tests that count zombie children.
pub(super) fn kill_and_reap(pid: i32) {
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == 0
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
