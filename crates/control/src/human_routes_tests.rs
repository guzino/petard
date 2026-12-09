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
