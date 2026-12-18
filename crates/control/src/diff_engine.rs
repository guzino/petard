// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust source diff engine for the Human Review projection.
//!
//! Patience line diff (`similar`), 3-line context hunks with fold counts, word-level intraline
//! spans as UTF-8 byte ranges, enclosing-symbol labels, FNV-1a content-hash hunk ids, and
//! `git apply`-compatible patch rendering. No I/O.

use serde::{Deserialize, Serialize};
use similar::{
    capture_diff_slices, capture_diff_slices_deadline, group_diff_ops, Algorithm, DiffOp,
};
use std::time::{Duration, Instant};

pub const CONTEXT_LINES: usize = 3;
/// A file this large used to be omitted whatever its change; tests keep it as the size
/// past which a small change must still be shown (#782).
#[cfg(test)]
pub const MAX_FILE_BYTES: usize = 512 * 1024;
pub const MAX_CHANGED_LINES: usize = 4000;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
/// Above this size even stats skip the line diff and fall back to whole-file line counts.
const MAX_STATS_DIFF_BYTES: usize = 8 * 1024 * 1024;
const INTRALINE_MIN_RATIO: f32 = 0.5;
const DIFF_DEADLINE: Duration = Duration::from_secs(2);
const SYMBOL_SCAN_LINES: usize = 2000;
const SYMBOL_MAX_CHARS: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    #[default]
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Ctx,
    Add,
    Del,
}

impl DiffLineKind {
    fn prefix(self) -> char {
        match self {
            DiffLineKind::Ctx => ' ',
            DiffLineKind::Add => '+',
            DiffLineKind::Del => '-',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
    /// Intraline highlight `[start, end]` UTF-8 byte ranges on char boundaries of `text`.
    pub spans: Vec<[usize; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub id: String,
    pub header: String,
    pub symbol: Option<String>,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub hidden_before: u32,
    pub hidden_after: u32,
    pub lines: Vec<DiffLine>,
    pub ir_node_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub change_kind: FileChangeKind,
    pub language: String,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub too_large: bool,
    pub hunks: Vec<DiffHunk>,
    /// The git mode the change set gives this path when it is not a plain `100644` file
    /// or differs from the base: `100755` (executable) or `120000` (a symlink, whose
    /// content shown is its target). What the approval fingerprint covers is shown (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// For a file whose content is not shown line by line (binary, or over the changed-
    /// line budget): the size and SHA-256 of the bytes the change set gives it (the new
    /// side; the old side for a deletion), so a swap is visible (#782).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The whole file's change as one id (#986): `f-` and 12 hex characters over the path
    /// and both sides' content and mode, so it stays the same while the file's change
    /// does. Set by the review store; a file with no line hunks (binary, too large, mode
    /// only) is discarded by it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_id: String,
}

/// [`DiffFile::file_id`] from the path and each side's content hash and exec bit
/// (`None` for an absent side).
pub fn file_id(path: &str, old: Option<(&str, bool)>, new: Option<(&str, bool)>) -> String {
    let mut buf = Vec::with_capacity(path.len() + 48);
    buf.extend_from_slice(path.as_bytes());
    buf.extend_from_slice(b"\0file\0");
    for side in [old, new] {
        match side {
            Some((hash, exec)) => {
                buf.extend_from_slice(hash.as_bytes());
                buf.push(if exec { b'x' } else { b'-' });
            }
            None => buf.extend_from_slice(b"absent"),
        }
        buf.push(0);
    }
    format!("f-{}", fnv_hex12(&buf))
}

/// A file rebuilt with some of its hunks taken back to the old side (#986).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discarded {
    /// The file's bytes with the named hunks discarded and every other change kept.
    pub bytes: Vec<u8>,
    /// The hunks that were discarded, as the diff shows them.
    pub hunks: Vec<DiffHunk>,
    /// Every hunk of the file was discarded: the file is the old side again.
    pub all: bool,
    /// Ids named here that more than one hunk of the file still has after the `#n`
    /// disambiguation (a hash collision): which one is meant cannot be told, so nothing
    /// is discarded for them.
    pub ambiguous: Vec<String>,
}

/// Takes the hunks of `path` whose ids are in `ids` back to `old`, keeping every other
/// change of `new`. Only text files shown line by line have hunks; for any other file
/// (binary, too large, equal) this is `None`.
///
/// The diff is computed once and both the hunk ids and the rebuild come from it, so a
/// hunk is discarded exactly as it was shown: no context matching, no fuzz. Line ends
/// (CRLF, a last line without a newline) are kept byte for byte.
pub fn discard_text(
    path: &str,
    old: &[u8],
    new: &[u8],
    ids: &std::collections::BTreeSet<String>,
) -> Option<Discarded> {
    if old == new || is_binary(old) || is_binary(new) {
        return None;
    }
    let (old_text, new_text) = (as_text(Some(old)), as_text(Some(new)));
    if old_text.len().max(new_text.len()) > MAX_STATS_DIFF_BYTES {
        return None;
    }
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let ops = line_ops(&old_lines, &new_lines);
    let (a, d) = count_changes(&ops);
    if a + d > MAX_CHANGED_LINES {
        return None;
    }
    let groups = group_diff_ops(ops.clone(), CONTEXT_LINES);
    let mut hunks = build_hunks(path, &old_lines, &new_lines, ops.clone());
    // The ids the view shows (#985 m3): a repeated hunk's id hashes in its `#n`. Two ids
    // can then only meet by a hash collision, which is still refused as ambiguous.
    disambiguate_hunk_ids(path, &mut hunks);
    let mut seen = std::collections::BTreeMap::<&str, usize>::new();
    for h in &hunks {
        *seen.entry(h.id.as_str()).or_default() += 1;
    }
    let ambiguous: Vec<String> = ids
        .iter()
        .filter(|id| seen.get(id.as_str()).is_some_and(|n| *n > 1))
        .cloned()
        .collect();
    // The changed ops of each discarded group, by where they start on both sides.
    let mut back = std::collections::BTreeSet::<(usize, usize)>::new();
    let mut discarded = Vec::new();
    for (group, hunk) in groups.iter().zip(&hunks) {
        if !ids.contains(&hunk.id) || ambiguous.contains(&hunk.id) {
            continue;
        }
        for op in group {
            if !matches!(op, DiffOp::Equal { .. }) {
                back.insert((op.old_range().start, op.new_range().start));
            }
        }
        discarded.push(hunk.clone());
    }
    let mut out = String::with_capacity(new_text.len().max(old_text.len()));
    let push = |out: &mut String, l: &Line<'_>| {
        out.push_str(l.raw);
        if l.eol {
            out.push('\n');
        }
    };
    for op in &ops {
        let take_old = match op {
            DiffOp::Equal { .. } => true,
            _ => back.contains(&(op.old_range().start, op.new_range().start)),
        };
        if take_old {
            old_lines[op.old_range()]
                .iter()
                .for_each(|l| push(&mut out, l));
        } else {
            new_lines[op.new_range()]
                .iter()
                .for_each(|l| push(&mut out, l));
        }
    }
    let all = !hunks.is_empty() && discarded.len() == hunks.len();
    Some(Discarded {
        bytes: if all { old.to_vec() } else { out.into_bytes() },
        hunks: discarded,
        all,
        ambiguous,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffStats {
    pub files: usize,
    pub hunks: usize,
    pub additions: usize,
    pub deletions: usize,
}

impl DiffStats {
    pub fn of(files: &[DiffFile]) -> Self {
        files.iter().fold(Self::default(), |mut acc, f| {
            acc.files += 1;
            acc.hunks += f.hunks.len();
            acc.additions += f.additions;
            acc.deletions += f.deletions;
            acc
        })
    }
}

/// One rendered file section of a `git apply` patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchPiece {
    Unchanged,
    /// Binary content cannot be expressed as a text patch; callers list it separately.
    Binary,
    Text(String),
}

/// FNV-1a 64-bit (`offset = 0xcbf29ce484222325`, `prime = 0x100000001b3`).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub fn fnv_hex16(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a64(bytes))
}

pub fn fnv_hex12(bytes: &[u8]) -> String {
    fnv_hex16(bytes)[..12].to_string()
}

/// Content-hash hunk id: `path + "\0"`, then per line `prefix + text + "\n"` (both sides).
pub fn hunk_id(path: &str, lines: &[DiffLine]) -> String {
    hunk_id_nth(path, lines, 0)
}

/// [`hunk_id`] of the `nth` hunk in a file with these same lines (0 for the first): a
/// repeat also hashes `"\0#" + nth`, so identical edits at different places of one file get
/// distinct ids (#985 m3), while a hunk with no twin keeps its id when lines shift.
pub fn hunk_id_nth(path: &str, lines: &[DiffLine], nth: u32) -> String {
    let mut buf = Vec::with_capacity(path.len() + 1 + lines.len() * 32);
    buf.extend_from_slice(path.as_bytes());
    buf.push(0);
    for line in lines {
        let mut prefix = [0u8; 4];
        buf.extend_from_slice(line.kind.prefix().encode_utf8(&mut prefix).as_bytes());
        buf.extend_from_slice(line.text.as_bytes());
        buf.push(b'\n');
    }
    if nth > 0 {
        buf.extend_from_slice(format!("\0#{nth}").as_bytes());
    }
    fnv_hex12(&buf)
}

/// Gives the 2nd, 3rd, ... hunk of `hunks` whose lines match an earlier one's its
/// [`hunk_id_nth`], so no two hunks of a file share an id (#985 m3).
fn disambiguate_hunk_ids(path: &str, hunks: &mut [DiffHunk]) {
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for hunk in hunks.iter_mut() {
        let n = seen.entry(hunk.id.clone()).or_insert(0);
        if *n > 0 {
            hunk.id = hunk_id_nth(path, &hunk.lines, *n);
        }
        *n += 1;
    }
}

pub fn is_binary(bytes: &[u8]) -> bool {
    let sniff = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    sniff.contains(&0) || std::str::from_utf8(bytes).is_err()
}

pub fn language_for(path: &str) -> &'static str {
    let base = path.rsplit('/').next().unwrap_or(path);
    if matches!(base, "Makefile" | "makefile" | "GNUmakefile") {
        return "makefile";
    }
    let ext = match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
        _ => return "text",
    };
    match ext.as_str() {
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "mk" => "makefile",
        "md" => "markdown",
        "json" => "json",
        "toml" => "toml",
        "yml" | "yaml" => "yaml",
        "sh" | "bash" => "shell",
        _ => "text",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Line<'a> {
    /// Line content without `\n` (a trailing `\r` is kept so CRLF files round-trip).
    raw: &'a str,
    eol: bool,
}

impl<'a> Line<'a> {
    fn display(&self) -> &'a str {
        self.raw.strip_suffix('\r').unwrap_or(self.raw)
    }

    /// The line as the reviewer sees it: every byte difference between two lines is a
    /// visible difference (#782). Tabs, a CR line end, other control characters, a BOM and
    /// invisible or bidi format characters get a marker, and a last line without a newline
    /// says so.
    fn shown(&self) -> String {
        let (body, cr) = match self.raw.strip_suffix('\r') {
            Some(b) => (b, true),
            None => (self.raw, false),
        };
        let mut out = visible(body);
        if cr {
            out.push('\u{240D}');
        }
        if !self.eol {
            out.push_str(NO_EOL_MARK);
        }
        out
    }
}

/// Marker appended to a file's last line when it has no trailing newline.
pub const NO_EOL_MARK: &str = " \u{27E6}no newline at end of file\u{27E7}";

/// `text` with every character that would not show, or could be confused with another,
/// replaced by a visible marker. Injective: a literal marker character is itself escaped.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push('\u{21E5}'),
            '\r' => out.push('\u{240D}'),
            '\u{FEFF}' => out.push_str("\u{27E6}BOM\u{27E7}"),
            c if needs_escape(c) => out.push_str(&format!("\u{27E6}U+{:04X}\u{27E7}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn needs_escape(c: char) -> bool {
    let u = c as u32;
    c.is_control()
        // The markers themselves, so a literal one is never mistaken for a tab or CR.
        || c == '\u{21E5}'
        || c == '\u{240D}'
        || c == '\u{27E6}'
        || c == '\u{27E7}'
        // Spaces other than U+0020, zero-width, bidi and other format characters.
        || (c.is_whitespace() && c != ' ')
        || matches!(u, 0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180E)
        || (0x200B..=0x200F).contains(&u)
        || (0x202A..=0x202E).contains(&u)
        || (0x2060..=0x206F).contains(&u)
        || (0xFFF0..=0xFFFB).contains(&u)
        || (0xE0000..=0xE007F).contains(&u)
}

fn split_lines(s: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        match rest.find('\n') {
            Some(i) => {
                out.push(Line {
                    raw: &rest[..i],
                    eol: true,
                });
                rest = &rest[i + 1..];
            }
            None => {
                out.push(Line {
                    raw: rest,
                    eol: false,
                });
                rest = "";
            }
        }
    }
    out
}

fn line_ops(old: &[Line<'_>], new: &[Line<'_>]) -> Vec<DiffOp> {
    let deadline = Instant::now().checked_add(DIFF_DEADLINE);
    capture_diff_slices_deadline(Algorithm::Patience, old, new, deadline)
}

fn count_changes(ops: &[DiffOp]) -> (usize, usize) {
    ops.iter().fold((0, 0), |(a, d), op| match *op {
        DiffOp::Equal { .. } => (a, d),
        DiffOp::Delete { old_len, .. } => (a, d + old_len),
        DiffOp::Insert { new_len, .. } => (a + new_len, d),
        DiffOp::Replace {
            old_len, new_len, ..
        } => (a + new_len, d + old_len),
    })
}

fn as_text(bytes: Option<&[u8]>) -> &str {
    bytes
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

fn change_kind(old: Option<&[u8]>, new: Option<&[u8]>) -> FileChangeKind {
    match (old, new) {
        (None, Some(_)) => FileChangeKind::Added,
        (Some(_), None) => FileChangeKind::Deleted,
        _ => FileChangeKind::Modified,
    }
}

/// Structured diff of one file. `None` side = absent (added / deleted). Returns `None` when equal.
/// An entry for a path whose bytes are unchanged but whose git mode changed (#782).
pub fn mode_change(path: &str, mode: &str) -> DiffFile {
    DiffFile {
        path: path.to_string(),
        old_path: None,
        change_kind: FileChangeKind::Modified,
        language: language_for(path).into(),
        additions: 0,
        deletions: 0,
        is_binary: false,
        too_large: false,
        hunks: Vec::new(),
        mode: Some(mode.to_string()),
        size: None,
        sha256: None,
        file_id: String::new(),
    }
}

/// An entry for a changed path whose bytes and mode are what the base has: listed so
/// every path the change set carries is on screen (#782).
pub fn unchanged(path: &str, kind: FileChangeKind) -> DiffFile {
    DiffFile {
        mode: None,
        change_kind: kind,
        ..mode_change(path, "")
    }
}

pub fn diff_file(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> Option<DiffFile> {
    if old == new {
        return None;
    }
    let kind = change_kind(old, new);
    let binary = old.is_some_and(is_binary) || new.is_some_and(is_binary);
    let mut file = DiffFile {
        path: path.to_string(),
        old_path: None,
        change_kind: kind,
        language: if binary {
            "binary".into()
        } else {
            language_for(path).into()
        },
        additions: 0,
        deletions: 0,
        is_binary: binary,
        too_large: false,
        hunks: Vec::new(),
        mode: None,
        size: None,
        sha256: None,
        file_id: String::new(),
    };
    if binary {
        return Some(file);
    }
    let old_text = as_text(old);
    let new_text = as_text(new);
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let biggest = old_text.len().max(new_text.len());
    if biggest > MAX_STATS_DIFF_BYTES {
        file.too_large = true;
        file.additions = new_lines.len();
        file.deletions = old_lines.len();
        return Some(file);
    }
    let ops = line_ops(&old_lines, &new_lines);
    let (additions, deletions) = count_changes(&ops);
    file.additions = additions;
    file.deletions = deletions;
    // Shown line by line whenever the changed lines fit the budget, whatever the file's
    // size: a one-line change in a large file is never hidden (#782).
    if additions + deletions > MAX_CHANGED_LINES {
        file.too_large = true;
        return Some(file);
    }
    file.hunks = build_hunks(path, &old_lines, &new_lines, ops);
    disambiguate_hunk_ids(path, &mut file.hunks);
    Some(file)
}

fn build_hunks(path: &str, old: &[Line<'_>], new: &[Line<'_>], ops: Vec<DiffOp>) -> Vec<DiffHunk> {
    let groups = group_diff_ops(ops, CONTEXT_LINES);
    let ranges: Vec<(usize, usize)> = groups
        .iter()
        .map(|g| {
            let first = g.first().map(|op| op.old_range().start).unwrap_or(0);
            let last = g.last().map(|op| op.old_range().end).unwrap_or(first);
            (first, last)
        })
        .collect();
    let lang = language_for(path);
    let symbol_side: &[Line<'_>] = if new.is_empty() { old } else { new };
    let mut hunks = Vec::with_capacity(groups.len());
    for (i, group) in groups.iter().enumerate() {
        let (old_first, old_end) = ranges[i];
        let new_first = group.first().map(|op| op.new_range().start).unwrap_or(0);
        let new_end = group
            .last()
            .map(|op| op.new_range().end)
            .unwrap_or(new_first);
        let mut lines = Vec::new();
        for op in group {
            push_op_lines(op, old, new, &mut lines);
        }
        add_intraline_spans(&mut lines);
        let old_count = old_end - old_first;
        let new_count = new_end - new_first;
        let old_start = if old_count > 0 {
            old_first + 1
        } else {
            old_first
        };
        let new_start = if new_count > 0 {
            new_first + 1
        } else {
            new_first
        };
        let prev_end = if i == 0 { 0 } else { ranges[i - 1].1 };
        let next_start = ranges.get(i + 1).map(|r| r.0).unwrap_or(old.len());
        let symbol = if symbol_side.is_empty() {
            None
        } else {
            let (anchor, inclusive) = symbol_anchor(&lines, new_first, new.is_empty(), old_first);
            find_symbol(lang, symbol_side, anchor, inclusive, &lines)
        };
        hunks.push(DiffHunk {
            id: hunk_id(path, &lines),
            header: format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
            symbol,
            old_start: old_start as u32,
            old_lines: old_count as u32,
            new_start: new_start as u32,
            new_lines: new_count as u32,
            hidden_before: old_first.saturating_sub(prev_end) as u32,
            hidden_after: next_start.saturating_sub(old_end) as u32,
            lines,
            ir_node_ids: Vec::new(),
        });
    }
    hunks
}

fn push_op_lines(op: &DiffOp, old: &[Line<'_>], new: &[Line<'_>], out: &mut Vec<DiffLine>) {
    let ctx = |o: usize, n: usize| DiffLine {
        kind: DiffLineKind::Ctx,
        old_line: Some(o as u32 + 1),
        new_line: Some(n as u32 + 1),
        text: new[n].shown(),
        spans: Vec::new(),
    };
    let del = |o: usize| DiffLine {
        kind: DiffLineKind::Del,
        old_line: Some(o as u32 + 1),
        new_line: None,
        text: old[o].shown(),
        spans: Vec::new(),
    };
    let add = |n: usize| DiffLine {
        kind: DiffLineKind::Add,
        old_line: None,
        new_line: Some(n as u32 + 1),
        text: new[n].shown(),
        spans: Vec::new(),
    };
    match *op {
        DiffOp::Equal {
            old_index,
            new_index,
            len,
        } => out.extend((0..len).map(|k| ctx(old_index + k, new_index + k))),
        DiffOp::Delete {
            old_index, old_len, ..
        } => out.extend((old_index..old_index + old_len).map(del)),
        DiffOp::Insert {
            new_index, new_len, ..
        } => out.extend((new_index..new_index + new_len).map(add)),
        DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } => {
            out.extend((old_index..old_index + old_len).map(del));
            out.extend((new_index..new_index + new_len).map(add));
        }
    }
}

/// Where to start the upward symbol scan, on the side used for symbols.
fn symbol_anchor(
    lines: &[DiffLine],
    new_first: usize,
    old_side: bool,
    old_first: usize,
) -> (usize, bool) {
    if old_side {
        let first = lines
            .iter()
            .find(|l| l.kind != DiffLineKind::Ctx)
            .and_then(|l| l.old_line)
            .map(|n| n as usize - 1)
            .unwrap_or(old_first);
        return (first, true);
    }
    let mut pos = new_first;
    for line in lines {
        match line.kind {
            DiffLineKind::Add => return (pos, true),
            DiffLineKind::Del => return (pos, false),
            DiffLineKind::Ctx => pos += 1,
        }
    }
    (new_first, true)
}

fn find_symbol(
    lang: &str,
    side: &[Line<'_>],
    anchor: usize,
    inclusive: bool,
    hunk_lines: &[DiffLine],
) -> Option<String> {
    let top = if inclusive {
        anchor.min(side.len().saturating_sub(1)) as isize
    } else {
        anchor as isize - 1
    };
    let floor = (top - SYMBOL_SCAN_LINES as isize).max(-1);
    let mut i = top;
    while i > floor {
        if let Some(s) = symbol_of(lang, side[i as usize].display()) {
            return Some(s);
        }
        i -= 1;
    }
    hunk_lines
        .iter()
        .filter(|l| l.kind != DiffLineKind::Del)
        .find_map(|l| symbol_of(lang, &l.text))
}

fn strip_prefixes<'a>(mut s: &'a str, prefixes: &[&str]) -> &'a str {
    loop {
        let before = s;
        for p in prefixes {
            if let Some(rest) = s.strip_prefix(p) {
                s = rest.trim_start();
            }
        }
        if s == before {
            return s;
        }
    }
}

fn clean_symbol(s: &str, trailing: &[char]) -> Option<String> {
    let s = s.trim().trim_end_matches(trailing).trim_end();
    if s.is_empty() {
        return None;
    }
    if s.chars().count() <= SYMBOL_MAX_CHARS {
        return Some(s.to_string());
    }
    Some(s.chars().take(SYMBOL_MAX_CHARS).collect())
}

/// Language-aware "is this line a function/type header" check returning its label.
fn symbol_of(lang: &str, line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let indented = line.starts_with([' ', '\t']);
    match lang {
        "c" | "cpp" => {
            if indented || trimmed.starts_with('#') || trimmed.starts_with("//") {
                return None;
            }
            if trimmed.ends_with(';') {
                return None;
            }
            const TYPE_HEADS: [&str; 6] = [
                "struct ",
                "union ",
                "enum ",
                "class ",
                "namespace ",
                "typedef struct",
            ];
            if TYPE_HEADS.iter().any(|h| trimmed.starts_with(h)) {
                return clean_symbol(trimmed, &['{']);
            }
            let first = trimmed.chars().next()?;
            if !(first.is_ascii_alphabetic() || first == '_') || !trimmed.contains('(') {
                return None;
            }
            let word: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            const NOT_HEADERS: [&str; 10] = [
                "if", "else", "for", "while", "switch", "return", "do", "case", "goto", "sizeof",
            ];
            if NOT_HEADERS.contains(&word.as_str()) {
                return None;
            }
            clean_symbol(trimmed, &['{'])
        }
        "rust" => {
            let rest = strip_prefixes(
                trimmed,
                &[
                    "pub(crate)",
                    "pub(super)",
                    "pub",
                    "async",
                    "unsafe",
                    "const",
                    "extern \"C\"",
                ],
            );
            const HEADS: [&str; 7] = [
                "fn ", "struct ", "enum ", "trait ", "impl", "mod ", "union ",
            ];
            if HEADS.iter().any(|h| rest.starts_with(h)) && !trimmed.ends_with(';') {
                return clean_symbol(trimmed, &['{']);
            }
            None
        }
        "python" => {
            if trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || trimmed.starts_with("class ")
            {
                return clean_symbol(trimmed, &[':']);
            }
            None
        }
        "go" => {
            if !indented && (trimmed.starts_with("func ") || trimmed.starts_with("type ")) {
                return clean_symbol(trimmed, &['{']);
            }
            None
        }
        "javascript" | "typescript" => {
            let rest = strip_prefixes(trimmed, &["export", "default", "async"]);
            let arrow =
                (rest.starts_with("const ") || rest.starts_with("let ")) && rest.contains("=>");
            if rest.starts_with("function") || rest.starts_with("class ") || arrow {
                return clean_symbol(trimmed, &['{']);
            }
            None
        }
        "makefile" => {
            if indented || trimmed.starts_with(['#', '.']) {
                return None;
            }
            let (target, _) = trimmed.split_once(':')?;
            if target.is_empty() || target.contains(['=', ' ', '\t', '$']) {
                return None;
            }
            Some(format!("{target}:"))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokClass {
    Word,
    Space,
    Punct,
}

fn tok_class(c: char) -> TokClass {
    if c.is_alphanumeric() || c == '_' {
        TokClass::Word
    } else if c.is_whitespace() {
        TokClass::Space
    } else {
        TokClass::Punct
    }
}

/// Byte ranges of word / whitespace / punctuation runs.
fn tokenize(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut class: Option<TokClass> = None;
    for (i, c) in s.char_indices() {
        let k = tok_class(c);
        if class != Some(k) {
            if class.is_some() {
                out.push((start, i));
            }
            start = i;
            class = Some(k);
        }
    }
    if class.is_some() {
        out.push((start, s.len()));
    }
    out
}

fn push_range(ranges: &mut Vec<[usize; 2]>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    match ranges.last_mut() {
        Some(last) if last[1] == start => last[1] = end,
        _ => ranges.push([start, end]),
    }
}

/// Word-level intraline spans for a paired del/add line; empty when lines are too dissimilar.
pub fn intraline_spans(old: &str, new: &str) -> (Vec<[usize; 2]>, Vec<[usize; 2]>) {
    let old_toks = tokenize(old);
    let new_toks = tokenize(new);
    let old_strs: Vec<&str> = old_toks.iter().map(|&(a, b)| &old[a..b]).collect();
    let new_strs: Vec<&str> = new_toks.iter().map(|&(a, b)| &new[a..b]).collect();
    let ops = capture_diff_slices(Algorithm::Myers, &old_strs, &new_strs);
    let mut equal_bytes = 0usize;
    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    for op in &ops {
        let o = op.old_range();
        let n = op.new_range();
        match op {
            DiffOp::Equal { .. } => {
                equal_bytes += o.clone().map(|k| old_strs[k].len()).sum::<usize>();
            }
            _ => {
                if !o.is_empty() {
                    push_range(&mut old_spans, old_toks[o.start].0, old_toks[o.end - 1].1);
                }
                if !n.is_empty() {
                    push_range(&mut new_spans, new_toks[n.start].0, new_toks[n.end - 1].1);
                }
            }
        }
    }
    let total = old.len() + new.len();
    let ratio = if total == 0 {
        1.0
    } else {
        (2 * equal_bytes) as f32 / total as f32
    };
    if ratio < INTRALINE_MIN_RATIO {
        return (Vec::new(), Vec::new());
    }
    (old_spans, new_spans)
}

fn add_intraline_spans(lines: &mut [DiffLine]) {
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind != DiffLineKind::Del {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < lines.len() && lines[i].kind == DiffLineKind::Del {
            i += 1;
        }
        let add_start = i;
        while i < lines.len() && lines[i].kind == DiffLineKind::Add {
            i += 1;
        }
        let pairs = (add_start - del_start).min(i - add_start);
        for k in 0..pairs {
            let (old_spans, new_spans) =
                intraline_spans(&lines[del_start + k].text, &lines[add_start + k].text);
            lines[del_start + k].spans = old_spans;
            lines[add_start + k].spans = new_spans;
        }
    }
}

/// Unchanged-context lines `start..=end` (1-based, new side) for fold expansion.
pub fn context_lines(old: Option<&[u8]>, new: &[u8], start: u32, end: u32) -> Vec<DiffLine> {
    let new_text = as_text(Some(new));
    let new_lines = split_lines(new_text);
    if new_lines.is_empty() || start == 0 || start > end {
        return Vec::new();
    }
    let old_lines = split_lines(as_text(old));
    let mut old_for_new: Vec<Option<u32>> = vec![None; new_lines.len()];
    for op in line_ops(&old_lines, &new_lines) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for k in 0..len {
                old_for_new[new_index + k] = Some((old_index + k) as u32 + 1);
            }
        }
    }
    let last = (end as usize).min(new_lines.len());
    (start as usize..=last)
        .map(|n| {
            let old_line = old_for_new[n - 1];
            DiffLine {
                kind: if old_line.is_some() {
                    DiffLineKind::Ctx
                } else {
                    DiffLineKind::Add
                },
                old_line,
                new_line: Some(n as u32),
                text: new_lines[n - 1].shown(),
                spans: Vec::new(),
            }
        })
        .collect()
}

/// `git apply`-compatible section for one file (`a/<path>`, `b/<path>`), full text regardless
/// of the review display limits. `new_exec` selects `100755` for added files.
pub fn render_patch(
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
    new_exec: bool,
) -> PatchPiece {
    if old == new {
        return PatchPiece::Unchanged;
    }
    if old.is_some_and(is_binary) || new.is_some_and(is_binary) {
        return PatchPiece::Binary;
    }
    let old_lines = split_lines(as_text(old));
    let new_lines = split_lines(as_text(new));
    let mut out = format!("diff --git a/{path} b/{path}\n");
    match change_kind(old, new) {
        FileChangeKind::Added => {
            let mode = if new_exec { "100755" } else { "100644" };
            out.push_str(&format!("new file mode {mode}\n"));
        }
        FileChangeKind::Deleted => out.push_str("deleted file mode 100644\n"),
        _ => {}
    }
    if old_lines.is_empty() && new_lines.is_empty() {
        return PatchPiece::Text(out);
    }
    let from = if old.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".into()
    };
    let to = if new.is_some() {
        format!("b/{path}")
    } else {
        "/dev/null".into()
    };
    out.push_str(&format!("--- {from}\n+++ {to}\n"));
    let ops = line_ops(&old_lines, &new_lines);
    for group in group_diff_ops(ops, CONTEXT_LINES) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let (o0, o1) = (first.old_range().start, last.old_range().end);
        let (n0, n1) = (first.new_range().start, last.new_range().end);
        let os = if o1 > o0 { o0 + 1 } else { o0 };
        let ns = if n1 > n0 { n0 + 1 } else { n0 };
        out.push_str(&format!("@@ -{os},{} +{ns},{} @@\n", o1 - o0, n1 - n0));
        for op in &group {
            for (kind, line) in op_raw_lines(op, &old_lines, &new_lines) {
                out.push(kind.prefix());
                out.push_str(line.raw);
                out.push('\n');
                if !line.eol {
                    out.push_str("\\ No newline at end of file\n");
                }
            }
        }
    }
    PatchPiece::Text(out)
}

fn op_raw_lines<'a>(
    op: &DiffOp,
    old: &[Line<'a>],
    new: &[Line<'a>],
) -> Vec<(DiffLineKind, Line<'a>)> {
    let o = op.old_range();
    let n = op.new_range();
    match op {
        DiffOp::Equal { .. } => n.map(|k| (DiffLineKind::Ctx, new[k])).collect(),
        _ => o
            .map(|k| (DiffLineKind::Del, old[k]))
            .chain(n.map(|k| (DiffLineKind::Add, new[k])))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, old: &str, new: &str) -> DiffFile {
        diff_file(path, Some(old.as_bytes()), Some(new.as_bytes())).expect("files differ")
    }

    fn spans_on_boundaries(text: &str, spans: &[[usize; 2]]) -> bool {
        spans.iter().all(|[a, b]| {
            a < b && *b <= text.len() && text.is_char_boundary(*a) && text.is_char_boundary(*b)
        })
    }

    #[test]
    fn fnv1a64_matches_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv_hex12(b"a"), "af63dc4c8601");
    }

    #[test]
    fn hunk_id_hashes_path_kinds_and_text() {
        let line = |kind, text: &str| DiffLine {
            kind,
            old_line: None,
            new_line: None,
            text: text.into(),
            spans: vec![],
        };
        let mut manual = b"src/a.c\0".to_vec();
        manual.extend_from_slice(b" ctx\n-gone\n+new\n");
        let lines = [
            line(DiffLineKind::Ctx, "ctx"),
            line(DiffLineKind::Del, "gone"),
            line(DiffLineKind::Add, "new"),
        ];
        assert_eq!(hunk_id("src/a.c", &lines), fnv_hex12(&manual));
        assert_eq!(hunk_id("src/a.c", &lines).len(), 12);
        assert_ne!(hunk_id("src/b.c", &lines), hunk_id("src/a.c", &lines));
    }

    #[test]
    fn hunk_ids_survive_line_shifts_and_keep_deletions_distinct() {
        let body: Vec<String> = (1..=40).map(|i| format!("line {i}")).collect();
        let old = body.join("\n") + "\n";
        let mut tail_edit = body.clone();
        tail_edit[34] = "line 35 changed".into();
        let v1 = file("f.txt", &old, &(tail_edit.join("\n") + "\n"));
        let mut both = tail_edit.clone();
        both[2] = "line 3 changed".into();
        let v2 = file("f.txt", &old, &(both.join("\n") + "\n"));
        assert_eq!(v1.hunks.len(), 1);
        assert_eq!(v2.hunks.len(), 2);
        assert_eq!(v2.hunks[1].id, v1.hunks[0].id, "tail hunk keeps its id");

        let mut del_a = body.clone();
        del_a.remove(9);
        let mut del_b = body.clone();
        del_b.remove(29);
        let a = file("f.txt", &old, &(del_a.join("\n") + "\n"));
        let b = file("f.txt", &old, &(del_b.join("\n") + "\n"));
        assert_ne!(a.hunks[0].id, b.hunks[0].id);
    }

    /// #985 m3: the same edit at two places of a file used to give both hunks one id (egui
    /// id clashes, checks that toggled together, J/K stuck). Each is distinct now; the first
    /// keeps the plain content hash, and a unique hunk's id still survives a line shift.
    #[test]
    fn identical_edits_in_one_file_get_distinct_hunk_ids() {
        let mut old: Vec<String> = Vec::new();
        for block in 0..3 {
            old.push(format!("fn f{block}() {{"));
            old.push("    lock();".into());
            for k in 0..12 {
                old.push(format!("    step_{block}_{k}();"));
            }
            old.push("}".into());
        }
        let mut new = old.clone();
        // The same one-line edit in three functions, far enough apart to make three hunks.
        let edit = |v: &mut Vec<String>| {
            for line in v.iter_mut() {
                if line == "    lock();" {
                    *line = "    lock_checked();".into();
                }
            }
        };
        edit(&mut new);
        let old_txt = old.join("\n") + "\n";
        let new_txt = new.join("\n") + "\n";
        let f = file("dup.c", &old_txt, &new_txt);
        assert_eq!(
            f.hunks.len(),
            3,
            "{:?}",
            f.hunks.iter().map(|h| &h.header).collect::<Vec<_>>()
        );
        let ids: Vec<&str> = f.hunks.iter().map(|h| h.id.as_str()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "distinct ids: {ids:?}");
        assert_eq!(f.hunks[0].id, hunk_id("dup.c", &f.hunks[0].lines));

        // Exact twins (same lines and context) are the case the hash alone cannot split.
        // Two copies of one 30-line block, far enough apart to stay separate hunks.
        let twin: Vec<String> = (0..60).map(|i| format!("x{}", i % 30)).collect();
        let mut twin_new = twin.clone();
        twin_new[7] = "x7 changed".into();
        twin_new[37] = "x7 changed".into();
        let t = file(
            "twin.c",
            &(twin.join("\n") + "\n"),
            &(twin_new.join("\n") + "\n"),
        );
        assert_eq!(t.hunks.len(), 2);
        let text = |h: &DiffHunk| -> Vec<(DiffLineKind, String)> {
            h.lines.iter().map(|l| (l.kind, l.text.clone())).collect()
        };
        assert_eq!(
            text(&t.hunks[0]),
            text(&t.hunks[1]),
            "the two hunks are exact twins"
        );
        assert_eq!(t.hunks[0].id, hunk_id("twin.c", &t.hunks[0].lines));
        assert_eq!(t.hunks[1].id, hunk_id_nth("twin.c", &t.hunks[1].lines, 1));
        assert_ne!(t.hunks[0].id, t.hunks[1].id);
    }

    #[test]
    fn hunks_carry_headers_context_and_fold_counts() {
        let old: Vec<String> = (1..=40).map(|i| format!("l{i}")).collect();
        let mut new = old.clone();
        new[14] = "l15 changed".into();
        new[31] = "l32 changed".into();
        let f = file("x.txt", &(old.join("\n") + "\n"), &(new.join("\n") + "\n"));
        assert_eq!(f.change_kind, FileChangeKind::Modified);
        assert_eq!((f.additions, f.deletions), (2, 2));
        assert_eq!(f.hunks.len(), 2);
        let h = &f.hunks[0];
        assert_eq!(h.header, "@@ -12,7 +12,7 @@");
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (12, 7, 12, 7)
        );
        assert_eq!(h.hidden_before, 11);
        assert_eq!(h.hidden_after, 10);
        assert_eq!(f.hunks[1].hidden_before, 10);
        assert_eq!(f.hunks[1].hidden_after, 5);
        let kinds: Vec<_> = h.lines.iter().map(|l| l.kind).collect();
        assert_eq!(kinds.iter().filter(|k| **k == DiffLineKind::Ctx).count(), 6);
        assert_eq!(h.lines[3].old_line, Some(15));
        assert_eq!(h.lines[4].new_line, Some(15));
    }

    #[test]
    fn added_file_hunk_starts_at_zero() {
        let f = diff_file("tests/t.c", None, Some(b"a\nb\n")).unwrap();
        assert_eq!(f.change_kind, FileChangeKind::Added);
        assert_eq!(f.hunks[0].header, "@@ -0,0 +1,2 @@");
        assert_eq!((f.hunks[0].hidden_before, f.hunks[0].hidden_after), (0, 0));
        assert_eq!(diff_file("x", Some(b"same"), Some(b"same")), None);
    }

    #[test]
    fn intraline_spans_match_fixture_operator_and_utf8_ranges() {
        let old = "    for (int i = 0; i <= n; i++) {";
        let new = "    for (int i = 0; i < n; i++) {";
        let (o, n) = intraline_spans(old, new);
        assert_eq!(o, vec![[22, 24]]);
        assert_eq!(n, vec![[22, 23]]);

        let old = "    // sum α..ω bounds — inclusive";
        let new = "    // sum α..ω bounds — exclusive";
        let (o, n) = intraline_spans(old, new);
        assert_eq!(o, vec![[29, 38]]);
        assert_eq!(n, vec![[29, 38]]);
        assert!(spans_on_boundaries(old, &o) && spans_on_boundaries(new, &n));

        let old = "naïve → 1 ünïcode text stays put";
        let new = "naïve → 2 ünïcödé text stays put";
        let (o, n) = intraline_spans(old, new);
        assert!(!o.is_empty() && spans_on_boundaries(old, &o));
        assert!(!n.is_empty() && spans_on_boundaries(new, &n));

        let (o, n) = intraline_spans("completely different", "zzz yyy xxx www");
        assert!(o.is_empty() && n.is_empty());
    }

    #[test]
    fn diff_file_pairs_del_add_lines_for_spans() {
        let old = "int f(int n) {\n    return n <= 3;\n}\n";
        let new = "int f(int n) {\n    return n < 3;\n}\n";
        let f = file("a.c", old, new);
        let lines = &f.hunks[0].lines;
        let del = lines.iter().find(|l| l.kind == DiffLineKind::Del).unwrap();
        let add = lines.iter().find(|l| l.kind == DiffLineKind::Add).unwrap();
        assert_eq!(&del.text[del.spans[0][0]..del.spans[0][1]], "<=");
        assert_eq!(&add.text[add.spans[0][0]..add.spans[0][1]], "<");
        assert_eq!(f.hunks[0].symbol.as_deref(), Some("int f(int n)"));
    }

    #[test]
    fn func_header_per_language() {
        let c = "#include <x.h>\n\nint sum_array(const int *a, int n) {\n    int total = 0;\n    for (;;) {}\n    return total;\n}\n";
        let c2 = c.replace("return total;", "return total + 1;");
        assert_eq!(
            file("src/bugsum.c", c, &c2).hunks[0].symbol.as_deref(),
            Some("int sum_array(const int *a, int n)")
        );
        let py = "import os\n\nclass A:\n    def run(self, x):\n        y = 1\n        return x\n";
        let py2 = py.replace("return x", "return x + y");
        assert_eq!(
            file("m.py", py, &py2).hunks[0].symbol.as_deref(),
            Some("def run(self, x)")
        );
        let rs = "use std::fmt;\n\npub(crate) fn go(a: u8) -> u8 {\n    let b = a;\n    b\n}\n";
        let rs2 = rs.replace("    b\n", "    b + 1\n");
        assert_eq!(
            file("lib.rs", rs, &rs2).hunks[0].symbol.as_deref(),
            Some("pub(crate) fn go(a: u8) -> u8")
        );
        let mk = "CC=gcc\n\ntest: bugsum\n\t$(CC) -O2 a.c\n\t./a\n";
        let mk2 = mk.replace("-O2", "-O0 -g");
        assert_eq!(
            file("Makefile", mk, &mk2).hunks[0].symbol.as_deref(),
            Some("test:")
        );
        let added = diff_file(
            "tests/test_sum.c",
            None,
            Some(b"#include \"bugsum.h\"\nint test_golden_sum(void) {\n    return 0; }\n"),
        )
        .unwrap();
        assert_eq!(
            added.hunks[0].symbol.as_deref(),
            Some("int test_golden_sum(void)")
        );
    }

    #[test]
    fn binary_and_size_limits() {
        let bin = diff_file("assets/lookup.bin", None, Some(&[1, 0, 2, 3])).unwrap();
        assert!(bin.is_binary && bin.hunks.is_empty());
        assert_eq!(bin.language, "binary");
        assert_eq!(
            render_patch("assets/lookup.bin", None, Some(&[1, 0, 2]), false),
            PatchPiece::Binary
        );

        let big: String = (0..5000).map(|i| format!("trace {i}\n")).collect();
        let f = diff_file("generated/trace_dump.log", None, Some(big.as_bytes())).unwrap();
        assert!(f.too_large && f.hunks.is_empty());
        assert_eq!(f.additions, 5000);

        // A large file with a small change is shown line by line (#782).
        let huge = "x".repeat(MAX_FILE_BYTES + 10);
        let f = diff_file("blob.txt", Some(b"x\n"), Some(huge.as_bytes())).unwrap();
        assert!(!f.too_large && f.hunks.len() == 1, "{}", f.too_large);
    }

    /// #782: every byte difference between two versions is a visible difference.
    #[test]
    fn invisible_byte_differences_are_shown() {
        let shown = |old: &str, new: &str| -> (String, String) {
            let f = diff_file("a.c", Some(old.as_bytes()), Some(new.as_bytes())).unwrap();
            let line = |k| {
                f.hunks[0]
                    .lines
                    .iter()
                    .find(|l| l.kind == k)
                    .map(|l| l.text.clone())
                    .unwrap_or_default()
            };
            (line(DiffLineKind::Del), line(DiffLineKind::Add))
        };
        for (old, new) in [
            ("int a;\n", "int a;\r\n"),
            ("int a;\n", "int a;"),
            ("int a;\n", "\u{FEFF}int a;\n"),
            ("\tint a;\n", "    int a;\n"),
            ("int a;\n", "int\u{00A0}a;\n"),
            ("int a;\n", "int a;\u{200B}\n"),
            ("x = \"\u{21E5}\";\n", "x = \"\t\";\n"),
            ("x = 1;\n", "x = 1;\u{202E}\n"),
        ] {
            let (del, add) = shown(old, new);
            assert_ne!(del, add, "{old:?} vs {new:?} look the same");
        }
        assert_eq!(visible("a\tb\r"), "a\u{21E5}b\u{240D}");
        let (_, add) = shown("int a;\n", "int a;");
        assert!(add.ends_with(NO_EOL_MARK), "{add}");
    }

    #[test]
    fn context_lines_map_old_line_numbers() {
        let old = "a\nb\nc\nd\n";
        let new = "new\na\nb\nc\nd\n";
        let lines = context_lines(Some(old.as_bytes()), new.as_bytes(), 1, 3);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].kind, DiffLineKind::Add);
        assert_eq!((lines[1].old_line, lines[1].new_line), (Some(1), Some(2)));
        assert_eq!(lines[2].text, "b");
        assert!(context_lines(None, b"", 1, 2).is_empty());
    }

    #[test]
    fn patch_marks_missing_trailing_newline() {
        let PatchPiece::Text(p) =
            render_patch("a.txt", Some(b"one\ntwo"), Some(b"one\ntwo\n"), false)
        else {
            panic!("expected text patch");
        };
        assert!(
            p.contains("-two\n\\ No newline at end of file\n+two\n"),
            "{p}"
        );
        let PatchPiece::Text(p) = render_patch("e.txt", None, Some(b""), true) else {
            panic!("expected text patch");
        };
        assert_eq!(p, "diff --git a/e.txt b/e.txt\nnew file mode 100755\n");
    }

    #[test]
    fn rendered_patch_passes_git_apply_check() {
        let Some(dir) = crate::review::test_support::git_scratch("diff-engine-apply") else {
            return;
        };
        let old_c = (1..=30)
            .map(|i| format!("int v{i} = {i};\n"))
            .collect::<String>();
        let new_c = old_c
            .replace("int v5 = 5;", "int v5 = 50;")
            .replace("int v27 = 27;\n", "");
        std::fs::write(dir.join("a.c"), &old_c).unwrap();
        std::fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        std::fs::write(dir.join("crlf.txt"), "x\r\ny\r\n").unwrap();
        let mut patch = String::new();
        for piece in [
            render_patch("a.c", Some(old_c.as_bytes()), Some(new_c.as_bytes()), false),
            render_patch("gone.txt", Some(b"bye\n"), None, false),
            render_patch("new/dir/n.txt", None, Some(b"fresh\nfile"), false),
            render_patch("crlf.txt", Some(b"x\r\ny\r\n"), Some(b"x\r\nz\r\n"), false),
        ] {
            let PatchPiece::Text(t) = piece else {
                panic!("expected text patch");
            };
            patch.push_str(&t);
        }
        std::fs::write(dir.join("p.patch"), &patch).unwrap();
        let check = std::process::Command::new("git")
            .args(["apply", "--check", "p.patch"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}\n{patch}",
            String::from_utf8_lossy(&check.stderr)
        );
        let apply = std::process::Command::new("git")
            .args(["apply", "p.patch"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(apply.status.success());
        assert_eq!(std::fs::read_to_string(dir.join("a.c")).unwrap(), new_c);
        assert_eq!(
            std::fs::read_to_string(dir.join("new/dir/n.txt")).unwrap(),
            "fresh\nfile"
        );
        assert_eq!(std::fs::read(dir.join("crlf.txt")).unwrap(), b"x\r\nz\r\n");
        assert!(!dir.join("gone.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ids(list: &[&str]) -> std::collections::BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// #986: discarding the middle of three hunks puts exactly that change back and
    /// keeps the other two, whose ids do not change.
    #[test]
    fn discard_takes_one_hunk_back_and_keeps_the_rest() {
        let body: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        let old = body.join("\n") + "\n";
        let mut edited = body.clone();
        edited[4] = "line 5 changed".into();
        edited[29] = "line 30 changed".into();
        edited[54] = "line 55 changed".into();
        let new = edited.join("\n") + "\n";
        let shown = file("src/a.c", &old, &new);
        assert_eq!(shown.hunks.len(), 3);
        let mid = shown.hunks[1].id.clone();
        let out = discard_text("src/a.c", old.as_bytes(), new.as_bytes(), &ids(&[&mid]))
            .expect("a text file");
        let mut want = edited.clone();
        want[29] = "line 30".into();
        assert_eq!(
            String::from_utf8(out.bytes.clone()).unwrap(),
            want.join("\n") + "\n"
        );
        assert_eq!(out.hunks.len(), 1);
        assert_eq!(out.hunks[0].id, mid);
        assert!(!out.all && out.ambiguous.is_empty());
        let kept = file("src/a.c", &old, std::str::from_utf8(&out.bytes).unwrap());
        let kept_ids: Vec<&str> = kept.hunks.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(
            kept_ids,
            [shown.hunks[0].id.as_str(), shown.hunks[2].id.as_str()]
        );
    }

    /// Line ends are kept byte for byte: CRLF lines and a last line with no newline.
    #[test]
    fn discard_keeps_crlf_and_a_missing_final_newline() {
        let old = "a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\ni\r\nj\r\nk";
        let new = "A\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\ni\r\nj\r\nK";
        let shown = file("w.txt", old, new);
        assert_eq!(shown.hunks.len(), 2);
        let out = discard_text(
            "w.txt",
            old.as_bytes(),
            new.as_bytes(),
            &ids(&[&shown.hunks[1].id]),
        )
        .unwrap();
        assert_eq!(
            out.bytes,
            b"A\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\ni\r\nj\r\nk"
        );
    }

    /// Every hunk discarded is the old side exactly; an id two identical hunks share is
    /// ambiguous and discards nothing; an unknown id is simply not found.
    #[test]
    fn discard_all_ambiguous_and_unknown() {
        let old = "x\n1\n2\n3\n4\n5\n6\n7\n8\n9\nx\n";
        let new = "y\n1\n2\n3\n4\n5\n6\n7\n8\n9\ny\n";
        let shown = file("t.txt", old, new);
        let all: Vec<&str> = shown.hunks.iter().map(|h| h.id.as_str()).collect();
        let out = discard_text("t.txt", old.as_bytes(), new.as_bytes(), &ids(&all)).unwrap();
        assert!(out.all);
        assert_eq!(out.bytes, old.as_bytes());
        let out = discard_text(
            "t.txt",
            old.as_bytes(),
            new.as_bytes(),
            &ids(&["000000000000"]),
        )
        .unwrap();
        assert!(out.hunks.is_empty() && !out.all);
        assert_eq!(out.bytes, new.as_bytes());

        let block = "1\n2\n3\n4\n5\n6\n7\n";
        let twice_old = format!("{block}a\n{block}{block}a\n{block}");
        let twice_new = format!("{block}b\n{block}{block}b\n{block}");
        let twice = file("d.txt", &twice_old, &twice_new);
        assert_eq!(twice.hunks.len(), 2);
        // Identical hunks get distinct ids, the second with `#1` hashed in (#985 m3), and
        // each is discarded on its own.
        assert_ne!(
            twice.hunks[0].id, twice.hunks[1].id,
            "twins have their own ids"
        );
        let only = |id: &str| {
            discard_text(
                "d.txt",
                twice_old.as_bytes(),
                twice_new.as_bytes(),
                &ids(&[id]),
            )
            .unwrap()
        };
        let out = only(&twice.hunks[0].id);
        assert!(out.ambiguous.is_empty() && !out.all);
        assert_eq!(out.hunks, [twice.hunks[0].clone()]);
        assert_eq!(
            out.bytes,
            format!("{block}a\n{block}{block}b\n{block}").as_bytes()
        );
        let out = only(&twice.hunks[1].id);
        assert_eq!(out.hunks, [twice.hunks[1].clone()]);
        assert_eq!(
            out.bytes,
            format!("{block}b\n{block}{block}a\n{block}").as_bytes()
        );
    }

    /// Binary files have no hunks to discard; the whole-file id covers them.
    #[test]
    fn binary_files_have_no_line_discard_and_file_ids_track_content() {
        assert!(discard_text("b.bin", b"\0a", b"\0b", &ids(&["x"])).is_none());
        let a = file_id("b.bin", Some(("h1", false)), Some(("h2", false)));
        assert!(a.starts_with("f-") && a.len() == 14);
        assert_eq!(
            a,
            file_id("b.bin", Some(("h1", false)), Some(("h2", false)))
        );
        assert_ne!(
            a,
            file_id("b.bin", Some(("h1", false)), Some(("h3", false)))
        );
        assert_ne!(a, file_id("b.bin", Some(("h1", false)), Some(("h2", true))));
        assert_ne!(
            a,
            file_id("c.bin", Some(("h1", false)), Some(("h2", false)))
        );
        assert_ne!(
            file_id("n.c", None, Some(("h", false))),
            file_id("n.c", Some(("h", false)), None)
        );
    }
}
