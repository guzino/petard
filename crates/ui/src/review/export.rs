// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Export of an approved revision (#978): the desktop app writes, on this machine, what
//! petard-host built into a new folder inside the one the person picked. The sandbox writes
//! nothing here and nothing is sent anywhere.
//!
//! `<folder>/` holds `<name>.patch` (`git am` onto the base commit), `<name>.diff`
//! (`git apply` / `patch -p1`), `files/` (the changed files of the approved tree),
//! `manifest.json` (changed files, links, deletions, and any file not written), and
//! `evidence.json` with `evidence.json.sig`, signed with the person's key.
//!
//! Every path is checked before anything is created: none may leave the folder (`..`,
//! absolute, drive or UNC paths, backslashes, `.git`), and a link whose target leaves the
//! tree refuses the export. Links are listed, never created, and nothing is ever read
//! through one. Names Windows cannot hold (reserved device names, `<>:"|?*`, a trailing dot
//! or space) are not written to `files/`; the manifest and the result say which, and the
//! patch and diff still carry them. The folder must not exist; each file is written to a
//! new temporary file and renamed, and nothing existing is overwritten or followed.

use serde_json::{json, Value};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// What was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub dir: PathBuf,
    /// File stem of the `.patch` and `.diff`.
    pub name: String,
    /// Paths not written to `files/`, each with why.
    pub not_written: Vec<(String, String)>,
}

struct Item {
    path: String,
    mode: String,
    bytes: Vec<u8>,
}

/// A path relative to the tree that cannot leave it: `Err` says why not.
pub fn escape_problem(path: &str) -> Result<(), String> {
    let b = path.as_bytes();
    if path.is_empty() {
        return Err("an empty path".into());
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(format!("{path:?} is absolute or uses a backslash"));
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Err(format!("{path:?} names a drive"));
    }
    if path.contains('\0') {
        return Err(format!("{path:?} holds a NUL"));
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("{path:?} has an empty, . or .. part"));
        }
        if part.eq_ignore_ascii_case(".git") {
            return Err(format!("{path:?} is under .git"));
        }
    }
    Ok(())
}

/// Why Windows cannot hold `path` as a file name, if it cannot.
pub fn windows_problem(path: &str) -> Option<String> {
    const RESERVED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    for part in path.split('/') {
        if part.ends_with('.') || part.ends_with(' ') {
            return Some(format!("{part:?} ends with a dot or a space"));
        }
        if let Some(c) = part
            .chars()
            .find(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control())
        {
            return Some(format!("{part:?} holds {c:?}"));
        }
        let stem = part.split('.').next().unwrap_or("").trim_end();
        let upper = stem.to_ascii_uppercase();
        let numbered = ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|n| {
                (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
                    || matches!(n, "\u{b9}" | "\u{b2}" | "\u{b3}")
            })
        });
        let device = RESERVED.contains(&upper.as_str()) || numbered;
        if device {
            return Some(format!("{part:?} is a Windows device name"));
        }
    }
    None
}

/// Whether the target of a link at `path` stays inside the tree: relative, no backslash or
/// drive, and never above the root as it is walked.
pub fn link_stays_inside(path: &str, target: &[u8]) -> bool {
    let Ok(target) = std::str::from_utf8(target) else {
        return false;
    };
    let tb = target.as_bytes();
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains('\0')
        || (tb.len() >= 2 && tb[0].is_ascii_alphabetic() && tb[1] == b':')
    {
        return false;
    }
    let mut depth = path.split('/').count() as i64 - 1;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            p if p.eq_ignore_ascii_case(".git") => return false,
            _ => depth += 1,
        }
    }
    true
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::human_sig::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

fn b64(value: &Value, what: &str) -> Result<Vec<u8>, String> {
    value
        .as_str()
        .and_then(crate::human_sig::decode_base64_canonical)
        .ok_or_else(|| format!("the export's {what} is not valid base64"))
}

/// A folder or file stem: one plain component.
fn plain_name(text: &str, what: &str) -> Result<String, String> {
    escape_problem(text).map_err(|e| format!("the export's {what} was refused: {e}"))?;
    if text.contains('/') {
        return Err(format!("the export's {what} was refused: it holds a /"));
    }
    if let Some(why) = windows_problem(text) {
        return Err(format!("the export's {what} was refused: {why}"));
    }
    Ok(text.to_string())
}

/// Writes `export` (petard-host's answer) into a new folder under `parent`. `sign` signs
/// the evidence bytes (the person's key in the app). Nothing is created unless every path
/// passed its checks and the evidence was signed.
pub fn write_export(
    parent: &Path,
    export: &Value,
    sign: impl Fn(&[u8]) -> Result<Value, String>,
    app_version: &str,
    exported_at: &str,
) -> Result<Written, String> {
    let folder = plain_name(export["folder"].as_str().unwrap_or(""), "folder name")?;
    let name = plain_name(export["name"].as_str().unwrap_or(""), "file name")?;
    let patch = b64(&export["patch_base64"], "patch")?;
    let diff = b64(&export["diff_base64"], "diff")?;
    let mut items = Vec::new();
    for f in export["files"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let path = f["path"].as_str().unwrap_or("").to_string();
        escape_problem(&path).map_err(|e| format!("Export refused: {e}"))?;
        let mode = f["mode"].as_str().unwrap_or("").to_string();
        if !matches!(mode.as_str(), "100644" | "100755" | "120000") {
            return Err(format!("Export refused: {path:?} has mode {mode:?}"));
        }
        let bytes = b64(&f["content_base64"], "file content")?;
        if f["sha256"].as_str() != Some(sha256_hex(&bytes).as_str()) {
            return Err(format!(
                "Export refused: {path:?} does not match its sha256"
            ));
        }
        if mode == "120000" && !link_stays_inside(&path, &bytes) {
            return Err(format!(
                "Export refused: the link {path:?} points outside the tree"
            ));
        }
        items.push(Item { path, mode, bytes });
    }
    let mut deleted = Vec::new();
    for d in export["deleted"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let path = d.as_str().unwrap_or("");
        escape_problem(path).map_err(|e| format!("Export refused: {e}"))?;
        deleted.push(path.to_string());
    }
    // Files under one path, then another file at that path as a directory, or a name
    // twice: any of them would make one write land on another.
    let mut seen: Vec<String> = Vec::new();
    for item in &items {
        let folded = item.path.to_lowercase();
        if seen.iter().any(|s| {
            *s == folded
                || s.starts_with(&format!("{folded}/"))
                || folded.starts_with(&format!("{s}/"))
        }) {
            return Err(format!(
                "Export refused: {:?} collides with another path (names differ only in case, or a file is also a folder)",
                item.path
            ));
        }
        seen.push(folded);
    }

    let mut not_written = Vec::new();
    let mut changed = Vec::new();
    let mut links = Vec::new();
    for item in &items {
        if item.mode == "120000" {
            links.push(json!({
                "path": item.path,
                "target": String::from_utf8_lossy(&item.bytes),
            }));
            continue;
        }
        changed.push(json!({
            "path": item.path,
            "mode": item.mode,
            "sha256": sha256_hex(&item.bytes),
        }));
        if let Some(why) = windows_problem(&item.path) {
            not_written.push((item.path.clone(), why));
        }
    }
    let manifest = json!({
        "changed": changed,
        "links": links,
        "deleted": deleted,
        "not_written": not_written.iter().map(|(p, why)| json!({ "path": p, "reason": why })).collect::<Vec<_>>(),
    });
    let manifest_bytes = pretty(&manifest);

    let mut evidence = export["evidence"].clone();
    if !evidence.is_object() {
        return Err("the export carries no evidence".into());
    }
    evidence["exported_at"] = json!(exported_at);
    evidence["app_version"] = json!(app_version);
    evidence["manifest_sha256"] = json!(sha256_hex(&manifest_bytes));
    evidence["patch_file"] = json!(format!("{name}.patch"));
    evidence["diff_file"] = json!(format!("{name}.diff"));
    let evidence_bytes = pretty(&evidence);
    let sig = sign(&evidence_bytes)?;
    let sig_bytes = pretty(&sig);

    let dir = parent.join(&folder);
    // `create_dir` refuses a name that exists, a link included: nothing is reused.
    fs::create_dir(&dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            format!("{} already exists; Export never overwrites", dir.display())
        }
        _ => format!("could not create {}: {e}", dir.display()),
    })?;
    let write_all = || -> Result<(), String> {
        write_new(&dir, &format!("{name}.patch"), &patch)?;
        write_new(&dir, &format!("{name}.diff"), &diff)?;
        fs::create_dir(dir.join("files")).map_err(|e| format!("files/: {e}"))?;
        for item in &items {
            if item.mode == "120000" || windows_problem(&item.path).is_some() {
                continue;
            }
            write_new(&dir, &format!("files/{}", item.path), &item.bytes)?;
        }
        write_new(&dir, "manifest.json", &manifest_bytes)?;
        write_new(&dir, "evidence.json", &evidence_bytes)?;
        write_new(&dir, "evidence.json.sig", &sig_bytes)?;
        Ok(())
    };
    write_all().map_err(|e| format!("Export stopped in {}: {e}", dir.display()))?;
    Ok(Written {
        dir,
        name,
        not_written,
    })
}

fn pretty(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Writes `bytes` at `rel` under `root` (all checked beforehand): each folder on the way is
/// created here or must be a real folder, never a link; the file goes to a new temporary
/// file, then is renamed to a name that must not exist.
fn write_new(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    let (file, dirs) = parts.split_last().ok_or("empty path")?;
    let mut dir = root.to_path_buf();
    for part in dirs {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Err(format!("{rel}: {part} is not a plain folder")),
            Err(_) => fs::create_dir(&dir).map_err(|e| format!("{rel}: {e}"))?,
        }
    }
    let target = dir.join(file);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(format!("{rel} already exists"));
    }
    let tmp = dir.join(format!(".{file}.petard-export-tmp"));
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("{rel}: {e}"))?;
    let written = out.write_all(bytes).and_then(|()| out.sync_all());
    drop(out);
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{rel}: {e}"));
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{rel}: {e}")
    })
}

/// The commands the result shows.
pub fn commands(name: &str) -> [String; 2] {
    [
        format!("git am {name}.patch"),
        format!("git apply {name}.diff"),
    ]
}

/// Where Export writes: the native folder picker on Windows; elsewhere a `Petard exports`
/// folder in the home directory. `None` when the person cancelled.
pub fn pick_parent() -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    {
        Ok(rfd::FileDialog::new()
            .set_title("Export the approved revision into…")
            .pick_folder())
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").ok_or("no home directory to export into")?;
        let dir = PathBuf::from(home).join("Petard exports");
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Some(dir))
    }
}

/// Opens `dir` in the system file manager.
pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the export folder is gone",
        ));
    }
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(dir);
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human_sig::{self, test_keys};

    fn file(path: &str, mode: &str, bytes: &[u8]) -> Value {
        json!({
            "path": path,
            "mode": mode,
            "content_base64": human_sig::encode_base64(bytes),
            "sha256": sha256_hex(bytes),
        })
    }

    fn export(files: Vec<Value>, deleted: Vec<&str>) -> Value {
        json!({
            "ok": true,
            "folder": "p1-rev2-0123456789ab",
            "name": "p1-rev2",
            "patch_base64": human_sig::encode_base64(b"From 0 Mon Sep 17 00:00:00 2001\n"),
            "diff_base64": human_sig::encode_base64(b"diff --git a/x b/x\n"),
            "files": files,
            "deleted": deleted,
            "evidence": { "project_id": "p1", "revision": 2, "tree_sha256": "ab" },
        })
    }

    fn sign(bytes: &[u8]) -> Result<Value, String> {
        Ok(human_sig::sign_evidence(&test_keys::human(), bytes))
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-ui-978-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(parent: &Path, e: &Value) -> Result<Written, String> {
        write_export(parent, e, sign, "9.9.9", "2026-12-17T00:00:00Z")
    }

    /// #978: everything lands in a new folder; the evidence signature verifies against the
    /// written bytes with the person's key, and one changed byte fails it.
    #[test]
    fn export_writes_a_new_folder_with_signed_evidence() {
        let parent = temp("ok");
        let e = export(
            vec![
                file("src/a.c", "100644", b"int a;\r\n"),
                file("bin/run.sh", "100755", b"#!/bin/sh\n"),
                file("empty", "100644", b""),
                file("src/alias", "120000", b"a.c"),
                file("deep/x/up", "120000", b"../../src/a.c"),
            ],
            vec!["gone.c"],
        );
        let w = write(&parent, &e).expect("written");
        assert_eq!(w.dir, parent.join("p1-rev2-0123456789ab"));
        assert!(w.not_written.is_empty());
        assert_eq!(
            fs::read(w.dir.join("files/src/a.c")).unwrap(),
            b"int a;\r\n"
        );
        assert_eq!(fs::read(w.dir.join("files/empty")).unwrap(), b"");
        assert!(w.dir.join("p1-rev2.patch").is_file() && w.dir.join("p1-rev2.diff").is_file());
        // Links are listed, never created.
        assert!(fs::symlink_metadata(w.dir.join("files/src/alias")).is_err());
        let manifest: Value =
            serde_json::from_slice(&fs::read(w.dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["deleted"], json!(["gone.c"]));
        assert_eq!(manifest["links"][0]["target"], "a.c");
        let evidence = fs::read(w.dir.join("evidence.json")).unwrap();
        let sig: Value =
            serde_json::from_slice(&fs::read(w.dir.join("evidence.json.sig")).unwrap()).unwrap();
        let public = human_sig::public_key_hex(&test_keys::human());
        assert_eq!(
            human_sig::verify_evidence(&sig, &evidence, Some(&public)),
            Ok(public.clone())
        );
        let mut changed = evidence.clone();
        changed[10] ^= 1;
        assert!(human_sig::verify_evidence(&sig, &changed, None).is_err());
        let parsed: Value = serde_json::from_slice(&evidence).unwrap();
        assert_eq!(parsed["app_version"], "9.9.9");
        assert_eq!(parsed["tree_sha256"], "ab");
        // No temporary file is left behind.
        assert!(fs::read_dir(w.dir.join("files/src")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("tmp")));
        // Never twice into the same folder.
        let again = write(&parent, &e).unwrap_err();
        assert!(again.contains("already exists"), "{again}");
        let _ = fs::remove_dir_all(parent);
    }

    /// #978: nothing can be steered out of the folder: `..`, absolute, drive and UNC
    /// paths, backslashes, `.git`, a link whose target leaves the tree, a folder name
    /// that is a path. Nothing is created when any is refused.
    #[test]
    fn export_refuses_paths_that_leave_the_folder() {
        let parent = temp("escape");
        let bad_files = [
            file("../evil", "100644", b"x"),
            file("a/../../evil", "100644", b"x"),
            file("/etc/evil", "100644", b"x"),
            file("C:/Windows/evil", "100644", b"x"),
            file("c:evil", "100644", b"x"),
            file("\\\\server\\share\\evil", "100644", b"x"),
            file("a\\..\\..\\evil", "100644", b"x"),
            file(".git/hooks/pre-commit", "100755", b"x"),
            file("sub/.Git/config", "100644", b"x"),
            file("a//b", "100644", b"x"),
            file("link", "120000", b"../outside"),
            file("d/link", "120000", b"../../outside"),
            file("link", "120000", b"/etc/passwd"),
            file("link", "120000", b"C:\\Windows"),
            file("link", "120000", b"a/../../x"),
            file("link", "120000", b".git/config"),
            file("x", "040000", b""),
        ];
        for bad in bad_files {
            let e = export(vec![file("ok.c", "100644", b"ok\n"), bad.clone()], vec![]);
            assert!(write(&parent, &e).is_err(), "{bad}");
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 0, "{bad}");
        }
        for bad in ["../gone", "/abs", "C:/x"] {
            let e = export(vec![], vec![bad]);
            assert!(write(&parent, &e).is_err(), "{bad}");
        }
        for folder in ["..", "../up", "a/b", "C:x", "CON", "x."] {
            let mut e = export(vec![], vec![]);
            e["folder"] = json!(folder);
            assert!(write(&parent, &e).is_err(), "{folder}");
        }
        let mut lying = export(vec![file("a", "100644", b"x")], vec![]);
        lying["files"][0]["sha256"] = json!("00");
        assert!(write(&parent, &lying).is_err());
        let twice = export(
            vec![file("A.txt", "100644", b"1"), file("a.txt", "100644", b"2")],
            vec![],
        );
        assert!(write(&parent, &twice).is_err());
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        let _ = fs::remove_dir_all(parent);
    }

    /// #978: names Windows cannot hold are not written to `files/`; the manifest and the
    /// result name them, and the patch, diff and evidence are still written.
    #[test]
    fn windows_invalid_names_are_reported_not_written() {
        for (name, bad) in [
            ("CON", true),
            ("src/aux.c", true),
            ("nul.tar.gz", true),
            ("COM1", true),
            ("lpt9.txt", true),
            ("a:b", true),
            ("x.", true),
            ("x ", true),
            ("q?.c", true),
            ("console.c", false),
            ("COM10", false),
            ("auxiliary.c", false),
        ] {
            assert_eq!(windows_problem(name).is_some(), bad, "{name}");
        }
        let parent = temp("win");
        let e = export(
            vec![
                file("ok.c", "100644", b"ok\n"),
                file("src/aux.c", "100644", b"x\n"),
                file("trail.", "100644", b"y\n"),
            ],
            vec![],
        );
        let w = write(&parent, &e).expect("written");
        let skipped: Vec<&str> = w.not_written.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(skipped, ["src/aux.c", "trail."]);
        assert!(w.dir.join("files/ok.c").is_file());
        assert!(w.dir.join("p1-rev2.patch").is_file() && w.dir.join("evidence.json.sig").is_file());
        let manifest: Value =
            serde_json::from_slice(&fs::read(w.dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["not_written"][0]["path"], "src/aux.c");
        let _ = fs::remove_dir_all(parent);
    }

    /// The folder is new and nothing in it is followed: a link planted where `files/` goes
    /// cannot redirect a write (the folder is created fresh, so there is none), and an
    /// existing folder or link of the same name refuses.
    #[cfg(unix)]
    #[test]
    fn an_existing_link_at_the_folder_name_refuses() {
        let parent = temp("link");
        let outside = temp("link-outside");
        std::os::unix::fs::symlink(&outside, parent.join("p1-rev2-0123456789ab")).unwrap();
        let e = export(vec![file("a.c", "100644", b"x")], vec![]);
        assert!(write(&parent, &e).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        let _ = fs::remove_dir_all(parent);
        let _ = fs::remove_dir_all(outside);
    }
}
