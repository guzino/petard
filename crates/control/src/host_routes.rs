// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host-only surface routes for bottom-bar run control: interrupt and reset the
//! debuggee on the human path, and relay the host's run state onto `/ws`.
//! None of these are MCP tools; the agent cannot reach them through tool calls.
//!
//! Also holds the check for the human-only review routes (#778): approve, force-approve,
//! reject, delete-last-revision, constraint retirement and snapshot restore must be signed
//! with the desktop app's key ([`crate::human_sig`]).

use crate::debug::InterruptGate;
use crate::events::EventBus;
use crate::human_sig;
use crate::mcp::{sync_board_target, AppState};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

pub const TOKEN_HEADER: &str = "x-petard-host-token";

pub struct HostRoutes {
    gate: Arc<InterruptGate>,
    token: Option<String>,
    human: human_sig::Verifier,
}

#[derive(Debug, PartialEq)]
pub struct HostReply {
    pub status: u16,
    pub body: Option<Value>,
}

impl HostReply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
        }
    }

    fn bad(detail: impl Into<String>) -> Self {
        Self::json(
            400,
            json!({ "ok": false, "error": "bad_request", "detail": detail.into() }),
        )
    }
}

impl HostRoutes {
    /// No human key: every human-only route is refused until [`Self::with_human_key`].
    pub fn new(gate: Arc<InterruptGate>, token: Option<String>) -> Self {
        Self {
            gate,
            token: token.filter(|t| !t.is_empty()),
            human: human_sig::Verifier::new(None),
        }
    }

    /// The desktop app's public key (`PETARD_HUMAN_PUBKEY`). `main` passes it explicitly,
    /// next to the host token, so it does not depend on how the token is read.
    pub fn with_human_key(mut self, pubkey_hex: Option<&str>) -> Self {
        self.human = human_sig::Verifier::new(pubkey_hex);
        if let Some(reason) = self.human.unconfigured_reason() {
            tracing::warn!(
                "{} {reason}: approve, reject, constraint add/retire, snapshot restore and review feedback refuse every request",
                human_sig::PUBKEY_ENV
            );
        }
        self
    }

    /// The desktop app's public key (hex) when one is configured, for `/health`.
    pub fn human_key(&self) -> Option<String> {
        self.human.public_key_hex()
    }

    /// Human-only review routes on this surface. Matches `review_api`'s routing exactly, so
    /// no spelling of one of these actions reaches it unchecked.
    pub fn is_human_route(method: &str, path: &str) -> bool {
        match method {
            "POST" => {
                matches!(
                    path,
                    "/api/review/approve"
                        | "/api/review/force-approve"
                        | "/api/review/reject"
                        // Writes the project's files back to the base (#986).
                        | "/api/review/hunks/discard"
                        // Starts a new review at HEAD when the base is gone (#1015).
                        | "/api/review/base/repin"
                        | "/api/review/revisions/last"
                        // Records the constraint as human-authored.
                        | "/api/constraints"
                ) || (path.starts_with("/api/snapshots/") && path.ends_with("/restore"))
            }
            "DELETE" => path.starts_with("/api/constraints/"),
            _ => false,
        }
    }

    /// Checks the desktop app's signature on a route [`Self::is_human_route`] names.
    pub fn authorize_human(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: &[u8],
        header: impl Fn(&str) -> Option<String>,
    ) -> Result<(), HostReply> {
        let target = human_sig::path_and_query(path, query);
        self.human
            .verify(method, &[target], body, header, human_sig::now_secs())
            .map_err(|r| HostReply::json(r.status, r.json()))
    }

    /// `on` when `PETARD_HOST_TOKEN` is set, so callers must present it.
    pub fn guard_label(&self) -> &'static str {
        if self.token.is_some() {
            "on"
        } else {
            "off"
        }
    }

    pub fn is_host_route(method: &str, path: &str) -> bool {
        method == "POST"
            && matches!(
                path,
                "/api/debug/interrupt"
                    | "/api/debug/reset"
                    | "/api/debug/lease"
                    | "/api/review/session"
                    | "/api/review/session/clear"
                    | "/events/agent_state"
                    | "/events/chat_state"
                    | "/events/project_state"
                    | "/events/project_job"
                    | "/events/facts_changed"
                    | "/events/host_op"
            )
    }

    fn authorize(&self, presented: Option<&str>) -> Result<(), HostReply> {
        let Some(expected) = self.token.as_deref() else {
            return Ok(());
        };
        match presented {
            Some(p) if constant_time_eq(p.as_bytes(), expected.as_bytes()) => Ok(()),
            _ => Err(HostReply::json(401, json!({ "error": "host_token" }))),
        }
    }

    /// Serve one host-only route. Call only when [`Self::is_host_route`] is true.
    pub async fn handle(
        &self,
        path: &str,
        presented_token: Option<&str>,
        body: &[u8],
        bus: &EventBus,
        state: &Arc<Mutex<AppState>>,
    ) -> HostReply {
        if let Err(reply) = self.authorize(presented_token) {
            return reply;
        }
        // Registering scopes Review to a project root and records its base (#1015).
        if path == "/api/review/session" {
            let (status, out) = crate::surface::register_session_reply(body, state).await;
            return HostReply::json(status, out);
        }
        let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
            Value::Null
        } else {
            match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return HostReply::bad(format!("invalid JSON body: {e}")),
            }
        };
        match path {
            "/api/debug/interrupt" => self.interrupt(&body, bus),
            "/api/debug/reset" => self.reset(&body, bus, state).await,
            "/api/debug/lease" => debug_lease(&body, bus, state).await,
            "/api/review/session/clear" => clear_review_session(bus, state).await,
            "/events/agent_state" => agent_state(&body, bus),
            "/events/chat_state" => chat_state(&body, bus),
            "/events/project_state" => project_state(&body, bus),
            "/events/project_job" => project_job(&body, bus),
            "/events/facts_changed" => facts_changed(&body, bus),
            // Op events for tools the host runs itself (#855).
            "/events/host_op" => match crate::host_op::handle(bus, &body) {
                Ok(()) => HostReply::json(200, json!({ "ok": true })),
                Err(why) => HostReply::json(409, json!({ "ok": false, "error": why })),
            },
            _ => HostReply::json(404, json!({ "error": "not_found" })),
        }
    }

    fn interrupt(&self, body: &Value, bus: &EventBus) -> HostReply {
        let reason = match reason_of(body, &["pause", "stop", "reset"]) {
            Ok(r) => r,
            Err(reply) => return reply,
        };
        match self.gate.interrupt() {
            Ok(out) => {
                if out.was_running {
                    bus.emit_target_interrupted(out.pid, reason, true);
                }
                HostReply::json(
                    200,
                    json!({ "ok": true, "pid": out.pid, "was_running": out.was_running }),
                )
            }
            Err(e) => HostReply::json(500, json!({ "ok": false, "error": format!("{e:#}") })),
        }
    }

    async fn reset(&self, body: &Value, bus: &EventBus, state: &Arc<Mutex<AppState>>) -> HostReply {
        let reason = match reason_of(body, &["stop", "reset"]) {
            Ok(r) => r,
            Err(reply) => return reply,
        };
        // A running `continue` holds the AppState lock until the target stops.
        if let Ok(out) = self.gate.interrupt() {
            if out.was_running {
                bus.emit_target_interrupted(out.pid, reason, true);
            }
        }
        let state = Arc::clone(state);
        let result = crate::tracer::run(move || {
            let mut app = state.blocking_lock();
            let out = app.session.reset();
            sync_board_target(&app);
            out
        })
        .await;
        match result {
            Ok(Ok(out)) => HostReply::json(
                200,
                json!({ "ok": true, "killed": out.get("killed").cloned().unwrap_or(json!([])) }),
            ),
            Ok(Err(e)) | Err(e) => {
                HostReply::json(500, json!({ "ok": false, "error": format!("{e:#}") }))
            }
        }
    }
}

fn agent_state(body: &Value, bus: &EventBus) -> HostReply {
    let Some(run) = body.get("run").filter(|r| r.is_object()) else {
        return HostReply::bad("run object required");
    };
    match body.get("gate") {
        None | Some(Value::Null) => {}
        Some(Value::Object(gate)) => bus.emit_run_gate(gate),
        Some(_) => return HostReply::bad("gate must be an object"),
    }
    // The host sends the worker list and debugger lease next to `run`; fold them in so `/ws`
    // clients (and the replayed snapshot) see live agent tabs, not an empty list.
    let mut run = run.clone();
    for key in ["agents", "debugger_lease"] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            if run.get(key).is_none_or(Value::is_null) {
                run[key] = v.clone();
            }
        }
    }
    bus.emit_agent_state(run);
    HostReply {
        status: 204,
        body: None,
    }
}

fn chat_state(body: &Value, bus: &EventBus) -> HostReply {
    let Some(rev) = body.get("rev").and_then(Value::as_u64) else {
        return HostReply::bad("rev integer required");
    };
    let turn_id = body.get("turn_id").cloned().unwrap_or(Value::Null);
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let agent_id = body
        .get("agent_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("primary")
        .to_string();
    let normalized = json!({
        "rev": rev,
        "turn_id": turn_id,
        "session_id": session_id,
        "agent_id": agent_id,
    });
    bus.emit_chat_state(normalized);
    HostReply {
        status: 204,
        body: None,
    }
}

async fn clear_review_session(bus: &EventBus, state: &Arc<Mutex<AppState>>) -> HostReply {
    let summary = {
        let mut app = state.lock().await;
        app.review.clear_session()
    };
    bus.emit_projection_cleared();
    HostReply::json(200, summary)
}

async fn debug_lease(body: &Value, bus: &EventBus, state: &Arc<Mutex<AppState>>) -> HostReply {
    let Some(action) = body
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HostReply::bad("action required (acquire | handoff | release)");
    };
    let turn_id = body
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let lease_arc = Arc::clone(&state.lock().await.debugger_lease);
    let (reply, broadcast) = {
        let mut lg = lease_arc.lock().unwrap_or_else(|e| e.into_inner());
        match action {
            "acquire" => {
                let holder = body
                    .get("holder_agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match lg.acquire(holder, turn_id) {
                    Ok(lease) => (
                        HostReply::json(200, json!({ "ok": true, "lease": lease })),
                        Some(lg.lease_value()),
                    ),
                    Err((status, err)) => (HostReply::json(status, err), None),
                }
            }
            "handoff" => {
                let from = body.get("from_agent_id").and_then(Value::as_str);
                let to = body
                    .get("to_agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match lg.handoff(from, to, turn_id) {
                    Ok(lease) => (
                        HostReply::json(200, json!({ "ok": true, "lease": lease })),
                        Some(lg.lease_value()),
                    ),
                    Err((status, err)) => (HostReply::json(status, err), None),
                }
            }
            "release" => {
                let holder = body.get("holder_agent_id").and_then(Value::as_str);
                let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
                match lg.release(holder, force) {
                    Ok(prev) => (
                        HostReply::json(
                            200,
                            json!({ "ok": true, "released": prev, "lease": Value::Null }),
                        ),
                        Some(None),
                    ),
                    Err((status, err)) => (HostReply::json(status, err), None),
                }
            }
            other => (
                HostReply::bad(format!(
                    "unknown action {other:?}; expected acquire, handoff, or release"
                )),
                None,
            ),
        }
    };
    if let Some(lease_val) = broadcast {
        bus.emit_debugger_lease(lease_val);
    }
    reply
}

fn project_state(body: &Value, bus: &EventBus) -> HostReply {
    let Some(rev) = body.get("rev").and_then(Value::as_u64) else {
        return HostReply::bad("rev integer required");
    };
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("updated")
        .to_string();
    let project = body.get("project").cloned().unwrap_or(Value::Null);
    let normalized = json!({
        "rev": rev,
        "session_id": session_id,
        "reason": reason,
        "project": project,
    });
    bus.emit_project_state(normalized);
    HostReply {
        status: 204,
        body: None,
    }
}

fn project_job(body: &Value, bus: &EventBus) -> HostReply {
    let Some(job_id) = body
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HostReply::bad("job_id string required");
    };
    let Some(state) = body
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            matches!(
                *s,
                "queued" | "running" | "succeeded" | "failed" | "cancelled"
            )
        })
    else {
        return HostReply::bad("state must be queued, running, succeeded, failed, or cancelled");
    };
    let normalized = json!({
        "job_id": job_id,
        "kind": body.get("kind").and_then(Value::as_str).unwrap_or("clone"),
        "name": body.get("name").and_then(Value::as_str).unwrap_or(""),
        "source": body.get("source").and_then(Value::as_str).unwrap_or(""),
        "branch": body.get("branch").cloned().unwrap_or(Value::Null),
        "depth": body.get("depth").and_then(Value::as_u64).unwrap_or(1),
        "toolchain": body.get("toolchain").and_then(Value::as_str).unwrap_or("auto"),
        "state": state,
        "phase": body.get("phase").and_then(Value::as_str).unwrap_or(state),
        "progress_pct": body.get("progress_pct").cloned().unwrap_or(Value::Null),
        "message": body.get("message").and_then(Value::as_str).unwrap_or(""),
        "error": body.get("error").cloned().unwrap_or(Value::Null),
        "project": body.get("project").cloned().unwrap_or(Value::Null),
        "created_at_ms": body.get("created_at_ms").and_then(Value::as_u64).unwrap_or(0),
        "updated_at_ms": body.get("updated_at_ms").and_then(Value::as_u64).unwrap_or(0),
    });
    bus.emit_project_job(normalized);
    HostReply {
        status: 204,
        body: None,
    }
}

fn facts_changed(body: &Value, bus: &EventBus) -> HostReply {
    let Some(scan_epoch) = body.get("scan_epoch").and_then(Value::as_u64) else {
        return HostReply::bad("scan_epoch integer required");
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::trim);
    let normalized = json!({
        "project_id": text("project_id").map_or(Value::Null, |s| json!(s)),
        "scan_epoch": scan_epoch,
        "index_hash": text("index_hash").unwrap_or(""),
        "reason": text("reason").filter(|s| !s.is_empty()).unwrap_or("updated"),
    });
    bus.emit_facts_changed(normalized);
    HostReply {
        status: 204,
        body: None,
    }
}

fn reason_of<'a>(body: &Value, allowed: &[&'a str]) -> Result<&'a str, HostReply> {
    let given = body.get("reason").and_then(Value::as_str).unwrap_or("");
    allowed
        .iter()
        .copied()
        .find(|r| *r == given)
        .ok_or_else(|| HostReply::bad(format!("reason must be one of {allowed:?}")))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::test_support::scratch;

    fn routes(token: Option<&str>) -> HostRoutes {
        HostRoutes::new(
            Arc::new(InterruptGate::default()),
            token.map(str::to_string),
        )
    }

    fn app() -> Arc<Mutex<AppState>> {
        let base = scratch("host-routes");
        Arc::new(Mutex::new(AppState::new(
            base.join("workspace"),
            base.join("review"),
        )))
    }

    /// #1015: started with no `PETARD_HOST_TOKEN` (the compose default), the entrypoint
    /// makes one and control builds its guard from it (`main.rs` reads the env), so an
    /// agent command, which runs under the sealed daemons and never sees the token, gets
    /// `401` on `/api/review/session` and every other host route.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn without_a_token_set_the_entrypoint_makes_one_and_the_session_route_is_guarded() {
        let (_, daemon_env, _) = tokio::task::spawn_blocking(|| {
            crate::sandbox_env::tests::run_entrypoint(None, "guard")
        })
        .await
        .unwrap();
        let token = daemon_env[0]
            .lines()
            .find_map(|l| l.strip_prefix("PETARD_HOST_TOKEN="))
            .map(str::to_string)
            .expect("control is started with a host token");
        let r = routes(Some(&token));
        assert_eq!(r.guard_label(), "on");
        let state = app();
        let bus = state.lock().await.events.clone();
        let body = br#"{"project_id":"p1","root":"/workspace/p1"}"#;
        for path in ["/api/review/session", "/api/review/session/clear"] {
            for presented in [None, Some(""), Some("host-token-772")] {
                let reply = r.handle(path, presented, body, &bus, &state).await;
                assert_eq!(reply.status, 401, "{path} with {presented:?}");
            }
        }
    }

    #[tokio::test]
    async fn token_guard_rejects_missing_or_wrong_token_on_every_route() {
        let r = routes(Some("s3cret"));
        assert_eq!(r.guard_label(), "on");
        let state = app();
        let bus = state.lock().await.events.clone();
        let body = br#"{"reason":"stop","run":{"seq":1},"rev":1}"#;
        for path in [
            "/api/debug/interrupt",
            "/api/debug/reset",
            "/api/review/session",
            "/api/review/session/clear",
            "/events/agent_state",
            "/events/chat_state",
            "/events/project_state",
        ] {
            for presented in [None, Some("wrong"), Some("s3cre"), Some("")] {
                let reply = r.handle(path, presented, body, &bus, &state).await;
                assert_eq!(reply.status, 401, "{path} with {presented:?}");
                assert_eq!(reply.body, Some(json!({ "error": "host_token" })));
            }
        }
        let ok = r
            .handle(
                "/api/debug/interrupt",
                Some("s3cret"),
                br#"{"reason":"pause"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(ok.status, 200);
    }

    #[tokio::test]
    async fn guard_off_allows_calls_and_reports_off() {
        let r = routes(Some(""));
        assert_eq!(r.guard_label(), "off");
        let state = app();
        let bus = state.lock().await.events.clone();
        let reply = r
            .handle(
                "/api/debug/interrupt",
                None,
                br#"{"reason":"stop"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(
            reply.body,
            Some(json!({ "ok": true, "pid": null, "was_running": false }))
        );
    }

    #[tokio::test]
    async fn bodies_are_validated() {
        let r = routes(None);
        let state = app();
        let bus = state.lock().await.events.clone();
        for (path, body) in [
            ("/api/debug/interrupt", &b""[..]),
            ("/api/debug/interrupt", br#"{"reason":"nap"}"#),
            ("/api/debug/reset", br#"{"reason":"pause"}"#),
            ("/events/agent_state", br#"{}"#),
            ("/events/agent_state", br#"{"run":{},"gate":1}"#),
            ("/events/agent_state", b"not json"),
        ] {
            let reply = r.handle(path, None, body, &bus, &state).await;
            assert_eq!(
                reply.status,
                400,
                "{path} {}",
                String::from_utf8_lossy(body)
            );
        }
        assert!(!HostRoutes::is_host_route("GET", "/api/debug/reset"));
        assert!(HostRoutes::is_host_route("POST", "/events/agent_state"));
        assert!(HostRoutes::is_host_route("POST", "/events/chat_state"));
        let bad_chat = r
            .handle("/events/chat_state", None, br#"{}"#, &bus, &state)
            .await;
        assert_eq!(bad_chat.status, 400);
    }

    #[tokio::test]
    async fn chat_state_broadcasts_with_d10_default_and_never_evicts_recent_ops() {
        let r = routes(Some("tok"));
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();

        let reply = r
            .handle(
                "/events/chat_state",
                Some("tok"),
                br#"{"rev":1,"turn_id":"t-1","session_id":"s-1"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 204);

        let raw = rx.try_recv().expect("chat_state broadcast");
        let evt: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(evt["type"], "chat_state");
        assert_eq!(evt["rev"], 1);
        assert_eq!(evt["turn_id"], "t-1");
        assert_eq!(evt["session_id"], "s-1");
        assert_eq!(evt["agent_id"], "primary");

        // Stale rev for same session_id is dropped.
        let _ = r
            .handle(
                "/events/chat_state",
                Some("tok"),
                br#"{"rev":1,"turn_id":"t-1","session_id":"s-1"}"#,
                &bus,
                &state,
            )
            .await;
        assert!(
            rx.try_recv().is_err(),
            "duplicate/stale rev must be dropped"
        );

        // Never pushed into the 256-entry recent op ring.
        let snap = bus.recent_snapshot();
        assert_eq!(snap["event_count"], 0);
        assert_eq!(snap["chat_state"]["rev"], 1);
        assert_eq!(snap["chat_state"]["agent_id"], "primary");
    }

    #[tokio::test]
    async fn reset_without_targets_kills_nothing() {
        let r = routes(None);
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();
        let reply = r
            .handle(
                "/api/debug/reset",
                None,
                br#"{"reason":"reset"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.body, Some(json!({ "ok": true, "killed": [] })));
        let types: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|l| {
                serde_json::from_str::<Value>(&l).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(types.contains(&"targets_changed".to_string()), "{types:?}");
        assert!(!types.contains(&"target_interrupted".to_string()));
    }

    #[tokio::test]
    async fn agent_state_carries_the_worker_list_and_lease() {
        let r = routes(None);
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();
        let body = json!({
            "run": { "epoch": "e1", "seq": 1, "state": "running" },
            "agents": [{ "agent_id": "researcher-1", "role": "researcher", "status": "running" }],
            "debugger_lease": { "holder_agent_id": "primary", "lease_epoch": 2 },
        });
        let reply = r
            .handle(
                "/events/agent_state",
                None,
                body.to_string().as_bytes(),
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 204);
        let event: Value = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|l| serde_json::from_str::<Value>(&l).unwrap())
            .find(|e| e["type"] == "agent_state")
            .expect("agent_state relayed");
        assert_eq!(event["run"]["agents"][0]["agent_id"], "researcher-1");
        assert_eq!(event["run"]["debugger_lease"]["holder_agent_id"], "primary");
    }

    #[tokio::test]
    async fn agent_state_relays_in_seq_order_and_caches_latest() {
        let r = routes(None);
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();
        let post = |seq: u64, epoch: &str, gate: Option<Value>| {
            let mut body = json!({ "run": { "epoch": epoch, "seq": seq, "state": "running" } });
            if let Some(g) = gate {
                body["gate"] = g;
            }
            body.to_string().into_bytes()
        };
        let gate = json!({ "turn_id": "t-1", "pause_id": 4, "decision": "approved",
                           "tool": "write_memory", "summary": "0x401000 <- 2a (1 B)" });
        for (seq, epoch, g) in [
            (1, "e1", None),
            (3, "e1", Some(gate.clone())),
            (2, "e1", None),
            (3, "e1", None),
            (1, "e2", None),
        ] {
            let reply = r
                .handle(
                    "/events/agent_state",
                    None,
                    &post(seq, epoch, g),
                    &bus,
                    &state,
                )
                .await;
            assert_eq!(
                reply,
                HostReply {
                    status: 204,
                    body: None
                }
            );
        }
        let events: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|l| serde_json::from_str(&l).unwrap())
            .collect();
        let seen: Vec<(String, u64)> = events
            .iter()
            .filter(|e| e["type"] == "agent_state")
            .map(|e| {
                (
                    e["run"]["epoch"].as_str().unwrap().into(),
                    e["run"]["seq"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![("e1".into(), 1), ("e1".into(), 3), ("e2".into(), 1)],
            "stale and duplicate seqs are dropped; a new epoch restarts ordering"
        );
        let gates: Vec<&Value> = events.iter().filter(|e| e["type"] == "run_gate").collect();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0]["decision"], "approved");
        assert_eq!(gates[0]["pause_id"], 4);
        assert_eq!(gates[0]["actor"], "human");

        let snap = bus.recent_snapshot();
        assert_eq!(snap["agent_state"]["epoch"], "e2");
        assert_eq!(snap["agent_state"]["seq"], 1);
        let ring = snap["events"].as_array().unwrap();
        assert!(ring.iter().any(|e| e["type"] == "run_gate"));
        assert!(
            !ring.iter().any(|e| e["type"] == "agent_state"),
            "agent_state must not evict op events from the recent ring"
        );
    }

    #[tokio::test]
    async fn project_state_broadcasts_and_never_evicts_recent_ops() {
        let r = routes(Some("tok"));
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();

        let reply = r
            .handle(
                "/events/project_state",
                Some("tok"),
                br#"{"rev":1,"session_id":"s-1","reason":"closed","project":null}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 204);

        let raw = rx.try_recv().expect("project_state broadcast");
        let evt: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(evt["type"], "project_state");
        assert_eq!(evt["rev"], 1);
        assert_eq!(evt["reason"], "closed");
        assert!(evt["project"].is_null());

        // Stale rev for same session_id is dropped.
        let _ = r
            .handle(
                "/events/project_state",
                Some("tok"),
                br#"{"rev":1,"session_id":"s-1","reason":"closed","project":null}"#,
                &bus,
                &state,
            )
            .await;
        assert!(
            rx.try_recv().is_err(),
            "duplicate/stale rev must be dropped"
        );

        let snap = bus.recent_snapshot();
        assert_eq!(snap["event_count"], 0);
        assert_eq!(snap["project_state"]["rev"], 1);
        assert_eq!(snap["project_state"]["reason"], "closed");
    }

    #[tokio::test]
    async fn clear_review_session_resets_store_and_emits_projection_updated() {
        let r = routes(Some("tok"));
        let base = scratch("host-routes-clear");
        let ws = base.join("workspace");
        let state = Arc::new(Mutex::new(AppState::new(ws.clone(), base.join("review"))));
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();
        {
            let mut st = state.lock().await;
            let root = ws.join("projects").join("p-clear");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("a.c"), "int x = 1;\n").unwrap();
            let ir = st.session.ir.clone();
            st.review
                .register_session("p-clear", &root, None, &ir)
                .unwrap();
            assert_eq!(st.review.active_project_id(), Some("p-clear"));
        }

        let reply = r
            .handle(
                "/api/review/session/clear",
                Some("tok"),
                b"{}",
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 200);
        let body = reply.body.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["cleared"], true);
        assert_eq!(body["previous_project_id"], "p-clear");
        assert!(state.lock().await.review.active_project_id().is_none());

        let raw = rx.try_recv().expect("projection_updated broadcast");
        let evt: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(evt["type"], "projection_updated");
        assert_eq!(evt["status"], "idle");
        assert!(evt["project_id"].is_null());
    }

    #[tokio::test]
    async fn project_job_broadcasts_and_never_evicts_recent_ops() {
        let r = routes(Some("tok"));
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();

        assert!(HostRoutes::is_host_route("POST", "/events/project_job"));
        let bad = r
            .handle(
                "/events/project_job",
                Some("tok"),
                br#"{"job_id":"job-1","state":"bogus"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(bad.status, 400);

        let reply = r
            .handle(
                "/events/project_job",
                Some("tok"),
                br#"{"job_id":"job-1","kind":"clone","name":"demo","source":"https://github.com/org/repo.git","state":"running","phase":"receiving","progress_pct":60,"message":"Receiving objects: 50%"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 204);

        let raw = rx.try_recv().expect("project_job broadcast");
        let evt: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(evt["type"], "project_job");
        assert_eq!(evt["job_id"], "job-1");
        assert_eq!(evt["state"], "running");
        assert_eq!(evt["phase"], "receiving");
        assert_eq!(evt["progress_pct"], 60);

        let snap = bus.recent_snapshot();
        assert_eq!(snap["project_job"]["job_id"], "job-1");
        assert_eq!(snap["events"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn facts_changed_broadcasts_and_never_evicts_recent_ops() {
        let r = routes(Some("tok"));
        let state = app();
        let bus = state.lock().await.events.clone();
        let mut rx = bus.subscribe();
        assert!(HostRoutes::is_host_route("POST", "/events/facts_changed"));
        assert!(!HostRoutes::is_host_route("GET", "/events/facts_changed"));
        // #855: host op posts are host-only too.
        assert!(HostRoutes::is_host_route("POST", "/events/host_op"));

        let unauth = r
            .handle(
                "/events/facts_changed",
                None,
                br#"{"scan_epoch":1}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(unauth.status, 401);
        let bad = r
            .handle(
                "/events/facts_changed",
                Some("tok"),
                br#"{"scan_epoch":"x"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(bad.status, 400);

        let reply = r
            .handle(
                "/events/facts_changed",
                Some("tok"),
                br#"{"project_id":"p-1","scan_epoch":7,"index_hash":"fnv64:00ff","reason":"rescan"}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(reply.status, 204);
        let evt: Value = serde_json::from_str(&rx.try_recv().expect("broadcast")).unwrap();
        assert_eq!(evt["type"], "facts_changed");
        assert_eq!(evt["scan_epoch"], 7);
        assert_eq!(evt["project_id"], "p-1");
        assert_eq!(evt["index_hash"], "fnv64:00ff");
        assert_eq!(evt["reason"], "rescan");
        assert!(evt["ts_ms"].as_u64().is_some());

        let minimal = r
            .handle(
                "/events/facts_changed",
                Some("tok"),
                br#"{"scan_epoch":8}"#,
                &bus,
                &state,
            )
            .await;
        assert_eq!(minimal.status, 204);
        let evt: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(evt["reason"], "updated");
        assert!(evt["project_id"].is_null());
        assert_eq!(bus.recent_snapshot()["events"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }
}
