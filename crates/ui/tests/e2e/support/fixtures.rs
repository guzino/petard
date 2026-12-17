// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Response bodies the fake host serves. Fixed values only (no clocks, no randomness), so a
//! scenario renders the same pixels on every run.

use serde_json::{json, Value};

pub const PROJECT_ID: &str = "proj-e2e";
pub const PROJECT_NAME: &str = "e2e-scheduler";

/// `GET /api/chat`: an empty thread in the open project, as the host reports it alongside
/// [`host_status`]. A real host always answers the chat poll, and the app reports a refused
/// poll (#982), so every scenario routes it.
pub fn empty_chat() -> Value {
    json!({
        "ok": true,
        "chat": [],
        "rev": 1,
        "provider": "scripted",
        "provider_ready": true,
        "project": {
            "id": PROJECT_ID,
            "name": PROJECT_NAME,
            "kind": "local",
            "toolchain": "c",
            "mount_status": "mounted",
        },
    })
}

/// `GET /api/host/status` with an open project, idle, and `agents` spawned agents in the run.
pub fn host_status(agents: usize) -> Value {
    let agents: Vec<Value> = (1..=agents)
        .map(|i| {
            json!({
                "agent_id": format!("worker-{i:02}"),
                "role": "worker",
                "status": "completed",
                "task_summary": format!("Task {i}"),
                "started_at_ms": 1_764_245_000_000u64,
                "finished_at_ms": 1_764_245_060_000u64,
            })
        })
        .collect();
    json!({
        "status": "idle",
        "session_id": "sess-e2e",
        "ok": true,
        "provider": "scripted",
        "model": "e2e-model",
        "provider_ready": true,
        "control": "ok",
        "project": {
            "id": PROJECT_ID,
            "name": PROJECT_NAME,
            "kind": "local",
            "toolchain": "c",
            "workspace_path": "/workspace/e2e-scheduler",
            "mount_status": "mounted",
        },
        "run": {
            "epoch": "e2e",
            "seq": 1,
            "state": "idle",
            "mode": "semantic_step",
            "default_mode": "semantic_step",
            "hard_break_on_fix_loop_close": false,
            "agents": agents,
        },
        "version": "e2e",
    })
}

/// A proposed revision with one modified file whose single hunk has `lines` lines, every
/// fourth one long enough to need horizontal scrolling at any window size.
pub fn long_review(lines: usize) -> Value {
    let mut out = Vec::with_capacity(lines);
    let (mut old, mut new) = (100u32, 100u32);
    let (mut adds, mut dels) = (0, 0);
    for i in 0..lines {
        let long = i % 4 == 3;
        let body = if long {
            format!(
                "    scheduler_trace(ctx, \"slot {i:03}\", {}); // {}",
                (0..12)
                    .map(|k| format!("ctx->queue[{i}].weights[{k}] * SCALE_{k}"))
                    .collect::<Vec<_>>()
                    .join(" + "),
                "x".repeat(40)
            )
        } else {
            format!("    run_slot(ctx, {i:03});")
        };
        let (kind, o, n) = match i % 10 {
            3 | 7 => {
                dels += 1;
                old += 1;
                ("del", json!(old - 1), Value::Null)
            }
            4 | 8 => {
                adds += 1;
                new += 1;
                ("add", Value::Null, json!(new - 1))
            }
            _ => {
                old += 1;
                new += 1;
                ("ctx", json!(old - 1), json!(new - 1))
            }
        };
        out.push(json!({ "kind": kind, "old_line": o, "new_line": n, "text": body, "spans": [] }));
    }
    json!({
        "project_id": PROJECT_ID,
        "revision": 4,
        "status": "proposed",
        "etag": "4:proposed:e2e000000400",
        "updated_at_unix_ms": 1_764_245_000_000u64,
        "ir_version": 1,
        "tree_hash": "e2e000000400",
        "working_tree_dirty": false,
        "changed_since_proposed": [],
        "scope": "cumulative",
        "base_rev": null,
        "stats": { "files": 1, "hunks": 1, "additions": adds, "deletions": dels },
        "provenance": {
            "summary": "Rebalance scheduler slots",
            "rationale": "Fixture for the e2e long-diff scenario.",
            "verification": "unverified",
            "verification_basis": "",
            "model_confidence": "",
            "ir_node_ids": [],
            "evidence_ops": []
        },
        "files": [{
            "path": "src/scheduler/slots.c",
            "old_path": null,
            "change_kind": "modified",
            "language": "c",
            "additions": adds,
            "deletions": dels,
            "is_binary": false,
            "too_large": false,
            "hunks": [{
                "id": "e2e000000400",
                "header": format!("@@ -100,{} +100,{} @@", old - 100, new - 100),
                "symbol": "void schedule(struct ctx *ctx)",
                "old_start": 100,
                "old_lines": old - 100,
                "new_start": 100,
                "new_lines": new - 100,
                "hidden_before": 0,
                "hidden_after": 0,
                "lines": out,
            }],
        }],
        "tests": [],
        "snapshots": [],
        "constraints": [],
        "history": [
            { "rev": 4, "status": "proposed", "summary": "Rebalance scheduler slots", "at_ms": 1_764_245_000_000u64, "additions": adds, "deletions": dels }
        ],
    })
}
