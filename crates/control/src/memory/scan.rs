// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory scans for `search_memory`, `who_points_to` and `telescope` (#505): which
//! regions a scan covers, the bounds every scan keeps, and matching inside the chunks
//! `ProcPtraceSource` reads (int3 bytes masked, unreadable pages as holes). Reading and
//! labelling hits is the session's (`debug/scan_tools.rs`).

use super::MemRegion;
use serde::Serialize;
use serde_json::Value;

/// Bytes read per `process_vm_readv` call.
pub const CHUNK: u64 = 1 << 20;
/// Bytes a scan reads by default, and at most.
pub const DEFAULT_BUDGET: u64 = 256 << 20;
pub const MAX_BUDGET: u64 = 2 << 30;
/// Hits returned by default, and at most.
pub const DEFAULT_HITS: usize = 20;
pub const MAX_HITS: usize = 1000;
/// Anonymous mappings larger than this (ASan shadow, `MAP_NORESERVE` arenas) are
/// scanned only when named by range.
pub const BIG_ANON: u64 = 256 << 20;
/// Longest pattern `search_memory` takes.
pub const MAX_PATTERN: usize = 4096;

/// The region classes a scan can name.
pub const CLASSES: [&str; 6] = ["heap", "stack", "anon", "data", "code", "all"];

/// What a mapping is, for region selection: `heap`, `stack`, `anon`, `data` (file-backed,
/// not executable: `.data`, `.bss` pages, `.rodata`), `code` (file-backed executable),
/// `special` (`[vvar]`, `[vdso]`, `[vsyscall]`) or `device` (`/dev/...` other than shared
/// memory).
pub fn region_class(r: &MemRegion) -> &'static str {
    let p = r.path.as_str();
    if p == "[heap]" {
        "heap"
    } else if p.starts_with("[stack") {
        "stack"
    } else if p.starts_with('[') {
        "special"
    } else if p.is_empty() {
        "anon"
    } else if p.starts_with("/dev/") && !p.starts_with("/dev/shm/") && !p.starts_with("/dev/zero") {
        "device"
    } else if r.perms.as_bytes().get(2) == Some(&b'x') {
        "code"
    } else {
        "data"
    }
}

/// Which memory a scan covers: region classes, or explicit `[start, end)` ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Classes(Vec<&'static str>),
    Ranges(Vec<(u64, u64)>),
}

/// A `regions` entry as an error shows it: quoted when it reads as a range or a class
/// name (hex digits, `x`, `-`, letters of a class, at most 40 characters), otherwise only
/// its length. A mistyped argument may be the very secret being searched for.
fn shown(s: &str) -> String {
    let plain = s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, 'x' | 'X' | '-' | ' '))
        || CLASSES.iter().any(|c| c.eq_ignore_ascii_case(s));
    if plain {
        format!("{s:?}")
    } else {
        format!("({} bytes, not shown)", s.len())
    }
}

/// The JSON type of `v`, for an error that must not echo its value.
fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

impl Selection {
    /// `regions`: absent for the default (`heap`, `stack`, `anon`, `data`), else an
    /// array of class names or of `"0xstart-0xend"` ranges (not mixed).
    pub fn parse(v: Option<&Value>) -> Result<Self, String> {
        let items = match v {
            None | Some(Value::Null) => {
                return Ok(Self::Classes(vec!["heap", "stack", "anon", "data"]))
            }
            Some(Value::Array(a)) if !a.is_empty() => a,
            Some(other) => {
                return Err(format!(
                    "regions must be a non-empty array of classes ({}) or \"0xstart-0xend\" \
                     ranges, got {}",
                    CLASSES.join(", "),
                    json_kind(other)
                ))
            }
        };
        let mut classes = Vec::new();
        let mut ranges = Vec::new();
        for item in items {
            let s = item
                .as_str()
                .ok_or_else(|| format!("regions entries are strings, got {}", json_kind(item)))?;
            if let Some(c) = CLASSES.iter().find(|c| **c == s) {
                classes.push(*c);
            } else if let Some((a, b)) = s.split_once('-') {
                let num = |t: &str| {
                    let t = t.trim();
                    let t = t.strip_prefix("0x").unwrap_or(t);
                    u64::from_str_radix(t, 16)
                        .map_err(|_| format!("bad range {}: hex expected", shown(s)))
                };
                let (start, end) = (num(a)?, num(b)?);
                if end <= start {
                    return Err(format!("bad range {}: end must be above start", shown(s)));
                }
                ranges.push((start, end));
            } else {
                return Err(format!(
                    "unknown region {}: use {} or \"0xstart-0xend\"",
                    shown(s),
                    CLASSES.join(", ")
                ));
            }
        }
        match (classes.is_empty(), ranges.is_empty()) {
            (false, true) => Ok(Self::Classes(classes)),
            (true, false) => Ok(Self::Ranges(ranges)),
            _ => Err("regions takes class names or ranges, not both".into()),
        }
    }
}

/// A span a scan reads, inside one mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
    pub label: String,
}

/// A mapping, or part of a named range, the scan did not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub start_hex: String,
    pub end_hex: String,
    pub len: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    pub reason: String,
}

impl Skipped {
    pub fn new(start: u64, end: u64, path: &str, reason: impl Into<String>) -> Self {
        Self {
            start_hex: format!("0x{start:x}"),
            end_hex: format!("0x{end:x}"),
            len: end - start,
            path: path.to_string(),
            reason: reason.into(),
        }
    }
}

fn label(r: &MemRegion) -> String {
    if r.path.is_empty() {
        "anon".into()
    } else {
        r.path.rsplit('/').next().unwrap_or(&r.path).to_string()
    }
}

/// The spans to read for `sel`, in address order, and what was left out and why.
/// - Never read: mappings without `r` (guard pages, `---p` reservations), `[vvar]` /
///   `[vsyscall]` and devices.
/// - By class: `all` is every class but leaves out anonymous mappings over `BIG_ANON`,
///   which only a range names; `[vdso]` counts as `code`.
/// - By range: the readable parts of the mappings it overlaps; unmapped gaps are listed.
pub fn plan(regions: &[MemRegion], sel: &Selection) -> (Vec<Span>, Vec<Skipped>) {
    let mut spans = Vec::new();
    let mut skipped = Vec::new();
    let unreadable = |r: &MemRegion| -> Option<&'static str> {
        if !r.perms.starts_with('r') {
            Some("no read permission")
        } else if r.path == "[vvar]" || r.path == "[vvar_vclock]" || r.path == "[vsyscall]" {
            Some("special mapping")
        } else if region_class(r) == "device" {
            Some("device mapping")
        } else {
            None
        }
    };
    match sel {
        Selection::Classes(classes) => {
            let all = classes.contains(&"all");
            for r in regions {
                let mut class = region_class(r);
                if r.path == "[vdso]" {
                    class = "code";
                }
                let wanted = all || classes.contains(&class);
                if let Some(why) = unreadable(r) {
                    if wanted || class != "code" {
                        skipped.push(Skipped::new(r.start, r.end, &r.path, why));
                    }
                    continue;
                }
                if !wanted {
                    continue;
                }
                if class == "anon" && r.end - r.start > BIG_ANON {
                    skipped.push(Skipped::new(
                        r.start,
                        r.end,
                        &r.path,
                        format!(
                            "anonymous mapping over {} MiB: name its range to scan it",
                            BIG_ANON >> 20
                        ),
                    ));
                    continue;
                }
                spans.push(Span {
                    start: r.start,
                    end: r.end,
                    label: label(r),
                });
            }
        }
        Selection::Ranges(ranges) => {
            let mut ranges = ranges.clone();
            ranges.sort_unstable();
            for (start, end) in ranges {
                let mut cur = start;
                for r in regions.iter().filter(|r| r.start < end && start < r.end) {
                    let s = r.start.max(start);
                    let e = r.end.min(end);
                    if cur < s {
                        skipped.push(Skipped::new(cur, s, "", "unmapped"));
                    }
                    cur = cur.max(e);
                    match unreadable(r) {
                        Some(why) => skipped.push(Skipped::new(s, e, &r.path, why)),
                        None => spans.push(Span {
                            start: s,
                            end: e,
                            label: label(r),
                        }),
                    }
                }
                if cur < end {
                    skipped.push(Skipped::new(cur, end, "", "unmapped"));
                }
            }
        }
    }
    (spans, skipped)
}

/// What `search_memory` looks for, as bytes.
pub fn pattern_bytes(args: &Value) -> Result<Vec<u8>, String> {
    let given: Vec<&str> = ["pattern_hex", "string", "value"]
        .into_iter()
        .filter(|k| args.get(*k).is_some_and(|v| !v.is_null()))
        .collect();
    if given.len() != 1 {
        return Err("pass exactly one of pattern_hex, string or value".into());
    }
    let bytes = match given[0] {
        "pattern_hex" => {
            let s = args["pattern_hex"]
                .as_str()
                .ok_or("pattern_hex must be a hex string")?;
            let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
            hex::decode(clean.strip_prefix("0x").unwrap_or(&clean))
                .map_err(|e| format!("pattern_hex is not hex: {e}"))?
        }
        "string" => args["string"]
            .as_str()
            .ok_or("string must be a string")?
            .as_bytes()
            .to_vec(),
        _ => int_bytes(&args["value"])?,
    };
    if bytes.is_empty() || bytes.len() > MAX_PATTERN {
        return Err(format!(
            "the pattern must be 1..={MAX_PATTERN} bytes, got {}",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// `value: {int, size: 1|2|4|8, endian: "little"|"big"}`: `int` is a number or a
/// `"0x.."` / `"-3"` string; it must fit `size` bytes signed or unsigned.
pub fn int_bytes(v: &Value) -> Result<Vec<u8>, String> {
    let size = v.get("size").and_then(Value::as_u64).unwrap_or(8);
    if ![1, 2, 4, 8].contains(&size) {
        return Err(format!("value.size must be 1, 2, 4 or 8, got {size}"));
    }
    let raw = v.get("int").ok_or("value.int required")?;
    let n: i128 = match raw {
        Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .ok_or("value.int must be an integer")?,
        Value::String(s) => {
            let t = s.trim();
            let (neg, t) = match t.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, t),
            };
            let m = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                Some(h) => u64::from_str_radix(h, 16),
                None => t.parse::<u64>(),
            }
            .map_err(|_| format!("value.int {s:?} is not an integer"))?;
            if neg {
                -i128::from(m)
            } else {
                i128::from(m)
            }
        }
        other => return Err(format!("value.int must be an integer, got {other}")),
    };
    let bits = size * 8;
    let min = -(1i128 << (bits - 1));
    let max = (1i128 << bits) - 1;
    if n < min || n > max {
        return Err(format!("value.int {n} does not fit {size} bytes"));
    }
    let le = (n as u128 as u64).to_le_bytes();
    let mut out = le[..size as usize].to_vec();
    match v.get("endian").and_then(Value::as_str).unwrap_or("little") {
        "little" => {}
        "big" => out.reverse(),
        e => return Err(format!("value.endian must be little or big, got {e}")),
    }
    Ok(out)
}

/// Whether any byte of `[addr, addr + len)` is in a hole of a chunk read at `base`.
pub fn in_hole(holes: &[super::source::Hole], addr: u64, len: u64) -> bool {
    holes
        .iter()
        .any(|h| h.addr < addr + len && addr < h.addr + h.len)
}

/// Addresses (`base + offset`) in `hay` where `needle` starts, below `limit` and
/// multiples of `align`. Overlapping matches all count (`AAAA` is at four places in
/// `AAAAAAA`): each search resumes one byte past the last match, so a match that the
/// alignment rejects never hides an aligned one inside it.
pub fn find_at(hay: &[u8], needle: &[u8], base: u64, align: u64, limit: u64) -> Vec<u64> {
    let finder = memchr::memmem::Finder::new(needle);
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = hay.get(from..).and_then(|rest| finder.find(rest)) {
        let off = from + i;
        let at = base + off as u64;
        if at >= limit {
            break;
        }
        if at.is_multiple_of(align) {
            out.push(at);
        }
        from = off + 1;
    }
    out
}

/// Addresses of the 8-aligned words in `hay` (read at `base`) whose value is in
/// `[lo, hi)`.
pub fn words_in(hay: &[u8], base: u64, lo: u64, hi: u64) -> Vec<u64> {
    let first = ((8 - base % 8) % 8) as usize;
    hay.get(first..)
        .unwrap_or_default()
        .chunks_exact(8)
        .enumerate()
        .filter_map(|(i, w)| {
            let v = u64::from_le_bytes(w.try_into().ok()?);
            (lo <= v && v < hi).then_some(base + first as u64 + 8 * i as u64)
        })
        .collect()
}

/// A preview when `bytes` start with at least 4 printable ASCII characters: up to the
/// first NUL or non-printable byte, at most 48 characters.
pub fn string_preview(bytes: &[u8]) -> Option<String> {
    let printable = |b: &u8| (0x20..0x7f).contains(b) || *b == b'\t' || *b == b'\n';
    let n = bytes.iter().take_while(|b| printable(b)).count();
    if n < 4 {
        return None;
    }
    let shown = String::from_utf8_lossy(&bytes[..n.min(48)]).into_owned();
    Some(if n > 48 { format!("{shown}...") } else { shown })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn region(start: u64, end: u64, perms: &str, path: &str) -> MemRegion {
        MemRegion {
            start,
            end,
            start_hex: format!("0x{start:x}"),
            end_hex: format!("0x{end:x}"),
            size: end - start,
            perms: perms.into(),
            offset: 0,
            dev: "00:00".into(),
            inode: 0,
            path: path.into(),
            group: String::new(),
            jit_like: false,
            rwx: false,
        }
    }

    fn maps() -> Vec<MemRegion> {
        vec![
            region(0x400000, 0x401000, "r--p", "/bin/t"),
            region(0x401000, 0x402000, "r-xp", "/bin/t"),
            region(0x404000, 0x405000, "rw-p", "/bin/t"),
            region(0x405000, 0x426000, "rw-p", "[heap]"),
            region(0x7f0000000000, 0x7f0040000000, "rw-p", ""),
            region(0x7f0040000000, 0x7f0040001000, "rw-p", ""),
            region(0x7f0040001000, 0x7f0040002000, "---p", ""),
            region(0x7f0040002000, 0x7f0040003000, "rw-p", ""),
            region(0x7ffd00000000, 0x7ffd00021000, "rw-p", "[stack]"),
            region(0x7ffd00030000, 0x7ffd00034000, "r--p", "[vvar]"),
            region(0x7ffd00034000, 0x7ffd00036000, "r-xp", "[vdso]"),
        ]
    }

    #[test]
    fn default_plan_skips_big_anon_guards_and_code() {
        let sel = Selection::parse(None).unwrap();
        let (spans, skipped) = plan(&maps(), &sel);
        let starts: Vec<u64> = spans.iter().map(|s| s.start).collect();
        assert_eq!(
            starts,
            [
                0x400000,
                0x404000,
                0x405000,
                0x7f0040000000,
                0x7f0040002000,
                0x7ffd00000000
            ]
        );
        let reasons: Vec<&str> = skipped.iter().map(|s| s.reason.as_str()).collect();
        assert!(
            reasons[0].starts_with("anonymous mapping over 256 MiB"),
            "{reasons:?}"
        );
        assert!(reasons.contains(&"no read permission"), "{reasons:?}");
        assert!(reasons.contains(&"special mapping"), "{reasons:?}");
        // code is not scanned by default, and not listed as skipped either.
        assert!(skipped.iter().all(|s| s.start_hex != "0x401000"));
        let code = plan(&maps(), &Selection::Classes(vec!["code"])).0;
        assert_eq!(code.len(), 2, "{code:?}");
    }

    #[test]
    fn ranges_cover_readable_parts_and_list_the_rest() {
        let sel = Selection::parse(Some(&json!(["0x7f0040000800-0x7f0040004000"]))).unwrap();
        let (spans, skipped) = plan(&maps(), &sel);
        assert_eq!(
            spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(),
            [
                (0x7f0040000800, 0x7f0040001000),
                (0x7f0040002000, 0x7f0040003000)
            ]
        );
        let reasons: Vec<&str> = skipped.iter().map(|s| s.reason.as_str()).collect();
        assert_eq!(reasons, ["no read permission", "unmapped"]);
        // A named range scans a big anonymous mapping.
        let sel = Selection::parse(Some(&json!(["0x7f0000000000-0x7f0000100000"]))).unwrap();
        assert_eq!(plan(&maps(), &sel).0.len(), 1);
        assert!(Selection::parse(Some(&json!(["heap", "0x1-0x2"]))).is_err());
        assert!(Selection::parse(Some(&json!(["0x2-0x1"]))).is_err());
    }

    #[test]
    fn region_errors_never_echo_what_could_be_a_secret() {
        let err = |v: Value| match Selection::parse(Some(&v)) {
            Err(e) => e,
            Ok(_) => panic!("{v} accepted"),
        };
        // A mistyped range that reads as one is quoted, to fix it.
        assert!(err(json!(["0x2-0x1"])).contains("\"0x2-0x1\""));
        assert!(err(json!(["0x10-0xzz"])).contains("hex expected"));
        // Anything else shows only its length.
        for secret in ["SECRET-TOKEN-region", "hunter2", "pass-word-0x1"] {
            let e = err(json!([secret]));
            assert!(!e.contains(secret) && !e.contains("SECRET"), "{e}");
            assert!(
                e.contains(&format!("({} bytes, not shown)", secret.len())),
                "{e}"
            );
        }
        for v in [
            json!("SECRET"),
            json!({ "k": "SECRET" }),
            json!([{ "k": "SECRET" }]),
        ] {
            let e = err(v);
            assert!(!e.contains("SECRET"), "{e}");
        }
        assert!(Selection::parse(Some(&json!(["bss"]))).is_err());
    }

    #[test]
    fn patterns_from_hex_strings_and_integers() {
        let p = |v: Value| pattern_bytes(&v);
        assert_eq!(
            p(json!({"pattern_hex": "de ad be ef"})).unwrap(),
            [0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(p(json!({"string": "abc"})).unwrap(), b"abc");
        assert_eq!(
            p(json!({"value": {"int": "0x11223344", "size": 4}})).unwrap(),
            [0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(
            p(json!({"value": {"int": 0x1122, "size": 2, "endian": "big"}})).unwrap(),
            [0x11, 0x22]
        );
        assert_eq!(
            p(json!({"value": {"int": -2, "size": 2}})).unwrap(),
            [0xfe, 0xff]
        );
        assert!(p(json!({"value": {"int": 256, "size": 1}})).is_err());
        assert!(p(json!({"value": {"int": 1, "size": 3}})).is_err());
        assert!(p(json!({"string": "a", "pattern_hex": "00"})).is_err());
        assert!(p(json!({})).is_err());
    }

    #[test]
    fn matching_respects_alignment_limits_and_words() {
        let hay = b"xxneedlexneedle";
        assert_eq!(
            find_at(hay, b"needle", 0x1000, 1, u64::MAX),
            [0x1002, 0x1009]
        );
        assert_eq!(find_at(hay, b"needle", 0x1000, 2, u64::MAX), [0x1002]);
        assert_eq!(find_at(hay, b"needle", 0x1000, 1, 0x1009), [0x1002]);
        // Overlapping matches are all found.
        assert_eq!(
            find_at(b"AAAAAAA", b"AAAA", 0x100, 1, u64::MAX),
            [0x100, 0x101, 0x102, 0x103]
        );
        // An unaligned match does not hide the aligned ones it overlaps.
        let mut zeros = vec![0u8; 33];
        zeros[0] = 0x11;
        zeros[32] = 0x22;
        assert_eq!(find_at(&zeros, &[0; 8], 200, 8, u64::MAX), [208, 216, 224]);
        assert_eq!(find_at(&zeros, &[0; 8], 200, 1, u64::MAX).len(), 24);
        // A periodic pattern, as pointer-sized words repeat: every period, then aligned.
        let periodic = b"abababababab";
        assert_eq!(
            find_at(periodic, b"abab", 0x40, 1, u64::MAX),
            [0x40, 0x42, 0x44, 0x46, 0x48]
        );
        assert_eq!(
            find_at(periodic, b"abab", 0x40, 4, u64::MAX),
            [0x40, 0x44, 0x48]
        );
        let mut ptrs = Vec::new();
        for _ in 0..3 {
            ptrs.extend_from_slice(&0x7000u64.to_le_bytes());
        }
        assert_eq!(
            find_at(&ptrs, &0x7000u64.to_le_bytes(), 0x3000, 8, u64::MAX),
            [0x3000, 0x3008, 0x3010]
        );
        let mut words = vec![0u8; 32];
        words[8..16].copy_from_slice(&0x5010u64.to_le_bytes());
        words[24..32].copy_from_slice(&0x6000u64.to_le_bytes());
        assert_eq!(words_in(&words, 0x2000, 0x5000, 0x5040), [0x2008]);
        assert_eq!(string_preview(b"hello\0junk").as_deref(), Some("hello"));
        assert_eq!(string_preview(b"hi\0"), None);
    }
}
