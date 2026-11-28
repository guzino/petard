// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! I2 / B1: mount upload zips and credential-safe HTTPS git clones into the sandbox workspace.

use anyhow::{anyhow, bail, Context, Result};
use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Ephemeral clone credentials. Never serialized and never printed in `Debug`.
#[derive(Clone)]
pub struct CloneAuth {
    pub username: String,
    pub token: String,
}

impl fmt::Debug for CloneAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloneAuth")
            .field("username", &self.username)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct SanitizedUrl {
    pub clean_url: String,
    pub host: String,
    pub inline_auth: Option<CloneAuth>,
}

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

fn is_forbidden_host(host: &str) -> bool {
    let lower = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || (o[0] == 100 && (64..=127).contains(&o[1]))
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg0 & 0xfe00) == 0xfc00
                    || (seg0 & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Validates any HTTPS Git clone URL, strips any embedded `user:pass@` userinfo into
/// ephemeral `inline_auth`, and rejects flag injection and loopback/private SSRF targets.
pub fn validate_clone_url(url: &str) -> Result<SanitizedUrl> {
    let u = url.trim();
    if u.is_empty() {
        bail!("empty repository URL");
    }
    if u.starts_with('-')
        || u.chars().any(|c| c.is_whitespace() || c.is_control())
        || u.contains('<')
        || u.contains('>')
    {
        bail!("repository URL contains invalid characters");
    }
    let Some(rest) = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("HTTPS://"))
    else {
        bail!("only https:// repository URLs are allowed");
    };
    let Some((authority, path_raw)) = rest.split_once('/') else {
        bail!("repository URL must include a repository path");
    };
    if path_raw.is_empty() || path_raw == "/" {
        bail!("repository URL must include a repository path");
    }
    let (inline_auth, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            let auth = if let Some((user, pass)) = userinfo.split_once(':') {
                if pass.is_empty() {
                    None
                } else {
                    Some(CloneAuth {
                        username: if user.is_empty() {
                            "x-access-token".into()
                        } else {
                            user.to_string()
                        },
                        token: pass.to_string(),
                    })
                }
            } else if !userinfo.is_empty() {
                Some(CloneAuth {
                    username: "x-access-token".into(),
                    token: userinfo.to_string(),
                })
            } else {
                None
            };
            (auth, hp)
        }
        None => (None, authority),
    };
    if host_port.is_empty() {
        bail!("repository URL is missing a host");
    }
    let host = if host_port.starts_with('[') {
        match host_port.split_once(']') {
            Some((h, _)) => format!("{h}]"),
            None => bail!("malformed IPv6 host"),
        }
    } else {
        host_port
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
            .to_string()
    };
    if is_forbidden_host(&host) {
        bail!("repository host {host:?} is not allowed (loopback/private network blocked)");
    }
    if !host.contains('.') && !host.starts_with('[') {
        bail!("repository host must be a valid domain name");
    }
    // Strip query string/fragment from stored clean URL so query tokens never persist.
    let no_query = path_raw.split_once('?').map(|(p, _)| p).unwrap_or(path_raw);
    let clean_path = no_query.split_once('#').map(|(p, _)| p).unwrap_or(no_query);
    let clean_url = format!("https://{host_port}/{clean_path}");
    Ok(SanitizedUrl {
        clean_url,
        host: host.to_ascii_lowercase(),
        inline_auth,
    })
}

/// Validates a GitHub HTTPS URL and strips any embedded credentials into ephemeral `inline_auth`.
pub fn validate_github_url(url: &str) -> Result<SanitizedUrl> {
    let parsed = validate_clone_url(url)?;
    if parsed.host != "github.com" && parsed.host != "www.github.com" {
        bail!("only https://github.com/... clone URLs are allowed for kind=github (use kind=clone for other HTTPS hosts)");
    }
    Ok(parsed)
}

/// Scrubs any secret token and any `https://user:pass@` userinfo from log/error text.
pub fn strip_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(tok) = secret.filter(|s| !s.is_empty()) {
        out = out.replace(tok, "[REDACTED]");
    }
    let mut scrubbed = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(idx) = rest.find("https://") {
        scrubbed.push_str(&rest[..idx + 8]);
        rest = &rest[idx + 8..];
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == ')')
            .unwrap_or(rest.len());
        let segment = &rest[..end];
        if let Some((_, after_at)) = segment.split_once('@') {
            scrubbed.push_str("[REDACTED]@");
            scrubbed.push_str(after_at);
        } else {
            scrubbed.push_str(segment);
        }
        rest = &rest[end..];
    }
    scrubbed.push_str(rest);
    scrubbed
}

pub fn prepare_project_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("clear {}", dir.display()))?;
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

struct AskPassGuard {
    path: PathBuf,
}

impl AskPassGuard {
    fn create() -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "petard-askpass-{}-{n}.sh",
            std::process::id()
        ));
        let script = "#!/bin/sh\ncase \"$1\" in\n  *Username*|*username*) printf '%s\\n' \"$PETARD_GIT_USER\" ;;\n  *) printf '%s\\n' \"$PETARD_GIT_PASS\" ;;\nesac\n";
        fs::write(&path, script).with_context(|| format!("write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("chmod {}", path.display()))?;
        }
        Ok(Self { path })
    }
}

impl Drop for AskPassGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Credential-safe asynchronous `git clone` into `dest`.
/// Never places tokens on argv or in `.git/config`, and scrubs tokens from stderr.
pub async fn clone_repo(
    clean_url: &str,
    dest: &Path,
    branch: Option<&str>,
    depth: Option<u32>,
    auth: Option<&CloneAuth>,
) -> Result<()> {
    if let Some(b) = branch {
        let b = b.trim();
        if b.starts_with('-') || b.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("invalid branch name");
        }
    }
    prepare_project_dir(dest)?;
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

    let askpass = if auth.is_some() {
        Some(AskPassGuard::create()?)
    } else {
        None
    };

    let mut cmd = tokio::process::Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", "/tmp");
    if let (Some(a), Some(guard)) = (auth, askpass.as_ref()) {
        cmd.env("GIT_ASKPASS", &guard.path)
            .env("PETARD_GIT_USER", &a.username)
            .env("PETARD_GIT_PASS", &a.token);
    }

    let mut args: Vec<String> = vec!["clone".into()];
    let eff_depth = depth.unwrap_or(1);
    if eff_depth > 0 {
        args.push("--depth".into());
        args.push(eff_depth.to_string());
        args.push("--single-branch".into());
    }
    if let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--branch".into());
        args.push(b.to_string());
    }
    args.push("--".into());
    args.push(clean_url.to_string());
    args.push(
        tmp.to_str()
            .ok_or_else(|| anyhow!("non-utf8 path"))?
            .to_string(),
    );
    cmd.args(&args);

    let output = tokio::time::timeout(CLONE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            let _ = fs::remove_dir_all(&tmp);
            anyhow!("git clone timed out after {}s", CLONE_TIMEOUT.as_secs())
        })?
        .context("spawn git (is git installed in the image?)")?;
    drop(askpass);

    if !output.status.success() {
        let _ = fs::remove_dir_all(&tmp);
        let raw_stderr = String::from_utf8_lossy(&output.stderr);
        let scrubbed = strip_secret(raw_stderr.trim(), auth.map(|a| a.token.as_str()));
        bail!(
            "git clone failed ({}): {}",
            output.status,
            if scrubbed.is_empty() {
                "no stderr (private repos require ephemeral auth credentials)"
            } else {
                &scrubbed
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_clone_url_sanitizes_userinfo_and_allows_non_github_https() {
        let parsed = validate_clone_url("https://alice:ghp_SuperSecretToken123@gitlab.com/org/repo.git?token=abc")
            .unwrap();
        assert_eq!(parsed.clean_url, "https://gitlab.com/org/repo.git");
        assert!(!parsed.clean_url.contains("SuperSecretToken"));
        assert!(!parsed.clean_url.contains("token=abc"));
        let auth = parsed.inline_auth.expect("inline auth extracted");
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.token, "ghp_SuperSecretToken123");
        assert!(!format!("{auth:?}").contains("SuperSecretToken"));
    }

    #[test]
    fn validate_clone_url_blocks_ssrf_and_flag_injection() {
        for bad in [
            "--upload-pack=evil",
            "file:///etc/passwd",
            "ext::sh -c id",
            "http://github.com/org/repo.git",
            "https://127.0.0.1/org/repo.git",
            "https://localhost:8443/org/repo.git",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.5/internal/repo.git",
            "https://192.168.1.1/repo.git",
            "https://[::1]/repo.git",
            "https://github.com/",
        ] {
            assert!(validate_clone_url(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn strip_secret_scrubs_token_and_userinfo() {
        let err = "fatal: repository 'https://alice:tok_999@github.com/a/b.git' not found (tok_999)";
        let clean = strip_secret(err, Some("tok_999"));
        assert!(!clean.contains("tok_999"), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");
    }

    #[test]
    fn askpass_guard_removes_script_on_drop() {
        let path = {
            let g = AskPassGuard::create().unwrap();
            assert!(g.path.is_file());
            g.path.clone()
        };
        assert!(!path.exists(), "AskPassGuard must unlink script on drop");
    }
}
