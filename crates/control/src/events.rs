// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live surface event bus: op lifecycle, targets, and review events for `/ws`.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

const RECENT_CAP: usize = 256;

#[derive(Debug, Clone, Serialize)]
pub struct OpStarted {
    pub op_id: String,
    pub tool: String,
    pub args_summary: String,
    pub target_pid: Option<i32>,
    pub press: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub t0_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpEnded {
    pub op_id: String,
    pub tool: String,
    pub status: String,
    pub duration_ms: u64,
    pub press: Option<&'static str>,
    pub stop_reason: Option<Value>,
    pub error: Option<String>,
    pub target_pid: Option<i32>,
    pub links: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub t1_unix_ms: u64,
}

#[derive(Debug, Clone, Default)]
struct TargetState {
    pid: Option<i32>,
    program: Option<String>,
    roster: Value,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<String>,
    recent: ArcRecent,
    target: std::sync::Arc<Mutex<TargetState>>,
    /// Latest host run state. Kept out of the recent ring: it changes on every
    /// boundary and would evict the op events that projection evidence reads.
    agent_state: std::sync::Arc<Mutex<Option<Value>>>,
    /// Latest host chat state (`rev`, `turn_id`, `session_id`, `agent_id`). Kept out of
    /// the recent ring so chat refresh pulses never evict op events.
    chat_state: std::sync::Arc<Mutex<Option<Value>>>,
    /// Latest host project state (`rev`, `session_id`, `reason`, `project`). Kept out of
    /// the recent ring so project lifecycle events never evict op events.
    project_state: std::sync::Arc<Mutex<Option<Value>>>,
    /// Latest host async project job progress (`job_id`, `state`, `phase`, `progress_pct`, ...).
    project_job: std::sync::Arc<Mutex<Option<Value>>>,
    /// Latest single-debugger lease snapshot (`holder_agent_id`, `lease_epoch`, ...).
    debugger_lease: std::sync::Arc<Mutex<Option<Value>>>,
    next_id: std::sync::Arc<AtomicU64>,
    /// Host ops started and not yet ended (#855, `crate::host_op`).
    pub(crate) host_ops: crate::host_op::OpenHostOps,
}

type ArcRecent = std::sync::Arc<Mutex<VecDeque<Value>>>;

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            tx,
            recent: std::sync::Arc::new(Mutex::new(VecDeque::new())),
            target: std::sync::Arc::new(Mutex::new(TargetState {
                roster: json!({ "targets": [], "active_pid": null }),
                ..TargetState::default()
            })),
            agent_state: std::sync::Arc::new(Mutex::new(None)),
            chat_state: std::sync::Arc::new(Mutex::new(None)),
            project_state: std::sync::Arc::new(Mutex::new(None)),
            project_job: std::sync::Arc::new(Mutex::new(None)),
            debugger_lease: std::sync::Arc::new(Mutex::new(None)),
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
            host_ops: Default::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    pub fn next_op_id(&self) -> String {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("op-{n:04}")
    }

    pub fn set_target(&self, pid: Option<i32>, program: Option<String>) {
        if let Ok(mut t) = self.target.lock() {
            t.pid = pid;
            t.program = program.clone();
        }
        let v = json!({
            "type": "target_changed",
            "pid": pid,
            "program": program,
        });
        self.push_and_broadcast(v);
    }

    /// Full multi-target roster (from `list_targets`).
    pub fn set_targets(&self, roster: Value) {
        if let Ok(mut t) = self.target.lock() {
            t.roster = roster.clone();
        }
        let mut v = roster;
        if let Some(obj) = v.as_object_mut() {
            obj.insert("type".into(), json!("targets_changed"));
        } else {
            v = json!({ "type": "targets_changed", "targets": [], "active_pid": null });
        }
        self.push_and_broadcast(v);
    }

    pub fn recent_snapshot(&self) -> Value {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let target = self
            .target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let agent_state = self
            .agent_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let chat_state = self
            .chat_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let project_state = self
            .project_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let project_job = self
            .project_job
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let debugger_lease = self
            .debugger_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        json!({
            "type": "snapshot",
            "agent_state": agent_state,
            "chat_state": chat_state,
            "project_state": project_state,
            "project_job": project_job,
            "debugger_lease": debugger_lease,
            "events": recent.iter().cloned().collect::<Vec<_>>(),
            "target": {
                "pid": target.pid,
                "program": target.program,
            },
            "targets": target.roster.get("targets").cloned().unwrap_or_else(|| json!([])),
            "active_pid": target.roster.get("active_pid").cloned().unwrap_or(Value::Null),
            "event_count": recent.len(),
        })
    }

    pub fn emit_started(&self, started: OpStarted) {
        self.emit_started_with_focus(started, None);
    }

    /// `op_started` with a `focus` object (#855: where the op acts), skipped when empty.
    pub fn emit_started_with_focus(&self, started: OpStarted, focus: Option<Value>) {
        let mut v = json!({
            "type": "op_started",
            "op_id": started.op_id,
            "tool": started.tool,
            "args_summary": started.args_summary,
            "target_pid": started.target_pid,
            "press": started.press,
            "t0_unix_ms": started.t0_unix_ms,
        });
        if let Some(agent_id) = started.agent_id {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("agent_id".into(), json!(agent_id));
            }
        }
        crate::op_focus::attach(&mut v, focus);
        self.push_and_broadcast(v);
    }

    pub fn emit_ended(&self, ended: OpEnded) {
        self.emit_ended_with_focus(ended, None);
    }

    /// `op_ended` with a `focus` object (#855: what the result adds), skipped when empty.
    pub fn emit_ended_with_focus(&self, ended: OpEnded, focus: Option<Value>) {
        let mut v = json!({
            "type": "op_ended",
            "op_id": ended.op_id,
            "tool": ended.tool,
            "status": ended.status,
            "duration_ms": ended.duration_ms,
            "press": ended.press,
            "stop_reason": ended.stop_reason,
            "error": ended.error,
            "target_pid": ended.target_pid,
            "links": ended.links,
            "t1_unix_ms": ended.t1_unix_ms,
        });
        if let Some(ref agent_id) = ended.agent_id {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("agent_id".into(), json!(agent_id));
            }
        }
        crate::op_focus::attach(&mut v, focus);
        self.push_and_broadcast(v);
        // Any tool that sets a press chip also gets a timeline tick (launch/reset/attach/…).
        if let Some(press) = ended.press {
            self.push_and_broadcast(json!({
                "type": "press_timeline",
                "op_id": ended.op_id,
                "tool": ended.tool,
                "press": press,
                "target_pid": ended.target_pid,
                "stop_reason": ended.stop_reason,
                "t_unix_ms": ended.t1_unix_ms,
            }));
        }
    }

    /// Cache and broadcast the active single-debugger lease (`None` when released).
    pub fn emit_debugger_lease(&self, lease: Option<Value>) {
        if let Ok(mut slot) = self.debugger_lease.lock() {
            *slot = lease.clone();
        }
        let payload = json!({
            "type": "debugger_lease",
            "lease": lease,
            "ts_ms": now_ms(),
        });
        let _ = self.tx.send(payload.to_string());
    }

    /// Copy of the recent ring (oldest first), for projection evidence chips.
    pub fn recent_events(&self) -> Vec<Value> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.iter().cloned().collect()
    }

    pub fn emit_projection_updated(&self, revision: u32, status: &str, etag: &str, stats: Value) {
        self.push_and_broadcast(json!({
            "type": "projection_updated",
            "revision": revision,
            "status": status,
            "etag": etag,
            "stats": stats,
        }));
    }

    pub fn emit_review_decided(&self, revision: u32, decision: &str, note: Option<&str>) {
        self.push_and_broadcast(json!({
            "type": "review_decided",
            "revision": revision,
            "decision": decision,
            "note": note,
        }));
    }

    /// Audit record of a person's Discard (#986): which hunks of which revision went, the
    /// revision it froze, and their note. The durable record is the new revision's
    /// `origin`, with the signed request.
    pub fn emit_review_discarded(&self, feedback: &Value) {
        let paths: BTreeSet<&str> = feedback["hunks"]
            .as_array()
            .map(|a| a.iter().filter_map(|h| h["path"].as_str()).collect())
            .unwrap_or_default();
        self.push_and_broadcast(json!({
            "type": "review_discarded",
            "actor": "human",
            "from_rev": feedback["from_rev"],
            "revision": feedback["revision"],
            "hunk_ids": feedback["hunk_ids"],
            "paths": paths,
            "note": feedback["note"],
        }));
    }

    pub fn emit_constraint_changed(&self, count: usize, hash: &str) {
        self.push_and_broadcast(json!({
            "type": "constraint_changed",
            "count": count,
            "hash": hash,
        }));
    }

    /// Cache and broadcast the host run state. A `run` whose `(epoch, seq)` is not
    /// newer than the cached one is dropped, so late best-effort posts cannot
    /// roll the UI back. Returns whether it was accepted.
    pub fn emit_agent_state(&self, run: Value) -> bool {
        {
            let mut cached = self.agent_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = cached.as_ref() {
                if !run_is_newer(prev, &run) {
                    return false;
                }
            }
            *cached = Some(run.clone());
        }
        let line = json!({ "type": "agent_state", "ts_ms": now_ms(), "run": run }).to_string();
        let _ = self.tx.send(line);
        true
    }

    /// Audit record of a human releasing (or Stop discarding) a held agent call.
    pub fn emit_run_gate(&self, gate: &serde_json::Map<String, Value>) {
        let mut v = json!({ "type": "run_gate", "ts_ms": now_ms() });
        let obj = v.as_object_mut().expect("object literal");
        for key in ["turn_id", "pause_id", "decision", "tool"] {
            obj.insert(key.into(), gate.get(key).cloned().unwrap_or(Value::Null));
        }
        // The held call's summary (its arguments, cut), scrubbed like op event text: the
        // host scrubs it too, but the audit does not take that on trust (#1032).
        let summary = gate
            .get("summary")
            .and_then(Value::as_str)
            .map(|s| json!(crate::text_guard::redact_text(s, 2000)));
        obj.insert("summary".into(), summary.unwrap_or(Value::Null));
        // A Deny's note to the agent (#982), scrubbed and bounded like op event text.
        if let Some(note) = gate.get("note").and_then(Value::as_str) {
            obj.insert(
                "note".into(),
                json!(crate::text_guard::redact_text(note, 2000)),
            );
        }
        // Only the person's own releases are theirs (#1001): resume and its Mutation Gate
        // form "approved", step, fast-forward, deny, stop, and answering a prompt. Anything
        // else (a pause the host cleared because its call was abandoned, a prompt that
        // exited or timed out) is the system's, whatever `actor` the host sent.
        let human = matches!(
            gate.get("decision").and_then(Value::as_str),
            Some(
                "approved"
                    | "resumed"
                    | "stepped"
                    | "fast_forwarded"
                    | "denied"
                    | "stopped"
                    | "answered"
            )
        );
        obj.insert(
            "actor".into(),
            json!(if human { "human" } else { "system" }),
        );
        self.push_and_broadcast(v);
    }

    /// `memory_epoch {target_id, state, epoch, write_seq, stop_reason}`. Broadcast only:
    /// it fires on every resume and stop and would evict op evidence from the recent ring.
    pub fn emit_memory_epoch(&self, fields: Value) {
        self.broadcast_only("memory_epoch", fields);
    }

    /// `memory_regions_changed {target_id, epoch, hash, total, added, removed}`. Broadcast only.
    pub fn emit_memory_regions_changed(&self, fields: Value) {
        self.broadcast_only("memory_regions_changed", fields);
    }

    /// `memory_op` summary without raw bytes. Broadcast only (kept out of the recent ring
    /// so high-frequency reads/writes cannot evict `op_started`/`op_ended` review evidence).
    /// Always call outside ledger/view locks.
    pub fn emit_memory_op(&self, summary: Value) {
        let _ = self.tx.send(summary.to_string());
    }

    fn broadcast_only(&self, kind: &str, fields: Value) {
        let mut v = json!({ "type": kind });
        if let (Some(obj), Value::Object(extra)) = (v.as_object_mut(), fields) {
            obj.extend(extra);
        }
        let _ = self.tx.send(v.to_string());
    }

    pub fn emit_target_interrupted(&self, pid: Option<i32>, reason: &str, was_running: bool) {
        self.push_and_broadcast(json!({
            "type": "target_interrupted",
            "ts_ms": now_ms(),
            "pid": pid,
            "reason": reason,
            "was_running": was_running,
        }));
    }

    /// Artifact links for project / IR tools.
    pub fn links_for_tool(tool: &str, value: &Value) -> Vec<Value> {
        match tool {
            "project" if value.get("files").and_then(|f| f.as_array()).is_some() => vec![
                json!({ "label": "ir.json", "href": "/review/ir.json" }),
                json!({ "label": "DIFF.ir.patch", "href": "/review/DIFF.ir.patch" }),
            ],
            "snapshot_ir" | "snapshot_ir_delta" => vec![json!({
                "label": "ir snapshot",
                "href": "/review/ir.json",
            })],
            _ => Vec::new(),
        }
    }

    pub fn status_from_result(tool: &str, value: &Value) -> String {
        if let Some(kind) = value
            .get("stop_reason")
            .and_then(|s| s.get("kind"))
            .and_then(|k| k.as_str())
        {
            return match kind {
                "breakpoint" => "stopped".into(),
                "exited" => "exited".into(),
                "signaled" | "signal" => "signaled".into(),
                other => other.into(),
            };
        }
        if matches!(tool, "launch" | "attach") {
            return "stopped".into();
        }
        "done".into()
    }

    /// Broadcasts a host `chat_state` refresh pulse on `/ws` without pushing into the
    /// 256-entry `recent` op ring. Drops stale `rev` for the same `session_id`.
    pub fn emit_chat_state(&self, state: Value) -> bool {
        if let Ok(mut slot) = self.chat_state.lock() {
            if let Some(prev) = slot.as_ref() {
                if !chat_state_is_newer(prev, &state) {
                    return false;
                }
            }
            *slot = Some(state.clone());
        }
        let mut payload = state;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("type".into(), json!("chat_state"));
            obj.insert("ts_ms".into(), json!(now_ms()));
        } else {
            payload = json!({ "type": "chat_state", "ts_ms": now_ms() });
        }
        let _ = self.tx.send(payload.to_string());
        true
    }

    /// Broadcasts a host `project_state` lifecycle update on `/ws` without pushing into
    /// the 256-entry `recent` op ring. Drops stale `rev` for the same `session_id`.
    pub fn emit_project_state(&self, state: Value) -> bool {
        if let Ok(mut slot) = self.project_state.lock() {
            if let Some(prev) = slot.as_ref() {
                if !chat_state_is_newer(prev, &state) {
                    return false;
                }
            }
            *slot = Some(state.clone());
        }
        let mut payload = state;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("type".into(), json!("project_state"));
            obj.insert("ts_ms".into(), json!(now_ms()));
        } else {
            payload = json!({ "type": "project_state", "ts_ms": now_ms() });
        }
        let _ = self.tx.send(payload.to_string());
        true
    }

    /// Broadcasts a host `project_job` async clone progress update on `/ws` without pushing
    /// into the 256-entry `recent` op ring.
    pub fn emit_project_job(&self, job: Value) -> bool {
        if let Ok(mut slot) = self.project_job.lock() {
            *slot = Some(job.clone());
        }
        let mut payload = job;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("type".into(), json!("project_job"));
            obj.insert("ts_ms".into(), json!(now_ms()));
        } else {
            payload = json!({ "type": "project_job", "ts_ms": now_ms() });
        }
        let _ = self.tx.send(payload.to_string());
        true
    }

    /// Broadcasts that the host's Facts index moved to a new `scan_epoch` so `/ws` clients
    /// refetch `GET /api/facts?since_epoch=...`. Not kept in the `recent` op ring.
    pub fn emit_facts_changed(&self, mut fields: Value) {
        if let Some(obj) = fields.as_object_mut() {
            obj.insert("ts_ms".into(), json!(now_ms()));
        }
        self.broadcast_only("facts_changed", fields);
    }

    /// Broadcasts that the active review projection session was cleared (project closed).
    pub fn emit_projection_cleared(&self) {
        self.broadcast_only(
            "projection_updated",
            json!({
                "project_id": Value::Null,
                "status": "idle",
                "revision": 0,
                "ts_ms": now_ms(),
            }),
        );
    }

    fn push_and_broadcast(&self, v: Value) {
        if let Ok(mut recent) = self.recent.lock() {
            recent.push_back(v.clone());
            while recent.len() > RECENT_CAP {
                recent.pop_front();
            }
        }
        let line = v.to_string();
        let _ = self.tx.send(line);
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

fn run_is_newer(prev: &Value, next: &Value) -> bool {
    let seq = |v: &Value| v.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let epoch = |v: &Value| v.get("epoch").cloned().unwrap_or(Value::Null);
    epoch(prev) != epoch(next) || seq(next) > seq(prev)
}

fn chat_state_is_newer(prev: &Value, next: &Value) -> bool {
    let rev = |v: &Value| v.get("rev").and_then(Value::as_u64).unwrap_or(0);
    let session = |v: &Value| v.get("session_id").cloned().unwrap_or(Value::Null);
    session(prev) != session(next) || rev(next) > rev(prev)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pressed / released language for the op timeline.
pub fn press_on_start(tool: &str) -> Option<&'static str> {
    match tool {
        "set_breakpoint" | "stop" | "attach" | "launch" | "write_memory" | "asan_poison"
        | "step" | "step_over" | "step_out" | "run_to" => Some("pressed"),
        "remove_breakpoint" | "continue" | "detach" | "reset" => Some("released"),
        _ => None,
    }
}

pub fn press_on_end(tool: &str, ok: bool) -> Option<&'static str> {
    if !ok {
        return None;
    }
    match tool {
        "write_memory" | "asan_poison" | "step" | "step_over" | "step_out" | "run_to"
        | "evaluate" | "continue" => Some("released"),
        "set_breakpoint" | "stop" | "attach" | "launch" => Some("pressed"),
        "remove_breakpoint" | "detach" | "reset" => Some("released"),
        _ => None,
    }
}

pub fn summarize_args(tool: &str, args: &Value) -> String {
    let obj = args.as_object();
    match tool {
        "launch" => format!(
            "binary={}{}",
            args.get("binary").and_then(|v| v.as_str()).unwrap_or("?"),
            // Kept breakpoint specs not planted (#438).
            if args.get("breakpoints").and_then(|v| v.as_str()) == Some("none") {
                " breakpoints=none"
            } else {
                ""
            }
        ),
        "attach" | "select_target" => format!(
            "pid={}",
            args.get("pid").and_then(|v| v.as_i64()).unwrap_or(-1)
        ),
        "set_breakpoint" => format!(
            "addr={} kind={}",
            addr_arg(args),
            args.get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("software")
        ),
        // The calls and options only (#480): a condition's text is not logged here.
        "catch_syscall" => {
            let list = |k: &str| {
                args.get(k)
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .take(8)
                            .map(|v| match v {
                                Value::String(s) => truncate(s, 32),
                                other => other.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default()
            };
            let mut s = format!(
                "syscalls={}{} when={} action={}",
                list("names"),
                {
                    let n = list("numbers");
                    if n.is_empty() {
                        n
                    } else {
                        format!(" numbers={n}")
                    }
                },
                args.get("when").and_then(|v| v.as_str()).unwrap_or("exit"),
                args.get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("stop"),
            );
            if let Some(t) = args.get("tid").and_then(|v| v.as_i64()) {
                s.push_str(&format!(" tid={t}"));
            }
            if args.get("condition").is_some_and(|c| !c.is_null()) {
                s.push_str(" condition");
            }
            s
        }
        "remove_breakpoint" => format!(
            "id={}",
            args.get("id").and_then(|v| v.as_u64()).unwrap_or(0)
        ),
        "read_memory" | "asan_shadow" | "asan_poison" => format!("addr={}", addr_arg(args)),
        "sandbox_audit" => match args.get("enabled").and_then(|v| v.as_bool()) {
            Some(on) => format!("enabled={on}"),
            None => "read".into(),
        },
        "sandbox_denials" => match args.get("since_ms").and_then(|v| v.as_u64()) {
            Some(ms) => format!("since_ms={ms}"),
            None => "all".into(),
        },
        // Scans: what kind of pattern and how much, never the searched bytes themselves.
        "search_memory" => {
            let len = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::len);
            let mut s = if let Some(n) = len("string") {
                format!("string len={n}")
            } else if let Some(h) = args.get("pattern_hex").and_then(|v| v.as_str()) {
                // Counted as search_memory parses it: whitespace and a `0x` prefix are no
                // bytes.
                let clean: String = h.chars().filter(|c| !c.is_whitespace()).collect();
                let digits = clean.strip_prefix("0x").unwrap_or(&clean).len();
                format!("hex len={}", digits / 2)
            } else if let Some(v) = args.get("value").filter(|v| !v.is_null()) {
                format!(
                    "value size={}",
                    v.get("size").and_then(|n| n.as_u64()).unwrap_or(8)
                )
            } else {
                "pattern=?".into()
            };
            if let Some(a) = args.get("align").and_then(|v| v.as_u64()) {
                s.push_str(&format!(" align={a}"));
            }
            s.push_str(&scan_bounds(args));
            truncate(&s, 64)
        }
        "who_points_to" => {
            let mut s = format!("addr={}", addr_arg(args));
            if let Some(n) = args.get("len").and_then(|v| v.as_u64()) {
                s.push_str(&format!(" len={n}"));
            }
            s.push_str(&scan_bounds(args));
            truncate(&s, 64)
        }
        "telescope" => {
            let mut s = format!("addr={}", addr_arg(args));
            for key in ["words", "depth"] {
                if let Some(n) = args.get(key).and_then(|v| v.as_u64()) {
                    s.push_str(&format!(" {key}={n}"));
                }
            }
            s
        }
        // Never the data itself (#495): what reached stdin may be a secret or a payload;
        // the evidence record has its length and digest.
        "write_stdin" => {
            let data = args.get("data").and_then(|v| v.as_str()).unwrap_or("");
            let hex = args.get("hex").and_then(|v| v.as_bool()) == Some(true);
            let bytes = if hex {
                data.trim().len() / 2
            } else {
                data.len()
            };
            let mut s = format!("bytes={bytes}");
            if hex {
                s.push_str(" hex");
            }
            if args.get("eof").and_then(|v| v.as_bool()) == Some(true) {
                s.push_str(" eof");
            }
            s
        }
        // A by-name field write shows which field it set.
        "write_memory" => match args.get("field").and_then(|v| v.as_str()) {
            Some(field) => truncate(
                &format!(
                    "addr={} {}.{field}={}",
                    addr_arg(args),
                    args.get("type").and_then(|v| v.as_str()).unwrap_or("?"),
                    args.get("value").map(|v| v.to_string()).unwrap_or_default()
                ),
                64,
            ),
            None => format!("addr={}", addr_arg(args)),
        },
        "evaluate" => truncate(args.get("expr").and_then(|v| v.as_str()).unwrap_or(""), 48),
        "force_return" => {
            let mut s = match args.get("value") {
                Some(Value::String(v)) => format!("value={v}"),
                Some(v) if !v.is_null() => format!("value={v}"),
                _ => "value=(rax kept)".into(),
            };
            if let Some(f) = args.get("float").filter(|v| !v.is_null()) {
                s.push_str(&format!(" float={f}"));
            }
            if let Some(n) = args
                .get("frame")
                .and_then(|v| v.as_u64())
                .filter(|n| *n > 0)
            {
                s.push_str(&format!(" frame={n}"));
            }
            if args.get("force").and_then(|v| v.as_bool()) == Some(true) {
                s.push_str(" force");
            }
            truncate(&s, 64)
        }
        "send_signal" => {
            let mut s = format!(
                "signal={}",
                args.get("signal").and_then(|v| v.as_str()).unwrap_or("?")
            );
            for key in ["tid", "value"] {
                if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
                    s.push_str(&format!(" {key}={v}"));
                }
            }
            truncate(&s, 64)
        }
        "signal_policy" => match args.get("signals").and_then(|v| v.as_array()) {
            Some(sigs) => {
                let names: Vec<&str> = sigs.iter().filter_map(|v| v.as_str()).collect();
                let mut s = names.join(",");
                for key in ["stop", "pass"] {
                    if let Some(v) = args.get(key).and_then(|v| v.as_bool()) {
                        s.push_str(&format!(" {key}={v}"));
                    }
                }
                truncate(&s, 64)
            }
            None => "read".into(),
        },
        "apply_constraint" | "record_test" | "record_trace" => truncate(
            args.get("key")
                .or_else(|| args.get("text"))
                .or_else(|| args.get("summary"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            48,
        ),
        _ => {
            if let Some(o) = obj {
                if o.is_empty() {
                    "-".into()
                } else {
                    truncate(&format!("{o:?}"), 64)
                }
            } else {
                "-".into()
            }
        }
    }
}

/// A scan's regions (class names, or how many ranges) and limits, each with a leading
/// space; empty for the defaults.
fn scan_bounds(args: &Value) -> String {
    let mut s = String::new();
    if let Some(regions) = args.get("regions").and_then(|v| v.as_array()) {
        let names: Vec<&str> = regions.iter().filter_map(|v| v.as_str()).collect();
        if names.iter().all(|n| !n.contains('-')) {
            s.push_str(&format!(" regions={}", names.join(",")));
        } else {
            s.push_str(&format!(" ranges={}", names.len()));
        }
    }
    for key in ["max_hits", "max_bytes"] {
        if let Some(n) = args.get(key).and_then(|v| v.as_u64()) {
            s.push_str(&format!(" {key}={n}"));
        }
    }
    s
}

/// `addr` as hex when numeric, otherwise the symbol / `file:line` text the agent passed.
fn addr_arg(args: &Value) -> String {
    match args.get("addr") {
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|a| format!("0x{a:x}"))
            .unwrap_or_else(|| n.to_string()),
        Some(Value::String(s)) => truncate(s, 40),
        _ => "?".into(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.replace(['\n', '\r', '\t'], " ");
    if s.chars().count() <= max {
        s
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1032: the audit entry's summary (a held call's arguments) is scrubbed, whatever
    /// the host sent; a plain one is kept.
    #[test]
    fn run_gate_scrubs_the_summary() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
        let gate = json!({ "turn_id": "t-1", "pause_id": 3, "decision": "approved",
                           "tool": "write_memory",
                           "summary": format!("{{\"addr\":\"0x401000\",\"note\":\"{pat}\",\"password\":\"hunter2-x\"}}") });
        bus.emit_run_gate(gate.as_object().unwrap());
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let summary = v["summary"].as_str().unwrap();
        assert!(
            !summary.contains(&pat) && !summary.contains("hunter2-x"),
            "{summary}"
        );
        assert!(summary.contains("0x401000"), "{summary}");

        let plain = json!({ "turn_id": "t-1", "pause_id": 4, "decision": "approved",
                            "tool": "write_memory", "summary": "{\"addr\":\"0x401000\",\"data\":\"9090\"}" });
        bus.emit_run_gate(plain.as_object().unwrap());
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(v["summary"], "{\"addr\":\"0x401000\",\"data\":\"9090\"}");
    }

    /// #982: the audit entry of a Deny keeps the person's note, scrubbed.
    #[test]
    fn run_gate_keeps_a_denys_note() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let gate = json!({ "turn_id": "t-1", "pause_id": 2, "decision": "denied",
                           "tool": "write_memory", "summary": "s",
                           "note": "wrong address; password=hunter2" });
        bus.emit_run_gate(gate.as_object().unwrap());
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            (v["decision"].as_str(), v["actor"].as_str()),
            (Some("denied"), Some("human"))
        );
        let note = v["note"].as_str().unwrap();
        assert!(note.starts_with("wrong address"), "{note}");
        assert!(!note.contains("hunter2"), "{note}");
    }

    /// #1001: a gate the host cleared because its call was abandoned is the system's, even
    /// when the host claims a human did it; the person's own releases stay human.
    #[test]
    fn run_gate_records_only_the_persons_releases_as_human() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let mut actor_of = |decision: &str, actor: &str| {
            let gate = json!({ "turn_id": "t-1", "pause_id": 3, "decision": decision,
                               "tool": "workspace_write", "summary": "s", "actor": actor });
            bus.emit_run_gate(gate.as_object().unwrap());
            let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            v["actor"].as_str().unwrap().to_string()
        };
        assert_eq!(actor_of("cancelled", "system"), "system");
        assert_eq!(actor_of("cancelled", "human"), "system", "a forged actor");
        assert_eq!(actor_of("exited", "human"), "system");
        assert_eq!(actor_of("timed_out", "human"), "system");
        assert_eq!(actor_of("something_new", "human"), "system");
        for decision in [
            "approved",
            "resumed",
            "stepped",
            "fast_forwarded",
            "denied",
            "stopped",
            "answered",
        ] {
            assert_eq!(actor_of(decision, "system"), "human", "{decision}");
        }
    }

    #[test]
    fn scan_summaries_leave_out_the_searched_bytes() {
        let s = summarize_args(
            "search_memory",
            &serde_json::json!({ "string": "hunter2-secret", "regions": ["heap", "stack"], "max_hits": 5 }),
        );
        assert_eq!(s, "string len=14 regions=heap,stack max_hits=5");
        let s = summarize_args(
            "search_memory",
            &serde_json::json!({ "pattern_hex": "deadbeef", "regions": ["0x1000-0x2000"] }),
        );
        assert_eq!(s, "hex len=4 ranges=1");
        // A `0x` prefix and spaces are no bytes: 29 bytes, not 30.
        let hex29 = format!("0x{}", "ab".repeat(29));
        let s = summarize_args(
            "search_memory",
            &serde_json::json!({ "pattern_hex": hex29 }),
        );
        assert_eq!(s, "hex len=29");
        let s = summarize_args(
            "search_memory",
            &serde_json::json!({ "pattern_hex": "0x de ad be ef 00" }),
        );
        assert_eq!(s, "hex len=5");
        let s = summarize_args(
            "search_memory",
            &serde_json::json!({ "value": { "int": 1234567, "size": 4 }, "align": 4, "max_bytes": 4096 }),
        );
        assert_eq!(s, "value size=4 align=4 max_bytes=4096");
        assert!(!s.contains("1234567"));
        let s = summarize_args(
            "who_points_to",
            &serde_json::json!({ "addr": 4096, "len": 48, "regions": ["heap"] }),
        );
        assert_eq!(s, "addr=0x1000 len=48 regions=heap");
        let s = summarize_args(
            "telescope",
            &serde_json::json!({ "addr": "$rsp", "words": 8, "depth": 3 }),
        );
        assert_eq!(s, "addr=$rsp words=8 depth=3");
    }

    #[test]
    fn press_timeline_emitted_for_launch_and_reset() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        bus.emit_ended(OpEnded {
            op_id: "op-0001".into(),
            tool: "launch".into(),
            status: "stopped".into(),
            duration_ms: 12,
            press: press_on_end("launch", true),
            stop_reason: None,
            error: None,
            target_pid: Some(42),
            links: vec![],
            agent_id: None,
            t1_unix_ms: 1000,
        });
        bus.emit_ended(OpEnded {
            op_id: "op-0002".into(),
            tool: "reset".into(),
            status: "done".into(),
            duration_ms: 3,
            press: press_on_end("reset", true),
            stop_reason: None,
            error: None,
            target_pid: None,
            links: vec![],
            agent_id: None,
            t1_unix_ms: 1003,
        });

        let mut timeline_tools = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("type").and_then(|t| t.as_str()) == Some("press_timeline") {
                timeline_tools.push(
                    v.get("tool")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
        assert_eq!(
            timeline_tools,
            vec!["launch".to_string(), "reset".to_string()]
        );

        let snap = bus.recent_snapshot();
        let events = snap.get("events").and_then(|e| e.as_array()).unwrap();
        let ticks: Vec<_> = events
            .iter()
            .filter(|e| e.get("type").and_then(|t| t.as_str()) == Some("press_timeline"))
            .collect();
        assert_eq!(ticks.len(), 2);
        assert_eq!(
            ticks[0].get("press").and_then(|p| p.as_str()),
            Some("pressed")
        );
        assert_eq!(
            ticks[1].get("press").and_then(|p| p.as_str()),
            Some("released")
        );
    }

    #[test]
    fn review_events_match_contract_shapes() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.emit_projection_updated(3, "proposed", "3:proposed:abc", json!({ "files": 1 }));
        bus.emit_review_decided(3, "reject", Some("add guard"));
        bus.emit_constraint_changed(2, "beef");

        let lines: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|l| serde_json::from_str(&l).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                json!({ "type": "projection_updated", "revision": 3, "status": "proposed",
                        "etag": "3:proposed:abc", "stats": { "files": 1 } }),
                json!({ "type": "review_decided", "revision": 3, "decision": "reject", "note": "add guard" }),
                json!({ "type": "constraint_changed", "count": 2, "hash": "beef" }),
            ]
        );
        assert_eq!(bus.recent_events().len(), 3);
    }

    #[test]
    fn catch_syscall_summary_names_the_calls_not_the_condition() {
        let s = summarize_args(
            "catch_syscall",
            &json!({ "names": ["write", "connect"], "numbers": [39], "when": "both",
                     "tid": 12, "condition": "arg0 == 0x5345435245540000", "action": "log" }),
        );
        assert_eq!(
            s,
            "syscalls=write,connect numbers=39 when=both action=log tid=12 condition"
        );
        assert!(!s.contains("0x5345"));
        assert_eq!(
            summarize_args("catch_syscall", &json!({ "names": ["openat"] })),
            "syscalls=openat when=exit action=stop"
        );
    }
}
