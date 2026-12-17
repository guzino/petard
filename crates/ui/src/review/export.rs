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
//! The app does not take petard-host's word for what it writes: before anything is signed
//! or created it hashes the change set itself and checks that the person's stored approval,
//! under the person's own public key, signs that hash for this project and revision, and
//! that the patch and diff are the ones the evidence names.
//!
//! Every path is checked before anything is created: none may leave the folder (`..`,
//! absolute or UNC paths, backslashes, `.git`), and a link whose target leaves the tree
//! refuses the export. A tree path is never a host path, so `d:notes` is an ordinary name.
//! Links are listed, never created, and nothing is ever read through one. Names Windows
//! cannot hold (reserved device names, `<>:"|?*`, a trailing dot or space) are not written
//! to `files/`; the manifest and the result say which, and the patch and diff still carry
//! them. Everything is written into a new temporary folder next to the final one, which is
//! renamed into place only when complete; a failure removes that temporary folder and
//! nothing else. The final folder must not exist; nothing existing is overwritten or
//! followed.

use crate::human_sig;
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

/// Whom the export must be approved by, and for what.
pub struct Expect<'a> {
    pub project_id: &'a str,
    pub revision: u32,
    /// The person's public key (hex): the app's own signing key.
    pub public_key: &'a str,
}

struct Item {
    path: String,
    mode: String,
    bytes: Vec<u8>,
}

/// A path relative to the tree that cannot leave it: `Err` says why not. A tree path is
/// a git path, never a host path: `d:notes` is a name (Windows cannot hold it, so
/// [`windows_problem`] keeps it out of `files/`), not a drive.
pub fn escape_problem(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("an empty path".into());
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(format!("{path:?} is absolute or uses a backslash"));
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
    human_sig::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

fn b64(value: &Value, what: &str) -> Result<Vec<u8>, String> {
    value
        .as_str()
        .and_then(human_sig::decode_base64_canonical)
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

/// Checks petard-host's answer against the person's approval: the change set (`items`,
/// `deleted`, the evidence's base commit), hashed here, must be the evidence's
/// `tree_sha256` and the hash the stored approval signs with `expect.public_key` for
/// `expect`'s project and revision; the evidence must list exactly these files and
/// deletions, and name the patch and diff by their SHA-256. Returns the hash.
fn verify_answer(
    evidence: &Value,
    expect: &Expect<'_>,
    items: &[Item],
    deleted: &[String],
    patch: &[u8],
    diff: &[u8],
) -> Result<String, String> {
    let refused = |why: String| format!("Export refused: {why}");
    if evidence["project_id"].as_str() != Some(expect.project_id)
        || evidence["revision"].as_u64() != Some(u64::from(expect.revision))
    {
        return Err(refused(format!(
            "petard-host answered for project {} revision {}, not {} revision {}",
            evidence["project_id"], evidence["revision"], expect.project_id, expect.revision
        )));
    }
    let base = evidence["base_commit"]["sha"].as_str().unwrap_or("");
    let mut entries: Vec<human_sig::ChangeEntry> = items
        .iter()
        .map(|i| human_sig::ChangeEntry {
            path: i.path.clone(),
            file: Some((i.mode.clone(), sha256_hex(&i.bytes))),
        })
        .collect();
    entries.extend(deleted.iter().map(|d| human_sig::ChangeEntry {
        path: d.clone(),
        file: None,
    }));
    let hash = human_sig::approval_tree_hash(base, &entries).map_err(refused)?;
    if evidence["tree_sha256"].as_str() != Some(hash.as_str()) {
        return Err(refused(
            "the files do not hash to the tree the evidence names".into(),
        ));
    }
    human_sig::Verifier::new(Some(expect.public_key))
        .verify_stored_approval(
            &evidence["approval"],
            expect.project_id,
            expect.revision,
            &hash,
        )
        .map_err(|r| refused(format!("{} ({})", r.detail, r.error)))?;
    let mut listed: Vec<(String, String, String)> = Vec::new();
    for f in evidence["files"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let field = |k: &str| f[k].as_str().unwrap_or("").to_string();
        listed.push((field("path"), field("mode"), field("sha256")));
    }
    let mut have: Vec<(String, String, String)> = items
        .iter()
        .map(|i| (i.path.clone(), i.mode.clone(), sha256_hex(&i.bytes)))
        .collect();
    listed.sort();
    have.sort();
    let mut gone: Vec<String> = evidence["deleted"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .map(|d| d.as_str().unwrap_or("").to_string())
        .collect();
    gone.sort();
    let mut want_gone = deleted.to_vec();
    want_gone.sort();
    if listed != have || gone != want_gone {
        return Err(refused(
            "the evidence does not list the files and deletions exported".into(),
        ));
    }
    if evidence["patch_sha256"].as_str() != Some(sha256_hex(patch).as_str())
        || evidence["diff_sha256"].as_str() != Some(sha256_hex(diff).as_str())
    {
        return Err(refused(
            "the patch or diff is not the one the evidence names".into(),
        ));
    }
    Ok(hash)
}

/// Writes `export` (petard-host's answer) into a new folder under `parent`. `sign` signs
/// the evidence bytes (the person's key in the app). Nothing is created unless every path
/// passed its checks, the answer matches the person's approval ([`verify_answer`]) and the
/// evidence was signed.
pub fn write_export(
    parent: &Path,
    export: &Value,
    expect: &Expect<'_>,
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
    let mut evidence = export["evidence"].clone();
    if !evidence.is_object() {
        return Err("the export carries no evidence".into());
    }
    verify_answer(&evidence, expect, &items, &deleted, &patch, &diff)?;
    let manifest = json!({
        "changed": changed,
        "links": links,
        "deleted": deleted,
        "not_written": not_written.iter().map(|(p, why)| json!({ "path": p, "reason": why })).collect::<Vec<_>>(),
    });
    let manifest_bytes = pretty(&manifest);

    evidence["exported_at"] = json!(exported_at);
    evidence["app_version"] = json!(app_version);
    evidence["manifest_sha256"] = json!(sha256_hex(&manifest_bytes));
    evidence["patch_file"] = json!(format!("{name}.patch"));
    evidence["diff_file"] = json!(format!("{name}.diff"));
    let evidence_bytes = pretty(&evidence);
    let sig = sign(&evidence_bytes)?;
    let sig_bytes = pretty(&sig);

    let dir = parent.join(&folder);
    let exists = |p: &Path| fs::symlink_metadata(p).is_ok();
    if exists(&dir) {
        return Err(format!(
            "{} already exists; Export never overwrites",
            dir.display()
        ));
    }
    // Everything goes into a new temporary folder next to the final one first. `create_dir`
    // refuses a name that exists, a link included: nothing is reused.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{folder}.petard-export-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir(&tmp).map_err(|e| format!("could not create {}: {e}", tmp.display()))?;
    let write_all = || -> Result<(), String> {
        write_new(&tmp, &format!("{name}.patch"), &patch)?;
        write_new(&tmp, &format!("{name}.diff"), &diff)?;
        fs::create_dir(tmp.join("files")).map_err(|e| format!("files/: {e}"))?;
        for item in &items {
            if item.mode == "120000" || windows_problem(&item.path).is_some() {
                continue;
            }
            write_new(&tmp, &format!("files/{}", item.path), &item.bytes)?;
        }
        write_new(&tmp, "manifest.json", &manifest_bytes)?;
        write_new(&tmp, "evidence.json", &evidence_bytes)?;
        write_new(&tmp, "evidence.json.sig", &sig_bytes)?;
        // Checked again right before the rename: on Unix a rename would replace an empty
        // folder or a link that appeared meanwhile (never write through it).
        if exists(&dir) {
            return Err(format!(
                "{} appeared meanwhile; Export never overwrites",
                dir.display()
            ));
        }
        rename_no_replace(&tmp, &dir).map_err(|e| format!("could not rename into place: {e}"))
    };
    if let Err(e) = write_all() {
        // Only the temporary folder this call created; `remove_dir_all` follows no link.
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!(
            "Export stopped; nothing was left in {}: {e}",
            parent.display()
        ));
    }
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
    // Each part must be one plain name here too (`c:x` is a drive prefix on Windows, so a
    // join would leave `root`): the callers skip such names before writing.
    if parts.iter().any(|p| {
        let mut c = Path::new(p).components();
        !matches!(
            (c.next(), c.next()),
            (Some(std::path::Component::Normal(_)), None)
        )
    }) {
        return Err(format!("{rel}: not a plain relative path here"));
    }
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
    rename_no_replace(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{rel}: {e}")
    })
}

/// `p` as a NUL-terminated wide string in verbatim form (`\\?\C:\...`, or
/// `\\?\UNC\server\share\...` for a share), built from the absolute, normalised path.
/// `std::fs` adds this prefix itself; a raw `MoveFileExW` call does not, so a plain path
/// past 260 characters would fail with "path not found" (#1009 review).
#[cfg(windows)]
fn verbatim_wide(p: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    // `absolute` normalises `.`/`..` and separators the way GetFullPathNameW does, which a
    // verbatim path no longer gets from the OS.
    let abs: Vec<u16> = std::path::absolute(p)?.as_os_str().encode_wide().collect();
    let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let mut out = if abs.starts_with(&w(r"\\?\")) || abs.starts_with(&w(r"\\.\")) {
        abs
    } else if let Some(share) = abs.strip_prefix(&w(r"\\")[..]) {
        [w(r"\\?\UNC\"), share.to_vec()].concat()
    } else {
        [w(r"\\?\"), abs].concat()
    };
    out.push(0);
    Ok(out)
}

/// Moves `from` to `to` in one step that fails when anything already exists at `to` (an
/// empty folder, a file or a link that appeared after the check): `fs::rename` replaces an
/// empty folder or a file there (#978 follow-up).
#[cfg(windows)]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let (from_w, to_w) = (verbatim_wide(from)?, verbatim_wide(to)?);
    // Without MOVEFILE_REPLACE_EXISTING the move fails if `to` exists, a folder included.
    // SAFETY: both are NUL-terminated wide strings that outlive the call.
    let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// See the Windows version. Linux has `renameat2(RENAME_NOREPLACE)`; where the kernel or
/// file system lacks it, a file is linked into place (which never replaces) and a folder
/// falls back to a check and a rename.
#[cfg(unix)]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| {
            std::ffi::CString::new(p.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
        };
        let (from_c, to_c) = (c(from)?, c(to)?);
        // SAFETY: both are NUL-terminated paths that outlive the call.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from_c.as_ptr(),
                libc::AT_FDCWD,
                to_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(err);
        }
    }
    if fs::symlink_metadata(from)?.is_dir() {
        if fs::symlink_metadata(to).is_ok() {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
        }
        fs::rename(from, to)
    } else {
        fs::hard_link(from, to)?;
        fs::remove_file(from)
    }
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

/// Where the folder came from when no folder was picked: off Windows there is no picker
/// and every export goes to `~/Petard exports`, so the result sheet says so.
pub fn destination_note() -> Option<&'static str> {
    if cfg!(windows) {
        None
    } else {
        Some("No folder picker on this system: exports always go to ~/Petard exports.")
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

    /// #978 follow-up: the final rename never replaces what appeared at the name meanwhile
    /// (an empty folder or a file), for the export folder and for each file in it.
    #[cfg(windows)]
    #[test]
    fn verbatim_paths_cover_drives_shares_and_dot_segments() {
        let s = |p: &str| {
            let w = verbatim_wide(Path::new(p)).unwrap();
            String::from_utf16(&w[..w.len() - 1]).unwrap()
        };
        assert_eq!(s(r"C:\a\.\b\..\c"), r"\\?\C:\a\c");
        assert_eq!(s("C:/a/b"), r"\\?\C:\a\b");
        assert_eq!(s(r"\\server\share\x"), r"\\?\UNC\server\share\x");
        assert_eq!(s(r"\\?\C:\already"), r"\\?\C:\already");
        assert!(s("relative").starts_with(r"\\?\") && s("relative").ends_with(r"\relative"));
    }

    #[test]
    fn the_final_rename_never_replaces_what_appeared() {
        let base =
            std::env::temp_dir().join(format!("petard-export-noreplace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // A folder onto an empty folder that appeared at the final name.
        let tmp = base.join(".tmp-folder");
        fs::create_dir(&tmp).unwrap();
        fs::write(tmp.join("a.patch"), b"patch").unwrap();
        let empty = base.join("export-empty");
        fs::create_dir(&empty).unwrap();
        assert!(
            rename_no_replace(&tmp, &empty).is_err(),
            "replaced an empty folder"
        );
        assert!(tmp.join("a.patch").exists(), "the temporary folder stays");
        assert_eq!(
            fs::read_dir(&empty).unwrap().count(),
            0,
            "the folder stays empty"
        );
        // A file onto a file.
        let src = base.join(".tmp-file");
        fs::write(&src, b"new").unwrap();
        let existing = base.join("existing.txt");
        fs::write(&existing, b"theirs").unwrap();
        assert!(
            rename_no_replace(&src, &existing).is_err(),
            "replaced a file"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"theirs");
        // A folder onto a file.
        let file_at = base.join("export-file");
        fs::write(&file_at, b"x").unwrap();
        assert!(rename_no_replace(&tmp, &file_at).is_err());
        assert_eq!(fs::read(&file_at).unwrap(), b"x");
        // A free name works, for a folder and a file.
        let free = base.join("export-free");
        rename_no_replace(&tmp, &free).unwrap();
        assert_eq!(fs::read(free.join("a.patch")).unwrap(), b"patch");
        rename_no_replace(&src, &base.join("free.txt")).unwrap();
        // #1009 review: past 260 characters (deep `node_modules`-style paths), for a folder
        // and a file, and still never onto what is there.
        let mut deep = base.join("long");
        while deep.as_os_str().len() < 320 {
            deep.push("node_modules_package_with_a_long_name");
        }
        fs::create_dir_all(&deep).unwrap();
        let tmp = deep.join(".tmp-export-folder");
        fs::create_dir(&tmp).unwrap();
        fs::write(tmp.join("a.patch"), b"patch").unwrap();
        let fin = deep.join("export-final");
        rename_no_replace(&tmp, &fin).expect("a folder past 260 characters");
        assert_eq!(fs::read(fin.join("a.patch")).unwrap(), b"patch");
        let f1 = fin.join(".a.patch.tmp");
        fs::write(&f1, b"new").unwrap();
        rename_no_replace(&f1, &fin.join("b.patch")).expect("a file past 260 characters");
        let f2 = fin.join(".c.tmp");
        fs::write(&f2, b"new").unwrap();
        assert!(
            rename_no_replace(&f2, &fin.join("a.patch")).is_err(),
            "replaced a long-path file"
        );
        assert_eq!(fs::read(fin.join("a.patch")).unwrap(), b"patch");
        let _ = fs::remove_dir_all(&base);
    }

    fn file(path: &str, mode: &str, bytes: &[u8]) -> Value {
        json!({
            "path": path,
            "mode": mode,
            "content_base64": human_sig::encode_base64(bytes),
            "sha256": sha256_hex(bytes),
        })
    }

    const PATCH: &[u8] = b"From 0 Mon Sep 17 00:00:00 2001\n";
    const DIFF: &[u8] = b"diff --git a/x b/x\n";
    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The person's signed approve of `tree` for p1 rev 2, as control stores it.
    fn approval(
        key: &ring::signature::Ed25519KeyPair,
        project: &str,
        rev: u32,
        tree: &str,
    ) -> Value {
        let body = human_sig::approval_body(project, rev, tree, Value::Null).to_string();
        let h = human_sig::sign(
            key,
            "POST",
            human_sig::APPROVE_TARGET,
            body.as_bytes(),
            human_sig::now_secs(),
        );
        human_sig::stored_approval("POST", human_sig::APPROVE_TARGET, &body, |name| {
            h.pairs()
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        })
    }

    /// An answer as petard-host builds it, approved by the person's (test) key.
    fn export(files: Vec<Value>, deleted: Vec<&str>) -> Value {
        let mut e = json!({
            "ok": true,
            "folder": "p1-rev2-0123456789ab",
            "name": "p1-rev2",
            "patch_base64": human_sig::encode_base64(PATCH),
            "diff_base64": human_sig::encode_base64(DIFF),
            "files": files,
            "deleted": deleted,
        });
        seal(&mut e, &test_keys::human());
        e
    }

    /// Recomputes the evidence for `e`'s files and signs its approval with `key`.
    fn seal(e: &mut Value, key: &ring::signature::Ed25519KeyPair) {
        let snapshot = json!({ "base_sha": BASE, "files": e["files"], "deleted": e["deleted"] });
        let tree = human_sig::export_tree_hash(&snapshot).unwrap_or_default();
        let listed: Vec<Value> = e["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| json!({ "path": f["path"], "mode": f["mode"], "sha256": f["sha256"] }))
            .collect();
        e["evidence"] = json!({
            "project_id": "p1",
            "revision": 2,
            "tree_sha256": tree,
            "base_commit": { "sha": BASE, "subject": "base" },
            "approval": approval(key, "p1", 2, &tree),
            "files": listed,
            "deleted": e["deleted"],
            "patch_sha256": sha256_hex(PATCH),
            "diff_sha256": sha256_hex(DIFF),
        });
    }

    fn expect(public_key: &str) -> Expect<'_> {
        Expect {
            project_id: "p1",
            revision: 2,
            public_key,
        }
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
        let public = human_sig::public_key_hex(&test_keys::human());
        write_export(
            parent,
            e,
            &expect(&public),
            sign,
            "9.9.9",
            "2026-12-17T00:00:00Z",
        )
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
        assert_eq!(parsed["tree_sha256"], e["evidence"]["tree_sha256"]);
        // No temporary file or folder is left behind.
        assert!(fs::read_dir(w.dir.join("files/src")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("tmp")));
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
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
        for bad in ["../gone", "/abs", "a\\b"] {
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
        seal(&mut lying, &test_keys::human());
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
                // A tree name, not a drive (#978 review): listed, never a refusal.
                file("d:notes", "100644", b"n\n"),
                file("C:/Windows/x", "100644", b"w\n"),
            ],
            vec!["e:gone"],
        );
        let w = write(&parent, &e).expect("written");
        let skipped: Vec<&str> = w.not_written.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(skipped, ["src/aux.c", "trail.", "d:notes", "C:/Windows/x"]);
        assert!(!parent.join("notes").exists() && !Path::new("C:/Windows/x").is_file());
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

    /// #978 review: the app does not trust petard-host. A forged answer (files that are
    /// not the approved tree, another key's approval, another project or revision, a
    /// tampered evidence list, patch or diff) is refused before anything is signed or
    /// created.
    #[test]
    fn a_forged_host_answer_is_refused_before_anything_is_written() {
        let parent = temp("forged");
        let signed = std::cell::Cell::new(0);
        let counting = |b: &[u8]| {
            signed.set(signed.get() + 1);
            sign(b)
        };
        let public = human_sig::public_key_hex(&test_keys::human());
        let good = export(vec![file("a.c", "100644", b"ok\n")], vec!["old.c"]);
        let mut forged = Vec::new();
        // Different bytes, evidence recomputed, but the approval is for the old tree.
        let mut swapped = good.clone();
        swapped["files"][0] = file("a.c", "100644", b"evil\n");
        let mut ev = good["evidence"].clone();
        let mut fake = swapped.clone();
        seal(&mut fake, &test_keys::human());
        ev["tree_sha256"] = fake["evidence"]["tree_sha256"].clone();
        ev["files"] = fake["evidence"]["files"].clone();
        swapped["evidence"] = ev;
        forged.push(("other bytes", swapped));
        // Sealed with another key.
        let mut other = good.clone();
        seal(&mut other, &test_keys::other());
        forged.push(("another key", other));
        // Another project or revision.
        let mut project = good.clone();
        project["evidence"]["project_id"] = json!("p2");
        forged.push(("another project", project));
        let mut rev = good.clone();
        rev["evidence"]["revision"] = json!(3);
        forged.push(("another revision", rev));
        // A deletion dropped from the answer.
        let mut kept = good.clone();
        kept["deleted"] = json!([]);
        forged.push(("deletion dropped", kept));
        // No approval at all.
        let mut none = good.clone();
        none["evidence"]["approval"] = Value::Null;
        forged.push(("no approval", none));
        // Patch or diff not the ones named.
        let mut patch = good.clone();
        patch["patch_base64"] = json!(human_sig::encode_base64(b"From x\n"));
        forged.push(("patch", patch));
        let mut diff = good.clone();
        diff["diff_base64"] = json!(human_sig::encode_base64(b"diff x\n"));
        forged.push(("diff", diff));
        // The evidence lists a file the answer does not carry.
        let mut listed = good.clone();
        listed["evidence"]["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "path": "z", "mode": "100644", "sha256": "00" }));
        forged.push(("evidence list", listed));
        for (what, e) in forged {
            let err = write_export(&parent, &e, &expect(&public), counting, "9", "t").unwrap_err();
            assert!(err.starts_with("Export refused"), "{what}: {err}");
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 0, "{what}");
        }
        assert_eq!(signed.get(), 0, "nothing was signed");
        // The genuine answer under another person's key is refused too.
        let theirs = human_sig::public_key_hex(&test_keys::other());
        assert!(write_export(&parent, &good, &expect(&theirs), sign, "9", "t").is_err());
        assert!(write(&parent, &good).is_ok());
        let _ = fs::remove_dir_all(parent);
    }

    /// #978 review: a write that fails half way leaves no partial folder: everything goes
    /// into a temporary sibling, which is removed, and the final name never appears.
    #[test]
    fn a_failed_write_leaves_no_partial_folder() {
        let parent = temp("partial");
        // The patch, diff and `a.c` are written; then a name too long for any file system.
        let long = "x".repeat(300);
        let e = export(
            vec![file("a.c", "100644", b"1"), file(&long, "100644", b"2")],
            vec![],
        );
        let err = write(&parent, &e).unwrap_err();
        assert!(err.contains("nothing was left"), "{err}");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        let _ = fs::remove_dir_all(parent);
    }
}
