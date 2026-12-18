// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Terminal fixtures for S10: thirty agent-run sessions, the newest still running. Fixed
//! values only, so the scenario renders the same pixels on every run.

use serde_json::{json, Value};

pub const SESSIONS: usize = 30;
pub const LIST: &str = "/api/host/terminal/sessions";
pub const POLICY: &str = "/api/host/terminal/policy";

const ARGS: [&str; 6] = [
    "--test integration -- --test-threads=1",
    "-j8 all",
    "--strict src/",
    "--threads 16 --iterations 200000",
    "--short",
    "--enable-debug --prefix=/workspace/out",
];

pub fn id(i: usize) -> String {
    format!("t{i:02}")
}

/// The start of session `i`'s tab title (its program, without the directory).
pub fn title_prefix(i: usize) -> String {
    format!("step{i:02}")
}

/// Session `i` (1 is the oldest); `waiting` marks it as waiting for input.
pub fn session(i: usize, waiting: bool) -> Value {
    let running = i == SESSIONS || waiting;
    json!({
        "id": id(i),
        "command": format!("CI=1 ./ci/step{i:02}.sh {}", ARGS[i % ARGS.len()]),
        "cwd": "/workspace/e2e-scheduler",
        "started_unix_ms": 1_764_245_000_000u64 + i as u64 * 1_000,
        "running": running,
        "exit_code": if running { Value::Null } else { json!(if i.is_multiple_of(7) { 2 } else { 0 }) },
        "waiting_for_input": waiting,
        "prompt": if waiting { json!("Continue? [y/N] ") } else { Value::Null },
    })
}

pub fn list(sessions: &[Value]) -> Value {
    json!({ "ok": true, "sessions": sessions, "policy_set": true })
}

pub fn all_sessions() -> Vec<Value> {
    (1..=SESSIONS).map(|i| session(i, false)).collect()
}

/// Session `i` with some output.
pub fn detail(i: usize, waiting: bool) -> Value {
    let mut v = session(i, waiting);
    let text = (1..=24)
        .map(|n| format!("test sched::queue::case_{n:02} ... ok\n"))
        .collect::<String>();
    v["chunks"] = json!([{ "seq": 1, "stream": "stdout", "text": text }]);
    v["next_seq"] = json!(2);
    v["ok"] = json!(true);
    v
}

pub fn policy(all: bool, phrases: &[&str]) -> Value {
    json!({ "ok": true, "all_prompts": all, "phrases": phrases })
}
