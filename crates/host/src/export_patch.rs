// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The `.patch` and `.diff` of Export (#978), built from bytes alone: no `git` runs here
//! and no file of the tree is read or executed.
//!
//! `.patch` is one `git format-patch` mail: `git am` onto the base commit gives a tree
//! whose change set hashes to the approved `tree_sha256`. Modes (exec, symlinks), exact
//! renames, deletions and empty files are git headers; any file with a NUL, a CR or bytes
//! that are not UTF-8 is a `GIT binary patch`, because `git am` would rewrite line endings
//! and charsets of a text hunk. `.diff` is the same change as a plain git diff for
//! `git apply` or `patch -p1`, with text hunks for everything but files holding a NUL.

use std::collections::BTreeMap;

/// One path's side: git mode (`100644`, `100755`, `120000`) and bytes (a link's target).
pub type Side = Option<(String, Vec<u8>)>;

/// A changed path: its old side (the base commit) and its new side (the approved tree).
#[derive(Debug, Clone)]
pub struct Change {
    pub path: String,
    pub old: Side,
    pub new: Side,
}

/// What the mail says about the change.
pub struct Mail<'a> {
    pub author: &'a str,
    pub date_secs: u64,
    pub subject: &'a str,
    pub body: &'a str,
    pub trailers: &'a [(&'a str, String)],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    /// For `git am`: CR, NUL and non-UTF-8 go binary.
    Mail,
    /// For `git apply` / `patch -p1`: only NUL goes binary.
    Plain,
}

const CONTEXT: usize = 3;
/// Above this many edits the hunk is the whole file: still exact, only less readable.
const MAX_EDIT_COST: usize = 1000;
/// Line comparisons one file's search may take before it falls back to the whole file.
const MAX_DIFF_WORK: usize = 50_000_000;

/// The `.patch`: one mbox message for `git am` onto the base commit.
pub fn format_patch(changes: &[Change], mail: &Mail<'_>, sha256_repo: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        b"From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\n",
    );
    out.extend_from_slice(format!("From: {}\n", header_text(mail.author)).as_bytes());
    out.extend_from_slice(format!("Date: {}\n", rfc2822(mail.date_secs)).as_bytes());
    let subject = one_line(mail.subject);
    out.extend_from_slice(format!("Subject: [PATCH] {}\n", header_text(&subject)).as_bytes());
    out.extend_from_slice(
        b"MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n\n",
    );
    let body = mail_body(mail.body);
    if !body.is_empty() {
        out.extend_from_slice(body.as_bytes());
        out.extend_from_slice(b"\n\n");
    }
    for (key, value) in mail.trailers {
        out.extend_from_slice(format!("{key}: {}\n", one_line(value)).as_bytes());
    }
    out.extend_from_slice(b"---\n\n");
    out.extend_from_slice(&diff(changes, Style::Mail, sha256_repo));
    out.extend_from_slice(b"-- \npetard\n\n");
    out
}

/// The `.diff`: a plain git diff for `git apply` or `patch -p1` in the base checkout.
pub fn plain_diff(changes: &[Change], sha256_repo: bool) -> Vec<u8> {
    diff(changes, Style::Plain, sha256_repo)
}

fn diff(changes: &[Change], style: Style, sha256_repo: bool) -> Vec<u8> {
    let mut sorted: Vec<&Change> = changes
        .iter()
        .filter(|c| c.old != c.new && (c.old.is_some() || c.new.is_some()))
        .collect();
    sorted.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    // Exact renames: a deleted path whose mode and bytes a new path has.
    let mut renamed_from: BTreeMap<&str, &str> = BTreeMap::new();
    let mut taken: Vec<&str> = Vec::new();
    for added in sorted.iter().filter(|c| c.old.is_none()) {
        if let Some(gone) = sorted
            .iter()
            .find(|d| d.new.is_none() && d.old == added.new && !taken.contains(&d.path.as_str()))
        {
            taken.push(gone.path.as_str());
            renamed_from.insert(added.path.as_str(), gone.path.as_str());
        }
    }
    let mut out = Vec::new();
    for c in &sorted {
        if taken.contains(&c.path.as_str()) {
            continue;
        }
        if let Some(from) = renamed_from.get(c.path.as_str()) {
            let a = quote(&format!("a/{from}"));
            let b = quote(&format!("b/{}", c.path));
            out.extend_from_slice(format!("diff --git {a} {b}\n").as_bytes());
            out.extend_from_slice(b"similarity index 100%\n");
            out.extend_from_slice(format!("rename from {}\n", quote(from)).as_bytes());
            out.extend_from_slice(format!("rename to {}\n", quote(&c.path)).as_bytes());
            continue;
        }
        match (&c.old, &c.new) {
            (Some((om, _)), Some((nm, _))) if (om == "120000") != (nm == "120000") => {
                // A type change is a deletion and a creation, as git writes it.
                file_diff(&mut out, &c.path, &c.old, &None, style, sha256_repo);
                file_diff(&mut out, &c.path, &None, &c.new, style, sha256_repo);
            }
            _ => file_diff(&mut out, &c.path, &c.old, &c.new, style, sha256_repo),
        }
    }
    out
}

fn file_diff(out: &mut Vec<u8>, path: &str, old: &Side, new: &Side, style: Style, sha256: bool) {
    let zero = if sha256 {
        "0".repeat(64)
    } else {
        "0".repeat(40)
    };
    let a = format!("a/{path}");
    let b = format!("b/{path}");
    out.extend_from_slice(format!("diff --git {} {}\n", quote(&a), quote(&b)).as_bytes());
    let empty: &[u8] = &[];
    let old_bytes = old.as_ref().map_or(empty, |(_, b)| b.as_slice());
    let new_bytes = new.as_ref().map_or(empty, |(_, b)| b.as_slice());
    let old_id = old
        .as_ref()
        .map_or(zero.clone(), |(_, b)| blob_id(b, sha256));
    let new_id = new
        .as_ref()
        .map_or(zero.clone(), |(_, b)| blob_id(b, sha256));
    match (old, new) {
        (None, Some((mode, _))) => {
            out.extend_from_slice(format!("new file mode {mode}\n").as_bytes());
            out.extend_from_slice(format!("index {old_id}..{new_id}\n").as_bytes());
        }
        (Some((mode, _)), None) => {
            out.extend_from_slice(format!("deleted file mode {mode}\n").as_bytes());
            out.extend_from_slice(format!("index {old_id}..{new_id}\n").as_bytes());
        }
        (Some((om, ob)), Some((nm, nb))) => {
            if om != nm {
                out.extend_from_slice(format!("old mode {om}\nnew mode {nm}\n").as_bytes());
            }
            if ob == nb {
                return;
            }
            if om == nm {
                out.extend_from_slice(format!("index {old_id}..{new_id} {nm}\n").as_bytes());
            } else {
                out.extend_from_slice(format!("index {old_id}..{new_id}\n").as_bytes());
            }
        }
        (None, None) => return,
    }
    if old_bytes == new_bytes {
        // An empty file created or deleted: the header is the whole change.
        return;
    }
    if needs_binary(old_bytes, style) || needs_binary(new_bytes, style) {
        out.extend_from_slice(b"GIT binary patch\n");
        binary_hunk(out, new_bytes);
        binary_hunk(out, old_bytes);
        return;
    }
    let from = if old.is_some() {
        quote_tabbed(&a)
    } else {
        "/dev/null".into()
    };
    let to = if new.is_some() {
        quote_tabbed(&b)
    } else {
        "/dev/null".into()
    };
    out.extend_from_slice(format!("--- {from}\n+++ {to}\n").as_bytes());
    text_hunks(out, old_bytes, new_bytes);
}

fn needs_binary(bytes: &[u8], style: Style) -> bool {
    bytes.contains(&0)
        || (style == Style::Mail && (bytes.contains(&b'\r') || std::str::from_utf8(bytes).is_err()))
}

/// Git's object id of a blob: SHA-1, or SHA-256 in a SHA-256 repository.
pub fn blob_id(bytes: &[u8], sha256: bool) -> String {
    let mut data = format!("blob {}\0", bytes.len()).into_bytes();
    data.extend_from_slice(bytes);
    let algo = if sha256 {
        &ring::digest::SHA256
    } else {
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY
    };
    hex(ring::digest::digest(algo, &data).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---- Text hunks ---------------------------------------------------------------------

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            out.push(&bytes[start..=i]);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Same,
    Del,
    Ins,
}

/// The edit script from `a` to `b`: Myers' shortest one, or delete-all-insert-all when it
/// would cost more than [`MAX_EDIT_COST`].
fn edit_script(a: &[&[u8]], b: &[&[u8]]) -> Vec<Op> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (ma, mb) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let mut ops = vec![Op::Same; prefix];
    match myers(ma, mb) {
        Some(mid) => ops.extend(mid),
        None => {
            ops.extend(std::iter::repeat_n(Op::Del, ma.len()));
            ops.extend(std::iter::repeat_n(Op::Ins, mb.len()));
        }
    }
    ops.extend(std::iter::repeat_n(Op::Same, suffix));
    ops
}

fn myers(a: &[&[u8]], b: &[&[u8]]) -> Option<Vec<Op>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m) as usize;
    if max == 0 {
        return Some(Vec::new());
    }
    // Each step walks up to `n + m` lines: keep the whole search within a fixed budget.
    let limit = max.min(MAX_EDIT_COST).min((MAX_DIFF_WORK / max).max(1));
    let off = limit as isize + 1;
    let mut v = vec![0isize; 2 * limit + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=limit as isize {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let i = (k + off) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) {
                v[i + 1]
            } else {
                v[i - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    let d_end = found?;
    trace.push(v);
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (1..=d_end).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let i = (k + off) as usize;
        let prev_k = if k == -d || (k != d && v[i - 1] < v[i + 1]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = v[(prev_k + off) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Same);
            x -= 1;
            y -= 1;
        }
        if x == prev_x {
            ops.push(Op::Ins);
        } else {
            ops.push(Op::Del);
        }
        x = prev_x;
        y = prev_y;
    }
    while x > 0 && y > 0 {
        ops.push(Op::Same);
        x -= 1;
        y -= 1;
    }
    ops.reverse();
    Some(ops)
}

fn text_hunks(out: &mut Vec<u8>, old: &[u8], new: &[u8]) {
    let a = lines(old);
    let b = lines(new);
    let ops = edit_script(&a, &b);
    // Positions (old line, new line) before each op.
    let mut pos = Vec::with_capacity(ops.len() + 1);
    let (mut i, mut j) = (0usize, 0usize);
    for op in &ops {
        pos.push((i, j));
        match op {
            Op::Same => {
                i += 1;
                j += 1;
            }
            Op::Del => i += 1,
            Op::Ins => j += 1,
        }
    }
    pos.push((i, j));
    let changed: Vec<usize> = (0..ops.len()).filter(|&k| ops[k] != Op::Same).collect();
    let mut idx = 0;
    while idx < changed.len() {
        let start = changed[idx].saturating_sub(CONTEXT);
        let mut last = changed[idx];
        while idx + 1 < changed.len() && changed[idx + 1] <= last + 2 * CONTEXT + 1 {
            idx += 1;
            last = changed[idx];
        }
        idx += 1;
        let end = (last + 1 + CONTEXT).min(ops.len());
        let (os, ns) = pos[start];
        let old_count = ops[start..end].iter().filter(|o| **o != Op::Ins).count();
        let new_count = ops[start..end].iter().filter(|o| **o != Op::Del).count();
        let range = |s: usize, c: usize| {
            if c == 0 {
                format!("{s},0")
            } else if c == 1 {
                format!("{}", s + 1)
            } else {
                format!("{},{c}", s + 1)
            }
        };
        out.extend_from_slice(
            format!(
                "@@ -{} +{} @@\n",
                range(os, old_count),
                range(ns, new_count)
            )
            .as_bytes(),
        );
        for k in start..end {
            let (oi, nj) = pos[k];
            let (sign, line) = match ops[k] {
                Op::Same => (b' ', a[oi]),
                Op::Del => (b'-', a[oi]),
                Op::Ins => (b'+', b[nj]),
            };
            out.push(sign);
            out.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                out.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
    }
}

// ---- Binary hunks -------------------------------------------------------------------

const B85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// `literal <len>` and the zlib stream of `bytes` in git's base85 lines, then a blank line.
fn binary_hunk(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(format!("literal {}\n", bytes.len()).as_bytes());
    for chunk in zlib_stored(bytes).chunks(52) {
        let len = chunk.len();
        out.push(if len <= 26 {
            b'A' + len as u8 - 1
        } else {
            b'a' + len as u8 - 27
        });
        for quad in chunk.chunks(4) {
            let mut word = [0u8; 4];
            word[..quad.len()].copy_from_slice(quad);
            let mut acc = u32::from_be_bytes(word);
            let mut enc = [0u8; 5];
            for slot in enc.iter_mut().rev() {
                *slot = B85[(acc % 85) as usize];
                acc /= 85;
            }
            out.extend_from_slice(&enc);
        }
        out.push(b'\n');
    }
    out.push(b'\n');
}

/// A zlib stream of stored (uncompressed) deflate blocks: exact, and no dependency.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(0xffff).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let (mut s1, mut s2) = (1u32, 0u32);
    for b in data {
        s1 = (s1 + u32::from(*b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    out.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    out
}

// ---- Names and mail text ------------------------------------------------------------

/// A path as git writes it: C-quoted when it holds a control character, `"`, `\` or a
/// byte above 0x7f.
fn quote(name: &str) -> String {
    let needs = name
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || b >= 0x80);
    if !needs {
        return name.to_string();
    }
    let mut out = String::from("\"");
    for b in name.bytes() {
        match b {
            b'\x07' => out.push_str("\\a"),
            b'\x08' => out.push_str("\\b"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\x0b' => out.push_str("\\v"),
            b'\x0c' => out.push_str("\\f"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b if !(0x20..0x7f).contains(&b) => out.push_str(&format!("\\{b:03o}")),
            b => out.push(b as char),
        }
    }
    out.push('"');
    out
}

/// `---`/`+++` names: git ends an unquoted name holding a space with a tab.
fn quote_tabbed(name: &str) -> String {
    let q = quote(name);
    if !q.starts_with('"') && q.contains(' ') {
        format!("{q}\t")
    } else {
        q
    }
}

fn one_line(text: &str) -> String {
    let line = text
        .split(['\n', '\r'])
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    line.chars().filter(|c| !c.is_control()).collect()
}

/// An RFC 2047 encoded word when the text is not plain ASCII, or when it holds `=?`: the
/// summary is the agent's text, and `git am` would decode an encoded word in it into other
/// text, so the commit subject would not be what the person saw (#978 follow-up).
fn header_text(text: &str) -> String {
    if !text.contains("=?") && text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        text.to_string()
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            crate::human_sig::encode_base64(text.as_bytes())
        )
    }
}

/// The body lines after the subject, with every line `git am` would read as the end of
/// the message (`---`, `diff -`, `Index: `) or an mbox separator (`From `) indented.
///
/// The summary is the agent's text, so nothing in it may reach `git am` as mail data:
/// - the first line is indented when `git mailinfo` could take it as an in-body header
///   (`From:`, `Subject:`, `Date:`, or any `Key:` line, `[PATCH] `, `>From `), which would
///   set the commit's author, subject or date. Only the first body line can start one, and
///   an indented line never does;
/// - every scissors mark (`>8`, `8<`, `>%`, `%<`) gets a space inside, so no line is a
///   scissors line under `git am --scissors` (which drops what came before and reads
///   in-body headers again after it).
fn mail_body(summary: &str) -> String {
    // Control characters go first, so a line of them cannot turn blank after the checks
    // below (a blank line keeps `git mailinfo` looking for in-body headers).
    let clean = |l: &str| -> String {
        l.chars()
            .filter(|c| *c == '\t' || !c.is_control())
            .collect()
    };
    let mut rest = summary
        .lines()
        .map(clean)
        .skip_while(|l| l.trim().is_empty())
        .skip(1)
        .collect::<Vec<_>>();
    while rest.first().is_some_and(|l| l.trim().is_empty()) {
        rest.remove(0);
    }
    while rest.last().is_some_and(|l| l.trim().is_empty()) {
        rest.pop();
    }
    rest.iter()
        .enumerate()
        .map(|(i, l)| {
            let l = break_scissors(l);
            let t = l.trim_start();
            if t.starts_with("---")
                || t.starts_with("diff -")
                || t.starts_with("Index: ")
                || t.starts_with("From ")
                || t.starts_with(">From ")
                || (i == 0 && header_like(&l))
            {
                format!("  {l}")
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `git mailinfo` could read `line`, at the start of the body, as an in-body
/// header: a `Name:` start (it knows `From`, `Subject` and `Date`; any name is refused
/// here), `[PATCH]` or `>From`.
fn header_like(line: &str) -> bool {
    if line.starts_with("[PATCH]") || line.starts_with(">From") {
        return true;
    }
    match line.split_once(':') {
        Some((name, _)) => {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b':')
        }
        None => false,
    }
}

/// `>8`, `8<`, `>%` and `%<` with a space inside, so no line is a `git am --scissors` mark.
fn break_scissors(line: &str) -> String {
    line.replace(">8", "> 8")
        .replace("8<", "8 <")
        .replace(">%", "> %")
        .replace("%<", "% <")
}

/// `Thu, 01 Jan 1970 00:00:00 +0000`.
pub fn rfc2822(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {d:02} {} {y} {:02}:{:02}:{:02} +0000",
        DAYS[(days % 7) as usize],
        MONTHS[(m - 1) as usize],
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// RFC 3339 UTC, `1970-01-01T00:00:00Z`.
pub fn rfc3339(secs: u64) -> String {
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_blob_ids_match_git() {
        assert_eq!(rfc2822(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(rfc2822(1_700_000_000), "Tue, 14 Nov 2023 22:13:20 +0000");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        // `git hash-object /dev/null`.
        assert_eq!(
            blob_id(b"", false),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            blob_id(b"", true),
            "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
        );
    }

    #[test]
    fn hunks_are_minimal_and_quoting_is_gits() {
        let mut out = Vec::new();
        text_hunks(&mut out, b"a\nb\nc\n", b"a\nB\nc");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "@@ -1,3 +1,3 @@\n a\n-b\n-c\n+B\n+c\n\\ No newline at end of file\n"
        );
        // Past the edit budget the hunk is the whole file, still exact.
        let old: Vec<u8> = (0..1500)
            .flat_map(|i| format!("o{i}\n").into_bytes())
            .collect();
        let new: Vec<u8> = (0..1500)
            .flat_map(|i| format!("n{i}\n").into_bytes())
            .collect();
        let mut out = Vec::new();
        text_hunks(&mut out, &old, &new);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("@@ -1,1500 +1,1500 @@\n-o0\n"),
            "{}",
            &text[..40]
        );
        assert_eq!(text.lines().filter(|l| l.starts_with('-')).count(), 1500);
        assert_eq!(text.lines().filter(|l| l.starts_with('+')).count(), 1500);
        assert_eq!(quote("a/b c"), "a/b c");
        assert_eq!(quote_tabbed("a/b c"), "a/b c\t");
        assert_eq!(quote("a/\u{e9}\t\"x"), "\"a/\\303\\251\\t\\\"x\"");
    }

    /// The subject `git mailinfo` reads from the patch for `subject` (#978 follow-up).
    fn mailinfo_subject(subject: &str) -> String {
        let patch = format_patch(
            &[],
            &Mail {
                author: "Petard <petard@example.invalid>",
                date_secs: 1_700_000_000,
                subject,
                body: "",
                trailers: &[],
            },
            false,
        );
        let dir = std::env::temp_dir().join(format!(
            "petard-mailinfo-{}-{}",
            std::process::id(),
            subject.len()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mut child = std::process::Command::new("git")
            .arg("mailinfo")
            .arg(dir.join("msg"))
            .arg(dir.join("patch"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        use std::io::Write as _;
        child.stdin.take().unwrap().write_all(&patch).unwrap();
        let out = child.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        text.lines()
            .find_map(|l| l.strip_prefix("Subject: "))
            .unwrap_or_default()
            .to_string()
    }

    /// A summary line that looks like an RFC 2047 encoded word reaches the commit as typed:
    /// `git am` must not decode it into other text.
    #[test]
    fn an_encoded_word_subject_is_kept_as_typed() {
        for subject in [
            "=?UTF-8?B?SGVsbG8gd29ybGQ=?=",
            "fix =?utf-8?q?caf=C3=A9?= parsing",
            "a =? b",
            "plain subject",
            "caf\u{e9} cr\u{e8}me",
        ] {
            assert_eq!(mailinfo_subject(subject), subject, "{subject}");
        }
    }
}
