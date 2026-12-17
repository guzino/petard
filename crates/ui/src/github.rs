// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! B5: Local desktop `gh` CLI bridge for GitHub repository discovery (the clone picker), and
//! `TransientToken`, the zeroized in-RAM secret buffer. The `gh` sign-in stays on this
//! machine: no token from it is read here or sent to petard-host (#979).

use serde_json::Value;
use std::fmt;
use std::process::{Command, Stdio};
use std::sync::atomic::{compiler_fence, Ordering};

/// In-memory-only GitHub token. Never serialized, never printed in `Debug`, and explicitly
/// zeroized on `clear()` and `Drop`.
pub struct TransientToken {
    bytes: Vec<u8>,
}

impl TransientToken {
    pub fn new(raw: String) -> Self {
        Self {
            bytes: raw.into_bytes(),
        }
    }

    /// Takes ownership of an already-built secret buffer (for example a serialized request).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Overwrites every byte in RAM with zero before releasing the buffer.
    pub fn clear(&mut self) {
        for b in &mut self.bytes {
            // SAFETY: `b` is a valid mutable reference to an element inside `self.bytes`.
            unsafe {
                std::ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.bytes.clear();
    }
}

impl fmt::Debug for TransientToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TransientToken(\"[REDACTED]\")")
    }
}

impl Drop for TransientToken {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Local `gh` CLI authentication status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhAuthStatus {
    Authenticated {
        login: String,
        host: String,
        scopes: Vec<String>,
    },
    NotAuthenticated {
        detail: String,
    },
    GhNotInstalled,
}

/// One GitHub repository row for the Connect GitHub picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
    pub name: String,
    pub name_with_owner: String,
    pub url: String,
    pub is_private: bool,
    pub default_branch: Option<String>,
    pub description: Option<String>,
    pub updated_at: Option<String>,
    pub owner_login: String,
    pub is_org: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoScope {
    #[default]
    All,
    Mine,
    Org,
}

#[derive(Debug, Clone, Default)]
pub struct RepoFilter {
    pub query: String,
    pub scope: RepoScope,
    pub private_only: bool,
    pub current_login: Option<String>,
}

/// Filters repositories client-side for the picker (`Mine`, `Org`, `Private`, search query).
pub fn filter_repos(repos: &[GithubRepo], filter: &RepoFilter) -> Vec<GithubRepo> {
    let q = filter.query.trim().to_ascii_lowercase();
    repos
        .iter()
        .filter(|r| {
            if filter.private_only && !r.is_private {
                return false;
            }
            match filter.scope {
                RepoScope::All => {}
                RepoScope::Mine => {
                    if let Some(ref me) = filter.current_login {
                        if !r.owner_login.eq_ignore_ascii_case(me) {
                            return false;
                        }
                    } else if r.is_org {
                        return false;
                    }
                }
                RepoScope::Org => {
                    if let Some(ref me) = filter.current_login {
                        if r.owner_login.eq_ignore_ascii_case(me) {
                            return false;
                        }
                    } else if !r.is_org {
                        return false;
                    }
                }
            }
            if !q.is_empty() {
                let in_name = r.name_with_owner.to_ascii_lowercase().contains(&q);
                let in_desc = r
                    .description
                    .as_deref()
                    .map(|d| d.to_ascii_lowercase().contains(&q))
                    .unwrap_or(false);
                if !in_name && !in_desc {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

/// Parses `gh auth status --hostname github.com` stdout/stderr.
pub fn parse_gh_auth_status(stdout: &str, stderr: &str, exit_ok: bool) -> GhAuthStatus {
    let combined = format!("{stdout}\n{stderr}");
    if !exit_ok {
        let detail = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("Not logged into github.com via gh")
            .to_string();
        return GhAuthStatus::NotAuthenticated { detail };
    }
    let mut login = String::new();
    let mut scopes = Vec::new();
    for line in combined.lines() {
        let trimmed = line.trim();
        if let Some(idx) = trimmed.find("account ") {
            let after = &trimmed[idx + "account ".len()..];
            if let Some(tok) = after.split_whitespace().next() {
                login = tok
                    .trim_matches(|c: char| c == '(' || c == ')' || c == ',')
                    .to_string();
            }
        }
        if let Some(rest) = trimmed.strip_prefix("- Token scopes:") {
            for s in rest.split(',') {
                let cleaned = s.trim().trim_matches('\'').trim_matches('"');
                if !cleaned.is_empty() {
                    scopes.push(cleaned.to_string());
                }
            }
        }
    }
    if login.is_empty() {
        return GhAuthStatus::NotAuthenticated {
            detail: "gh returned success but no GitHub account login was found".into(),
        };
    }
    GhAuthStatus::Authenticated {
        login,
        host: "github.com".into(),
        scopes,
    }
}

/// Validates a GitHub owner/org login before passing to `gh repo list`.
fn validate_owner(owner: &str) -> Result<String, String> {
    let trimmed = owner.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("GitHub owner must be 1..=64 characters".into());
    }
    if trimmed.starts_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid GitHub owner '{trimmed}'"));
    }
    Ok(trimmed.to_string())
}

/// Builds a direct argv list for `gh repo list --json ...` (never invoked through a shell).
pub fn build_gh_repo_list_args(limit: usize, owner: Option<&str>) -> Result<Vec<String>, String> {
    let clamped = limit.clamp(1, 200);
    let mut args = vec!["repo".to_string(), "list".to_string()];
    if let Some(raw_owner) = owner.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(validate_owner(raw_owner)?);
    }
    args.extend([
        "--limit".to_string(),
        clamped.to_string(),
        "--json".to_string(),
        "name,nameWithOwner,url,isPrivate,defaultBranchRef,description,updatedAt,owner".to_string(),
    ]);
    Ok(args)
}

/// Parses JSON output from `gh repo list --json ...`.
pub fn parse_gh_repo_list_json(
    raw_json: &str,
    current_login: Option<&str>,
) -> Result<Vec<GithubRepo>, String> {
    let parsed: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("parse gh repo list JSON: {e}"))?;
    let Some(arr) = parsed.as_array() else {
        return Err("expected JSON array from gh repo list".into());
    };
    let mut repos = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(name_with_owner) = item.get("nameWithOwner").and_then(Value::as_str) else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                name_with_owner
                    .rsplit('/')
                    .next()
                    .unwrap_or(name_with_owner)
            })
            .to_string();
        let url = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://github.com/{name_with_owner}"));
        let is_private = item
            .get("isPrivate")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let default_branch = item
            .get("defaultBranchRef")
            .and_then(|b| b.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let updated_at = item
            .get("updatedAt")
            .and_then(Value::as_str)
            .map(str::to_string);
        let owner_login = item
            .get("owner")
            .and_then(|o| o.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| name_with_owner.split('/').next().unwrap_or(""))
            .to_string();
        let is_org = match current_login {
            Some(me) => !owner_login.eq_ignore_ascii_case(me),
            None => false,
        };
        repos.push(GithubRepo {
            name,
            name_with_owner: name_with_owner.to_string(),
            url,
            is_private,
            default_branch,
            description,
            updated_at,
            owner_login,
            is_org,
        });
    }
    Ok(repos)
}

/// The `gh` program every GitHub CLI call runs. The e2e harness points it at a path that
/// does not exist, so a scenario never runs the developer's real `gh` (#980).
static GH_PROGRAM: std::sync::RwLock<Option<std::ffi::OsString>> = std::sync::RwLock::new(None);

/// Overrides the `gh` program for this process; `None` restores `gh` on `PATH`.
pub(crate) fn set_gh_program(program: Option<std::ffi::OsString>) {
    if let Ok(mut g) = GH_PROGRAM.write() {
        *g = program;
    }
}

/// A `Command` for the `gh` CLI (or the override).
pub(crate) fn gh_command() -> Command {
    let program = GH_PROGRAM
        .read()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "gh".into());
    Command::new(program)
}

/// Checks local `gh` CLI authentication status on `github.com`.
pub fn check_gh_auth_status() -> GhAuthStatus {
    let mut cmd = gh_command();
    cmd.args(["auth", "status", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);

    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            parse_gh_auth_status(&stdout, &stderr, out.status.success())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => GhAuthStatus::GhNotInstalled,
        Err(e) => GhAuthStatus::NotAuthenticated {
            detail: format!("failed to run gh: {e}"),
        },
    }
}

/// Lists GitHub repositories via local `gh repo list`.
pub fn list_repos(
    limit: usize,
    owner: Option<&str>,
    current_login: Option<&str>,
) -> Result<Vec<GithubRepo>, String> {
    let args = build_gh_repo_list_args(limit, owner)?;
    let mut cmd = gh_command();
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);

    let out = cmd
        .output()
        .map_err(|e| format!("run gh repo list (is gh installed?): {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("gh repo list failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_gh_repo_list_json(&stdout, current_login)
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_token_redacts_debug_and_clears_buffer() {
        let secret = format!("ghp_{}", "SuperSecretToken123");
        let mut tok = TransientToken::new(secret.clone());
        assert_eq!(format!("{tok:?}"), "TransientToken(\"[REDACTED]\")");
        assert!(!format!("{tok:?}").contains("SuperSecretToken"));
        assert_eq!(tok.as_str(), secret);
        tok.clear();
        assert!(tok.is_empty());
        assert_eq!(tok.as_str(), "");
    }

    #[test]
    fn parse_gh_auth_status_handles_authenticated_and_unauthenticated() {
        let stdout = "github.com\n  Logged in to github.com account samuel (keyring)\n  - Active account: true\n  - Token scopes: 'gist', 'read:org', 'repo'\n";
        let st = parse_gh_auth_status(stdout, "", true);
        assert_eq!(
            st,
            GhAuthStatus::Authenticated {
                login: "samuel".into(),
                host: "github.com".into(),
                scopes: vec!["gist".into(), "read:org".into(), "repo".into()],
            }
        );

        let unauth = parse_gh_auth_status("", "You are not logged into any GitHub hosts.", false);
        assert!(matches!(unauth, GhAuthStatus::NotAuthenticated { .. }));
    }

    #[test]
    fn parse_and_filter_gh_repos_supports_mine_org_private_and_search() {
        let raw = r#"[
            {
                "name": "petard",
                "nameWithOwner": "guzino/petard",
                "url": "https://github.com/guzino/petard",
                "isPrivate": false,
                "defaultBranchRef": { "name": "main" },
                "description": "Agentic debugger workbench",
                "updatedAt": "2026-11-28T06:00:00Z",
                "owner": { "login": "guzino" }
            },
            {
                "name": "bitkit-core",
                "nameWithOwner": "synonymdev/bitkit-core",
                "url": "https://github.com/synonymdev/bitkit-core",
                "isPrivate": true,
                "defaultBranchRef": { "name": "master" },
                "description": "Rust core library",
                "updatedAt": "2026-11-27T12:00:00Z",
                "owner": { "login": "synonymdev" }
            }
        ]"#;
        let repos = parse_gh_repo_list_json(raw, Some("guzino")).unwrap();
        assert_eq!(repos.len(), 2);
        assert!(!repos[0].is_org);
        assert!(repos[1].is_org);

        let mine = filter_repos(
            &repos,
            &RepoFilter {
                scope: RepoScope::Mine,
                current_login: Some("guzino".into()),
                ..Default::default()
            },
        );
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].name, "petard");

        let org_priv = filter_repos(
            &repos,
            &RepoFilter {
                scope: RepoScope::Org,
                private_only: true,
                query: "rust".into(),
                current_login: Some("guzino".into()),
            },
        );
        assert_eq!(org_priv.len(), 1);
        assert_eq!(org_priv[0].name, "bitkit-core");
    }

    #[test]
    fn build_gh_repo_list_args_rejects_flag_injection() {
        let ok = build_gh_repo_list_args(50, Some("synonymdev")).unwrap();
        assert_eq!(ok[0], "repo");
        assert_eq!(ok[1], "list");
        assert_eq!(ok[2], "synonymdev");

        assert!(build_gh_repo_list_args(50, Some("--jq=.evil")).is_err());
        assert!(build_gh_repo_list_args(50, Some("bad/owner")).is_err());
    }
}
