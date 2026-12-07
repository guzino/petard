// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bounded capture of a launched target's stdout and stderr.
//!
//! One reader thread per pipe drains it into a tail buffer, so a chatty target never
//! blocks on a full pipe and the agent can see what it printed. Each stream also keeps
//! a "reported" cursor: stop results carry only output that is new since the last one.

use serde_json::{json, Value};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Bytes kept per stream; older output is dropped (and counted).
pub const TAIL_BYTES: usize = 64 * 1024;
/// Most new bytes a stop result carries per stream.
pub const REPORT_BYTES: usize = 4 * 1024;

#[derive(Default)]
struct Stream {
    tail: Vec<u8>,
    /// Bytes ever received.
    total: u64,
    /// `total` at the last report.
    reported: u64,
    closed: bool,
}

impl Stream {
    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > TAIL_BYTES {
            let cut = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..cut);
        }
    }

    /// Last `max` bytes as text, and whether older bytes were dropped.
    fn last(&self, max: usize) -> (String, bool) {
        let start = self.tail.len().saturating_sub(max);
        let dropped = self.total > (self.tail.len() - start) as u64;
        (
            String::from_utf8_lossy(&self.tail[start..]).into_owned(),
            dropped,
        )
    }

    /// Output since the last report (capped), advancing the cursor.
    fn take_new(&mut self, max: usize) -> Option<(String, bool)> {
        let new = self.total.saturating_sub(self.reported);
        if new == 0 {
            return None;
        }
        self.reported = self.total;
        let avail = (new as usize).min(self.tail.len());
        let take = avail.min(max);
        let start = self.tail.len() - take;
        let truncated = (new as usize) > take;
        Some((
            String::from_utf8_lossy(&self.tail[start..]).into_owned(),
            truncated,
        ))
    }
}

#[derive(Default)]
pub struct OutputCapture {
    streams: Mutex<[Stream; 2]>,
    closed: Condvar,
    /// Read end of each pipe, non-blocking, while it is open (#628). Every read of a
    /// pipe happens under this lock and pushes before releasing it, so `sync` and the
    /// reader threads take bytes in order and nothing read is ever left unpushed.
    pipes: Mutex<[Option<File>; 2]>,
}

impl OutputCapture {
    /// Start draining `stdout` and `stderr` on two background threads.
    pub fn spawn(
        stdout: Option<impl Into<OwnedFd>>,
        stderr: Option<impl Into<OwnedFd>>,
    ) -> Arc<Self> {
        let cap = Arc::new(Self::default());
        Self::drain(&cap, 0, stdout.map(Into::into));
        Self::drain(&cap, 1, stderr.map(Into::into));
        cap
    }

    fn drain(cap: &Arc<Self>, idx: usize, pipe: Option<OwnedFd>) {
        let Some(pipe) = pipe else {
            cap.lock()[idx].closed = true;
            return;
        };
        let fd = pipe.as_raw_fd();
        // SAFETY: `fd` is open and owned by `pipe`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        cap.pipes_lock()[idx] = Some(File::from(pipe));
        let cap = Arc::clone(cap);
        let _ = std::thread::Builder::new()
            .name(format!(
                "target-{}",
                if idx == 0 { "stdout" } else { "stderr" }
            ))
            .spawn(move || loop {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd; `fd` stays open until this thread closes it
                // below (`sync` never closes a pipe).
                let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                if rc < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    break;
                }
                if !cap.read_available(idx, true) {
                    break;
                }
            });
    }

    /// Read what `idx`'s pipe holds now into its tail. False once the pipe hit EOF or
    /// failed. Only its reader thread (`own`) closes it then and marks it closed: that
    /// thread may be polling the descriptor.
    fn read_available(&self, idx: usize, own: bool) -> bool {
        let mut pipes = self.pipes_lock();
        let Some(pipe) = pipes[idx].as_mut() else {
            return false;
        };
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.lock()[idx].push(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if !own {
            return false;
        }
        pipes[idx] = None;
        self.lock()[idx].closed = true;
        self.closed.notify_all();
        false
    }

    /// Take everything already written to the pipes into the tails (#628). With the
    /// target stopped, that is all it printed before the stop, which the reader threads
    /// may not have reached yet: an `exiting` stop's last line, most of all.
    pub fn sync(&self) {
        for idx in 0..2 {
            self.read_available(idx, false);
        }
    }

    fn pipes_lock(&self) -> std::sync::MutexGuard<'_, [Option<File>; 2]> {
        self.pipes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Stream; 2]> {
        self.streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// After the target exits, wait briefly for both pipes to hit EOF so the last
    /// buffered output (flushed at exit) is in the tail.
    pub fn settle(&self, timeout: Duration) {
        let guard = self.lock();
        let _ = self
            .closed
            .wait_timeout_while(guard, timeout, |s| !(s[0].closed && s[1].closed));
    }

    /// `{"stdout": .., "stderr": ..}` with only output new since the last report, or
    /// `None` when nothing new arrived.
    pub fn take_new(&self) -> Option<Value> {
        let mut s = self.lock();
        let out = s[0].take_new(REPORT_BYTES);
        let err = s[1].take_new(REPORT_BYTES);
        if out.is_none() && err.is_none() {
            return None;
        }
        let field = |v: Option<(String, bool)>| match v {
            Some((text, truncated)) => json!({ "text": text, "truncated": truncated }),
            None => Value::Null,
        };
        Some(json!({ "stdout": field(out), "stderr": field(err) }))
    }

    /// Tail of both streams for `read_output`.
    pub fn snapshot(&self, max: usize) -> Value {
        let max = max.clamp(1, TAIL_BYTES);
        let s = self.lock();
        let stream = |st: &Stream| {
            let (text, dropped) = st.last(max);
            json!({
                "text": text,
                "total_bytes": st.total,
                "truncated": dropped,
                "closed": st.closed,
            })
        };
        json!({ "stdout": stream(&s[0]), "stderr": stream(&s[1]) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails_are_bounded_and_reports_only_carry_new_output() {
        let mut st = Stream::default();
        st.push(b"hello ");
        assert_eq!(st.take_new(100), Some(("hello ".into(), false)));
        assert_eq!(st.take_new(100), None);
        st.push(&vec![b'x'; TAIL_BYTES + 10]);
        assert_eq!(st.tail.len(), TAIL_BYTES);
        let (text, truncated) = st.take_new(16).unwrap();
        assert_eq!(text.len(), 16);
        assert!(truncated);
        let (_, dropped) = st.last(TAIL_BYTES);
        assert!(dropped, "older bytes were dropped from the tail");
    }

    /// A pipe pair: (read end, write end).
    fn pipe() -> (OwnedFd, File) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for both descriptors, which are then owned here.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both were just opened and nothing else owns them.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    #[test]
    fn capture_drains_pipes_and_settles_on_eof() {
        use std::io::Write;
        let (out_r, mut out_w) = pipe();
        let (err_r, mut err_w) = pipe();
        let cap = OutputCapture::spawn(Some(out_r), Some(err_r));
        out_w.write_all(b"out 1\n").unwrap();
        err_w.write_all(b"err\n").unwrap();
        drop((out_w, err_w));
        cap.settle(Duration::from_secs(2));
        let snap = cap.snapshot(1024);
        assert_eq!(snap["stdout"]["text"], "out 1\n");
        assert_eq!(snap["stderr"]["text"], "err\n");
        assert_eq!(snap["stdout"]["closed"], true);
        let new = cap.take_new().unwrap();
        assert_eq!(new["stdout"]["text"], "out 1\n");
        assert!(cap.take_new().is_none());
    }

    /// #628: what was written before `sync` is in the tail when it returns, whether or
    /// not the reader thread got to it, in order, and the pipe stays open.
    #[test]
    fn sync_takes_everything_already_written() {
        use std::io::Write;
        let (out_r, mut out_w) = pipe();
        let cap = OutputCapture::spawn(Some(out_r), None::<OwnedFd>);
        let mut want = String::new();
        for i in 0..2000 {
            let line = format!("line {i}\n");
            out_w.write_all(line.as_bytes()).unwrap();
            want.push_str(&line);
            if i % 97 == 0 {
                cap.sync();
                let snap = cap.snapshot(TAIL_BYTES);
                assert!(snap["stdout"]["text"].as_str().unwrap().ends_with(&line));
            }
        }
        cap.sync();
        let snap = cap.snapshot(TAIL_BYTES);
        assert_eq!(snap["stdout"]["text"], want.as_str());
        assert_eq!(snap["stdout"]["closed"], false);
        drop(out_w);
        cap.settle(Duration::from_secs(2));
        assert_eq!(cap.snapshot(16)["stdout"]["closed"], true);
    }
}
