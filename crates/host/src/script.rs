// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The scripted test provider's controls (#983): a script queue per agent, barrier steps
//! that wait for the person (a review decision, a steer, an answer), injected faults, the
//! recorded model inputs, and a strict mode that fails when a script runs out.
//!
//! Everything here serves `/test/script`, which petard-host answers only when the scripted
//! provider is enabled (`PETARD_SCRIPTED_PROVIDER`), from loopback, with the host token.

use crate::provider::{ChatMsg, ModelConfig, ScriptStep};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

/// The agent name of the coordinator (the primary turn) in a script.
pub const PRIMARY: &str = "primary";
/// A barrier's wait when the step names none.
const DEFAULT_BARRIER_MS: u64 = 30_000;
const MAX_BARRIER_MS: u64 = 600_000;
/// Recorded rounds kept for `GET /test/script/inputs`; the oldest go first.
const MAX_ROUNDS_KEPT: usize = 500;

/// What a barrier step waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptEvent {
    /// The person approved or rejected a revision (`POST /review/feedback` accepted).
    ReviewDecision,
    /// A mid-turn steer was queued (`POST /chat/steer`).
    Steer,
    /// The person answered an `ask_user` question (`/chat/answer`, or a steer that answered).
    Answer,
}

impl ScriptEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewDecision => "review_decision",
            Self::Steer => "steer",
            Self::Answer => "answer",
        }
    }
}

/// `"wait_for": { "event": "review_decision", "timeout_ms": 30000 }` on a step: the round
/// that takes the step blocks until the event happens, then answers with the step. Each
/// barrier uses up one occurrence, so an event that came first is not missed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptBarrier {
    pub event: ScriptEvent,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// `"fault": { "kind": … }` on a step: the round fails or answers as a broken provider
/// would, through the same parsing a live reply takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScriptFault {
    /// An HTTP error status (429, 500, …) with an optional body.
    Http {
        #[serde(default = "default_status")]
        status: u16,
        #[serde(default)]
        body: Option<String>,
    },
    /// No status at all: the request timed out, after `after_ms` (capped at 30 s).
    Timeout {
        #[serde(default)]
        after_ms: Option<u64>,
    },
    /// A 200 whose JSON body is cut off halfway.
    Truncated,
    /// A reply the provider stopped at its token limit (`finish_reason: "length"`).
    Length,
    /// The step's tool calls with their argument JSON cut off halfway.
    MalformedArgs,
}

fn default_status() -> u16 {
    500
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptRound {
    pub index: usize,
    pub agent: String,
    pub messages: Vec<ChatMsg>,
    pub tools: Vec<String>,
}

#[derive(Default)]
struct Inner {
    /// Queues loaded for one agent. An agent without one takes from the shared queue.
    agents: BTreeMap<String, VecDeque<ScriptStep>>,
    strict: bool,
    /// Agents whose script ran out in strict mode, in order.
    exhausted: Vec<String>,
    signalled: BTreeMap<ScriptEvent, u64>,
    consumed: BTreeMap<ScriptEvent, u64>,
    rounds: VecDeque<ScriptRound>,
    next_round: usize,
}

/// Shared by every clone of a [`ModelConfig`], so the coordinator, its workers and the
/// HTTP handlers see one script.
#[derive(Default)]
pub struct ScriptControl {
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
}

impl std::fmt::Debug for ScriptControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScriptControl")
    }
}

impl ScriptControl {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Something a barrier may wait for happened.
    pub fn signal(&self, event: ScriptEvent) {
        *self.lock().signalled.entry(event).or_default() += 1;
        self.notify.notify_waiters();
    }

    /// Records one model round's input.
    pub fn record(&self, agent: &str, messages: &[ChatMsg], tools: Vec<String>) {
        let mut g = self.lock();
        let index = g.next_round;
        g.next_round += 1;
        g.rounds.push_back(ScriptRound {
            index,
            agent: agent.to_string(),
            messages: messages.to_vec(),
            tools,
        });
        while g.rounds.len() > MAX_ROUNDS_KEPT {
            g.rounds.pop_front();
        }
    }

    /// The next step for `agent`: its own queue when one was loaded for it, else `shared`.
    /// `Err` when the script ran out in strict mode.
    pub fn next_step(
        &self,
        agent: &str,
        shared: &Mutex<VecDeque<ScriptStep>>,
    ) -> Result<Option<ScriptStep>> {
        let mut g = self.lock();
        let step = match g.agents.get_mut(agent) {
            Some(queue) => queue.pop_front(),
            None => shared.lock().ok().and_then(|mut q| q.pop_front()),
        };
        if step.is_none() && g.strict {
            if !g.exhausted.iter().any(|a| a == agent) {
                g.exhausted.push(agent.to_string());
            }
            return Err(anyhow!(
                "scripted provider: the script for {agent} ran out (strict mode)"
            ));
        }
        Ok(step)
    }

    /// Waits for one occurrence of `barrier.event` not yet used by another barrier.
    pub async fn wait(&self, barrier: ScriptBarrier) -> Result<()> {
        let ms = barrier
            .timeout_ms
            .unwrap_or(DEFAULT_BARRIER_MS)
            .min(MAX_BARRIER_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut g = self.lock();
                let seen = g.signalled.get(&barrier.event).copied().unwrap_or(0);
                let used = g.consumed.entry(barrier.event).or_default();
                if seen > *used {
                    *used += 1;
                    return Ok(());
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(anyhow!(
                    "scripted provider: no {} within {ms} ms (barrier step)",
                    barrier.event.as_str()
                ));
            }
        }
    }

    /// Loads `steps` for `agent` (`None`: the shared queue). `reset` clears that queue; with
    /// no agent it clears every queue, the events and the exhausted list too.
    fn load(
        &self,
        shared: &Mutex<VecDeque<ScriptStep>>,
        agent: Option<&str>,
        steps: Vec<ScriptStep>,
        reset: bool,
    ) {
        let mut g = self.lock();
        match agent {
            Some(agent) => {
                let queue = g.agents.entry(agent.to_string()).or_default();
                if reset {
                    queue.clear();
                }
                queue.extend(steps);
            }
            None => {
                if reset {
                    g.agents.clear();
                    g.exhausted.clear();
                    g.signalled.clear();
                    g.consumed.clear();
                }
                if let Ok(mut q) = shared.lock() {
                    if reset {
                        q.clear();
                    }
                    q.extend(steps);
                }
            }
        }
    }

    fn status(&self, shared: &Mutex<VecDeque<ScriptStep>>) -> Value {
        let g = self.lock();
        let shared_len = shared.lock().map(|q| q.len()).unwrap_or(0);
        let queues: BTreeMap<&str, usize> = g
            .agents
            .iter()
            .map(|(a, q)| (a.as_str(), q.len()))
            .collect();
        let events: BTreeMap<&str, Value> = [
            ScriptEvent::ReviewDecision,
            ScriptEvent::Steer,
            ScriptEvent::Answer,
        ]
        .into_iter()
        .map(|e| {
            (
                e.as_str(),
                json!({
                    "signalled": g.signalled.get(&e).copied().unwrap_or(0),
                    "consumed": g.consumed.get(&e).copied().unwrap_or(0),
                }),
            )
        })
        .collect();
        json!({
            "pending_steps": shared_len + g.agents.values().map(VecDeque::len).sum::<usize>(),
            "shared_steps": shared_len,
            "agent_steps": queues,
            "strict": g.strict,
            "exhausted": g.exhausted,
            "events": events,
            "recorded_rounds": g.next_round,
        })
    }

    fn inputs(&self, agent: Option<&str>) -> Vec<ScriptRound> {
        self.lock()
            .rounds
            .iter()
            .filter(|r| agent.is_none_or(|a| r.agent == a))
            .cloned()
            .collect()
    }

    fn clear_inputs(&self) {
        self.lock().rounds.clear();
    }

    fn set_strict(&self, strict: bool) {
        self.lock().strict = strict;
    }
}

/// An agent name a script may address: the primary, or a worker id like `explorer-1`.
fn agent_name(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    (!raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(raw)
}

/// `GET /test/script`.
pub fn get_status(model: &ModelConfig) -> Value {
    let mut out = model.script_ctl.status(&model.script_queue);
    out["ok"] = json!(true);
    out["enabled"] = json!(true);
    out["active"] = json!(model.kind == crate::provider::ProviderKind::Scripted);
    out["provider"] = json!(model.label());
    out
}

/// `POST /test/script` `{steps, agent?, reset?, activate?, strict?, clear_inputs?}`.
pub fn post_script(model: &mut ModelConfig, body: &Value) -> (u16, Value) {
    let steps = match crate::provider::parse_script_steps(body) {
        Ok(steps) => steps,
        Err(e) => return (400, json!({ "ok": false, "error": e.to_string() })),
    };
    let agent = match body.get("agent") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str().and_then(agent_name) {
            Some(a) => Some(a.to_string()),
            None => {
                return (
                    400,
                    json!({ "ok": false, "error": "agent must be `primary` or a worker id" }),
                )
            }
        },
    };
    let flag = |key: &str| body.get(key).and_then(Value::as_bool);
    let reset = flag("reset").unwrap_or(true);
    if flag("activate").unwrap_or(true) {
        model.kind = crate::provider::ProviderKind::Scripted;
        model.label = "scripted".to_string();
    }
    let ctl = &model.script_ctl;
    ctl.load(&model.script_queue, agent.as_deref(), steps, reset);
    if let Some(strict) = flag("strict") {
        ctl.set_strict(strict);
    }
    if flag("clear_inputs").unwrap_or(false) {
        ctl.clear_inputs();
    }
    let mut out = ctl.status(&model.script_queue);
    out["ok"] = json!(true);
    out["provider"] = json!(model.label());
    (200, out)
}

/// `GET /test/script/inputs[?agent=…]`: the recorded model inputs, oldest first.
pub fn get_inputs(model: &ModelConfig, query: &str) -> (u16, Value) {
    let agent = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("agent="))
        .map(str::to_string);
    if let Some(a) = agent.as_deref() {
        if agent_name(a).is_none() {
            return (400, json!({ "ok": false, "error": "bad agent" }));
        }
    }
    let rounds = model.script_ctl.inputs(agent.as_deref());
    (200, json!({ "ok": true, "rounds": rounds }))
}

/// The OpenAI-style reply a live provider would send for `step` (`finish_reason`
/// overridden by `finish`), so a fault takes the same parsing path as a real reply.
pub fn step_reply_json(step: &ScriptStep, calls: &[Value], finish: &str) -> Value {
    let mut message = json!({ "role": "assistant", "content": step.text });
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls.to_vec());
    }
    json!({ "choices": [{ "index": 0, "message": message, "finish_reason": finish }] })
}

/// Cuts every call's `function.arguments` string in half (at a char boundary).
pub fn malform_arguments(calls: &mut [Value]) {
    for call in calls {
        if let Some(args) = call["function"]["arguments"].as_str() {
            let mut cut = args.len() / 2;
            while !args.is_char_boundary(cut) {
                cut -= 1;
            }
            let broken = if cut == 0 {
                "{".to_string()
            } else {
                args[..cut].to_string()
            };
            call["function"]["arguments"] = json!(broken);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn step(text: &str) -> ScriptStep {
        ScriptStep {
            text: Some(text.into()),
            ..Default::default()
        }
    }

    #[test]
    fn each_agent_takes_its_own_queue_and_others_share_one() {
        let ctl = ScriptControl::default();
        let shared = Mutex::new(VecDeque::new());
        ctl.load(&shared, None, vec![step("s1"), step("s2")], true);
        ctl.load(&shared, Some("explorer-1"), vec![step("e1")], true);
        let text = |a: &str| ctl.next_step(a, &shared).unwrap().and_then(|s| s.text);
        assert_eq!(text("explorer-1").as_deref(), Some("e1"));
        assert_eq!(
            text("explorer-1"),
            None,
            "its own queue, never the shared one"
        );
        assert_eq!(text(PRIMARY).as_deref(), Some("s1"));
        assert_eq!(text("builder-1").as_deref(), Some("s2"));
        assert_eq!(text(PRIMARY), None);
        // Strict: running out fails, and says which agent.
        ctl.set_strict(true);
        let err = ctl
            .next_step("explorer-1", &shared)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("explorer-1") && err.contains("strict"),
            "{err}"
        );
        assert!(ctl.next_step(PRIMARY, &shared).is_err());
        assert_eq!(
            ctl.status(&shared)["exhausted"],
            json!(["explorer-1", PRIMARY])
        );
        // A reset of everything clears agent queues and the exhausted list, not strict.
        ctl.load(&shared, None, vec![step("again")], true);
        assert_eq!(ctl.status(&shared)["exhausted"], json!([]));
        assert_eq!(text("explorer-1").as_deref(), Some("again"));
        assert!(ctl.next_step(PRIMARY, &shared).is_err());
    }

    #[tokio::test]
    async fn a_barrier_waits_for_its_event_and_times_out_without_it() {
        let ctl = Arc::new(ScriptControl::default());
        let barrier = |event| ScriptBarrier {
            event,
            timeout_ms: Some(2_000),
        };
        // An event that came first is used by the next barrier, once.
        ctl.signal(ScriptEvent::Steer);
        ctl.wait(barrier(ScriptEvent::Steer)).await.unwrap();
        let waiter = {
            let ctl = Arc::clone(&ctl);
            tokio::spawn(async move { ctl.wait(barrier(ScriptEvent::ReviewDecision)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        // Another kind of event does not release it.
        ctl.signal(ScriptEvent::Answer);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        ctl.signal(ScriptEvent::ReviewDecision);
        waiter.await.unwrap().unwrap();
        // Used up: the next one times out, naming the event.
        let err = ctl
            .wait(ScriptBarrier {
                event: ScriptEvent::Steer,
                timeout_ms: Some(30),
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("steer") && err.contains("30 ms"), "{err}");
        // The answer signalled above is still there for an answer barrier.
        ctl.wait(barrier(ScriptEvent::Answer)).await.unwrap();
    }

    #[test]
    fn steps_parse_barriers_and_faults() {
        let steps = crate::provider::parse_script_steps(&json!([
            { "wait_for": { "event": "review_decision", "timeout_ms": 5 }, "text": "ok" },
            { "fault": { "kind": "http", "status": 429, "body": "slow down" } },
            { "fault": { "kind": "http" } },
            { "fault": { "kind": "timeout", "after_ms": 10 } },
            { "fault": { "kind": "truncated" } },
            { "fault": { "kind": "length" }, "text": "partial" },
            { "fault": { "kind": "malformed_args" }, "tool_calls": [{ "name": "x", "arguments": { "a": 1 } }] },
        ]))
        .unwrap();
        assert_eq!(
            steps[0].wait_for,
            Some(ScriptBarrier {
                event: ScriptEvent::ReviewDecision,
                timeout_ms: Some(5)
            })
        );
        assert_eq!(
            steps[1].fault,
            Some(ScriptFault::Http {
                status: 429,
                body: Some("slow down".into())
            })
        );
        assert_eq!(
            steps[2].fault,
            Some(ScriptFault::Http {
                status: 500,
                body: None
            })
        );
        assert!(
            crate::provider::parse_script_steps(&json!([{ "fault": { "kind": "boom" } }])).is_err()
        );
        assert!(crate::provider::parse_script_steps(
            &json!([{ "wait_for": { "event": "never" } }])
        )
        .is_err());
        let mut calls = vec![json!({ "function": { "name": "x", "arguments": "{\"a\":1}" } })];
        malform_arguments(&mut calls);
        assert_eq!(calls[0]["function"]["arguments"], "{\"a");
        assert!(
            serde_json::from_str::<Value>(calls[0]["function"]["arguments"].as_str().unwrap())
                .is_err()
        );
    }

    #[test]
    fn inputs_are_kept_per_agent_and_bounded() {
        let ctl = ScriptControl::default();
        for i in 0..(MAX_ROUNDS_KEPT + 3) {
            let agent = if i % 2 == 0 { PRIMARY } else { "explorer-1" };
            ctl.record(agent, &[ChatMsg::assistant_text("x")], vec!["t".into()]);
        }
        let all = ctl.inputs(None);
        assert_eq!(all.len(), MAX_ROUNDS_KEPT);
        assert_eq!(all[0].index, 3);
        assert!(ctl
            .inputs(Some("explorer-1"))
            .iter()
            .all(|r| r.agent == "explorer-1"));
        assert_eq!(agent_name("explorer-1"), Some("explorer-1"));
        assert_eq!(agent_name("a b"), None);
        assert_eq!(agent_name("../x"), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use crate::provider;
    use crate::{handle_http, HostState};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn state(cfg: ModelConfig) -> Arc<tokio::sync::Mutex<HostState>> {
        let mut st = HostState::new("127.0.0.1:1".into(), std::env::temp_dir(), cfg);
        st.host_token = Some("tok-983".into());
        Arc::new(tokio::sync::Mutex::new(st))
    }

    async fn call(
        state: &Arc<tokio::sync::Mutex<HostState>>,
        method: &str,
        target: &str,
        token: Option<&str>,
        body: &str,
    ) -> (u16, Value) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = handle_http(&mut sock, st).await;
        });
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let auth = token
            .map(|t| format!("X-Petard-Host-Token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        sock.read_to_string(&mut raw).await.unwrap();
        let code = raw[9..12].parse().unwrap();
        let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (code, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn disabled() -> ModelConfig {
        let mut cfg = ModelConfig::scripted(vec![]);
        cfg.kind = provider::ProviderKind::Stub;
        cfg.scripted_opt_in = false;
        cfg
    }

    /// #983: the three routes answer only with the scripted provider enabled and the host
    /// token; without them nothing is loaded and no input is read.
    #[tokio::test]
    async fn script_routes_stay_gated() {
        let off = state(disabled());
        let load = r#"{"steps":[{"text":"x"}]}"#;
        for (method, target, body) in [
            ("GET", "/test/script", ""),
            ("POST", "/test/script", load),
            ("GET", "/test/script/inputs", ""),
        ] {
            let (code, out) = call(&off, method, target, Some("tok-983"), body).await;
            assert_eq!(
                (code, out["error"].as_str()),
                (403, Some("scripted_provider_disabled")),
                "{target}"
            );
        }
        assert_eq!(off.lock().await.model.kind, provider::ProviderKind::Stub);
        assert_eq!(off.lock().await.model.pending_script_steps(), 0);
        let on = state(ModelConfig::scripted(vec![]));
        for token in [None, Some("wrong")] {
            for (method, target, body) in [
                ("GET", "/test/script", ""),
                ("POST", "/test/script", load),
                ("GET", "/test/script/inputs", ""),
            ] {
                let (code, _) = call(&on, method, target, token, body).await;
                assert_eq!(code, 401, "{target} {token:?}");
            }
        }
        assert_eq!(on.lock().await.model.pending_script_steps(), 0);
        let (code, out) = call(&on, "POST", "/test/script", Some("tok-983"), load).await;
        assert_eq!(
            (code, out["pending_steps"].as_u64()),
            (200, Some(1)),
            "{out}"
        );
        let (code, out) = call(&on, "GET", "/test/script/inputs", Some("tok-983"), "").await;
        assert_eq!((code, out["rounds"].clone()), (200, json!([])));
    }

    /// #983: per-agent queues, strict mode and the recorded inputs over HTTP, with the
    /// rounds the model actually took.
    #[tokio::test]
    async fn agents_strict_mode_and_inputs_over_http() {
        let st = state(ModelConfig::scripted(vec![]));
        let post = |body: Value| {
            let st = Arc::clone(&st);
            async move {
                call(
                    &st,
                    "POST",
                    "/test/script",
                    Some("tok-983"),
                    &body.to_string(),
                )
                .await
            }
        };
        assert_eq!(
            post(json!({ "steps": [{ "text": "p1" }], "strict": true }))
                .await
                .0,
            200
        );
        let (code, out) = post(json!({
            "agent": "explorer-1", "reset": false, "steps": [{ "text": "e1" }]
        }))
        .await;
        assert_eq!(code, 200, "{out}");
        assert_eq!(out["agent_steps"]["explorer-1"], 1);
        assert_eq!(out["pending_steps"], 2);
        assert_eq!(post(json!({ "agent": "../x", "steps": [] })).await.0, 400);
        let cfg = st.lock().await.model.clone();
        let msg = |t: &str| vec![provider::ChatMsg::assistant_text(t)];
        let worker = cfg.for_script_agent("explorer-1");
        let out = provider::chat_completions(&worker, &msg("w"), &[])
            .await
            .unwrap();
        assert_eq!(out.message.content.as_deref(), Some("e1"));
        let out = provider::chat_completions(&cfg, &msg("p"), &[])
            .await
            .unwrap();
        assert_eq!(out.message.content.as_deref(), Some("p1"));
        // Strict: both ran out.
        let err = provider::chat_completions(&worker, &msg("w2"), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("explorer-1"), "{err}");
        assert!(provider::chat_completions(&cfg, &msg("p2"), &[])
            .await
            .is_err());
        let (_, status) = call(&st, "GET", "/test/script", Some("tok-983"), "").await;
        assert_eq!(status["exhausted"], json!(["explorer-1", "primary"]));
        assert_eq!(status["strict"], true);
        let (_, inputs) = call(
            &st,
            "GET",
            "/test/script/inputs?agent=explorer-1",
            Some("tok-983"),
            "",
        )
        .await;
        let rounds = inputs["rounds"].as_array().unwrap();
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0]["messages"][0]["content"], "w");
        assert_eq!(rounds[1]["messages"][0]["content"], "w2");
        let (_, all) = call(&st, "GET", "/test/script/inputs", Some("tok-983"), "").await;
        assert_eq!(all["rounds"].as_array().unwrap().len(), 4);
        assert_eq!(
            post(json!({ "steps": [], "clear_inputs": true, "strict": false }))
                .await
                .0,
            200
        );
        let (_, none) = call(&st, "GET", "/test/script/inputs", Some("tok-983"), "").await;
        assert_eq!(none["rounds"], json!([]));
        let out = provider::chat_completions(&cfg, &msg("p3"), &[])
            .await
            .unwrap();
        assert_eq!(
            out.message.content.as_deref(),
            Some("scripted provider: script complete")
        );
    }

    /// #983: each fault reaches the turn as the live provider path would deliver it.
    #[tokio::test]
    async fn faults_take_the_live_reply_path() {
        let step = |fault: Value| -> ScriptStep {
            serde_json::from_value(json!({
                "fault": fault,
                "text": "partial answer",
                "tool_calls": [{ "id": "c1", "name": "workspace_read", "arguments": { "path": "src/a.c" } }],
            }))
            .unwrap()
        };
        let cfg = ModelConfig::scripted(vec![
            step(json!({ "kind": "http", "status": 429, "body": "rate limited" })),
            step(json!({ "kind": "http" })),
            step(json!({ "kind": "timeout", "after_ms": 20 })),
            step(json!({ "kind": "truncated" })),
            step(json!({ "kind": "length" })),
            step(json!({ "kind": "malformed_args" })),
        ]);
        let msg = vec![provider::ChatMsg::assistant_text("go")];
        let err = |e: anyhow::Error| format!("{e:#}");
        let e = err(provider::chat_completions(&cfg, &msg, &[])
            .await
            .unwrap_err());
        assert!(
            e.contains("HTTP 429 Too Many Requests") && e.contains("rate limited"),
            "{e}"
        );
        let e = err(provider::chat_completions(&cfg, &msg, &[])
            .await
            .unwrap_err());
        assert!(e.contains("HTTP 500 Internal Server Error"), "{e}");
        let t0 = std::time::Instant::now();
        let e = err(provider::chat_completions(&cfg, &msg, &[])
            .await
            .unwrap_err());
        assert!(
            e.contains("timed out") && t0.elapsed() >= Duration::from_millis(20),
            "{e}"
        );
        let e = err(provider::chat_completions(&cfg, &msg, &[])
            .await
            .unwrap_err());
        assert!(e.contains("parse completions JSON"), "{e}");
        let out = provider::chat_completions(&cfg, &msg, &[]).await.unwrap();
        assert_eq!(out.finish_reason, "length");
        assert_eq!(out.message.content.as_deref(), Some("partial answer"));
        let out = provider::chat_completions(&cfg, &msg, &[]).await.unwrap();
        let args = out.message.tool_calls.unwrap()[0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(serde_json::from_str::<Value>(&args).is_err(), "{args}");
        assert!(args.starts_with("{\"path"), "{args}");
    }
}
