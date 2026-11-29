// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! RAM-only GitHub token resolution for petard-host.
//!
//! Callers ask `GitHubTokenProvider` instead of reading the environment themselves.
//! This milestone implements the headless fallback only: no desktop session, no
//! GitHub App installation, and no token written to disk. The sandbox never sees it.

use anyhow::Result;
use std::env;
use std::fmt;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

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
    #[allow(dead_code)]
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
        for b in &mut self.secret {
            // SAFETY: `b` points at an initialized byte of `self.secret`.
            unsafe {
                std::ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        #[cfg(test)]
        {
            let cleared = !self.secret.is_empty() && self.secret.iter().all(|b| *b == 0);
            DROP_SAW_ZEROED.with(|flag| flag.set(cleared));
        }
        self.secret.clear();
    }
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
/// Session and installation sources are absent in this milestone, so resolution
/// is `GITHUB_TOKEN`, then `GH_TOKEN`, then `PETARD_GITHUB_TOKEN`.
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
    }
}
