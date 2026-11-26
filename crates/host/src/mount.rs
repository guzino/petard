// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! I2: mount upload zips and GitHub clones into the sandbox workspace.

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Decode a small set of URL-safe/standard base64 (no external crate).
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    if cleaned.len() % 4 == 1 {
        bail!("invalid base64 length");
    }
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    let mut i = 0;
    while i + 4 <= cleaned.len() {
        let a = val(cleaned[i]).ok_or_else(|| anyhow!("bad base64"))?;
        let b = val(cleaned[i + 1]).ok_or_else(|| anyhow!("bad base64"))?;
        let c = val(cleaned[i + 2]).ok_or_else(|| anyhow!("bad base64"))?;
        let d = val(cleaned[i + 3]).ok_or_else(|| anyhow!("bad base64"))?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        i += 4;
    }
    let rem = cleaned.len() - i;
    if rem == 2 {
        let a = val(cleaned[i]).ok_or_else(|| anyhow!("bad base64"))?;
        let b = val(cleaned[i + 1]).ok_or_else(|| anyhow!("bad base64"))?;
        out.push((a << 2) | (b >> 4));
    } else if rem == 3 {
        let a = val(cleaned[i]).ok_or_else(|| anyhow!("bad base64"))?;
        let b = val(cleaned[i + 1]).ok_or_else(|| anyhow!("bad base64"))?;
        let c = val(cleaned[i + 2]).ok_or_else(|| anyhow!("bad base64"))?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
    } else if rem != 0 {
        bail!("invalid base64 remainder");
    }
    Ok(out)
}

pub fn project_dir(workspace: &Path, project_id: &str) -> PathBuf {
    workspace.join("projects").join(project_id)
}

fn safe_rel(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() || path.contains('\0') {
        bail!("source path must be relative to workspace");
    }
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => clean.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("source path must not escape workspace");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty source path");
    }
    Ok(clean)
}

pub fn resolve_zip_path(workspace: &Path, source: &str) -> Result<PathBuf> {
    let rel = safe_rel(source)?;
    let full = workspace.join(&rel);
    if !full.starts_with(workspace) {
        bail!("source escapes workspace");
    }
    if !full.is_file() {
        bail!("zip not found at {}", rel.display());
    }
    Ok(full)
}

pub fn validate_github_url(url: &str) -> Result<String> {
    let u = url.trim();
    if u.is_empty() {
        bail!("empty GitHub URL");
    }
    let lower = u.to_ascii_lowercase();
    // Allow optional userinfo for private repos: https://USER:TOKEN@github.com/...
    let ok = (lower.starts_with("https://github.com/")
        || lower.starts_with("https://www.github.com/")
        || lower.contains("@github.com/"))
        && lower.starts_with("https://")
        && !lower.contains(' ')
        && !lower.contains('<')
        && !u.contains('\n');
    if !ok {
        bail!("only https://github.com/... clone URLs are allowed (use USER:TOKEN@ for private repos)");
    }
    Ok(u.to_string())
}

pub fn prepare_project_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)
            .with_context(|| format!("clear {}", dir.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    Ok(())
}

pub fn extract_zip_file(zip_path: &Path, dest: &Path) -> Result<()> {
    prepare_project_dir(dest)?;
    let status = Command::new("unzip")
        .args(["-q", "-o"])
        .arg(zip_path)
        .arg("-d")
        .arg(dest)
        .status()
        .context("spawn unzip (is unzip installed in the image?)")?;
    if !status.success() {
        bail!("unzip failed with {status}");
    }
    Ok(())
}

pub fn extract_zip_bytes(bytes: &[u8], dest: &Path, workspace: &Path) -> Result<()> {
    prepare_project_dir(dest)?;
    let tmp_dir = workspace.join(".petard").join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let zip_path = tmp_dir.join("upload.zip");
    fs::write(&zip_path, bytes).context("write temp zip")?;
    let result = extract_zip_file(&zip_path, dest);
    let _ = fs::remove_file(&zip_path);
    result
}

pub fn shallow_clone(url: &str, dest: &Path) -> Result<()> {
    prepare_project_dir(dest)?;
    // Clone into a temp sibling then rename so dest ends as the repo root.
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("project dir has no parent"))?;
    let tmp = parent.join(format!(
        ".clone-{}",
        dest.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("tmp")
    ));
    if tmp.exists() {
        fs::remove_dir_all(&tmp).ok();
    }
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", "/tmp")
        .args([
            "clone",
            "--depth",
            "1",
            "--single-branch",
            url,
            tmp.to_str().ok_or_else(|| anyhow!("non-utf8 path"))?,
        ])
        .output()
        .context("spawn git (is git installed in the image?)")?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(&tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        bail!(
            "git clone failed ({}): {}",
            output.status,
            if stderr.is_empty() {
                "no stderr (private repos need https://USER:TOKEN@github.com/...)"
            } else {
                stderr
            }
        );
    }
    if dest.exists() {
        fs::remove_dir_all(dest).ok();
    }
    fs::rename(&tmp, dest).with_context(|| format!("move clone into {}", dest.display()))?;
    Ok(())
}

pub fn count_entries(dir: &Path) -> usize {
    walk_count(dir, 0)
}

fn walk_count(dir: &Path, acc: usize) -> usize {
    let mut n = acc;
    let Ok(rd) = fs::read_dir(dir) else {
        return n;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            n = walk_count(&p, n);
        } else {
            n += 1;
        }
        if n > 10_000 {
            return n;
        }
    }
    n
}
