// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bottom bar acceptance checks 8-17: the real turn loop against a scripted model,
//! a fake control MCP that records executed tools, and a fake control surface.

use super::*;
use crate::provider::ProviderKind;
use crate::review_client::test_support::fake_surface;
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex as StdMutex;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Semaphore;

const MCP_TOOLS: &[&str] = &[
    "launch",
    "attach",
    "stop",
    "detach",
    "reset",
    "continue",
    "step",
    "step_over",
    "read_memory",
    "write_memory",
    "get_regs",
    "set_regs",
    "set_breakpoint",
    "remove_breakpoint",
    "runtime_info",
    "maps",
    "project",
    "list_targets",
    "record_test",
];

type Reply = Arc<dyn Fn(usize, &str) -> Value + Send + Sync>;

fn tool_reply(calls: &[(&str, Value)]) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            json!({
                "id": format!("c{i}"), "type": "function",
                "function": { "name": name, "arguments": args.to_string() }
            })
        })
        .collect();
    json!({ "choices": [{
        "message": { "role": "assistant", "content": null, "tool_calls": calls },
        "finish_reason": "tool_calls"
    }]})
}

fn tools(names: &[&str]) -> Value {
    let calls: Vec<(&str, Value)> = names
        .iter()
        .map(|n| match *n {
            // A live model must state a resolution with `project` (cause + ground truth).
            "project" => (*n, project_args()),
            _ => (*n, json!({})),
        })
        .collect();
    tool_reply(&calls)
}

fn project_args() -> Value {
    json!({ "resolution": { "cause": "test cause", "ground_truth": "test ground truth" } })
}

fn text_reply(text: &str) -> Value {
    json!({ "choices": [{
        "message": { "role": "assistant", "content": text },
        "finish_reason": "stop"
    }]})
}

/// Replies in order, then plain text forever.
fn script(replies: Vec<Value>) -> Reply {
    let queue = StdMutex::new(VecDeque::from(replies));
    Arc::new(move |_, _| {
        queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text_reply("done"))
    })
}

struct FakeModel {
    base: String,
    /// Each request waits for one permit before it is answered.
    permits: Arc<Semaphore>,
    requests: Arc<AtomicUsize>,
}

async fn fake_model(reply: Reply, gated: bool) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let permits = Arc::new(Semaphore::new(if gated { 0 } else { 1 << 20 }));
    let requests = Arc::new(AtomicUsize::new(0));
    let (p, n) = (Arc::clone(&permits), Arc::clone(&requests));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (p, n, reply) = (Arc::clone(&p), Arc::clone(&n), Arc::clone(&reply));
            tokio::spawn(async move {
                let Ok(raw) = read_http_message(&mut sock, 8 << 20).await else {
                    return;
                };
                let body = String::from_utf8_lossy(&raw).into_owned();
                let idx = n.fetch_add(1, Ordering::SeqCst);
                let Ok(permit) = p.acquire().await else {
                    return;
                };
                permit.forget();
                let out = reply(idx, &body).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    FakeModel {
        base,
        permits,
        requests,
    }
}

/// Control MCP stand-in: answers every tool and records the ones the agent ran.
async fn fake_mcp() -> (String, Arc<StdMutex<Vec<String>>>) {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    (fake_mcp_into(Arc::clone(&calls)).await, calls)
}

/// Same, appending executed tool names to `seen` (a timeline shared with other fakes).
async fn fake_mcp_into(seen: Arc<StdMutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let result = match req["method"].as_str() {
                        Some("tools/list") => json!({ "tools": MCP_TOOLS
                            .iter()
                            .map(|n| json!({ "name": n, "description": "", "inputSchema": { "type": "object" } }))
                            .collect::<Vec<_>>() }),
                        Some("tools/call") => {
                            let name = req["params"]["name"].as_str().unwrap_or("").to_string();
                            if name != "record_test" {
                                seen.lock().unwrap().push(name.clone());
                            }
                            let mut out = json!({ "ok": true, "tool": name });
                            // A tool that prints what it was given (#1032).
                            if let Some(echo) = req["params"]["arguments"].get("echo") {
                                out["echo"] = echo.clone();
                            }
                            out
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    if w.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

type Seen = mpsc::UnboundedReceiver<(String, String, String)>;

struct Rig {
    state: Arc<Mutex<HostState>>,
    mcp: Arc<StdMutex<Vec<String>>>,
    model: FakeModel,
    surface: Seen,
}

async fn rig(reply: Reply, gated: bool, older_control: bool) -> Rig {
    let (surface_url, surface) = fake_surface(move |_, path| match path {
        "/api/debug/interrupt" | "/api/debug/reset" | "/events/agent_state" if older_control => {
            (404, r#"{"error":"not found"}"#.into())
        }
        "/api/debug/interrupt" => (200, r#"{"ok":true,"pid":null,"was_running":false}"#.into()),
        "/api/debug/reset" => (200, r#"{"ok":true,"killed":[]}"#.into()),
        "/health" => (200, r#"{"ok":true,"host_guard":"on"}"#.into()),
        "/events/agent_state" => (204, String::new()),
        _ => (404, "{}".into()),
    })
    .await;
    let (control, mcp) = fake_mcp().await;
    let model = fake_model(reply, gated).await;
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "petard-run-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ModelConfig {
        kind: ProviderKind::OpenaiCompatible,
        label: "test".into(),
        api_key: Some("k".into()),
        key_source: crate::provider::KeySource::Env,
        base_url: model.base.clone(),
        model: "m".into(),
        fast_model: String::new(),
        reasoning_effort: String::new(),
        context_window_tokens: None,
        max_rounds: 8,
        scripted_opt_in: false,
        script_queue: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        script_log: Arc::new(std::sync::Mutex::new(Vec::new())),
        script_tools: Arc::new(std::sync::Mutex::new(Vec::new())),
        script_ctl: Default::default(),
        script_agent: None,
    };
    let mut st = HostState::new(control, std::env::temp_dir(), cfg);
    st.surface_url = surface_url;
    st.host_token = Some("tok".into());
    st.project = Some(Project {
        id: "proj-run".into(),
        name: "run".into(),
        kind: "chat".into(),
        toolchain: "none".into(),
        source: None,
        git_branch: None,
        workspace_path: dir.display().to_string(),
        mount_status: "ready".into(),
        mount_note: String::new(),
        created_at_ms: 0,
        last_opened_at_ms: 0,
    });
    Rig {
        state: Arc::new(Mutex::new(st)),
        mcp,
        model,
        surface,
    }
}

impl Rig {
    async fn start(&self, text: &str) {
        let mut st = self.state.lock().await;
        st.push_chat_msg("user", text.into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &self.state,
            text.into(),
            Some(aid)
        ));
    }

    fn executed(&self) -> Vec<String> {
        self.mcp.lock().unwrap().clone()
    }

    async fn run(&self) -> Value {
        self.state.lock().await.run_json()
    }

    async fn until(&self, what: &str, f: impl Fn(&HostState) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            {
                let st = self.state.lock().await;
                if f(&st) {
                    return st.run_json();
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn requests(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.model.requests.load(Ordering::SeqCst) < n {
            assert!(Instant::now() < deadline, "model never got request {n}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Paused with a pause id other than `after`.
    async fn paused(&self, after: Option<u64>) -> Value {
        self.until("paused", move |st| {
            st.run.pause.as_ref().is_some_and(|p| Some(p.id) != after)
        })
        .await
    }

    async fn finished(&self) -> Value {
        self.until("turn end", |st| st.turn.is_none() && !st.run.active())
            .await
    }

    /// The actions the run offers now, as `GET /run` reports them.
    async fn allowed(&self) -> Vec<&'static str> {
        let st = self.state.lock().await;
        st.run.allowed(st.run_mode())
    }

    async fn act(&self, action: &str, pause_id: Option<u64>) -> (u16, Value) {
        let turn_id = self.state.lock().await.run.turn_id.clone();
        let mut body = json!({ "action": action, "request_id": rid(), "turn_id": turn_id });
        if let Some(p) = pause_id {
            body["pause_id"] = json!(p);
        }
        handle_run_control(&self.state, &body).await
    }

    async fn mode(&self, mode: &str) {
        let (code, out) =
            handle_run_mode(&self.state, &json!({ "mode": mode, "request_id": rid() })).await;
        assert_eq!((code, out["run"]["mode"].as_str()), (200, Some(mode)));
    }

    /// Start a turn on a gated model and Pause while the first model call is in flight.
    async fn start_and_pause_mid_model(&self, text: &str) -> Value {
        self.start(text).await;
        self.requests(1).await;
        let run = self
            .until("waiting_model", |st| {
                st.run.substate == Some(run_control::Substate::WaitingModel)
            })
            .await;
        assert_eq!(run["state"], "running");
        let (code, out) = self.act("pause", None).await;
        assert_eq!(code, 200, "{out}");
        assert_eq!(
            (
                out["run"]["state"].as_str(),
                out["run"]["substate"].as_str()
            ),
            (Some("pausing"), Some("waiting_model"))
        );
        self.model.permits.add_permits(1);
        self.paused(None).await
    }

    fn drain_surface(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        while let Ok((_, path, body)) = self.surface.try_recv() {
            out.push((path, serde_json::from_str(&body).unwrap_or(Value::Null)));
        }
        out
    }
}

fn rid() -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    format!("rq-{}", N.fetch_add(1, Ordering::SeqCst))
}

/// `pause_id` is a JSON number on the wire (plan 3.3, PR-U `Option<u64>`).
fn pause_id(run: &Value) -> u64 {
    run["pause_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("pause_id must be a JSON u64: {run}"))
}

// Check 8: invalid actions answer 409 with `allowed`; bad bodies 400; the route is served.
#[tokio::test]
async fn invalid_actions_are_409_with_allowed_over_http() {
    let r = rig(script(vec![]), false, false).await;
    let (code, out) = handle_run_control(
        &r.state,
        &json!({ "action": "pause", "request_id": rid(), "turn_id": "t-9" }),
    )
    .await;
    assert_eq!(code, 409);
    assert_eq!(out["error"], "invalid_state");
    assert_eq!(out["allowed"], json!(["stop", "reset"]));
    assert_eq!(out["run"]["state"], "idle");

    let (code, out) = handle_run_control(&r.state, &json!({ "action": "pause" })).await;
    assert_eq!((code, out["error"].as_str()), (400, Some("bad_request")));
    let (code, _) = handle_run_mode(&r.state, &json!({ "mode": "warp", "request_id": "m" })).await;
    assert_eq!(code, 400);

    let (code, out) =
        handle_run_control(&r.state, &json!({ "action": "stop", "request_id": rid() })).await;
    assert_eq!((code, out["noop"].as_bool()), (200, Some(true)));

    // `/run/control` is human-only, so this is signed as the desktop app signs it (#778).
    let body = json!({ "action": "resume", "request_id": "h1", "turn_id": "t-1", "pause_id": 1 })
        .to_string();
    r.state.lock().await.human = Arc::new(crate::human_sig::Verifier::new(Some(
        &crate::human_sig::public_key_hex(&crate::human_sig::test_keys::human()),
    )));
    let (code, reply) =
        crate::human_routes_tests::send_signed(&r.state, "POST", "/run/control", &body).await;
    assert_eq!(code, 409, "{reply}");
    let snapshot = r.state.lock().await.snapshot();
    assert_eq!(snapshot["status"], "idle", "legacy status keeps its enum");
    assert_eq!(snapshot["run"]["guard"], "off");
}

#[tokio::test]
async fn run_mode_scope_default_seeds_projects_without_their_own_mode() {
    let r = rig(script(vec![]), false, false).await;
    let set = |mode: &str, scope: Value| {
        let mut body = json!({ "mode": mode, "request_id": rid() });
        if !scope.is_null() {
            body["scope"] = scope;
        }
        body
    };

    let (code, out) = handle_run_mode(&r.state, &set("mutation_gate", json!("default"))).await;
    assert_eq!(code, 200);
    assert_eq!(out["run"]["default_mode"], "mutation_gate");
    assert_eq!(
        out["run"]["mode"], "mutation_gate",
        "proj-run had no mode of its own"
    );

    let (_, out) = handle_run_mode(&r.state, &set("tool_step", json!("project"))).await;
    assert_eq!(out["run"]["mode"], "tool_step");
    assert_eq!(out["run"]["default_mode"], "mutation_gate");

    r.state.lock().await.project.as_mut().unwrap().id = "proj-new".into();
    let snapshot = r.state.lock().await.snapshot();
    assert_eq!(
        snapshot["run"]["mode"], "mutation_gate",
        "a new project starts from the default"
    );

    let (_, out) = handle_run_mode(&r.state, &set("semantic_step", Value::Null)).await;
    assert_eq!(
        out["run"]["mode"], "semantic_step",
        "no scope means project scope"
    );
    assert_eq!(out["run"]["default_mode"], "mutation_gate");

    r.state.lock().await.project.as_mut().unwrap().id = "proj-run".into();
    let snapshot = r.state.lock().await.snapshot();
    assert_eq!(
        snapshot["run"]["mode"], "tool_step",
        "explicit project modes are kept"
    );

    let (code, out) = handle_run_mode(&r.state, &set("tool_step", json!("global"))).await;
    assert_eq!((code, out["error"].as_str()), (400, Some("bad_request")));
    let (code, _) = handle_run_mode(&r.state, &set("tool_step", json!(7))).await;
    assert_eq!(code, 400);
    assert_eq!(
        r.state.lock().await.snapshot()["run"]["default_mode"],
        "mutation_gate",
        "a rejected scope changes nothing"
    );
}

#[tokio::test]
async fn status_reports_the_host_version() {
    let r = rig(script(vec![]), false, false).await;
    let snapshot = r.state.lock().await.snapshot();
    assert_eq!(snapshot["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(snapshot["run"]["default_mode"], "semantic_step");
}

#[tokio::test]
async fn run_policy_round_trips_hard_break_on_fix_loop_close() {
    let r = rig(script(vec![]), false, false).await;
    let snapshot = r.state.lock().await.snapshot();
    assert_eq!(
        snapshot["run"]["hard_break_on_fix_loop_close"], false,
        "off by default"
    );

    let id = rid();
    let body = json!({ "hard_break_on_fix_loop_close": true, "request_id": id });
    let (code, out) = handle_run_policy(&r.state, &body).await;
    assert_eq!(code, 200, "{out}");
    assert_eq!(out["run"]["hard_break_on_fix_loop_close"], true);
    assert!(r.state.lock().await.run.hard_break_on_fix_loop_close);
    let (code, replay) = handle_run_policy(&r.state, &body).await;
    assert_eq!((code, &replay), (200, &out), "same request_id replays");

    for bad in [
        json!({ "hard_break_on_fix_loop_close": false }),
        json!({ "hard_break_on_fix_loop_close": "no", "request_id": rid() }),
        json!({ "request_id": rid() }),
    ] {
        let (code, out) = handle_run_policy(&r.state, &bad).await;
        assert_eq!(
            (code, out["error"].as_str()),
            (400, Some("bad_request")),
            "{bad}"
        );
    }
    assert_eq!(
        r.state.lock().await.snapshot()["run"]["hard_break_on_fix_loop_close"],
        true,
        "a rejected body changes nothing"
    );

    let (_, out) = handle_run_policy(
        &r.state,
        &json!({ "hard_break_on_fix_loop_close": false, "request_id": rid() }),
    )
    .await;
    assert_eq!(out["run"]["hard_break_on_fix_loop_close"], false);
}

const PASSING_RS: &str = "fn main() {}\n#[test]\nfn ok() {}\n";
const HARD_BREAK_TEXT: &str = "Fix loop already closed; skipping further model rounds.";

fn has_rustc() -> bool {
    std::process::Command::new("rustc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A Rust single-file project whose model promotes `main.rs`, then runs `steps`.
async fn rust_fix_loop_rig(steps: Vec<Value>, hard_break: bool) -> Rig {
    let mut replies = vec![tool_reply(&[(
        "workspace_write",
        json!({ "path": "main.rs", "content": PASSING_RS }),
    )])];
    replies.extend(steps);
    let r = rig(script(replies), false, false).await;
    {
        let mut st = r.state.lock().await;
        st.project.as_mut().unwrap().toolchain = "rust-stable".into();
        st.run.hard_break_on_fix_loop_close = hard_break;
    }
    r
}

impl Rig {
    async fn final_text(&self) -> String {
        let st = self.state.lock().await;
        st.chat
            .iter()
            .rev()
            .find(|m| m.role == "assistant" && m.status.as_deref() == Some("final"))
            .map(|m| m.text.clone())
            .unwrap_or_default()
    }
}

#[tokio::test]
async fn closed_fix_loop_lets_the_model_finish_when_hard_break_is_off() {
    if !has_rustc() {
        return;
    }
    let r = rust_fix_loop_rig(
        vec![
            tool_reply(&[("exec_test", json!({ "kind": "test" }))]),
            tools(&["project"]),
            tool_reply(&[("workspace_read", json!({ "path": "main.rs" }))]),
            text_reply("Regression test and fix are both in."),
        ],
        false,
    )
    .await;
    r.start("fix it").await;
    r.finished().await;
    assert_eq!(r.final_text().await, "Regression test and fix are both in.");
    assert_eq!(
        r.model.requests.load(Ordering::SeqCst),
        5,
        "the model kept its remaining step after project and ended the turn itself"
    );
    assert!(r.executed().contains(&"project".to_string()));
}

#[tokio::test]
async fn hard_break_on_fix_loop_close_stops_right_after_verified_project() {
    if !has_rustc() {
        return;
    }
    let r = rust_fix_loop_rig(
        vec![
            tool_reply(&[("exec_test", json!({ "kind": "test" }))]),
            tools(&["project"]),
            tool_reply(&[("workspace_read", json!({ "path": "main.rs" }))]),
            text_reply("never reached"),
        ],
        true,
    )
    .await;
    r.start("fix it").await;
    r.finished().await;
    assert_eq!(r.final_text().await, HARD_BREAK_TEXT);
    assert_eq!(r.model.requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn hard_break_waits_for_project_after_a_passing_test() {
    if !has_rustc() {
        return;
    }
    // A mid-turn project before the test, then a passing test with no project after it.
    let r = rust_fix_loop_rig(
        vec![
            tools(&["project"]),
            tool_reply(&[("exec_test", json!({ "kind": "test" }))]),
            text_reply("Tests pass; revision is up for review."),
        ],
        true,
    )
    .await;
    r.start("fix it").await;
    r.finished().await;
    assert_ne!(r.final_text().await, HARD_BREAK_TEXT);
    assert!(r.model.requests.load(Ordering::SeqCst) >= 4);
}

#[tokio::test]
async fn passing_check_and_clippy_never_close_the_fix_loop() {
    if !has_rustc() {
        return;
    }
    let r = rust_fix_loop_rig(
        vec![
            tool_reply(&[("exec_test", json!({ "kind": "check" }))]),
            tools(&["project"]),
            text_reply("Compiles; stopping."),
        ],
        true,
    )
    .await;
    r.start("fix it").await;
    r.finished().await;
    assert_ne!(r.final_text().await, HARD_BREAK_TEXT);
    assert!(r.model.requests.load(Ordering::SeqCst) >= 4);
    let st = r.state.lock().await;
    let asst = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .unwrap();
    assert!(
        asst.tool_steps
            .iter()
            .any(|t| t.name == "exec_test" && t.status == "ok"),
        "the check really ran and passed: {:?}",
        asst.tool_steps
    );
}

// Checks 9 and 14: Pause mid model call lands at pre(first) with all calls pending;
// three Tool Steps run exactly three calls.
#[tokio::test]
async fn three_tool_steps_run_exactly_three_calls() {
    let r = rig(
        script(vec![tools(&[
            "get_regs",
            "maps",
            "read_memory",
            "runtime_info",
            "list_targets",
        ])]),
        true,
        false,
    )
    .await;
    r.mode("tool_step").await;
    let run = r.start_and_pause_mid_model("inspect").await;
    assert_eq!(run["state"], "paused");
    assert_eq!(run["pause"]["boundary"], "pre");
    assert_eq!(run["pause"]["reason"], "user");
    assert_eq!(run["pause"]["tool"], "get_regs");
    assert_eq!(run["pending_calls"], 5);
    assert_eq!(
        r.state.lock().await.status,
        HostStatus::Running,
        "legacy status while paused"
    );
    assert!(r.executed().is_empty());

    let mut id = pause_id(&run);
    for n in 1..=3 {
        let (code, out) = r.act("step", Some(id)).await;
        assert_eq!(code, 200, "{out}");
        let run = r.paused(Some(id)).await;
        assert_eq!(r.executed().len(), n, "step {n}: {:?}", r.executed());
        assert_eq!(
            (
                run["pause"]["boundary"].as_str(),
                run["pause"]["reason"].as_str()
            ),
            (Some("pre"), Some("step"))
        );
        assert_eq!(run["pending_calls"], 5 - n as u64);
        id = pause_id(&run);
    }
    assert_eq!(r.executed(), ["get_regs", "maps", "read_memory"]);
    r.model.permits.add_permits(64);
    r.act("resume", Some(id)).await;
    r.finished().await;
    assert_eq!(r.executed().len(), 5);
}

// Check 10: two clicks on one pause: one 200, one 409 stale_pause; a retried request_id
// gets the cached reply.
#[tokio::test]
async fn duplicate_pause_id_is_stale_and_request_id_is_idempotent() {
    let r = rig(script(vec![tools(&["get_regs", "maps"])]), true, false).await;
    let run = r.start_and_pause_mid_model("x").await;
    let id = pause_id(&run);
    let turn = run["turn_id"].clone();
    let body =
        |rq: &str| json!({ "action": "resume", "request_id": rq, "turn_id": turn, "pause_id": id });
    let (a, b) = (body("dup-a"), body("dup-b"));
    let (ra, rb) = tokio::join!(
        handle_run_control(&r.state, &a),
        handle_run_control(&r.state, &b)
    );
    let mut codes = [ra.0, rb.0];
    codes.sort();
    assert_eq!(codes, [200, 409]);
    let (winner, ok, stale) = if ra.0 == 200 {
        ("dup-a", ra, rb)
    } else {
        ("dup-b", rb, ra)
    };
    assert_eq!(stale.1["error"], "stale_pause");
    let again = handle_run_control(&r.state, &body(winner)).await;
    assert_eq!(again, ok, "retried request_id returns the cached 200");
    r.model.permits.add_permits(64);
    r.finished().await;
}

// Check 11: Semantic Step runs four reads and a continue as one step, holding at post(continue).
#[tokio::test]
async fn semantic_step_runs_to_post_checkpoint() {
    let r = rig(
        script(vec![tools(&[
            "read_memory",
            "get_regs",
            "maps",
            "runtime_info",
            "continue",
            "get_regs",
        ])]),
        true,
        false,
    )
    .await;
    let run = r.start_and_pause_mid_model("x").await;
    assert_eq!(run["mode"], "semantic_step");
    let id = pause_id(&run);
    r.act("step", Some(id)).await;
    let run = r.paused(Some(id)).await;
    assert_eq!(
        (
            run["pause"]["boundary"].as_str(),
            run["pause"]["tool"].as_str(),
            run["pause"]["reason"].as_str()
        ),
        (Some("post"), Some("continue"), Some("step"))
    );
    assert_eq!(
        r.executed(),
        [
            "read_memory",
            "get_regs",
            "maps",
            "runtime_info",
            "continue"
        ]
    );
    r.model.permits.add_permits(64);
    r.act("resume", Some(pause_id(&run))).await;
    r.finished().await;
}

// Check 12: Mutation Gate holds every intrusive call at pre, never exec_build or project,
// runs zero intrusive calls without a gate event, and refuses Fast-Forward.
#[tokio::test]
async fn mutation_gate_holds_every_intrusive_call() {
    let mut r = rig(
        script(vec![tool_reply(&[
            ("read_memory", json!({})),
            ("write_memory", json!({ "addr": 1, "bytes": "00" })),
            ("set_breakpoint", json!({ "addr": 2 })),
            ("exec_build", json!({})),
            ("launch", json!({ "binary": "/bin/x" })),
            ("project", project_args()),
            (
                "workspace_write",
                json!({ "path": "a.c", "content": "int x;" }),
            ),
        ])]),
        false,
        false,
    )
    .await;
    r.mode("mutation_gate").await;
    r.start("fix").await;
    let mut gated = Vec::new();
    let mut last: Option<u64> = None;
    loop {
        let after = last;
        let run = r
            .until("gate or end", move |st| {
                st.run.pause.as_ref().is_some_and(|p| Some(p.id) != after)
                    || (st.turn.is_none() && !st.run.active())
            })
            .await;
        if run["state"] != "paused" {
            break;
        }
        assert_eq!(run["pause"]["reason"], "mutation_gate", "{run}");
        assert_eq!(run["pause"]["boundary"], "pre");
        assert_eq!(run["pause"]["intrusive"], true);
        let id = pause_id(&run);
        if gated.is_empty() {
            let (code, out) = r.act("fast_forward", Some(id)).await;
            assert_eq!((code, out["error"].as_str()), (409, Some("invalid_state")));
            assert!(!out["allowed"]
                .as_array()
                .unwrap()
                .contains(&json!("fast_forward")));
        }
        let tool = run["pause"]["tool"].as_str().unwrap().to_string();
        assert!(!r.executed().contains(&tool) || tool == "workspace_write");
        gated.push(tool);
        let (code, out) = r.act("resume", Some(id)).await;
        assert_eq!(code, 200, "{out}");
        last = Some(id);
    }
    assert_eq!(
        gated,
        [
            "write_memory",
            "set_breakpoint",
            "launch",
            "workspace_write"
        ]
    );
    let executed = r.executed();
    for t in [
        "read_memory",
        "write_memory",
        "set_breakpoint",
        "launch",
        "project",
    ] {
        assert!(
            executed.contains(&t.to_string()),
            "{t} missing from {executed:?}"
        );
    }
    let st = r.state.lock().await;
    assert_eq!(st.run.ungated_intrusive, 0);
    // The fake project reply is `{ok:true}` with no revision, so it does not propose.
    assert!(!st.run.proposed);
    assert_eq!(st.run_json()["state"], "idle");
    drop(st);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut approvals = 0;
    let mut seqs = Vec::new();
    while approvals < 4 {
        for (path, body) in r.drain_surface() {
            if path == "/events/agent_state" {
                seqs.push(body["run"]["seq"].as_u64().unwrap());
                if body["gate"]["decision"] == "approved" {
                    approvals += 1;
                    assert_eq!(body["gate"]["actor"], "human");
                    assert!(body["gate"]["pause_id"].is_u64(), "{body}");
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "only {approvals} approvals pushed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "agent_state out of order: {seqs:?}"
    );
}

/// #982: Deny refuses the held call, keeps the turn going, and hands the agent the
/// person's note as that call's result. The audit event says who and why.
#[tokio::test]
async fn deny_skips_the_held_call_and_the_agent_gets_the_note() {
    let bodies = Arc::new(StdMutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&bodies);
    let first = tool_reply(&[
        ("write_memory", json!({ "addr": 1, "bytes": "00" })),
        ("read_memory", json!({})),
    ]);
    let reply: Reply = Arc::new(move |idx, body| {
        seen.lock().unwrap().push(body.to_string());
        if idx == 0 {
            first.clone()
        } else {
            text_reply("done")
        }
    });
    let mut r = rig(reply, false, false).await;
    r.mode("mutation_gate").await;
    r.start("fix").await;
    let run = r.paused(None).await;
    assert_eq!(run["pause"]["tool"], "write_memory", "{run}");
    let allowed = r.allowed().await;
    assert!(allowed.contains(&"deny"), "{allowed:?} {run}");
    let id = pause_id(&run);
    let turn_id = r.state.lock().await.run.turn_id.clone();
    let (code, out) = handle_run_control(
        &r.state,
        &json!({ "action": "deny", "request_id": rid(), "turn_id": turn_id,
                 "pause_id": id, "note": "Not that address; read it first." }),
    )
    .await;
    assert_eq!(code, 200, "{out}");
    r.finished().await;
    let executed = r.executed();
    assert!(
        !executed.contains(&"write_memory".to_string()),
        "{executed:?}"
    );
    assert!(
        executed.contains(&"read_memory".to_string()),
        "the turn went on"
    );
    let bodies = bodies.lock().unwrap().clone();
    assert!(bodies.len() >= 2, "the agent got a next round");
    let next = &bodies[1];
    assert!(next.contains("denied_by_human"), "{next}");
    assert!(next.contains("Not that address; read it first."), "{next}");
    let st = r.state.lock().await;
    let step = st
        .chat
        .iter()
        .flat_map(|m| &m.tool_steps)
        .find(|s| s.name == "write_memory")
        .unwrap();
    assert_eq!(step.status, "skipped");
    assert!(step
        .output_preview
        .as_deref()
        .is_some_and(|p| p.contains("Not that address")));
    drop(st);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let denied = r.drain_surface().into_iter().find_map(|(path, body)| {
            (path == "/events/agent_state" && body["gate"]["decision"] == "denied").then_some(body)
        });
        if let Some(body) = denied {
            assert_eq!(body["gate"]["actor"], "human");
            assert_eq!(body["gate"]["note"], "Not that address; read it first.");
            break;
        }
        assert!(Instant::now() < deadline, "no denied gate event");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// #982: Deny needs a held pre-call gate and its pause id; nothing else can be denied.
#[tokio::test]
async fn deny_without_a_held_call_is_refused() {
    let r = rig(
        script(vec![tools(&["read_memory", "continue"])]),
        true,
        false,
    )
    .await;
    let (code, out) = handle_run_control(
        &r.state,
        &json!({ "action": "deny", "request_id": rid(), "turn_id": "t" }),
    )
    .await;
    assert_eq!(code, 400, "pause_id is required: {out}");
    // Paused after a call ran (post boundary): no call is held, so nothing to deny.
    let run = r.start_and_pause_mid_model("look").await;
    let id = pause_id(&run);
    r.act("step", Some(id)).await;
    let run = r.paused(Some(id)).await;
    assert_eq!(run["pause"]["boundary"], "post", "{run}");
    let allowed = r.allowed().await;
    assert!(!allowed.contains(&"deny"), "{allowed:?} {run}");
    let (code, out) = r.act("deny", Some(pause_id(&run))).await;
    assert_eq!(
        (code, out["error"].as_str()),
        (409, Some("invalid_state")),
        "{out}"
    );
    assert!(!r
        .state
        .lock()
        .await
        .run
        .released
        .values()
        .any(|o| matches!(o, crate::run_control::Released::Deny(_))));
    r.model.permits.add_permits(64);
    r.act("resume", Some(pause_id(&run))).await;
    r.finished().await;
}

/// #982: a long tool result keeps its full, scrubbed text for "Show full output", read
/// only through the open project's chat; a workspace edit carries its structured edit.
#[tokio::test]
async fn long_outputs_are_kept_for_the_open_project_only() {
    let r = rig(
        script(vec![tool_reply(&[(
            "workspace_write",
            json!({ "path": "a.c", "content": "int x;\n" }),
        )])]),
        false,
        false,
    )
    .await;
    r.start("write").await;
    r.finished().await;
    let mut st = r.state.lock().await;
    let step = st
        .chat
        .iter()
        .flat_map(|m| &m.tool_steps)
        .find(|s| s.name == "workspace_write")
        .unwrap()
        .clone();
    assert_eq!(step.edit.as_ref().unwrap()["path"], "a.c", "{step:?}");
    assert_eq!(step.edit.as_ref().unwrap()["new"], "int x;\n");
    // Plant a long result on a step, as a tool would, and read it back.
    let long = json!({ "stdout": "y\n".repeat(2000), "token": "sekret-value" });
    let text = tool_output::full_text(&long);
    let id = st.tool_outputs.insert("proj-run", "t", text);
    let msg = st
        .chat
        .iter_mut()
        .rev()
        .find(|m| !m.tool_steps.is_empty())
        .unwrap();
    msg.tool_steps[0].output_ref = Some(id.clone());
    let (code, out) = tool_output_reply(&st, &id);
    assert_eq!(code, 200, "{out}");
    let shown = out["text"].as_str().unwrap();
    assert!(shown.contains("stdout:\n  y\n"));
    assert!(!shown.contains("sekret-value"), "{shown}");
    assert_eq!(tool_output_reply(&st, "out-999").0, 404);
    // Another project's chat cannot read it.
    st.project.as_mut().unwrap().id = "proj-other".into();
    assert_eq!(tool_output_reply(&st, &id).0, 404);
}

/// #1032: a call whose arguments and result hold secrets shows them redacted in its
/// step's previews, live and in the saved `chat.json`; a plain call's previews are as
/// before.
#[tokio::test]
async fn step_previews_hide_secrets_live_and_in_the_saved_chat() {
    // Built at run time, so no line of this file looks like a real credential.
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let aws = format!("AK{}{}", "IA", "Q7XM2RV9TB4KD8WF");
    let bearer = "eY7mQ2xR9tB4kD8wF3hS6jN1pV5yC0gA".to_string();
    let pem_line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7".to_string();
    let secret = json!({
        "cmd": format!("git clone https://x:{pat}@github.com/a/b"),
        "env": { "AWS_ACCESS_KEY_ID": aws },
        "header": format!("Authorization: Bearer {bearer}"),
        "key": format!("-----BEGIN {k}-----\n{pem_line}\n-----END {k}-----", k = "PRIVATE KEY"),
    });
    let r = rig(
        script(vec![tool_reply(&[
            ("runtime_info", json!({ "echo": secret.clone() })),
            ("maps", json!({ "pid": 36, "filter": "libc" })),
        ])]),
        false,
        false,
    )
    .await;
    r.start("inspect").await;
    r.finished().await;
    let mut st = r.state.lock().await;
    let steps: Vec<ChatToolStep> = st.chat.iter().flat_map(|m| m.tool_steps.clone()).collect();
    let leak = |text: &str| -> Option<String> {
        [&pat, &aws, &bearer, &pem_line]
            .into_iter()
            .find(|s| text.contains(s.as_str()))
            .cloned()
    };
    let echo = steps.iter().find(|s| s.name == "runtime_info").unwrap();
    for p in [&echo.args_preview, &echo.output_preview] {
        let p = p.as_deref().unwrap();
        assert_eq!(leak(p), None, "{p}");
        assert!(p.contains("[redacted]"), "{p}");
    }
    let plain = steps.iter().find(|s| s.name == "maps").unwrap();
    assert_eq!(
        plain.args_preview.as_deref(),
        Some(r#"{"filter":"libc","pid":36}"#)
    );
    assert_eq!(
        plain.output_preview.as_deref(),
        Some(r#"{"ok":true,"tool":"maps"}"#)
    );
    st.persist_active_chat();
    let dir = std::path::PathBuf::from(&st.project.as_ref().unwrap().workspace_path);
    let saved = std::fs::read_to_string(dir.join(".petard").join("chat.json")).unwrap();
    assert!(saved.contains("runtime_info"), "the chat was saved");
    assert_eq!(leak(&saved), None, "chat.json");
}

/// #1001: a chat saved by an earlier host process names that process's output ids. This
/// process never hands out the same ids, so an old step gets 404, never a newer call's
/// output.
#[tokio::test]
async fn output_ids_are_not_reused_after_a_host_restart() {
    let state = crate::tests::test_state("http://127.0.0.1:1");
    let mut st = state.lock().await;
    let dir = std::env::temp_dir().join(format!("petard-restart-ids-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    st.project = Some(crate::tests::project("proj-a", &dir));
    // What the earlier process kept, its first id, as `chat.json` keeps it.
    let earlier = {
        let mut store = crate::tool_output::Store::default();
        store.insert("proj-a", "t-1", "the old call's output".into())
    };
    st.push_chat_msg("assistant", "old turn".into(), None, None);
    let mut old = crate::ChatToolStep {
        id: "old-call".into(),
        round: 0,
        name: "exec_build".into(),
        status: "error".into(),
        op_id: None,
        duration_ms: None,
        args_preview: None,
        output_preview: Some("build failed".into()),
        extra_content: None,
        edit: None,
        output_ref: Some(earlier.clone()),
    };
    st.chat.last_mut().unwrap().tool_steps.push(old.clone());
    let mut ids = std::collections::HashSet::new();
    for _ in 0..50 {
        ids.insert(
            st.tool_outputs
                .insert("proj-a", "t-1", "A NEWER CALL".into()),
        );
    }
    assert_eq!(ids.len(), 50);
    assert!(!ids.contains(&earlier), "{earlier} handed out again");
    assert_eq!(tool_output_reply(&st, &earlier).0, 404);
    // The pre-#1001 form too.
    old.output_ref = Some("out-1".into());
    st.chat.last_mut().unwrap().tool_steps.push(old);
    assert_eq!(tool_output_reply(&st, "out-1").0, 404);
    let _ = std::fs::remove_dir_all(&dir);
}

// Check 13: Stop during a model call that would sleep for 30 s reaches idle in under 1 s,
// and no tool from that round ever runs.
#[tokio::test]
async fn stop_mid_model_call_is_fast_and_runs_nothing() {
    let mut r = rig(script(vec![tools(&["write_memory"])]), true, false).await;
    r.start("x").await;
    r.requests(1).await;
    r.until("waiting_model", |st| {
        st.run.substate == Some(run_control::Substate::WaitingModel)
    })
    .await;
    let t0 = Instant::now();
    let (code, out) = r.act("stop", None).await;
    let took = t0.elapsed();
    assert_eq!(code, 200, "{out}");
    assert!(took < Duration::from_secs(1), "stop took {took:?}");
    assert_eq!(out["run"]["state"], "idle");
    assert_eq!(out["noop"], false);
    {
        let st = r.state.lock().await;
        assert_eq!(st.status, HostStatus::Idle);
        assert!(st.turn.is_none());
    }
    r.model.permits.add_permits(64);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(r.executed().is_empty(), "{:?}", r.executed());
    let calls = r.drain_surface();
    let interrupt = calls
        .iter()
        .find(|(p, _)| p == "/api/debug/interrupt")
        .expect("stop keep interrupts");
    assert_eq!(interrupt.1["reason"], "stop");
    assert!(
        !calls.iter().any(|(p, _)| p == "/api/debug/reset"),
        "keep never kills"
    );
}

// Stop kill / Reset: control reset with the right reason; Reset zeroes the meter and never
// re-runs; an older control (404) still ends the turn.
#[tokio::test]
async fn stop_kill_and_reset_use_control_reset_and_tolerate_old_control() {
    for older in [false, true] {
        let mut r = rig(script(vec![tools(&["launch"])]), false, older).await;
        r.start("x").await;
        r.finished().await;
        assert_eq!(r.run().await["live_targets"], 1);
        let (code, out) = handle_run_control(
            &r.state,
            &json!({ "action": "stop", "request_id": rid(), "options": { "target": "kill" } }),
        )
        .await;
        assert_eq!(code, 200, "{out}");
        assert_eq!(out["run"]["live_targets"], if older { 1 } else { 0 });

        r.state.lock().await.debugger.attached = true;
        let before = r.model.requests.load(Ordering::SeqCst);
        let used = r.run().await["rounds"]["used"].as_u64().unwrap();
        assert!(used > 0);
        let (code, out) =
            handle_run_control(&r.state, &json!({ "action": "reset", "request_id": rid() })).await;
        assert_eq!(code, 200, "{out}");
        assert_eq!(out["run"]["state"], "idle");
        assert_eq!(out["run"]["rounds"]["used"], 0);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            r.model.requests.load(Ordering::SeqCst),
            before,
            "reset never re-runs"
        );
        assert!(r.state.lock().await.turn.is_none());

        let resets: Vec<Value> = r
            .drain_surface()
            .into_iter()
            .filter(|(p, _)| p == "/api/debug/reset")
            .map(|(_, b)| b["reason"].clone())
            .collect();
        assert_eq!(resets, [json!("stop"), json!("reset")], "older={older}");
    }
}

// Check 15a: approve while paused ends the turn without running the held call.
#[tokio::test]
async fn approve_while_paused_ends_turn() {
    let r = rig(
        script(vec![tools(&["write_memory", "set_regs"])]),
        true,
        false,
    )
    .await;
    r.start_and_pause_mid_model("x").await;
    r.model.permits.add_permits(64);
    let (code, out) =
        handle_review_feedback(&r.state, &json!({ "decision": "approve", "revision": 3 })).await;
    assert_eq!((code, out["action"].as_str()), (200, Some("end_turn")));
    let run = r.finished().await;
    assert_eq!(run["state"], "idle");
    assert!(r.executed().is_empty(), "{:?}", r.executed());
    let st = r.state.lock().await;
    assert_eq!(st.status, HostStatus::Idle);
    assert!(st
        .chat
        .iter()
        .any(|m| m.text.contains("Human approved rev 3")));
}

// Check 15b: reject while paused queues; the next model round drains it.
#[tokio::test]
async fn reject_while_paused_queues() {
    let r = rig(script(vec![tools(&["get_regs"])]), true, false).await;
    let run = r.start_and_pause_mid_model("x").await;
    let (code, out) = handle_review_feedback(
        &r.state,
        &json!({ "decision": "reject", "revision": 2, "note": "guard NULL" }),
    )
    .await;
    assert_eq!(
        (code, out["action"].as_str()),
        (200, Some("inject_next_round"))
    );
    let now = r.run().await;
    assert_eq!(
        now["state"], "paused",
        "a rejection does not release the pause"
    );
    assert_eq!(now["review"]["queued_rejections"], 1);
    assert_eq!(
        now["review"]["status"], "needs_revision",
        "plan 3.3 wording"
    );
    r.model.permits.add_permits(64);
    r.act("resume", Some(pause_id(&run))).await;
    r.finished().await;
    assert_eq!(r.run().await["review"]["queued_rejections"], 0);
}

// Check 15c: a revision turn started by a rejection inherits Mutation Gate.
#[tokio::test]
async fn revision_turn_inherits_mutation_gate() {
    let reply: Reply = Arc::new(|_, body| {
        if body.contains("Rejected rev") && !body.contains("\"role\":\"tool\"") {
            tools(&["write_memory"])
        } else {
            text_reply("done")
        }
    });
    let r = rig(reply, false, false).await;
    r.mode("mutation_gate").await;
    r.start("look").await;
    r.finished().await;
    let (_, out) = handle_review_feedback(
        &r.state,
        &json!({ "decision": "reject", "revision": 1, "note": "redo" }),
    )
    .await;
    assert_eq!(out["action"], "start_revision_turn");
    let run = r.paused(None).await;
    assert_eq!(run["mode"], "mutation_gate");
    assert_eq!(run["pause"]["reason"], "mutation_gate");
    assert_eq!(run["pause"]["tool"], "write_memory");
    assert!(r.executed().is_empty());
    r.act("stop", None).await;
}

// Check 16: Fast-Forward runs to the proposal and holds at post(project).
#[tokio::test]
async fn fast_forward_holds_at_post_project() {
    let r = rig(
        script(vec![tools(&["get_regs", "project", "continue"])]),
        true,
        false,
    )
    .await;
    let run = r.start_and_pause_mid_model("x").await;
    let id = pause_id(&run);
    let (code, out) = r.act("fast_forward", Some(id)).await;
    assert_eq!(code, 200, "{out}");
    let run = r.paused(Some(id)).await;
    assert_eq!(
        (
            run["pause"]["reason"].as_str(),
            run["pause"]["boundary"].as_str(),
            run["pause"]["tool"].as_str()
        ),
        (Some("proposal"), Some("post"), Some("project"))
    );
    assert_eq!(r.executed(), ["get_regs", "project"]);
    r.act("stop", None).await;
    assert_eq!(
        r.executed(),
        ["get_regs", "project"],
        "held turn never continues"
    );
}

// A live proof (`write_memory`) followed by rounds that give the host nothing to run
// itself (the agent builds with `terminal`, not `exec_build`) used to hit the post-proof
// round cap on every burst without calling the model: the turn spun forever, appending a
// continue nudge each time, until the host ran out of memory.
#[tokio::test]
async fn post_proof_cap_without_a_host_local_step_lets_the_model_finish() {
    // The rig's budget is 8 rounds: the cap lands in the second burst, past the budget,
    // where the close-loop nudge rounds no longer run.
    // Six different reads: real investigation, not a repeat loop the stall detector stops.
    let mut steps: Vec<Value> = [
        "get_regs",
        "maps",
        "backtrace",
        "list_threads",
        "runtime_info",
        "hit_summary",
    ]
    .iter()
    .map(|t| tools(&[t]))
    .collect();
    steps.push(tools(&["write_memory"]));
    steps.extend((0..4).map(|_| tools(&["read_memory"])));
    steps.push(text_reply("fixed and tested"));
    let r = rig(script(steps), false, false).await;
    r.start("prove then fix").await;
    let run = r.finished().await;
    // Every scripted reply was requested (the model kept driving after the cap), and the
    // turn stayed well inside the hard round ceiling.
    let requests = r.model.requests.load(Ordering::SeqCst);
    assert!(
        (12..=20).contains(&requests),
        "{requests} requests; run: {run}"
    );
    assert_eq!(run["rounds"]["host_local"], 0);
    let executed = r.executed();
    assert_eq!(executed.len(), 11, "{executed:?}");
    assert_eq!(executed[6], "write_memory");
}

// Check 17: the round meter tracks model rounds live and matches what finish_turn records.
#[tokio::test]
async fn round_meter_matches_model_rounds() {
    let r = rig(
        script(vec![
            tools(&["get_regs"]),
            tools(&["maps"]),
            text_reply("done"),
        ]),
        true,
        false,
    )
    .await;
    r.start("x").await;
    r.requests(1).await;
    let live = r.until("first round", |st| st.run.rounds.used == 1).await;
    assert_eq!(live["rounds"]["final"], false);
    assert_eq!(live["rounds"]["budget"], 8);
    assert_eq!(live["last_instruction_preview"], "x");
    r.model.permits.add_permits(64);
    let run = r.finished().await;
    let st = r.state.lock().await;
    assert_eq!(run["rounds"]["used"], st.last_model_rounds);
    assert!(st.last_model_rounds >= 3);
    assert_eq!(run["rounds"]["budget"], st.model.max_rounds);
    assert_eq!(run["rounds"]["final"], true);
    assert_eq!(
        run["rounds"]["nudge"],
        st.last_model_rounds.saturating_sub(st.model.max_rounds)
    );
    assert_eq!(run["rounds"]["host_local"], st.host_local_mechanical_ops);
    assert_eq!(run["guard"], "on", "mirrored from control /health");
}

/// Control surface that records each `run_gate` into `timeline` only after `gate_delay`,
/// then answers. `None` never answers a gate push (a wedged control).
async fn slow_gate_surface(
    timeline: Arc<StdMutex<Vec<String>>>,
    gate_delay: Option<Duration>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let timeline = Arc::clone(&timeline);
            tokio::spawn(async move {
                let Ok(raw) = read_http_message(&mut sock, 1 << 20).await else {
                    return;
                };
                let text = String::from_utf8_lossy(&raw).into_owned();
                let body: Value = text
                    .split_once("\r\n\r\n")
                    .and_then(|(_, b)| serde_json::from_str(b).ok())
                    .unwrap_or(Value::Null);
                let reply = if text.starts_with("GET /health") {
                    r#"{"ok":true,"host_guard":"on"}"#
                } else {
                    ""
                };
                if let Some(gate) = body.get("gate").filter(|g| g.is_object()) {
                    let Some(delay) = gate_delay else {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    };
                    tokio::time::sleep(delay).await;
                    timeline.lock().unwrap().push(format!(
                        "gate:{}:{}",
                        gate["decision"].as_str().unwrap_or("?"),
                        gate["tool"].as_str().unwrap_or("?")
                    ));
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    base
}

/// Mutation Gate on `write_memory` then `launch`, releasing each hold with Play. Returns
/// the timeline and how long each release took to reach the tool call.
async fn gate_order_run(gate_delay: Option<Duration>) -> (Vec<String>, Vec<Duration>) {
    let r = rig(
        script(vec![tool_reply(&[
            ("write_memory", json!({ "addr": 1, "bytes": "00" })),
            ("launch", json!({ "binary": "/bin/x" })),
        ])]),
        false,
        false,
    )
    .await;
    let timeline = Arc::new(StdMutex::new(Vec::new()));
    {
        let mut st = r.state.lock().await;
        st.surface_url = slow_gate_surface(Arc::clone(&timeline), gate_delay).await;
        st.control = fake_mcp_into(Arc::clone(&timeline)).await;
    }
    r.mode("mutation_gate").await;
    r.start("fix").await;
    let mut waits = Vec::new();
    let mut last = None;
    loop {
        let after = last;
        let run = r
            .until("gate or end", move |st| {
                st.run.pause.as_ref().is_some_and(|p| Some(p.id) != after)
                    || (st.turn.is_none() && !st.run.active())
            })
            .await;
        if run["state"] != "paused" {
            break;
        }
        let id = pause_id(&run);
        let tool = run["pause"]["tool"].as_str().unwrap().to_string();
        let ran_before = timeline
            .lock()
            .unwrap()
            .iter()
            .filter(|t| **t == tool)
            .count();
        let t0 = Instant::now();
        let (code, out) = r.act("resume", Some(id)).await;
        assert_eq!(code, 200, "{out}");
        while timeline
            .lock()
            .unwrap()
            .iter()
            .filter(|t| **t == tool)
            .count()
            == ran_before
        {
            assert!(t0.elapsed() < Duration::from_secs(5), "{tool} never ran");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        waits.push(t0.elapsed());
        last = Some(id);
    }
    let out = timeline.lock().unwrap().clone();
    (out, waits)
}

// Bug 3 (live acceptance check 19): the approval is recorded by control before the call it
// releases reaches control, even when control is slow to record it.
#[tokio::test]
async fn run_gate_is_recorded_before_the_released_call() {
    let (timeline, _) = gate_order_run(Some(Duration::from_millis(150))).await;
    for tool in ["write_memory", "launch"] {
        let gate = timeline
            .iter()
            .position(|t| *t == format!("gate:approved:{tool}"))
            .unwrap_or_else(|| panic!("no run_gate for {tool}: {timeline:?}"));
        let call = timeline
            .iter()
            .position(|t| t == tool)
            .unwrap_or_else(|| panic!("{tool} never ran: {timeline:?}"));
        assert!(gate < call, "{tool} ran before its run_gate: {timeline:?}");
    }
}

// The wait is bounded: a control that never answers costs at most GATE_ACK_TIMEOUT.
#[tokio::test]
async fn wedged_control_delays_a_released_call_by_at_most_the_ack_timeout() {
    let (timeline, waits) = gate_order_run(None).await;
    assert!(
        timeline.contains(&"write_memory".to_string()),
        "{timeline:?}"
    );
    assert!(timeline.contains(&"launch".to_string()), "{timeline:?}");
    for w in waits {
        assert!(
            w >= crate::turn::GATE_ACK_TIMEOUT && w < crate::turn::GATE_ACK_TIMEOUT * 2,
            "released call waited {w:?}"
        );
    }
}

// Bug 4: the host starts before control's surface listens; `run.guard` still turns "on"
// once `/health` answers, without waiting for a turn.
#[tokio::test]
async fn guard_refresh_retries_until_control_listens() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let cfg = ModelConfig {
        kind: ProviderKind::OpenaiCompatible,
        label: "test".into(),
        api_key: None,
        key_source: crate::provider::KeySource::None,
        base_url: String::new(),
        model: "m".into(),
        fast_model: String::new(),
        reasoning_effort: String::new(),
        context_window_tokens: None,
        max_rounds: 8,
        scripted_opt_in: false,
        script_queue: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        script_log: Arc::new(std::sync::Mutex::new(Vec::new())),
        script_tools: Arc::new(std::sync::Mutex::new(Vec::new())),
        script_ctl: Default::default(),
        script_agent: None,
    };
    let state = Arc::new(Mutex::new(HostState::new(
        "127.0.0.1:1".into(),
        std::env::temp_dir(),
        cfg,
    )));
    spawn_guard_refresh(&state, format!("http://{addr}"));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(state.lock().await.run.guard, "off", "control not up yet");
    let late = TcpListener::bind(addr).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = late.accept().await {
            let _ = read_http_message(&mut sock, 1 << 16).await;
            let body = r#"{"ok":true,"host_guard":"on"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.lock().await.run.guard != "on" {
        assert!(Instant::now() < deadline, "guard never refreshed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Spawn a mock control HTTP surface that serves `/api/memory/read`, `/api/memory/maps`,
/// `/api/memory/targets`, `/api/constraints`, and `/events/agent_state`.
async fn mock_memory_surface<F>(handler: F) -> String
where
    F: Fn(&str, &str) -> (u16, Value) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let raw = read_http_message(&mut sock, 1 << 20)
                    .await
                    .unwrap_or_default();
                if raw.is_empty() {
                    return;
                }
                let Ok((method, path, query, _)) = parse_http_request(&raw) else {
                    return;
                };
                let full_path = if query.is_empty() {
                    path
                } else {
                    format!("{path}?{query}")
                };
                let (status, body) = h(&method, &full_path);
                let _ = write_json(&mut sock, status, &body).await;
            });
        }
    });
    format!("http://{addr}")
}

/// Mock MCP TCP server that records full `tools/call` params (including `_meta`) in order.
async fn recording_mcp() -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let recorded: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        while let Ok((sock, _)) = listener.accept().await {
            let rec = Arc::clone(&rec);
            tokio::spawn(async move {
                let (rd, mut wr) = sock.into_split();
                let mut lines = BufReader::new(rd).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = msg.get("id").cloned();
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let Some(id) = id else {
                        continue;
                    };
                    let result = match method {
                        "initialize" => json!({ "protocolVersion": "2024-11-05" }),
                        "tools/list" => json!({
                            "tools": [
                                { "name": "read_memory", "description": "read", "inputSchema": { "type": "object", "properties": {} } },
                                { "name": "write_memory", "description": "write", "inputSchema": { "type": "object", "properties": {} } },
                                { "name": "project", "description": "project", "inputSchema": { "type": "object", "properties": {} } }
                            ]
                        }),
                        "tools/call" => {
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            let name = params
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            rec.lock().unwrap().push(params);
                            match name.as_str() {
                                "read_memory" => json!({ "op_id": 1, "bytes_hex": "deadbeef" }),
                                "write_memory" => json!({ "op_id": 2, "written": 4 }),
                                "project" => json!({ "revision": 1, "ok": true }),
                                _ => json!({ "ok": true }),
                            }
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    if wr.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (addr, recorded)
}

#[tokio::test]
async fn m1_4_memory_preview_populates_before_region_perms_and_guard_hits() {
    let base = mock_memory_surface(|_, path| {
        if path.starts_with("/api/memory/read") {
            (
                200,
                json!({
                    "target_id": "pid:4242",
                    "addr": 0x401000u64,
                    "bytes_hex": "deadbeef",
                    "holes": []
                }),
            )
        } else if path.starts_with("/api/memory/maps") {
            (
                200,
                json!({
                    "regions": [{
                        "start": 0x401000u64,
                        "end": 0x402000u64,
                        "perms": "rw-p",
                        "path": "[heap]",
                        "group": "heap"
                    }]
                }),
            )
        } else if path.starts_with("/api/constraints") {
            (
                200,
                json!({
                    "hash": "h1",
                    "constraints": [
                        {
                            "id": "contract:guard-hit",
                            "key": "guard-hit",
                            "kind": "contract",
                            "text": "Do not overwrite magic header",
                            "author": "human",
                            "active": true,
                            "memory": { "target_id": "pid:4242", "addr": 0x401000u64, "len": 16 }
                        },
                        {
                            "id": "contract:guard-miss",
                            "key": "guard-miss",
                            "kind": "contract",
                            "text": "Elsewhere",
                            "author": "human",
                            "active": true,
                            "memory": { "target_id": "pid:4242", "addr": 0x500000u64, "len": 16 }
                        }
                    ]
                }),
            )
        } else {
            (200, json!({ "ok": true }))
        }
    })
    .await;

    let preview = review_client::fetch_memory_preview(
        &base,
        Some(4242),
        &json!({ "addr": "0x401000", "data": "cafebabe" }),
    )
    .await;
    assert_eq!(preview.target, "pid:4242");
    assert_eq!(preview.addr, 0x401000);
    assert_eq!(preview.addr_hex, "0x401000");
    assert_eq!(preview.len, 4);
    assert_eq!(preview.proposed_hex, "cafebabe");
    assert_eq!(preview.before_hex.as_deref(), Some("deadbeef"));
    assert_eq!(preview.before_error, None);
    assert_eq!(preview.truncated, None);
    assert_eq!(preview.region.as_deref(), Some("[heap]"));
    assert_eq!(preview.perms.as_deref(), Some("rw-p"));
    assert_eq!(preview.guard_hits, vec!["contract:guard-hit".to_string()]);
}

#[tokio::test]
async fn m1_4_memory_preview_is_fault_safe_on_409_holes_closed_port_and_truncation() {
    // 1. 409 running
    let base_409 = mock_memory_surface(|_, path| {
        if path.starts_with("/api/memory/read") {
            (
                409,
                json!({ "error": "target_running", "reason": "running" }),
            )
        } else {
            (404, json!({ "error": "not_found" }))
        }
    })
    .await;
    let p409 = review_client::fetch_memory_preview(
        &base_409,
        Some(7),
        &json!({ "addr": 4096, "data": "9090" }),
    )
    .await;
    assert_eq!(p409.proposed_hex, "9090");
    assert_eq!(p409.before_hex, None);
    assert_eq!(p409.before_error.as_deref(), Some("running"));

    // 2. Full unmapped hole
    let base_hole = mock_memory_surface(|_, path| {
        if path.starts_with("/api/memory/read") {
            (
                200,
                json!({
                    "bytes_hex": "0000",
                    "holes": [{ "addr": 4096, "len": 2, "reason": "unmapped" }]
                }),
            )
        } else {
            (404, json!({}))
        }
    })
    .await;
    let phole = review_client::fetch_memory_preview(
        &base_hole,
        Some(7),
        &json!({ "addr": "0x1000", "data": "abcd" }),
    )
    .await;
    assert_eq!(phole.before_hex, None);
    assert_eq!(phole.before_error.as_deref(), Some("unmapped"));

    // 3. Closed port + >4 KiB truncation
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        drop(l);
        format!("http://{a}")
    };
    let big_hex = "aa".repeat(5000);
    let pbig = review_client::fetch_memory_preview(
        &closed,
        Some(9),
        &json!({ "addr": "0x2000", "data": big_hex }),
    )
    .await;
    assert_eq!(pbig.len, 5000);
    assert_eq!(pbig.proposed_hex.len(), 8192);
    assert_eq!(pbig.truncated, Some(true));
    assert!(pbig
        .before_error
        .as_deref()
        .unwrap_or("")
        .starts_with("preview_read_failed:"));
}

#[tokio::test]
async fn m1_4_fetch_live_targets_counts_only_stopped_and_running() {
    let base = mock_memory_surface(|_, path| {
        if path.starts_with("/api/memory/targets") {
            (
                200,
                json!({
                    "targets": [
                        { "target_id": "pid:101", "state": "stopped" },
                        { "target_id": "pid:202", "state": "running" },
                        { "target_id": "pid:303", "state": "exited" }
                    ]
                }),
            )
        } else {
            (200, json!({}))
        }
    })
    .await;
    let (count, ids) = review_client::fetch_live_targets(&base).await.unwrap();
    assert_eq!(count, 2);
    assert_eq!(ids, vec!["pid:101".to_string(), "pid:202".to_string()]);
}

#[test]
fn m1_4_scripted_provider_auth_requires_opt_in_loopback_and_host_token() {
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    let lo4 = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let lo6 = Some(IpAddr::V6(Ipv6Addr::LOCALHOST));
    let remote = Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)));
    let mut hdr = HashMap::new();
    hdr.insert("x-petard-host-token".into(), "secret-tok".into());

    assert_eq!(
        authorize_scripted_request(lo4, Some("secret-tok"), &hdr, false),
        Err((403, "scripted_provider_disabled"))
    );
    assert_eq!(
        authorize_scripted_request(remote, Some("secret-tok"), &hdr, true),
        Err((403, "loopback_only"))
    );
    assert_eq!(
        authorize_scripted_request(lo4, None, &hdr, true),
        Err((401, "host_token_not_configured"))
    );
    assert_eq!(
        authorize_scripted_request(lo4, Some("secret-tok"), &HashMap::new(), true),
        Err((401, "unauthorized"))
    );
    assert_eq!(
        authorize_scripted_request(lo4, Some("other-tok"), &hdr, true),
        Err((401, "unauthorized"))
    );
    assert_eq!(
        authorize_scripted_request(lo4, Some("secret-tok"), &hdr, true),
        Ok(())
    );
    let mut bearer = HashMap::new();
    bearer.insert("authorization".into(), "Bearer secret-tok".into());
    assert_eq!(
        authorize_scripted_request(lo6, Some("secret-tok"), &bearer, true),
        Ok(())
    );
}

#[tokio::test]
async fn m1_4_scripted_turn_forwards_meta_pauses_with_memory_preview_and_executes_on_approve() {
    let (control, mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, path| {
        if path.starts_with("/api/memory/read") {
            (
                200,
                json!({
                    "target_id": "pid:5150",
                    "addr": 0x401000u64,
                    "bytes_hex": "deadbeef",
                    "holes": []
                }),
            )
        } else if path.starts_with("/api/memory/maps") {
            (
                200,
                json!({
                    "regions": [{
                        "start": 0x401000u64,
                        "end": 0x402000u64,
                        "perms": "rw-p",
                        "path": "[heap]",
                        "group": "heap"
                    }]
                }),
            )
        } else if path.starts_with("/api/constraints") {
            (
                200,
                json!({
                    "hash": "h2",
                    "constraints": [{
                        "id": "contract:mem-guard",
                        "key": "mem-guard",
                        "kind": "contract",
                        "text": "Watch magic word",
                        "author": "human",
                        "active": true,
                        "memory": { "target_id": "pid:5150", "addr": 0x401000u64, "len": 8 }
                    }]
                }),
            )
        } else {
            (200, json!({ "ok": true }))
        }
    })
    .await;

    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(vec![]));
    st.surface_url = surface_url;
    st.host_token = Some("test-tok".into());
    st.debugger.attached = true;
    st.debugger.pid = Some(5150);
    st.run.default_mode = Mode::MutationGate;
    let state = Arc::new(Mutex::new(st));

    // Load script via the real HTTP endpoint with loopback + X-Petard-Host-Token.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_addr = listener.local_addr().unwrap();
    let st_http = Arc::clone(&state);
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        handle_http(&mut sock, st_http).await.unwrap();
    });
    let script_payload = json!({
        "reset": true,
        "steps": [
            {
                "tool_calls": [{
                    "id": "call-read-1",
                    "name": "read_memory",
                    "arguments": { "addr": "0x401000", "len": 4 }
                }]
            },
            {
                "tool_calls": [{
                    "id": "call-write-2",
                    "name": "write_memory",
                    "arguments": { "addr": "0x401000", "data": "cafebabe" }
                }]
            },
            {
                "text": "scripted patch complete"
            }
        ]
    })
    .to_string();
    let mut client_sock = TcpStream::connect(host_addr).await.unwrap();
    let req = format!(
        "POST /test/script HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Petard-Host-Token: test-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{script_payload}",
        script_payload.len()
    );
    client_sock.write_all(req.as_bytes()).await.unwrap();
    let mut resp_raw = String::new();
    client_sock.read_to_string(&mut resp_raw).await.unwrap();
    assert!(resp_raw.starts_with("HTTP/1.1 200"), "{resp_raw}");

    // Start the real turn loop.
    let (turn_id, session_id) = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "run scripted memory patch".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "run scripted memory patch".into(),
            Some(aid)
        ));
        (st.run.turn_id.clone().unwrap(), st.session_id.clone())
    };

    // Wait for Mutation Gate pause on write_memory with pause.memory_preview populated.
    let deadline = Instant::now() + Duration::from_secs(5);
    let pause_id = loop {
        let run = state.lock().await.run_json();
        if run["state"] == "paused" && run["pause"]["memory_preview"].is_object() {
            assert_eq!(run["pause"]["reason"], "mutation_gate");
            assert_eq!(run["pause"]["tool"], "write_memory");
            let mp = &run["pause"]["memory_preview"];
            assert_eq!(mp["target"], "pid:5150");
            assert_eq!(mp["addr_hex"], "0x401000");
            assert_eq!(mp["before_hex"], "deadbeef");
            assert_eq!(mp["proposed_hex"], "cafebabe");
            assert_eq!(mp["region"], "[heap]");
            assert_eq!(mp["perms"], "rw-p");
            assert_eq!(mp["guard_hits"], json!(["contract:mem-guard"]));
            break run["pause_id"].as_u64().unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "did not pause with memory_preview: {run}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // Before approval, only read_memory ran (not write_memory).
    {
        let calls = mcp_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["name"], "read_memory");
        assert_eq!(calls[0]["_meta"]["turn_id"], turn_id);
        assert_eq!(calls[0]["_meta"]["call_id"], "call-read-1");
        assert_eq!(calls[0]["_meta"]["agent_id"], session_id);
        assert_eq!(calls[0]["_meta"]["actor"], "agent");
    }

    // Approve the pause via real handle_run_control and let the turn complete.
    let (code, out) = handle_run_control(
        &state,
        &json!({
            "action": "resume",
            "request_id": rid(),
            "turn_id": turn_id,
            "pause_id": pause_id
        }),
    )
    .await;
    assert_eq!(code, 200, "{out}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "scripted turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // After approval, write_memory ran with _meta correlation intact!
    let calls = mcp_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["name"], "write_memory");
    assert_eq!(calls[1]["_meta"]["turn_id"], turn_id);
    assert_eq!(calls[1]["_meta"]["call_id"], "call-write-2");
    assert_eq!(calls[1]["_meta"]["agent_id"], session_id);
    assert_eq!(calls[1]["_meta"]["actor"], "agent");
}

#[tokio::test]
async fn m1_4_scripted_turn_reject_at_mutation_gate_never_executes_write_memory() {
    let (control, mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (409, json!({ "reason": "running" }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-write-blocked".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "9090" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("unreachable".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(6161);
    st.run.default_mode = Mode::MutationGate;
    let state = Arc::new(Mutex::new(st));
    let turn_id = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "blocked write".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "blocked write".into(),
            Some(aid)
        ));
        st.run.turn_id.clone().unwrap()
    };

    // Even with control returning 409, Mutation Gate MUST still pause with before_error!
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let run = state.lock().await.run_json();
        if run["state"] == "paused" && run["pause"]["memory_preview"].is_object() {
            assert_eq!(run["pause"]["memory_preview"]["proposed_hex"], "9090");
            assert_eq!(run["pause"]["memory_preview"]["before_error"], "running");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "did not pause on 409 preview: {run}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Stop while paused -> write_memory must never reach MCP.
    let (code, out) = handle_run_control(
        &state,
        &json!({
            "action": "stop",
            "request_id": rid(),
            "turn_id": turn_id
        }),
    )
    .await;
    assert_eq!(code, 200, "{out}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "stopped turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(mcp_calls.lock().unwrap().is_empty());
    // D-M16: stopped turn replaces the placeholder instead of leaving "Running model...".
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "Turn stopped.");
}

#[tokio::test]
async fn d_m6_mcp_tools_never_emit_duplicate_host_op_and_multi_read_runs_all_reads() {
    let (control, mcp_calls) = recording_mcp().await;
    let host_ops: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let host_ops_srv = Arc::clone(&host_ops);
    let surface_url = mock_memory_surface(move |method, path| {
        if method == "POST" && path == "/events/host_op" {
            host_ops_srv.lock().unwrap().push(path.to_string());
        }
        (200, json!({ "ok": true }))
    })
    .await;

    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![
                provider::ScriptToolCall {
                    id: Some("c1".into()),
                    name: "read_memory".into(),
                    arguments: json!({ "addr": "0x4040c0", "len": 8 }),
                },
                provider::ScriptToolCall {
                    id: Some("c2".into()),
                    name: "read_memory".into(),
                    arguments: json!({ "addr": "0x404158", "len": 8 }),
                },
            ],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("two reads completed".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(7070);
    st.run.default_mode = Mode::SemanticStep;
    let state = Arc::new(Mutex::new(st));
    {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "read two globals".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "read two globals".into(),
            Some(aid)
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "multi-read scripted turn did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Both read_memory calls must reach MCP (neither skipped as redundant inspect).
    {
        let calls = mcp_calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "expected both reads to hit MCP: {calls:?}");
        assert_eq!(calls[0]["name"], "read_memory");
        assert_eq!(calls[0]["arguments"]["addr"], "0x4040c0");
        assert_eq!(calls[1]["name"], "read_memory");
        assert_eq!(calls[1]["arguments"]["addr"], "0x404158");
    }

    // MCP tools must NOT emit duplicate /events/host_op placeholders.
    assert!(
        host_ops.lock().unwrap().is_empty(),
        "MCP tools must not post /events/host_op"
    );

    // Final assistant text replaces the placeholder.
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "two reads completed");
}

#[test]
fn d_m9_pause_summary_and_gate_event_do_not_repeat_tool_name() {
    use crate::run_control::{Boundary, PauseReason};
    let mut rc = RunControl::default();
    rc.begin_turn(8, "test");
    let pid_pre = rc.enter_pause(
        PauseReason::MutationGate,
        Boundary::Pre,
        Some("write_memory"),
        Some(&json!({ "addr": "0x4040c0", "data": "2a" })),
    );
    let p_pre = rc.pause_json();
    assert_eq!(p_pre["tool"], "write_memory");
    assert!(
        !p_pre["summary"]
            .as_str()
            .unwrap()
            .starts_with("write_memory"),
        "pre summary must not repeat tool name: {p_pre}"
    );
    let ev_pre = rc.release_for_test(Action::Resume, pid_pre);
    assert_eq!(ev_pre["boundary"], "pre");

    let pid_post = rc.enter_pause(PauseReason::Step, Boundary::Post, Some("continue"), None);
    let p_post = rc.pause_json();
    assert_eq!(p_post["tool"], "continue");
    assert_eq!(p_post["summary"], "completed");
    let ev_post = rc.release_for_test(Action::Resume, pid_post);
    assert_eq!(ev_post["boundary"], "post");
    assert_eq!(ev_post["summary"], "completed");
}

#[tokio::test]
async fn d_m16_chat_mid_turn_returns_409_busy_without_dropping_or_orphaning_placeholder() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("c-busy".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "90" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("done".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(8080);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(Project {
        id: "proj-busy".into(),
        name: "busy".into(),
        kind: "chat".into(),
        toolchain: "none".into(),
        source: None,
        git_branch: None,
        workspace_path: std::env::temp_dir().display().to_string(),
        mount_status: "ready".into(),
        mount_note: String::new(),
        created_at_ms: 0,
        last_opened_at_ms: 0,
    });
    let state = Arc::new(Mutex::new(st));
    let turn_id = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "first".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "first".into(),
            Some(aid)
        ));
        st.run.turn_id.clone().unwrap()
    };

    // Wait until paused at Mutation Gate.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.run_json()["state"] == "paused" {
            break;
        }
        assert!(Instant::now() < deadline, "never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Send POST /chat mid-turn -> must get 409 turn_busy and NOT mutate st.chat.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st_http = Arc::clone(&state);
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        handle_http(&mut sock, st_http).await.unwrap();
    });
    let body = json!({ "message": "second while paused" }).to_string();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST /chat HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    sock.read_to_string(&mut resp).await.unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 409"),
        "expected 409 busy: {resp}"
    );
    assert!(resp.contains("turn_busy"), "{resp}");
    assert_eq!(
        state.lock().await.chat.len(),
        2,
        "chat must not gain an orphan placeholder"
    );

    // Cleanly stop the paused turn.
    let _ = handle_run_control(
        &state,
        &json!({ "action": "stop", "request_id": rid(), "turn_id": turn_id }),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            if st.turn.is_none() && !st.run.active() {
                assert_eq!(st.chat.last().unwrap().text, "Turn stopped.");
                true
            } else {
                false
            }
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn c0_chat_project(tag: &str) -> Project {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "petard-c0-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Project {
        id: format!("proj-{tag}"),
        name: tag.into(),
        kind: "chat".into(),
        toolchain: "none".into(),
        source: None,
        git_branch: None,
        workspace_path: dir.display().to_string(),
        mount_status: "ready".into(),
        mount_note: String::new(),
        created_at_ms: 0,
        last_opened_at_ms: 0,
    }
}

async fn http_roundtrip(
    state: &Arc<Mutex<HostState>>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st_http = Arc::clone(state);
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        handle_http(&mut sock, st_http).await.unwrap();
    });
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    sock.read_to_string(&mut raw).await.unwrap();
    let code = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let json_body = raw
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str::<Value>(b).ok())
        .unwrap_or(Value::Null);
    (code, json_body)
}

#[tokio::test]
async fn c0_concurrent_chat_posts_are_atomic_one_200_one_409_no_orphan_placeholder() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![provider::ScriptStep {
        text: Some("only one turn".into()),
        delay_ms: Some(150),
        ..Default::default()
    }];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("atomic"));
    let state = Arc::new(Mutex::new(st));

    let a = json!({ "message": "alpha" });
    let b = json!({ "message": "beta" });
    let ((c1, b1), (c2, b2)) =
        tokio::join!(handle_chat_post(&state, &a), handle_chat_post(&state, &b));
    let mut codes = [c1, c2];
    codes.sort();
    assert_eq!(codes, [200, 409], "b1={b1}, b2={b2}");
    let (ok_body, busy_body) = if c1 == 200 { (&b1, &b2) } else { (&b2, &b1) };
    assert_eq!(ok_body["agent_id"], "primary");
    assert!(ok_body["turn_id"].as_str().is_some());
    assert!(ok_body["rev"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(busy_body["error"], "turn_busy");

    // Wait for the winning turn to finish.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let st = state.lock().await;
    assert_eq!(
        st.chat.len(),
        2,
        "must have exactly 1 user + 1 assistant message, no orphan"
    );
    assert_eq!(st.chat[1].status.as_deref(), Some("final"));
}

#[tokio::test]
async fn c0_chat_steer_delivers_user_steer_and_records_thinking_steps_usage_and_chat_state() {
    let (control, _mcp_calls) = recording_mcp().await;
    let recorded_paths: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let rp = Arc::clone(&recorded_paths);
    let surface_url = mock_memory_surface(move |method, path| {
        rp.lock()
            .unwrap()
            .push((method.to_string(), path.to_string()));
        (200, json!({ "ok": true }))
    })
    .await;

    let steps = vec![
        provider::ScriptStep {
            text: None,
            thinking: Some("inspecting target memory".into()),
            usage: Some(provider::TokenUsage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                reasoning_tokens: None,
                cached_tokens: None,
            }),
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-steer-wm".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "90" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("done with steer".into()),
            thinking: Some("incorporating user steer".into()),
            usage: Some(provider::TokenUsage {
                prompt_tokens: 150,
                completion_tokens: 30,
                total_tokens: 180,
                reasoning_tokens: None,
                cached_tokens: None,
            }),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(9090);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(c0_chat_project("steer"));
    let state = Arc::new(Mutex::new(st));

    let (code, start_body) =
        handle_chat_post(&state, &json!({ "message": "patch 0x401000" })).await;
    assert_eq!(code, 200, "{start_body}");
    let turn_id = start_body["turn_id"].as_str().unwrap().to_string();
    let assistant_id = start_body["assistant_message_id"].as_u64().unwrap();

    // Wait for MutationGate pause on write_memory.
    let deadline = Instant::now() + Duration::from_secs(5);
    let pause_id = loop {
        let run = state.lock().await.run_json();
        if run["state"] == "paused" {
            break pause_id(&run);
        }
        assert!(Instant::now() < deadline, "never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // Send native steer while paused.
    let (sc, sb) = handle_chat_steer(
        &state,
        &json!({ "message": "focus on 0x401000 only", "turn_id": turn_id }),
    )
    .await;
    assert_eq!(sc, 200, "{sb}");
    assert_eq!(sb["accepted"], "steer");
    assert_eq!(sb["agent_id"], "primary");

    // Release the MutationGate so round 2 runs and consumes the steer.
    let (ac, ab) = handle_run_control(
        &state,
        &json!({
            "action": "resume",
            "request_id": rid(),
            "turn_id": turn_id,
            "pause_id": pause_id,
        }),
    )
    .await;
    assert_eq!(ac, 200, "{ab}");

    // Wait for turn completion.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Verify model round 2 received `[User steer] ...` and Constraints were never written.
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 2, "expected 2 model rounds");
    assert!(
        log[1].iter().any(|m| m.role == "user"
            && m.content.as_deref() == Some("[User steer] focus on 0x401000 only")),
        "round 2 must contain [User steer]: {:?}",
        log[1]
    );
    let seen = recorded_paths.lock().unwrap().clone();
    assert!(
        !seen
            .iter()
            .any(|(m, p)| m == "POST" && p == "/api/constraints"),
        "steer must never write to Constraints: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|(m, p)| m == "POST" && p == "/events/chat_state"),
        "expected /events/chat_state push: {seen:?}"
    );

    // The steer sealed the pre-steer segment; the gated step, later thinking, total usage
    // and the final reply live in the segment opened below the steer (#145).
    let st = state.lock().await;
    let sealed = st.chat.iter().find(|m| m.id == assistant_id).unwrap();
    assert_eq!(sealed.status.as_deref(), Some("segment"));
    assert_eq!(sealed.thinking.len(), 1);
    assert_eq!(sealed.thinking[0].text, "inspecting target memory");
    assert!(sealed.tool_steps.is_empty());
    let asst = st.chat.last().unwrap();
    assert_eq!(asst.role, "assistant");
    assert_eq!(asst.text, "done with steer");
    assert_eq!(asst.status.as_deref(), Some("final"));
    assert_eq!(asst.agent_id, "primary");
    assert_eq!(asst.rounds, Some(2));
    assert!(asst.duration_ms.is_some());
    assert_eq!(asst.thinking.len(), 1);
    assert_eq!(asst.thinking[0].text, "incorporating user steer");
    assert_eq!(asst.tool_steps.len(), 1);
    assert_eq!(asst.tool_steps[0].name, "write_memory");
    assert_eq!(asst.tool_steps[0].status, "ok");
    assert_eq!(
        asst.usage,
        Some(provider::TokenUsage {
            prompt_tokens: 250,
            completion_tokens: 50,
            total_tokens: 300,
            reasoning_tokens: None,
            cached_tokens: None,
        })
    );
}

fn read_call(id: &str) -> provider::ScriptToolCall {
    provider::ScriptToolCall {
        id: Some(id.into()),
        name: "read_memory".into(),
        arguments: json!({ "addr": "0x401000", "len": 4 }),
    }
}

/// #145: a turn reads, pauses at a MutationGate write, receives `steers` mid-turn, then reads
/// again and replies. Returns the final transcript (user + assistant rows only).
async fn run_mid_turn_steers(steers: &[&str]) -> (Vec<ChatMessage>, Vec<Vec<provider::ChatMsg>>) {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![
        provider::ScriptStep {
            tool_calls: vec![read_call("call-pre-read")],
            ..Default::default()
        },
        provider::ScriptStep {
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-gated-write".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "90" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            tool_calls: vec![read_call("call-post-read")],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("post-steer reply".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(9393);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(c0_chat_project("steer-order"));
    let state = Arc::new(Mutex::new(st));

    let (code, start_body) = handle_chat_post(&state, &json!({ "message": "inspect" })).await;
    assert_eq!(code, 200, "{start_body}");
    let turn_id = start_body["turn_id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    let gate = loop {
        let run = state.lock().await.run_json();
        if run["state"] == "paused" {
            break pause_id(&run);
        }
        assert!(Instant::now() < deadline, "never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    for (n, text) in steers.iter().enumerate() {
        let (sc, sb) =
            handle_chat_steer(&state, &json!({ "message": text, "turn_id": turn_id })).await;
        assert_eq!(sc, 200, "{sb}");
        let st = state.lock().await;
        let tail = st.chat.last().unwrap();
        assert_eq!(
            (tail.role.as_str(), tail.status.as_deref()),
            ("assistant", Some("running")),
            "steer {n}: live segment must sit below the steer"
        );
        let steer_idx = st
            .chat
            .iter()
            .position(|m| m.id == sb["message_id"])
            .unwrap();
        assert_eq!(
            steer_idx + 2,
            st.chat.len(),
            "steer {n} sits right above it"
        );
        assert_eq!(tail.tool_steps.len(), 1, "gated step moved below steer {n}");
        assert_eq!(tail.tool_steps[0].id, "call-gated-write");
        assert!(matches!(
            tail.tool_steps[0].status.as_str(),
            "running" | "gated"
        ));
        assert_eq!(st.turn_inbox.len(), n + 1, "inbox delivery unchanged");
    }

    let (ac, ab) = handle_run_control(
        &state,
        &json!({ "action": "resume", "request_id": rid(), "turn_id": turn_id, "pause_id": gate }),
    )
    .await;
    assert_eq!(ac, 200, "{ab}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let st = state.lock().await;
    assert!(st.turn_inbox.is_empty());
    let chat = st
        .chat
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .cloned()
        .collect();
    (chat, model_cfg.script_log_snapshot())
}

fn step_names(msg: &ChatMessage) -> Vec<(&str, &str)> {
    msg.tool_steps
        .iter()
        .map(|s| (s.id.as_str(), s.status.as_str()))
        .collect()
}

#[tokio::test]
async fn c0_one_mid_turn_steer_keeps_post_steer_work_below_the_steer() {
    let (chat, log) = run_mid_turn_steers(&["check rsp first"]).await;
    let shape: Vec<_> = chat
        .iter()
        .map(|m| (m.role.as_str(), m.status.as_deref()))
        .collect();
    assert_eq!(
        shape,
        [
            ("user", None),
            ("assistant", Some("segment")),
            ("user", Some("steer")),
            ("assistant", Some("final")),
        ]
    );
    assert_eq!(step_names(&chat[1]), [("call-pre-read", "ok")]);
    assert_eq!(chat[2].text, "check rsp first");
    assert_eq!(
        step_names(&chat[3]),
        [("call-gated-write", "ok"), ("call-post-read", "ok")]
    );
    assert_eq!(chat[3].text, "post-steer reply");
    assert_eq!(chat[3].rounds, Some(4));
    assert!(log[2]
        .iter()
        .any(|m| m.role == "user" && m.content.as_deref() == Some("[User steer] check rsp first")));
}

#[tokio::test]
async fn c0_two_mid_turn_steers_stack_above_one_live_segment() {
    let (chat, log) = run_mid_turn_steers(&["check rsp first", "then dump the stack"]).await;
    let shape: Vec<_> = chat
        .iter()
        .map(|m| (m.role.as_str(), m.status.as_deref()))
        .collect();
    assert_eq!(
        shape,
        [
            ("user", None),
            ("assistant", Some("segment")),
            ("user", Some("steer")),
            ("user", Some("steer")),
            ("assistant", Some("final")),
        ],
        "no empty sealed bubble between steers that land at one gate"
    );
    assert_eq!(step_names(&chat[1]), [("call-pre-read", "ok")]);
    assert_eq!(
        step_names(&chat[4]),
        [("call-gated-write", "ok"), ("call-post-read", "ok")]
    );
    assert_eq!(chat[4].text, "post-steer reply");
    for steer in [
        "[User steer] check rsp first",
        "[User steer] then dump the stack",
    ] {
        assert!(
            log[2]
                .iter()
                .any(|m| m.role == "user" && m.content.as_deref() == Some(steer)),
            "{steer} delivered before round 3"
        );
    }
}

#[tokio::test]
async fn c0_chat_steer_409_idle_and_stale_turn_and_400_unsupported_agent() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![provider::ScriptStep {
        text: None,
        tool_calls: vec![provider::ScriptToolCall {
            id: Some("c-gate".into()),
            name: "write_memory".into(),
            arguments: json!({ "addr": "0x401000", "data": "90" }),
        }],
        ..Default::default()
    }];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(9191);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(c0_chat_project("steer-err"));
    let state = Arc::new(Mutex::new(st));

    // Idle -> 409 no_active_turn
    let (c, b) = handle_chat_steer(&state, &json!({ "message": "nudge", "turn_id": "t-1" })).await;
    assert_eq!(c, 409, "{b}");
    assert_eq!(b["error"], "no_active_turn");

    // Unsupported agent_id -> 400
    let (c, b) = handle_chat_post(
        &state,
        &json!({ "message": "hi", "agent_id": "subagent-2" }),
    )
    .await;
    assert_eq!(c, 400, "{b}");
    assert_eq!(b["error"], "unsupported_agent_id");

    // Start a turn and wait for pause.
    let (c, sb) = handle_chat_post(&state, &json!({ "message": "start" })).await;
    assert_eq!(c, 200, "{sb}");
    let turn_id = sb["turn_id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.run_json()["state"] == "paused" {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Wrong turn_id -> 409 stale_turn
    let (c, b) = handle_chat_steer(
        &state,
        &json!({ "message": "nudge", "turn_id": "stale-id" }),
    )
    .await;
    assert_eq!(c, 409, "{b}");
    assert_eq!(b["error"], "stale_turn");
    assert_eq!(b["active_turn_id"], turn_id);

    run_stop(&state, false, false).await;
}

#[tokio::test]
async fn c0_late_steer_after_last_model_round_triggers_followup_turn() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: Some("first finished".into()),
            delay_ms: Some(180),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("followup finished".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("late-steer"));
    let state = Arc::new(Mutex::new(st));

    let (c, sb) = handle_chat_post(&state, &json!({ "message": "initial" })).await;
    assert_eq!(c, 200, "{sb}");
    let turn_id = sb["turn_id"].as_str().unwrap().to_string();

    // Wait until round 1 has already started sleeping in chat_completions.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if !model_cfg.script_log_snapshot().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (sc, steer_body) = handle_chat_steer(
        &state,
        &json!({ "message": "late nudge", "turn_id": turn_id }),
    )
    .await;
    assert_eq!(sc, 200, "{steer_body}");

    // Both turns should complete.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turns_completed >= 2 && st.turn.is_none()
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "follow-up turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 2);
    assert!(
        log[1].iter().any(|m| m
            .content
            .as_deref()
            .unwrap_or("")
            .contains("[User steer] late nudge")),
        "follow-up turn should include late steer: {:?}",
        log[1]
    );
}

#[tokio::test]
async fn c0_stop_drops_pending_steer_marks_undelivered_and_spawns_no_followup() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("c-stop-steer".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "90" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("must not run".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(9292);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(c0_chat_project("stop-steer"));
    let state = Arc::new(Mutex::new(st));

    let (c, sb) = handle_chat_post(&state, &json!({ "message": "start" })).await;
    assert_eq!(c, 200, "{sb}");
    let turn_id = sb["turn_id"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.run_json()["state"] == "paused" {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (sc, steer_body) = handle_chat_steer(
        &state,
        &json!({ "message": "queued before stop", "turn_id": turn_id }),
    )
    .await;
    assert_eq!(sc, 200, "{steer_body}");
    let steer_msg_id = steer_body["message_id"].as_u64().unwrap();

    run_stop(&state, false, false).await;

    let st = state.lock().await;
    assert_eq!(st.status, HostStatus::Idle);
    assert!(st.turn.is_none());
    assert!(st.turn_inbox.is_empty());
    let steer_msg = st.chat.iter().find(|m| m.id == steer_msg_id).unwrap();
    assert_eq!(steer_msg.status.as_deref(), Some("steer_undelivered"));
    assert_eq!(
        model_cfg.script_log_snapshot().len(),
        1,
        "stop must not spawn a follow-up turn"
    );
}

#[tokio::test]
async fn c0_project_post_returns_409_mid_turn_without_clearing_chat() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![provider::ScriptStep {
        text: None,
        tool_calls: vec![provider::ScriptToolCall {
            id: Some("c-proj".into()),
            name: "write_memory".into(),
            arguments: json!({ "addr": "0x401000", "data": "90" }),
        }],
        ..Default::default()
    }];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(9393);
    st.run.default_mode = Mode::MutationGate;
    st.project = Some(c0_chat_project("proj-guard"));
    let state = Arc::new(Mutex::new(st));

    let (c, sb) = handle_chat_post(&state, &json!({ "message": "work" })).await;
    assert_eq!(c, 200, "{sb}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.run_json()["state"] == "paused" {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (code, body) = http_roundtrip(
        &state,
        "POST",
        "/project",
        Some(json!({ "name": "new-proj", "kind": "chat" })),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"], "turn_busy");
    assert_eq!(
        state.lock().await.chat.len(),
        2,
        "POST /project 409 must not clear chat"
    );

    run_stop(&state, false, false).await;
}

#[tokio::test]
async fn c0_get_chat_since_rev_short_circuits_and_d10_defaults_agent_id() {
    let state = crate::tests::test_state("http://127.0.0.1:9");
    {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "hello".into(), None, None);
        st.bump_chat_rev();
    }

    let (c1, b1) = http_roundtrip(&state, "GET", "/chat", None).await;
    assert_eq!(c1, 200, "{b1}");
    assert_eq!(b1["unchanged"], false);
    assert_eq!(b1["agent_id"], "primary");
    assert_eq!(b1["chat"].as_array().unwrap().len(), 1);
    let rev = b1["rev"].as_u64().unwrap();
    assert!(rev >= 1);

    let (c2, b2) = http_roundtrip(&state, "GET", &format!("/chat?since_rev={rev}"), None).await;
    assert_eq!(c2, 200, "{b2}");
    assert_eq!(b2["unchanged"], true);
    assert_eq!(b2["rev"], rev);
    assert_eq!(b2["agent_id"], "primary");
    assert!(b2.get("chat").is_none());

    // D10 backward compatibility: legacy ChatMessage JSON defaults agent_id to "primary".
    let legacy: ChatMessage = serde_json::from_value(json!({
        "role": "user",
        "text": "legacy message"
    }))
    .unwrap();
    assert_eq!(legacy.agent_id, "primary");
    assert_eq!(legacy.id, 0);
    assert!(legacy.thinking.is_empty());
    assert!(legacy.tool_steps.is_empty());
    assert!(legacy.gate_resolutions.is_empty());
    assert!(legacy.usage.is_none());
}

#[tokio::test]
async fn cc5_mutation_gate_approve_records_gate_resolution_on_chat_message() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (409, json!({ "reason": "running" }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-write-ok".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "9090" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("Patched cleanly.".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(6162);
    st.run.default_mode = Mode::MutationGate;
    let state = Arc::new(Mutex::new(st));
    let turn_id = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "apply patch".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "apply patch".into(),
            Some(aid)
        ));
        st.run.turn_id.clone().unwrap()
    };

    let pause_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let run = state.lock().await.run_json();
            if run["state"] == "paused" && run["pause"]["memory_preview"].is_object() {
                break run["pause_id"].as_u64().unwrap();
            }
            assert!(Instant::now() < deadline, "did not pause at gate: {run}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    let (code, out) = handle_run_control(
        &state,
        &json!({
            "action": "resume",
            "request_id": rid(),
            "turn_id": turn_id,
            "pause_id": pause_id,
        }),
    )
    .await;
    assert_eq!(code, 200, "{out}");

    // Wait for turn completion.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.status == HostStatus::Idle {
            break;
        }
        assert!(Instant::now() < deadline, "turn did not complete");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (c_get, chat_body) = http_roundtrip(&state, "GET", "/chat", None).await;
    assert_eq!(c_get, 200, "{chat_body}");
    let asst = chat_body["chat"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .expect("assistant msg");
    let grs = asst["gate_resolutions"]
        .as_array()
        .expect("gate_resolutions array");
    assert_eq!(grs.len(), 1, "{asst}");
    assert_eq!(grs[0]["pause_id"], pause_id);
    assert_eq!(grs[0]["tool"], "write_memory");
    assert_eq!(grs[0]["decision"], "approved");
    assert_eq!(grs[0]["addr"], "0x401000");
    assert_eq!(grs[0]["len"], 2);
}

#[tokio::test]
async fn cc5_cc9_mutation_gate_reject_records_rejected_resolution_and_stops_tool_step() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (409, json!({ "reason": "running" }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-write-rej".into()),
                name: "write_memory".into(),
                arguments: json!({ "addr": "0x401000", "data": "9090" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("unreachable".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(6163);
    st.run.default_mode = Mode::MutationGate;
    let state = Arc::new(Mutex::new(st));
    let turn_id = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "reject patch".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "reject patch".into(),
            Some(aid)
        ));
        st.run.turn_id.clone().unwrap()
    };

    let pause_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let run = state.lock().await.run_json();
            if run["state"] == "paused" && run["pause"]["memory_preview"].is_object() {
                break run["pause_id"].as_u64().unwrap();
            }
            assert!(Instant::now() < deadline, "did not pause at gate: {run}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    let (code, out) = handle_run_control(
        &state,
        &json!({
            "action": "stop",
            "request_id": rid(),
            "turn_id": turn_id,
            "pause_id": pause_id,
        }),
    )
    .await;
    assert_eq!(code, 200, "{out}");

    let (c_get, chat_body) = http_roundtrip(&state, "GET", "/chat", None).await;
    assert_eq!(c_get, 200, "{chat_body}");
    let asst = chat_body["chat"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .expect("assistant msg");
    let grs = asst["gate_resolutions"]
        .as_array()
        .expect("gate_resolutions array");
    assert_eq!(grs.len(), 1, "{asst}");
    assert_eq!(grs[0]["pause_id"], pause_id);
    assert_eq!(grs[0]["tool"], "write_memory");
    assert_eq!(grs[0]["decision"], "rejected");
    assert_eq!(grs[0]["addr"], "0x401000");
    assert_eq!(grs[0]["len"], 2);

    // CC-9: stopped tool step must not remain "running".
    let steps_json = asst["tool_steps"].as_array().expect("tool_steps");
    assert_eq!(steps_json.len(), 1, "{asst}");
    assert_eq!(steps_json[0]["status"], "stopped");
}

/// #1032: a Mutation Gate call whose arguments hold secrets shows them redacted in the
/// gate's summary, in the chat's `gate_resolutions` and in the saved `chat.json`; the
/// address the card shows is kept.
#[tokio::test]
async fn gate_summaries_hide_secrets_in_chat_and_on_disk() {
    // Built at run time, so no line of this file looks like a real credential.
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let pw = "hunter2-Opal-Tide".to_string();
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (409, json!({ "reason": "running" }))).await;
    let steps = vec![
        provider::ScriptStep {
            text: None,
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("call-write-secret".into()),
                name: "write_memory".into(),
                arguments: json!({
                    "addr": "0x401000",
                    "data": "9090",
                    "note": format!("push with {pat}"),
                    "password": pw,
                }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("unreachable".into()),
            tool_calls: vec![],
            ..Default::default()
        },
    ];
    let mut st = HostState::new(control, std::env::temp_dir(), ModelConfig::scripted(steps));
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(6164);
    st.run.default_mode = Mode::MutationGate;
    let state = Arc::new(Mutex::new(st));
    let turn_id = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "patch it".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "patch it".into(),
            Some(aid)
        ));
        st.run.turn_id.clone().unwrap()
    };
    let leak = |text: &str| text.contains(&pat) || text.contains(&pw);

    let pause_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let run = state.lock().await.run_json();
            if run["state"] == "paused" && run["pause"]["memory_preview"].is_object() {
                let summary = run["pause"]["summary"].as_str().unwrap().to_string();
                assert!(!leak(&summary), "pause summary: {summary}");
                assert!(summary.contains("[redacted]"), "{summary}");
                break run["pause_id"].as_u64().unwrap();
            }
            assert!(Instant::now() < deadline, "did not pause at gate: {run}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let (code, out) = handle_run_control(
        &state,
        &json!({
            "action": "stop",
            "request_id": rid(),
            "turn_id": turn_id,
            "pause_id": pause_id,
        }),
    )
    .await;
    assert_eq!(code, 200, "{out}");

    let st = state.lock().await;
    let grs: Vec<GateResolution> = st
        .chat
        .iter()
        .flat_map(|m| m.gate_resolutions.clone())
        .collect();
    assert_eq!(grs.len(), 1, "{grs:?}");
    let summary = grs[0].summary.clone().unwrap_or_default();
    assert!(!leak(&summary), "gate_resolutions summary: {summary}");
    assert!(summary.contains("0x401000"), "{summary}");
    assert_eq!(grs[0].addr, Some(json!("0x401000")));

    let dir = std::env::temp_dir().join(format!("petard-1032b-{}-{}", std::process::id(), rid()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::project_store::save_project_chat(&dir, &st.chat).unwrap();
    let saved = std::fs::read_to_string(dir.join(".petard").join("chat.json")).unwrap();
    assert!(saved.contains("gate_resolutions"), "{saved}");
    assert!(!leak(&saved), "chat.json: {saved}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A chat with one step whose previews and gate summary hold `pat`, as an older host
/// (before #1032) saved it.
fn chat_with_raw_secret(pat: &str) -> Vec<ChatMessage> {
    serde_json::from_value(json!([{
        "role": "assistant",
        "text": "done",
        "tool_steps": [{
            "id": "c1", "round": 1, "name": "exec", "status": "ok",
            "args_preview": json!({ "cmd": format!("git push https://x:{pat}@github.com/a/b") }).to_string(),
            "output_preview": json!({ "stdout": format!("token {pat}") }).to_string(),
        }],
        "gate_resolutions": [{
            "pause_id": 1, "tool": "exec", "decision": "approved",
            "summary": json!({ "cmd": format!("curl -H 'Authorization: Bearer {pat}'") }).to_string(),
        }],
    }]))
    .unwrap()
}

/// #1032: a `chat.json` an older host saved with raw previews and gate summaries is
/// scrubbed when it is loaded, so neither the chat nor replay to the model shows them.
#[test]
fn a_chat_saved_with_raw_previews_is_scrubbed_on_load() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let dir = std::env::temp_dir().join(format!(
        "petard-1032b-load-{}-{}",
        std::process::id(),
        rid()
    ));
    let path = crate::project_store::chat_path(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string(&chat_with_raw_secret(&pat)).unwrap(),
    )
    .unwrap();
    let loaded = crate::project_store::load_project_chat(&dir);
    assert_eq!(loaded.len(), 1);
    let text = serde_json::to_string(&loaded).unwrap();
    assert!(!text.contains(&pat), "loaded chat: {text}");
    assert!(loaded[0].tool_steps[0].args_preview.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #1032: a chat archive (`.petard/chat-archive/chat-<ms>.json`) is written scrubbed.
#[test]
fn chat_archives_are_written_scrubbed() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let dir = std::env::temp_dir().join(format!(
        "petard-1032b-arch-{}-{}",
        std::process::id(),
        rid()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let rel = crate::compact::archive(&dir, &chat_with_raw_secret(&pat), 1).unwrap();
    let saved = std::fs::read_to_string(dir.join(rel)).unwrap();
    assert!(saved.contains("tool_steps"), "{saved}");
    assert!(!saved.contains(&pat), "archive: {saved}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #1032 (a551's re-test, failing first): a secret in JSON-escaped text, glued to `\"`,
/// doubly escaped or beside an escaped `\n`, in an old chat's previews and gate summary
/// (whole JSON, or cut so it no longer parses), is scrubbed on load and on save; a
/// preview that is JSON stays JSON.
#[test]
fn escaped_secrets_in_old_previews_are_scrubbed() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let escaped = json!({ "stdout": format!("say \"{pat}\" now") }).to_string();
    let doubly = json!({
        "body": json!({ "cmd": format!("say \"{pat}\" now") }).to_string()
    })
    .to_string();
    let newline = json!({ "stdout": format!("one\n{pat}\ntwo") }).to_string();
    let cut = |s: &str| format!("{}...", &s[..s.len() - 3]);
    let previews = [
        escaped.clone(),
        doubly.clone(),
        newline.clone(),
        cut(&escaped),
        cut(&doubly),
    ];
    for p in &previews {
        assert!(p.contains(&pat), "the fixture holds the token: {p}");
        let text = crate::tool_output::scrub(p);
        assert!(!text.contains(&pat), "scrub: {p} -> {text}");
    }
    let steps: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "id": format!("c{i}"), "round": 1, "name": "exec", "status": "ok",
                "args_preview": p, "output_preview": p,
            })
        })
        .collect();
    let gates: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(
            |(i, p)| json!({ "pause_id": i, "tool": "exec", "decision": "approved", "summary": p }),
        )
        .collect();
    let chat = json!([{
        "role": "assistant", "text": "done",
        "tool_steps": steps, "gate_resolutions": gates,
    }]);
    let dir =
        std::env::temp_dir().join(format!("petard-1032b-esc-{}-{}", std::process::id(), rid()));
    let path = crate::project_store::chat_path(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, chat.to_string()).unwrap();
    let loaded = crate::project_store::load_project_chat(&dir);
    let shown = serde_json::to_string(&loaded).unwrap();
    assert!(!shown.contains(&pat), "loaded: {shown}");
    for step in &loaded[0].tool_steps[..3] {
        let p = step.args_preview.as_deref().unwrap();
        assert!(serde_json::from_str::<Value>(p).is_ok(), "still JSON: {p}");
        assert!(p.contains("[redacted]"), "{p}");
    }
    let raw: Vec<ChatMessage> = serde_json::from_value(chat).unwrap();
    crate::project_store::save_project_chat(&dir, &raw).unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains(&pat), "saved: {saved}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #1032 (a551's second re-test, failing first): a token before a lone trailing
/// backslash, as a 512-character preview can end, is scrubbed.
#[test]
fn a_token_before_a_trailing_backslash_is_scrubbed() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    for text in [
        format!("say {pat}\\"),
        format!("{{\"o\":\"\\\"{pat}\\"),
        format!("{{\"o\":\"a {pat}\\\\\\"),
    ] {
        let out = crate::tool_output::scrub(&text);
        assert!(!out.contains(&pat), "{text} -> {out}");
    }
}

/// #1032: a backslash before a non-ASCII character still ends the run before a token.
#[test]
fn a_token_after_a_backslash_and_non_ascii_is_scrubbed() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    for text in [format!("x\\é{pat}"), format!("{{\"o\":\"x\\\u{2603}{pat}")] {
        let out = crate::tool_output::scrub(&text);
        assert!(!out.contains(&pat), "{text} -> {out}");
    }
}

/// #1032: a token cut by literal `\uXXXX` escapes in text that does not parse (a cut
/// preview) is scrubbed whole: no fragment of it stays.
#[test]
fn a_token_split_by_unicode_escapes_is_scrubbed() {
    let parts = ["Zq7Lm2Rx9Tb4", "d8Wf3Hs6Jn1P", "5Yc0Ga2Ue7Xk"];
    let text = format!(
        "{{\"o\":\"say gh{}{}\\u004b{}\\u0076{} now...",
        "p_", parts[0], parts[1], parts[2]
    );
    let out = crate::tool_output::scrub(&text);
    for part in parts {
        assert!(!out.contains(part), "{text} -> {out}");
    }
    assert!(
        out.starts_with("{\"o\":\"say ") && out.ends_with(" now..."),
        "{out}"
    );
}

/// #1032: an old chat's JSON previews and gate summary with no secret load and save byte
/// for byte: key order, `\/`, `\u00e9`, tabs and spacing are kept.
#[test]
fn old_json_previews_without_secrets_keep_their_bytes() {
    let previews = [
        r#"{"zeta":1,"alpha":"x\/y \u00e9\tz"}"#,
        r#"{ "b" : [1, 2],  "a" : "C:\\out\\main.o" }"#,
        r#"{"cmd":"grep -n \"fn main\" src/lib.rs\nok","n":3}"#,
    ];
    let steps: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "id": format!("c{i}"), "round": 1, "name": "exec", "status": "ok",
                "args_preview": p, "output_preview": p,
            })
        })
        .collect();
    let gates: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(
            |(i, p)| json!({ "pause_id": i, "tool": "exec", "decision": "approved", "summary": p }),
        )
        .collect();
    let chat = json!([{
        "role": "assistant", "text": "done",
        "tool_steps": steps, "gate_resolutions": gates,
    }]);
    let dir = std::env::temp_dir().join(format!(
        "petard-1032b-bytes-{}-{}",
        std::process::id(),
        rid()
    ));
    let path = crate::project_store::chat_path(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, chat.to_string()).unwrap();
    let check = |msgs: &[ChatMessage], when: &str| {
        for (i, p) in previews.iter().enumerate() {
            let step = &msgs[0].tool_steps[i];
            assert_eq!(step.args_preview.as_deref(), Some(*p), "{when} args");
            assert_eq!(step.output_preview.as_deref(), Some(*p), "{when} output");
            let g = &msgs[0].gate_resolutions[i];
            assert_eq!(g.summary.as_deref(), Some(*p), "{when} summary");
        }
    };
    let loaded = crate::project_store::load_project_chat(&dir);
    check(&loaded, "load");
    crate::project_store::save_project_chat(&dir, &loaded).unwrap();
    let saved: Vec<ChatMessage> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    check(&saved, "save");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #1032 (a4e7's re-test, failing first): a secret in the first of two values for one
/// key, at the top or nested, is not kept by the disk path's byte-keeping (a parsed value
/// holds only the last).
#[test]
fn a_secret_under_a_duplicate_key_is_scrubbed_on_load() {
    let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
    let previews = [
        format!(r#"{{"a":"say {pat}","a":"x"}}"#),
        format!(r#"{{"o":{{"k":["{pat}"],"k":1}}}}"#),
        format!(r#"[{{"n":1}},{{"k":{{"t":"{pat}"}},"k":2}}]"#),
    ];
    let steps: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "id": format!("c{i}"), "round": 1, "name": "exec", "status": "ok",
                "args_preview": p, "output_preview": p,
            })
        })
        .collect();
    let gates: Vec<Value> = previews
        .iter()
        .enumerate()
        .map(
            |(i, p)| json!({ "pause_id": i, "tool": "exec", "decision": "approved", "summary": p }),
        )
        .collect();
    let chat = json!([{
        "role": "assistant", "text": "done",
        "tool_steps": steps, "gate_resolutions": gates,
    }]);
    let dir =
        std::env::temp_dir().join(format!("petard-1032b-dup-{}-{}", std::process::id(), rid()));
    let path = crate::project_store::chat_path(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, chat.to_string()).unwrap();
    let loaded = crate::project_store::load_project_chat(&dir);
    let shown = serde_json::to_string(&loaded).unwrap();
    assert!(!shown.contains(&pat), "loaded: {shown}");
    let raw: Vec<ChatMessage> = serde_json::from_value(chat).unwrap();
    crate::project_store::save_project_chat(&dir, &raw).unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains(&pat), "saved: {saved}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn empty_reply(reasoning_tokens: u32) -> Value {
    json!({
        "choices": [{
            "message": { "role": "assistant", "content": "" },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 9986,
            "completion_tokens": 0,
            "total_tokens": 9986 + reasoning_tokens,
            "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
        }
    })
}

/// Wraps `reply` and keeps every request body the fake model received, in order.
fn capture(reply: Reply) -> (Reply, Arc<StdMutex<Vec<Value>>>) {
    let bodies = Arc::new(StdMutex::new(Vec::new()));
    let seen = Arc::clone(&bodies);
    let wrapped: Reply = Arc::new(move |idx, raw: &str| {
        let body = raw.split_once("\r\n\r\n").map_or(raw, |(_, b)| b);
        seen.lock()
            .unwrap()
            .push(serde_json::from_str(body).unwrap_or(Value::Null));
        reply(idx, raw)
    });
    (wrapped, bodies)
}

fn message_texts(body: &Value) -> Vec<(String, String)> {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .map(|m| {
                    (
                        m["role"].as_str().unwrap_or("").to_string(),
                        m["content"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn last_assistant(r: &Rig) -> (String, Option<String>) {
    let st = r.state.lock().await;
    let m = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .expect("assistant message");
    (m.text.clone(), m.status.clone())
}

// #139: one empty reply is retried with the same messages and the retry's answer wins.
#[tokio::test]
async fn empty_model_reply_is_retried_once_and_the_retry_recovers() {
    let (reply, bodies) = capture(script(vec![empty_reply(27), text_reply("Here you go.")]));
    let r = rig(reply, false, false).await;
    r.start("read the registers").await;
    r.finished().await;
    assert_eq!(
        last_assistant(&r).await,
        ("Here you go.".into(), Some("final".into()))
    );
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one retry, no summary call");
    assert_eq!(
        message_texts(&bodies[0]),
        message_texts(&bodies[1]),
        "the retry resends the same conversation without a nudge"
    );
}

// #139: a second empty reply gets the nudge; a tool call after it resumes the normal loop.
#[tokio::test]
async fn second_empty_reply_is_nudged_and_tools_after_the_nudge_resume_the_turn() {
    let (reply, bodies) = capture(script(vec![
        empty_reply(9),
        empty_reply(17),
        tools(&["get_regs"]),
        text_reply("Registers read."),
    ]));
    let r = rig(reply, false, false).await;
    r.start("read the registers").await;
    r.finished().await;
    let (text, status) = last_assistant(&r).await;
    assert_eq!(status.as_deref(), Some("final"), "{text}");
    assert!(!text.contains("empty reply"), "{text}");
    assert_eq!(r.executed(), vec!["get_regs".to_string()]);
    let bodies = bodies.lock().unwrap().clone();
    let third = message_texts(&bodies[2]);
    assert_eq!(
        third.last(),
        Some(&("user".to_string(), provider::EMPTY_REPLY_NUDGE.to_string()))
    );
    assert_eq!(
        third
            .iter()
            .filter(|(_, c)| c == provider::EMPTY_REPLY_NUDGE)
            .count(),
        1
    );
}

// #139: three empty replies end the turn as an error naming finish_reason and reasoning tokens.
#[tokio::test]
async fn third_empty_reply_fails_the_turn_instead_of_completed_zero_tool_calls() {
    let (reply, bodies) = capture(Arc::new(|_, _| empty_reply(27)));
    let r = rig(reply, false, false).await;
    r.start("read the registers").await;
    r.finished().await;
    let (text, status) = last_assistant(&r).await;
    assert_eq!(status.as_deref(), Some("error"), "{text}");
    assert!(
        text.contains("Model returned an empty reply (finish_reason=stop, reasoning_tokens=27)"),
        "{text}"
    );
    assert!(!text.contains("Completed 0 tool call(s)."), "{text}");
    assert_eq!(bodies.lock().unwrap().len(), 3, "retry, nudge, then stop");
    let st = r.state.lock().await;
    assert!(matches!(st.status, HostStatus::Error));
    assert!(st
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("empty reply")));
    let usage = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .and_then(|m| m.usage.clone())
        .expect("usage recorded");
    assert_eq!(usage.reasoning_tokens, Some(81));
    assert_eq!(usage.completion_tokens, 0);
}

// #140: the summary call never sends `tool_choice` without `tools`. It keeps the turn's tools
// and sends `tool_choice: "none"`, so the model has to answer in text.
#[tokio::test]
async fn summary_call_keeps_tools_with_tool_choice_none() {
    let (reply, bodies) = capture(Arc::new(|idx, raw: &str| {
        if idx == 0 {
            tools(&["get_regs"])
        } else if raw.contains("\"tool_choice\":\"none\"") {
            text_reply("Summary after tools.")
        } else {
            empty_reply(0)
        }
    }));
    let r = rig(reply, false, false).await;
    r.start("read the registers").await;
    r.finished().await;
    assert_eq!(last_assistant(&r).await.0, "Summary after tools.");
    let bodies = bodies.lock().unwrap().clone();
    let summary = bodies.last().unwrap();
    assert_eq!(summary["tool_choice"], "none", "{summary}");
    assert!(
        summary["tools"].as_array().is_some_and(|t| !t.is_empty()),
        "{summary}"
    );
    for b in &bodies[..bodies.len() - 1] {
        assert_eq!(b["tool_choice"], "auto");
        assert!(b["tools"].as_array().is_some_and(|t| !t.is_empty()));
    }
}

// A summary that comes back as a tool call with no text (Gemini does this) is asked once
// more in plain text instead of ending on "Completed N tool call(s).".
#[tokio::test]
async fn summary_that_returns_a_tool_call_is_retried_for_text() {
    let summaries = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&summaries);
    let (reply, bodies) = capture(Arc::new(move |idx, raw: &str| {
        if idx == 0 {
            tools(&["get_regs"])
        } else if raw.contains("\"tool_choice\":\"none\"") {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                tools(&["get_regs"])
            } else {
                text_reply("Registers read; nothing else verified.")
            }
        } else {
            empty_reply(0)
        }
    }));
    let r = rig(reply, false, false).await;
    r.start("read the registers").await;
    r.finished().await;
    assert_eq!(
        last_assistant(&r).await.0,
        "Registers read; nothing else verified."
    );
    assert_eq!(summaries.load(Ordering::SeqCst), 2);
    let bodies = bodies.lock().unwrap().clone();
    let retry = bodies.last().unwrap().to_string();
    assert!(retry.contains("Your last reply had no text."), "{retry}");
    assert!(retry.contains("tools are now disabled"), "{retry}");
}

// #141: host-written tool-count fallbacks are not replayed to the model as its own answers.
#[tokio::test]
async fn history_replay_skips_host_synthesized_assistant_texts() {
    let (reply, bodies) = capture(script(vec![text_reply("ok")]));
    let r = rig(reply, false, false).await;
    {
        let mut st = r.state.lock().await;
        for (role, text, status) in [
            ("user", "first ask", None),
            ("assistant", "Completed 0 tool call(s).", Some("final")),
            ("user", "second ask", None),
            (
                "assistant",
                "Turn complete (3 tool call(s)).",
                Some("final"),
            ),
            ("user", "third ask", None),
            ("assistant", STEER_SEGMENT_TEXT, Some("segment")),
            ("user", "steer", Some("steer")),
            (
                "assistant",
                "Completed 18 tool call(s) and patched db.rs.",
                Some("final"),
            ),
        ] {
            st.push_chat_msg(role, text.into(), status, None);
        }
    }
    r.start("now").await;
    r.finished().await;
    let bodies = bodies.lock().unwrap().clone();
    let replay = message_texts(&bodies[0]);
    let assistant: Vec<&str> = replay
        .iter()
        .filter(|(role, _)| role == "assistant")
        .map(|(_, c)| c.as_str())
        .collect();
    assert_eq!(
        assistant,
        vec!["Completed 18 tool call(s) and patched db.rs."],
        "{replay:?}"
    );
    for ask in ["first ask", "second ask", "third ask", "now"] {
        assert!(
            replay.iter().any(|(_, c)| c == ask),
            "{ask} kept: {replay:?}"
        );
    }
}

// A later turn sees the prior tool calls and their results. Host tool-count lines are
// not answers. "Turn failed" is replayed only when that turn's status is error.
#[tokio::test]
async fn history_replay_includes_tool_calls_and_a_real_failure() {
    let (reply, bodies) = capture(script(vec![text_reply("ok")]));
    let r = rig(reply, false, false).await;
    {
        let mut st = r.state.lock().await;
        let prior = st.push_chat_msg(
            "assistant",
            "Completed 3 tool call(s).".into(),
            Some("final"),
            None,
        );
        let msg = st.chat_msg_mut(prior).unwrap();
        msg.tool_steps = vec![
            tool_step("launch", r#"{"binary":"a.out"}"#, r#"{"ok":true,"pid":7}"#),
            tool_step("get_regs", "{}", r#"{"rax":"1"}"#),
            tool_step("read_memory", r#"{"addr":"0x10"}"#, r#"{"bytes":"ab"}"#),
        ];
        st.push_chat_msg("user", "second ask".into(), None, None);
        st.push_chat_msg(
            "assistant",
            "Turn failed: not really".into(),
            Some("final"),
            None,
        );
        st.push_chat_msg("user", "third ask".into(), None, None);
        st.push_chat_msg(
            "assistant",
            "Turn failed: disk full".into(),
            Some("error"),
            None,
        );
    }
    r.start("now").await;
    r.finished().await;
    let bodies = bodies.lock().unwrap().clone();
    let raw = bodies[0].to_string();
    assert!(!raw.contains("Completed 3 tool call(s)."), "{raw}");
    assert!(!raw.contains("Turn failed: not really"), "{raw}");
    assert!(raw.contains("Turn failed: disk full"), "{raw}");
    for name in ["launch", "get_regs", "read_memory"] {
        assert!(raw.contains(name), "{name} missing: {raw}");
    }
    assert!(raw.contains("rax"), "{raw}");
    assert!(raw.contains("bytes"), "{raw}");
}

fn tool_step(name: &str, args: &str, output: &str) -> ChatToolStep {
    ChatToolStep {
        id: format!("c-{name}"),
        op_id: None,
        round: 1,
        name: name.into(),
        status: "ok".into(),
        duration_ms: Some(1),
        args_preview: Some(args.into()),
        output_preview: Some(output.into()),
        extra_content: None,
        edit: None,
        output_ref: None,
    }
}

// get_regs does not stand in for maps or runtime_info. Each call hits the control
// and returns that tool's payload, not the empty inspect stub.
#[tokio::test]
async fn maps_and_runtime_info_run_after_get_regs() {
    let r = rig(
        script(vec![
            tools(&["launch", "get_regs", "maps", "runtime_info"]),
            text_reply("done"),
        ]),
        false,
        false,
    )
    .await;
    r.start("inspect the target").await;
    r.finished().await;
    assert_eq!(r.executed(), ["launch", "get_regs", "maps", "runtime_info"]);
    let st = r.state.lock().await;
    let asst = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .expect("assistant");
    for name in ["get_regs", "maps", "runtime_info"] {
        let step = asst
            .tool_steps
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} missing: {:?}", asst.tool_steps));
        let out = step.output_preview.as_deref().unwrap_or("");
        assert!(
            !out.contains("inspect context fresh"),
            "{name} stubbed: {out}"
        );
        assert!(out.contains(name), "{name} payload: {out}");
    }
}

// Facts H2/H3: compiled section after the playbook, facts_read, scoped attach after tool
// results, and the change nudge after the agent edits AGENTS.md mid-turn.
#[tokio::test]
async fn facts_section_facts_read_scoped_attach_and_change_nudge_in_a_scripted_turn() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = c0_chat_project("facts");
    let root = std::path::PathBuf::from(&project.workspace_path);
    for (rel, text) in [
        ("AGENTS.md", "# Agents\n\nAlways run the formatter.\n"),
        (
            ".cursor/rules/rs.mdc",
            "---\ndescription: Rust\nglobs: src/**/*.rs\n---\nPrefer iterators.\n",
        ),
        (
            ".cursor/skills/wiki/SKILL.md",
            "---\nname: wiki\ndescription: Update the wiki\n---\nWiki steps here.\n",
        ),
        ("crates/x/AGENTS.md", "Crate x rules.\n"),
        ("crates/x/a.rs", "fn a() {}\n"),
        ("src/lib.rs", "pub fn f() {}\n"),
        (
            ".petard/facts.json",
            r#"{"linked":[".cursor/rules/rs.mdc",".cursor/skills/wiki/SKILL.md"]}"#,
        ),
    ] {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let call = |id: &str, name: &str, arguments: Value| provider::ScriptToolCall {
        id: Some(id.into()),
        name: name.into(),
        arguments,
    };
    let steps = vec![
        provider::ScriptStep {
            tool_calls: vec![
                call("f1", "workspace_read", json!({ "path": "src/lib.rs" })),
                call(
                    "f2",
                    "facts_read",
                    json!({ "id": "skill:cursor:.cursor/skills/wiki/SKILL.md" }),
                ),
            ],
            ..Default::default()
        },
        provider::ScriptStep {
            tool_calls: vec![
                call(
                    "f3",
                    "workspace_write",
                    json!({ "path": "AGENTS.md", "content": "# Agents\n\nAlways run clippy too.\n" }),
                ),
                call("f4", "workspace_read", json!({ "path": "crates/x/a.rs" })),
            ],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("done".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));

    let (c, body) = handle_chat_post(&state, &json!({ "message": "tidy up" })).await;
    assert_eq!(c, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 3, "{log:?}");
    let text = |m: &provider::ChatMsg| m.content.clone().unwrap_or_default();

    let sys = turn_prompt(&log[0]);
    let playbook_at = sys.find("You are the petard host agent").unwrap();
    let facts_at = sys
        .find("--- Project guidelines (Facts) ---")
        .expect("facts section");
    assert!(facts_at > playbook_at, "facts come after the playbook");
    assert!(sys.contains("Always run the formatter."));
    assert!(sys.contains("Human Review contracts override"));
    assert!(sys.contains("- skill:cursor:.cursor/skills/wiki/SKILL.md: wiki"));
    assert!(
        !sys.contains("Prefer iterators."),
        "glob rules wait for a path"
    );
    assert!(
        !sys.contains("Crate x rules."),
        "nested AGENTS.md waits for a path"
    );

    let round2: Vec<(String, String)> = log[1].iter().map(|m| (m.role.clone(), text(m))).collect();
    assert!(
        round2
            .iter()
            .any(|(r, c)| r == "tool" && c.contains("Wiki steps here.")),
        "facts_read result reaches the model: {round2:?}"
    );
    let attach = round2
        .iter()
        .rposition(|(r, c)| {
            r == "user"
                && c.starts_with(
                    "[Facts - Rule attached: .cursor/rules/rs.mdc] applies to src/lib.rs",
                )
        })
        .expect("glob rule attached after the read");
    let last_tool = round2.iter().rposition(|(r, _)| r == "tool").unwrap();
    assert!(attach > last_tool, "attachment follows the tool results");

    let round3: Vec<(String, String)> = log[2].iter().map(|m| (m.role.clone(), text(m))).collect();
    let users: Vec<&str> = round3
        .iter()
        .filter(|(r, _)| r == "user")
        .map(|(_, c)| c.as_str())
        .collect();
    assert!(users.iter().any(|c| c
        .starts_with("[Facts - Guideline attached: crates/x/AGENTS.md]")
        && c.contains("Crate x rules.")));
    let nudge = users
        .iter()
        .find(|c| c.starts_with("[Facts - Guidelines changed]"))
        .expect("change nudge after the agent edited AGENTS.md");
    assert!(nudge.contains("Changed:\n- guideline:agents:AGENTS.md (AGENTS.md)"));
    assert!(nudge.contains("Always run clippy too."));
    assert_eq!(
        users
            .iter()
            .filter(|c| c.contains("[Facts - Rule attached: .cursor/rules/rs.mdc]"))
            .count(),
        1,
        "each scoped item attaches once per turn"
    );
    assert!(state
        .lock()
        .await
        .recent_ops
        .iter()
        .any(|o| o.tool == "facts_read" && o.ok));
}

fn facts_project(tag: &str, files: &[(&str, &str)]) -> Project {
    let project = c0_chat_project(tag);
    let root = std::path::PathBuf::from(&project.workspace_path);
    for (rel, text) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    project
}

async fn wait_turn_done(state: &Arc<Mutex<HostState>>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.lock().await.turn.is_some() {
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn facts_detached_tool_is_hidden_refused_and_noted_in_a_scripted_turn() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = facts_project(
        "facts-tools",
        &[(
            ".petard/facts.json",
            r#"{"tools":{"exec_build":{"attached":false},"workspace_read":{"attached":false}}}"#,
        )],
    );
    let steps = vec![
        provider::ScriptStep {
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("d1".into()),
                name: "exec_build".into(),
                arguments: json!({ "source": "main.c" }),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("done".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));

    let (c, body) = handle_chat_post(&state, &json!({ "message": "build it" })).await;
    assert_eq!(c, 200, "{body}");
    wait_turn_done(&state).await;

    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(tools.len(), 2, "{tools:?}");
    for round in &tools {
        assert!(!round.iter().any(|t| t == "exec_build"), "{round:?}");
        assert!(
            round.iter().any(|t| t == "workspace_read"),
            "locked tools stay"
        );
        assert!(round.iter().any(|t| t == "run_binary"));
    }
    let log = model_cfg.script_log_snapshot();
    let sys = turn_prompt(&log[0]);
    assert!(sys.contains("Detached tools this turn: exec_build - do not call them."));
    assert!(log[1].iter().any(|m| m.role == "tool"
        && m.content
            .as_deref()
            .unwrap_or("")
            .contains("detached in Facts")));
    let st = state.lock().await;
    let reply = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .unwrap();
    assert_eq!(
        reply
            .tool_steps
            .iter()
            .map(|s| (s.id.as_str(), s.status.as_str()))
            .collect::<Vec<_>>(),
        [("d1", "error")]
    );
    assert!(st.last_build_args.is_none(), "a detached build never runs");
}

#[tokio::test]
async fn slash_commands_expand_in_post_chat_and_history_keeps_the_typed_form() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = facts_project(
        "facts-cmd",
        &[
            (
                ".cursor/commands/review.md",
                "---\ndescription: Review a change\n---\nReview $ARGUMENTS carefully.\n",
            ),
            (".claude/commands/help.md", "Claude help for {{input}}.\n"),
            (".petard/commands/plan.md", "Plan the work.\n"),
            (
                ".petard/facts.json",
                r#"{"linked":[".cursor/commands/review.md",".claude/commands/help.md"]}"#,
            ),
        ],
    );
    let steps = vec![
        provider::ScriptStep {
            text: Some("reviewed".into()),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("helped".into()),
            ..Default::default()
        },
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));

    let resolve = |m: &'static str| {
        let state = Arc::clone(&state);
        async move { crate::facts::resolve_command(&state, Some(m), None).await }
    };
    assert_eq!(resolve("/help me").await.unwrap(), None, "built-ins win");
    assert_eq!(resolve("/nope x").await.unwrap(), None, "unknown: verbatim");
    assert_eq!(resolve("review x").await.unwrap(), None);
    let plan = resolve("/plan").await.unwrap().unwrap();
    assert_eq!(plan.display, "/plan");
    assert_eq!(
        plan.prompt,
        "[Facts command /plan from .petard/commands/plan.md]\nPlan the work."
    );
    let ns = resolve("/claude:help me").await.unwrap().unwrap();
    assert_eq!(ns.invocation, "/claude:help");
    let (c, b) = handle_chat_post(
        &state,
        &json!({ "message": "x", "command": { "id": "command:cursor:nope.md" } }),
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (404, Some("unknown_command")));

    let (c, body) = handle_chat_post(&state, &json!({ "message": "/review src/a.rs" })).await;
    assert_eq!(c, 200, "{body}");
    assert_eq!(body["accepted_message"], "/review src/a.rs");
    assert_eq!(
        body["command"]["id"],
        "command:cursor:.cursor/commands/review.md"
    );
    wait_turn_done(&state).await;

    let (c, body) = handle_chat_post(
        &state,
        &json!({ "command": { "id": "command:claude:.claude/commands/help.md", "args": "the CLI" } }),
    )
    .await;
    assert_eq!(c, 200, "{body}");
    assert_eq!(body["accepted_message"], "/claude:help the CLI");
    wait_turn_done(&state).await;

    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 2, "{log:?}");
    let users = |round: &[provider::ChatMsg]| -> Vec<String> {
        round
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.clone().unwrap_or_default())
            .collect()
    };
    let review_prompt =
        "[Facts command /review from .cursor/commands/review.md]\nReview src/a.rs carefully.";
    assert_eq!(users(&log[0]).last().unwrap(), review_prompt);
    let second = users(&log[1]);
    assert_eq!(
        second.first().unwrap(),
        review_prompt,
        "history replays the expansion"
    );
    assert_eq!(
        second.last().unwrap(),
        "[Facts command /claude:help from .claude/commands/help.md]\nClaude help for the CLI."
    );

    let st = state.lock().await;
    let sent: Vec<&ChatMessage> = st.chat.iter().filter(|m| m.role == "user").collect();
    assert_eq!(sent[0].text, "/review src/a.rs");
    assert_eq!(sent[0].expanded_text.as_deref(), Some(review_prompt));
    assert_eq!(sent[0].command.as_ref().unwrap()["args"], "src/a.rs");
    assert_eq!(sent[1].text, "/claude:help the CLI");
    let wire = serde_json::to_value(sent[0]).unwrap();
    assert_eq!(wire["command"]["invocation"], "/review");
}

/// The turn system prompt keeps the playbook and Facts section, and adds the
/// context index. An indexed AGENTS.md is included. A secret the walk skipped is not.
#[tokio::test]
async fn turn_prompt_includes_indexed_agents_and_skips_secrets() {
    let (control, _mcp) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = c0_chat_project("index-turn");
    let root = std::path::PathBuf::from(&project.workspace_path);
    for (rel, text) in [
        (
            "AGENTS.md",
            "INDEX_GUIDANCE_AGENTS_MARKER\nFollow the house style.\n",
        ),
        ("src/marker.rs", "fn indexed_source_marker() {}\n"),
        (".env", "INDEX_SKIP_SECRET_TOKEN=do-not-leak\n"),
        ("secrets/token.rs", "fn secret_indexed_must_not_leak() {}\n"),
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let model_cfg = ModelConfig::scripted(vec![provider::ScriptStep {
        text: Some("done".into()),
        ..Default::default()
    }]);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));
    crate::context_index::reindex(&state, true).await;
    {
        let st = state.lock().await;
        assert_eq!(crate::context_index::status_for(&st)["phase"], "ready");
        let rels = st.context_index.indexed_rels();
        assert!(rels.iter().any(|rel| rel == "AGENTS.md"));
        assert!(rels.iter().any(|rel| rel == "src/marker.rs"));
        assert!(!rels
            .iter()
            .any(|rel| rel == ".env" || rel == "secrets/token.rs"));
    }

    let (code, body) = handle_chat_post(&state, &json!({ "message": "look around" })).await;
    assert_eq!(code, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let log = model_cfg.script_log_snapshot();
    assert!(!log.is_empty(), "scripted turn never called the model");
    let sys = turn_prompt(&log[0]);
    let playbook_at = sys.find("You are the petard host agent").expect("playbook");
    let facts_at = sys
        .find("--- Project guidelines (Facts) ---")
        .expect("facts section");
    let index_at = sys
        .find("--- Context index (host) ---")
        .expect("context index section");
    assert!(playbook_at < facts_at && facts_at < index_at);
    let index = &sys[index_at..];
    assert!(index.contains("Guidance AGENTS.md:"));
    assert!(index.contains("INDEX_GUIDANCE_AGENTS_MARKER"));
    assert!(index.contains("Source src/marker.rs:"));
    assert!(index.contains("fn indexed_source_marker()"));
    assert!(!sys.contains("INDEX_SKIP_SECRET_TOKEN"));
    assert!(!sys.contains("fn secret_indexed_must_not_leak"));
    assert!(!index.contains(".env"));
    let _ = std::fs::remove_dir_all(&root);
}

fn continue_text(text: &str) -> provider::ScriptStep {
    provider::ScriptStep {
        text: Some(text.into()),
        ..Default::default()
    }
}

fn continue_tool(name: &str, case: &str) -> provider::ScriptStep {
    provider::ScriptStep {
        tool_calls: vec![provider::ScriptToolCall {
            id: None,
            name: name.into(),
            arguments: json!({ "case": case }),
        }],
        ..Default::default()
    }
}

fn nudge_hits(log: &[Vec<provider::ChatMsg>]) -> usize {
    log.iter()
        .flat_map(|msgs| msgs.iter())
        .filter(|m| {
            m.content
                .as_deref()
                .unwrap_or("")
                .contains("Continue this same turn.")
        })
        .count()
}

async fn project_case_mcp() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let result = match req["method"].as_str() {
                        Some("tools/list") => json!({
                            "tools": [
                                { "name": "read_memory", "description": "", "inputSchema": { "type": "object" } },
                                { "name": "project", "description": "", "inputSchema": { "type": "object" } }
                            ]
                        }),
                        Some("tools/call") => {
                            let name = req["params"]["name"].as_str().unwrap_or("");
                            let case = req["params"]["arguments"]["case"].as_str().unwrap_or("");
                            match (name, case) {
                                ("project", "fail") => {
                                    json!({ "ok": false, "reason": "failing_tests" })
                                }
                                ("project", "pass") => json!({ "ok": true, "status": "PASS" }),
                                ("project", "bare") => json!({ "ok": true }),
                                ("project", _) => json!({ "revision": 1, "ok": true }),
                                _ => json!({ "ok": true }),
                            }
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    if w.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

async fn run_scripted_chat(
    control: String,
    steps: Vec<provider::ScriptStep>,
    max_rounds: u32,
) -> (Arc<Mutex<HostState>>, ModelConfig, String) {
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = c0_chat_project("continue");
    let root = project.workspace_path.clone();
    let mut model_cfg = ModelConfig::scripted(steps);
    model_cfg.max_rounds = max_rounds;
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));
    let (code, body) = handle_chat_post(&state, &json!({ "message": "keep going" })).await;
    assert_eq!(code, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (state, model_cfg, root)
}

#[tokio::test]
async fn scripted_turn_resumes_after_investigate_and_stops_on_done() {
    let control = project_case_mcp().await;
    let (state, model_cfg, root) = run_scripted_chat(
        control,
        vec![
            continue_text("I'll investigate"),
            continue_tool("read_memory", ""),
            continue_text("done"),
        ],
        8,
    )
    .await;
    let log = model_cfg.script_log_snapshot();
    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(log.len(), 3);
    assert_eq!(nudge_hits(&log[..1]), 0);
    assert_eq!(nudge_hits(std::slice::from_ref(log.last().unwrap())), 1);
    assert!(tools.iter().all(|t| !t.is_empty()));
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "done");
    assert!(!st.run.proposed);
    assert_eq!(st.last_model_rounds, 3);
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn finished_sentence_does_not_start_another_burst() {
    let control = project_case_mcp().await;
    let (state, model_cfg, root) = run_scripted_chat(
        control,
        vec![continue_text("Regression test and fix are both in.")],
        8,
    )
    .await;
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 1);
    assert_eq!(nudge_hits(&log), 0);
    assert_eq!(model_cfg.pending_script_steps(), 0);
    let st = state.lock().await;
    assert_eq!(
        st.chat.last().unwrap().text,
        "Regression test and fix are both in."
    );
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn four_continuations_then_a_final_with_tools_removed() {
    let control = project_case_mcp().await;
    let steps: Vec<provider::ScriptStep> =
        (0..6).map(|_| continue_text("I will continue")).collect();
    let (state, model_cfg, root) = run_scripted_chat(control, steps, 1).await;
    let log = model_cfg.script_log_snapshot();
    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(
        log.len(),
        6,
        "five idle closers (four continuations), then a stripped final"
    );
    assert_eq!(tools.len(), 6);
    assert!(tools[..5].iter().all(|t| !t.is_empty()));
    assert!(tools.last().unwrap().is_empty());
    let last_nudges = log
        .last()
        .unwrap()
        .iter()
        .filter(|m| {
            m.content
                .as_deref()
                .unwrap_or("")
                .contains("Continue this same turn.")
        })
        .count();
    assert_eq!(last_nudges, 4);
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "I will continue");
    assert_eq!(st.last_model_rounds, 6);
    assert_eq!(model_cfg.pending_script_steps(), 0);
    assert!(!st.run.proposed);
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn tool_bursts_do_not_stop_at_four_continuations_before_turn_cap() {
    let control = project_case_mcp().await;
    // 12 tool calls with max_rounds=2 requires 6 bursts (5 burst boundaries),
    // which exceeds MAX_CONTINUATIONS (4) but stays well below MAX_TURN_MODEL_ROUNDS.
    let mut steps: Vec<provider::ScriptStep> =
        (0..12).map(|_| continue_tool("read_memory", "")).collect();
    steps.push(continue_text("done after 12 tool calls"));
    let (state, model_cfg, root) = run_scripted_chat(control, steps, 2).await;
    let log = model_cfg.script_log_snapshot();
    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(log.len(), 13);
    assert!(tools.iter().all(|t| !t.is_empty()));
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "done after 12 tool calls");
    assert_eq!(st.last_model_rounds, 13);
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn turn_round_cap_then_a_final_with_tools_removed() {
    let control = project_case_mcp().await;
    let cap = crate::turn::MAX_TURN_MODEL_ROUNDS as usize;
    let mut steps = Vec::new();
    for _ in 0..cap {
        steps.push(continue_tool("read_memory", ""));
    }
    steps.push(continue_text("I will continue"));
    let (state, model_cfg, root) = run_scripted_chat(control, steps, cap as u32).await;
    let log = model_cfg.script_log_snapshot();
    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(log.len(), cap + 1);
    assert!(tools[..cap].iter().all(|t| !t.is_empty()));
    assert!(tools[cap].is_empty());
    assert_eq!(nudge_hits(&log), 0);
    // Warned once, four rounds before the cap, and told to write the closing reply.
    let warned: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, msgs)| {
            msgs.last()
                .and_then(|m| m.content.as_deref())
                .is_some_and(|c| c.starts_with("Round budget:"))
        })
        .map(|(i, _)| i)
        .collect();
    assert_eq!(warned, vec![cap - 4]);
    let closer = log[cap]
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(closer.contains("tools are now disabled"), "{closer}");
    assert_eq!(model_cfg.pending_script_steps(), 0);
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "I will continue");
    assert_eq!(st.last_model_rounds, cap as u32 + 1);
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn user_stop_cancels_before_the_next_burst() {
    let control = project_case_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let project = c0_chat_project("continue-stop");
    let root = project.workspace_path.clone();
    let mut model_cfg = ModelConfig::scripted(vec![
        provider::ScriptStep {
            text: Some("I will continue".into()),
            delay_ms: Some(1500),
            ..Default::default()
        },
        continue_text("done"),
    ]);
    model_cfg.max_rounds = 8;
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));
    let (code, body) = handle_chat_post(&state, &json!({ "message": "go" })).await;
    assert_eq!(code, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !model_cfg.script_log_snapshot().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "model call never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state.lock().await.cancel.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if state.lock().await.turn.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "stopped turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(model_cfg.script_log_snapshot().len(), 1);
    assert_eq!(model_cfg.pending_script_steps(), 1);
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "Turn stopped.");
    assert_eq!(st.chat.last().unwrap().status.as_deref(), Some("stopped"));
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn accepted_project_stops_the_turn_without_another_burst() {
    let control = project_case_mcp().await;
    let (state, model_cfg, root) = run_scripted_chat(
        control,
        vec![
            continue_tool("project", "ok"),
            continue_text("I'll investigate"),
            continue_text("done"),
        ],
        8,
    )
    .await;
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 2);
    assert_eq!(nudge_hits(&log), 0);
    assert_eq!(model_cfg.pending_script_steps(), 1);
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "I'll investigate");
    assert!(st.run.proposed);
    assert_eq!(st.run.proposed_revision, Some(1));
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn failing_test_and_stub_pass_do_not_stop_or_propose() {
    for case in ["fail", "pass", "bare"] {
        let control = project_case_mcp().await;
        let (state, model_cfg, root) = run_scripted_chat(
            control,
            vec![
                continue_tool("project", case),
                continue_text("I'll investigate"),
                continue_text("done"),
            ],
            8,
        )
        .await;
        let log = model_cfg.script_log_snapshot();
        assert_eq!(log.len(), 3, "{case}");
        assert_eq!(nudge_hits(&log), 1, "{case}");
        assert_eq!(model_cfg.pending_script_steps(), 0, "{case}");
        let st = state.lock().await;
        assert_eq!(st.chat.last().unwrap().text, "done", "{case}");
        assert!(!st.run.proposed, "{case}");
        drop(st);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn tool_calls_past_the_budget_start_another_burst() {
    let control = project_case_mcp().await;
    let mut steps = Vec::new();
    for _ in 0..6 {
        steps.push(continue_tool("read_memory", ""));
    }
    steps.push(continue_text("done"));
    let (state, model_cfg, root) = run_scripted_chat(control, steps, 2).await;
    let log = model_cfg.script_log_snapshot();
    let tools = model_cfg.script_tools_snapshot();
    assert_eq!(
        log.len(),
        7,
        "three bursts of two tool rounds, then the closer"
    );
    assert!(
        tools.iter().all(|t| !t.is_empty()),
        "tools stay on after the budget"
    );
    assert_eq!(nudge_hits(std::slice::from_ref(log.last().unwrap())), 3);
    assert_eq!(model_cfg.pending_script_steps(), 0);
    let st = state.lock().await;
    assert_eq!(st.chat.last().unwrap().text, "done");
    assert_eq!(st.run.rounds.budget, 2);
    assert_eq!(st.last_model_rounds, 7);
    drop(st);
    let _ = std::fs::remove_dir_all(root);
}

/// Issue #173: a chat message with a workspace file and an image reaches the scripted
/// (vision) model as text plus an image content part, the user message keeps attachment
/// metadata only, the bytes can be fetched back, and bad attachments are a clean 400.
#[tokio::test]
async fn chat_attachments_reach_the_model_persist_as_metadata_and_reject_cleanly() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![provider::ScriptStep {
        text: Some("I see the screenshot.".into()),
        ..Default::default()
    }];
    let model_cfg = ModelConfig::scripted(steps);
    let log = Arc::clone(&model_cfg.script_log);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg);
    st.surface_url = surface_url;
    let project = c0_chat_project("attach");
    let root = std::path::PathBuf::from(&project.workspace_path);
    std::fs::write(root.join("bugsum.c"), "int sum(int *p) { return *p; }\n").unwrap();
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));

    let png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
        0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89,
    ];
    let png_b64 = crate::attachments::base64_encode(png);

    // Rejected: nothing recorded, clear message.
    let (code, body) = handle_chat_post(
        &state,
        &json!({
            "message": "look",
            "attachments": [{ "kind": "image", "label": "x.txt", "data": crate::attachments::base64_encode(b"text") }]
        }),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["error"], "attachment_rejected");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("PNG, JPEG, WebP or GIF"));
    assert!(
        state.lock().await.chat.is_empty(),
        "a rejected send records nothing"
    );

    let (code, body) = handle_chat_post(
        &state,
        &json!({
            "message": "why does this crash?",
            "attachments": [
                { "kind": "workspace_file", "path": "bugsum.c" },
                { "kind": "image", "label": "crash.png", "media_type": "image/png", "data": png_b64 },
            ]
        }),
    )
    .await;
    assert_eq!(code, 200, "{body}");

    let deadline = Instant::now() + Duration::from_secs(5);
    while state.lock().await.turn.is_some() {
        assert!(Instant::now() < deadline, "turn never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The model saw the file text and the image as a content part.
    let rounds = log.lock().unwrap().clone();
    let last_user = rounds[0]
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .expect("user message")
        .clone();
    let text = last_user.content.clone().unwrap_or_default();
    assert!(text.contains("why does this crash?"));
    assert!(
        text.contains("int sum(int *p)"),
        "workspace file inlined: {text}"
    );
    assert_eq!(last_user.images.len(), 1);
    assert_eq!(last_user.images[0].media_type, "image/png");
    let wire = provider::wire_messages(std::slice::from_ref(&last_user));
    assert_eq!(wire[0]["content"][1]["type"], "image_url");
    assert!(wire[0]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    let images_sent: usize = rounds[0].iter().map(|m| m.images.len()).sum();
    assert_eq!(images_sent, 1, "the image is sent once per request");

    // Metadata only on the message; the bytes come back from /chat/attachment.
    let (img_id, user_json) = {
        let st = state.lock().await;
        let user = st.chat.iter().find(|m| m.role == "user").unwrap();
        assert_eq!(user.text, "why does this crash?");
        assert_eq!(user.attachments.len(), 2);
        let img = user.attachments.iter().find(|a| a.is_image()).unwrap();
        assert!(img
            .staged
            .as_deref()
            .unwrap()
            .starts_with(".petard/attachments/"));
        (img.id.clone(), serde_json::to_string(user).unwrap())
    };
    assert!(!user_json.contains(&png_b64), "no image bytes in chat.json");
    let (code, got) = handle_chat_attachment(&state, &format!("id={img_id}")).await;
    assert_eq!(code, 200, "{got}");
    assert_eq!(got["data"], png_b64);
    let (code, _) = handle_chat_attachment(&state, "id=att-unknown").await;
    assert_eq!(code, 404);
}

/// The system message plus the per-turn host context message of one model request, in order.
fn turn_prompt(messages: &[provider::ChatMsg]) -> String {
    messages
        .iter()
        .filter(|m| {
            m.role == "system"
                || m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(crate::turn::TURN_CONTEXT_HEADER))
        })
        .filter_map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

async fn wait_turn_idle(state: &Arc<Mutex<HostState>>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        {
            let st = state.lock().await;
            if st.turn.is_none() && !st.compacting {
                return;
            }
        }
        assert!(Instant::now() < deadline, "turn or summary never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_turn_sends_its_message_once_after_a_stable_system_prefix() {
    let (control, _mcp) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let model_cfg = ModelConfig::scripted(vec![
        provider::ScriptStep {
            text: Some("first answer".into()),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("second answer".into()),
            ..Default::default()
        },
    ]);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("stable-prefix"));
    let state = Arc::new(Mutex::new(st));
    for msg in ["UNIQUE_FIRST_QUESTION", "UNIQUE_SECOND_QUESTION"] {
        let (code, body) = handle_chat_post(&state, &json!({ "message": msg })).await;
        assert_eq!(code, 200, "{body}");
        wait_turn_idle(&state).await;
    }
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 2, "{log:?}");
    let text = |m: &provider::ChatMsg| m.content.clone().unwrap_or_default();
    let second = &log[1];
    let count = |needle: &str| {
        second
            .iter()
            .filter(|m| m.role == "user" && text(m).contains(needle))
            .count()
    };
    assert_eq!(
        count("UNIQUE_SECOND_QUESTION"),
        1,
        "the new message is sent once"
    );
    assert_eq!(
        count("UNIQUE_FIRST_QUESTION"),
        1,
        "the earlier one is replayed once"
    );
    // Message 0 is byte-identical across turns: the cached prefix.
    assert_eq!(text(&log[0][0]), text(&second[0]));
    assert!(!text(&second[0]).contains(crate::turn::TURN_CONTEXT_HEADER));
    // The per-turn host context sits right before the newest user message.
    let n = second.len();
    assert!(text(&second[n - 2]).starts_with(crate::turn::TURN_CONTEXT_HEADER));
    assert!(text(&second[n - 1]).contains("UNIQUE_SECOND_QUESTION"));
    // The replayed history follows message 0 in order.
    assert!(text(&second[1]).contains("UNIQUE_FIRST_QUESTION"));
    assert!(text(&second[2]).contains("first answer"));
}

#[tokio::test]
async fn summarize_replaces_older_turns_reusing_the_cached_prefix() {
    let (control, _mcp) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let mut steps: Vec<provider::ScriptStep> = (1..=3)
        .map(|i| provider::ScriptStep {
            text: Some(format!("answer {i}")),
            ..Default::default()
        })
        .collect();
    steps.push(provider::ScriptStep {
        text: Some("## Goal\nSHORT_SUMMARY_MARKER".into()),
        ..Default::default()
    });
    steps.push(provider::ScriptStep {
        text: Some("after summary".into()),
        ..Default::default()
    });
    let model_cfg = ModelConfig::scripted(steps);
    let project = c0_chat_project("summarize");
    let root = std::path::PathBuf::from(&project.workspace_path);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(project);
    let state = Arc::new(Mutex::new(st));

    // Nothing to compact yet.
    let (code, body) = crate::compact::handle_summarize(&state, &json!({})).await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"], "nothing_to_compact");

    for q in ["TURN_ONE_Q", "TURN_TWO_Q", "TURN_THREE_Q"] {
        let (code, body) = handle_chat_post(&state, &json!({ "message": q })).await;
        assert_eq!(code, 200, "{body}");
        wait_turn_idle(&state).await;
    }
    let before = state.lock().await.chat.len();
    assert_eq!(before, 6);

    let (code, body) = crate::compact::handle_summarize(&state, &json!({})).await;
    assert_eq!(code, 202, "{body}");
    assert_eq!(
        body["cache"], "warm",
        "the last turn was just now on this model"
    );
    assert_eq!(
        body["replacing"], 2,
        "turn one goes; the last two turns stay"
    );
    // A turn cannot start while summarizing.
    let (code, _) = handle_chat_post(&state, &json!({ "message": "too soon" })).await;
    assert_eq!(code, 409);
    wait_turn_idle(&state).await;

    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 4);
    let text = |m: &provider::ChatMsg| m.content.clone().unwrap_or_default();
    let summary_req = &log[3];
    assert_eq!(
        text(&summary_req[0]),
        text(&log[2][0]),
        "same system message as the last turn"
    );
    assert!(text(summary_req.last().unwrap()).contains("The host is compacting this conversation"));
    // The whole conversation is replayed, in the same order the turns replay it.
    for (i, want) in [
        "TURN_ONE_Q",
        "answer 1",
        "TURN_TWO_Q",
        "answer 2",
        "TURN_THREE_Q",
        "answer 3",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            text(&summary_req[i + 1]).contains(want),
            "{i}: {summary_req:?}"
        );
    }

    {
        let st = state.lock().await;
        assert!(st.compaction_error.is_none(), "{:?}", st.compaction_error);
        let chat = &st.chat;
        assert_eq!(chat.len(), 5, "summary + two kept turns");
        assert!(chat[0].is_summary());
        assert!(chat[0].text.contains("SHORT_SUMMARY_MARKER"));
        let info = chat[0].compaction.as_ref().expect("compaction info");
        assert_eq!(info.replaced_messages, 2);
        assert_eq!(info.kept_tail_turns, 2);
        assert_eq!(info.cache, "warm");
        let archive = root.join(info.archive.as_deref().expect("archived"));
        let archived: Vec<ChatMessage> =
            serde_json::from_str(&std::fs::read_to_string(archive).unwrap()).unwrap();
        assert_eq!(archived.len(), 2);
        assert_eq!(archived[0].text, "TURN_ONE_Q");
        assert_eq!(chat[1].text, "TURN_TWO_Q");
        // Persisted with the summary first.
        let saved = crate::project_store::load_project_chat(&root);
        assert!(saved[0].is_summary());
    }

    // The next turn replays the summary first, then the kept turns.
    let (code, body) = handle_chat_post(&state, &json!({ "message": "TURN_FOUR_Q" })).await;
    assert_eq!(code, 200, "{body}");
    wait_turn_idle(&state).await;
    let log = model_cfg.script_log_snapshot();
    let next = &log[4];
    assert!(text(&next[1]).starts_with(crate::compact::SUMMARY_HEADER));
    assert!(text(&next[1]).contains("SHORT_SUMMARY_MARKER"));
    assert!(text(&next[2]).contains("TURN_TWO_Q"));
    assert!(!next.iter().any(|m| text(m).contains("TURN_ONE_Q")));
}

#[tokio::test]
async fn auto_summarize_runs_before_a_turn_that_would_pass_the_limit() {
    let (control, _mcp) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let usage = |prompt: u32| {
        Some(provider::TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: 100,
            total_tokens: prompt + 100,
            reasoning_tokens: None,
            cached_tokens: None,
        })
    };
    let steps = vec![
        provider::ScriptStep {
            text: Some("answer 1".into()),
            usage: usage(1_000),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("answer 2".into()),
            usage: usage(6_000),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("## Goal\nAUTO_SUMMARY_MARKER".into()),
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("answer 3".into()),
            ..Default::default()
        },
    ];
    let mut model_cfg = ModelConfig::scripted(steps);
    // A 10k window: the auto limit is min(80%, window - 16k reserve floored at 50%) = 5000.
    model_cfg.context_window_tokens = Some(10_000);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("auto-summary"));
    let state = Arc::new(Mutex::new(st));
    assert_eq!(
        state.lock().await.snapshot()["auto_summarize"]["limit_tokens"],
        5_000
    );
    for q in ["AUTO_ONE", "AUTO_TWO"] {
        let (code, body) = handle_chat_post(&state, &json!({ "message": q })).await;
        assert_eq!(code, 200, "{body}");
        wait_turn_idle(&state).await;
    }
    assert!(
        state.lock().await.chat.iter().all(|m| !m.is_summary()),
        "under the limit"
    );

    // The last request was 6100 tokens: the next one starts by summarizing turn one.
    let (code, body) = handle_chat_post(&state, &json!({ "message": "AUTO_THREE" })).await;
    assert_eq!(code, 200, "{body}");
    wait_turn_idle(&state).await;
    let log = model_cfg.script_log_snapshot();
    assert_eq!(log.len(), 4, "two turns, the summary, the third turn");
    let text = |m: &provider::ChatMsg| m.content.clone().unwrap_or_default();
    let summary_req = &log[2];
    assert!(text(summary_req.last().unwrap()).contains("The host is compacting"));
    assert!(
        !summary_req.iter().any(|m| text(m).contains("AUTO_THREE")),
        "the turn being worked is not summarized"
    );
    let third = &log[3];
    assert!(text(&third[1]).contains("AUTO_SUMMARY_MARKER"));
    assert!(
        text(&third[2]).contains("AUTO_TWO"),
        "the turn before stays verbatim"
    );
    assert!(!third.iter().any(|m| text(m).contains("AUTO_ONE")));
    let st = state.lock().await;
    let info = st.chat[0].compaction.as_ref().expect("summary first");
    assert!(info.automatic);
    assert_eq!(
        info.tokens_before,
        Some(6_100 + "AUTO_THREE".len() as u32 / 4)
    );
    assert!(st.chat.iter().any(|m| m.text == "answer 3"));
}

#[tokio::test]
async fn auto_summarize_mid_turn_keeps_the_turns_own_messages() {
    let (control, _mcp) = recording_mcp().await;
    let model_cfg = ModelConfig::scripted(vec![provider::ScriptStep {
        text: Some("MID_SUMMARY".into()),
        ..Default::default()
    }]);
    let mut cfg = model_cfg.clone();
    cfg.context_window_tokens = Some(10_000);
    let mut st = HostState::new(control, std::env::temp_dir(), cfg);
    st.project = Some(c0_chat_project("auto-mid"));
    for (role, text) in [
        ("user", "OLD_Q1"),
        ("assistant", "OLD_A1"),
        ("user", "OLD_Q2"),
        ("assistant", "OLD_A2"),
        ("user", "CURRENT_Q"),
    ] {
        st.push_chat_msg(role, text.into(), Some("final"), None);
    }
    st.push_chat_msg("assistant", "Running".into(), Some("running"), None);
    let system = "SYSTEM".to_string();
    let messages = vec![
        provider::ChatMsg::system(system.clone()),
        provider::ChatMsg::user("OLD_Q1"),
        provider::ChatMsg::assistant_text("OLD_A1"),
        provider::ChatMsg::user("OLD_Q2"),
        provider::ChatMsg::assistant_text("OLD_A2"),
        provider::ChatMsg::user("CURRENT_Q"),
        provider::ChatMsg::assistant_text("calling a tool"),
        provider::ChatMsg::tool_result("c1", "BIG_TOOL_OUTPUT"),
    ];
    st.last_request = Some(crate::compact::RequestShape {
        model: st.summary_config().model,
        system,
        tools: Vec::new(),
        at: Instant::now(),
        tokens: 9_000,
        messages_len: 6,
        completion_tokens: 0,
        cached_tokens: None,
        since_chars: 0,
    });
    let state = Arc::new(Mutex::new(st));
    let mut guard = crate::compact::TurnGuard::default();
    let (rebuilt, start) = crate::compact::auto_mid_turn(&state, &messages, 5, false, &mut guard)
        .await
        .expect("over the limit: summarized");
    let text = |m: &provider::ChatMsg| m.content.clone().unwrap_or_default();
    assert_eq!(
        text(&rebuilt[0]),
        "SYSTEM",
        "the system message is unchanged"
    );
    assert!(text(&rebuilt[1]).contains("MID_SUMMARY"));
    assert!(
        text(&rebuilt[2]).contains("OLD_Q2"),
        "the turn before stays verbatim"
    );
    assert_eq!(start, 4);
    assert_eq!(
        rebuilt[start..].iter().map(text).collect::<Vec<_>>(),
        ["CURRENT_Q", "calling a tool", "BIG_TOOL_OUTPUT"],
        "this turn's own messages are untouched"
    );
    let st = state.lock().await;
    assert!(st.chat[0].is_summary());
    assert!(st.chat.iter().any(|m| m.text == "CURRENT_Q"));
    assert!(!st.compacting);
}

/// Worker model calls carry the worker system prompt; everything else is the coordinator.
fn is_worker_call(raw: &str) -> bool {
    raw.contains("You are Petard worker")
}

fn coordinator_bodies(bodies: &[Value]) -> Vec<String> {
    bodies
        .iter()
        .map(Value::to_string)
        .filter(|b| !is_worker_call(b))
        .collect()
}

// A foreground `spawn_agent` blocks until the worker answers and returns its report as
// the tool result, instead of "running" plus a separate wait.
#[tokio::test]
async fn foreground_worker_report_is_the_spawn_tool_result() {
    let coord = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&coord);
    let (reply, bodies) = capture(Arc::new(move |_idx, raw: &str| {
        if is_worker_call(raw) {
            return text_reply("WORKER-FINDING: comm_timer_delete frees a live event");
        }
        match c.fetch_add(1, Ordering::SeqCst) {
            0 => tool_reply(&[(
                "spawn_agent",
                json!({ "role": "researcher", "task": "audit util/netevent.c" }),
            )]),
            _ => text_reply("The worker found the free of a live event."),
        }
    }));
    let r = rig(reply, false, false).await;
    r.start("find the bug").await;
    r.finished().await;
    assert_eq!(
        last_assistant(&r).await.0,
        "The worker found the free of a live event."
    );
    let coord_bodies = coordinator_bodies(&bodies.lock().unwrap());
    assert_eq!(coord_bodies.len(), 2, "one round to spawn, one to answer");
    let second = &coord_bodies[1];
    assert!(second.contains("WORKER-FINDING"), "{second}");
    assert!(
        second.contains("answered"),
        "stop reason reaches the coordinator: {second}"
    );
    assert!(
        !second.contains("[worker report]"),
        "not delivered twice: {second}"
    );
}

// A background worker still running when the coordinator wants to finish: the host waits
// for it and hands its report over, so the final answer can use it.
#[tokio::test]
async fn turn_waits_for_background_workers_and_delivers_their_reports() {
    let coord = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&coord);
    let (reply, bodies) = capture(Arc::new(move |_idx, raw: &str| {
        if is_worker_call(raw) {
            // Slower than the coordinator's next round.
            std::thread::sleep(std::time::Duration::from_millis(400));
            return text_reply("WORKER-FINDING: the ring links to itself");
        }
        match c.fetch_add(1, Ordering::SeqCst) {
            0 => tool_reply(&[(
                "spawn_agent",
                json!({ "role": "researcher", "task": "audit evmap", "background": true }),
            )]),
            1 => text_reply("Waiting on the researcher."),
            _ => text_reply("Final answer using the worker report."),
        }
    }));
    let r = rig(reply, false, false).await;
    r.start("find the bug").await;
    r.finished().await;
    assert_eq!(
        last_assistant(&r).await.0,
        "Final answer using the worker report."
    );
    let coord_bodies = coordinator_bodies(&bodies.lock().unwrap());
    let last = coord_bodies.last().unwrap();
    assert!(last.contains("[worker report]"), "{last}");
    assert!(last.contains("WORKER-FINDING"), "{last}");
    assert!(
        last.contains("Your background workers have finished"),
        "{last}"
    );
}

// Polling `wait_agents` with the same arguments is waiting, not looping: the turn stall
// detector must not warn about it or close the turn.
#[tokio::test]
async fn polling_wait_agents_is_not_a_stall() {
    let coord = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&coord);
    let (reply, bodies) = capture(Arc::new(move |_idx, raw: &str| {
        if is_worker_call(raw) {
            return text_reply("WORKER-FINDING: done");
        }
        match c.fetch_add(1, Ordering::SeqCst) {
            0 => tool_reply(&[(
                "spawn_agent",
                json!({ "role": "researcher", "task": "audit evmap", "background": true }),
            )]),
            1..=6 => tool_reply(&[(
                "wait_agents",
                json!({ "agent_ids": ["researcher-1"], "timeout_secs": 1 }),
            )]),
            _ => text_reply("Final answer after polling."),
        }
    }));
    let r = rig(reply, false, false).await;
    r.start("find the bug").await;
    r.finished().await;
    assert_eq!(last_assistant(&r).await.0, "Final answer after polling.");
    let coord_bodies = coordinator_bodies(&bodies.lock().unwrap());
    assert_eq!(coord_bodies.len(), 8, "every poll round ran");
    assert!(
        coord_bodies
            .iter()
            .all(|b| !b.contains("You are not making progress")),
        "no stall warning for polling"
    );
}

/// Retry and edit-and-resend (#269): `rewind_to` drops that prompt and everything after it,
/// then the turn runs again; the model never sees the dropped turns.
#[tokio::test]
async fn chat_rewind_retries_and_edits_a_prompt() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let reply = |text: &str| provider::ScriptStep {
        text: Some(text.into()),
        ..Default::default()
    };
    let steps = vec![
        reply("first answer"),
        reply("second answer"),
        reply("retried answer"),
        reply("edited answer"),
    ];
    let model_cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("rewind"));
    let state = Arc::new(Mutex::new(st));

    let wait_turns = |n: u64| {
        let state = Arc::clone(&state);
        async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                {
                    let st = state.lock().await;
                    if st.turns_completed >= n && st.turn.is_none() {
                        return;
                    }
                }
                assert!(Instant::now() < deadline, "turn {n} never finished");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    let users = |st: &HostState| -> Vec<String> {
        st.chat
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.text.clone())
            .collect()
    };

    let (c, one) = handle_chat_post(&state, &json!({ "message": "one" })).await;
    assert_eq!(c, 200, "{one}");
    wait_turns(1).await;
    let (c, two) = handle_chat_post(&state, &json!({ "message": "two" })).await;
    assert_eq!(c, 200, "{two}");
    wait_turns(2).await;
    let one_id = one["message_id"].as_u64().unwrap();
    let two_id = two["message_id"].as_u64().unwrap();

    // Only a user prompt in the thread can be rewound to.
    let asst = two["assistant_message_id"].as_u64().unwrap();
    // Review feedback is a user message too, but not a prompt to rerun.
    let review = {
        let mut st = state.lock().await;
        st.push_chat_msg(
            "user",
            "Rejected: keep the bounds check".into(),
            Some("review"),
            None,
        )
    };
    for bad in [asst, review, 9999] {
        let (c, b) = handle_chat_post(&state, &json!({ "rewind_to": bad })).await;
        assert_eq!(c, 404, "{b}");
        assert_eq!(b["error"], "rewind_target_not_found");
    }
    // Nor can a rewind cut review feedback out of the thread: it is a human gate's record.
    for id in [one_id, two_id] {
        let (c, b) = handle_chat_post(&state, &json!({ "rewind_to": id })).await;
        assert_eq!(c, 409, "{b}");
        assert_eq!(b["error"], "rewind_past_review");
    }
    state.lock().await.chat.retain(|m| m.id != review);
    // An Approve note (role system) is a review record too.
    let approve = state.lock().await.push_chat_msg(
        "system",
        "Approved revision 2".into(),
        Some("review"),
        None,
    );
    let (c, b) = handle_chat_post(&state, &json!({ "rewind_to": two_id })).await;
    assert_eq!(
        (c, b["error"].as_str()),
        (409, Some("rewind_past_review")),
        "{b}"
    );
    state.lock().await.chat.retain(|m| m.id != approve);
    assert_eq!(
        users(&*state.lock().await),
        ["one", "two"],
        "a refused rewind keeps the thread"
    );

    // Retry: the last prompt again, as written.
    let (c, b) = handle_chat_post(&state, &json!({ "rewind_to": two_id })).await;
    assert_eq!(c, 200, "{b}");
    assert_eq!(b["rewound_messages"], 2);
    wait_turns(3).await;
    {
        let st = state.lock().await;
        assert_eq!(users(&st), ["one", "two"]);
        let last = st.chat.last().unwrap();
        assert_eq!(last.text, "retried answer");
        assert!(!st.chat.iter().any(|m| m.text == "second answer"));
    }

    // Edit and resend an earlier prompt: the later turns leave the thread.
    let (c, b) = handle_chat_post(&state, &json!({ "rewind_to": one_id, "message": "uno" })).await;
    assert_eq!(c, 200, "{b}");
    assert_eq!(b["rewound_messages"], 4);
    wait_turns(4).await;
    {
        let st = state.lock().await;
        assert_eq!(users(&st), ["uno"]);
        assert_eq!(st.chat.last().unwrap().text, "edited answer");
    }

    let log = model_cfg.script_log_snapshot();
    let said = |i: usize, s: &str| {
        log[i]
            .iter()
            .filter(|m| m.content.as_deref().is_some_and(|c| c.contains(s)))
            .count()
    };
    assert_eq!(
        said(2, "second answer"),
        0,
        "Retry never replays the dropped answer"
    );
    assert_eq!(said(2, "first answer"), 1);
    assert_eq!(
        said(3, "first answer"),
        0,
        "an edit replays nothing after its prompt"
    );
    assert_eq!(said(3, "two"), 0);
    assert_eq!(said(3, "uno"), 1);
}

/// `GET /context` (#266) describes the next request exactly: its system message, the
/// per-turn context message, the replayed history and the tools match what two scripted
/// turns actually sent.
#[tokio::test]
async fn context_sections_match_the_request_a_turn_sends() {
    let (control, _mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let reply = |text: &str| provider::ScriptStep {
        text: Some(text.into()),
        ..Default::default()
    };
    let model_cfg = ModelConfig::scripted(vec![reply("first answer"), reply("second answer")]);
    let mut st = HostState::new(control, std::env::temp_dir(), model_cfg.clone());
    st.surface_url = surface_url;
    st.project = Some(c0_chat_project("context-view"));
    // A started external MCP server (#165): its tools are sent and counted on their own row.
    st.mcp_ext.project_id = Some("context-view".into());
    st.mcp_ext
        .servers
        .insert("gh".into(), crate::mcp_ext::fake_server("gh").await);
    let state = Arc::new(Mutex::new(st));
    let wait_turns = |n: u64| {
        let state = Arc::clone(&state);
        async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                {
                    let st = state.lock().await;
                    if st.turns_completed >= n && st.turn.is_none() {
                        return;
                    }
                }
                assert!(Instant::now() < deadline, "turn {n} never finished");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    let chars = |m: &provider::ChatMsg| {
        m.content.as_deref().map_or(0, str::len)
            + m.tool_calls.as_ref().map_or(0, |c| c.to_string().len())
    };

    let mut seen = Vec::new();
    for (n, prompt) in [(1u64, "hello"), (2, "again")] {
        seen.push(crate::context_view::sections(&state).await);
        let (c, b) = handle_chat_post(&state, &json!({ "message": prompt })).await;
        assert_eq!(c, 200, "{b}");
        wait_turns(n).await;
    }
    let log = model_cfg.script_log_snapshot();
    let sent_tools = model_cfg.script_tools_snapshot();
    for (i, s) in seen.iter().enumerate() {
        let req = &log[i];
        assert_eq!(
            req[0].content.as_deref(),
            Some(s.system.as_str()),
            "turn {i}: system"
        );
        let ctx_at = req
            .iter()
            .position(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(crate::turn::TURN_CONTEXT_HEADER))
            })
            .expect("a turn-context message");
        assert_eq!(
            chars(&req[ctx_at]),
            s.context_pack + s.facts + s.index + s.constraints,
            "turn {i}: turn context"
        );
        let replayed: usize = req[1..ctx_at].iter().map(chars).sum();
        assert_eq!(
            replayed,
            s.messages + s.summary,
            "turn {i}: replayed history"
        );
        let mut want: Vec<&str> = s.tools.iter().map(|t| t.0.as_str()).collect();
        let mut got: Vec<&str> = sent_tools[i].iter().map(String::as_str).collect();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(want, got, "turn {i}: tools");
    }
    assert!(
        seen[0]
            .tools
            .iter()
            .any(|t| t.0 == "mcp__gh__search_code" && t.1 == "external"),
        "external tools are listed under their own provider"
    );
    assert_eq!(
        seen[0].messages, 0,
        "nothing to replay before the first turn"
    );
    assert!(seen[1].messages > 0);

    // The route: rows add up to the used total.
    let (code, body) = crate::context_view::handle_context(&state).await;
    assert_eq!(code, 200, "{body}");
    let sum: i64 = body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["tokens"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, body["used_tokens"].as_i64().unwrap(), "{body}");
    assert_eq!(body["measured"], false);
    let external = body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "external_tools")
        .expect("an External MCP tools row");
    assert!(external["tokens"].as_i64().unwrap() > 0, "{body}");

    // With a measured request size, a Calibration row takes the gap.
    state.lock().await.last_prompt_tokens = Some(9_000);
    let (_, body) = crate::context_view::handle_context(&state).await;
    let rows = body["rows"].as_array().unwrap();
    let sum: i64 = rows.iter().map(|r| r["tokens"].as_i64().unwrap()).sum();
    assert_eq!(
        (sum, body["used_tokens"].as_i64()),
        (9_000, Some(9_000)),
        "{body}"
    );
    assert!(rows.iter().any(|r| r["id"] == "calibration"));
    assert_eq!(
        body["until_auto_summarize"].as_u64(),
        body["auto_summarize"]["limit_tokens"]
            .as_u64()
            .map(|l| l - 9_000)
    );

    // A new chat forgets the old request's size: the headline is the estimate again.
    state.lock().await.last_request = Some(crate::compact::RequestShape {
        model: "scripted".into(),
        system: String::new(),
        tools: Vec::new(),
        at: Instant::now(),
        tokens: 50_000,
        messages_len: 4,
        completion_tokens: 1_200,
        cached_tokens: Some(30_000),
        since_chars: 403,
    });
    let (_, body) = crate::context_view::handle_context(&state).await;
    // What the turn appended since is on top of the measured size, as auto-summarize sees it
    // (chars / 4, floored like its projection).
    assert_eq!(body["used_tokens"].as_u64(), Some(50_100), "{body}");
    let rows = body["rows"].as_array().unwrap();
    let since = rows
        .iter()
        .find(|r| r["id"] == "since_last_request")
        .unwrap();
    assert_eq!(since["tokens"].as_u64(), Some(100));
    let sum: i64 = rows.iter().map(|r| r["tokens"].as_i64().unwrap()).sum();
    assert_eq!(sum, 50_100, "{body}");
    assert_eq!(
        body["last_request"]["completion_tokens"].as_u64(),
        Some(1_200)
    );
    assert_eq!(body["last_request"]["cached_tokens"].as_u64(), Some(30_000));
    // Used, the auto-summarize buffer and free space fill the window.
    let window = body["window_tokens"].as_u64().unwrap();
    let limit = body["auto_summarize"]["limit_tokens"].as_u64().unwrap();
    let space = body["space"].as_array().unwrap();
    assert_eq!(space[0]["id"], "auto_summarize_buffer");
    assert_eq!(space[0]["tokens"].as_u64(), Some(window - limit));
    assert_eq!(space[1]["id"], "free");
    assert_eq!(space[1]["tokens"].as_u64(), Some(limit - 50_100));
    assert!(body["facts_entries"].is_array() && body["index_files"].is_array());
    let (code, _) = handle_chat_clear(&state).await;
    assert_eq!(code, 200);
    let (_, body) = crate::context_view::handle_context(&state).await;
    assert_eq!(body["measured"], false, "{body}");
    assert_eq!(body["used_tokens"], body["estimated_tokens"], "{body}");
}

/// One scripted turn for the fast lane (#378): `(round models, hand-off reason, placeholder model)`.
async fn fast_lane_turn(
    text: &str,
    steps: Vec<provider::ScriptStep>,
    setup: impl FnOnce(&mut HostState),
) -> (Vec<String>, Option<String>, Option<String>) {
    let (control, _calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let mut cfg = ModelConfig::scripted(steps);
    cfg.model = "primary-m".into();
    cfg.fast_model = "fast-m".into();
    let mut st = HostState::new(control, std::env::temp_dir(), cfg);
    st.surface_url = surface_url;
    st.debugger.attached = true;
    st.debugger.pid = Some(3780);
    st.run.default_mode = Mode::SemanticStep;
    setup(&mut st);
    let state = Arc::new(Mutex::new(st));
    let aid = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", text.into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            text.into(),
            Some(aid)
        ));
        aid
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "fast-lane turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut st = state.lock().await;
    let route = st.snapshot()["route"].clone();
    let models = st.lane.round_models.clone();
    assert_eq!(route["round_models"], json!(models));
    let reason = route["handoff_reason"].as_str().map(str::to_string);
    let shown = st.chat_msg_mut(aid).and_then(|m| m.model.clone());
    (models, reason, shown)
}

fn lane_tool_step(id: &str, name: &str, args: Value) -> provider::ScriptStep {
    provider::ScriptStep {
        tool_calls: vec![provider::ScriptToolCall {
            id: Some(id.into()),
            name: name.into(),
            arguments: args,
        }],
        ..Default::default()
    }
}

fn lane_text_step(text: &str) -> provider::ScriptStep {
    provider::ScriptStep {
        text: Some(text.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn fast_lane_starts_short_follow_ups_on_the_fast_model_and_hands_off() {
    let read =
        |id: &str, addr: &str| lane_tool_step(id, "read_memory", json!({ "addr": addr, "len": 8 }));
    let s = |v: &[&str]| v.iter().map(|m| m.to_string()).collect::<Vec<_>>();

    // Starts fast and stays there for a short answer.
    let (models, reason, shown) = fast_lane_turn(
        "continue",
        vec![read("r1", "0x1000"), lane_text_step("done")],
        |_| {},
    )
    .await;
    assert_eq!(models, s(&["fast-m", "fast-m"]));
    assert_eq!(reason, None);
    assert_eq!(shown.as_deref(), Some("fast-m"));

    // More than two rounds: the third goes to the primary model, and the message says so.
    let (models, reason, shown) = fast_lane_turn(
        "step 3 more",
        vec![
            read("r1", "0x1000"),
            read("r2", "0x2000"),
            lane_text_step("done"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(models, s(&["fast-m", "fast-m", "primary-m"]));
    assert_eq!(reason.as_deref(), Some("more than 2 rounds"));
    assert_eq!(shown.as_deref(), Some("primary-m"));

    // A workspace write hands off at once.
    let (models, reason, _) = fast_lane_turn(
        "yes, do it",
        vec![
            lane_tool_step(
                "w1",
                "workspace_patch",
                json!({ "path": "a.c", "patch": "" }),
            ),
            lane_text_step("done"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(models, s(&["fast-m", "primary-m"]));
    assert_eq!(reason.as_deref(), Some("workspace_patch call"));

    // write_memory hands off too, and the promote-phase routing does not take it back.
    let (models, reason, shown) = fast_lane_turn(
        "yes, do it",
        vec![
            lane_tool_step(
                "m1",
                "write_memory",
                json!({ "addr": "0x404000", "data": "90" }),
            ),
            lane_tool_step("r9", "read_memory", json!({ "addr": "0x404000", "len": 4 })),
            lane_text_step("done"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(models, s(&["fast-m", "primary-m", "primary-m"]));
    assert_eq!(reason.as_deref(), Some("write_memory call"));
    assert_eq!(shown.as_deref(), Some("primary-m"));

    // A failing tool hands off.
    let (models, reason, _) = fast_lane_turn(
        "run it again",
        vec![
            lane_tool_step("e1", "workspace_read", json!({ "path": "missing.c" })),
            lane_text_step("done"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(models, s(&["fast-m", "primary-m"]));
    assert_eq!(reason.as_deref(), Some("workspace_read failed"));

    // A pinned model or effort turns the lane off.
    let (models, _, _) = fast_lane_turn("continue", vec![lane_text_step("ok")], |st| {
        st.turn_effort = Some("low".into());
    })
    .await;
    assert_eq!(models, s(&["primary-m"]));
    let (models, _, _) = fast_lane_turn("continue", vec![lane_text_step("ok")], |st| {
        st.composer_pinned = true;
    })
    .await;
    assert_eq!(models, s(&["primary-m"]));

    // No fast model, the Settings toggle off, a long message or nothing to follow up on.
    let (models, _, _) = fast_lane_turn("continue", vec![lane_text_step("ok")], |st| {
        st.model.fast_model = String::new();
    })
    .await;
    assert_eq!(models, s(&["primary-m"]));
    let (models, _, _) = fast_lane_turn("continue", vec![lane_text_step("ok")], |st| {
        st.fast_lane_enabled = false;
    })
    .await;
    assert_eq!(models, s(&["primary-m"]));
    let long =
        "please look again at the whole allocator and explain why the free list breaks under load";
    assert!(long.chars().count() >= crate::fast_lane::MAX_CHARS);
    let (models, _, _) = fast_lane_turn(long, vec![lane_text_step("ok")], |_| {}).await;
    assert_eq!(models, s(&["primary-m"]));
    let (models, _, _) = fast_lane_turn("continue", vec![lane_text_step("ok")], |st| {
        st.debugger.attached = false;
    })
    .await;
    assert_eq!(models, s(&["primary-m"]));
}

/// `update_todos` (#166): the list lands on the turn's assistant message within the turn, a
/// bad list is refused without touching it, and nothing reaches control.
#[tokio::test]
async fn a_todo_update_reaches_the_assistant_message() {
    let (control, mcp_calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let call = |id: &str, todos: Value| provider::ScriptStep {
        tool_calls: vec![provider::ScriptToolCall {
            id: Some(id.into()),
            name: "update_todos".into(),
            arguments: json!({ "todos": todos }),
        }],
        ..Default::default()
    };
    let steps = vec![
        call(
            "todo-1",
            json!([
                { "content": "Reproduce", "status": "completed" },
                { "content": "Find the double free", "status": "in_progress" },
                { "content": "Prove the fix", "status": "pending" }
            ]),
        ),
        call(
            "todo-2",
            json!([
                { "content": "a", "status": "in_progress" },
                { "content": "b", "status": "in_progress" }
            ]),
        ),
        provider::ScriptStep {
            text: Some("done".into()),
            ..Default::default()
        },
    ];
    let cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), cfg.clone());
    st.surface_url = surface_url;
    let state = Arc::new(Mutex::new(st));
    let aid = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "plan it".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "plan it".into(),
            Some(aid)
        ));
        aid
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "scripted turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let st = state.lock().await;
    let msg = st
        .chat
        .iter()
        .find(|m| m.id == aid)
        .expect("assistant message");
    let statuses: Vec<_> = msg
        .todos
        .iter()
        .map(|t| (t.content.as_str(), t.status))
        .collect();
    use crate::todos::TodoStatus::*;
    assert_eq!(
        statuses,
        [
            ("Reproduce", Completed),
            ("Find the double free", InProgress),
            ("Prove the fix", Pending)
        ],
        "the refused second list left the first one"
    );
    let wire = serde_json::to_value(msg).unwrap();
    assert_eq!(wire["todos"][1]["status"], "in_progress");
    let steps: Vec<_> = msg
        .tool_steps
        .iter()
        .map(|s| (s.name.as_str(), s.status.as_str()))
        .collect();
    assert_eq!(steps, [("update_todos", "ok"), ("update_todos", "error")]);
    drop(st);
    assert!(
        mcp_calls.lock().unwrap().is_empty(),
        "never reaches control"
    );
    // The model saw the refusal and why.
    let log = cfg.script_log_snapshot();
    let last = log.last().unwrap();
    let refused = last
        .iter()
        .rev()
        .find(|m| m.role == "tool")
        .and_then(|m| m.content.clone())
        .unwrap();
    assert!(
        refused.contains("at most one todo may be in_progress"),
        "{refused}"
    );
}

// #266: with multi-agent on, /context lists the coordinator's tools (role-filtered, plus
// spawn_agent, wait_agents, ...) exactly as the turn sends them.
#[tokio::test]
async fn context_lists_the_tools_a_multi_agent_turn_sends() {
    let sent: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
    let seen = Arc::clone(&sent);
    let reply: Reply = Arc::new(move |_, body: &str| {
        let json = body.split_once("\r\n\r\n").map_or(body, |(_, b)| b);
        if let Ok(v) = serde_json::from_str::<Value>(json) {
            let mut names: Vec<String> = v["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            names.sort_unstable();
            let mut out = seen.lock().unwrap();
            if out.is_empty() {
                *out = names;
            }
        }
        text_reply("done")
    });
    let r = rig(reply, false, false).await;
    let s = crate::context_view::sections(&r.state).await;
    r.start("hello").await;
    r.requests(1).await;
    let mut listed: Vec<String> = s.tools.iter().map(|t| t.0.clone()).collect();
    listed.sort_unstable();
    let sent = sent.lock().unwrap().clone();
    assert!(!sent.is_empty(), "the turn sent tools");
    assert_eq!(listed, sent, "/context lists what the turn sends");
    if crate::multiagent::multiagent_enabled() {
        let spawn = s.tools.iter().find(|t| t.0 == "spawn_agent");
        assert_eq!(
            spawn.map(|t| t.1),
            Some("host"),
            "orchestration tools count as host"
        );
    }
}

// #165: a tool of a project MCP server a person started reaches the model, waits at the
// mutation gate like any intrusive call, then runs on that server; with no server started
// the same name gets a plain error and nothing runs on control.
#[tokio::test]
async fn an_external_mcp_tool_is_gated_then_runs_on_its_server() {
    let r = rig(
        script(vec![tool_reply(&[(
            "mcp__gh__search_code",
            json!({ "q": "evmap" }),
        )])]),
        false,
        false,
    )
    .await;
    let server = crate::mcp_ext::fake_server("gh").await;
    {
        let mut st = r.state.lock().await;
        st.mcp_ext.project_id = Some("proj-run".into());
        st.mcp_ext.servers.insert("gh".into(), server);
        let defs = st.mcp_ext.openai_tools();
        assert_eq!(defs[0]["function"]["name"], "mcp__gh__search_code");
    }
    assert_eq!(
        crate::run_control::classify("mcp__gh__search_code").class,
        "external"
    );
    r.mode("mutation_gate").await;
    r.start("search").await;
    let run = r.until("gate", |st| st.run.pause.is_some()).await;
    assert_eq!(run["pause"]["reason"], "mutation_gate", "{run}");
    assert_eq!(run["pause"]["tool"], "mcp__gh__search_code");
    let (code, out) = r.act("resume", Some(pause_id(&run))).await;
    assert_eq!(code, 200, "{out}");
    r.finished().await;
    assert!(r.executed().is_empty(), "nothing went to control");
    let st = r.state.lock().await;
    let asst = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .unwrap();
    let step = asst
        .tool_steps
        .iter()
        .find(|t| t.name == "mcp__gh__search_code")
        .expect("the step is recorded");
    assert_eq!(step.status, "ok", "{step:?}");
    assert!(
        step.output_preview.as_deref().unwrap_or("").contains("hit"),
        "{step:?}"
    );
}

#[tokio::test]
async fn an_external_tool_with_no_started_server_errors_without_reaching_control() {
    let r = rig(
        script(vec![tool_reply(&[("mcp__gh__search_code", json!({}))])]),
        false,
        false,
    )
    .await;
    r.start("search").await;
    r.finished().await;
    assert!(r.executed().is_empty());
    let st = r.state.lock().await;
    let asst = st
        .chat
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .unwrap();
    let step = asst
        .tool_steps
        .iter()
        .find(|t| t.name == "mcp__gh__search_code")
        .unwrap();
    assert_eq!(step.status, "error", "{step:?}");
}

/// A scripted turn that calls `ask_user` once, then replies. Returns the state, the turn's
/// assistant message id and its turn id once the question is open.
async fn ask_turn() -> (Arc<Mutex<HostState>>, u64, String, ModelConfig) {
    let (control, _calls) = recording_mcp().await;
    let surface_url = mock_memory_surface(|_, _| (200, json!({ "ok": true }))).await;
    let steps = vec![
        provider::ScriptStep {
            tool_calls: vec![provider::ScriptToolCall {
                id: Some("ask-1".into()),
                name: "ask_user".into(),
                arguments: json!({ "questions": [
                    { "question": "Which crash first?", "header": "Crash",
                      "options": [{ "label": "evmap ring" }, { "label": "query teardown" }] },
                    { "question": "Which platforms?", "multi_select": true,
                      "options": [{ "label": "Linux" }, { "label": "macOS" }] }
                ]}),
            }],
            ..Default::default()
        },
        provider::ScriptStep {
            text: Some("on it".into()),
            ..Default::default()
        },
    ];
    let cfg = ModelConfig::scripted(steps);
    let mut st = HostState::new(control, std::env::temp_dir(), cfg.clone());
    st.surface_url = surface_url;
    let state = Arc::new(Mutex::new(st));
    let (aid, turn_id) = {
        let mut st = state.lock().await;
        st.push_chat_msg("user", "fix it".into(), None, None);
        let aid = push_turn_placeholder(&mut st, true);
        assert!(spawn_chat_turn_locked(
            &mut st,
            &state,
            "fix it".into(),
            Some(aid)
        ));
        (aid, st.run.turn_id.clone().unwrap())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.lock().await.pending_ask.is_none() {
        assert!(Instant::now() < deadline, "the question never opened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (state, aid, turn_id, cfg)
}

async fn wait_turn_end(state: &Arc<Mutex<HostState>>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let st = state.lock().await;
            st.turn.is_none() && !st.run.active()
        };
        if done {
            return;
        }
        assert!(Instant::now() < deadline, "turn did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The model's tool result for `ask_user` in its last request.
fn ask_result(cfg: &ModelConfig) -> Value {
    let log = cfg.script_log_snapshot();
    let last = log.last().unwrap();
    let text = last
        .iter()
        .rev()
        .find(|m| m.role == "tool")
        .and_then(|m| m.content.clone())
        .unwrap();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

/// `ask_user` (#166): the card shows, the turn waits, a person's answer resumes it.
#[tokio::test]
async fn ask_user_waits_for_the_answer_and_resumes_the_turn() {
    let (state, aid, _turn, cfg) = ask_turn().await;
    {
        let st = state.lock().await;
        let card = &st.chat.iter().find(|m| m.id == aid).unwrap().asks[0];
        assert_eq!(card.call_id, "ask-1");
        assert!(card.is_open());
        assert!(st.turn.is_some(), "the turn waits");
    }
    let answer = |call_id: &str, answers: Value| json!({ "call_id": call_id, "answers": answers });
    let good =
        json!({ "Which crash first?": "evmap ring", "Which platforms?": ["Linux", "BSD too"] });
    let (code, body) = handle_chat_answer(&state, &answer("ask-0", good.clone())).await;
    assert_eq!(
        (code, body["error"].as_str()),
        (409, Some("stale_question"))
    );
    let (code, body) = handle_chat_answer(
        &state,
        &answer("ask-1", json!({ "Which crash first?": "x" })),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert!(
        state.lock().await.pending_ask.is_some(),
        "a bad answer keeps it open"
    );
    let (code, body) = handle_chat_answer(&state, &answer("ask-1", good.clone())).await;
    assert_eq!(code, 200, "{body}");
    wait_turn_end(&state).await;

    assert_eq!(ask_result(&cfg), json!({ "answers": good }));
    let st = state.lock().await;
    let msg = st.chat.iter().find(|m| m.id == aid).unwrap();
    assert_eq!(msg.asks[0].answers.as_ref().map(|a| json!(a)), Some(good));
    assert!(!msg.asks[0].is_open());
    assert!(st.pending_ask.is_none());
    let wire = serde_json::to_value(msg).unwrap();
    assert_eq!(wire["asks"][0]["questions"][0]["header"], "Crash");
    drop(st);
    let (code, body) = handle_chat_answer(&state, &answer("ask-1", json!({}))).await;
    assert_eq!(
        (code, body["error"].as_str()),
        (409, Some("no_open_question"))
    );
}

/// A steer while the question is open answers it with its text instead of queueing.
#[tokio::test]
async fn a_steer_answers_an_open_question() {
    let (state, aid, turn_id, cfg) = ask_turn().await;
    let (code, body) = handle_chat_steer(
        &state,
        &json!({ "message": "the evmap one, on Linux", "turn_id": turn_id }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["accepted"], "answer");
    wait_turn_end(&state).await;
    let want = json!({ "answers": {
        "Which crash first?": "the evmap one, on Linux",
        "Which platforms?": ["the evmap one, on Linux"]
    }});
    assert_eq!(ask_result(&cfg), want);
    let st = state.lock().await;
    assert!(
        !st.chat.iter().any(|m| m.status.as_deref() == Some("steer")),
        "it answered the question; no steer row"
    );
    assert!(!st.chat.iter().find(|m| m.id == aid).unwrap().asks[0].is_open());
}

/// Stop cancels the wait; the card closes as cancelled.
#[tokio::test]
async fn stop_cancels_an_open_question() {
    let (state, aid, turn_id, _cfg) = ask_turn().await;
    let (code, out) = handle_run_control(
        &state,
        &json!({ "action": "stop", "request_id": rid(), "turn_id": turn_id }),
    )
    .await;
    assert_eq!(code, 200, "{out}");
    wait_turn_end(&state).await;
    let st = state.lock().await;
    let card = &st.chat.iter().find(|m| m.id == aid).unwrap().asks[0];
    assert!(card.cancelled && card.answers.is_none());
    assert!(st.pending_ask.is_none());
}

/// #983: a barrier step holds the scripted model round until the person decides; the
/// reject note then reaches the model's next round, readable from the recorded inputs.
#[tokio::test]
async fn scripted_barrier_waits_for_the_review_decision_and_the_note_reaches_the_model() {
    use crate::provider::{ScriptStep, ScriptToolCall};
    use crate::script::{ScriptBarrier, ScriptEvent};
    let r = rig(script(vec![]), false, false).await;
    let call = |id: &str| ScriptToolCall {
        id: Some(id.into()),
        name: "get_regs".into(),
        arguments: json!({}),
    };
    r.state.lock().await.model = ModelConfig::scripted(vec![
        ScriptStep {
            tool_calls: vec![call("c1")],
            ..Default::default()
        },
        ScriptStep {
            wait_for: Some(ScriptBarrier {
                event: ScriptEvent::ReviewDecision,
                timeout_ms: Some(10_000),
            }),
            tool_calls: vec![call("c2")],
            ..Default::default()
        },
        ScriptStep {
            text: Some("done".into()),
            ..Default::default()
        },
    ]);
    r.start("go").await;
    // The second round is held at the barrier.
    r.until("barrier", |st| {
        crate::script::get_status(&st.model)["recorded_rounds"] == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(r.executed(), vec!["get_regs".to_string()]);
    assert!(r.state.lock().await.turn.is_some());
    let (code, out) = handle_review_feedback(
        &r.state,
        &json!({ "decision": "reject", "revision": 1, "note": "guard NULL first" }),
    )
    .await;
    assert_eq!(
        (code, out["action"].as_str()),
        (200, Some("inject_next_round"))
    );
    r.finished().await;
    assert_eq!(
        r.executed(),
        vec!["get_regs".to_string(), "get_regs".into()]
    );
    let (code, inputs) = crate::script::get_inputs(&r.state.lock().await.model, "agent=primary");
    assert_eq!(code, 200);
    let rounds = inputs["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 3, "{inputs}");
    let text = |i: usize| rounds[i]["messages"].to_string();
    assert!(!text(1).contains("guard NULL first"));
    assert!(text(2).contains("guard NULL first"), "{}", text(2));
    assert_eq!(rounds[2]["agent"], "primary");
}
