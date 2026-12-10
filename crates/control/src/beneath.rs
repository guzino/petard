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
}

impl<'a> Base<'a> {
    /// `path` itself, with no identity to check.
    pub fn plain(path: &'a Path) -> Self {
        Self {
            path,
            id: None,
            sub: "",
        }
    }

    /// The project root, which must still be the directory `id` names.
    pub fn root(path: &'a Path, id: Option<DirId>) -> Self {
        Self { path, id, sub: "" }
    }

    /// `sub` below the review store's `path` (its `projects/` directory).
    pub fn store(path: &'a Path, sub: &'a str) -> Self {
        Self {
            path,
            id: None,
            sub,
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

#[cfg(test)]
pub type BeforeOpenHook = Box<dyn Fn(&str)>;

#[cfg(test)]
thread_local! {
    /// Called with `rel` after its directories were opened, before the file is: tests
    /// swap a directory for a symlink there (#782).
    pub static TEST_BEFORE_OPEN: std::cell::RefCell<Option<BeforeOpenHook>> =
        const { std::cell::RefCell::new(None) };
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

fn replaced(base: &Base) -> io::Error {
    let what = if base.sub.is_empty() {
        base.path.display().to_string()
    } else {
        format!("{}/{}", base.path.display(), base.sub)
    };
    io::Error::other(Replaced(what))
}

/// Opens `base`'s directory and then `base.sub` below it. `Ok(None)` when it does not
/// exist; a symlink on the way is a [`Replaced`] error.
fn open_dir(base: &Base) -> io::Result<Option<OwnedFd>> {
    let Some(mut dir) = open_base(base)? else {
        return Ok(None);
    };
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
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
            Err(e) if is_gone(&e) => return Err(replaced(base)),
            Err(e) => return Err(e),
        };
    }
    Ok(Some(dir))
}

/// Whether `base` can be read from: `Ok(true)` when it is in place, `Ok(false)` when it
/// does not exist, a [`Replaced`] error when a symlink or another directory took its
/// place.
pub fn check(base: Base) -> io::Result<bool> {
    open_dir(&base).map(|dir| dir.is_some())
}

/// Opens `base`'s directory: from its parent, with `O_NOFOLLOW`, checked against `id`.
/// `Ok(None)` when it does not exist.
fn open_base(base: &Base) -> io::Result<Option<OwnedFd>> {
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
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) => return Err(e),
    };
    let dir = match openat(
        Some(&parent),
        name.as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    ) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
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
    Ok(Some(dir))
}

/// The identity of the directory at `path`, opened as a [`Base`] is (`O_NOFOLLOW`).
pub fn dir_id(path: &Path) -> io::Result<DirId> {
    let base = Base::plain(path);
    let dir = open_base(&base)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist", path.display()),
        )
    })?;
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
/// "missing" or "not a file of the tree": a permission denied, or a [`Replaced`] base.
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
    let Some(mut dir) = open_dir(&base)? else {
        return Ok(Opened::Missing);
    };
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
    TEST_BEFORE_OPEN.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook(rel);
        }
    });
    open_file_at(&dir, name.as_bytes())
}

/// The bytes of the regular file at `rel` under `base`; `None` when there is none (see
/// [`open`]), it cannot be read, or the base was replaced.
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
/// file (repo-relative path, lossy UTF-8) opened; directories `skip_dir` names are not
/// entered, and symlinks and special files are left out. An error comes with the path
/// it concerns. A base that does not exist is an empty tree.
pub fn walk(
    base: Base,
    skip_dir: &dyn Fn(&str) -> bool,
    visit: &mut dyn FnMut(&str, File, Metadata) -> io::Result<()>,
) -> Result<(), (String, io::Error)> {
    let dir = match open_dir(&base) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(()),
        Err(e) => return Err((".".into(), e)),
    };
    walk_dir(&dir, "", skip_dir, visit)
}

fn walk_dir(
    dir: &OwnedFd,
    prefix: &str,
    skip_dir: &dyn Fn(&str) -> bool,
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
                if skip_dir(&text) {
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
            libc::S_IFREG => match open_file_at(dir, &name) {
                Ok(Opened::File(file, meta)) => visit(&rel, file, meta).map_err(|e| (rel, e))?,
                Ok(Opened::Missing | Opened::Other) => {}
                Err(e) => return Err((rel, e)),
            },
            _ => {}
        }
    }
    Ok(())
}
