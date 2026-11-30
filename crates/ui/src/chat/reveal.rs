// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Incremental reveal engine for assistant text responses in the Agents chat stream.
//!
//! Historical messages present when a session is first observed appear immediately in full.
//! Newly finalized assistant responses (placeholder -> final, or a brand-new assistant
//! message arriving in an already-seeded session) reveal progressively at natural word
//! boundaries with adaptive velocity, a subtle streaming indicator, and a one-click `Skip`
//! action. If a host later streams incremental deltas into `ChatMessage.text`, the engine
//! catches up smoothly from the previously revealed offset.
//!
//! Honors `crate::motion::reduce_motion()` (`PETARD_UI_REDUCE_MOTION=1`): when reduced
//! motion is active, all responses render immediately without animation.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Target repaint interval (~60 Hz) while an assistant response is actively revealing.
pub const REVEAL_REPAINT: Duration = Duration::from_millis(16);
/// Baseline prose reveal speed (characters per second) for short responses.
const MIN_CHARS_PER_SEC: f32 = 220.0;
/// Upper bound on adaptive reveal speed (characters per second) for very long responses.
const MAX_CHARS_PER_SEC: f32 = 3200.0;
/// Target catch-up horizon (seconds) so long responses finish smoothly without dragging.
const TARGET_CATCHUP_SECS: f32 = 0.75;
/// Initial burst (in characters) painted on the very first reveal frame so the first words
/// appear immediately instead of a blank frame.
const INITIAL_BURST_CHARS: usize = 18;
/// Max lookahead bytes when snapping a cut forward to a clean word boundary.
const WORD_SNAP_MAX_BYTES: usize = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryState {
    /// Message is currently a placeholder / in-progress turn; when real text arrives it will
    /// start revealing from byte 0.
    Pending,
    /// Message is actively revealing from `revealed_bytes` toward `target_len`.
    Revealing {
        revealed_bytes: usize,
        target_len: usize,
        last_tick: Instant,
    },
    /// Message has finished revealing up to `len` bytes.
    Complete { len: usize },
}

/// Snapshot of what the stream should render for one assistant message on the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevealSlice<'a> {
    pub text: &'a str,
    pub revealing: bool,
}

/// Per-stream incremental reveal state.
#[derive(Debug, Clone, Default)]
pub struct RevealTracker {
    session_id: Option<String>,
    seeded: bool,
    entries: HashMap<String, EntryState>,
}

impl RevealTracker {
    /// Resets tracking when the user switches to a different chat session.
    pub fn sync_session(&mut self, session_id: &str) {
        if self.session_id.as_deref() != Some(session_id) {
            self.session_id = Some(session_id.to_string());
            self.seeded = false;
            self.entries.clear();
        }
    }

    /// True if any tracked message is still revealing.
    pub fn has_active(&self) -> bool {
        self.entries
            .values()
            .any(|e| matches!(e, EntryState::Revealing { .. }))
    }

    /// Immediately reveals one message to 100% (e.g. when the user clicks `Skip`).
    pub fn finish_key(&mut self, key: &str) {
        if let Some(entry) = self.entries.get_mut(key) {
            if let EntryState::Revealing { target_len, .. } = *entry {
                *entry = EntryState::Complete { len: target_len };
            }
        }
    }

    /// Synchronizes tracker state against the current transcript before rendering a frame.
    ///
    /// `items` yields `(key, is_assistant, is_in_progress, text)` for every visible message in
    /// transcript order.
    pub fn prepare_frame<'a>(
        &mut self,
        session_id: &str,
        items: impl IntoIterator<Item = (String, bool, bool, &'a str)>,
        now: Instant,
        reduce_motion: bool,
    ) {
        self.sync_session(session_id);
        let collected: Vec<(String, bool, bool, &'a str)> = items.into_iter().collect();
        if collected.is_empty() {
            self.entries.clear();
            self.seeded = false;
            return;
        }

        let live_keys: HashSet<&str> = collected.iter().map(|(k, _, _, _)| k.as_str()).collect();
        self.entries.retain(|k, _| live_keys.contains(k.as_str()));

        let last_assistant_pos = collected.iter().rposition(|(_, is_asst, _, _)| *is_asst);

        if !self.seeded {
            // First frame for this session: seed existing completed messages immediately so
            // historical transcripts never replay.
            self.seeded = true;
            for (key, is_asst, in_progress, text) in collected {
                if !is_asst {
                    continue;
                }
                if in_progress {
                    self.entries.insert(key, EntryState::Pending);
                } else {
                    self.entries
                        .insert(key, EntryState::Complete { len: text.len() });
                }
            }
            return;
        }

        for (idx, (key, is_asst, in_progress, text)) in collected.into_iter().enumerate() {
            if !is_asst {
                continue;
            }
            let is_latest = Some(idx) == last_assistant_pos;
            if in_progress {
                self.entries.insert(key, EntryState::Pending);
                continue;
            }
            if reduce_motion || text.is_empty() || !is_latest {
                self.entries
                    .insert(key, EntryState::Complete { len: text.len() });
                continue;
            }

            let next = match self.entries.get(&key) {
                None | Some(EntryState::Pending) => {
                    let initial = advance_bytes_by_chars(text, 0, INITIAL_BURST_CHARS);
                    if initial >= text.len() {
                        EntryState::Complete { len: text.len() }
                    } else {
                        EntryState::Revealing {
                            revealed_bytes: initial,
                            target_len: text.len(),
                            last_tick: now,
                        }
                    }
                }
                Some(EntryState::Complete { len }) => {
                    if text.len() > *len {
                        // Text grew (e.g., incremental streaming delta from host).
                        let start = floor_char_boundary(text, *len);
                        let step = advance_bytes_by_chars(text, start, INITIAL_BURST_CHARS);
                        if step >= text.len() {
                            EntryState::Complete { len: text.len() }
                        } else {
                            EntryState::Revealing {
                                revealed_bytes: step,
                                target_len: text.len(),
                                last_tick: now,
                            }
                        }
                    } else {
                        EntryState::Complete { len: text.len() }
                    }
                }
                Some(EntryState::Revealing {
                    revealed_bytes,
                    last_tick,
                    ..
                }) => {
                    let cur = floor_char_boundary(text, (*revealed_bytes).min(text.len()));
                    let dt = now.saturating_duration_since(*last_tick).as_secs_f32();
                    if cur >= text.len() {
                        EntryState::Complete { len: text.len() }
                    } else if dt <= 0.0 {
                        EntryState::Revealing {
                            revealed_bytes: cur,
                            target_len: text.len(),
                            last_tick: *last_tick,
                        }
                    } else {
                        let remaining_chars = text[cur..].chars().count() as f32;
                        let cps = (remaining_chars / TARGET_CATCHUP_SECS)
                            .clamp(MIN_CHARS_PER_SEC, MAX_CHARS_PER_SEC);
                        let delta_chars = ((cps * dt).ceil() as usize).max(1);
                        let next_bytes = advance_bytes_by_chars(text, cur, delta_chars);
                        if next_bytes >= text.len() {
                            EntryState::Complete { len: text.len() }
                        } else {
                            EntryState::Revealing {
                                revealed_bytes: next_bytes,
                                target_len: text.len(),
                                last_tick: now,
                            }
                        }
                    }
                }
            };
            self.entries.insert(key, next);
        }
    }

    /// Returns the visible text slice for `key` on the current frame and whether it is still
    /// actively revealing.
    pub fn slice<'a>(&self, key: &str, full_text: &'a str) -> RevealSlice<'a> {
        match self.entries.get(key) {
            Some(EntryState::Revealing { revealed_bytes, .. })
                if *revealed_bytes < full_text.len() =>
            {
                let cut = markdown_safe_prefix_end(full_text, *revealed_bytes);
                if cut >= full_text.len() {
                    RevealSlice {
                        text: full_text,
                        revealing: false,
                    }
                } else {
                    RevealSlice {
                        text: &full_text[..cut],
                        revealing: true,
                    }
                }
            }
            _ => RevealSlice {
                text: full_text,
                revealing: false,
            },
        }
    }
}

/// Floors `byte_idx` to the nearest valid UTF-8 char boundary in `s`.
fn floor_char_boundary(s: &str, byte_idx: usize) -> usize {
    let mut i = byte_idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Advances `start_byte` forward by `chars` Unicode scalar values, snapping slightly forward
/// (up to `WORD_SNAP_MAX_BYTES`) to a clean whitespace/newline boundary so words appear whole.
fn advance_bytes_by_chars(s: &str, start_byte: usize, chars: usize) -> usize {
    let start = floor_char_boundary(s, start_byte);
    if start >= s.len() {
        return s.len();
    }
    let mut end = s.len();
    for (seen, (rel, ch)) in s[start..].char_indices().enumerate() {
        if seen + 1 >= chars {
            end = start + rel + ch.len_utf8();
            break;
        }
    }
    if end >= s.len() {
        return s.len();
    }
    snap_to_word_boundary(s, end)
}

/// If `end` falls mid-word, nudges it forward by at most `WORD_SNAP_MAX_BYTES` to the end of
/// the current word so prose does not stutter mid-letter.
fn snap_to_word_boundary(s: &str, end: usize) -> usize {
    let end = floor_char_boundary(s, end);
    if end >= s.len() {
        return s.len();
    }
    let rest = &s[end..];
    // Already right before whitespace or punctuation.
    if let Some(next_ch) = rest.chars().next() {
        if next_ch.is_whitespace() {
            return end;
        }
    }
    for (rel, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            return end + rel;
        }
        let scanned = rel + ch.len_utf8();
        if scanned > WORD_SNAP_MAX_BYTES {
            break;
        }
    }
    // If the rest of the string fits inside the snap window, finish cleanly.
    if rest.len() <= WORD_SNAP_MAX_BYTES {
        return s.len();
    }
    end
}

/// Returns a safe UTF-8 byte end <= `s.len()` for Markdown rendering so dangling inline
/// markers (`*`, `_`, `` ` ``, `[`) at the very tip of a partial prose slice do not flash as
/// raw syntax for a single frame. Inside an open fenced code block, characters are kept as-is.
pub fn markdown_safe_prefix_end(s: &str, raw_end: usize) -> usize {
    let mut end = floor_char_boundary(s, raw_end);
    if end == 0 || end >= s.len() {
        return end;
    }
    let prefix = &s[..end];
    let in_code_fence = prefix
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count()
        % 2
        == 1;
    if in_code_fence {
        return end;
    }
    while end > 0 {
        let last = s[..end].chars().next_back();
        match last {
            Some('*' | '_' | '`' | '[') => {
                end -= 1;
            }
            _ => break,
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_seeds_existing_history_without_replaying() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        let text = "Existing historical answer with **markdown** and `code`.";
        tracker.prepare_frame("s1", [("id:2".into(), true, false, text)], t0, false);

        assert!(!tracker.has_active());
        let sl = tracker.slice("id:2", text);
        assert!(!sl.revealing);
        assert_eq!(sl.text, text);
    }

    #[test]
    fn placeholder_to_final_triggers_incremental_reveal_and_completes() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_frame(
            "s1",
            [("id:2".into(), true, true, "Running model...")],
            t0,
            false,
        );
        assert!(!tracker.has_active());

        let final_text = "Diagnosis complete: the buffer overflow happened in `window_push` \
            because `head` wrapped past `WINDOW_CAP`. Patched the modulo arithmetic and verified \
            with `cargo test`.";
        let t1 = t0 + Duration::from_millis(200);
        tracker.prepare_frame("s1", [("id:2".into(), true, false, final_text)], t1, false);
        assert!(tracker.has_active());

        let sl1 = tracker.slice("id:2", final_text);
        assert!(sl1.revealing);
        assert!(!sl1.text.is_empty());
        assert!(sl1.text.len() < final_text.len());

        // Advance several frames and confirm monotonic growth to 100%.
        let mut prev_len = sl1.text.len();
        let mut now = t1;
        for _ in 0..40 {
            now += Duration::from_millis(60);
            tracker.prepare_frame("s1", [("id:2".into(), true, false, final_text)], now, false);
            let sl = tracker.slice("id:2", final_text);
            assert!(sl.text.len() >= prev_len);
            prev_len = sl.text.len();
            if !sl.revealing {
                break;
            }
        }
        assert!(!tracker.has_active());
        assert_eq!(tracker.slice("id:2", final_text).text, final_text);
    }

    #[test]
    fn new_assistant_message_after_seed_reveals_incrementally() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        // Frame 1: user message + local placeholder with id 0.
        tracker.prepare_frame(
            "s1",
            [
                ("idx:0".into(), false, false, "Fix bug"),
                ("idx:1".into(), true, true, "Sending..."),
            ],
            t0,
            false,
        );
        // Frame 2: host replaces with real ids.
        let reply =
            "I inspected the live registers and patched the off-by-one constant in `bugsum.c`.";
        let t1 = t0 + Duration::from_millis(100);
        tracker.prepare_frame(
            "s1",
            [
                ("id:10".into(), false, false, "Fix bug"),
                ("id:11".into(), true, false, reply),
            ],
            t1,
            false,
        );
        assert!(tracker.has_active());
        let sl = tracker.slice("id:11", reply);
        assert!(sl.revealing);
        assert!(sl.text.len() < reply.len());
    }

    #[test]
    fn skip_and_reduce_motion_complete_immediately() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_frame("s1", [("id:1".into(), true, true, "Working...")], t0, false);

        let reply =
            "A long enough response that will definitely require multiple frames to reveal.";
        tracker.prepare_frame("s1", [("id:1".into(), true, false, reply)], t0, false);
        assert!(tracker.has_active());

        tracker.finish_key("id:1");
        assert!(!tracker.has_active());
        assert_eq!(tracker.slice("id:1", reply).text, reply);

        // With reduce_motion = true, a fresh response completes immediately.
        let reply2 = "Another long response that must appear immediately when motion is reduced.";
        tracker.prepare_frame(
            "s1",
            [
                ("id:1".into(), true, false, reply),
                ("id:2".into(), true, false, reply2),
            ],
            t0 + Duration::from_millis(50),
            true,
        );
        assert!(!tracker.has_active());
        assert_eq!(tracker.slice("id:2", reply2).text, reply2);
    }

    #[test]
    fn long_response_catches_up_within_reasonable_time() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_frame("s1", [("id:1".into(), true, true, "Working...")], t0, false);

        let long_reply = "Inspecting stack frame and heap guard bytes. ".repeat(120);
        assert!(long_reply.len() > 5000);
        let mut now = t0 + Duration::from_millis(16);
        tracker.prepare_frame(
            "s1",
            [("id:1".into(), true, false, long_reply.as_str())],
            now,
            false,
        );
        assert!(tracker.has_active());

        // Simulate 4 seconds of 60fps frames; adaptive velocity must finish well within 4s.
        for _ in 0..250 {
            now += Duration::from_millis(16);
            tracker.prepare_frame(
                "s1",
                [("id:1".into(), true, false, long_reply.as_str())],
                now,
                false,
            );
            if !tracker.has_active() {
                break;
            }
        }
        assert!(
            !tracker.has_active(),
            "long response should finish within 4 seconds"
        );
        assert_eq!(tracker.slice("id:1", &long_reply).text, long_reply);
    }

    #[test]
    fn multibyte_utf8_and_markdown_boundaries_never_panic() {
        let text = "🦀 **日本語テスト** — checking `0x401000` → done!\n```rust\nlet x = *ptr;\n```";
        for i in 0..=text.len() {
            let cut = markdown_safe_prefix_end(text, i);
            assert!(text.is_char_boundary(cut));
            let _ = &text[..cut];
            let adv = advance_bytes_by_chars(text, i, 5);
            assert!(text.is_char_boundary(adv));
            let _ = &text[..adv];
        }
        // Outside code fence: trailing `**` is trimmed so raw asterisks don't flash.
        let raw_bold = "Hello **world**";
        let cut = markdown_safe_prefix_end(raw_bold, 8); // "Hello **"
        assert_eq!(&raw_bold[..cut], "Hello ");

        // Inside code fence: `*` is kept as valid code.
        let code = "```c\nint x = *p;\n```";
        let star_end = code.find('*').unwrap() + 1;
        let cut_code = markdown_safe_prefix_end(code, star_end);
        assert_eq!(cut_code, star_end);
    }

    #[test]
    fn growing_text_continues_revealing_smoothly() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_frame("s1", [("id:1".into(), true, true, "Working...")], t0, false);

        let chunk1 = "First chunk of streamed text.";
        tracker.prepare_frame("s1", [("id:1".into(), true, false, chunk1)], t0, false);
        // Finish chunk 1.
        let t1 = t0 + Duration::from_secs(2);
        tracker.prepare_frame("s1", [("id:1".into(), true, false, chunk1)], t1, false);
        assert!(!tracker.has_active());

        // Host appends chunk 2 -> resumes revealing from chunk 1's end.
        let chunk2 = "First chunk of streamed text. Second chunk arrives with much more detail about the fix.";
        let t2 = t1 + Duration::from_millis(50);
        tracker.prepare_frame("s1", [("id:1".into(), true, false, chunk2)], t2, false);
        assert!(tracker.has_active());
        let sl = tracker.slice("id:1", chunk2);
        assert!(sl.revealing);
        assert!(sl.text.len() >= chunk1.len());
        assert!(sl.text.len() < chunk2.len());
    }

    #[test]
    fn session_switch_seeds_new_session_without_replaying_history() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_frame(
            "s1",
            [("id:1".into(), true, false, "Old session")],
            t0,
            false,
        );

        let other = "History from another session that must appear immediately.";
        tracker.prepare_frame("s2", [("id:9".into(), true, false, other)], t0, false);
        assert!(!tracker.has_active());
        assert_eq!(tracker.slice("id:9", other).text, other);
    }
}
