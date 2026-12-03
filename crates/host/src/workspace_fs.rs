// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! B4: list/read/write files under the active project workspace path.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_READ_BYTES: u64 = 512 * 1024;
const MAX_WRITE_BYTES: usize = 512 * 1024;
const MAX_LIST_ENTRIES: usize = 500;
pub const MAX_READ_LINES: usize = 400;

fn safe_rel(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if path.contains('\0') {
        bail!("path must not contain NUL");
    }
    // Allow "" or "." for project root.
    let trimmed = path.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::new());
    }
    if p.is_absolute() {
        bail!("path must be relative to the project workspace");
    }
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => clean.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path must not escape the project workspace");
            }
        }
    }
    Ok(clean)
}

fn resolve_under_project(project_root: &Path, rel: &str) -> Result<(PathBuf, PathBuf)> {
    let clean = safe_rel(rel)?;
    let full = if clean.as_os_str().is_empty() {
        project_root.to_path_buf()
    } else {
        project_root.join(&clean)
    };
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    // A path that does not exist yet still has to be judged against the
    // canonical project root. Canonicalize the nearest existing ancestor,
    // then put the missing suffix back. Comparing the raw path to a
    // canonical root rejects a new file (Windows `\\?\` prefix, or a
    // root that canonicalize rewrites) before create_dir_all runs.
    let check = jail_check_path(&full);
    if !check.starts_with(&root) && check != root {
        bail!("path escapes project workspace");
    }
    Ok((full, clean))
}

/// Whether `rel` names an existing file or directory under `project_root`.
/// `None` when the path cannot be judged (it escapes the workspace or is malformed).
pub fn path_exists(project_root: &Path, rel: &str) -> Option<bool> {
    resolve_under_project(project_root, rel)
        .ok()
        .map(|(full, _)| full.exists())
}

/// An existing regular file under `project_root` (same jail as reads and writes).
pub fn resolve_existing_file(project_root: &Path, rel: &str) -> Result<PathBuf> {
    let (full, _) = resolve_under_project(project_root, rel)?;
    let meta = fs::metadata(&full).map_err(|_| anyhow!("not found"))?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    Ok(full)
}

/// Path used for the workspace jail. Existing paths are canonical. Missing
/// paths canonicalize the nearest existing ancestor and rejoin the suffix.
fn jail_check_path(full: &Path) -> PathBuf {
    if full.exists() {
        return full.canonicalize().unwrap_or_else(|_| full.to_path_buf());
    }
    let mut missing = Vec::new();
    let mut cursor = full.to_path_buf();
    while !cursor.exists() {
        let Some(name) = cursor.file_name().map(|s| s.to_os_string()) else {
            break;
        };
        missing.push(name);
        match cursor.parent() {
            Some(parent) if parent != cursor => cursor = parent.to_path_buf(),
            _ => break,
        }
    }
    let mut check = if cursor.exists() {
        cursor.canonicalize().unwrap_or(cursor)
    } else {
        cursor
    };
    for name in missing.into_iter().rev() {
        check.push(name);
    }
    check
}

pub fn list_dir(project_root: &Path, rel: &str) -> Result<Value> {
    let (full, clean) = resolve_under_project(project_root, rel)?;
    if !full.exists() {
        bail!("path not found: {}", display_rel(&clean));
    }
    if !full.is_dir() {
        bail!("not a directory: {}", display_rel(&clean));
    }
    let mut entries = Vec::new();
    let rd = fs::read_dir(&full).with_context(|| format!("read_dir {}", full.display()))?;
    for ent in rd {
        if entries.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().to_string();
        let meta = ent.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta
            .as_ref()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        entries.push(json!({
            "name": name,
            "is_dir": is_dir,
            "size": size,
        }));
    }
    entries.sort_by(|a, b| {
        let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        an.cmp(bn)
    });
    Ok(json!({
        "ok": true,
        "path": display_rel(&clean),
        "project_root": project_root.display().to_string(),
        "entries": entries,
        "truncated": entries.len() >= MAX_LIST_ENTRIES,
    }))
}

pub fn read_file(project_root: &Path, rel: &str) -> Result<Value> {
    read_file_range(project_root, rel, None, None)
}

pub fn read_file_range(
    project_root: &Path,
    rel: &str,
    start_line: Option<usize>,
    max_lines: Option<usize>,
) -> Result<Value> {
    if start_line == Some(0) {
        bail!("start_line must be >= 1");
    }
    if max_lines == Some(0) {
        bail!("max_lines must be >= 1");
    }
    let (full, clean) = resolve_under_project(project_root, rel)?;
    if clean.as_os_str().is_empty() {
        bail!("path required for read");
    }
    if !full.is_file() {
        bail!("not a file: {}", display_rel(&clean));
    }
    let meta = fs::metadata(&full)?;
    if meta.len() > MAX_READ_BYTES {
        bail!(
            "file too large ({} bytes; max {})",
            meta.len(),
            MAX_READ_BYTES
        );
    }
    let bytes = fs::read(&full).with_context(|| format!("read {}", full.display()))?;
    let utf8_lossy = bytes.iter().any(|b| *b > 0x7f) && String::from_utf8(bytes.clone()).is_err();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();

    let (content, out_start, out_end, truncated) = if start_line.is_none() && max_lines.is_none() {
        let start = if total_lines == 0 { 0 } else { 1 };
        (text, start, total_lines, false)
    } else {
        let start = start_line.unwrap_or(1);
        let limit = max_lines.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);
        if total_lines == 0 || start > total_lines {
            (String::new(), start, 0, false)
        } else {
            let start_idx = start - 1;
            let end_idx = start_idx.saturating_add(limit).min(total_lines);
            let slice = all_lines[start_idx..end_idx].join("\n");
            (slice, start, end_idx, end_idx < total_lines)
        }
    };

    Ok(json!({
        "ok": true,
        "path": display_rel(&clean),
        "project_root": project_root.display().to_string(),
        "size": bytes.len(),
        "total_lines": total_lines,
        "start_line": out_start,
        "end_line": out_end,
        "truncated": truncated,
        "content": content,
        "utf8_lossy": utf8_lossy,
    }))
}

/// Uniform newline style. Mixed or newline-free text has no style.
#[derive(Clone, Copy)]
enum NewlineStyle {
    Lf,
    Crlf,
}

/// `Some` when every newline in `text` is the same style.
fn newline_style(text: &str) -> Option<NewlineStyle> {
    let crlf = text.matches("\r\n").count();
    let line_feeds = text.matches('\n').count();
    let carriage_returns = text.matches('\r').count();
    if crlf > 0 && line_feeds == crlf && carriage_returns == crlf {
        Some(NewlineStyle::Crlf)
    } else if line_feeds > 0 && carriage_returns == 0 {
        Some(NewlineStyle::Lf)
    } else {
        None
    }
}

/// Rewrite `text` to `style` without doubling an existing CRLF.
fn to_newline_style(text: &str, style: NewlineStyle) -> String {
    match style {
        NewlineStyle::Crlf => text.replace("\r\n", "\n").replace('\n', "\r\n"),
        NewlineStyle::Lf => text.replace("\r\n", "\n"),
    }
}

/// When an exact search misses only because line endings differ, return the
/// search and replacement rewritten to the file's endings.
fn normalized_line_endings(
    existing: &str,
    old_string: &str,
    new_string: &str,
) -> Option<(String, String)> {
    let style = newline_style(existing)?;
    let retry = match style {
        // CRLF file, LF-only search (the ranged-read case: lines() drops CR).
        NewlineStyle::Crlf => old_string.contains('\n') && !old_string.contains('\r'),
        // LF file, CRLF search.
        NewlineStyle::Lf => old_string.contains("\r\n"),
    };
    if !retry {
        return None;
    }
    Some((
        to_newline_style(old_string, style),
        to_newline_style(new_string, style),
    ))
}

pub fn patch_file(
    project_root: &Path,
    rel: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<Value> {
    let (full, clean) = resolve_under_project(project_root, rel)?;
    if clean.as_os_str().is_empty() {
        bail!("path required for patch");
    }
    if !full.is_file() {
        bail!("not a file: {}", display_rel(&clean));
    }
    if old_string.is_empty() {
        bail!("old_string must not be empty");
    }
    if old_string == new_string {
        bail!("new_string must differ from old_string");
    }
    let meta = fs::metadata(&full)?;
    if meta.len() > MAX_READ_BYTES {
        bail!(
            "file too large ({} bytes; max {})",
            meta.len(),
            MAX_READ_BYTES
        );
    }
    let existing =
        fs::read_to_string(&full).with_context(|| format!("read UTF-8 {}", full.display()))?;
    // Exact match first. Only a total miss retries, and only by rewriting the
    // search and replacement to the file's line endings. Disk bytes outside
    // the edit, including the file's own endings, stay as they were.
    let normalized = if existing.contains(old_string) {
        None
    } else {
        normalized_line_endings(&existing, old_string, new_string)
    };
    let (search, replacement) = match &normalized {
        Some((search, replacement)) => (search.as_str(), replacement.as_str()),
        None => (old_string, new_string),
    };
    if search == replacement {
        bail!("new_string must differ from old_string");
    }
    let matches = existing.matches(search).count();
    if matches == 0 {
        bail!("old_string not found in {}", display_rel(&clean));
    }
    if !replace_all && matches > 1 {
        bail!(
            "old_string matched {} times in {}; provide more surrounding context or set replace_all=true",
            matches,
            display_rel(&clean)
        );
    }
    let (updated, replacements) = if replace_all {
        (existing.replace(search, replacement), matches)
    } else {
        (existing.replacen(search, replacement, 1), 1)
    };
    if updated.len() > MAX_WRITE_BYTES {
        bail!(
            "patched content too large ({} bytes; max {})",
            updated.len(),
            MAX_WRITE_BYTES
        );
    }
    fs::write(&full, updated.as_bytes()).with_context(|| format!("write {}", full.display()))?;
    Ok(json!({
        "ok": true,
        "path": display_rel(&clean),
        "project_root": project_root.display().to_string(),
        "replacements": replacements,
        "bytes_written": updated.len(),
    }))
}

pub fn write_file(project_root: &Path, rel: &str, content: &str) -> Result<Value> {
    let (full, clean) = resolve_under_project(project_root, rel)?;
    if clean.as_os_str().is_empty() {
        bail!("path required for write");
    }
    if content.len() > MAX_WRITE_BYTES {
        bail!(
            "content too large ({} bytes; max {})",
            content.len(),
            MAX_WRITE_BYTES
        );
    }
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    fs::write(&full, content.as_bytes()).with_context(|| format!("write {}", full.display()))?;
    Ok(json!({
        "ok": true,
        "path": display_rel(&clean),
        "project_root": project_root.display().to_string(),
        "bytes_written": content.len(),
    }))
}

fn display_rel(clean: &Path) -> String {
    if clean.as_os_str().is_empty() {
        ".".into()
    } else {
        clean.display().to_string().replace('\\', "/")
    }
}

/// Commit id checked out in `project_root/.git` (detached, loose ref, or packed ref).
/// Reads the files directly so the host needs no git binary for review sessions.
pub fn git_head(project_root: &Path) -> Option<String> {
    let git = project_root.join(".git");
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let sha = match head.strip_prefix("ref:") {
        None => head.to_string(),
        Some(r) => {
            let r = r.trim();
            if safe_rel(r).is_err() || !r.starts_with("refs/") {
                return None;
            }
            match fs::read_to_string(git.join(r)) {
                Ok(s) => s.trim().to_string(),
                Err(_) => fs::read_to_string(git.join("packed-refs"))
                    .ok()?
                    .lines()
                    .filter(|l| !l.starts_with('#') && !l.starts_with('^'))
                    .find_map(|l| {
                        let (sha, name) = l.split_once(' ')?;
                        (name.trim() == r).then(|| sha.to_string())
                    })?,
            }
        }
    };
    let is_oid = matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    is_oid.then(|| sha.to_ascii_lowercase())
}

pub fn require_project_root(project: Option<&crate::Project>) -> Result<PathBuf> {
    let p = project.ok_or_else(|| anyhow!("no active project; create one first"))?;
    if p.mount_status != "ready" && p.mount_status != "sandbox_ready" {
        bail!("project mount_status is {}; need ready", p.mount_status);
    }
    let root = PathBuf::from(&p.workspace_path);
    if !root.is_dir() {
        bail!("project workspace_path missing: {}", p.workspace_path);
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-host-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        dir
    }

    #[test]
    fn git_head_resolves_detached_loose_and_packed_refs() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let root = scratch("git-head");
        assert_eq!(git_head(&root.join("missing")), None);

        fs::write(root.join(".git/HEAD"), format!("{}\n", sha.to_uppercase())).unwrap();
        assert_eq!(git_head(&root).as_deref(), Some(sha));

        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".git/refs/heads/main"), format!("{sha}\n")).unwrap();
        assert_eq!(git_head(&root).as_deref(), Some(sha));

        fs::remove_file(root.join(".git/refs/heads/main")).unwrap();
        let packed = format!("# pack-refs with: peeled\n{sha} refs/heads/main\n^ffff\n");
        fs::write(root.join(".git/packed-refs"), packed).unwrap();
        assert_eq!(git_head(&root).as_deref(), Some(sha));

        fs::write(root.join(".git/HEAD"), "ref: refs/heads/unborn\n").unwrap();
        assert_eq!(git_head(&root), None);
        fs::write(root.join(".git/HEAD"), "ref: ../../etc/passwd\n").unwrap();
        assert_eq!(git_head(&root), None);
        fs::write(root.join(".git/HEAD"), "not-a-sha\n").unwrap();
        assert_eq!(git_head(&root), None);
    }

    #[test]
    fn read_file_range_slices_lines_and_reports_metadata() {
        let root = scratch("read-range");
        let body = (1..=10)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(root.join("sample.rs"), &body).unwrap();

        // Backward-compatible default read returns full content and metadata.
        let full = read_file(&root, "sample.rs").unwrap();
        assert_eq!(full["ok"], true);
        assert_eq!(full["content"], body);
        assert_eq!(full["total_lines"], 10);
        assert_eq!(full["start_line"], 1);
        assert_eq!(full["end_line"], 10);
        assert_eq!(full["truncated"], false);

        // Middle slice reports exact bounds and truncated=true.
        let mid = read_file_range(&root, "sample.rs", Some(4), Some(3)).unwrap();
        assert_eq!(mid["content"], "line-4\nline-5\nline-6");
        assert_eq!(mid["total_lines"], 10);
        assert_eq!(mid["start_line"], 4);
        assert_eq!(mid["end_line"], 6);
        assert_eq!(mid["truncated"], true);

        // Tail slice reaches EOF with truncated=false.
        let tail = read_file_range(&root, "sample.rs", Some(9), Some(10)).unwrap();
        assert_eq!(tail["content"], "line-9\nline-10");
        assert_eq!(tail["start_line"], 9);
        assert_eq!(tail["end_line"], 10);
        assert_eq!(tail["truncated"], false);

        // Past-EOF start_line returns empty content without error.
        let past = read_file_range(&root, "sample.rs", Some(50), Some(5)).unwrap();
        assert_eq!(past["content"], "");
        assert_eq!(past["total_lines"], 10);
        assert_eq!(past["start_line"], 50);
        assert_eq!(past["end_line"], 0);
        assert_eq!(past["truncated"], false);

        // Zero start_line / max_lines are rejected.
        assert!(read_file_range(&root, "sample.rs", Some(0), Some(5)).is_err());
        assert!(read_file_range(&root, "sample.rs", Some(1), Some(0)).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn patch_file_enforces_uniqueness_replace_all_and_path_jail() {
        let root = scratch("patch-file");
        fs::write(
            root.join("lib.rs"),
            "let a = foo();\nlet b = foo();\nlet c = bar();\n",
        )
        .unwrap();

        // Unique match succeeds.
        let ok = patch_file(&root, "lib.rs", "let c = bar();", "let c = baz();", false).unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["replacements"], 1);
        assert!(fs::read_to_string(root.join("lib.rs"))
            .unwrap()
            .contains("let c = baz();"));

        // 0-match fails clearly.
        let missing = patch_file(&root, "lib.rs", "does_not_exist", "x", false)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("not found"), "{missing}");

        // Ambiguous match (>1) fails with match count when replace_all=false.
        let ambig = patch_file(&root, "lib.rs", "foo()", "qux()", false)
            .unwrap_err()
            .to_string();
        assert!(ambig.contains("matched 2 times"), "{ambig}");

        // replace_all=true replaces every occurrence.
        let all = patch_file(&root, "lib.rs", "foo()", "qux()", true).unwrap();
        assert_eq!(all["replacements"], 2);
        let text = fs::read_to_string(root.join("lib.rs")).unwrap();
        assert_eq!(text.matches("qux()").count(), 2);

        // Empty old_string and identical new_string are rejected.
        assert!(patch_file(&root, "lib.rs", "", "x", false).is_err());
        assert!(patch_file(&root, "lib.rs", "qux()", "qux()", false).is_err());

        // Path traversal is rejected.
        assert!(patch_file(&root, "../escape.rs", "a", "b", false).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn patch_file_aligns_search_to_file_line_endings() {
        let root = scratch("patch-newlines");

        // CRLF file. A ranged read drops CR, then an LF patch must keep CRLF.
        fs::write(root.join("codec.c"), "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        let ranged = read_file_range(&root, "codec.c", Some(2), Some(2)).unwrap();
        assert_eq!(ranged["content"], "beta\ngamma");
        let patched = patch_file(
            &root,
            "codec.c",
            ranged["content"].as_str().unwrap(),
            "beta\ndelta",
            false,
        )
        .unwrap();
        assert_eq!(patched["replacements"], 1);
        assert_eq!(
            fs::read(root.join("codec.c")).unwrap(),
            b"alpha\r\nbeta\r\ndelta\r\n"
        );

        // Exact CRLF search still wins and is not rewritten.
        fs::write(root.join("exact.c"), "one\r\ntwo\r\n").unwrap();
        patch_file(&root, "exact.c", "one\r\ntwo", "one\r\nTWO", false).unwrap();
        assert_eq!(fs::read(root.join("exact.c")).unwrap(), b"one\r\nTWO\r\n");

        // Ambiguous LF matches on a CRLF file fail unless replace_all.
        fs::write(root.join("dup.c"), "keep foo();\r\nkeep foo();\r\n").unwrap();
        let ambig = patch_file(&root, "dup.c", "keep foo();\n", "keep bar();\n", false)
            .unwrap_err()
            .to_string();
        assert!(ambig.contains("matched 2 times"), "{ambig}");
        assert_eq!(
            fs::read(root.join("dup.c")).unwrap(),
            b"keep foo();\r\nkeep foo();\r\n"
        );
        let all = patch_file(&root, "dup.c", "keep foo();\n", "keep bar();\n", true).unwrap();
        assert_eq!(all["replacements"], 2);
        assert_eq!(
            fs::read(root.join("dup.c")).unwrap(),
            b"keep bar();\r\nkeep bar();\r\n"
        );

        // LF file patched with CRLF strings keeps LF.
        fs::write(root.join("lib.rs"), "alpha\nbeta\ngamma\n").unwrap();
        let lf = patch_file(&root, "lib.rs", "beta\r\ngamma", "beta\r\ndelta", false).unwrap();
        assert_eq!(lf["replacements"], 1);
        assert_eq!(
            fs::read(root.join("lib.rs")).unwrap(),
            b"alpha\nbeta\ndelta\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_file_creates_a_new_file_in_a_new_directory() {
        let root = scratch("write-new");
        let rel = "docs/github-integration-design.md";
        let body = "new file landed\n";
        let written = write_file(&root, rel, body).unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(written["path"], rel);
        let path = root.join(rel);
        assert!(path.is_file(), "new file must appear on disk");
        assert_eq!(fs::read_to_string(&path).unwrap(), body);

        let sibling = "notes.md";
        write_file(&root, sibling, "sibling\n").unwrap();
        assert!(root.join(sibling).is_file());

        let escaped = write_file(&root, "../escape.md", "nope\n").unwrap_err();
        assert!(escaped.to_string().contains("escape"), "{escaped}");
        assert!(!root.join("../escape.md").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
