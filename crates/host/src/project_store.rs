// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Durable project identity, per-project metadata/chat persistence, and sandbox project registry.
//!
//! Layout:
//! - `/workspace/projects/<id>/.petard/meta.json` (atomic)
//! - `/workspace/projects/<id>/.petard/chat.json` (atomic, capped at `MAX_PERSISTED_CHAT`)
//! - `/workspace/.petard/projects.json` (reconciled index)

use crate::ChatMessage;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PERSISTED_CHAT: usize = 200;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Collision-resistant project ID: `p-<slug>-<base36_ts_seq>`, strictly `[a-z0-9_-]`, <= 48 chars.
pub fn generate_project_id(name: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 20 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "sandbox" } else { slug };

    let ms = now_ms();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) & 0xfff;
    let pid_mix = (u64::from(std::process::id()) & 0xff) << 12;
    let combined = (ms << 20) | pid_mix | seq;
    let suffix = to_base36(combined);
    let id = format!("p-{slug}-{suffix}");
    if id.len() <= 48 {
        id
    } else {
        id.chars().take(48).collect()
    }
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    out.into_iter().rev().collect()
}

pub fn validate_project_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        bail!("project_id must be 1..=48 characters");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("project_id contains invalid characters");
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectMeta {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub toolchain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub workspace_path: String,
    pub mount_status: String,
    pub mount_note: String,
    pub created_at_ms: u64,
    pub last_opened_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_closed_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub toolchain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub workspace_path: String,
    pub mount_status: String,
    pub exists_on_disk: bool,
    pub created_at_ms: u64,
    pub last_opened_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_closed_at_ms: Option<u64>,
    pub chat_messages: usize,
    pub review_revs: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RegistryFile {
    version: u32,
    projects: Vec<ProjectMeta>,
}

pub fn meta_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".petard").join("meta.json")
}

pub fn chat_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".petard").join("chat.json")
}

pub fn registry_path(workspace: &Path) -> PathBuf {
    workspace.join(".petard").join("projects.json")
}

/// Largest project file (`meta.json`, `projects.json`, `chat.json`, review `state.json`)
/// read here.
const MAX_STORE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Reads a project file the agent can write (#970). It is opened without blocking and read
/// only when it is a regular file of at most [`MAX_STORE_FILE_BYTES`]: a FIFO planted as
/// `meta.json` would otherwise hang the read, and callers such as the pin route read under
/// the host-state lock, so one hang would stall every route that takes it.
pub(crate) fn read_store_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_STORE_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} is larger than {MAX_STORE_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut raw = String::new();
    file.take(MAX_STORE_FILE_BYTES).read_to_string(&mut raw)?;
    Ok(raw)
}

/// Writes `value` as JSON to `path` through a fresh temporary file beside it, then renames
/// it over `path`.
///
/// The agent can write every directory these files live in (#973). So the temporary file
/// gets a name it cannot know in advance, and it is created only as a new regular file:
/// `O_CREAT | O_EXCL` (a FIFO, symlink or anything else already at that name is never
/// opened), `O_NOFOLLOW` and `O_NONBLOCK`. Nothing at `path` itself is ever opened: the
/// rename replaces a FIFO or symlink planted there. Callers such as
/// `HostState::persist_active_chat` hold the host-state lock, so a write that could block
/// on a planted FIFO would stall every route.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    let raw = serde_json::to_string_pretty(value)?;
    let (tmp, mut file) = create_fresh_tmp(path)?;
    let written = file
        .write_all(format!("{raw}\n").as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        anyhow!("rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

/// A new, empty regular file beside `path` under a name no one can predict, created
/// without following or opening anything already there.
fn create_fresh_tmp(path: &Path) -> Result<(PathBuf, fs::File)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut last = None;
    for _ in 0..8 {
        let nonce = fresh_nonce(SEQ.fetch_add(1, Ordering::Relaxed));
        let tmp = parent.join(format!(".{name}.{nonce:016x}.tmp"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            // Something already has the name (planted or left by a crash): take another.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e).with_context(|| format!("create {}", tmp.display())),
        }
    }
    Err(anyhow!(
        "no free temporary name beside {}: {}",
        path.display(),
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// 64 bits the agent cannot guess: the standard library's randomly keyed hasher over the
/// process id, a counter and the clock.
fn fresh_nonce(seq: u64) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.write_u64(seq);
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish()
}

pub fn save_project_meta(project_dir: &Path, meta: &ProjectMeta) -> Result<()> {
    write_json_atomic(&meta_path(project_dir), meta)
}

pub fn load_project_meta(project_dir: &Path) -> Result<ProjectMeta> {
    let path = meta_path(project_dir);
    let raw = read_store_file(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

/// Saves the chat as `chat.json`, scrubbed for disk (#1032,
/// [`crate::tool_output::chat_message_for_disk`]).
pub fn save_project_chat(project_dir: &Path, chat: &[ChatMessage]) -> Result<()> {
    if !project_dir.is_dir() {
        return Ok(());
    }
    let chat: Vec<ChatMessage> = chat
        .iter()
        .map(crate::tool_output::chat_message_for_disk)
        .collect();
    let chat = chat.as_slice();
    if chat.len() <= MAX_PERSISTED_CHAT {
        return write_json_atomic(&chat_path(project_dir), &chat);
    }
    // Keep the newest messages, and the chat summary in front of them: it stands in for
    // everything older, so dropping it would lose that context on reopen.
    let tail = &chat[chat.len() - (MAX_PERSISTED_CHAT - 1)..];
    let summary = chat[..chat.len() - tail.len()]
        .iter()
        .rev()
        .find(|m| m.is_summary());
    let slice: Vec<&ChatMessage> = match summary {
        Some(s) => std::iter::once(s).chain(tail.iter()).collect(),
        None => chat[chat.len() - MAX_PERSISTED_CHAT..].iter().collect(),
    };
    write_json_atomic(&chat_path(project_dir), &slice)
}

pub fn load_project_chat(project_dir: &Path) -> Vec<ChatMessage> {
    let path = chat_path(project_dir);
    let Ok(raw) = read_store_file(&path) else {
        return Vec::new();
    };
    // A chat saved before #1032 has raw previews, which replay gives back to the model.
    serde_json::from_str::<Vec<ChatMessage>>(&raw)
        .unwrap_or_default()
        .iter()
        .map(crate::tool_output::chat_message_for_disk)
        .collect()
}

fn count_chat_messages(project_dir: &Path) -> usize {
    load_project_chat(project_dir).len()
}

fn count_review_revs(workspace: &Path, project_id: &str) -> u32 {
    // Default container layout places `/review` beside `/workspace`.
    let review_dir = std::env::var_os("PETARD_REVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            workspace
                .parent()
                .map(|p| p.join("review"))
                .unwrap_or_else(|| PathBuf::from("/review"))
        });
    let state_path = review_dir
        .join("projects")
        .join(project_id)
        .join("state.json");
    let Ok(raw) = read_store_file(&state_path) else {
        return 0;
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| v.get("latest_rev").and_then(|n| n.as_u64()))
        .map(|n| n as u32)
        .unwrap_or(0)
}

fn read_registry(workspace: &Path) -> Vec<ProjectMeta> {
    let path = registry_path(workspace);
    let Ok(raw) = read_store_file(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<RegistryFile>(&raw)
        .map(|r| r.projects)
        .unwrap_or_default()
}

/// Reconciles `/workspace/.petard/projects.json` with `/workspace/projects/*/.petard/meta.json`.
pub fn sync_registry(
    workspace: &Path,
    upsert: Option<&ProjectMeta>,
    remove_id: Option<&str>,
) -> Vec<ProjectSummary> {
    let mut by_id: BTreeMap<String, ProjectMeta> = BTreeMap::new();
    for m in read_registry(workspace) {
        by_id.insert(m.id.clone(), m);
    }

    let projects_root = workspace.join("projects");
    if let Ok(rd) = fs::read_dir(&projects_root) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                if let Ok(m) = load_project_meta(&p) {
                    by_id.insert(m.id.clone(), m);
                }
            }
        }
    }

    if let Some(m) = upsert {
        by_id.insert(m.id.clone(), m.clone());
    }
    if let Some(id) = remove_id {
        by_id.remove(id);
    }

    let mut metas: Vec<ProjectMeta> = by_id.into_values().collect();
    metas.sort_by(|a, b| {
        b.last_opened_at_ms
            .cmp(&a.last_opened_at_ms)
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });

    let _ = write_json_atomic(
        &registry_path(workspace),
        &RegistryFile {
            version: 1,
            projects: metas.clone(),
        },
    );

    metas
        .into_iter()
        .map(|m| {
            let dir = PathBuf::from(&m.workspace_path);
            let exists_on_disk = dir.is_dir();
            let chat_messages = if exists_on_disk {
                count_chat_messages(&dir)
            } else {
                0
            };
            let review_revs = count_review_revs(workspace, &m.id);
            ProjectSummary {
                id: m.id,
                name: m.name,
                kind: m.kind,
                toolchain: m.toolchain,
                source_display: m.source_display,
                git_branch: m.git_branch,
                workspace_path: m.workspace_path,
                mount_status: m.mount_status,
                exists_on_disk,
                created_at_ms: m.created_at_ms,
                last_opened_at_ms: m.last_opened_at_ms,
                last_closed_at_ms: m.last_closed_at_ms,
                chat_messages,
                review_revs,
            }
        })
        .collect()
}

pub fn find_project(workspace: &Path, project_id: &str) -> Result<Option<(ProjectMeta, bool)>> {
    let id = validate_project_id(project_id)?;
    let dir = workspace.join("projects").join(&id);
    if dir.is_dir() {
        if let Ok(meta) = load_project_meta(&dir) {
            return Ok(Some((meta, true)));
        }
    }
    for m in read_registry(workspace) {
        if m.id == id {
            let exists = Path::new(&m.workspace_path).is_dir();
            return Ok(Some((m, exists)));
        }
    }
    Ok(None)
}

/// Longest name `rename_project` accepts.
pub const MAX_NAME_CHARS: usize = 80;

/// Gives a project a new display name; its id and folder stay. `Ok(None)` when the id is
/// unknown. The name is trimmed and must be 1 to [`MAX_NAME_CHARS`] characters, with no
/// control characters.
pub fn rename_project(
    workspace: &Path,
    project_id: &str,
    name: &str,
) -> Result<Option<ProjectMeta>> {
    let id = validate_project_id(project_id)?;
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        bail!("name must be 1 to {MAX_NAME_CHARS} characters");
    }
    let Some((mut meta, exists)) = find_project(workspace, &id)? else {
        return Ok(None);
    };
    meta.name = name.to_string();
    if exists {
        save_project_meta(&project_dir_for_meta(&meta)?, &meta)?;
    }
    let _ = sync_registry(workspace, Some(&meta), None);
    Ok(Some(meta))
}

pub fn delete_project(workspace: &Path, project_id: &str) -> Result<bool> {
    let id = validate_project_id(project_id)?;
    let dir = workspace.join("projects").join(&id);
    let existed_dir = dir.exists();
    if existed_dir {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    let existed_reg = read_registry(workspace).iter().any(|m| m.id == id);
    if !existed_dir && !existed_reg {
        return Ok(false);
    }
    let _ = sync_registry(workspace, None, Some(&id));
    Ok(true)
}

/// Auto-detects the sandbox toolchain profile from top-level project markers.
pub fn detect_toolchain(dir: &Path) -> &'static str {
    if dir.join("Cargo.toml").is_file() {
        return "rust-stable";
    }
    if dir.join("go.mod").is_file() {
        return "go-stable";
    }
    if dir.join("package.json").is_file() {
        return "node22";
    }
    if dir.join("pyproject.toml").is_file()
        || dir.join("requirements.txt").is_file()
        || dir.join("setup.py").is_file()
    {
        return "python3";
    }
    if dir.join("CMakeLists.txt").is_file() || dir.join("Makefile").is_file() {
        return "c-gnu";
    }
    let mut has_c = false;
    let mut has_py = false;
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                match ext {
                    "c" | "cc" | "cpp" | "h" | "hpp" => has_c = true,
                    "py" => has_py = true,
                    _ => {}
                }
            }
        }
    }
    if has_c {
        "c-gnu"
    } else if has_py {
        "python3"
    } else {
        "none"
    }
}

pub fn project_dir_for_meta(meta: &ProjectMeta) -> Result<PathBuf> {
    let p = PathBuf::from(&meta.workspace_path);
    if p.as_os_str().is_empty() {
        return Err(anyhow!("empty workspace_path"));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "petard-projstore-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// #970: a FIFO the agent plants as `meta.json` or `projects.json` is refused without
    /// blocking, so `find_project` (which the pin route runs under the host-state lock)
    /// answers at once. A regression hangs the read; the thread's timeout turns that into
    /// a failure.
    #[cfg(unix)]
    #[test]
    fn planted_fifos_are_refused_without_blocking() {
        use nix::sys::stat::Mode;
        let ws = scratch("fifo");
        let pdir = ws.join("projects").join("p1");
        fs::create_dir_all(pdir.join(".petard")).unwrap();
        fs::create_dir_all(ws.join(".petard")).unwrap();
        nix::unistd::mkfifo(&meta_path(&pdir), Mode::S_IRWXU).unwrap();
        nix::unistd::mkfifo(&registry_path(&ws), Mode::S_IRWXU).unwrap();
        nix::unistd::mkfifo(&chat_path(&pdir), Mode::S_IRWXU).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (w, d) = (ws.clone(), pdir.clone());
        std::thread::spawn(move || {
            let found = find_project(&w, "p1").map(|f| f.is_none());
            let meta = load_project_meta(&d).is_err();
            let chat = load_project_chat(&d).is_empty();
            let _ = tx.send((found.ok(), meta, chat));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a planted FIFO blocked the read");
        assert_eq!(got, (Some(true), true, true));
        assert!(
            read_store_file(&pdir.join(".petard")).is_err(),
            "a directory"
        );
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn generated_ids_are_unique_sanitized_and_bounded() {
        let a = generate_project_id("My Weird / Project Name!!!");
        let b = generate_project_id("My Weird / Project Name!!!");
        assert_ne!(a, b);
        assert!(a.starts_with("p-my-weird-project-"));
        assert!(a.len() <= 48 && b.len() <= 48);
        assert!(validate_project_id(&a).is_ok());
        assert!(validate_project_id("../escape").is_err());
    }

    #[test]
    fn meta_chat_and_registry_roundtrip_and_missing_detection() {
        let ws = scratch("roundtrip");
        let id = generate_project_id("bugsum");
        let pdir = ws.join("projects").join(&id);
        fs::create_dir_all(&pdir).unwrap();
        let meta = ProjectMeta {
            id: id.clone(),
            name: "bugsum".into(),
            kind: "chat".into(),
            toolchain: "c-gnu".into(),
            source_display: None,
            git_branch: None,
            workspace_path: pdir.display().to_string(),
            mount_status: "ready".into(),
            mount_note: "ok".into(),
            created_at_ms: 100,
            last_opened_at_ms: 200,
            last_closed_at_ms: None,
        };
        save_project_meta(&pdir, &meta).unwrap();
        let mut msgs = Vec::new();
        for i in 0..205 {
            msgs.push(ChatMessage::simple("user", format!("msg-{i}")));
        }
        save_project_chat(&pdir, &msgs).unwrap();
        let loaded_chat = load_project_chat(&pdir);
        assert_eq!(loaded_chat.len(), MAX_PERSISTED_CHAT);
        assert_eq!(loaded_chat[0].text, "msg-5");

        let list = sync_registry(&ws, Some(&meta), None);
        assert_eq!(list.len(), 1);
        assert!(list[0].exists_on_disk);
        assert_eq!(list[0].chat_messages, MAX_PERSISTED_CHAT);

        // Removing the directory marks exists_on_disk = false in the registry.
        fs::remove_dir_all(&pdir).unwrap();
        let list2 = sync_registry(&ws, None, None);
        assert_eq!(list2.len(), 1);
        assert!(!list2[0].exists_on_disk);

        assert!(delete_project(&ws, &id).unwrap());
        assert!(sync_registry(&ws, None, None).is_empty());
    }

    #[test]
    fn detect_toolchain_recognizes_markers() {
        let d = scratch("tc");
        assert_eq!(detect_toolchain(&d), "none");
        fs::write(d.join("main.c"), "int main(){return 0;}").unwrap();
        assert_eq!(detect_toolchain(&d), "c-gnu");
        fs::write(d.join("Cargo.toml"), "[package]\nname=\"x\"").unwrap();
        assert_eq!(detect_toolchain(&d), "rust-stable");
        let g = scratch("tc-go");
        fs::write(g.join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(detect_toolchain(&g), "go-stable");
    }
}
