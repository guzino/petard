// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Op events for tools the host runs itself (#855): host-local tools (`workspace_*`,
//! `exec_build`, `facts_read`, ...), external MCP tools (`mcp__<server>__<tool>`, #165)
//! and orchestration (`spawn_agent`, `wait_agents`, ...).
//!
//! Each posts `/events/host_op` twice, with the host token: `phase: "started"` before
//! it runs (a long build then shows while it runs) and `phase: "ended"` after, paired by
//! a random 128-bit `host_op_id` and the agent. Both carry `agent_id`, the host's own
//! record of which agent called (the coordinator's session id, or the worker's id from
//! the multi-agent registry), never anything from the tool's arguments. `focus` holds
//! where the op acts: a workspace-relative `path`, `facts_id`, `worker_id`.
//!
//! External MCP tools show only their argument names (and booleans, and short numbers
//! under keys that name no secret), never a string value, and get no focus; their errors
//! show no free text either: a fixed form with the length, maybe a status code and a
//! short plain prefix (`external_error`). Every summary and focus string is cleaned of hidden
//! characters (`text_guard`).

use crate::text_guard::{clean_text, is_hidden_char, names_secret, redact_text, token_shaped};
use serde_json::{json, Map, Value};

/// The longest summary an op shows, an external MCP key in it, and an error.
const MAX_SUMMARY: usize = 200;
const MAX_KEY: usize = 32;
const MAX_ERROR: usize = 200;
/// Numbers shown for an external MCP tool: short ones only (a count, not an id or pin).
const MAX_SHOWN_NUMBER: u64 = 9999;

/// A host op that posted its start.
#[derive(Debug)]
pub(crate) struct HostOp {
    id: String,
    tool: String,
    agent_id: Option<String>,
    t0: std::time::Instant,
}

/// A host op id: 128 random bits, so nothing that can read events can end another op.
fn new_op_id() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    // `SystemRandom` reads the OS source; a failure there leaves the time and a counter.
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        b[..8].copy_from_slice(&t.to_le_bytes());
        b[8..].copy_from_slice(&n.to_le_bytes());
    }
    format!(
        "host-{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

/// The summary of an external MCP tool's arguments: an allowlist, not a blocklist. Key
/// names only (each bounded; a key with other characters than `[A-Za-z0-9._-]`, or a
/// token-shaped one, is left out), with a value only when it is a boolean, or a number of
/// at most 4 digits under a key that names no secret. Never a string value.
pub(crate) fn external_summary(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return "-".into();
    };
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in obj {
        let key_ok = !k.is_empty()
            && k.chars().count() <= MAX_KEY
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !token_shaped(k);
        if !key_ok {
            continue;
        }
        parts.push(match v {
            Value::Bool(b) => format!("{k}={b}"),
            Value::Number(n)
                if !names_secret(k) && n.as_u64().is_some_and(|n| n <= MAX_SHOWN_NUMBER) =>
            {
                format!("{k}={n}")
            }
            _ => k.clone(),
        });
    }
    if parts.is_empty() {
        return "-".into();
    }
    clean_text(&parts.join(", "), MAX_SUMMARY)
}

/// The longest plain prefix an external MCP error shows, and its most words: enough for
/// `connection refused` or `Service Unavailable`, too few to carry a sentence with a
/// password in it (#887).
const MAX_EXTERNAL_PREFIX: usize = 40;
const MAX_EXTERNAL_WORDS: usize = 3;

/// Words that drop an external error's prefix besides those naming a secret: an auth
/// scheme and short or non-English names for a password, after which a server puts the
/// credential.
fn external_prefix_unsafe(word: &str) -> bool {
    names_secret(word)
        || matches!(
            word.to_ascii_lowercase().as_str(),
            "basic" | "bearer" | "digest" | "pw" | "passwort" | "kennwort" | "contrasena" | "mdp"
        )
}

/// An external MCP server's error for an op event: no free text, as its summary has
/// none. `external tool error (N chars)`, with a leading HTTP-like status code
/// (`^\d{3}\b`) and a plain prefix: the first words up to the first character outside
/// `[A-Za-z ]`, at most 3 and 40 characters, none naming a secret or an auth scheme.
/// When unsure, left out.
pub(crate) fn external_error(error: &str) -> String {
    let n = error.chars().count();
    let t = error.trim_start();
    let code = t.get(..3).filter(|c| {
        c.bytes().all(|b| b.is_ascii_digit())
            && t[3..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    });
    let rest = match code {
        Some(_) => t[3..].trim_start_matches([':', ' ', '-']),
        None => t,
    };
    // Bounded: a megabyte of letters costs what a prefix does (#887).
    let plain: String = rest
        .chars()
        .take(4 * MAX_EXTERNAL_PREFIX)
        .take_while(|c| c.is_ascii_alphabetic() || *c == ' ')
        .collect();
    // Whole words only: a word the cut ran into (`apikey2`) is dropped.
    let next = rest[plain.len()..].chars().next();
    let mut words: Vec<&str> = plain.split(' ').filter(|w| !w.is_empty()).collect();
    if !plain.ends_with(' ') && next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        words.pop();
    }
    words.truncate(MAX_EXTERNAL_WORDS);
    let mut prefix = String::new();
    for w in words {
        if prefix.len() + w.len() + 1 > MAX_EXTERNAL_PREFIX {
            break;
        }
        if !prefix.is_empty() {
            prefix.push(' ');
        }
        prefix.push_str(w);
    }
    let safe = !prefix.is_empty() && !prefix.split(' ').any(external_prefix_unsafe);
    let mut out = String::from("external tool error");
    if let Some(c) = code {
        out.push(' ');
        out.push_str(c);
    }
    if safe {
        out.push_str(": ");
        out.push_str(&prefix);
    }
    out.push_str(&format!(" ({n} chars)"));
    out
}

/// A host-local error for an op event: the shared text redaction (control runs it again,
/// and changes nothing), cleaned and capped. Not the argument redaction too: on prose it
/// takes words that are no value (#887).
pub(crate) fn redact_error(error: &str) -> String {
    redact_text(error, MAX_ERROR)
}

/// A summary for an op event: `s` cleaned and capped, then redacted.
pub(crate) fn clean_summary(s: &str) -> String {
    redact_text(s, MAX_SUMMARY * 2)
}

/// A workspace-relative path (the form workspace tools take), or `None` for one that is
/// absolute, home-relative, leaves the project, or looks like it holds a secret.
pub(crate) fn workspace_relative(path: &str) -> Option<String> {
    let p = crate::text_guard::workspace_relative(path)?;
    let red = crate::facts::index::redact_args(std::slice::from_ref(&p));
    (red.first() == Some(&p) && redact_text(&p, 512) == p).then_some(p)
}

/// An id for a focus field: at most 128 characters of `[A-Za-z0-9._:-]` plus `extra`,
/// not token-shaped and not something the redaction would change.
fn id_str(v: Option<&Value>, extra: &str) -> Option<String> {
    let s = v.and_then(Value::as_str)?;
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') || extra.contains(c)
        })
        && !s.split([':', '/', '@']).any(token_shaped)
        && !s.chars().any(is_hidden_char);
    if !ok {
        return None;
    }
    let s = s.to_string();
    let red = crate::facts::index::redact_args(std::slice::from_ref(&s));
    (red.first() == Some(&s)).then_some(s)
}

/// Where `tool` acts, from its arguments and (at the end) its result. External MCP
/// tools have none: what their server returns is not ours to point at.
pub(crate) fn focus(tool: &str, args: &Value, result: Option<&Value>) -> Option<Value> {
    if crate::mcp_ext::is_external(tool) {
        return None;
    }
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
    let worker = |v: Option<&Value>| id_str(v, "");
    match tool {
        "facts_read" => {
            if let Some(id) = id_str(args.get("id"), "/+@") {
                out.insert("facts_id".into(), json!(id));
            }
        }
        "spawn_agent" => {
            if let Some(id) = worker(result.and_then(|r| r.get("agent_id"))) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "wait_agents" => {
            let first = args
                .get("agent_ids")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            if let Some(id) = worker(first) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "cancel_agent" => {
            if let Some(id) = worker(args.get("agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        "handoff_debugger_lease" => {
            if let Some(id) = worker(args.get("to_agent_id")) {
                out.insert("worker_id".into(), json!(id));
            }
        }
        _ => {}
    }
    if let Some(node) = id_str(result.and_then(|r| r.get("evidence_node_id")), "/@") {
        out.insert("ir_node_id".into(), json!(node));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// The summary a host op shows: the tool's own for host-local tools, key names for
/// external MCP tools, who for orchestration; always cleaned and redacted.
pub(crate) fn summary(tool: &str, args: &Value) -> String {
    let s = |k: &str| id_str(args.get(k), "").unwrap_or_else(|| "-".into());
    let raw = match tool {
        t if crate::mcp_ext::is_external(t) => return external_summary(args),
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
        // Its own session id, checked as an id: `session` names no secret here (#887).
        "terminal_input" => return format!("session={}", s("session_id")),
        _ => crate::turn::host_local_args_summary(tool, args),
    };
    clean_summary(&raw)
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
        "error": error.map(|e| if crate::mcp_ext::is_external(&op.tool) {
            external_error(e)
        } else {
            redact_error(e)
        }),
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
    let op = HostOp {
        id: new_op_id(),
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
    /// External MCP summaries are an allowlist: key names, booleans, short numbers under
    /// keys that name no secret. No string value, whatever its shape, gets through.
    #[test]
    fn external_summaries_show_key_names_not_values() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let aws = format!("wJalrXUtnFEMI/K7MDENG/bPxRfi{}", "CYEXAMPLEKEY");
        let cases: Vec<(Value, &str, Vec<String>)> = vec![
            (
                json!({ "password": 48213377 }),
                "password",
                vec!["48213377".into()],
            ),
            (json!({ "pin": 4821 }), "pin", vec!["4821".into()]),
            (json!({ "otp": "482113" }), "otp", vec!["482113".into()]),
            (json!({ gh.clone(): true }), "-", vec![gh.clone()]),
            (
                json!({ "pwd": "Tr0ub4dor&3xyz" }),
                "pwd",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "pass": "Tr0ub4dor&3xyz" }),
                "pass",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "cookie": "sid=s%3Aq8Zt.Gx9" }),
                "cookie",
                vec!["q8Zt".into()],
            ),
            (
                json!({ "credentials": "Tr0ub4dor&3xyz" }),
                "credentials",
                vec!["Tr0ub4dor".into()],
            ),
            (
                json!({ "private_pem": format!("-----BEGIN RSA {} KEY-----\nMIIEow", "PRIVATE") }),
                "private_pem",
                vec!["BEGIN".into()],
            ),
            (json!({ "value": aws.clone() }), "value", vec![aws.clone()]),
            (
                json!({ "data": "c2VjcmV0LXBhc3N3b3JkLTEyMzQ1Njc4OTA+/xyz==" }),
                "data",
                vec!["c2VjcmV0".into()],
            ),
            (
                json!({ "url": "https://bob:hunter2pw@db.example/x?token=abc123&q=1" }),
                "url",
                vec!["hunter2pw".into(), "abc123".into()],
            ),
            (
                json!({ "sql": "UPDATE u SET pw='hunter2' WHERE id=1" }),
                "sql",
                vec!["hunter2".into()],
            ),
            (
                json!({ "a": &gh[..20], "b": &gh[20..] }),
                "a, b",
                vec![gh[..20].into(), gh[20..].into()],
            ),
            (json!({ "q": "a\nb\u{1b}[31mred" }), "q", vec!["red".into()]),
            (
                json!({ "session": "a1b2c3d4e5" }),
                "session",
                vec!["a1b2c3d4e5".into()],
            ),
            (
                json!({ "k\u{202e}ey": true, "a b": 1, "x\ny": 2 }),
                "-",
                vec!["true".into()],
            ),
            (
                json!({ "dry_run": true, "limit": 50, "page": 123456, "ratio": 0.5, "items": [1, 2], "opts": {} }),
                "dry_run=true, items, limit=50, opts, page, ratio",
                vec!["123456".into(), "0.5".into()],
            ),
            (json!("not an object"), "-", vec![]),
        ];
        for (args, want, absent) in cases {
            let s = external_summary(&args);
            assert_eq!(s, want, "{args}");
            for a in absent {
                assert!(!s.contains(&a), "{args} -> {s}");
            }
            assert_eq!(summary("mcp__srv__tool", &args), s);
        }
        let many: serde_json::Map<String, Value> = (0..100)
            .map(|i| (format!("key_number_{i}"), json!(true)))
            .collect();
        assert!(external_summary(&Value::Object(many)).chars().count() <= MAX_SUMMARY + 3);
        // No focus for an external tool, even from what its server returns.
        assert_eq!(
            focus(
                "mcp__db__query",
                &json!({ "path": "src/a.rs" }),
                Some(&json!({ "evidence_node_id": "ir:anything-the-server-says" }))
            ),
            None
        );
    }

    #[test]
    fn focus_ids_and_paths_are_allowlisted() {
        for id in ["w-1/../../x", "w\u{202e}1", "<script>", "w 1", "w-1\n"] {
            assert_eq!(
                focus("cancel_agent", &json!({ "agent_id": id }), None),
                None,
                "{id:?}"
            );
        }
        assert_eq!(
            focus("cancel_agent", &json!({ "agent_id": "w-debugger-2" }), None),
            Some(json!({ "worker_id": "w-debugger-2" }))
        );
        assert_eq!(
            focus(
                "facts_read",
                &json!({ "id": "rule:cursor:.cursor/rules/a+b.mdc" }),
                None
            ),
            Some(json!({ "facts_id": "rule:cursor:.cursor/rules/a+b.mdc" }))
        );
        let ws = |p: &str| focus("workspace_read", &json!({ "path": p }), None);
        for p in [
            "~/.ssh/id_rsa",
            "src/token=abc/x",
            "a\\..\\..\\b",
            "src/\u{202e}x.rs",
        ] {
            assert_eq!(ws(p), None, "{p:?}");
        }
        assert_eq!(ws("./"), Some(json!({ "path": "." })));
        assert_eq!(ws("ünï"), Some(json!({ "path": "ünï" })));
    }

    /// An external server's error reaches the end as a fixed form: no free text.
    #[tokio::test]
    async fn errors_are_redacted_before_they_are_posted() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let op = start(
            "mcp__db__query",
            &json!({ "token": gh }),
            Some("err-855".into()),
        )
        .await;
        let err = format!(
            "401: bad credentials for token {gh}\n{}",
            "detail ".repeat(400)
        );
        op.end(
            &json!({ "token": gh }),
            &json!({ "ok": false, "error": err }),
            false,
            Some(&err),
        )
        .await;
        let posted = posted_by("err-855");
        assert_eq!(posted.len(), 2, "{posted:?}");
        for b in &posted {
            assert!(!b.to_string().contains(&gh), "{b}");
        }
        let e = posted[1]["error"].as_str().unwrap();
        assert_eq!(
            e,
            format!("external tool error 401 ({} chars)", err.chars().count())
        );

        // A host-local tool's error keeps its redacted text.
        let op = start("exec_build", &json!({}), Some("err-855-local".into())).await;
        let err = format!("cc failed: password = {}", "hunter2pw");
        op.end(&json!({}), &json!({ "ok": false }), false, Some(&err))
            .await;
        let posted = posted_by("err-855-local");
        assert_eq!(
            posted[1]["error"], "cc failed: password = [redacted]",
            "{posted:?}"
        );
    }

    /// External errors: a status code and a short plain prefix at most, never a value.
    #[test]
    fn external_errors_show_no_free_text() {
        let s = format!("hunter{}pw", 2);
        let long = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let n = |e: &str| e.chars().count();
        let cases: Vec<(String, String)> = vec![
            (
                format!("401: bad credentials for token {long}"),
                "external tool error 401".into(),
            ),
            (
                format!("{{\"error\":{{\"message\":\"invalid api key\",\"key\":\"{s}\"}}}}"),
                "external tool error".into(),
            ),
            (
                format!("connection refused by db at {s}.internal"),
                "external tool error: connection refused by".into(),
            ),
            (format!("my password is {s}"), "external tool error".into()),
            (
                format!("hunter two {s}"),
                "external tool error: hunter two".into(),
            ),
            (format!("{s} is wrong"), "external tool error".into()),
            (
                "503 Service Unavailable".into(),
                "external tool error 503: Service Unavailable".into(),
            ),
            ("4040 things".into(), "external tool error".into()),
            (format!("500x {s}"), "external tool error".into()),
            ("timeout".into(), "external tool error: timeout".into()),
            (
                "the quick brown fox jumps over the lazy dog again and again".into(),
                "external tool error: the quick brown".into(),
            ),
            // #887: an all-letters credential after a few words never shows.
            (
                "Unauthorized user bob supplied hunterpw".into(),
                "external tool error: Unauthorized user bob".into(),
            ),
            (
                "wrong Passwort letmeinnow".into(),
                "external tool error".into(),
            ),
            (
                "unauthorized Basic ZGVtbw".into(),
                "external tool error".into(),
            ),
            ("bad pw letmein".into(), "external tool error".into()),
            // One word longer than the scan: cut, so dropped.
            ("a".repeat(100_000), "external tool error".into()),
            (
                format!("timeout {}", "b".repeat(1000)),
                "external tool error: timeout".into(),
            ),
            ("401 Bearer abcdef".into(), "external tool error 401".into()),
            (
                format!("invalid apikey{s}"),
                "external tool error: invalid".into(),
            ),
            ("".into(), "external tool error".into()),
        ];
        for (input, head) in cases {
            let out = external_error(&input);
            assert_eq!(out, format!("{head} ({} chars)", n(&input)), "{input:?}");
            assert!(!out.contains(&s) && !out.contains(&long), "{out}");
        }
    }

    /// #887: host-local errors keep what is no secret, and control's second pass takes
    /// no more words.
    #[test]
    fn host_local_errors_keep_their_detail() {
        let s = format!("hunter{}pw", 2);
        for (input, want) in [
            (
                "src/lexer/token.rs:12:5: error[E0308]: mismatched types".to_string(),
                "src/lexer/token.rs:12:5: error[E0308]: mismatched types".to_string(),
            ),
            (
                "thread 'main' panicked at src/key.rs:41:9: unexpected token '}' at line 3".into(),
                "thread 'main' panicked at src/key.rs:41:9: unexpected token '}' at line 3".into(),
            ),
            (
                "test session_id_roundtrip ... FAILED; 3 tests pass, 0 fail".into(),
                "test session_id_roundtrip ... FAILED; 3 tests pass, 0 fail".into(),
            ),
            (
                format!("auth failed: password {s} for user bob"),
                "auth failed: password [redacted] for user bob".into(),
            ),
        ] {
            let host = redact_error(&input);
            assert_eq!(host, want, "{input}");
            assert_eq!(crate::text_guard::redact_text(&host, 200), want, "{input}");
        }
        // Cut before it is redacted: a megabyte costs what 800 characters do.
        let big = format!("{} password {s}", "error ".repeat(200_000));
        let out = redact_error(&big);
        assert!(
            out.chars().count() <= MAX_ERROR + 3 && !out.contains(&s),
            "{out}"
        );
    }

    /// The tester's table for host-local errors (#855 re-test): `redact_error`, then
    /// control's second pass, keeps no value.
    #[test]
    fn host_local_errors_lose_common_secret_shapes() {
        let s = format!("hunter{}pw", 2);
        let long = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let short_basic = ["dXNlcjpw", "YXNz"].concat();
        let short_bearer = format!("abc{}def456", 123);
        let cases: Vec<(String, String)> = vec![
            (
                format!("401: bad credentials for token {long}"),
                long.clone(),
            ),
            (format!("password = {s}"), s.clone()),
            (format!("\"password\" : \"{s}\""), s.clone()),
            (format!("access_token%3D{s}"), s.clone()),
            (
                format!("Authorization: Basic {short_basic}"),
                short_basic.clone(),
            ),
            (
                format!("Authorization: Bearer {short_bearer}"),
                short_bearer.clone(),
            ),
            (format!("DB_PASSPHRASE={s}"), s.clone()),
            (format!("my password is {s}"), s.clone()),
            (format!("{}{long}", "y".repeat(190)), long.clone()),
            (format!("{}{long}", "x ".repeat(95)), long.clone()),
            (
                format!("traceback: env={{'API_KEY': '{s}', 'HOME': '/root'}}"),
                s.clone(),
            ),
            (
                format!("{{\"error\":{{\"message\":\"invalid api key\",\"key\":\"{s}\"}}}}"),
                s.clone(),
            ),
            (format!("GET /cb?code=x&access_token={s} failed"), s.clone()),
        ];
        for (input, secret) in cases {
            let out = redact_error(&input);
            assert!(!out.contains(&secret), "{input:?} -> {out:?}");
            let out = crate::text_guard::redact_text(&out, 200);
            assert!(!out.contains(&secret), "{input:?} -> {out:?}");
        }
    }

    #[tokio::test]
    async fn host_op_ids_are_random_128_bit() {
        let a = start("sweep", &json!({}), Some("ids-855".into())).await;
        let b = start("sweep", &json!({}), Some("ids-855".into())).await;
        for op in [&a, &b] {
            let hex = op.id.strip_prefix("host-").expect("host- prefix");
            assert_eq!(hex.len(), 32, "{}", op.id);
            assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{}", op.id);
        }
        assert_ne!(a.id, b.id);
    }

    /// Host op posts carry the host token, and give up on a control that never answers.
    #[tokio::test]
    async fn host_op_posts_send_the_token_and_time_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let url = format!("http://{addr}/events/host_op");
        crate::turn::post_json_loopback(
            &url,
            &json!({ "tool": "t" }),
            Some("tok-855"),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        let raw = seen.await.unwrap();
        assert!(raw.starts_with("POST /events/host_op "), "{raw}");
        assert!(raw.contains("X-Petard-Host-Token: tok-855\r\n"), "{raw}");

        // Accepts and never answers.
        let stuck = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = stuck.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (s, _) = stuck.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(s);
        });
        let t0 = std::time::Instant::now();
        let r = crate::turn::post_json_loopback(
            &format!("http://{addr}/events/host_op"),
            &json!({ "tool": "t" }),
            None,
            std::time::Duration::from_millis(300),
        )
        .await;
        assert!(r.is_err());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t0.elapsed()
        );
        hold.abort();
    }

    /// Host-local summaries that carry commands and URLs lose their secrets too.
    #[test]
    fn host_local_summaries_redact_commands_and_urls() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let cases = [
            (
                "terminal",
                json!({ "command": format!("curl -H Authorization:{gh} https://bob:pw9x@h.example/x?token=abc123") }),
                vec![gh.clone(), "pw9x".into(), "abc123".into()],
            ),
            (
                "sweep",
                json!({ "command": format!("deploy --token {gh}") }),
                vec![gh.clone()],
            ),
            (
                "web_fetch",
                json!({ "url": "https://h.example/a?token=abc123#frag" }),
                vec!["abc123".into(), "frag".into()],
            ),
            (
                "github_read",
                json!({ "url": "https://u:pw9x@github.com/o/r?access_token=abc123" }),
                vec!["pw9x".into(), "abc123".into()],
            ),
            (
                "terminal",
                json!({ "command": "echo \u{202e}hi\u{1b}[31m" }),
                vec!["\u{202e}".into(), "\u{1b}".into()],
            ),
            (
                "terminal",
                json!({ "command": format!("curl -H 'Authorization: Bearer {}' https://u:pw9x@x/?token=zz", format!("abc{}def456", 123)) }),
                vec!["abc123def456".into(), "pw9x".into(), "zz".into()],
            ),
            (
                "sweep",
                json!({ "command": format!("PGPASSWORD={} psql -h db", "hunter2pw") }),
                vec!["hunter2pw".into()],
            ),
            (
                "web_fetch",
                json!({ "url": format!("https://api.example/v1?api_key={}&q=1", "hunter2pw") }),
                vec!["hunter2pw".into()],
            ),
        ];
        for (tool, args, absent) in cases {
            for s in [
                crate::turn::host_local_args_summary(tool, &args),
                summary(tool, &args),
            ] {
                for a in &absent {
                    assert!(!s.contains(a.as_str()), "{tool} {args} -> {s}");
                }
            }
        }
        // The op's summary (what is posted) of a test filter that holds a secret.
        let s = summary(
            "exec_test",
            &json!({ "kind": "test", "filter": format!("password={}", "hunter2pw") }),
        );
        assert_eq!(s, "kind=test, filter=password=[redacted]");
        let s = summary(
            "sweep",
            &json!({ "command": format!("PGPASSWORD={} psql -h db", "hunter2pw") }),
        );
        assert_eq!(s, "command=PGPASSWORD=[redacted] psql -h db");
        // #887: `terminal_input` says its own session id; a command keeps its words.
        assert_eq!(
            summary(
                "terminal_input",
                &json!({ "session_id": "term-3", "input": "ls" })
            ),
            "session=term-3"
        );
        assert_eq!(
            summary("terminal_input", &json!({ "session_id": "a b" })),
            "session=-"
        );
        let s = summary(
            "terminal",
            &json!({ "command": format!("curl -H 'Authorization: Bearer {}' https://h.example/x then echo done", "abc123def456") }),
        );
        assert!(!s.contains("abc123def456"), "{s}");
        assert!(s.ends_with("https://h.example/x then echo done"), "{s}");
        assert_eq!(
            summary(
                "terminal",
                &json!({ "command": "cargo test tokenizer::parse -- --max_tokens=4096" })
            ),
            "command=cargo test tokenizer::parse -- --max_tokens=4096"
        );
        let s = summary(
            "terminal",
            &json!({ "command": format!("mysql -uroot -p{} db", "hunter2pw") }),
        );
        assert!(!s.contains("hunter2pw"), "{s}");
        assert_eq!(
            crate::turn::host_local_args_summary(
                "web_fetch",
                &json!({ "url": "https://h.example/a/b" })
            ),
            "url=https://h.example/a/b"
        );
        assert_eq!(
            crate::turn::host_local_args_summary(
                "terminal",
                &json!({ "command": "cargo test -p petard-host" })
            ),
            "command=cargo test -p petard-host"
        );
    }
}
