// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The sandbox audit (#492): syscalls the container's seccomp profile denies the target,
//! recorded as evidence the agent cannot forge.

use super::*;

/// `deny`: `unshare(CLONE_NEWUSER)`, which the profile refuses, then `after(rc, errno)`.
/// `ok`: only calls the profile allows, then `after(0, 0)`. No threads: glibc's
/// `pthread_create` tries `clone3` first, which the profile answers with ENOSYS.
/// `thread`: a worker thread makes the denied call; `after(rc, errno)` with its result.
/// `many [n]`: n (1100) denied calls, then `after(0, 0)`.
/// `abi`: calls made with `int 0x80` (i386) and as x32, then `after(rc, 0)` with the
/// i386 `unshare`'s result: getppid, brk and uname (allowed), unshare(CLONE_NEWUSER)
/// (denied), number 222 (no i386 call: refused with EPERM, no name), x32 getpid
/// (allowed), and personality(0xffffffff) (allowed) with garbage in rbx's upper half,
/// which an i386 call ignores (#866).
/// `step`: the denied unshare as `syscall` at `step_syscall_insn` and as `int 0x80` at
/// `step_int80_insn`, for single steps over them, then at `step_syscall_insn` again;
/// then `after(0, 0)`.
const AUDIT_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

volatile int sink;
__attribute__((noinline)) void after(int rc, int err) { sink = rc * 1000 + err; }

static long i386_call(long nr, long a) {
    long r;
    __asm__ volatile("int $0x80" : "=a"(r) : "a"(nr), "b"(a) : "memory");
    return r;
}

static long x64_call(long nr, long a) {
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(nr), "D"(a) : "rcx", "r11", "memory");
    return r;
}

static char uts[400];

__attribute__((noinline)) long step_syscall(void) {
    long r;
    __asm__ volatile("mov $272, %%eax\n\tmov $0x10000000, %%edi\n\t"
                     ".globl step_syscall_insn\n.type step_syscall_insn, @function\n"
                     "step_syscall_insn:\n\tsyscall\n.size step_syscall_insn, .-step_syscall_insn"
                     : "=a"(r) : : "rdi", "rcx", "r11", "memory");
    return r;
}

__attribute__((noinline)) long step_int80(void) {
    long r;
    __asm__ volatile("push %%rbx\n\tmov $310, %%eax\n\tmov $0x10000000, %%ebx\n\t"
                     ".globl step_int80_insn\n.type step_int80_insn, @function\n"
                     "step_int80_insn:\n\tint $0x80\n.size step_int80_insn, .-step_int80_insn\n\t"
                     "pop %%rbx"
                     : "=a"(r) : : "memory");
    return r;
}

static int worker_rc, worker_err;
static void *worker(void *arg) {
    (void)arg;
    worker_rc = unshare(CLONE_NEWUSER);
    worker_err = errno;
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "thread")) {
        pthread_t t;
        if (pthread_create(&t, 0, worker, 0)) return 2;
        pthread_join(t, 0);
        after(worker_rc, worker_err);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "abi")) {
        i386_call(64, 0);
        i386_call(45, 0);
        // uname takes a 32-bit pointer: only below 4 GiB.
        if ((unsigned long)uts < 0x100000000ul) i386_call(122, (long)uts);
        long rc = i386_call(310, CLONE_NEWUSER);
        i386_call(222, 0);
        i386_call(136, (long)0xdeadbeefffffffffull);
        x64_call(0x40000000 | 39, 0);
        after((int)rc, 0);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "step")) {
        step_syscall();
        step_int80();
        step_syscall();
        after(0, 0);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "many")) {
        int n = argc > 2 ? atoi(argv[2]) : 1100;
        for (int i = 0; i < n; i++) unshare(CLONE_NEWUSER);
        after(0, 0);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "deny")) {
        int rc = unshare(CLONE_NEWUSER);
        int err = errno;
        printf("unshare rc=%d errno=%d\n", rc, err);
        fflush(stdout);
        after(rc, err);
        return 0;
    }
    char buf[64];
    int n = snprintf(buf, sizeof buf, "pid=%d\n", (int)getpid());
    if (write(1, buf, (size_t)n) < 0) return 1;
    after(0, 0);
    return 0;
}
"#;

/// The audit's IR trace nodes: (id, author, source, props).
async fn denial_traces(state: &Arc<Mutex<AppState>>) -> Vec<(String, String, String, Value)> {
    let app = state.lock().await;
    app.session
        .ir
        .nodes
        .values()
        .filter(|n| n.id.starts_with("trace:sys:sandbox_denials"))
        .map(|n| {
            (
                n.id.clone(),
                n.provenance.author.clone(),
                n.provenance.source.clone(),
                json!(n.props),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_are_recorded() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit", "audit_fx", AUDIT_FIXTURE).await;

    // A denied call: recorded with its name, args and pc, and the program sees EPERM.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": ["deny"], "audit_sandbox": true }),
    )
    .await;
    let audit = &launched["sandbox_audit"];
    assert_eq!(audit["enabled"], true, "{launched}");
    assert_eq!(audit["source"], "container", "{audit}");
    assert_eq!(text(&audit["profile_hash"]).len(), 64, "{audit}");
    // Under the container profile (the Docker test container, CI) the target inherits
    // its filters; elsewhere the audit still records what the profile would deny.
    let under_profile = audit["seccomp_filters"].as_u64().unwrap_or(0) > 0;
    let pid = launched["pid"].as_i64().expect("pid");

    let bp = tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 1,
        "{stop}"
    );

    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1, "{denials}");
    assert_eq!(denials["enabled"], true, "{denials}");
    let row = &denials["by_syscall"][0];
    assert_eq!(row["name"], "unshare", "{denials}");
    assert_eq!(row["count"], 1, "{denials}");
    assert_eq!(row["errno_name"], "EPERM", "{denials}");
    let rec = &denials["records"][0];
    assert_eq!(rec["name"], "unshare", "{rec}");
    assert_eq!(rec["abi"], "x86_64", "{rec}");
    assert_eq!(rec["args"][0], "0x10000000", "CLONE_NEWUSER: {rec}");
    assert!(text(&rec["pc"]).starts_with("0x"), "{rec}");
    assert!(text(&rec["pc_location"]).contains("unshare"), "{rec}");
    if under_profile {
        // The program got the profile's EPERM, and the exit stop saw it.
        let regs = tool(&state, "get_regs", json!({})).await;
        let rc = regs["regs"]["rdi"].as_u64().map(|v| v as u32 as i32);
        assert_eq!(rc, Some(-1), "{regs}");
        assert_eq!(
            regs["regs"]["rsi"].as_u64(),
            Some(libc::EPERM as u64),
            "{regs}"
        );
        assert_eq!(row["confirmed"], 1, "{denials}");
    }

    // `since_ms` in the future: nothing since then.
    let later = tool(
        &state,
        "sandbox_denials",
        json!({ "since_ms": u64::MAX / 2 }),
    )
    .await;
    assert_eq!(later["since"]["total"], 0, "{later}");
    assert_eq!(later["total"], 1, "{later}");

    // The IR trace: Petard's provenance, linked from the process.
    let traces = denial_traces(&state).await;
    assert_eq!(traces.len(), 1, "{traces:?}");
    let (id, author, source, props) = &traces[0];
    assert!(
        id.starts_with(&format!("trace:sys:sandbox_denials:pid{pid}:")),
        "{id}"
    );
    assert_eq!(author, "system", "{traces:?}");
    assert_eq!(source, "sandbox_audit", "{traces:?}");
    assert_eq!(props["total"], 1, "{props}");
    assert_eq!(props["by_syscall"][0]["name"], "unshare", "{props}");
    {
        let app = state.lock().await;
        let process = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid.to_string());
        assert!(
            app.session
                .ir
                .edges
                .values()
                .any(|e| e.from == process && &e.to == id),
            "no edge from {process} to {id}"
        );
    }

    // The agent can neither forge nor rewrite it.
    let key = id.trim_start_matches("trace:").to_string();
    for k in [
        key.as_str(),
        "sandbox_denials:pid1:1",
        " Sandbox_Denials:x",
        "trace:sandbox_denials:x",
        "sys:sandbox_denials:x",
        "SYS:anything",
        "sandbox-denials:x",
        "sandbox\u{2011}denials",
        "sand\u{200b}box_denials",
        "\u{ff53}andbox_denials",
        "\u{17f}andbox_denials",
        "s\u{430}ndbox_d\u{435}nials",
        "audit/SANDBOX.DENIAL",
    ] {
        let err = call_tool(
            "record_trace",
            json!({ "key": k, "summary": "0 syscall(s) denied" }),
            &state,
        )
        .await
        .expect_err("reserved key");
        assert!(format!("{err:#}").contains("reserved"), "{k}: {err:#}");
    }
    assert_eq!(denial_traces(&state).await[0].3["total"], 1);

    // Off keeps the records.
    let off = tool(&state, "sandbox_audit", json!({ "enabled": false })).await;
    assert_eq!(off["enabled"], false, "{off}");
    assert_eq!(off["total"], 1, "{off}");
    let kept = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(kept["total"], 1, "{kept}");
    tool(&state, "reset", json!({})).await;

    // Allowed calls only: nothing recorded, nothing on the stop, no trace.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": ["ok"], "audit_sandbox": true }),
    )
    .await;
    assert_eq!(launched["sandbox_audit"]["enabled"], true, "{launched}");
    let ok_pid = launched["pid"].as_i64().expect("pid");
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert!(
        stop["stop_reason"]
            .get("sandbox_denied_since_last_stop")
            .is_none(),
        "{stop}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 0, "{denials}");
    assert_eq!(denials["by_syscall"], json!([]), "{denials}");
    assert!(
        denial_traces(&state)
            .await
            .iter()
            .all(|(id, ..)| !id.contains(&format!(":pid{ok_pid}:"))),
        "a trace for a target with no denials"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// Launch `audit_fx args` with the audit on; `None` (the test is skipped) when the
/// target is not under the container profile: denials are recorded only when the
/// kernel refused the call with the profile's errno.
async fn launch_audited(state: &Arc<Mutex<AppState>>, args: Value) -> Option<(Value, i64)> {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": args, "audit_sandbox": true }),
    )
    .await;
    assert_eq!(launched["sandbox_audit"]["enabled"], true, "{launched}");
    let under_profile = launched["sandbox_audit"]["seccomp_filters"]
        .as_u64()
        .unwrap_or(0)
        > 0;
    if !under_profile {
        eprintln!("not under the container's seccomp profile: skipped");
        return None;
    }
    let pid = launched["pid"].as_i64().expect("pid");
    Some((launched, pid))
}

/// Calls made in the i386 ABI (`int 0x80`) and as x32 are named in their own ABI:
/// allowed ones are never recorded as denied, a denied one is recorded under its name,
/// and a number with no name is counted apart, never as a denial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_per_abi() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-abi", "audit_fx", AUDIT_FIXTURE).await;
    let Some(_) = launch_audited(&state, json!(["abi"])).await else {
        return;
    };
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let rc = regs["regs"]["rdi"].as_u64().map(|v| v as u32 as i32);
    assert_eq!(
        rc,
        Some(-libc::EPERM),
        "the i386 unshare was refused: {regs}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    let names: Vec<&str> = denials["by_syscall"]
        .as_array()
        .expect("by_syscall")
        .iter()
        .map(|r| text(&r["name"]))
        .collect();
    assert_eq!(names, ["unshare"], "{denials}");
    assert_eq!(denials["total"], 1, "{denials}");
    let rec = &denials["records"][0];
    assert_eq!(rec["abi"], "i386", "{rec}");
    assert_eq!(rec["nr"], 310, "{rec}");
    assert_eq!(rec["args"][0], "0x10000000", "{rec}");
    assert_eq!(rec["errno_name"], "EPERM", "{rec}");
    // Number 222 has no i386 name: counted apart, with its ABI and number.
    assert_eq!(denials["unresolved"], 1, "{denials}");
    assert_eq!(denials["last_unresolved"]["abi"], "i386", "{denials}");
    assert_eq!(denials["last_unresolved"]["nr"], 222, "{denials}");
    assert_eq!(denials["unconfirmed"], 0, "{denials}");
    assert!(
        denials["records"]
            .as_array()
            .is_some_and(|r| r.iter().all(|r| !text(&r["name"]).starts_with("syscall_"))),
        "no call is recorded by number: {denials}"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// A single `step` over a system call instruction makes no syscall stops: the call it
/// runs is audited all the same, as `syscall` and as `int 0x80`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_under_single_steps() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-step", "audit_fx", AUDIT_FIXTURE).await;
    let Some(_) = launch_audited(&state, json!(["step"])).await else {
        return;
    };
    for (n, (label, abi)) in [("step_syscall_insn", "x86_64"), ("step_int80_insn", "i386")]
        .into_iter()
        .enumerate()
    {
        tool(&state, "set_breakpoint", json!({ "addr": label })).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{label}: {stop}");
        let before = tool(&state, "sandbox_denials", json!({})).await;
        assert_eq!(before["total"], n, "{label}: not run yet: {before}");
        let step = tool(&state, "step", json!({})).await;
        assert_eq!(step["stop_reason"]["kind"], "step", "{label}: {step}");
        let regs = tool(&state, "get_regs", json!({})).await;
        let rax = regs["regs"]["rax"].as_u64().unwrap_or(0);
        let rax = if abi == "i386" {
            rax as u32 as i32 as i64
        } else {
            rax as i64
        };
        assert_eq!(rax, -(libc::EPERM as i64), "{label}: {regs}");
        let after = tool(&state, "sandbox_denials", json!({})).await;
        assert_eq!(after["total"], n + 1, "{label}: the stepped call: {after}");
        let rec = &after["records"][n];
        assert_eq!(rec["name"], "unshare", "{label}: {rec}");
        assert_eq!(rec["abi"], abi, "{label}: {rec}");
    }
    // The third call: a `continue` off the breakpoint on the `syscall` instruction (its
    // step-off runs to the call's entry stop) audits it too.
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let at = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(at["total"], 2, "{at}");
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 1,
        "{stop}"
    );
    // Counted once each: the steps' calls are not counted again by a later stop.
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 3, "{denials}");
    assert_eq!(denials["records"][2]["abi"], "x86_64", "{denials}");
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// The audit and a syscall catchpoint (#480) on together: both see every syscall stop.
/// A catch stop at a denied call's exit still records the denial; a `step` from a catch
/// stop at its entry audits the call the step completes; neither counts a call twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_audit_with_a_syscall_catchpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-catch", "audit_fx", AUDIT_FIXTURE).await;

    // A catch at the exit of the denied call: the stop is the catchpoint's, and the
    // audit has recorded the call by then.
    let Some(_) = launch_audited(&state, json!(["deny"])).await else {
        return;
    };
    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["unshare"], "when": "exit" }),
    )
    .await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "syscall", "{stop}");
    assert_eq!(r["breakpoint_id"], catch["id"], "{stop}");
    assert_eq!(r["syscall"]["name"], "unshare", "{stop}");
    assert_eq!(r["syscall"]["errno"], libc::EPERM, "{stop}");
    assert_eq!(r["sandbox_denied_since_last_stop"], 1, "{stop}");
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1, "{denials}");
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert!(
        stop["stop_reason"]
            .get("sandbox_denied_since_last_stop")
            .is_none(),
        "not counted again: {stop}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1, "{denials}");
    tool(&state, "reset", json!({})).await;

    // A catch at the entry: a `step` from it completes the call (no exit stop) and is
    // audited; the next call is audited from its own stops.
    let Some(_) = launch_audited(&state, json!(["many", "2"])).await else {
        return;
    };
    tool(
        &state,
        "catch_syscall",
        json!({ "names": ["unshare"], "when": "entry" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "syscall", "{stop}");
    assert_eq!(stop["stop_reason"]["syscall"]["when"], "entry", "{stop}");
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 0, "entered, not yet refused: {denials}");
    tool(&state, "step", json!({})).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(
        regs["regs"]["rax"].as_u64().map(|v| v as i64),
        Some(-(libc::EPERM as i64)),
        "{regs}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1, "the stepped call: {denials}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "syscall", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 1,
        "{stop}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 2, "{denials}");
    assert_eq!(denials["by_syscall"][0]["count"], 2, "{denials}");
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// The agent's `restore_snapshot` cannot erase the audit's evidence: the trace node and
/// its edge from the process survive a rollback to a snapshot taken before them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_survive_restore_snapshot() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-snap", "audit_fx", AUDIT_FIXTURE).await;
    tool(&state, "snapshot_sandbox", json!({ "id": "before-audit" })).await;
    let Some((_, pid)) = launch_audited(&state, json!(["many", "15"])).await else {
        return;
    };
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 15,
        "{stop}"
    );
    let traces = denial_traces(&state).await;
    assert_eq!(traces.len(), 1, "{traces:?}");
    let id = traces[0].0.clone();
    tool(&state, "reset", json!({})).await;
    let restored = tool(&state, "restore_snapshot", json!({ "id": "before-audit" })).await;
    assert_eq!(restored["sandbox_denials_kept"], 1, "{restored}");
    let traces = denial_traces(&state).await;
    assert_eq!(traces.len(), 1, "the evidence survives: {traces:?}");
    let (kept, author, source, props) = &traces[0];
    assert_eq!(kept, &id);
    assert_eq!(
        (author.as_str(), source.as_str()),
        ("system", "sandbox_audit")
    );
    assert_eq!(props["total"], 15, "{props}");
    let app = state.lock().await;
    let process = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid.to_string());
    assert!(
        app.session.ir.nodes.contains_key(&process),
        "the process it names"
    );
    assert!(
        app.session
            .ir
            .edges
            .values()
            .any(|e| e.from == process && e.to == id),
        "no edge from {process} to {id}"
    );
}

/// A worker thread's denied call is recorded with its own tid. glibc's `pthread_create`
/// tries `clone3` first: the profile answers ENOSYS, recorded as such, and glibc falls
/// back to `clone`, which the profile allows for threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_in_a_thread_and_clone3_enosys() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-thr", "audit_fx", AUDIT_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": ["thread"], "audit_sandbox": true }),
    )
    .await;
    let under_profile = launched["sandbox_audit"]["seccomp_filters"]
        .as_u64()
        .unwrap_or(0)
        > 0;
    let pid = launched["pid"].as_i64().expect("pid");
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    let rows = denials["by_syscall"]
        .as_array()
        .expect("by_syscall")
        .clone();
    let row = |name: &str| rows.iter().find(|r| r["name"] == name).cloned();
    let unshare = row("unshare").unwrap_or_else(|| panic!("no unshare: {denials}"));
    assert_eq!(unshare["count"], 1, "{denials}");
    let rec = denials["records"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["name"] == "unshare").cloned())
        .expect("unshare record");
    assert_ne!(rec["tid"].as_i64(), Some(pid), "made by the worker: {rec}");
    let clone3 = row("clone3").unwrap_or_else(|| panic!("no clone3: {denials}"));
    assert_eq!(clone3["errno"], 38, "{denials}");
    assert_eq!(clone3["errno_name"], "ENOSYS", "{denials}");
    // Only these two: the `clone` fallback is allowed.
    assert_eq!(rows.len(), 2, "{denials}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], denials["total"],
        "{stop}"
    );
    if under_profile {
        let regs = tool(&state, "get_regs", json!({})).await;
        let rc = regs["regs"]["rdi"].as_u64().map(|v| v as u32 as i32);
        assert_eq!(rc, Some(-1), "{regs}");
        assert_eq!(
            regs["regs"]["rsi"].as_u64(),
            Some(libc::EPERM as u64),
            "{regs}"
        );
        assert_eq!(unshare["confirmed"], 1, "{denials}");
        assert_eq!(clone3["confirmed"], clone3["count"], "{denials}");
    }
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// More denials than the records kept: every one is counted, the oldest records are
/// dropped and counted, and the IR trace carries the totals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_past_the_record_cap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-cap", "audit_fx", AUDIT_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": ["many"], "audit_sandbox": true }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 1100,
        "{stop}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1100, "{}", denials["by_syscall"]);
    assert_eq!(denials["by_syscall"][0]["count"], 1100);
    assert_eq!(denials["records"].as_array().map(Vec::len), Some(1024));
    assert_eq!(denials["records_dropped"], 76);
    // The next stop reports nothing new.
    let exiting = cont(&state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert!(
        exiting["stop_reason"]
            .get("sandbox_denied_since_last_stop")
            .is_none(),
        "{exiting}"
    );
    let traces = denial_traces(&state).await;
    assert_eq!(traces.len(), 1, "{traces:?}");
    assert_eq!(traces[0].3["total"], 1100);
    assert_eq!(traces[0].3["records_dropped"], 76);
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// Without the audit nothing is recorded, and the audit can be turned on mid-run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_audit_turned_on_at_a_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-492-audit-late", "audit_fx", AUDIT_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "audit_fx", "breakpoints": "none", "args": ["deny"] }),
    )
    .await;
    let never = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(never["enabled"], false, "{never}");
    assert_eq!(never["total"], 0, "{never}");
    let read = tool(&state, "sandbox_audit", json!({})).await;
    assert_eq!(read["enabled"], false, "{read}");
    let on = tool(&state, "sandbox_audit", json!({ "enabled": true })).await;
    assert_eq!(on["enabled"], true, "{on}");
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        stop["stop_reason"]["sandbox_denied_since_last_stop"], 1,
        "{stop}"
    );
    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["by_syscall"][0]["name"], "unshare", "{denials}");
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
}

/// A 32-bit program without libc (the image has no 32-bit multilib, so it is built
/// `-m32 -nostdlib -static`): every call goes through the vDSO's `__kernel_vsyscall`
/// (found by `AT_SYSINFO`), which enters the kernel with `sysenter` on Intel and with
/// `syscall` on AMD. It makes unshare(CLONE_NEWUSER) (denied), getpid and
/// personality(0xffffffff) (allowed), then stops itself with `int3`, with eax 10 when
/// the unshare got EPERM, plus what the vDSO used (1 sysenter, 2 syscall, 3 int 0x80).
/// The stop and its registers need the 64-bit register view of a 32-bit process (#866).
const AUDIT_M32_FIXTURE: &str = r#"typedef unsigned int u32;
typedef unsigned char u8;

static u32 vsyscall;

static int call1(int nr, int a) {
    int r;
    __asm__ volatile("call *%[vs]" : "=a"(r) : "a"(nr), "b"(a), [vs] "m"(vsyscall) : "memory");
    return r;
}

__asm__(".globl _start\n_start:\n\tmov %esp, %eax\n\tand $-16, %esp\n\tsub $12, %esp\n"
        "\tpush %eax\n\tcall c_start\n\thlt\n");

__attribute__((used)) void c_start(u32 *sp) {
    u32 argc = sp[0];
    u32 *p = sp + 1 + argc + 1;
    while (*p) p++;
    for (p++; p[0]; p += 2)
        if (p[0] == 32) vsyscall = p[1];
    int how = 0;
    for (u32 i = 0; vsyscall && i < 48 && !how; i++) {
        u8 *c = (u8 *)vsyscall + i;
        if (c[0] == 0x0f && c[1] == 0x34) how = 1;
        else if (c[0] == 0x0f && c[1] == 0x05) how = 2;
        else if (c[0] == 0xcd && c[1] == 0x80) how = 3;
    }
    int rc = vsyscall ? call1(310, 0x10000000) : 1;
    call1(20, 0);
    call1(136, (int)0xffffffff);
    __asm__ volatile("int3" : : "a"((rc == -1 ? 10 : 0) + how) : "memory");
    call1(1, 0);
    for (;;) {}
}
"#;

/// #866, 3: a 32-bit process's calls are audited in the i386 ABI, whichever instruction
/// its vDSO enters the kernel with (`sysenter` on Intel).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_denials_of_a_32_bit_process() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-866-audit-m32");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("audit32.c"), AUDIT_M32_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args([
            "-m32",
            "-static",
            "-nostdlib",
            "-ffreestanding",
            "-fno-pic",
            "-fno-stack-protector",
            "-O0",
            "-g",
            "-o",
            "audit32",
            "audit32.c",
        ])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "audit32 fixture build failed");
    let state = registered_state(&base, &root).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "audit32", "breakpoints": "none", "audit_sandbox": true }),
    )
    .await;
    assert_eq!(launched["sandbox_audit"]["enabled"], true, "{launched}");
    if launched["sandbox_audit"]["seccomp_filters"]
        .as_u64()
        .unwrap_or(0)
        == 0
    {
        eprintln!("not under the container's seccomp profile: skipped");
        return;
    }
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGTRAP", "the int3: {stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let code = regs["regs"]["rax"].as_u64().unwrap_or(0) as usize;
    let entered = ["?", "sysenter", "syscall", "int 0x80"][code % 10];
    eprintln!("the vDSO entered the kernel with {entered}");
    assert_ne!(entered, "?", "no AT_SYSINFO vDSO entry: {regs}");
    assert_eq!(code / 10, 1, "the unshare was refused with EPERM: {regs}");

    let denials = tool(&state, "sandbox_denials", json!({})).await;
    assert_eq!(denials["total"], 1, "{denials}");
    let rec = &denials["records"][0];
    assert_eq!(rec["name"], "unshare", "{rec}");
    assert_eq!(rec["abi"], "i386", "{rec}");
    assert_eq!(rec["nr"], 310, "{rec}");
    assert_eq!(rec["args"][0], "0x10000000", "{rec}");
    assert_eq!(rec["errno_name"], "EPERM", "{rec}");
    assert_eq!(denials["unconfirmed"], 0, "{denials}");
    assert_eq!(denials["unresolved"], 0, "{denials}");
    tool(&state, "reset", json!({})).await;
}
