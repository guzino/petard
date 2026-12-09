// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoints across vfork children and exec.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_from_second_thread_child_runs_bp_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-thr", "vt", VFORK_THREAD_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vt" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    for hit in 0..3 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "hit {hit}: {stop}"
        );
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=8\n", "{out}");
}

/// Another thread keeps stopping at `tick` while vfork children spin in `child_fn`:
/// re-arming must never plant int3 into memory a vfork child shares.
const VFORK_RACE_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <time.h>
#include <pthread.h>
#include <signal.h>
#include <sys/wait.h>
volatile int ticks, cf;
volatile int done;
__attribute__((noinline)) void tick(int i) { ticks += i; }
__attribute__((noinline)) void child_fn(void) { cf++; }
static int ok, trapped, other;
static double now(void) { struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts); return ts.tv_sec + ts.tv_nsec / 1e9; }
static void *worker(void *arg) {
    (void)arg;
    for (int i = 0; i < 150; i++) {
        pid_t p = vfork();
        if (p == 0) {
            double end = now() + 0.02;
            while (now() < end) child_fn();
            _exit(3);
        }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++;
        else if (WIFSIGNALED(st) && WTERMSIG(st) == SIGTRAP) trapped++;
        else other++;
    }
    done = 1;
    return NULL;
}
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    struct timespec d = {0, 200000};
    while (!done) { tick(1); nanosleep(&d, NULL); }
    pthread_join(t, NULL);
    printf("ok=%d trapped=%d other=%d\n", ok, trapped, other);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_child_never_sees_int3_when_another_thread_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-race", "vr", VFORK_RACE_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vr" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "child_fn" })).await;
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "breakpoint" {
            hits += 1;
            assert!(
                text(&stop["stop_reason"]["location"]).starts_with("tick"),
                "{stop}"
            );
            continue;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
        break cont(&state).await;
    };
    assert!(hits > 0, "tick must stay armed across vforks: {exit}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let out = text(&out["stdout"]["text"]).to_string();
    assert!(out.contains("trapped=0 other=0"), "{out}");
}

/// Single-threaded vfork whose child calls the breakpointed function.
const VFORK_SINGLE_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/wait.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
int main(void) {
    int ok = 0;
    for (int i = 0; i < 3; i++) {
        pid_t p = vfork();
        if (p == 0) { tick(100); _exit(3); }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++; else printf("child st=%x sig=%d\n", st, WIFSIGNALED(st) ? WTERMSIG(st) : -1);
        tick(i);
    }
    printf("ok=%d\n", ok);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_single_thread_child_calls_bp_fn() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-single", "vs", VFORK_SINGLE_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vs" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    // The children run free of int3: only the parent's three `tick(i)` calls stop.
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=3\n", "{out}");
}

/// A thread waiting on a vfork child is killed by another thread's execve, so it
/// never reports VFORK_DONE. Breakpoints set after the exec must still fire.
const VFORK_EXEC_FIXTURE: &str = r#"#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <unistd.h>
#include <pthread.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static void on_usr1(int sig) { (void)sig; }
static void *worker(void *arg) {
    (void)arg;
    if (vfork() == 0) { usleep(400000); _exit(0); }
    return NULL;
}
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "after") == 0) {
        signal(SIGUSR1, on_usr1);
        raise(SIGUSR1);
        for (int i = 0; i < 3; i++) tick(i);
        printf("ticks=%d\n", ticks);
        return 0;
    }
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    usleep(100000);
    char *args[] = {argv[0], "after", NULL};
    execv("/proc/self/exe", args);
    return 1;
}
"#;

/// The mirror case: the leader waits on its vfork child while a worker execs. The
/// exec'ing thread takes over the leader's tid, so the vforking tid still looks alive.
const VFORK_LEADER_EXEC_FIXTURE: &str = r#"#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <unistd.h>
#include <pthread.h>
volatile int ticks;
char **saved_argv;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static void on_usr1(int sig) { (void)sig; }
static void *worker(void *arg) {
    (void)arg;
    usleep(100000);
    char *args[] = {saved_argv[0], "after", NULL};
    execv("/proc/self/exe", args);
    return NULL;
}
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "after") == 0) {
        signal(SIGUSR1, on_usr1);
        raise(SIGUSR1);
        for (int i = 0; i < 3; i++) tick(i);
        printf("ticks=%d\n", ticks);
        return 0;
    }
    usleep(300000); /* time for a test to attach before the vfork */
    saved_argv = argv;
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    if (vfork() == 0) { usleep(400000); _exit(0); }
    pthread_join(t, NULL);
    return 1;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_thread() {
    breakpoints_arm_after_exec("vfork-exec", "ve", VFORK_EXEC_FIXTURE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_leader() {
    breakpoints_arm_after_exec("vfork-leader-exec", "vle", VFORK_LEADER_EXEC_FIXTURE).await;
}

/// Same as the leader case, attached instead of launched: attach must trace exec too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_leader_under_attach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("vfork-leader-exec-attach", "vla", VFORK_LEADER_EXEC_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    let mut child = std::process::Command::new(root.join("vla"))
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn vla");
    tool(&state, "attach", json!({ "pid": child.id() as i64 })).await;
    let hits = hits_after_exec(&state).await;
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(hits, 3);
}

async fn breakpoints_arm_after_exec(dir: &str, bin: &str, src: &str) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(dir, bin, src).await;
    tool(&state, "launch", json!({ "binary": bin })).await;
    assert_eq!(hits_after_exec(&state).await, 3);
}

/// Continue to the post-exec SIGUSR1, break on `tick`, run to the exit: the hit count.
async fn hits_after_exec(state: &Arc<Mutex<AppState>>) -> usize {
    let state = state.clone();
    let mut seen = Vec::new();
    loop {
        let stop = cont(&state).await;
        seen.push(stop.to_string());
        assert_ne!(stop["stop_reason"]["kind"], "exited", "{seen:?}");
        if stop.to_string().contains("SIGUSR1") {
            break;
        }
        assert!(seen.len() < 6, "no SIGUSR1 stop: {seen:?}");
    }
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "breakpoint" {
            hits += 1;
            continue;
        }
        // Launched targets stop at their exit first; attached ones do not (#490).
        if stop["stop_reason"]["kind"] == "exiting" {
            break cont(&state).await;
        }
        break stop;
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "hits={hits}: {exit}");
    hits
}

/// `xa exec <path>` execs `<path> after`, which stops on SIGUSR1, then calls `tick`,
/// `tock`, `tick`. `xb` is the same program built with `-DSHIFT`: `shift` comes first
/// and moves `tick` and `tock`, so `xa`'s `tick` address lands on other code in `xb`.
const EXEC_BP_FIXTURE: &str = r#"#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
volatile long ticks;
#ifdef SHIFT
__attribute__((noinline)) long shift(long v) { return v * 3 + ticks * 5 - 7; }
#endif
__attribute__((noinline)) void tick(long v) { ticks += v; }
__attribute__((noinline)) void tock(long v) { ticks -= v; }
static void on_usr1(int sig) { (void)sig; }
int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "exec")) {
        char *args[] = {argv[2], "after", NULL};
        execv(argv[2], args);
        return 1;
    }
    signal(SIGUSR1, on_usr1);
    raise(SIGUSR1);
#ifdef SHIFT
    ticks += shift(1);
#endif
    tick(1);
    tock(2);
    tick(3);
    printf("ticks=%ld\n", ticks);
    return 0;
}
"#;

/// `xa` and `xb` (`-DSHIFT`) from `EXEC_BP_FIXTURE` in a fresh project root.
async fn exec_bp_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let (state, root) = pthread_state(name, "xa", EXEC_BP_FIXTURE).await;
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-DSHIFT", "-o", "xb", "xa.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "xb fixture build failed");
    (state, root)
}

fn row_of<'a>(stop: &'a Value, list: &str, id: &Value) -> &'a Value {
    stop["stop_reason"][list]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| &r["id"] == id))
        .unwrap_or_else(|| panic!("no {list} row for id {id}: {stop}"))
}

fn hex_addr(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16).expect("hex address")
}

/// #543: a same-binary re-exec with ASLR on loads the image at a new base. Breakpoints
/// set by symbol move there under their ids; the raw address and the watchpoint are
/// dropped and leave no int3 behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_the_same_binary_replants_symbol_breakpoints_and_drops_the_rest() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = exec_bp_state("exec-bp-same").await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xa", "args": ["exec", "/proc/self/exe"], "aslr": true }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let soft = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let hard = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tock", "kind": "hardware" }),
    )
    .await;
    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "ticks", "kind": "watch_write" }),
    )
    .await;
    let handler = tool(&state, "lookup_symbol", json!({ "query": "on_usr1" })).await;
    let old_handler = handler["addr"].as_u64().unwrap();
    let raw = tool(&state, "set_breakpoint", json!({ "addr": old_handler })).await;
    let old_tick = soft["addr"].as_u64().unwrap();
    let original = tool(&state, "read_memory", json!({ "addr": "tick", "len": 1 })).await;
    let original = hex::decode(text(&original["data_hex"])).unwrap();

    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(events_of(&stop, "exec").len(), 1, "{stop}");
    let moved = row_of(&stop, "breakpoints_reresolved", &soft["id"]);
    assert_eq!(moved["spec"], "tick", "{stop}");
    assert_eq!(hex_addr(&moved["old_addr_hex"]), old_tick, "{stop}");
    let new_tick = moved["addr"].as_u64().unwrap();
    assert_ne!(new_tick, old_tick, "ASLR on: a new base: {stop}");
    let looked_up = tool(&state, "lookup_symbol", json!({ "query": "tick" })).await;
    assert_eq!(looked_up["addr"].as_u64(), Some(new_tick), "{looked_up}");
    let hw_row = row_of(&stop, "breakpoints_reresolved", &hard["id"]);
    assert_eq!(hw_row["kind"], "hardware", "{stop}");
    let dropped_watch = row_of(&stop, "breakpoints_dropped", &watch["id"]);
    assert!(
        text(&dropped_watch["reason"]).contains("watchpoint"),
        "{stop}"
    );
    let dropped_raw = row_of(&stop, "breakpoints_dropped", &raw["id"]);
    assert!(text(&dropped_raw["reason"]).contains("address"), "{stop}");
    assert!(dropped_raw.get("spec").is_none(), "{stop}");

    // The only int3 in the new image is the re-planted one.
    assert_eq!(raw_target_bytes(pid, new_tick, 1), Some(vec![0xCC]));
    for old in [old_tick, old_handler] {
        if let Some(byte) = raw_target_bytes(pid, old, 1) {
            assert_ne!(byte, vec![0xCC], "stale int3 at 0x{old:x}");
        }
    }
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(summary["started_by"], "exec", "{summary}");

    let mut hit = Vec::new();
    for _ in 0..3 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        hit.push((text(&r["kind"]).to_string(), r["breakpoint_id"].clone()));
    }
    let want = [
        ("breakpoint".to_string(), soft["id"].clone()),
        ("hardware_breakpoint".to_string(), hard["id"].clone()),
        ("breakpoint".to_string(), soft["id"].clone()),
    ];
    assert_eq!(hit, want, "{hit:?}");
    tool(&state, "remove_breakpoint", json!({ "id": soft["id"] })).await;
    assert_eq!(raw_target_bytes(pid, new_tick, 1), Some(original));
    tool(&state, "remove_breakpoint", json!({ "id": hard["id"] })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=2\n", "{out}");
}

/// #441: a condition naming a global is compiled again when its breakpoint is planted
/// in the image an exec loads (here at a new ASLR base), so it reads the new image's
/// variable; one naming a library symbol, which is not mapped at the exec stop, drops
/// its breakpoint with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_recompiles_condition_symbols_in_the_new_image() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = exec_bp_state("exec-cond-symbols").await;
    tool(
        &state,
        "launch",
        json!({ "binary": "xa", "args": ["exec", "/proc/self/exe"], "aslr": true }),
    )
    .await;
    // At main, libc is mapped: `libc.so.6!environ` resolves before the exec.
    stop_at(&state, json!("main"), false).await;
    let old_ticks = symbol_addr(&state, "ticks").await;
    // ticks is 1 - 2 = -1 when tick(3) is called, 0 when tick(1) is.
    let tick = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tick", "condition": "ticks + 1 == 0" }),
    )
    .await;
    assert_eq!(
        tick["condition_symbols"][0]["addr"].as_u64(),
        Some(old_ticks),
        "{tick}"
    );
    let tock = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tock", "condition": "libc.so.6!environ != 0 || rdi == 2" }),
    )
    .await;

    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    row_of(&stop, "breakpoints_reresolved", &tick["id"]);
    let dropped = row_of(&stop, "breakpoints_dropped", &tock["id"]);
    let reason = text(&dropped["reason"]);
    assert!(
        reason.contains(
            "condition `libc.so.6!environ != 0 || rdi == 2` does not resolve in the new image"
        ) && reason.contains("module libc.so.6 is not loaded"),
        "{stop}"
    );
    let new_ticks = symbol_addr(&state, "ticks").await;
    assert_ne!(new_ticks, old_ticks, "ASLR on: a new base");

    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], tick["id"], "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"], 3, "only tick(3) holds: {regs}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=2\n", "{out}");
}

/// #543: a raw-address breakpoint before an exec of another binary, at an address both
/// images map: it is dropped, the new image's bytes there are its own, and a breakpoint
/// set after the exec hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_another_binary_drops_raw_breakpoints_without_touching_its_bytes() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = exec_bp_state("exec-bp-other").await;
    let xb = std::fs::canonicalize(root.join("xb"))
        .unwrap()
        .display()
        .to_string();

    // ASLR is off under launch: xb alone shows what its image holds at xa's `tick`.
    let launched = tool(&state, "launch", json!({ "binary": "xa" })).await;
    let xa_tick = tool(&state, "lookup_symbol", json!({ "query": "tick" })).await["addr"]
        .as_u64()
        .unwrap();
    let xa_bytes = raw_target_bytes(launched["pid"].as_i64().unwrap(), xa_tick, 16).unwrap();
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xb", "args": ["after"] }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let xb_bytes = raw_target_bytes(launched["pid"].as_i64().unwrap(), xa_tick, 16).unwrap();
    assert_ne!(xa_bytes, xb_bytes, "xb must hold other code at xa's tick");
    tool(&state, "reset", json!({})).await;

    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xa", "args": ["exec", xb] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let raw = tool(&state, "set_breakpoint", json!({ "addr": xa_tick })).await;
    assert_eq!(raw["addr"].as_u64(), Some(xa_tick), "{raw}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let exec = events_of(&stop, "exec");
    assert_eq!(text(&exec[0]["path"]), xb, "{stop}");
    let dropped = row_of(&stop, "breakpoints_dropped", &raw["id"]);
    assert_eq!(hex_addr(&dropped["addr_hex"]), xa_tick, "{stop}");
    assert!(
        stop["stop_reason"].get("breakpoints_reresolved").is_none(),
        "{stop}"
    );
    assert_eq!(raw_target_bytes(pid, xa_tick, 16), Some(xb_bytes.clone()));
    let read = tool(&state, "read_memory", json!({ "addr": xa_tick, "len": 16 })).await;
    assert_eq!(text(&read["data_hex"]), hex::encode(&xb_bytes), "{read}");
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(listed["targets"][0]["breakpoints"], 0, "{listed}");
    assert_eq!(text(&listed["targets"][0]["binary"]), xb, "{listed}");

    // Symbols now come from xb: `tick` moved, and a breakpoint set there hits.
    let tick = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    assert_ne!(tick["addr"].as_u64(), Some(xa_tick), "{tick}");
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        match text(&stop["stop_reason"]["kind"]) {
            "breakpoint" => {
                assert_eq!(stop["stop_reason"]["breakpoint_id"], tick["id"], "{stop}");
                hits += 1;
            }
            "exiting" => break cont(&state).await,
            _ => break stop,
        }
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(hits, 2, "{exit}");
}
