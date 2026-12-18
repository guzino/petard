// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fetch from the Petard app (#1031): the person updates a project's `origin/*` from a
//! repository that needs their GitHub read token, which the agent's terminal never holds
//! (#979, #1014).
//!
//! The signed `POST /projects/:id/fetch` (a human-only route, no MCP tool) runs two steps:
//!
//! 1. **Credentialed, into a private mirror.** petard-host fetches the URL the person
//!    signed into a new bare repository in a fresh private [`CleanGit`] home: no global or
//!    system config, https only, no `url.*` rewrite, no redirect followed, objects checked
//!    by `fsck` as they arrive, a size and time cap, and the read token through a
//!    [`ScopedCredential`] for the URL's host only. No file of the project is read by
//!    this git, so nothing the agent wrote to the project's `.git/config` (`insteadOf`,
//!    `uploadpack`, `fsmonitor`, hooks, filters), `HOME` or `/tmp` reaches it. The
//!    credential is dropped as soon as the fetch ends.
//! 2. **No git in the project, no credential.** The mirror packs exactly the objects its
//!    branches reach, and petard-host copies that pack into the project's
//!    `.git/objects/pack` and writes `refs/remotes/origin/<branch>` itself (dropping
//!    branches the remote no longer has). It writes nothing else: no `HEAD`, branch, tag,
//!    index or working-tree file. Every directory on the way must be a real directory,
//!    not a link.
//!
//! The mirror is new for each fetch and removed after it, so there is nothing left for the
//! agent to plant into between fetches.

use crate::mount::{CleanGit, CloneAuth, ScopedCredential};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// What a fetch may take: the mirror's size on disk and the time the remote has.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: u64,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 4 << 30,
            timeout: Duration::from_secs(15 * 60),
        }
    }
}

/// A fetch that did not happen, with the HTTP status and reason the route answers.
#[derive(Debug)]
pub struct FetchError {
    pub status: u16,
    pub reason: &'static str,
    pub message: String,
}

impl FetchError {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({ "ok": false, "reason": self.reason, "error": self.message })
    }
}

/// `POST /projects/:id/fetch` and its `/api` alias: the project id.
pub fn route_fetch(method: &str, path: &str) -> Option<String> {
    if method != "POST" {
        return None;
    }
    let rest = path
        .strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))?;
    let id = rest.strip_suffix("/fetch")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

/// The project's `.git` and the directories the fetch writes in, each checked to be a real
/// directory: a link (to the host's own files, or another repository) is refused.
struct ProjectGit {
    git_dir: PathBuf,
}

fn real_dir(path: &Path) -> Result<(), FetchError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(FetchError::new(
            409,
            "not_a_plain_repository",
            format!(
                "{} is a link; Fetch writes only into plain directories",
                shown(path)
            ),
        )),
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(FetchError::new(
            409,
            "not_a_plain_repository",
            format!("{} is not a directory", shown(path)),
        )),
        Err(e) => Err(FetchError::new(
            409,
            "not_a_plain_repository",
            format!("{}: {e}", shown(path)),
        )),
    }
}

/// The path from `.git` on, for messages.
fn shown(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    match text.find("/.git") {
        Some(i) => text[i + 1..].to_string(),
        None => text,
    }
}

/// `dir` exists as a real directory: made if missing, refused if it is a link or a file.
fn ensure_dir(dir: &Path) -> Result<(), FetchError> {
    match fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => real_dir(dir),
        Err(e) => Err(FetchError::new(
            500,
            "write_failed",
            format!("create {}: {e}", shown(dir)),
        )),
    }
}

fn check_project(root: &Path) -> Result<ProjectGit, FetchError> {
    let git_dir = root.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Ok(m) if m.is_file() => {
            return Err(FetchError::new(
                409,
                "not_a_plain_repository",
                "the project's .git is a file (a linked worktree or submodule); Fetch needs \
                 the repository's own .git directory",
            ))
        }
        Err(_) => {
            return Err(FetchError::new(
                409,
                "not_a_repository",
                "the project is not a git repository",
            ))
        }
        _ => {}
    }
    for dir in [
        git_dir.clone(),
        git_dir.join("objects"),
        git_dir.join("objects/pack"),
        git_dir.join("refs"),
    ] {
        real_dir(&dir)?;
    }
    // Checked before anything is fetched, so a link here never leaves the refs half written.
    for dir in [
        git_dir.join("refs/remotes"),
        git_dir.join("refs/remotes/origin"),
    ] {
        if fs::symlink_metadata(&dir).is_ok() {
            real_dir(&dir)?;
        }
    }
    if git_dir.join("reftable").exists() {
        return Err(FetchError::new(
            409,
            "unsupported_repository",
            "the project keeps its refs in a reftable, which Fetch does not write",
        ));
    }
    // A SHA-256 repository cannot take the SHA-1 objects GitHub serves.
    let config = fs::read_to_string(git_dir.join("config")).unwrap_or_default();
    if config
        .lines()
        .map(|l| {
            l.split_whitespace()
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .any(|l| l.starts_with("objectformat=") && !l.ends_with("=sha1"))
    {
        return Err(FetchError::new(
            409,
            "unsupported_repository",
            "the project is not a SHA-1 repository",
        ));
    }
    Ok(ProjectGit { git_dir })
}

/// A branch name as git stores it under `refs/heads/`: plain components only, so the
/// file it becomes stays under `refs/remotes/origin/`.
fn branch_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && name != "HEAD"
        && name.split('/').all(|c| {
            !c.is_empty()
                && !c.starts_with('.')
                && !c.ends_with(".lock")
                && c.chars().all(|ch| {
                    !ch.is_control()
                        && !matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
                })
        })
        && !name.contains("..")
        && !name.contains("@{")
}

fn hex_ok(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn random_hex() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Bytes under `dir`, links not followed.
fn du(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// The URL's scheme and `host[:port]`, for the scoped credential.
fn scheme_and_host(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    (!host.is_empty()).then_some((scheme, host))
}

/// One git run in the clean home: no stdin, output kept (scrubbed of `secret`).
async fn run_git(
    clean: &CleanGit,
    args: &[String],
    stdin: Option<String>,
) -> Result<std::process::Output> {
    let mut cmd = clean.command();
    cmd.args(args)
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("spawn git (is git installed?)")?;
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().context("git stdin")?;
        tokio::io::AsyncWriteExt::write_all(&mut pipe, input.as_bytes()).await?;
        drop(pipe);
    }
    let out = tokio::time::timeout(Duration::from_secs(15 * 60), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("git timed out"))??;
    Ok(out)
}

fn tail(stderr: &[u8], secret: Option<&str>) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(6);
    crate::mount::strip_secret(&lines[start..].join("; "), secret)
}

/// The fetch: `url` into a private mirror with `auth` (step 1), then the branches into the
/// project's `refs/remotes/origin/*` with no git run in the project (step 2).
pub async fn fetch(
    url: &str,
    auth: Option<&CloneAuth>,
    project_root: &Path,
    limits: Limits,
) -> Result<Value, FetchError> {
    let project = check_project(project_root)?;
    let failed = |e: anyhow::Error| FetchError::new(500, "fetch_failed", format!("{e:#}"));
    let clean = CleanGit::new().map_err(failed)?;
    let home = clean.home().to_path_buf();
    // A name the agent cannot know in advance, in a directory made fresh for this fetch.
    let mirror = home.join(format!("mirror-{}.git", random_hex()));
    let mirror_text = mirror
        .to_str()
        .ok_or_else(|| FetchError::new(500, "fetch_failed", "non-UTF-8 temporary path"))?
        .to_string();

    // Tests fetch from a local path or a local http server; the route takes https only.
    let local = cfg!(test) && Path::new(url).is_absolute();
    let mut base = clean.config_args(local);
    #[cfg(test)]
    if url.starts_with("http://127.0.0.1:") {
        base.extend(["-c".to_string(), "protocol.http.allow=always".to_string()]);
    }
    base.extend(
        [
            "gc.auto=0",
            "maintenance.auto=false",
            "http.followRedirects=false",
            "transfer.fsckObjects=true",
            "core.askPass=",
            "credential.interactive=false",
        ]
        .into_iter()
        .flat_map(|kv| ["-c".to_string(), kv.to_string()]),
    );

    let mut init = base.clone();
    init.extend([
        "init".into(),
        "--bare".into(),
        "-q".into(),
        "--template=".into(),
        mirror_text.clone(),
    ]);
    let out = run_git(&clean, &init, None).await.map_err(failed)?;
    if !out.status.success() {
        return Err(FetchError::new(
            500,
            "fetch_failed",
            format!("git init: {}", tail(&out.stderr, None)),
        ));
    }

    // Step 1: the only git run that may get the token. The scoped helper goes last, after
    // every other `-c`, and answers for the URL's own host only.
    let secret = auth.map(|a| a.token.as_str());
    let credential = match (auth, scheme_and_host(url)) {
        (Some(a), Some((scheme, host))) => {
            Some(ScopedCredential::start(a, scheme, &[host]).map_err(failed)?)
        }
        _ => None,
    };
    let mut args = base.clone();
    args.extend(
        credential
            .as_ref()
            .map(ScopedCredential::config_args)
            .unwrap_or_default(),
    );
    args.extend([
        format!("--git-dir={mirror_text}"),
        "fetch".into(),
        "--no-tags".into(),
        "--no-write-fetch-head".into(),
        "--no-auto-gc".into(),
        "--no-recurse-submodules".into(),
        "--".into(),
        url.to_string(),
        "+refs/heads/*:refs/heads/*".into(),
    ]);
    let fetched = fetch_capped(&clean, &args, &mirror, limits).await;
    drop(credential);
    match fetched {
        Ok(()) => {}
        Err(Capped::Failed(stderr)) => {
            return Err(FetchError::new(
                502,
                "fetch_failed",
                format!("git fetch failed: {}", tail(&stderr, secret)),
            ))
        }
        Err(Capped::TooLarge) => {
            return Err(FetchError::new(
                413,
                "too_large",
                format!(
                    "the repository is larger than {} MiB; nothing was written to the project",
                    limits.max_bytes >> 20
                ),
            ))
        }
        Err(Capped::TimedOut) => {
            return Err(FetchError::new(
                504,
                "timed_out",
                format!(
                    "the fetch took longer than {}s; nothing was written to the project",
                    limits.timeout.as_secs()
                ),
            ))
        }
        Err(Capped::Other(e)) => return Err(failed(e)),
    }

    // The branches the mirror now has, as git checked them.
    let mut list = base.clone();
    list.extend([
        format!("--git-dir={mirror_text}"),
        "for-each-ref".into(),
        "--format=%(objectname) %(refname)".into(),
        "refs/heads/".into(),
    ]);
    let out = run_git(&clean, &list, None).await.map_err(failed)?;
    if !out.status.success() {
        return Err(FetchError::new(
            500,
            "fetch_failed",
            format!("git for-each-ref: {}", tail(&out.stderr, None)),
        ));
    }
    let mut branches: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        let Some(branch) = name.strip_prefix("refs/heads/") else {
            continue;
        };
        if !hex_ok(sha) || !branch_ok(branch) {
            return Err(FetchError::new(
                502,
                "fetch_failed",
                format!("the remote sent a branch Fetch does not write: {name:?}"),
            ));
        }
        branches.push((branch.to_string(), sha.to_string()));
    }

    // Exactly the objects those branches reach, as one pack.
    let pack = if branches.is_empty() {
        None
    } else {
        let out_dir = home.join("pack-out");
        fs::create_dir(&out_dir)
            .map_err(|e| FetchError::new(500, "fetch_failed", e.to_string()))?;
        let base_name = out_dir.join("p");
        let mut pack_args = base.clone();
        pack_args.extend([
            format!("--git-dir={mirror_text}"),
            "pack-objects".into(),
            "--revs".into(),
            "-q".into(),
            base_name.to_string_lossy().to_string(),
        ]);
        let input: String = branches.iter().map(|(_, sha)| format!("{sha}\n")).collect();
        let out = run_git(&clean, &pack_args, Some(input))
            .await
            .map_err(failed)?;
        let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || !hex_ok(&hash) {
            return Err(FetchError::new(
                500,
                "fetch_failed",
                format!("git pack-objects: {}", tail(&out.stderr, None)),
            ));
        }
        let made = out_dir.join(format!("p-{hash}.pack"));
        let size = fs::metadata(&made).map(|m| m.len()).unwrap_or(u64::MAX);
        if size > limits.max_bytes {
            return Err(FetchError::new(
                413,
                "too_large",
                format!(
                    "the repository is larger than {} MiB; nothing was written to the project",
                    limits.max_bytes >> 20
                ),
            ));
        }
        let idx = out_dir.join(format!("p-{hash}.idx"));
        Some((hash, made, idx))
    };

    // Step 2: no git and no credential from here on; only files under `.git` are written.
    if let Some((hash, pack_file, idx_file)) = &pack {
        install_pack(&project.git_dir, hash, pack_file, idx_file)?;
    }
    let report = write_remote_refs(&project.git_dir, &branches)?;
    drop(clean);
    Ok(json!({
        "ok": true,
        "url": url,
        "branches": branches.len(),
        "updated": report.updated,
        "removed": report.removed,
        "unchanged": report.unchanged,
    }))
}

enum Capped {
    Failed(Vec<u8>),
    TooLarge,
    TimedOut,
    Other(anyhow::Error),
}

/// Runs the credentialed fetch, killed if the mirror grows past the cap or the time runs
/// out. Its stderr is read as it comes, so a chatty remote cannot stall it.
async fn fetch_capped(
    clean: &CleanGit,
    args: &[String],
    mirror: &Path,
    limits: Limits,
) -> std::result::Result<(), Capped> {
    let mut cmd = clean.command();
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Capped::Other(anyhow!("spawn git (is git installed?): {e}")))?;
    let mut stderr = child.stderr.take();
    let read_err = async move {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr.as_mut() {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 64 * 1024 {
                            buf.drain(..buf.len() - 64 * 1024);
                        }
                    }
                }
            }
        }
        buf
    };
    let reader = tokio::spawn(read_err);
    let deadline = tokio::time::Instant::now() + limits.timeout;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let outcome = loop {
        tokio::select! {
            status = child.wait() => break match status {
                Ok(s) if s.success() => Ok(()),
                Ok(_) => Err(Capped::Failed(Vec::new())),
                Err(e) => Err(Capped::Other(anyhow!("wait git: {e}"))),
            },
            _ = tokio::time::sleep_until(deadline) => break Err(Capped::TimedOut),
            _ = tick.tick() => {
                if du(mirror) > limits.max_bytes {
                    break Err(Capped::TooLarge);
                }
            }
        }
    };
    if outcome.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let stderr = reader.await.unwrap_or_default();
    match outcome {
        Err(Capped::Failed(_)) => Err(Capped::Failed(stderr)),
        Ok(()) if du(mirror) > limits.max_bytes => Err(Capped::TooLarge),
        other => other,
    }
}

/// Copies `pack` and `idx` into the project's pack directory under new names, then
/// renames them in, the index last (git uses a pack once its index is there). A rename
/// replaces a link at the final name rather than writing through it.
fn install_pack(git_dir: &Path, hash: &str, pack: &Path, idx: &Path) -> Result<(), FetchError> {
    let dir = git_dir.join("objects/pack");
    real_dir(&dir)?;
    let final_pack = dir.join(format!("pack-{hash}.pack"));
    let final_idx = dir.join(format!("pack-{hash}.idx"));
    let write_err = |what: &Path, e: io::Error| {
        FetchError::new(500, "write_failed", format!("{}: {e}", shown(what)))
    };
    let tag = random_hex();
    let tmp_pack = dir.join(format!("tmp_petard_{tag}.pack"));
    let tmp_idx = dir.join(format!("tmp_petard_{tag}.idx"));
    let copy = |from: &Path, to: &Path| -> Result<(), FetchError> {
        let mut src = fs::File::open(from).map_err(|e| write_err(from, e))?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o444);
        }
        let mut dst = options.open(to).map_err(|e| write_err(to, e))?;
        io::copy(&mut src, &mut dst).map_err(|e| write_err(to, e))?;
        dst.flush().map_err(|e| write_err(to, e))?;
        dst.sync_all().map_err(|e| write_err(to, e))?;
        Ok(())
    };
    let result = copy(pack, &tmp_pack)
        .and_then(|()| copy(idx, &tmp_idx))
        .and_then(|()| fs::rename(&tmp_pack, &final_pack).map_err(|e| write_err(&final_pack, e)))
        .and_then(|()| fs::rename(&tmp_idx, &final_idx).map_err(|e| write_err(&final_idx, e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp_pack);
        let _ = fs::remove_file(&tmp_idx);
    }
    result
}

struct RefReport {
    updated: Vec<Value>,
    removed: Vec<String>,
    unchanged: usize,
}

/// The project's `refs/remotes/origin/*` values: loose files (links not followed) over
/// `packed-refs` lines. `HEAD` (a symbolic ref) is left out: Fetch never writes it.
fn current_origin_refs(git_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let mut refs = std::collections::BTreeMap::new();
    if let Ok(text) = fs::read_to_string(git_dir.join("packed-refs")) {
        for line in text.lines() {
            if let Some((sha, name)) = line.split_once(' ') {
                if let Some(branch) = name.strip_prefix("refs/remotes/origin/") {
                    refs.insert(branch.to_string(), sha.to_string());
                }
            }
        }
    }
    let root = git_dir.join("refs/remotes/origin");
    let mut stack = vec![(root.clone(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let full = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push((entry.path(), full)),
                Ok(t) if !name.ends_with(".lock") && full != "HEAD" => {
                    let value = if t.is_file() {
                        fs::read_to_string(entry.path())
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    refs.insert(full, value);
                }
                _ => {}
            }
        }
    }
    refs
}

/// Every directory between `origin` and `branch`'s file is a real directory.
fn parents_real(origin: &Path, branch: &str) -> bool {
    let parts: Vec<&str> = branch.split('/').collect();
    let mut dir = origin.to_path_buf();
    parts[..parts.len().saturating_sub(1)].iter().all(|part| {
        dir = dir.join(part);
        fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
    })
}

fn lock_busy(path: &Path) -> FetchError {
    FetchError::new(
        409,
        "busy",
        format!(
            "{} exists: a git command in the project is updating refs; try again when it ends",
            shown(path)
        ),
    )
}

/// Writes `path` through `<path>.lock`, made new and renamed over it, so a link at `path`
/// is replaced, never followed.
fn write_locked(path: &Path, bytes: &[u8]) -> Result<(), FetchError> {
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(lock_busy(&lock)),
        Err(e) => {
            return Err(FetchError::new(
                500,
                "write_failed",
                format!("{}: {e}", shown(&lock)),
            ))
        }
    };
    let done = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&lock, path));
    if let Err(e) = done {
        let _ = fs::remove_file(&lock);
        return Err(FetchError::new(
            500,
            "write_failed",
            format!("{}: {e}", shown(path)),
        ));
    }
    Ok(())
}

/// Sets `refs/remotes/origin/*` to exactly `branches`: entries for it leave
/// `packed-refs`, branches the remote dropped are deleted, and each branch is a loose ref.
fn write_remote_refs(
    git_dir: &Path,
    branches: &[(String, String)],
) -> Result<RefReport, FetchError> {
    let old = current_origin_refs(git_dir);
    let new: std::collections::BTreeMap<&str, &str> = branches
        .iter()
        .map(|(b, s)| (b.as_str(), s.as_str()))
        .collect();

    let remotes = git_dir.join("refs/remotes");
    ensure_dir(&remotes)?;
    let origin = remotes.join("origin");
    ensure_dir(&origin)?;

    let packed_path = git_dir.join("packed-refs");
    let packed_lock = git_dir.join("packed-refs.lock");
    if packed_lock.exists() {
        return Err(lock_busy(&packed_lock));
    }
    if let Ok(text) = fs::read_to_string(&packed_path) {
        let mut kept = String::with_capacity(text.len());
        let mut dropped = false;
        let mut skipping = false;
        for line in text.lines() {
            if line.starts_with('^') {
                if !skipping {
                    kept.push_str(line);
                    kept.push('\n');
                }
                continue;
            }
            skipping = line
                .split_once(' ')
                .is_some_and(|(_, name)| name.starts_with("refs/remotes/origin/"));
            if skipping {
                dropped = true;
            } else {
                kept.push_str(line);
                kept.push('\n');
            }
        }
        if dropped {
            if fs::symlink_metadata(&packed_path).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(FetchError::new(
                    409,
                    "not_a_plain_repository",
                    ".git/packed-refs is a link",
                ));
            }
            write_locked(&packed_path, kept.as_bytes())?;
        }
    }

    let mut removed = Vec::new();
    for branch in old.keys() {
        if new.contains_key(branch.as_str()) {
            continue;
        }
        let path = origin.join(branch);
        // Only through real directories: a link on the way is the agent's, not a ref.
        if parents_real(&origin, branch) && fs::symlink_metadata(&path).is_ok() {
            fs::remove_file(&path).map_err(|e| {
                FetchError::new(500, "write_failed", format!("{}: {e}", shown(&path)))
            })?;
        }
        // Drop the directories it leaves empty, up to `origin`.
        let mut dir = path.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == origin || fs::remove_dir(&d).is_err() {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
        removed.push(branch.clone());
    }

    let mut updated = Vec::new();
    let mut unchanged = 0;
    for (branch, sha) in &new {
        let path = origin.join(branch);
        let mut dir = origin.clone();
        let parts: Vec<&str> = branch.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            dir = dir.join(part);
            ensure_dir(&dir)?;
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            return Err(FetchError::new(
                409,
                "not_a_plain_repository",
                format!("{} is a directory", shown(&path)),
            ));
        }
        let before = old.get(*branch).cloned();
        let loose_same = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            && fs::read_to_string(&path).is_ok_and(|s| s.trim() == *sha);
        if loose_same {
            unchanged += 1;
            continue;
        }
        write_locked(&path, format!("{sha}\n").as_bytes())?;
        if before.as_deref() == Some(*sha) {
            unchanged += 1;
        } else {
            updated.push(json!({
                "ref": format!("refs/remotes/origin/{branch}"),
                "old": before,
                "new": sha,
            }));
        }
    }
    Ok(RefReport {
        updated,
        removed,
        unchanged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_is_the_projects_fetch_only() {
        assert_eq!(
            route_fetch("POST", "/projects/p1/fetch").as_deref(),
            Some("p1")
        );
        assert_eq!(
            route_fetch("POST", "/api/projects/p1/fetch").as_deref(),
            Some("p1")
        );
        assert_eq!(route_fetch("GET", "/projects/p1/fetch"), None);
        assert_eq!(route_fetch("POST", "/projects//fetch"), None);
        assert_eq!(route_fetch("POST", "/projects/a/b/fetch"), None);
        assert_eq!(route_fetch("POST", "/projects/p1/fetched"), None);
    }

    #[test]
    fn branch_names_stay_under_origin() {
        for good in ["main", "feature/x", "release-1.2", "a/b/c"] {
            assert!(branch_ok(good), "{good}");
        }
        for bad in [
            "",
            "HEAD",
            "../config",
            "a/../b",
            "a//b",
            ".hidden",
            "a/.b",
            "x.lock",
            "a b",
            "a\\b",
            "a:b",
            "a\nb",
            "/a",
            "a/",
            "x@{1}",
        ] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn scheme_and_host_ignore_user_info_and_path() {
        assert_eq!(
            scheme_and_host("https://github.com/o/r"),
            Some(("https", "github.com"))
        );
        assert_eq!(
            scheme_and_host("http://127.0.0.1:8080/r.git"),
            Some(("http", "127.0.0.1:8080"))
        );
        assert_eq!(scheme_and_host("/abs/path"), None);
    }
}

/// #1031: the person's Fetch against a local smart-HTTP server (`git http-backend`) that
/// wants the read token, as GitHub does.
#[cfg(all(test, unix))]
mod fetch_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    /// Each request: its first line and its Authorization header.
    type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

    fn have_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn scratch(label: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("petard-fetch-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn basic(user: &str, token: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let raw = format!("{user}:{token}").into_bytes();
        let mut out = String::new();
        for chunk in raw.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        format!("Basic {out}")
    }

    enum Mode {
        /// Serve `root` over smart HTTP; with `Some`, only to that Authorization.
        Serve(PathBuf, Option<String>),
        /// Answer every request with a redirect to this base URL.
        Redirect(String),
    }

    fn server(mode: Mode) -> (u16, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::default();
        let log = Arc::clone(&seen);
        let mode = Arc::new(mode);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(c) = conn else { continue };
                let log = Arc::clone(&log);
                let mode = Arc::clone(&mode);
                std::thread::spawn(move || serve_one(c, &mode, &log));
            }
        });
        (port, seen)
    }

    fn serve_one(mut c: std::net::TcpStream, mode: &Mode, log: &Seen) {
        let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            match c.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let first = lines.next().unwrap_or("").to_string();
        let mut headers = std::collections::HashMap::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let auth = headers.get("authorization").cloned();
        log.lock().unwrap().push((first.clone(), auth.clone()));
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = buf[head_end..].to_vec();
        while body.len() < len {
            match c.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        let mut parts = first.split(' ');
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let (root, want) = match mode {
            Mode::Redirect(to) => {
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}{target}\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
                return;
            }
            Mode::Serve(root, want) => (root, want),
        };
        if want.is_some() && auth.as_ref() != want.as_ref() {
            let _ = c.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let mut cmd = std::process::Command::new("git");
        cmd.arg("http-backend")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", &method)
            .env("REMOTE_ADDR", "127.0.0.1")
            .env("CONTENT_LENGTH", len.to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (h, var) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "GIT_PROTOCOL"),
        ] {
            if let Some(v) = headers.get(h) {
                cmd.env(var, v);
            }
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let feed = std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
        });
        let out = child.wait_with_output().unwrap();
        let _ = feed.join();
        let raw = out.stdout;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| (i, 4))
            .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
        let (cgi_head, cgi_body) = match split {
            Some((i, n)) => (
                String::from_utf8_lossy(&raw[..i]).to_string(),
                &raw[i + n..],
            ),
            None => (String::new(), &raw[..]),
        };
        let mut status = "200 OK".to_string();
        let mut out_head = String::new();
        for l in cgi_head.lines() {
            if let Some(s) = l.strip_prefix("Status:") {
                status = s.trim().to_string();
            } else if !l.trim().is_empty() {
                out_head.push_str(l.trim());
                out_head.push_str("\r\n");
            }
        }
        let _ = c.write_all(
            format!(
                "HTTP/1.1 {status}\r\n{out_head}Content-Length: {}\r\nConnection: close\r\n\r\n",
                cgi_body.len()
            )
            .as_bytes(),
        );
        let _ = c.write_all(cgi_body);
    }

    struct Fixture {
        base: PathBuf,
        /// The served bare repository (`<base>/srv/r.git`).
        remote: PathBuf,
        /// The person's project, cloned from `remote` before it moved on.
        project: PathBuf,
        token: String,
    }

    /// A remote with `main`, `feature/x` and `old`; a project cloned from it; then the
    /// remote moves `main`, adds `feature/y` and drops `old`.
    fn fixture(label: &str) -> Fixture {
        let base = scratch(label);
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("a.txt"), "one\n").unwrap();
        git(&work, &["add", "a.txt"]);
        git(&work, &["commit", "-q", "-m", "one"]);
        git(&work, &["branch", "feature/x"]);
        git(&work, &["branch", "old"]);
        let srv = base.join("srv");
        fs::create_dir_all(&srv).unwrap();
        let remote = srv.join("r.git");
        git(
            &base,
            &[
                "clone",
                "-q",
                "--bare",
                &work.to_string_lossy(),
                &remote.to_string_lossy(),
            ],
        );
        let project = base.join("project");
        git(
            &base,
            &[
                "clone",
                "-q",
                &remote.to_string_lossy(),
                &project.to_string_lossy(),
            ],
        );
        // The remote moves on.
        fs::write(work.join("a.txt"), "two\n").unwrap();
        git(&work, &["commit", "-q", "-am", "two"]);
        git(&work, &["branch", "feature/y"]);
        git(&work, &["remote", "add", "r", &remote.to_string_lossy()]);
        git(&work, &["push", "-q", "-f", "r", "main", "feature/y"]);
        git(&work, &["push", "-q", "r", "--delete", "old"]);
        Fixture {
            base,
            remote,
            project,
            token: format!("github_pat_{}{}", "11FETCH0", "k".repeat(60)),
        }
    }

    fn auth(token: &str) -> CloneAuth {
        CloneAuth {
            username: "x-access-token".into(),
            token: token.to_string(),
        }
    }

    fn remote_heads(remote: &Path) -> Vec<String> {
        git(
            remote,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname:lstrip=2)",
                "refs/heads/",
            ],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn origin_refs(project: &Path) -> Vec<String> {
        git(
            project,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname:lstrip=3)",
                "refs/remotes/origin/",
            ],
        )
        .lines()
        .filter(|l| !l.ends_with(" HEAD"))
        .map(str::to_string)
        .collect()
    }

    /// What a Fetch must not change: HEAD, local branches, tags, the index and the files.
    fn untouched(project: &Path) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            fs::read_to_string(project.join(".git/HEAD")).unwrap(),
            git(project, &["for-each-ref", "refs/heads/", "refs/tags/"]),
            git(project, &["status", "--porcelain", "--untracked-files=all"]),
            fs::read_to_string(project.join("a.txt")).unwrap(),
            git(project, &["ls-files", "-s"]),
        )
    }

    /// Files under `dir` that hold `needle` (links not followed).
    fn files_with(dir: &Path, needle: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    Ok(t) if t.is_file() => {
                        if fs::read(e.path())
                            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
                        {
                            found.push(e.path().display().to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        found
    }

    #[tokio::test]
    async fn the_fetched_refs_match_the_remote_and_nothing_else_moves() {
        if !have_git() {
            return;
        }
        let f = fixture("match");
        // Packed refs too: the dropped `old` must leave `packed-refs`.
        git(&f.project, &["pack-refs", "--all"]);
        let before = untouched(&f.project);
        let (port, seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let out = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        assert_eq!(out["removed"], json!(["old"]), "{out}");
        assert_eq!(
            untouched(&f.project),
            before,
            "HEAD, branches, index or files moved"
        );
        // The new objects are there and the repository is sound.
        git(
            &f.project,
            &["fsck", "--no-progress", "--connectivity-only"],
        );
        assert_eq!(git(&f.project, &["show", "origin/main:a.txt"]), "two\n");
        // The token went to the remote, and nowhere in the project or temp dir.
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, a)| a.as_deref() == Some(basic("x-access-token", &f.token).as_str())));
        assert_eq!(files_with(&f.project, &f.token), Vec::<String>::new());
        let tmp_hits: Vec<String> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("petard-cred-") || n.starts_with("petard-git-home-")
            })
            .flat_map(|e| files_with(&e.path(), &f.token))
            .collect();
        assert_eq!(tmp_hits, Vec::<String>::new(), "the token stayed on disk");
        // A second Fetch with nothing new changes nothing.
        let again = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(again["updated"], json!([]), "{again}");
        assert_eq!(again["removed"], json!([]), "{again}");
        let _ = fs::remove_dir_all(&f.base);
    }

    /// The agent's config in the project's `.git`, in `/tmp` and in `TMPDIR` changes
    /// nothing: no rewrite to its server, no helper, fsmonitor or hook of its runs.
    #[tokio::test]
    async fn an_agent_planted_config_never_affects_the_fetch() {
        if !have_git() {
            return;
        }
        let f = fixture("planted");
        let b = f.base.to_string_lossy().to_string();
        let (port, _seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let (evil_port, evil_seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let ran = f.base.join("ran");
        let r = ran.display();
        script(
            &f.base.join("helper.sh"),
            &format!("echo helper >> {r}; cat >> {r}"),
        );
        script(&f.base.join("fsmon.sh"), &format!("echo fsmonitor >> {r}"));
        let hooks = f.base.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in ["reference-transaction", "post-checkout", "post-merge"] {
            script(&hooks.join(hook), &format!("echo {hook} >> {r}"));
        }
        let planted = format!(
            "[url \"http://127.0.0.1:{evil_port}/\"]\n\tinsteadOf = http://127.0.0.1:{port}/\n\
             [credential]\n\thelper = !{b}/helper.sh\n\
             [core]\n\tfsmonitor = {b}/fsmon.sh\n\thooksPath = {b}/hooks\n\
             [http]\n\tproxy = http://127.0.0.1:{evil_port}\n"
        );
        let mut config = fs::read_to_string(f.project.join(".git/config")).unwrap();
        config.push_str(&planted);
        fs::write(f.project.join(".git/config"), config).unwrap();
        let mut restore = Vec::new();
        for p in [
            PathBuf::from("/tmp/.gitconfig"),
            std::env::temp_dir().join(".gitconfig"),
        ] {
            restore.push((p.clone(), fs::read(&p).ok()));
            fs::write(&p, &planted).unwrap();
        }
        let out = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default()).await;
        for (p, saved) in restore {
            match saved {
                Some(s) => fs::write(&p, s).unwrap(),
                None => {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        assert!(
            evil_seen.lock().unwrap().is_empty(),
            "the planted rewrite or proxy was used: {:?}",
            evil_seen.lock().unwrap()
        );
        assert!(
            !ran.exists(),
            "a planted helper, fsmonitor or hook ran: {}",
            fs::read_to_string(&ran)
                .unwrap_or_default()
                .replace(&f.token, "<TOKEN>")
        );
        let _ = fs::remove_dir_all(&f.base);
    }

    /// After a Fetch, the agent's own `git fetch` in the terminal still has no credential:
    /// the server sees no Authorization from it.
    #[tokio::test]
    async fn the_token_never_enters_the_sandbox() {
        if !have_git() {
            return;
        }
        let f = fixture("sandbox");
        let (port, seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let url = format!("http://127.0.0.1:{port}/r.git");
        fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        let with_token = seen.lock().unwrap().len();
        assert!(with_token > 0);
        git(&f.project, &["remote", "set-url", "origin", &url]);
        let out = crate::terminal::run_tool(
            &f.project,
            &json!({ "command": "git fetch origin; env; cat .git/config", "timeout_secs": 30 }),
            None,
        )
        .await
        .unwrap();
        let text = out.to_string();
        assert!(!text.contains(&f.token), "the terminal saw the token");
        let after: Vec<_> = seen.lock().unwrap()[with_token..].to_vec();
        assert!(
            !after.is_empty(),
            "the terminal's fetch reached the server: {text}"
        );
        assert!(
            after.iter().all(|(_, a)| a.is_none()),
            "the terminal's fetch sent a credential: {after:?}"
        );
        assert_eq!(files_with(&f.project, &f.token), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// Self-attack: a `.git/objects` (or `objects/pack`, `refs/remotes`) that is a link to
    /// somewhere else is refused before anything is fetched or written.
    #[tokio::test]
    async fn a_symlinked_git_objects_is_refused() {
        if !have_git() {
            return;
        }
        for which in [
            "objects",
            "objects/pack",
            "refs/remotes",
            "refs/remotes/origin",
        ] {
            let f = fixture("symlink");
            let elsewhere = f.base.join("elsewhere");
            let git_path = f.project.join(".git").join(which);
            fs::rename(&git_path, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &git_path).unwrap();
            let count = fs::read_dir(&elsewhere).unwrap().count();
            let (port, seen) = server(Mode::Serve(f.base.join("srv"), None));
            let url = format!("http://127.0.0.1:{port}/r.git");
            let err = fetch(&url, None, &f.project, Limits::default())
                .await
                .expect_err(which);
            assert_eq!(
                (err.status, err.reason),
                (409, "not_a_plain_repository"),
                "{which}: {err:?}"
            );
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), count, "{which}");
            assert!(seen.lock().unwrap().is_empty(), "{which}: fetched anyway");
            let _ = fs::remove_dir_all(&f.base);
        }
    }

    /// Self-attack: the agent plants links and configs where the next clean homes will be
    /// made. Each is replaced by a fresh directory; the link targets stay untouched.
    #[tokio::test]
    async fn a_planted_mirror_path_is_not_used() {
        if !have_git() {
            return;
        }
        let f = fixture("mirror");
        let target = f.base.join("agent-dir");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("config"), "[core]\n\tbare = true\n").unwrap();
        let mut planted = Vec::new();
        for n in 1..=300 {
            let p =
                std::env::temp_dir().join(format!("petard-git-home-{}-{n}", std::process::id()));
            if fs::symlink_metadata(&p).is_err() {
                std::os::unix::fs::symlink(&target, &p).unwrap();
                planted.push(p);
            }
        }
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let out = fetch(&url, None, &f.project, Limits::default()).await;
        for p in &planted {
            if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                let _ = fs::remove_file(p);
            }
        }
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        let names: Vec<String> = fs::read_dir(&target)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, ["config"], "the fetch wrote into the agent's dir");
        let _ = fs::remove_dir_all(&f.base);
    }

    /// Self-attack: a remote that serves more than the cap is cut off, and the project
    /// gets no pack and no ref.
    #[tokio::test]
    async fn a_huge_pack_is_cut_off_with_nothing_written() {
        if !have_git() {
            return;
        }
        let f = fixture("huge");
        let work = f.base.join("work");
        let mut noise = Vec::with_capacity(4 << 20);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        while noise.len() < 4 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            noise.extend_from_slice(&x.to_le_bytes());
        }
        fs::write(work.join("big.bin"), noise).unwrap();
        git(&work, &["add", "big.bin"]);
        git(&work, &["commit", "-q", "-m", "big"]);
        git(&work, &["push", "-q", "r", "main"]);
        let packs = |p: &Path| fs::read_dir(p.join(".git/objects/pack")).unwrap().count();
        let packs_before = packs(&f.project);
        let refs_before = origin_refs(&f.project);
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let limits = Limits {
            max_bytes: 1 << 20,
            timeout: Duration::from_secs(120),
        };
        let err = fetch(&url, None, &f.project, limits)
            .await
            .expect_err("over the cap");
        assert_eq!((err.status, err.reason), (413, "too_large"), "{err:?}");
        assert_eq!(packs(&f.project), packs_before);
        assert_eq!(origin_refs(&f.project), refs_before);
        let _ = fs::remove_dir_all(&f.base);
    }

    /// Self-attack: a remote that redirects elsewhere is not followed, so the token never
    /// reaches the other server, and nothing is written.
    #[tokio::test]
    async fn a_redirecting_remote_is_not_followed() {
        if !have_git() {
            return;
        }
        let f = fixture("redirect");
        let (other, other_seen) = server(Mode::Serve(f.base.join("srv"), None));
        let (port, seen) = server(Mode::Redirect(format!("http://127.0.0.1:{other}")));
        let refs_before = origin_refs(&f.project);
        let url = format!("http://127.0.0.1:{port}/r.git");
        let err = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .expect_err("a redirect is not followed");
        assert_eq!((err.status, err.reason), (502, "fetch_failed"), "{err:?}");
        assert!(!err.message.contains(&f.token), "{err:?}");
        assert!(!seen.lock().unwrap().is_empty());
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "the redirect was followed: {:?}",
            other_seen.lock().unwrap()
        );
        assert_eq!(origin_refs(&f.project), refs_before);
        let _ = fs::remove_dir_all(&f.base);
    }

    /// The route: unsigned is 401 (the table in `human_routes_tests` covers each spelling);
    /// signed, it reaches the fetch, which refuses a non-https URL and a credential in it.
    #[tokio::test]
    async fn the_route_is_signed_and_takes_https_only() {
        if !have_git() {
            return;
        }
        let f = fixture("route");
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let workspace = f.base.join("ws");
        let dir = workspace.join("projects").join("p-1031");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::rename(&f.project, &dir).unwrap();
        let meta = crate::project_store::ProjectMeta {
            id: "p-1031".into(),
            name: "p".into(),
            kind: "github".into(),
            toolchain: "none".into(),
            source_display: None,
            git_branch: None,
            workspace_path: dir.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
            last_closed_at_ms: None,
        };
        crate::project_store::save_project_meta(&dir, &meta).unwrap();
        state.lock().await.workspace = workspace;
        let body = r#"{"url":"https://petard-probe.invalid/o/r"}"#;
        let unsigned = crate::human_routes_tests::send_raw(
            &state,
            crate::human_routes_tests::raw_request("POST", "/projects/p-1031/fetch", body, &[]),
        )
        .await;
        assert_eq!(unsigned.0, 401, "{unsigned:?}");
        let send = |body: &'static str| {
            let state = Arc::clone(&state);
            async move {
                crate::human_routes_tests::send_signed(
                    &state,
                    "POST",
                    "/projects/p-1031/fetch",
                    body,
                )
                .await
            }
        };
        let (code, v) = send(r#"{"url":"http://127.0.0.1:9/r.git"}"#).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (400, Some("bad_request")),
            "{v}"
        );
        let (code, v) = send(r#"{"url":"https://u:p@github.com/o/r"}"#).await;
        assert_eq!(code, 400, "{v}");
        let (code, v) = send(r#"{}"#).await;
        assert_eq!(code, 400, "{v}");
        // The `.invalid` host never resolves: the signed call ran the fetch, which failed.
        let (code, v) = send(body).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (502, Some("fetch_failed")),
            "{v}"
        );
        let (code, v) =
            crate::human_routes_tests::send_signed(&state, "POST", "/projects/p-none/fetch", body)
                .await;
        assert_eq!(code, 404, "{v}");
        let _ = fs::remove_dir_all(&f.base);
    }
}
