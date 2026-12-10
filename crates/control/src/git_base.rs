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

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Larger objects are not read (nothing in a reviewable change set needs one).
const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// A path of the base tree: its git mode and bytes, or `None` when the base has no file
/// there.
pub type BaseFile = Option<(String, Vec<u8>)>;

pub struct GitBase {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root_tree: String,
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
        let mut child = Command::new("git")
            .arg("-c")
            .arg("safe.directory=*")
            .arg("-C")
            .arg(root)
            .args(["cat-file", "--batch"])
            .env("GIT_NO_REPLACE_OBJECTS", "1")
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
            trees: HashMap::new(),
        };
        let body = base.object(commit, "commit")?;
        let first = body.split(|b| *b == b'\n').next()?;
        let tree = std::str::from_utf8(first.strip_prefix(b"tree ")?).ok()?;
        if !is_oid(tree) || tree.len() != commit.len() {
            return None;
        }
        base.root_tree = tree.to_string();
        Some(base)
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
                    let bytes = self.object(&entry.oid, "blob")?;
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
        let body = self.object(oid, "tree")?;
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
    fn object(&mut self, oid: &str, kind: &str) -> Option<Vec<u8>> {
        writeln!(self.stdin, "{oid}").ok()?;
        self.stdin.flush().ok()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header).ok()?;
        let mut parts = header.trim_end().split(' ');
        let (got_oid, got_kind, size) = (parts.next()?, parts.next()?, parts.next()?);
        let size: usize = size.parse().ok()?;
        if size > MAX_OBJECT_BYTES {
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

/// Reads `paths` of commit `commit`'s tree, each verified. `None` when any cannot be.
pub fn read_base_files<'a>(
    root: &Path,
    commit: &str,
    paths: impl IntoIterator<Item = &'a String>,
) -> Option<HashMap<String, BaseFile>> {
    let mut base = GitBase::open(root, commit)?;
    let mut out = HashMap::new();
    for path in paths {
        let file = base.file(path)?;
        out.insert(path.clone(), file);
    }
    Some(out)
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
    }
}
