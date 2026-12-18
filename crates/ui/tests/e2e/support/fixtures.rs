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

/// `GET /api/ir`: a graph shaped like a real debugging session's (#993), with made-up names:
/// 20 past processes, 12 modules, 6 tests and 6 traces; every process contains 6 or 7
/// modules, and the first 6 are evidenced by a trace.
pub fn ir_session_graph() -> Value {
    let node = |id: String, kind: &str, title: &str, primary: String, dimmed: bool| {
        json!({
            "id": id, "kind": kind, "label": id, "class": "logic", "props": {},
            "display": {
                "title": title, "badge": kind, "primary": primary,
                "rows": [["k", "v"]], "tag": null, "group": null, "dimmed": dimmed,
            },
        })
    };
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for m in 0..12 {
        nodes.push(node(
            format!("module:m{m}"),
            "module",
            "MODULE",
            format!("libmod{m}.so"),
            false,
        ));
    }
    for p in 0..20 {
        let id = format!("process:{}", 1000 + p);
        nodes.push(node(
            id.clone(),
            "process",
            "PROCESS",
            "sample-db".into(),
            true,
        ));
        for k in 0..(6 + p % 2) {
            let m = (p + k) % 12;
            edges.push(json!({
                "id": format!("contains:{id}->m{m}"), "kind": "contains",
                "from": id, "to": format!("module:m{m}"), "flow": "data", "derived": false,
            }));
        }
        if p < 6 {
            edges.push(json!({
                "id": format!("evidenced_by:{id}->t{p}"), "kind": "evidenced_by",
                "from": id, "to": format!("trace:t{p}"), "flow": "data", "derived": false,
            }));
        }
    }
    for i in 0..6 {
        nodes.push(node(
            format!("test:t{i}"),
            "test",
            "TEST",
            format!("test:case_{i}"),
            false,
        ));
        nodes.push(node(
            format!("trace:t{i}"),
            "trace",
            "TRACE",
            format!("trace:run_{i}"),
            false,
        ));
    }
    json!({
        "type": "ir_graph", "version": 7, "phase": 4, "source": "live",
        "sandbox_backend": "fake", "updated_at_unix_ms": 1_764_245_000_000u64,
        "truncated": false, "derived_edge_count": 0,
        "node_count": nodes.len(), "edge_count": edges.len(),
        "nodes": nodes, "edges": edges,
    })
}

/// `GET /api/facts`: a scanned, trusted project with nothing in it yet.
pub fn empty_facts() -> Value {
    json!({
        "project_id": PROJECT_ID,
        "project_root": "/workspace/e2e-scheduler",
        "scan_epoch": 1,
        "index_hash": "e2e",
        "scanned_at_unix": 1_764_245_000u64,
        "trusted": true,
        "items": [], "detected": [], "tools": [],
    })
}

/// #985: revision 4 of [`long_review`] (`lines` lines) with a report far taller than any
/// window (a long rationale, every resolution section full), on a git-backed project (a Base
/// commit line in the action row), after revision 3 was sent back for changes.
pub fn long_report_review(lines: usize) -> Value {
    let para = "The scheduler kept the caller's chunk size across the retry, so every refill \
        after the first read past the slot table; measured with a watchpoint on slots[n] and \
        confirmed against the golden run. ";
    let mut v = long_review(lines);
    let prov = &mut v["provenance"];
    prov["rationale"] = json!(para.repeat(8));
    prov["resolution"] = json!({
        "cause": para.repeat(3),
        "ground_truth": para.repeat(2),
        "before_after": (1..=4).map(|i| format!("{i}: {para}")).collect::<Vec<_>>(),
        "ruled_out": (1..=4).map(|i| format!("{i}: {para}")).collect::<Vec<_>>(),
        "notes": para.repeat(4),
    });
    v["base_commit"] = json!({
        "sha": "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d",
        "subject": "Tidy the slot loop bound before the scheduler rework lands",
    });
    v["history"] = json!([
        { "rev": 3, "status": "needs_revision", "summary": "First slot fix", "additions": 4, "deletions": 2 },
        { "rev": 4, "status": "proposed", "summary": "Rebalance scheduler slots", "additions": 30, "deletions": 20 },
    ]);
    v
}

/// A hunk id the way control writes one: 12 lowercase hex.
pub fn hunk_id(n: u32) -> String {
    format!("{:012x}", 0x00e2_e000_0000u64 + u64::from(n))
}

/// A frozen revision `rev` with `status`, its whole cumulative change set on screen (#986).
/// `files` are `(path, file id, hunk numbers)`: each hunk adds one line `guard_slot(ctx, n)`
/// with the id `hunk_id(n)`. `history` is `(rev, status)`.
pub fn selectable_review(
    rev: u32,
    status: &str,
    files: &[(&str, &str, &[u32])],
    history: &[(u32, &str)],
) -> Value {
    let mut total = 0;
    let files: Vec<Value> = files
        .iter()
        .map(|(path, file_id, hunks)| {
            let hunks: Vec<Value> = hunks
                .iter()
                .map(|&n| {
                    total += 1;
                    let at = 10 * n;
                    json!({
                        "id": hunk_id(n),
                        "header": format!("@@ -{at},2 +{at},3 @@"),
                        "symbol": "void schedule(struct ctx *ctx)",
                        "old_start": at, "old_lines": 2, "new_start": at, "new_lines": 3,
                        "hidden_before": 0, "hidden_after": 0,
                        "lines": [
                            { "kind": "ctx", "old_line": at, "new_line": at, "text": format!("    run_slot(ctx, {n});"), "spans": [] },
                            { "kind": "add", "old_line": null, "new_line": at + 1, "text": format!("    guard_slot(ctx, {n});"), "spans": [] },
                            { "kind": "ctx", "old_line": at + 1, "new_line": at + 2, "text": "    next(ctx);", "spans": [] },
                        ],
                    })
                })
                .collect();
            json!({
                "path": path, "old_path": null, "file_id": file_id,
                "change_kind": "modified", "language": "c",
                "additions": hunks.len(), "deletions": 0,
                "is_binary": false, "too_large": false, "hunks": hunks,
            })
        })
        .collect();
    let tree = format!("e2e{rev:09}");
    json!({
        "project_id": PROJECT_ID,
        "revision": rev,
        "status": status,
        "etag": format!("{rev}:{status}:{tree}"),
        "updated_at_unix_ms": 1_764_245_000_000u64 + u64::from(rev),
        "ir_version": 1,
        "tree_hash": tree,
        "tree_sha256": format!("{rev:x}").repeat(64),
        "frozen": true,
        "working_tree_dirty": false,
        "changed_since_proposed": [],
        "scope": "cumulative",
        "base_rev": null,
        "stats": { "files": files.len(), "hunks": total, "additions": total, "deletions": 0 },
        "provenance": {
            "summary": "Guard the scheduler slots",
            "rationale": "Fixture for the e2e discard scenario.",
            "verification": "unverified", "verification_basis": "", "model_confidence": "",
            "ir_node_ids": [], "evidence_ops": []
        },
        "files": files,
        "tests": [], "snapshots": [], "constraints": [],
        "history": history.iter().map(|(r, s)| json!({
            "rev": r, "status": s, "summary": "Guard the scheduler slots",
            "at_ms": 1_764_245_000_000u64 + u64::from(*r), "additions": total, "deletions": 0,
        })).collect::<Vec<_>>(),
    })
}
