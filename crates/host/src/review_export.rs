// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human-only Export of an approved revision (#978).
//!
//! `POST /projects/:id/export {revision, worktree_hash}` builds what the desktop app writes
//! into the folder the person picks: the `.patch` (`git am` onto the base commit), the
//! `.diff` (`git apply` / `patch -p1`), the changed files, the deletions and links, and the
//! evidence to sign. Nothing is written here and nothing leaves for any remote.
//!
//! It refuses (#782) unless all hold: the revision must be approved, the posted hash
//! must be its frozen tree and the live tree clean, and the person's stored signed approval
//! must verify against the bytes exported, hashed here. The old side of every path is the
//! base commit's, read by petard-control from git and verified, never its baseline copy.

use crate::export_patch::{self, Change, Mail};
use crate::human_sig;
use crate::review_client::{self, SurfaceError};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The author `git am` records; the person can amend it with `git commit --amend --reset-author`.
pub const PATCH_AUTHOR: &str = "Petard <petard@petard.invalid>";

pub struct ExportEnv {
    /// The route's project id (validated), never the record's `id`.
    pub project_id: String,
    pub surface: String,
    pub human: Arc<human_sig::Verifier>,
    pub now_secs: u64,
}

/// `POST /projects/:id/export` and its `/api/projects/` alias.
pub fn route_export(method: &str, path: &str) -> Option<String> {
    if method != "POST" {
        return None;
    }
    let rest = path
        .strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))?;
    let id = rest.strip_suffix("/export")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

pub async fn handle(env: ExportEnv, body: &Value) -> (u16, Value) {
    match handle_inner(env, body).await {
        Ok(value) => (200, value),
        Err(err) => err,
    }
}

type Refused = (u16, Value);

async fn handle_inner(env: ExportEnv, body: &Value) -> std::result::Result<Value, Refused> {
    let revision = body
        .get("revision")
        .and_then(Value::as_u64)
        .and_then(|r| u32::try_from(r).ok())
        .filter(|r| *r > 0)
        .ok_or_else(|| fail(400, "bad_request", "revision must be a positive integer"))?;
    let worktree_hash = body
        .get("worktree_hash")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| fail(400, "bad_request", "worktree_hash is required"))?
        .to_string();
    let view = review_json(review_client::fetch_review_view(&env.surface, revision).await)?;
    revision_gate(&view, &env.project_id, revision, &worktree_hash)?;
    let snapshot = review_json(
        review_client::fetch_export_with_base_response(
            &env.surface,
            &env.project_id,
            revision,
            &worktree_hash,
        )
        .await,
    )?;
    build(&env, &view, &snapshot, revision, &worktree_hash)
}

/// Everything after the review surface answered: the checks that do not trust it, and the
/// export. Split out so the tests run it on snapshots they forge.
pub fn build(
    env: &ExportEnv,
    view: &Value,
    snapshot: &Value,
    revision: u32,
    worktree_hash: &str,
) -> std::result::Result<Value, Refused> {
    if snapshot.get("worktree_hash").and_then(Value::as_str) != Some(worktree_hash) {
        return Err(fail(
            409,
            "tree_mismatch",
            "export worktree_hash does not match the approved revision",
        ));
    }
    // Every path is checked before anything else reads it.
    let new_side = read_side(snapshot, "files")?;
    let old_side = read_side(snapshot, "base_files")?;
    let deleted = read_deleted(snapshot)?;
    // The bytes below are hashed here; the person's signature must name exactly that hash.
    let tree_sha256 = env
        .human
        .verify_export(snapshot, &env.project_id, revision)
        .map_err(|r| {
            (
                r.status,
                json!({ "ok": false, "reason": r.error, "error": r.detail }),
            )
        })?;
    let base_sha = snapshot
        .get("base_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_git_sha(base_sha) {
        return Err(fail(
            409,
            "no_base_commit",
            "the project has no base commit, so there is nothing a patch could apply onto",
        ));
    }
    let mut changes = Vec::new();
    for (path, new) in &new_side {
        changes.push(Change {
            path: path.clone(),
            old: old_of(&old_side, path)?,
            new: new.clone(),
        });
    }
    for path in &deleted {
        if new_side.contains_key(path) {
            return Err(fail(502, "export", "a path is both changed and deleted"));
        }
        changes.push(Change {
            path: path.clone(),
            old: old_of(&old_side, path)?,
            new: None,
        });
    }
    let summary = view_summary(view, revision);
    // The same line `mail_body` takes as the subject: control characters dropped first.
    let subject = summary
        .lines()
        .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|l| l.trim().to_string())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let subject = if subject.is_empty() {
        format!("Petard revision {revision}")
    } else {
        subject
    };
    let trailers = [
        ("Petard-Project", env.project_id.clone()),
        ("Petard-Revision", revision.to_string()),
        ("Petard-Tree-Sha256", tree_sha256.clone()),
    ];
    let sha256_repo = base_sha.len() == 64;
    let patch = export_patch::format_patch(
        &changes,
        &Mail {
            author: PATCH_AUTHOR,
            date_secs: env.now_secs,
            subject: &subject,
            body: &summary,
            trailers: &trailers,
        },
        sha256_repo,
    );
    let diff = export_patch::plain_diff(&changes, sha256_repo);
    let short = &tree_sha256[..12.min(tree_sha256.len())];
    let name = format!("{}-rev{revision}", env.project_id);
    let files: Vec<Value> = new_side
        .iter()
        .filter_map(|(path, side)| side.as_ref().map(|s| (path, s)))
        .map(|(path, (mode, bytes))| {
            json!({
                "path": path,
                "mode": mode,
                "content_base64": human_sig::encode_base64(bytes),
                "sha256": sha256_hex(bytes),
            })
        })
        .collect();
    let base_subject = snapshot
        .get("base_subject")
        .and_then(Value::as_str)
        .unwrap_or("");
    let evidence = json!({
        "format": "petard-export-evidence-v1",
        "project_id": env.project_id,
        "revision": revision,
        "worktree_hash": worktree_hash,
        "tree_sha256": tree_sha256,
        "base_commit": { "sha": base_sha, "subject": base_subject },
        "summary": summary,
        "approval": snapshot.get("approval").cloned().unwrap_or(Value::Null),
        "patch_sha256": sha256_hex(&patch),
        "diff_sha256": sha256_hex(&diff),
        "files": new_side.iter().filter_map(|(p, s)| s.as_ref().map(|(m, b)| json!({
            "path": p, "mode": m, "sha256": sha256_hex(b),
        }))).collect::<Vec<_>>(),
        "deleted": deleted,
        "tests": view.get("tests").cloned().unwrap_or(Value::Null),
        "constraints": view.get("constraints").cloned().unwrap_or(Value::Null),
        "provenance": view.get("provenance").cloned().unwrap_or(Value::Null),
        "binaries": view.get("binaries").cloned().unwrap_or(Value::Null),
        "built_at": export_patch::rfc3339(env.now_secs),
    });
    Ok(json!({
        "ok": true,
        "folder": format!("{name}-{short}"),
        "name": name,
        "patch_base64": human_sig::encode_base64(&patch),
        "diff_base64": human_sig::encode_base64(&diff),
        "files": files,
        "deleted": evidence["deleted"].clone(),
        "evidence": evidence,
    }))
}

fn view_summary(view: &Value, revision: u32) -> String {
    let from_history = view
        .get("history")
        .and_then(Value::as_array)
        .and_then(|h| {
            h.iter()
                .find(|e| e.get("rev").and_then(Value::as_u64) == Some(u64::from(revision)))
        })
        .and_then(|e| e.get("summary"))
        .and_then(Value::as_str);
    from_history
        .or_else(|| view.get("summary").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Export's gate: an approved revision, its frozen tree, a clean working tree.
pub fn revision_gate(
    view: &Value,
    project_id: &str,
    revision: u32,
    worktree_hash: &str,
) -> std::result::Result<(), Refused> {
    if view.get("project_id").and_then(Value::as_str) != Some(project_id) {
        return Err(fail(404, "not_found", "revision is not in this project"));
    }
    if view.get("revision").and_then(Value::as_u64) != Some(u64::from(revision)) {
        return Err(fail(404, "not_found", "revision not found"));
    }
    if view.get("status").and_then(Value::as_str) != Some("approved") {
        return Err(fail(
            409,
            "not_approved",
            "revision must be approved before exporting",
        ));
    }
    let frozen = view.get("tree_hash").and_then(Value::as_str).unwrap_or("");
    let dirty = view
        .get("working_tree_dirty")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if frozen.is_empty() || frozen != worktree_hash || dirty {
        return Err(fail(
            409,
            "tree_mismatch",
            "worktree_hash does not match the approved revision",
        ));
    }
    Ok(())
}

/// `files` or `base_files`: path to its side, each path checked, its mode one git knows
/// and its bytes matching their sha256. A `base_files` entry may be `absent`.
fn read_side(
    snapshot: &Value,
    key: &str,
) -> std::result::Result<BTreeMap<String, export_patch::Side>, Refused> {
    let Some(items) = snapshot.get(key).and_then(Value::as_array) else {
        return Err(fail(
            502,
            "export",
            "export snapshot is missing a file list",
        ));
    };
    let mut out = BTreeMap::new();
    for item in items {
        let path = item.get("path").and_then(Value::as_str).unwrap_or("");
        if !export_path_ok(path) {
            return Err(fail(400, "bad_path", "export path was rejected"));
        }
        let side = if item.get("absent").and_then(Value::as_bool) == Some(true) {
            None
        } else {
            let mode = item.get("mode").and_then(Value::as_str).unwrap_or("");
            if !matches!(mode, "100644" | "100755" | "120000") {
                return Err(fail(400, "bad_path", "export file mode was rejected"));
            }
            let bytes = item
                .get("content_base64")
                .and_then(Value::as_str)
                .and_then(human_sig::decode_base64_canonical)
                .ok_or_else(|| fail(502, "export", "export file was not valid base64"))?;
            if item.get("sha256").and_then(Value::as_str) != Some(sha256_hex(&bytes).as_str()) {
                return Err(fail(
                    409,
                    "sha256_mismatch",
                    "export file sha256 did not match its bytes",
                ));
            }
            Some((mode.to_string(), bytes))
        };
        if out.insert(path.to_string(), side).is_some() {
            return Err(fail(502, "export", "a path is listed twice"));
        }
    }
    Ok(out)
}

fn read_deleted(snapshot: &Value) -> std::result::Result<Vec<String>, Refused> {
    let mut out = Vec::new();
    for item in snapshot
        .get("deleted")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let path = item.as_str().unwrap_or("");
        if !export_path_ok(path) {
            return Err(fail(400, "bad_path", "deleted path was rejected"));
        }
        out.push(path.to_string());
    }
    Ok(out)
}

fn old_of(
    old: &BTreeMap<String, export_patch::Side>,
    path: &str,
) -> std::result::Result<export_patch::Side, Refused> {
    old.get(path).cloned().ok_or_else(|| {
        fail(
            409,
            "base_unverified",
            "the base commit's side of a changed path is missing, so no patch can be made",
        )
    })
}

/// A relative path inside the tree: no empty, `.` or `..` part, not absolute (`/`, `\`, a
/// drive), no backslash or NUL, and nothing under `.git`.
pub fn export_path_ok(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains('\0') || path.starts_with('/') {
        return false;
    }
    // A tree path is a git path, never a host path: `d:notes` is a name, not a drive. The
    // app keeps names Windows cannot hold out of `files/` and lists them.
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    !path
        .split('/')
        .any(|part| part.eq_ignore_ascii_case(".git"))
}

fn is_git_sha(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha256_hex(data: &[u8]) -> String {
    human_sig::to_hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

fn review_json(result: Result<(u16, Value)>) -> std::result::Result<Value, Refused> {
    match result {
        Ok((status, body)) if (200..300).contains(&status) => Ok(body),
        Ok((status, body)) => Err((status, public_error(status, &body))),
        Err(err) => Err(match err.downcast_ref::<SurfaceError>() {
            Some(surface) => (surface.status, public_error(surface.status, &surface.body)),
            None => fail(502, "control", "could not reach the review surface"),
        }),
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

fn fail(code: u16, reason: &str, error: &str) -> Refused {
    (
        code,
        json!({ "ok": false, "reason": reason, "error": error }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human_sig::test_keys;
    #[cfg(unix)]
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::process::Command;

    const PROJECT: &str = "p978";

    fn env() -> ExportEnv {
        ExportEnv {
            project_id: PROJECT.into(),
            surface: String::new(),
            human: Arc::new(human_sig::Verifier::new(Some(&human_sig::public_key_hex(
                &test_keys::human(),
            )))),
            now_secs: 1_700_000_000,
        }
    }

    fn view(status: &str) -> Value {
        json!({
            "project_id": PROJECT,
            "revision": 1,
            "status": status,
            "tree_hash": "w1",
            "working_tree_dirty": false,
            "history": [{ "rev": 1, "summary": "Fix the bound — caf\u{e9}\n\n---\nFrom here on\ndiff -u x" }],
            "tests": [{ "name": "golden", "outcome": "passed" }],
            "constraints": [],
            "provenance": { "verification": "verified" },
        })
    }

    fn side(path: &str, mode: &str, bytes: &[u8]) -> Value {
        json!({
            "path": path,
            "mode": mode,
            "content_base64": human_sig::encode_base64(bytes),
            "sha256": sha256_hex(bytes),
        })
    }

    /// The approval the desktop app stores for `snapshot`'s tree.
    fn approve(snapshot: &mut Value, key: &ring::signature::Ed25519KeyPair) {
        let tree = human_sig::export_tree_hash(snapshot).unwrap();
        let body = human_sig::approval_body(PROJECT, 1, &tree, Value::Null).to_string();
        let h = human_sig::sign(
            key,
            "POST",
            human_sig::APPROVE_TARGET,
            body.as_bytes(),
            human_sig::now_secs(),
        );
        snapshot["approval"] =
            human_sig::stored_approval("POST", human_sig::APPROVE_TARGET, &body, |name| {
                h.pairs()
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            });
    }

    type Tree = Vec<(&'static str, &'static str, Vec<u8>)>;

    fn base_tree() -> Tree {
        let text: Vec<u8> = (1..=30)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        let bin: Vec<u8> = (0..3).flat_map(|_| 0u8..=255).collect();
        vec![
            ("keep.txt", "100644", b"keep\n".to_vec()),
            ("run.sh", "100644", b"#!/bin/sh\necho hi\n".to_vec()),
            ("link", "120000", b"a.txt".to_vec()),
            ("bin.dat", "100644", bin),
            ("old name.txt", "100644", b"moved\n".to_vec()),
            ("gone.c", "100644", b"int gone;\n".to_vec()),
            ("crlf.txt", "100644", b"a\r\nb\r\n".to_vec()),
            ("latin1.txt", "100644", b"caf\xe9\n".to_vec()),
            ("was_empty.txt", "100644", Vec::new()),
            ("text.c", "100644", text),
            ("nonl.txt", "100644", b"x\ny".to_vec()),
            ("swap", "100644", b"file\n".to_vec()),
        ]
    }

    /// The approved tree's change set: every case #978 names.
    fn new_tree() -> (Tree, Vec<&'static str>) {
        let text: Vec<u8> = (1..=30)
            .flat_map(|i| match i {
                5 => b"line five\n".to_vec(),
                25 => b"line 25 changed\nline 25b\n".to_vec(),
                _ => format!("line {i}\n").into_bytes(),
            })
            .collect();
        let mut bin: Vec<u8> = (0..3).flat_map(|_| 0u8..=255).collect();
        bin[300] ^= 0xff;
        let files = vec![
            ("run.sh", "100755", b"#!/bin/sh\necho hi\n".to_vec()),
            ("link", "120000", b"b.txt".to_vec()),
            ("bin.dat", "100644", bin),
            ("new name.txt", "100644", b"moved\n".to_vec()),
            ("crlf.txt", "100644", b"a\r\nB\r\nc\r\n".to_vec()),
            ("latin1.txt", "100644", b"caf\xe8\n".to_vec()),
            ("empty_new.txt", "100644", Vec::new()),
            ("text.c", "100644", text),
            ("nonl.txt", "100644", b"x\nz".to_vec()),
            ("swap", "120000", b"text.c".to_vec()),
            ("dir/\u{fc} \u{e9}.txt", "100644", b"unicode\n".to_vec()),
            (
                "newlink",
                "120000",
                "dir/\u{fc} \u{e9}.txt".as_bytes().to_vec(),
            ),
            ("tab\tname.txt", "100644", b"t\n".to_vec()),
        ];
        (files, vec!["old name.txt", "gone.c", "was_empty.txt"])
    }

    fn snapshot(base_sha: &str) -> Value {
        let base = base_tree();
        let (files, deleted) = new_tree();
        let mut base_files = Vec::new();
        for path in files.iter().map(|f| f.0).chain(deleted.iter().copied()) {
            match base.iter().find(|b| b.0 == path) {
                Some((p, m, b)) => base_files.push(side(p, m, b)),
                None => base_files.push(json!({ "path": path, "absent": true })),
            }
        }
        let mut snap = json!({
            "ok": true,
            "revision": 1,
            "base_sha": base_sha,
            "base_subject": "base",
            "worktree_hash": "w1",
            "files": files.iter().map(|(p, m, b)| side(p, m, b)).collect::<Vec<_>>(),
            "deleted": deleted,
            "base_files": base_files,
        });
        approve(&mut snap, &test_keys::human());
        snap
    }

    #[cfg(unix)]
    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .args(["-c", "core.autocrlf=false", "-c", "core.quotepath=true"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    #[cfg(unix)]
    fn git_text(dir: &Path, args: &[&str]) -> String {
        String::from_utf8(git(dir, args))
            .unwrap()
            .trim()
            .to_string()
    }

    #[cfg(unix)]
    fn temp_repo(name: &str, object_format: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-978-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(
            &dir,
            &["init", "-q", &format!("--object-format={object_format}")],
        );
        dir
    }

    #[cfg(unix)]
    fn write_tree(dir: &Path, tree: &Tree) {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode, bytes) in tree {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            if *mode == "120000" {
                std::os::unix::fs::symlink(std::str::from_utf8(bytes).unwrap(), &full).unwrap();
            } else {
                std::fs::write(&full, bytes).unwrap();
                let bits = if *mode == "100755" { 0o755 } else { 0o644 };
                std::fs::set_permissions(&full, std::fs::Permissions::from_mode(bits)).unwrap();
            }
        }
    }

    /// `approval_tree_hash` of what git holds between `base` and `head`: each changed
    /// path's mode and the SHA-256 of its blob, or its deletion.
    #[cfg(unix)]
    fn git_change_hash(dir: &Path, base: &str, head: &str) -> String {
        let raw = git(
            dir,
            &[
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                base,
                head,
            ],
        );
        let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
        let mut entries = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = String::from_utf8(meta.to_vec()).unwrap();
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let path = String::from_utf8(path.to_vec()).unwrap();
            let file = if parts[4] == "D" {
                None
            } else {
                let blob = git(dir, &["cat-file", "blob", parts[3]]);
                Some((parts[1].to_string(), sha256_hex(&blob)))
            };
            entries.push(human_sig::ChangeEntry { path, file });
        }
        human_sig::approval_tree_hash(base, &entries).unwrap()
    }

    /// #978: `git am` of the `.patch` onto the base commit gives a tree whose change set
    /// hashes to the approved `tree_sha256`, across exec modes, symlinks, a type change,
    /// binary, rename, delete, CRLF, non-UTF-8, empty and no-newline files and quoted
    /// names; `git apply` of the `.diff` gives the same tree. In SHA-1 and SHA-256 repos.
    #[cfg(unix)]
    #[test]
    fn the_patch_round_trips_to_the_approved_tree() {
        for format in ["sha1", "sha256"] {
            let dir = temp_repo(&format!("am-{format}"), format);
            write_tree(&dir, &base_tree());
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "base"]);
            let base = git_text(&dir, &["rev-parse", "HEAD"]);
            let snap = snapshot(&base);
            let tree = human_sig::export_tree_hash(&snap).unwrap();
            let out = build(&env(), &view("approved"), &snap, 1, "w1").expect("export");
            assert_eq!(out["evidence"]["tree_sha256"], tree);
            assert_eq!(
                out["folder"],
                format!("{PROJECT}-rev1-{}", &tree[..12]),
                "{format}"
            );
            let patch =
                human_sig::decode_base64_canonical(out["patch_base64"].as_str().unwrap()).unwrap();
            let diff =
                human_sig::decode_base64_canonical(out["diff_base64"].as_str().unwrap()).unwrap();
            let patch_file = dir
                .join("..")
                .join(format!("p978-{format}-{}.patch", std::process::id()));
            let diff_file = dir
                .join("..")
                .join(format!("p978-{format}-{}.diff", std::process::id()));
            std::fs::write(&patch_file, &patch).unwrap();
            std::fs::write(&diff_file, &diff).unwrap();
            git(&dir, &["am", "-q", patch_file.to_str().unwrap()]);
            assert_eq!(git_change_hash(&dir, &base, "HEAD"), tree, "{format}");
            let msg = git_text(&dir, &["log", "-1", "--format=%s%n%b"]);
            assert!(msg.starts_with("Fix the bound \u{2014} caf\u{e9}"), "{msg}");
            assert!(
                msg.contains(&format!("Petard-Tree-Sha256: {tree}")),
                "{msg}"
            );
            assert!(msg.contains("From here on"), "{msg}");
            let am_tree = git_text(&dir, &["rev-parse", "HEAD^{tree}"]);
            // The plain diff, applied to the base checkout, gives the same tree.
            git(&dir, &["checkout", "-q", "--detach", &base]);
            git(&dir, &["apply", "--index", diff_file.to_str().unwrap()]);
            assert_eq!(git_text(&dir, &["write-tree"]), am_tree, "{format}");
            let _ = std::fs::remove_file(patch_file);
            let _ = std::fs::remove_file(diff_file);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// #978 review: the agent writes the summary, so nothing in it may set the commit's
    /// author, date or subject under `git am` (in-body `From:` / `Subject:` / `Date:`
    /// headers, `[PATCH]`, a line of control characters before them, scissors lines with
    /// `--scissors`). The author stays Petard's and the subject the summary's first line.
    #[cfg(unix)]
    #[test]
    fn the_summary_cannot_set_the_author_or_subject_under_git_am() {
        let evil = "From: Mallory <m@evil.example>\nSubject: other subject\nDate: Mon, 1 Jan 2001 00:00:00 +0000";
        let variants = [
            format!("Fix\n\n{evil}\n\nbody"),
            format!("Fix\n{evil}\n\nbody"),
            format!("Fix\n\n\u{1}\n{evil}\n\nbody"),
            format!("\u{1}\nFix\n\n{evil}"),
            "Fix\n\nfrom: Mallory <m@evil.example>\n\nbody".to_string(),
            "Fix\n\n[PATCH] other subject\n\nbody".to_string(),
            format!("Fix\n\nbody\n-- >8 --\n{evil}\n\nafter"),
            format!("Fix\n\n------------------ 8< ---------------\n{evil}"),
            format!("Fix\n\n>From x\n{evil}"),
        ];
        for (i, summary) in variants.iter().enumerate() {
            for scissors in [false, true] {
                let dir = temp_repo(&format!("inj-{i}-{scissors}"), "sha1");
                write_tree(&dir, &base_tree());
                git(&dir, &["add", "-A"]);
                git(&dir, &["commit", "-q", "-m", "base"]);
                let base = git_text(&dir, &["rev-parse", "HEAD"]);
                let snap = snapshot(&base);
                let mut v = view("approved");
                v["history"][0]["summary"] = json!(summary);
                let out = build(&env(), &v, &snap, 1, "w1").expect("export");
                let patch =
                    human_sig::decode_base64_canonical(out["patch_base64"].as_str().unwrap())
                        .unwrap();
                let file = dir.join("..").join(format!(
                    "inj978-{i}-{scissors}-{}.patch",
                    std::process::id()
                ));
                std::fs::write(&file, &patch).unwrap();
                let mut args = vec!["am", "-q"];
                if scissors {
                    args.push("--scissors");
                }
                args.push(file.to_str().unwrap());
                git(&dir, &args);
                let who = git_text(
                    &dir,
                    &["log", "-1", "--format=%an <%ae>|%s|%ad", "--date=unix"],
                );
                let parts: Vec<&str> = who.split('|').collect();
                assert_eq!(parts[0], PATCH_AUTHOR, "{i} {scissors}: {who}");
                assert_eq!(parts[1], "Fix", "{i} {scissors}: {who}");
                assert_eq!(
                    parts[2],
                    env().now_secs.to_string(),
                    "{i} {scissors}: {who}"
                );
                let msg = git_text(&dir, &["log", "-1", "--format=%B"]);
                assert!(
                    msg.contains("Petard-Tree-Sha256: "),
                    "{i} {scissors}: {msg}"
                );
                let _ = std::fs::remove_file(file);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    /// #978: Export refuses an unapproved revision, a hash that is not the
    /// frozen tree, a tree that is not the signed one, no signature, another key's.
    #[test]
    fn export_refuses_unapproved_tampered_and_unsigned_revisions() {
        let base = "a".repeat(40);
        let reason = |r: std::result::Result<Value, Refused>| r.unwrap_err().1["reason"].clone();
        let snap = snapshot(&base);
        assert!(build(&env(), &view("approved"), &snap, 1, "w1").is_ok());
        let gate = revision_gate(&view("proposed"), PROJECT, 1, "w1").unwrap_err();
        assert_eq!(
            (gate.0, gate.1["reason"].clone(), gate.1["error"].clone()),
            (
                409,
                json!("not_approved"),
                json!("revision must be approved before exporting")
            )
        );
        assert_eq!(
            revision_gate(&view("approved"), PROJECT, 1, "w2")
                .unwrap_err()
                .1["reason"],
            "tree_mismatch"
        );
        let mut dirty = view("approved");
        dirty["working_tree_dirty"] = json!(true);
        assert!(revision_gate(&dirty, PROJECT, 1, "w1").is_err());
        assert_eq!(
            reason(build(&env(), &view("approved"), &snap, 1, "w2")),
            "tree_mismatch"
        );
        // One byte of one file changed, its sha256 kept consistent: not the signed tree.
        let mut tampered = snap.clone();
        tampered["files"][2] = side("bin.dat", "100644", b"other");
        assert!(build(&env(), &view("approved"), &tampered, 1, "w1").is_err());
        let mut unsigned = snap.clone();
        unsigned["approval"] = Value::Null;
        assert_eq!(
            reason(build(&env(), &view("approved"), &unsigned, 1, "w1")),
            "approval_missing"
        );
        let mut other = snapshot(&base);
        approve(&mut other, &test_keys::other());
        assert!(build(&env(), &view("approved"), &other, 1, "w1").is_err());
        // A sha256 that does not match the bytes.
        let mut lying = snap.clone();
        lying["base_files"][0]["sha256"] = json!("00");
        assert_eq!(
            reason(build(&env(), &view("approved"), &lying, 1, "w1")),
            "sha256_mismatch"
        );
        // No base commit, nothing to apply onto.
        let mut nobase = snapshot("");
        approve(&mut nobase, &test_keys::human());
        assert_eq!(
            reason(build(&env(), &view("approved"), &nobase, 1, "w1")),
            "no_base_commit"
        );
        // The base side of a changed path is missing.
        let mut short = snap.clone();
        short["base_files"].as_array_mut().unwrap().remove(0);
        assert_eq!(
            reason(build(&env(), &view("approved"), &short, 1, "w1")),
            "base_unverified"
        );
    }

    /// #978: no path can be steered out of the folder: `..`, absolute, drive and UNC
    /// paths, backslashes and `.git` are refused before anything is built.
    #[test]
    fn export_refuses_escaping_paths() {
        for bad in [
            "../x",
            "a/../../x",
            "/etc/passwd",
            "\\\\server\\share\\x",
            "a\\..\\x",
            "./x",
            "a//b",
            ".git/config",
            "sub/.GIT/hooks/pre-commit",
            "",
        ] {
            assert!(!export_path_ok(bad), "{bad:?}");
            let mut snap = snapshot(&"a".repeat(40));
            snap["files"][0]["path"] = json!(bad);
            approve(&mut snap, &test_keys::human());
            let err = build(&env(), &view("approved"), &snap, 1, "w1").unwrap_err();
            assert_eq!(err.0, 400, "{bad:?}: {}", err.1);
            let mut snap = snapshot(&"a".repeat(40));
            snap["deleted"][0] = json!(bad);
            assert!(
                build(&env(), &view("approved"), &snap, 1, "w1").is_err(),
                "{bad:?}"
            );
        }
        for ok in [
            "a/b c.txt",
            "dir/\u{fc}.txt",
            "CON",
            "ab:c",
            "x. ",
            "d:notes",
            "C:/Windows/x",
        ] {
            assert!(export_path_ok(ok), "{ok:?}");
        }
    }
}
