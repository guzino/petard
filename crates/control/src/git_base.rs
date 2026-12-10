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
//! the project root. `cat-file --batch` applies no filter, smudge or textconv driver.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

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

/// `-c` arguments that switch off every filter driver `.git/config` defines (#782):
/// `git status` runs a driver's `clean` (or `process`) command to hash a tracked file
/// whose stat data changed. Each `filter.<name>` gets empty `clean`, `smudge` and
/// `process` commands (git then applies none) and `required=false`. Reading the config
/// runs nothing. `None` when it cannot be read or a driver name cannot be overridden
/// with `-c` (the caller then does not run git).
pub fn filter_driver_overrides(root: &Path) -> Option<Vec<String>> {
    let out = git_command(root)
        .args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\.",
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    // Exit 1 with no output: no filter driver is configured.
    let none_configured = out.status.code() == Some(1) && out.stdout.is_empty();
    if !out.status.success() && !none_configured {
        return None;
    }
    let mut names = std::collections::BTreeSet::new();
    for record in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let key = std::str::from_utf8(record).ok()?;
        let rest = key.strip_prefix("filter.")?;
        let (name, _) = rest.rsplit_once('.')?;
        if name.is_empty() || name.contains(['=', '\n', '\0']) {
            return None;
        }
        names.insert(name.to_string());
    }
    let mut args = Vec::new();
    for name in names {
        for setting in ["clean=", "smudge=", "process=", "required=false"] {
            args.push("-c".to_string());
            args.push(format!("filter.{name}.{setting}"));
        }
    }
    Some(args)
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
        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        let mut base = Self {
            child,
            stdin,
            stdout,
            root_tree: String::new(),
            subject: String::new(),
            trees: HashMap::new(),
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
