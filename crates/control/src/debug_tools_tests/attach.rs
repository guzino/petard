// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `attach`: descendants, exited leaders, vforking workers and queued signals.

use super::*;

/// The main thread `pthread_exit`s and stays a zombie while a ticking worker and a
/// sleeping one run on (#593). `go_exit` set non-zero makes the worker `exit(go_exit)`;
/// `go_exec` makes it exec the program again as `zl execd`, a single thread ticking.
const ZOMBIE_LEADER_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

volatile int marker = 0x5a17;
volatile int go_exit;
volatile int go_exec;
volatile unsigned long ticks;

__attribute__((noinline)) void tick(void) {
    ticks++;
}

static void *ticker(void *arg) {
    (void)arg;
    for (;;) {
        if (go_exec) {
            char *argv[] = {"zl", "execd", 0};
            execv("/proc/thread-self/exe", argv);
            _exit(99);
        }
        tick();
        if (go_exit)
            exit(go_exit);
        usleep(2000);
    }
}

static void *sleeper(void *arg) {
    (void)arg;
    for (;;)
        pause();
}

int main(int argc, char **argv) {
    pthread_t t;
    if (argc > 1 && !strcmp(argv[1], "execd")) {
        for (;;) {
            tick();
            usleep(2000);
        }
    }
    pthread_create(&t, 0, ticker, 0);
    pthread_create(&t, 0, sleeper, 0);
    pthread_exit(NULL);
}
"#;

/// Start `bin` in `root` as a child of this process (so Yama `ptrace_scope=1` allows
/// the attach) and wait until its main thread is a zombie.
fn spawn_with_zombie_leader(root: &Path, bin: &str) -> KilledOnDrop {
    let child = std::process::Command::new(root.join(bin))
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {bin}: {e}"));
    let child = KilledOnDrop(child);
    let stat = format!("/proc/{}/stat", child.0.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&stat).is_ok_and(|s| s.contains(") Z ")) {
        assert!(
            std::time::Instant::now() < deadline,
            "main thread of {bin} never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child
}

/// #593: the kernel refuses PTRACE_ATTACH on an exited thread-group leader. Attaching
/// by pid goes through the live threads instead, and the session works on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_works_through_the_workers() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-leader", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let mut child = spawn_with_zombie_leader(&root, "zl");
    let pid = child.0.id() as i64;

    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["pid"].as_i64(), Some(pid), "{attached}");
    assert_eq!(attached["leader_exited"], true, "{attached}");
    let current = attached["current_tid"].as_i64().expect("current_tid");
    assert_ne!(current, pid, "{attached}");
    assert!(text(&attached["binary"]).ends_with("/zl"), "{attached}");
    // The human memory view has the worker's registers from the attach on.
    let view = state.lock().await.session.memory_view();
    let (status, view_regs) = view_get(
        &view,
        "/api/memory/regs",
        &[("target", format!("pid:{pid}"))],
    );
    assert_eq!(status, 200, "{view_regs}");
    assert_eq!(view_regs["tid"].as_i64(), Some(current), "{view_regs}");

    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(current), "{threads}");
    let rows = threads["threads"].as_array().unwrap();
    let leader = rows.iter().find(|t| t["tid"] == pid).expect("leader row");
    assert_eq!(leader["traced"], false, "{threads}");
    let traced = rows.iter().filter(|t| t["traced"] == true).count();
    assert_eq!(traced, 2, "both workers traced: {threads}");

    let read = tool(&state, "read_memory", json!({ "addr": "marker", "len": 4 })).await;
    assert_eq!(read["data_hex"], "175a0000", "{read}");
    let bt = tool(&state, "backtrace", json!({})).await;
    assert!(
        !bt["frames"].as_array().unwrap().is_empty(),
        "backtrace of the current worker: {bt}"
    );

    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let hit = cont(&state).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{hit}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{hit}");
    assert!(text(&reason["location"]).starts_with("tick"), "{hit}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "tick", "{bt}");
    assert_eq!(bt["frames"][1]["symbol"], "ticker", "{bt}");
    let again = cont(&state).await;
    assert_eq!(again["stop_reason"]["kind"], "breakpoint", "{again}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["ok"], true, "{detached}");
    let before = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "detach must leave the process running"
    );
    for tid in [current, reason["tid"].as_i64().unwrap()] {
        let s = thread_state(child.0.id(), tid);
        assert!(
            matches!(s, Some('S' | 'R')),
            "thread {tid} runs after detach, not stopped: {s:?}"
        );
    }
    assert!(before.contains(") Z "), "{before}");
    // Detached cleanly: it can be attached again.
    let reattached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(reattached["leader_exited"], true, "{reattached}");
    tool(&state, "detach", json!({})).await;
}

/// TracerPid of `pid` (`None` once it is gone).
fn tracer_of(pid: u32) -> Option<i64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("TracerPid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// A worker's `execve` under a zombie leader (#593) hands it the leader's pid. The
/// session takes it in as the traced leader, as for any worker's exec: the breakpoint
/// is planted again in the new image and hit there, and `detach` lets it run untraced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_follows_a_worker_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-exec", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let child = spawn_with_zombie_leader(&root, "zl");
    let pid = child.0.id() as i64;
    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["leader_exited"], true, "{attached}");
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "go_exec", "data": "01000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");

    let hit = cont(&state).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{hit}");
    assert_eq!(
        reason["tid"].as_i64(),
        Some(pid),
        "the exec'd thread has the pid: {hit}"
    );
    assert!(text(&reason["location"]).starts_with("tick"), "{hit}");
    assert!(hit.to_string().contains("breakpoints_reresolved"), "{hit}");
    let threads = tool(&state, "list_threads", json!({})).await;
    let rows = threads["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{threads}");
    assert_eq!(rows[0]["traced"], true, "{threads}");
    let again = cont(&state).await;
    assert_eq!(again["stop_reason"]["kind"], "breakpoint", "{again}");

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["ok"], true, "{detached}");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let s = thread_state(child.0.id(), pid);
    assert!(matches!(s, Some('S' | 'R')), "runs after detach: {s:?}");
    assert_eq!(tracer_of(child.0.id()), Some(0), "untraced after detach");
}

/// Attached through the workers of a zombie leader (#593), the process's own end is
/// reported with its status under either `stop_at_exit` mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_reports_the_exit_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-exit", "zl", ZOMBIE_LEADER_FIXTURE).await;
    for mode in ["never", "process"] {
        let mut child = spawn_with_zombie_leader(&root, "zl");
        let pid = child.0.id() as i64;
        let attached = tool(
            &state,
            "attach",
            json!({ "pid": pid, "stop_at_exit": mode }),
        )
        .await;
        assert_eq!(attached["leader_exited"], true, "{mode}: {attached}");
        let wrote = tool(
            &state,
            "write_memory",
            json!({ "addr": "go_exit", "data": "07000000" }),
        )
        .await;
        assert_eq!(wrote["ok"], true, "{mode}: {wrote}");
        let mut stop = cont(&state).await;
        if mode == "process" {
            assert_eq!(stop["stop_reason"]["kind"], "exiting", "{mode}: {stop}");
            assert_eq!(stop["stop_reason"]["exit_code"], 7, "{mode}: {stop}");
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exited", "{mode}: {stop}");
        assert_eq!(stop["stop_reason"]["exit_code"], 7, "{mode}: {stop}");
        let listed = tool(&state, "list_targets", json!({})).await;
        assert_eq!(listed["targets"], json!([]), "{mode}: {listed}");
        let status = child.0.wait().expect("wait");
        assert_eq!(status.code(), Some(7), "{mode}");
    }
}

/// A process that has fully exited (a zombie nobody reaped) cannot be attached: the
/// error says so instead of blaming Yama (#593).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_to_an_exited_process_names_the_zombie_not_yama() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("attach-zombie-process", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let stat = format!("/proc/{}/stat", child.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&stat).is_ok_and(|s| s.contains(") Z ")) {
        assert!(std::time::Instant::now() < deadline, "true never exited");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let refused = call_tool("attach", json!({ "pid": child.id() }), &state).await;
    let err = format!("{:#}", refused.expect_err("attach to a zombie must fail"));
    let _ = child.wait();
    assert!(err.contains("has exited"), "{err}");
    assert!(!err.contains("ptrace_scope"), "{err}");
}

/// `parent <wait_us> <fds>` forks the target and reports on stdout `pid <pid>`, then
/// `exit <code>` or `signal <sig>` once it has reaped it, so a test sees what the
/// target's real parent gets. The target runs two raw `clone` threads (no CLONE_FILES:
/// its leader keeps a file table of its own) ticking and sleeping, holds `<fds>` more
/// descriptors, waits `<wait_us>`, says `ready`, and ends its leader alone with
/// SYS_exit. Closing that table keeps the leader inside its exit, past where it could
/// take a signal, for milliseconds: a PTRACE_ATTACH landing then sees its SIGSTOP never
/// taken (#609). `go_exit` makes the ticking thread `exit_group(go_exit)`.
const LEADER_EXIT_RACE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

volatile int marker = 0x5a17;
volatile int go_exit;
volatile unsigned long ticks;
static char stacks[2][65536] __attribute__((aligned(16)));

__attribute__((noinline)) void tick(void) { ticks++; }

static void nap_ms(long ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000};
    syscall(SYS_nanosleep, &ts, 0);
}

static int ticker(void *arg) {
    (void)arg;
    for (;;) {
        tick();
        if (go_exit)
            syscall(SYS_exit_group, go_exit);
        nap_ms(2);
    }
}

static int sleeper(void *arg) {
    (void)arg;
    for (;;)
        nap_ms(1000);
}

static void say(const char *line) {
    if (write(1, line, strlen(line)) < 0)
        _exit(2);
}

static void target(long wait_us, long fds) {
    int flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
    if (clone(ticker, stacks[0] + sizeof stacks[0], flags, 0) < 0 ||
        clone(sleeper, stacks[1] + sizeof stacks[1], flags, 0) < 0)
        _exit(3);
    struct rlimit lim;
    getrlimit(RLIMIT_NOFILE, &lim);
    if (lim.rlim_max != RLIM_INFINITY && (rlim_t)fds + 64 > lim.rlim_max)
        fds = (long)lim.rlim_max - 64;
    lim.rlim_cur = lim.rlim_max;
    setrlimit(RLIMIT_NOFILE, &lim);
    long held = 0;
    while (held < fds && dup(0) >= 0)
        held++;
    usleep(wait_us);
    char line[32];
    snprintf(line, sizeof line, "ready %ld\n", held);
    say(line);
    syscall(SYS_exit, 0);
}

int main(int argc, char **argv) {
    if (argc < 4 || strcmp(argv[1], "parent"))
        return 1;
    int pid = fork();
    if (pid == 0)
        target(atol(argv[2]), atol(argv[3]));
    char line[64];
    snprintf(line, sizeof line, "pid %d\n", pid);
    say(line);
    int st;
    while (waitpid(pid, &st, 0) != pid)
        ;
    if (WIFEXITED(st))
        snprintf(line, sizeof line, "exit %d\n", WEXITSTATUS(st));
    else
        snprintf(line, sizeof line, "signal %d\n", WTERMSIG(st));
    say(line);
    return 0;
}
"#;

/// The `parent` of `LEADER_EXIT_RACE_FIXTURE` and its target, both SIGKILLed when
/// dropped (a failed assertion included), with the lines the parent writes.
struct RaceTarget {
    parent: std::process::Child,
    pid: i32,
    lines: std::sync::mpsc::Receiver<String>,
}

impl RaceTarget {
    fn spawn(root: &Path, wait_us: u32, fds: u32) -> RaceTarget {
        use std::io::BufRead;
        let mut parent = std::process::Command::new(root.join("race"))
            .args(["parent", &wait_us.to_string(), &fds.to_string()])
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn race");
        let out = std::io::BufReader::new(parent.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut target = RaceTarget {
            parent,
            pid: 0,
            lines,
        };
        let first = target.line("pid");
        target.pid = first["pid ".len()..].parse().expect("pid line");
        target
    }

    /// The parent's next line, which must start with `word` (a `ready` line not asked
    /// for is skipped).
    fn line(&self, word: &str) -> String {
        loop {
            let line = self
                .lines
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|e| panic!("no `{word}` line from race {}: {e}", self.pid));
            if word != "ready" && line.starts_with("ready") {
                continue;
            }
            assert!(line.starts_with(word), "expected `{word}`, got `{line}`");
            return line;
        }
    }
}

impl Drop for RaceTarget {
    fn drop(&mut self) {
        if self.pid > 0 {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
        let _ = self.parent.kill();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(self.parent.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// #609: a leader that ends (SYS_exit, as `pthread_exit` does) 0-4 ms after the
/// target starts, against attaches at varied times. Half the targets close a large file
/// table on the way out, so the attach often lands while the leader is inside its exit:
/// PTRACE_ATTACH succeeds, its SIGSTOP is never taken, and the leader becomes a traced
/// zombie that no blocking wait reports while the other threads live. Every attach
/// returns in bounded time, normally or through the live threads (`leader_exited`); a
/// worker's breakpoint hits; detach leaves no live thread stopped or traced and the
/// target running; and the end, in the session or after the detach, reaches the real
/// parent with its status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_while_the_leader_exits_never_wedges_the_tracer() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("attach-leader-exit-race", "race", LEADER_EXIT_RACE_FIXTURE).await;
    let (mut normal, mut untraced_leader, mut traced_leader) = (0, 0, 0);
    let mut wide_windows = 0;
    for i in 0..96u32 {
        let wide = i % 2 == 1;
        let wait_us = (i * 397) % 4000;
        let target = RaceTarget::spawn(&root, wait_us, if wide { 1_000_000 } else { 0 });
        let pid = target.pid;
        if wide {
            let ready = target.line("ready");
            if ready["ready ".len()..].parse::<u32>().unwrap_or(0) >= 100_000 {
                wide_windows += 1;
            }
            std::thread::sleep(std::time::Duration::from_micros(u64::from((i * 37) % 400)));
        } else {
            std::thread::sleep(std::time::Duration::from_micros(u64::from(
                (i * 131) % 3000,
            )));
        }
        let started = std::time::Instant::now();
        let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "attach {i} took {:?}: {attached}",
            started.elapsed()
        );
        if attached["leader_exited"] == true {
            let leader_tracer = thread_rows(pid)
                .iter()
                .find(|r| r.0 == i64::from(pid))
                .map(|r| r.2);
            if leader_tracer.is_some_and(|t| t != 0) {
                traced_leader += 1;
            } else {
                untraced_leader += 1;
            }
            assert_ne!(
                attached["current_tid"].as_i64(),
                Some(i64::from(pid)),
                "{attached}"
            );
        } else {
            normal += 1;
        }
        let read = bounded(
            &state,
            "read_memory",
            json!({ "addr": "marker", "len": 4 }),
            pid,
        )
        .await;
        assert_eq!(read["data_hex"], "175a0000", "{i}: {read} after {attached}");
        let bp = bounded(&state, "set_breakpoint", json!({ "addr": "tick" }), pid).await;
        let hit = bounded(&state, "continue", json!({}), pid).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "{i}: {hit} after {attached}");
        assert_ne!(reason["tid"].as_i64(), Some(i64::from(pid)), "{i}: {hit}");
        bounded(&state, "remove_breakpoint", json!({ "id": bp["id"] }), pid).await;

        if i % 3 == 2 {
            // The process ends in the session: reported with its code, and its real
            // parent reaps it with the same.
            let wrote = bounded(
                &state,
                "write_memory",
                json!({ "addr": "go_exit", "data": "07000000" }),
                pid,
            )
            .await;
            assert_eq!(wrote["ok"], true, "{wrote}");
            let mut stops = Vec::new();
            let end = loop {
                let stop = bounded(&state, "continue", json!({}), pid).await;
                let kind = text(&stop["stop_reason"]["kind"]).to_string();
                stops.push(stop.clone());
                if kind != "exiting" || stops.len() > 3 {
                    break stop;
                }
            };
            assert_eq!(
                end["stop_reason"]["kind"], "exited",
                "{i}: {stops:?} after {attached}"
            );
            assert_eq!(end["stop_reason"]["exit_code"], 7, "{i}: {stops:?}");
            assert_eq!(target.line("exit"), "exit 7", "{i}");
            continue;
        }

        let detached = bounded(&state, "detach", json!({}), pid).await;
        assert_eq!(detached["ok"], true, "{detached}");
        std::thread::sleep(std::time::Duration::from_millis(30));
        let rows = thread_rows(pid);
        let live: Vec<_> = rows.iter().filter(|r| !matches!(r.1, 'Z' | 'X')).collect();
        assert_eq!(
            live.len(),
            2,
            "{i}: both threads run on after detach: {rows:?}"
        );
        for (tid, s, tracer) in live {
            assert!(
                matches!(s, 'S' | 'R') && *tracer == 0,
                "{i}: thread {tid} runs untraced after detach: {rows:?} (attach {attached})"
            );
        }
        // The process's end reaches its real parent, a traced exited leader included.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(target.line("signal"), "signal 15", "{i} after {attached}");
    }
    eprintln!(
        "attach race: normal={normal} untraced_leader={untraced_leader} traced_leader={traced_leader} wide_windows={wide_windows}"
    );
    if wide_windows > 0 {
        assert!(traced_leader > 0, "no attach landed inside a leader's exit");
    }
}

/// A `LEADER_EXIT_RACE_FIXTURE` target attached while its leader was inside its exit,
/// so the leader stays traced as a zombie (#609), then detached: the leftover poller
/// holds the leader for reaping. Retried until an attach lands in that window.
async fn detached_traced_zombie_leader(state: &Arc<Mutex<AppState>>, root: &Path) -> RaceTarget {
    for _ in 0..10 {
        let target = RaceTarget::spawn(root, 0, 1_000_000);
        let pid = target.pid;
        target.line("ready");
        let attached = bounded(state, "attach", json!({ "pid": pid }), pid).await;
        let traced = leader_tracer(pid).is_some_and(|t| t != 0);
        bounded(state, "detach", json!({}), pid).await;
        if attached["leader_exited"] == true && traced {
            return target;
        }
    }
    panic!("no attach landed inside a leader's exit in 10 tries");
}

/// TracerPid of the thread-group leader `pid` (the tracing thread's tid).
fn leader_tracer(pid: i32) -> Option<i64> {
    thread_rows(pid)
        .into_iter()
        .find(|r| r.0 == i64::from(pid))
        .map(|r| r.2)
}

/// The parent's one report of its target's end, and nothing after it.
fn reported_once(target: &RaceTarget, want: &str) {
    assert_eq!(target.line(want.split(' ').next().unwrap()), want);
    let more = target
        .lines
        .recv_timeout(std::time::Duration::from_millis(300));
    assert!(more.is_err(), "a second report: {more:?}");
}

/// A session attaching again to a process whose exited leader an earlier session
/// traced and detached from (#609, #612) owns that leader again: the process's end,
/// in the session, by `reset`, or after another detach, reaches the real parent once,
/// with its status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattach_owns_a_traced_exited_leader_and_reaps_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("reattach-zombie-leader", "race", LEADER_EXIT_RACE_FIXTURE).await;
    for end in ["exit", "reset", "detach"] {
        let target = detached_traced_zombie_leader(&state, &root).await;
        let pid = target.pid;
        let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        assert_eq!(attached["leader_exited"], true, "{end}: {attached}");
        assert!(
            leader_tracer(pid).is_some_and(|t| t != 0),
            "{end}: {:?}",
            thread_rows(pid)
        );
        let bp = bounded(&state, "set_breakpoint", json!({ "addr": "tick" }), pid).await;
        let hit = bounded(&state, "continue", json!({}), pid).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{end}: {hit}");
        bounded(&state, "remove_breakpoint", json!({ "id": bp["id"] }), pid).await;
        match end {
            "exit" => {
                bounded(
                    &state,
                    "write_memory",
                    json!({ "addr": "go_exit", "data": "07000000" }),
                    pid,
                )
                .await;
                let mut stop = bounded(&state, "continue", json!({}), pid).await;
                if stop["stop_reason"]["kind"] == "exiting" {
                    stop = bounded(&state, "continue", json!({}), pid).await;
                }
                assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
                assert_eq!(stop["stop_reason"]["exit_code"], 7, "{stop}");
                reported_once(&target, "exit 7");
            }
            "reset" => {
                bounded(&state, "reset", json!({}), pid).await;
                reported_once(&target, "signal 9");
            }
            _ => {
                bounded(&state, "detach", json!({}), pid).await;
                unsafe { libc::kill(pid, libc::SIGTERM) };
                reported_once(&target, "signal 15");
            }
        }
    }
}

/// A worker sits in `vfork` (uninterruptible) for 14 s while the leader ticks; once
/// its child exits, the worker ticks `tick2`.
const WORKER_VFORK_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

volatile unsigned long ticks, ticks2;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void tick2(void) { ticks2++; }

static void *worker(void *arg) {
    (void)arg;
    if (vfork() == 0) {
        sleep(14);
        _exit(0);
    }
    for (;;) {
        tick2();
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    pthread_create(&t, 0, worker, 0);
    for (;;) {
        tick();
        usleep(2000);
    }
}
"#;

/// #612: a worker in uninterruptible sleep takes its attach SIGSTOP only when the sleep
/// ends. Attach waits for it rather than leave it untraced: an untraced thread would
/// die of the first int3 it meets, and the target with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_waits_for_a_worker_in_a_long_vfork() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-worker-vfork", "wv", WORKER_VFORK_FIXTURE).await;
    let mut child = KilledOnDrop(
        std::process::Command::new(root.join("wv"))
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn wv"),
    );
    let pid = child.0.id() as i32;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid)
        .iter()
        .any(|r| r.0 != i64::from(pid) && r.1 == 'D')
    {
        assert!(
            std::time::Instant::now() < deadline,
            "worker never in vfork"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let rows = thread_rows(pid);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.2 != 0),
        "every thread traced: {rows:?} after {attached}"
    );
    bounded(&state, "set_breakpoint", json!({ "addr": "tick2" }), pid).await;
    for _ in 0..3 {
        let hit = bounded(&state, "continue", json!({}), pid).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "{hit}");
        assert_ne!(reason["tid"].as_i64(), Some(i64::from(pid)), "{hit}");
    }
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "target alive"
    );
    bounded(&state, "detach", json!({}), pid).await;
}

/// `VFORK_SIGNAL_FIXTURE` run for `ms` after its vfork, attached while it sleeps in
/// `vfork`: `send(pid)` runs once it is traced, then the vfork child is let go. Returns
/// the state, the child, `attach`'s result and how long attach took after the release.
async fn attach_around_vfork(
    name: &str,
    ms: u32,
    send: impl FnOnce(i32),
) -> (
    Arc<Mutex<AppState>>,
    std::process::Child,
    Value,
    std::time::Duration,
) {
    use std::io::Write;
    let (state, root) = pthread_state(name, "vsig", VFORK_SIGNAL_FIXTURE).await;
    let mut child = std::process::Command::new(root.join("vsig"))
        .arg(ms.to_string())
        .current_dir(&root)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn vsig");
    let pid = child.id() as i32;
    let vfork_nr = libc::SYS_vfork.to_string();
    let started = std::time::Instant::now();
    while std::fs::read_to_string(format!("/proc/{pid}/syscall"))
        .unwrap_or_default()
        .split_whitespace()
        .next()
        != Some(vfork_nr.as_str())
    {
        assert!(
            started.elapsed().as_secs() < 10,
            "pid {pid} never reached vfork"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // attach waits for the SIGSTOP, which comes only once the vfork child is gone.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    while proc_status(pid.into(), "TracerPid:").as_deref() == Some("0") {
        assert!(started.elapsed().as_secs() < 10, "pid {pid} never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    send(pid);
    let released = std::time::Instant::now();
    child.stdin.take().unwrap().write_all(b"g").unwrap();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    (state, child, attached, released.elapsed())
}

/// Continue to the breakpoint on `after` (no SIGSTOP stop on the way), then to the
/// exit: 7 if a handler ran.
async fn after_then_exit_code(state: &Arc<Mutex<AppState>>, attached: &Value) -> Value {
    tool(state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(state).await;
    assert_eq!(
        stop["stop_reason"]["kind"], "breakpoint",
        "{attached} then {stop}"
    );
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("after"),
        "{stop}"
    );
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    exit["stop_reason"]["exit_code"].clone()
}

/// To the thread itself (private queue, like the attach SIGSTOP): dequeued first.
fn tgkill_usr1(pid: i32) {
    unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
}

/// A signal queued to the target before the attach SIGSTOP comes out first (#588):
/// attach passes it and delivers it on the first resume, and that resume does not
/// report the SIGSTOP. Deterministic: the target sleeps in `vfork` while the attach
/// queues its SIGSTOP and the test a SIGUSR1 (lower-numbered, so dequeued first), and
/// both wait for the vfork child to let it go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_passes_a_signal_queued_before_its_sigstop_and_delivers_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, _) =
        attach_around_vfork("debug-attach-queued-signal", 0, tgkill_usr1).await;
    // The handler ran: SIGUSR1 was delivered, not dropped.
    assert_eq!(after_then_exit_code(&state, &attached).await, 7);
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    let _ = child.wait();
}

/// A SIGCONT sent around the attach discards the queued attach SIGSTOP: attach keeps
/// the signal stop at hand as its own instead of waiting for a SIGSTOP that never comes
/// while the target runs on. The vfork child's SIGCHLD (shared queue, like the
/// SIGCONT, and lower-numbered) comes first; the SIGCONT stop follows on the first
/// `continue`, and it reaches the handler. No SIGSTOP stop at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_does_not_wait_for_a_sigstop_a_sigcont_discarded() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, took) =
        attach_around_vfork("debug-attach-sigcont", 3000, |pid| unsafe {
            libc::kill(pid, libc::SIGCONT);
        })
        .await;
    assert!(
        took < std::time::Duration::from_secs(1),
        "attach took {took:?}: {attached}"
    );
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let mut stops = Vec::new();
    let exit = loop {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_ne!(
            reason["signal"], "SIGSTOP",
            "{attached} then {stops:?} {stop}"
        );
        stops.push(stop.to_string());
        match text(&reason["kind"]) {
            "signal" | "breakpoint" if stops.len() < 6 => {}
            _ => break stop,
        }
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{stops:?}");
    // The SIGCONT handler ran: delivered, not dropped.
    assert_eq!(exit["stop_reason"]["exit_code"], 7, "{stops:?}");
    let _ = child.wait();
}

/// A signal held at attach goes with a detach before any resume: not lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_right_after_attach_delivers_the_held_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, _) =
        attach_around_vfork("debug-attach-detach-signal", 0, tgkill_usr1).await;
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    tool(&state, "detach", json!({})).await;
    let status = child.wait().expect("wait vsig");
    assert_eq!(
        status.code(),
        Some(7),
        "the SIGUSR1 handler ran: {status:?}"
    );
}

/// Built as `xl` (the launcher) and `xn` (`-DNEW`, the image it execs). `xl <MiB>
/// <delay_us> <path>` dirties that much memory, writes one byte to stdout, waits
/// `delay_us` and execs `path`: the old image's teardown in `execve` holds
/// `cred_guard_mutex` long enough that an attach sent on that byte, arriving while it
/// is held, waits on the mutex and lands once the new image is mapped, before the exec
/// is reported. The delay lets the test move the exec onto its attach (#906). The new
/// image gets up to 150000 empty arguments, so the exec reports itself milliseconds
/// after it releases the mutex, not microseconds: under load the attach it woke there
/// was often run only after that report (#1012).
const EXEC_ATTACH_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>
__attribute__((noinline)) int after_exec(void) { return 5; }
int main(int argc, char **argv) {
#ifdef NEW
    (void)argc; (void)argv;
    /* An attach that comes late, under load, still stops it before after_exec. */
    usleep(300000);
    return after_exec();
#else
    if (argc < 4) return 1;
    size_t len = (size_t)atoi(argv[1]) << 20;
    char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return 1;
    madvise(p, len, MADV_NOHUGEPAGE);
    memset(p, 1, len);
    /* Many empty arguments: the new image's stack gets a pointer to each after the exec
       let go of cred_guard_mutex and before it reports itself (create_elf_tables), so
       an attach that waited on that mutex, or comes in then, lands before the exec's
       SIGTRAP, as the scheduler takes its time to run it (#1012). Within the kernel's
       limit, a quarter of the stack limit for the strings and their pointers. */
    struct rlimit rl;
    size_t args = 150000;
    if (getrlimit(RLIMIT_STACK, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY) {
        size_t fit = rl.rlim_cur / 4 > 65536 ? (rl.rlim_cur / 4 - 65536) / 9 : 0;
        if (fit < args) args = fit;
    }
    char **av = calloc(args + 2, sizeof *av);
    if (!av) return 1;
    av[0] = argv[3];
    for (size_t i = 1; i <= args; i++) av[i] = "";
    if (write(1, "r", 1) != 1) return 1;
    usleep((useconds_t)atoi(argv[2]));
    execv(argv[3], av);
    return 1;
#endif
}
"#;

/// Attach in the middle of `execve` (#588): the legacy exec SIGTRAP comes before the
/// attach SIGSTOP. attach must report the new image and absorb both, so the first
/// `continue` runs to the next breakpoint with no SIGSTOP stop. Every attempt that
/// attached once the exec had begun checks that; attempts that attached before it are
/// dropped. At least one must have attached mid-exec (`exec_during_attach`).
///
/// Where the window falls against the attach depends on the machine and its load (#906:
/// on a 16-vCPU VM, kernel 7.0, it is a few tens of microseconds around an exec delay of
/// 250-300 us, and under the suite every attach with no delay came after the exec). So
/// the attempts bisect the exec's delay after the byte between one whose attach came
/// after the exec (`lo`) and one whose attach came before it (`hi`); once the two meet,
/// they widen again and the search goes on around the edge, until an attach lands
/// inside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_mid_exec_absorbs_the_exec_sigtrap_and_its_own_sigstop() {
    use std::io::Read;
    const ATTEMPTS: usize = 40;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-attach-mid-exec", "xl", EXEC_ATTACH_FIXTURE).await;
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-DNEW", "-o", "xn", "xl.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "xn fixture build failed");
    let new_image = root.join("xn");
    let (mut mid_exec, mut after_exec, mut before_exec) = (0, 0, 0);
    // The exec's delay after the byte, in microseconds (below 0: the attach's, #1012):
    // the last one too short (`lo`) and the last one too long (`hi`, None before the
    // first).
    let (mut delay, mut lo, mut hi): (i64, i64, Option<i64>) = (0, 0, None);
    let next = |lo: &mut i64, hi: &mut Option<i64>| -> i64 {
        match *hi {
            // Capped: a fixture that sleeps longer only stretches the test.
            None => (*lo * 2).clamp(50, 200_000),
            Some(h) => {
                if h <= *lo + 4 {
                    // Met: the edge moves with load, so look around it again.
                    *lo -= 50;
                    *hi = Some(h + 50);
                }
                (*lo + hi.unwrap()) / 2
            }
        }
    };
    let mut tried = Vec::new();
    for attempt in 0..ATTEMPTS {
        tried.push(delay);
        let mut child = std::process::Command::new(root.join("xl"))
            .arg("384")
            .arg(delay.max(0).to_string())
            .arg(&new_image)
            .current_dir(&root)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn xl");
        let mut ready = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        if delay < 0 {
            // The exec starts with no delay, and the attach waits instead.
            std::thread::sleep(std::time::Duration::from_micros(delay.unsigned_abs()));
        }
        let attached = tool(&state, "attach", json!({ "pid": child.id() as i64 })).await;
        // Read at the attach stop: the image it stopped in.
        if !Path::new(text(&attached["binary"])).ends_with("xn") {
            // Attached before the exec began: not this case. Exec sooner next time.
            before_exec += 1;
            hi = Some(delay);
            lo = lo.min(delay);
            delay = next(&mut lo, &mut hi);
            tool(&state, "reset", json!({})).await;
            let _ = child.wait();
            continue;
        }
        after_exec += 1;
        if attached["exec_during_attach"] == true {
            mid_exec += 1;
        } else {
            // Attached after the exec was over: exec later next time.
            lo = delay;
            if hi.is_some_and(|h| h < delay) {
                hi = None;
            }
            delay = next(&mut lo, &mut hi);
        }
        tool(&state, "set_breakpoint", json!({ "addr": "after_exec" })).await;
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "attempt {attempt}: {attached} then {stop}"
        );
        let exit = cont(&state).await;
        assert_eq!(
            exit["stop_reason"]["exit_code"], 5,
            "attempt {attempt}: {exit}"
        );
        // Reported in the new image.
        assert!(
            Path::new(text(&attached["binary"])).ends_with("xn"),
            "attempt {attempt}: {attached}"
        );
        let _ = child.wait();
        if mid_exec > 0 {
            break;
        }
    }
    eprintln!(
        "attach mid-exec: {mid_exec} of {after_exec} attaches after the exec began, \
         {before_exec} before it; exec delays (us) {tried:?}"
    );
    assert!(
        mid_exec > 0,
        "no attach landed mid-exec in {ATTEMPTS} attempts ({after_exec} after the exec, \
         {before_exec} before it; exec delays (us) {tried:?})"
    );
}
