// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Incremental word-chunk reveal engine for assistant responses and live round explanations.
//!
//! Historical messages and rounds present when a session is first observed appear immediately in
//! full. Newly arriving round explanations (even while a turn is `in_progress`) and newly
//! finalized assistant responses reveal progressively in discrete, readable chunks of whole words
//! at a comfortable reading cadence, with a subtle typing indicator and one-click `Skip`.
//! When a newer round arrives, prior rounds complete immediately so they collapse cleanly.
//!
//! Honors `crate::motion::reduce_motion()` (`PETARD_UI_REDUCE_MOTION=1`): when reduced
//! motion is active, all responses and rounds render immediately without animation.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Target repaint interval (~60 Hz) while an assistant response or round is actively revealing.
pub const REVEAL_REPAINT: Duration = Duration::from_millis(16);
/// Cadence between word-chunk steps for live round explanations (~18 ticks/sec).
const ROUND_TICK_INTERVAL: Duration = Duration::from_millis(55);
/// Cadence between word-chunk steps for final assistant responses (~24 ticks/sec).
const FINAL_TICK_INTERVAL: Duration = Duration::from_millis(42);
/// Baseline words revealed per tick for short/medium explanations (readable chunk of words).
const MIN_WORDS_PER_CHUNK: usize = 2;
/// Upper bound on words per tick for long round explanations.
const MAX_ROUND_WORDS_PER_CHUNK: usize = 10;
/// Upper bound on words per tick for very long final responses.
const MAX_FINAL_WORDS_PER_CHUNK: usize = 24;
/// Soft catch-up horizon (seconds) for long round explanations.
const ROUND_TARGET_CATCHUP_SECS: f32 = 2.6;
/// Soft catch-up horizon (seconds) for long final responses.
const FINAL_TARGET_CATCHUP_SECS: f32 = 1.6;
/// Initial opening phrase revealed on the first frame so a newly arrived round never starts blank.
const INITIAL_BURST_WORDS: usize = 4;
/// Max characters consumed inside a single unbroken non-whitespace token (e.g. URL/hex dump).
const MAX_UNBROKEN_TOKEN_CHARS: usize = 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevealPace {
    RoundExplanation,
    FinalResponse,
}

impl RevealPace {
    fn tick_interval(self) -> Duration {
        match self {
            RevealPace::RoundExplanation => ROUND_TICK_INTERVAL,
            RevealPace::FinalResponse => FINAL_TICK_INTERVAL,
        }
    }

    fn max_words_per_chunk(self) -> usize {
        match self {
            RevealPace::RoundExplanation => MAX_ROUND_WORDS_PER_CHUNK,
            RevealPace::FinalResponse => MAX_FINAL_WORDS_PER_CHUNK,
        }
    }

    fn catchup_secs(self) -> f32 {
        match self {
            RevealPace::RoundExplanation => ROUND_TARGET_CATCHUP_SECS,
            RevealPace::FinalResponse => FINAL_TARGET_CATCHUP_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryState {
    /// Message is currently a placeholder / in-progress turn; when real text arrives it will
    /// start revealing from byte 0.
    Pending,
    /// Entry is actively revealing in word chunks from `revealed_bytes` toward `target_len`.
    Revealing {
        revealed_bytes: usize,
        target_len: usize,
        last_tick: Instant,
        pace: RevealPace,
    },
    /// Entry has finished revealing up to `len` bytes.
    Complete { len: usize },
}

/// Snapshot of what the stream should render for one assistant message or round on the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevealSlice<'a> {
    pub text: &'a str,
    pub revealing: bool,
}

/// Per-stream incremental reveal state (covers both final responses and per-round explanations).
#[derive(Debug, Clone, Default)]
pub struct RevealTracker {
    session_id: Option<String>,
    seeded: bool,
    rounds_seeded: bool,
    entries: HashMap<String, EntryState>,
    round_entries: HashMap<String, EntryState>,
}

impl RevealTracker {
    /// Resets tracking when the user switches to a different chat session.
    pub fn sync_session(&mut self, session_id: &str) {
        if self.session_id.as_deref() != Some(session_id) {
            self.session_id = Some(session_id.to_string());
            self.seeded = false;
            self.rounds_seeded = false;
            self.entries.clear();
            self.round_entries.clear();
        }
    }

    /// True if any tracked message or round explanation is still revealing.
    pub fn has_active(&self) -> bool {
        self.entries
            .values()
            .chain(self.round_entries.values())
            .any(|e| matches!(e, EntryState::Revealing { .. }))
    }

    /// Immediately reveals one message or round explanation to 100% (e.g. `Skip` or auto-collapse).
    pub fn finish_key(&mut self, key: &str) {
        for map in [&mut self.entries, &mut self.round_entries] {
            if let Some(entry) = map.get_mut(key) {
                if let EntryState::Revealing { target_len, .. } = *entry {
                    *entry = EntryState::Complete { len: target_len };
                }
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
            self.round_entries.clear();
            self.seeded = false;
            self.rounds_seeded = false;
            return;
        }

        let live_keys: HashSet<&str> = collected.iter().map(|(k, _, _, _)| k.as_str()).collect();
        self.entries.retain(|k, _| live_keys.contains(k.as_str()));

        let last_assistant_pos = collected.iter().rposition(|(_, is_asst, _, _)| *is_asst);

        if !self.seeded {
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

            let next = step_entry(self.entries.get(&key), text, now, RevealPace::FinalResponse);
            self.entries.insert(key, next);
        }
    }

    /// Synchronizes per-round explanation reveal state before rendering a frame.
    ///
    /// `rounds` yields `(round_key, is_active_latest, text)`.
    pub fn prepare_rounds<'a>(
        &mut self,
        session_id: &str,
        rounds: impl IntoIterator<Item = (String, bool, &'a str)>,
        now: Instant,
        reduce_motion: bool,
    ) {
        self.sync_session(session_id);
        let collected: Vec<(String, bool, &'a str)> = rounds.into_iter().collect();
        let live_keys: HashSet<&str> = collected.iter().map(|(k, _, _)| k.as_str()).collect();
        self.round_entries
            .retain(|k, _| live_keys.contains(k.as_str()));

        if !self.rounds_seeded {
            self.rounds_seeded = true;
            for (key, is_active_latest, text) in collected {
                if is_active_latest && !reduce_motion && !text.is_empty() {
                    let next = step_entry(None, text, now, RevealPace::RoundExplanation);
                    self.round_entries.insert(key, next);
                } else {
                    self.round_entries
                        .insert(key, EntryState::Complete { len: text.len() });
                }
            }
            return;
        }

        for (key, is_active_latest, text) in collected {
            if reduce_motion || text.is_empty() || !is_active_latest {
                self.round_entries
                    .insert(key, EntryState::Complete { len: text.len() });
                continue;
            }
            let next = step_entry(
                self.round_entries.get(&key),
                text,
                now,
                RevealPace::RoundExplanation,
            );
            self.round_entries.insert(key, next);
        }
    }

    /// Returns the visible text slice for `key` (message or round) on the current frame and
    /// whether it is still actively revealing.
    pub fn slice<'a>(&self, key: &str, full_text: &'a str) -> RevealSlice<'a> {
        let entry = self
            .round_entries
            .get(key)
            .or_else(|| self.entries.get(key));
        match entry {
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

fn step_entry(prev: Option<&EntryState>, text: &str, now: Instant, pace: RevealPace) -> EntryState {
    match prev {
        None | Some(EntryState::Pending) => {
            let initial = advance_bytes_by_words(text, 0, INITIAL_BURST_WORDS);
            if initial >= text.len() {
                EntryState::Complete { len: text.len() }
            } else {
                EntryState::Revealing {
                    revealed_bytes: initial,
                    target_len: text.len(),
                    last_tick: now,
                    pace,
                }
            }
        }
        Some(EntryState::Complete { len }) => {
            if text.len() > *len {
                let start = floor_char_boundary(text, *len);
                let step = advance_bytes_by_words(text, start, INITIAL_BURST_WORDS);
                if step >= text.len() {
                    EntryState::Complete { len: text.len() }
                } else {
                    EntryState::Revealing {
                        revealed_bytes: step,
                        target_len: text.len(),
                        last_tick: now,
                        pace,
                    }
                }
            } else {
                EntryState::Complete { len: text.len() }
            }
        }
        Some(EntryState::Revealing {
            revealed_bytes,
            last_tick,
            pace: entry_pace,
            ..
        }) => {
            let pace = *entry_pace;
            let cur = floor_char_boundary(text, (*revealed_bytes).min(text.len()));
            if cur >= text.len() {
                return EntryState::Complete { len: text.len() };
            }
            let elapsed = now.saturating_duration_since(*last_tick);
            let tick = pace.tick_interval();
            if elapsed < tick {
                return EntryState::Revealing {
                    revealed_bytes: cur,
                    target_len: text.len(),
                    last_tick: *last_tick,
                    pace,
                };
            }
            let ticks = (elapsed.as_secs_f32() / tick.as_secs_f32())
                .floor()
                .max(1.0) as usize;
            let total_words = count_words(text).max(1) as f32;
            let ticks_in_horizon = (pace.catchup_secs() / tick.as_secs_f32()).max(1.0);
            let words_per_tick = ((total_words / ticks_in_horizon).ceil() as usize)
                .clamp(MIN_WORDS_PER_CHUNK, pace.max_words_per_chunk());
            let total_words = words_per_tick
                .saturating_mul(ticks)
                .max(MIN_WORDS_PER_CHUNK);
            let next_bytes = advance_bytes_by_words(text, cur, total_words);
            if next_bytes >= text.len() {
                EntryState::Complete { len: text.len() }
            } else {
                EntryState::Revealing {
                    revealed_bytes: next_bytes,
                    target_len: text.len(),
                    last_tick: now,
                    pace,
                }
            }
        }
    }
}

fn count_words(s: &str) -> usize {
    s.split_whitespace().count()
}

/// Advances `start_byte` forward by `words` whole words so text reveals in clean, readable chunks
/// of words without ever slicing mid-letter. Very long contiguous tokens (e.g. URLs or hex dumps)
/// are capped at `MAX_UNBROKEN_TOKEN_CHARS` per word step so they still stream smoothly.
pub fn advance_bytes_by_words(s: &str, start_byte: usize, words: usize) -> usize {
    let mut pos = floor_char_boundary(s, start_byte);
    if pos >= s.len() || words == 0 {
        return pos.min(s.len());
    }
    let mut consumed = 0usize;
    while pos < s.len() && consumed < words {
        while pos < s.len() {
            let ch = s[pos..].chars().next().unwrap();
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos >= s.len() {
            break;
        }
        let mut token_chars = 0usize;
        while pos < s.len() && token_chars < MAX_UNBROKEN_TOKEN_CHARS {
            let ch = s[pos..].chars().next().unwrap();
            if ch.is_whitespace() {
                break;
            }
            pos += ch.len_utf8();
            token_chars += 1;
        }
        consumed += 1;
    }
    if s[pos..].trim().is_empty() {
        return s.len();
    }
    pos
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
#[cfg(test)]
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

#[cfg(test)]
const WORD_SNAP_MAX_BYTES: usize = 14;

/// If `end` falls mid-word, nudges it forward by at most `WORD_SNAP_MAX_BYTES` to the end of
/// the current word so prose does not stutter mid-letter.
#[cfg(test)]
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

    #[test]
    fn word_chunk_advancement_never_splits_regular_words() {
        let text = "Inspecting stack frame and heap guard bytes before patching.";
        let p1 = advance_bytes_by_words(text, 0, 2);
        assert_eq!(&text[..p1], "Inspecting stack");
        let p2 = advance_bytes_by_words(text, p1, 3);
        assert_eq!(&text[..p2], "Inspecting stack frame and heap");
        let p3 = advance_bytes_by_words(text, p2, 10);
        assert_eq!(&text[..p3], text);
    }

    #[test]
    fn live_rounds_reveal_in_word_chunks_and_previous_round_completes_on_new_arrival() {
        let mut tracker = RevealTracker::default();
        let t0 = Instant::now();
        tracker.prepare_rounds("s1", std::iter::empty::<(String, bool, &str)>(), t0, false);

        let r1 = "Checking the layout geometry in stream.rs and mod.rs to locate the shift.";
        let t1 = t0 + Duration::from_millis(50);
        tracker.prepare_rounds("s1", [("id:5:round:0".into(), true, r1)], t1, false);
        assert!(tracker.has_active());
        let s1 = tracker.slice("id:5:round:0", r1);
        assert!(s1.revealing);
        assert_eq!(s1.text, "Checking the layout geometry");

        let t2 = t1 + Duration::from_millis(60);
        tracker.prepare_rounds("s1", [("id:5:round:0".into(), true, r1)], t2, false);
        let s2 = tracker.slice("id:5:round:0", r1);
        assert!(s2.text.len() > s1.text.len());
        assert!(s2.text.len() < r1.len());

        let r2 =
            "Found the exact scrollbar offset mismatch; applying the unified column helper now.";
        let t3 = t2 + Duration::from_millis(60);
        tracker.prepare_rounds(
            "s1",
            [
                ("id:5:round:0".into(), false, r1),
                ("id:5:round:1".into(), true, r2),
            ],
            t3,
            false,
        );
        let s1_done = tracker.slice("id:5:round:0", r1);
        assert!(!s1_done.revealing);
        assert_eq!(s1_done.text, r1);
        let s2_live = tracker.slice("id:5:round:1", r2);
        assert!(s2_live.revealing);
        assert_eq!(s2_live.text, "Found the exact scrollbar");
    }
}
