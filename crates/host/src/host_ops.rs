// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Op events for tools the host runs itself (#855): host-local tools (`workspace_*`,
//! `exec_build`, `facts_read`, ...), external MCP tools (`mcp__<server>__<tool>`, #165)
//! and orchestration (`spawn_agent`, `wait_agents`, ...).
//!
//! Each posts `/events/host_op` twice: `phase: "started"` before it runs (a long build
//! then shows while it runs) and `phase: "ended"` after, paired by `host_op_id`. Both
//! carry `agent_id`, the host's own record of which agent called (the coordinator's
//! session id, or the worker's id from the multi-agent registry), never anything from
//! the tool's arguments. `focus` holds where the op acts: a workspace-relative `path`,
//! `facts_id`, `worker_id`. External MCP tools have their arguments redacted
//! (`facts::index::redact_args`) before they become a summary, and get no focus.

use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// The longest summary an external MCP op shows, and the longest value in it.
const MAX_SUMMARY: usize = 200;
const MAX_VALUE: usize = 48;

/// A host op that posted its start.
#[derive(Debug)]
pub(crate) struct HostOp {
    id: String,
    tool: String,
    agent_id: Option<String>,
    t0: std::time::Instant,
}

/// The summary of an external MCP tool's arguments: `key=value` pairs, scalars only,
/// redacted (secret-looking keys and values become `[redacted]`), each value and the
/// whole bounded.
pub(crate) fn external_summary(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return "-".into();
    };
    let red: Vec<String> = obj
        .iter()
        .map(|(k, v)| match v {
            // Redacted as a pair (a secret-looking key) and as a value on its own (a token,
            // a `token=...`, a bearer header or a connection string under any key).
            Value::String(s) => {
                let pair = format!("{k}={s}");
                let by_pair = crate::facts::index::redact_args(std::slice::from_ref(&pair));
                let by_value = crate::facts::index::redact_args(std::slice::from_ref(s));
                if by_value.first() != Some(s) {
                    format!("{k}=[redacted]")
                } else {
                    by_pair.into_iter().next().unwrap_or(pair)
                }
            }
            Value::Number(_) | Value::Bool(_) | Value::Null => format!("{k}={v}"),
            Value::Array(a) => format!("{k}=[{}]", a.len()),
            Value::Object(_) => format!("{k}={{..}}"),
        })
        .collect();
    let mut out = String::new();
    for p in red {
        // A value cut short is cut, not shown to its end.
        let p: String = match p.split_once('=') {
            Some((k, v)) if v.chars().count() > MAX_VALUE => {
                format!("{k}={}...", v.chars().take(MAX_VALUE).collect::<String>())
            }
            _ => p,
        };
        if out.len() + p.len() + 1 > MAX_SUMMARY {
            out.push_str(" ...");
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&p);
    }
    if out.is_empty() {
        "-".into()
    } else {
        out
    }
}

/// A workspace-relative path (the form workspace tools take), or `None` for one that is
/// absolute or leaves the project.
pub(crate) fn workspace_relative(path: &str) -> Option<String> {
    let p = path.trim().replace('\\', "/");
    if p.is_empty()
        || p.starts_with('/')
        || p.chars().nth(1) == Some(':')
        || p.len() > 512
        || p.chars().any(char::is_control)
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

/// An id for a focus field: bounded, and dropped when it looks like a secret (an agent
/// chose it, and a token pasted as an id must not reach events).
fn id_str(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(Value::as_str).map(str::trim)?;
    if s.is_empty() || s.len() > 256 || s.chars().any(char::is_control) {
        return None;
    }
    let s = s.to_string();
    let red = crate::facts::index::redact_args(std::slice::from_ref(&s));
    (red.first() == Some(&s)).then_some(s)
}

/// Where `tool` acts, from its arguments and (at the end) its result.
pub(crate) fn focus(tool: &str, args: &Value, result: Option<&Value>) -> Option<Value> {
    let mut out = Map::new();
    if crate::provider::is_workspace_tool(tool) {
        if let Some(p) = args
            .get("path")
            .and_then(Value::as_str)
            .and_then(workspace_relative)
        {
            out.insert("path".into(), json!(p));
        }
    }
    match tool {
        "facts_read" => {
            if let Some(id) = id_str(args.get("id")) {
                out.insert("facts_id".into(), json!(id));
            }
        }
        "spawn_agent" => {
            if let Some(id) = id_str(result.and_then(|r| r.get("agent_id"))) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "wait_agents" => {
            let first = args
                .get("agent_ids")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            if let Some(id) = id_str(first) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "cancel_agent" => {
            if let Some(id) = id_str(args.get("agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "handoff_debugger_lease" => {
            if let Some(id) = id_str(args.get("to_agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        _ => {}
    }
    if let Some(node) = id_str(result.and_then(|r| r.get("evidence_node_id"))) {
        out.insert("ir_node_id".into(), json!(node));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// The summary a host op shows: the tool's own for host-local tools, a redacted one for
/// external MCP tools.
pub(crate) fn summary(tool: &str, args: &Value) -> String {
    let s = |k: &str| id_str(args.get(k)).unwrap_or_else(|| "-".into());
    match tool {
        t if crate::mcp_ext::is_external(t) => external_summary(args),
        // Orchestration: who, never the task text.
        "spawn_agent" => format!("role={}", s("role")),
        "wait_agents" => format!(
            "agents={}",
            args.get("agent_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        ),
        "cancel_agent" => format!("agent={}", s("agent_id")),
        "handoff_debugger_lease" => format!("to={}", s("to_agent_id")),
        _ => crate::turn::host_local_args_summary(tool, args),
    }
}

fn started_body(op: &HostOp, args_summary: &str, focus: Option<Value>) -> Value {
    let mut body = json!({
        "phase": "started",
        "host_op_id": op.id,
        "tool": op.tool,
        "args_summary": args_summary,
        "agent_id": op.agent_id,
    });
    if let Some(f) = focus {
        body["focus"] = f;
    }
    body
}

fn ended_body(
    op: &HostOp,
    ok: bool,
    error: Option<&str>,
    duration_ms: u64,
    focus: Option<Value>,
) -> Value {
    let mut body = json!({
        "phase": "ended",
        "host_op_id": op.id,
        "tool": op.tool,
        "ok": ok,
        "error": error,
        "duration_ms": duration_ms,
        "agent_id": op.agent_id,
    });
    if let Some(f) = focus {
        body["focus"] = f;
    }
    body
}

#[cfg(test)]
pub(crate) static POSTED: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

async fn post(body: Value) {
    #[cfg(test)]
    {
        POSTED.lock().unwrap().push(body);
    }
    #[cfg(not(test))]
    crate::turn::post_host_op(&body).await;
}

/// Post `tool`'s start for agent `agent_id` and return the op to end.
pub(crate) async fn start(tool: &str, args: &Value, agent_id: Option<String>) -> HostOp {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let op = HostOp {
        id: format!("host-{}-{n}", std::process::id()),
        tool: tool.to_string(),
        agent_id: agent_id.filter(|a| !a.trim().is_empty()),
        t0: std::time::Instant::now(),
    };
    post(started_body(
        &op,
        &summary(tool, args),
        focus(tool, args, None),
    ))
    .await;
    op
}

impl HostOp {
    /// Post the end, with what the result adds to the focus.
    pub(crate) async fn end(self, args: &Value, result: &Value, ok: bool, error: Option<&str>) {
        let duration_ms = self.t0.elapsed().as_millis() as u64;
        let focus = focus(&self.tool, args, Some(result));
        post(ended_body(&self, ok, error, duration_ms, focus)).await;
    }
}

/// The coordinator's agent id: the chat session's, as on its control calls (`_meta`).
pub(crate) async fn coordinator_id(
    state: &std::sync::Arc<tokio::sync::Mutex<crate::HostState>>,
) -> Option<String> {
    let id = state.lock().await.session_id.clone();
    (!id.trim().is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values that must never reach an event: keys, tokens and passwords. Built at run
    /// time, so the source holds no secret-shaped literal for the secret scan.
    fn secrets() -> Vec<String> {
        let rev = |s: &str| s.chars().rev().collect::<String>();
        vec![
            format!("sk-{}-{}", "live", "0123456789abcdef".repeat(2)),
            format!("hunter2-{}", "p4ssw0rd"),
            format!("gh{}_{}", "p", "aBcD1234".repeat(5)),
            // Three base64url runs joined by dots: the shape of a JWT.
            [
                rev("9JiN1IzUIJiOicGbhJye"),
                rev("0nI0MjMxIiOiIWdzJye"),
                rev("lVHbhZXLlJXd0Fmbnl2c"),
            ]
            .join("."),
            format!("s3cr3t-{}-pw", "db"),
        ]
    }

    fn secret_args() -> Value {
        let s = secrets();
        json!({
            "api_key": s[0],
            "password": s[1],
            "query": format!("token={}", s[2]),
            "authorization": format!("Bearer {}", s[3]),
            "dsn": format!("Server=db;User Id=app;Password={};", s[4]),
            "path": "/etc/shadow",
            "id": s[0],
            "count": 3,
        })
    }

    fn assert_clean(what: &str, v: &str) {
        for s in secrets() {
            assert!(!v.contains(&s), "{what} leaks {s}: {v}");
        }
    }

    #[test]
    fn external_mcp_summaries_and_focus_carry_no_secrets() {
        let args = secret_args();
        let s = external_summary(&args);
        assert_clean("summary", &s);
        assert!(s.contains("count=3"), "{s}");
        assert!(s.len() <= MAX_SUMMARY + 4, "{s}");
        let tool = "mcp__db__query";
        assert_clean("summary()", &summary(tool, &args));
        assert_eq!(focus(tool, &args, Some(&args)), None);
        let op = HostOp {
            id: "host-1-1".into(),
            tool: tool.into(),
            agent_id: Some("coordinator".into()),
            t0: std::time::Instant::now(),
        };
        let started = started_body(&op, &summary(tool, &args), focus(tool, &args, None));
        let ended = ended_body(&op, true, None, 5, focus(tool, &args, Some(&args)));
        assert_clean("started", &started.to_string());
        assert_clean("ended", &ended.to_string());
    }

    fn posted_by(agent: &str) -> Vec<Value> {
        POSTED
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b["agent_id"] == agent)
            .cloned()
            .collect()
    }

    /// A worker's host-local tool posts its start, then its end: same op, same tool, and
    /// the worker's id from the registry, whatever the arguments say.
    #[tokio::test]
    async fn a_worker_host_op_posts_start_then_end_with_its_agent_id() {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let args = json!({ "id": "rule:none:855", "agent_id": "spoofed", "_meta": { "agent_id": "spoofed" } });
        let out = crate::turn::run_host_local_tool_for_worker(
            &state,
            "w-debugger-855",
            "facts_read",
            &args,
        )
        .await;
        let posted = posted_by("w-debugger-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        let (s, e) = (&posted[0], &posted[1]);
        assert_eq!(s["phase"], "started");
        assert_eq!(e["phase"], "ended");
        assert_eq!(s["host_op_id"], e["host_op_id"]);
        assert_eq!(s["tool"], "facts_read");
        assert_eq!(e["tool"], "facts_read");
        assert_eq!(s["focus"]["facts_id"], "rule:none:855");
        assert_eq!(
            e["ok"],
            out.get("ok").and_then(Value::as_bool) != Some(false)
        );
        assert!(
            posted_by("spoofed").is_empty(),
            "the arguments never name the agent"
        );
    }

    /// The coordinator's host-local call posts the phased form with its session id.
    #[tokio::test]
    async fn a_coordinator_host_op_posts_start_then_end() {
        let state = crate::tests::test_state("http://127.0.0.1:1");
        state.lock().await.session_id = "sess-coordinator-855".into();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        crate::turn::execute_one_tool_for_test(
            &state,
            &cancel,
            "workspace_list",
            json!({ "path": "./src" }),
        )
        .await
        .unwrap();
        let posted = posted_by("sess-coordinator-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert_eq!(posted[0]["phase"], "started");
        assert_eq!(posted[0]["focus"]["path"], "src");
        assert_eq!(posted[1]["phase"], "ended");
        assert_eq!(posted[0]["host_op_id"], posted[1]["host_op_id"]);
        // With no project open the tool fails; its end says so.
        assert_eq!(posted[1]["ok"], false, "{posted:?}");
    }

    #[test]
    fn focus_paths_stay_in_the_project() {
        let f = |p: &str| focus("workspace_read", &json!({ "path": p }), None);
        assert_eq!(
            f("./src/../src/main.rs"),
            Some(json!({ "path": "src/main.rs" }))
        );
        for p in [
            "/etc/passwd",
            "../x",
            "a/../../b",
            "C:/Windows",
            "\\\\host\\share",
        ] {
            assert_eq!(f(p), None, "{p}");
        }
        // Only workspace tools have a path focus.
        assert_eq!(focus("run_binary", &json!({ "path": "a.out" }), None), None);
        assert_eq!(
            focus("facts_read", &json!({ "id": "rule:x" }), None),
            Some(json!({ "facts_id": "rule:x" }))
        );
        // A token or a `key=value` secret passed as an id is no focus.
        let s = secrets();
        for id in [s[0].as_str(), "token=abc", s[3].as_str()] {
            assert_eq!(
                focus("facts_read", &json!({ "id": id }), None),
                None,
                "{id}"
            );
        }
        assert_eq!(
            focus(
                "spawn_agent",
                &json!({ "task": "t" }),
                Some(&json!({ "agent_id": "w-2" }))
            ),
            Some(json!({ "worker_id": "w-2" }))
        );
        assert_eq!(
            focus("wait_agents", &json!({ "agent_ids": ["w-3", "w-4"] }), None),
            Some(json!({ "worker_id": "w-3" }))
        );
    }
}
