// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard-only Facts state in `<project>/.petard/facts.json`: links, ignores, trust,
//! prompt budget and per-item enable / precedence overrides. Upstream repo files are never
//! rewritten for these. Writes are atomic and keep keys this build does not know.

use super::model::Diagnostic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_OVERRIDES_BYTES: u64 = 256 * 1024;
pub const FORMAT_VERSION: u32 = 1;
/// D3: keeps Petard state out of `git status` without touching a tracked `.gitignore`.
pub const GIT_EXCLUDE_LINE: &str = "/.petard/";
const MAX_EXCLUDE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precedence: Option<i32>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ItemOverride {
    fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.precedence.is_none() && self.extra.is_empty()
    }
}

/// Provenance of a `.petard/` copy made by `POST /facts/import { mode: "copy" }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyRecord {
    pub from: String,
    pub from_etag: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Unknown keys round-trip through `extra` so newer Petard builds can add fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactsOverrides {
    #[serde(default)]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_repo: Option<bool>,
    /// Per-project compiled-prompt budget in chars (clamped by the compiler).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_chars: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<String, ItemOverride>,
    /// `.petard/` copy rel_path -> where it came from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub copies: BTreeMap<String, CopyRecord>,
    /// Tool name -> attach override (absent = attached).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolOverride>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// A field in a `PUT` body: absent leaves it alone, `null` clears the override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patch<T> {
    Keep,
    Clear,
    Set(T),
}

impl FactsOverrides {
    pub fn is_linked(&self, rel: &str) -> bool {
        self.linked.iter().any(|p| p == rel)
    }
    pub fn is_ignored(&self, rel: &str) -> bool {
        self.ignored.iter().any(|p| p == rel)
    }

    pub fn link(&mut self, rel: &str) {
        self.ignored.retain(|p| p != rel);
        push_sorted(&mut self.linked, rel);
    }

    pub fn ignore(&mut self, rel: &str) {
        self.linked.retain(|p| p != rel);
        push_sorted(&mut self.ignored, rel);
    }

    pub fn unignore(&mut self, rel: &str) {
        self.ignored.retain(|p| p != rel);
    }

    pub fn set_ignored(&mut self, rel: &str, ignored: bool) {
        if ignored {
            push_sorted(&mut self.ignored, rel);
        } else {
            self.unignore(rel);
        }
    }

    pub fn patch_item(&mut self, id: &str, enabled: Patch<bool>, precedence: Patch<i32>) {
        let entry = self.items.entry(id.to_string()).or_default();
        match enabled {
            Patch::Keep => {}
            Patch::Clear => entry.enabled = None,
            Patch::Set(v) => entry.enabled = Some(v),
        }
        match precedence {
            Patch::Keep => {}
            Patch::Clear => entry.precedence = None,
            Patch::Set(v) => entry.precedence = Some(v),
        }
        if entry.is_empty() {
            self.items.remove(id);
        }
    }

    /// Detaching stores `attached: false`; re-attaching drops the override.
    pub fn set_tool_attached(&mut self, name: &str, attached: bool) {
        let entry = self.tools.entry(name.to_string()).or_default();
        entry.attached = (!attached).then_some(false);
        if entry.attached.is_none() && entry.extra.is_empty() {
            self.tools.remove(name);
        }
    }

    /// Tool names with `attached: false`, sorted.
    pub fn detached_tools(&self) -> Vec<String> {
        self.tools
            .iter()
            .filter(|(_, t)| t.attached == Some(false))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Drops every trace of a deleted file (link, overrides, copy provenance).
    pub fn forget(&mut self, rel: &str, id: &str) {
        self.linked.retain(|p| p != rel);
        self.items.remove(id);
        self.copies.remove(rel);
    }
}

fn push_sorted(list: &mut Vec<String>, rel: &str) {
    if !list.iter().any(|p| p == rel) {
        list.push(rel.to_string());
        list.sort();
    }
}

pub fn overrides_path(root: &Path) -> PathBuf {
    root.join(".petard").join("facts.json")
}

/// Loads overrides plus the raw bytes (for the fingerprint). A missing file is the default;
/// an unreadable or malformed one is the default with a warning.
pub fn load(root: &Path) -> (FactsOverrides, Vec<u8>, Option<Diagnostic>) {
    let path = overrides_path(root);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return (FactsOverrides::default(), Vec::new(), None);
    };
    if !meta.is_file() || meta.len() > MAX_OVERRIDES_BYTES {
        return (
            FactsOverrides::default(),
            Vec::new(),
            Some(Diagnostic::warn(
                "facts_json_invalid",
                ".petard/facts.json is not a regular file under 256 KiB; ignored",
                None,
            )),
        );
    }
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            return (
                FactsOverrides::default(),
                Vec::new(),
                Some(Diagnostic::warn(
                    "facts_json_invalid",
                    format!(".petard/facts.json unreadable: {e}"),
                    None,
                )),
            )
        }
    };
    match serde_json::from_slice::<FactsOverrides>(&raw) {
        Ok(o) => (o, raw, None),
        Err(e) => (
            FactsOverrides::default(),
            raw,
            Some(Diagnostic::warn(
                "facts_json_invalid",
                format!(".petard/facts.json parse error: {e}"),
                Some(e.line() as u32),
            )),
        ),
    }
}

/// Atomically replaces `.petard/facts.json` (temp file + rename). Refuses to write through
/// a symlinked `.petard/` or `facts.json`.
pub fn save(root: &Path, overrides: &FactsOverrides) -> io::Result<()> {
    let dir = root.join(".petard");
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                ".petard is not a plain directory",
            ))
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&dir)?,
        Err(e) => return Err(e),
    }
    let mut o = overrides.clone();
    o.version = FORMAT_VERSION;
    let mut text = serde_json::to_string_pretty(&o).map_err(io::Error::other)?;
    text.push('\n');
    write_atomic(&overrides_path(root), text.as_bytes())
}

fn denied(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg)
}

/// Replaces `path` via a temp file in the same directory, fsync and rename. Refuses a
/// symlink or non-file at `path`; the caller vets the parent directories.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(denied(format!(
            "{} is not a regular file",
            path.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    let dir = path
        .parent()
        .ok_or_else(|| denied("no parent dir".into()))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut f = fs::File::create(&tmp)?;
        io::Write::write_all(&mut f, bytes)?;
        f.sync_all()
    })();
    written
        .and_then(|_| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Joins a repo-relative POSIX path under `root`, refusing `..`, absolute parts and any
/// symlinked or non-directory ancestor. Missing ancestors are created when `create`.
pub fn safe_path(root: &Path, rel: &str, create: bool) -> io::Result<PathBuf> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\\') || p.contains(':'))
    {
        return Err(denied(format!("{rel} is not a plain relative path")));
    }
    let mut cur = root.to_path_buf();
    for dir in &parts[..parts.len() - 1] {
        cur.push(dir);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(denied(format!("{} is a symlink", cur.display())))
            }
            Ok(m) if !m.is_dir() => {
                return Err(denied(format!("{} is not a directory", cur.display())))
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => fs::create_dir(&cur)?,
            Err(e) => return Err(e),
        }
    }
    cur.push(parts[parts.len() - 1]);
    if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(denied(format!("{rel} is a symlink")));
    }
    Ok(cur)
}

/// Adds `/.petard/` to `.git/info/exclude` when the project has a `.git` directory and no
/// equivalent line yet. Returns whether the file changed. A `.git` file (worktree or
/// submodule) is left alone.
pub fn ensure_git_exclude(root: &Path) -> io::Result<bool> {
    let git = root.join(".git");
    if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    let info = git.join("info");
    let path = info.join("exclude");
    let existing = match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() || m.len() > MAX_EXCLUDE_BYTES => return Ok(false),
        Ok(_) => fs::read_to_string(&path)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let covered = existing
        .lines()
        .map(str::trim)
        .any(|l| matches!(l, "/.petard/" | "/.petard" | ".petard/" | ".petard"));
    if covered {
        return Ok(false);
    }
    fs::create_dir_all(&info)?;
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(GIT_EXCLUDE_LINE);
    out.push('\n');
    fs::write(&path, out)?;
    Ok(true)
}

/// D2: local, chat and upload projects are trusted by default; clone / GitHub (and any
/// unknown kind) only after an explicit `trust_repo: true`.
pub fn is_trusted(project_kind: &str, overrides: &FactsOverrides) -> bool {
    let default = matches!(project_kind, "chat" | "local" | "upload");
    overrides.trust_repo.unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("petard-facts-store-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn trust_defaults_follow_project_kind_and_override_wins() {
        let none = FactsOverrides::default();
        for k in ["chat", "local", "upload"] {
            assert!(is_trusted(k, &none), "{k}");
        }
        for k in ["clone", "git", "github", "ssh", ""] {
            assert!(!is_trusted(k, &none), "{k}");
        }
        let yes = FactsOverrides {
            trust_repo: Some(true),
            ..Default::default()
        };
        assert!(is_trusted("github", &yes));
        let no = FactsOverrides {
            trust_repo: Some(false),
            ..Default::default()
        };
        assert!(!is_trusted("local", &no));
    }

    #[test]
    fn load_handles_missing_valid_and_malformed_files() {
        let root = scratch("load");
        fs::create_dir_all(root.join(".petard")).unwrap();
        let (o, raw, d) = load(&root);
        assert_eq!((o, raw.len(), d), (FactsOverrides::default(), 0, None));

        fs::write(
            overrides_path(&root),
            r#"{"version":1,"linked":[".cursorrules"],"items":{"x":{"enabled":false}},"future":1}"#,
        )
        .unwrap();
        let (o, raw, d) = load(&root);
        assert!(d.is_none());
        assert!(!raw.is_empty());
        assert!(o.is_linked(".cursorrules"));
        assert_eq!(o.items["x"].enabled, Some(false));

        fs::write(overrides_path(&root), "{not json").unwrap();
        let (o, _, d) = load(&root);
        assert_eq!(o, FactsOverrides::default());
        assert_eq!(d.unwrap().code, "facts_json_invalid");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_round_trips_and_keeps_unknown_keys() {
        let root = scratch("save");
        fs::create_dir_all(root.join(".petard")).unwrap();
        fs::write(
            overrides_path(&root),
            r#"{"version":1,"future":{"a":1},"items":{"x":{"enabled":true,"note":"keep"}}}"#,
        )
        .unwrap();
        let (mut o, _, _) = load(&root);
        o.link(".cursorrules");
        o.link(".cursorrules");
        o.ignore("GEMINI.md");
        o.patch_item("x", Patch::Clear, Patch::Set(7));
        o.patch_item("y", Patch::Set(false), Patch::Keep);
        save(&root, &o).unwrap();
        let (back, raw, d) = load(&root);
        assert!(d.is_none());
        assert_eq!(back, o);
        assert_eq!(back.linked, vec![".cursorrules".to_string()]);
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["future"]["a"], 1);
        assert_eq!(
            v["items"]["x"],
            serde_json::json!({"precedence": 7, "note": "keep"})
        );
        assert_eq!(v["items"]["y"], serde_json::json!({"enabled": false}));
        assert!(v.get("trust_repo").is_none());
        let leftovers = fs::read_dir(root.join(".petard"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);

        o.ignore(".cursorrules");
        o.unignore("GEMINI.md");
        o.patch_item("y", Patch::Clear, Patch::Keep);
        assert!(!o.is_linked(".cursorrules") && o.is_ignored(".cursorrules"));
        assert!(!o.is_ignored("GEMINI.md"));
        assert!(!o.items.contains_key("y"), "empty overrides are dropped");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_creates_petard_dir_and_refuses_a_file_in_its_place() {
        let root = scratch("mkdir");
        save(&root, &FactsOverrides::default()).unwrap();
        assert!(overrides_path(&root).is_file());
        let other = scratch("notdir");
        fs::write(other.join(".petard"), "x").unwrap();
        assert!(save(&other, &FactsOverrides::default()).is_err());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn git_exclude_is_added_once_and_only_for_a_git_dir() {
        let root = scratch("exclude");
        assert!(!ensure_git_exclude(&root).unwrap(), "no .git: no-op");
        fs::create_dir_all(root.join(".git")).unwrap();
        assert!(ensure_git_exclude(&root).unwrap());
        assert!(!ensure_git_exclude(&root).unwrap());
        let text = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert_eq!(text, "/.petard/\n");

        let kept = scratch("exclude-kept");
        fs::create_dir_all(kept.join(".git/info")).unwrap();
        fs::write(kept.join(".git/info/exclude"), "# git ls-files\n*.o").unwrap();
        assert!(ensure_git_exclude(&kept).unwrap());
        let text = fs::read_to_string(kept.join(".git/info/exclude")).unwrap();
        assert_eq!(text, "# git ls-files\n*.o\n/.petard/\n");

        let covered = scratch("exclude-covered");
        fs::create_dir_all(covered.join(".git/info")).unwrap();
        fs::write(covered.join(".git/info/exclude"), ".petard\n").unwrap();
        assert!(!ensure_git_exclude(&covered).unwrap());

        let worktree = scratch("exclude-worktree");
        fs::write(worktree.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert!(!ensure_git_exclude(&worktree).unwrap());
        for d in [root, kept, covered, worktree] {
            let _ = fs::remove_dir_all(d);
        }
    }
}
