// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Opening a file of a project tree without following a symlink in any component (#782).
//!
//! The review reads project files by repo-relative paths that git lists, and git lists
//! an index path even when a directory on it has since been replaced by a symlink
//! (`d -> /elsewhere`, `p -> /proc/self`). Resolving `root.join(rel)` would follow that
//! link and read, show and freeze a file outside the project (control's own environment,
//! other projects). So each directory component is opened relative to the one before it
//! with `O_NOFOLLOW | O_DIRECTORY`, the file itself with `O_NOFOLLOW`, and the bytes are
//! read through that handle: a swap of a directory for a symlink after it was opened
//! changes nothing, and one before it is seen. A path with a symlink anywhere on it is
//! not a file of the tree, as `scan_tree` (which never descends into a symlink) sees it.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::Path;

/// What is at a repo-relative path.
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

#[cfg(test)]
pub type BeforeOpenHook = Box<dyn Fn(&str)>;

#[cfg(test)]
thread_local! {
    /// Called with `rel` after its directories were opened, before the file is: tests
    /// swap a directory for a symlink there (#782).
    pub static TEST_BEFORE_OPEN: std::cell::RefCell<Option<BeforeOpenHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Opens `rel` (components separated by `/`) under `root`; `root` itself is resolved as
/// given. Errors are those other than "missing" or "not a file of the tree", such as a
/// permission denied.
pub fn open(root: &Path, rel: &str) -> io::Result<Opened> {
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
    imp::open(root, dirs, name, rel)
}

/// The bytes of the regular file at `rel` under `root`; `None` when there is none (see
/// [`open`]) or it cannot be read.
pub fn read(root: &Path, rel: &str) -> Option<Vec<u8>> {
    match open(root, rel) {
        Ok(Opened::File(mut file, meta)) => {
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.read_to_end(&mut bytes).ok()?;
            Some(bytes)
        }
        _ => None,
    }
}

#[cfg(unix)]
mod imp {
    use super::Opened;
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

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

    /// `lstat` of `name` in `dir`: whether it is a regular file, without opening it (a
    /// FIFO or device is never opened).
    fn is_regular_at(dir: &OwnedFd, name: &[u8]) -> io::Result<bool> {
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
        let st = unsafe { st.assume_init() };
        Ok(st.st_mode & libc::S_IFMT == libc::S_IFREG)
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

    pub fn open(root: &Path, dirs: &[&str], name: &str, _rel: &str) -> io::Result<Opened> {
        let mut dir = match openat(
            None,
            root.as_os_str().as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY,
        ) {
            Ok(fd) => fd,
            Err(e) => return classify(e),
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
        super::TEST_BEFORE_OPEN.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(_rel);
            }
        });
        match is_regular_at(&dir, name.as_bytes()) {
            Ok(true) => {}
            Ok(false) => return Ok(Opened::Other),
            Err(e) => return classify(e),
        }
        // O_NONBLOCK: if the entry was swapped for a FIFO since the lstat, opening it
        // does not wait for a writer; the fstat below then refuses it.
        let fd = match openat(
            Some(&dir),
            name.as_bytes(),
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
}

#[cfg(not(unix))]
mod imp {
    //! Best effort where there is no `openat`: every component is checked with `lstat`
    //! before the open (control runs on Linux; this keeps other builds compiling).
    use super::Opened;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    pub fn open(root: &Path, dirs: &[&str], name: &str, _rel: &str) -> io::Result<Opened> {
        let mut path = root.to_path_buf();
        for comp in dirs {
            path.push(comp);
            match path.symlink_metadata() {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Ok(Opened::Other),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Opened::Missing),
                Err(e) => return Err(e),
            }
        }
        path.push(name);
        match path.symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Ok(Opened::Other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Opened::Missing),
            Err(e) => return Err(e),
        }
        let file = File::open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(Opened::Other);
        }
        Ok(Opened::File(file, meta))
    }
}
