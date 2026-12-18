// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Reading files of a project tree or of the review store without following a symlink
//! anywhere below a trusted directory (#782).
//!
//! The agent can write the project tree and the whole review store, so any directory
//! the review reads from may be replaced by a symlink: a directory on a listed path
//! (`d -> /elsewhere`, `p -> /proc/self`), the project root itself, or the store's
//! `baseline/` and `revs/rev-N/tree/`. Every read therefore starts at a [`Base`]: its
//! directory is opened from its parent with `O_NOFOLLOW` (a symlink there is refused)
//! and, for the project root, checked against the device and inode recorded when the
//! review started (a directory put in its place is refused). From that handle each
//! directory component is opened with `O_NOFOLLOW | O_DIRECTORY`, the file with
//! `O_NOFOLLOW`, and the bytes are read through the file's handle; directories are
//! listed through their handles too. A swap after a directory was opened changes
//! nothing, and one before it is seen. A path with a symlink on it is not a file of the
//! tree, as the full scan (which never descends into a symlink) sees it.
//!
//! A base that does not exist is an error ([`BaseMissing`]), never an empty tree (#825).
//! A scan that reads many paths [`hold`]s its base once and reads every path through
//! that handle ([`Base::through`]): if the directory is renamed away or replaced
//! meanwhile, the scan still reads the one directory it held, and the caller checks the
//! path again afterwards.
//!
//! Unix only, with no fallback (#825): it needs `openat`, `O_NOFOLLOW` and `fdopendir`,
//! and petard-control as a whole builds only on Linux (ptrace, `/proc`, process groups,
//! `std::os::unix` in many modules), so a non-unix `cargo check -p petard-control` fails
//! well before this module. Gate it with `#[cfg(unix)]` and add a fallback that keeps
//! the same no-follow guarantee if control is ever built elsewhere.

use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// What is at a relative path.
pub enum Opened {
    /// A regular file, opened (and its metadata, from the open handle).
    File(File, Metadata),
    /// Nothing is there.
    Missing,
    /// Something that is not a regular file of the tree: a symlink (as the last
    /// component or any directory on the way), a directory, a FIFO or device, or a
    /// malformed path.
    Other,
}

/// The identity of a directory: it is the same directory wherever it is reached from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirId {
    pub dev: u64,
    pub ino: u64,
}

/// A directory reads start from: `path`, opened with no symlink as its last component
/// and, when `id` is given, only if it is still that directory; then `sub` (relative,
/// `/`-separated, may be empty) below it, with no symlink on the way.
#[derive(Debug, Clone, Copy)]
pub struct Base<'a> {
    pub path: &'a Path,
    pub id: Option<DirId>,
    pub sub: &'a str,
    /// The directory `path` and `sub` named when it was [`hold`]ed: reads start from it,
    /// not from the path.
    held: Option<&'a Held>,
}

/// A base directory held open, so many reads see the same directory whatever happens to
/// its path meanwhile (#825).
#[derive(Debug)]
pub struct Held(OwnedFd);

/// Opens `base` (checked as every read checks it) and keeps it open.
pub fn hold(base: Base) -> io::Result<Held> {
    open_dir(&base).map(Held)
}

impl<'a> Base<'a> {
    /// `path` itself, with no identity to check.
    pub fn plain(path: &'a Path) -> Self {
        Self {
            path,
            id: None,
            sub: "",
            held: None,
        }
    }

    /// The project root, which must still be the directory `id` names.
    pub fn root(path: &'a Path, id: Option<DirId>) -> Self {
        Self {
            path,
            id,
            sub: "",
            held: None,
        }
    }

    /// `sub` below the review store's `path` (its `projects/` directory).
    pub fn store(path: &'a Path, sub: &'a str) -> Self {
        Self {
            path,
            id: None,
            sub,
            held: None,
        }
    }

    /// This base, read through `held` (from [`hold`] on this base) instead of its path.
    pub fn through(self, held: &'a Held) -> Self {
        Self {
            held: Some(held),
            ..self
        }
    }
}

/// The base directory was replaced: it is a symlink now, or another directory than the
/// one recorded. Nothing is read from it.
#[derive(Debug)]
pub struct Replaced(pub String);

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was replaced (a symlink or another directory)",
            self.0
        )
    }
}

impl std::error::Error for Replaced {}

/// Whether `e` is (or wraps) a [`Replaced`] base.
pub fn is_replaced(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Replaced>())
}

/// The base directory does not exist (#825). Nothing is read from it: it is not an
/// empty tree.
#[derive(Debug)]
pub struct BaseMissing(pub String);

impl std::fmt::Display for BaseMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} does not exist", self.0)
    }
}

impl std::error::Error for BaseMissing {}

/// Whether `e` is (or wraps) a [`BaseMissing`] base.
pub fn is_base_missing(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<BaseMissing>())
}

#[cfg(test)]
pub type BeforeOpenHook = Box<dyn Fn(&str)>;

#[cfg(test)]
thread_local! {
    /// Called with `rel` after its directories were opened, before the file is (by
    /// [`open`] and by [`walk`]): tests swap a directory for a symlink there (#782), or
    /// move the root away (#825).
    pub static TEST_BEFORE_OPEN: std::cell::RefCell<Option<BeforeOpenHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_open(rel: &str) {
    TEST_BEFORE_OPEN.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook(rel);
        }
    });
}

fn openat(dir: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
    let dirfd = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: `name` is NUL-terminated and outlives the call; `dirfd` is open or AT_FDCWD.
    let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by openat and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The `lstat` file type (`S_IFMT` bits) of `name` in `dir`, without opening it.
fn kind_at(dir: &OwnedFd, name: &[u8]) -> io::Result<libc::mode_t> {
    let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated, `st` is writable for one `stat`, `dir` is open.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat returned 0, so it filled `st`.
    Ok(unsafe { st.assume_init() }.st_mode & libc::S_IFMT)
}

fn is_gone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT) | Some(libc::ELOOP) | Some(libc::ENOTDIR)
    )
}

/// Missing for "no such entry"; Other for a symlink met with `O_NOFOLLOW` (`ELOOP`)
/// or a non-directory on the way (`ENOTDIR`); the error otherwise.
fn classify(e: io::Error) -> io::Result<Opened> {
    match e.raw_os_error() {
        Some(libc::ENOENT) => Ok(Opened::Missing),
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => Ok(Opened::Other),
        _ => Err(e),
    }
}

fn shown(base: &Base) -> String {
    if base.sub.is_empty() {
        base.path.display().to_string()
    } else {
        format!("{}/{}", base.path.display(), base.sub)
    }
}

fn replaced(base: &Base) -> io::Error {
    io::Error::other(Replaced(shown(base)))
}

fn missing(base: &Base) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, BaseMissing(shown(base)))
}

/// Opens `base`'s directory and then `base.sub` below it, or reopens the directory it
/// holds. A [`BaseMissing`] error when it does not exist; a symlink on the way is a
/// [`Replaced`] error.
fn open_dir(base: &Base) -> io::Result<OwnedFd> {
    if let Some(held) = base.held {
        // A new open file description, so listings on two threads never share an
        // offset. "." of a directory that was removed is ENOENT.
        return match openat(Some(&held.0), b".", libc::O_RDONLY | libc::O_DIRECTORY) {
            Ok(fd) => Ok(fd),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Err(missing(base)),
            Err(e) => Err(e),
        };
    }
    let mut dir = open_base(base)?;
    for comp in base.sub.split('/').filter(|c| !c.is_empty()) {
        if comp == "." || comp == ".." {
            return Err(replaced(base));
        }
        dir = match openat(
            Some(&dir),
            comp.as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Err(missing(base)),
            Err(e) if is_gone(&e) => return Err(replaced(base)),
            Err(e) => return Err(e),
        };
    }
    Ok(dir)
}

/// Whether `base` can be read from: `Ok(true)` when it is in place, `Ok(false)` when it
/// does not exist, a [`Replaced`] error when a symlink or another directory took its
/// place.
pub fn check(base: Base) -> io::Result<bool> {
    match open_dir(&base) {
        Ok(_) => Ok(true),
        Err(e) if is_base_missing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Opens `base`'s directory: from its parent, with `O_NOFOLLOW`, checked against `id`.
/// A [`BaseMissing`] error when it does not exist.
fn open_base(base: &Base) -> io::Result<OwnedFd> {
    let (Some(parent), Some(name)) = (base.path.parent(), base.path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", base.path.display()),
        ));
    };
    let parent = match openat(
        None,
        parent.as_os_str().as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY,
    ) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Err(missing(base)),
        Err(e) => return Err(e),
    };
    let dir = match openat(
        Some(&parent),
        name.as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    ) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Err(missing(base)),
        Err(e) if is_gone(&e) => return Err(replaced(base)),
        Err(e) => return Err(e),
    };
    if let Some(want) = base.id {
        let meta = File::from(dir.try_clone()?).metadata()?;
        if (DirId {
            dev: meta.dev(),
            ino: meta.ino(),
        }) != want
        {
            return Err(replaced(base));
        }
    }
    Ok(dir)
}

/// The identity of the directory at `path`, opened as a [`Base`] is (`O_NOFOLLOW`).
pub fn dir_id(path: &Path) -> io::Result<DirId> {
    let dir = open_base(&Base::plain(path))?;
    let meta = File::from(dir).metadata()?;
    Ok(DirId {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

/// Opens the regular file at `dir`/`name` (`O_NOFOLLOW`); a FIFO or device is never
/// opened.
fn open_file_at(dir: &OwnedFd, name: &[u8]) -> io::Result<Opened> {
    match kind_at(dir, name) {
        Ok(libc::S_IFREG) => {}
        Ok(_) => return Ok(Opened::Other),
        Err(e) => return classify(e),
    }
    // O_NONBLOCK: if the entry was swapped for a FIFO since the lstat, opening it does
    // not wait for a writer; the fstat below then refuses it.
    let fd = match openat(
        Some(dir),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
    ) {
        Ok(fd) => fd,
        Err(e) => return classify(e),
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(Opened::Other);
    }
    Ok(Opened::File(file, meta))
}

/// Opens `rel` (components separated by `/`) under `base`. Errors are those other than
/// "missing" or "not a file of the tree": a permission denied, or a [`Replaced`] or
/// [`BaseMissing`] base.
pub fn open(base: Base, rel: &str) -> io::Result<Opened> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\0'))
    {
        return Ok(Opened::Other);
    }
    let Some((name, dirs)) = parts.split_last() else {
        return Ok(Opened::Other);
    };
    let mut dir = open_dir(&base)?;
    for comp in dirs {
        dir = match openat(
            Some(&dir),
            comp.as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(e) => return classify(e),
        };
    }
    #[cfg(test)]
    before_open(rel);
    open_file_at(&dir, name.as_bytes())
}

/// The bytes of the regular file at `rel` under `base`; `None` when there is none (see
/// [`open`]), it cannot be read, or the base was replaced or is missing.
pub fn read(base: Base, rel: &str) -> Option<Vec<u8>> {
    match open(base, rel) {
        Ok(Opened::File(mut file, meta)) => {
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.read_to_end(&mut bytes).ok()?;
            Some(bytes)
        }
        _ => None,
    }
}

/// What [`replace`] puts at a path.
#[derive(Debug, Clone, Copy)]
pub enum Put<'a> {
    /// A regular file with these bytes; `exec` sets or clears its execute bits.
    File { bytes: &'a [u8], exec: bool },
    /// Nothing: the file is removed.
    Absent,
    /// A symlink to `target` (#1035: a discarded link change puts the base's link back).
    Link { target: &'a [u8] },
}

/// What [`swap`] expects at a path before it changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Is<'a> {
    /// Nothing.
    Absent,
    /// A regular file with these bytes.
    File(&'a [u8]),
    /// A symlink with this exact target.
    Link(&'a [u8]),
}

/// What [`replace`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swap {
    Done,
    /// The path no longer holds what the caller expected; nothing was written.
    Changed,
    /// A symlink, directory or special file is on the path; nothing was written.
    NotAFile,
    /// Every fresh temporary name tried next to the path was taken (#1035 round 10);
    /// nothing was written.
    NameTaken,
}

#[cfg(test)]
thread_local! {
    /// The temporary names [`swap`] takes next, last first, before random ones: tests
    /// plant files under them (#1035 round 10).
    pub static TEST_TEMP_NAMES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// How many fresh temporary names [`swap`] tries before it gives up ([`Swap::NameTaken`]).
const TEMP_TRIES: usize = 8;

/// A temporary name next to the path being written: the process id and a random part,
/// fresh on each call, so one planted name never blocks the write.
fn temp_name(kind: &str) -> String {
    #[cfg(test)]
    if let Some(name) = TEST_TEMP_NAMES.with(|t| t.borrow_mut().pop()) {
        return name;
    }
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(SEQ.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
    );
    format!(
        ".petard-discard-{kind}{}-{:016x}",
        std::process::id(),
        h.finish()
    )
}

/// Runs `make` with fresh temporary names until one is free: `Ok(false)` when every
/// try found its name taken.
fn with_temp_name(kind: &str, mut make: impl FnMut(&str) -> io::Result<()>) -> io::Result<bool> {
    for _ in 0..TEMP_TRIES {
        match make(&temp_name(kind)) {
            Ok(()) => return Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Puts `put` at `rel` under `base` if the path holds `expect` now (`None`: nothing is
/// there), the one way control writes a project file (#986).
///
/// Like every read here, no symlink is followed: each directory is opened with
/// `O_NOFOLLOW | O_DIRECTORY` from the base's handle (one that is missing is created for
/// a file being restored), and a symlink, directory or special file at the path is
/// [`Swap::NotAFile`]. The current bytes are read through those handles and compared
/// with `expect` right before the change. A file is written to a new sibling opened
/// `O_CREAT | O_EXCL | O_NOFOLLOW`, synced, then renamed over the name, so a reader
/// sees the old or the new bytes, never a mix; a removal is an `unlinkat`. The mode is
/// the replaced file's with its execute bits set to `exec` (`0644`/`0755` for a new one).
#[cfg(test)]
pub fn replace(base: Base, rel: &str, expect: Option<&[u8]>, put: Put) -> io::Result<Swap> {
    swap(base, rel, expect.map_or(Is::Absent, Is::File), put)
}

/// [`replace`] for a path that may hold a symlink (#1035): `expect` says what must be
/// there now, a file's bytes or a link's exact target, and [`Put::Link`] puts a link.
/// A link met where `expect` names none is [`Swap::NotAFile`], as for [`replace`]; a
/// link is made under a new sibling name and renamed over the path.
pub fn swap(base: Base, rel: &str, expect: Is, put: Put) -> io::Result<Swap> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\0'))
    {
        return Ok(Swap::NotAFile);
    }
    let Some((name, dirs)) = parts.split_last() else {
        return Ok(Swap::NotAFile);
    };
    let mut dir = open_dir(&base)?;
    for comp in dirs {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        dir = match openat(Some(&dir), comp.as_bytes(), flags) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => match put {
                Put::Absent => {
                    return Ok(if expect == Is::Absent {
                        Swap::Done
                    } else {
                        Swap::Changed
                    })
                }
                Put::File { .. } | Put::Link { .. } if expect != Is::Absent => {
                    return Ok(Swap::Changed)
                }
                Put::File { .. } | Put::Link { .. } => {
                    mkdir_at(&dir, comp.as_bytes())?;
                    match openat(Some(&dir), comp.as_bytes(), flags) {
                        Ok(fd) => fd,
                        Err(e) if is_gone(&e) => return Ok(Swap::NotAFile),
                        Err(e) => return Err(e),
                    }
                }
            },
            Err(e) if is_gone(&e) => return Ok(Swap::NotAFile),
            Err(e) => return Err(e),
        };
    }
    #[cfg(test)]
    before_open(rel);
    let (current, old_mode) = match open_file_at(&dir, name.as_bytes())? {
        Opened::File(mut file, meta) => {
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.read_to_end(&mut bytes)?;
            (Some(Now::File(bytes)), Some(meta.mode() & 0o7777))
        }
        Opened::Missing => (None, None),
        Opened::Other => match read_link_at(&dir, name.as_bytes())? {
            Some(target) if matches!(expect, Is::Link(_)) => (Some(Now::Link(target)), None),
            _ => return Ok(Swap::NotAFile),
        },
    };
    let holds = match (&current, expect) {
        (None, Is::Absent) => true,
        (Some(Now::File(now)), Is::File(want)) => now.as_slice() == want,
        (Some(Now::Link(now)), Is::Link(want)) => now.as_slice() == want,
        _ => false,
    };
    if !holds {
        return Ok(Swap::Changed);
    }
    match put {
        Put::Absent => {
            if current.is_some() {
                unlink_at(&dir, name.as_bytes())?;
            }
        }
        Put::Link { target } => {
            if !link_then_rename(&dir, name.as_bytes(), target)? {
                return Ok(Swap::NameTaken);
            }
        }
        Put::File { bytes, exec } => {
            let mode = match (old_mode, exec) {
                (Some(m), true) => m | ((m & 0o444) >> 2),
                (Some(m), false) => m & !0o111,
                (None, true) => 0o755,
                (None, false) => 0o644,
            };
            if !write_then_rename(&dir, name.as_bytes(), bytes, mode)? {
                return Ok(Swap::NameTaken);
            }
        }
    }
    Ok(Swap::Done)
}

/// What [`swap`] found at the path.
enum Now {
    File(Vec<u8>),
    Link(Vec<u8>),
}

/// The exact target of the symlink `name` in `dir`; `None` when it is not a symlink or
/// is gone.
fn read_link_at(dir: &OwnedFd, name: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let name = cstr(name)?;
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `name` is NUL-terminated, `buf` is writable for its length, `dir` is
        // open.
        let n = unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::EINVAL) | Some(libc::ENOENT) | Some(libc::ENOTDIR) => Ok(None),
                _ => Err(e),
            };
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(Some(buf));
        }
        // The target may have been cut: read again with room for more.
        buf.resize(buf.len() * 2, 0);
    }
}

/// The exact target of the symlink at `rel` under `base`, no link followed on the way;
/// `None` when there is none, or the base was replaced or is missing.
pub fn read_link(base: Base, rel: &str) -> Option<Vec<u8>> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\0'))
    {
        return None;
    }
    let (name, dirs) = parts.split_last()?;
    let mut dir = open_dir(&base).ok()?;
    for comp in dirs {
        dir = openat(
            Some(&dir),
            comp.as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
        .ok()?;
    }
    read_link_at(&dir, name.as_bytes()).ok().flatten()
}

/// Makes a symlink to `target` under a new sibling name of `name` in `dir` and renames
/// it over `name`; `false` when every fresh sibling name was taken.
fn link_then_rename(dir: &OwnedFd, name: &[u8], target: &[u8]) -> io::Result<bool> {
    let target_c = cstr(target)?;
    let name_c = cstr(name)?;
    with_temp_name("link-", |tmp| {
        let tmp_c = cstr(tmp.as_bytes())?;
        // SAFETY: both strings are NUL-terminated and outlive the call; `dir` is open.
        if unsafe { libc::symlinkat(target_c.as_ptr(), dir.as_raw_fd(), tmp_c.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both names are NUL-terminated and outlive the call; `dir` is open.
        let rc = unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                tmp_c.as_ptr(),
                dir.as_raw_fd(),
                name_c.as_ptr(),
            )
        };
        if rc != 0 {
            let e = io::Error::last_os_error();
            let _ = unlink_at(dir, tmp.as_bytes());
            // Not the temporary name's EEXIST: renameat's is a failure of its own.
            return Err(io::Error::new(e.kind(), format!("rename: {e}")));
        }
        Ok(())
    })
}

fn cstr(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn mkdir_at(dir: &OwnedFd, name: &[u8]) -> io::Result<()> {
    let name = cstr(name)?;
    // SAFETY: `name` is NUL-terminated and outlives the call; `dir` is open.
    let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EEXIST) {
            return Err(e);
        }
    }
    Ok(())
}

fn unlink_at(dir: &OwnedFd, name: &[u8]) -> io::Result<()> {
    let name = cstr(name)?;
    // SAFETY: `name` is NUL-terminated and outlives the call; `dir` is open.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Writes `bytes` to a new sibling of `name` in `dir` and renames it over `name`;
/// `false` when every fresh sibling name was taken.
fn write_then_rename(dir: &OwnedFd, name: &[u8], bytes: &[u8], mode: u32) -> io::Result<bool> {
    use std::io::Write;
    let name_c = cstr(name)?;
    with_temp_name("", |tmp| {
        let tmp_c = cstr(tmp.as_bytes())?;
        // SAFETY: `tmp_c` is NUL-terminated and outlives the call; `dir` is open.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                tmp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            // EEXIST here is the temporary name taken: the next try takes another.
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by openat and is owned by nobody else.
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let written = (|| {
            file.write_all(bytes)?;
            // The umask may have narrowed the mode given to openat.
            // SAFETY: `file` is an open descriptor.
            if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
            file.sync_all()?;
            // SAFETY: both names are NUL-terminated and outlive the call; `dir` is open.
            let rc = unsafe {
                libc::renameat(
                    dir.as_raw_fd(),
                    tmp_c.as_ptr(),
                    dir.as_raw_fd(),
                    name_c.as_ptr(),
                )
            };
            if rc != 0 {
                let e = io::Error::last_os_error();
                // Not the temporary name's EEXIST: renameat's is a failure of its own.
                return Err(io::Error::new(e.kind(), format!("rename: {e}")));
            }
            Ok(())
        })();
        if written.is_err() {
            let _ = unlink_at(dir, tmp.as_bytes());
        }
        written
    })
}

/// The entries of the directory open at `dir`: name and `lstat` file type.
fn list(dir: &OwnedFd) -> io::Result<Vec<(Vec<u8>, libc::mode_t)>> {
    // fdopendir takes ownership of the descriptor it is given: hand it a duplicate.
    let dup = dir.try_clone()?;
    // SAFETY: `dup` is an open directory descriptor; on success the stream owns it.
    let stream = unsafe { libc::fdopendir(dup.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(dup);
    let mut names = Vec::new();
    let result = loop {
        // errno tells the end of the stream (unchanged) from an error (set).
        // SAFETY: errno is thread-local and writable.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `stream` is a valid, open directory stream.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            break if err.raw_os_error() == Some(0) {
                Ok(())
            } else {
                Err(err)
            };
        }
        // SAFETY: readdir returned a valid entry whose `d_name` is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
    };
    // SAFETY: closes the stream (and its descriptor) opened above, once.
    unsafe { libc::closedir(stream) };
    result?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        match kind_at(dir, &name) {
            Ok(kind) => out.push((name, kind)),
            Err(e) if is_gone(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Walks the tree under `base` through directory handles: `visit` gets each regular
/// file (repo-relative path, lossy UTF-8) opened; directories for which `skip_dir`
/// (given the name and the repo-relative path) answers `true` are not entered, and
/// symlinks and special files are left out. An error comes with the path
/// it concerns. A base that does not exist is a [`BaseMissing`] error, not an empty tree.
pub fn walk(
    base: Base,
    skip_dir: &dyn Fn(&str, &str) -> bool,
    visit: &mut dyn FnMut(&str, File, Metadata) -> io::Result<()>,
) -> Result<(), (String, io::Error)> {
    let dir = open_dir(&base).map_err(|e| (".".to_string(), e))?;
    walk_dir(&dir, "", skip_dir, visit)
}

fn walk_dir(
    dir: &OwnedFd,
    prefix: &str,
    skip_dir: &dyn Fn(&str, &str) -> bool,
    visit: &mut dyn FnMut(&str, File, Metadata) -> io::Result<()>,
) -> Result<(), (String, io::Error)> {
    let shown = if prefix.is_empty() { "." } else { prefix };
    let entries = list(dir).map_err(|e| (shown.to_string(), e))?;
    for (name, kind) in entries {
        let text = String::from_utf8_lossy(&name).into_owned();
        let rel = if prefix.is_empty() {
            text.clone()
        } else {
            format!("{prefix}/{text}")
        };
        match kind {
            libc::S_IFDIR => {
                if skip_dir(&text, &rel) {
                    continue;
                }
                let sub = match openat(
                    Some(dir),
                    &name,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                ) {
                    Ok(fd) => fd,
                    // Swapped for a symlink (or removed) since the listing.
                    Err(e) if is_gone(&e) => continue,
                    Err(e) => return Err((rel, e)),
                };
                walk_dir(&sub, &rel, skip_dir, visit)?;
            }
            libc::S_IFREG => {
                #[cfg(test)]
                before_open(&rel);
                match open_file_at(dir, &name) {
                    Ok(Opened::File(file, meta)) => {
                        visit(&rel, file, meta).map_err(|e| (rel, e))?
                    }
                    Ok(Opened::Missing | Opened::Other) => {}
                    Err(e) => return Err((rel, e)),
                }
            }
            _ => {}
        }
    }
    Ok(())
}
