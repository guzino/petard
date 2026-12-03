// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Recent Projects: the `recents.json` sidecar next to `settings.json`.
//!
//! Zero-secret invariant: URLs pass through `strip_userinfo` before they are stored or shown,
//! and nothing here ever holds a token, password or key passphrase.

use crate::menu::RecentMenuEntry;
use crate::ssh_tunnel::SshProfile;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "recents.json";
pub const VERSION: u32 = 1;
pub const MAX_PINNED: usize = 12;
pub const MAX_UNPINNED: usize = 20;
pub const MAX_SSH_PROFILES: usize = 20;
/// Longest unsent composer draft kept per entry, in bytes.
pub const DRAFT_MAX: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecentSource {
    Local,
    Git,
    Ssh,
    Github,
    /// A project that only lives in the sandbox (agent chat sessions).
    Sandbox,
}

impl RecentSource {
    /// Text-only badge; sandbox projects carry none, matching the titlebar.
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::Local => Some("LOCAL"),
            Self::Git => Some("GIT"),
            Self::Ssh => Some("SSH"),
            Self::Github => Some("GITHUB"),
            Self::Sandbox => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Locator {
    Local {
        path: String,
    },
    Git {
        url: String,
        #[serde(default)]
        branch: Option<String>,
    },
    Ssh {
        user: String,
        host: String,
        port: u16,
        #[serde(default)]
        path: String,
    },
    Github {
        owner: String,
        repo: String,
        #[serde(default)]
        branch: Option<String>,
    },
    Sandbox {
        #[serde(default)]
        workspace_path: String,
    },
}

impl Locator {
    pub fn source(&self) -> RecentSource {
        match self {
            Self::Local { .. } => RecentSource::Local,
            Self::Git { .. } => RecentSource::Git,
            Self::Ssh { .. } => RecentSource::Ssh,
            Self::Github { .. } => RecentSource::Github,
            Self::Sandbox { .. } => RecentSource::Sandbox,
        }
    }

    fn sanitized(self) -> Self {
        match self {
            Self::Git { url, branch } => Self::Git {
                url: strip_userinfo(&url),
                branch,
            },
            Self::Local { path } => Self::Local {
                path: strip_extended_prefix(&path),
            },
            other => other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentProject {
    pub id: String,
    pub name: String,
    pub locator: Locator,
    #[serde(default)]
    pub surface_url: String,
    #[serde(default)]
    pub host_project_id: Option<String>,
    #[serde(default)]
    pub toolchain: String,
    #[serde(default)]
    pub last_opened_unix: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
}

impl RecentProject {
    pub fn source(&self) -> RecentSource {
        self.locator.source()
    }

    /// Same project on the same sandbox, or the same origin when no host id is known.
    fn same_project(&self, other: &RecentProject) -> bool {
        match (&self.host_project_id, &other.host_project_id) {
            (Some(a), Some(b)) => a == b && self.surface_url == other.surface_url,
            _ => self.locator == other.locator,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct RecentsFile {
    version: u32,
    #[serde(default)]
    recent_projects: Vec<RecentProject>,
    /// Saved Connect via SSH profiles: coordinates and an optional key path, never key material.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ssh_profiles: Vec<SshProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Undo {
    Removed {
        entry: Box<RecentProject>,
        index: usize,
    },
    Cleared(Vec<RecentProject>),
}

/// Monotonic source for [`RecentsSnapshot::generation`].
static SNAPSHOT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Serialized recents ready to be written, possibly from a worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentsSnapshot {
    pub path: PathBuf,
    pub body: String,
    /// Taken-at order; older snapshots are skipped if a newer one was already written.
    pub generation: u64,
}

impl RecentsSnapshot {
    /// Atomically writes this snapshot unless a newer snapshot for the same path was already
    /// written (returns `Ok(false)` then). Safe to call from worker threads.
    pub fn write(&self) -> std::io::Result<bool> {
        static WRITTEN: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, u64>>> =
            std::sync::Mutex::new(None);
        let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        let last = written.get_or_insert_with(Default::default);
        if last.get(&self.path).is_some_and(|g| *g > self.generation) {
            return Ok(false);
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp_name = self.path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(".tmp");
        let tmp = self.path.with_file_name(tmp_name);
        std::fs::write(&tmp, &self.body)?;
        std::fs::rename(&tmp, &self.path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        last.insert(self.path.clone(), self.generation);
        Ok(true)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Recents {
    items: Vec<RecentProject>,
    ssh_profiles: Vec<SshProfile>,
    missing: HashSet<String>,
    undo: Option<Undo>,
    path: Option<PathBuf>,
    next_id: u64,
}

pub fn bad_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bad");
    path.with_file_name(name)
}

impl Recents {
    /// Missing file: empty. Unreadable file: moved to `recents.json.bad`, empty, plus a notice.
    /// A bare JSON array (pre-versioned layout) is migrated in place on the next save.
    pub fn load(path: Option<PathBuf>) -> (Self, Option<String>) {
        let mut out = Self {
            path: path.clone(),
            ..Self::default()
        };
        let Some(path) = path else {
            return (out, None);
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (out, None),
            Err(e) => return (out, Some(format!("Recent projects not loaded: {e}"))),
        };
        match parse(&raw) {
            Some((items, profiles)) => {
                out.items = items.into_iter().map(sanitize).collect();
                out.ssh_profiles = profiles.into_iter().filter(valid_profile).collect();
                (out, None)
            }
            None => {
                let notice = match std::fs::rename(&path, bad_path(&path)) {
                    Ok(()) => format!(
                        "Recent projects reset: {FILE_NAME} was unreadable (kept as {FILE_NAME}.bad)"
                    ),
                    Err(e) => format!("Recent projects reset: {FILE_NAME} was unreadable ({e})"),
                };
                (out, Some(notice))
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(snapshot) = self.save_snapshot() else {
            return Ok(());
        };
        snapshot.write().map(|_| ())
    }

    /// Captures the target path and serialized JSON in memory so disk I/O can run off the UI
    /// thread. Each snapshot gets a generation when taken, so a write that lands late can never
    /// replace a newer one already on disk.
    pub fn save_snapshot(&self) -> Option<RecentsSnapshot> {
        self.path.as_ref().map(|p| RecentsSnapshot {
            path: p.clone(),
            body: format!(
                "{}
",
                self.to_json()
            ),
            generation: SNAPSHOT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        })
    }

    pub fn to_json(&self) -> String {
        let file = RecentsFile {
            version: VERSION,
            recent_projects: self.items.iter().cloned().map(sanitize).collect(),
            ssh_profiles: self
                .ssh_profiles
                .iter()
                .filter(|p| valid_profile(p))
                .cloned()
                .collect(),
        };
        serde_json::to_string_pretty(&file).unwrap_or_else(|_| "{}".into())
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn get(&self, id: &str) -> Option<&RecentProject> {
        self.items.iter().find(|r| r.id == id)
    }

    pub fn find_host(&self, host_project_id: &str, surface_url: &str) -> Option<&RecentProject> {
        self.items.iter().find(|r| {
            r.host_project_id.as_deref() == Some(host_project_id) && r.surface_url == surface_url
        })
    }

    pub fn all(&self) -> &[RecentProject] {
        &self.items
    }

    /// `(pinned, recent)`, each newest first.
    pub fn sections(&self) -> (Vec<&RecentProject>, Vec<&RecentProject>) {
        let mut sorted: Vec<&RecentProject> = self.items.iter().collect();
        sorted.sort_by_key(|r| std::cmp::Reverse(r.last_opened_unix));
        sorted.into_iter().partition(|r| r.pinned)
    }

    pub fn menu_entries(&self) -> Vec<RecentMenuEntry> {
        let (pinned, recent) = self.sections();
        pinned
            .into_iter()
            .chain(recent)
            .map(|r| RecentMenuEntry {
                id: r.id.clone(),
                name: r.name.clone(),
                pinned: r.pinned,
            })
            .collect()
    }

    /// Records an open: refreshes an existing entry (keeping its id, pin and draft) or adds a
    /// new one, then drops the oldest unpinned entries past `MAX_UNPINNED`.
    pub fn upsert(&mut self, entry: RecentProject) -> String {
        let entry = sanitize(entry);
        let id = if let Some(existing) = self.items.iter_mut().find(|r| r.same_project(&entry)) {
            existing.name = entry.name;
            existing.locator = entry.locator;
            existing.toolchain = entry.toolchain;
            existing.host_project_id = entry.host_project_id.or(existing.host_project_id.take());
            existing.last_opened_unix = entry.last_opened_unix;
            existing.id.clone()
        } else {
            let mut entry = entry;
            if entry.id.is_empty() || self.get(&entry.id).is_some() {
                entry.id = self.fresh_id(entry.last_opened_unix);
            }
            let id = entry.id.clone();
            self.items.push(entry);
            id
        };
        self.missing.remove(&id);
        self.enforce_cap();
        id
    }

    fn fresh_id(&mut self, now: u64) -> String {
        loop {
            self.next_id += 1;
            let id = format!("r-{now:x}-{}", self.next_id);
            if self.get(&id).is_none() {
                return id;
            }
        }
    }

    fn enforce_cap(&mut self) {
        let mut unpinned: Vec<(u64, String)> = self
            .items
            .iter()
            .filter(|r| !r.pinned)
            .map(|r| (r.last_opened_unix, r.id.clone()))
            .collect();
        if unpinned.len() <= MAX_UNPINNED {
            return;
        }
        unpinned.sort_by_key(|a| std::cmp::Reverse(a.0));
        let drop: HashSet<String> = unpinned
            .into_iter()
            .skip(MAX_UNPINNED)
            .map(|(_, id)| id)
            .collect();
        self.items.retain(|r| !drop.contains(&r.id));
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<(), String> {
        let count = self.items.iter().filter(|r| r.pinned).count();
        let Some(entry) = self.items.iter_mut().find(|r| r.id == id) else {
            return Err("That project is no longer in the list.".into());
        };
        if pinned && !entry.pinned && count >= MAX_PINNED {
            return Err(format!("Up to {MAX_PINNED} projects can be pinned."));
        }
        entry.pinned = pinned;
        self.enforce_cap();
        Ok(())
    }

    /// Removes the entry from the list only; files on disk and in the sandbox are untouched.
    pub fn remove(&mut self, id: &str) -> Option<String> {
        let index = self.items.iter().position(|r| r.id == id)?;
        let entry = self.items.remove(index);
        let name = entry.name.clone();
        self.missing.remove(id);
        self.undo = Some(Undo::Removed {
            entry: Box::new(entry),
            index,
        });
        Some(name)
    }

    pub fn clear(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.undo = Some(Undo::Cleared(std::mem::take(&mut self.items)));
        self.missing.clear();
    }

    pub fn can_undo(&self) -> bool {
        self.undo.is_some()
    }

    pub fn undo(&mut self) -> bool {
        match self.undo.take() {
            Some(Undo::Removed { entry, index }) => {
                let index = index.min(self.items.len());
                self.items.insert(index, *entry);
                true
            }
            Some(Undo::Cleared(items)) => {
                self.items = items;
                true
            }
            None => false,
        }
    }

    pub fn set_draft(&mut self, id: &str, draft: &str) {
        if let Some(entry) = self.items.iter_mut().find(|r| r.id == id) {
            entry.draft = clip_draft(draft);
        }
    }

    pub fn take_draft(&mut self, id: &str) -> Option<String> {
        self.items
            .iter_mut()
            .find(|r| r.id == id)
            .and_then(|r| r.draft.take())
    }

    pub fn set_local_path(&mut self, id: &str, path: &str) -> bool {
        let Some(entry) = self.items.iter_mut().find(|r| r.id == id) else {
            return false;
        };
        let Locator::Local { path: p } = &mut entry.locator else {
            return false;
        };
        *p = strip_extended_prefix(path.trim());
        self.missing.remove(id);
        true
    }

    pub fn is_missing(&self, id: &str) -> bool {
        self.missing.contains(id)
    }

    pub fn set_missing(&mut self, missing: HashSet<String>) {
        self.missing = missing;
    }

    pub fn mark_missing(&mut self, id: &str) {
        self.missing.insert(id.to_string());
    }

    pub fn ssh_profiles(&self) -> &[SshProfile] {
        &self.ssh_profiles
    }

    /// Adds or replaces the profile with the same id, most recent first. Invalid ones are dropped.
    pub fn upsert_ssh_profile(&mut self, profile: SshProfile) {
        if !valid_profile(&profile) {
            return;
        }
        self.ssh_profiles.retain(|p| p.id != profile.id);
        self.ssh_profiles.insert(0, profile);
        self.ssh_profiles.truncate(MAX_SSH_PROFILES);
    }

    pub fn remove_ssh_profile(&mut self, id: &str) -> bool {
        let before = self.ssh_profiles.len();
        self.ssh_profiles.retain(|p| p.id != id);
        self.ssh_profiles.len() != before
    }
}

fn parse(raw: &str) -> Option<(Vec<RecentProject>, Vec<SshProfile>)> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    if value.is_array() {
        return serde_json::from_value(value).ok().map(|v| (v, Vec::new()));
    }
    let file: RecentsFile = serde_json::from_value(value).ok()?;
    Some((file.recent_projects, file.ssh_profiles))
}

fn valid_profile(p: &SshProfile) -> bool {
    !p.id.is_empty() && p.validate().is_ok()
}

fn sanitize(mut r: RecentProject) -> RecentProject {
    r.locator = r.locator.sanitized();
    r.surface_url = strip_userinfo(&r.surface_url);
    r.draft = r.draft.as_deref().and_then(clip_draft);
    r
}

fn clip_draft(draft: &str) -> Option<String> {
    if draft.trim().is_empty() {
        return None;
    }
    let mut end = draft.len().min(DRAFT_MAX);
    while !draft.is_char_boundary(end) {
        end -= 1;
    }
    Some(draft[..end].to_string())
}

/// Drops `user:password@` from a URL authority. Text that is not a URL is returned unchanged.
pub fn strip_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{}{}", &url[..scheme_end + 3], &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Drops the Windows extended-length prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) that `canonicalize` adds.
pub fn strip_extended_prefix(path: &str) -> String {
    if let Some(rest) = path
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| path.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// Paths under the home directory display as `~\...`, so no user name is shown.
pub fn display_path(path: &str, home: Option<&str>) -> String {
    let path = &strip_extended_prefix(path);
    if let Some(home) = home.map(|h| h.trim_end_matches(['\\', '/'])) {
        if !home.is_empty() && path.len() >= home.len() {
            let (head, tail) = path.split_at(home.len());
            if head.eq_ignore_ascii_case(home) && (tail.is_empty() || tail.starts_with(['\\', '/']))
            {
                return format!("~{tail}");
            }
        }
    }
    path.to_string()
}

/// One-line subtitle under the name.
pub fn subtitle(r: &RecentProject, home: Option<&str>) -> String {
    match &r.locator {
        Locator::Local { path } => display_path(path, home),
        Locator::Git { url, branch } => match branch.as_deref().filter(|b| !b.is_empty()) {
            Some(b) => format!("{} @ {b}", strip_userinfo(url)),
            None => strip_userinfo(url),
        },
        Locator::Ssh {
            user,
            host,
            port,
            path,
        } => format!("{user}@{host}:{port} {path}")
            .trim_end()
            .to_string(),
        Locator::Github {
            owner,
            repo,
            branch,
        } => match branch.as_deref().filter(|b| !b.is_empty()) {
            Some(b) => format!("{owner}/{repo} @ {b}"),
            None => format!("{owner}/{repo}"),
        },
        Locator::Sandbox { .. } => match &r.host_project_id {
            Some(id) => format!("Sandbox project {id}"),
            None => "Sandbox project".into(),
        },
    }
}

/// Short relative time; `now` and `then` are Unix seconds.
pub fn rel_time(now: u64, then: u64) -> String {
    let dt = now.saturating_sub(then);
    let (y_now, _, _) = civil(now);
    let day_now = now / 86_400;
    let day_then = then / 86_400;
    if dt < 60 {
        "just now".into()
    } else if dt < 3600 {
        format!("{} min ago", dt / 60)
    } else if dt < 86_400 && day_now == day_then {
        format!("{}h ago", dt / 3600)
    } else if day_now.saturating_sub(day_then) <= 1 {
        "yesterday".into()
    } else if day_now - day_then < 7 {
        format!("{} days ago", day_now - day_then)
    } else {
        let (y, m, d) = civil(then);
        if y == y_now {
            format!("{} {d}", MONTHS[(m - 1) as usize])
        } else {
            format!("{y:04}-{m:02}-{d:02}")
        }
    }
}

/// Absolute time for tooltips. There is no time zone database here, so it says UTC.
pub fn abs_time(unix: u64) -> String {
    let (y, m, d) = civil(unix);
    let secs = unix % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        (secs % 3600) / 60
    )
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `(year, month 1..=12, day 1..=31)` for Unix seconds (proleptic Gregorian, UTC).
fn civil(unix: u64) -> (i64, u32, u32) {
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// One sandbox project from `GET /api/projects`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SandboxProject {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub toolchain: String,
    #[serde(default)]
    pub source_display: Option<String>,
    #[serde(default)]
    pub exists_on_disk: bool,
    #[serde(default)]
    pub last_opened_at_ms: u64,
    /// The project's folder in the sandbox (`/workspace/projects/<id>`).
    #[serde(default)]
    pub workspace_path: String,
}

impl SandboxProject {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// `GET /api/projects`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ProjectList {
    #[serde(default)]
    pub active_project_id: Option<String>,
    #[serde(default)]
    pub projects: Vec<SandboxProject>,
}

/// Ids of entries whose project is gone. Entries with a host id are judged by the sandbox list
/// of `surface` (skipped when it could not be read, or when they belong to another sandbox);
/// other local entries by `exists` on their path.
pub fn compute_missing(
    entries: &[RecentProject],
    surface: &str,
    sandbox: Option<&[SandboxProject]>,
    exists: impl Fn(&Path) -> bool,
) -> HashSet<String> {
    let surface = strip_userinfo(surface);
    entries
        .iter()
        .filter(|r| match (&r.host_project_id, &r.locator) {
            (Some(_), _) if !r.surface_url.is_empty() && r.surface_url != surface => false,
            (Some(hid), _) => {
                sandbox.is_some_and(|list| !list.iter().any(|p| &p.id == hid && p.exists_on_disk))
            }
            (None, Locator::Local { path }) => !exists(Path::new(path)),
            _ => false,
        })
        .map(|r| r.id.clone())
        .collect()
}

/// What a missing row offers inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingAction {
    Locate,
    Remove,
    Cancel,
}

pub fn missing_actions(r: &RecentProject) -> &'static [MissingAction] {
    match (&r.locator, &r.host_project_id) {
        (Locator::Local { .. }, None) => &[
            MissingAction::Locate,
            MissingAction::Remove,
            MissingAction::Cancel,
        ],
        _ => &[MissingAction::Remove, MissingAction::Cancel],
    }
}

pub fn missing_message(r: &RecentProject) -> &'static str {
    match (&r.locator, &r.host_project_id) {
        (Locator::Local { .. }, None) => "Folder not found.",
        _ => "This project is no longer in the sandbox.",
    }
}

/// Recent entry for the project the host has open.
pub fn from_host(p: &crate::HostProject, surface_url: &str, now: u64) -> RecentProject {
    let source = p.source.as_deref().map(strip_userinfo).unwrap_or_default();
    let branch = p.git_branch.clone().filter(|b| !b.is_empty());
    let locator = match p.kind.as_str() {
        "github" => match parse_github(&source) {
            Some((owner, repo)) => Locator::Github {
                owner,
                repo,
                branch,
            },
            None => Locator::Git {
                url: source,
                branch,
            },
        },
        "clone" | "git" => Locator::Git {
            url: source,
            branch,
        },
        _ => Locator::Sandbox {
            workspace_path: p.workspace_path.clone(),
        },
    };
    RecentProject {
        id: String::new(),
        name: if p.name.is_empty() {
            p.id.clone()
        } else {
            p.name.clone()
        },
        locator,
        surface_url: strip_userinfo(surface_url),
        host_project_id: Some(p.id.clone()).filter(|s| !s.is_empty()),
        toolchain: p.toolchain.clone(),
        last_opened_unix: now,
        pinned: false,
        draft: None,
    }
}

fn parse_github(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let mut parts = rest.trim_end_matches('/').splitn(3, '/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next().filter(|s| !s.is_empty())?;
    Some((owner.into(), repo.trim_end_matches(".git").into()))
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_852_800; // 2026-11-28 08:00 UTC

    fn entry(name: &str, at: u64) -> RecentProject {
        RecentProject {
            id: String::new(),
            name: name.into(),
            locator: Locator::Sandbox {
                workspace_path: format!("/workspace/projects/{name}"),
            },
            surface_url: "http://127.0.0.1:7410".into(),
            host_project_id: Some(name.into()),
            toolchain: "none".into(),
            last_opened_unix: at,
            pinned: false,
            draft: None,
        }
    }

    fn local(name: &str, path: &str) -> RecentProject {
        RecentProject {
            locator: Locator::Local { path: path.into() },
            host_project_id: None,
            ..entry(name, NOW)
        }
    }

    #[test]
    fn extended_length_prefix_is_stripped_from_local_recents() {
        assert_eq!(strip_extended_prefix(r"\\?\C:\Temp\p"), r"C:\Temp\p");
        assert_eq!(
            strip_extended_prefix(r"\\?\UNC\server\share\p"),
            r"\\server\share\p"
        );
        assert_eq!(strip_extended_prefix(r"C:\Temp\p"), r"C:\Temp\p");
        assert_eq!(strip_extended_prefix("/home/u/p"), "/home/u/p");

        let mut r = Recents::default();
        let id = r.upsert(local(
            "petard-entry-import",
            r"\\?\C:\Users\Public\AppData\Local\Temp\petard-entry-import",
        ));
        let stored = r.get(&id).unwrap();
        assert_eq!(
            stored.locator,
            Locator::Local {
                path: r"C:\Users\Public\AppData\Local\Temp\petard-entry-import".into()
            }
        );
        assert_eq!(
            subtitle(stored, None),
            r"C:\Users\Public\AppData\Local\Temp\petard-entry-import"
        );
        assert_eq!(
            display_path(r"\\?\C:\Users\me\code\p", Some(r"C:\Users\me")),
            r"~\code\p"
        );

        assert!(r.set_local_path(&id, r"\\?\D:\moved"));
        assert_eq!(
            r.get(&id).unwrap().locator,
            Locator::Local {
                path: r"D:\moved".into()
            }
        );
    }

    #[test]
    fn e6_rel_time_buckets() {
        assert_eq!(civil(NOW), (2026, 11, 28));
        assert_eq!(rel_time(NOW, NOW - 5), "just now");
        assert_eq!(rel_time(NOW, NOW - 125), "2 min ago");
        assert_eq!(rel_time(NOW, NOW - 3 * 3600 - 10), "3h ago");
        assert_eq!(
            rel_time(NOW, NOW - 9 * 3600),
            "yesterday",
            "earlier calendar day"
        );
        assert_eq!(rel_time(NOW, NOW - 30 * 3600), "yesterday");
        assert_eq!(rel_time(NOW, NOW - 3 * 86_400), "3 days ago");
        assert_eq!(rel_time(NOW, NOW - 26 * 86_400), "Nov 2");
        assert_eq!(rel_time(NOW, NOW - 400 * 86_400), "2025-10-24");
        assert_eq!(
            rel_time(NOW, NOW + 50),
            "just now",
            "clock skew never goes negative"
        );
        assert_eq!(abs_time(NOW), "2026-11-28 08:00 UTC");
    }

    #[test]
    fn e7_recents_upsert_moves_to_top_and_caps_at_20_unpinned() {
        let mut r = Recents::default();
        for i in 0..25 {
            r.upsert(entry(&format!("p{i}"), NOW - 1000 + i));
        }
        assert_eq!(r.len(), MAX_UNPINNED);
        let (_, recent) = r.sections();
        assert_eq!(recent[0].name, "p24");
        assert!(
            r.find_host("p0", "http://127.0.0.1:7410").is_none(),
            "oldest dropped"
        );

        let id = r
            .find_host("p10", "http://127.0.0.1:7410")
            .unwrap()
            .id
            .clone();
        let again = r.upsert(entry("p10", NOW));
        assert_eq!(again, id, "reopening keeps the entry id");
        assert_eq!(r.len(), MAX_UNPINNED);
        assert_eq!(r.sections().1[0].name, "p10");

        let mut other_surface = entry("p10", NOW);
        other_surface.surface_url = "http://127.0.0.1:17410".into();
        assert_ne!(
            r.upsert(other_surface),
            id,
            "a different sandbox is a different entry"
        );
    }

    #[test]
    fn e8_recents_pin_unpin_remove_undo_roundtrip() {
        let mut r = Recents::default();
        let a = r.upsert(entry("a", NOW - 10));
        let b = r.upsert(entry("b", NOW));
        r.set_pinned(&a, true).unwrap();
        let (pinned, recent) = r.sections();
        assert_eq!(pinned[0].id, a);
        assert_eq!(recent[0].id, b);
        assert_eq!(r.menu_entries()[0].id, a, "pinned first in Open Recent");

        assert_eq!(r.remove(&a).as_deref(), Some("a"));
        assert!(r.get(&a).is_none() && r.can_undo());
        assert!(r.undo());
        assert!(r.get(&a).unwrap().pinned, "undo restores the pin");
        r.set_pinned(&a, false).unwrap();
        assert!(r.sections().0.is_empty());

        r.clear();
        assert!(r.is_empty());
        assert!(r.undo());
        assert_eq!(r.len(), 2);
        assert!(!r.undo(), "one undo per action");

        for i in 0..MAX_PINNED {
            let id = r.upsert(entry(&format!("x{i}"), NOW + i as u64));
            r.set_pinned(&id, true).unwrap();
        }
        assert!(r.set_pinned(&b, true).unwrap_err().contains("12"));
    }

    #[test]
    fn e9_recents_json_roundtrip_and_version_migration_and_corrupt_file_falls_back_to_empty_with_toast(
    ) {
        let dir = std::env::temp_dir().join(format!("petard-recents-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);

        let (mut r, notice) = Recents::load(Some(path.clone()));
        assert!(r.is_empty() && notice.is_none(), "missing file is silent");
        let id = r.upsert(entry("demo", NOW));
        r.set_draft(&id, "half a thought");
        r.save().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\": 1"));
        let (back, notice) = Recents::load(Some(path.clone()));
        assert!(notice.is_none());
        assert_eq!(back.all(), r.all());

        let legacy = serde_json::to_string(&vec![entry("old", NOW)]).unwrap();
        std::fs::write(&path, legacy).unwrap();
        let (migrated, notice) = Recents::load(Some(path.clone()));
        assert!(notice.is_none());
        assert_eq!(migrated.all()[0].name, "old");

        std::fs::write(&path, "{ not json").unwrap();
        let (reset, notice) = Recents::load(Some(path.clone()));
        assert!(reset.is_empty());
        assert!(notice.unwrap().contains("recents.json.bad"));
        assert!(bad_path(&path).exists() && !path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e10_strip_userinfo_removes_credentials_from_store_and_display() {
        assert_eq!(
            strip_userinfo("https://user:secret@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            strip_userinfo("https://example.org/x@y"),
            "https://example.org/x@y"
        );
        assert_eq!(strip_userinfo("C:\\src\\demo"), "C:\\src\\demo");

        let mut r = Recents::default();
        let mut e = entry("leak", NOW);
        e.locator = Locator::Git {
            url: "https://user:secret@example.org/acme/hello.git".into(),
            branch: Some("main".into()),
        };
        e.host_project_id = None;
        let id = r.upsert(e);
        assert!(!r.to_json().contains("secret"));
        let shown = subtitle(r.get(&id).unwrap(), None);
        assert_eq!(shown, "https://example.org/acme/hello.git @ main");

        let host = crate::HostProject {
            id: "p-hello-1".into(),
            name: "hello".into(),
            kind: "github".into(),
            source: Some("https://tok:secret@github.com/acme/hello.git".into()),
            ..Default::default()
        };
        let from = from_host(&host, "http://u:secret@127.0.0.1:7410", NOW);
        assert_eq!(
            from.locator,
            Locator::Github {
                owner: "acme".into(),
                repo: "hello".into(),
                branch: None
            }
        );
        assert!(!serde_json::to_string(&from).unwrap().contains("secret"));
        assert_eq!(
            display_path("C:\\Users\\sam\\src\\demo", Some("C:\\Users\\sam")),
            "~\\src\\demo"
        );
        assert_eq!(
            display_path("C:\\Users\\samuel\\x", Some("C:\\Users\\sam")),
            "C:\\Users\\samuel\\x"
        );
    }

    #[test]
    fn e11_missing_local_path_marks_row_and_offers_locate_remove() {
        let gone = local("gone", "C:\\nowhere\\gone");
        let here = local("here", "C:\\src\\here");
        let mut sandboxed = entry("p-chat-1", NOW);
        sandboxed.id = "s".into();
        let mut deleted = entry("p-chat-2", NOW);
        deleted.id = "d".into();
        let mut items = vec![gone, here, sandboxed, deleted];
        items[0].id = "g".into();
        items[1].id = "h".into();
        let list = vec![
            SandboxProject {
                id: "p-chat-1".into(),
                exists_on_disk: true,
                ..Default::default()
            },
            SandboxProject {
                id: "p-chat-2".into(),
                exists_on_disk: false,
                ..Default::default()
            },
        ];
        let exists = |p: &Path| p == Path::new("C:\\src\\here");
        const SURFACE: &str = "http://127.0.0.1:7410";
        let missing = compute_missing(&items, SURFACE, Some(&list), exists);
        assert_eq!(missing, HashSet::from(["g".to_string(), "d".to_string()]));
        let offline = compute_missing(&items, SURFACE, None, exists);
        assert_eq!(
            offline,
            HashSet::from(["g".to_string()]),
            "offline never blames the sandbox"
        );

        assert_eq!(
            missing_actions(&items[0]),
            &[
                MissingAction::Locate,
                MissingAction::Remove,
                MissingAction::Cancel
            ]
        );
        assert_eq!(missing_message(&items[0]), "Folder not found.");
        assert_eq!(
            missing_actions(&items[3]),
            &[MissingAction::Remove, MissingAction::Cancel]
        );

        let mut r = Recents::default();
        for e in items {
            r.upsert(e);
        }
        let gid = r.all()[0].id.clone();
        r.mark_missing(&gid);
        assert!(r.is_missing(&gid));
        assert!(r.set_local_path(&gid, "C:\\src\\moved"));
        assert!(!r.is_missing(&gid), "Locate clears the missing mark");
    }

    #[test]
    fn drafts_are_clipped_at_8_kb_on_a_char_boundary() {
        let mut r = Recents::default();
        let id = r.upsert(entry("d", NOW));
        r.set_draft(&id, &"ab".repeat(5000));
        assert_eq!(r.get(&id).unwrap().draft.as_ref().unwrap().len(), DRAFT_MAX);
        r.set_draft(&id, "   ");
        assert_eq!(r.take_draft(&id), None);
        r.set_draft(&id, "keep");
        assert_eq!(r.take_draft(&id).as_deref(), Some("keep"));
        assert_eq!(r.take_draft(&id), None);
    }

    fn profile(host: &str) -> SshProfile {
        SshProfile {
            id: format!("ssh-alice-{host}-22"),
            label: format!("alice@{host}"),
            host: host.into(),
            port: 22,
            user: "alice".into(),
            remote_surface_port: 7410,
            identity_file_path: Some("C:\\keys\\id_ed25519".into()),
        }
    }

    #[test]
    fn f15_ssh_profiles_persist_without_key_material() {
        let dir = std::env::temp_dir().join(format!("petard-f15-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let (mut r, _) = Recents::load(Some(path.clone()));
        r.upsert_ssh_profile(profile("a.example"));
        r.upsert_ssh_profile(profile("b.example"));
        r.upsert_ssh_profile(profile("a.example"));
        let mut bad = profile("x");
        bad.host = "-oProxyCommand=calc".into();
        r.upsert_ssh_profile(bad);
        let mut no_id = profile("y");
        no_id.id.clear();
        r.upsert_ssh_profile(no_id);
        let ids: Vec<_> = r.ssh_profiles().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["ssh-alice-a.example-22", "ssh-alice-b.example-22"]);
        r.save().unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"ssh_profiles\""));
        assert!(raw.contains("id_ed25519"), "the key path is kept");
        for word in ["PRIVATE KEY", "passphrase", "password", "token"] {
            assert!(!raw.contains(word), "{word}");
        }
        let (back, notice) = Recents::load(Some(path.clone()));
        assert_eq!(notice, None);
        assert_eq!(back.ssh_profiles(), r.ssh_profiles());

        assert!(r.remove_ssh_profile("ssh-alice-a.example-22"));
        assert!(!r.remove_ssh_profile("ssh-alice-a.example-22"));
        r.clear();
        assert_eq!(
            r.ssh_profiles().len(),
            1,
            "Clear recents keeps saved profiles"
        );
        let _ = std::fs::remove_dir_all(dir);

        assert!(!Recents::default().to_json().contains("ssh_profiles"));
    }

    #[test]
    fn f25_entries_from_another_sandbox_are_not_marked_missing() {
        let local_entry = entry("p-local", NOW);
        let mut remote = entry("p-remote", NOW);
        remote.surface_url = "ssh://dev.example.com:22/7410".into();
        remote.locator = Locator::Ssh {
            user: "alice".into(),
            host: "dev.example.com".into(),
            port: 22,
            path: "/work/p-remote".into(),
        };
        let mut r = Recents::default();
        let lid = r.upsert(local_entry);
        let rid = r.upsert(remote);
        let items = r.all().to_vec();
        let empty: Vec<SandboxProject> = Vec::new();

        let on_local = compute_missing(&items, "http://127.0.0.1:7410", Some(&empty), |_| true);
        assert_eq!(on_local, HashSet::from([lid.clone()]));
        let on_ssh = compute_missing(
            &items,
            "ssh://dev.example.com:22/7410",
            Some(&empty),
            |_| true,
        );
        assert_eq!(on_ssh, HashSet::from([rid.clone()]));
        assert_eq!(
            r.find_host("p-remote", "ssh://dev.example.com:22/7410")
                .map(|e| e.id.clone()),
            Some(rid.clone())
        );
        assert_eq!(
            subtitle(r.get(&rid).unwrap(), None),
            "alice@dev.example.com:22 /work/p-remote"
        );
    }

    #[test]
    fn an_older_snapshot_never_overwrites_a_newer_one_on_disk() {
        let base = std::env::temp_dir().join(format!("petard_recents_gen_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let path = base.join("recents.json");
        let snap = |body: &str, generation: u64| RecentsSnapshot {
            path: path.clone(),
            body: body.into(),
            generation,
        };
        // Taken first (e.g. by the workspace-enter worker), written last.
        let older = snap(
            "old
", 10,
        );
        let newer = snap(
            "new
", 11,
        );
        assert!(newer.write().unwrap());
        assert!(!older.write().unwrap(), "stale snapshot must be skipped");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "new
"
        );
        assert!(snap(
            "newest
", 12
        )
        .write()
        .unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "newest
"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn snapshots_are_numbered_in_the_order_they_are_taken() {
        let base = std::env::temp_dir().join(format!("petard_recents_ord_{}", std::process::id()));
        let (r, _) = Recents::load(Some(base.join("recents.json")));
        let a = r.save_snapshot().unwrap();
        let b = r.save_snapshot().unwrap();
        assert!(b.generation > a.generation);
        let _ = std::fs::remove_dir_all(&base);
    }
}
