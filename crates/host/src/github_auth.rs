// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The one GitHub credential petard-host holds: the person's **read token** (#979).
//!
//! Petard holds no VCS write credential; changes leave the sandbox only through the
//! human Export. The read token is a fine-grained personal access token with *Contents:
//! read* (and *Issues: read*) that the person pastes in the desktop app. The app keeps it
//! in the OS keystore and hands it to petard-host through the signed human route
//! `POST /github/session`; petard-host keeps it in this process only, zeroized on
//! replace, clear and drop, and never writes it to a file. Classic, OAuth, App and other
//! tokens that cannot be limited to reading are refused by their prefix. Nothing here
//! reads a token from the environment or the desktop sign-in, and no write scope exists.
//!
//! The token is used for the signed clone, a single terminal `git fetch`, `pull`,
//! `clone`, `ls-remote` or `submodule` (through a credential helper git asks for
//! `https://github.com` and `https://www.github.com` only, #1014; scrubbed from the
//! output), and the agent's `github_read` tool. A terminal `git push` gets no credential.

use anyhow::Result;
use serde_json::{json, Value};
use std::fmt;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// What a token is asked for. Only reads exist: there is no write scope (#979). Git reads
/// (clone, fetch) take the read token directly ([`ReadTokenStore::current`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// Issues, pull requests, comments and repository metadata for `github_read`.
    ReadIssues,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    /// The person's fine-grained read token.
    ReadToken,
}

/// In-memory secret. Never serialized, never displayed, redacted in `Debug`,
/// and zeroized on `Drop`.
pub struct ResolvedToken {
    secret: Vec<u8>,
    // Read only by the tests; the binary never does.
    #[allow(dead_code)]
    pub source: TokenSource,
}

impl ResolvedToken {
    pub fn new(secret: String, source: TokenSource) -> Self {
        Self {
            secret: secret.into_bytes(),
            source,
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.secret).unwrap_or("")
    }

    fn zeroize(&mut self) {
        zeroize_bytes(&mut self.secret);
    }
}

fn zeroize_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        // SAFETY: `b` points at an initialized byte of this secret buffer.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    #[cfg(test)]
    {
        if !buf.is_empty() && buf.iter().all(|b| *b == 0) {
            DROP_SAW_ZEROED.with(|flag| flag.set(true));
        }
    }
    buf.clear();
}

fn zeroize_string(secret: &mut String) {
    let mut bytes = std::mem::take(secret).into_bytes();
    zeroize_bytes(&mut bytes);
}

impl fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResolvedToken([REDACTED])")
    }
}

impl Drop for ResolvedToken {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[async_trait::async_trait]
pub trait GitHubTokenProvider: Send + Sync {
    async fn resolve(
        &self,
        project_id: Option<&str>,
        owner: &str,
        repo: &str,
        scope: TokenScope,
    ) -> Result<Option<ResolvedToken>>;
}

struct SecretBytes {
    bytes: Vec<u8>,
}

impl SecretBytes {
    fn new(secret: &str) -> Self {
        Self {
            bytes: secret.as_bytes().to_vec(),
        }
    }

    fn expose(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.bytes);
    }
}

struct ReadTokenSlot {
    secret: SecretBytes,
    login: String,
}

/// The person's read token. The secret stays in this process and is zeroized on replace,
/// clear and drop. Nothing here writes a file; a restart starts without one, and the
/// desktop app sends it again from the OS keystore.
pub struct ReadTokenStore {
    slot: Mutex<Option<ReadTokenSlot>>,
}

impl ReadTokenStore {
    pub(crate) fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    pub(crate) fn set(&self, secret: &str, login: &str) {
        let next = ReadTokenSlot {
            secret: SecretBytes::new(secret),
            login: login.to_string(),
        };
        let mut guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(next);
    }

    pub(crate) fn clear(&self) {
        let mut guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    pub(crate) fn login(&self) -> Option<String> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|slot| slot.login.clone())
    }

    pub(crate) fn current(&self) -> Option<ResolvedToken> {
        let guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = guard.as_ref()?;
        Some(ResolvedToken::new(
            slot.secret.expose(),
            TokenSource::ReadToken,
        ))
    }
}

impl Drop for ReadTokenStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Resolves every read to the person's read token, or to none.
pub(crate) struct ReadTokenProvider {
    pub store: Arc<ReadTokenStore>,
}

#[async_trait::async_trait]
impl GitHubTokenProvider for ReadTokenProvider {
    async fn resolve(
        &self,
        _project_id: Option<&str>,
        _owner: &str,
        _repo: &str,
        _scope: TokenScope,
    ) -> Result<Option<ResolvedToken>> {
        Ok(self.store.current())
    }
}

/// Prefixes of GitHub tokens that cannot be limited to reading: classic personal access
/// tokens, OAuth tokens (the desktop sign-in and `gh auth token`), user-to-server, App
/// installation and refresh tokens.
const NOT_READ_ONLY_PREFIXES: [&str; 5] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"];

/// A fine-grained personal access token starts with this.
const FINE_GRAINED_PREFIX: &str = "github_pat_";

/// Shown when a token is refused: how to make one Petard takes.
pub(crate) const READ_TOKEN_HELP: &str = "Petard takes only a fine-grained personal access \
    token (it starts with github_pat_) with read-only access. On GitHub, open Settings > \
    Developer settings > Personal access tokens > Fine-grained tokens, choose the \
    repositories, and give it Contents: read (and Issues: read for the agent's issue \
    tools). Give it no write permission.";

/// `Ok` for a token that can be a fine-grained personal access token. A classic, OAuth,
/// App or unknown token is refused: none of those can be limited to reading. Whether a
/// fine-grained token has a write permission cannot be read from the token; the person
/// is told to give it none.
pub(crate) fn check_read_token(token: &str) -> std::result::Result<(), &'static str> {
    if NOT_READ_ONLY_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
    {
        return Err("this is a classic or OAuth GitHub token, which can write");
    }
    let Some(rest) = token.strip_prefix(FINE_GRAINED_PREFIX) else {
        return Err("this is not a fine-grained GitHub personal access token");
    };
    // A fine-grained token is `github_pat_` and then letters, digits and `_` (#1000 review).
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("this is not a well-formed fine-grained GitHub personal access token");
    }
    Ok(())
}

/// A classic, OAuth, user-to-server, installation or refresh token: one that can write.
/// Refused for every host, not only GitHub's (#1000 review): a percent-encoded or raw-IP
/// spelling can still reach GitHub.
pub(crate) fn is_write_capable_token(token: &str) -> bool {
    let token = token.trim();
    NOT_READ_ONLY_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

/// The refusal body for a token [`check_read_token`] refused.
pub(crate) fn read_token_refusal(status: u16, why: &str) -> (u16, Value) {
    (
        status,
        json!({
            "ok": false,
            "error": "read_token_refused",
            "detail": format!("{why}. {READ_TOKEN_HELP}"),
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionRoute {
    Session,
    Status,
}

/// `GET https://api.github.com/user` with redirects off. The error text never includes the token.
pub(crate) async fn fetch_login(
    api_base: &str,
    token: &str,
) -> std::result::Result<String, &'static str> {
    let base = api_base.trim_end_matches('/');
    let url = format!("{base}/user");
    if !bearer_stays_on_api_host(api_base, &url) {
        return Err("refusing to send the read token to a different host");
    }
    let client = crate::env_source::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "github user lookup failed")?;
    let response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", "petard-host/0.1")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|_| "github user lookup failed")?;
    if response.status().is_redirection() {
        return Err("github user lookup redirected");
    }
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| "github user lookup failed")?;
    if !status.is_success() {
        return Err("github rejected the read token");
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "github user lookup failed")?;
    let login = value
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if login.is_empty()
        || login.len() > 128
        || login.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("github user lookup failed");
    }
    Ok(login.to_string())
}

fn bearer_stays_on_api_host(api_base: &str, url: &str) -> bool {
    let Ok(base) = reqwest::Url::parse(api_base) else {
        return false;
    };
    let Ok(dest) = reqwest::Url::parse(url) else {
        return false;
    };
    dest.scheme() == base.scheme() && dest.host_str() == base.host_str()
}

fn take_token(body: &mut Value) -> String {
    match body.get_mut("token") {
        Some(Value::String(secret)) => std::mem::take(secret),
        _ => String::new(),
    }
}

fn token_status(store: &ReadTokenStore) -> Value {
    match store.login() {
        Some(login) => json!({
            "ok": true,
            "connected": true,
            "source": "read_token",
            "login": login,
        }),
        None => json!({
            "ok": true,
            "connected": false,
            "source": "none",
            "login": Value::Null,
        }),
    }
}

fn cleared_body() -> Value {
    json!({ "ok": true, "connected": false })
}

fn reject_token(status: u16, error: &str) -> (u16, Value) {
    (status, json!({ "ok": false, "error": error }))
}

/// The human read-token route. The token is kept only in `store`.
pub(crate) async fn ingest_read_token(
    store: &ReadTokenStore,
    method: &str,
    route: SessionRoute,
    body: &mut Value,
    raw: &mut Vec<u8>,
    api_base: &str,
) -> (u16, Value) {
    match (method, route) {
        ("GET", SessionRoute::Status) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            (200, token_status(store))
        }
        ("DELETE", SessionRoute::Session) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            store.clear();
            (200, cleared_body())
        }
        ("POST", SessionRoute::Session) => post_read_token(store, body, raw, api_base).await,
        _ => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            reject_token(405, "method not allowed")
        }
    }
}

async fn post_read_token(
    store: &ReadTokenStore,
    body: &mut Value,
    raw: &mut Vec<u8>,
    api_base: &str,
) -> (u16, Value) {
    let mut token = take_token(body);
    zeroize_bytes(raw);
    let trimmed = token.trim();
    if trimmed.is_empty() {
        zeroize_string(&mut token);
        store.clear();
        return (200, cleared_body());
    }
    if trimmed.len() != token.len()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        zeroize_string(&mut token);
        return reject_token(400, "invalid read token");
    }
    if let Err(why) = check_read_token(trimmed) {
        zeroize_string(&mut token);
        return read_token_refusal(400, why);
    }
    let owned = trimmed.to_string();
    zeroize_string(&mut token);
    match fetch_login(api_base, &owned).await {
        Ok(login) => {
            store.set(&owned, &login);
            let mut owned = owned;
            zeroize_string(&mut owned);
            (200, token_status(store))
        }
        Err(error) => {
            let mut owned = owned;
            zeroize_string(&mut owned);
            reject_token(401, error)
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static DROP_SAW_ZEROED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1000 review: `github_pat_` alone, or with a character a GitHub token cannot have,
    /// is not a read token.
    #[test]
    fn a_malformed_fine_grained_token_is_refused() {
        for rest in ["", "a-b", "a.b", "a/b", "a:b", "a b"] {
            let token = format!("{FINE_GRAINED_PREFIX}{rest}");
            assert!(check_read_token(&token).is_err(), "{token:?}");
        }
        assert!(check_read_token(&format!("{FINE_GRAINED_PREFIX}11A_b9")).is_ok());
        assert!(is_write_capable_token(&format!(" {}x", "ghs_")));
        assert!(!is_write_capable_token(&format!("{FINE_GRAINED_PREFIX}x")));
    }
    use crate::provider;

    /// A fine-grained-looking test token, built at run time.
    pub(crate) fn fine_grained(tag: &str) -> String {
        format!("{FINE_GRAINED_PREFIX}{tag}")
    }

    #[test]
    fn dropping_a_resolved_token_zeroizes_the_buffer_and_redacts_debug() {
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        let token = ResolvedToken::new("unit-test-secret".into(), TokenSource::ReadToken);
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("unit-test-secret"));
        assert!(rendered.contains("REDACTED"));
        drop(token);
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
    }

    #[test]
    fn host_tool_schema_has_no_commit_push_or_pull_request_tool() {
        let names: Vec<String> = provider::host_local_tool_schemas()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
            .collect();
        for forbidden in [
            "commit",
            "github_commit",
            "git_push",
            "push",
            "create_pr",
            "create_pull_request",
            "github_session",
            "export-files",
        ] {
            assert!(
                !names.iter().any(|name| name == forbidden),
                "agent tool list must stay read-only, found {forbidden}"
            );
        }
        assert!(names.iter().any(|name| name == "github_read"));
    }

    #[test]
    fn replacing_the_read_token_zeroizes_the_previous_one() {
        let store = ReadTokenStore::new();
        store.set(&fine_grained("first"), "guzino");
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        store.set(&fine_grained("second"), "guzino");
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
        let current = store.current().unwrap();
        assert_eq!(current.source, TokenSource::ReadToken);
        assert_eq!(current.as_str(), fine_grained("second"));
        assert_eq!(store.login().as_deref(), Some("guzino"));
    }

    #[test]
    fn dropping_the_store_zeroizes_the_token() {
        let store = ReadTokenStore::new();
        store.set(&fine_grained("exit"), "guzino");
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        drop(store);
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
    }

    /// #979: only a fine-grained token is taken; classic, OAuth, App and unknown ones are
    /// refused with a message saying how to make a read-only one.
    #[test]
    fn only_a_fine_grained_token_is_taken() {
        assert!(check_read_token(&fine_grained("abc")).is_ok());
        for prefix in NOT_READ_ONLY_PREFIXES {
            let token = format!("{prefix}abcdef");
            assert_eq!(
                check_read_token(&token),
                Err("this is a classic or OAuth GitHub token, which can write"),
                "{prefix}"
            );
        }
        for other in ["abcdef0123456789", "v1.0123456789abcdef", "github_pat"] {
            assert!(check_read_token(other).is_err(), "{other}");
        }
        let (status, body) = read_token_refusal(400, "x");
        assert_eq!(status, 400);
        assert!(body["detail"].as_str().unwrap().contains("Contents: read"));
    }

    /// A mock `GET /user` that answers for `accept` and refuses other bearers.
    async fn user_api(accept: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let bearer = format!("Bearer {accept}");
                let body = if path == "/user" && req.contains(&bearer) {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"login\":\"guzino\"}"
                } else if path == "/user" {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"message\":\"bad token\"}"
                } else {
                    "HTTP/1.1 302 Found\r\nLocation: http://evil.example/user\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(body.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    async fn post(store: &ReadTokenStore, api_base: &str, token: &str) -> (u16, Value) {
        let mut raw = serde_json::to_vec(&json!({ "token": token })).unwrap();
        let mut body: Value = serde_json::from_slice(&raw).unwrap();
        let reply = ingest_read_token(
            store,
            "POST",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            api_base,
        )
        .await;
        assert!(raw.is_empty() || raw.iter().all(|b| *b == 0));
        reply
    }

    #[tokio::test]
    async fn the_read_token_stays_in_ram_and_no_reply_carries_it() {
        let secret = fine_grained("session_sentinel_zz");
        let api_base = user_api(secret.clone()).await;
        let store = ReadTokenStore::new();

        let (status, reply) = post(&store, &api_base, &secret).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["connected"], true);
        assert_eq!(reply["source"], "read_token");
        assert_eq!(reply["login"], "guzino");
        assert!(!reply.to_string().contains(&secret));
        assert_eq!(store.current().unwrap().as_str(), secret);

        // GitHub refuses another token: the stored one stays.
        let (status, reply) = post(&store, &api_base, &fine_grained("other_zq")).await;
        assert_eq!(status, 401);
        assert!(!reply.to_string().contains("other_zq"));
        assert_eq!(store.current().unwrap().as_str(), secret);

        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        let mut raw = Vec::new();
        let mut body = json!({});
        let (status, reply) = ingest_read_token(
            &store,
            "DELETE",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["connected"], false);
        assert!(store.current().is_none());
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));

        let mut body = Value::Null;
        let (status, reply) = ingest_read_token(
            &store,
            "GET",
            SessionRoute::Status,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["source"], "none");

        // An empty post clears it.
        store.set(&secret, "guzino");
        let (status, reply) = post(&store, &api_base, "").await;
        assert_eq!((status, reply["connected"].as_bool()), (200, Some(false)));
        assert!(store.current().is_none());
    }

    /// #979: a classic or OAuth token is refused before it is sent anywhere or stored,
    /// even one GitHub would accept, and the stored read token stays.
    #[tokio::test]
    async fn a_classic_or_oauth_token_is_refused_and_never_stored() {
        let read = fine_grained("kept");
        let store = ReadTokenStore::new();
        store.set(&read, "guzino");
        for prefix in NOT_READ_ONLY_PREFIXES {
            let classic = format!("{prefix}classic_sentinel");
            // GitHub would accept it: the refusal is Petard's, not GitHub's.
            let api_base = user_api(classic.clone()).await;
            let (status, reply) = post(&store, &api_base, &classic).await;
            assert_eq!(status, 400, "{prefix}: {reply}");
            assert_eq!(reply["error"], "read_token_refused");
            assert!(reply["detail"].as_str().unwrap().contains("fine-grained"));
            assert!(!reply.to_string().contains("classic_sentinel"));
            assert_eq!(store.current().unwrap().as_str(), read, "{prefix}");
        }
    }

    /// Every read resolves to the read token, whatever the scope; the process environment
    /// and anything else are never consulted (#979).
    #[tokio::test]
    async fn every_read_resolves_to_the_read_token_or_none() {
        let store = Arc::new(ReadTokenStore::new());
        let provider = ReadTokenProvider {
            store: Arc::clone(&store),
        };
        let scope = TokenScope::ReadIssues;
        let none = provider
            .resolve(None, "guzino", "petard", scope)
            .await
            .unwrap();
        assert!(none.is_none());
        store.set(&fine_grained("r"), "guzino");
        let token = provider
            .resolve(None, "guzino", "petard", scope)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.as_str(), fine_grained("r"));
    }
}
