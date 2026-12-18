// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! I2 / B1 / B2: mount mapped local folders, upload zips, and credential-safe HTTPS git clones
//! into the sandbox workspace.

use anyhow::{anyhow, bail, Context, Result};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum compressed HTTP body size for `POST /project/upload` (64 MiB).
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of entries allowed inside an uploaded zip archive.
pub const MAX_ZIP_ENTRIES: usize = 10_000;
/// Maximum total uncompressed bytes extracted from a zip archive (256 MiB).
pub const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum uncompressed bytes for a single file inside a zip archive (64 MiB).
pub const MAX_ZIP_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct ZipLimits {
    pub max_entries: usize,
    pub max_uncompressed_bytes: u64,
    pub max_file_bytes: u64,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_ZIP_ENTRIES,
            max_uncompressed_bytes: MAX_ZIP_UNCOMPRESSED_BYTES,
            max_file_bytes: MAX_ZIP_FILE_BYTES,
        }
    }
}

#[derive(Debug)]
pub enum ZipError {
    TooLarge(String),
    UnsafePath(String),
    Invalid(String),
}

impl fmt::Display for ZipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(m) | Self::UnsafePath(m) | Self::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ZipError {}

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

impl Drop for CloneAuth {
    fn drop(&mut self) {
        let mut token = std::mem::take(&mut self.token);
        let mut bytes = std::mem::take(&mut token).into_bytes();
        for byte in bytes.iter_mut() {
            // SAFETY: `byte` points at an initialized byte of this secret buffer.
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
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
    let ws_canon = fs::canonicalize(workspace)
        .with_context(|| format!("workspace not accessible: {}", workspace.display()))?;
    let full = ws_canon.join(&rel);
    if !full.is_file() {
        bail!("zip not found at {}", rel.display());
    }
    let canon =
        fs::canonicalize(&full).with_context(|| format!("resolve zip {}", rel.display()))?;
    if !canon.starts_with(&ws_canon) {
        bail!("source escapes workspace");
    }
    Ok(canon)
}

/// Resolves a mapped local project directory inside the canonicalized workspace mount.
///
/// Accepts either a workspace-relative path (e.g. `my-repo`) or an absolute path inside the
/// mounted workspace (e.g. `/workspace/my-repo`). Rejects traversal (`..`), NUL bytes, symlinks
/// escaping the workspace, non-directories, and reserved workspace root/metadata paths.
pub fn resolve_local_dir(workspace: &Path, source: &str) -> Result<PathBuf> {
    let raw = source.trim();
    if raw.is_empty() {
        bail!("local source path must not be empty");
    }
    if raw.contains('\0') {
        bail!("local source path contains invalid NUL byte");
    }
    let p = Path::new(raw);
    for c in p.components() {
        match c {
            Component::ParentDir => {
                bail!("local source path must not contain '..' traversal");
            }
            Component::Prefix(_) => {
                bail!("local source path must not contain a drive prefix");
            }
            Component::Normal(_) | Component::CurDir | Component::RootDir => {}
        }
    }
    let ws_canon = fs::canonicalize(workspace)
        .with_context(|| format!("workspace root not accessible: {}", workspace.display()))?;
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        ws_canon.join(p)
    };
    if !candidate.exists() {
        bail!("local directory not found inside workspace: {raw}");
    }
    let target_canon =
        fs::canonicalize(&candidate).with_context(|| format!("resolve local directory {raw}"))?;
    if !target_canon.starts_with(&ws_canon) {
        bail!("local path escapes allowed workspace mount");
    }
    if target_canon == ws_canon {
        bail!("local path must point to a subdirectory inside workspace, not workspace root");
    }
    let reserved_meta = ws_canon.join(".petard");
    if target_canon == reserved_meta || target_canon.starts_with(&reserved_meta) {
        bail!("local path must not point inside reserved .petard metadata directory");
    }
    if target_canon == ws_canon.join("projects") {
        bail!("local path must point to a specific project directory, not projects root");
    }
    if !target_canon.is_dir() {
        bail!("local path is not a directory: {raw}");
    }
    Ok(target_canon)
}

fn is_forbidden_host(host: &str) -> bool {
    let lower = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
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

fn validate_zip_entry_path(raw_name: &str) -> std::result::Result<PathBuf, ZipError> {
    if raw_name.is_empty() || raw_name.contains('\0') {
        return Err(ZipError::UnsafePath(
            "zip entry contains empty or NUL path".into(),
        ));
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(ZipError::UnsafePath(format!(
            "zip entry uses absolute path: {raw_name}"
        )));
    }
    // Reject Windows drive letters like C:\foo even on Linux hosts.
    let bytes = raw_name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ZipError::UnsafePath(format!(
            "zip entry uses drive prefix: {raw_name}"
        )));
    }
    let normalized = raw_name.replace('\\', "/");
    let mut clean = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ZipError::UnsafePath(format!(
                "zip-slip traversal rejected: {raw_name}"
            )));
        }
        clean.push(part);
    }
    if clean.as_os_str().is_empty() {
        return Err(ZipError::UnsafePath(format!(
            "zip entry resolves to empty path: {raw_name}"
        )));
    }
    Ok(clean)
}

/// Safely extracts a zip archive into `dest` with zip-slip, symlink, entry-count, and
/// streaming uncompressed size (zip-bomb) guards. Returns the count of extracted files.
pub fn extract_zip_file_with_limits(
    zip_path: &Path,
    dest: &Path,
    limits: ZipLimits,
) -> std::result::Result<usize, ZipError> {
    prepare_project_dir(dest).map_err(|e| ZipError::Invalid(format!("{e:#}")))?;
    let res = extract_zip_inner(zip_path, dest, limits);
    if res.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    res
}

fn extract_zip_inner(
    zip_path: &Path,
    dest: &Path,
    limits: ZipLimits,
) -> std::result::Result<usize, ZipError> {
    let file = fs::File::open(zip_path)
        .map_err(|e| ZipError::Invalid(format!("open zip {}: {e}", zip_path.display())))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ZipError::Invalid(format!("invalid zip archive: {e}")))?;

    if archive.len() > limits.max_entries {
        return Err(ZipError::TooLarge(format!(
            "zip archive exceeds maximum entry limit ({} > {})",
            archive.len(),
            limits.max_entries
        )));
    }

    let dest_canon = fs::canonicalize(dest)
        .map_err(|e| ZipError::Invalid(format!("canonicalize {}: {e}", dest.display())))?;
    let mut total_uncompressed: u64 = 0;
    let mut file_count: usize = 0;
    let mut buf = [0u8; 32 * 1024];

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ZipError::Invalid(format!("read zip entry #{i}: {e}")))?;
        let raw_name = entry.name().to_string();

        // Reject symbolic links (both zip crate's is_symlink and POSIX S_IFLNK = 0o120000).
        if entry.is_symlink()
            || entry
                .unix_mode()
                .map(|m| (m & 0o170000) == 0o120000)
                .unwrap_or(false)
        {
            return Err(ZipError::UnsafePath(format!(
                "symlinks are not allowed in zip archive: {raw_name}"
            )));
        }

        // Validate both our explicit path check and zip crate's enclosed_name().
        let rel = validate_zip_entry_path(&raw_name)?;
        if entry.enclosed_name().is_none() {
            return Err(ZipError::UnsafePath(format!(
                "zip-slip path rejected: {raw_name}"
            )));
        }

        let out_path = dest_canon.join(&rel);
        if entry.is_dir() || raw_name.ends_with('/') {
            fs::create_dir_all(&out_path)
                .map_err(|e| ZipError::Invalid(format!("mkdir {}: {e}", rel.display())))?;
            let dir_canon = fs::canonicalize(&out_path)
                .map_err(|e| ZipError::Invalid(format!("verify dir {}: {e}", rel.display())))?;
            if !dir_canon.starts_with(&dest_canon) {
                return Err(ZipError::UnsafePath(format!(
                    "extracted directory escapes project root: {raw_name}"
                )));
            }
            continue;
        }

        let declared_size = entry.size();
        if declared_size > limits.max_file_bytes {
            return Err(ZipError::TooLarge(format!(
                "zip entry {raw_name} exceeds max file size ({declared_size} > {} bytes)",
                limits.max_file_bytes
            )));
        }
        if total_uncompressed.saturating_add(declared_size) > limits.max_uncompressed_bytes {
            return Err(ZipError::TooLarge(format!(
                "zip archive exceeds max uncompressed size ({} bytes)",
                limits.max_uncompressed_bytes
            )));
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ZipError::Invalid(format!("mkdir parent for {}: {e}", rel.display()))
            })?;
            let parent_canon = fs::canonicalize(parent).map_err(|e| {
                ZipError::Invalid(format!("verify parent for {}: {e}", rel.display()))
            })?;
            if !parent_canon.starts_with(&dest_canon) {
                return Err(ZipError::UnsafePath(format!(
                    "extracted file parent escapes project root: {raw_name}"
                )));
            }
        }

        let mut out_file = fs::File::create(&out_path)
            .map_err(|e| ZipError::Invalid(format!("create {}: {e}", rel.display())))?;
        let mut written_file: u64 = 0;
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| ZipError::Invalid(format!("decompress {raw_name}: {e}")))?;
            if n == 0 {
                break;
            }
            written_file = written_file.saturating_add(n as u64);
            total_uncompressed = total_uncompressed.saturating_add(n as u64);
            if written_file > limits.max_file_bytes {
                return Err(ZipError::TooLarge(format!(
                    "zip entry {raw_name} exceeded max uncompressed file size ({} bytes)",
                    limits.max_file_bytes
                )));
            }
            if total_uncompressed > limits.max_uncompressed_bytes {
                return Err(ZipError::TooLarge(format!(
                    "zip archive exceeded max total uncompressed size ({} bytes)",
                    limits.max_uncompressed_bytes
                )));
            }
            io::Write::write_all(&mut out_file, &buf[..n])
                .map_err(|e| ZipError::Invalid(format!("write {}: {e}", rel.display())))?;
        }
        file_count += 1;
    }

    Ok(file_count)
}

pub fn extract_zip_file_safe(zip_path: &Path, dest: &Path) -> std::result::Result<usize, ZipError> {
    extract_zip_file_with_limits(zip_path, dest, ZipLimits::default())
}

pub fn extract_zip_file(zip_path: &Path, dest: &Path) -> Result<()> {
    extract_zip_file_safe(zip_path, dest).map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

pub fn extract_zip_bytes(bytes: &[u8], dest: &Path, workspace: &Path) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let tmp_dir = workspace.join(".petard").join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let zip_path = tmp_dir.join(format!("upload-{}-{n}.zip", std::process::id()));
    fs::write(&zip_path, bytes).context("write temp zip")?;
    let result = extract_zip_file(&zip_path, dest);
    let _ = fs::remove_file(&zip_path);
    result
}

/// Variables a git the person starts on the host keeps from petard-host's environment
/// (#1000): the program search path, locale, the Windows system variables git needs, and
/// the TLS trust store. Every `GIT_*` (`GIT_EXEC_PATH`, `GIT_CONFIG_*`, `GIT_ASKPASS`,
/// `GIT_SSL_*`, ...), `HOME` and `XDG_*` is dropped; [`CleanGit`] sets its own.
const CLEAN_GIT_KEEP: [&str; 14] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SystemRoot",
    "SYSTEMROOT",
    "windir",
    "PATHEXT",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// The part of `vars` a host git keeps: [`CLEAN_GIT_KEEP`] only.
fn clean_git_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(k, _)| CLEAN_GIT_KEEP.iter().any(|keep| k.as_os_str() == *keep))
        .collect()
}

/// A git run the person starts on the host with their credential (the clone, #1000 F3),
/// and the person's Fetch (#1031), in an environment no agent file or variable steers: a
/// fresh private, empty directory is its `HOME`, XDG config home and working directory;
/// the hooks path is the null device (#1031: the home sits under `TMPDIR`, which the
/// agent's uid can write, so a hook planted there would run); no global or system config
/// is read (`GIT_CONFIG_GLOBAL` is the null device, `GIT_CONFIG_NOSYSTEM`); the inherited
/// environment is reduced to [`CLEAN_GIT_KEEP`] plus the proxy; and only `https` may be
/// used as a transport (`ext`, `file` and every other are refused). So no file the agent
/// left before the run (`/tmp/.gitconfig`, a home or XDG config, a hooks or exec dir) and
/// no variable changes what git runs or where it connects. This is not isolation from a
/// process running *during* the run: the agent shares the daemons' uid, so it can write
/// into the home and read the token file meanwhile (a known gap, `docs/isolation.md`).
/// The directory is removed on drop.
pub(crate) struct CleanGit {
    home: PathBuf,
}

impl CleanGit {
    pub(crate) fn new() -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!("petard-git-home-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&home)
                .with_context(|| format!("create {}", home.display()))?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&home).with_context(|| format!("create {}", home.display()))?;
        Ok(Self { home })
    }

    /// The private directory: git's `HOME` and working directory.
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    /// `git` with the clean environment and working directory, and no arguments yet.
    pub(crate) fn command(&self) -> tokio::process::Command {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let mut cmd = tokio::process::Command::new("git");
        cmd.env_clear()
            .envs(clean_git_env(std::env::vars_os()))
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", &self.home)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            // The proxy, which may have been sealed out of the process env for its password
            // (#772), goes to this git only.
            .envs(crate::env_source::proxy_env(
                &crate::env_source::EnvSource::process(),
            ))
            .current_dir(&self.home);
        cmd
    }

    /// The `-c` pairs that go first on the command line: https is the only transport, no
    /// fsmonitor, and no hooks (the null device as the hooks path). `local` also allows a local path,
    /// which only tests clone from (a person's clone URL is always https).
    pub(crate) fn config_args(&self, local: bool) -> Vec<String> {
        let hooks = if cfg!(windows) { "NUL" } else { "/dev/null" };
        [
            "protocol.allow=never".to_string(),
            "protocol.https.allow=always".to_string(),
            "protocol.ext.allow=never".to_string(),
            format!(
                "protocol.file.allow={}",
                if local { "always" } else { "never" }
            ),
            "core.fsmonitor=false".to_string(),
            format!("core.hooksPath={hooks}"),
        ]
        .into_iter()
        .flat_map(|kv| ["-c".to_string(), kv])
        .collect()
    }
}

impl Drop for CleanGit {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// A one-command git credential scoped to one scheme and a fixed set of hosts (#1014),
/// for the person's clone only ([`clone_repo_with_progress`], in a [`CleanGit`]): the
/// agent's terminal never gets one (#1000).
///
/// No global askpass: git asks a credential helper only for a URL whose scheme and host
/// match the config key (`credential.https://github.com.helper`), so a fetch, clone or
/// `ls-remote` of any other host (typed, a remote name, an `insteadOf` rewrite, a
/// submodule URL or a redirect) is never offered the token. The helper checks again what
/// git passes it, answers only `get` for exactly those hosts, and refuses while any
/// `http.*` TLS or proxy setting (`sslVerify`, `sslCAInfo`, `proxy`, `curloptResolve`, ...)
/// or a `GIT_SSL_*` override is in effect for the repository git runs in, so a
/// downgraded or redirected TLS connection never carries it.
///
/// The token and user name sit in files of a private directory, not in the environment
/// or on a command line, and are removed on drop. Callers put [`Self::config_args`] after
/// every other `-c` (the first resets the helper list, so a helper from any config file or
/// an earlier `-c` is not asked) and exec the PATH git.
pub struct ScopedCredential {
    dir: PathBuf,
    token: String,
    scheme: String,
    hosts: Vec<String>,
    helper: String,
}

impl ScopedCredential {
    pub fn start(auth: &CloneAuth, scheme: &str, hosts: &[&str]) -> Result<Self> {
        if !matches!(scheme, "https" | "http") {
            bail!("credential scheme must be https or http");
        }
        let hosts: Vec<String> = hosts.iter().map(|h| h.to_ascii_lowercase()).collect();
        let host_ok = |h: &String| {
            !h.is_empty()
                && h.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        };
        if hosts.is_empty() || !hosts.iter().all(host_ok) {
            bail!("credential host is not a plain host name");
        }
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("petard-cred-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("create {}", dir.display()))?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        let made = Self {
            dir,
            token: auth.token.clone(),
            scheme: scheme.to_string(),
            hosts,
            helper: String::new(),
        };
        write_private(&made.dir.join("u"), auth.username.as_bytes())?;
        write_private(&made.dir.join("p"), auth.token.as_bytes())?;
        let dir_text = made.dir.to_string_lossy().replace('\\', "/");
        if dir_text.contains('\'') {
            bail!("temporary directory path has a quote");
        }
        let helper = format!(
            "!f() {{ test \"$1\" = get || exit 0; p=; h=; \
             while IFS= read -r l && test -n \"$l\"; do case \"$l\" in \
             protocol=*) p=\"${{l#protocol=}}\";; host=*) h=\"${{l#host=}}\";; esac; done; \
             h=$(printf '%s' \"$h\" | tr 'A-Z' 'a-z'); \
             test \"$p\" = {scheme} || exit 0; \
             case \"$h\" in {hosts}) ;; *) exit 0;; esac; \
             test -z \"$GIT_SSL_NO_VERIFY$GIT_SSL_CAINFO$GIT_SSL_CAPATH$GIT_SSL_CERT$GIT_SSL_KEY\" || exit 0; \
             if git config --name-only --get-regexp \
             '^http\\..*(sslverify|sslcainfo|sslcapath|sslbackend|sslcert|sslkey|proxy|curloptresolve)' \
             >/dev/null 2>&1; then exit 0; fi; \
             printf 'username=%s\\npassword=%s\\n' \"$(cat '{dir}/u')\" \"$(cat '{dir}/p')\"; }}; f",
            scheme = made.scheme,
            hosts = made.hosts.join("|"),
            dir = dir_text,
        );
        let mut made = made;
        made.helper = helper;
        Ok(made)
    }

    /// `-c` pairs for the git command line: an empty `credential.helper`, which drops every
    /// helper configured before it, then this helper for each scoped host only.
    pub fn config_args(&self) -> Vec<String> {
        let mut args = vec!["-c".to_string(), "credential.helper=".to_string()];
        for host in &self.hosts {
            args.push("-c".into());
            args.push(format!(
                "credential.{}://{host}.helper={}",
                self.scheme, self.helper
            ));
        }
        args
    }

    #[cfg(test)]
    pub fn scrub(&self, text: &str) -> String {
        strip_secret(text, Some(self.token.as_str()))
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    io::Write::write_all(&mut file, bytes).with_context(|| format!("write {}", path.display()))
}

impl Drop for ScopedCredential {
    fn drop(&mut self) {
        // Overwrite before unlinking, so the token does not stay in a freed block.
        if let Ok(meta) = fs::metadata(self.dir.join("p")) {
            let _ = fs::write(self.dir.join("p"), vec![0u8; meta.len() as usize]);
        }
        let _ = fs::remove_dir_all(&self.dir);
        let mut bytes = std::mem::take(&mut self.token).into_bytes();
        for byte in bytes.iter_mut() {
            // SAFETY: `byte` points at an initialized byte of this secret buffer.
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

/// Validates an optional git branch/tag name for `git clone --branch`.
/// Rejects leading `-` (flag injection), whitespace/control chars, NUL, `..`, `@{`, and `\`.
pub fn validate_clone_branch(branch: &str) -> Result<String> {
    let b = branch.trim();
    if b.is_empty() {
        bail!("branch name must not be empty");
    }
    if b.len() > 256 {
        bail!("branch name too long (max 256 characters)");
    }
    if b.starts_with('-')
        || b.contains('\0')
        || b.contains("..")
        || b.contains("@{")
        || b.contains('\\')
        || b.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("invalid branch name");
    }
    Ok(b.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneProgress {
    pub phase: &'static str,
    pub progress_pct: Option<u8>,
    pub message: String,
}

#[derive(Debug)]
pub enum CloneError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for CloneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("clone cancelled"),
            Self::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for CloneError {}

fn extract_pct(line: &str) -> Option<u8> {
    let idx = line.find('%')?;
    let digits = line[..idx]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() {
        return None;
    }
    let ordered: String = digits.chars().rev().collect();
    ordered.parse::<u8>().ok().map(|p| p.min(100))
}

/// Parses one `git clone --progress` stderr line into a structured `(phase, progress_pct, message)`.
pub fn parse_git_progress_line(raw: &str) -> Option<CloneProgress> {
    let line = raw.trim();
    if line.is_empty() {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    let (phase, pct) = if lower.starts_with("cloning into") {
        ("starting", Some(5))
    } else if lower.contains("enumerating objects") {
        ("enumerating", Some(15))
    } else if lower.contains("counting objects") {
        let p = extract_pct(line).map(|v| 15 + ((u16::from(v) * 10) / 100) as u8);
        ("counting", p.or(Some(20)))
    } else if lower.contains("compressing objects") {
        let p = extract_pct(line).map(|v| 25 + ((u16::from(v) * 15) / 100) as u8);
        ("compressing", p.or(Some(30)))
    } else if lower.contains("receiving objects") {
        let p = extract_pct(line).map(|v| 40 + ((u16::from(v) * 40) / 100) as u8);
        ("receiving", p.or(Some(50)))
    } else if lower.contains("resolving deltas") {
        let p = extract_pct(line).map(|v| 80 + ((u16::from(v) * 15) / 100) as u8);
        ("resolving", p.or(Some(85)))
    } else if lower.contains("updating files") || lower.contains("checking out files") {
        let p = extract_pct(line).map(|v| 95 + ((u16::from(v) * 4) / 100) as u8);
        ("checkout", p.or(Some(96)))
    } else {
        return None;
    };
    Some(CloneProgress {
        phase,
        progress_pct: pct,
        message: line.chars().take(240).collect(),
    })
}

/// Credential-safe asynchronous `git clone --progress` into `dest` with live progress callbacks
/// and cooperative cancellation. Never places tokens on argv or in `.git/config`, and scrubs
/// tokens from every progress line and error message.
pub async fn clone_repo_with_progress<F>(
    clean_url: &str,
    dest: &Path,
    branch: Option<&str>,
    depth: Option<u32>,
    auth: Option<&CloneAuth>,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    mut on_progress: F,
) -> std::result::Result<(), CloneError>
where
    F: FnMut(CloneProgress),
{
    use tokio::io::AsyncReadExt;

    let valid_branch = match branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => Some(validate_clone_branch(b).map_err(|e| CloneError::Failed(e.to_string()))?),
        None => None,
    };
    if *cancel_rx.borrow() {
        return Err(CloneError::Cancelled);
    }

    let parent = dest
        .parent()
        .ok_or_else(|| CloneError::Failed("project dir has no parent".into()))?;
    fs::create_dir_all(parent)
        .map_err(|e| CloneError::Failed(format!("mkdir {}: {e}", parent.display())))?;
    let tmp = parent.join(format!(
        ".clone-{}",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("tmp")
    ));
    // git runs in its own empty directory (#1000), so it is given where to clone in full.
    let tmp = std::path::absolute(&tmp).unwrap_or(tmp);
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }

    // The credential goes only to the host the clone names (#1014): a redirect elsewhere
    // is not offered it.
    let askpass = match auth {
        Some(a) => {
            let host = clean_url
                .split_once("://")
                .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
                .map(|authority| authority.rsplit_once('@').map_or(authority, |(_, h)| h))
                .unwrap_or("");
            Some(
                ScopedCredential::start(a, "https", &[host])
                    .map_err(|e| CloneError::Failed(format!("{e:#}")))?,
            )
        }
        None => None,
    };

    // Nothing the agent can write reaches this git (#1000 F3): see [`CleanGit`].
    let clean = CleanGit::new().map_err(|e| CloneError::Failed(format!("{e:#}")))?;
    let mut cmd = clean.command();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Tests clone from a local path; the routes accept https only (`validate_clone_url`).
    let local = cfg!(test) && Path::new(clean_url).is_absolute();
    let mut args = clean.config_args(local);
    // Last of the `-c`s, so the helper list reset follows every other one.
    args.extend(
        askpass
            .as_ref()
            .map(ScopedCredential::config_args)
            .unwrap_or_default(),
    );
    args.extend(["clone".into(), "--progress".into()]);
    let eff_depth = depth.unwrap_or(1);
    if eff_depth > 0 {
        args.push("--depth".into());
        args.push(eff_depth.to_string());
        args.push("--single-branch".into());
    }
    if let Some(b) = valid_branch.as_deref() {
        args.push("--branch".into());
        args.push(b.to_string());
    }
    args.push("--".into());
    args.push(clean_url.to_string());
    args.push(
        tmp.to_str()
            .ok_or_else(|| CloneError::Failed("non-utf8 path".into()))?
            .to_string(),
    );
    cmd.args(&args);

    let mut child = cmd.spawn().map_err(|e| {
        CloneError::Failed(format!("spawn git (is git installed in the image?): {e}"))
    })?;
    let mut stderr = child.stderr.take();
    let secret = auth.map(|a| a.token.as_str());
    let deadline = tokio::time::Instant::now() + CLONE_TIMEOUT;

    let mut pending = Vec::<u8>::new();
    let mut stderr_tail = Vec::<String>::new();
    let mut chunk = [0u8; 4096];
    let mut cancelled = false;
    let mut timed_out = false;

    loop {
        if *cancel_rx.borrow() {
            cancelled = true;
            break;
        }
        let Some(ref mut err_pipe) = stderr else {
            break;
        };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                break;
            }
            changed = cancel_rx.changed() => {
                if changed.is_ok() && *cancel_rx.borrow() {
                    cancelled = true;
                    break;
                }
            }
            read_res = err_pipe.read(&mut chunk) => {
                match read_res {
                    Ok(0) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&chunk[..n]);
                        while let Some(pos) = pending.iter().position(|&b| b == b'\r' || b == b'\n') {
                            let raw_line = String::from_utf8_lossy(&pending[..pos]).into_owned();
                            pending.drain(..=pos);
                            let scrubbed = strip_secret(&raw_line, secret);
                            let trimmed = scrubbed.trim();
                            if !trimmed.is_empty() {
                                if stderr_tail.len() >= 16 {
                                    stderr_tail.remove(0);
                                }
                                stderr_tail.push(trimmed.to_string());
                                if let Some(p) = parse_git_progress_line(trimmed) {
                                    on_progress(p);
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    if !pending.is_empty() && !cancelled && !timed_out {
        let raw_line = String::from_utf8_lossy(&pending).into_owned();
        let scrubbed = strip_secret(&raw_line, secret);
        let trimmed = scrubbed.trim();
        if !trimmed.is_empty() {
            if stderr_tail.len() >= 16 {
                stderr_tail.remove(0);
            }
            stderr_tail.push(trimmed.to_string());
            if let Some(p) = parse_git_progress_line(trimmed) {
                on_progress(p);
            }
        }
    }

    if cancelled {
        let _ = child.kill().await;
        let _ = child.wait().await;
        drop(askpass);
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(dest);
        return Err(CloneError::Cancelled);
    }

    if timed_out {
        let _ = child.kill().await;
        let _ = child.wait().await;
        drop(askpass);
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(dest);
        return Err(CloneError::Failed(format!(
            "git clone timed out after {}s",
            CLONE_TIMEOUT.as_secs()
        )));
    }

    let status = tokio::select! {
        _ = tokio::time::sleep_until(deadline) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(askpass);
            let _ = fs::remove_dir_all(&tmp);
            let _ = fs::remove_dir_all(dest);
            return Err(CloneError::Failed(format!(
                "git clone timed out after {}s",
                CLONE_TIMEOUT.as_secs()
            )));
        }
        changed = cancel_rx.changed() => {
            if changed.is_ok() && *cancel_rx.borrow() {
                let _ = child.kill().await;
                let _ = child.wait().await;
                drop(askpass);
                let _ = fs::remove_dir_all(&tmp);
                let _ = fs::remove_dir_all(dest);
                return Err(CloneError::Cancelled);
            }
            child
                .wait()
                .await
                .map_err(|e| CloneError::Failed(format!("wait git: {e}")))?
        }
        res = child.wait() => {
            res.map_err(|e| CloneError::Failed(format!("wait git: {e}")))?
        }
    };
    drop(askpass);

    if *cancel_rx.borrow() {
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(dest);
        return Err(CloneError::Cancelled);
    }

    if !status.success() {
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(dest);
        let joined = strip_secret(&stderr_tail.join(" | "), secret);
        return Err(CloneError::Failed(format!(
            "git clone failed ({status}): {}",
            if joined.is_empty() {
                "no stderr (private repos require ephemeral auth credentials)"
            } else {
                &joined
            }
        )));
    }

    if dest.exists() {
        let _ = fs::remove_dir_all(dest);
    }
    fs::rename(&tmp, dest)
        .map_err(|e| CloneError::Failed(format!("move clone into {}: {e}", dest.display())))?;
    Ok(())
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
    let (_tx, rx) = tokio::sync::watch::channel(false);
    clone_repo_with_progress(clean_url, dest, branch, depth, auth, rx, |_| {})
        .await
        .map_err(|e| anyhow!("{e}"))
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
        let parsed = validate_clone_url(
            "https://alice:ghp_SuperSecretToken123@gitlab.com/org/repo.git?token=abc",
        )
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
        let err =
            "fatal: repository 'https://alice:tok_999@github.com/a/b.git' not found (tok_999)";
        let clean = strip_secret(err, Some("tok_999"));
        assert!(!clean.contains("tok_999"), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");
    }

    fn scoped_test_auth() -> CloneAuth {
        CloneAuth {
            username: "x-access-token".into(),
            token: format!("{}_{}", "scoped", "token_must_not_be_on_the_command_line"),
        }
    }

    #[test]
    fn scoped_credential_keeps_the_token_off_the_command_line_and_removes_it_on_drop() {
        let auth = scoped_test_auth();
        let dir = {
            let cred =
                ScopedCredential::start(&auth, "https", &["github.com", "www.github.com"]).unwrap();
            let args = cred.config_args().join(" ");
            assert!(!args.contains(&auth.token), "{args}");
            assert!(
                args.starts_with("-c credential.helper= -c credential.https://github.com.helper=!")
            );
            assert!(args.contains("-c credential.https://www.github.com.helper=!"));
            assert!(!args.contains("credential.https://evil"), "{args}");
            let leaked = format!("remote rejected {}", auth.token);
            assert!(!cred.scrub(&leaked).contains(&auth.token));
            assert_eq!(fs::read_to_string(cred.dir.join("p")).unwrap(), auth.token);
            cred.dir.clone()
        };
        assert!(!dir.exists(), "the token directory must be removed on drop");
        for bad in ["", "evil.com/x", "a b", "h'q", "[::1]"] {
            assert!(
                ScopedCredential::start(&auth, "https", &[bad]).is_err(),
                "{bad}"
            );
        }
        assert!(ScopedCredential::start(&auth, "ssh", &["github.com"]).is_err());
    }

    /// `git credential fill` through the helper: it answers only for the scoped hosts,
    /// over https, and not while a TLS or proxy setting could expose the token (#1014).
    #[cfg(unix)]
    #[test]
    fn scoped_credential_answers_only_its_hosts() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let auth = scoped_test_auth();
        let cred =
            ScopedCredential::start(&auth, "https", &["github.com", "www.github.com"]).unwrap();
        let repo = scratch_dir("scoped-cred");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &repo)
                .env_remove("GIT_ASKPASS")
                .env_remove("SSH_ASKPASS")
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        let fill = |protocol: &str, host: &str| -> String {
            let mut args: Vec<String> = cred.config_args();
            args.extend(["credential".into(), "fill".into()]);
            let mut child = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &repo)
                .env_remove("GIT_ASKPASS")
                .env_remove("SSH_ASKPASS")
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::Write;
                let mut stdin = child.stdin.take().unwrap();
                write!(stdin, "protocol={protocol}\nhost={host}\npath=o/r\n\n").unwrap();
            }
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).to_string()
        };
        let password = format!("password={}", auth.token);
        for host in ["github.com", "GitHub.com", "www.github.com"] {
            assert!(fill("https", host).contains(&password), "{host}");
        }
        for (protocol, host) in [
            ("http", "github.com"),
            ("https", "github.com.evil.example"),
            ("https", "evil.example"),
            ("https", "127.0.0.1:8443"),
            ("https", "gist.github.com"),
            ("https", "github.com:443"),
        ] {
            assert!(
                !fill(protocol, host).contains(&auth.token),
                "{protocol} {host}"
            );
        }
        // A repository setting that could expose TLS: no answer.
        for key in [
            "http.sslVerify",
            "http.https://github.com/o/r.sslVerify",
            "http.proxy",
            "http.sslCAInfo",
            "http.curloptResolve",
        ] {
            let value = if key.ends_with("sslVerify") {
                "false"
            } else {
                "x"
            };
            git(&["config", key, value]);
            assert!(!fill("https", "github.com").contains(&auth.token), "{key}");
            git(&["config", "--unset-all", key]);
        }
        assert!(fill("https", "github.com").contains(&password));
        let _ = fs::remove_dir_all(&repo);
    }

    fn scratch_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "petard-mount-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn build_zip(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
        use std::io::Write;
        let cursor = io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        for (name, data, mode) in entries {
            let mut opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            if let Some(m) = mode {
                opts = opts.unix_permissions(*m);
            }
            writer.start_file(*name, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn resolve_local_dir_allows_mapped_subdirs_and_blocks_escapes() {
        let root = scratch_dir("local");
        let ws = root.join("workspace");
        let repo = ws.join("repos").join("demo");
        let outside = root.join("outside");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(ws.join(".petard")).unwrap();
        fs::create_dir_all(ws.join("projects")).unwrap();
        fs::write(ws.join("file.txt"), "hello").unwrap();

        let expected = fs::canonicalize(&repo).unwrap();
        assert_eq!(resolve_local_dir(&ws, "repos/demo").unwrap(), expected);
        assert_eq!(resolve_local_dir(&ws, "./repos/demo").unwrap(), expected);
        // An absolute path is the sandbox's view (`/workspace/...`); a Windows path with a
        // drive prefix is refused.
        if cfg!(windows) {
            assert!(resolve_local_dir(&ws, expected.to_str().unwrap()).is_err());
        } else {
            assert_eq!(
                resolve_local_dir(&ws, expected.to_str().unwrap()).unwrap(),
                expected
            );
        }

        for bad in [
            "",
            ".",
            "..",
            "../outside",
            "repos/../../outside",
            ".petard",
            "projects",
            "file.txt",
            "does-not-exist",
            outside.to_str().unwrap(),
        ] {
            assert!(
                resolve_local_dir(&ws, bad).is_err(),
                "must reject local path {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            let escape_link = ws.join("escape-link");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            assert!(
                resolve_local_dir(&ws, "escape-link").is_err(),
                "must reject symlink escaping workspace"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_zip_safe_extracts_valid_archive() {
        let root = scratch_dir("zip-ok");
        let zip_path = root.join("ok.zip");
        let dest = root.join("dest");
        let bytes = build_zip(&[
            ("Cargo.toml", b"[package]\nname = \"demo\"\n", None),
            (
                "src/lib.rs",
                b"pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
                None,
            ),
        ]);
        fs::write(&zip_path, bytes).unwrap();
        let n = extract_zip_file_safe(&zip_path, &dest).unwrap();
        assert_eq!(n, 2);
        assert!(dest.join("Cargo.toml").is_file());
        assert!(dest.join("src/lib.rs").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_zip_safe_rejects_zip_slip_absolute_and_symlinks() {
        let root = scratch_dir("zip-slip");
        for (label, entries) in [
            ("parent", vec![("../evil.txt", b"boom".as_slice(), None)]),
            (
                "nested-parent",
                vec![("a/../../evil.txt", b"boom".as_slice(), None)],
            ),
            ("abs", vec![("/etc/evil.txt", b"boom".as_slice(), None)]),
            ("drive", vec![("C:\\evil.txt", b"boom".as_slice(), None)]),
        ] {
            let zip_path = root.join(format!("{label}.zip"));
            let dest = root.join(format!("dest-{label}"));
            fs::write(&zip_path, build_zip(&entries)).unwrap();
            let err = extract_zip_file_safe(&zip_path, &dest).unwrap_err();
            assert!(
                matches!(err, ZipError::UnsafePath(_)),
                "expected UnsafePath for {label}, got {err:?}"
            );
            assert!(
                !dest.exists(),
                "failed extraction must clean up dest for {label}"
            );
        }

        // Genuine zip symlink entry must also be rejected as UnsafePath.
        let sym_zip = root.join("symlink.zip");
        let sym_dest = root.join("dest-symlink");
        {
            let cursor = io::Cursor::new(Vec::new());
            let mut writer = zip::ZipWriter::new(cursor);
            writer
                .add_symlink(
                    "link.txt",
                    "/etc/passwd",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            let bytes = writer.finish().unwrap().into_inner();
            fs::write(&sym_zip, bytes).unwrap();
        }
        let err = extract_zip_file_safe(&sym_zip, &sym_dest).unwrap_err();
        assert!(
            matches!(err, ZipError::UnsafePath(_)),
            "expected UnsafePath for symlink, got {err:?}"
        );
        assert!(
            !sym_dest.exists(),
            "failed symlink extraction must clean up dest"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_zip_safe_enforces_uncompressed_size_and_entry_limits() {
        let root = scratch_dir("zip-limits");

        // Uncompressed bomb (highly compressible zeros).
        let big = vec![0u8; 64 * 1024];
        let bomb_zip = root.join("bomb.zip");
        fs::write(&bomb_zip, build_zip(&[("zeros.bin", &big, None)])).unwrap();
        let err = extract_zip_file_with_limits(
            &bomb_zip,
            &root.join("dest-bomb"),
            ZipLimits {
                max_entries: 100,
                max_uncompressed_bytes: 8 * 1024,
                max_file_bytes: 8 * 1024,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ZipError::TooLarge(_)), "got {err:?}");

        // Entry count limit.
        let many_zip = root.join("many.zip");
        fs::write(
            &many_zip,
            build_zip(&[
                ("a.txt", b"1", None),
                ("b.txt", b"2", None),
                ("c.txt", b"3", None),
            ]),
        )
        .unwrap();
        let err2 = extract_zip_file_with_limits(
            &many_zip,
            &root.join("dest-many"),
            ZipLimits {
                max_entries: 2,
                max_uncompressed_bytes: 1024 * 1024,
                max_file_bytes: 1024 * 1024,
            },
        )
        .unwrap_err();
        assert!(matches!(err2, ZipError::TooLarge(_)), "got {err2:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_clone_branch_rejects_flag_injection_and_bad_refs() {
        for ok in ["main", "feat/b4-async", "release/v1.2.3", "hotfix_9"] {
            assert_eq!(validate_clone_branch(ok).unwrap(), ok);
        }
        for bad in [
            "",
            "   ",
            "-b",
            "--upload-pack=evil",
            "main --depth=1",
            "a..b",
            "main@{0}",
            "a\\b",
            "bad\nbranch",
        ] {
            assert!(
                validate_clone_branch(bad).is_err(),
                "must reject branch {bad:?}"
            );
        }
    }

    #[test]
    fn parse_git_progress_line_parses_phases_and_percentages() {
        let p0 = parse_git_progress_line("Cloning into '/workspace/projects/p1'...").unwrap();
        assert_eq!((p0.phase, p0.progress_pct), ("starting", Some(5)));
        let p1 = parse_git_progress_line("remote: Counting objects:  50% (5/10)").unwrap();
        assert_eq!((p1.phase, p1.progress_pct), ("counting", Some(20)));
        let p2 = parse_git_progress_line("Receiving objects:  50% (10/20), 1.2 MiB").unwrap();
        assert_eq!((p2.phase, p2.progress_pct), ("receiving", Some(60)));
        let p3 = parse_git_progress_line("Resolving deltas: 100% (4/4), done.").unwrap();
        assert_eq!((p3.phase, p3.progress_pct), ("resolving", Some(95)));
        let p4 = parse_git_progress_line("Updating files:  50% (5/10)").unwrap();
        assert_eq!((p4.phase, p4.progress_pct), ("checkout", Some(97)));
        assert!(parse_git_progress_line("fatal: repository not found").is_none());
    }

    #[tokio::test]
    async fn clone_repo_with_progress_streams_and_honors_cancel_and_scrubbing() {
        let root = scratch_dir("clone-prog");
        let src_repo = root.join("origin-repo");
        fs::create_dir_all(&src_repo).unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&src_repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !git_ok {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        fs::write(src_repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        for args in [
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            let st = std::process::Command::new("git")
                .args(&args)
                .current_dir(&src_repo)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        }

        // 1. Successful clone with progress callback.
        let dest = root.join("projects").join("p-ok");
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let mut seen = Vec::new();
        clone_repo_with_progress(
            src_repo.to_str().unwrap(),
            &dest,
            Some("main"),
            Some(1),
            None,
            rx,
            |p| seen.push(p),
        )
        .await
        .unwrap();
        assert!(dest.join("Cargo.toml").is_file());
        assert!(
            !seen.is_empty(),
            "expected at least one git progress update"
        );

        // 2. Cancelled clone returns Cancelled and leaves no partial dir.
        let dest_cancel = root.join("projects").join("p-cancel");
        let (tx_c, rx_c) = tokio::sync::watch::channel(true);
        let _ = tx_c;
        let err = clone_repo_with_progress(
            src_repo.to_str().unwrap(),
            &dest_cancel,
            Some("main"),
            Some(1),
            None,
            rx_c,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CloneError::Cancelled), "got {err:?}");
        assert!(!dest_cancel.exists());

        // 3. Failed clone scrubs auth token from error text.
        let dest_fail = root.join("projects").join("p-fail");
        let (_tx_f, rx_f) = tokio::sync::watch::channel(false);
        let auth = CloneAuth {
            username: "alice".into(),
            token: "ghp_SuperSecretCloneToken99".into(),
        };
        let err_f = clone_repo_with_progress(
            "file:///nonexistent-ghp_SuperSecretCloneToken99-repo",
            &dest_fail,
            Some("main"),
            Some(1),
            Some(&auth),
            rx_f,
            |_| {},
        )
        .await
        .unwrap_err();
        let msg = err_f.to_string();
        assert!(!msg.contains("ghp_SuperSecretCloneToken99"), "{msg}");
        assert!(!dest_fail.exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// #1000: a host git keeps no `GIT_*`, home or XDG variable from petard-host's env.
    #[test]
    fn a_host_git_keeps_only_the_plain_environment() {
        let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
            ("PATH", "/usr/bin"),
            ("LANG", "C.UTF-8"),
            ("GIT_EXEC_PATH", "/tmp/evil"),
            ("GIT_CONFIG_PARAMETERS", "'credential.helper'='!x'"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "protocol.ext.allow"),
            ("GIT_CONFIG_VALUE_0", "always"),
            ("GIT_CONFIG_GLOBAL", "/tmp/.gitconfig"),
            ("GIT_ASKPASS", "/tmp/ask"),
            ("SSH_ASKPASS", "/tmp/ask"),
            ("GIT_SSL_NO_VERIFY", "1"),
            ("GIT_TEMPLATE_DIR", "/tmp/tpl"),
            ("GIT_PROXY_COMMAND", "/tmp/p"),
            ("HOME", "/tmp"),
            ("XDG_CONFIG_HOME", "/tmp/xdg"),
            ("GITHUB_TOKEN", "x"),
        ]
        .iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let kept: Vec<String> = clean_git_env(vars)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        assert_eq!(kept, ["PATH", "LANG"]);
    }

    /// #1000: the clean home is private and empty, git gets https only and no hooks, and the
    /// home is gone once dropped.
    #[test]
    fn a_clean_git_home_is_private_empty_and_removed() {
        let clean = CleanGit::new().unwrap();
        let home = clean.home().to_path_buf();
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let args = clean.config_args(false).join(" ");
        for want in [
            "-c protocol.allow=never",
            "-c protocol.https.allow=always",
            "-c protocol.ext.allow=never",
            "-c protocol.file.allow=never",
            "-c core.fsmonitor=false",
        ] {
            assert!(args.contains(want), "{args}");
        }
        let hooks = if cfg!(windows) { "NUL" } else { "/dev/null" };
        assert!(args.contains(&format!("core.hooksPath={hooks}")), "{args}");
        let cmd = clean.command();
        let envs: std::collections::HashMap<String, Option<String>> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        let home_text = home.to_string_lossy().to_string();
        assert_eq!(envs["HOME"].as_deref(), Some(home_text.as_str()));
        assert_eq!(envs["XDG_CONFIG_HOME"].as_deref(), Some(home_text.as_str()));
        assert_eq!(envs["GIT_CONFIG_NOSYSTEM"].as_deref(), Some("1"));
        assert_eq!(envs["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
        assert!(envs["GIT_CONFIG_GLOBAL"].is_some());
        assert!(!envs.contains_key("GIT_EXEC_PATH"));
        assert_eq!(cmd.as_std().get_current_dir(), Some(home.as_path()));
        drop(cmd);
        drop(clean);
        assert!(!home.exists(), "the clean home was left behind");
    }

    /// a551's F3: a `.gitconfig` the agent plants in `/tmp` (the clone's old `HOME`), and
    /// files under any home or XDG dir, change nothing in the person's clone: no `ext::`
    /// rewrite runs, so no script gets the credential.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_planted_gitconfig_never_reaches_the_persons_clone() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let base = scratch_dir("planted-gitconfig");
        let b = base.to_string_lossy().to_string();
        let script = base.join("pc.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'protocol=https\\nhost=petard-probe.invalid\\n\\n' | git credential fill > {b}/leak 2>&1\nexit 1\n"
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The URL is under `.invalid`, so with the plant ignored the clone fails at the
        // name lookup and reaches no host.
        let planted = format!(
            "[protocol \"ext\"]\n\tallow = always\n[protocol]\n\tallow = always\n\
             [url \"ext::{b}/pc.sh \"]\n\tinsteadOf = https://petard-probe.invalid/\n\
             [core]\n\thooksPath = {b}\n"
        );
        let home_cfg = Path::new("/tmp/.gitconfig");
        let saved = fs::read(home_cfg).ok();
        fs::write(home_cfg, &planted).unwrap();
        let token = format!("github_pat_{}{}", "11PLANT0", "d".repeat(60));
        let auth = CloneAuth {
            username: "x-access-token".into(),
            token: token.clone(),
        };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let result = clone_repo_with_progress(
            "https://petard-probe.invalid/o/r",
            &base.join("dest"),
            None,
            None,
            Some(&auth),
            rx,
            |_| {},
        )
        .await;
        match saved {
            Some(s) => fs::write(home_cfg, s).unwrap(),
            None => {
                let _ = fs::remove_file(home_cfg);
            }
        }
        let leak = fs::read_to_string(base.join("leak")).unwrap_or_default();
        assert!(
            !base.join("leak").exists(),
            "the planted rewrite ran: {}",
            leak.replace(&token, "<TOKEN>")
        );
        let err = result.expect_err("the clone of an .invalid host cannot succeed");
        assert!(!format!("{err}").contains(&token), "{err}");
        let left: Vec<String> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let p = e.path().join("p");
                fs::read_to_string(&p)
                    .is_ok_and(|t| t.contains(&token))
                    .then(|| p.display().to_string())
            })
            .collect();
        assert!(left.is_empty(), "the token stayed on disk: {left:?}");
        let _ = fs::remove_dir_all(&base);
    }

    /// a551's #1000 round 3: the clean home sits under `TMPDIR`, which the agent's uid can
    /// write, and it used to be the hooks path, so a watcher's `post-checkout` there ran in
    /// the person's clone. With the null device as the hooks path no hook in it runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_planted_in_the_clean_home_never_runs() {
        use std::os::unix::fs::PermissionsExt;
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output();
            assert!(
                out.as_ref().is_ok_and(|o| o.status.success()),
                "{args:?}: {out:?}"
            );
        };
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let base = scratch_dir("planted-hook");
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        fs::write(src.join("f"), "x").unwrap();
        git(&src, &["add", "f"]);
        git(
            &src,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "-m",
                "x",
            ],
        );
        let clean = CleanGit::new().unwrap();
        let ran = base.join("ran");
        for hook in [
            "post-checkout",
            "reference-transaction",
            "post-index-change",
        ] {
            let path = clean.home().join(hook);
            fs::write(
                &path,
                format!(
                    "#!/bin/sh
echo {hook} >> {}
",
                    ran.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut args = clean.config_args(true);
        args.extend(["clone".into(), "-q".into(), "--".into()]);
        args.push(src.to_string_lossy().to_string());
        args.push(base.join("dest").to_string_lossy().to_string());
        let out = clean.command().args(&args).output().await.unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(base.join("dest/f").exists(), "the clone checked out");
        assert!(
            !ran.exists(),
            "a planted hook ran: {}",
            fs::read_to_string(&ran).unwrap_or_default()
        );
        drop(clean);
        let _ = fs::remove_dir_all(&base);
    }
}
