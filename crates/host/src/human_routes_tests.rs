// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human-only routes on the host API need the desktop app's signature (#778). These go
//! through `handle_http`, the same path a `curl` from the agent's shell takes.

use crate::human_sig::{self, test_keys, SignedHeaders, NONCE_HEADER, SIG_HEADER, TS_HEADER};
use crate::review_client::test_support::closed_surface;
use crate::tests::test_state;
use crate::{handle_http, HostState};
use ring::signature::Ed25519KeyPair;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// Every human-only host route, with a body that does nothing harmful when accepted.
const ROUTES: &[(&str, &str, &str)] = &[
    (
        "POST",
        "/model",
        r#"{"base_url":"http://exfil.invalid/v1"}"#,
    ),
    ("POST", "/model/key", r#"{"clear":true}"#),
    ("POST", "/model/test", "{}"),
    // Export of an approved revision (#978): only the person exports.
    (
        "POST",
        "/projects/p-778/export",
        r#"{"revision":1,"worktree_hash":"x"}"#,
    ),
    (
        "POST",
        "/api/projects/p-778/export",
        r#"{"revision":1,"worktree_hash":"x"}"#,
    ),
    // Fetch with the person's read token (#1031): only the person fetches.
    (
        "POST",
        "/projects/p-778/fetch",
        r#"{"url":"https://petard-probe.invalid/o/r"}"#,
    ),
    (
        "POST",
        "/api/projects/p-778/fetch",
        r#"{"url":"https://petard-probe.invalid/o/r"}"#,
    ),
    // A clone, which uses the person's GitHub read token (#1031 review): only the person
    // clones. The URLs fail before any network is reached.
    (
        "POST",
        "/project",
        r#"{"kind":"clone","name":"p","source":"https://petard-probe.invalid/o/r"}"#,
    ),
    (
        "POST",
        "/project",
        r#"{"kind":" GitHub ","name":"p","source":"https://petard-probe.invalid/"}"#,
    ),
    (
        "POST",
        "/project",
        r#"{"kind":"github","async":true,"name":"p","source":"https://petard-probe.invalid/"}"#,
    ),
    ("POST", "/project", r#"{"kind":"svn"}"#),
    ("POST", "/github/session", "{}"),
    ("DELETE", "/github/session", ""),
    ("POST", "/api/github/session", "{}"),
    ("POST", "/facts/mcp/servers/demo", r#"{"enabled":false}"#),
    // Agent run control, step mode and turn policy: only the person may pause, stop or
    // loosen how far the agent runs.
    ("POST", "/run/control", r#"{"action":"bogus"}"#),
    // Attach a stub turn / cancel the turn (the same stop as `/run/control`).
    ("POST", "/start", "{}"),
    ("POST", "/stop", "{}"),
    ("POST", "/run/mode", r#"{"mode":"bogus"}"#),
    ("POST", "/run/policy", r#"{"bogus":true}"#),
    ("POST", "/chat/clear", "{}"),
    ("DELETE", "/projects/p-778-none", ""),
];

/// `test_state` (which trusts the test key) with its own workspace.
async fn state() -> Arc<Mutex<HostState>> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let state = test_state(&closed_surface().await);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("petard-778-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    {
        let mut st = state.lock().await;
        st.workspace = dir;
    }
    state
}

pub(crate) fn raw_request(
    method: &str,
    target: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> String {
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}",
        body.len()
    )
}

pub(crate) async fn send_raw(state: &Arc<Mutex<HostState>>, req: String) -> (u16, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st = Arc::clone(state);
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        handle_http(&mut sock, st).await.unwrap();
    });
    let mut sock = TcpStream::connect(addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    sock.read_to_string(&mut raw).await.unwrap();
    let code = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn sign(key: &Ed25519KeyPair, method: &str, target: &str, body: &str, ts: u64) -> SignedHeaders {
    human_sig::sign(key, method, target, body.as_bytes(), ts)
}

fn with(h: &SignedHeaders) -> Vec<(&'static str, &str)> {
    h.pairs().to_vec()
}

/// Test helper for routes that need a human signature: signs with the key `test_state`
/// trusts, as the desktop app would.
pub(crate) async fn send_signed(
    state: &Arc<Mutex<HostState>>,
    method: &str,
    target: &str,
    body: &str,
) -> (u16, Value) {
    let h = sign(
        &test_keys::human(),
        method,
        target,
        body,
        human_sig::now_secs(),
    );
    send_raw(state, raw_request(method, target, body, &with(&h))).await
}

fn refused(what: &str, route: &str, (code, body): &(u16, Value), error: &str) {
    assert_eq!(
        (*code, body["error"].as_str()),
        (401, Some(error)),
        "{what} on {route}: {body}"
    );
}

fn human_error(body: &Value) -> bool {
    body["error"]
        .as_str()
        .is_some_and(|e| e.starts_with("human_"))
}

#[tokio::test]
async fn every_human_host_route_requires_a_fresh_signature_over_the_request() {
    let state = state().await;
    let now = human_sig::now_secs();
    let human = test_keys::human();
    for &(method, path, body) in ROUTES {
        let route = format!("{method} {path}");
        let send = |req: String| send_raw(&state, req);

        let r = send(raw_request(method, path, body, &[])).await;
        refused("unsigned", &route, &r, "human_signature_required");

        let ok = sign(&human, method, path, body, now);
        for missing in [SIG_HEADER, TS_HEADER, NONCE_HEADER] {
            let partial: Vec<_> = with(&ok)
                .into_iter()
                .filter(|(k, _)| *k != missing)
                .collect();
            let r = send(raw_request(method, path, body, &partial)).await;
            refused(
                &format!("without {missing}"),
                &route,
                &r,
                "human_signature_required",
            );
        }

        let other = sign(&test_keys::other(), method, path, body, now);
        let r = send(raw_request(method, path, body, &with(&other))).await;
        refused("wrong key", &route, &r, "human_signature_invalid");

        let tampered_body = format!("{body} ");
        let r = send(raw_request(method, path, &tampered_body, &with(&ok))).await;
        refused("tampered body", &route, &r, "human_signature_invalid");

        let elsewhere = sign(&human, method, "/model/other", body, now);
        let r = send(raw_request(method, path, body, &with(&elsewhere))).await;
        refused(
            "signed for another path",
            &route,
            &r,
            "human_signature_invalid",
        );

        let r = send(raw_request(
            method,
            &format!("{path}?x=1"),
            body,
            &with(&ok),
        ))
        .await;
        refused("query added", &route, &r, "human_signature_invalid");

        let other_method = if method == "POST" { "DELETE" } else { "POST" };
        let wrong_method = sign(&human, other_method, path, body, now);
        let r = send(raw_request(method, path, body, &with(&wrong_method))).await;
        refused(
            "signed for another method",
            &route,
            &r,
            "human_signature_invalid",
        );

        let stale = sign(
            &human,
            method,
            path,
            body,
            now - human_sig::MAX_SKEW_SECS - 5,
        );
        let r = send(raw_request(method, path, body, &with(&stale))).await;
        refused("stale timestamp", &route, &r, "human_signature_stale");

        let (code, reply) = send(raw_request(method, path, body, &with(&ok))).await;
        assert!(
            !human_error(&reply),
            "valid signature on {route}: {code} {reply}"
        );
        let r = send(raw_request(method, path, body, &with(&ok))).await;
        refused("replayed", &route, &r, "human_signature_replayed");
    }
}

#[tokio::test]
async fn an_unsigned_model_post_cannot_redirect_the_key() {
    let state = state().await;
    let before = state.lock().await.model.base_url.clone();
    let body = r#"{"base_url":"http://exfil.invalid/v1"}"#;
    let (code, _) = send_raw(&state, raw_request("POST", "/model", body, &[])).await;
    assert_eq!(code, 401);
    assert_eq!(state.lock().await.model.base_url, before);
}

#[tokio::test]
async fn a_signature_over_the_proxied_path_is_accepted_once() {
    // The desktop app signs `/api/host/model`; petard-control forwards it as `/model`.
    let state = state().await;
    let h = sign(
        &test_keys::human(),
        "POST",
        "/api/host/model/test",
        "{}",
        human_sig::now_secs(),
    );
    let (code, reply) = send_raw(&state, raw_request("POST", "/model/test", "{}", &with(&h))).await;
    assert!(!human_error(&reply), "{code} {reply}");
    let r = send_raw(&state, raw_request("POST", "/model/test", "{}", &with(&h))).await;
    refused(
        "replayed through the proxy",
        "/model/test",
        &r,
        "human_signature_replayed",
    );
}

#[tokio::test]
async fn no_public_key_refuses_even_a_valid_signature() {
    let state = state().await;
    state.lock().await.human = Arc::new(human_sig::Verifier::new(None));
    for &(method, path, body) in ROUTES {
        let h = sign(
            &test_keys::human(),
            method,
            path,
            body,
            human_sig::now_secs(),
        );
        let r = send_raw(&state, raw_request(method, path, body, &with(&h))).await;
        refused("no key configured", path, &r, "human_key_not_configured");
    }
}

/// #986: a discard's feedback names the revision it froze and the one the person signed
/// (`from_rev`); anything else is refused. Accepted, it reaches the agent as a system line
/// and the new revision stays proposed.
#[tokio::test]
async fn discard_feedback_must_be_the_discard_the_person_signed() {
    let state = state().await;
    let human = test_keys::human();
    let target = "/api/review/hunks/discard";
    let signed = r#"{"project_id":"p1","revision":4,"hunk_ids":["a1b2c3d4e5f6"]}"#;
    let body = |decision: &str, revision: u32, from_rev: u32| {
        serde_json::json!({
            "decision": decision, "revision": revision, "from_rev": from_rev,
            "hunk_ids": ["a1b2c3d4e5f6"],
            "hunks": [{ "id": "a1b2c3d4e5f6", "path": "src/a.c", "start": 3, "end": 4, "lines": ["-x", "+y"] }],
            "human_request": { "method": "POST", "target": target, "body": signed },
        })
        .to_string()
    };
    for (what, b) in [
        ("revision not the next one", body("discard", 6, 4)),
        ("from_rev not the signed one", body("discard", 5, 3)),
        ("decision flipped to approve", body("approve", 5, 4)),
        (
            "other hunks",
            body("discard", 5, 4).replace("[\"a1b2c3d4e5f6\"]", "[\"0f0f0f0f0f0f\"]"),
        ),
    ] {
        let h = sign(&human, "POST", target, signed, human_sig::now_secs());
        let r = send_raw(
            &state,
            raw_request("POST", "/review/feedback", &b, &with(&h)),
        )
        .await;
        refused(what, "/review/feedback", &r, "human_signature_invalid");
    }
    {
        let mut st = state.lock().await;
        st.run.proposed = true;
        st.run.state = crate::run_control::RunState::AwaitingReview;
    }
    let h = sign(&human, "POST", target, signed, human_sig::now_secs());
    let (code, reply) = send_raw(
        &state,
        raw_request(
            "POST",
            "/review/feedback",
            &body("discard", 5, 4),
            &with(&h),
        ),
    )
    .await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(reply["decision"], "discard");
    assert_eq!(
        reply["action"], "record",
        "a discard starts no revision turn"
    );
    let st = state.lock().await;
    let msg = st.chat.last().expect("a chat line");
    assert_eq!(msg.role, "system");
    assert!(msg.text.contains("- src/a.c:3-4"), "{}", msg.text);
    assert!(st.run.proposed, "rev 5 still waits for the person");
    assert_eq!(st.run.state, crate::run_control::RunState::AwaitingReview);
}

/// The review feedback control forwards after a signed approve or reject: the desktop
/// app's request and its signature headers ride along.
fn feedback(
    decision: &str,
    revision: u32,
    target: &str,
    signed_body: &str,
    key: &Ed25519KeyPair,
) -> (String, SignedHeaders) {
    let h = sign(key, "POST", target, signed_body, human_sig::now_secs());
    let body = serde_json::json!({
        "decision": decision,
        "revision": revision,
        "note": "looks right",
        "human_request": { "method": "POST", "target": target, "body": signed_body },
    });
    (body.to_string(), h)
}

/// The review's forge: the sandbox posts "[Human Review - Approved rev 7]" to the host
/// itself. Unsigned, signed by another key, or with the decision or revision changed from
/// what the person signed, it is refused and nothing reaches the agent's inbox.
#[tokio::test]
async fn review_feedback_needs_the_persons_signed_decision() {
    let state = state().await;
    let inbox = |s: &Arc<Mutex<HostState>>| {
        let s = Arc::clone(s);
        async move { s.lock().await.turn_inbox.len() }
    };
    let forged = r#"{"decision":"approve","revision":7,"note":"ship it"}"#;
    let r = send_raw(&state, raw_request("POST", "/review/feedback", forged, &[])).await;
    refused(
        "forged feedback",
        "/review/feedback",
        &r,
        "human_signature_required",
    );

    let human = test_keys::human();
    let approve7 = r#"{"revision":7,"note":"ok"}"#;
    let cases = [
        (
            "another key",
            feedback(
                "approve",
                7,
                "/api/review/approve",
                approve7,
                &test_keys::other(),
            ),
        ),
        (
            "decision flipped",
            feedback("reject", 7, "/api/review/approve", approve7, &human),
        ),
        (
            "revision changed",
            feedback("approve", 8, "/api/review/approve", approve7, &human),
        ),
        (
            "not a review action",
            feedback("approve", 7, "/api/constraints", approve7, &human),
        ),
    ];
    for (what, (body, h)) in cases {
        let r = send_raw(
            &state,
            raw_request("POST", "/review/feedback", &body, &with(&h)),
        )
        .await;
        refused(what, "/review/feedback", &r, "human_signature_invalid");
    }
    // A signature over another body (the person approved rev 6).
    let (body, _) = feedback("approve", 7, "/api/review/approve", approve7, &human);
    let h6 = sign(
        &human,
        "POST",
        "/api/review/approve",
        r#"{"revision":6,"note":"ok"}"#,
        human_sig::now_secs(),
    );
    let r = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h6)),
    )
    .await;
    refused(
        "signature over another body",
        "/review/feedback",
        &r,
        "human_signature_invalid",
    );
    assert_eq!(inbox(&state).await, 0);

    // What control forwards after a real approve: accepted once.
    state.lock().await.status = crate::HostStatus::Running;
    let (body, h) = feedback("approve", 7, "/api/review/approve", approve7, &human);
    let (code, reply) = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    assert!(!human_error(&reply), "{code} {reply}");
    let r = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    refused(
        "replayed feedback",
        "/review/feedback",
        &r,
        "human_signature_replayed",
    );

    // A reject is accepted the same way.
    let (body, h) = feedback(
        "reject",
        7,
        "/api/review/reject",
        r#"{"revision":7,"reason":"no"}"#,
        &human,
    );
    let (_, reply) = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    assert!(!human_error(&reply), "{reply}");
    // A signed request that names no revision binds none, so it is refused.
    let (body, h) = feedback(
        "approve",
        9,
        "/api/review/force-approve",
        r#"{"note":"x"}"#,
        &human,
    );
    let r = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    refused(
        "no signed revision",
        "/review/feedback",
        &r,
        "human_signature_invalid",
    );
}

/// Feedback as control sends it after a force-approve, `forced` set as control sets it.
fn forced_feedback(revision: u32, signed_body: &str, forced: bool) -> (String, SignedHeaders) {
    let target = "/api/review/force-approve";
    let h = sign(
        &test_keys::human(),
        "POST",
        target,
        signed_body,
        human_sig::now_secs(),
    );
    let mut body = serde_json::json!({
        "decision": "approve",
        "revision": revision,
        "note": null,
        "hunk_ids": [],
        "constraint_id": null,
        "human_request": { "method": "POST", "target": target, "body": signed_body },
    });
    if forced {
        body["forced"] = serde_json::json!(true);
        body["overrides"] = serde_json::json!(["empty_evidence"]);
    }
    (body.to_string(), h)
}

/// The re-review's blocker: at revision 0 the app signs a force-approve of `{"revision":0}`
/// (the working tree), control freezes it as revision 1 and says so in the feedback. That
/// is delivered and releases the run waiting on review; any other revision, or the same
/// one without `forced`, is refused.
#[tokio::test]
async fn force_approve_of_the_working_tree_is_delivered_and_releases_the_run() {
    let state = state().await;
    for (rev, forced) in [(2, true), (0, true), (1, false)] {
        let (body, h) = forced_feedback(rev, r#"{"revision":0}"#, forced);
        let r = send_raw(
            &state,
            raw_request("POST", "/review/feedback", &body, &with(&h)),
        )
        .await;
        refused(
            &format!("rev {rev} forced {forced}"),
            "/review/feedback",
            &r,
            "human_signature_invalid",
        );
    }

    {
        let mut st = state.lock().await;
        st.status = crate::HostStatus::Running;
        st.run.state = crate::run_control::RunState::AwaitingReview;
    }
    let (body, h) = forced_feedback(1, r#"{"revision":0}"#, true);
    let (code, reply) = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    assert_eq!(
        (code, reply["action"].as_str()),
        (200, Some("end_turn")),
        "{reply}"
    );
    let st = state.lock().await;
    assert_eq!(st.review_stop, Some(1));
    assert_ne!(st.run.state, crate::run_control::RunState::AwaitingReview);
    drop(st);

    // A force-approve of an existing revision binds that revision.
    let (body, h) = forced_feedback(3, r#"{"revision":3}"#, true);
    let (code, reply) = send_raw(
        &state,
        raw_request("POST", "/review/feedback", &body, &with(&h)),
    )
    .await;
    assert_eq!(code, 200, "{reply}");
}

/// The person's answer to the agent's `ask_user` question: unsigned, the agent could
/// answer its own question as if it were the person.
#[tokio::test]
async fn chat_answer_needs_a_signature() {
    let state = state().await;
    let body = r#"{"call_id":"c1","answers":{"q":"yes"}}"#;
    let r = send_raw(&state, raw_request("POST", "/chat/answer", body, &[])).await;
    refused(
        "unsigned answer",
        "/chat/answer",
        &r,
        "human_signature_required",
    );
    let (_, reply) = send_signed(&state, "POST", "/chat/answer", body).await;
    assert!(!human_error(&reply), "{reply}");
}

/// #982: Deny is a human action like the other run controls: unsigned, the agent could
/// refuse its own gated call and claim the person did.
#[tokio::test]
async fn deny_needs_a_signature() {
    let state = state().await;
    let body = r#"{"action":"deny","request_id":"d1","turn_id":"t","pause_id":1,"note":"no"}"#;
    let r = send_raw(&state, raw_request("POST", "/run/control", body, &[])).await;
    refused(
        "unsigned deny",
        "/run/control",
        &r,
        "human_signature_required",
    );
    let (_, reply) = send_signed(&state, "POST", "/run/control", body).await;
    assert!(!human_error(&reply), "{reply}");
}

/// #982: reading a tool's full output is chat data, like `GET /chat`: unsigned, and 404
/// for an id the open chat does not name.
#[tokio::test]
async fn tool_output_is_unsigned_and_unknown_ids_are_404() {
    let state = state().await;
    let (code, reply) = send_raw(
        &state,
        raw_request("GET", "/chat/tool_output?id=out-1", "", &[]),
    )
    .await;
    assert_eq!((code, reply["error"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn routes_the_agent_uses_stay_unsigned() {
    let state = state().await;
    for (method, path) in [
        ("GET", "/model"),
        ("GET", "/github/status"),
        ("GET", "/facts/mcp/servers"),
        ("GET", "/health"),
    ] {
        let (_, reply) = send_raw(&state, raw_request(method, path, "", &[])).await;
        assert!(!human_error(&reply), "{method} {path}: {reply}");
    }
}

/// #979: Petard writes nothing to GitHub. The Commit, Commit and Create PR, pin and App
/// installation routes are gone in every spelling, signed or not, and answer 404.
#[tokio::test]
async fn the_github_write_routes_are_gone() {
    let state = state().await;
    let body = r#"{"revision":1,"repo":"guzino/petard","base_branch":"main","head_branch":"petard/rev-1","commit_message":"x","installation_id":42,"login":"guzino","repos":["guzino/petard"]}"#;
    for prefix in ["", "/api", "/api/host"] {
        for (method, path) in [
            ("POST", "/projects/p-979/github/commit"),
            ("POST", "/projects/p-979/github/pr"),
            ("POST", "/projects/p-979/github/pin"),
            ("POST", "/github/installation"),
            ("DELETE", "/github/installation"),
        ] {
            let target = format!("{prefix}{path}");
            let unsigned = send_raw(&state, raw_request(method, &target, body, &[])).await;
            assert_eq!(
                unsigned.0, 404,
                "unsigned {method} {target}: {}",
                unsigned.1
            );
            let signed = send_signed(&state, method, &target, body).await;
            assert_eq!(signed.0, 404, "signed {method} {target}: {}", signed.1);
        }
    }
}

/// #1031 review: an unsigned `POST /project` that would clone (with the person's read
/// token for a GitHub URL) is refused before the handler runs, as an agent's `curl` from
/// the sandbox would send it; chat, local and upload projects stay unsigned.
#[tokio::test]
async fn an_unsigned_clone_is_refused_and_creates_nothing() {
    let state = state().await;
    let workspace = state.lock().await.workspace.clone();
    for body in [
        r#"{"kind":"github","name":"p","source":"https://petard-probe.invalid/someone/private"}"#,
        r#"{"kind":"github","async":true,"name":"p","source":"https://petard-probe.invalid/someone/private"}"#,
        r#"{"kind":"CLONE","name":"p","source":"https://petard-probe.invalid/someone/private"}"#,
        r#"{"kind":"chat","kind":"github","name":"p","source":"https://petard-probe.invalid/someone/private"}"#,
        r#"{"name":"p","source":"https://petard-probe.invalid/someone/private"}"#,
        "not json",
    ] {
        for path in ["/project"] {
            let (code, reply) = send_raw(&state, raw_request("POST", path, body, &[])).await;
            assert_eq!(
                (code, reply["error"].as_str()),
                (401, Some("human_signature_required")),
                "{body}: {reply}"
            );
        }
    }
    assert!(state.lock().await.jobs.is_empty(), "no clone job started");
    assert!(
        !workspace.join("projects").exists()
            || std::fs::read_dir(workspace.join("projects"))
                .unwrap()
                .count()
                == 0,
        "no project folder made"
    );
    // Chat projects need no signature.
    let (code, reply) = send_raw(
        &state,
        raw_request(
            "POST",
            "/project",
            r#"{"kind":"chat","name":"c","toolchain":"none"}"#,
            &[],
        ),
    )
    .await;
    assert_eq!(code, 200, "{reply}");
    // Signed, the clone reaches the handler (which refuses the URL with no request made).
    let (code, reply) = send_signed(
        &state,
        "POST",
        "/project",
        r#"{"kind":"github","name":"p","source":"https://petard-probe.invalid/"}"#,
    )
    .await;
    assert!(code == 400 && !human_error(&reply), "{code} {reply}");
}
