// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bounded capture of a launched target's stdout and stderr.
//!
//! One reader thread per pipe drains it into a tail buffer, so a chatty target never
//! blocks on a full pipe and the agent can see what it printed. Each stream also keeps
//! a "reported" cursor: stop results carry only output that is new since the last one.

use serde_json::{json, Value};
use std::io::Read;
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
}

impl OutputCapture {
    /// Start draining `stdout` and `stderr` on two background threads.
    pub fn spawn(
        stdout: Option<impl Read + Send + 'static>,
        stderr: Option<impl Read + Send + 'static>,
    ) -> Arc<Self> {
        let cap = Arc::new(Self::default());
        Self::drain(&cap, 0, stdout);
        Self::drain(&cap, 1, stderr);
        cap
    }

    fn drain(cap: &Arc<Self>, idx: usize, pipe: Option<impl Read + Send + 'static>) {
        let Some(mut pipe) = pipe else {
            cap.lock()[idx].closed = true;
            return;
        };
        let cap = Arc::clone(cap);
        let _ = std::thread::Builder::new()
            .name(format!(
                "target-{}",
                if idx == 0 { "stdout" } else { "stderr" }
            ))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => cap.lock()[idx].push(&buf[..n]),
                    }
                }
                cap.lock()[idx].closed = true;
                cap.closed.notify_all();
            });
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
    use std::io::Cursor;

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

    #[test]
    fn capture_drains_pipes_and_settles_on_eof() {
        let cap = OutputCapture::spawn(
            Some(Cursor::new(b"out 1\n".to_vec())),
            Some(Cursor::new(b"err\n".to_vec())),
        );
        cap.settle(Duration::from_secs(2));
        let snap = cap.snapshot(1024);
        assert_eq!(snap["stdout"]["text"], "out 1\n");
        assert_eq!(snap["stderr"]["text"], "err\n");
        assert_eq!(snap["stdout"]["closed"], true);
        let new = cap.take_new().unwrap();
        assert_eq!(new["stdout"]["text"], "out 1\n");
        assert!(cap.take_new().is_none());
    }
}
