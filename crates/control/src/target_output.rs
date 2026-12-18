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
use std::sync::atomic::{AtomicUsize, Ordering};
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

    /// Output since the last report (capped), advancing the cursor. A character the
    /// target has only written part of so far is left for the next report (#637),
    /// until the stream is closed: split across two stops, it showed as U+FFFD in both.
    /// Not before, even once the target has exited: a child of it that keeps the pipe
    /// open may still write the rest (#664).
    fn take_new(&mut self, max: usize) -> Option<(String, bool)> {
        let held = if self.closed {
            0
        } else {
            incomplete_utf8_tail(&self.tail)
        };
        let end = self.tail.len() - held;
        let new = self
            .total
            .saturating_sub(held as u64)
            .saturating_sub(self.reported);
        if new == 0 {
            return None;
        }
        self.reported = self.total - held as u64;
        let avail = (new as usize).min(end);
        let take = avail.min(max);
        let mut start = end - take;
        let truncated = (new as usize) > take;
        if truncated {
            // Cut inside a character: start at the next one.
            let skip = self.tail[start..end]
                .iter()
                .take(3)
                .take_while(|&&b| b & 0xC0 == 0x80)
                .count();
            start += skip;
        }
        Some((
            String::from_utf8_lossy(&self.tail[start..end]).into_owned(),
            truncated,
        ))
    }
}

/// Length of the start of a UTF-8 character `bytes` ends with, its other bytes not
/// written yet (0 when it ends on a whole character, or on bytes that are no UTF-8).
fn incomplete_utf8_tail(bytes: &[u8]) -> usize {
    (1..=3.min(bytes.len()))
        .find(|&k| {
            matches!(std::str::from_utf8(&bytes[bytes.len() - k..]),
                Err(e) if e.valid_up_to() == 0 && e.error_len().is_none())
        })
        .unwrap_or(0)
}

#[derive(Default)]
pub struct OutputCapture {
    streams: Mutex<[Stream; 2]>,
    closed: Condvar,
    /// Read end of each pipe, non-blocking, while it is open (#628). Every read of a
    /// pipe happens under this lock and pushes before releasing it, so `sync` and the
    /// reader threads take bytes in order and nothing read is ever left unpushed.
    pipes: Mutex<[Option<File>; 2]>,
    /// `sync` calls waiting for `pipes`: the reader threads let them take it first. The
    /// lock is not fair, and a reader thread draining a pipe a writer keeps full took
    /// it back ahead of a waiting `sync` for tens of milliseconds (#656).
    syncs_waiting: AtomicUsize,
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
                while cap.syncs_waiting.load(Ordering::SeqCst) > 0 {
                    std::thread::sleep(Duration::from_micros(20));
                }
                if !cap.read_available(idx, true) {
                    break;
                }
            });
    }

    /// Read what `idx`'s pipe holds now into its tail. False once the pipe hit EOF or
    /// failed. Only its reader thread (`own`) closes it then and marks it closed: that
    /// thread may be polling the descriptor.
    ///
    /// Bounded (#637): at most the bytes the pipe held on entry (`FIONREAD`) are read,
    /// so a writer that keeps the pipe full (a child Petard does not stop) cannot hold
    /// the lock, and a stop's `sync`, for ever. The reader thread reads at least one
    /// byte, to see EOF; it polls again for the rest.
    fn read_available(&self, idx: usize, own: bool) -> bool {
        let mut pipes = self.pipes_lock();
        let Some(pipe) = pipes[idx].as_mut() else {
            return false;
        };
        let mut queued: libc::c_int = 0;
        // SAFETY: FIONREAD writes one int; the descriptor is open while `pipe` is.
        let rc = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut queued) };
        let mut left = if rc == 0 {
            queued.max(0) as usize
        } else {
            usize::MAX
        };
        if own {
            left = left.max(1);
        }
        let mut buf = [0u8; 8192];
        loop {
            let want = left.min(buf.len());
            if want == 0 {
                return true;
            }
            match pipe.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    left -= n;
                    self.lock()[idx].push(&buf[..n]);
                }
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
        self.syncs_waiting.fetch_add(1, Ordering::SeqCst);
        for idx in 0..2 {
            self.read_available(idx, false);
        }
        self.syncs_waiting.fetch_sub(1, Ordering::SeqCst);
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

    /// #637: a character split across two stops is reported whole by the second one,
    /// not as U+FFFD in both; a closed stream reports what it has.
    #[test]
    fn a_character_split_across_reports_is_reported_whole() {
        let euro = "\u{20ac}".as_bytes();
        let mut st = Stream::default();
        st.push(b"price: ");
        st.push(&euro[..1]);
        assert_eq!(st.take_new(100), Some(("price: ".into(), false)));
        st.push(&euro[1..2]);
        assert_eq!(st.take_new(100), None, "still incomplete");
        st.push(&euro[2..]);
        st.push(b" end\n");
        assert_eq!(st.take_new(100), Some(("\u{20ac} end\n".into(), false)));
        // A cut report starts at a character, not inside one.
        st.push("\u{20ac}\u{20ac}".as_bytes());
        assert_eq!(st.take_new(5), Some(("\u{20ac}".into(), true)));
        // Bytes that are no UTF-8 are not held.
        st.push(b"\xff\x80");
        assert_eq!(st.take_new(100), Some(("\u{fffd}\u{fffd}".into(), false)));
        st.push(&euro[..2]);
        st.closed = true;
        assert_eq!(st.take_new(100), Some(("\u{fffd}".into(), false)));
        assert_eq!(st.take_new(100), None);
    }

    /// #637: one `sync` reads at most what the pipe held when it started, however fast
    /// a writer refills it.
    #[test]
    fn sync_is_bounded_by_what_the_pipe_held() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (out_r, mut out_w) = pipe();
        // SAFETY: both ends are open; a page is the smallest pipe size.
        unsafe {
            libc::fcntl(out_r.as_raw_fd(), libc::F_SETPIPE_SZ, 4096);
            let flags = libc::fcntl(out_r.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(out_r.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        // No reader thread: only `sync` reads.
        let cap = Arc::new(OutputCapture::default());
        cap.pipes_lock()[0] = Some(File::from(out_r));
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                let block = [b'x'; 512];
                while !stop.load(Ordering::Relaxed) {
                    if out_w.write_all(&block).is_err() {
                        break;
                    }
                }
            }
        });
        let mut worst = 0;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(1));
            let before = cap.lock()[0].total;
            cap.sync();
            worst = worst.max(cap.lock()[0].total - before);
        }
        stop.store(true, Ordering::Relaxed);
        cap.pipes_lock()[0] = None;
        writer.join().unwrap();
        assert!(worst > 0, "the writer wrote");
        assert!(worst <= 4096, "one sync read {worst} bytes");
    }

    /// #664: a character split across two writes is held for its rest while the pipe
    /// is open, whoever writes it (a child of the target that outlives it), and a
    /// character left unfinished is reported once the pipe is closed.
    #[test]
    fn a_held_character_is_reported_whole_or_at_eof() {
        use std::io::Write;
        let (out_r, mut out_w) = pipe();
        let cap = OutputCapture::spawn(Some(out_r), None::<OwnedFd>);
        out_w.write_all(b"bye \xe2\x82").unwrap();
        cap.sync();
        assert_eq!(cap.take_new().unwrap()["stdout"]["text"], "bye ");
        assert!(
            cap.take_new().is_none(),
            "held for the rest of the character"
        );
        out_w.write_all(b"\xac \xe2").unwrap();
        cap.sync();
        assert_eq!(cap.take_new().unwrap()["stdout"]["text"], "\u{20ac} ");
        drop(out_w);
        cap.settle(Duration::from_secs(2));
        assert_eq!(cap.take_new().unwrap()["stdout"]["text"], "\u{fffd}");
    }

    /// #656: a `sync` is not kept waiting by the reader thread while a writer keeps
    /// the pipe full.
    #[test]
    fn sync_is_not_starved_by_the_reader_thread() {
        sync_is_not_starved_by_the_reader_thread_with(Duration::from_secs(1));
    }

    /// The same with the tight bound (#892). Ignored: wall-clock latency is only
    /// meaningful without other tests competing for the CPUs. On an idle Linux machine:
    /// `cargo test -p petard-control -- --ignored --test-threads=1 sync_is_not_starved_by_the_reader_thread_is_tight`.
    #[test]
    #[ignore = "latency check: run alone on an idle machine (#892)"]
    fn sync_is_not_starved_by_the_reader_thread_is_tight_on_an_idle_machine() {
        sync_is_not_starved_by_the_reader_thread_with(Duration::from_millis(50));
    }

    /// The worst of 300 `sync` calls against a full pipe takes under `quick`.
    fn sync_is_not_starved_by_the_reader_thread_with(quick: Duration) {
        use std::io::Write;
        use std::sync::atomic::AtomicBool;
        let (out_r, mut out_w) = pipe();
        let cap = OutputCapture::spawn(Some(out_r), None::<OwnedFd>);
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                let block = [b'x'; 4096];
                while !stop.load(Ordering::Relaxed) {
                    if out_w.write_all(&block).is_err() {
                        break;
                    }
                }
            }
        });
        let mut worst = Duration::ZERO;
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(1));
            let started = std::time::Instant::now();
            cap.sync();
            worst = worst.max(started.elapsed());
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        cap.settle(Duration::from_secs(2));
        // A starved `sync` waited for tens of milliseconds at a time, every time
        // (#664); the normal test's second is for a loaded CI runner (#892).
        assert!(worst < quick, "worst sync {worst:?}");
    }
}
