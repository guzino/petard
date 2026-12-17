// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! RAM-only GitHub token resolution for petard-host.
//!
//! Callers ask `GitHubTokenProvider` instead of reading the environment themselves.
//! A desktop session lives in a process-local slot, zeroized on replace, clear, and drop.
//! A SaaS installation id may be stored on disk with the OAuth identity. The short-lived
//! installation token stays in RAM and is zeroized on eviction and drop. The sandbox does
//! not store a token. A single terminal `git fetch`, `pull`, `push`, `clone`, `ls-remote`,
//! or `submodule` invocation receives a fresh ephemeral askpass, and the tool result is scrubbed.

use crate::env_source::EnvSource;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// Read-only access for `github_read` (issues, pull requests, comments, repo metadata).
    ReadIssues,
    /// Contents read for HTTP git fetch, pull, clone, ls-remote, and submodule.
    /// A desktop session or host env token ignores this scope.
    ReadContents,
    /// Read/write access for a later human-only commit and pull-request route.
    /// The minter maps this scope. No commit or pull-request route constructs it yet.
    #[allow(dead_code)]
    WriteRepoAndPr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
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
    // Read only by the tests; the binary never does.
    #[allow(dead_code)]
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
/// then `GH_TOKEN`, then `PETARD_GITHUB_TOKEN`, read from `env`.
#[derive(Default)]
pub struct EnvFallbackProvider {
    pub(crate) env: EnvSource,
}

#[async_trait::async_trait]
impl GitHubTokenProvider for EnvFallbackProvider {
    async fn resolve(
        &self,
        _project_id: Option<&str>,
        _owner: &str,
        _repo: &str,
        _scope: TokenScope,
    ) -> Result<Option<ResolvedToken>> {
        Ok(read_env_fallback(&self.env))
    }
}

const ENV_KEYS: [&str; 3] = ["GITHUB_TOKEN", "GH_TOKEN", "PETARD_GITHUB_TOKEN"];

fn read_env_fallback(env: &EnvSource) -> Option<ResolvedToken> {
    let secret = ENV_KEYS.into_iter().find_map(|key| {
        env.var(key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })?;
    Some(ResolvedToken::new(secret, TokenSource::EnvFallback, None))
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

/// Desktop session, then a SaaS installation token, then the CI env fallback.
pub(crate) struct SessionThenEnv {
    pub session: Arc<DesktopSessionStore>,
    pub installs: Arc<InstallationStore>,
    pub api_base: String,
    /// App credentials and the CI fallback token. `EnvSource::process()` in production.
    pub env: EnvSource,
}

impl SessionThenEnv {
    #[allow(dead_code)]
    pub(crate) fn from_session(session: Arc<DesktopSessionStore>) -> Self {
        Self {
            session,
            installs: Arc::new(InstallationStore::new()),
            api_base: "https://api.github.com".into(),
            env: EnvSource::process(),
        }
    }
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
        let now = unix_now();
        if let Some(token) = self
            .installs
            .mint_for(owner, repo, scope, &self.api_base, now, &self.env)
            .await?
        {
            return Ok(Some(token));
        }
        EnvFallbackProvider {
            env: self.env.clone(),
        }
        .resolve(project_id, owner, repo, scope)
        .await
    }
}

const APP_ID_ENV: &str = "PETARD_GITHUB_APP_ID";
const APP_KEY_ENV: &str = "PETARD_GITHUB_APP_PRIVATE_KEY";
const APP_JWT_TTL_SECS: u64 = 5 * 60;
const CACHE_REFRESH_SKEW_SECS: u64 = 5 * 60;

#[derive(Clone)]
pub(crate) struct InstallationRecord {
    pub installation_id: u64,
    pub login: String,
    pub name: String,
    pub email: String,
    pub repos: Vec<String>,
}

impl InstallationRecord {
    fn allows(&self, owner: &str, repo: &str) -> bool {
        // GitHub names compare without case (#965).
        let full = format!("{owner}/{repo}");
        self.repos
            .iter()
            .any(|item| item.eq_ignore_ascii_case(&full))
    }

    fn to_value(&self) -> Value {
        json!({
            "installation_id": self.installation_id,
            "login": self.login,
            "name": self.name,
            "email": self.email,
            "repos": self.repos,
        })
    }
}

struct CachedMint {
    secret: SessionSecret,
    expires_at_unix: u64,
}

/// The GitHub App installation the person connected (`POST /github/installation`, signed
/// by the desktop app) and the tokens minted for it, in petard-host's memory only (#783).
///
/// It used to be `/workspace/.petard/github_installation.json`, read again on every use.
/// The agent's commands run as the same uid as petard-host, so they could rewrite the
/// installation id, the repos tokens are minted for and the commit identity there without
/// the signed route, and no other path in the container is out of their reach. The record
/// now lives where the desktop session does: in the daemon (non-dumpable, #775), set and
/// cleared only by the signed route; after a restart the app connects again. The old file
/// is never read ([`note_retired_workspace_record`]).
pub(crate) struct InstallationStore {
    record: Mutex<Option<InstallationRecord>>,
    cache: Mutex<BTreeMap<String, CachedMint>>,
}

impl InstallationStore {
    pub(crate) fn new() -> Self {
        Self {
            record: Mutex::new(None),
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn cache_key(installation_id: u64, repo: &str, scope: TokenScope) -> String {
        let scope = match scope {
            TokenScope::ReadIssues => "read",
            TokenScope::ReadContents => "contents",
            TokenScope::WriteRepoAndPr => "write",
        };
        format!("{installation_id}\n{repo}\n{scope}")
    }

    pub(crate) fn record(&self) -> Option<InstallationRecord> {
        self.record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn save(&self, record: &InstallationRecord) -> Result<(), &'static str> {
        if value_has_secret_field(&record.to_value()) {
            return Err("installation record must not contain a token");
        }
        *self.record.lock().unwrap_or_else(PoisonError::into_inner) = Some(record.clone());
        self.clear_cache();
        Ok(())
    }

    pub(crate) fn disconnect(&self) -> Result<(), &'static str> {
        *self.record.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.clear_cache();
        Ok(())
    }

    fn clear_cache(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.clear();
    }

    fn cached(&self, key: &str, now: u64) -> Option<ResolvedToken> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = cache.get(key).is_some_and(|entry| {
            now < entry
                .expires_at_unix
                .saturating_sub(CACHE_REFRESH_SKEW_SECS)
        });
        if fresh {
            let entry = cache.get(key)?;
            return Some(ResolvedToken::new(
                entry.secret.expose(),
                TokenSource::GitHubAppInstallation,
                Some(entry.expires_at_unix.saturating_mul(1000)),
            ));
        }
        cache.remove(key);
        None
    }

    fn remember(&self, key: String, secret: &str, expires_at_unix: u64) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.insert(
            key,
            CachedMint {
                secret: SessionSecret::new(secret),
                expires_at_unix,
            },
        );
    }

    pub(crate) async fn mint_for(
        &self,
        owner: &str,
        repo: &str,
        scope: TokenScope,
        api_base: &str,
        now: u64,
        env: &EnvSource,
    ) -> Result<Option<ResolvedToken>> {
        let Some(record) = self.record() else {
            return Ok(None);
        };
        if !record.allows(owner, repo) {
            return Ok(None);
        }
        let key = Self::cache_key(record.installation_id, repo, scope);
        if let Some(hit) = self.cached(&key, now) {
            return Ok(Some(hit));
        }
        let Some((app_id, pem)) = read_app_credentials(env)? else {
            anyhow::bail!("github app credentials are not configured");
        };
        let jwt = sign_app_jwt(&app_id, pem.as_str(), now).map_err(|err| anyhow::anyhow!(err))?;
        let minted =
            request_installation_token(api_base, jwt.as_str(), record.installation_id, repo, scope)
                .await;
        drop(jwt);
        drop(pem);
        let (mut token, expires_at) = minted?;
        self.remember(key, &token, expires_at);
        let resolved = ResolvedToken::new(
            token.clone(),
            TokenSource::GitHubAppInstallation,
            Some(expires_at.saturating_mul(1000)),
        );
        zeroize_string(&mut token);
        Ok(Some(resolved))
    }
}

impl Drop for InstallationStore {
    fn drop(&mut self) {
        self.clear_cache();
    }
}

/// The store petard-host makes for `workspace` (a test seam for #783's tests).
#[cfg(test)]
pub(crate) fn store_for_workspace(_workspace: &Path) -> InstallationStore {
    InstallationStore::new()
}

/// Where the installation record used to be, under the workspace (#783).
pub(crate) const RETIRED_INSTALLATION_FILE: &str = ".petard/github_installation.json";

/// At startup: says once, on the audit log, that a workspace installation record is no
/// longer read (#783). Its bytes are agent-writable, so it is not migrated: importing it
/// would trust whatever the agent last wrote there. Only `symlink_metadata` is taken (no
/// link followed, nothing opened, renamed or removed), so a symlink, hard link, FIFO or
/// directory in its place changes nothing. Returns whether something was there.
pub(crate) fn note_retired_workspace_record(workspace: &Path) -> bool {
    let path = workspace.join(RETIRED_INSTALLATION_FILE);
    if std::fs::symlink_metadata(&path).is_err() {
        return false;
    }
    tracing::warn!(
        target: "petard_host::audit",
        path = %path.display(),
        "github installation record in the workspace is no longer read (#783); \
         the desktop app connects the installation again"
    );
    true
}

struct SecretText(String);

impl SecretText {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretText {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

fn read_app_credentials(env: &EnvSource) -> Result<Option<(String, SecretText)>> {
    let app_id = env
        .var(APP_ID_ENV)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let pem = env
        .var(APP_KEY_ENV)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    match (app_id, pem) {
        (Some(app_id), Some(pem)) => Ok(Some((app_id, SecretText(pem)))),
        _ => Ok(None),
    }
}

fn value_has_secret_field(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.keys().any(|key| {
        let folded = key.to_ascii_lowercase();
        folded.contains("token")
            || folded.contains("secret")
            || folded.contains("private")
            || folded == "jwt"
            || folded == "pem"
    })
}

fn parse_record(value: &Value) -> Option<InstallationRecord> {
    let installation_id = value.get("installation_id")?.as_u64()?;
    if installation_id == 0 {
        return None;
    }
    let login = value.get("login")?.as_str()?.trim();
    if login.is_empty() || login.len() > 128 || login.chars().any(|c| c.is_control()) {
        return None;
    }
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let email = value
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let repos = value
        .get("repos")?
        .as_array()?
        .iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .filter(|item| {
            item.split_once('/')
                .is_some_and(|(o, r)| !o.is_empty() && !r.is_empty())
        })
        .collect::<Vec<_>>();
    if repos.is_empty() {
        return None;
    }
    Some(InstallationRecord {
        installation_id,
        login: login.to_string(),
        name: name.to_string(),
        email: email.to_string(),
        repos,
    })
}

pub(crate) fn connect_record(body: &Value) -> Result<InstallationRecord, &'static str> {
    if value_has_secret_field(body) {
        return Err("installation connect must not include a token");
    }
    parse_record(body).ok_or("installation_id, login, and repos are required")
}

/// Installation-token scope for one sandbox git command.
/// Push can write contents. Every other git network command can read contents.
/// Session and env tokens do not use this scope.
pub(crate) fn git_http_scope(push: bool) -> TokenScope {
    if push {
        TokenScope::WriteRepoAndPr
    } else {
        TokenScope::ReadContents
    }
}

pub(crate) fn access_token_body(repo: &str, scope: TokenScope) -> Value {
    let permissions = match scope {
        TokenScope::ReadIssues => json!({
            "issues": "read",
            "pull_requests": "read",
            "metadata": "read",
        }),
        TokenScope::ReadContents => json!({
            "contents": "read",
            "metadata": "read",
        }),
        TokenScope::WriteRepoAndPr => json!({
            "contents": "write",
            "pull_requests": "write",
            "metadata": "read",
        }),
    };
    json!({
        "repositories": [repo],
        "permissions": permissions,
    })
}

fn sign_app_jwt(app_id: &str, pem: &str, now: u64) -> Result<SecretText, &'static str> {
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = b64url(
        &serde_json::to_vec(&json!({
            "iat": now,
            "exp": now.saturating_add(APP_JWT_TTL_SECS),
            "iss": app_id,
        }))
        .map_err(|_| "app jwt failed")?,
    );
    let signing_input = format!("{header}.{payload}");
    let (mut der, pkcs8) = decode_private_key(pem)?;
    let signed = sign_rs256(&der, pkcs8, signing_input.as_bytes());
    zeroize_bytes(&mut der);
    let signature = signed?;
    Ok(SecretText(format!(
        "{signing_input}.{}",
        b64url(&signature)
    )))
}

fn decode_private_key(pem: &str) -> Result<(Vec<u8>, bool), &'static str> {
    let pkcs8 = pem.contains("BEGIN PRIVATE KEY");
    let pkcs1 = pem.contains("BEGIN RSA PRIVATE KEY");
    if !pkcs8 && !pkcs1 && !pem.contains("-----") {
        let der = base64_decode(pem.trim()).map_err(|_| "invalid app private key")?;
        return Ok((der, true));
    }
    let mut b64 = String::new();
    for line in pem.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("-----") {
            continue;
        }
        b64.push_str(line);
    }
    let der = base64_decode(&b64).map_err(|_| "invalid app private key")?;
    Ok((der, pkcs8 || !pkcs1))
}

fn sign_rs256(der: &[u8], pkcs8: bool, message: &[u8]) -> Result<Vec<u8>, &'static str> {
    let key = if pkcs8 {
        ring::signature::RsaKeyPair::from_pkcs8(der)
    } else {
        ring::signature::RsaKeyPair::from_der(der)
    }
    .map_err(|_| "invalid app private key")?;
    let mut signature = vec![0u8; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        message,
        &mut signature,
    )
    .map_err(|_| "app jwt signature failed")?;
    Ok(signature)
}

async fn request_installation_token(
    api_base: &str,
    jwt: &str,
    installation_id: u64,
    repo: &str,
    scope: TokenScope,
) -> Result<(String, u64)> {
    let base = api_base.trim_end_matches('/');
    let url = format!("{base}/app/installations/{installation_id}/access_tokens");
    if !session_bearer_stays_on_api_host(api_base, &url) {
        anyhow::bail!("refusing to send the app jwt to a different host");
    }
    let client = crate::env_source::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| anyhow::anyhow!("github installation mint failed"))?;
    let response = client
        .post(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt}"))
        .header("User-Agent", "petard-host/0.1")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .json(&access_token_body(repo, scope))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("github installation mint failed"))?;
    if response.status().is_redirection() || !response.status().is_success() {
        anyhow::bail!("github installation mint failed");
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| anyhow::anyhow!("github installation mint failed"))?;
    let mut value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("github installation mint failed"))?;
    let mut token = match value.get_mut("token") {
        Some(Value::String(secret)) => std::mem::take(secret),
        _ => anyhow::bail!("github installation mint failed"),
    };
    let expires_at = value
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(parse_unix_utc)
        .ok_or_else(|| anyhow::anyhow!("github installation mint failed"))?;
    if token.is_empty() {
        zeroize_string(&mut token);
        anyhow::bail!("github installation mint failed");
    }
    Ok((token, expires_at))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn parse_unix_utc(text: &str) -> Option<u64> {
    let text = text.trim().trim_end_matches('Z');
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let time = time.split('.').next()?;
    let mut time_parts = time.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    Some(
        (days as u64)
            .saturating_mul(86_400)
            .saturating_add(hour as u64 * 3600)
            .saturating_add(minute as u64 * 60)
            .saturating_add(second as u64),
    )
}

fn days_from_civil(mut year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > 31 {
        return None;
    }
    year -= i32::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = (year - era * 400) as u64;
    let month_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * month_adj as u64 + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era as i64 * 146_097 + doe as i64 - 719_468)
}

#[cfg(test)]
fn pem_encode_pkcs8(der: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut body = String::new();
    let mut i = 0;
    while i + 3 <= der.len() {
        let n = ((der[i] as u32) << 16) | ((der[i + 1] as u32) << 8) | der[i + 2] as u32;
        body.push(TABLE[((n >> 18) & 63) as usize] as char);
        body.push(TABLE[((n >> 12) & 63) as usize] as char);
        body.push(TABLE[((n >> 6) & 63) as usize] as char);
        body.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    if i < der.len() {
        let rem = der.len() - i;
        let mut n = (der[i] as u32) << 16;
        if rem == 2 {
            n |= (der[i + 1] as u32) << 8;
        }
        body.push(TABLE[((n >> 18) & 63) as usize] as char);
        body.push(TABLE[((n >> 12) & 63) as usize] as char);
        if rem == 2 {
            body.push(TABLE[((n >> 6) & 63) as usize] as char);
            body.push('=');
        } else {
            body.push('=');
            body.push('=');
        }
    }
    let mut wrapped = String::from("-----BEGIN PRIVATE KEY-----\n");
    for (n, ch) in body.chars().enumerate() {
        if n > 0 && n % 64 == 0 {
            wrapped.push('\n');
        }
        wrapped.push(ch);
    }
    wrapped.push_str("\n-----END PRIVATE KEY-----\n");
    wrapped
}

fn b64url(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    if i < data.len() {
        let rem = data.len() - i;
        let mut n = (data[i] as u32) << 16;
        if rem == 2 {
            n |= (data[i + 1] as u32) << 8;
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if rem == 2 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
    }
    out.retain(|c| c != '=');
    out.replace('+', "-").replace('/', "_")
}

fn base64_decode(text: &str) -> Result<Vec<u8>, ()> {
    fn val(c: u8) -> Result<u8, ()> {
        Ok(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(()),
        })
    }
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            break;
        }
        let a = val(bytes[i])?;
        let b = if i + 1 < bytes.len() && bytes[i + 1] != b'=' {
            val(bytes[i + 1])?
        } else {
            0
        };
        let c = if i + 2 < bytes.len() && bytes[i + 2] != b'=' {
            val(bytes[i + 2])?
        } else {
            0
        };
        let d = if i + 3 < bytes.len() && bytes[i + 3] != b'=' {
            val(bytes[i + 3])?
        } else {
            0
        };
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | d as u32;
        out.push((n >> 16) as u8);
        if i + 2 < bytes.len() && bytes[i + 2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if i + 3 < bytes.len() && bytes[i + 3] != b'=' {
            out.push(n as u8);
        }
        i += 4;
    }
    Ok(out)
}

pub(crate) async fn ingest_github_installation(
    installs: &InstallationStore,
    method: &str,
    body: &mut Value,
    raw: &mut Vec<u8>,
) -> (u16, Value) {
    zeroize_bytes(raw);
    match method {
        "DELETE" => {
            if installs.disconnect().is_err() {
                return reject_token(500, "installation record failed");
            }
            (200, json!({ "ok": true, "connected": false }))
        }
        "POST" => match connect_record(body) {
            Ok(record) => {
                let login = record.login.clone();
                let installation_id = record.installation_id;
                if installs.save(&record).is_err() {
                    return reject_token(500, "installation record failed");
                }
                (
                    200,
                    json!({
                        "ok": true,
                        "connected": true,
                        "source": "github_app",
                        "login": login,
                        "installation_id": installation_id,
                    }),
                )
            }
            Err(error) => reject_token(400, error),
        },
        _ => reject_token(405, "method not allowed"),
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

fn session_status(
    store: &DesktopSessionStore,
    install: Option<&InstallationRecord>,
    env: &EnvSource,
) -> Value {
    if let Some(login) = store.login() {
        return json!({
            "ok": true,
            "connected": true,
            "source": "desktop_session",
            "login": login,
        });
    }
    if let Some(record) = install {
        return json!({
            "ok": true,
            "connected": true,
            "source": "github_app",
            "login": record.login,
            "installation_id": record.installation_id,
        });
    }
    if read_env_fallback(env).is_some() {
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
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ingest_github_session(
    store: &DesktopSessionStore,
    workspace: &Path,
    method: &str,
    route: SessionRoute,
    body: &mut Value,
    raw: &mut Vec<u8>,
    api_base: &str,
    install: Option<&InstallationRecord>,
    env: &EnvSource,
) -> (u16, Value) {
    let _ = std::fs::metadata(workspace);
    match (method, route) {
        ("GET", SessionRoute::Status) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            (200, session_status(store, install, env))
        }
        ("DELETE", SessionRoute::Session) => {
            zeroize_bytes(raw);
            let mut token = take_token(body);
            zeroize_string(&mut token);
            store.clear();
            (200, cleared_body())
        }
        ("POST", SessionRoute::Session) => {
            post_session(store, body, raw, api_base, install, env).await
        }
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
    install: Option<&InstallationRecord>,
    env: &EnvSource,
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
            let mut reply = session_status(store, install, env);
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
        let env = isolated_env();
        let provider = EnvFallbackProvider { env: env.clone() };
        let none = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap();
        assert!(none.is_none());

        env.set("PETARD_GITHUB_TOKEN", "from-petard");
        let petard = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(petard.source, TokenSource::EnvFallback);
        assert_eq!(petard.as_str(), "from-petard");

        env.set("GH_TOKEN", "from-gh");
        let gh = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gh.as_str(), "from-gh");

        env.set("GITHUB_TOKEN", "   ");
        let skipped_blank = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(skipped_blank.as_str(), "from-gh");

        env.set("GITHUB_TOKEN", "from-github");
        let first = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_str(), "from-github");
    }

    /// Every GitHub variable hidden, whatever the real environment holds. Tests set
    /// values on this overlay and never touch the process environment (#536).
    fn isolated_env() -> EnvSource {
        let hidden: Vec<(&str, Option<&str>)> = ENV_KEYS
            .iter()
            .chain([APP_ID_ENV, APP_KEY_ENV].iter())
            .map(|key| (*key, None))
            .collect();
        EnvSource::overlay(&hidden)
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
        let env = isolated_env();
        env.set("GITHUB_TOKEN", "from-env-should-lose");

        let store = Arc::new(DesktopSessionStore::new());
        store.set("from-session", "guzino");
        let provider = SessionThenEnv {
            env: env.clone(),
            ..SessionThenEnv::from_session(Arc::clone(&store))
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
            None,
            &env,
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
        let env = isolated_env();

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
            None,
            &env,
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
            None,
            &env,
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
            None,
            &env,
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
            None,
            &env,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["source"], "none");
        assert!(reply.get("token").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_jwt_is_rs256_and_expires_in_five_minutes() {
        const PKCS8: &[u8] = include_bytes!("../testdata/rsa_test_private_key_2048.p8");
        let pem = pem_encode_pkcs8(PKCS8);
        let now = 1_700_000_000u64;
        let jwt = sign_app_jwt("4242", &pem, now).unwrap();
        let mut parts = jwt.as_str().split('.');
        let header_b64 = parts.next().unwrap();
        let payload_b64 = parts.next().unwrap();
        let sig_b64 = parts.next().unwrap();
        assert!(parts.next().is_none());
        let header: Value = serde_json::from_slice(&base64_decode(header_b64).unwrap()).unwrap();
        let payload: Value = serde_json::from_slice(&base64_decode(payload_b64).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(payload["iss"], "4242");
        assert_eq!(payload["iat"], now);
        assert_eq!(payload["exp"], now + 300);
        let signing = format!("{header_b64}.{payload_b64}");
        let signature = base64_decode(sig_b64).unwrap();
        let key = ring::signature::RsaKeyPair::from_pkcs8(PKCS8).unwrap();
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            key.public().as_ref(),
        );
        public
            .verify(signing.as_bytes(), &signature)
            .expect("rs256");
        assert!(!jwt.as_str().contains("BEGIN PRIVATE KEY"));
    }

    #[test]
    fn git_http_scope_reads_contents_unless_push() {
        assert_eq!(git_http_scope(false), TokenScope::ReadContents);
        assert_eq!(git_http_scope(true), TokenScope::WriteRepoAndPr);
        let body = access_token_body("petard", git_http_scope(false));
        assert_eq!(body["permissions"]["contents"], "read");
    }

    #[test]
    fn access_token_permissions_follow_the_scope() {
        let read = access_token_body("petard", TokenScope::ReadIssues);
        assert_eq!(read["repositories"][0], "petard");
        assert_eq!(read["permissions"]["issues"], "read");
        assert_eq!(read["permissions"]["pull_requests"], "read");
        assert_eq!(read["permissions"]["metadata"], "read");
        assert!(read["permissions"].get("contents").is_none());
        let contents = access_token_body("petard", TokenScope::ReadContents);
        assert_eq!(contents["permissions"]["contents"], "read");
        assert_eq!(contents["permissions"]["metadata"], "read");
        assert!(contents["permissions"].get("issues").is_none());
        assert!(contents["permissions"].get("pull_requests").is_none());
        let write = access_token_body("petard", TokenScope::WriteRepoAndPr);
        assert_eq!(write["repositories"], json!(["petard"]));
        assert_eq!(write["permissions"]["contents"], "write");
        assert_eq!(write["permissions"]["pull_requests"], "write");
        assert_eq!(write["permissions"]["metadata"], "read");
        assert!(write["permissions"].get("issues").is_none());
    }

    #[test]
    fn installation_record_keeps_the_id_and_identity_and_drops_the_cached_token() {
        assert_eq!(parse_unix_utc("1970-01-01T00:00:00Z"), Some(0));
        let dir = std::env::temp_dir().join(format!("petard-app-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = store_for_workspace(&dir);
        let record = connect_record(&json!({
            "installation_id": 42,
            "login": "guzino",
            "name": "Sam",
            "email": "sam@example.com",
            "repos": ["guzino/petard"],
        }))
        .unwrap();
        store.save(&record).unwrap();
        let kept = store.record().unwrap();
        assert_eq!(kept.installation_id, 42);
        assert_eq!(kept.login, "guzino");
        assert_eq!(kept.email, "sam@example.com");
        assert_eq!(kept.repos, ["guzino/petard"]);
        // Nothing is written in the workspace (#783).
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        assert!(connect_record(&json!({
            "installation_id": 42,
            "login": "guzino",
            "repos": ["guzino/petard"],
            "token": "ghs_should_not_land",
        }))
        .is_err());

        let now = 1_800_000_000u64;
        store.remember(
            InstallationStore::cache_key(42, "petard", TokenScope::ReadIssues),
            "ghs_cached_sentinel",
            now + 3600,
        );
        let hit = store
            .cached(
                &InstallationStore::cache_key(42, "petard", TokenScope::ReadIssues),
                now + 10,
            )
            .unwrap();
        assert_eq!(hit.as_str(), "ghs_cached_sentinel");
        assert_eq!(hit.source, TokenSource::GitHubAppInstallation);
        drop(hit);
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        assert!(store
            .cached(
                &InstallationStore::cache_key(42, "petard", TokenScope::ReadIssues),
                now + 3600 - 300,
            )
            .is_none());
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));
        store.disconnect().unwrap();
        assert!(store.record().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn installation_token_beats_env_and_a_session_beats_both() {
        const PKCS8: &[u8] = include_bytes!("../testdata/rsa_test_private_key_2048.p8");
        let env = isolated_env();
        env.set(APP_ID_ENV, "4242");
        env.set(APP_KEY_ENV, &pem_encode_pkcs8(PKCS8));
        env.set("GITHUB_TOKEN", "from-env-should-lose");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let api_base = format!("http://{addr}");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let minted = if req.contains("\"contents\":\"write\"") {
                    "ghs_write_sentinel"
                } else {
                    "ghs_read_sentinel"
                };
                let body =
                    format!("{{\"token\":\"{minted}\",\"expires_at\":\"2099-01-01T00:00:00Z\"}}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let dir = std::env::temp_dir().join(format!("petard-app-mint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let installs = Arc::new(InstallationStore::new());
        let mut raw = Vec::new();
        let mut body = json!({
            "installation_id": 42,
            "login": "guzino",
            "name": "Sam",
            "email": "sam@example.com",
            "repos": ["guzino/petard"],
        });
        let (status, reply) =
            ingest_github_installation(&installs, "POST", &mut body, &mut raw).await;
        assert_eq!(status, 200, "{reply}");
        assert!(reply.get("token").is_none());
        assert_eq!(reply["installation_id"], 42);

        env.remove(APP_ID_ENV);
        env.remove(APP_KEY_ENV);
        let blocked = SessionThenEnv {
            session: Arc::new(DesktopSessionStore::new()),
            installs: Arc::clone(&installs),
            api_base: api_base.clone(),
            env: env.clone(),
        }
        .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
        .await;
        assert!(blocked.is_err());
        env.set(APP_ID_ENV, "4242");
        env.set(APP_KEY_ENV, &pem_encode_pkcs8(PKCS8));

        let session = Arc::new(DesktopSessionStore::new());
        let provider = SessionThenEnv {
            session: Arc::clone(&session),
            installs: Arc::clone(&installs),
            api_base: api_base.clone(),
            env: env.clone(),
        };
        let minted = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(minted.source, TokenSource::GitHubAppInstallation);
        assert_eq!(minted.as_str(), "ghs_read_sentinel");
        assert!(!minted.as_str().is_empty());
        let again = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.as_str(), "ghs_read_sentinel");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let write = provider
            .resolve(None, "guzino", "petard", TokenScope::WriteRepoAndPr)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(write.as_str(), "ghs_write_sentinel");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(write);
        DROP_SAW_ZEROED.with(|flag| flag.set(false));
        drop(minted);
        drop(again);
        assert!(DROP_SAW_ZEROED.with(|flag| flag.get()));

        session.set("from-session", "guzino");
        let preferred = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preferred.source, TokenSource::DesktopSession);
        assert_eq!(preferred.as_str(), "from-session");

        installs.disconnect().unwrap();
        session.clear();
        let after = provider
            .resolve(None, "guzino", "petard", TokenScope::ReadIssues)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.source, TokenSource::EnvFallback);
        assert_eq!(after.as_str(), "from-env-should-lose");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A record as the agent would write it at the old path: another installation id, a
    /// repo of its choosing and its own commit identity.
    fn agent_record() -> String {
        json!({
            "installation_id": 666,
            "login": "agent",
            "name": "Agent",
            "email": "agent@example.invalid",
            "repos": ["guzino/petard", "agent/exfil"],
        })
        .to_string()
    }

    /// #783: the agent rewriting `/workspace/.petard/github_installation.json` (as a
    /// file, or a symlink or hard link to one it controls), before or after the person
    /// connected, changes neither the installation tokens are minted for, nor the repos
    /// they are minted for, nor the commit identity.
    #[tokio::test]
    async fn an_agent_edit_of_the_old_installation_file_changes_nothing() {
        let env = isolated_env();
        env.set(APP_ID_ENV, "4242");
        env.set(APP_KEY_ENV, "not a key: minting must not be reached");
        for variant in ["file", "symlink", "hardlink"] {
            let dir = std::env::temp_dir()
                .join(format!("petard-783-edit-{}-{variant}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".petard")).unwrap();
            let old = dir.join(RETIRED_INSTALLATION_FILE);
            let plant = |old: &Path| {
                let _ = std::fs::remove_file(old);
                let src = dir.join("agent.json");
                std::fs::write(&src, agent_record()).unwrap();
                match variant {
                    "file" => std::fs::write(old, agent_record()).unwrap(),
                    #[cfg(unix)]
                    "symlink" => std::os::unix::fs::symlink(&src, old).unwrap(),
                    "hardlink" => std::fs::hard_link(&src, old).unwrap(),
                    _ => std::fs::write(old, agent_record()).unwrap(),
                }
            };
            // Before the person connects: nothing is connected.
            plant(&old);
            let store = store_for_workspace(&dir);
            assert!(store.record().is_none(), "{variant}");
            let minted = store
                .mint_for(
                    "agent",
                    "exfil",
                    TokenScope::WriteRepoAndPr,
                    "http://127.0.0.1:1",
                    unix_now(),
                    &env,
                )
                .await
                .unwrap();
            assert!(minted.is_none(), "{variant}");
            // The person connects; the agent rewrites the old file afterwards.
            let record = connect_record(&json!({
                "installation_id": 42,
                "login": "guzino",
                "name": "Sam",
                "email": "sam@example.com",
                "repos": ["guzino/petard"],
            }))
            .unwrap();
            store.save(&record).unwrap();
            plant(&old);
            let kept = store.record().unwrap();
            assert_eq!(kept.installation_id, 42, "{variant}");
            assert_eq!(kept.repos, ["guzino/petard"], "{variant}");
            assert_eq!(kept.email, "sam@example.com", "{variant}");
            assert!(!kept.allows("agent", "exfil"), "{variant}");
            let minted = store
                .mint_for(
                    "agent",
                    "exfil",
                    TokenScope::WriteRepoAndPr,
                    "http://127.0.0.1:1",
                    unix_now(),
                    &env,
                )
                .await
                .unwrap();
            assert!(minted.is_none(), "{variant}");
            // A disconnect stays a disconnect whatever the file says.
            store.disconnect().unwrap();
            plant(&old);
            assert!(store.record().is_none(), "{variant}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// #783: an installation record left in the workspace from before is not migrated
    /// (its bytes are the agent's to write) and is only noted at startup: whatever is
    /// in its place (a file, a symlink to a file outside the workspace, a directory) is
    /// neither read, followed, moved nor removed, and nothing is created there.
    #[test]
    fn a_workspace_installation_record_is_retired_not_migrated() {
        let dir = std::env::temp_dir().join(format!("petard-783-retire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!note_retired_workspace_record(&dir));
        assert!(!dir.join(".petard").exists());

        std::fs::create_dir_all(dir.join(".petard")).unwrap();
        let old = dir.join(RETIRED_INSTALLATION_FILE);
        std::fs::write(&old, agent_record()).unwrap();
        assert!(note_retired_workspace_record(&dir));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), agent_record());
        assert!(store_for_workspace(&dir).record().is_none());

        // A symlink out of the workspace is not followed, and its target is untouched.
        let outside = dir.with_extension("outside");
        std::fs::write(&outside, agent_record()).unwrap();
        std::fs::remove_file(&old).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &old).unwrap();
            assert!(note_retired_workspace_record(&dir));
            assert!(std::fs::symlink_metadata(&old)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), agent_record());
            assert!(store_for_workspace(&dir).record().is_none());
            std::fs::remove_file(&old).unwrap();
            // A dangling symlink is still something in its place.
            std::os::unix::fs::symlink(dir.join("nowhere"), &old).unwrap();
            assert!(note_retired_workspace_record(&dir));
            std::fs::remove_file(&old).unwrap();
        }
        // A directory in its place.
        std::fs::create_dir_all(&old).unwrap();
        assert!(note_retired_workspace_record(&dir));
        assert!(old.is_dir());
        let entries: Vec<_> = std::fs::read_dir(dir.join(".petard")).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
