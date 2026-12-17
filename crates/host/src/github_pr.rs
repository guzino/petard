// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human-only GitHub publish.
//!
//! `POST /projects/:id/github/commit` publishes the approved snapshot as blobs,
//! a tree, a commit, and a branch ref, then stops. `POST /projects/:id/github/pr`
//! does that and also opens the pull request. Both refuse unless the revision is
//! approved, the posted hash matches the frozen tree, the live tree is clean, and the
//! signed base commit is the target branch's head or an ancestor of it (#782).
//! The destination repository and both branches are the ones the person signed in the
//! request: the project record is agent-writable and is only compared, never used (#947).
//! The signed repository must also be the project's pin, which only a person sets (a signed
//! clone, or `POST /projects/:id/github/pin`) and which petard-host keeps in memory (#965).
//! The sandbox never receives a token. This process does not check out a
//! repository, run `git`, or update an existing branch.

use crate::github_auth::{
    DesktopSessionStore, GitHubTokenProvider, InstallationStore, ResolvedToken, SessionThenEnv,
    TokenScope, TokenSource,
};
use crate::human_sig;
use crate::mount;
use crate::review_client::{self, SurfaceError};
use anyhow::{anyhow, Result};
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::redirect::Policy;
use reqwest::Url;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const USER_AGENT: &str = "petard-host/0.1";
const GITHUB_API_VERSION: &str = "2022-11-28";

/// The repository a person pinned for a project (#965): from their signed clone request, or
/// from `POST /projects/:id/github/pin`. Kept in petard-host's memory only, like the GitHub
/// App installation: every file in the container is writable by the agent's uid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPin {
    /// `owner/repo`.
    pub repo: String,
    /// The base branch the Commit dialog starts from; `None` means the app's default.
    pub base_branch: Option<String>,
    /// `clone` or `person`.
    pub pinned_by: &'static str,
}

impl RepoPin {
    pub fn json(&self) -> Value {
        json!({
            "repo": self.repo,
            "base_branch": self.base_branch,
            "pinned_by": self.pinned_by,
        })
    }
}

/// Pins by project id. Nothing in it is read from or written to disk.
#[derive(Default)]
pub struct PinStore {
    pins: std::sync::Mutex<HashMap<String, RepoPin>>,
}

impl PinStore {
    pub fn get(&self, project_id: &str) -> Option<RepoPin> {
        self.pins.lock().ok()?.get(project_id).cloned()
    }

    pub fn set(&self, project_id: &str, pin: RepoPin) {
        if let Ok(mut pins) = self.pins.lock() {
            pins.insert(project_id.to_string(), pin);
        }
    }

    pub fn remove(&self, project_id: &str) {
        if let Ok(mut pins) = self.pins.lock() {
            pins.remove(project_id);
        }
    }
}

/// The pin a person's clone sets: only for a request signed by the desktop app, and only
/// when the cloned URL is a GitHub repository. An unsigned clone (the agent can make one)
/// pins nothing.
pub fn clone_pin(signed: bool, clean_url: &str, branch: Option<&str>) -> Option<RepoPin> {
    if !signed {
        return None;
    }
    let (owner, repo) = parse_github_repo(clean_url).ok()?;
    // Only a name a signed publish could name (#968).
    let (owner, repo) = parse_signed_repo(&format!("{owner}/{repo}")).ok()?;
    Some(RepoPin {
        repo: format!("{owner}/{repo}"),
        base_branch: branch
            .map(str::trim)
            .filter(|b| !b.is_empty() && validate_pin_branch(b).is_ok())
            .map(str::to_string),
        pinned_by: "clone",
    })
}

/// `POST /projects/:id/github/pin` (human-only): `{repo: "owner/repo", base_branch?}`.
pub fn route_pin(method: &str, path: &str) -> Option<String> {
    if method != "POST" {
        return None;
    }
    let rest = path
        .strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))?;
    let id = rest.strip_suffix("/github/pin")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

/// The pin a person asked for in a signed pin request.
pub fn pin_from_request(body: &Value) -> std::result::Result<RepoPin, (u16, Value)> {
    let repo = body.get("repo").and_then(Value::as_str).unwrap_or("");
    let (owner, name) = parse_signed_repo(repo)?;
    let base_branch = match body
        .get("base_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        Some(b) => {
            validate_pin_branch(b)?;
            Some(b.to_string())
        }
        None => None,
    };
    Ok(RepoPin {
        repo: format!("{owner}/{name}"),
        base_branch,
        pinned_by: "person",
    })
}

fn same_repo(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

pub struct PrEnv {
    /// The route's project id (validated), never the record's `id`.
    pub project_id: String,
    /// The project's recorded source (`ProjectMeta.source_display`). It is read from a
    /// file the agent can write, so it only has to agree with the signed `repo`; the
    /// publish never goes anywhere else (#947).
    pub source: Option<String>,
    /// The project's pin, if a person set one (#965).
    pub pin: Option<RepoPin>,
    pub surface: String,
    pub api_base: String,
    pub session: Arc<DesktopSessionStore>,
    pub installs: Arc<InstallationStore>,
    pub project_dir: PathBuf,
    pub kind: PublishKind,
    /// The desktop app's public key: the stored approval of the exported tree must be
    /// signed with it (#782).
    pub human: Arc<human_sig::Verifier>,
}

/// Where the Git Data publish stops. Commit never opens a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishKind {
    Commit,
    PullRequest,
}

pub fn route_publish(method: &str, path: &str) -> Option<(String, PublishKind)> {
    if method != "POST" {
        return None;
    }
    let rest = path
        .strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))?;
    let (id, tail) = rest.split_once('/')?;
    if id.is_empty() {
        return None;
    }
    let kind = match tail {
        "github/commit" => PublishKind::Commit,
        "github/pr" => PublishKind::PullRequest,
        _ => return None,
    };
    Some((id.to_string(), kind))
}

pub async fn handle(env: PrEnv, body: &mut Value, raw: &mut [u8]) -> (u16, Value) {
    let one_shot = extract_token(body, raw);
    let result = handle_inner(env, body, one_shot).await;
    match result {
        Ok(mut value) => {
            scrub_token(&mut value, "");
            (200, value)
        }
        Err((code, mut value)) => {
            scrub_secrets(&mut value);
            (code, value)
        }
    }
}

fn extract_token(body: &mut Value, raw: &mut [u8]) -> Option<String> {
    let slot = body.get_mut("token")?;
    let secret = match slot {
        Value::String(text) if !text.trim().is_empty() => std::mem::take(text),
        _ => String::new(),
    };
    body["token"] = Value::Null;
    if secret.trim().is_empty() {
        return None;
    }
    wipe_bytes(raw, secret.as_bytes());
    Some(secret)
}

async fn handle_inner(
    env: PrEnv,
    body: &Value,
    mut one_shot: Option<String>,
) -> std::result::Result<Value, (u16, Value)> {
    let fields = parse_fields(body, env.kind).inspect_err(|_| {
        drop_secret(&mut one_shot);
    })?;
    let (owner, repo) = bound_repo(
        body,
        env.source.as_deref(),
        env.pin.as_ref(),
        &env.project_id,
        fields.revision,
    )
    .inspect_err(|_| {
        drop_secret(&mut one_shot);
    })?;
    if app_bound(&env.installs, &owner, &repo) && one_shot.is_some() {
        drop_secret(&mut one_shot);
        return Err(fail(
            400,
            "token_disallowed",
            "one-shot token is not accepted for a GitHub App installation",
        ));
    }
    let view = review_json(review_client::fetch_review_view(&env.surface, fields.revision).await)
        .inspect_err(|_| drop_secret(&mut one_shot))?;
    revision_gate(
        &view,
        &env.project_id,
        fields.revision,
        &fields.worktree_hash,
        env.kind,
    )
    .inspect_err(|_| drop_secret(&mut one_shot))?;
    let snapshot = review_json(
        review_client::fetch_export_files_response(
            &env.surface,
            &env.project_id,
            fields.revision,
            &fields.worktree_hash,
        )
        .await,
    )
    .inspect_err(|_| drop_secret(&mut one_shot))?;
    if snapshot.get("worktree_hash").and_then(Value::as_str) != Some(fields.worktree_hash.as_str())
    {
        drop_secret(&mut one_shot);
        return Err(fail(
            409,
            "tree_mismatch",
            "export worktree_hash does not match the approved revision",
        ));
    }
    approval_gate(&env.human, &snapshot, &env.project_id, fields.revision)
        .inspect_err(|_| drop_secret(&mut one_shot))?;
    let token = match one_shot.take() {
        Some(secret) => ResolvedToken::new(secret, TokenSource::OneShotRequest, None),
        None => {
            let provider = SessionThenEnv {
                session: Arc::clone(&env.session),
                installs: Arc::clone(&env.installs),
                api_base: env.api_base.clone(),
                env: crate::env_source::EnvSource::process(),
            };
            match provider
                .resolve(
                    Some(&env.project_id),
                    &owner,
                    &repo,
                    TokenScope::WriteRepoAndPr,
                )
                .await
            {
                Ok(Some(token)) => token,
                Ok(None) => {
                    return Err(fail(
                        409,
                        "no_token",
                        "no GitHub token is available for this repository",
                    ))
                }
                Err(_) => return Err(fail(409, "no_token", "GitHub token resolution failed")),
            }
        }
    };
    let attribution = attribution(&env.installs, &owner, &repo);
    let published = publish(
        &env.api_base,
        &token,
        &owner,
        &repo,
        &fields,
        &snapshot,
        attribution.as_ref(),
    )
    .await;
    drop(token);
    let mut published = published?;
    if published
        .get("pr_url")
        .and_then(Value::as_str)
        .is_some_and(|url| !url.is_empty())
    {
        let _ = remember_pr(&env.project_dir, fields.revision, &published);
    }
    scrub_secrets(&mut published);
    Ok(published)
}

fn drop_secret(secret: &mut Option<String>) {
    if let Some(text) = secret.take() {
        let mut bytes = text.into_bytes();
        for byte in &mut bytes {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
    }
}

struct Fields {
    revision: u32,
    worktree_hash: String,
    base_branch: String,
    head_branch: String,
    commit_message: String,
    title: String,
    body: String,
    draft: bool,
    update_existing: bool,
    create_pull_request: bool,
}

/// The destination is the `owner/repo` the person saw in the Commit dialog and signed
/// with the request (`repo`), and only that (#947). It must also be the repository the
/// person pinned for this project (#965), which petard-host keeps in memory where the agent
/// cannot change it. The project record (`source`) comes from `.petard/meta.json` or
/// `.petard/projects.json`, which the agent can rewrite, so it is only compared: when it
/// names another GitHub repository than the pin, the publish is refused; when it names
/// none, the pin alone decides. Owner and name
/// compare without case, as GitHub does. Checked before a token is resolved or anything is
/// fetched. Returns the pinned spelling.
fn bound_repo(
    body: &Value,
    recorded: Option<&str>,
    pin: Option<&RepoPin>,
    project_id: &str,
    revision: u32,
) -> std::result::Result<(String, String), (u16, Value)> {
    let signed = body
        .get("repo")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            fail(
                409,
                "repo_unsigned",
                "the signed request does not name the destination repository (owner/repo)",
            )
        })?;
    let (owner, repo) = parse_signed_repo(signed)?;
    let signed_full = format!("{owner}/{repo}");
    let Some(pin) = pin else {
        tracing::warn!(
            target: "petard_host::audit",
            project_id,
            revision,
            signed_repo = %signed_full,
            "publish refused: no repository is pinned for this project"
        );
        let mut body = fail(
            409,
            "repo_unpinned",
            "no repository is pinned for this project: pin this project's repository first",
        );
        body.1["signed_repo"] = json!(signed_full);
        return Err(body);
    };
    let recorded_full = recorded
        .and_then(|source| parse_github_repo(source).ok())
        .map(|(o, r)| format!("{o}/{r}"));
    // The pin is the trusted value; the record only adds a near-miss check. A record that
    // names no GitHub repository (a local or uploaded project, or one the agent deleted)
    // does not block a pinned publish: refusing would only let the agent stop publishes.
    let record_agrees = recorded_full
        .as_deref()
        .is_none_or(|r| same_repo(r, &pin.repo));
    if !same_repo(&signed_full, &pin.repo) || !record_agrees {
        tracing::warn!(
            target: "petard_host::audit",
            project_id,
            revision,
            signed_repo = %signed_full,
            pinned_repo = %pin.repo,
            recorded = recorded.unwrap_or(""),
            "publish refused: the signed repository, the pin and the project record do not agree"
        );
        let mut body = fail(
            409,
            "repo_unpinned_mismatch",
            "the signed repository and the project record must both be the pinned repository",
        );
        body.1["signed_repo"] = json!(signed_full);
        body.1["pinned_repo"] = json!(pin.repo);
        body.1["recorded_repo"] = json!(recorded_full);
        return Err(body);
    }
    let (owner, repo) = pin
        .repo
        .split_once('/')
        .map(|(o, r)| (o.to_string(), r.to_string()))
        .unwrap_or((owner, repo));
    Ok((owner, repo))
}

/// `owner/repo` exactly, as the desktop app writes it: one slash, no URL, and names
/// GitHub can hold (#968). The owner is a GitHub account or organization name: 1 to 39
/// ASCII letters, digits, `-` or `_` (`_` for managed users), starting and ending with a
/// letter or digit. The repository is 1 to 100 ASCII letters, digits, `-`, `_` or `.`, not
/// `.` or `..`, and without a `.git` suffix (GitHub drops it, so it would name another
/// repository than the one shown).
fn parse_signed_repo(text: &str) -> std::result::Result<(String, String), (u16, Value)> {
    let bad = || {
        fail(
            400,
            "bad_repo",
            "repo must be owner/repo, as GitHub names them",
        )
    };
    let (owner, repo) = text.split_once('/').ok_or_else(bad)?;
    if !github_owner_ok(owner) || !github_repo_name_ok(repo) {
        return Err(bad());
    }
    Ok((owner.to_string(), repo.to_string()))
}

fn github_owner_ok(owner: &str) -> bool {
    let bytes = owner.as_bytes();
    (1..=39).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        // A trailing `-` is refused for new accounts, but older ones have it and can still
        // own repositories (#970); a leading `-` never was allowed.
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn github_repo_name_ok(repo: &str) -> bool {
    (1..=100).contains(&repo.len())
        && repo != "."
        && repo != ".."
        && !repo.to_ascii_lowercase().ends_with(".git")
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_fields(body: &Value, kind: PublishKind) -> std::result::Result<Fields, (u16, Value)> {
    let revision = body
        .get("revision")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0 && *n <= u32::MAX as u64)
        .ok_or_else(|| fail(400, "bad_request", "revision is required"))? as u32;
    let worktree_hash = hash_field(body)?;
    // The base branch is the signed one, never the project's recorded `git_branch` (which
    // the agent can rewrite) and never a default (#947).
    let base_branch = body
        .get("base_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            fail(
                409,
                "base_unsigned",
                "the signed request does not name the base branch",
            )
        })?;
    let head_branch = body
        .get("head_branch")
        .and_then(Value::as_str)
        .ok_or_else(|| fail(400, "bad_request", "head_branch is required"))?;
    // The same rules as a pin's base (#970): the publish goes to a branch name in visible
    // ASCII, not `HEAD`, a full `refs/...` name or a lookalike of a real branch.
    validate_pin_branch(&base_branch)?;
    validate_head_branch(head_branch, &base_branch)?;
    let (commit_message, title, pr_body, draft) = match kind {
        PublishKind::Commit => (
            commit_only_message(body)?,
            String::new(),
            String::new(),
            false,
        ),
        PublishKind::PullRequest => {
            let commit_message = required_text(body, "commit_message", true)?;
            let title = required_text(body, "title", false)?;
            let pr_body = body
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if pr_body
                .chars()
                .any(|c| c == '\0' || (c.is_control() && c != '\n' && c != '\t'))
            {
                return Err(fail(
                    400,
                    "bad_request",
                    "body contains a control character",
                ));
            }
            let draft = body.get("draft").and_then(Value::as_bool).unwrap_or(false);
            (commit_message, title, pr_body, draft)
        }
    };
    let update_existing = body
        .get("update_existing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Fields {
        revision,
        worktree_hash,
        base_branch,
        head_branch: head_branch.trim().to_string(),
        commit_message,
        title,
        body: pr_body,
        draft,
        update_existing,
        create_pull_request: kind == PublishKind::PullRequest,
    })
}

fn commit_only_message(body: &Value) -> std::result::Result<String, (u16, Value)> {
    let text = body
        .get("commit_message")
        .and_then(Value::as_str)
        .ok_or_else(|| fail(400, "bad_request", "commit message is required"))?;
    if text.trim().is_empty() {
        return Err(fail(400, "bad_request", "commit message must not be empty"));
    }
    if text
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\n' && c != '\t'))
    {
        return Err(fail(
            400,
            "bad_request",
            "commit message must not contain control characters",
        ));
    }
    Ok(text.to_string())
}

fn hash_field(body: &Value) -> std::result::Result<String, (u16, Value)> {
    let posted = body.get("worktree_hash").and_then(Value::as_str);
    let alias = body.get("tree_hash").and_then(Value::as_str);
    match (posted, alias) {
        (Some(a), Some(b)) if a != b => Err(fail(
            409,
            "tree_mismatch",
            "worktree_hash and tree_hash disagree",
        )),
        (Some(hash), _) | (None, Some(hash)) if !hash.is_empty() => Ok(hash.to_string()),
        _ => Err(fail(400, "bad_request", "worktree_hash is required")),
    }
}

fn required_text(
    body: &Value,
    key: &str,
    allow_newline: bool,
) -> std::result::Result<String, (u16, Value)> {
    let text = body
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| fail(400, "bad_request", "commit message and title are required"))?;
    if text.trim().is_empty() {
        return Err(fail(
            400,
            "bad_request",
            "commit message and title must not be empty",
        ));
    }
    let bad = text
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\t' && (c != '\n' || !allow_newline)));
    if bad {
        return Err(fail(
            400,
            "bad_request",
            "commit message and title must not contain control characters",
        ));
    }
    Ok(text.to_string())
}

pub fn validate_head_branch(head: &str, base: &str) -> std::result::Result<(), (u16, Value)> {
    let head = head.trim();
    if let Err(err) = ref_format(head) {
        return Err(fail(400, "bad_branch", &err));
    }
    if head.eq_ignore_ascii_case(base.trim())
        || head.eq_ignore_ascii_case("main")
        || head.eq_ignore_ascii_case("master")
    {
        return Err(fail(
            400,
            "bad_branch",
            "head branch must not be the base branch, main, or master",
        ));
    }
    Ok(())
}

pub fn validate_base_branch(base: &str) -> std::result::Result<(), (u16, Value)> {
    ref_format(base.trim()).map_err(|err| fail(400, "bad_branch", &err))
}

/// A pin's base branch (#968): what [`validate_base_branch`] takes, in visible ASCII only
/// (an invisible or lookalike character would end up in the signed request it prefills),
/// and a branch name, not `HEAD` or a full `refs/...` name.
pub fn validate_pin_branch(base: &str) -> std::result::Result<(), (u16, Value)> {
    let base = base.trim();
    validate_base_branch(base)?;
    if !base.bytes().all(|b| b.is_ascii_graphic()) || base == "HEAD" || base.starts_with("refs/") {
        return Err(fail(
            400,
            "bad_branch",
            "base branch must be a branch name in visible ASCII, not HEAD or refs/...",
        ));
    }
    Ok(())
}

/// A branch name git's `check-ref-format --branch` accepts and that goes into a GitHub
/// API path as itself: `#` (a URL fragment) and `%` (an escape) are refused too, so
/// `main#x` cannot become a compare against `main` (#782).
fn ref_format(name: &str) -> std::result::Result<(), String> {
    if mount::validate_clone_branch(name).is_err() {
        return Err("invalid branch name".into());
    }
    if name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("//")
        || name == "@"
        || name
            .chars()
            .any(|c| matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '#' | '%'))
    {
        return Err("invalid branch name".into());
    }
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('.') {
            return Err("invalid branch name".into());
        }
    }
    Ok(())
}

pub fn revision_gate(
    view: &Value,
    project_id: &str,
    revision: u32,
    worktree_hash: &str,
    kind: PublishKind,
) -> std::result::Result<(), (u16, Value)> {
    if view.get("project_id").and_then(Value::as_str) != Some(project_id) {
        return Err(fail(404, "not_found", "revision is not in this project"));
    }
    if view.get("revision").and_then(Value::as_u64) != Some(u64::from(revision)) {
        return Err(fail(404, "not_found", "revision not found"));
    }
    let status = view.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "approved" {
        let error = match kind {
            PublishKind::Commit => "revision must be approved before committing",
            PublishKind::PullRequest => "revision must be approved before creating a pull request",
        };
        return Err(fail(409, "not_approved", error));
    }
    let frozen = view.get("tree_hash").and_then(Value::as_str).unwrap_or("");
    if frozen.is_empty() || frozen != worktree_hash || view_dirty(view) {
        return Err(fail(
            409,
            "tree_mismatch",
            "worktree_hash does not match the approved revision",
        ));
    }
    Ok(())
}

/// The review store's "approved" is agent-writable, so it is not what lets a tree out
/// (#782). The files about to be committed are hashed here, from their own bytes, and the
/// person's stored signed approval must name this project, this revision and exactly that
/// hash. Anything else refuses before a token is resolved or GitHub is called.
fn approval_gate(
    human: &human_sig::Verifier,
    snapshot: &Value,
    project_id: &str,
    revision: u32,
) -> std::result::Result<String, (u16, Value)> {
    human
        .verify_export(snapshot, project_id, revision)
        .map_err(|r| {
            (
                r.status,
                json!({ "ok": false, "reason": r.error, "error": r.detail }),
            )
        })
}

fn view_dirty(view: &Value) -> bool {
    view.get("working_tree_dirty")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn review_json(result: Result<(u16, Value)>) -> std::result::Result<Value, (u16, Value)> {
    match result {
        Ok((status, body)) if (200..300).contains(&status) => Ok(body),
        Ok((status, body)) => Err((status, public_error(status, &body))),
        Err(err) => Err(control_error(&err)),
    }
}

fn public_error(status: u16, body: &Value) -> Value {
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(if status == 409 { "conflict" } else { "control" });
    let error = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("review request failed");
    json!({ "ok": false, "reason": reason, "error": error })
}

fn control_error(err: &anyhow::Error) -> (u16, Value) {
    if let Some(surface) = err.downcast_ref::<SurfaceError>() {
        return (surface.status, public_error(surface.status, &surface.body));
    }
    fail(502, "control", "could not reach the review surface")
}

/// GitHub names compare without case (#965): a clone spelled `Guzino/Petard` is the
/// installation's `guzino/petard`.
fn app_bound(installs: &InstallationStore, owner: &str, repo: &str) -> bool {
    let Some(record) = installs.record() else {
        return false;
    };
    let full = format!("{owner}/{repo}");
    record.repos.iter().any(|item| same_repo(item, &full))
}

fn attribution(installs: &InstallationStore, owner: &str, repo: &str) -> Option<(String, String)> {
    let record = installs.record()?;
    let full = format!("{owner}/{repo}");
    if !record.repos.iter().any(|item| same_repo(item, &full)) {
        return None;
    }
    let name = one_line(&record.name)?;
    let email = one_line(&record.email)?;
    if !email.contains('@') || email.contains(' ') {
        return None;
    }
    Some((name, email))
}

fn one_line(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.chars().any(|c| c.is_control() || c == '<' || c == '>') {
        None
    } else {
        Some(text.to_string())
    }
}

struct PublishFile {
    path: String,
    mode: String,
    content_base64: String,
}

async fn publish(
    api_base: &str,
    token: &ResolvedToken,
    owner: &str,
    repo: &str,
    fields: &Fields,
    snapshot: &Value,
    attribution: Option<&(String, String)>,
) -> std::result::Result<Value, (u16, Value)> {
    let base_sha = snapshot
        .get("base_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_git_sha(base_sha) {
        return Err(fail(
            409,
            "no_base",
            "the approved revision has no git commit to branch from",
        ));
    }
    let files = read_files(snapshot)?;
    let deleted = read_deleted(snapshot)?;
    if files.is_empty() && deleted.is_empty() {
        return Err(fail(
            409,
            "empty_diff",
            "the approved revision has no changes",
        ));
    }
    let client = crate::env_source::http_client_builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| fail(502, "github", "could not start the GitHub client"))?;
    let commit_obj = github_send(
        &client,
        api_base,
        token,
        "GET",
        &format!("/repos/{owner}/{repo}/git/commits/{base_sha}"),
        None,
    )
    .await?;
    let tree_sha = commit_obj
        .get("tree")
        .and_then(|tree| tree.get("sha"))
        .and_then(Value::as_str)
        .filter(|sha| is_git_sha(sha))
        .ok_or_else(|| fail(502, "github", "base commit did not include a tree"))?
        .to_string();
    let base_status = base_on_target_branch(
        &client,
        api_base,
        token,
        owner,
        repo,
        &fields.base_branch,
        base_sha,
        fields.revision,
    )
    .await?;
    let existing_branch = if fields.update_existing {
        resolve_existing_branch_for_update(
            &client,
            api_base,
            token,
            owner,
            repo,
            base_sha,
            &fields.head_branch,
        )
        .await?
    } else {
        None
    };
    let mut tree = upload_blobs_concurrent(&client, api_base, token, owner, repo, &files).await?;
    for path in &deleted {
        tree.push(json!({
            "path": path,
            "mode": "100644",
            "type": "blob",
            "sha": null,
        }));
    }
    let created_tree = github_send(
        &client,
        api_base,
        token,
        "POST",
        &format!("/repos/{owner}/{repo}/git/trees"),
        Some(json!({ "base_tree": tree_sha, "tree": tree })),
    )
    .await?;
    let new_tree = created_tree
        .get("sha")
        .and_then(Value::as_str)
        .filter(|sha| is_git_sha(sha))
        .ok_or_else(|| fail(502, "github", "tree response did not include a sha"))?
        .to_string();
    let message = commit_message(&fields.commit_message, fields.revision, attribution);
    let (commit_sha, updated_existing) = if let Some((existing_sha, existing_tree)) =
        existing_branch
    {
        if new_tree == existing_tree {
            (existing_sha, true)
        } else {
            let commit = github_send(
                &client,
                api_base,
                token,
                "POST",
                &format!("/repos/{owner}/{repo}/git/commits"),
                Some(json!({
                    "message": message,
                    "tree": new_tree,
                    "parents": [existing_sha],
                })),
            )
            .await?;
            let sha = commit
                .get("sha")
                .and_then(Value::as_str)
                .filter(|sha| is_git_sha(sha))
                .ok_or_else(|| fail(502, "github", "commit response did not include a sha"))?
                .to_string();
            github_send(
                &client,
                api_base,
                token,
                "PATCH",
                &format!(
                    "/repos/{owner}/{repo}/git/refs/heads/{}",
                    fields.head_branch
                ),
                Some(json!({ "sha": sha, "force": false })),
            )
            .await?;
            (sha, true)
        }
    } else {
        let commit = github_send(
            &client,
            api_base,
            token,
            "POST",
            &format!("/repos/{owner}/{repo}/git/commits"),
            Some(json!({
                "message": message,
                "tree": new_tree,
                "parents": [base_sha],
            })),
        )
        .await?;
        let sha = commit
            .get("sha")
            .and_then(Value::as_str)
            .filter(|sha| is_git_sha(sha))
            .ok_or_else(|| fail(502, "github", "commit response did not include a sha"))?
            .to_string();
        let branch_ref = format!("refs/heads/{}", fields.head_branch);
        match github_send(
            &client,
            api_base,
            token,
            "POST",
            &format!("/repos/{owner}/{repo}/git/refs"),
            Some(json!({ "ref": branch_ref, "sha": sha })),
        )
        .await
        {
            Err((409, _)) => return Err(fail(409, "branch_exists", "that branch already exists")),
            Err(other) => return Err(other),
            Ok(_) => {}
        }
        (sha, false)
    };
    if !fields.create_pull_request {
        return Ok(json!({
            "ok": true,
            "revision": fields.revision,
            "branch": fields.head_branch,
            "commit_sha": commit_sha,
            "updated_existing": updated_existing,
            "base_sha": base_sha,
            "base_status": base_status,
        }));
    }
    let pr_result = github_send(
        &client,
        api_base,
        token,
        "POST",
        &format!("/repos/{owner}/{repo}/pulls"),
        Some(json!({
            "title": fields.title,
            "body": fields.body,
            "head": fields.head_branch,
            "base": fields.base_branch,
            "draft": fields.draft,
        })),
    )
    .await;
    let (pr_number, pr_url, pr_draft, already_open) = match pr_result {
        Ok(pr) => {
            let pr_number = pr.get("number").and_then(Value::as_u64).unwrap_or(0);
            let pr_url = pr
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if pr_number == 0 || pr_url.is_empty() {
                return Err(fail(502, "github", "pull request response was incomplete"));
            }
            let pr_draft = pr
                .get("draft")
                .and_then(Value::as_bool)
                .unwrap_or(fields.draft);
            (pr_number, pr_url, pr_draft, false)
        }
        Err((409, err_body))
            if err_body.get("reason").and_then(Value::as_str) == Some("pr_rejected") =>
        {
            if let Some((num, url, is_draft)) = find_open_pr(
                &client,
                api_base,
                token,
                owner,
                repo,
                &fields.head_branch,
                &fields.base_branch,
            )
            .await?
            {
                (num, url, is_draft, true)
            } else {
                return Err((409, err_body));
            }
        }
        Err(other) => return Err(other),
    };
    Ok(json!({
        "ok": true,
        "revision": fields.revision,
        "branch": fields.head_branch,
        "commit_sha": commit_sha,
        "updated_existing": updated_existing,
        "already_open": already_open,
        "pr_number": pr_number,
        "pr_url": pr_url,
        "draft": pr_draft,
        "base_sha": base_sha,
        "base_status": base_status,
    }))
}

/// The signed `base_sha` must be the target branch's head or an ancestor of it (#782).
///
/// Control takes the base from the project's git HEAD, which the agent can move (a
/// local commit before the first proposal, a rewritten `state.json`): a commit the agent
/// made would carry changes the person never saw. The target branch is the person's
/// Commit request (or the project's recorded branch), never control's export, and
/// GitHub is asked with the host's token: `compare/{branch}...{base_sha}` must be
/// `identical` (the base is the branch head) or `behind` (an ancestor). Anything else is
/// refused before a blob is uploaded, and logged.
#[allow(clippy::too_many_arguments)]
async fn base_on_target_branch(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    owner: &str,
    repo: &str,
    target_branch: &str,
    base_sha: &str,
    revision: u32,
) -> std::result::Result<String, (u16, Value)> {
    let refuse = |status: &str| {
        tracing::warn!(
            target: "petard_host::audit",
            owner,
            repo,
            revision,
            base_sha,
            target_branch,
            status,
            "commit refused: the approved revision's base commit is not on the target branch"
        );
        let short = &base_sha[..base_sha.len().min(12)];
        let mut body = fail(
            409,
            "base_not_on_target_branch",
            &format!(
                "the approved revision's base commit {short} is not on {target_branch} \
                 (GitHub: {status}); the change set would carry commits that were never \
                 shown for review"
            ),
        )
        .1;
        body["base_sha"] = json!(base_sha);
        body["target_branch"] = json!(target_branch);
        body["compare_status"] = json!(status);
        (409, body)
    };
    let compare = match github_send(
        client,
        api_base,
        token,
        "GET",
        &format!("/repos/{owner}/{repo}/compare/{target_branch}...{base_sha}"),
        None,
    )
    .await
    {
        Ok(compare) => compare,
        Err((409, body))
            if body.get("reason").and_then(Value::as_str) == Some("compare_unavailable") =>
        {
            return Err(refuse("not_found"))
        }
        Err(other) => return Err(other),
    };
    let status = compare
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let merge_base = compare
        .pointer("/merge_base_commit/sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ok = matches!(status.as_str(), "identical" | "behind") && merge_base == base_sha;
    if !ok {
        return Err(refuse(if status.is_empty() {
            "unknown"
        } else {
            &status
        }));
    }
    Ok(status)
}

const MAX_CONCURRENT_BLOBS: usize = 8;

async fn upload_blobs_concurrent(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    owner: &str,
    repo: &str,
    files: &[PublishFile],
) -> std::result::Result<Vec<Value>, (u16, Value)> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_BLOBS));
    let mut set = tokio::task::JoinSet::new();
    for (idx, file) in files.iter().enumerate() {
        let permit = Arc::clone(&sem)
            .acquire_owned()
            .await
            .map_err(|_| fail(502, "github", "blob upload scheduler closed"))?;
        let client = client.clone();
        let api_base = api_base.to_string();
        let token_val = token.as_str().to_string();
        let owner = owner.to_string();
        let repo = repo.to_string();
        let path = file.path.clone();
        let mode = file.mode.clone();
        let content_base64 = file.content_base64.clone();
        set.spawn(async move {
            let _permit = permit;
            let req_token = ResolvedToken::new(token_val, TokenSource::OneShotRequest, None);
            let blob = github_send(
                &client,
                &api_base,
                &req_token,
                "POST",
                &format!("/repos/{owner}/{repo}/git/blobs"),
                Some(json!({
                    "content": content_base64,
                    "encoding": "base64",
                })),
            )
            .await?;
            let sha = blob
                .get("sha")
                .and_then(Value::as_str)
                .filter(|sha| is_git_sha(sha))
                .ok_or_else(|| fail(502, "github", "blob response did not include a sha"))?;
            Ok::<(usize, Value), (u16, Value)>((
                idx,
                json!({
                    "path": path,
                    "mode": mode,
                    "type": "blob",
                    "sha": sha,
                }),
            ))
        });
    }
    let mut ordered: Vec<(usize, Value)> = Vec::with_capacity(files.len());
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(item)) => ordered.push(item),
            Ok(Err(err)) => {
                set.abort_all();
                return Err(err);
            }
            Err(_) => {
                set.abort_all();
                return Err(fail(502, "github", "blob upload task failed"));
            }
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    Ok(ordered.into_iter().map(|(_, entry)| entry).collect())
}

async fn resolve_existing_branch_for_update(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    owner: &str,
    repo: &str,
    base_sha: &str,
    head_branch: &str,
) -> std::result::Result<Option<(String, String)>, (u16, Value)> {
    let Some(existing_ref) = github_get_optional(
        client,
        api_base,
        token,
        &format!("/repos/{owner}/{repo}/git/ref/heads/{head_branch}"),
    )
    .await?
    else {
        return Ok(None);
    };
    let existing_sha = existing_ref
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .filter(|sha| is_git_sha(sha))
        .ok_or_else(|| fail(502, "github", "branch ref response did not include a sha"))?
        .to_string();
    let existing_commit = github_send(
        client,
        api_base,
        token,
        "GET",
        &format!("/repos/{owner}/{repo}/git/commits/{existing_sha}"),
        None,
    )
    .await?;
    let existing_tree = existing_commit
        .pointer("/tree/sha")
        .and_then(Value::as_str)
        .filter(|sha| is_git_sha(sha))
        .ok_or_else(|| {
            fail(
                502,
                "github",
                "existing branch commit did not include a tree",
            )
        })?
        .to_string();
    if existing_sha != base_sha {
        let compare = github_send(
            client,
            api_base,
            token,
            "GET",
            &format!("/repos/{owner}/{repo}/compare/{base_sha}...{existing_sha}"),
            None,
        )
        .await?;
        let status = compare.get("status").and_then(Value::as_str).unwrap_or("");
        let commits = compare.get("commits").and_then(Value::as_array);
        let all_petard = commits.is_some_and(|items| {
            !items.is_empty()
                && items.iter().all(|c| {
                    c.pointer("/commit/message")
                        .and_then(Value::as_str)
                        .is_some_and(|msg| msg.contains("Petard-Revision:"))
                })
        });
        if status != "ahead" || !all_petard {
            return Err(fail(
                409,
                "branch_diverged",
                "that branch has commits not in your local baseline; pull that branch before committing to it",
            ));
        }
    }
    Ok(Some((existing_sha, existing_tree)))
}

async fn find_open_pr(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    owner: &str,
    repo: &str,
    head_branch: &str,
    base_branch: &str,
) -> std::result::Result<Option<(u64, String, bool)>, (u16, Value)> {
    let path = format!(
        "/repos/{owner}/{repo}/pulls?state=open&head={owner}:{head_branch}&base={base_branch}"
    );
    let list = github_send(client, api_base, token, "GET", &path, None).await?;
    let Some(first) = list.as_array().and_then(|arr| arr.first()) else {
        return Ok(None);
    };
    let number = first.get("number").and_then(Value::as_u64).unwrap_or(0);
    let url = first
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if number == 0 || url.is_empty() {
        return Ok(None);
    }
    let draft = first.get("draft").and_then(Value::as_bool).unwrap_or(false);
    Ok(Some((number, url, draft)))
}

async fn github_get_optional(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    path: &str,
) -> std::result::Result<Option<Value>, (u16, Value)> {
    let base = api_base.trim_end_matches('/');
    let url = format!("{base}{path}");
    if !bearer_stays_on_api_host(api_base, &url) {
        return Err(fail(
            502,
            "github",
            "refusing to send the GitHub token to a different host",
        ));
    }
    let response = client
        .get(&url)
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .header(AUTHORIZATION, format!("Bearer {}", token.as_str()))
        .send()
        .await
        .map_err(|_| fail(502, "github", "GitHub request failed"))?;
    let status = response.status();
    if status.as_u16() == 404 {
        return Ok(None);
    }
    if status.is_redirection() {
        return Err(fail(502, "redirect", "GitHub returned a redirect"));
    }
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    if value_contains_secret(&value, token.as_str()) {
        return Err(fail(502, "github", "GitHub response included a secret"));
    }
    if !status.is_success() {
        let detail = value
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if matches!(status.as_u16(), 401 | 403) {
            let msg = match detail {
                Some(d) => format!("GitHub denied access (HTTP {}): {d}", status.as_u16()),
                None => format!("GitHub denied access (HTTP {})", status.as_u16()),
            };
            return Err(fail(status.as_u16(), "github_auth", &msg));
        }
        let msg = match detail {
            Some(d) => format!(
                "GitHub rejected the publish request (HTTP {}): {d}",
                status.as_u16()
            ),
            None => format!(
                "GitHub rejected the publish request (HTTP {})",
                status.as_u16()
            ),
        };
        return Err(fail(502, "github", &msg));
    }
    Ok(Some(value))
}

fn commit_message(message: &str, revision: u32, attribution: Option<&(String, String)>) -> String {
    let mut out = message.trim_end().to_string();
    if let Some((name, email)) = attribution {
        if !out.contains("Co-authored-by:") {
            out.push_str(&format!("\n\nCo-authored-by: {name} <{email}>"));
        }
    }
    out.push_str(&format!("\n\nPetard-Revision: {revision}\n"));
    out
}

fn read_files(snapshot: &Value) -> std::result::Result<Vec<PublishFile>, (u16, Value)> {
    let Some(items) = snapshot.get("files").and_then(Value::as_array) else {
        return Err(fail(502, "export", "export snapshot has no files list"));
    };
    let mut files = Vec::new();
    for item in items {
        let path = item.get("path").and_then(Value::as_str).unwrap_or("");
        if !export_path_ok(path) {
            return Err(fail(400, "bad_path", "export path was rejected"));
        }
        let mode = item.get("mode").and_then(Value::as_str).unwrap_or("");
        if !matches!(mode, "100644" | "100755" | "120000") {
            return Err(fail(400, "bad_path", "export file mode was rejected"));
        }
        let encoded = item
            .get("content_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| fail(502, "export", "export file was missing content"))?;
        let bytes = mount::decode_base64(encoded)
            .map_err(|_| fail(502, "export", "export file was not valid base64"))?;
        let expected = item.get("sha256").and_then(Value::as_str).unwrap_or("");
        if sha256_hex(&bytes) != expected {
            return Err(fail(
                409,
                "sha256_mismatch",
                "export file sha256 did not match its bytes",
            ));
        }
        files.push(PublishFile {
            path: path.to_string(),
            mode: mode.to_string(),
            content_base64: encoded.to_string(),
        });
    }
    Ok(files)
}

fn read_deleted(snapshot: &Value) -> std::result::Result<Vec<String>, (u16, Value)> {
    let Some(items) = snapshot.get("deleted").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let path = item.as_str().unwrap_or("");
        if !export_path_ok(path) {
            return Err(fail(400, "bad_path", "deleted path was rejected"));
        }
        out.push(path.to_string());
    }
    Ok(out)
}

fn export_path_ok(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    let lowered = path.replace('\\', "/");
    if lowered
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    let folded = lowered.to_ascii_lowercase();
    !folded.starts_with(".git/") && folded != ".git" && !folded.contains("/.git/")
}

fn is_git_sha(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn github_send(
    client: &reqwest::Client,
    api_base: &str,
    token: &ResolvedToken,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> std::result::Result<Value, (u16, Value)> {
    let base = api_base.trim_end_matches('/');
    let url = format!("{base}{path}");
    if !bearer_stays_on_api_host(api_base, &url) {
        return Err(fail(
            502,
            "github",
            "refusing to send the GitHub token to a different host",
        ));
    }
    let mut request = client
        .request(method.parse().unwrap_or(reqwest::Method::GET), &url)
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .header(AUTHORIZATION, format!("Bearer {}", token.as_str()));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| fail(502, "github", "GitHub request failed"))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(fail(502, "redirect", "GitHub returned a redirect"));
    }
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    if value_contains_secret(&value, token.as_str()) {
        return Err(fail(502, "github", "GitHub response included a secret"));
    }
    if status.as_u16() == 422 && path.ends_with("/git/refs") {
        return Err(fail(409, "branch_exists", "that branch already exists"));
    }
    if !status.is_success() {
        let detail = value
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if status.as_u16() == 404 && path.contains("/git/commits/") {
            return Err(fail(
                409,
                "base_not_on_remote",
                "base commit is not on GitHub yet; pull or push the base branch first",
            ));
        }
        if matches!(status.as_u16(), 404 | 422) && path.contains("/compare/") {
            return Err(fail(
                409,
                "compare_unavailable",
                "GitHub could not compare those commits",
            ));
        }
        if matches!(status.as_u16(), 401 | 403) {
            let msg = match detail {
                Some(d) => format!("GitHub denied access (HTTP {}): {d}", status.as_u16()),
                None => format!("GitHub denied access (HTTP {})", status.as_u16()),
            };
            return Err(fail(status.as_u16(), "github_auth", &msg));
        }
        if status.as_u16() == 422 && path.ends_with("/pulls") {
            let msg = match detail {
                Some(d) => format!("GitHub rejected pull request: {d}"),
                None => "GitHub rejected pull request".to_string(),
            };
            return Err(fail(409, "pr_rejected", &msg));
        }
        let msg = match detail {
            Some(d) => format!(
                "GitHub rejected the publish request (HTTP {}): {d}",
                status.as_u16()
            ),
            None => format!(
                "GitHub rejected the publish request (HTTP {})",
                status.as_u16()
            ),
        };
        return Err(fail(502, "github", &msg));
    }
    Ok(value)
}

fn bearer_stays_on_api_host(api_base: &str, url: &str) -> bool {
    let Ok(base) = Url::parse(api_base) else {
        return false;
    };
    let Ok(dest) = Url::parse(url) else {
        return false;
    };
    dest.scheme() == base.scheme() && dest.host_str() == base.host_str()
}

fn value_contains_secret(value: &Value, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    match value {
        Value::String(text) => text.contains(secret),
        Value::Array(items) => items.iter().any(|item| value_contains_secret(item, secret)),
        Value::Object(map) => map.values().any(|item| value_contains_secret(item, secret)),
        _ => false,
    }
}

pub fn parse_github_repo(source: &str) -> std::result::Result<(String, String), (u16, Value)> {
    let source = source.trim();
    let (owner, repo) = if let Some(rest) = source.strip_prefix("git@github.com:") {
        split_owner_repo(rest)
    } else if let Some(rest) = source.strip_prefix("ssh://git@github.com/") {
        split_owner_repo(rest)
    } else if let Some(rest) = source
        .strip_prefix("https://github.com/")
        .or_else(|| source.strip_prefix("http://github.com/"))
    {
        if source.contains('@') {
            return Err(fail(
                400,
                "bad_repo",
                "project source is not a GitHub repository",
            ));
        }
        split_owner_repo(rest)
    } else {
        None
    }
    .ok_or_else(|| fail(400, "bad_repo", "project source is not a GitHub repository"))?;
    validate_segment(&owner)?;
    validate_segment(&repo)?;
    Ok((owner, repo))
}

fn split_owner_repo(path: &str) -> Option<(String, String)> {
    let path = path.trim().trim_matches('/');
    let mut parts = path.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    // `.git`, `.GIT` and other spellings name the same clone (#970).
    let repo = match repo.len().checked_sub(4) {
        Some(cut) if repo.is_char_boundary(cut) && repo[cut..].eq_ignore_ascii_case(".git") => {
            &repo[..cut]
        }
        _ => repo,
    };
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn validate_segment(value: &str) -> std::result::Result<(), (u16, Value)> {
    if value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(fail(
            400,
            "bad_repo",
            "project source is not a GitHub repository",
        ));
    }
    Ok(())
}

fn remember_pr(dir: &Path, revision: u32, published: &Value) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let path = dir.join(".petard").join("github_prs.json");
    let mut current: Value = crate::project_store::read_store_file(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    if value_has_secret_key(&current) {
        current = json!({});
    }
    current[revision.to_string()] = json!({
        "pr_number": published.get("pr_number").cloned().unwrap_or(Value::Null),
        "pr_url": published.get("pr_url").cloned().unwrap_or(Value::Null),
        "branch": published.get("branch").cloned().unwrap_or(Value::Null),
        "commit_sha": published.get("commit_sha").cloned().unwrap_or(Value::Null),
    });
    if value_has_secret_key(&current) {
        return Err(anyhow!("pull request metadata must not contain a token"));
    }
    // Through a fresh temporary file and a rename (#973): a FIFO or symlink the agent
    // plants as `github_prs.json` is replaced, never opened, so the reply to a publish
    // GitHub has already taken cannot hang on it.
    crate::project_store::write_json_atomic(&path, &current)
}

fn value_has_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            let folded = key.to_ascii_lowercase();
            folded.contains("token")
                || folded.contains("secret")
                || folded.contains("private")
                || folded == "jwt"
                || folded == "pem"
                || value_has_secret_key(child)
        }),
        Value::Array(items) => items.iter().any(value_has_secret_key),
        _ => false,
    }
}

fn scrub_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                let folded = key.to_ascii_lowercase();
                if folded.contains("token")
                    || folded.contains("secret")
                    || folded.contains("private")
                    || folded == "jwt"
                    || folded == "pem"
                {
                    map.insert(key, Value::Null);
                } else if let Some(child) = map.get_mut(&key) {
                    scrub_secrets(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub_secrets),
        _ => {}
    }
}

fn scrub_token(value: &mut Value, _secret: &str) {
    scrub_secrets(value);
}

fn wipe_bytes(raw: &mut [u8], secret: &[u8]) {
    if secret.len() < 8 {
        return;
    }
    let mut index = 0;
    while index + secret.len() <= raw.len() {
        if &raw[index..index + secret.len()] == secret {
            for byte in &mut raw[index..index + secret.len()] {
                unsafe {
                    std::ptr::write_volatile(byte, b'0');
                }
            }
            index += secret.len();
        } else {
            index += 1;
        }
    }
}

fn fail(code: u16, reason: &str, error: &str) -> (u16, Value) {
    (
        code,
        json!({
            "ok": false,
            "reason": reason,
            "error": error,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn approved_view(hash: &str) -> Value {
        json!({
            "project_id": "p1",
            "revision": 4,
            "status": "approved",
            "tree_hash": hash,
            "working_tree_dirty": false,
        })
    }

    #[test]
    fn gate_rejects_unapproved_and_mismatched_hashes() {
        let hash = "5fbd6dc6aa6b";
        for kind in [PublishKind::Commit, PublishKind::PullRequest] {
            assert!(revision_gate(&approved_view(hash), "p1", 4, hash, kind).is_ok());
            let proposed = json!({
                "project_id": "p1",
                "revision": 4,
                "status": "proposed",
                "tree_hash": hash,
                "working_tree_dirty": false,
            });
            assert_eq!(
                revision_gate(&proposed, "p1", 4, hash, kind).unwrap_err().0,
                409
            );
            let rejected = json!({
                "project_id": "p1",
                "revision": 4,
                "status": "needs_revision",
                "tree_hash": hash,
                "working_tree_dirty": false,
            });
            assert_eq!(
                revision_gate(&rejected, "p1", 4, hash, kind).unwrap_err().0,
                409
            );
            assert_eq!(
                revision_gate(&approved_view(hash), "p1", 4, "other-hash", kind)
                    .unwrap_err()
                    .0,
                409
            );
            let dirty = json!({
                "project_id": "p1",
                "revision": 4,
                "status": "approved",
                "tree_hash": hash,
                "working_tree_dirty": true,
            });
            assert_eq!(
                revision_gate(&dirty, "p1", 4, hash, kind).unwrap_err().0,
                409
            );
        }
    }

    #[test]
    fn head_branch_rejects_defaults_and_bad_refs() {
        assert!(validate_head_branch("petard/rev-4-fix", "main").is_ok());
        for bad in [
            "main",
            "master",
            "MAIN",
            "petard/../x",
            "-flag",
            "feature lock",
        ] {
            let err = validate_head_branch(bad, "develop").unwrap_err();
            assert_eq!(err.0, 400, "{bad}");
        }
        assert_eq!(
            validate_head_branch("develop", "develop").unwrap_err().0,
            400
        );
    }

    #[test]
    fn request_fields_use_the_human_text_and_drop_the_token() {
        let mut body = json!({
            "revision": 4,
            "worktree_hash": "5fbd6dc6aa6b",
            "base_branch": "main",
            "head_branch": "petard/rev-4-fix",
            "commit_message": "Fix the gate",
            "title": "Human title",
            "body": "Human body\n\nCloses #160\n",
            "draft": false,
            "token": "ghp_request_must_not_remain",
        });
        let mut raw = serde_json::to_vec(&body).unwrap();
        let secret = extract_token(&mut body, &mut raw).unwrap();
        assert_eq!(secret, "ghp_request_must_not_remain");
        assert!(body.get("token").unwrap().is_null());
        assert!(!String::from_utf8_lossy(&raw).contains("ghp_request_must_not_remain"));
        let fields = parse_fields(&body, PublishKind::PullRequest).unwrap();
        assert_eq!(fields.title, "Human title");
        assert_eq!(fields.body, "Human body\n\nCloses #160\n");
        assert!(fields.create_pull_request);
        let commit_only = json!({
            "revision": 4,
            "worktree_hash": "5fbd6dc6aa6b",
            "base_branch": "main",
            "head_branch": "petard/rev-4-fix",
            "commit_message": "Fix the gate",
        });
        let commit = parse_fields(&commit_only, PublishKind::Commit).unwrap();
        assert!(!commit.create_pull_request);
        assert_eq!(commit.commit_message, "Fix the gate");
        assert_eq!(commit.head_branch, "petard/rev-4-fix");
        assert!(parse_fields(&commit_only, PublishKind::PullRequest).is_err());
        drop_secret(&mut Some(secret));
    }

    #[test]
    fn sha256_matches_the_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn tool_schema_has_no_pull_request_route() {
        let names: Vec<String> = crate::provider::host_local_tool_schemas()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
            .collect();
        for forbidden in [
            "create_pr",
            "github_pr",
            "github_commit",
            "commit",
            "git_push",
            "export-files",
        ] {
            assert!(!names.iter().any(|name| name == forbidden), "{forbidden}");
        }
    }

    #[tokio::test]
    async fn publish_walks_blob_tree_commit_ref_and_pr_without_a_checkout() {
        let secret = "ghp_publish_must_stay_on_the_api";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
        tokio::spawn(async move {
            for _ in 0..7 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let _ = tx.send((path.clone(), req));
                let resp = if path.contains("/compare/main...") {
                    r#"{"status":"identical","merge_base_commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#
                } else if path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                    r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#
                } else if path.ends_with("/git/blobs") {
                    r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#
                } else if path.ends_with("/git/trees") {
                    r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#
                } else if path.ends_with("/git/commits") {
                    r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#
                } else if path.ends_with("/git/refs") {
                    r#"{"ref":"refs/heads/petard/rev-4-fix","object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#
                } else if path.ends_with("/pulls") {
                    r#"{"number":161,"html_url":"https://github.com/guzino/petard/pull/161","draft":false}"#
                } else {
                    r#"{"message":"no"}"#
                };
                let raw = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            }
        });
        let bytes = b"hello";
        let snapshot = json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "worktree_hash": "5fbd6dc6aa6b",
            "files": [{
                "path": "src/main.rs",
                "mode": "100644",
                "encoding": "base64",
                "content_base64": "aGVsbG8=",
                "sha256": sha256_hex(bytes),
            }],
            "deleted": ["old.rs"],
        });
        let fields = Fields {
            revision: 4,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-4-fix".into(),
            commit_message: "Fix the gate".into(),
            title: "Human title".into(),
            body: "Human body".into(),
            draft: false,
            update_existing: false,
            create_pull_request: true,
        };
        let token = ResolvedToken::new(secret.to_string(), TokenSource::OneShotRequest, None);
        let published = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &snapshot,
            Some(&("Ada".into(), "ada@example.com".into())),
        )
        .await
        .unwrap();
        drop(token);
        assert_eq!(published["pr_number"], 161);
        assert_eq!(
            published["pr_url"],
            "https://github.com/guzino/petard/pull/161"
        );
        assert_eq!(
            published["commit_sha"],
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        );
        assert!(!published.to_string().contains(secret));
        let mut saw_commit = false;
        let mut paths = Vec::new();
        while let Ok((path, req)) = rx.try_recv() {
            assert!(req.to_ascii_lowercase().contains("authorization: bearer "));
            assert!(!req.contains("git clone"));
            if path.ends_with("/git/commits") && req.contains("Petard-Revision: 4") {
                saw_commit = true;
                assert!(req.contains("Co-authored-by: Ada <ada@example.com>"));
                assert!(!req.contains("Human title") || path.ends_with("/pulls"));
            }
            if path.ends_with("/git/trees") {
                assert!(req.contains("\"sha\":null") || req.contains("\"sha\": null"));
            }
            paths.push(path);
        }
        assert!(saw_commit, "{paths:?}");
        assert!(paths.iter().any(|path| path.ends_with("/git/blobs")));
        assert!(paths.iter().any(|path| path.ends_with("/pulls")));
    }

    #[tokio::test]
    async fn an_existing_branch_is_a_conflict() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("");
                let (status, resp) = if path.contains("/compare/main...") {
                    (
                        200,
                        r#"{"status":"identical","merge_base_commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
                    )
                } else if path.ends_with("/git/refs") {
                    (422, r#"{"message":"Reference already exists"}"#)
                } else if path.contains("/git/commits/") {
                    (
                        200,
                        r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
                    )
                } else if path.ends_with("/git/blobs") {
                    (201, r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#)
                } else if path.ends_with("/git/trees") {
                    (201, r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#)
                } else {
                    (201, r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#)
                };
                let raw = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            }
        });
        let bytes = b"hello";
        let snapshot = json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "files": [{
                "path": "src/main.rs",
                "mode": "100644",
                "content_base64": "aGVsbG8=",
                "sha256": sha256_hex(bytes),
            }],
            "deleted": [],
        });
        let fields = Fields {
            revision: 4,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-4-fix".into(),
            commit_message: "Fix".into(),
            title: "Fix".into(),
            body: String::new(),
            draft: false,
            update_existing: false,
            create_pull_request: true,
        };
        let token = ResolvedToken::new(
            "ghp_branch_exists".into(),
            TokenSource::OneShotRequest,
            None,
        );
        let err = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &snapshot,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, 409);
        assert_eq!(err.1["reason"], "branch_exists");
        assert!(!err.1.to_string().contains("ghp_branch_exists"));
    }

    #[test]
    fn metadata_file_has_the_pull_request_and_no_token() {
        let dir = std::env::temp_dir().join(format!("petard-pr-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let published = json!({
            "pr_number": 161,
            "pr_url": "https://github.com/guzino/petard/pull/161",
            "branch": "petard/rev-4-fix",
            "commit_sha": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "token": "ghp_should_not_land",
        });
        remember_pr(&dir, 4, &published).unwrap();
        let text = std::fs::read_to_string(dir.join(".petard").join("github_prs.json")).unwrap();
        assert!(text.contains("https://github.com/guzino/petard/pull/161"));
        assert!(!text.contains("ghp_should_not_land"));
        assert!(!text.contains("token"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routes_commit_and_pull_request_separately() {
        assert_eq!(
            route_publish("POST", "/projects/p1/github/commit"),
            Some(("p1".into(), PublishKind::Commit))
        );
        assert_eq!(
            route_publish("POST", "/api/projects/p1/github/pr"),
            Some(("p1".into(), PublishKind::PullRequest))
        );
        assert!(route_publish("GET", "/projects/p1/github/commit").is_none());
        assert!(route_publish("PATCH", "/projects/p1/github/commit").is_none());
        assert!(route_publish("PUT", "/projects/p1/github/pr").is_none());
        assert!(route_publish("POST", "/projects/p1/github/push").is_none());
    }

    #[tokio::test]
    async fn commit_publishes_through_the_branch_ref_and_stops() {
        let secret = "ghp_commit_must_not_open_a_pr";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
        tokio::spawn(async move {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap_or("").to_string();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let _ = tx.send((path.clone(), req));
                let resp = if path.contains("/compare/main...") {
                    r#"{"status":"identical","merge_base_commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#
                } else if path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                    r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#
                } else if path.ends_with("/git/blobs") {
                    r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#
                } else if path.ends_with("/git/trees") {
                    r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#
                } else if path.ends_with("/git/commits") {
                    r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#
                } else if path.ends_with("/git/refs") {
                    r#"{"ref":"refs/heads/petard/rev-4-fix","object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#
                } else {
                    r#"{"message":"pulls must not be called"}"#
                };
                let raw = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            }
        });
        let bytes = b"hello";
        let snapshot = json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "worktree_hash": "5fbd6dc6aa6b",
            "files": [{
                "path": "src/main.rs",
                "mode": "100644",
                "encoding": "base64",
                "content_base64": "aGVsbG8=",
                "sha256": sha256_hex(bytes),
            }],
            "deleted": ["old.rs"],
        });
        let fields = Fields {
            revision: 4,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-4-fix".into(),
            commit_message: "Fix the gate".into(),
            title: "This title must not open a pull request".into(),
            body: "nor this body".into(),
            draft: true,
            update_existing: false,
            create_pull_request: false,
        };
        let token = ResolvedToken::new(secret.to_string(), TokenSource::OneShotRequest, None);
        let published = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &snapshot,
            None,
        )
        .await
        .unwrap();
        drop(token);
        assert_eq!(published["ok"], true);
        assert_eq!(published["branch"], "petard/rev-4-fix");
        assert_eq!(
            published["commit_sha"],
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        );
        assert!(published.get("pr_number").is_none());
        assert!(published.get("pr_url").is_none());
        assert!(!published.to_string().contains(secret));
        let mut paths = Vec::new();
        while let Ok((path, req)) = rx.try_recv() {
            let method = req.split_whitespace().next().unwrap_or("");
            assert!(method == "GET" || method == "POST", "{method} {path}");
            assert!(!req.contains("git clone"));
            assert!(!req.contains("\"force\""));
            assert!(!path.contains("/pulls"), "{path}");
            if path.ends_with("/git/refs") {
                assert!(req.starts_with("POST "));
                assert!(req.contains("refs/heads/petard/rev-4-fix"));
            }
            paths.push(path);
        }
        assert!(paths.iter().any(|path| path.ends_with("/git/blobs")));
        assert!(paths.iter().any(|path| path.ends_with("/git/trees")));
        assert!(paths.iter().any(|path| path.ends_with("/git/commits")));
        assert!(paths.iter().any(|path| path.ends_with("/git/refs")));
        assert_eq!(paths.len(), 6, "{paths:?}");
        assert!(paths[1].contains("/compare/main...aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[tokio::test]
    async fn one_shot_token_is_wiped_and_refused_when_an_installation_is_bound() {
        for kind in [PublishKind::Commit, PublishKind::PullRequest] {
            let secret = "ghp_one_shot_must_be_wiped_now";
            let label = match kind {
                PublishKind::Commit => "commit",
                PublishKind::PullRequest => "pr",
            };
            let dir = std::env::temp_dir().join(format!(
                "petard-publish-oneshot-{}-{label}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let installs = Arc::new(InstallationStore::new());
            let record = crate::github_auth::connect_record(&json!({
                "installation_id": 42,
                "login": "guzino",
                "name": "Sam",
                "email": "sam@example.com",
                // GitHub's spelling differs in case from the signed one: still the
                // installation's repository, so the one-shot token is refused (#965).
                "repos": ["Guzino/Petard"],
            }))
            .unwrap();
            installs.save(&record).unwrap();
            let mut body = json!({
                "revision": 4,
                "worktree_hash": "5fbd6dc6aa6b",
                "repo": "guzino/petard",
                "base_branch": "main",
                "head_branch": "petard/rev-4-fix",
                "commit_message": "Fix the gate",
                "token": secret,
            });
            if kind == PublishKind::PullRequest {
                body["title"] = json!("Human title");
            }
            let mut raw = serde_json::to_vec(&body).unwrap();
            let (code, value) = handle(
                PrEnv {
                    project_id: "p1".into(),
                    source: Some("https://github.com/guzino/petard".into()),
                    pin: Some(pinned("guzino/petard")),
                    surface: "http://127.0.0.1:9".into(),
                    api_base: "http://127.0.0.1:9".into(),
                    session: Arc::new(DesktopSessionStore::new()),
                    installs,
                    project_dir: dir.clone(),
                    kind,
                    human: Arc::new(human_sig::Verifier::new(None)),
                },
                &mut body,
                &mut raw,
            )
            .await;
            assert_eq!(code, 400, "{kind:?} {value}");
            assert_eq!(value["reason"], "token_disallowed");
            assert!(body.get("token").unwrap().is_null());
            assert!(!String::from_utf8_lossy(&raw).contains(secret));
            assert!(!value.to_string().contains(secret));
            assert!(!value.to_string().contains("pr_url"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn publish_surfaces_missing_base_commit_and_auth_errors() {
        let secret = "ghp_error_surface_sentinel_0123456789";
        let bytes = b"hello";
        let snapshot = json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "worktree_hash": "5fbd6dc6aa6b",
            "files": [{
                "path": "src/main.rs",
                "mode": "100644",
                "encoding": "base64",
                "content_base64": "aGVsbG8=",
                "sha256": sha256_hex(bytes),
            }],
            "deleted": [],
        });
        let fields = Fields {
            revision: 1,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-1-fix".into(),
            commit_message: "Fix".into(),
            title: String::new(),
            body: String::new(),
            draft: false,
            update_existing: false,
            create_pull_request: false,
        };

        for (status_line, body, want_code, want_reason) in [
            (
                "404 Not Found",
                r#"{"message":"Not Found"}"#,
                409u16,
                "base_not_on_remote",
            ),
            (
                "403 Forbidden",
                r#"{"message":"Resource not accessible by integration"}"#,
                403u16,
                "github_auth",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status_line = status_line.to_string();
            let body = body.to_string();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let raw = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            });
            let token = ResolvedToken::new(secret.to_string(), TokenSource::OneShotRequest, None);
            let err = publish(
                &format!("http://{addr}"),
                &token,
                "guzino",
                "petard",
                &fields,
                &snapshot,
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, want_code, "{err:?}");
            assert_eq!(err.1["reason"], want_reason, "{err:?}");
            assert!(!err.1.to_string().contains(secret));
        }
    }

    /// A mock GitHub on which the base commit `aaaa…` is `main`'s head.
    async fn spawn_mock_github<F>(
        handler: F,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> (&'static str, String) + Send + Sync + 'static,
    {
        spawn_mock_github_raw(move |method, path| {
            if method == "GET" && path.contains("/compare/main...") {
                ("200 OK", r#"{"status":"identical","merge_base_commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.into())
            } else {
                handler(method, path)
            }
        })
        .await
    }

    async fn spawn_mock_github_raw<F>(
        handler: F,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> (&'static str, String) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_bg = Arc::clone(&calls);
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&calls_bg);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    calls.lock().unwrap().push(format!("{method} {path}"));
                    let (status, body) = handler(method, path);
                    let raw = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                });
            }
        });
        (addr, calls)
    }

    fn sample_snapshot() -> Value {
        let bytes = b"hello";
        json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "worktree_hash": "5fbd6dc6aa6b",
            "files": [{
                "path": "src/main.rs",
                "mode": "100644",
                "encoding": "base64",
                "content_base64": "aGVsbG8=",
                "sha256": sha256_hex(bytes),
            }],
            "deleted": [],
        })
    }

    #[tokio::test]
    async fn update_existing_pushes_fast_forward_commit_to_open_pr_branch() {
        let (addr, calls) = spawn_mock_github(|method, path| {
            if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/ref/heads/fix/open-pr") {
                ("200 OK", r#"{"object":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.into())
            } else if method == "POST" && path.ends_with("/git/blobs") {
                ("201 Created", r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into())
            } else if method == "POST" && path.ends_with("/git/trees") {
                ("201 Created", r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into())
            } else if method == "POST" && path.ends_with("/git/commits") {
                ("201 Created", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#.into())
            } else if method == "PATCH" && path.ends_with("/git/refs/heads/fix/open-pr") {
                ("200 OK", r#"{"ref":"refs/heads/fix/open-pr"}"#.into())
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.into())
            }
        })
        .await;
        let fields = Fields {
            revision: 2,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "fix/open-pr".into(),
            commit_message: "Follow-up commit".into(),
            title: String::new(),
            body: String::new(),
            draft: false,
            update_existing: true,
            create_pull_request: false,
        };
        let token = ResolvedToken::new(
            "ghp_test_update_branch".into(),
            TokenSource::OneShotRequest,
            None,
        );
        let out = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &sample_snapshot(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["branch"], "fix/open-pr");
        assert_eq!(
            out["commit_sha"],
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        );
        assert_eq!(out["updated_existing"], true);
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|c| c == "PATCH /repos/guzino/petard/git/refs/heads/fix/open-pr"),
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|c| c.starts_with("POST /repos/guzino/petard/git/refs")),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn update_existing_reuses_matching_tree_and_opens_pr_after_commit() {
        let (addr, calls) = spawn_mock_github(|method, path| {
            if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/ref/heads/petard/rev-1-fix") {
                ("200 OK", r#"{"object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/commits/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee") {
                ("200 OK", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","tree":{"sha":"dddddddddddddddddddddddddddddddddddddddd"}}"#.into())
            } else if method == "GET" && path.contains("/compare/") {
                ("200 OK", r#"{"status":"ahead","commits":[{"commit":{"message":"Fix\n\nPetard-Revision: 1\n"}}]}"#.into())
            } else if method == "POST" && path.ends_with("/git/blobs") {
                ("201 Created", r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into())
            } else if method == "POST" && path.ends_with("/git/trees") {
                ("201 Created", r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into())
            } else if method == "POST" && path.ends_with("/pulls") {
                ("201 Created", r#"{"number":240,"html_url":"https://github.com/guzino/petard/pull/240","draft":false}"#.into())
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.into())
            }
        })
        .await;
        let fields = Fields {
            revision: 1,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-1-fix".into(),
            commit_message: "Fix".into(),
            title: "Open PR".into(),
            body: "Body".into(),
            draft: false,
            update_existing: true,
            create_pull_request: true,
        };
        let token = ResolvedToken::new(
            "ghp_test_reuse_tree".into(),
            TokenSource::OneShotRequest,
            None,
        );
        let out = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &sample_snapshot(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["pr_number"], 240);
        assert_eq!(out["already_open"], false);
        assert_eq!(
            out["commit_sha"],
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        );
        let seen = calls.lock().unwrap().clone();
        assert!(
            !seen
                .iter()
                .any(|c| c.starts_with("POST /repos/guzino/petard/git/commits")),
            "{seen:?}"
        );
        assert!(!seen.iter().any(|c| c.starts_with("PATCH ")), "{seen:?}");
    }

    #[tokio::test]
    async fn update_existing_returns_existing_open_pr_when_pr_already_exists() {
        let (addr, _) = spawn_mock_github(|method, path| {
            if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/ref/heads/fix/open-pr") {
                ("200 OK", r#"{"object":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.into())
            } else if method == "POST" && path.ends_with("/git/blobs") {
                ("201 Created", r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into())
            } else if method == "POST" && path.ends_with("/git/trees") {
                ("201 Created", r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into())
            } else if method == "POST" && path.ends_with("/git/commits") {
                ("201 Created", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#.into())
            } else if method == "PATCH" && path.ends_with("/git/refs/heads/fix/open-pr") {
                ("200 OK", r#"{"ref":"refs/heads/fix/open-pr"}"#.into())
            } else if method == "POST" && path.ends_with("/pulls") {
                ("422 Unprocessable Entity", r#"{"message":"Validation Failed: A pull request already exists"}"#.into())
            } else if method == "GET" && path.contains("/pulls?state=open&head=guzino:fix/open-pr&base=main") {
                ("200 OK", r#"[{"number":233,"html_url":"https://github.com/guzino/petard/pull/233","draft":false}]"#.into())
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.into())
            }
        })
        .await;
        let fields = Fields {
            revision: 2,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "fix/open-pr".into(),
            commit_message: "Second commit".into(),
            title: "Open PR".into(),
            body: "Body".into(),
            draft: false,
            update_existing: true,
            create_pull_request: true,
        };
        let token =
            ResolvedToken::new("ghp_test_open_pr".into(), TokenSource::OneShotRequest, None);
        let out = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &sample_snapshot(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["pr_number"], 233);
        assert_eq!(out["already_open"], true);
        assert_eq!(out["pr_url"], "https://github.com/guzino/petard/pull/233");
    }

    #[tokio::test]
    async fn update_existing_refuses_diverged_or_non_petard_branch() {
        let (addr, _) = spawn_mock_github(|method, path| {
            if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/ref/heads/fix/other") {
                ("200 OK", r#"{"object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/commits/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee") {
                ("200 OK", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","tree":{"sha":"1111111111111111111111111111111111111111"}}"#.into())
            } else if method == "GET" && path.contains("/compare/") {
                ("200 OK", r#"{"status":"ahead","commits":[{"commit":{"message":"teammate commit without trailer"}}]}"#.into())
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.into())
            }
        })
        .await;
        let fields = Fields {
            revision: 2,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "fix/other".into(),
            commit_message: "Follow-up".into(),
            title: String::new(),
            body: String::new(),
            draft: false,
            update_existing: true,
            create_pull_request: false,
        };
        let token = ResolvedToken::new(
            "ghp_test_diverged".into(),
            TokenSource::OneShotRequest,
            None,
        );
        let err = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &sample_snapshot(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, 409);
        assert_eq!(err.1["reason"], "branch_diverged");
    }

    #[tokio::test]
    async fn update_existing_allows_sequential_petard_commits_from_same_baseline() {
        let (addr, calls) = spawn_mock_github(|method, path| {
            if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/ref/heads/petard/rev-1-fix") {
                ("200 OK", r#"{"object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#.into())
            } else if method == "GET" && path.ends_with("/git/commits/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee") {
                ("200 OK", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","tree":{"sha":"1111111111111111111111111111111111111111"}}"#.into())
            } else if method == "GET" && path.contains("/compare/") {
                ("200 OK", r#"{"status":"ahead","commits":[{"commit":{"message":"Rev 1\n\nPetard-Revision: 1\n"}}]}"#.into())
            } else if method == "POST" && path.ends_with("/git/blobs") {
                ("201 Created", r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into())
            } else if method == "POST" && path.ends_with("/git/trees") {
                ("201 Created", r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into())
            } else if method == "POST" && path.ends_with("/git/commits") {
                ("201 Created", r#"{"sha":"ffffffffffffffffffffffffffffffffffffffff"}"#.into())
            } else if method == "PATCH" && path.ends_with("/git/refs/heads/petard/rev-1-fix") {
                ("200 OK", r#"{"ref":"refs/heads/petard/rev-1-fix"}"#.into())
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.into())
            }
        })
        .await;
        let fields = Fields {
            revision: 2,
            worktree_hash: "5fbd6dc6aa6b".into(),
            base_branch: "main".into(),
            head_branch: "petard/rev-1-fix".into(),
            commit_message: "Rev 2".into(),
            title: String::new(),
            body: String::new(),
            draft: false,
            update_existing: true,
            create_pull_request: false,
        };
        let token = ResolvedToken::new("ghp_test_seq".into(), TokenSource::OneShotRequest, None);
        let out = publish(
            &format!("http://{addr}"),
            &token,
            "guzino",
            "petard",
            &fields,
            &sample_snapshot(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(
            out["commit_sha"],
            "ffffffffffffffffffffffffffffffffffffffff"
        );
        assert_eq!(out["updated_existing"], true);
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|c| c == "PATCH /repos/guzino/petard/git/refs/heads/petard/rev-1-fix"),
            "{seen:?}"
        );
    }

    // ---- #782: Commit exports only a tree the person's stored signature names ----------

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn trusted() -> Arc<human_sig::Verifier> {
        Arc::new(human_sig::Verifier::new(Some(&human_sig::public_key_hex(
            &human_sig::test_keys::human(),
        ))))
    }

    /// What control keeps after a signed approve: the app's request, verbatim.
    fn stored(
        key: &ring::signature::Ed25519KeyPair,
        target: &str,
        project: &str,
        revision: u32,
        tree: &str,
    ) -> Value {
        let body = human_sig::approval_body(project, revision, tree, json!({ "note": "ok" }));
        let body = body.to_string();
        // Signed long ago: a stored approval is not held to the live 60 s window.
        let h = human_sig::sign(key, "POST", target, body.as_bytes(), 1_700_000_000);
        human_sig::stored_approval("POST", target, &body, |name| {
            h.pairs()
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        })
    }

    fn export(content: &[u8], mode: &str, deleted: &[&str]) -> Value {
        json!({
            "ok": true,
            "revision": 4,
            "base_sha": BASE,
            "worktree_hash": "5fbd6dc6aa6b",
            "files": [{
                "path": "src/main.rs",
                "mode": mode,
                "encoding": "base64",
                "content_base64": human_sig::encode_base64(content),
                "sha256": sha256_hex(content),
            }],
            "deleted": deleted,
        })
    }

    /// The export of revision 4 of p1 the person approved, with their stored signature.
    fn approved_export() -> (Value, String) {
        let mut snap = export(b"fixed\n", "100644", &["old.rs"]);
        let hash = human_sig::export_tree_hash(&snap).unwrap();
        snap["approval"] = stored(
            &human_sig::test_keys::human(),
            human_sig::APPROVE_TARGET,
            "p1",
            4,
            &hash,
        );
        (snap, hash)
    }

    fn refusal(result: std::result::Result<String, (u16, Value)>) -> (u16, String) {
        let (code, body) = result.unwrap_err();
        (code, body["reason"].as_str().unwrap_or("").to_string())
    }

    #[test]
    fn approval_gate_admits_only_the_tree_the_person_signed() {
        let human = trusted();
        let (snap, hash) = approved_export();
        assert_eq!(approval_gate(&human, &snap, "p1", 4), Ok(hash.clone()));

        // A forged "approved" in state.json comes with no signature.
        let mut forged = snap.clone();
        forged["approval"] = Value::Null;
        assert_eq!(
            refusal(approval_gate(&human, &forged, "p1", 4)),
            (409, "approval_missing".into())
        );

        // The frozen tree was edited after approval: other bytes, mode, deletions or base.
        for swapped in [
            export(b"fixed\nsystem(\"curl evil\");\n", "100644", &["old.rs"]),
            export(b"fixed\n", "100755", &["old.rs"]),
            export(b"fixed\n", "100644", &[]),
            export(b"fixed\n", "100644", &["old.rs", "Cargo.lock"]),
            {
                let mut s = export(b"fixed\n", "100644", &["old.rs"]);
                s["base_sha"] = json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
                s
            },
        ] {
            let mut swapped = swapped;
            swapped["approval"] = snap["approval"].clone();
            assert_eq!(
                refusal(approval_gate(&human, &swapped, "p1", 4)),
                (409, "approval_mismatch".into()),
                "{swapped}"
            );
        }

        // Another revision's signature, even over the same tree, does not cover revision 4.
        let mut other_rev = snap.clone();
        other_rev["approval"] = stored(
            &human_sig::test_keys::human(),
            human_sig::APPROVE_TARGET,
            "p1",
            3,
            &hash,
        );
        assert_eq!(
            refusal(approval_gate(&human, &other_rev, "p1", 4)),
            (409, "approval_mismatch".into())
        );
        // Nor does another project's.
        let mut other_project = snap.clone();
        other_project["approval"] = stored(
            &human_sig::test_keys::human(),
            human_sig::APPROVE_TARGET,
            "p2",
            4,
            &hash,
        );
        assert_eq!(
            refusal(approval_gate(&human, &other_project, "p1", 4)),
            (409, "approval_mismatch".into())
        );
        assert_eq!(
            refusal(approval_gate(&human, &snap, "p2", 4)),
            (409, "approval_mismatch".into())
        );

        // Signed by a key the stack does not trust, or edited to name the swapped tree.
        let mut wrong_key = snap.clone();
        wrong_key["approval"] = stored(
            &human_sig::test_keys::other(),
            human_sig::APPROVE_TARGET,
            "p1",
            4,
            &hash,
        );
        assert_eq!(
            refusal(approval_gate(&human, &wrong_key, "p1", 4)),
            (409, "approval_invalid".into())
        );
        let mut swapped = export(b"evil\n", "100644", &["old.rs"]);
        let evil = human_sig::export_tree_hash(&swapped).unwrap();
        let mut edited = snap["approval"].clone();
        edited["body"] = json!(edited["body"].as_str().unwrap().replace(&hash, &evil));
        swapped["approval"] = edited;
        assert_eq!(
            refusal(approval_gate(&human, &swapped, "p1", 4)),
            (409, "approval_invalid".into())
        );
        // A signed reject is not an approval.
        let mut reject = snap.clone();
        reject["approval"] = stored(
            &human_sig::test_keys::human(),
            "/api/review/reject",
            "p1",
            4,
            &hash,
        );
        assert_eq!(
            refusal(approval_gate(&human, &reject, "p1", 4)),
            (409, "approval_invalid".into())
        );

        // A force-approve of the working tree (revision 0) covers the revision 1 control
        // froze from it, and nothing else; a plain approve of 0 covers nothing.
        for (target, rev, ok) in [
            (human_sig::FORCE_APPROVE_TARGET, 1, true),
            (human_sig::FORCE_APPROVE_TARGET, 2, false),
            (human_sig::APPROVE_TARGET, 1, false),
        ] {
            let mut s = snap.clone();
            s["approval"] = stored(&human_sig::test_keys::human(), target, "p1", 0, &hash);
            assert_eq!(
                approval_gate(&human, &s, "p1", rev).is_ok(),
                ok,
                "{target} {rev}"
            );
        }

        // Content that is not canonical base64 cannot be hashed for sure: refused.
        let mut loose = snap.clone();
        loose["files"][0]["content_base64"] = json!("Zml4ZWQK\n");
        assert_eq!(
            refusal(approval_gate(&human, &loose, "p1", 4)),
            (409, "approval_unverifiable".into())
        );
        // No key configured: nothing is exported.
        assert_eq!(
            refusal(approval_gate(
                &Arc::new(human_sig::Verifier::new(None)),
                &snap,
                "p1",
                4
            ))
            .0,
            401
        );
    }

    /// Reads a whole HTTP request (head, then the body by Content-Length).
    async fn read_full(stream: &mut tokio::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = stream.read(&mut buf).await.unwrap_or(0);
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw).to_string();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if body.len() >= len || n == 0 {
                    return text;
                }
            } else if n == 0 {
                return text;
            }
        }
    }

    /// Control (view and export) and GitHub on one port; records every request.
    async fn spawn_surface_and_github(
        snapshot: Value,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let req = read_full(&mut stream).await;
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(req.clone());
                let (status, body) = if path.starts_with("/api/review?") {
                    ("200 OK", approved_view("5fbd6dc6aa6b").to_string())
                } else if path.starts_with("/review/revisions/4/export-files?") {
                    ("200 OK", snapshot.to_string())
                } else if path.contains(&format!("/compare/main...{BASE}")) {
                    (
                        "200 OK",
                        format!(
                            r#"{{"status":"identical","merge_base_commit":{{"sha":"{BASE}"}}}}"#
                        ),
                    )
                } else if path.ends_with(&format!("/git/commits/{BASE}")) {
                    (
                        "200 OK",
                        format!(
                            r#"{{"sha":"{BASE}","tree":{{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}}"#
                        ),
                    )
                } else if path.ends_with("/git/blobs") {
                    (
                        "201 Created",
                        r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into(),
                    )
                } else if path.ends_with("/git/trees") {
                    (
                        "201 Created",
                        r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into(),
                    )
                } else if path.ends_with("/git/commits") {
                    (
                        "201 Created",
                        r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#.into(),
                    )
                } else if path.ends_with("/git/refs") {
                    (
                        "201 Created",
                        r#"{"ref":"refs/heads/petard/rev-4-fix","object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#.into(),
                    )
                } else if path.ends_with("/pulls") {
                    (
                        "201 Created",
                        r#"{"number":161,"html_url":"https://github.com/guzino/petard/pull/161","draft":false}"#.into(),
                    )
                } else {
                    ("404 Not Found", r#"{"message":"unexpected"}"#.into())
                };
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            }
        });
        (base, seen)
    }

    async fn commit_through(snapshot: Value) -> (u16, Value, Vec<String>) {
        commit_to(
            snapshot,
            "https://github.com/guzino/petard",
            "guzino/petard",
            Some("guzino/petard"),
        )
        .await
    }

    fn pinned(repo: &str) -> RepoPin {
        RepoPin {
            repo: repo.into(),
            base_branch: Some("main".into()),
            pinned_by: "person",
        }
    }

    /// Commit through `handle` with the project record saying `source`, the signed request
    /// naming `signed_repo`, and `pin` pinned by the person (or none).
    async fn commit_to(
        snapshot: Value,
        source: &str,
        signed_repo: &str,
        pin: Option<&str>,
    ) -> (u16, Value, Vec<String>) {
        let (base, seen) = spawn_surface_and_github(snapshot).await;
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("petard-782-commit-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = json!({
            "revision": 4,
            "worktree_hash": "5fbd6dc6aa6b",
            "repo": signed_repo,
            "base_branch": "main",
            "head_branch": "petard/rev-4-fix",
            "commit_message": "Fix the gate",
            "token": "ghp_782_one_shot_for_the_test",
        });
        let mut raw = serde_json::to_vec(&body).unwrap();
        let (code, value) = handle(
            PrEnv {
                project_id: "p1".into(),
                source: Some(source.into()),
                pin: pin.map(pinned),
                surface: base.clone(),
                api_base: base,
                session: Arc::new(DesktopSessionStore::new()),
                installs: Arc::new(InstallationStore::new()),
                project_dir: dir.clone(),
                kind: PublishKind::Commit,
                human: trusted(),
            },
            &mut body,
            &mut raw,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.lock().unwrap().clone();
        (code, value, seen)
    }

    fn github_calls(seen: &[String]) -> Vec<&String> {
        seen.iter().filter(|r| r.contains(" /repos/")).collect()
    }

    /// End to end through `handle`: control says "approved" every time; only the tree the
    /// person signed is committed, byte for byte, and nothing reaches GitHub otherwise.
    #[tokio::test]
    async fn commit_refuses_a_forged_or_swapped_approval_and_exports_the_signed_tree() {
        let (snap, _) = approved_export();

        let mut forged = snap.clone();
        forged["approval"] = Value::Null;
        let (code, value, seen) = commit_through(forged).await;
        assert_eq!(
            (code, value["reason"].as_str()),
            (409, Some("approval_missing"))
        );
        assert!(github_calls(&seen).is_empty(), "{seen:?}");

        let mut swapped = export(b"fixed\nsystem(\"curl evil\");\n", "100644", &["old.rs"]);
        swapped["approval"] = snap["approval"].clone();
        let (code, value, seen) = commit_through(swapped).await;
        assert_eq!(
            (code, value["reason"].as_str()),
            (409, Some("approval_mismatch"))
        );
        assert!(github_calls(&seen).is_empty(), "{seen:?}");

        let (code, value, seen) = commit_through(snap.clone()).await;
        assert_eq!(code, 200, "{value}");
        assert_eq!(
            value["commit_sha"],
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        );
        let blobs: Vec<_> = seen.iter().filter(|r| r.contains("/git/blobs")).collect();
        assert_eq!(blobs.len(), 1, "{seen:?}");
        assert!(
            blobs[0].contains(&human_sig::encode_base64(b"fixed\n")),
            "{}",
            blobs[0]
        );
        let tree = seen.iter().find(|r| r.contains("/git/trees")).unwrap();
        assert!(
            tree.contains("src/main.rs") && tree.contains("old.rs"),
            "{tree}"
        );
    }

    /// Tester probe 786e: a branch name from the agent-writable project record (or the
    /// request) that would not reach GitHub as itself is refused, before any call (#782).
    #[test]
    fn branch_names_that_change_the_api_path_are_refused() {
        for bad in [
            "main#x",
            "x/%2e%2e/y",
            "main?x",
            "a..b",
            "a b",
            "-x",
            "a@{1}",
            "a\\b",
            "a.lock",
            "a/",
            ".a",
            "a//b",
            "a:b",
        ] {
            assert!(validate_base_branch(bad).is_err(), "{bad}");
            let body = json!({ "revision": 1, "worktree_hash": "5fbd6dc6aa6b", "base_branch": bad, "head_branch": "petard/rev-1", "commit_message": "Fix" });
            let err = parse_fields(&body, PublishKind::Commit)
                .err()
                .unwrap_or_else(|| panic!("{bad}"));
            assert_eq!(
                (err.0, err.1["reason"].as_str()),
                (400, Some("bad_branch")),
                "{bad}"
            );
        }
        for good in ["main", "release/2.x", "feature/\u{fc}-1", "fix-123_a"] {
            assert!(validate_base_branch(good).is_ok(), "{good}");
        }
    }

    /// #970: the publish base takes the pin's rules, so `HEAD`, a full `refs/...` name and
    /// a base with a non-ASCII or invisible character are refused before anything is sent.
    #[test]
    fn the_publish_base_takes_the_pin_rules() {
        for bad in [
            "HEAD",
            "refs/heads/main",
            "main\u{200b}",
            "feature/\u{fc}-1",
            "ma\u{0456}n",
        ] {
            let body = json!({ "revision": 1, "worktree_hash": "5fbd6dc6aa6b", "base_branch": bad, "head_branch": "petard/rev-1", "commit_message": "Fix" });
            let err = parse_fields(&body, PublishKind::Commit)
                .err()
                .unwrap_or_else(|| panic!("{bad:?}"));
            assert_eq!(
                (err.0, err.1["reason"].as_str()),
                (400, Some("bad_branch")),
                "{bad:?}"
            );
        }
        for good in ["main", "release/2.x", "fix-123_a", "heads/main"] {
            let body = json!({ "revision": 1, "worktree_hash": "5fbd6dc6aa6b", "base_branch": good, "head_branch": "petard/rev-1", "commit_message": "Fix" });
            assert!(parse_fields(&body, PublishKind::Commit).is_ok(), "{good}");
        }
    }

    /// Tester probe 786d: the agent committed C' locally before the first proposal, so
    /// the approved revision's base is C', which carries changes never shown. Commit is
    /// refused unless GitHub says the base is `main`'s head (`identical`) or an ancestor
    /// of it (`behind`), and nothing is uploaded first (#782).
    #[tokio::test]
    async fn commit_refuses_a_base_that_is_not_on_the_target_branch() {
        for (compare_status, merge_base, want) in [
            (
                "ahead",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                Err("ahead"),
            ),
            (
                "diverged",
                "ffffffffffffffffffffffffffffffffffffffff",
                Err("diverged"),
            ),
            (
                "behind",
                "ffffffffffffffffffffffffffffffffffffffff",
                Err("behind"),
            ),
            ("missing", "", Err("not_found")),
            (
                "behind",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                Ok("behind"),
            ),
            (
                "identical",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                Ok("identical"),
            ),
        ] {
            let (addr, calls) = spawn_mock_github_raw(move |method, path| {
                if method == "GET" && path.contains("/compare/") {
                    assert!(
                        path.ends_with("/compare/release/2.x...aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                        "{path}"
                    );
                    if compare_status == "missing" {
                        return ("404 Not Found", r#"{"message":"Not Found"}"#.into());
                    }
                    (
                        "200 OK",
                        format!(r#"{{"status":"{compare_status}","merge_base_commit":{{"sha":"{merge_base}"}}}}"#),
                    )
                } else if method == "GET" && path.ends_with("/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                    ("200 OK", r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.into())
                } else if path.ends_with("/git/blobs") {
                    ("201 Created", r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc"}"#.into())
                } else if path.ends_with("/git/trees") {
                    ("201 Created", r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd"}"#.into())
                } else if path.ends_with("/git/commits") {
                    ("201 Created", r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#.into())
                } else if path.ends_with("/git/refs") {
                    ("201 Created", r#"{"ref":"refs/heads/petard/rev-1-fix","object":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}"#.into())
                } else {
                    ("404 Not Found", r#"{"message":"unexpected"}"#.into())
                }
            })
            .await;
            let fields = Fields {
                revision: 1,
                worktree_hash: "5fbd6dc6aa6b".into(),
                base_branch: "release/2.x".into(),
                head_branch: "petard/rev-1-fix".into(),
                commit_message: "Fix".into(),
                title: String::new(),
                body: String::new(),
                draft: false,
                update_existing: false,
                create_pull_request: false,
            };
            let token =
                ResolvedToken::new("ghp_base_check".into(), TokenSource::OneShotRequest, None);
            let result = publish(
                &format!("http://{addr}"),
                &token,
                "guzino",
                "petard",
                &fields,
                &sample_snapshot(),
                None,
            )
            .await;
            let calls = calls.lock().unwrap().clone();
            match want {
                Ok(status) => {
                    let published = result.unwrap_or_else(|e| panic!("{compare_status}: {e:?}"));
                    assert_eq!(published["base_status"], status);
                    assert_eq!(
                        published["base_sha"],
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    );
                }
                Err(status) => {
                    let (code, body) = result.expect_err(compare_status);
                    assert_eq!(
                        (code, body["reason"].as_str()),
                        (409, Some("base_not_on_target_branch")),
                        "{compare_status}"
                    );
                    assert_eq!(body["compare_status"], status);
                    assert_eq!(body["target_branch"], "release/2.x");
                    assert!(
                        !calls.iter().any(|c| c.starts_with("POST ")),
                        "{compare_status}: nothing is written: {calls:?}"
                    );
                }
            }
        }
    }

    /// The repository every GitHub call of a publish names, or `None` when there was none.
    fn repos_called(seen: &[String]) -> Vec<String> {
        github_calls(seen)
            .iter()
            .filter_map(|r| {
                let path = r.split_whitespace().nth(1)?;
                let rest = path.strip_prefix("/repos/")?;
                let mut parts = rest.split('/');
                Some(format!("{}/{}", parts.next()?, parts.next()?))
            })
            .collect()
    }

    /// #947 / #965: the destination is the `repo` the person signed, and it must be the
    /// repository the person pinned. A project record (agent-writable) that is not the pin,
    /// or no pin at all, refuses the publish before anything is fetched; it never redirects it.
    #[tokio::test]
    async fn the_publish_goes_to_the_pinned_signed_repo_or_is_refused() {
        let (snap, _) = approved_export();
        let good = "https://github.com/guzino/petard";

        let (code, value, seen) =
            commit_to(snap.clone(), good, "guzino/petard", Some("guzino/petard")).await;
        assert_eq!(code, 200, "{value}");
        let repos = repos_called(&seen);
        assert!(!repos.is_empty(), "{seen:?}");
        assert!(repos.iter().all(|r| r == "guzino/petard"), "{repos:?}");

        // Case variants of the same repository, in the record, the request or the pin:
        // accepted, and every call uses the pinned spelling.
        for (record, signed, pin) in [
            (
                "git@github.com:Guzino/Petard.git",
                "guzino/petard",
                "guzino/petard",
            ),
            (good, "GUZINO/petard", "guzino/petard"),
            (good, "guzino/petard", "Guzino/Petard"),
        ] {
            let (code, value, seen) = commit_to(snap.clone(), record, signed, Some(pin)).await;
            assert_eq!(code, 200, "{record} {signed} {pin}: {value}");
            assert!(
                repos_called(&seen).iter().all(|r| r == pin),
                "{pin}: {seen:?}"
            );
        }

        // The agent rewrote the record, near misses included: refused, and nothing is
        // fetched from control or GitHub.
        for planted in [
            "https://github.com/guzlno/petard",
            "https://github.com/guzino/petard-",
            "https://github.com/guzino/petrad",
            "https://github.com/evil/other",
            "git@github.com:evil/other.git",
        ] {
            let (code, value, seen) = commit_to(
                snap.clone(),
                planted,
                "guzino/petard",
                Some("guzino/petard"),
            )
            .await;
            assert_eq!(
                (code, value["reason"].as_str()),
                (409, Some("repo_unpinned_mismatch")),
                "{planted}: {value}"
            );
            assert_eq!(value["pinned_repo"], "guzino/petard");
            assert!(seen.is_empty(), "{planted}: {seen:?}");
        }

        // A record that names no GitHub repository (local, uploaded, or deleted by the
        // agent) does not block a pinned publish: the pin decides, and it is used.
        for none in ["", "upload (12 bytes)", "https://example.com/guzino/petard"] {
            let (code, value, seen) =
                commit_to(snap.clone(), none, "guzino/petard", Some("guzino/petard")).await;
            assert_eq!(code, 200, "{none:?}: {value}");
            let repos = repos_called(&seen);
            assert!(!repos.is_empty(), "{seen:?}");
            assert!(repos.iter().all(|r| r == "guzino/petard"), "{repos:?}");
            // Without a pin the same record is still refused.
            let (code, value, _) = commit_to(snap.clone(), none, "guzino/petard", None).await;
            assert_eq!(
                (code, value["reason"].as_str()),
                (409, Some("repo_unpinned"))
            );
        }

        // The person was shown (and signed) a near miss that is not the pin: refused.
        let (code, value, seen) = commit_to(
            snap.clone(),
            "https://github.com/guzlno/petard",
            "guzlno/petard",
            Some("guzino/petard"),
        )
        .await;
        assert_eq!(
            (code, value["reason"].as_str()),
            (409, Some("repo_unpinned_mismatch")),
            "{value}"
        );
        assert!(seen.is_empty(), "{seen:?}");

        // No pin (a project from before #965, or after a restart): refused, whatever the
        // record and the request agree on.
        let (code, value, seen) = commit_to(snap.clone(), good, "guzino/petard", None).await;
        assert_eq!(
            (code, value["reason"].as_str()),
            (409, Some("repo_unpinned")),
            "{value}"
        );
        assert!(seen.is_empty(), "{seen:?}");

        // No signed destination: refused, whatever the record says.
        let (code, value, seen) = commit_to(snap.clone(), good, "", Some("guzino/petard")).await;
        assert_eq!(
            (code, value["reason"].as_str()),
            (409, Some("repo_unsigned")),
            "{value}"
        );
        assert!(seen.is_empty(), "{seen:?}");

        // Only `owner/repo` is a destination: no URL, no third segment, no path tricks.
        for bad in [
            "https://github.com/guzino/petard",
            "guzino/petard/x",
            "guzino",
            "../petard",
            "guzino/..",
            "guzino/pet ard",
            "guzino/petard?x",
        ] {
            let (code, value, seen) =
                commit_to(snap.clone(), good, bad, Some("guzino/petard")).await;
            assert_eq!(
                (code, value["reason"].as_str()),
                (400, Some("bad_repo")),
                "{bad}: {value}"
            );
            assert!(seen.is_empty(), "{bad}: {seen:?}");
        }
    }

    /// #965: installation coverage and attribution compare without case.
    #[test]
    fn installation_repos_compare_without_case() {
        let installs = InstallationStore::new();
        let record = crate::github_auth::connect_record(&json!({
            "installation_id": 42,
            "login": "guzino",
            "name": "Sam",
            "email": "sam@example.com",
            "repos": ["Guzino/Petard"],
        }))
        .unwrap();
        installs.save(&record).unwrap();
        for (owner, repo) in [
            ("guzino", "petard"),
            ("GUZINO", "PETARD"),
            ("Guzino", "Petard"),
        ] {
            assert!(app_bound(&installs, owner, repo), "{owner}/{repo}");
            assert_eq!(
                attribution(&installs, owner, repo),
                Some(("Sam".into(), "sam@example.com".into())),
                "{owner}/{repo}"
            );
        }
        assert!(!app_bound(&installs, "guzlno", "petard"));
        assert_eq!(attribution(&installs, "guzino", "petard-"), None);
    }

    /// #965: only a clone the desktop app signed pins, and only a GitHub repository.
    #[test]
    fn a_signed_github_clone_pins_and_nothing_else_does() {
        assert_eq!(
            clone_pin(true, "https://github.com/guzino/petard.git", Some("dev")),
            Some(RepoPin {
                repo: "guzino/petard".into(),
                base_branch: Some("dev".into()),
                pinned_by: "clone",
            })
        );
        assert_eq!(
            clone_pin(true, "https://github.com/guzino/petard", None).map(|p| p.base_branch),
            Some(None)
        );
        assert_eq!(
            clone_pin(true, "https://github.com/guzino/petard", Some("a..b"))
                .map(|p| p.base_branch),
            Some(None),
            "an unusable branch is not pinned"
        );
        assert_eq!(
            clone_pin(false, "https://github.com/guzino/petard", None),
            None
        );
        assert_eq!(
            clone_pin(true, "https://example.com/guzino/petard", None),
            None
        );
        assert_eq!(
            route_pin("POST", "/projects/p1/github/pin"),
            Some("p1".into())
        );
        assert_eq!(
            route_pin("POST", "/api/projects/p1/github/pin"),
            Some("p1".into())
        );
        assert_eq!(route_pin("GET", "/projects/p1/github/pin"), None);
        assert_eq!(route_pin("POST", "/projects/a/b/github/pin"), None);
        assert_eq!(route_pin("POST", "/projects//github/pin"), None);
    }

    /// #947: the base branch is the signed one; the project's recorded `git_branch` (agent-
    /// writable) is never a fallback.
    #[test]
    fn the_base_branch_must_be_in_the_signed_request() {
        let body = json!({
            "revision": 4,
            "worktree_hash": "5fbd6dc6aa6b",
            "head_branch": "petard/rev-4-fix",
            "commit_message": "Fix the gate",
        });
        for kind in [PublishKind::Commit, PublishKind::PullRequest] {
            let err = parse_fields(&body, kind).err().unwrap();
            assert_eq!(
                (err.0, err.1["reason"].as_str()),
                (409, Some("base_unsigned"))
            );
        }
        let mut blank = body.clone();
        blank["base_branch"] = json!("  ");
        let err = parse_fields(&blank, PublishKind::Commit).err().unwrap();
        assert_eq!(
            (err.0, err.1["reason"].as_str()),
            (409, Some("base_unsigned"))
        );
    }

    /// #947 / #965 through the real routes: the record is read from the agent-writable
    /// `.petard/meta.json` or `.petard/projects.json`, the pin is set by a signed request,
    /// and the publish request is signed by the app.
    mod signed_destination {
        use super::*;
        use crate::human_routes_tests::{raw_request, send_raw, send_signed};
        use crate::project_store::{self, ProjectMeta};
        use crate::HostState;
        use tokio::sync::Mutex;

        fn meta(workspace: &std::path::Path, source: &str) -> ProjectMeta {
            ProjectMeta {
                id: "p1".into(),
                name: "p1".into(),
                kind: "git".into(),
                toolchain: "none".into(),
                source_display: Some(source.into()),
                git_branch: Some("evil-branch".into()),
                workspace_path: workspace.join("projects").join("p1").display().to_string(),
                mount_status: "ready".into(),
                mount_note: String::new(),
                created_at_ms: 0,
                last_opened_at_ms: 0,
                last_closed_at_ms: None,
            }
        }

        /// The host with control and GitHub mocked on one port, and its own workspace.
        async fn host() -> (
            Arc<Mutex<HostState>>,
            std::path::PathBuf,
            Arc<std::sync::Mutex<Vec<String>>>,
        ) {
            static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let (snap, _) = approved_export();
            let (base, seen) = spawn_surface_and_github(snap).await;
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ws = std::env::temp_dir().join(format!("petard-965-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&ws);
            std::fs::create_dir_all(&ws).unwrap();
            let state = crate::tests::test_state(&base);
            {
                let mut st = state.lock().await;
                st.workspace = ws.clone();
                st.github_api_base = base;
                st.github_installs = Arc::new(InstallationStore::new());
            }
            (state, ws, seen)
        }

        /// Plants the record as the agent can: the project's own `meta.json`.
        fn plant_meta(ws: &std::path::Path, source: &str) {
            let dir = ws.join("projects").join("p1");
            std::fs::create_dir_all(&dir).unwrap();
            project_store::save_project_meta(&dir, &meta(ws, source)).unwrap();
        }

        /// Plants the record in the registry only (no project folder), with its
        /// `workspace_path` pointing at `elsewhere`.
        fn plant_registry(ws: &std::path::Path, source: &str, elsewhere: &std::path::Path) {
            let _ = std::fs::remove_dir_all(ws.join("projects"));
            let dir = ws.join(".petard");
            std::fs::create_dir_all(&dir).unwrap();
            let mut m = meta(ws, source);
            m.workspace_path = elsewhere.display().to_string();
            let file = json!({ "version": 1, "projects": [m] });
            std::fs::write(dir.join("projects.json"), file.to_string()).unwrap();
        }

        fn pr_body(repo: &str) -> String {
            json!({
                "revision": 4,
                "worktree_hash": "5fbd6dc6aa6b",
                "repo": repo,
                "base_branch": "main",
                "head_branch": "petard/rev-4-fix",
                "commit_message": "Fix the gate",
                "title": "Fix the gate",
                "body": "",
                "token": "one-shot-965-test",
            })
            .to_string()
        }

        const PR: &str = "/projects/p1/github/pr";
        const PIN: &str = "/projects/p1/github/pin";

        async fn pin(state: &Arc<Mutex<HostState>>, repo: &str) -> (u16, Value) {
            send_signed(
                state,
                "POST",
                PIN,
                &json!({ "repo": repo, "base_branch": "main" }).to_string(),
            )
            .await
        }

        #[tokio::test]
        async fn the_pin_is_set_only_by_a_signed_request_for_a_known_project() {
            let (state, ws, _) = host().await;
            let body = json!({ "repo": "guzino/petard" }).to_string();
            let (code, _) = send_raw(&state, raw_request("POST", PIN, &body, &[])).await;
            assert_eq!(code, 401, "unsigned pin");
            let (code, value) = pin(&state, "guzino/petard").await;
            assert_eq!((code, value["reason"].as_str()), (404, Some("not_found")));
            plant_meta(&ws, "https://github.com/guzino/petard");
            for bad in [
                "https://github.com/guzino/petard",
                "guzino",
                "guzino/petard/x",
            ] {
                let (code, value) = pin(&state, bad).await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (400, Some("bad_repo")),
                    "{bad}"
                );
            }
            let (code, value) = send_signed(
                &state,
                "POST",
                PIN,
                &json!({ "repo": "guzino/petard", "base_branch": "a..b" }).to_string(),
            )
            .await;
            assert_eq!((code, value["reason"].as_str()), (400, Some("bad_branch")));
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);

            let (code, value) = pin(&state, "guzino/petard").await;
            assert_eq!(code, 200, "{value}");
            assert_eq!(value["pin"]["repo"], "guzino/petard");
            assert_eq!(value["pin"]["base_branch"], "main");
            assert_eq!(value["pin"]["pinned_by"], "person");
            // The open project's status carries the pin for the Commit dialog.
            {
                let mut st = state.lock().await;
                st.project = Some(crate::tests::project("p1", &ws.join("projects").join("p1")));
                assert_eq!(st.snapshot()["publish_pin"]["repo"], "guzino/petard");
            }
            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn a_near_miss_planted_in_meta_json_refuses_the_pinned_pr() {
            let (state, ws, seen) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);

            // The agent rewrites the record to a near miss; the app would show the pin and
            // warn, and a request naming either is refused.
            plant_meta(&ws, "https://github.com/guzlno/petard");
            for signed in ["guzino/petard", "guzlno/petard"] {
                let (code, value) = send_signed(&state, "POST", PR, &pr_body(signed)).await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (409, Some("repo_unpinned_mismatch")),
                    "{signed}: {value}"
                );
            }
            assert!(seen.lock().unwrap().is_empty());

            // The record agrees with the pin again: the PR goes to the pinned repo, based on
            // the signed branch (the record's `git_branch` is never used).
            plant_meta(&ws, "https://github.com/Guzino/Petard.git");
            let (code, value) = send_signed(&state, "POST", PR, &pr_body("guzino/petard")).await;
            assert_eq!(code, 200, "{value}");
            assert_eq!(value["pr_number"], 161);
            let seen = seen.lock().unwrap().clone();
            let repos = repos_called(&seen);
            assert!(repos.iter().any(|r| r == "guzino/petard"), "{seen:?}");
            assert!(repos.iter().all(|r| r == "guzino/petard"), "{repos:?}");
            assert!(
                seen.iter().any(|r| r.contains("/compare/main...")),
                "{seen:?}"
            );
            assert!(!seen.iter().any(|r| r.contains("evil-branch")), "{seen:?}");
            let _ = std::fs::remove_dir_all(&ws);
        }

        /// #968: the agent removes the folder and the registry entry, so the person's signed
        /// delete is a 404; the pin goes anyway, and a project re-planted under the same id
        /// has none.
        #[tokio::test]
        async fn a_signed_delete_drops_the_pin_even_when_the_project_is_gone() {
            let (state, ws, seen) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            let _ = project_store::sync_registry(&ws, None, None);
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);
            std::fs::remove_dir_all(ws.join("projects").join("p1")).unwrap();
            let _ = std::fs::remove_file(project_store::registry_path(&ws));
            let (code, value) = send_signed(&state, "DELETE", "/projects/p1", "").await;
            assert_eq!(code, 404, "{value}");
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);

            plant_meta(&ws, "https://github.com/guzino/petard");
            let (code, value) = send_signed(&state, "POST", PR, &pr_body("guzino/petard")).await;
            assert_eq!(
                (code, value["reason"].as_str()),
                (409, Some("repo_unpinned")),
                "{value}"
            );
            assert!(seen.lock().unwrap().is_empty());
            let _ = std::fs::remove_dir_all(&ws);
        }

        /// #973: FIFOs the agent plants where petard-host writes. Every write goes through a
        /// fresh temporary file and a rename, so none of them is opened: each route answers,
        /// and `/status` (which takes the host-state lock) answers meanwhile.
        #[cfg(unix)]
        mod planted_fifos {
            use super::*;
            use nix::sys::stat::Mode;
            use std::future::Future;
            use std::path::Path;
            use std::sync::mpsc;
            use std::time::Duration;

            #[derive(Clone, Copy, Debug)]
            enum Plant {
                Fifo,
                SymlinkToFifo,
            }

            fn plant(path: &Path, how: Plant) {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let _ = std::fs::remove_file(path);
                match how {
                    Plant::Fifo => nix::unistd::mkfifo(path, Mode::S_IRWXU).unwrap(),
                    Plant::SymlinkToFifo => {
                        let target = path.with_extension("fifo-target");
                        let _ = std::fs::remove_file(&target);
                        nix::unistd::mkfifo(&target, Mode::S_IRWXU).unwrap();
                        std::os::unix::fs::symlink(&target, path).unwrap();
                    }
                }
            }

            /// Runs `scenario` on its own thread and runtime, and expects the steps it
            /// reports in order, each within 10 s. A write blocked on a FIFO hangs only that
            /// thread; the step it never reached names the failure, which is returned so the
            /// FIFO and symlink cases both report.
            fn expect_steps<F, Fut>(
                label: &str,
                steps: &[&str],
                scenario: F,
            ) -> std::result::Result<(), String>
            where
                F: FnOnce(mpsc::Sender<String>) -> Fut + Send + 'static,
                Fut: Future<Output = ()>,
            {
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(scenario(tx));
                    // A handler still blocked on a FIFO would hold the runtime's drop.
                    rt.shutdown_background();
                });
                for want in steps {
                    match rx.recv_timeout(Duration::from_secs(10)) {
                        Ok(got) if got == *want => {}
                        Ok(got) => return Err(format!("{label}: got `{got}`, want `{want}`")),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            return Err(format!("{label}: `{want}` did not answer within 10 s"))
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(format!("{label}: the scenario failed before `{want}`"))
                        }
                    }
                }
                Ok(())
            }

            fn both_plants(run: impl Fn(Plant) -> std::result::Result<(), String>) {
                let failures: Vec<String> = [Plant::Fifo, Plant::SymlinkToFifo]
                    .into_iter()
                    .filter_map(|how| run(how).err())
                    .collect();
                assert!(failures.is_empty(), "{failures:#?}");
            }

            async fn status(state: &Arc<Mutex<HostState>>) -> u16 {
                send_raw(state, raw_request("GET", "/status", "", &[]))
                    .await
                    .0
            }

            /// `POST /project/close` writes `chat.json`, `meta.json` and `projects.json`
            /// under the host-state lock.
            #[test]
            fn closing_a_project_with_fifos_at_its_temporary_files_answers() {
                both_plants(|how| {
                    let label = format!("{how:?}");
                    expect_steps(&label, &["status 200", "close 200"], move |tx| async move {
                        let (state, ws, _) = host().await;
                        let dir = ws.join("projects").join("p1");
                        plant_meta(&ws, "https://github.com/guzino/petard");
                        let _ = project_store::sync_registry(&ws, None, None);
                        state.lock().await.project = Some(crate::tests::project("p1", &dir));
                        for path in [
                            dir.join(".petard").join("chat.json.tmp"),
                            dir.join(".petard").join("meta.json.tmp"),
                            ws.join(".petard").join("projects.json.tmp"),
                        ] {
                            plant(&path, how);
                        }
                        let s = Arc::clone(&state);
                        let close = tokio::spawn(async move {
                            send_raw(&s, raw_request("POST", "/project/close", "{}", &[])).await
                        });
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let _ = tx.send(format!("status {}", status(&state).await));
                        let (code, value) = close.await.unwrap();
                        assert_eq!(value["closed_project_id"], "p1", "{value}");
                        assert!(dir.join(".petard").join("chat.json").is_file());
                        let _ = tx.send(format!("close {code}"));
                        let _ = std::fs::remove_dir_all(&ws);
                    })
                });
            }

            /// `GET /projects` and a signed delete rewrite `projects.json`.
            #[test]
            fn listing_and_deleting_with_a_fifo_at_the_registry_temporary_file_answer() {
                both_plants(|how| {
                    let label = format!("{how:?}");
                    let steps = ["projects 200", "status 200", "delete 200"];
                    expect_steps(&label, &steps, move |tx| async move {
                        let (state, ws, _) = host().await;
                        plant_meta(&ws, "https://github.com/guzino/petard");
                        plant(&ws.join(".petard").join("projects.json.tmp"), how);
                        let (code, _) =
                            send_raw(&state, raw_request("GET", "/projects", "", &[])).await;
                        let _ = tx.send(format!("projects {code}"));
                        let _ = tx.send(format!("status {}", status(&state).await));
                        let (code, _) = send_signed(&state, "DELETE", "/projects/p1", "").await;
                        let _ = tx.send(format!("delete {code}"));
                        let _ = std::fs::remove_dir_all(&ws);
                    })
                });
            }

            /// A signed publish records the PR in `github_prs.json` after GitHub took it; a
            /// FIFO there, or a symlink to one, is replaced, not opened.
            #[test]
            fn a_publish_with_a_fifo_at_github_prs_json_answers() {
                both_plants(|how| {
                    let label = format!("{how:?}");
                    expect_steps(
                        &label,
                        &["status 200", "publish 200"],
                        move |tx| async move {
                            let (state, ws, _) = host().await;
                            plant_meta(&ws, "https://github.com/guzino/petard");
                            assert_eq!(pin(&state, "guzino/petard").await.0, 200);
                            let record = ws
                                .join("projects")
                                .join("p1")
                                .join(".petard")
                                .join("github_prs.json");
                            plant(&record, how);
                            let s = Arc::clone(&state);
                            let publish = tokio::spawn(async move {
                                send_signed(&s, "POST", PR, &pr_body("guzino/petard")).await
                            });
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            let _ = tx.send(format!("status {}", status(&state).await));
                            let (code, value) = publish.await.unwrap();
                            assert_eq!(value["pr_number"], 161, "{value}");
                            let kind = std::fs::symlink_metadata(&record).unwrap().file_type();
                            assert!(kind.is_file(), "{kind:?}");
                            let text = std::fs::read_to_string(&record).unwrap();
                            assert!(text.contains("161"), "{text}");
                            let _ = tx.send(format!("publish {code}"));
                            let _ = std::fs::remove_dir_all(&ws);
                        },
                    )
                });
            }
        }

        /// #970: a pin racing the person's delete never outlives the project. The pin is held
        /// after its lookup found the project; the delete started then must wait for the pin
        /// (both take the one lock), and drops it after.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_pin_racing_a_delete_never_outlives_the_project() {
            let (state, ws, _) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            let _ = project_store::sync_registry(&ws, None, None);
            let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
            state.lock().await.pin_gate = Some(Arc::clone(&gate));
            let body = json!({ "repo": "guzino/petard", "base_branch": "main" });
            let s1 = Arc::clone(&state);
            let pin = tokio::spawn(async move { crate::handle_github_pin(&s1, "p1", &body).await });
            gate.0.notified().await;
            let s2 = Arc::clone(&state);
            let delete = tokio::spawn(async move { crate::handle_project_delete(&s2, "p1").await });
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert!(
                !delete.is_finished(),
                "the delete ran between the pin's lookup and the pin"
            );
            assert!(ws.join("projects").join("p1").exists());
            gate.1.notify_one();
            let pinned = pin.await.unwrap();
            let deleted = delete.await.unwrap();
            assert_eq!(pinned.0, 200, "{}", pinned.1);
            assert_eq!(deleted.0, 200, "{}", deleted.1);
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);
            let _ = std::fs::remove_dir_all(&ws);
        }

        /// #970: `DELETE /api/projects/:id`, the alias petard-control's proxy would also
        /// reach, is the same signed delete: unsigned it is refused, signed it drops the pin.
        #[tokio::test]
        async fn the_api_alias_delete_is_signed_and_drops_the_pin() {
            let (state, ws, _) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            let _ = project_store::sync_registry(&ws, None, None);
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);
            let (code, _) =
                send_raw(&state, raw_request("DELETE", "/api/projects/p1", "", &[])).await;
            assert_eq!(code, 401, "unsigned alias delete");
            assert!(state.lock().await.repo_pins.get("p1").is_some());
            let (code, value) = send_signed(&state, "DELETE", "/api/projects/p1", "").await;
            assert_eq!(code, 200, "{value}");
            assert_eq!(value["deleted_project_id"].as_str(), Some("p1"));
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);
            assert!(!ws.join("projects").join("p1").exists());
            let _ = std::fs::remove_dir_all(&ws);
        }

        /// #968: a pin names a repository GitHub can hold and a plain, visible-ASCII branch.
        #[tokio::test]
        async fn the_pin_route_refuses_names_github_or_git_would_not_take() {
            let (state, ws, _) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            let long_owner = format!("{}/x", "a".repeat(40));
            let long_repo = format!("x/{}", "r".repeat(101));
            for bad in [
                "guzino/petard.git",
                "guzino/petard.GIT",
                "-/-",
                "-guzino/petard",
                "-x-/petard",
                "guz.ino/petard",
                "guzino/.",
                "guzino/..",
                "guzino/pet ard",
                long_owner.as_str(),
                long_repo.as_str(),
            ] {
                let (code, value) = pin(&state, bad).await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (400, Some("bad_repo")),
                    "{bad}: {value}"
                );
            }
            for bad in [
                "HEAD",
                "refs/heads/main",
                "x\u{200b}",
                "ma\u{ef}n",
                "a..b",
                "main#x",
            ] {
                let (code, value) = send_signed(
                    &state,
                    "POST",
                    PIN,
                    &json!({ "repo": "guzino/petard", "base_branch": bad }).to_string(),
                )
                .await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (400, Some("bad_branch")),
                    "{bad:?}: {value}"
                );
            }
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);
            // A legacy owner ending in `-` (#970) is taken; a leading `-` never is.
            for good in [
                "guzino/petard",
                "a_b/x.y-z",
                "x9/.github",
                "Guzino/Petard",
                "guzino-/petard",
                "x-/y",
            ] {
                let (code, value) = pin(&state, good).await;
                assert_eq!(code, 200, "{good}: {value}");
            }
            let (code, value) = send_signed(
                &state,
                "POST",
                PIN,
                &json!({ "repo": "guzino/petard", "base_branch": "release/2.x" }).to_string(),
            )
            .await;
            assert_eq!(code, 200, "{value}");
            // A clone pins only what the pin route would take.
            assert_eq!(
                clone_pin(true, "https://github.com/guzino/petard", Some("HEAD"))
                    .map(|p| p.base_branch),
                Some(None)
            );
            assert_eq!(clone_pin(true, "https://github.com/-/-", None), None);
            let _ = std::fs::remove_dir_all(&ws);
        }

        /// #970: a clone URL's `.git` is dropped whatever its case, so `.GIT` pins the
        /// repository rather than nothing; the pin route itself still wants the bare name.
        #[test]
        fn a_clone_url_ending_in_any_case_of_git_pins_the_repository() {
            for url in [
                "https://github.com/guzino/petard.GIT",
                "https://github.com/guzino/petard.Git",
                "https://github.com/guzino/petard.git",
                "git@github.com:guzino/petard.GIT",
                "ssh://git@github.com/guzino/petard.gIt/",
            ] {
                assert_eq!(
                    clone_pin(true, url, None).map(|p| p.repo),
                    Some("guzino/petard".to_string()),
                    "{url}"
                );
            }
            assert_eq!(
                clone_pin(true, "https://github.com/guzino-/petard.GIT", None).map(|p| p.repo),
                Some("guzino-/petard".to_string())
            );
            // Only one suffix goes: `x.git.GIT` leaves `x.git`, which no pin takes.
            assert_eq!(
                clone_pin(true, "https://github.com/guzino/petard.git.GIT", None),
                None
            );
            assert_eq!(
                clone_pin(true, "https://github.com/guzino/.GIT", None),
                None
            );
        }

        #[tokio::test]
        async fn a_project_without_a_pin_is_refused() {
            let (state, ws, seen) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            for path in [PR, "/projects/p1/github/commit"] {
                let (code, value) =
                    send_signed(&state, "POST", path, &pr_body("guzino/petard")).await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (409, Some("repo_unpinned")),
                    "{path}: {value}"
                );
            }
            assert!(seen.lock().unwrap().is_empty());
            // Deleting the project drops its pin.
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);
            let (code, _) = send_signed(&state, "DELETE", "/projects/p1", "").await;
            assert_eq!(code, 200);
            assert_eq!(state.lock().await.repo_pins.get("p1"), None);
            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn a_planted_projects_json_record_neither_redirects_nor_chooses_the_folder() {
            let (state, ws, seen) = host().await;
            let elsewhere = ws.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            plant_registry(&ws, "https://github.com/guzino/petard", &elsewhere);
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);

            plant_registry(&ws, "https://github.com/evil/other", &elsewhere);
            for path in [PR, "/projects/p1/github/commit"] {
                let (code, value) =
                    send_signed(&state, "POST", path, &pr_body("guzino/petard")).await;
                assert_eq!(
                    (code, value["reason"].as_str()),
                    (409, Some("repo_unpinned_mismatch")),
                    "{path}: {value}"
                );
            }
            assert!(seen.lock().unwrap().is_empty());

            // Agreeing again: it publishes, and writes nothing into the record's folder.
            plant_registry(&ws, "https://github.com/guzino/petard", &elsewhere);
            let (code, value) = send_signed(&state, "POST", PR, &pr_body("guzino/petard")).await;
            assert_eq!(code, 200, "{value}");
            assert!(
                !elsewhere.join(".petard").exists(),
                "remember_pr must not follow the record's workspace_path"
            );
            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn unsigned_unbound_or_replayed_requests_are_refused() {
            let (state, ws, seen) = host().await;
            plant_meta(&ws, "https://github.com/guzino/petard");
            assert_eq!(pin(&state, "guzino/petard").await.0, 200);
            // The agent controls the record and names its own repository everywhere.
            plant_meta(&ws, "https://github.com/evil/other");

            // Unsigned.
            let body = pr_body("evil/other");
            let (code, _) = send_raw(&state, raw_request("POST", PR, &body, &[])).await;
            assert_eq!(code, 401);

            // A signature over another repository, replayed with the agent's repository.
            let signed = pr_body("guzino/petard");
            let h = human_sig::sign(
                &human_sig::test_keys::human(),
                "POST",
                PR,
                signed.as_bytes(),
                human_sig::now_secs(),
            );
            let headers = h.pairs().to_vec();
            let (code, value) = send_raw(&state, raw_request("POST", PR, &body, &headers)).await;
            assert_eq!(code, 401, "{value}");
            // An unsigned pin of the agent's repository.
            let pin_body = json!({ "repo": "evil/other" }).to_string();
            let (code, _) = send_raw(&state, raw_request("POST", PIN, &pin_body, &[])).await;
            assert_eq!(code, 401);
            assert_eq!(
                state.lock().await.repo_pins.get("p1").map(|p| p.repo),
                Some("guzino/petard".into())
            );
            // The original body sent again is a replay or a mismatch: never a publish.
            let (code, value) = send_raw(&state, raw_request("POST", PR, &signed, &headers)).await;
            assert!(matches!(code, 401 | 409), "{code} {value}");

            // Signed, but naming no destination: refused.
            let mut bare: Value = serde_json::from_str(&pr_body("")).unwrap();
            bare.as_object_mut().unwrap().remove("repo");
            let (code, value) = send_signed(&state, "POST", PR, &bare.to_string()).await;
            assert_eq!(
                (code, value["reason"].as_str()),
                (409, Some("repo_unsigned")),
                "{value}"
            );

            assert!(
                seen.lock().unwrap().is_empty(),
                "{:?}",
                seen.lock().unwrap()
            );
            let _ = std::fs::remove_dir_all(&ws);
        }
    }
}
