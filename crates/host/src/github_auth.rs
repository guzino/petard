// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! RAM-only GitHub token resolution for petard-host.
//!
//! Callers ask `GitHubTokenProvider` instead of reading the environment themselves.
//! A desktop session lives in a process-local slot, zeroized on replace, clear, and drop.
//! It is never written to disk or `.env`. The sandbox never sees it. This milestone does
//! not mint GitHub App installation tokens.

use anyhow::Result;
use serde_json::{json, Value};
use std::env;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// Read-only access for `github_read` (issues, pull requests, comments, repo metadata).
    ReadIssues,
    /// Read/write access for a later human-only commit and pull-request route.
    #[allow(dead_code)]
    WriteRepoAndPr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    #[allow(dead_code)]
    GitHubAppInstallation,
    DesktopSession,
    #[allow(dead_code)]
    OneShotRequest,
    EnvFallback,
}

/// In-memory secret. Never serialized, never displayed, redacted in `Debug`,
/// and zeroized on `Drop`.
pub struct ResolvedToken {
    secret: Vec<u8>,
    pub source: TokenSource,
    #[allow(dead_code)]
    pub expires_at_unix_ms: Option<u64>,
}

impl ResolvedToken {
    pub fn new(secret: String, source: TokenSource, expires_at_unix_ms: Option<u64>) -> Self {
        Self {
            secret: secret.into_bytes(),
            source,
            expires_at_unix_ms,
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

/// Headless CI and dev fallback. Not an end-user setup step.
///
/// Used only when the desktop session slot is empty. Resolution is `GITHUB_TOKEN`,
/// then `GH_TOKEN`, then `PETARD_GITHUB_TOKEN`.
pub struct EnvFallbackProvider;

#[async_trait::async_trait]
impl GitHubTokenProvider for EnvFallbackProvider {
    async fn resolve(
        &self,
        _project_id: Option<&str>,
        _owner: &str,
        _repo: &str,
        _scope: TokenScope,
    ) -> Result<Option<ResolvedToken>> {
        let _guard = lock_env();
        Ok(read_env_fallback())
    }
}

const ENV_KEYS: [&str; 3] = ["GITHUB_TOKEN", "GH_TOKEN", "PETARD_GITHUB_TOKEN"];

fn read_env_fallback() -> Option<ResolvedToken> {
    let secret = ENV_KEYS.into_iter().find_map(|key| {
        env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })?;
    Some(ResolvedToken::new(secret, TokenSource::EnvFallback, None))
}

fn env_mutex() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

fn lock_env() -> MutexGuard<'static, ()> {
    env_mutex().lock().unwrap_or_else(PoisonError::into_inner)
}

struct SessionSecret {
    bytes: Vec<u8>,
}

impl SessionSecret {
    fn new(secret: &str) -> Self {
        Self {
            bytes: secret.as_bytes().to_vec(),
        }
    }

    fn expose(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

impl Drop for SessionSecret {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.bytes);
    }
}

struct SessionSlot {
    secret: SessionSecret,
    login: String,
}

/// One desktop session. The secret stays in this process and is zeroized on
/// replace, clear, and drop. Nothing here writes a file.
pub struct DesktopSessionStore {
    slot: Mutex<Option<SessionSlot>>,
}

impl DesktopSessionStore {
    pub(crate) fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    pub(crate) fn set(&self, secret: &str, login: &str) {
        let next = SessionSlot {
            secret: SessionSecret::new(secret),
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
            TokenSource::DesktopSession,
            None,
        ))
    }
}

impl Drop for DesktopSessionStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Desktop session first, then the CI env fallback. No installation mint.
pub(crate) struct SessionThenEnv {
    pub session: Arc<DesktopSessionStore>,
}

#[async_trait::async_trait]
impl GitHubTokenProvider for SessionThenEnv {
    async fn resolve(
        &self,
        project_id: Option<&str>,
        owner: &str,
        repo: &str,
        scope: TokenScope,
    ) -> Result<Option<ResolvedToken>> {
        if let Some(token) = self.session.current() {
            return Ok(Some(token));
        }
        EnvFallbackProvider
            .resolve(project_id, owner, repo, scope)
            .await
    }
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
    if !session_bearer_stays_on_api_host(api_base, &url) {
        return Err("refusing to send the session token to a different host");
    }
    let client = reqwest::Client::builder()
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
        return Err("github rejected the session token");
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

fn session_bearer_stays_on_api_host(api_base: &str, url: &str) -> bool {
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

fn session_status(store: &DesktopSessionStore) -> Value {
    if let Some(login) = store.login() {
        return json!({
            "ok": true,
            "connected": true,
            "source": "desktop_session",
            "login": login,
        });
    }
    let _guard = lock_env();
    if read_env_fallback().is_some() {
        return json!({
            "ok": true,
            "connected": true,
            "source": "env_fallback",
            "login": Value::Null,
        });
    }
    json!({
        "ok": true,
        "connected": false,
        "source": "none",
        "login": Value::Null,
    })
}

fn cleared_body() -> Value {
    json!({ "ok": true, "connected": false })
}

fn reject_token(status: u16, error: &str) -> (u16, Value) {
    (status, json!({ "ok": false, "error": error }))
}

/// Human session route. Stores the token only in `store`. `workspace` is never written.
pub(crate) async fn ingest_github_session(
    store: &DesktopSessionStore,
    workspace: &Path,
    method: &str,
    route: SessionRoute,
    body: &mut Value,
    raw: &mut Vec<u8>,
    api_base: &str,
) -> (u16, Value) {
    let _ = std::fs::metadata(workspace);
    match (method, route) {
        ("GET", SessionRoute::Status) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            (200, session_status(store))
        }
        ("DELETE", SessionRoute::Session) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            store.clear();
            (200, cleared_body())
        }
        ("POST", SessionRoute::Session) => post_session(store, body, raw, api_base).await,
        _ => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            reject_token(405, "method not allowed")
        }
    }
}

async fn post_session(
    store: &DesktopSessionStore,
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
        return reject_token(400, "invalid session token");
    }
    let owned = trimmed.to_string();
    zeroize_string(&mut token);
    match fetch_login(api_base, &owned).await {
        Ok(login) => {
            store.set(&owned, &login);
            let mut owned = owned;
            zeroize_string(&mut owned);
            let mut reply = session_status(store);
            if let Some(obj) = reply.as_object_mut() {
                obj.remove("token");
            }
            (200, reply)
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
    use crate::provider;

    #[test]
    fn dropping_a_resolved_token_zeroizes_the_buffer_and_redacts_debug() {
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        let token = ResolvedToken::new("unit-test-secret".into(), TokenSource::EnvFallback, None);
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("unit-test-secret"));
        assert!(rendered.contains("REDACTED"));
        drop(token);
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
    }

    #[tokio::test]
    async fn env_fallback_order_when_session_and_installation_are_absent() {
        let saved: Vec<(&str, Option<String>)> = ENV_KEYS
            .iter()
            .map(|key| (*key, env::var(key).ok()))
            .collect();
        let _restore = EnvRestore { saved };
        for key in ENV_KEYS {
            env::remove_var(key);
        }

        let provider = EnvFallbackProvider;
        let none = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap();
        assert!(none.is_none());

        env::set_var("PETARD_GITHUB_TOKEN", "from-petard");
        let petard = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(petard.source, TokenSource::EnvFallback);
        assert_eq!(petard.as_str(), "from-petard");

        env::set_var("GH_TOKEN", "from-gh");
        let gh = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gh.as_str(), "from-gh");

        env::set_var("GITHUB_TOKEN", "   ");
        let skipped_blank = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(skipped_blank.as_str(), "from-gh");

        env::set_var("GITHUB_TOKEN", "from-github");
        let first = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_str(), "from-github");
    }

    struct EnvRestore {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(previous) => env::set_var(key, previous),
                    None => env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn host_tool_schema_has_no_commit_push_or_pull_request_tool() {
        let names: Vec<String> = provider::host_local_tool_schemas()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
            .collect();
        for forbidden in [
            "commit",
            "git_push",
            "push",
            "create_pr",
            "create_pull_request",
        ] {
            assert!(
                !names.iter().any(|name| name == forbidden),
                "agent tool list must stay read-only, found {forbidden}"
            );
        }
        assert!(names.iter().any(|name| name == "github_read"));
        for forbidden in ["github_session", "export-files"] {
            assert!(
                !names.iter().any(|name| name == forbidden),
                "agent tool list must stay read-only, found {forbidden}"
            );
        }
    }

    #[test]
    fn replacing_a_session_zeroizes_the_previous_token() {
        let store = DesktopSessionStore::new();
        store.set("first-session-token", "guzino");
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        store.set("second-session-token", "guzino");
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
        let current = store.current().unwrap();
        assert_eq!(current.source, TokenSource::DesktopSession);
        assert_eq!(current.as_str(), "second-session-token");
        assert_eq!(store.login().as_deref(), Some("guzino"));
    }

    #[test]
    fn dropping_the_session_store_zeroizes_the_token() {
        let store = DesktopSessionStore::new();
        store.set("exit-session-token", "guzino");
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        drop(store);
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
    }

    #[tokio::test]
    async fn session_token_wins_over_env_and_an_empty_post_clears_it() {
        let saved: Vec<(&str, Option<String>)> = ENV_KEYS
            .iter()
            .map(|key| (*key, env::var(key).ok()))
            .collect();
        let _restore = EnvRestore { saved };
        for key in ENV_KEYS {
            env::remove_var(key);
        }
        env::set_var("GITHUB_TOKEN", "from-env-should-lose");

        let store = Arc::new(DesktopSessionStore::new());
        store.set("from-session", "guzino");
        let provider = SessionThenEnv {
            session: Arc::clone(&store),
        };
        let resolved = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.source, TokenSource::DesktopSession);
        assert_eq!(resolved.as_str(), "from-session");

        let dir =
            std::env::temp_dir().join(format!("petard-session-{}-{}", std::process::id(), "empty"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = Value::Null;
        let mut raw = Vec::new();
        let (status, reply) = ingest_github_session(
            &store,
            &dir,
            "POST",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            "http://127.0.0.1:1",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["connected"], false);
        assert!(reply.get("token").is_none());
        assert!(store.current().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_post_stays_in_ram_and_the_response_has_no_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let saved: Vec<(&str, Option<String>)> = ENV_KEYS
            .iter()
            .map(|key| (*key, env::var(key).ok()))
            .collect();
        let _restore = EnvRestore { saved };
        for key in ENV_KEYS {
            env::remove_var(key);
        }

        let secret = "ghp_session_sentinel_zz";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let api_base = format!("http://{addr}");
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
                let body = if path == "/user" && req.contains("Bearer ghp_session_sentinel_zz") {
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

        let dir = std::env::temp_dir().join(format!("petard-session-ram-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), "keep").unwrap();
        let env_path = dir.join(".env");
        assert!(!env_path.exists());
        let mut before = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        before.sort();

        let store = DesktopSessionStore::new();
        let mut raw = serde_json::to_vec(&json!({ "token": secret })).unwrap();
        let mut body: Value = serde_json::from_slice(&raw).unwrap();
        let (status, reply) = ingest_github_session(
            &store,
            &dir,
            "POST",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["connected"], true);
        assert_eq!(reply["source"], "desktop_session");
        assert_eq!(reply["login"], "guzino");
        assert!(reply.get("token").is_none());
        assert!(!reply.to_string().contains(secret));
        assert!(raw.is_empty() || raw.iter().all(|b| *b == 0));
        assert_eq!(store.current().unwrap().as_str(), secret);
        assert!(!env_path.exists());
        let mut after = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        after.sort();
        assert_eq!(before, after);
        let kept = std::fs::read_to_string(dir.join("keep.txt")).unwrap();
        assert_eq!(kept, "keep");
        assert!(!kept.contains(secret));

        let mut raw = serde_json::to_vec(&json!({ "token": "ghp_rejected_token" })).unwrap();
        let mut body: Value = serde_json::from_slice(&raw).unwrap();
        let (status, reply) = ingest_github_session(
            &store,
            &dir,
            "POST",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 401);
        assert!(reply.get("token").is_none());
        assert!(!reply.to_string().contains("ghp_rejected_token"));
        assert_eq!(store.current().unwrap().as_str(), secret);

        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        let mut raw = Vec::new();
        let mut body = json!({});
        let (status, reply) = ingest_github_session(
            &store,
            &dir,
            "DELETE",
            SessionRoute::Session,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["connected"], false);
        assert!(reply.get("token").is_none());
        assert!(store.current().is_none());
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));

        let mut raw = Vec::new();
        let mut body = Value::Null;
        let (status, reply) = ingest_github_session(
            &store,
            &dir,
            "GET",
            SessionRoute::Status,
            &mut body,
            &mut raw,
            &api_base,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["source"], "none");
        assert!(reply.get("token").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
