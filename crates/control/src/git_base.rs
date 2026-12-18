// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The old side of a review diff, read from the project's git objects (#782).
//!
//! The person's Export carries the signed change set from the base commit, so what the
//! person approves is "the base commit's tree -> the signed tree". The review store's
//! baseline copy is agent-writable, and so is `.git`: every object read here is checked
//! against its id (the hash of its type, size and bytes), from the base commit down
//! through its trees to each blob, so a rewritten or replaced object is refused, not
//! shown.
//!
//! `.git/config` is agent-writable too. Every git child control runs is built by
//! [`git_command_in`]: no system or global config, no lazy fetch from a promisor remote, no
//! network protocol, no fsmonitor hook, no replace objects, and `safe.directory` only for
//! the project root, and each is killed after [`GIT_TIMEOUT`]. Control runs only git
//! commands that hash no working-tree file (`cat-file --batch`, `ls-files`, `rev-parse`),
//! so no filter, smudge or textconv driver runs.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Larger objects are not read (nothing in a reviewable change set needs one).
const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;
/// Per object when writing a whole base tree (the baseline copy).
const MAX_BASELINE_OBJECT_BYTES: usize = 512 * 1024 * 1024;

/// A `git -C root` command that runs nothing `.git/config` (agent-writable) names and
/// fetches nothing (#782): system and global config are not read, lazy fetch from a
/// promisor remote and every transport protocol are off, the fsmonitor hook and replace
/// objects are ignored, `safe.directory` names only `root`, and no repository above
/// `root` is looked for.
///
/// The repository and its work tree are pinned (#1011): `GIT_DIR` is `root/.git` and
/// `GIT_WORK_TREE` is `root`, which `core.worktree` and `core.bare` cannot move, and
/// the config that changes what the index or the work tree is taken to hold
/// (`core.ignoreCase`, sparse checkout, a sparse or split index) is set on the command
/// line, where `.git/config` cannot override it.
///
/// `git_dir` is the repository: `root/.git` for the project, a submodule checkout's own
/// for a submodule (#1016).
fn git_command_in(root: &Path, git_dir: &Path) -> Command {
    let root_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg(format!("safe.directory={}", root_path.display()))
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.bare=false",
            "-c",
            "core.ignoreCase=false",
            "-c",
            "core.sparseCheckout=false",
            "-c",
            "core.sparseCheckoutCone=false",
            "-c",
            "index.sparse=false",
            "-c",
            "core.splitIndex=false",
        ])
        .arg("-C")
        .arg(root)
        .env("GIT_DIR", git_dir)
        .env("GIT_WORK_TREE", &root_path)
        // A `commondir` file in `.git` would take refs, objects and config from
        // anywhere; the common directory is `.git` itself.
        .env("GIT_COMMON_DIR", git_dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_NAMESPACE")
        .env_remove("GIT_QUARANTINE_PATH")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_EXTERNAL_DIFF");
    // Repository discovery stops at `root` (#782): a `.git` there that is not a
    // repository (an empty directory) must not let git use a repository above the
    // project, with its index and ignore rules.
    if let Some(parent) = root_path.parent().filter(|p| p.is_absolute()) {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd
}

/// Whether `root/.git` is a directory, not a link to one and not a `gitdir:` file.
pub fn is_git_dir(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_dir())
}

/// How long git may take (#782): one view's git children share this budget, and a
/// child that makes no progress for this long is killed. `.git/config` can make git
/// wait forever (an `include.path` naming a FIFO); a killed child's answer counts as
/// missing (the base is unverified, the live scan cannot list paths and nothing is
/// offered for signing).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// After a git child of a project is killed (or a view's budget runs out), no git runs
/// for that project for this long, so the next views do not wait again.
pub const GIT_BACKOFF: Duration = Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    pub static TEST_GIT_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    /// Slows each object read, to test the baseline write's progress-based timeout.
    pub static TEST_OBJECT_DELAY: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn git_timeout() -> Duration {
    #[cfg(test)]
    if let Some(t) = TEST_GIT_TIMEOUT.with(|t| t.get()) {
        return t;
    }
    GIT_TIMEOUT
}

thread_local! {
    /// The running view's git deadline (see [`view_budget`]).
    static DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Projects whose git timed out, and until when no git runs for them.
fn backoff() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static BACKOFF: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    BACKOFF.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_failed(root: &Path) {
    if let Ok(mut map) = backoff().lock() {
        map.insert(root.to_path_buf(), Instant::now() + GIT_BACKOFF);
    }
}

/// Whether git may run for `root` now: not in backoff, and the view's budget (if any)
/// is not spent. A spent budget counts as a failure.
fn may_run(root: &Path) -> bool {
    let now = Instant::now();
    if let Ok(mut map) = backoff().lock() {
        match map.get(root) {
            Some(until) if *until > now => return false,
            Some(_) => {
                map.remove(root);
            }
            None => {}
        }
    }
    if DEADLINE.with(|d| d.get()).is_some_and(|d| d <= now) {
        mark_failed(root);
        return false;
    }
    true
}

/// The deadline of a git child started now: [`GIT_TIMEOUT`] from now, or the view's
/// deadline if sooner.
fn child_deadline() -> Instant {
    let own = Instant::now() + git_timeout();
    DEADLINE.with(|d| d.get()).map_or(own, |d| d.min(own))
}

/// While the guard lives, the git children this thread runs share one budget of
/// [`GIT_TIMEOUT`] (a view's). Nested guards keep the outer budget.
pub fn view_budget() -> BudgetGuard {
    let previous = DEADLINE.with(|d| d.get());
    if previous.is_none() {
        DEADLINE.with(|d| d.set(Some(Instant::now() + git_timeout())));
    }
    BudgetGuard { previous }
}

pub struct BudgetGuard {
    previous: Option<Instant>,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        DEADLINE.with(|d| d.set(self.previous));
    }
}

/// Moves the running view's deadline by `spent` (the baseline write's own time, which
/// has its own progress-based limit and does not count against the view's budget).
fn extend_budget(spent: Duration) {
    DEADLINE.with(|d| d.set(d.get().map(|t| t + spent)));
}

/// Kills its child when the child passes its deadline or makes no progress for its idle
/// limit, unless dropped first. It holds the child itself: `Child::kill` is a no-op once
/// the child has been reaped, so a reused pid is never signalled.
struct Watchdog {
    cancel: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    fired: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    started: Instant,
}

impl Watchdog {
    fn arm(
        child: Arc<Mutex<Child>>,
        root: &Path,
        deadline: Option<Instant>,
        idle: Duration,
    ) -> Self {
        let (cancel, rx) = mpsc::channel::<()>();
        let fired = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        let (flag, seen, root) = (
            Arc::clone(&fired),
            Arc::clone(&progress),
            root.to_path_buf(),
        );
        let thread = std::thread::spawn(move || loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                _ => return,
            }
            let now = Instant::now();
            let last = started + Duration::from_millis(seen.load(Ordering::SeqCst));
            if deadline.is_some_and(|d| now >= d) || now.duration_since(last) >= idle {
                flag.store(true, Ordering::SeqCst);
                mark_failed(&root);
                if let Ok(mut child) = child.lock() {
                    let _ = child.kill();
                }
                return;
            }
        });
        Self {
            cancel: Some(cancel),
            thread: Some(thread),
            fired,
            progress,
            started,
        }
    }

    fn touch(&self) {
        let ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.progress.store(ms, Ordering::SeqCst);
    }

    fn fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.cancel.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs `git <args>` for `root` (built by [`git_command_in`], no stdin) within the time
/// git may take (see [`GIT_TIMEOUT`]). `None` when it may not run, cannot start, is
/// killed or fails.
pub fn run(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // A `.git` that is a file (`gitdir:` names a repository anywhere) or a link is not
    // read (#1011): the agent can point it at a repository it made.
    if !is_git_dir(root) {
        return None;
    }
    run_in(root, &project_git_dir(root), args)
}

/// The project's repository: `root/.git`.
fn project_git_dir(root: &Path) -> PathBuf {
    std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .join(".git")
}

/// A submodule checkout's repository (#1016): its `.git` directory, or the directory
/// its `.git` file names (`gitdir:`, relative to the checkout). Whatever it names, the
/// objects read from it are verified, and the commit compared is the base's.
pub fn submodule_git_dir(sub_root: &Path) -> Option<PathBuf> {
    let dot_git = sub_root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let dir = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let named = text
            .strip_prefix("gitdir: ")?
            .trim_end_matches(['\n', '\r']);
        sub_root.join(named)
    } else {
        return None;
    };
    let dir = std::fs::canonicalize(dir).ok()?;
    dir.is_dir().then_some(dir)
}

/// [`run`] with the repository at `git_dir`.
pub fn run_in(root: &Path, git_dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    if !may_run(root) {
        return None;
    }
    let mut child = git_command_in(root, git_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let child = Arc::new(Mutex::new(child));
    let watchdog = Watchdog::arm(
        Arc::clone(&child),
        root,
        Some(child_deadline()),
        Duration::MAX,
    );
    let mut out = Vec::new();
    let read = stdout.read_to_end(&mut out);
    // Disarmed before the child is reaped; a child that closed stdout but lingers is
    // killed here (still unreaped, so its pid is still this child's).
    let fired = watchdog.fired();
    drop(watchdog);
    let status = reap(&child)?;
    (read.is_ok() && !fired && status.success()).then_some(out)
}

/// Waits briefly for an exited (or exiting) child, then kills and reaps it.
fn reap(child: &Mutex<Child>) -> Option<std::process::ExitStatus> {
    let started = Instant::now();
    loop {
        let mut guard = child.lock().ok()?;
        if let Ok(Some(status)) = guard.try_wait() {
            return Some(status);
        }
        if started.elapsed() > Duration::from_secs(1) {
            let _ = guard.kill();
            let _ = guard.wait();
            return None;
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(unix)]
const NULL_DEVICE: &str = "/dev/null";
#[cfg(not(unix))]
const NULL_DEVICE: &str = "NUL";

/// A path of the base tree: its git mode and bytes, or `None` when the base has no file
/// there.
pub type BaseFile = Option<(String, Vec<u8>)>;

pub struct GitBase {
    child: Arc<Mutex<Child>>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root_tree: String,
    subject: String,
    trees: HashMap<String, Vec<TreeEntry>>,
    watchdog: Option<Watchdog>,
    /// Tree entries a walk of this base has visited, against [`MAX_TREE_ENTRIES`].
    walked: usize,
}

/// Tree entries (files, links, submodules and directories, each time it is reached) one
/// walk of a commit's tree may visit (#1015 round 7). Trees are objects named by id, so
/// a tree can list one subtree many times and that one many times again: a few KiB of
/// objects can name millions of paths (2.1M in 8.6 s under the state lock). Over the
/// cap the tree is refused like one that cannot be read (`head_tree_unreadable`, or the
/// base unverified). 1,000,000 is several times the largest source trees.
pub const MAX_TREE_ENTRIES: usize = 1_000_000;

#[cfg(test)]
thread_local! {
    /// A lower [`MAX_TREE_ENTRIES`] for one test thread.
    pub static TEST_MAX_TREE_ENTRIES: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn max_tree_entries() -> usize {
    #[cfg(test)]
    if let Some(max) = TEST_MAX_TREE_ENTRIES.with(|m| m.get()) {
        return max;
    }
    MAX_TREE_ENTRIES
}

/// What [`GitBase::size_under`] counted: a tree's whole size, or the counts at which
/// it passed the limit.
enum Sized {
    Whole((usize, usize)),
    Over((usize, usize)),
}

#[derive(Clone)]
struct TreeEntry {
    mode: String,
    name: Vec<u8>,
    oid: String,
}

impl GitBase {
    /// Opens commit `commit` of the repository at `root`, verified. `None` when git, the
    /// repository or the commit is not there, or the commit object does not match its id.
    /// The reader counts against the running view's git budget.
    pub fn open(root: &Path, commit: &str) -> Option<Self> {
        Self::open_with(root, commit, Some(child_deadline()))
    }

    fn open_with(root: &Path, commit: &str, deadline: Option<Instant>) -> Option<Self> {
        if !is_git_dir(root) {
            return None;
        }
        Self::open_in(root, &project_git_dir(root), commit, deadline)
    }

    /// `deadline: None`: no overall limit, only the idle one (no object for
    /// [`GIT_TIMEOUT`]), for the baseline write, which reads every object of a large tree.
    fn open_in(
        root: &Path,
        git_dir: &Path,
        commit: &str,
        deadline: Option<Instant>,
    ) -> Option<Self> {
        if !is_oid(commit) {
            return None;
        }
        let mut base = Self::spawn_in(root, git_dir, deadline)?;
        let body = base.object(commit, "commit", MAX_OBJECT_BYTES)?;
        let first = body.split(|b| *b == b'\n').next()?;
        let tree = std::str::from_utf8(first.strip_prefix(b"tree ")?).ok()?;
        if !is_oid(tree) || tree.len() != commit.len() {
            return None;
        }
        base.root_tree = tree.to_string();
        base.subject = commit_subject(&body);
        Some(base)
    }

    /// A `cat-file --batch` reader of the repository at `git_dir` (work tree `root`),
    /// with no commit open.
    fn spawn_in(root: &Path, git_dir: &Path, deadline: Option<Instant>) -> Option<Self> {
        if !may_run(root) {
            return None;
        }
        let mut child = git_command_in(root, git_dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        let child = Arc::new(Mutex::new(child));
        let watchdog = Some(Watchdog::arm(
            Arc::clone(&child),
            root,
            deadline,
            git_timeout(),
        ));
        Some(Self {
            child,
            stdin,
            stdout,
            root_tree: String::new(),
            subject: String::new(),
            trees: HashMap::new(),
            watchdog,
            walked: 0,
        })
    }

    /// The commit message's first line (lossy UTF-8, at most 200 characters).
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// Writes every file of the base tree under `dest` (modes 100644/100755; symlinks
    /// and submodules are left out, as the review scan leaves them out), each object
    /// verified. `None` when an object cannot be read or verified or a name is unsafe.
    pub fn write_all(&mut self, dest: &Path) -> Option<()> {
        self.check_walk_size()?;
        let root = self.root_tree.clone();
        self.write_tree(&root, dest, 0)
    }

    fn write_tree(&mut self, oid: &str, dir: &Path, depth: usize) -> Option<()> {
        if depth > 256 {
            return None;
        }
        std::fs::create_dir_all(dir).ok()?;
        for entry in self.tree(oid)? {
            self.visit()?;
            // `parse_tree` refused every name that is not one safe path component.
            let name = std::str::from_utf8(&entry.name).ok()?;
            let path = dir.join(name);
            match entry.mode.as_str() {
                "40000" => self.write_tree(&entry.oid, &path, depth + 1)?,
                "100644" | "100755" => {
                    let bytes = self.object(&entry.oid, "blob", MAX_BASELINE_OBJECT_BYTES)?;
                    std::fs::write(&path, bytes).ok()?;
                    #[cfg(unix)]
                    if entry.mode == "100755" {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                            .ok()?;
                    }
                }
                "120000" | "160000" => {}
                _ => return None,
            }
        }
        Some(())
    }

    /// The base tree's file at `path` (`Some(None)`: no file there). `None` when an object
    /// on the way cannot be read or does not match its id, or the entry is not a file,
    /// symlink or directory (a submodule).
    pub fn file(&mut self, path: &str) -> Option<BaseFile> {
        let parts: Vec<&str> = path.split('/').collect();
        let mut tree = self.root_tree.clone();
        for (i, part) in parts.iter().enumerate() {
            let entries = self.tree(&tree)?;
            let Some(entry) = entries.iter().find(|e| e.name == part.as_bytes()) else {
                return Some(None);
            };
            let last = i + 1 == parts.len();
            match (entry.mode.as_str(), last) {
                ("40000", false) => tree = entry.oid.clone(),
                ("40000", true) | (_, false) => return Some(None),
                ("100644" | "100755" | "120000", true) => {
                    let bytes = self.object(&entry.oid, "blob", MAX_OBJECT_BYTES)?;
                    return Some(Some((entry.mode.clone(), bytes)));
                }
                _ => return None,
            }
        }
        Some(None)
    }

    /// Collects the base tree's symlinks, submodules and `.gitignore` files (#1011).
    fn collect_rules(
        &mut self,
        oid: &str,
        dir: &str,
        depth: usize,
        out: &mut BaseRules,
    ) -> Option<()> {
        if depth > 256 {
            return None;
        }
        for entry in self.tree(oid)? {
            self.visit()?;
            let name = String::from_utf8(entry.name.clone()).ok()?;
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            match entry.mode.as_str() {
                "40000" => self.collect_rules(&entry.oid, &path, depth + 1, out)?,
                "120000" => {
                    let target = self.object(&entry.oid, "blob", MAX_OBJECT_BYTES)?;
                    out.links.insert(path, target);
                }
                "160000" => {
                    out.gitlinks.push((path, entry.oid.clone()));
                }
                "100644" | "100755" if name == ".gitignore" => {
                    let rules = self.object(&entry.oid, "blob", MAX_OBJECT_BYTES)?;
                    out.ignores.push((dir.to_string(), rules));
                }
                "100644" | "100755" => {}
                _ => return None,
            }
        }
        Some(())
    }

    /// Collects every non-directory entry of tree `oid` under `dir` (#1016).
    fn collect_entries(
        &mut self,
        oid: &str,
        dir: &str,
        depth: usize,
        out: &mut TreeFiles,
    ) -> Option<()> {
        if depth > 256 {
            return None;
        }
        for entry in self.tree(oid)? {
            self.visit()?;
            let name = String::from_utf8(entry.name.clone()).ok()?;
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            match entry.mode.as_str() {
                "40000" => self.collect_entries(&entry.oid, &path, depth + 1, out)?,
                "100644" | "100755" | "120000" | "160000" => {
                    out.insert(path, (entry.mode.clone(), entry.oid.clone()));
                }
                _ => return None,
            }
        }
        Some(())
    }

    /// `(files, entries)` under tree `oid`: entries not trees, and every entry a walk
    /// would visit, directories included, each saturating. Every tree object is read
    /// and counted once (memoised by id), so a tree that lists one subtree many times,
    /// nested (a chain of 40 trees each naming the next twice is 2^40 directories in
    /// 40 objects), is sized in time linear in its objects, not its paths.
    ///
    /// Sizing stops as soon as the files counted pass `limit.0` or the entries pass
    /// `limit.1` (#1016 follow-up: a commit of 200,000 distinct directories is 200,000
    /// objects to read, 7.3 s under the state lock). The counts are then the ones reached
    /// so far, already over the limit: "at least", not the tree's whole size.
    pub(crate) fn tree_size(
        &mut self,
        oid: &str,
        depth: usize,
        memo: &mut HashMap<String, (usize, usize)>,
        limit: (usize, usize),
    ) -> Option<(usize, usize)> {
        match self.size_under(oid, depth, memo, limit, (0, 0))? {
            Sized::Whole(size) | Sized::Over(size) => Some(size),
        }
    }

    /// [`Self::tree_size`] of `oid`, with `above` counted by the trees on the way to it:
    /// every count is positive, so once `above` plus what this tree has counted passes
    /// `limit`, so does the whole tree, and nothing more is read. Only whole sizes are
    /// memoised.
    fn size_under(
        &mut self,
        oid: &str,
        depth: usize,
        memo: &mut HashMap<String, (usize, usize)>,
        limit: (usize, usize),
        above: (usize, usize),
    ) -> Option<Sized> {
        if depth > 256 {
            return None;
        }
        if let Some(size) = memo.get(oid) {
            return Some(Sized::Whole(*size));
        }
        let (mut files, mut entries) = (0usize, 0usize);
        let over = |files: usize, entries: usize| {
            above.0.saturating_add(files) > limit.0 || above.1.saturating_add(entries) > limit.1
        };
        for entry in self.tree(oid)? {
            entries = entries.saturating_add(1);
            if entry.mode == "40000" {
                let under = (
                    above.0.saturating_add(files),
                    above.1.saturating_add(entries),
                );
                let ((f, n), whole) =
                    match self.size_under(&entry.oid, depth + 1, memo, limit, under)? {
                        Sized::Whole(size) => (size, true),
                        Sized::Over(size) => (size, false),
                    };
                files = files.saturating_add(f);
                entries = entries.saturating_add(n);
                if !whole {
                    return Some(Sized::Over((files, entries)));
                }
            } else {
                files = files.saturating_add(1);
            }
            if over(files, entries) {
                return Some(Sized::Over((files, entries)));
            }
        }
        memo.insert(oid.to_string(), (files, entries));
        Some(Sized::Whole((files, entries)))
    }

    /// `None` when a walk of the whole base tree would visit more than
    /// [`MAX_TREE_ENTRIES`] entries: checked before any walk starts, from
    /// [`Self::tree_size`], so the refusal costs one read of each tree object.
    fn check_walk_size(&mut self) -> Option<()> {
        let root = self.root_tree.clone();
        let max = max_tree_entries();
        let (_, entries) = self.tree_size(&root, 0, &mut HashMap::new(), (usize::MAX, max))?;
        (entries <= max).then_some(())
    }

    /// Counts one entry of a walk; `None` past [`MAX_TREE_ENTRIES`].
    fn visit(&mut self) -> Option<()> {
        self.walked += 1;
        (self.walked <= max_tree_entries()).then_some(())
    }

    fn tree(&mut self, oid: &str) -> Option<Vec<TreeEntry>> {
        if let Some(entries) = self.trees.get(oid) {
            return Some(entries.clone());
        }
        let body = self.object(oid, "tree", MAX_OBJECT_BYTES)?;
        let entries = parse_tree(&body, oid.len() / 2)?;
        self.trees.insert(oid.to_string(), entries.clone());
        Some(entries)
    }

    /// Object `oid` of type `kind`, only if its bytes hash to `oid`.
    fn object(&mut self, oid: &str, kind: &str, max: usize) -> Option<Vec<u8>> {
        writeln!(self.stdin, "{oid}").ok()?;
        self.stdin.flush().ok()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header).ok()?;
        let mut parts = header.trim_end().split(' ');
        let (got_oid, got_kind, size) = (parts.next()?, parts.next()?, parts.next()?);
        let size: usize = size.parse().ok()?;
        if size > max {
            return None;
        }
        let mut body = vec![0; size + 1];
        self.stdout.read_exact(&mut body).ok()?;
        body.pop();
        #[cfg(test)]
        if let Some(delay) = TEST_OBJECT_DELAY.with(|d| d.get()) {
            std::thread::sleep(delay);
        }
        if let Some(watchdog) = &self.watchdog {
            watchdog.touch();
        }
        if got_oid != oid || got_kind != kind {
            return None;
        }
        (object_id(kind, &body, oid.len())? == oid).then_some(body)
    }
}

impl Drop for GitBase {
    fn drop(&mut self) {
        // Disarmed before the child is reaped, so the watchdog never kills a reused pid.
        drop(self.watchdog.take());
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The base commit's verified files at the paths asked for, and its subject line.
pub struct BaseRead {
    pub subject: String,
    pub files: HashMap<String, BaseFile>,
}

/// Reads `paths` of commit `commit`'s tree, each verified. `None` when any cannot be.
pub fn read_base_files<'a>(
    root: &Path,
    commit: &str,
    paths: impl IntoIterator<Item = &'a String>,
) -> Option<BaseRead> {
    let mut base = GitBase::open(root, commit)?;
    let mut files = HashMap::new();
    for path in paths {
        let file = base.file(path)?;
        files.insert(path.clone(), file);
    }
    Some(BaseRead {
        subject: base.subject().to_string(),
        files,
    })
}

/// The blobs `oids` of the repository at `root`, each verified against its id (#1015
/// round 9: a skip-worktree file's index entry). `None` when any cannot be read.
pub fn read_blobs<'a>(
    root: &Path,
    oids: impl IntoIterator<Item = &'a String>,
) -> Option<HashMap<String, Vec<u8>>> {
    if !is_git_dir(root) {
        return None;
    }
    let mut reader = GitBase::spawn_in(root, &project_git_dir(root), Some(child_deadline()))?;
    let mut out = HashMap::new();
    for oid in oids {
        if !is_oid(oid) {
            return None;
        }
        let body = reader.object(oid, "blob", MAX_OBJECT_BYTES)?;
        out.insert(oid.clone(), body);
    }
    Some(out)
}

/// Writes commit `commit`'s whole tree under `dest`, every object verified. It replaces
/// `git archive`, which runs the filter and smudge drivers `.git/config` names and
/// rewrites `export-subst` / `export-ignore` paths (#782).
///
/// It may take long on a large tree, so it has no overall limit: its reader is killed
/// only when no object arrives for [`GIT_TIMEOUT`], and its time does not count against
/// the running view's git budget.
pub fn write_base_tree(root: &Path, commit: &str, dest: &Path) -> Option<()> {
    let started = Instant::now();
    let written = GitBase::open_with(root, commit, None).and_then(|mut base| base.write_all(dest));
    extend_budget(started.elapsed());
    written
}

/// What of a base commit's tree decides how its working tree is reviewed (#1011): its
/// symlinks (path and target), its submodules, and its `.gitignore` files (directory and
/// bytes). Every object is verified.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseRules {
    pub links: std::collections::BTreeMap<String, Vec<u8>>,
    /// Submodules: path and the commit the base records (#1016).
    pub gitlinks: Vec<(String, String)>,
    pub ignores: Vec<(String, Vec<u8>)>,
}

/// [`BaseRules`] of commit `commit`. `None` when an object cannot be read or verified.
/// Like [`write_base_tree`] it reads the whole tree (no blob but the links and
/// `.gitignore` files), so it has no overall limit and does not count against the
/// running view's git budget.
pub fn base_rules(root: &Path, commit: &str) -> Option<BaseRules> {
    if !is_git_dir(root) {
        return None;
    }
    base_rules_in(root, &project_git_dir(root), commit)
}

/// [`base_rules`] with the repository at `git_dir` (a submodule's, #1016).
pub fn base_rules_in(root: &Path, git_dir: &Path, commit: &str) -> Option<BaseRules> {
    let started = Instant::now();
    let rules = GitBase::open_in(root, git_dir, commit, None).and_then(|mut base| {
        let mut out = BaseRules::default();
        let tree = base.root_tree.clone();
        base.check_walk_size()?;
        base.collect_rules(&tree, "", 0, &mut out).map(|()| out)
    });
    extend_budget(started.elapsed());
    rules
}

/// Every entry of a commit's tree that is not a directory: path to (git mode, object id).
pub type TreeFiles = std::collections::BTreeMap<String, (String, String)>;

/// [`TreeFiles`] of commit `commit`, every tree object on the way verified (#1011: the
/// base moves only to a commit whose tree is, object id for object id, a tree the person
/// approved). No blob is read. `None` when an object cannot be read or verified. Like
/// [`base_rules`] it has no overall limit and does not count against the view's budget.
pub fn tree_files(root: &Path, commit: &str) -> Option<TreeFiles> {
    let started = Instant::now();
    let files = GitBase::open_with(root, commit, None).and_then(|mut base| {
        let mut out = TreeFiles::new();
        let tree = base.root_tree.clone();
        base.check_walk_size()?;
        base.collect_entries(&tree, "", 0, &mut out).map(|()| out)
    });
    extend_budget(started.elapsed());
    files
}

/// `(files, visited)` of commit `commit`'s tree (#1029 round 4): entries not trees, and
/// every entry a walk visits, directories included (each as often as a tree lists it).
/// Sized from the tree objects, each read once, so a tree naming 2^40 directories costs
/// its 40 objects. For a submodule's checkout `root` is its directory, `git_dir` its
/// repository. `None` when an object cannot be read or verified. Sizing stops once
/// the files pass `limit.0` or the entries `limit.1` ([`GitBase::tree_size`]).
pub fn tree_size_in(
    root: &Path,
    git_dir: &Path,
    commit: &str,
    limit: (usize, usize),
) -> Option<(usize, usize)> {
    let started = Instant::now();
    let size = GitBase::open_in(root, git_dir, commit, None).and_then(|mut base| {
        let tree = base.root_tree.clone();
        base.tree_size(&tree, 0, &mut HashMap::new(), limit)
    });
    extend_budget(started.elapsed());
    size
}

/// Every entry of commit `commit`'s tree but its directories, path to (mode, object
/// id), and its ignore rules (#1016), every tree verified, read with one reader. Only
/// when a walk of the tree visits at most `max_visits` entries, directories included
/// (sized first, [`tree_size_in`]): `None` otherwise, or when an object cannot be read or
/// verified. For a submodule's checkout: `root` is its directory, `git_dir` its
/// repository.
pub fn tree_entries_in(
    root: &Path,
    git_dir: &Path,
    commit: &str,
    max_visits: usize,
) -> Option<(TreeFiles, BaseRules)> {
    let started = Instant::now();
    let read = GitBase::open_in(root, git_dir, commit, None).and_then(|mut base| {
        let tree = base.root_tree.clone();
        let (_, visited) =
            base.tree_size(&tree, 0, &mut HashMap::new(), (usize::MAX, max_visits))?;
        if visited > max_visits {
            return None;
        }
        let mut files = TreeFiles::new();
        base.collect_entries(&tree, "", 0, &mut files)?;
        let mut rules = BaseRules::default();
        base.collect_rules(&tree, "", 0, &mut rules)?;
        Some((files, rules))
    });
    extend_budget(started.elapsed());
    read
}

/// The first line of a commit object's message.
fn commit_subject(body: &[u8]) -> String {
    let Some(at) = body.windows(2).position(|w| w == b"\n\n") else {
        return String::new();
    };
    let message = &body[at + 2..];
    let line = message.split(|b| *b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line)
        .trim()
        .chars()
        .take(200)
        .collect()
}

/// The git object id of `body` as an object of type `kind` (SHA-1 for 40-hex ids, SHA-256
/// for 64-hex ids).
pub fn object_id(kind: &str, body: &[u8], id_len: usize) -> Option<String> {
    let algorithm = match id_len {
        40 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        64 => &ring::digest::SHA256,
        _ => return None,
    };
    let mut ctx = ring::digest::Context::new(algorithm);
    ctx.update(format!("{kind} {}\0", body.len()).as_bytes());
    ctx.update(body);
    Some(hex(ctx.finish().as_ref()))
}

/// The entries of a tree object's body, or `None` for any tree `git fsck` rejects (#1015
/// round 5). Every reader of a tree (the base move, the baseline copy, the diff's old
/// side, the rules) goes through here, so no two of them can read one tree two ways: git
/// keeps the first of two equal names where a lookup stops at the first, and a map keeps
/// the last. Refused:
/// - a mode git does not write (`040000`, `100664`, ...): only `40000`, `100644`,
///   `100755`, `120000` and `160000`;
/// - a name that is not one safe path component, the same for every reader: empty,
///   `.`, `..`, not UTF-8, or with `/`, `\\` or a control character; and every name
///   `git fsck` calls `hasDotgit` (`.git` in any case, also with trailing dots or
///   spaces or after a `:`, its 8.3 short name `git~1`, and `.git` with the code points
///   HFS+ ignores, U+200C and the like, anywhere in it);
/// - two entries with the same name (whatever their modes);
/// - entries out of git's order (names compared as bytes, a tree's name with a `/`
///   after it);
/// - an entry cut short (the body ends inside it). Nothing follows the last entry, as
///   every byte belongs to one.
fn parse_tree(body: &[u8], raw_len: usize) -> Option<Vec<TreeEntry>> {
    let mut entries: Vec<TreeEntry> = Vec::new();
    let mut names = std::collections::HashSet::new();
    let mut prev_key: Option<Vec<u8>> = None;
    let mut rest = body;
    while !rest.is_empty() {
        let sp = rest.iter().position(|b| *b == b' ')?;
        let mode = std::str::from_utf8(&rest[..sp]).ok()?.to_string();
        if !matches!(
            mode.as_str(),
            "40000" | "100644" | "100755" | "120000" | "160000"
        ) {
            return None;
        }
        rest = &rest[sp + 1..];
        let nul = rest.iter().position(|b| *b == 0)?;
        let name = rest[..nul].to_vec();
        rest = &rest[nul + 1..];
        if !is_safe_name(&name) {
            return None;
        }
        if rest.len() < raw_len {
            return None;
        }
        let child = hex(&rest[..raw_len]);
        rest = &rest[raw_len..];
        if !names.insert(name.clone()) {
            return None;
        }
        let mut key = name.clone();
        if mode == "40000" {
            key.push(b'/');
        }
        if prev_key.as_ref().is_some_and(|p| *p >= key) {
            return None;
        }
        prev_key = Some(key);
        entries.push(TreeEntry {
            mode,
            name,
            oid: child,
        });
    }
    Some(entries)
}

/// One path component every reader takes as itself on every platform (#1015 round 7).
pub(crate) fn is_safe_name(name: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
        && !is_ntfs_dotgit(name)
        && !is_hfs_dotgit(name)
}

/// git's `is_ntfs_dotgit`: up to the first `:` (an NTFS stream), `.git` or `git~1` in
/// any case followed only by dots and spaces, which NTFS drops.
pub(crate) fn is_ntfs_dotgit(name: &str) -> bool {
    let head = name.split(':').next().unwrap_or_default().as_bytes();
    let only_dots_and_spaces = |rest: &[u8]| rest.iter().all(|b| matches!(b, b'.' | b' '));
    (head.len() >= 4 && head[..4].eq_ignore_ascii_case(b".git") && only_dots_and_spaces(&head[4..]))
        || (head.len() >= 5
            && head[..5].eq_ignore_ascii_case(b"git~1")
            && only_dots_and_spaces(&head[5..]))
}

/// git's `is_hfs_dotgit`: `.git` in any case once the code points HFS+ ignores are
/// taken out.
pub(crate) fn is_hfs_dotgit(name: &str) -> bool {
    let kept: String = name
        .chars()
        .filter(|c| {
            !matches!(
                *c as u32,
                0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff
            )
        })
        .collect();
    kept.eq_ignore_ascii_case(".git")
}

fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_ids_match_git() {
        // `git hash-object` of "hello\n" and of the empty tree.
        assert_eq!(
            object_id("blob", b"hello\n", 40).as_deref(),
            Some("ce013625030ba8dba906f756967f9e9ca394464a")
        );
        assert_eq!(
            object_id("tree", b"", 40).as_deref(),
            Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
        );
        assert_eq!(object_id("blob", b"", 12), None);
        assert!(is_oid("ce013625030ba8dba906f756967f9e9ca394464a"));
        assert!(!is_oid("CE013625030ba8dba906f756967f9e9ca394464a"));
        let commit = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor x <x> 0 +0000\ncommitter x <x> 0 +0000\n\nFix the parser\n\nbody\n";
        assert_eq!(commit_subject(commit), "Fix the parser");
        assert_eq!(commit_subject(b"tree x\n"), "");
    }

    /// One raw tree entry (SHA-1 ids).
    fn entry(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
        let mut out = format!("{mode} ").into_bytes();
        out.extend_from_slice(name);
        out.push(0);
        out.extend((0..20).map(|i| u8::from_str_radix(&oid[i * 2..i * 2 + 2], 16).unwrap()));
        out
    }

    const BLOB_A: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
    const BLOB_B: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    const TREE_E: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    /// #1015 round 5: every tree `git fsck` rejects is refused by the one parser all
    /// readers share, and a well-formed one (git's order, a file sorting before a tree
    /// of a longer name) still reads.
    #[test]
    fn a_tree_git_fsck_rejects_is_refused() {
        let body = |entries: &[Vec<u8>]| entries.concat();
        let good = body(&[
            entry("100644", b"a", BLOB_A),
            entry("100644", b"a.c", BLOB_A),
            entry("100755", b"b", BLOB_A),
            entry("100644", b"d.c", BLOB_A),
            entry("40000", b"d", TREE_E),
            entry("120000", b"link", BLOB_B),
            entry("160000", b"sub", BLOB_A),
        ]);
        let parsed = parse_tree(&good, 20).expect("a well-formed tree reads");
        assert_eq!(parsed.len(), 7);
        // git sorts a tree `d` as `d/`: after the file `d.c`, not before it.
        let tree_order = body(&[
            entry("100644", b"d.c", BLOB_A),
            entry("40000", b"d", TREE_E),
        ]);
        assert!(parse_tree(&tree_order, 20).is_some());
        let refused: Vec<(&str, Vec<u8>)> = vec![
            (
                "duplicate, evil first",
                body(&[
                    entry("100644", b"c.c", BLOB_B),
                    entry("100644", b"c.c", BLOB_A),
                ]),
            ),
            (
                "duplicate, a file and a tree",
                body(&[entry("100644", b"c", BLOB_A), entry("40000", b"c", TREE_E)]),
            ),
            (
                "unsorted",
                body(&[
                    entry("100644", b"b.c", BLOB_A),
                    entry("100644", b"a.c", BLOB_A),
                ]),
            ),
            (
                "a tree sorted as a file",
                body(&[
                    entry("40000", b"d", TREE_E),
                    entry("100644", b"d.c", BLOB_A),
                ]),
            ),
            (
                "zero-padded tree mode",
                body(&[entry("040000", b"d", TREE_E)]),
            ),
            (
                "group-writable mode",
                body(&[entry("100664", b"a", BLOB_A)]),
            ),
            ("unknown mode", body(&[entry("100000", b"a", BLOB_A)])),
            ("empty name", body(&[entry("100644", b"", BLOB_A)])),
            ("dot", body(&[entry("40000", b".", TREE_E)])),
            ("dot dot", body(&[entry("40000", b"..", TREE_E)])),
            (".git", body(&[entry("40000", b".git", TREE_E)])),
            (".GIT", body(&[entry("40000", b".GIT", TREE_E)])),
            ("slash", body(&[entry("100644", b"a/b", BLOB_A)])),
            // #1015 round 7: one name policy for every reader, and fsck's hasDotgit.
            ("backslash", body(&[entry("100644", b"a\\b", BLOB_A)])),
            ("not UTF-8", body(&[entry("100644", b"a\xff.c", BLOB_A)])),
            (
                "control character",
                body(&[entry("100644", b"a\n", BLOB_A)]),
            ),
            (".git.", body(&[entry("40000", b".git.", TREE_E)])),
            (
                ".git with spaces",
                body(&[entry("40000", b".git  ", TREE_E)]),
            ),
            (".Git. .", body(&[entry("40000", b".Git. .", TREE_E)])),
            (
                ".git::$INDEX_ALLOCATION",
                body(&[entry("40000", b".git::$INDEX_ALLOCATION", TREE_E)]),
            ),
            ("git~1", body(&[entry("40000", b"git~1", TREE_E)])),
            ("GIT~1.", body(&[entry("40000", b"GIT~1.", TREE_E)])),
            (
                ".git with U+200C",
                body(&[entry("40000", ".g\u{200c}it".as_bytes(), TREE_E)]),
            ),
            (
                "U+FEFF.GIT",
                body(&[entry("40000", "\u{feff}.GIT".as_bytes(), TREE_E)]),
            ),
            (
                ".git with U+206F",
                body(&[entry("40000", ".git\u{206f}".as_bytes(), TREE_E)]),
            ),
            ("cut short", {
                let mut b = entry("100644", b"a", BLOB_A);
                b.truncate(b.len() - 3);
                b
            }),
            ("trailing bytes", {
                let mut b = entry("100644", b"a", BLOB_A);
                b.extend_from_slice(b"x");
                b
            }),
            ("no NUL", b"100644 a".to_vec()),
        ];
        for (what, body) in refused {
            assert!(parse_tree(&body, 20).is_none(), "{what}");
        }
        // Near misses git writes and reads, so they read here too.
        for name in [
            ".gitignore",
            ".github",
            ".git~1",
            "git~2",
            "git",
            ".gi",
            "x.git",
            "caf\u{e9}.c",
            "\u{200c}a",
        ] {
            let tree = body(&[entry("40000", name.as_bytes(), TREE_E)]);
            assert!(parse_tree(&tree, 20).is_some(), "{name:?}");
        }
    }

    /// #1015 round 7 / #1029 (a8502648): a chain of 40 trees, each listing the next as
    /// both `a` and `b` and holding no file, is 2^40 directories in 40 objects. Counting
    /// only files never stopped it (depth 22: 15.8 s; 40: never). Every walker refuses it
    /// at once, from the per-object sizes.
    #[cfg(unix)]
    #[test]
    fn a_chain_of_trees_naming_2_pow_40_directories_is_refused_at_once() {
        use std::process::Command;
        let dir = crate::review::test_support::scratch("git-base-chain");
        let run = |args: &[&str], input: Option<&[u8]>| -> String {
            let mut cmd = Command::new("git");
            cmd.args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@b.invalid")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@b.invalid")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(input) = input {
                use std::io::Write as _;
                child.stdin.take().unwrap().write_all(input).unwrap();
            }
            drop(child.stdin.take());
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q"], None);
        let mut tree = run(&["mktree"], Some(b""));
        for _ in 0..40 {
            let listing = format!("040000 tree {tree}\ta\n040000 tree {tree}\tb\n");
            tree = run(&["mktree"], Some(listing.as_bytes()));
        }
        let commit = run(&["commit-tree", &tree, "-m", "chain"], None);
        let started = std::time::Instant::now();
        assert!(tree_files(&dir, &commit).is_none());
        assert!(base_rules(&dir, &commit).is_none());
        assert!(write_base_tree(&dir, &commit, &dir.join("copy")).is_none());
        let elapsed = started.elapsed();
        eprintln!("CHAIN 2^40: refused by three walkers in {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
        let mut base = GitBase::open(&dir, &commit).unwrap();
        let root = base.root_tree.clone();
        let (files, entries) = base
            .tree_size(&root, 0, &mut HashMap::new(), (usize::MAX, usize::MAX))
            .unwrap();
        assert_eq!((files, entries), (0, (1usize << 41) - 2));
    }

    /// #1016 follow-up: a commit of 200,000 distinct directories (each its own tree
    /// object) took 7.3 s to size under the state lock, at every register and restart,
    /// as sizing read every object before comparing with the cap. Sizing stops once the
    /// count passes the limit: a submodule's at the file cap, the project tree's at its
    /// entry cap, each after reading only the objects up to that point.
    #[cfg(unix)]
    #[test]
    fn a_tree_of_200k_distinct_directories_is_refused_in_bounded_time() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let dir = crate::review::test_support::scratch("git-base-distinct");
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@b.invalid")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@b.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        // One blob in 200,000 distinct directories `dNNN/eNNNNNN/`, by fast-import.
        let mut stream = String::from("blob\nmark :1\ndata 2\nx\n");
        stream.push_str(
            "commit refs/heads/main\ncommitter a <a@b.invalid> 0 +0000\ndata 8\ndistinct\n",
        );
        for i in 0..200_000 {
            stream.push_str(&format!("M 100644 :1 d{:03}/e{i:06}/f.c\n", i / 1000));
        }
        let mut child = Command::new("git")
            .args(["fast-import", "--quiet"])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stream.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        let commit = git(&["rev-parse", "refs/heads/main"]);
        let git_dir = dir.join(".git");

        let started = std::time::Instant::now();
        let (files, entries) = tree_size_in(&dir, &git_dir, &commit, (20_000, 80_000)).unwrap();
        let elapsed = started.elapsed();
        eprintln!("DISTINCT 200k: submodule sizing stopped at {files} files in {elapsed:?}");
        assert!(files > 20_000 && files < 30_000, "{files} {entries}");
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");

        TEST_MAX_TREE_ENTRIES.with(|m| m.set(Some(50_000)));
        let started = std::time::Instant::now();
        assert!(tree_files(&dir, &commit).is_none());
        assert!(base_rules(&dir, &commit).is_none());
        let elapsed = started.elapsed();
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(None));
        eprintln!("DISTINCT 200k: project tree refused at 50,000 entries in {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        // Unbounded, the whole tree is counted: every directory and file.
        let mut base = GitBase::open_with(&dir, &commit, None).unwrap();
        let root = base.root_tree.clone();
        let whole = base
            .tree_size(&root, 0, &mut HashMap::new(), (usize::MAX, usize::MAX))
            .unwrap();
        assert_eq!(whole, (200_000, 200 + 200_000 * 2));
    }

    /// #1015 round 7: a tree listing one subtree many times, nested, names millions of
    /// paths in a few objects (2.1M walked in 8.6 s under the state lock). Every walker
    /// stops at the entry cap and refuses the tree; one just under it still reads.
    #[cfg(unix)]
    #[test]
    fn a_tree_naming_more_paths_than_the_cap_is_refused_by_every_walker() {
        use std::process::Command;
        let dir = crate::review::test_support::scratch("git-base-fanout");
        let run = |args: &[&str], input: Option<&[u8]>| -> String {
            let mut cmd = Command::new("git");
            cmd.args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@b.invalid")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@b.invalid")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(input) = input {
                use std::io::Write as _;
                child.stdin.take().unwrap().write_all(input).unwrap();
            }
            drop(child.stdin.take());
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q"], None);
        let blob = run(&["hash-object", "-w", "--stdin"], Some(b"x\n"));
        // 16 directories, each the previous tree, 5 deep: 16^5 = 1,048,576 files and
        // 1,118,480 directory entries (2,167,056 entries walked) from 6 tree objects.
        let names: Vec<String> = (0..16).map(|i| format!("{i:x}")).collect();
        let mut tree = run(
            &["mktree"],
            Some(format!("100644 blob {blob}\tf.c\n").as_bytes()),
        );
        let mut paths = 1usize;
        let mut entries = 1usize;
        let mut commits = Vec::new();
        for _ in 0..5 {
            let listing: String = names
                .iter()
                .map(|n| format!("040000 tree {tree}\t{n}\n"))
                .collect();
            tree = run(&["mktree"], Some(listing.as_bytes()));
            paths *= 16;
            entries = entries * 16 + 16;
            commits.push((
                run(&["commit-tree", &tree, "-m", "fan"], None),
                paths,
                entries,
            ));
        }
        let (huge, huge_paths, huge_entries) = commits[4].clone();
        assert!(huge_entries > MAX_TREE_ENTRIES && huge_paths > MAX_TREE_ENTRIES);
        let started = std::time::Instant::now();
        assert!(tree_files(&dir, &huge).is_none());
        assert!(base_rules(&dir, &huge).is_none());
        let elapsed = started.elapsed();
        eprintln!("FANOUT {huge_entries} entries: both refused in {elapsed:?}");
        // One 4 deep (65,536 files, 135,440 entries) reads, every path of it.
        let (small, small_paths, small_entries) = commits[3].clone();
        let files = tree_files(&dir, &small).expect("a tree under the cap reads");
        assert_eq!(files.len(), small_paths);
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(Some(small_entries)));
        assert!(tree_files(&dir, &small).is_some());
        assert!(base_rules(&dir, &small).is_some());
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(Some(small_entries - 1)));
        assert!(tree_files(&dir, &small).is_none());
        assert!(base_rules(&dir, &small).is_none());
        // The baseline copy too (a smaller tree: it writes files until it stops).
        let (tiny, _, tiny_entries) = commits[1].clone();
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(Some(tiny_entries)));
        assert!(write_base_tree(&dir, &tiny, &dir.join("copy-ok")).is_some());
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(Some(tiny_entries - 1)));
        assert!(write_base_tree(&dir, &tiny, &dir.join("copy")).is_none());
        TEST_MAX_TREE_ENTRIES.with(|m| m.set(None));
    }

    /// #1015 round 5 (tester a639, d1): the agent hand-writes a tree listing `c.c` twice.
    /// `tree_files` and the baseline copy kept the last entry and the diff's old side
    /// the first, so two readers saw two trees. Every reader refuses it.
    #[cfg(unix)]
    #[test]
    fn every_reader_refuses_a_tree_with_duplicate_names() {
        use std::process::Command;
        let dir = crate::review::test_support::scratch("git-base-dup");
        let run = |args: &[&str], input: Option<&[u8]>| -> String {
            let mut cmd = Command::new("git");
            cmd.args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@b.invalid")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@b.invalid")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(input) = input {
                use std::io::Write as _;
                child.stdin.take().unwrap().write_all(input).unwrap();
            }
            drop(child.stdin.take());
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q"], None);
        let on = run(&["hash-object", "-w", "--stdin"], Some(b"on\n"));
        let off = run(&["hash-object", "-w", "--stdin"], Some(b"of\n"));
        for (first, last) in [(&off, &on), (&on, &off)] {
            let src = [
                entry("100644", b"c.c", first),
                entry("100644", b"c.c", last),
            ]
            .concat();
            let src = run(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&src),
            );
            let root = entry("40000", b"src", &src);
            let root = run(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&root),
            );
            let commit = run(&["commit-tree", &root, "-m", "dup"], None);
            assert!(tree_files(&dir, &commit).is_none());
            let out = dir.join(format!("copy-{first}"));
            assert!(write_base_tree(&dir, &commit, &out).is_none());
            assert!(read_base_files(&dir, &commit, [&"src/c.c".to_string()]).is_none());
            assert!(base_rules(&dir, &commit).is_none());
            let mut base = GitBase::open(&dir, &commit).expect("the commit itself reads");
            assert!(base.file("src/c.c").is_none());
        }
    }
}
