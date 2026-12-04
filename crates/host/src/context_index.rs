// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Background context index for the open project.
//!
//! Walks source files and repo guidance (AGENTS.md, CLAUDE.md, GEMINI.md,
//! .cursor rules/commands/skills, Copilot, Windsurf, Cline, and .petard
//! guidance). Skips binaries, secrets, and huge files. A finished catalog is
//! copied into the turn system prompt. The walk runs on a blocking worker;
//! `GET /index/status` only reads the last snapshot.

use super::facts::detect::{self, Candidate, MAX_DEPTH, PETARD_FACT_DIRS, SKIP_DIRS};
use super::provider::CONTEXT_PACK_MAX_CHARS;
use super::workspace_fs;
use super::HostState;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;

const MAX_INDEX_BYTES: u64 = 1024 * 1024;
const MAX_VISITED: usize = 8_000;
const MAX_INDEXED: usize = 2_000;
const SNIFF_BYTES: usize = 4096;
const TICK: Duration = Duration::from_secs(5);
/// A visible walk reports its running file count at most this often, and at least
/// every `PROGRESS_EVERY` files.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_EVERY: u64 = 64;

const SOURCE_EXT: &[&str] = &[
    "rs", "c", "h", "hh", "hpp", "hxx", "cpp", "cc", "cxx", "py", "pyi", "js", "jsx", "mjs", "cjs",
    "ts", "tsx", "go", "java", "kt", "kts", "rb", "php", "cs", "swift", "m", "mm", "scala", "lua",
    "sh", "bash", "ps1", "sql", "vue", "svelte", "zig", "dart", "hs", "ml", "r", "jl",
];

const BINARY_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "pdf", "zip", "gz", "tgz", "bz2", "7z",
    "rar", "wasm", "exe", "dll", "so", "dylib", "o", "obj", "a", "lib", "class", "pyc", "pyo",
    "woff", "woff2", "ttf", "otf", "eot", "mp3", "mp4", "mov", "avi", "webm", "jar", "war", "bin",
    "dat", "sqlite", "db", "pdb", "dmg", "iso", "img",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Guidance,
    Source,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub rel: String,
    pub kind: Kind,
    len: u64,
    mtime_ns: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snap {
    phase: &'static str,
    done: u64,
    total: u64,
    current_path: String,
}

impl Snap {
    fn idle() -> Self {
        Self {
            phase: "idle",
            done: 0,
            total: 0,
            current_path: String::new(),
        }
    }

    fn indexing(done: u64, total: u64, current_path: String) -> Self {
        Self {
            phase: "indexing",
            done,
            total,
            current_path,
        }
    }

    fn ready(total: u64) -> Self {
        Self {
            phase: "ready",
            done: total,
            total,
            current_path: String::new(),
        }
    }

    fn error(reason: &str) -> Self {
        Self {
            phase: "error",
            done: 0,
            total: 0,
            current_path: short_ascii(reason),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "phase": self.phase,
            "done": self.done,
            "total": self.total,
            "current_path": self.current_path,
        })
    }
}

#[derive(Default)]
struct Catalog {
    /// Guidance and source paths for the turn prompt. The status route does not return them.
    entries: Vec<Entry>,
    fingerprint: Option<u64>,
}

struct Inner {
    snap: Mutex<Snap>,
    catalog: Mutex<Catalog>,
    project_id: Mutex<String>,
    generation: AtomicU64,
}

/// Shared snapshot. `GET /index/status` clones it; the walker updates it.
#[derive(Clone, Default)]
pub(crate) struct IndexState {
    inner: Arc<Inner>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            snap: Mutex::new(Snap::idle()),
            catalog: Mutex::new(Catalog::default()),
            project_id: Mutex::new(String::new()),
            generation: AtomicU64::new(0),
        }
    }
}

impl IndexState {
    fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// Marks a new walk. Older walks can no longer publish.
    pub(crate) fn begin(&self, project_id: &str) -> u64 {
        let gen = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *lock(&self.inner.project_id) = project_id.to_string();
        *lock(&self.inner.catalog) = Catalog::default();
        *lock(&self.inner.snap) = Snap::indexing(0, 0, String::new());
        gen
    }

    fn publish(&self, gen: u64, snap: Snap) {
        if self.generation() != gen {
            return;
        }
        *lock(&self.inner.snap) = snap;
    }

    fn complete(&self, gen: u64, entries: Vec<Entry>, fingerprint: u64) {
        if self.generation() != gen {
            return;
        }
        let total = entries.len() as u64;
        *lock(&self.inner.catalog) = Catalog {
            entries,
            fingerprint: Some(fingerprint),
        };
        *lock(&self.inner.snap) = Snap::ready(total);
    }

    fn fail_gen(&self, gen: u64, reason: &str) {
        if self.generation() != gen {
            return;
        }
        *lock(&self.inner.snap) = Snap::error(reason);
    }

    pub(crate) fn fail(&self, project_id: &str, reason: &str) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        *lock(&self.inner.project_id) = project_id.to_string();
        *lock(&self.inner.catalog) = Catalog::default();
        *lock(&self.inner.snap) = Snap::error(reason);
    }

    pub(crate) fn reset_idle(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        *lock(&self.inner.project_id) = String::new();
        *lock(&self.inner.catalog) = Catalog::default();
        *lock(&self.inner.snap) = Snap::idle();
    }

    /// Installs a catalog from a silent change check, unless a walk started since
    /// `seen_gen`. Saves walking the tree a second time.
    fn adopt(
        &self,
        seen_gen: u64,
        project_id: &str,
        entries: Vec<Entry>,
        fingerprint: u64,
    ) -> bool {
        let gen = seen_gen + 1;
        if self
            .inner
            .generation
            .compare_exchange(seen_gen, gen, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        *lock(&self.inner.project_id) = project_id.to_string();
        self.complete(gen, entries, fingerprint);
        true
    }

    fn is_indexing(&self) -> bool {
        lock(&self.inner.snap).phase == "indexing"
    }

    fn fingerprint(&self) -> Option<u64> {
        lock(&self.inner.catalog).fingerprint
    }

    fn project_is(&self, id: &str) -> bool {
        lock(&self.inner.project_id).as_str() == id
    }

    /// Paths the last completed walk kept. Empty until a walk finishes.
    pub(crate) fn prompt_entries(&self) -> Vec<(String, Kind)> {
        lock(&self.inner.catalog)
            .entries
            .iter()
            .map(|e| (e.rel.clone(), e.kind))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn indexed_rels(&self) -> Vec<String> {
        self.prompt_entries()
            .into_iter()
            .map(|(rel, _)| rel)
            .collect()
    }

    pub(crate) fn status_json(&self, project_id: Option<&str>, project_ready: bool) -> Value {
        let Some(id) = project_id.filter(|_| project_ready) else {
            return Snap::idle().to_json();
        };
        if !self.project_is(id) {
            return Snap::idle().to_json();
        }
        lock(&self.inner.snap).to_json()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// JSON for `GET /index/status`. Does not touch the filesystem.
pub(crate) fn status_for(st: &HostState) -> Value {
    let ready = st
        .project
        .as_ref()
        .is_some_and(|p| matches!(p.mount_status.as_str(), "ready" | "sandbox_ready"));
    let id = st.project.as_ref().map(|p| p.id.as_str());
    st.context_index.status_json(id, ready)
}

/// Starts a walk on a worker. Safe to call while the host lock is held.
pub(crate) fn kick(state: Arc<AsyncMutex<HostState>>) {
    tokio::spawn(async move {
        reindex(&state, true).await;
    });
}

pub(crate) async fn reindex(state: &Arc<AsyncMutex<HostState>>, force: bool) {
    let (root, id, handle, prev) = {
        let st = state.lock().await;
        let Some(project) = st.project.as_ref() else {
            st.context_index.reset_idle();
            return;
        };
        if !matches!(project.mount_status.as_str(), "ready" | "sandbox_ready") {
            return;
        }
        (
            PathBuf::from(&project.workspace_path),
            project.id.clone(),
            st.context_index.clone(),
            st.context_index.fingerprint(),
        )
    };
    if !root.is_dir() {
        handle.fail(&id, "workspace missing");
        return;
    }
    if !force && !handle.is_indexing() {
        // Silent: an unchanged tree must not flash the progress strip every tick.
        let seen_gen = handle.generation();
        let probe = root.clone();
        if let Ok(Ok(entries)) =
            tokio::task::spawn_blocking(move || collect(&probe, &mut |_, _| {})).await
        {
            let fp = fingerprint(&entries);
            if prev == Some(fp) && handle.project_is(&id) {
                return;
            }
            if handle.adopt(seen_gen, &id, entries, fp) {
                return;
            }
        }
    }
    let gen = handle.begin(&id);
    let publisher = handle.clone();
    let walked = tokio::task::spawn_blocking(move || {
        index_tree(&root, &mut |snap| publisher.publish(gen, snap))
    })
    .await;
    match walked {
        Ok(Ok((entries, fp))) => handle.complete(gen, entries, fp),
        Ok(Err(reason)) => handle.fail_gen(gen, reason),
        Err(_) => handle.fail_gen(gen, "index failed"),
    }
}

/// Re-checks the open project off the request path. Unchanged trees stay `ready`.
pub(crate) fn spawn_ticker(state: Arc<AsyncMutex<HostState>>) {
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(TICK);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            iv.tick().await;
            let idle = {
                let st = state.lock().await;
                let ready = st
                    .project
                    .as_ref()
                    .is_some_and(|p| matches!(p.mount_status.as_str(), "ready" | "sandbox_ready"));
                ready && !st.is_turn_busy() && !st.context_index.is_indexing()
            };
            if idle {
                reindex(&state, false).await;
            }
        }
    });
}

/// Walks `root` and reports progress, ending at `ready`. The total is unknown until
/// the walk ends, so `indexing` snapshots carry `total: 0` and the running count of
/// files looked at in `done`.
fn index_tree(
    root: &Path,
    on_status: &mut dyn FnMut(Snap),
) -> Result<(Vec<Entry>, u64), &'static str> {
    on_status(Snap::indexing(0, 0, String::new()));
    let mut last = Instant::now();
    let mut reported = 0u64;
    let entries = collect(root, &mut |seen, rel| {
        if seen == 1 || seen - reported >= PROGRESS_EVERY || last.elapsed() >= PROGRESS_INTERVAL {
            reported = seen;
            last = Instant::now();
            on_status(Snap::indexing(seen, 0, short_ascii(rel)));
        }
    })?;
    let total = entries.len() as u64;
    on_status(Snap::ready(total));
    let fp = fingerprint(&entries);
    Ok((entries, fp))
}

/// `on_file` gets the running count of files looked at and the current path.
fn collect(root: &Path, on_file: &mut dyn FnMut(u64, &str)) -> Result<Vec<Entry>, &'static str> {
    if !root.is_dir() {
        return Err("workspace missing");
    }
    let mut out = Vec::new();
    let mut visited = 0usize;
    let mut seen_files = 0u64;
    let mut stop = false;
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) if prefix.is_empty() => return Err("workspace unreadable"),
            Err(_) => continue,
        };
        let mut names: Vec<(String, PathBuf)> = rd
            .filter_map(Result::ok)
            .filter_map(|ent| Some((ent.file_name().to_str()?.to_string(), ent.path())))
            .collect();
        names.sort();
        let mut subdirs = Vec::new();
        for (name, full) in names {
            visited += 1;
            if visited > MAX_VISITED || out.len() >= MAX_INDEXED {
                stop = true;
                break;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() && name == ".petard" && prefix.is_empty() {
                for sub in PETARD_FACT_DIRS {
                    let path = full.join(sub);
                    if fs::symlink_metadata(&path)
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    {
                        subdirs.push((path, format!(".petard/{sub}"), depth + 1));
                    }
                }
                continue;
            }
            if SKIP_DIRS.contains(&name.as_str()) || is_secret_dir(&name) {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    subdirs.push((full, rel, depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            seen_files += 1;
            on_file(seen_files, &rel);
            if let Some(entry) = consider(&rel, &full, meta.len(), mtime_ns(&meta)) {
                out.push(entry);
            }
        }
        if stop {
            break;
        }
        stack.extend(subdirs.into_iter().rev());
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out.truncate(MAX_INDEXED);
    Ok(out)
}

fn consider(rel: &str, full: &Path, len: u64, mtime_ns: u128) -> Option<Entry> {
    if is_secret(rel) || is_binary_name(rel) || len > MAX_INDEX_BYTES || contains_nul(full) {
        return None;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let kind = if is_guidance(rel) {
        Kind::Guidance
    } else if is_source_name(name) {
        Kind::Source
    } else {
        return None;
    };
    Some(Entry {
        rel: rel.to_string(),
        kind,
        len,
        mtime_ns,
    })
}

/// Agent guidance files. Docs are Facts too, but they are reference material served on
/// request, not guidance.
fn is_guidance(rel: &str) -> bool {
    matches!(
        detect::classify(rel),
        Some(Candidate::Fact(s)) if s.kind != crate::facts::model::FactKind::Doc
    )
}

fn is_secret(rel: &str) -> bool {
    if rel.split('/').any(is_secret_dir) {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    matches!(
        lower.as_str(),
        "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | "id_rsa.pub"
            | "id_dsa.pub"
            | "id_ecdsa.pub"
            | "id_ed25519.pub"
            | "credentials.json"
            | "secrets.json"
            | "secret.json"
            | "service-account.json"
            | ".npmrc"
            | ".pypirc"
    ) || matches!(
        extension(&lower).unwrap_or(""),
        "pem" | "key" | "p12" | "pfx" | "kdbx" | "jks"
    )
}

fn is_secret_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "secrets" | ".secrets" | "credentials")
}

fn is_binary_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    extension(&lower).is_some_and(|ext| BINARY_EXT.contains(&ext))
}

fn is_source_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    extension(&lower).is_some_and(|ext| SOURCE_EXT.contains(&ext))
}

fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        None
    } else {
        Some(ext)
    }
}

fn contains_nul(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return true,
    };
    let mut buf = [0u8; SNIFF_BYTES];
    match file.read(&mut buf) {
        Ok(n) => buf[..n].contains(&0),
        Err(_) => true,
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn fingerprint(entries: &[Entry]) -> u64 {
    let mut hash = detect::Fnv64::new();
    for entry in entries {
        hash.write(entry.rel.as_bytes());
        hash.write(&[0, entry.kind as u8]);
        hash.write(&entry.len.to_le_bytes());
        hash.write(&entry.mtime_ns.to_le_bytes());
    }
    hash.finish()
}

fn short_ascii(text: &str) -> String {
    let ascii: String = text
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '\n' && c != '\r' {
                c
            } else {
                '?'
            }
        })
        .collect();
    if ascii.len() <= 160 {
        ascii
    } else {
        format!("{}...", &ascii[..157])
    }
}

const EXCERPT_CHARS: usize = 1_600;

/// System-prompt section from the last index snapshot. Does not walk the tree.
/// Guidance comes before sources. Secrets are skipped again. The section stays
/// inside the context-pack char budget; files that do not fit are omitted whole.
pub(crate) fn render_prompt(root: &Path, entries: &[(String, Kind)]) -> String {
    render_prompt_files(root, entries).0
}

/// `render_prompt` and the files it holds: `(path, kind, chars)` of each excerpt sent.
pub(crate) fn render_prompt_files(
    root: &Path,
    entries: &[(String, Kind)],
) -> (String, Vec<(String, &'static str, usize)>) {
    let mut files = Vec::new();
    if entries.is_empty() {
        return (String::new(), files);
    }
    let mut ordered = entries.to_vec();
    ordered.sort_by(|a, b| (a.1 as u8, a.0.as_str()).cmp(&(b.1 as u8, b.0.as_str())));
    let mut out = String::from(
        "\n--- Context index (host) ---\n\
         Indexed guidance and sources for this project. Secrets are not included. \
         Use workspace_read when you need more than the excerpt.\n",
    );
    let mut included = 0usize;
    let mut omitted = 0usize;
    for (rel, kind) in &ordered {
        if is_secret(rel) {
            continue;
        }
        let Some(text) = excerpt(root, rel) else {
            continue;
        };
        let (label, kind) = match kind {
            Kind::Guidance => ("Guidance", "guidance"),
            Kind::Source => ("Source", "source"),
        };
        let chunk = format!("{label} {rel}:\n{text}\n");
        if out.len() + chunk.len() > CONTEXT_PACK_MAX_CHARS {
            omitted += 1;
            continue;
        }
        out.push_str(&chunk);
        files.push((rel.clone(), kind, chunk.len()));
        included += 1;
    }
    if included == 0 {
        return (String::new(), Vec::new());
    }
    if omitted > 0 {
        let note = format!("Index truncated; {omitted} files omitted.\n");
        if out.len() + note.len() <= CONTEXT_PACK_MAX_CHARS {
            out.push_str(&note);
        }
    }
    (out, files)
}

fn excerpt(root: &Path, rel: &str) -> Option<String> {
    if is_secret(rel) {
        return None;
    }
    let value = workspace_fs::read_file(root, rel).ok()?;
    let text = value.get("content")?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(clip_chars(text, EXCERPT_CHARS))
}

fn clip_chars(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let mut out: String = text.chars().take(cap.saturating_sub(14)).collect();
    out.push_str("\n...truncated");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("petard-index-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, body: impl AsRef<[u8]>) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn sample_tree(name: &str) -> PathBuf {
        let root = scratch(name);
        put(&root, "AGENTS.md", "# Agents\n");
        put(&root, "CLAUDE.md", "# Claude\n");
        put(&root, "GEMINI.md", "# Gemini\n");
        put(&root, ".cursor/rules/style.mdc", "rule\n");
        put(&root, ".cursor/commands/review.md", "# Review\n");
        put(&root, ".cursor/skills/demo/SKILL.md", "# Skill\n");
        put(&root, ".github/copilot-instructions.md", "# Copilot\n");
        put(&root, ".windsurfrules", "# Windsurf\n");
        put(&root, ".clinerules", "# Cline\n");
        put(&root, ".petard/guidelines/house.md", "# House\n");
        put(&root, "src/main.rs", "fn main() {}\n");
        put(&root, "README.md", "# Readme\n");
        put(&root, ".env", "TOKEN=secret\n");
        put(&root, "src/.env.local", "TOKEN=secret\n");
        put(&root, "keys/id_rsa", "private\n");
        put(&root, "secrets/token.rs", "fn token() {}\n");
        put(&root, "cert.pem", "-----BEGIN-----\n");
        put(&root, "app.exe", [0u8, 1, 2, 3]);
        put(&root, "logo.png", [0x89, b'P', b'N', b'G']);
        put(&root, "blob.bin", [0u8, 1, 2]);
        put(&root, "src/bad.rs", b"fn bad() {}\0");
        put(
            &root,
            "src/huge.rs",
            vec![b'a'; MAX_INDEX_BYTES as usize + 1],
        );
        put(&root, "target/skip.rs", "fn skip() {}\n");
        put(&root, "node_modules/pkg/index.js", "module.exports = 1;\n");
        let cafe = format!("src/caf{}.rs", '\u{00e9}');
        put(&root, &cafe, "fn cafe() {}\n");
        root
    }

    #[test]
    fn indexes_guidance_and_source_and_skips_secrets_and_binaries() {
        let root = sample_tree("sync");
        let state = IndexState::default();
        let gen = state.begin("p1");
        let mut saw_count = false;
        let mut previous = 0u64;
        let indexed = index_tree(&root, &mut |snap| {
            assert!(snap.current_path.is_ascii(), "{}", snap.current_path);
            if snap.phase == "indexing" && snap.done > 0 {
                assert_eq!(snap.total, 0, "the total is unknown while walking");
                assert!(snap.done > previous, "the count only grows");
                assert!(!snap.current_path.is_empty());
                saw_count = true;
                previous = snap.done;
            }
            state.publish(gen, snap);
        })
        .unwrap();
        assert!(saw_count, "status should report a running file count");
        let (entries, fp) = indexed;
        state.complete(gen, entries.clone(), fp);

        let rels = state.indexed_rels();
        for path in [
            "AGENTS.md",
            "CLAUDE.md",
            "GEMINI.md",
            ".cursor/rules/style.mdc",
            ".cursor/commands/review.md",
            ".cursor/skills/demo/SKILL.md",
            ".github/copilot-instructions.md",
            ".windsurfrules",
            ".clinerules",
            ".petard/guidelines/house.md",
            "src/main.rs",
        ] {
            assert!(rels.iter().any(|rel| rel == path), "missing {path}");
        }
        assert!(entries
            .iter()
            .any(|e| e.rel == "AGENTS.md" && e.kind == Kind::Guidance));
        assert!(entries
            .iter()
            .any(|e| e.rel == "src/main.rs" && e.kind == Kind::Source));
        for skipped in [
            "README.md",
            ".env",
            "src/.env.local",
            "keys/id_rsa",
            "secrets/token.rs",
            "cert.pem",
            "app.exe",
            "logo.png",
            "blob.bin",
            "src/bad.rs",
            "src/huge.rs",
            "target/skip.rs",
            "node_modules/pkg/index.js",
        ] {
            assert!(!rels.iter().any(|rel| rel == skipped), "indexed {skipped}");
        }

        let ready = state.status_json(Some("p1"), true);
        assert_eq!(
            ready,
            json!({
                "phase": "ready",
                "done": rels.len(),
                "total": rels.len(),
                "current_path": "",
            })
        );
        assert!(ready["done"].as_u64().unwrap() >= 4);
        assert_eq!(state.status_json(None, false)["phase"], "idle");
        assert_eq!(state.status_json(Some("other"), true)["phase"], "idle");
        assert_eq!(
            IndexState::default().status_json(None, false),
            json!({"phase": "idle", "done": 0, "total": 0, "current_path": ""})
        );

        let missing = index_tree(&root.join("missing"), &mut |_| {}).unwrap_err();
        assert_eq!(missing, "workspace missing");
        let err = Snap::error(missing).to_json();
        assert_eq!(err["phase"], "error");
        assert_eq!(err["current_path"], "workspace missing");
        assert!(err["current_path"].as_str().unwrap().is_ascii());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reindex_moves_status_from_indexing_to_ready() {
        let root = sample_tree("async");
        let state = super::super::tests::test_state("http://127.0.0.1:9");
        {
            let mut st = state.lock().await;
            st.project = Some(super::super::tests::project("p-idx", &root));
            assert_eq!(status_for(&st)["phase"], "idle");
        }
        reindex(&state, true).await;
        let (body, rels) = {
            let st = state.lock().await;
            (status_for(&st), st.context_index.indexed_rels())
        };
        assert_eq!(body["phase"], "ready");
        assert_eq!(body["done"], body["total"]);
        assert!(body["done"].as_u64().unwrap() >= 4);
        assert_eq!(body["current_path"], "");
        assert!(rels.iter().any(|rel| rel == "AGENTS.md"));
        assert!(rels.iter().any(|rel| rel == "CLAUDE.md"));
        assert!(rels.iter().any(|rel| rel == ".cursor/rules/style.mdc"));
        assert!(rels.iter().any(|rel| rel == "src/main.rs"));
        assert!(!rels.iter().any(|rel| rel == ".env" || rel == "app.exe"));

        put(&root, "src/extra.rs", "fn extra() {}\n");
        reindex(&state, true).await;
        let rels = state.lock().await.context_index.indexed_rels();
        assert!(rels.iter().any(|rel| rel == "src/extra.rs"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn large_walk_reports_the_running_count_more_than_once() {
        let root = sample_tree("count");
        for i in 0..200 {
            put(&root, &format!("many/f{i}.c"), "int f;\n");
        }
        let mut counts = Vec::new();
        let (entries, _) = index_tree(&root, &mut |snap| {
            if snap.phase == "indexing" && snap.done > 0 {
                counts.push(snap.done);
            }
        })
        .unwrap();
        assert!(counts.len() >= 3, "{counts:?}");
        assert!(counts.windows(2).all(|w| w[0] < w[1]), "{counts:?}");
        assert!(*counts.last().unwrap() >= 128, "{counts:?}");
        assert!(entries.len() >= 200);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn change_check_adopts_its_own_walk() {
        let root = sample_tree("adopt");
        let state = super::super::tests::test_state("http://127.0.0.1:9");
        state.lock().await.project = Some(super::super::tests::project("p-adopt", &root));
        reindex(&state, true).await;
        let handle = state.lock().await.context_index.clone();
        let before = handle.generation();

        // Unchanged: nothing happens.
        reindex(&state, false).await;
        assert_eq!(handle.generation(), before);

        // Changed: the check's own walk becomes the catalog in one step.
        put(&root, "src/added.rs", "fn added() {}\n");
        reindex(&state, false).await;
        assert_eq!(handle.generation(), before + 1);
        assert!(handle
            .indexed_rels()
            .iter()
            .any(|rel| rel == "src/added.rs"));
        let body = status_for(&*state.lock().await);
        assert_eq!(body["phase"], "ready");
        assert_eq!(body["done"], body["total"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn adopt_yields_to_a_walk_that_started_since() {
        let state = IndexState::default();
        let seen = state.generation();
        let gen = state.begin("p1");
        assert!(!state.adopt(seen, "p1", Vec::new(), 7));
        assert_eq!(state.generation(), gen);
        assert_eq!(state.status_json(Some("p1"), true)["phase"], "indexing");
        assert!(state.adopt(gen, "p1", Vec::new(), 7));
        assert_eq!(state.fingerprint(), Some(7));
        assert_eq!(state.status_json(Some("p1"), true)["phase"], "ready");
    }

    #[test]
    fn render_prompt_includes_agents_and_source_and_skips_secrets() {
        let root = sample_tree("prompt");
        let state = IndexState::default();
        let gen = state.begin("p1");
        let (entries, fp) = index_tree(&root, &mut |_| {}).unwrap();
        state.complete(gen, entries, fp);
        let mut listed = state.prompt_entries();
        listed.push((".env".into(), Kind::Guidance));
        listed.push(("secrets/token.rs".into(), Kind::Source));
        let text = render_prompt(&root, &listed);
        assert!(text.contains("--- Context index (host) ---"));
        assert!(text.contains("Guidance AGENTS.md:"));
        assert!(text.contains("# Agents"));
        assert!(text.contains("Source src/main.rs:"));
        assert!(text.contains("fn main()"));
        assert!(!text.contains("TOKEN=secret"));
        assert!(!text.contains(".env"));
        assert!(!text.contains("secrets/token.rs"));
        assert_eq!(render_prompt(&root, &[]), "");
        // GET /context (#266): the files sent, each with the excerpt it adds.
        let (again, files) = render_prompt_files(&root, &listed);
        assert_eq!(again, text);
        let paths: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
        assert!(paths.contains(&"AGENTS.md") && paths.contains(&"src/main.rs"));
        assert!(!paths
            .iter()
            .any(|p| p.contains(".env") || p.contains("secrets")));
        let agents = files.iter().find(|f| f.0 == "AGENTS.md").unwrap();
        assert_eq!(agents.1, "guidance");
        let header = text.find("Guidance AGENTS.md:").unwrap();
        assert!(text[header..].len() >= agents.2);
        let total: usize = files.iter().map(|f| f.2).sum();
        assert!(total < text.len());
        let _ = fs::remove_dir_all(&root);
    }
}
