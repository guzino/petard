// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `step_over`, `step_out` with the return value, and `run_to` (#493).

use super::*;

/// `main` calls `middle` twice (-> `leaf`), `fact(5)` (recursive), `half(5.0)`, `mark`
/// and `raiser` (SIGUSR1, handled); then two spinners and `main` call `caller` ->
/// `shared` in loops; then a thread runs `ender`, which calls `pthread_exit`, and `main`
/// joins it and calls `after_threads`. Lines marked `// L:name` are found by the test.
const STEPS_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

volatile int sink;
volatile int stop_spin = 0;
volatile int usr1;
__attribute__((noinline)) void leaf(int *p) { *p += 1; sink = *p; }
__attribute__((noinline)) void middle(int *p) { leaf(p); }
__attribute__((noinline)) long fact(long n) {
    if (n <= 1) return 1;
    long r = n * fact(n - 1);
    return r;
}
__attribute__((noinline)) double half(double x) { return x / 2; }
__attribute__((noinline)) void mark(void) { sink++; }
__attribute__((noinline)) void raiser(void) { raise(SIGUSR1); }
__attribute__((noinline)) void shared(void) { sink++; }
__attribute__((noinline)) void caller(void) { shared(); }
__attribute__((noinline)) void ender(void) { pthread_exit(0); }
__attribute__((noinline)) void after_threads(void) { sink++; }
static void on_usr1(int s) { usr1 = s; }
static void *spin(void *a) {
    while (!stop_spin) caller();
    return a;
}
static void *exiter(void *a) {
    ender();
    return a;
}

int main(void) {
    int x = 0;
    signal(SIGUSR1, on_usr1);
    middle(&x); // L:first
    middle(&x); // L:second
    long f = fact(5);
    double h = half(5.0);
    mark();
    raiser(); // L:raise
    pthread_t t1, t2, t3;
    pthread_create(&t1, 0, spin, 0);
    pthread_create(&t2, 0, spin, 0);
    for (int i = 0; i < 2000; i++) caller();
    stop_spin = 1;
    pthread_join(t1, 0);
    pthread_join(t2, 0);
    pthread_create(&t3, 0, exiter, 0);
    pthread_join(t3, 0);
    after_threads();
    return (int)f + (int)h + x;
}
"#;

/// `steps.c:N` of the line marked `// L:name`.
fn line(name: &str) -> String {
    let marker = format!("// L:{name}");
    let n = STEPS_FIXTURE
        .lines()
        .position(|l| l.contains(&marker))
        .unwrap_or_else(|| panic!("no line {marker}"));
    format!("steps.c:{}", n + 1)
}

/// `step` until the current instruction is a call (the line's only one, to `callee`);
/// its address.
pub(super) async fn step_to_call(state: &Arc<Mutex<AppState>>, callee: &str) -> u64 {
    for _ in 0..16 {
        let here = tool(state, "disassemble", json!({ "addr": "$rip", "count": 1 })).await;
        let insn = &here["instructions"][0];
        if text(&insn["text"]).starts_with("call") {
            return insn["addr_hex"]
                .as_str()
                .and_then(|hex| u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok())
                .unwrap_or_else(|| panic!("{here}"));
        }
        tool(state, "step", json!({})).await;
    }
    panic!("no call to {callee} within 16 instructions");
}

fn reason(out: &Value) -> &Value {
    &out["stop_reason"]
}

/// The internal breakpoint is gone: the code at `addr` is the program's again, and
/// only the user's breakpoints are counted.
fn assert_removed(pid: i64, addr: u64, out: &Value) {
    let byte = raw_target_bytes(pid, addr, 1).expect("readable");
    assert_ne!(byte[0], 0xCC, "internal int3 left at 0x{addr:x}: {out}");
}

// #493: step_over skips a call (a log breakpoint inside still counts) and stops at a
// user breakpoint inside it; step_out leaves the right frame of a recursion with rax,
// and a double in xmm0; run_to takes file:line, symbols and addresses and only the
// named thread; a signal and a thread's exit end an operation, which leaves nothing
// planted or listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_step_out_and_run_to() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-493-steps", "steps", STEPS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "steps" })).await;
    let pid = launched["pid"].as_i64().unwrap();

    // run_to file:line, then step_over `call middle` with a log breakpoint in leaf.
    let out = tool(&state, "run_to", json!({ "addr": line("first") })).await;
    assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    assert_eq!(out["operation"]["completed"], true, "{out}");
    let logbp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "leaf", "action": "log" }),
    )
    .await;
    let call = step_to_call(&state, "middle").await;
    let out = tool(&state, "step_over", json!({})).await;
    assert_eq!(reason(&out)["kind"], "step_over", "{out}");
    let pc = reason(&out)["pc"].as_u64().unwrap();
    assert!(
        pc > call && pc <= call + 15,
        "next instruction in main: {out}"
    );
    assert!(
        reason(&out)["location"]
            .as_str()
            .is_some_and(|l| l.starts_with("main")),
        "{out}"
    );
    assert_removed(pid, pc, &out);
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(limits["software"]["used"], 1, "only the user's: {limits}");
    let summary = tool(
        &state,
        "hit_summary",
        json!({ "breakpoint_id": logbp["id"] }),
    )
    .await;
    assert_eq!(summary["total_hits"], 1, "the call ran leaf: {summary}");
    tool(&state, "remove_breakpoint", json!({ "id": logbp["id"] })).await;

    // A stopping breakpoint inside the call ends step_over there; step_out twice then
    // comes back to main.
    let stopbp = tool(&state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    // step_over left main at the second line's first instruction: a run_to there would
    // run to its next arrival (run_to steps off the current pc first).
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    let second = tool(
        &state,
        "disassemble",
        json!({ "addr": line("second"), "count": 1 }),
    )
    .await;
    assert_eq!(
        rip.map(|r| format!("0x{r:x}")).as_deref(),
        second["instructions"][0]["addr_hex"].as_str(),
        "{second}"
    );
    step_to_call(&state, "middle").await;
    let out = tool(&state, "step_over", json!({})).await;
    assert_eq!(reason(&out)["kind"], "breakpoint", "{out}");
    assert_eq!(reason(&out)["breakpoint_id"], stopbp["id"], "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);
    tool(&state, "remove_breakpoint", json!({ "id": stopbp["id"] })).await;
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(reason(&out)["kind"], "step_out", "{out}");
    assert_eq!(out["returned_from"], "leaf", "{out}");
    assert!(
        reason(&out)["location"]
            .as_str()
            .is_some_and(|l| l.starts_with("middle")),
        "{out}"
    );
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(out["returned_from"], "middle", "{out}");
    assert!(
        reason(&out)["location"]
            .as_str()
            .is_some_and(|l| l.starts_with("main")),
        "{out}"
    );

    // Recursion: from fact(3) (depth 3), step_out lands in fact(4)'s frame with 6, not in
    // a deeper re-entry; the next two step_outs return 24 and then 120 to main.
    for _ in 0..3 {
        let out = tool(&state, "run_to", json!({ "addr": "fact" })).await;
        assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    }
    let rdi = tool(&state, "get_regs", json!({})).await["regs"]["rdi"].as_u64();
    assert_eq!(rdi, Some(3), "at fact(3)");
    let mut seen = Vec::new();
    let mut deeper = Vec::new();
    for _ in 0..3 {
        let out = tool(&state, "step_out", json!({})).await;
        deeper.push(out["operation"]["passed"].as_u64().unwrap());
        assert_eq!(reason(&out)["kind"], "step_out", "{out}");
        assert_eq!(out["returned_from"], "fact", "{out}");
        seen.push(out["return_value"]["rax"].as_u64().unwrap());
        assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);
    }
    assert_eq!(seen, vec![6, 24, 120], "one frame per step_out");
    // fact(2) and fact(1) returned to the same address first, in deeper frames.
    assert_eq!(deeper, vec![2, 0, 0], "inner recursive returns passed by");

    // A double comes back in xmm0.
    tool(&state, "run_to", json!({ "addr": "half" })).await;
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(out["return_value"]["xmm0_f64"], 2.5, "{out}");

    // run_to a numeric address.
    let mark = symbol_addr(&state, "mark").await;
    let out = tool(&state, "run_to", json!({ "addr": mark })).await;
    assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    assert_eq!(reason(&out)["pc"].as_u64(), Some(mark), "{out}");

    // A signal inside the call ends step_over; nothing stays planted.
    tool(&state, "run_to", json!({ "addr": line("raise") })).await;
    step_to_call(&state, "raiser").await;
    let out = tool(&state, "step_over", json!({})).await;
    assert_eq!(reason(&out)["kind"], "signal", "{out}");
    assert_eq!(reason(&out)["signal"], "SIGUSR1", "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);

    // Threads: two spinners call caller -> shared too. run_to with tid stops main only;
    // step_out from shared returns to main's caller frame although the spinners keep
    // passing the internal breakpoint.
    let out = tool(&state, "run_to", json!({ "addr": "shared", "tid": pid })).await;
    assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    assert_eq!(reason(&out)["tid"].as_i64(), Some(pid), "{out}");
    let threads = tool(&state, "list_threads", json!({})).await;
    assert!(
        threads["threads"].as_array().map(Vec::len).unwrap_or(0) >= 3,
        "{threads}"
    );
    let mut passed = 0;
    for _ in 0..20 {
        let out = tool(&state, "step_out", json!({})).await;
        assert_eq!(reason(&out)["kind"], "step_out", "{out}");
        passed += out["operation"]["passed"].as_u64().unwrap();
        assert_eq!(
            reason(&out)["tid"].as_i64(),
            Some(pid),
            "main's return: {out}"
        );
        assert!(
            reason(&out)["location"]
                .as_str()
                .is_some_and(|l| l.starts_with("caller")),
            "{out}"
        );
        let again = tool(&state, "run_to", json!({ "addr": "shared", "tid": pid })).await;
        assert_eq!(reason(&again)["tid"].as_i64(), Some(pid), "{again}");
        passed += again["operation"]["passed"].as_u64().unwrap();
    }
    // The spinners ran through caller -> shared meanwhile and were stepped past.
    assert!(passed > 0, "no other thread reached an internal breakpoint");
    let limits = tool(&state, "breakpoint_limits", json!({})).await;
    assert_eq!(limits["software"]["used"], 0, "{limits}");
    {
        let app = state.lock().await;
        let internal = app.session.ir.nodes.values().any(|n| {
            n.kind == crate::ir::NodeKind::Breakpoint
                && n.props.get("runtime_id").and_then(Value::as_u64) > Some(1_000_000)
        });
        assert!(!internal, "an internal breakpoint reached the IR");
    }

    // A thread that exits inside the frame: step_out ends on the next stop (main's
    // breakpoint after the join), with nothing left planted.
    let after = tool(&state, "set_breakpoint", json!({ "addr": "after_threads" })).await;
    let out = tool(&state, "run_to", json!({ "addr": "ender" })).await;
    assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    assert_ne!(
        reason(&out)["tid"].as_i64(),
        Some(pid),
        "the exiter thread: {out}"
    );
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(reason(&out)["kind"], "breakpoint", "{out}");
    assert_eq!(reason(&out)["breakpoint_id"], after["id"], "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);

    // step_out from main's outermost frames fails before running anything.
    let err = call_tool("step_out", json!({ "frame": 255 }), &state)
        .await
        .expect_err("past the stack");
    assert!(
        format!("{err:#}").contains("nothing was resumed"),
        "{err:#}"
    );
    let end = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert!(
        matches!(text(&reason(&end)["kind"]), "exiting" | "exited"),
        "{end}"
    );
}

/// SIGALRM's handler records the pc it interrupted; `main` then calls `touch` (which
/// writes the global `guard`) three times and `finish`.
const SYSCALL_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <ucontext.h>

volatile long guard = 0x1122334455667788;
volatile unsigned long interrupted;
volatile int got;
static void on_alrm(int s, siginfo_t *si, void *uc) {
    (void)si;
    interrupted = ((ucontext_t *)uc)->uc_mcontext.gregs[REG_RIP];
    got = s;
}
__attribute__((noinline)) void touch(void) { guard = guard + 1; }
__attribute__((noinline)) void finish(void) { got++; }

int main(void) {
    struct sigaction sa = {0};
    sa.sa_sigaction = on_alrm;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGALRM, &sa, 0);
    raise(SIGALRM);
    for (int i = 0; i < 3; i++) touch();
    finish();
    return got == SIGALRM + 1 ? 0 : 1;
}
"#;

// #493: run_to into data (a global the program writes) is refused before anything
// runs; the data stays the program's and the program ends normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_to_refuses_data() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-493-data", "sysc", SYSCALL_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sysc" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let guard = symbol_addr(&state, "guard").await;
    let before = raw_target_bytes(pid, guard, 8).unwrap();
    let out = call_tool(
        "run_to",
        json!({ "addr": "guard", "timeout_ms": 3000 }),
        &state,
    )
    .await;
    let err = format!("{:#}", out.as_ref().map(|v| v.to_string()).unwrap_err());
    assert!(err.contains("not in an executable mapping"), "{err}");
    assert!(err.contains("nothing was resumed"), "{err}");
    assert_eq!(
        raw_target_bytes(pid, guard, 8).unwrap(),
        before,
        "guard changed"
    );
    let end = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert!(
        matches!(text(&reason(&end)["kind"]), "exiting" | "exited"),
        "{end}"
    );
    assert_eq!(reason(&end)["exit_code"], 0, "{end}");
}

// #493: step_over on a system call steps it (rt_sigreturn lands at the interrupted pc
// instead of running the program to its end); after run_to, step_out and step_over
// nothing stray stops the program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_steps_syscalls() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-493-syscall", "sysc", SYSCALL_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sysc" })).await;
    let pid = launched["pid"].as_i64().unwrap();

    // Into the handler, then step to __restore_rt's `syscall` (rt_sigreturn).
    tool(&state, "set_breakpoint", json!({ "addr": "on_alrm" })).await;
    let mut stop = cont(&state).await;
    for _ in 0..4 {
        if reason(&stop)["kind"] == "breakpoint" {
            break;
        }
        stop = cont(&state).await;
    }
    assert_eq!(reason(&stop)["kind"], "breakpoint", "{stop}");
    let mut at_syscall = false;
    for _ in 0..64 {
        let here = tool(&state, "disassemble", json!({ "addr": "$rip", "count": 1 })).await;
        if text(&here["instructions"][0]["text"]).starts_with("syscall") {
            at_syscall = true;
            break;
        }
        tool(&state, "step", json!({})).await;
    }
    assert!(at_syscall, "no syscall within 64 steps of the handler");
    let interrupted = u64::from_le_bytes(
        raw_target_bytes(pid, symbol_addr(&state, "interrupted").await, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let out = tool(&state, "step_over", json!({})).await;
    assert_eq!(reason(&out)["kind"], "step", "one step, not a run: {out}");
    assert_eq!(out["operation"]["over"], false, "{out}");
    assert_eq!(reason(&out)["pc"].as_u64(), Some(interrupted), "{out}");

    // No leftovers: run_to touch, step_out of it, step_over the next call to touch;
    // the later calls pass the same sites, and the next stop is finish's breakpoint.
    let out = tool(&state, "run_to", json!({ "addr": "touch" })).await;
    assert_eq!(reason(&out)["kind"], "run_to", "{out}");
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(reason(&out)["kind"], "step_out", "{out}");
    step_to_call(&state, "touch").await;
    let out = tool(&state, "step_over", json!({})).await;
    assert_eq!(reason(&out)["kind"], "step_over", "{out}");
    let fin = tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let out = cont(&state).await;
    assert_eq!(reason(&out)["kind"], "breakpoint", "no stray trap: {out}");
    assert_eq!(reason(&out)["breakpoint_id"], fin["id"], "{out}");
    let end = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
    assert!(
        matches!(text(&reason(&end)["kind"]), "exiting" | "exited"),
        "{end}"
    );
    assert_eq!(reason(&end)["exit_code"], 0, "{end}");
}

// #831: run_to {tid: x} from main as current thread, with x on the target: the step off
// it hits a user breakpoint on the next instruction. The stop is x's, and x stays the
// current thread, so get_regs reads x, not main.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_to_step_off_stop_leaves_its_thread_current() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-run-to-tid-current", "steps", STEPS_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "steps" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "shared" })).await;
    let mut x = pid;
    for _ in 0..200 {
        let stop = cont(&state).await;
        // The fixture raises SIGUSR1 once before its threads start: delivered next.
        if reason(&stop)["kind"] == "signal" {
            continue;
        }
        assert_eq!(reason(&stop)["kind"], "breakpoint", "{stop}");
        x = reason(&stop)["tid"].as_i64().unwrap();
        if x != pid {
            break;
        }
    }
    assert_ne!(x, pid, "no spinner reached shared");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    tool(&state, "select_thread", json!({ "tid": pid })).await;
    let d = tool(
        &state,
        "disassemble",
        json!({ "addr": "shared", "count": 2 }),
    )
    .await;
    let second = d["instructions"][1]["addr_hex"]
        .as_str()
        .and_then(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok())
        .unwrap_or_else(|| panic!("{d}"));
    tool(&state, "set_breakpoint", json!({ "addr": second })).await;
    let out = tool(&state, "run_to", json!({ "addr": "shared", "tid": x })).await;
    assert_eq!(reason(&out)["kind"], "breakpoint", "{out}");
    assert_eq!(reason(&out)["tid"].as_i64(), Some(x), "{out}");
    assert_eq!(out["operation"]["completed"], false, "{out}");
    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(x), "{threads}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["tid"].as_i64(), Some(x), "{regs}");
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(second), "{regs}");
    tool(&state, "stop", json!({})).await;
}

/// A coroutine on its own stack, started by one thread and resumed by another, as Go
/// moves a goroutine between OS threads (#997): `starter` runs `entry` -> `mid` ->
/// `inner`, which yields back to it; `starter` then waits (alive) until `resumer`, another
/// thread, has resumed the coroutine, so `inner` returns to `mid` there.
const FIBER_FIXTURE: &str = r#"#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>
#include <ucontext.h>

static ucontext_t co, left, back;
static sem_t yielded, finished;
static char stack[1 << 16] __attribute__((aligned(16)));

__attribute__((noinline)) int inner(int x) {
    swapcontext(&co, &left);
    return x * 2;
}
__attribute__((noinline)) void mid(void) {
    printf("mid=%d\n", inner(20));
    fflush(stdout);
}
static void entry(void) {
    mid();
    setcontext(&back);
}
static void *starter(void *arg) {
    (void)arg;
    swapcontext(&left, &co);
    sem_post(&yielded);
    sem_wait(&finished);
    return NULL;
}
static void *resumer(void *arg) {
    (void)arg;
    swapcontext(&back, &co);
    sem_post(&finished);
    return NULL;
}
int main(void) {
    getcontext(&co);
    co.uc_stack.ss_sp = stack;
    co.uc_stack.ss_size = sizeof stack;
    co.uc_link = NULL;
    makecontext(&co, entry, 0);
    sem_init(&yielded, 0, 0);
    sem_init(&finished, 0, 0);
    pthread_t s, r;
    pthread_create(&s, NULL, starter, NULL);
    sem_wait(&yielded);
    pthread_create(&r, NULL, resumer, NULL);
    pthread_join(r, NULL);
    pthread_join(s, NULL);
    return 0;
}
"#;

// #997: step_out and step_over wait for their frame, not their thread. A frame that
// comes back on another OS thread (a goroutine moved by Go's scheduler, a fiber) ends
// the operation there, with that thread's registers, instead of being stepped past as
// another thread's hit until the program exits ("another stop came first").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_out_and_step_over_follow_a_frame_resumed_on_another_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-997-fiber", "fiber", FIBER_FIXTURE).await;
    for op in ["step_out", "step_over"] {
        let pid = tool(&state, "launch", json!({ "binary": "fiber" })).await["pid"]
            .as_i64()
            .unwrap();
        stop_at(&state, json!("inner"), false).await;
        let starter = tool(&state, "list_threads", json!({})).await["current_tid"]
            .as_i64()
            .unwrap();
        assert_ne!(starter, pid, "inner runs in the starter thread");
        if op == "step_over" {
            step_to_call(&state, "swapcontext").await;
        }
        let out = tool(&state, op, json!({})).await;
        assert_eq!(out["operation"]["completed"], true, "{op}: {out}");
        assert_eq!(reason(&out)["kind"], op, "{out}");
        let on = reason(&out)["tid"].as_i64().unwrap();
        assert!(
            on != starter && on != pid,
            "{op}: the resumer's stop: {out}"
        );
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["tid"].as_i64(), Some(on), "{regs}");
        let at = if op == "step_out" { "mid" } else { "inner" };
        assert!(
            text(&reason(&out)["location"]).starts_with(at),
            "{op}: {out}"
        );
        if op == "step_out" {
            assert_eq!(out["return_value"]["eax_i32"], 40, "{out}");
        }
        assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);
        let end = cont_to_exit(&state).await;
        assert_eq!(reason(&end)["exit_code"], 0, "{end}");
        let output = tool(&state, "read_output", json!({})).await;
        assert_eq!(output["stdout"]["text"], "mid=40\n", "{op}: {output}");
    }
}

/// #997 review: thread 1 enters `f` and exits inside it; thread 2 then runs the same path
/// on glibc's cached stack, so `f` returns to `w` at the very `rsp` the first frame had.
const REUSED_STACK_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int phase;
__attribute__((noinline)) int f(void) {
    if (phase == 0) pthread_exit(0);
    return 7;
}
__attribute__((noinline)) void *w(void *a) {
    (void)a;
    int r = f();
    printf("r=%d\n", r);
    fflush(stdout);
    return 0;
}
int main(void) {
    pthread_t t;
    pthread_create(&t, 0, w, 0);
    pthread_join(t, 0);
    phase = 1;
    pthread_create(&t, 0, w, 0);
    pthread_join(t, 0);
    return 0;
}
"#;

// #997 review: a frame whose thread exited inside it never returns. Another thread that
// reuses that thread's cached stack and comes back to the same address at the same rsp
// is not that frame: step_out ends at the next stop, not completed, as before #997.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_out_of_a_frame_whose_thread_exited_is_not_completed_by_its_stacks_next_owner() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-997-reuse", "reuse", REUSED_STACK_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "reuse" })).await["pid"]
        .as_i64()
        .unwrap();
    stop_at(&state, json!("f"), false).await;
    let first = tool(&state, "list_threads", json!({})).await["current_tid"]
        .as_i64()
        .unwrap();
    assert_ne!(first, pid);
    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(out["operation"]["completed"], false, "{out}");
    assert_eq!(reason(&out)["kind"], "exiting", "{out}");
    assert!(out.get("return_value").is_none(), "{out}");
    // The second thread's return was passed by.
    assert_eq!(out["operation"]["passed"], 1, "{out}");
    assert_removed(pid, out["operation"]["target"].as_u64().unwrap(), &out);
    let end = cont(&state).await;
    assert_eq!(reason(&end)["kind"], "exited", "{end}");
    let output = tool(&state, "read_output", json!({})).await;
    assert_eq!(output["stdout"]["text"], "r=7\n", "{output}");
}
