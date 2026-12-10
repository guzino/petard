// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Register-held variables in caller frames and unwinding through signal frames (#436).

use super::*;

/// `-O2`: `top` keeps its loop counter `i` in a callee-saved register across the call to
/// `middle`, which uses callee-saved registers for its own loop (saving `top`'s on the
/// stack) and calls `bottom`. `noipa`: without it gcc sees which registers the callees
/// clobber (IPA-RA) and may keep `i` in a caller-saved one across the call. clang has no
/// `noipa` (it ignores it) and no IPA-RA by default: `noinline` there.
const OPT_FIXTURE: &str = r#"#ifdef __clang__
#define NOIPA __attribute__((noinline))
#else
#define NOIPA __attribute__((noipa))
#endif
volatile long sink;
volatile long seen;
volatile long lim = 3;

NOIPA void bottom(long x) { sink = x; }

NOIPA void middle(long n) {
    for (long j = 0; j < lim; j++) {
        bottom(j);
        seen ^= n;
    }
}

NOIPA long top(long count) {
    long total = 0;
    for (long i = 0; i < count; i++) {
        middle(i);
        total ^= sink + i;
    }
    return total;
}

int main(int argc, char **argv) {
    (void)argv;
    return (int)top(argc + 4) & 1;
}
"#;

/// The variable `name` in a `frame_locals {detail}` result.
fn var<'a>(locals: &'a Value, name: &str) -> &'a Value {
    locals["vars"]
        .as_array()
        .and_then(|vs| vs.iter().find(|v| v["name"] == name))
        .unwrap_or_else(|| panic!("no {name}: {locals}"))
}

// #436: at -O2 a caller's register-held counter reads correctly two frames up, from the
// slot the frame in between saved it to (never the innermost frame's register), and is
// marked as unwound. gcc and, when installed, clang.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_reads_callee_saved_registers_in_caller_frames() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("gcc", "clang") {
        caller_frame_registers(cc).await;
    }
}

async fn caller_frame_registers(cc: &str) {
    let name = format!("debug-436-o2-{cc}");
    let state = cc_state(cc, "c", &name, "opt", OPT_FIXTURE, &["-O2"]).await;
    tool(&state, "launch", json!({ "binary": "opt" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bottom" })).await;
    // Hit k: top's i = k / 3, middle's j = k % 3. Hit 7: i = 2, j = 1.
    for _ in 0..8 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], bp["id"],
            "{cc}: {stop}"
        );
    }
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][1]["symbol"], "middle", "{cc}: {bt}");
    assert_eq!(bt["frames"][2]["symbol"], "top", "{cc}: {bt}");

    let top = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["i"], "detail": true }),
    )
    .await;
    let i = var(&top, "i");
    // gcc keeps it in a callee-saved register; clang may too (checked when it does).
    let in_reg = text(&i["location"]).starts_with("in ");
    assert!(in_reg || cc == "clang", "i is register-held at -O2: {top}");
    assert_eq!(i["value"], "2", "{cc}: {top}");
    if in_reg {
        assert!(text(&i["via"]).starts_with("unwound "), "{cc}: {top}");
    }

    let mid = tool(
        &state,
        "frame_locals",
        json!({ "frame": 1, "detail": true }),
    )
    .await;
    for (name, want) in [("j", "1"), ("n", "2")] {
        let v = var(&mid, name);
        if text(&v["location"]).starts_with("in ") {
            assert_eq!(v["value"], want, "{mid}");
        }
    }
    // A register variable in a caller frame held in a caller-saved register says why
    // it has no value; any value shown came from a recovered register.
    for frame in [1, 2] {
        let all = tool(
            &state,
            "frame_locals",
            json!({ "frame": frame, "detail": true }),
        )
        .await;
        for v in all["vars"].as_array().unwrap() {
            let loc = text(&v["location"]);
            let caller_saved = ["rax", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11"]
                .iter()
                .any(|r| loc == format!("in {r}"));
            if caller_saved {
                assert!(v["value"].is_null(), "{v}");
                assert_eq!(
                    v["note"], "caller-saved register, not preserved across the call",
                    "{v}"
                );
            } else if loc.starts_with("in ") && !v["value"].is_null() {
                assert!(text(&v["via"]).starts_with("unwound "), "{v}");
            }
        }
    }
    tool(&state, "stop", json!({})).await;
}

/// `segv`: SIGSEGV in `victim`, handled with a hand-written restorer without CFI
/// installed by a raw `rt_sigaction` with `SA_RESTORER`. `alrm`: SIGALRM interrupts
/// `spinner` (glibc's `__restore_rt`). `nested`: SIGUSR1's handler raises SIGUSR2.
/// `mask`: a SIGSEGV handler unblocks SIGSEGV and blocks SIGTERM (as before a
/// `siglongjmp`). `nodefer`: SIGUSR1 with `SA_NODEFER` and `sa_mask` {SIGINT}. `jmp`:
/// SIGUSR1's handler `siglongjmp`s out of `kicker`, which then takes SIGUSR2 at the same
/// place. `fake`: CFI-less `fake_tramp` calls `stopper`, the sigreturn bytes after the
/// call. `fakecfi`: the same bytes after a call in a function with CFI. Every handler
/// that is not jumped out of calls `in_handler`.
const SIG_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <unistd.h>

__asm__(".text\n.globl my_restorer\n.type my_restorer,@function\nmy_restorer:\n"
        "\tmov $15, %eax\n\tsyscall\n\t.size my_restorer, .-my_restorer\n");
void my_restorer(void);
struct ksa {
    void (*h)(int);
    unsigned long flags;
    void (*restorer)(void);
    unsigned long mask;
};

volatile long spins;
volatile int got;
__attribute__((noinline)) void in_handler(int s) { got += s; }
static void on_segv(int s) { in_handler(s); _exit(0); }
static void on_alrm(int s) { in_handler(s); }
static void on_usr2(int s) { in_handler(s); }
static void on_usr1(int s) { (void)s; raise(SIGUSR2); }
static void on_segv_mask(int s) {
    sigset_t m;
    sigemptyset(&m);
    sigaddset(&m, SIGSEGV);
    sigprocmask(SIG_UNBLOCK, &m, 0);
    sigemptyset(&m);
    sigaddset(&m, SIGTERM);
    sigprocmask(SIG_BLOCK, &m, 0);
    in_handler(s);
    _exit(0);
}
static sigjmp_buf env;
__attribute__((noinline)) void jumper(int s) { got += s & 0; siglongjmp(env, 1); }
static void on_jmp(int s) { jumper(s); }
__attribute__((noinline)) void kicker(int s) {
    raise(s); // L:kick
}
__attribute__((noinline)) void stopper(void) { __asm__ volatile("nop" ::: "memory"); got++; }
__asm__(".text\n.globl fake_tramp\n.type fake_tramp,@function\nfake_tramp:\n"
        "\tsub $8,%rsp\n\tcall stopper\n\tmov $15,%eax\n\tsyscall\n\tadd $8,%rsp\n\tret\n"
        "\t.size fake_tramp, .-fake_tramp\n");
void fake_tramp(void);
__attribute__((noinline)) void fake_cfi(void) {
    stopper();
    if (got > 0) return;
    __asm__ volatile("mov $15,%%eax\n\tsyscall" ::: "rax", "rcx", "r11", "memory");
}
static void install(int sig, void (*h)(int), int flags, int extra) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h;
    sa.sa_flags = flags;
    sigemptyset(&sa.sa_mask);
    if (extra) sigaddset(&sa.sa_mask, extra);
    sigaction(sig, &sa, 0);
}

__attribute__((noinline)) void victim(volatile int *p) {
    *p = 1; // L:fault
}
__attribute__((noinline)) void spinner(void) {
    while (!got) spins++; // L:spin
}
__attribute__((noinline)) void nester(void) {
    raise(SIGUSR1); // L:nest
}

int main(int argc, char **argv) {
    const char *m = argc > 1 ? argv[1] : "";
    if (!strcmp(m, "segv")) {
        struct ksa sa = { on_segv, 0x04000000UL, my_restorer, 0 };
        syscall(SYS_rt_sigaction, SIGSEGV, &sa, 0, 8);
        victim(0);
    } else if (!strcmp(m, "mask")) {
        install(SIGSEGV, on_segv_mask, 0, 0);
        victim(0);
    } else if (!strcmp(m, "nodefer")) {
        install(SIGUSR1, on_alrm, SA_NODEFER, SIGINT);
        raise(SIGUSR1);
    } else if (!strcmp(m, "jmp")) {
        install(SIGUSR1, on_jmp, 0, 0);
        install(SIGUSR2, on_usr2, 0, 0);
        for (int i = 0; i < 2; i++) {
            if (!sigsetjmp(env, 1)) kicker(i ? SIGUSR2 : SIGUSR1);
        }
    } else if (!strcmp(m, "fake")) {
        fake_tramp();
    } else if (!strcmp(m, "fakecfi")) {
        fake_cfi();
    } else if (!strcmp(m, "alrm")) {
        signal(SIGALRM, on_alrm);
        struct itimerval it = { { 0, 0 }, { 0, 20000 } };
        setitimer(ITIMER_REAL, &it, 0);
        spinner();
    } else {
        signal(SIGUSR1, on_usr1);
        signal(SIGUSR2, on_usr2);
        nester();
    }
    return 0;
}
"#;

fn sig_line(name: &str) -> i64 {
    let marker = format!("// L:{name}");
    SIG_FIXTURE
        .lines()
        .position(|l| l.contains(&marker))
        .unwrap_or_else(|| panic!("no {marker}")) as i64
        + 1
}

/// Launch `mode` and continue (passing its signals) until `in_handler`'s breakpoint.
async fn to_handler(state: &Arc<Mutex<AppState>>, mode: &str) {
    to_breakpoint(state, mode, "in_handler").await;
}

/// Launch `mode` and continue (passing its signals) until the breakpoint at `at`.
async fn to_breakpoint(state: &Arc<Mutex<AppState>>, mode: &str, at: &str) {
    tool(state, "launch", json!({ "binary": "sigs", "args": [mode] })).await;
    let bp = tool(state, "set_breakpoint", json!({ "addr": at })).await;
    for _ in 0..8 {
        let stop = cont(state).await;
        if stop["stop_reason"]["breakpoint_id"] == bp["id"] {
            return;
        }
        assert_eq!(stop["stop_reason"]["kind"], "signal", "{mode}: {stop}");
    }
    panic!("{mode}: in_handler never reached");
}

/// The detail frames of the current thread's backtrace.
async fn frames(state: &Arc<Mutex<AppState>>) -> Vec<Value> {
    let bt = tool(
        state,
        "backtrace",
        json!({ "detail": true, "max_frames": 64 }),
    )
    .await;
    bt["frames"].as_array().cloned().unwrap_or_default()
}

// #436: from inside a SIGSEGV handler whose restorer has no CFI, a SIGALRM handler
// (glibc's restorer) and a handler interrupted by another signal, backtrace continues
// into the interrupted code at its exact line, marked as a signal frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unwind_through_signal_frame_without_cfi() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-436-signals", "sigs", SIG_FIXTURE).await;

    // SIGSEGV, hand-written restorer.
    to_handler(&state, "segv").await;
    let fs = frames(&state).await;
    let at = fs
        .iter()
        .position(|f| f["symbol"] == "victim")
        .unwrap_or_else(|| panic!("victim not in the backtrace: {fs:?}"));
    let f = &fs[at];
    assert_eq!(f["signal_frame"], true, "{f}");
    assert_eq!(f["unwound_by"], "signal_frame", "{f}");
    assert_eq!(f["signal"], "SIGSEGV", "{f}");
    assert_eq!(f["line"], sig_line("fault"), "the faulting line: {f}");
    assert_eq!(fs[at - 1]["symbol"], "my_restorer", "{fs:?}");
    assert_eq!(fs[at + 1]["symbol"], "main", "{fs:?}");
    let compact = tool(&state, "backtrace", json!({})).await;
    assert!(
        compact["frames"][at]
            .as_str()
            .is_some_and(|l| l.contains("victim") && l.ends_with("[interrupted by SIGSEGV]")),
        "{compact}"
    );
    let locals = tool(
        &state,
        "frame_locals",
        json!({ "frame": at, "detail": true }),
    )
    .await;
    assert_eq!(locals["signal_frame"], true, "{locals}");
    assert_eq!(
        var(&locals, "p")["value"]
            .as_str()
            .map(|v| v.ends_with('0')),
        Some(true),
        "{locals}"
    );
    tool(&state, "stop", json!({})).await;

    // SIGALRM interrupting a loop, glibc's __restore_rt.
    to_handler(&state, "alrm").await;
    let fs = frames(&state).await;
    let at = fs
        .iter()
        .position(|f| f["symbol"] == "spinner")
        .unwrap_or_else(|| panic!("spinner not in the backtrace: {fs:?}"));
    assert_eq!(fs[at]["signal_frame"], true, "{fs:?}");
    assert_eq!(fs[at]["signal"], "SIGALRM", "{fs:?}");
    assert_eq!(fs[at]["line"], sig_line("spin"), "{fs:?}");
    assert_eq!(fs[at + 1]["symbol"], "main", "{fs:?}");
    tool(&state, "stop", json!({})).await;

    // Nested: SIGUSR2 raised in SIGUSR1's handler, raised in nester.
    to_handler(&state, "nested").await;
    let fs = frames(&state).await;
    let signals: Vec<&str> = fs
        .iter()
        .filter(|f| f["signal_frame"] == true)
        .map(|f| text(&f["signal"]))
        .collect();
    assert_eq!(signals, vec!["SIGUSR2", "SIGUSR1"], "{fs:?}");
    let usr1 = fs.iter().position(|f| f["symbol"] == "on_usr1");
    let nester = fs.iter().position(|f| f["symbol"] == "nester");
    assert!(
        usr1.is_some() && nester > usr1,
        "on_usr1 then nester: {fs:?}"
    );
    let n = &fs[nester.unwrap()];
    assert_eq!(n["line"], sig_line("nest"), "{n}");
    // Each one from Petard's own record of the delivery.
    for f in fs.iter().filter(|f| f["signal_frame"] == true) {
        assert_eq!(f["signal_source"], "delivery", "{f}");
    }
    tool(&state, "stop", json!({})).await;
}

/// The signal frames of the current backtrace: (symbol, signal, signal_source).
fn signal_frames(fs: &[Value]) -> Vec<(String, Value, Value)> {
    fs.iter()
        .filter(|f| f["signal_frame"] == true)
        .map(|f| {
            (
                text(&f["symbol"]).to_string(),
                f["signal"].clone(),
                f["signal_source"].clone(),
            )
        })
        .collect()
}

// #436 (PR #840 review): the signal a frame names is the one delivered there, never
// mask arithmetic a handler can defeat: a SIGSEGV handler that unblocks SIGSEGV and
// blocks SIGTERM is SIGSEGV, an SA_NODEFER SIGUSR1 whose sa_mask holds SIGINT is
// SIGUSR1, and after a siglongjmp out of a SIGUSR1 handler a SIGUSR2 taken at the same
// place is SIGUSR2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_frames_name_the_delivered_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-436-sigsrc", "sigs", SIG_FIXTURE).await;

    to_handler(&state, "mask").await;
    let fs = frames(&state).await;
    let sf = signal_frames(&fs);
    assert_eq!(sf.len(), 1, "{fs:?}");
    assert_eq!(sf[0].0, "victim", "{fs:?}");
    assert_eq!(sf[0].1, "SIGSEGV", "{fs:?}");
    assert_eq!(sf[0].2, "delivery", "{fs:?}");
    let compact = tool(&state, "backtrace", json!({})).await;
    let lines = compact["frames"].as_array().cloned().unwrap_or_default();
    assert!(
        lines
            .iter()
            .any(|l| text(l).ends_with("[interrupted by SIGSEGV]")),
        "{compact}"
    );
    assert!(!compact.to_string().contains("SIGTERM"), "{compact}");
    let at = fs.iter().position(|f| f["symbol"] == "victim").unwrap();
    let locals = tool(&state, "frame_locals", json!({ "frame": at })).await;
    assert_eq!(locals["signal"], "SIGSEGV", "{locals}");
    assert_eq!(locals["signal_source"], "delivery", "{locals}");
    tool(&state, "stop", json!({})).await;

    to_handler(&state, "nodefer").await;
    let fs = frames(&state).await;
    let sf = signal_frames(&fs);
    assert_eq!(sf.len(), 1, "{fs:?}");
    assert_eq!(sf[0].1, "SIGUSR1", "not SIGINT: {fs:?}");
    assert_eq!(sf[0].2, "delivery", "{fs:?}");
    tool(&state, "stop", json!({})).await;

    // SIGUSR1 at kicker's raise, jumped out of; then SIGUSR2 at the same place.
    to_breakpoint(&state, "jmp", "jumper").await;
    let first = signal_frames(&frames(&state).await);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].1, "SIGUSR1", "{first:?}");
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "in_handler" })).await;
    let mut reached = false;
    for _ in 0..8 {
        let stop = cont(&state).await;
        if stop["stop_reason"]["breakpoint_id"] == bp["id"] {
            reached = true;
            break;
        }
        assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    }
    assert!(reached, "SIGUSR2's handler never ran");
    let fs = frames(&state).await;
    let sf = signal_frames(&fs);
    assert_eq!(sf.len(), 1, "{fs:?}");
    assert_eq!(
        sf[0].1, "SIGUSR2",
        "the later delivery, not the stale one: {fs:?}"
    );
    assert_eq!(sf[0].2, "delivery", "{fs:?}");
    let kicker = fs.iter().position(|f| f["symbol"] == "kicker");
    assert!(kicker.is_some(), "{fs:?}");
    tool(&state, "stop", json!({})).await;
}

// #436 (PR #840 review): the sigreturn bytes after a `call` are not a trampoline, in
// CFI-less asm and in a function with CFI alike: no signal frame, and the walk goes on
// through the caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigreturn_bytes_after_a_call_are_not_a_signal_frame() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-436-fake", "sigs", SIG_FIXTURE).await;
    for (mode, caller) in [("fake", "fake_tramp"), ("fakecfi", "fake_cfi")] {
        to_breakpoint(&state, mode, "stopper").await;
        let fs = frames(&state).await;
        assert!(signal_frames(&fs).is_empty(), "{mode}: {fs:?}");
        assert_eq!(fs[1]["symbol"], caller, "{mode}: {fs:?}");
        assert!(
            fs[1]["signal_frame"].is_null() && fs[1]["unwound_by"] != "signal_frame",
            "{mode}: {fs:?}"
        );
        if mode == "fakecfi" {
            assert_eq!(fs[2]["symbol"], "main", "{mode}: {fs:?}");
        }
        tool(&state, "stop", json!({})).await;
    }
}
