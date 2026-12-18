// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fetch from the Petard app (#1031): the person updates a project's `origin/*` from a
//! repository that needs their GitHub read token, which the agent's terminal never holds
//! (#979, #1014).
//!
//! The signed `POST /projects/:id/fetch` (a human-only route, no MCP tool) runs two steps:
//!
//! 1. **Credentialed, into a private mirror.** petard-host fetches the URL the person
//!    signed into a new bare repository in a fresh private [`CleanGit`] home: no global or
//!    system config, https only, no `url.*` rewrite, no redirect followed, objects checked
//!    by `fsck` as they arrive, a size and time cap, and the read token through a
//!    [`ScopedCredential`] for the URL's host only. No file of the project is read by
//!    this git, so nothing the agent wrote to the project's `.git/config` (`insteadOf`,
//!    `uploadpack`, `fsmonitor`, hooks, filters), `HOME` or `/tmp` reaches it. The
//!    credential is dropped as soon as the fetch ends.
//! 2. **No git in the project, no credential.** The mirror packs exactly the objects its
//!    branches reach, and petard-host copies that pack into the project's
//!    `.git/objects/pack` and writes `refs/remotes/origin/<branch>` itself (dropping
//!    branches the remote no longer has), every lock first and `packed-refs` last, so a
//!    failure leaves `origin/*` as it was ([`write_remote_refs`]). It writes nothing else:
//!    no `HEAD`, branch, tag, index or working-tree file. Every directory on the way is
//!    opened without following a link.
//!
//! The mirror is new for each fetch and removed after it, so there is nothing left for the
//! agent to plant into between fetches.

use crate::mount::{CleanGit, CloneAuth, ScopedCredential};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// What a fetch may take: the mirror's size on disk, the time the remote has, and how
/// many branches it may bring.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: u64,
    pub timeout: Duration,
    pub max_refs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 4 << 30,
            timeout: Duration::from_secs(15 * 60),
            max_refs: 10_000,
        }
    }
}

/// Largest `.git/config` read (to check the object format).
const MAX_CONFIG_BYTES: u64 = 1 << 20;
/// Largest `.git/packed-refs` read and rewritten.
const MAX_PACKED_REFS_BYTES: u64 = 128 << 20;
/// Largest loose ref file read.
const MAX_LOOSE_REF_BYTES: u64 = 4096;
/// Most entries read under `refs/remotes/origin` (the agent can fill it).
const MAX_ORIGIN_ENTRIES: usize = 100_000;
/// How long the fetch's stderr may take to close once its git has exited or been killed.
const STDERR_GRACE: Duration = Duration::from_secs(2);

/// A fetch that did not happen, with the HTTP status and reason the route answers.
#[derive(Debug)]
pub struct FetchError {
    pub status: u16,
    pub reason: &'static str,
    pub message: String,
}

impl FetchError {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({ "ok": false, "reason": self.reason, "error": self.message })
    }
}

/// `POST /projects/:id/fetch` and its `/api` alias: the project id.
pub fn route_fetch(method: &str, path: &str) -> Option<String> {
    if method != "POST" {
        return None;
    }
    let rest = path
        .strip_prefix("/projects/")
        .or_else(|| path.strip_prefix("/api/projects/"))?;
    let id = rest.strip_suffix("/fetch")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

/// The project's `.git` and the directories the fetch writes in, each checked to be a real
/// directory: a link (to the host's own files, or another repository) is refused.
struct ProjectGit {
    git: Dir,
}

/// The path from `.git` on, for messages.
fn shown(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    match text.find("/.git") {
        Some(i) => text[i + 1..].to_string(),
        None => text,
    }
}

/// What is at a name in a directory, links not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Missing,
    File,
    Dir,
    /// A link, FIFO, socket or device.
    Other,
}

/// A directory opened with no link followed. On Unix it is a descriptor (`O_DIRECTORY |
/// O_NOFOLLOW`), and every name below it is opened, made, renamed or removed through that
/// descriptor (`openat`, `mkdirat`, `renameat`, `unlinkat`), so a directory the agent swaps
/// for a link after the checks is refused (`ELOOP`), never written through.
struct Dir {
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    #[cfg(not(unix))]
    path: PathBuf,
    /// For messages: the path from `.git` on.
    shown: String,
}

fn bad_name(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("bad name {name:?}"))
}

fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(bad_name(name));
    }
    Ok(())
}

/// `file`'s bytes when it is a regular file of at most `cap` bytes.
fn read_capped(file: fs::File, what: &str, cap: u64) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{what} is not a regular file"),
        ));
    }
    if meta.len() > cap {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{what} is larger than {cap} bytes"),
        ));
    }
    let mut out = Vec::new();
    file.take(cap + 1).read_to_end(&mut out)?;
    if out.len() as u64 > cap {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{what} is larger than {cap} bytes"),
        ));
    }
    Ok(out)
}

#[cfg(unix)]
impl Dir {
    fn c_name(name: &str) -> io::Result<std::ffi::CString> {
        check_name(name)?;
        std::ffi::CString::new(name).map_err(|_| bad_name(name))
    }

    fn raw(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.fd.as_raw_fd()
    }

    fn check(r: nix::libc::c_int) -> io::Result<()> {
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The workspace a walk starts from: a directory, a link to one allowed (it is the
    /// stack's own mount, not the agent's).
    fn open_followed(path: &Path) -> io::Result<Self> {
        use nix::libc;
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            fd: file.into(),
            shown: shown(path),
        })
    }

    /// `path` itself must be a directory, not a link to one.
    #[cfg_attr(not(test), allow(dead_code))]
    fn open(path: &Path) -> io::Result<Self> {
        use nix::libc;
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            fd: file.into(),
            shown: shown(path),
        })
    }

    fn kind(&self, name: &str) -> io::Result<Kind> {
        use nix::libc;
        let c = Self::c_name(name)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a valid descriptor, a NUL-terminated name and room for one `stat`.
        let r = unsafe {
            libc::fstatat(
                self.raw(),
                c.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::NotFound {
                Ok(Kind::Missing)
            } else {
                Err(e)
            };
        }
        // SAFETY: `fstatat` succeeded, so it filled `st`.
        let mode = unsafe { st.assume_init() }.st_mode & libc::S_IFMT;
        Ok(match mode {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            _ => Kind::Other,
        })
    }

    fn open_at(&self, name: &str, flags: nix::libc::c_int, mode: u32) -> io::Result<fs::File> {
        use nix::libc;
        use std::os::fd::FromRawFd;
        let c = Self::c_name(name)?;
        // SAFETY: a valid descriptor and a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                self.raw(),
                c.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a new descriptor that nothing else owns.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }

    /// The directory `name` below this one, not through a link.
    fn sub(&self, name: &str) -> io::Result<Self> {
        use nix::libc;
        let file = self.open_at(
            name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK,
            0,
        )?;
        Ok(Self {
            fd: file.into(),
            shown: format!("{}/{name}", self.shown),
        })
    }

    fn mkdir(&self, name: &str) -> io::Result<()> {
        let c = Self::c_name(name)?;
        // SAFETY: a valid descriptor and a NUL-terminated name.
        Self::check(unsafe { nix::libc::mkdirat(self.raw(), c.as_ptr(), 0o755) })
    }

    /// `name`'s bytes, `None` when it is missing; a link, FIFO or anything but a regular
    /// file of at most `cap` bytes is an error, and opening it never blocks.
    fn read_small(&self, name: &str, cap: u64) -> io::Result<Option<Vec<u8>>> {
        use nix::libc;
        match self.open_at(name, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
            Ok(file) => read_capped(file, &format!("{}/{name}", self.shown), cap).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A new regular file `name` (`O_CREAT | O_EXCL`): nothing already there is opened.
    fn create_new(&self, name: &str, mode: u32) -> io::Result<fs::File> {
        use nix::libc;
        self.open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (Self::c_name(from)?, Self::c_name(to)?);
        // SAFETY: valid descriptors and NUL-terminated names.
        Self::check(unsafe { nix::libc::renameat(self.raw(), a.as_ptr(), self.raw(), b.as_ptr()) })
    }

    fn unlink(&self, name: &str) -> io::Result<()> {
        let c = Self::c_name(name)?;
        // SAFETY: a valid descriptor and a NUL-terminated name.
        Self::check(unsafe { nix::libc::unlinkat(self.raw(), c.as_ptr(), 0) })
    }

    fn rmdir(&self, name: &str) -> io::Result<()> {
        let c = Self::c_name(name)?;
        // SAFETY: a valid descriptor and a NUL-terminated name.
        Self::check(unsafe { nix::libc::unlinkat(self.raw(), c.as_ptr(), nix::libc::AT_REMOVEDIR) })
    }

    fn dup(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
            shown: self.shown.clone(),
        })
    }

    /// The names in this directory (the one opened, wherever it is now).
    fn names(&self) -> io::Result<Vec<String>> {
        use nix::libc;
        // A fresh open of "." so the listing has its own offset. `/dev/fd/N` is no
        // directory on macOS, so the names are read with `fdopendir`, not by path.
        // SAFETY: a valid descriptor and a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                self.raw(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is an open directory descriptor; on success the stream owns it.
        let dir = unsafe { libc::fdopendir(fd) };
        if dir.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: `fd` is still ours when `fdopendir` fails.
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let mut out = Vec::new();
        let listed = loop {
            // `readdir` returns NULL both at the end and on an error; only errno tells
            // them apart, so a failed read is an error, never a shorter listing.
            nix::errno::Errno::clear();
            // SAFETY: `dir` is a valid stream until `closedir` below.
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                match nix::errno::Errno::last_raw() {
                    0 => break Ok(()),
                    raw => break Err(io::Error::from_raw_os_error(raw)),
                }
            }
            // SAFETY: `d_name` is NUL-terminated within the entry `readdir` returned.
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let name = name.to_string_lossy();
            if name != "." && name != ".." {
                out.push(name.into_owned());
            }
        };
        // SAFETY: `dir` came from `fdopendir` and is closed once.
        unsafe { libc::closedir(dir) };
        listed.map(|()| out)
    }
}

/// The same by path, for a Windows build (Fetch runs in the Linux sandbox).
#[cfg(not(unix))]
impl Dir {
    fn at(&self, name: &str) -> io::Result<PathBuf> {
        check_name(name)?;
        Ok(self.path.join(name))
    }

    fn open_followed(path: &Path) -> io::Result<Self> {
        if !fs::metadata(path)?.is_dir() {
            return Err(io::Error::other(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        Ok(Self {
            path: path.to_path_buf(),
            shown: shown(path),
        })
    }

    fn open(path: &Path) -> io::Result<Self> {
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() || m.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is a link or not a directory", shown(path)),
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
            shown: shown(path),
        })
    }

    fn kind(&self, name: &str) -> io::Result<Kind> {
        match fs::symlink_metadata(self.at(name)?) {
            Ok(m) if m.file_type().is_symlink() => Ok(Kind::Other),
            Ok(m) if m.is_file() => Ok(Kind::File),
            Ok(m) if m.is_dir() => Ok(Kind::Dir),
            Ok(_) => Ok(Kind::Other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Kind::Missing),
            Err(e) => Err(e),
        }
    }

    fn sub(&self, name: &str) -> io::Result<Self> {
        Self::open(&self.at(name)?)
    }

    fn mkdir(&self, name: &str) -> io::Result<()> {
        fs::create_dir(self.at(name)?)
    }

    fn read_small(&self, name: &str, cap: u64) -> io::Result<Option<Vec<u8>>> {
        match self.kind(name)? {
            Kind::Missing => Ok(None),
            Kind::File => read_capped(
                fs::File::open(self.at(name)?)?,
                &format!("{}/{name}", self.shown),
                cap,
            )
            .map(Some),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}/{name} is not a regular file", self.shown),
            )),
        }
    }

    fn create_new(&self, name: &str, _mode: u32) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.at(name)?)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.at(from)?, self.at(to)?)
    }

    fn unlink(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.at(name)?)
    }

    fn rmdir(&self, name: &str) -> io::Result<()> {
        fs::remove_dir(self.at(name)?)
    }

    fn dup(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            shown: self.shown.clone(),
        })
    }

    fn names(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            out.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(out)
    }
}

impl Dir {
    /// `name` below this one, made if missing; a link or a file there is refused.
    fn sub_or_make(&self, name: &str) -> Result<Self, FetchError> {
        match self.sub(name) {
            Ok(d) => return Ok(d),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(not_plain(&format!("{}/{name}", self.shown), &e)),
        }
        match self.mkdir(name) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(FetchError::new(
                    500,
                    "write_failed",
                    format!("create {}/{name}: {e}", self.shown),
                ))
            }
        }
        self.sub(name)
            .map_err(|e| not_plain(&format!("{}/{name}", self.shown), &e))
    }

    /// `name` below this one: `None` when missing; a link or a file there is refused.
    fn sub_if_present(&self, name: &str) -> Result<Option<Self>, FetchError> {
        match self.sub(name) {
            Ok(d) => Ok(Some(d)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(not_plain(&format!("{}/{name}", self.shown), &e)),
        }
    }

    /// Writes `bytes` to the new file `name`, flushed to disk; removed again on failure.
    fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut file = self.create_new(name, 0o644)?;
        let done = file.write_all(bytes).and_then(|()| file.sync_all());
        if done.is_err() {
            let _ = self.unlink(name);
        }
        done
    }
}

/// A path Fetch will not write through: a link, a file where a directory belongs, or one
/// it may not read.
fn not_plain(what: &str, e: &io::Error) -> FetchError {
    FetchError::new(
        409,
        "not_a_plain_repository",
        format!("{what} is a link, not a directory, or unreadable ({e}); Fetch writes only into plain directories"),
    )
}

/// A project opened for a Fetch: its folder, held as a descriptor from the moment the
/// route checked it, so a folder swapped for a link (or another repository) while the
/// remote is fetched is never written (#1031). Every write of the Fetch goes
/// through it.
pub struct ProjectRoot(Dir);

/// Opens `workspace/projects/<id>` with no link followed on the way: the workspace, then
/// each component through its parent's descriptor (`openat` with `O_NOFOLLOW |
/// O_DIRECTORY`).
pub fn open_project(workspace: &Path, project_id: &str) -> Result<ProjectRoot, FetchError> {
    let ws = Dir::open_followed(workspace)
        .map_err(|e| not_plain(&workspace.display().to_string(), &e))?;
    let projects = ws.sub("projects").map_err(|e| not_plain("projects", &e))?;
    let root = projects
        .sub(project_id)
        .map_err(|e| not_plain(&format!("projects/{project_id}"), &e))?;
    Ok(ProjectRoot(root))
}

/// The project's `.git`, opened once through the held project folder and checked; the
/// returned handle is the only way the Fetch reaches the repository.
fn check_project(root: &Dir) -> Result<ProjectGit, FetchError> {
    match root.kind(".git") {
        Ok(Kind::Dir) => {}
        Ok(Kind::File) => {
            return Err(FetchError::new(
                409,
                "not_a_plain_repository",
                "the project's .git is a file (a linked worktree or submodule); Fetch needs \
                 the repository's own .git directory",
            ))
        }
        Ok(Kind::Missing) => {
            return Err(FetchError::new(
                409,
                "not_a_repository",
                "the project is not a git repository",
            ))
        }
        Ok(Kind::Other) => return Err(not_plain(".git", &io::Error::other("a link"))),
        Err(e) => return Err(not_plain(".git", &e)),
    }
    let git = root.sub(".git").map_err(|e| not_plain(".git", &e))?;
    let objects = git
        .sub("objects")
        .map_err(|e| not_plain(".git/objects", &e))?;
    objects
        .sub("pack")
        .map_err(|e| not_plain(".git/objects/pack", &e))?;
    let refs = git.sub("refs").map_err(|e| not_plain(".git/refs", &e))?;
    // Checked before anything is fetched, so a link here never leaves the refs half written.
    if let Some(remotes) = refs.sub_if_present("remotes")? {
        remotes.sub_if_present("origin")?;
    }
    if git
        .kind("reftable")
        .map_err(|e| not_plain(".git/reftable", &e))?
        != Kind::Missing
    {
        return Err(FetchError::new(
            409,
            "unsupported_repository",
            "the project keeps its refs in a reftable, which Fetch does not write",
        ));
    }
    // A SHA-256 repository cannot take the SHA-1 objects GitHub serves. The config is
    // read without following a link or blocking on a FIFO, and only up to a size.
    let config = git
        .read_small("config", MAX_CONFIG_BYTES)
        .map_err(|e| not_plain(".git/config", &e))?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    if config
        .lines()
        .map(|l| {
            l.split_whitespace()
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .any(|l| l.starts_with("objectformat=") && !l.ends_with("=sha1"))
    {
        return Err(FetchError::new(
            409,
            "unsupported_repository",
            "the project is not a SHA-1 repository",
        ));
    }
    Ok(ProjectGit { git })
}

/// A branch name as git stores it under `refs/heads/`: plain components only, so the
/// file it becomes stays under `refs/remotes/origin/`.
fn branch_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        // `origin/HEAD` is git's symbolic ref: no branch may be it or be under it.
        && name.split('/').next() != Some("HEAD")
        && name.split('/').all(|c| {
            !c.is_empty()
                && !c.starts_with('.')
                && !c.ends_with(".lock")
                && c.chars().all(|ch| {
                    !ch.is_control()
                        && !matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
                })
        })
        && !name.contains("..")
        && !name.contains("@{")
}

fn hex_ok(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn random_hex() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Bytes under `dir`, links not followed.
fn du(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// The URL's scheme and `host[:port]`, for the scoped credential.
fn scheme_and_host(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    (!host.is_empty()).then_some((scheme, host))
}

/// One git run in the clean home: no stdin, output kept (scrubbed of `secret`).
async fn run_git(
    clean: &CleanGit,
    args: &[String],
    stdin: Option<String>,
) -> Result<std::process::Output> {
    let mut cmd = clean.command();
    cmd.args(args)
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("spawn git (is git installed?)")?;
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().context("git stdin")?;
        tokio::io::AsyncWriteExt::write_all(&mut pipe, input.as_bytes()).await?;
        drop(pipe);
    }
    let out = tokio::time::timeout(Duration::from_secs(15 * 60), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("git timed out"))??;
    Ok(out)
}

fn tail(stderr: &[u8], secret: Option<&str>) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(6);
    crate::mount::strip_secret(&lines[start..].join("; "), secret)
}

/// [`fetch_project`] for a folder opened by path (the tests' projects).
#[cfg(all(test, unix))]
pub async fn fetch(
    url: &str,
    auth: Option<&CloneAuth>,
    project_root: &Path,
    limits: Limits,
) -> Result<Value, FetchError> {
    let root = Dir::open(project_root).map_err(|e| not_plain("the project folder", &e))?;
    fetch_project(url, auth, &ProjectRoot(root), limits).await
}

/// The fetch: `url` into a private mirror with `auth` (step 1), then the branches into the
/// project's `refs/remotes/origin/*` with no git run in the project (step 2). It writes
/// only through the project folder `root` holds open; nothing reopens it by path.
pub async fn fetch_project(
    url: &str,
    auth: Option<&CloneAuth>,
    root: &ProjectRoot,
    limits: Limits,
) -> Result<Value, FetchError> {
    let project = check_project(&root.0)?;
    let failed = |e: anyhow::Error| FetchError::new(500, "fetch_failed", format!("{e:#}"));
    let clean = CleanGit::new().map_err(failed)?;
    let home = clean.home().to_path_buf();
    // A name the agent cannot know in advance, in a directory made fresh for this fetch.
    let mirror = home.join(format!("mirror-{}.git", random_hex()));
    let mirror_text = mirror
        .to_str()
        .ok_or_else(|| FetchError::new(500, "fetch_failed", "non-UTF-8 temporary path"))?
        .to_string();

    // Tests fetch from a local path or a local http server; the route takes https only.
    let local = cfg!(test) && Path::new(url).is_absolute();
    let mut base = clean.config_args(local);
    #[cfg(test)]
    if url.starts_with("http://127.0.0.1:") {
        base.extend(["-c".to_string(), "protocol.http.allow=always".to_string()]);
    }
    base.extend(
        [
            "gc.auto=0",
            "maintenance.auto=false",
            "http.followRedirects=false",
            "transfer.fsckObjects=true",
            "core.askPass=",
            "credential.interactive=false",
        ]
        .into_iter()
        .flat_map(|kv| ["-c".to_string(), kv.to_string()]),
    );

    let mut init = base.clone();
    init.extend([
        "init".into(),
        "--bare".into(),
        "-q".into(),
        "--template=".into(),
        mirror_text.clone(),
    ]);
    let out = run_git(&clean, &init, None).await.map_err(failed)?;
    if !out.status.success() {
        return Err(FetchError::new(
            500,
            "fetch_failed",
            format!("git init: {}", tail(&out.stderr, None)),
        ));
    }

    // Step 1: the only git run that may get the token. The scoped helper goes last, after
    // every other `-c`, and answers for the URL's own host only.
    let secret = auth.map(|a| a.token.as_str());
    let credential = match (auth, scheme_and_host(url)) {
        (Some(a), Some((scheme, host))) => {
            Some(ScopedCredential::start(a, scheme, &[host]).map_err(failed)?)
        }
        _ => None,
    };
    let mut args = base.clone();
    args.extend(
        credential
            .as_ref()
            .map(ScopedCredential::config_args)
            .unwrap_or_default(),
    );
    args.extend([
        format!("--git-dir={mirror_text}"),
        "fetch".into(),
        "--no-tags".into(),
        "--no-write-fetch-head".into(),
        "--no-auto-gc".into(),
        "--no-recurse-submodules".into(),
        "--".into(),
        url.to_string(),
        "+refs/heads/*:refs/heads/*".into(),
    ]);
    let fetched = fetch_capped(&clean, &args, &mirror, limits).await;
    drop(credential);
    match fetched {
        Ok(()) => {}
        Err(Capped::Failed(stderr)) => {
            return Err(FetchError::new(
                502,
                "fetch_failed",
                format!("git fetch failed: {}", tail(&stderr, secret)),
            ))
        }
        Err(Capped::TooLarge) => {
            return Err(FetchError::new(
                413,
                "too_large",
                format!(
                    "the repository is larger than {} MiB; nothing was written to the project",
                    limits.max_bytes >> 20
                ),
            ))
        }
        Err(Capped::TimedOut) => {
            return Err(FetchError::new(
                504,
                "timed_out",
                format!(
                    "the fetch took longer than {}s; nothing was written to the project",
                    limits.timeout.as_secs()
                ),
            ))
        }
        Err(Capped::Other(e)) => return Err(failed(e)),
    }

    // The branches the mirror now has, as git checked them.
    let mut list = base.clone();
    list.extend([
        format!("--git-dir={mirror_text}"),
        "for-each-ref".into(),
        "--format=%(objectname) %(refname)".into(),
        "refs/heads/".into(),
    ]);
    let out = run_git(&clean, &list, None).await.map_err(failed)?;
    if !out.status.success() {
        return Err(FetchError::new(
            500,
            "fetch_failed",
            format!("git for-each-ref: {}", tail(&out.stderr, None)),
        ));
    }
    let mut branches: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        let Some(branch) = name.strip_prefix("refs/heads/") else {
            continue;
        };
        if branches.len() >= limits.max_refs {
            return Err(FetchError::new(
                409,
                "too_many_refs",
                format!(
                    "the remote has more than {} branches; nothing was written to the project",
                    limits.max_refs
                ),
            ));
        }
        if !hex_ok(sha) || !branch_ok(branch) {
            return Err(FetchError::new(
                502,
                "fetch_failed",
                format!("the remote sent a branch Fetch does not write: {name:?}"),
            ));
        }
        branches.push((branch.to_string(), sha.to_string()));
    }

    // Exactly the objects those branches reach, as one pack.
    let pack = if branches.is_empty() {
        None
    } else {
        let out_dir = home.join("pack-out");
        fs::create_dir(&out_dir)
            .map_err(|e| FetchError::new(500, "fetch_failed", e.to_string()))?;
        let base_name = out_dir.join("p");
        let mut pack_args = base.clone();
        pack_args.extend([
            format!("--git-dir={mirror_text}"),
            "pack-objects".into(),
            "--revs".into(),
            "-q".into(),
            base_name.to_string_lossy().to_string(),
        ]);
        let input: String = branches.iter().map(|(_, sha)| format!("{sha}\n")).collect();
        let out = run_git(&clean, &pack_args, Some(input))
            .await
            .map_err(failed)?;
        let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || !hex_ok(&hash) {
            return Err(FetchError::new(
                500,
                "fetch_failed",
                format!("git pack-objects: {}", tail(&out.stderr, None)),
            ));
        }
        let made = out_dir.join(format!("p-{hash}.pack"));
        let size = fs::metadata(&made).map(|m| m.len()).unwrap_or(u64::MAX);
        if size > limits.max_bytes {
            return Err(FetchError::new(
                413,
                "too_large",
                format!(
                    "the repository is larger than {} MiB; nothing was written to the project",
                    limits.max_bytes >> 20
                ),
            ));
        }
        let idx = out_dir.join(format!("p-{hash}.idx"));
        Some((hash, made, idx))
    };

    // Step 2: no git and no credential from here on; only files under `.git` are written.
    if let Some((hash, pack_file, idx_file)) = &pack {
        install_pack(&project.git, hash, pack_file, idx_file)?;
    }
    let report = write_remote_refs(&project.git, &branches)?;
    drop(clean);
    Ok(json!({
        "ok": true,
        "url": url,
        "branches": branches.len(),
        "updated": report.updated,
        "removed": report.removed,
        "unchanged": report.unchanged,
    }))
}

enum Capped {
    Failed(Vec<u8>),
    TooLarge,
    TimedOut,
    Other(anyhow::Error),
}

/// Kills a process group when dropped: the fetch's git, and the `git-remote-https` and
/// credential helper it started, on every way out (a cap, a timeout, an error, or the
/// route's future dropped).
struct GroupKill(Option<u32>);

impl Drop for GroupKill {
    fn drop(&mut self) {
        crate::terminal::kill_process_group(self.0.take());
    }
}

/// Runs the credentialed fetch in its own process group, which is killed if the mirror
/// grows past the cap or the time runs out. Its stderr is read as it comes, so a chatty
/// remote cannot stall it, and is waited for at most [`STDERR_GRACE`] once git is gone.
async fn fetch_capped(
    clean: &CleanGit,
    args: &[String],
    mirror: &Path,
    limits: Limits,
) -> std::result::Result<(), Capped> {
    let mut cmd = clean.command();
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own group, so a kill reaches the remote helper git starts, not git alone.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| Capped::Other(anyhow!("spawn git (is git installed?): {e}")))?;
    let mut group = GroupKill(child.id());
    let mut stderr = child.stderr.take();
    let read_err = async move {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr.as_mut() {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 64 * 1024 {
                            buf.drain(..buf.len() - 64 * 1024);
                        }
                    }
                }
            }
        }
        buf
    };
    let mut reader = tokio::spawn(read_err);
    let deadline = tokio::time::Instant::now() + limits.timeout;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let outcome = loop {
        tokio::select! {
            status = child.wait() => break match status {
                Ok(s) if s.success() => Ok(()),
                Ok(_) => Err(Capped::Failed(Vec::new())),
                Err(e) => Err(Capped::Other(anyhow!("wait git: {e}"))),
            },
            _ = tokio::time::sleep_until(deadline) => break Err(Capped::TimedOut),
            _ = tick.tick() => {
                if du(mirror) > limits.max_bytes {
                    break Err(Capped::TooLarge);
                }
            }
        }
    };
    if outcome.is_err() {
        // The whole group, then git itself is reaped.
        drop(std::mem::replace(&mut group, GroupKill(None)));
        let _ = child.kill().await;
        let _ = child.wait().await;
    } else {
        // git exited 0; nothing of its group is needed any more.
        group.0 = None;
    }
    let stderr = match tokio::time::timeout(STDERR_GRACE, &mut reader).await {
        Ok(got) => got.unwrap_or_default(),
        Err(_) => {
            reader.abort();
            Vec::new()
        }
    };
    match outcome {
        Err(Capped::Failed(_)) => Err(Capped::Failed(stderr)),
        Ok(()) if du(mirror) > limits.max_bytes => Err(Capped::TooLarge),
        other => other,
    }
}

/// Copies `pack` and `idx` into the project's pack directory under new names, then
/// renames them in, the index last (git uses a pack once its index is there). The
/// directory is opened link-free, and a rename replaces a link at the final name rather
/// than writing through it.
fn install_pack(git: &Dir, hash: &str, pack: &Path, idx: &Path) -> Result<(), FetchError> {
    let dir = git
        .sub("objects")
        .and_then(|o| o.sub("pack"))
        .map_err(|e| not_plain(".git/objects/pack", &e))?;
    let final_pack = format!("pack-{hash}.pack");
    let final_idx = format!("pack-{hash}.idx");
    let write_err = |what: &str, e: io::Error| {
        FetchError::new(500, "write_failed", format!("{}/{what}: {e}", dir.shown))
    };
    let tag = random_hex();
    let tmp_pack = format!("tmp_petard_{tag}.pack");
    let tmp_idx = format!("tmp_petard_{tag}.idx");
    let copy = |from: &Path, to: &str| -> Result<(), FetchError> {
        let mut src = fs::File::open(from).map_err(|e| write_err(to, e))?;
        let mut dst = dir.create_new(to, 0o444).map_err(|e| write_err(to, e))?;
        io::copy(&mut src, &mut dst).map_err(|e| write_err(to, e))?;
        dst.flush().map_err(|e| write_err(to, e))?;
        dst.sync_all().map_err(|e| write_err(to, e))?;
        Ok(())
    };
    let result = copy(pack, &tmp_pack)
        .and_then(|()| copy(idx, &tmp_idx))
        .and_then(|()| {
            dir.rename(&tmp_pack, &final_pack)
                .map_err(|e| write_err(&final_pack, e))
        })
        .and_then(|()| {
            dir.rename(&tmp_idx, &final_idx)
                .map_err(|e| write_err(&final_idx, e))
        });
    if result.is_err() {
        let _ = dir.unlink(&tmp_pack);
        let _ = dir.unlink(&tmp_idx);
    }
    result
}

struct RefReport {
    updated: Vec<Value>,
    removed: Vec<String>,
    unchanged: usize,
}

/// The project's `refs/remotes/origin/*` as `packed-refs` lists them.
fn packed_origin_refs(packed: Option<&str>) -> std::collections::BTreeMap<String, String> {
    let mut refs = std::collections::BTreeMap::new();
    for line in packed.unwrap_or("").lines() {
        if let Some((sha, name)) = line.split_once(' ') {
            if let Some(branch) = name.strip_prefix("refs/remotes/origin/") {
                refs.insert(branch.to_string(), sha.to_string());
            }
        }
    }
    refs
}

/// The loose refs under `origin` (links not followed): each name to its value, empty for
/// a link, FIFO or unreadable file (so a dropped branch's link is still removed). `HEAD`
/// (a symbolic ref) and `.lock` files are left out: Fetch never writes them. Directories
/// are walked depth first, so only the current path's are open at once.
fn loose_origin_refs(
    origin: Option<&Dir>,
) -> Result<std::collections::BTreeMap<String, String>, FetchError> {
    let mut refs = std::collections::BTreeMap::new();
    if let Some(origin) = origin {
        let mut seen = 0usize;
        walk_loose(origin, "", 0, &mut seen, &mut refs)?;
    }
    Ok(refs)
}

/// Deepest directory nesting read under `refs/remotes/origin`.
const MAX_ORIGIN_DEPTH: usize = 64;

fn walk_loose(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    seen: &mut usize,
    refs: &mut std::collections::BTreeMap<String, String>,
) -> Result<(), FetchError> {
    if depth > MAX_ORIGIN_DEPTH {
        return Err(conflict(&dir.shown, "is nested too deep"));
    }
    let names = dir.names().map_err(|e| not_plain(&dir.shown, &e))?;
    for name in names {
        *seen += 1;
        if *seen > MAX_ORIGIN_ENTRIES {
            return Err(FetchError::new(
                409,
                "too_many_refs",
                format!("refs/remotes/origin holds more than {MAX_ORIGIN_ENTRIES} entries"),
            ));
        }
        let full = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match dir.kind(&name) {
            Ok(Kind::Dir) => {
                let sub = dir
                    .sub(&name)
                    .map_err(|e| not_plain(&format!("{}/{name}", dir.shown), &e))?;
                walk_loose(&sub, &full, depth + 1, seen, refs)?;
            }
            Ok(Kind::Missing) => {}
            Ok(kind) if !name.ends_with(".lock") && full != "HEAD" => {
                let value = if kind == Kind::File {
                    dir.read_small(&name, MAX_LOOSE_REF_BYTES)
                        .ok()
                        .flatten()
                        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                refs.insert(full, value);
            }
            Ok(_) => {}
            Err(e) => return Err(not_plain(&format!("{}/{name}", dir.shown), &e)),
        }
    }
    Ok(())
}

/// `packed` without its `refs/remotes/origin/*` entries (and their `^` peeled lines);
/// `None` when it has none, so it need not be rewritten.
fn without_origin_entries(packed: &str) -> Option<String> {
    let mut kept = String::with_capacity(packed.len());
    let mut dropped = false;
    let mut skipping = false;
    for line in packed.lines() {
        if line.starts_with('^') {
            if !skipping {
                kept.push_str(line);
                kept.push('\n');
            }
            continue;
        }
        skipping = line
            .split_once(' ')
            .is_some_and(|(_, name)| name.starts_with("refs/remotes/origin/"));
        if skipping {
            dropped = true;
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    dropped.then_some(kept)
}

fn lock_busy(what: &str) -> FetchError {
    FetchError::new(
        409,
        "busy",
        format!(
            "{what} exists: a git command in the project is updating refs; try again when it ends"
        ),
    )
}

fn conflict(what: &str, why: &str) -> FetchError {
    FetchError::new(
        409,
        "ref_conflict",
        format!("{what} {why}; Fetch cannot write origin/* over it"),
    )
}

/// A branch's directories under `origin`, opened link-free (made if `make`), and its last
/// name. `None` (only when not making) if a directory on the way is missing.
fn branch_dir(origin: &Dir, branch: &str, make: bool) -> Result<Option<(Dir, String)>, FetchError> {
    let mut parts: Vec<&str> = branch.split('/').collect();
    let last = parts.pop().unwrap_or_default().to_string();
    let mut dir: Option<Dir> = None;
    for part in parts {
        let parent = dir.as_ref().unwrap_or(origin);
        let next = if make {
            parent.sub_or_make(part)?
        } else {
            match parent.sub_if_present(part)? {
                Some(d) => d,
                None => return Ok(None),
            }
        };
        dir = Some(next);
    }
    let dir = match dir {
        Some(d) => d,
        None => origin
            .dup()
            .map_err(|e| FetchError::new(500, "write_failed", e.to_string()))?,
    };
    Ok(Some((dir, last)))
}

/// Sets `refs/remotes/origin/*` to exactly `branches`, or changes nothing.
///
/// 1. **Check, writing nothing:** `packed-refs` and every ref read link-free and size
///    capped; every directory on each branch's way is a real directory (or missing); no
///    `.lock` is held; no branch would land on or under a file that is not a dropped
///    branch (`origin/HEAD` included).
/// 2. **Lock:** each changed branch's `<name>.lock` is made new with its value, through
///    link-free directory handles, then `packed-refs.lock` without origin's entries. Any
///    failure removes the locks made so far: `origin/*` is as it was.
/// 3. **Commit:** the locks are renamed in (loose refs first, `packed-refs` last), then
///    the dropped branches' loose files are removed. Only an I/O error can stop it here,
///    and every branch is then at its old or its new value.
fn write_remote_refs(gd: &Dir, branches: &[(String, String)]) -> Result<RefReport, FetchError> {
    write_remote_refs_with(gd, branches, &mut || {})
}

/// [`write_remote_refs`], calling `after_checks` between steps 1 and 2 (tests change the
/// tree there, as a racing agent would).
fn write_remote_refs_with(
    gd: &Dir,
    branches: &[(String, String)],
    after_checks: &mut dyn FnMut(),
) -> Result<RefReport, FetchError> {
    use std::collections::{BTreeMap, BTreeSet};
    match gd.kind("packed-refs.lock") {
        Ok(Kind::Missing) => {}
        Ok(_) => return Err(lock_busy(".git/packed-refs.lock")),
        Err(e) => return Err(not_plain(".git/packed-refs.lock", &e)),
    }
    let packed = gd
        .read_small("packed-refs", MAX_PACKED_REFS_BYTES)
        .map_err(|e| not_plain(".git/packed-refs", &e))?
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let refs_dir = gd.sub("refs").map_err(|e| not_plain(".git/refs", &e))?;
    let origin = match refs_dir.sub_if_present("remotes")? {
        Some(r) => r.sub_if_present("origin")?,
        None => None,
    };
    let packed_old = packed_origin_refs(packed.as_deref());
    let loose_old = loose_origin_refs(origin.as_ref())?;
    let mut old = packed_old.clone();
    old.extend(loose_old.clone());
    let new: BTreeMap<&str, &str> = branches
        .iter()
        .map(|(b, s)| (b.as_str(), s.as_str()))
        .collect();
    let removed: Vec<String> = old
        .keys()
        .filter(|b| !new.contains_key(b.as_str()))
        .cloned()
        .collect();
    let removed_loose: BTreeSet<&str> = removed
        .iter()
        .map(String::as_str)
        .filter(|b| loose_old.contains_key(*b))
        .collect();
    let new_packed = packed.as_deref().and_then(without_origin_entries);

    // Step 1: what changes, and whether each write can happen.
    let mut updated = Vec::new();
    let mut unchanged = 0;
    // Written in step 2, and the ones that wait for a dropped branch's file to go first.
    let mut now: Vec<(&str, &str)> = Vec::new();
    let mut later: Vec<(&str, &str)> = Vec::new();
    for (branch, sha) in &new {
        let before = old.get(*branch).cloned();
        if before.as_deref() == Some(*sha) {
            unchanged += 1;
        } else {
            updated.push(json!({
                "ref": format!("refs/remotes/origin/{branch}"),
                "old": before,
                "new": sha,
            }));
        }
        // A loose file that already holds the value outlives the packed rewrite.
        if loose_old.get(*branch).map(String::as_str) == Some(*sha) {
            continue;
        }
        let deferred = match &origin {
            Some(origin) => check_branch_path(origin, branch, &removed_loose)?,
            None => false,
        };
        if deferred {
            later.push((branch, sha));
        } else {
            now.push((branch, sha));
        }
    }
    if let Some(origin) = &origin {
        for branch in &removed_loose {
            if let Some((dir, last)) = branch_dir(origin, branch, false)? {
                let lock = format!("{last}.lock");
                if dir.kind(&lock).map_err(|e| not_plain(&dir.shown, &e))? != Kind::Missing {
                    return Err(lock_busy(&format!("{}/{lock}", dir.shown)));
                }
            }
        }
    }

    // Step 2 holds one descriptor per directory it writes in: refused now, before any
    // lock, if the process has not got that many to spare.
    let dirs: BTreeSet<&str> = now
        .iter()
        .flat_map(|(branch, _)| branch.match_indices('/').map(move |(i, _)| &branch[..i]))
        .collect();
    if let Some(room) = spare_descriptors() {
        let need = dirs.len() as u64 + 64;
        if need > room {
            return Err(FetchError::new(
                409,
                "too_many_ref_directories",
                format!(
                    "the branches need {need} open directories and petard-host can open \
                     {room} more; nothing was written (raise the container's open-file limit)"
                ),
            ));
        }
    }

    after_checks();

    // Step 2: every lock, or none. Each directory is opened once, whatever number of
    // branches it holds, so 10,000 branches need no more descriptors than directories.
    let mut cache = DirCache::default();
    let mut locks: Vec<(usize, String)> = Vec::new();
    let mut packed_locked = false;
    let locked = (|| -> Result<(), FetchError> {
        if now.is_empty() && new_packed.is_none() {
            return Ok(());
        }
        let remotes = refs_dir.sub_or_make("remotes")?;
        let origin = remotes.sub_or_make("origin")?;
        for (branch, sha) in &now {
            let (idx, last) = cache.branch_dir(&origin, branch)?;
            let dir = &cache.dirs[idx];
            if dir.kind(&last).map_err(|e| not_plain(&dir.shown, &e))? == Kind::Dir {
                return Err(conflict(&format!("{}/{last}", dir.shown), "is a directory"));
            }
            let lock = format!("{last}.lock");
            match dir.write_new(&lock, format!("{sha}\n").as_bytes()) {
                Ok(()) => locks.push((idx, last)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(lock_busy(&format!("{}/{lock}", dir.shown)))
                }
                Err(e) => {
                    return Err(FetchError::new(
                        500,
                        "write_failed",
                        format!("{}/{lock}: {e}", dir.shown),
                    ))
                }
            }
        }
        if let Some(text) = &new_packed {
            match gd.write_new("packed-refs.lock", text.as_bytes()) {
                Ok(()) => packed_locked = true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(lock_busy(".git/packed-refs.lock"))
                }
                Err(e) => {
                    return Err(FetchError::new(
                        500,
                        "write_failed",
                        format!(".git/packed-refs.lock: {e}"),
                    ))
                }
            }
        }
        Ok(())
    })();
    let release = |locks: &[(usize, String)], packed_locked: bool| {
        for (idx, last) in locks {
            let _ = cache.dirs[*idx].unlink(&format!("{last}.lock"));
        }
        if packed_locked {
            let _ = gd.unlink("packed-refs.lock");
        }
    };
    if let Err(e) = locked {
        release(&locks, packed_locked);
        return Err(e);
    }

    // Step 3: loose refs in, then `packed-refs`, then the dropped branches out.
    for (i, (idx, last)) in locks.iter().enumerate() {
        let dir = &cache.dirs[*idx];
        if let Err(e) = dir.rename(&format!("{last}.lock"), last) {
            release(&locks[i..], packed_locked);
            return Err(FetchError::new(
                500,
                "write_failed",
                format!("{}/{last}: {e}", dir.shown),
            ));
        }
    }
    if packed_locked {
        if let Err(e) = gd.rename("packed-refs.lock", "packed-refs") {
            release(&[], true);
            return Err(FetchError::new(
                500,
                "write_failed",
                format!(".git/packed-refs: {e}"),
            ));
        }
    }
    drop(cache);
    if let Some(origin) = &origin {
        for branch in &removed_loose {
            remove_loose(origin, branch);
        }
    }
    if !later.is_empty() {
        let remotes = refs_dir.sub_or_make("remotes")?;
        let origin = remotes.sub_or_make("origin")?;
        for (branch, sha) in &later {
            let (dir, last) = branch_dir(&origin, branch, true)?
                .ok_or_else(|| FetchError::new(500, "write_failed", "lost a directory"))?;
            let lock = format!("{last}.lock");
            dir.write_new(&lock, format!("{sha}\n").as_bytes())
                .and_then(|()| dir.rename(&lock, &last))
                .map_err(|e| {
                    let _ = dir.unlink(&lock);
                    FetchError::new(500, "write_failed", format!("{}/{last}: {e}", dir.shown))
                })?;
        }
    }
    Ok(RefReport {
        updated,
        removed,
        unchanged,
    })
}

/// How many more descriptors this process may open: its soft open-file limit less those
/// open now. `None` where that cannot be told.
fn spare_descriptors() -> Option<u64> {
    #[cfg(unix)]
    {
        use nix::libc;
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid `rlimit` for the kernel to fill.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0
            || lim.rlim_cur == libc::RLIM_INFINITY
        {
            return None;
        }
        let fds = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        let open = fs::read_dir(fds).ok()?.count() as u64;
        #[allow(clippy::unnecessary_cast)] // `rlim_t` is not 64-bit on every target
        let cur = lim.rlim_cur as u64;
        Some(cur.saturating_sub(open))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Directories under `origin`, each opened once (link-free) and kept by its path.
#[derive(Default)]
struct DirCache {
    dirs: Vec<Dir>,
    by_path: std::collections::HashMap<String, usize>,
}

impl DirCache {
    /// The directory `parents` names under `origin`, made if missing.
    fn dir(&mut self, origin: &Dir, parents: &[&str]) -> Result<usize, FetchError> {
        let key = parents.join("/");
        if let Some(&idx) = self.by_path.get(&key) {
            return Ok(idx);
        }
        let dir = match parents.split_last() {
            None => origin
                .dup()
                .map_err(|e| FetchError::new(500, "write_failed", e.to_string()))?,
            Some((last, up)) => {
                let parent = self.dir(origin, up)?;
                self.dirs[parent].sub_or_make(last)?
            }
        };
        self.dirs.push(dir);
        self.by_path.insert(key, self.dirs.len() - 1);
        Ok(self.dirs.len() - 1)
    }

    /// A branch's directory (made if missing) and its last name.
    fn branch_dir(&mut self, origin: &Dir, branch: &str) -> Result<(usize, String), FetchError> {
        let mut parts: Vec<&str> = branch.split('/').collect();
        let last = parts.pop().unwrap_or_default().to_string();
        Ok((self.dir(origin, &parts)?, last))
    }
}

/// Step 1 for one branch: `Ok(true)` when it must wait for a dropped branch's file (a
/// directory/file swap, `a` to `a/b` or back), `Ok(false)` when it can be locked now.
fn check_branch_path(
    origin: &Dir,
    branch: &str,
    removed_loose: &std::collections::BTreeSet<&str>,
) -> Result<bool, FetchError> {
    let parts: Vec<&str> = branch.split('/').collect();
    let (last, parents) = parts.split_last().unwrap_or((&"", &[]));
    let mut dir: Option<Dir> = None;
    let mut prefix = String::new();
    for part in parents {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        let parent = dir.as_ref().unwrap_or(origin);
        let what = format!("{}/{part}", parent.shown);
        match parent.kind(part).map_err(|e| not_plain(&what, &e))? {
            Kind::Missing => return Ok(false),
            Kind::Dir => dir = Some(parent.sub(part).map_err(|e| not_plain(&what, &e))?),
            _ if removed_loose.contains(prefix.as_str()) => return Ok(true),
            _ => return Err(conflict(&what, "is not a directory")),
        }
    }
    let dir = dir.as_ref().unwrap_or(origin);
    let what = format!("{}/{last}", dir.shown);
    let lock = format!("{last}.lock");
    if dir.kind(&lock).map_err(|e| not_plain(&what, &e))? != Kind::Missing {
        return Err(lock_busy(&format!("{}/{lock}", dir.shown)));
    }
    match dir.kind(last).map_err(|e| not_plain(&what, &e))? {
        Kind::Dir => {
            // Fine only when every ref under it is a dropped branch.
            let under = format!("{branch}/");
            if removed_loose.iter().any(|b| b.starts_with(&under)) {
                Ok(true)
            } else {
                Err(conflict(&what, "is a directory"))
            }
        }
        _ => Ok(false),
    }
}

/// Removes a dropped branch's loose file (or link), then the directories it leaves empty,
/// up to `origin`. A link or a missing directory on the way leaves it be.
fn remove_loose(origin: &Dir, branch: &str) {
    let mut parts: Vec<&str> = branch.split('/').collect();
    let Some(last) = parts.pop() else {
        return;
    };
    let mut chain: Vec<Dir> = Vec::new();
    for part in &parts {
        let parent = chain.last().unwrap_or(origin);
        match parent.sub(part) {
            Ok(d) => chain.push(d),
            Err(_) => return,
        }
    }
    let leaf = chain.last().unwrap_or(origin);
    if !matches!(leaf.kind(last), Ok(Kind::File | Kind::Other)) {
        return;
    }
    let _ = leaf.unlink(last);
    for i in (0..parts.len()).rev() {
        let parent = if i == 0 { origin } else { &chain[i - 1] };
        if parent.rmdir(parts[i]).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_is_the_projects_fetch_only() {
        assert_eq!(
            route_fetch("POST", "/projects/p1/fetch").as_deref(),
            Some("p1")
        );
        assert_eq!(
            route_fetch("POST", "/api/projects/p1/fetch").as_deref(),
            Some("p1")
        );
        assert_eq!(route_fetch("GET", "/projects/p1/fetch"), None);
        assert_eq!(route_fetch("POST", "/projects//fetch"), None);
        assert_eq!(route_fetch("POST", "/projects/a/b/fetch"), None);
        assert_eq!(route_fetch("POST", "/projects/p1/fetched"), None);
    }

    #[test]
    fn branch_names_stay_under_origin() {
        for good in ["main", "feature/x", "release-1.2", "a/b/c"] {
            assert!(branch_ok(good), "{good}");
        }
        for bad in [
            "",
            "HEAD",
            "../config",
            "a/../b",
            "a//b",
            ".hidden",
            "a/.b",
            "x.lock",
            "a b",
            "a\\b",
            "a:b",
            "a\nb",
            "/a",
            "a/",
            "x@{1}",
        ] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn scheme_and_host_ignore_user_info_and_path() {
        assert_eq!(
            scheme_and_host("https://github.com/o/r"),
            Some(("https", "github.com"))
        );
        assert_eq!(
            scheme_and_host("http://127.0.0.1:8080/r.git"),
            Some(("http", "127.0.0.1:8080"))
        );
        assert_eq!(scheme_and_host("/abs/path"), None);
    }
}

/// #1031: the person's Fetch against a local smart-HTTP server (`git http-backend`) that
/// wants the read token, as GitHub does.
#[cfg(all(test, unix))]
mod fetch_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    /// Each request: its first line and its Authorization header.
    type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

    fn have_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn scratch(label: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("petard-fetch-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn basic(user: &str, token: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let raw = format!("{user}:{token}").into_bytes();
        let mut out = String::new();
        for chunk in raw.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        format!("Basic {out}")
    }

    enum Mode {
        /// Serve `root` over smart HTTP; with `Some`, only to that Authorization.
        Serve(PathBuf, Option<String>),
        /// Answer every request with a redirect to this base URL.
        Redirect(String),
        /// Ask for this Authorization, then answer with a ref advertisement that never
        /// ends: a byte every 200 ms for a minute.
        Stall(String),
        /// Serve `root` with no credential, each request 400 ms late.
        Slow(PathBuf),
    }

    fn server(mode: Mode) -> (u16, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::default();
        let log = Arc::clone(&seen);
        let mode = Arc::new(mode);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(c) = conn else { continue };
                let log = Arc::clone(&log);
                let mode = Arc::clone(&mode);
                std::thread::spawn(move || serve_one(c, &mode, &log));
            }
        });
        (port, seen)
    }

    fn serve_one(mut c: std::net::TcpStream, mode: &Mode, log: &Seen) {
        let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            match c.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let first = lines.next().unwrap_or("").to_string();
        let mut headers = std::collections::HashMap::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let auth = headers.get("authorization").cloned();
        log.lock().unwrap().push((first.clone(), auth.clone()));
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = buf[head_end..].to_vec();
        while body.len() < len {
            match c.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        let mut parts = first.split(' ');
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let (root, want) = match mode {
            Mode::Stall(want) => {
                if auth.as_ref() != Some(want) {
                    let _ = c.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\n\
                          Content-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let _ = c.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: \
                      application/x-git-upload-pack-advertisement\r\n\
                      Cache-Control: no-cache\r\nConnection: close\r\n\r\nfff0",
                );
                for _ in 0..300 {
                    std::thread::sleep(Duration::from_millis(200));
                    if c.write_all(b"a").is_err() {
                        return;
                    }
                }
                return;
            }
            Mode::Redirect(to) => {
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}{target}\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
                return;
            }
            Mode::Serve(root, want) => (root, want.as_ref()),
            Mode::Slow(root) => {
                std::thread::sleep(Duration::from_millis(400));
                (root, None)
            }
        };
        if want.is_some() && auth.as_ref() != want {
            let _ = c.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let mut cmd = std::process::Command::new("git");
        cmd.arg("http-backend")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", &method)
            .env("REMOTE_ADDR", "127.0.0.1")
            .env("CONTENT_LENGTH", len.to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (h, var) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "GIT_PROTOCOL"),
        ] {
            if let Some(v) = headers.get(h) {
                cmd.env(var, v);
            }
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let feed = std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
        });
        let out = child.wait_with_output().unwrap();
        let _ = feed.join();
        let raw = out.stdout;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| (i, 4))
            .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
        let (cgi_head, cgi_body) = match split {
            Some((i, n)) => (
                String::from_utf8_lossy(&raw[..i]).to_string(),
                &raw[i + n..],
            ),
            None => (String::new(), &raw[..]),
        };
        let mut status = "200 OK".to_string();
        let mut out_head = String::new();
        for l in cgi_head.lines() {
            if let Some(s) = l.strip_prefix("Status:") {
                status = s.trim().to_string();
            } else if !l.trim().is_empty() {
                out_head.push_str(l.trim());
                out_head.push_str("\r\n");
            }
        }
        let _ = c.write_all(
            format!(
                "HTTP/1.1 {status}\r\n{out_head}Content-Length: {}\r\nConnection: close\r\n\r\n",
                cgi_body.len()
            )
            .as_bytes(),
        );
        let _ = c.write_all(cgi_body);
    }

    struct Fixture {
        base: PathBuf,
        /// The served bare repository (`<base>/srv/r.git`).
        remote: PathBuf,
        /// The person's project, cloned from `remote` before it moved on.
        project: PathBuf,
        token: String,
    }

    /// A remote with `main`, `feature/x` and `old`; a project cloned from it; then the
    /// remote moves `main`, adds `feature/y` and drops `old`.
    fn fixture(label: &str) -> Fixture {
        let base = scratch(label);
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("a.txt"), "one\n").unwrap();
        git(&work, &["add", "a.txt"]);
        git(&work, &["commit", "-q", "-m", "one"]);
        git(&work, &["branch", "feature/x"]);
        git(&work, &["branch", "old"]);
        let srv = base.join("srv");
        fs::create_dir_all(&srv).unwrap();
        let remote = srv.join("r.git");
        git(
            &base,
            &[
                "clone",
                "-q",
                "--bare",
                &work.to_string_lossy(),
                &remote.to_string_lossy(),
            ],
        );
        let project = base.join("project");
        git(
            &base,
            &[
                "clone",
                "-q",
                &remote.to_string_lossy(),
                &project.to_string_lossy(),
            ],
        );
        // The remote moves on.
        fs::write(work.join("a.txt"), "two\n").unwrap();
        git(&work, &["commit", "-q", "-am", "two"]);
        git(&work, &["branch", "feature/y"]);
        git(&work, &["remote", "add", "r", &remote.to_string_lossy()]);
        git(&work, &["push", "-q", "-f", "r", "main", "feature/y"]);
        git(&work, &["push", "-q", "r", "--delete", "old"]);
        Fixture {
            base,
            remote,
            project,
            // One per test: the tests run at once, and each checks that its own token is
            // on no disk once its Fetch ends.
            token: format!(
                "github_pat_{}{}{}",
                "11FETCH0",
                label.to_ascii_uppercase().replace('-', ""),
                "k".repeat(60)
            ),
        }
    }

    fn auth(token: &str) -> CloneAuth {
        CloneAuth {
            username: "x-access-token".into(),
            token: token.to_string(),
        }
    }

    fn remote_heads(remote: &Path) -> Vec<String> {
        git(
            remote,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname:lstrip=2)",
                "refs/heads/",
            ],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn origin_refs(project: &Path) -> Vec<String> {
        git(
            project,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname:lstrip=3)",
                "refs/remotes/origin/",
            ],
        )
        .lines()
        .filter(|l| !l.ends_with(" HEAD"))
        .map(str::to_string)
        .collect()
    }

    /// What a Fetch must not change: HEAD, local branches, tags, the index and the files.
    fn untouched(project: &Path) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            fs::read_to_string(project.join(".git/HEAD")).unwrap(),
            git(project, &["for-each-ref", "refs/heads/", "refs/tags/"]),
            git(project, &["status", "--porcelain", "--untracked-files=all"]),
            fs::read_to_string(project.join("a.txt")).unwrap(),
            git(project, &["ls-files", "-s"]),
        )
    }

    /// Files under `dir` that hold `needle` (links not followed).
    fn files_with(dir: &Path, needle: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    Ok(t) if t.is_file() => {
                        if fs::read(e.path())
                            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
                        {
                            found.push(e.path().display().to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// Held while a test lowers the process's open-file limit.
    static FD_LIMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A directory opened as the Fetch holds one.
    fn gdir(path: &Path) -> Dir {
        Dir::open(path).unwrap()
    }

    fn heads(remote: &Path) -> Vec<(String, String)> {
        remote_heads(remote)
            .iter()
            .map(|l| {
                let (sha, name) = l.split_once(' ').unwrap();
                (name.to_string(), sha.to_string())
            })
            .collect()
    }

    /// Every file under `.git/refs/remotes`, and `.git/packed-refs`, as bytes (a link as
    /// its target): "origin/* is as it was", checked on disk and not only as git reads it.
    fn ref_files(project: &Path) -> std::collections::BTreeMap<String, String> {
        let git = project.join(".git");
        let mut out = std::collections::BTreeMap::new();
        if let Ok(b) = fs::read(git.join("packed-refs")) {
            out.insert(
                "packed-refs".to_string(),
                String::from_utf8_lossy(&b).to_string(),
            );
        }
        let mut stack = vec![git.join("refs/remotes")];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                let key = p.strip_prefix(&git).unwrap().display().to_string();
                match fs::symlink_metadata(&p) {
                    Ok(m) if m.file_type().is_symlink() => {
                        let to = fs::read_link(&p).unwrap();
                        out.insert(key, format!("-> {}", to.display()));
                    }
                    Ok(m) if m.is_dir() => stack.push(p),
                    Ok(_) => {
                        out.insert(key, fs::read_to_string(&p).unwrap_or_default());
                    }
                    Err(_) => {}
                }
            }
        }
        out
    }

    /// `.lock` files anywhere under `dir`, links not followed.
    fn locks_under(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    _ if e.file_name().to_string_lossy().ends_with(".lock") => {
                        found.push(e.path().display().to_string())
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// The fixture's project with `origin/feature/x` loose (the rest packed) and the
    /// remote's branches, which a Fetch would write.
    fn ref_fixture(label: &str) -> (Fixture, Vec<(String, String)>) {
        let f = fixture(label);
        git(&f.project, &["pack-refs", "--all"]);
        let x = git(&f.project, &["rev-parse", "origin/feature/x"]);
        let loose = f.project.join(".git/refs/remotes/origin/feature");
        fs::create_dir_all(&loose).unwrap();
        fs::write(loose.join("x"), &x).unwrap();
        assert!(f
            .project
            .join(".git/refs/remotes/origin/feature/x")
            .is_file());
        let branches = heads(&f.remote);
        (f, branches)
    }

    /// A branch named `HEAD/x` (under git's `origin/HEAD`) is refused,
    /// by the fetch and by the ref writer, and `origin/*` is as it was.
    #[tokio::test]
    async fn a_head_branch_is_refused_and_origin_is_unchanged() {
        if !have_git() {
            return;
        }
        assert!(!branch_ok("HEAD/x") && !branch_ok("HEAD"));
        assert!(branch_ok("x/HEAD") && branch_ok("HEADS/x"));
        let (f, mut branches) = ref_fixture("head");
        let main = git(&f.remote, &["rev-parse", "main"]);
        git(&f.remote, &["update-ref", "refs/heads/HEAD/x", main.trim()]);
        assert!(f.project.join(".git/refs/remotes/origin/HEAD").is_file());
        let before = ref_files(&f.project);
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let err = fetch(&url, None, &f.project, Limits::default())
            .await
            .expect_err("HEAD/x is refused");
        assert_eq!((err.status, err.reason), (502, "fetch_failed"), "{err:?}");
        assert_eq!(ref_files(&f.project), before);
        // The writer refuses it too, before writing anything.
        branches.push(("HEAD/x".into(), main.trim().to_string()));
        let err = write_remote_refs(&gdir(&f.project.join(".git")), &branches)
            .err()
            .expect("HEAD/x lands under origin/HEAD");
        assert_eq!((err.status, err.reason), (409, "ref_conflict"), "{err:?}");
        assert_eq!(ref_files(&f.project), before);
        assert_eq!(locks_under(&f.project.join(".git")), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A held `.lock` (before the checks, or taken between the checks and
    /// the writes) fails the Fetch with `origin/*` as it was and the other locks released.
    #[tokio::test]
    async fn a_held_lock_leaves_origin_unchanged() {
        if !have_git() {
            return;
        }
        let (f, branches) = ref_fixture("lock");
        let git_dir = f.project.join(".git");
        let held = git_dir.join("refs/remotes/origin/main.lock");
        fs::write(&held, "someone else's\n").unwrap();
        let before = ref_files(&f.project);
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let err = fetch(&url, None, &f.project, Limits::default())
            .await
            .expect_err("main.lock is held");
        assert_eq!((err.status, err.reason), (409, "busy"), "{err:?}");
        assert_eq!(ref_files(&f.project), before);
        assert_eq!(fs::read_to_string(&held).unwrap(), "someone else's\n");
        fs::remove_file(&held).unwrap();

        // Taken after the checks: `feature/y` (sorted first; `feature/x` is unchanged and
        // loose) was locked by then, and is released.
        let before = ref_files(&f.project);
        let err = write_remote_refs_with(&gdir(&git_dir), &branches, &mut || {
            fs::write(&held, "late\n").unwrap();
        })
        .err()
        .expect("main.lock taken late");
        assert_eq!((err.status, err.reason), (409, "busy"), "{err:?}");
        assert_eq!(
            locks_under(&git_dir),
            vec![held.display().to_string()],
            "only the other process's lock is left"
        );
        fs::remove_file(&held).unwrap();
        assert_eq!(ref_files(&f.project), before);

        // `packed-refs.lock` taken late: every ref lock is released.
        let err = write_remote_refs_with(&gdir(&git_dir), &branches, &mut || {
            fs::write(git_dir.join("packed-refs.lock"), "late\n").unwrap();
        })
        .err()
        .expect("packed-refs.lock taken late");
        assert_eq!((err.status, err.reason), (409, "busy"), "{err:?}");
        assert_eq!(ref_files(&f.project), before);
        fs::remove_file(git_dir.join("packed-refs.lock")).unwrap();

        // With nothing held, the same write goes through.
        // (Read from the files: the project has not got the new objects, so git would skip
        // those refs.)
        write_remote_refs(&gdir(&git_dir), &branches).unwrap_or_else(|e| panic!("{e:?}"));
        for (branch, sha) in &branches {
            assert_eq!(
                fs::read_to_string(git_dir.join("refs/remotes/origin").join(branch)).unwrap(),
                format!("{sha}\n"),
                "{branch}"
            );
        }
        let packed = fs::read_to_string(git_dir.join("packed-refs")).unwrap();
        assert!(!packed.contains("refs/remotes/origin/"), "{packed}");
        assert!(!git_dir.join("refs/remotes/origin/old").exists());
        assert_eq!(locks_under(&git_dir), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A directory swapped for a link between the checks and the writes
    /// is not written through; the locks already taken are released and `origin/*` (and
    /// the link's target) are as they were.
    #[tokio::test]
    async fn a_link_swapped_in_mid_write_is_not_written_through() {
        if !have_git() {
            return;
        }
        let (f, mut branches) = ref_fixture("swap");
        let git_dir = f.project.join(".git");
        let origin = git_dir.join("refs/remotes/origin");
        // A loose `zz/w`, sorted after the others, so two locks are taken before it.
        let main = git(&f.project, &["rev-parse", "origin/main"]);
        git(
            &f.project,
            &["update-ref", "refs/remotes/origin/zz/w", main.trim()],
        );
        let new_main = git(&f.remote, &["rev-parse", "main"]);
        branches.push(("zz/w".into(), new_main.trim().to_string()));
        let elsewhere = f.base.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let mut after_swap = None;
        let err = write_remote_refs_with(&gdir(&git_dir), &branches, &mut || {
            fs::rename(origin.join("zz"), elsewhere.join("zz")).unwrap();
            std::os::unix::fs::symlink(elsewhere.join("zz"), origin.join("zz")).unwrap();
            after_swap = Some(ref_files(&f.project));
        })
        .err()
        .expect("the link is refused");
        assert_eq!(
            (err.status, err.reason),
            (409, "not_a_plain_repository"),
            "{err:?}"
        );
        assert_eq!(Some(ref_files(&f.project)), after_swap);
        assert_eq!(
            fs::read_to_string(elsewhere.join("zz/w")).unwrap(),
            main,
            "nothing written through the link"
        );
        assert_eq!(
            fs::read_dir(elsewhere.join("zz")).unwrap().count(),
            1,
            "no lock left there"
        );
        assert_eq!(locks_under(&git_dir), Vec::<String>::new());

        // `origin` itself swapped for a link.
        fs::remove_file(origin.join("zz")).unwrap();
        fs::rename(elsewhere.join("zz"), origin.join("zz")).unwrap();
        let mut after_swap = None;
        let err = write_remote_refs_with(&gdir(&git_dir), &branches, &mut || {
            fs::rename(&origin, elsewhere.join("origin")).unwrap();
            std::os::unix::fs::symlink(elsewhere.join("origin"), &origin).unwrap();
            after_swap = Some(ref_files(&f.project));
        })
        .err()
        .expect("the link is refused");
        assert_eq!(
            (err.status, err.reason),
            (409, "not_a_plain_repository"),
            "{err:?}"
        );
        assert_eq!(Some(ref_files(&f.project)), after_swap);
        assert_eq!(locks_under(&elsewhere), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A remote branch moving from `a` to `a/b` (and back) is written: the dropped branch's
    /// file goes first.
    #[tokio::test]
    async fn a_branch_becoming_a_directory_is_written() {
        if !have_git() {
            return;
        }
        let (f, _) = ref_fixture("df");
        let git_dir = f.project.join(".git");
        let sha = git(&f.project, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        git(&f.project, &["update-ref", "refs/remotes/origin/a", &sha]);
        let to_dir = vec![
            ("a/b".to_string(), sha.clone()),
            ("main".to_string(), sha.clone()),
        ];
        let out = write_remote_refs(&gdir(&git_dir), &to_dir).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(out.removed.contains(&"a".to_string()));
        assert_eq!(
            fs::read_to_string(git_dir.join("refs/remotes/origin/a/b")).unwrap(),
            format!("{sha}\n")
        );
        let back = vec![
            ("a".to_string(), sha.clone()),
            ("main".to_string(), sha.clone()),
        ];
        write_remote_refs(&gdir(&git_dir), &back).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            fs::read_to_string(git_dir.join("refs/remotes/origin/a")).unwrap(),
            format!("{sha}\n")
        );
        assert_eq!(locks_under(&git_dir), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A FIFO or link planted as `.git/config` or `.git/packed-refs` is
    /// refused at once, never read through or waited on.
    #[tokio::test]
    async fn a_fifo_or_link_for_config_or_packed_refs_is_refused() {
        if !have_git() {
            return;
        }
        let (f, branches) = ref_fixture("fifo");
        let git_dir = f.project.join(".git");
        let fifo = |p: &Path| {
            let st = std::process::Command::new("mkfifo")
                .arg(p)
                .status()
                .unwrap();
            assert!(st.success());
        };
        let started = std::time::Instant::now();
        let config = fs::read(git_dir.join("config")).unwrap();
        fs::remove_file(git_dir.join("config")).unwrap();
        fifo(&git_dir.join("config"));
        let err = check_project(&gdir(&f.project))
            .err()
            .expect("a FIFO config");
        assert_eq!(err.reason, "not_a_plain_repository", "{err:?}");
        fs::remove_file(git_dir.join("config")).unwrap();
        fs::write(f.base.join("cfg"), &config).unwrap();
        std::os::unix::fs::symlink(f.base.join("cfg"), git_dir.join("config")).unwrap();
        let err = check_project(&gdir(&f.project))
            .err()
            .expect("a linked config");
        assert_eq!(err.reason, "not_a_plain_repository", "{err:?}");
        fs::remove_file(git_dir.join("config")).unwrap();
        fs::write(git_dir.join("config"), &config).unwrap();

        let before = ref_files(&f.project);
        let packed = git_dir.join("packed-refs");
        fs::rename(&packed, f.base.join("packed")).unwrap();
        fifo(&packed);
        let err = write_remote_refs(&gdir(&git_dir), &branches)
            .err()
            .expect("a FIFO packed-refs");
        assert_eq!(err.reason, "not_a_plain_repository", "{err:?}");
        fs::remove_file(&packed).unwrap();
        std::os::unix::fs::symlink(f.base.join("packed"), &packed).unwrap();
        let err = write_remote_refs(&gdir(&git_dir), &branches)
            .err()
            .expect("a linked packed-refs");
        assert_eq!(err.reason, "not_a_plain_repository", "{err:?}");
        fs::remove_file(&packed).unwrap();
        fs::rename(f.base.join("packed"), &packed).unwrap();
        assert_eq!(ref_files(&f.project), before);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "nothing blocked"
        );
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A remote with more branches than the cap is refused with nothing
    /// written.
    #[tokio::test]
    async fn too_many_branches_are_refused() {
        if !have_git() {
            return;
        }
        let f = fixture("refcap");
        let before = ref_files(&f.project);
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let limits = Limits {
            max_refs: 2,
            ..Limits::default()
        };
        let err = fetch(&url, None, &f.project, limits)
            .await
            .expect_err("three branches, a cap of two");
        assert_eq!((err.status, err.reason), (409, "too_many_refs"), "{err:?}");
        assert_eq!(ref_files(&f.project), before);
        let _ = fs::remove_dir_all(&f.base);
    }

    /// 9,990 branches are written with the soft open-file limit at
    /// 1024 (one descriptor per directory, not per ref).
    #[tokio::test]
    async fn ten_thousand_branches_are_written_under_a_1024_file_limit() {
        if !have_git() {
            return;
        }
        let (f, _) = ref_fixture("many");
        let git_dir = f.project.join(".git");
        let sha = git(&f.project, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        let mut branches: Vec<(String, String)> = (0..8_999)
            .map(|i| (format!("b{i:05}"), sha.clone()))
            .collect();
        branches.push(("main".into(), sha.clone()));
        branches.extend((0..990).map(|i| (format!("d{}/b{i:04}", i % 10), sha.clone())));
        use nix::libc;
        // One test at a time changes the process's limit.
        let _one = FD_LIMIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid `rlimit` structs for this process's own limit.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
            let low = libc::rlimit {
                rlim_cur: lim.rlim_cur.min(1024),
                rlim_max: lim.rlim_max,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &low), 0);
        }
        let out = write_remote_refs(&gdir(&git_dir), &branches);
        // SAFETY: as above.
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out.updated.len() + out.unchanged, 9_990);
        for (branch, _) in branches.iter().step_by(997) {
            assert_eq!(
                fs::read_to_string(git_dir.join("refs/remotes/origin").join(branch)).unwrap(),
                format!("{sha}\n"),
                "{branch}"
            );
        }
        let n = git(
            &f.project,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/remotes/origin/",
            ],
        )
        .lines()
        .filter(|l| *l != "refs/remotes/origin/HEAD")
        .count();
        assert_eq!(n, 9_990);
        assert_eq!(locks_under(&git_dir), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// The Fetch writes only into `workspace/projects/<id>`; a
    /// `meta.json` naming another project or a folder outside the workspace, or a
    /// project folder swapped for a link, is refused with nothing written.
    #[tokio::test]
    async fn the_project_root_is_derived_not_taken_from_meta() {
        if !have_git() {
            return;
        }
        let a = fixture("roota");
        let b = fixture("rootb");
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let workspace = a.base.join("ws");
        let dir_a = workspace.join("projects").join("p-a");
        let dir_b = workspace.join("projects").join("p-b");
        fs::create_dir_all(dir_a.parent().unwrap()).unwrap();
        fs::rename(&a.project, &dir_a).unwrap();
        fs::rename(&b.project, &dir_b).unwrap();
        let outside = b.base.join("outside");
        git(
            &b.base,
            &[
                "clone",
                "-q",
                &b.remote.to_string_lossy(),
                &outside.to_string_lossy(),
            ],
        );
        state.lock().await.workspace = workspace.clone();
        let url = "https://petard-probe.invalid/o/r";
        state
            .lock()
            .await
            .fetch_origins
            .insert("p-a".into(), url.into());
        let meta = |path: &Path| crate::project_store::ProjectMeta {
            id: "p-a".into(),
            name: "a".into(),
            kind: "github".into(),
            toolchain: "none".into(),
            source_display: Some(url.into()),
            git_branch: None,
            workspace_path: path.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
            last_closed_at_ms: None,
        };
        let body = r#"{"url":"https://petard-probe.invalid/o/r"}"#;
        let send =
            || crate::human_routes_tests::send_signed(&state, "POST", "/projects/p-a/fetch", body);
        let before_b = ref_files(&dir_b);
        let before_out = ref_files(&outside);
        for elsewhere in [&dir_b, &outside] {
            crate::project_store::save_project_meta(&dir_a, &meta(elsewhere)).unwrap();
            let (code, v) = send().await;
            assert_eq!(
                (code, v["reason"].as_str()),
                (409, Some("workspace_mismatch")),
                "{v}"
            );
        }
        assert_eq!(ref_files(&dir_b), before_b);
        assert_eq!(ref_files(&outside), before_out);
        // The project folder itself swapped for a link to the outside clone.
        crate::project_store::save_project_meta(&dir_a, &meta(&dir_a)).unwrap();
        let moved = a.base.join("moved-a");
        fs::rename(&dir_a, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &dir_a).unwrap();
        let (code, v) = send().await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (409, Some("not_a_plain_repository")),
            "{v}"
        );
        fs::remove_file(&dir_a).unwrap();
        fs::rename(&moved, &dir_a).unwrap();
        // Its own folder: the fetch runs (and fails on the `.invalid` host).
        let (code, v) = send().await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (502, Some("fetch_failed")),
            "{v}"
        );
        let _ = fs::remove_dir_all(&a.base);
        let _ = fs::remove_dir_all(&b.base);
    }

    /// The project folder swapped for a link to another
    /// repository after git has started. The Fetch writes only through the folder it
    /// opened, so the real project is updated and the other repository is byte-identical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_project_folder_swapped_mid_fetch_is_not_written_through() {
        if !have_git() {
            return;
        }
        let a = fixture("swapa");
        let victim = fixture("swapv");
        let workspace = a.base.join("ws");
        let dir_a = workspace.join("projects").join("p-a");
        fs::create_dir_all(dir_a.parent().unwrap()).unwrap();
        fs::rename(&a.project, &dir_a).unwrap();
        let packs = |p: &Path| {
            let mut v: Vec<String> = fs::read_dir(p.join(".git/objects/pack"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            v.sort();
            v
        };
        let victim_refs = ref_files(&victim.project);
        let victim_packs = packs(&victim.project);
        let (port, seen) = server(Mode::Slow(a.base.join("srv")));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let held = open_project(&workspace, "p-a").unwrap_or_else(|e| panic!("{e:?}"));
        let run =
            tokio::spawn(async move { fetch_project(&url, None, &held, Limits::default()).await });
        // Swap as soon as git's first request reaches the remote.
        let started = std::time::Instant::now();
        while seen.lock().unwrap().is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "git never asked"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let moved = a.base.join("moved-a");
        fs::rename(&dir_a, &moved).unwrap();
        std::os::unix::fs::symlink(&victim.project, &dir_a).unwrap();
        assert!(!run.is_finished(), "the swap came after the fetch ended");
        let out = run.await.unwrap();
        assert_eq!(ref_files(&victim.project), victim_refs, "{out:?}");
        assert_eq!(packs(&victim.project), victim_packs, "{out:?}");
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(
            origin_refs(&moved),
            remote_heads(&a.remote),
            "the real project"
        );
        let _ = fs::remove_dir_all(&a.base);
        let _ = fs::remove_dir_all(&victim.base);
    }

    /// With too few descriptors to spare for the directories the
    /// branches need, the write is refused before any lock, with nothing written.
    #[tokio::test]
    async fn too_many_ref_directories_for_the_file_limit_are_refused_cleanly() {
        if !have_git() {
            return;
        }
        let (f, _) = ref_fixture("fdcap");
        let git_dir = f.project.join(".git");
        let sha = git(&f.project, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        let branches: Vec<(String, String)> = (0..3_000)
            .map(|i| (format!("d{i:04}/x"), sha.clone()))
            .collect();
        let before = ref_files(&f.project);
        let held = gdir(&git_dir);
        use nix::libc;
        // One test at a time changes the process's limit.
        let _one = FD_LIMIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid `rlimit` structs for this process's own limit.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
            let low = libc::rlimit {
                rlim_cur: lim.rlim_cur.min(1024),
                rlim_max: lim.rlim_max,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &low), 0);
        }
        let out = write_remote_refs(&held, &branches);
        // SAFETY: as above.
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
        let err = out.err().expect("3,000 directories under a limit of 1024");
        assert_eq!(
            (err.status, err.reason),
            (409, "too_many_ref_directories"),
            "{err:?}"
        );
        assert_eq!(ref_files(&f.project), before);
        assert_eq!(locks_under(&git_dir), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// Processes whose command line names `needle`.
    fn processes_with(needle: &str) -> Vec<String> {
        if !cfg!(target_os = "linux") {
            let out = std::process::Command::new("ps")
                .args(["-axww", "-o", "pid=,command="])
                .output()
                .expect("ps");
            return String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.contains(needle) && !l.contains("ps -axww"))
                .map(|l| l.trim().to_string())
                .collect();
        }
        let mut found = Vec::new();
        for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(raw) = fs::read(e.path().join("cmdline")) {
                let cmd = String::from_utf8_lossy(&raw).replace('\0', " ");
                if cmd.contains(needle) {
                    found.push(format!("{name}: {cmd}"));
                }
            }
        }
        found
    }

    /// A remote that stalls is stopped at the time cap, with git's
    /// remote helper, and the credential directory is gone when the Fetch answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_remote_is_stopped_with_its_helper_and_credential() {
        if !have_git() {
            return;
        }
        let f = fixture("stall");
        let token = format!("github_pat_{}{}", "11STALL0", "q".repeat(60));
        let before = ref_files(&f.project);
        let (port, seen) = server(Mode::Stall(basic("x-access-token", &token)));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let needle = format!("127.0.0.1:{port}");
        let limits = Limits {
            timeout: Duration::from_secs(5),
            ..Limits::default()
        };
        let started = std::time::Instant::now();
        let project = f.project.clone();
        let auth_for = auth(&token);
        let run = tokio::spawn(async move { fetch(&url, Some(&auth_for), &project, limits).await });
        // While it stalls: the credential directory holding this token.
        let prefix = format!("petard-cred-{}-", std::process::id());
        let mut cred_dirs: Vec<PathBuf> = Vec::new();
        let mut helper_seen = false;
        while !run.is_finished() && started.elapsed() < Duration::from_secs(20) {
            for e in fs::read_dir(std::env::temp_dir())
                .into_iter()
                .flatten()
                .flatten()
            {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(&prefix)
                    && !cred_dirs.contains(&e.path())
                    && !files_with(&e.path(), &token).is_empty()
                {
                    cred_dirs.push(e.path());
                }
            }
            helper_seen |= !processes_with(&needle).is_empty();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let err = run.await.unwrap().expect_err("the remote stalls");
        let took = started.elapsed();
        assert_eq!((err.status, err.reason), (504, "timed_out"), "{err:?}");
        assert!(
            took < Duration::from_millis(7500),
            "answered after {took:?}, the cap is 5 s"
        );
        assert!(
            seen.lock().unwrap().iter().any(|(_, a)| a.is_some()),
            "the stalled request was the credentialed one"
        );
        assert!(helper_seen, "git's remote helper ran");
        assert!(!cred_dirs.is_empty(), "the credential directory was seen");
        for d in &cred_dirs {
            assert!(!d.exists(), "{} outlived the Fetch", d.display());
        }
        // Killed with its group: nothing that talks to the remote is left.
        let mut left = processes_with(&needle);
        for _ in 0..20 {
            if left.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            left = processes_with(&needle);
        }
        assert_eq!(
            left,
            Vec::<String>::new(),
            "git processes outlived the Fetch"
        );
        assert_eq!(ref_files(&f.project), before);
        let _ = fs::remove_dir_all(&f.base);
    }

    #[tokio::test]
    async fn the_fetched_refs_match_the_remote_and_nothing_else_moves() {
        if !have_git() {
            return;
        }
        let f = fixture("match");
        // Packed refs too: the dropped `old` must leave `packed-refs`.
        git(&f.project, &["pack-refs", "--all"]);
        let before = untouched(&f.project);
        let (port, seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let out = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        assert_eq!(out["removed"], json!(["old"]), "{out}");
        assert_eq!(
            untouched(&f.project),
            before,
            "HEAD, branches, index or files moved"
        );
        // The new objects are there and the repository is sound.
        git(
            &f.project,
            &["fsck", "--no-progress", "--connectivity-only"],
        );
        assert_eq!(git(&f.project, &["show", "origin/main:a.txt"]), "two\n");
        // The token went to the remote, and nowhere in the project or temp dir.
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, a)| a.as_deref() == Some(basic("x-access-token", &f.token).as_str())));
        assert_eq!(files_with(&f.project, &f.token), Vec::<String>::new());
        let tmp_hits: Vec<String> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("petard-cred-") || n.starts_with("petard-git-home-")
            })
            .flat_map(|e| files_with(&e.path(), &f.token))
            .collect();
        assert_eq!(tmp_hits, Vec::<String>::new(), "the token stayed on disk");
        // A second Fetch with nothing new changes nothing.
        let again = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(again["updated"], json!([]), "{again}");
        assert_eq!(again["removed"], json!([]), "{again}");
        let _ = fs::remove_dir_all(&f.base);
    }

    /// The agent's config in the project's `.git`, in `/tmp` and in `TMPDIR` changes
    /// nothing: no rewrite to its server, no helper, fsmonitor or hook of its runs.
    #[tokio::test]
    async fn an_agent_planted_config_never_affects_the_fetch() {
        if !have_git() {
            return;
        }
        let f = fixture("planted");
        let b = f.base.to_string_lossy().to_string();
        let (port, _seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let (evil_port, evil_seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let ran = f.base.join("ran");
        let r = ran.display();
        script(
            &f.base.join("helper.sh"),
            &format!("echo helper >> {r}; cat >> {r}"),
        );
        script(&f.base.join("fsmon.sh"), &format!("echo fsmonitor >> {r}"));
        let hooks = f.base.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in ["reference-transaction", "post-checkout", "post-merge"] {
            script(&hooks.join(hook), &format!("echo {hook} >> {r}"));
        }
        let planted = format!(
            "[url \"http://127.0.0.1:{evil_port}/\"]\n\tinsteadOf = http://127.0.0.1:{port}/\n\
             [credential]\n\thelper = !{b}/helper.sh\n\
             [core]\n\tfsmonitor = {b}/fsmon.sh\n\thooksPath = {b}/hooks\n\
             [http]\n\tproxy = http://127.0.0.1:{evil_port}\n"
        );
        let mut config = fs::read_to_string(f.project.join(".git/config")).unwrap();
        config.push_str(&planted);
        fs::write(f.project.join(".git/config"), config).unwrap();
        let mut restore = Vec::new();
        for p in [
            PathBuf::from("/tmp/.gitconfig"),
            std::env::temp_dir().join(".gitconfig"),
        ] {
            restore.push((p.clone(), fs::read(&p).ok()));
            fs::write(&p, &planted).unwrap();
        }
        let out = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default()).await;
        for (p, saved) in restore {
            match saved {
                Some(s) => fs::write(&p, s).unwrap(),
                None => {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        assert!(
            evil_seen.lock().unwrap().is_empty(),
            "the planted rewrite or proxy was used: {:?}",
            evil_seen.lock().unwrap()
        );
        assert!(
            !ran.exists(),
            "a planted helper, fsmonitor or hook ran: {}",
            fs::read_to_string(&ran)
                .unwrap_or_default()
                .replace(&f.token, "<TOKEN>")
        );
        let _ = fs::remove_dir_all(&f.base);
    }

    /// After a Fetch, the agent's own `git fetch` in the terminal still has no credential:
    /// the server sees no Authorization from it.
    #[tokio::test]
    async fn the_token_never_enters_the_sandbox() {
        if !have_git() {
            return;
        }
        let f = fixture("sandbox");
        let (port, seen) = server(Mode::Serve(
            f.base.join("srv"),
            Some(basic("x-access-token", &f.token)),
        ));
        let url = format!("http://127.0.0.1:{port}/r.git");
        fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        let with_token = seen.lock().unwrap().len();
        assert!(with_token > 0);
        git(&f.project, &["remote", "set-url", "origin", &url]);
        let out = crate::terminal::run_tool(
            &f.project,
            &json!({ "command": "git fetch origin; env; cat .git/config", "timeout_secs": 30 }),
            None,
        )
        .await
        .unwrap();
        let text = out.to_string();
        assert!(!text.contains(&f.token), "the terminal saw the token");
        let after: Vec<_> = seen.lock().unwrap()[with_token..].to_vec();
        assert!(
            !after.is_empty(),
            "the terminal's fetch reached the server: {text}"
        );
        assert!(
            after.iter().all(|(_, a)| a.is_none()),
            "the terminal's fetch sent a credential: {after:?}"
        );
        assert_eq!(files_with(&f.project, &f.token), Vec::<String>::new());
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A `.git/objects` (or `objects/pack`, `refs/remotes`) that is a link to
    /// somewhere else is refused before anything is fetched or written.
    #[tokio::test]
    async fn a_symlinked_git_objects_is_refused() {
        if !have_git() {
            return;
        }
        for which in [
            "objects",
            "objects/pack",
            "refs/remotes",
            "refs/remotes/origin",
        ] {
            let f = fixture("symlink");
            let elsewhere = f.base.join("elsewhere");
            let git_path = f.project.join(".git").join(which);
            fs::rename(&git_path, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &git_path).unwrap();
            let count = fs::read_dir(&elsewhere).unwrap().count();
            let (port, seen) = server(Mode::Serve(f.base.join("srv"), None));
            let url = format!("http://127.0.0.1:{port}/r.git");
            let err = fetch(&url, None, &f.project, Limits::default())
                .await
                .expect_err(which);
            assert_eq!(
                (err.status, err.reason),
                (409, "not_a_plain_repository"),
                "{which}: {err:?}"
            );
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), count, "{which}");
            assert!(seen.lock().unwrap().is_empty(), "{which}: fetched anyway");
            let _ = fs::remove_dir_all(&f.base);
        }
    }

    /// The agent plants links and configs where the next clean homes will be
    /// made. Each is replaced by a fresh directory; the link targets stay untouched.
    #[tokio::test]
    async fn a_planted_mirror_path_is_not_used() {
        if !have_git() {
            return;
        }
        let f = fixture("mirror");
        let target = f.base.join("agent-dir");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("config"), "[core]\n\tbare = true\n").unwrap();
        let mut planted = Vec::new();
        for n in 1..=300 {
            let p =
                std::env::temp_dir().join(format!("petard-git-home-{}-{n}", std::process::id()));
            if fs::symlink_metadata(&p).is_err() {
                std::os::unix::fs::symlink(&target, &p).unwrap();
                planted.push(p);
            }
        }
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let out = fetch(&url, None, &f.project, Limits::default()).await;
        for p in &planted {
            if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                let _ = fs::remove_file(p);
            }
        }
        let out = out.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(origin_refs(&f.project), remote_heads(&f.remote), "{out}");
        let names: Vec<String> = fs::read_dir(&target)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, ["config"], "the fetch wrote into the agent's dir");
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A remote that serves more than the cap is cut off, and the project
    /// gets no pack and no ref.
    #[tokio::test]
    async fn a_huge_pack_is_cut_off_with_nothing_written() {
        if !have_git() {
            return;
        }
        let f = fixture("huge");
        let work = f.base.join("work");
        let mut noise = Vec::with_capacity(4 << 20);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        while noise.len() < 4 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            noise.extend_from_slice(&x.to_le_bytes());
        }
        fs::write(work.join("big.bin"), noise).unwrap();
        git(&work, &["add", "big.bin"]);
        git(&work, &["commit", "-q", "-m", "big"]);
        git(&work, &["push", "-q", "r", "main"]);
        let packs = |p: &Path| fs::read_dir(p.join(".git/objects/pack")).unwrap().count();
        let packs_before = packs(&f.project);
        let refs_before = origin_refs(&f.project);
        let (port, _seen) = server(Mode::Serve(f.base.join("srv"), None));
        let url = format!("http://127.0.0.1:{port}/r.git");
        let limits = Limits {
            max_bytes: 1 << 20,
            timeout: Duration::from_secs(120),
            ..Limits::default()
        };
        let err = fetch(&url, None, &f.project, limits)
            .await
            .expect_err("over the cap");
        assert_eq!((err.status, err.reason), (413, "too_large"), "{err:?}");
        assert_eq!(packs(&f.project), packs_before);
        assert_eq!(origin_refs(&f.project), refs_before);
        let _ = fs::remove_dir_all(&f.base);
    }

    /// A remote that redirects elsewhere is not followed, so the token never
    /// reaches the other server, and nothing is written.
    #[tokio::test]
    async fn a_redirecting_remote_is_not_followed() {
        if !have_git() {
            return;
        }
        let f = fixture("redirect");
        let (other, other_seen) = server(Mode::Serve(f.base.join("srv"), None));
        let (port, seen) = server(Mode::Redirect(format!("http://127.0.0.1:{other}")));
        let refs_before = origin_refs(&f.project);
        let url = format!("http://127.0.0.1:{port}/r.git");
        let err = fetch(&url, Some(&auth(&f.token)), &f.project, Limits::default())
            .await
            .expect_err("a redirect is not followed");
        assert_eq!((err.status, err.reason), (502, "fetch_failed"), "{err:?}");
        assert!(!err.message.contains(&f.token), "{err:?}");
        assert!(!seen.lock().unwrap().is_empty());
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "the redirect was followed: {:?}",
            other_seen.lock().unwrap()
        );
        assert_eq!(origin_refs(&f.project), refs_before);
        let _ = fs::remove_dir_all(&f.base);
    }

    /// The route: unsigned is 401 (the table in `human_routes_tests` covers each spelling);
    /// signed, it reaches the fetch, which refuses a non-https URL and a credential in it.
    #[tokio::test]
    async fn the_route_is_signed_and_takes_https_only() {
        if !have_git() {
            return;
        }
        let f = fixture("route");
        let state = crate::tests::test_state("http://127.0.0.1:1");
        let workspace = f.base.join("ws");
        let dir = workspace.join("projects").join("p-1031");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::rename(&f.project, &dir).unwrap();
        let meta = crate::project_store::ProjectMeta {
            id: "p-1031".into(),
            name: "p".into(),
            kind: "github".into(),
            toolchain: "none".into(),
            source_display: None,
            git_branch: None,
            workspace_path: dir.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
            last_closed_at_ms: None,
        };
        crate::project_store::save_project_meta(&dir, &meta).unwrap();
        state.lock().await.workspace = workspace;
        let body = r#"{"url":"https://petard-probe.invalid/o/r"}"#;
        let unsigned = crate::human_routes_tests::send_raw(
            &state,
            crate::human_routes_tests::raw_request("POST", "/projects/p-1031/fetch", body, &[]),
        )
        .await;
        assert_eq!(unsigned.0, 401, "{unsigned:?}");
        let send = |body: &'static str| {
            let state = Arc::clone(&state);
            async move {
                crate::human_routes_tests::send_signed(
                    &state,
                    "POST",
                    "/projects/p-1031/fetch",
                    body,
                )
                .await
            }
        };
        let (code, v) = send(r#"{"url":"http://127.0.0.1:9/r.git"}"#).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (400, Some("bad_request")),
            "{v}"
        );
        let (code, v) = send(r#"{"url":"https://u:p@petard-probe.invalid/o/r"}"#).await;
        assert_eq!(code, 400, "{v}");
        let (code, v) = send(r#"{}"#).await;
        assert_eq!(code, 400, "{v}");
        // No recorded origin (the meta's source is not one), so the
        // person must type and sign the URL (`record`).
        let (code, v) = send(body).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (409, Some("source_unrecorded")),
            "{v}"
        );
        // The `.invalid` host never resolves: the signed call ran the fetch, which failed,
        // so the typed URL is not recorded.
        let typed = r#"{"url":"https://petard-probe.invalid/o/r","record":true}"#;
        let (code, v) = send(typed).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (502, Some("fetch_failed")),
            "{v}"
        );
        assert!(state.lock().await.fetch_origins.is_empty());
        // A recorded origin: another URL is refused, `record` or not; the same one runs.
        state
            .lock()
            .await
            .fetch_origins
            .insert("p-1031".into(), "https://petard-probe.invalid/o/r".into());
        for other in [
            r#"{"url":"https://petard-fork.invalid/agent/fork"}"#,
            r#"{"url":"https://petard-fork.invalid/agent/fork","record":true}"#,
        ] {
            let (code, v) = send(other).await;
            assert_eq!(
                (code, v["reason"].as_str()),
                (409, Some("source_mismatch")),
                "{v}"
            );
            assert_eq!(v["origin"], "https://petard-probe.invalid/o/r", "{v}");
        }
        let (code, v) = send(body).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (502, Some("fetch_failed")),
            "{v}"
        );
        let (code, v) =
            crate::human_routes_tests::send_signed(&state, "POST", "/projects/p-none/fetch", body)
                .await;
        assert_eq!(code, 404, "{v}");
        let _ = fs::remove_dir_all(&f.base);
    }
}
