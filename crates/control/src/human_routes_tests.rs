// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human-only review routes on the surface need the desktop app's signature (#778). The
//! requests go over real HTTP to `serve_listener`, as a `curl` from the agent's shell would.

use crate::host_routes::HostRoutes;
use crate::human_sig::{self, test_keys, SignedHeaders, NONCE_HEADER, SIG_HEADER, TS_HEADER};
use crate::mcp::AppState;
use crate::review::test_support::scratch;
use ring::signature::Ed25519KeyPair;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// Every human-only surface route, with a body that is refused or harmless when accepted.
const ROUTES: &[(&str, &str, &str)] = &[
    ("POST", "/api/review/approve", r#"{"revision":1}"#),
    ("POST", "/api/review/force-approve", r#"{"revision":0}"#),
    (
        "POST",
        "/api/review/reject",
        r#"{"revision":1,"reason":"no"}"#,
    ),
    ("POST", "/api/review/revisions/last", "{}"),
    // Archives the revisions and re-pins the base (#1015).
    (
        "POST",
        "/api/review/base/repin",
        r#"{"project_id":"p1","head":"0123456789abcdef0123456789abcdef01234567"}"#,
    ),
    // Writes the project's files (#986).
    (
        "POST",
        "/api/review/hunks/discard",
        r#"{"project_id":"p1","revision":1,"hunk_ids":["0123456789ab"]}"#,
    ),
    // Records the constraint as human-authored, so only the person may add one this way.
    (
        "POST",
        "/api/constraints",
        r#"{"kind":"intent","text":"keep it small"}"#,
    ),
    ("DELETE", "/api/constraints/contract%3Amissing", ""),
    ("POST", "/api/snapshots/missing/restore", ""),
];

async fn surface(human_key: Option<&str>) -> (String, Arc<Mutex<AppState>>) {
    let base = scratch("human-routes");
    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    let (bus, gate, memory) = {
        let app = state.lock().await;
        (
            Arc::new(app.events.clone()),
            app.session.interrupt_gate(),
            app.session.memory_view(),
        )
    };
    let host = Arc::new(HostRoutes::new(gate, None).with_human_key(human_key));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(crate::surface::serve_listener(
        listener,
        bus,
        base.join("review"),
        Arc::clone(&state),
        host,
        memory,
        r#"{"ok":true}"#.into(),
    ));
    (addr, state)
}

fn trusted() -> String {
    human_sig::public_key_hex(&test_keys::human())
}

async fn send(
    addr: &str,
    method: &str,
    target: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> (u16, Value) {
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
        body.len()
    );
    let mut sock = TcpStream::connect(addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw);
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
async fn every_human_surface_route_requires_a_fresh_signature_over_the_request() {
    let (addr, _state) = surface(Some(&trusted())).await;
    let now = human_sig::now_secs();
    let human = test_keys::human();
    for &(method, path, body) in ROUTES {
        let route = format!("{method} {path}");

        let r = send(&addr, method, path, body, &[]).await;
        refused("unsigned", &route, &r, "human_signature_required");

        let ok = sign(&human, method, path, body, now);
        for missing in [SIG_HEADER, TS_HEADER, NONCE_HEADER] {
            let partial: Vec<_> = with(&ok)
                .into_iter()
                .filter(|(k, _)| *k != missing)
                .collect();
            let r = send(&addr, method, path, body, &partial).await;
            refused(
                &format!("without {missing}"),
                &route,
                &r,
                "human_signature_required",
            );
        }

        let other = sign(&test_keys::other(), method, path, body, now);
        let r = send(&addr, method, path, body, &with(&other)).await;
        refused("wrong key", &route, &r, "human_signature_invalid");

        let r = send(&addr, method, path, &format!("{body} "), &with(&ok)).await;
        refused("tampered body", &route, &r, "human_signature_invalid");

        // A signature for a harmless route does not carry over to this one.
        let elsewhere = sign(&human, method, "/api/review/session", body, now);
        let r = send(&addr, method, path, body, &with(&elsewhere)).await;
        refused(
            "signed for another path",
            &route,
            &r,
            "human_signature_invalid",
        );

        let r = send(&addr, method, &format!("{path}?x=1"), body, &with(&ok)).await;
        refused("query added", &route, &r, "human_signature_invalid");

        let other_method = if method == "POST" { "DELETE" } else { "POST" };
        let wrong_method = sign(&human, other_method, path, body, now);
        let r = send(&addr, method, path, body, &with(&wrong_method)).await;
        refused(
            "signed for another method",
            &route,
            &r,
            "human_signature_invalid",
        );

        for skew in [human_sig::MAX_SKEW_SECS + 5, 86_400] {
            let stale = sign(&human, method, path, body, now - skew);
            let r = send(&addr, method, path, body, &with(&stale)).await;
            refused("stale timestamp", &route, &r, "human_signature_stale");
        }

        let (code, reply) = send(&addr, method, path, body, &with(&ok)).await;
        assert!(
            !human_error(&reply),
            "valid signature on {route}: {code} {reply}"
        );
        let r = send(&addr, method, path, body, &with(&ok)).await;
        refused("replayed", &route, &r, "human_signature_replayed");
    }
}

#[tokio::test]
async fn no_public_key_refuses_even_a_valid_signature() {
    for key in [None, Some("not-hex")] {
        let (addr, _state) = surface(key).await;
        for &(method, path, body) in ROUTES {
            let h = sign(
                &test_keys::human(),
                method,
                path,
                body,
                human_sig::now_secs(),
            );
            let (code, reply) = send(&addr, method, path, body, &with(&h)).await;
            assert_eq!(code, 401, "{key:?} {method} {path}: {reply}");
            assert!(
                matches!(
                    reply["error"].as_str(),
                    Some("human_key_not_configured" | "human_key_invalid")
                ),
                "{reply}"
            );
        }
    }
}

#[tokio::test]
async fn a_signed_approve_reaches_the_review_store() {
    let (addr, _state) = surface(Some(&trusted())).await;
    let body = r#"{"revision":1}"#;
    let h = sign(
        &test_keys::human(),
        "POST",
        "/api/review/approve",
        body,
        human_sig::now_secs(),
    );
    let (code, reply) = send(&addr, "POST", "/api/review/approve", body, &with(&h)).await;
    // No revision 1 exists: the review store itself answers, past the signature check.
    assert_ne!(code, 401, "{reply}");
    assert!(!human_error(&reply), "{reply}");
}

#[tokio::test]
async fn agent_and_read_routes_need_no_signature() {
    let (addr, _state) = surface(Some(&trusted())).await;
    for (method, path, body) in [
        ("GET", "/api/review", ""),
        ("GET", "/api/constraints", ""),
        ("GET", "/api/snapshots", ""),
        ("POST", "/api/snapshots", r#"{"note":"n"}"#),
    ] {
        let (code, reply) = send(&addr, method, path, body, &[]).await;
        assert!(!human_error(&reply), "{method} {path}: {code} {reply}");
    }
}

/// petard-host's side of `POST /review/feedback`, run on what control really sends: the
/// same `Verifier::verify_review_feedback` petard-host calls, with the same key. Answers
/// 200 when it accepts and 401 when it refuses, and hands back each feedback body.
async fn checking_host() -> (String, tokio::sync::mpsc::UnboundedReceiver<(u16, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let verifier = Arc::new(human_sig::Verifier::new(Some(&trusted())));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (head, body) = read_request(&mut sock).await;
            // A discard first asks whether an agent turn is running (#986): none is.
            if head.starts_with("GET /status ") {
                let idle = r#"{"status":"idle","project":{"id":"p1"},"run":{"state":"idle"}}"#;
                reply_json(&mut sock, 200, idle).await;
                continue;
            }
            let headers: std::collections::HashMap<String, String> = head
                .lines()
                .skip(1)
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let feedback: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let status = match verifier.verify_review_feedback(
                &feedback,
                |name| headers.get(name).cloned(),
                human_sig::now_secs(),
            ) {
                Ok(()) => 200,
                Err(r) => {
                    eprintln!("host refused: {}", r.json());
                    401
                }
            };
            reply_json(&mut sock, status, r#"{"ok":true}"#).await;
            let _ = tx.send((status, feedback));
        }
    });
    (base, rx)
}

/// Reads one request: the head, then the body by Content-Length.
async fn read_request(sock: &mut TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = sock.read(&mut buf).await.unwrap();
        raw.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&raw).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let len = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            if body.len() >= len || n == 0 {
                return (head.to_string(), body.to_string());
            }
        } else if n == 0 {
            return (text, String::new());
        }
    }
}

async fn reply_json(sock: &mut TcpStream, status: u16, body: &str) {
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(reply.as_bytes()).await;
}

/// A surface with a review session on a project whose working tree has a change.
async fn surface_with_change() -> (String, Arc<Mutex<AppState>>, std::path::PathBuf) {
    surface_with(false).await
}

/// The same with the base committed to git, as a discard needs (#986).
async fn surface_with_git_change() -> (String, Arc<Mutex<AppState>>, std::path::PathBuf) {
    surface_with(true).await
}

async fn surface_with(git: bool) -> (String, Arc<Mutex<AppState>>, std::path::PathBuf) {
    let base = scratch("human-feedback");
    let root = base.join("workspace").join("p1");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.c"), "int a;\n").unwrap();
    let head = git.then(|| {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@e"])
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        run(&["init", "-q"]);
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "base"]);
        run(&["rev-parse", "HEAD"]).trim().to_string()
    });
    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    let (bus, gate, memory) = {
        let mut app = state.lock().await;
        let ir = app.session.ir.clone();
        app.review
            .register_session("p1", &root, head.as_deref(), &ir)
            .unwrap();
        (
            Arc::new(app.events.clone()),
            app.session.interrupt_gate(),
            app.session.memory_view(),
        )
    };
    std::fs::write(root.join("src/a.c"), "int a = 1;\n").unwrap();
    let host = Arc::new(HostRoutes::new(gate, None).with_human_key(Some(&trusted())));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(crate::surface::serve_listener(
        listener,
        bus,
        base.join("review"),
        Arc::clone(&state),
        host,
        memory,
        r#"{"ok":true}"#.into(),
    ));
    (addr, state, root)
}

async fn signed_post(addr: &str, target: &str, body: &str) -> (u16, Value) {
    let h = sign(
        &test_keys::human(),
        "POST",
        target,
        body,
        human_sig::now_secs(),
    );
    send(addr, "POST", target, body, &with(&h)).await
}

/// What the app shows for `rev` (the working tree at 0) and signs on approve (#782).
async fn shown(addr: &str, state: &Arc<Mutex<AppState>>, rev: u64) -> (String, String) {
    // The edit was just made: rescan, as the touch that follows an edit makes control do.
    state.lock().await.review.mark_dirty();
    let target = if rev == 0 {
        "/api/review".to_string()
    } else {
        format!("/api/review?rev={rev}")
    };
    let (code, view) = send(addr, "GET", &target, "", &[]).await;
    assert_eq!(code, 200, "{view}");
    let sha = view["tree_sha256"].as_str().unwrap_or("").to_string();
    assert_eq!(sha.len(), 64, "{view}");
    (view["project_id"].as_str().unwrap().to_string(), sha)
}

/// The approve body the app signs: project, revision and the fingerprint it showed.
async fn approval_body(addr: &str, state: &Arc<Mutex<AppState>>, rev: u64, extra: Value) -> String {
    let (project, sha) = shown(addr, state, rev).await;
    human_sig::approval_body(&project, rev as u32, &sha, extra).to_string()
}

/// Commit's check (#782), run on what control's export really sends after an approval
/// that went over HTTP: the stored signed request covers the exported tree.
async fn commit_check(state: &Arc<Mutex<AppState>>, rev: u32) {
    let mut app = state.lock().await;
    let worktree = app.review.test_stamp().1.unwrap();
    let export = app.review.export_files("p1", rev, &worktree).unwrap();
    human_sig::Verifier::new(Some(&trusted()))
        .verify_export(&export, "p1", rev)
        .unwrap();
}

async fn propose(state: &Arc<Mutex<AppState>>, summary: &str) -> u64 {
    let mut app = state.lock().await;
    let ir = app.session.ir.clone();
    let args = crate::review::ProposeArgs {
        summary: Some(summary.into()),
        evidence_node_ids: vec!["evidence:cited".into()],
        ..Default::default()
    };
    app.review.propose(&ir, &[], &args).unwrap()["revision"]
        .as_u64()
        .unwrap()
}

/// The re-review's blocker, end to end through control: at revision 0 the app signs a
/// force-approve of the working tree (`{"revision":0}`); control freezes it as revision 1
/// and forwards the feedback, which the host's check accepts. A normal reject and approve
/// of later revisions are delivered the same way.
#[tokio::test]
async fn signed_decisions_reach_the_host_and_pass_its_check() {
    let (host, mut seen) = checking_host().await;
    crate::surface::HOST_BASE_FOR_TEST.with(|b| *b.borrow_mut() = Some(host));
    let (addr, state, root) = surface_with_change().await;

    let body = approval_body(&addr, &state, 0, Value::Null).await;
    let (code, reply) = signed_post(&addr, "/api/review/force-approve", &body).await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(reply["revision"], 1);
    assert_eq!(reply["host_feedback"]["delivered"], true, "{reply}");
    let (status, fb) = seen.recv().await.unwrap();
    assert_eq!(
        (status, fb["revision"].as_u64(), fb["forced"].as_bool()),
        (200, Some(1), Some(true))
    );
    commit_check(&state, 1).await;

    std::fs::write(root.join("src/a.c"), "int a = 2;\n").unwrap();
    let rev = propose(&state, "two").await;
    let body = format!(r#"{{"revision":{rev},"reason":"add a guard","hunk_ids":[]}}"#);
    let (code, reply) = signed_post(&addr, "/api/review/reject", &body).await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(reply["host_feedback"]["delivered"], true, "{reply}");
    let (status, fb) = seen.recv().await.unwrap();
    assert_eq!((status, fb["decision"].as_str()), (200, Some("reject")));

    std::fs::write(root.join("src/a.c"), "int a = 3;\n").unwrap();
    let rev = propose(&state, "three").await;
    let body = approval_body(&addr, &state, rev, serde_json::json!({ "note": "ok" })).await;
    let (code, reply) = signed_post(&addr, "/api/review/approve", &body).await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(reply["host_feedback"]["delivered"], true, "{reply}");
    let (status, fb) = seen.recv().await.unwrap();
    assert_eq!((status, fb["revision"].as_u64()), (200, Some(rev)));
    commit_check(&state, rev as u32).await;

    // A force-approve must name the revision the person saw.
    let (code, reply) = signed_post(&addr, "/api/review/force-approve", r#"{"note":"x"}"#).await;
    assert_eq!(code, 400, "{reply}");
}

/// A host that refuses the feedback leaves the decision recorded but reported as not
/// delivered, with the host's status, never as success.
#[tokio::test]
async fn a_refused_delivery_is_reported_as_not_delivered() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_request(&mut sock).await;
            let body = r#"{"ok":false,"error":"human_signature_invalid"}"#;
            reply_json(&mut sock, 401, body).await;
        }
    });
    crate::surface::HOST_BASE_FOR_TEST.with(|b| *b.borrow_mut() = Some(base));
    let (addr, state, _root) = surface_with_change().await;
    let body = approval_body(&addr, &state, 0, Value::Null).await;
    let (code, reply) = signed_post(&addr, "/api/review/force-approve", &body).await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(
        (
            reply["host_feedback"]["delivered"].as_bool(),
            reply["host_feedback"]["status"].as_u64()
        ),
        (Some(false), Some(401)),
        "{reply}"
    );
}

/// The dev scripts in `examples/` sign with a test key through `examples/_human_sign.py`
/// (#785), a pure-Python Ed25519. Its output for a fixed request (regenerate with
/// `python examples/_human_sign.py vector`) must be what this crate signs and accepts.
#[test]
fn the_examples_python_signer_matches_the_verifier() {
    let v: Value =
        serde_json::from_str(include_str!("../tests/fixtures/human-sign-example.json")).unwrap();
    let s = |k: &str| v[k].as_str().unwrap().to_string();
    let seed = human_sig::from_hex(&s("seed")).unwrap();
    let key = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    assert_eq!(human_sig::public_key_hex(&key), s("public_key"));
    let ts = v["ts"].as_u64().unwrap();
    let (method, target, body, nonce) = (s("method"), s("target"), s("body"), s("nonce"));
    assert_eq!(
        human_sig::canonical(&method, &target, body.as_bytes(), ts, &nonce),
        s("canonical")
    );
    // Ed25519 is deterministic: the same seed and message give the same signature.
    let ours = human_sig::sign_with_nonce(&key, &method, &target, body.as_bytes(), ts, &nonce);
    assert_eq!(ours.sig, s("sig"));

    let python = SignedHeaders {
        sig: s("sig"),
        ts: ts.to_string(),
        nonce,
    };
    let header = |name: &str| {
        python
            .pairs()
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.to_string())
    };
    let targets = [target];
    human_sig::Verifier::new(Some(&s("public_key")))
        .verify(&method, &targets, body.as_bytes(), header, ts)
        .expect("the Python signature verifies");
    // The same headers on another body, or for a server trusting another key, are refused.
    let fresh = human_sig::Verifier::new(Some(&s("public_key")));
    assert!(fresh.verify(&method, &targets, b"{}", header, ts).is_err());
    let other = human_sig::public_key_hex(&test_keys::other());
    assert!(human_sig::Verifier::new(Some(&other))
        .verify(&method, &targets, body.as_bytes(), header, ts)
        .is_err());
}

/// A discard (#986) over HTTP: signed with the fingerprint of the revision shown, it puts
/// the change back, freezes the rest and the host accepts the feedback.
#[tokio::test]
async fn a_signed_discard_reaches_the_host() {
    let (host, mut seen) = checking_host().await;
    crate::surface::HOST_BASE_FOR_TEST.with(|b| *b.borrow_mut() = Some(host));
    let (addr, state, root) = surface_with_git_change().await;
    // The person drops b.c's change and keeps a.c's; control writes the
    // tree, freezes the rest as the next revision and the host accepts the feedback.
    std::fs::write(root.join("src/a.c"), "int a = 4;\n").unwrap();
    std::fs::write(root.join("src/b.c"), "int b;\n").unwrap();
    let rev = propose(&state, "four").await;
    let (_, view) = send(&addr, "GET", &format!("/api/review?rev={rev}"), "", &[]).await;
    let b_id = view["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "src/b.c")
        .and_then(|f| f["file_id"].as_str())
        .unwrap()
        .to_string();
    let sha = view["tree_sha256"].as_str().unwrap().to_string();
    // Without the fingerprint it was shown, nothing is discarded.
    let bare = format!(r#"{{"project_id":"p1","revision":{rev},"hunk_ids":["{b_id}"]}}"#);
    let (code, reply) = signed_post(&addr, "/api/review/hunks/discard", &bare).await;
    assert_eq!(code, 400, "{reply}");
    let body = format!(
        r#"{{"project_id":"p1","revision":{rev},"tree_sha256":"{sha}","hunk_ids":["{b_id}"]}}"#
    );
    let (code, reply) = signed_post(&addr, "/api/review/hunks/discard", &body).await;
    assert_eq!(code, 200, "{reply}");
    assert_eq!(
        (reply["revision"].as_u64(), reply["from_rev"].as_u64()),
        (Some(rev + 1), Some(rev))
    );
    assert_eq!(reply["host_feedback"]["delivered"], true, "{reply}");
    let (status, fb) = seen.recv().await.unwrap();
    assert_eq!((status, fb["decision"].as_str()), (200, Some("discard")));
    assert!(!root.join("src/b.c").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.c")).unwrap(),
        "int a = 4;\n"
    );
    // The same request again: rev is no longer the latest.
    let (code, reply) = signed_post(&addr, "/api/review/hunks/discard", &body).await;
    assert_eq!(
        (code, reply["reason"].as_str()),
        (409, Some("stale")),
        "{reply}"
    );
}

/// #1015: re-pinning the base is the person's signed action on this surface: unsigned it
/// is refused (see `ROUTES`), and signed it reaches the review, which refuses while
/// the pinned base still reads (`409 base_readable`): it is a way out of a base that is
/// gone, never a way to move a readable one.
#[tokio::test]
async fn a_signed_repin_reaches_the_review_and_refuses_a_readable_base() {
    let (addr, state, root) = surface_with_git_change().await;
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&root)
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap().trim().to_string();
    let body = serde_json::json!({ "project_id": "p1", "head": head }).to_string();
    let (code, reply) = send(&addr, "POST", "/api/review/base/repin", &body, &[]).await;
    assert_eq!(code, 401, "{reply}");
    let (code, reply) = signed_post(&addr, "/api/review/base/repin", &body).await;
    assert_eq!(
        (code, reply["reason"].as_str()),
        (409, Some("base_readable")),
        "{reply}"
    );
    let app = state.lock().await;
    assert_eq!(app.review.latest_rev(), 0);
}
