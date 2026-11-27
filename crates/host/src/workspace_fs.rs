// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! B4: list/read/write files under the active project workspace path.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_READ_BYTES: u64 = 256 * 1024;
const MAX_WRITE_BYTES: usize = 256 * 1024;
const MAX_LIST_ENTRIES: usize = 500;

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
    // If target does not exist yet (write), canonicalize parent.
    let check = if full.exists() {
        full.canonicalize().unwrap_or(full.clone())
    } else if let Some(parent) = full.parent() {
        let parent_c = if parent.exists() {
            parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf())
        } else {
            parent.to_path_buf()
        };
        parent_c.join(full.file_name().unwrap_or_default())
    } else {
        full.clone()
    };
    if !check.starts_with(&root) && check != root {
        bail!("path escapes project workspace");
    }
    Ok((full, clean))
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
    let mut rd = fs::read_dir(&full).with_context(|| format!("read_dir {}", full.display()))?;
    while let Some(ent) = rd.next() {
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
    let text = String::from_utf8_lossy(&bytes).to_string();
    Ok(json!({
        "ok": true,
        "path": display_rel(&clean),
        "project_root": project_root.display().to_string(),
        "size": bytes.len(),
        "content": text,
        "utf8_lossy": bytes.iter().any(|b| *b > 0x7f) && String::from_utf8(bytes.clone()).is_err(),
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
}
