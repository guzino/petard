// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The sandbox audit (#492): syscalls the container's seccomp profile denies the target,
//! recorded as evidence the agent cannot forge.

use super::*;

/// `deny`: `unshare(CLONE_NEWUSER)`, which the profile refuses, then `after(rc, errno)`.
/// `ok`: only calls the profile allows, then `after(0, 0)`. No threads: glibc's
/// `pthread_create` tries `clone3` first, which the profile answers with ENOSYS.
/// `thread`: a worker thread makes the denied call; `after(rc, errno)` with its result.
/// `many`: 1100 denied calls, then `after(0, 0)`.
const AUDIT_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

volatile int sink;
__attribute__((noinline)) void after(int rc, int err) { sink = rc * 1000 + err; }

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
    if (argc > 1 && !strcmp(argv[1], "many")) {
        for (int i = 0; i < 1100; i++) unshare(CLONE_NEWUSER);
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
        .filter(|n| n.id.starts_with("trace:sandbox_denials"))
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
        json!({ "binary": "audit_fx", "args": ["deny"], "audit_sandbox": true }),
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
        id.starts_with(&format!("trace:sandbox_denials:pid{pid}:")),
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
    for k in [key.as_str(), "sandbox_denials:pid1:1", " Sandbox_Denials:x"] {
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
        json!({ "binary": "audit_fx", "args": ["ok"], "audit_sandbox": true }),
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
        json!({ "binary": "audit_fx", "args": ["thread"], "audit_sandbox": true }),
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
        json!({ "binary": "audit_fx", "args": ["many"], "audit_sandbox": true }),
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
        json!({ "binary": "audit_fx", "args": ["deny"] }),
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
