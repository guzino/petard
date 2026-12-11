// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Syscall catchpoints (#480): `catch_syscall` at entry and exit with decoded arguments
//! and results, filters by name, number, thread and condition, logging, exec.

use super::*;

/// `calls`: a write to a pipe with no reader (SIGPIPE ignored), a raw `syscall`
/// instruction for getpid, three opens of a missing file and two of /proc/self/stat.
/// `threads`: a worker makes three getppid calls while main makes 2000. `exec`: execs
/// itself as `child`, which makes one getppid call. `sleep`: a raw 400 ms nanosleep.
/// `spin`: 100000 getppid calls. `efault`: an openat of a path that runs into a
/// PROT_NONE page (#851), which fails with EFAULT. `wonly`: an openat of a missing path in
/// a write-only page. `sleep32`: `sleep` as an i386 call (`int 0x80`). `openloop N M`:
/// M single-page mappings, then N openat calls of a missing file (`openloop N M bad`: of
/// the bad pointer 1, which fails with EFAULT).
const CATCH_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static long raw_getpid(void) {
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "0"(39L) : "rcx", "r11", "memory");
    return r;
}

void *worker(void *arg) {
    (void)arg;
    for (int i = 0; i < 3; i++) {
        syscall(SYS_getppid);
        usleep(1000);
    }
    return 0;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "calls";
    if (!strcmp(mode, "calls")) {
        signal(SIGPIPE, SIG_IGN);
        int p[2];
        if (pipe(p)) return 3;
        close(p[0]);
        dup2(p[1], 7);
        long w = write(7, "SECRET", 6);
        long pid = raw_getpid();
        for (int i = 0; i < 3; i++) {
            int fd = open("missing.txt", O_RDONLY | O_CLOEXEC);
            if (fd >= 0) close(fd);
        }
        for (int i = 0; i < 2; i++) {
            int fd = open("/proc/self/stat", O_RDONLY);
            if (fd >= 0) close(fd);
        }
        printf("w=%ld pid=%ld\n", w, pid);
        return 0;
    }
    if (!strcmp(mode, "threads")) {
        pthread_t t;
        pthread_create(&t, 0, worker, 0);
        for (int i = 0; i < 2000; i++) syscall(SYS_getppid);
        pthread_join(t, 0);
        printf("joined\n");
        return 0;
    }
    if (!strcmp(mode, "exec")) {
        char *args[] = {argv[0], "child", "two words", 0};
        execv("/proc/self/exe", args);
        return 1;
    }
    if (!strcmp(mode, "child")) {
        syscall(SYS_getppid);
        printf("child %s\n", argc > 2 ? argv[2] : "");
        return 0;
    }
    if (!strcmp(mode, "sleep")) {
        struct timespec ts = {0, 400 * 1000 * 1000};
        long r = syscall(SYS_nanosleep, &ts, 0);
        printf("slept %ld\n", r);
        return 0;
    }
    if (!strcmp(mode, "efault")) {
        char *m = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m == MAP_FAILED) return 4;
        memset(m + 4096 - 40, 'a', 40);
        mprotect(m + 4096, 4096, PROT_NONE);
        long r = syscall(SYS_openat, AT_FDCWD, m + 4096 - 40, O_RDONLY);
        printf("openat %ld\n", r);
        return 0;
    }
    if (!strcmp(mode, "wonly")) {
        char *m = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m == MAP_FAILED) return 4;
        strcpy(m, "wonly-missing.txt");
        mprotect(m, 4096, PROT_WRITE);
        long r = syscall(SYS_openat, AT_FDCWD, m, O_RDONLY);
        printf("openat %ld\n", r);
        return 0;
    }
    if (!strcmp(mode, "sleep32")) {
        int *ts = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_32BIT,
                       -1, 0);
        if (ts == MAP_FAILED) return 4;
        ts[0] = 0;
        ts[1] = 400 * 1000 * 1000;
        long r;
        __asm__ volatile("int $0x80" : "=a"(r) : "0"(162L), "b"(ts), "c"(0L) : "memory");
        printf("slept %ld\n", r);
        return 0;
    }
    if (!strcmp(mode, "openloop")) {
        int n = argc > 2 ? atoi(argv[2]) : 0;
        int maps = argc > 3 ? atoi(argv[3]) : 0;
        /* One mapping per page: neighbours alternate protections, so none merge. */
        char *m = maps ? mmap(0, 4096L * maps, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) : 0;
        if (m == MAP_FAILED) return 4;
        for (int i = 1; i < maps; i += 2) mprotect(m + 4096L * i, 4096, PROT_READ);
        const char *path = argc > 4 && !strcmp(argv[4], "bad") ? (const char *)1 : "missing.txt";
        for (int i = 0; i < n; i++) {
            int fd = open(path, O_RDONLY);
            if (fd >= 0) close(fd);
        }
        printf("looped %d\n", n);
        return 0;
    }
    if (!strcmp(mode, "spin")) {
        for (int i = 0; i < 100000; i++) syscall(SYS_getppid);
        return 0;
    }
    return 2;
}
"#;

/// Launch `catch_fx <mode>` and run it to `main`, past the dynamic loader's calls.
async fn at_main(state: &Arc<Mutex<AppState>>, mode: &str) {
    at_main_with(state, json!([mode])).await;
}

/// `at_main` with the whole argument list.
async fn at_main_with(state: &Arc<Mutex<AppState>>, args: Value) {
    tool(
        state,
        "launch",
        // Each run sets its own catchpoints: none kept from the run before (#438).
        json!({ "binary": "catch_fx", "args": args, "breakpoints": "none" }),
    )
    .await;
    let bp = tool(state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    tool(state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
}

async fn run_to_exit(state: &Arc<Mutex<AppState>>) -> Value {
    for _ in 0..8 {
        let stop = cont(state).await;
        if matches!(text(&stop["stop_reason"]["kind"]), "exited" | "signaled") {
            return stop;
        }
    }
    panic!("target did not exit");
}

/// The current thread, as `list_threads` marks it.
async fn current_thread(state: &Arc<Mutex<AppState>>) -> i64 {
    let threads = tool(state, "list_threads", json!({})).await;
    threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["current"] == true)
        .and_then(|t| t["tid"].as_i64())
        .unwrap_or_else(|| panic!("no current thread: {threads}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_entry_exit_and_log() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-480-catch", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "calls").await;

    // By name with a condition: the write to fd 7 that fails with EPIPE, at its exit.
    let write = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": "arg0 == 7 && errno == 32" }),
    )
    .await;
    assert_eq!(write["kind"], "syscall", "{write}");
    assert_eq!(write["when"], "exit", "{write}");
    assert_eq!(write["syscalls"][0]["nr"], 1, "{write}");
    // By number: the raw `syscall` instruction for getpid (39), at its entry.
    let getpid = tool(
        &state,
        "catch_syscall",
        json!({ "numbers": [39], "when": "entry" }),
    )
    .await;
    // openat at entry and exit.
    let openat = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["openat"], "when": "both" }),
    )
    .await;

    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "syscall", "{stop}");
    assert_eq!(r["breakpoint_id"], write["id"], "{stop}");
    let sc = &r["syscall"];
    assert_eq!(sc["name"], "write", "{stop}");
    assert_eq!(sc["when"], "exit", "{stop}");
    assert_eq!(sc["args"][0], 7, "{stop}");
    assert_eq!(sc["ret"], -32, "{stop}");
    assert_eq!(sc["errno"], 32, "{stop}");
    assert_eq!(sc["errno_name"], "EPIPE", "{stop}");
    assert_eq!(sc["decoded"]["fd"], 7, "{stop}");
    assert!(
        text(&sc["decoded"]["fd_path"]).starts_with("pipe:["),
        "{stop}"
    );
    assert_eq!(sc["decoded"]["count"], 6, "{stop}");
    // The buffer's address only, never its bytes.
    assert!(!stop.to_string().contains("SECRET"), "{stop}");
    assert_eq!(
        r["tid"].as_i64(),
        Some(current_thread(&state).await),
        "{stop}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["orig_rax"], 1, "{regs}");

    // The raw syscall instruction: no libc wrapper to break on. The kernel queues the
    // write's SIGPIPE after its exit stop; a traced thread stops for it although the
    // program ignores it, and it is dropped on resume.
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGPIPE", "{stop}");
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "syscall", "{stop}");
    assert_eq!(r["breakpoint_id"], getpid["id"], "{stop}");
    assert_eq!(r["syscall"]["name"], "getpid", "{stop}");
    assert_eq!(r["syscall"]["when"], "entry", "{stop}");
    assert!(r["syscall"].get("ret").is_none(), "{stop}");

    // openat: entry with the path and flags decoded, then the exit with ENOENT.
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(stop["stop_reason"]["breakpoint_id"], openat["id"], "{stop}");
    assert_eq!(sc["when"], "entry", "{stop}");
    assert_eq!(sc["decoded"]["dirfd"], "AT_FDCWD", "{stop}");
    assert_eq!(sc["decoded"]["pathname"], "missing.txt", "{stop}");
    assert_eq!(sc["decoded"]["flags"], "O_RDONLY|O_CLOEXEC", "{stop}");
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(sc["when"], "exit", "{stop}");
    assert_eq!(sc["errno_name"], "ENOENT", "{stop}");
    assert_eq!(sc["ret"], -2, "{stop}");
    assert_eq!(sc["decoded"]["pathname"], "missing.txt", "{stop}");
    assert!(sc.get("entry_seen").is_none(), "{stop}");

    // Logging instead: per-path counts in hit_summary, no more stops.
    tool(&state, "remove_breakpoint", json!({ "id": openat["id"] })).await;
    let log = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["openat"], "action": "log" }),
    )
    .await;
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    let listed: Vec<u64> = limits["syscall_catches"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_u64())
        .collect();
    assert!(listed.contains(&log["id"].as_u64().unwrap()), "{limits}");
    // The run to the exit stop logs without stopping; its `logged` counts the hits.
    let exiting = cont(&state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert!(
        exiting["stop_reason"]["logged"]["logged_hits"].as_u64() >= Some(4),
        "{exiting}"
    );
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let summary = tool(&state, "hit_summary", json!({ "recent": true })).await;
    let calls = summary["syscalls"].as_array().unwrap();
    let hits = |call: &str| {
        calls
            .iter()
            .find(|c| c["call"] == call)
            .and_then(|c| c["hits"].as_u64())
    };
    // Two of the missing file's three opens: the first was taken as a stop above.
    assert_eq!(
        hits("openat \"missing.txt\" -> ENOENT"),
        Some(2),
        "{summary}"
    );
    assert_eq!(
        hits("openat \"/proc/self/stat\" -> ok"),
        Some(2),
        "{summary}"
    );
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).contains("w=-1"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_scoped_to_a_thread_stops_only_that_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-480-threads", "catch_fx", CATCH_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "catch_fx", "args": ["threads"] }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "worker" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let worker = stop["stop_reason"]["tid"].as_i64().expect("tid");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["getppid"], "tid": worker }),
    )
    .await;
    assert_eq!(catch["tid"], worker, "{catch}");
    // The worker's three calls stop; main's 2000 never do.
    for i in 0..3 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "syscall", "call {i}: {stop}");
        assert_eq!(r["tid"], worker, "call {i}: {stop}");
        assert_eq!(r["syscall"]["name"], "getppid", "{stop}");
        assert!(r["syscall"]["ret"].as_i64() > Some(0), "{stop}");
        assert_eq!(current_thread(&state).await, worker, "{stop}");
    }
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).contains("joined"), "{out}");

    // Every thread: main's calls stop too, with each stop's thread the current one.
    at_main(&state, "threads").await;
    let main_tid = current_thread(&state).await;
    tool(&state, "catch_syscall", json!({ "names": ["getppid"] })).await;
    let mut tids = std::collections::BTreeSet::new();
    for _ in 0..400 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        assert_eq!(r["kind"], "syscall", "{stop}");
        let tid = r["tid"].as_i64().unwrap();
        assert_eq!(current_thread(&state).await, tid, "{stop}");
        tids.insert(tid);
        if tids.len() > 1 {
            break;
        }
    }
    assert!(tids.contains(&main_tid), "{tids:?}");
    assert!(tids.len() > 1, "the worker's calls stop too: {tids:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_across_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-480-exec", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "exec").await;
    let exec = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["execve"], "when": "both" }),
    )
    .await;
    let getppid = tool(&state, "catch_syscall", json!({ "names": ["getppid"] })).await;

    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(stop["stop_reason"]["breakpoint_id"], exec["id"], "{stop}");
    assert_eq!(sc["when"], "entry", "{stop}");
    assert_eq!(sc["decoded"]["pathname"], "/proc/self/exe", "{stop}");
    assert_eq!(sc["decoded"]["argv"][1], "child", "{stop}");
    assert_eq!(sc["decoded"]["argv"][2], "two words", "{stop}");

    // execve never returns to the old image: its exit stop is the new image's first.
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(stop["stop_reason"]["kind"], "syscall", "{stop}");
    assert_eq!(sc["name"], "execve", "{stop}");
    assert_eq!(sc["when"], "exit", "{stop}");
    assert_eq!(sc["ret"], 0, "{stop}");
    assert!(
        sc.get("entry_seen").is_none(),
        "paired with its entry: {stop}"
    );
    // Read at the entry: the old image's strings are gone now.
    assert_eq!(sc["decoded"]["argv"][1], "child", "{stop}");
    assert!(text(&sc["note"]).contains("exec succeeded"), "{stop}");

    // The catchpoints outlive the exec: the new image's getppid stops.
    let stop = cont(&state).await;
    assert_eq!(
        stop["stop_reason"]["breakpoint_id"], getppid["id"],
        "{stop}"
    );
    assert_eq!(stop["stop_reason"]["syscall"]["name"], "getppid", "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": exec["id"] })).await;
    tool(&state, "remove_breakpoint", json!({ "id": getppid["id"] })).await;
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(
        text(&out["stdout"]["text"]).contains("child two words"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_refuses_bad_specs_and_costs_nothing_once_removed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-480-cost", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "spin").await;
    for (args, want) in [
        (json!({}), "names or numbers required"),
        (json!({ "names": ["nosuchcall"] }), "unknown system call"),
        (
            json!({ "names": ["write"], "when": "later" }),
            "when must be",
        ),
        (
            json!({ "names": ["write"], "when": "entry", "condition": "ret == 1" }),
            "only at the exit stop",
        ),
        (json!({ "names": ["write"], "tid": 1 }), "not a thread"),
    ] {
        let err = call_tool("catch_syscall", args.clone(), &state)
            .await
            .expect_err("refused");
        assert!(format!("{err:#}").contains(want), "{args}: {err:#}");
    }
    // A catchpoint on a call the loop never makes: every getppid still costs two
    // syscall stops, resumed without a stop. Removed, the run is back to PTRACE_CONT.
    let idle = tool(&state, "catch_syscall", json!({ "names": ["reboot"] })).await;
    let traced = std::time::Instant::now();
    let end = run_to_exit(&state).await;
    let traced = traced.elapsed();
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert!(idle["id"].as_u64().is_some());

    at_main(&state, "spin").await;
    let plain = std::time::Instant::now();
    let end = run_to_exit(&state).await;
    let plain = plain.elapsed();
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    eprintln!(
        "catch_syscall cost: 100000 getppid in {plain:?} plain, {traced:?} with syscall stops"
    );
    assert!(
        traced > plain,
        "syscall stops cost time: {traced:?} vs {plain:?}"
    );
}

/// A call a stop interrupts (#480): the SIGSTOP of a timed-out `continue` lands while
/// the thread sleeps in nanosleep. Its exit stop shows `ERESTART_RESTARTBLOCK`, and
/// the `restart_syscall` the kernel continues it with is caught by the nanosleep
/// catchpoint (`restart_of`), entry and exit paired, until the program sees 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_pairs_a_call_across_an_interrupt_and_its_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-480-restart", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "sleep").await;
    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["nanosleep"], "when": "both" }),
    )
    .await;
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(sc["name"], "nanosleep", "{stop}");
    assert_eq!(sc["when"], "entry", "{stop}");
    // Into the sleep, then a stop 100 ms later interrupts it.
    let mut stops = Vec::new();
    let mut first = true;
    for _ in 0..8 {
        let args = if first {
            json!({ "timeout_ms": 100 })
        } else {
            json!({})
        };
        first = false;
        let stop = tool(&state, "continue", args).await;
        let r = stop["stop_reason"].clone();
        if matches!(text(&r["kind"]), "exiting" | "exited" | "signaled") {
            break;
        }
        if r["kind"] == "syscall" {
            assert_eq!(r["breakpoint_id"], catch["id"], "{stop}");
            stops.push(r["syscall"].clone());
        } else {
            assert!(
                matches!(text(&r["kind"]), "timeout" | "interrupted"),
                "{stop}"
            );
        }
    }
    let at = |name: &str, when: &str| {
        stops
            .iter()
            .position(|s| s["name"] == name && s["when"] == when)
            .unwrap_or_else(|| panic!("no {name} {when} stop: {stops:?}"))
    };
    let interrupted = at("nanosleep", "exit");
    assert_eq!(
        stops[interrupted]["errno_name"], "ERESTART_RESTARTBLOCK",
        "{stops:?}"
    );
    assert!(
        text(&stops[interrupted]["note"]).contains("interrupted"),
        "{stops:?}"
    );
    let restart = at("restart_syscall", "entry");
    assert!(restart > interrupted, "{stops:?}");
    assert_eq!(
        stops[restart]["restart_of"]["name"], "nanosleep",
        "{stops:?}"
    );
    let done = at("restart_syscall", "exit");
    assert!(done > restart, "{stops:?}");
    assert_eq!(stops[done]["ret"], 0, "{stops:?}");
    assert!(stops[done].get("entry_seen").is_none(), "{stops:?}");
    assert_eq!(stops[done]["restart_of"]["name"], "nanosleep", "{stops:?}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).contains("slept 0"), "{out}");
}

/// #851 item 1: calls that never return have no exit stop. `when: "exit"` with one of
/// them is refused; `"both"` says only their entry is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_refuses_the_exit_of_calls_that_never_return() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-851-noexit", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "spin").await;
    for when in [None, Some("exit")] {
        let mut args = json!({ "names": ["write", "exit_group"] });
        if let Some(w) = when {
            args["when"] = json!(w);
        }
        let err = call_tool("catch_syscall", args, &state)
            .await
            .expect_err("exit of exit_group refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("exit_group never returns"), "{msg}");
        assert!(msg.contains("when: \"entry\""), "{msg}");
    }
    let both = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["rt_sigreturn", "exit_group"], "when": "both" }),
    )
    .await;
    let note = text(&both["note"]);
    assert!(
        note.contains("rt_sigreturn, exit_group never return: only their entry is reported"),
        "{both}"
    );
    let entry = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["exit_group"], "when": "entry" }),
    )
    .await;
    assert!(!text(&entry["note"]).contains("never return"), "{entry}");
}

/// #851 item 2: a catchpoint set while the thread is blocked in nanosleep (a timed-out
/// `continue` interrupted it, with no syscall stops yet) still matches the rest of that
/// sleep, which the kernel continues as restart_syscall: `restart_of` names nanosleep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_set_during_a_sleep_matches_its_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-851-restart", "catch_fx", CATCH_FIXTURE).await;
    sleep_restart_matches(&state, "sleep").await;
}

/// #871: the same for an i386 nanosleep (`int 0x80`), which the kernel continues as the
/// i386 restart_syscall (0).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_set_during_an_i386_sleep_matches_its_restart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-871-restart32", "catch_fx", CATCH_FIXTURE).await;
    sleep_restart_matches(&state, "sleep32").await;
}

async fn sleep_restart_matches(state: &Arc<Mutex<AppState>>, mode: &str) {
    let state = state.clone();
    at_main(&state, mode).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 100 })).await;
    assert!(
        matches!(
            text(&stop["stop_reason"]["kind"]),
            "timeout" | "interrupted"
        ),
        "{stop}"
    );
    let catch = tool(&state, "catch_syscall", json!({ "names": ["nanosleep"] })).await;
    assert!(text(&catch["note"]).contains("restart_of"), "{catch}");
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "syscall", "{stop}");
    assert_eq!(r["breakpoint_id"], catch["id"], "{stop}");
    assert_eq!(r["syscall"]["name"], "restart_syscall", "{stop}");
    assert_eq!(r["syscall"]["when"], "exit", "{stop}");
    assert_eq!(r["syscall"]["restart_of"]["name"], "nanosleep", "{stop}");
    assert_eq!(r["syscall"]["ret"], 0, "{stop}");
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).contains("slept 0"), "{out}");
}

/// #851 item 3: a path that runs into a PROT_NONE page is decoded up to the end of the
/// readable page and marked cut, as the kernel saw it (EFAULT), though /proc/pid/mem
/// reads zeros there that would end the string.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_cuts_a_path_at_a_page_the_program_cannot_read() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-851-efault", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "efault").await;
    tool(&state, "catch_syscall", json!({ "names": ["openat"] })).await;
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(sc["name"], "openat", "{stop}");
    assert_eq!(sc["errno_name"], "EFAULT", "{stop}");
    assert_eq!(sc["decoded"]["pathname"], "a".repeat(40), "{stop}");
    assert_eq!(sc["decoded"]["pathname_truncated"], true, "{stop}");
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// #871: a path in a write-only page, which the kernel reads on x86, is decoded whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_decodes_a_path_in_a_write_only_page() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-871-wonly", "catch_fx", CATCH_FIXTURE).await;
    at_main(&state, "wonly").await;
    tool(&state, "catch_syscall", json!({ "names": ["openat"] })).await;
    let stop = cont(&state).await;
    let sc = &stop["stop_reason"]["syscall"];
    assert_eq!(sc["name"], "openat", "{stop}");
    assert_eq!(sc["errno_name"], "ENOENT", "{stop}");
    assert_eq!(sc["decoded"]["pathname"], "wonly-missing.txt", "{stop}");
    assert!(sc["decoded"].get("pathname_truncated").is_none(), "{stop}");
    let end = run_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// The time `continue` takes to run `openloop CALLS maps` (with the bad pointer when
/// `bad`) to its exit with a logging catchpoint on openat, every call decoded.
async fn logged_openat_loop(
    state: &Arc<Mutex<AppState>>,
    maps: u32,
    bad: bool,
) -> std::time::Duration {
    const CALLS: u32 = 2000;
    let path = if bad { "bad" } else { "good" };
    at_main_with(
        state,
        json!(["openloop", CALLS.to_string(), maps.to_string(), path]),
    )
    .await;
    tool(
        state,
        "catch_syscall",
        json!({ "names": ["openat"], "action": "log" }),
    )
    .await;
    let started = std::time::Instant::now();
    let end = run_to_exit(state).await;
    let took = started.elapsed();
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    // Every call was decoded: its path is in the digest.
    let summary = tool(state, "hit_summary", json!({ "recent": true })).await;
    let call = |c: &&Value| match bad {
        true => text(&c["call"]).ends_with("-> EFAULT"),
        false => c["call"] == "openat \"missing.txt\" -> ENOENT",
    };
    let decoded = summary["syscalls"]
        .as_array()
        .and_then(|calls| calls.iter().find(call))
        .and_then(|c| c["hits"].as_u64());
    assert_eq!(decoded, Some(u64::from(CALLS)), "{summary}");
    tool(state, "reset", json!({})).await;
    took
}

/// #871 perf guard: decoding a call costs the same however many mappings the target
/// has. 2000 logged openat calls with 4000 mappings stay within a generous bound of the
/// same loop with none (it was 72x with a maps read per decode).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_decode_cost_does_not_grow_with_the_mappings() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-871-perf", "catch_fx", CATCH_FIXTURE).await;
    let few = logged_openat_loop(&state, 0, false).await;
    let many = logged_openat_loop(&state, 4000, false).await;
    eprintln!("871 perf: no mappings {few:?}, 4000 mappings {many:?}");
    assert!(
        many < few * 4 + std::time::Duration::from_secs(2),
        "decoding grows with the mappings: {few:?} without, {many:?} with 4000"
    );
}

/// #871 perf guard for a bad pointer: process_vm_readv fails with EFAULT on every such
/// call, and settling it must not read the maps either. 2000 logged `openat((char *)1)`
/// with 4000 mappings stay within the same bound of the loop with none (it was 50x).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_syscall_bad_pointer_cost_does_not_grow_with_the_mappings() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-871-efault", "catch_fx", CATCH_FIXTURE).await;
    let few = logged_openat_loop(&state, 0, true).await;
    let many = logged_openat_loop(&state, 4000, true).await;
    eprintln!("871 bad-pointer perf: no mappings {few:?}, 4000 mappings {many:?}");
    assert!(
        many < few * 4 + std::time::Duration::from_secs(2),
        "a bad pointer's decode grows with the mappings: {few:?} without, {many:?} with 4000"
    );
}
