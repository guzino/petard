// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Register-held variables in caller frames and unwinding through signal frames (#436).

use super::*;

/// `-O2`: `top` keeps its loop counter `i` in a callee-saved register across the call to
/// `middle`, which uses callee-saved registers for its own loop (saving `top`'s on the
/// stack) and calls `bottom`. `noipa`: without it gcc sees which registers the callees
/// clobber (IPA-RA) and may keep `i` in a caller-saved one across the call.
const OPT_FIXTURE: &str = r#"volatile long sink;
volatile long seen;
volatile long lim = 3;

__attribute__((noipa)) void bottom(long x) { sink = x; }

__attribute__((noipa)) void middle(long n) {
    for (long j = 0; j < lim; j++) {
        bottom(j);
        seen ^= n;
    }
}

__attribute__((noipa)) long top(long count) {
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
// marked as unwound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_reads_callee_saved_registers_in_caller_frames() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state("gcc", "c", "debug-436-o2", "opt", OPT_FIXTURE, &["-O2"]).await;
    tool(&state, "launch", json!({ "binary": "opt" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bottom" })).await;
    // Hit k: top's i = k / 3, middle's j = k % 3. Hit 7: i = 2, j = 1.
    for _ in 0..8 {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    }
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][1]["symbol"], "middle", "{bt}");
    assert_eq!(bt["frames"][2]["symbol"], "top", "{bt}");

    let top = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["i"], "detail": true }),
    )
    .await;
    let i = var(&top, "i");
    assert!(
        text(&i["location"]).starts_with("in "),
        "i is register-held at -O2: {top}"
    );
    assert_eq!(i["value"], "2", "{top}");
    assert!(text(&i["via"]).starts_with("unwound "), "{top}");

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
/// Every handler calls `in_handler`.
const SIG_FIXTURE: &str = r#"#define _GNU_SOURCE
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
    tool(state, "launch", json!({ "binary": "sigs", "args": [mode] })).await;
    let bp = tool(state, "set_breakpoint", json!({ "addr": "in_handler" })).await;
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
    tool(&state, "stop", json!({})).await;
}
