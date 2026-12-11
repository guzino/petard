// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A launched target's stdin (#495): `/dev/null` (the default), a text given in the
//! call, a file of the project, a pipe that `write_stdin` feeds, or a new pseudo-terminal.
//!
//! Text, pipe and pty input go through an [`InputHandle`]: the write end is
//! non-blocking, so a write takes what the pipe (or the pty's input queue) has room for
//! at once, and a writer thread of its own flushes the rest as the target reads. Neither
//! `launch` nor `write_stdin` (both on the tracer's side) ever waits for the target to
//! read; a target stopped by Petard just leaves the rest pending. Dropping the handle
//! (on `reset` and `detach`, when the target slot goes) closes the write end, so a
//! target in `read(0)` sees end of file rather than hanging.
//!
//! The pty is allocated inside the sandbox (`posix_openpt`): it is a new terminal of the
//! container, never the host's. The target is made a session leader with it as its
//! controlling terminal and gets it as stdin, stdout and stderr; the master's output
//! goes to `read_output` as stdout.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::ffi::CStr;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Bytes `write_stdin` may leave pending at once (beyond what the pipe holds).
pub const MAX_PENDING: usize = 64 * 1024 * 1024;
/// `write_stdin` records kept as evidence; later ones are counted.
pub const MAX_WRITE_RECORDS: usize = 256;
/// Largest `stdin.file` hashed for the evidence record (streamed through a 64 KiB
/// buffer, so memory stays flat; the cap bounds how long `launch` hashes). Above it the
/// record has `sha256: null` and the reason.
pub const MAX_HASHED_FILE: u64 = 256 * 1024 * 1024;
/// The buffer a `stdin.file` is hashed through.
const HASH_CHUNK: usize = 64 * 1024;
/// Digests [`prehash_file`] made, kept for the launch that follows it.
const MAX_PREHASHED: usize = 8;

/// The identity of a file's bytes as `fstat` sees them: device, inode, size, mtime and
/// ctime (to the nanosecond). A write changes the mtime and ctime.
type FileStamp = (u64, u64, u64, (i64, i64), (i64, i64));

fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        (meta.mtime(), meta.mtime_nsec()),
        (meta.ctime(), meta.ctime_nsec()),
    )
}

/// `stdin.file` digests made before `launch` took the session lock (#842): (stamp,
/// bytes, sha256).
static PREHASHED: Mutex<Vec<(FileStamp, u64, String)>> = Mutex::new(Vec::new());

/// Holds every `stdin.file` hash at its start while a test keeps it locked.
#[cfg(test)]
pub static HASH_HOLD: Mutex<()> = Mutex::new(());

/// Hashes a `stdin.file` ahead of its `launch` (#842), on a worker thread with the session
/// unlocked: at the 256 MiB cap that takes seconds, which no other tool call should wait
/// for. The digest is kept by the file's stamp; the launch, under the lock, uses it only
/// if the file it opens has the same stamp, and hashes again otherwise. A file that
/// changed while it was hashed is not kept.
pub fn prehash_file(mut file: File) {
    let Ok(before) = file.metadata() else { return };
    if !before.is_file() || before.len() > MAX_HASHED_FILE {
        return;
    }
    let Ok((bytes, Some(digest))) = hash_stream(&mut file, MAX_HASHED_FILE) else {
        return;
    };
    let Ok(after) = file.metadata() else { return };
    let stamp = file_stamp(&before);
    if file_stamp(&after) != stamp || bytes != before.len() {
        return;
    }
    let mut kept = PREHASHED.lock().unwrap_or_else(|e| e.into_inner());
    kept.retain(|(s, ..)| *s != stamp);
    if kept.len() >= MAX_PREHASHED {
        kept.remove(0);
    }
    kept.push((stamp, bytes, digest));
}

/// The digest [`prehash_file`] made of a file with this stamp, taken off the list.
fn take_prehashed(stamp: &FileStamp) -> Option<(u64, String)> {
    let mut kept = PREHASHED.lock().unwrap_or_else(|e| e.into_inner());
    let at = kept.iter().position(|(s, ..)| s == stamp)?;
    let (_, bytes, digest) = kept.remove(at);
    Some((bytes, digest))
}

/// What `launch {stdin}` asked for.
pub enum StdinSpec {
    Null,
    Text(Vec<u8>),
    /// An open file of the project and its project-relative path.
    File(File, String),
    Pipe,
    Pty,
}

impl StdinSpec {
    /// `null` / absent, `"null"`, `"pipe"`, `"pty"`, `{text}` or `{file}`. `open` opens a
    /// project file (the caller's path rules); it is called only for `{file}`.
    pub fn parse(v: Option<&Value>, open: impl FnOnce(&str) -> Result<File>) -> Result<Self> {
        match v {
            None | Some(Value::Null) => Ok(Self::Null),
            Some(Value::String(s)) => match s.as_str() {
                "null" => Ok(Self::Null),
                "pipe" => Ok(Self::Pipe),
                "pty" => Ok(Self::Pty),
                other => bail!(
                    "stdin must be \"null\", \"pipe\", \"pty\", {{\"text\": ...}} or {{\"file\": ...}}, got \"{other}\""
                ),
            },
            Some(Value::Object(o)) => match (o.get("text"), o.get("file")) {
                (Some(t), None) if o.len() == 1 => match t.as_str() {
                    Some(t) => Ok(Self::Text(t.as_bytes().to_vec())),
                    None => bail!("stdin.text must be a string, got {t}"),
                },
                (None, Some(f)) if o.len() == 1 => {
                    let rel = f
                        .as_str()
                        .ok_or_else(|| anyhow!("stdin.file must be a path string, got {f}"))?;
                    Ok(Self::File(open(rel)?, rel.to_string()))
                }
                _ => bail!("stdin object must be exactly {{\"text\": string}} or {{\"file\": path}}"),
            },
            Some(other) => bail!("stdin must be a string or an object, got {other}"),
        }
    }
}

/// A [`StdinSpec`] made ready for the spawn: what the child gets as stdin, the pty
/// slave to make its terminal, the handle Petard keeps, and the evidence record.
pub struct Prepared {
    /// The child's stdin (for a pty: `None`, the slave goes on 0, 1 and 2 instead).
    pub stdin: Option<std::process::Stdio>,
    /// The pty slave, for the child's `pre_exec` (close it in the parent after spawn).
    pub pty_slave: Option<OwnedFd>,
    /// The pty master's read side, for the output capture.
    pub pty_output: Option<OwnedFd>,
    pub handle: Option<InputHandle>,
    pub evidence: Value,
}

impl Prepared {
    pub fn new(spec: StdinSpec) -> Result<Self> {
        let mut out = Self {
            stdin: None,
            pty_slave: None,
            pty_output: None,
            handle: None,
            evidence: Value::Null,
        };
        match spec {
            StdinSpec::Null => {
                out.stdin = Some(std::process::Stdio::null());
                out.evidence = json!({ "mode": "null" });
            }
            StdinSpec::Text(bytes) => {
                let (read, write) = pipe().context("stdin pipe")?;
                out.stdin = Some(read.into());
                let handle = InputHandle::new("text", write)?;
                // Large texts are flushed by the writer thread: launch never waits.
                handle.write(&bytes, true)?;
                out.handle = Some(handle);
                out.evidence = json!({
                    "mode": "text",
                    "bytes": bytes.len(),
                    "sha256": crate::memory::ledger::sha256_hex(&bytes),
                });
            }
            StdinSpec::File(mut file, rel) => {
                let meta = file
                    .metadata()
                    .with_context(|| format!("stat stdin file {rel}"))?;
                // Another name for the same inode may be outside the project: what the
                // target reads would then not be (only) the project's file.
                if std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
                    bail!(
                        "stdin file {rel} has {} hard links: a hard-linked file may be shared \
                         with a path outside the project, so it is refused; copy it instead",
                        std::os::unix::fs::MetadataExt::nlink(&meta)
                    );
                }
                let size = meta.len();
                let mut ev = json!({ "mode": "file", "file": rel, "bytes": size });
                // Hashed before the session lock was taken, and the file is unchanged.
                if let Some((bytes, digest)) = take_prehashed(&file_stamp(&meta)) {
                    ev["bytes"] = bytes.into();
                    ev["sha256"] = digest.into();
                } else if size <= MAX_HASHED_FILE {
                    let (bytes, digest) = hash_stream(&mut file, MAX_HASHED_FILE)
                        .with_context(|| format!("read stdin file {rel}"))?;
                    file.seek(SeekFrom::Start(0))
                        .with_context(|| format!("rewind stdin file {rel}"))?;
                    ev["bytes"] = bytes.into();
                    ev["sha256"] = digest.map_or(Value::Null, Value::from);
                    if ev["sha256"].is_null() {
                        ev["note"] = format!(
                            "grew past {} MiB while being hashed: not hashed",
                            MAX_HASHED_FILE >> 20
                        )
                        .into();
                    }
                } else {
                    ev["sha256"] = Value::Null;
                    ev["note"] =
                        format!("larger than {} MiB: not hashed", MAX_HASHED_FILE >> 20).into();
                }
                out.stdin = Some(file.into());
                out.evidence = ev;
            }
            StdinSpec::Pipe => {
                let (read, write) = pipe().context("stdin pipe")?;
                out.stdin = Some(read.into());
                out.handle = Some(InputHandle::new("pipe", write)?);
                out.evidence = json!({ "mode": "pipe", "writes": [] });
            }
            StdinSpec::Pty => {
                let (master, slave, name) = open_pty()?;
                let output = master.try_clone().context("dup pty master")?;
                out.pty_slave = Some(slave);
                out.pty_output = Some(output);
                out.handle = Some(InputHandle::new("pty", master)?);
                out.evidence = json!({ "mode": "pty", "tty": name, "writes": [] });
            }
        }
        Ok(out)
    }
}

/// Hash `file` from its current position as a stream: (bytes read, digest), the digest
/// `None` when more than `cap` bytes come.
fn hash_stream(file: &mut File, cap: u64) -> std::io::Result<(u64, Option<String>)> {
    #[cfg(test)]
    drop(HASH_HOLD.lock().unwrap_or_else(|e| e.into_inner()));
    let mut hasher = crate::memory::ledger::Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    let mut total = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total += n as u64;
        if total > cap {
            return Ok((total, None));
        }
        hasher.update(&buf[..n]);
    }
    Ok((total, Some(hasher.finalize_hex())))
}

/// In the child, after fork and before exec: make the pty slave its controlling
/// terminal and its stdin, stdout and stderr. Async-signal-safe calls only.
///
/// # Safety
/// Only in a `pre_exec` closure, with `slave` open in the child.
pub unsafe fn attach_pty_in_child(slave: RawFd) -> std::io::Result<()> {
    if libc::setsid() < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in 0..3 {
        if libc::dup2(slave, fd) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A close-on-exec pipe: (read end, write end).
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: both descriptors were just created and are owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// A new pseudo-terminal of this (sandboxed) system: (master, slave, slave's name).
fn open_pty() -> Result<(OwnedFd, OwnedFd, String)> {
    // SAFETY: plain libc calls on descriptors created and owned here.
    unsafe {
        let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if m < 0 {
            bail!("posix_openpt: {}", std::io::Error::last_os_error());
        }
        let master = OwnedFd::from_raw_fd(m);
        if libc::grantpt(m) != 0 || libc::unlockpt(m) != 0 {
            bail!("grantpt/unlockpt: {}", std::io::Error::last_os_error());
        }
        let mut buf = [0 as libc::c_char; 128];
        if libc::ptsname_r(m, buf.as_mut_ptr(), buf.len()) != 0 {
            bail!("ptsname_r: {}", std::io::Error::last_os_error());
        }
        let name = CStr::from_ptr(buf.as_ptr()).to_owned();
        let s = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if s < 0 {
            bail!(
                "open {}: {}",
                name.to_string_lossy(),
                std::io::Error::last_os_error()
            );
        }
        Ok((
            master,
            OwnedFd::from_raw_fd(s),
            name.to_string_lossy().into_owned(),
        ))
    }
}

#[derive(Default)]
struct State {
    fd: Option<OwnedFd>,
    pending: VecDeque<u8>,
    /// Close the write end once `pending` is flushed.
    eof: bool,
    /// The handle was dropped: the writer thread ends.
    dropped: bool,
    /// Why the write end was closed early (the reader went away).
    error: Option<String>,
    accepted: u64,
    delivered: u64,
    /// `write` records (`{bytes, sha256, eof}`), the first `MAX_WRITE_RECORDS`.
    records: Vec<Value>,
    not_recorded: u64,
}

struct Inner {
    state: Mutex<State>,
    wake: Condvar,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The write side of a target's stdin (text, pipe or pty master), with its writer thread.
/// The target slot owns it: dropping it closes the write end.
pub struct InputHandle {
    w: StdinWriter,
}

/// A writer onto an [`InputHandle`] that does not own it (#495): `write_stdin` while a
/// `continue` runs goes through one kept outside the session lock. Once the handle is
/// dropped, its writes fail with "stdin is closed".
#[derive(Clone)]
pub struct StdinWriter {
    mode: &'static str,
    inner: Arc<Inner>,
}

impl InputHandle {
    fn new(mode: &'static str, fd: OwnedFd) -> Result<Self> {
        let raw = fd.as_raw_fd();
        // SAFETY: `raw` is open and owned by `fd`.
        unsafe {
            let flags = libc::fcntl(raw, libc::F_GETFL);
            if flags < 0 || libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                bail!("stdin O_NONBLOCK: {}", std::io::Error::last_os_error());
            }
        }
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                fd: Some(fd),
                ..State::default()
            }),
            wake: Condvar::new(),
        });
        let thread_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name(format!("target-stdin-{mode}"))
            .spawn(move || writer(&thread_inner))
            .context("stdin writer thread")?;
        Ok(Self {
            w: StdinWriter { mode, inner },
        })
    }

    /// `text`, `pipe` or `pty`.
    pub fn mode(&self) -> &'static str {
        self.w.mode
    }

    /// A writer that does not keep the input open.
    pub fn writer(&self) -> StdinWriter {
        self.w.clone()
    }

    /// See [`StdinWriter::write`].
    pub fn write(&self, data: &[u8], eof: bool) -> Result<Value> {
        self.w.write(data, eof)
    }

    /// The `write` records so far and how many more were not recorded.
    pub fn records(&self) -> (Vec<Value>, u64) {
        let st = self.w.inner.lock();
        (st.records.clone(), st.not_recorded)
    }

    /// `{mode, accepted, delivered, pending, closed, error?}`.
    pub fn status(&self) -> Value {
        let st = self.w.inner.lock();
        let mut out = json!({
            "mode": self.w.mode,
            "accepted": st.accepted,
            "delivered": st.delivered,
            "pending": st.pending.len(),
            "closed": st.fd.is_none(),
        });
        if let Some(e) = &st.error {
            out["error"] = e.clone().into();
        }
        out
    }
}

impl StdinWriter {
    pub fn mode(&self) -> &'static str {
        self.mode
    }

    /// Queue `data` (and, with `eof`, the end of input: the write end is closed once it
    /// is flushed; a pty gets its end-of-file character, `^D`, instead). Writes what fits
    /// now without blocking; the writer thread flushes the rest as the target reads.
    pub fn write(&self, data: &[u8], eof: bool) -> Result<Value> {
        let mut st = self.inner.lock();
        if let Some(why) = &st.error {
            bail!("stdin is closed: {why}");
        }
        if st.fd.is_none() || st.eof {
            bail!("stdin is closed: end of input was already written (eof)");
        }
        let mut data = data.to_vec();
        let pty_eof = eof && self.mode == "pty";
        if pty_eof {
            data.push(0x04);
        }
        if st.pending.len() + data.len() > MAX_PENDING {
            bail!(
                "{} bytes are still pending on stdin (the target is not reading): at most {MAX_PENDING} may wait",
                st.pending.len()
            );
        }
        let mut written = 0usize;
        if st.pending.is_empty() {
            written = write_some(&mut st, &data);
            // The reader went away (EPIPE on this very write): nothing is queued.
            if let Some(why) = &st.error {
                let why = why.clone();
                st.accepted += written as u64;
                drop(st);
                self.inner.wake.notify_all();
                bail!("stdin is closed: {why}");
            }
        }
        st.accepted += data.len() as u64;
        st.pending.extend(&data[written..]);
        if eof && !pty_eof {
            st.eof = true;
            if st.pending.is_empty() {
                st.fd = None;
            }
        }
        // The record is the evidence: a length and a digest, never the bytes.
        let record = json!({
            "bytes": data.len() - usize::from(pty_eof),
            "sha256": crate::memory::ledger::sha256_hex(&data[..data.len() - usize::from(pty_eof)]),
            "eof": eof,
        });
        if st.records.len() < MAX_WRITE_RECORDS {
            st.records.push(record.clone());
        } else {
            st.not_recorded += 1;
        }
        let out = json!({
            "written": written,
            "pending": st.pending.len(),
            "closed": st.fd.is_none(),
            "record": record,
        });
        drop(st);
        self.inner.wake.notify_all();
        Ok(out)
    }
}

impl Drop for InputHandle {
    fn drop(&mut self) {
        let mut st = self.w.inner.lock();
        st.dropped = true;
        st.fd = None;
        st.pending.clear();
        drop(st);
        self.w.inner.wake.notify_all();
    }
}

/// Write as much of `data` as the descriptor takes now (non-blocking). On a write
/// error other than "full" the write end is closed and the error kept.
fn write_some(st: &mut State, data: &[u8]) -> usize {
    let Some(fd) = st.fd.as_ref() else {
        return 0;
    };
    let raw = fd.as_raw_fd();
    let mut done = 0;
    while done < data.len() {
        // SAFETY: `raw` is open while `st.fd` holds it; the slice is valid.
        let n = unsafe { libc::write(raw, data[done..].as_ptr().cast(), data.len() - done) };
        if n > 0 {
            done += n as usize;
            continue;
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            ErrorKind::Interrupted => continue,
            ErrorKind::WouldBlock => break,
            _ => {
                st.error = Some(if e.raw_os_error() == Some(libc::EPIPE) {
                    "the target closed its stdin (EPIPE)".to_string()
                } else {
                    format!("write: {e}")
                });
                st.fd = None;
                st.pending.clear();
                break;
            }
        }
    }
    st.delivered += done as u64;
    done
}

/// The writer thread: flushes `pending` when the target reads, closes the write end
/// after it for `eof`, and ends when the handle is dropped or the write end closed.
fn writer(inner: &Inner) {
    loop {
        let mut st = inner.lock();
        while !st.dropped && st.fd.is_some() && st.pending.is_empty() && !st.eof {
            st = inner.wake.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.dropped || st.fd.is_none() {
            return;
        }
        if st.pending.is_empty() {
            // eof with everything flushed.
            st.fd = None;
            return;
        }
        let chunk: Vec<u8> = st.pending.iter().take(64 * 1024).copied().collect();
        let n = write_some(&mut st, &chunk);
        let queued = st.pending.len();
        st.pending.drain(..n.min(queued));
        if n > 0 || st.fd.is_none() {
            continue;
        }
        // Full: wait (unlocked) for room. The descriptor may be closed meanwhile by a
        // drop; the short timeout and the re-check above end the loop then.
        let raw = st.fd.as_ref().map(AsRawFd::as_raw_fd);
        drop(st);
        if let Some(raw) = raw {
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one pollfd; a stale descriptor only makes poll return early.
            unsafe { libc::poll(&mut pfd, 1, 20) };
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(fd: OwnedFd) -> Vec<u8> {
        let mut f = File::from(fd);
        let mut out = Vec::new();
        f.read_to_end(&mut out).unwrap();
        out
    }

    // A payload many times the pipe's size is accepted without blocking, flushed by
    // the writer thread as the reader drains it, and ends in EOF.
    #[test]
    fn large_text_is_flushed_and_closed_without_blocking() {
        let (read, write) = pipe().unwrap();
        let handle = InputHandle::new("text", write).unwrap();
        let data: Vec<u8> = (0..4 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let started = std::time::Instant::now();
        let out = handle.write(&data, true).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "write blocked");
        assert!(out["pending"].as_u64().unwrap() > 0, "{out}");
        let got = std::thread::spawn(move || read_all(read)).join().unwrap();
        assert_eq!(got.len(), data.len());
        assert!(got == data);
        let st = handle.status();
        assert_eq!(st["closed"], true, "{st}");
        assert_eq!(st["delivered"], data.len() as u64, "{st}");
        assert!(handle.write(b"x", false).is_err(), "written after eof");
    }

    /// Wait (up to 30 s) until the pipe whose write end is `fd` has no reader left. The
    /// read end is close-on-exec, but a process another test forks holds a copy of it
    /// until it execs or exits (several tests fork helpers that never exec and live for
    /// their test): dropping ours closes the pipe only then (#922).
    fn wait_for_no_reader(fd: RawFd) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: 0,
                revents: 0,
            };
            // SAFETY: one pollfd on a descriptor the caller keeps open.
            unsafe { libc::poll(&mut pfd, 1, 20) };
            if pfd.revents & libc::POLLERR != 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the pipe kept a reader 30 s after ours was closed"
            );
        }
    }

    // Dropping the handle closes the write end: a reader sees end of file.
    // #495: a write after the reader closed its end fails and leaves nothing pending.
    #[test]
    fn write_after_the_reader_closed_is_refused_with_nothing_pending() {
        // SAFETY: ignoring SIGPIPE, as petard-control does, so the write sees EPIPE.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let (read, write) = pipe().unwrap();
        let write_fd = write.as_raw_fd();
        let handle = InputHandle::new("pipe", write).unwrap();
        // A copy of the read end that outlives ours a while, as a forked child's does.
        let copy = read.try_clone().unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(copy);
        });
        drop(read);
        wait_for_no_reader(write_fd);
        holder.join().unwrap();
        let err = handle.write(b"x", false).unwrap_err().to_string();
        assert!(err.contains("EPIPE"), "{err}");
        let st = handle.status();
        assert_eq!(st["pending"], 0, "{st}");
        assert_eq!(st["closed"], true, "{st}");
        assert!(handle.write(b"y", false).is_err());
        assert_eq!(handle.status()["pending"], 0);
    }

    // #495: a stdin file is hashed as a stream; a hard-linked one is refused.
    #[test]
    fn stdin_file_is_hashed_streaming_and_hard_links_are_refused() {
        let dir = std::env::temp_dir().join(format!("petard-stdin-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in.bin");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let prepared =
            Prepared::new(StdinSpec::File(File::open(&path).unwrap(), "in.bin".into())).unwrap();
        assert_eq!(prepared.evidence["bytes"], 200_000);
        assert_eq!(
            prepared.evidence["sha256"],
            crate::memory::ledger::sha256_hex(&data)
        );
        std::fs::hard_link(&path, dir.join("other.bin")).unwrap();
        let err = Prepared::new(StdinSpec::File(File::open(&path).unwrap(), "in.bin".into()))
            .err()
            .expect("hard link refused")
            .to_string();
        assert!(err.contains("2 hard links"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // #842: a digest made before the launch is used only while the file is unchanged.
    #[test]
    fn a_prehashed_digest_is_used_only_for_the_same_bytes() {
        let dir = std::env::temp_dir().join(format!("petard-prehash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in.bin");
        let prepare = || {
            Prepared::new(StdinSpec::File(File::open(&path).unwrap(), "in.bin".into()))
                .unwrap()
                .evidence
        };
        std::fs::write(&path, b"first").unwrap();
        prehash_file(File::open(&path).unwrap());
        let stamp = file_stamp(&std::fs::metadata(&path).unwrap());
        assert!(PREHASHED.lock().unwrap().iter().any(|(s, ..)| *s == stamp));
        let ev = prepare();
        assert_eq!(ev["sha256"], crate::memory::ledger::sha256_hex(b"first"));
        assert!(
            !PREHASHED.lock().unwrap().iter().any(|(s, ..)| *s == stamp),
            "the launch took the digest"
        );

        // Rewritten between the hash and the launch: hashed again under the lock.
        prehash_file(File::open(&path).unwrap());
        std::fs::write(&path, b"second, longer").unwrap();
        let ev = prepare();
        assert_eq!(ev["bytes"], 14);
        assert_eq!(
            ev["sha256"],
            crate::memory::ledger::sha256_hex(b"second, longer")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_closes_the_write_end() {
        let (read, write) = pipe().unwrap();
        let handle = InputHandle::new("pipe", write).unwrap();
        handle.write(b"abc", false).unwrap();
        drop(handle);
        assert_eq!(read_all(read), b"abc");
    }

    #[test]
    fn stdin_specs_parse() {
        let none = |_: &str| -> Result<File> { panic!("no file") };
        assert!(matches!(
            StdinSpec::parse(None, none).unwrap(),
            StdinSpec::Null
        ));
        assert!(matches!(
            StdinSpec::parse(Some(&json!("pipe")), none).unwrap(),
            StdinSpec::Pipe
        ));
        assert!(matches!(
            StdinSpec::parse(Some(&json!({ "text": "1 2\n" })), none).unwrap(),
            StdinSpec::Text(t) if t == b"1 2\n"
        ));
        for bad in [
            json!("tty"),
            json!(3),
            json!({ "text": 1 }),
            json!({ "text": "a", "file": "b" }),
        ] {
            assert!(StdinSpec::parse(Some(&bad), none).is_err(), "{bad}");
        }
    }
}
