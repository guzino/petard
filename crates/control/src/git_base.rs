// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The old side of a review diff, read from the project's git objects (#782).
//!
//! Commit and Create PR commit the signed change set onto the base commit, so what the
//! person approves is "the base commit's tree -> the signed tree". The review store's
//! baseline copy is agent-writable, and so is `.git`: every object read here is checked
//! against its id (the hash of its type, size and bytes), from the base commit down
//! through its trees to each blob, so a rewritten or replaced object is refused, not
//! shown.
//!
//! `.git/config` is agent-writable too. Every git child control runs is built by
//! [`git_command`]: no system or global config, no lazy fetch from a promisor remote, no
//! network protocol, no fsmonitor hook, no replace objects, and `safe.directory` only for
//! the project root, and each is killed after [`GIT_TIMEOUT`]. Control runs only git
//! commands that hash no working-tree file (`cat-file --batch`, `ls-files`, `rev-parse`),
//! so no filter, smudge or textconv driver runs.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// Larger objects are not read (nothing in a reviewable change set needs one).
const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;
/// Per object when writing a whole base tree (the baseline copy).
const MAX_BASELINE_OBJECT_BYTES: usize = 512 * 1024 * 1024;

/// A `git -C root` command that runs nothing `.git/config` (agent-writable) names and
/// fetches nothing (#782): system and global config are not read, lazy fetch from a
/// promisor remote and every transport protocol are off, the fsmonitor hook and replace
/// objects are ignored, and `safe.directory` names only `root`.
pub fn git_command(root: &Path) -> Command {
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
        ])
        .arg("-C")
        .arg(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_EXTERNAL_DIFF");
    cmd
}

/// How long any git child control runs may take (#782). `.git/config` can make git wait
/// forever (an `include.path` naming a FIFO): past this, the child is killed and its
/// answer treated as missing (the base is then unverified, the live scan reads the tree).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    pub static TEST_GIT_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn git_timeout() -> Duration {
    #[cfg(test)]
    if let Some(t) = TEST_GIT_TIMEOUT.with(|t| t.get()) {
        return t;
    }
    GIT_TIMEOUT
}

/// Kills process `pid` when it is still running after [`git_timeout`], unless dropped
/// first.
struct Watchdog {
    cancel: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    fired: Arc<AtomicBool>,
}

impl Watchdog {
    fn arm(pid: u32) -> Self {
        let (cancel, rx) = mpsc::channel::<()>();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        let timeout = git_timeout();
        let thread = std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(timeout) {
                flag.store(true, Ordering::SeqCst);
                kill(pid);
            }
        });
        Self {
            cancel: Some(cancel),
            thread: Some(thread),
            fired,
        }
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

#[cfg(unix)]
fn kill(pid: u32) {
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: plain kill(2) on the git child this process spawned.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill(_pid: u32) {}

/// Runs a git command built by [`git_command`] with no stdin, killed after
/// [`GIT_TIMEOUT`]. `None` when it cannot start, times out or fails.
pub fn output(mut cmd: Command) -> Option<Vec<u8>> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let watchdog = Watchdog::arm(child.id());
    let out = child.wait_with_output().ok();
    let fired = watchdog.fired();
    drop(watchdog);
    let out = out?;
    (!fired && out.status.success()).then_some(out.stdout)
}

#[cfg(unix)]
const NULL_DEVICE: &str = "/dev/null";
#[cfg(not(unix))]
const NULL_DEVICE: &str = "NUL";

/// A path of the base tree: its git mode and bytes, or `None` when the base has no file
/// there.
pub type BaseFile = Option<(String, Vec<u8>)>;

pub struct GitBase {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root_tree: String,
    subject: String,
    trees: HashMap<String, Vec<TreeEntry>>,
    watchdog: Option<Watchdog>,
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
    pub fn open(root: &Path, commit: &str) -> Option<Self> {
        if !is_oid(commit) {
            return None;
        }
        let mut child = git_command(root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let watchdog = Some(Watchdog::arm(child.id()));
        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        let mut base = Self {
            child,
            stdin,
            stdout,
            root_tree: String::new(),
            subject: String::new(),
            trees: HashMap::new(),
            watchdog,
        };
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

    /// The commit message's first line (lossy UTF-8, at most 200 characters).
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// Writes every file of the base tree under `dest` (modes 100644/100755; symlinks
    /// and submodules are left out, as the review scan leaves them out), each object
    /// verified. `None` when an object cannot be read or verified or a name is unsafe.
    pub fn write_all(&mut self, dest: &Path) -> Option<()> {
        let root = self.root_tree.clone();
        self.write_tree(&root, dest, 0)
    }

    fn write_tree(&mut self, oid: &str, dir: &Path, depth: usize) -> Option<()> {
        if depth > 256 {
            return None;
        }
        std::fs::create_dir_all(dir).ok()?;
        for entry in self.tree(oid)? {
            let name = std::str::from_utf8(&entry.name).ok()?;
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.eq_ignore_ascii_case(".git")
                || name.contains(['/', '\\', '\0'])
            {
                return None;
            }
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

    fn tree(&mut self, oid: &str) -> Option<Vec<TreeEntry>> {
        if let Some(entries) = self.trees.get(oid) {
            return Some(entries.clone());
        }
        let body = self.object(oid, "tree", MAX_OBJECT_BYTES)?;
        let raw_len = oid.len() / 2;
        let mut entries = Vec::new();
        let mut rest = body.as_slice();
        while !rest.is_empty() {
            let sp = rest.iter().position(|b| *b == b' ')?;
            let mode = std::str::from_utf8(&rest[..sp]).ok()?.to_string();
            rest = &rest[sp + 1..];
            let nul = rest.iter().position(|b| *b == 0)?;
            let name = rest[..nul].to_vec();
            rest = &rest[nul + 1..];
            if rest.len() < raw_len {
                return None;
            }
            let child = hex(&rest[..raw_len]);
            rest = &rest[raw_len..];
            entries.push(TreeEntry {
                mode,
                name,
                oid: child,
            });
        }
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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

/// Writes commit `commit`'s whole tree under `dest`, every object verified. It replaces
/// `git archive`, which runs the filter and smudge drivers `.git/config` names and
/// rewrites `export-subst` / `export-ignore` paths (#782).
pub fn write_base_tree(root: &Path, commit: &str, dest: &Path) -> Option<()> {
    GitBase::open(root, commit)?.write_all(dest)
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
}
