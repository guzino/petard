// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Human-facing memory surface: the lock-free [`MemoryView`] registry, full
//! `/proc/<pid>/maps` regions, and the read-only `/api/memory/*` routes.
//!
//! Route handlers read only the registry and never take the `AppState` lock,
//! which an MCP `continue` holds while the debuggee runs.

pub mod asan;
pub mod classify;
pub mod dirty;
pub mod ledger;
pub mod reads;
pub mod scan;
pub mod source;
pub mod view;

pub use ledger::{MemOpKind, MemOpRecord, MemoryLedger, OpMeta, RecordOpInput};
pub use view::{MemoryView, TargetSnapshot, TargetState};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const SCHEMA: u32 = 1;
const MAPS_DEFAULT_LIMIT: usize = 256;
const MAPS_MAX_LIMIT: usize = 2048;

/// One `/proc/<pid>/maps` line with every field kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemRegion {
    pub start: u64,
    pub end: u64,
    pub start_hex: String,
    pub end_hex: String,
    pub size: u64,
    pub perms: String,
    pub offset: u64,
    pub dev: String,
    pub inode: u64,
    pub path: String,
    /// Same taxonomy as IR Graph region groups: `jit`, `anon`, `[stack]`, or a basename.
    pub group: String,
    /// Anonymous executable mapping (JIT or dynamically generated code).
    pub jit_like: bool,
    pub rwx: bool,
}

impl MemRegion {
    fn identity(&self) -> (u64, u64, &str, u64, u64, &str) {
        (
            self.start,
            self.end,
            self.perms.as_str(),
            self.offset,
            self.inode,
            self.path.as_str(),
        )
    }

    fn contains(&self, addr: u64) -> bool {
        self.start <= addr && addr < self.end
    }
}

pub fn target_id(pid: i32) -> String {
    format!("pid:{pid}")
}

/// Parses an opaque `pid:<N>` target id.
pub fn parse_target(id: &str) -> Option<i32> {
    id.strip_prefix("pid:")?
        .parse::<i32>()
        .ok()
        .filter(|p| *p > 0)
}

pub fn read_regions(pid: i32) -> Result<Vec<MemRegion>> {
    let bytes = std::fs::read(format!("/proc/{pid}/maps")).context("read maps")?;
    Ok(parse_maps_bytes(&bytes))
}

/// `/proc/<pid>/maps` as the kernel wrote it. A mapped file's name is any bytes but
/// `\n` (written as `\012`), so it is converted lossily: one name that is not UTF-8
/// costs only its own bytes, not the whole map (#736).
pub fn parse_maps_bytes(bytes: &[u8]) -> Vec<MemRegion> {
    parse_maps_text(&String::from_utf8_lossy(bytes))
}

/// Split on `\n` only: a path may end in `\r`, which `str::lines` would drop (#736).
pub fn parse_maps_text(text: &str) -> Vec<MemRegion> {
    text.split('\n').filter_map(parse_maps_line).collect()
}

/// The next space-separated field of `rest` and what follows it.
fn maps_field(rest: &str) -> Option<(&str, &str)> {
    let rest = rest.trim_start_matches(' ');
    let end = rest.find(' ').unwrap_or(rest.len());
    Some(&rest[..end])
        .filter(|f| !f.is_empty())
        .map(|f| (f, &rest[end..]))
}

fn parse_maps_line(line: &str) -> Option<MemRegion> {
    let (range, rest) = maps_field(line)?;
    let (start, end) = range.split_once('-')?;
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;
    let (perms, rest) = maps_field(rest)?;
    let perms = perms.to_string();
    let (offset, rest) = maps_field(rest)?;
    let offset = u64::from_str_radix(offset, 16).ok()?;
    let (dev, rest) = maps_field(rest)?;
    let dev = dev.to_string();
    let (inode, rest) = maps_field(rest)?;
    let inode = inode.parse::<u64>().ok()?;
    // The path is the rest of the line after the kernel's column padding, kept
    // byte for byte (consecutive spaces, a trailing " (deleted)") (#731).
    let path = rest.trim_start_matches(' ').to_string();
    let exec = perms.as_bytes().get(2) == Some(&b'x');
    let jit_like = exec && (path.is_empty() || path.starts_with("[anon"));
    let rwx = perms.starts_with("rwx");
    let group = region_group(&path, jit_like);
    Some(MemRegion {
        start,
        end,
        start_hex: format!("0x{start:x}"),
        end_hex: format!("0x{end:x}"),
        size: end.saturating_sub(start),
        perms,
        offset,
        dev,
        inode,
        path,
        group,
        jit_like,
        rwx,
    })
}

fn region_group(path: &str, jit_like: bool) -> String {
    if jit_like {
        "jit".into()
    } else if path.is_empty() {
        "anon".into()
    } else if path.starts_with('[') {
        path.into()
    } else {
        path.rsplit('/').next().unwrap_or(path).into()
    }
}

/// Stable FNV-1a digest of the region list, so clients can skip unchanged maps.
pub fn regions_hash(regions: &[MemRegion]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for r in regions {
        let line = format!(
            "{:x}-{:x} {} {:x} {} {} {}\n",
            r.start, r.end, r.perms, r.offset, r.dev, r.inode, r.path
        );
        for b in line.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// Counts of regions present only in `new` (added) and only in `old` (removed).
pub fn regions_delta(old: &[MemRegion], new: &[MemRegion]) -> (usize, usize) {
    use std::collections::HashSet;
    let a: HashSet<_> = old.iter().map(MemRegion::identity).collect();
    let b: HashSet<_> = new.iter().map(MemRegion::identity).collect();
    (b.difference(&a).count(), a.difference(&b).count())
}

pub fn is_memory_api(path: &str) -> bool {
    path == "/api/memory" || path.starts_with("/api/memory/")
}

#[cfg(test)]
fn handle(
    view: &MemoryView,
    method: &str,
    path: &str,
    params: &BTreeMap<String, String>,
) -> (u16, Value) {
    handle_with_body(view, method, path, params, &[])
}

/// Serves one `/api/memory/*` request from the registry and lock-free reads alone.
pub fn handle_with_body(
    view: &MemoryView,
    method: &str,
    path: &str,
    params: &BTreeMap<String, String>,
    body: &[u8],
) -> (u16, Value) {
    handle_with_source(
        view,
        method,
        path,
        params,
        body,
        source::ProcPtraceSource::read,
    )
}

pub(crate) fn handle_with_source(
    view: &MemoryView,
    method: &str,
    path: &str,
    params: &BTreeMap<String, String>,
    body: &[u8],
    src: reads::Source,
) -> (u16, Value) {
    let (status, out) = match (method, path) {
        ("GET", "/api/memory/targets") => (200, targets_body(view)),
        ("GET", "/api/memory/maps") => with_target(view, params, |t| maps_body(view, &t, params)),
        ("GET", "/api/memory/regs") => with_target(view, params, |t| regs_body(view, &t, params)),
        ("GET", "/api/memory/ops") => ledger::handle_ops(view, params),
        ("GET", "/api/memory/read") => {
            with_target(view, params, |t| reads::read_body(view, src, &t, params))
        }
        ("POST", "/api/memory/read_batch") => reads::read_batch(view, src, body),
        ("POST", "/api/memory/eval") => reads::eval(view, src, body),
        (
            _,
            "/api/memory/targets"
            | "/api/memory/maps"
            | "/api/memory/regs"
            | "/api/memory/ops"
            | "/api/memory/read"
            | "/api/memory/read_batch"
            | "/api/memory/eval",
        ) => (405, json!({ "error": "method_not_allowed" })),
        _ => (404, json!({ "error": "not_found" })),
    };
    if status == 200 {
        (status, out)
    } else {
        error(view, status, out)
    }
}

fn error(view: &MemoryView, status: u16, mut body: Value) -> (u16, Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("schema".into(), json!(SCHEMA));
        obj.insert("sandbox_backend".into(), json!(view.sandbox_backend()));
    }
    (status, body)
}

fn with_target(
    view: &MemoryView,
    params: &BTreeMap<String, String>,
    f: impl FnOnce(TargetSnapshot) -> (u16, Value),
) -> (u16, Value) {
    let Some(raw) = params.get("target").filter(|s| !s.is_empty()) else {
        return error(view, 400, json!({ "error": "target_required" }));
    };
    let Some(pid) = parse_target(raw) else {
        return error(
            view,
            400,
            json!({ "error": "bad_target", "detail": "target must be pid:<N>" }),
        );
    };
    match view.get(pid) {
        Some(t) => {
            let (status, body) = f(t);
            if status == 200 {
                (status, body)
            } else {
                error(view, status, body)
            }
        }
        None => error(
            view,
            404,
            json!({ "error": "unknown_target", "target_id": raw }),
        ),
    }
}

fn targets_body(view: &MemoryView) -> Value {
    let targets: Vec<Value> = view
        .targets()
        .iter()
        .map(|t| {
            json!({
                "target_id": target_id(t.pid),
                "pid": t.pid,
                "program": t.program,
                "state": t.state,
                "epoch": t.epoch,
                "write_seq": t.write_seq,
                "stop_reason": t.stop_reason,
                "exit_code": t.exit_code,
                "regions_total": t.regions.len(),
                "regions_hash": t.regions_hash,
                "breakpoints": t.bp_shadow.len(),
            })
        })
        .collect();
    json!({
        "schema": SCHEMA,
        "sandbox_backend": view.sandbox_backend(),
        "targets": targets,
    })
}

fn maps_body(
    view: &MemoryView,
    t: &TargetSnapshot,
    params: &BTreeMap<String, String>,
) -> (u16, Value) {
    let head = json!({
        "schema": SCHEMA,
        "sandbox_backend": view.sandbox_backend(),
        "target_id": target_id(t.pid),
        "pid": t.pid,
        "state": t.state,
        "epoch": t.epoch,
        "write_seq": t.write_seq,
        "regions_epoch": t.regions_epoch,
        "fresh": t.state == TargetState::Stopped && t.regions_epoch == t.epoch,
        "hash": t.regions_hash,
        "total": t.regions.len(),
    });
    let mut body = head;
    let obj = body.as_object_mut().expect("object literal");
    if params.get("since_hash").map(String::as_str) == Some(t.regions_hash.as_str()) {
        obj.insert("unchanged".into(), json!(true));
        return (200, body);
    }
    let cursor = match params.get("cursor").filter(|s| !s.is_empty()) {
        None => 0,
        Some(c) => match c.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return (400, json!({ "error": "bad_cursor" })),
        },
    };
    let limit = match params.get("limit").filter(|s| !s.is_empty()) {
        None => MAPS_DEFAULT_LIMIT,
        Some(l) => match l.parse::<usize>() {
            Ok(n) => n.clamp(1, MAPS_MAX_LIMIT),
            Err(_) => return (400, json!({ "error": "bad_limit" })),
        },
    };
    let group = params.get("group").filter(|s| !s.is_empty());
    let query = params
        .get("q")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(RegionQuery::parse);
    let matched: Vec<&MemRegion> = t
        .regions
        .iter()
        .filter(|r| group.is_none_or(|g| &r.group == g))
        .filter(|r| query.as_ref().is_none_or(|q| q.matches(r)))
        .collect();
    let page: Vec<&MemRegion> = matched.iter().skip(cursor).take(limit).copied().collect();
    let end = cursor.saturating_add(page.len());
    obj.insert("unchanged".into(), json!(false));
    obj.insert("matched".into(), json!(matched.len()));
    obj.insert("cursor".into(), json!(cursor));
    obj.insert("limit".into(), json!(limit));
    obj.insert(
        "next_cursor".into(),
        if end < matched.len() {
            json!(end.to_string())
        } else {
            Value::Null
        },
    );
    obj.insert("regions".into(), json!(page));
    (200, body)
}

/// `q` is a hex address (regions containing it) or a case-insensitive path substring.
enum RegionQuery {
    Addr(u64),
    Text(String),
}

impl RegionQuery {
    fn parse(q: &str) -> Self {
        q.strip_prefix("0x")
            .or_else(|| q.strip_prefix("0X"))
            .and_then(|h| u64::from_str_radix(h, 16).ok())
            .map(RegionQuery::Addr)
            .unwrap_or_else(|| RegionQuery::Text(q.to_ascii_lowercase()))
    }

    fn matches(&self, r: &MemRegion) -> bool {
        match self {
            RegionQuery::Addr(a) => r.contains(*a),
            RegionQuery::Text(t) => {
                r.path.to_ascii_lowercase().contains(t) || r.group.to_ascii_lowercase().contains(t)
            }
        }
    }
}

fn regs_body(
    view: &MemoryView,
    t: &TargetSnapshot,
    params: &BTreeMap<String, String>,
) -> (u16, Value) {
    match t.state {
        TargetState::Stopped => {}
        other => {
            return (
                409,
                json!({ "reason": other, "target_id": target_id(t.pid), "epoch": t.epoch }),
            )
        }
    }
    let tid = match params.get("tid").filter(|s| !s.is_empty()) {
        None => t.regs.as_ref().map_or(t.pid, |r| r.tid),
        Some(s) => match s.parse::<i32>() {
            Ok(n) => n,
            Err(_) => return (400, json!({ "error": "bad_tid" })),
        },
    };
    match t.regs.as_ref().filter(|r| r.tid == tid) {
        Some(r) => (
            200,
            json!({
                "schema": SCHEMA,
                "sandbox_backend": view.sandbox_backend(),
                "target_id": target_id(t.pid),
                "pid": t.pid,
                "tid": tid,
                "epoch": t.epoch,
                "write_seq": t.write_seq,
                "regs": r.regs,
            }),
        ),
        None => (
            404,
            json!({ "reason": "tid_not_captured", "target_id": target_id(t.pid), "tid": tid }),
        ),
    }
}

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod ptrace_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const MAPS: &str = "\
00400000-00401000 r--p 00000000 08:01 1234                               /opt/petard/memfixture
00401000-00402000 r-xp 00001000 08:01 1234                               /opt/petard/memfixture
00404000-00405000 rw-p 00003000 08:01 1234                               /opt/petard/memfixture
01e5c000-01e7d000 rw-p 00000000 00:00 0                                  [heap]
7f1c2a000000-7f1c6a000000 rw-p 00000000 00:00 0 
7f1c6a7f0000-7f1c6a7f1000 rwxp 00000000 00:00 0 
7f1c6a800000-7f1c6a828000 r--p 00000000 08:01 5555                       /usr/lib/x86_64-linux-gnu/libc.so.6
7ffd1b3d0000-7ffd1b3f1000 rw-p 00000000 00:00 0                          [stack]
7ffd1b3f8000-7ffd1b3fa000 r-xp 00000000 00:00 0                          [vdso]
ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0                  [vsyscall]
";

    #[test]
    fn parses_every_maps_field_and_classifies_groups() {
        let r = parse_maps_text(MAPS);
        assert_eq!(r.len(), 10);
        assert_eq!(r[1].offset, 0x1000);
        assert_eq!(r[1].dev, "08:01");
        assert_eq!(r[1].inode, 1234);
        assert_eq!(r[1].group, "memfixture");
        assert_eq!(r[3].group, "[heap]");
        assert_eq!(r[4].group, "anon");
        assert_eq!(r[4].size, 0x4000_0000, "1 GiB reservation");
        assert!(r[5].rwx && r[5].jit_like);
        assert_eq!(r[5].group, "jit");
        assert_eq!(r[6].path, "/usr/lib/x86_64-linux-gnu/libc.so.6");
        assert_eq!(r[6].group, "libc.so.6");
        assert!(!r[8].jit_like, "[vdso] is not JIT");
        assert_eq!(r[9].start_hex, "0xffffffffff600000");
        assert!(!r[9].rwx);
    }

    #[test]
    fn paths_with_spaces_and_garbage_lines() {
        let text =
            "00400000-00401000 r--p 00000000 08:01 7 /tmp/my prog (deleted)\nnot a maps line\n";
        let r = parse_maps_text(text);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path, "/tmp/my prog (deleted)");
        assert_eq!(r[0].group, "my prog (deleted)");
    }

    /// The path is the rest of the line after the padding, so consecutive spaces
    /// survive with the trailing " (deleted)" (#731); an anonymous row's trailing
    /// space is no path.
    #[test]
    fn path_keeps_consecutive_spaces_and_deleted_suffix() {
        let text = "\
00400000-00401000 r-xp 00001000 08:01 7                                  /tmp/a [x]  b   c (deleted)
00402000-00403000 rw-p 00000000 00:00 0
00403000-00404000 rw-p 00000000 00:00 0
00404000-00405000 r--p 00000000 00:00 0                                  [anon:my  name]
";
        let r = parse_maps_text(text);
        assert_eq!(r.len(), 4, "{r:?}");
        assert_eq!(r[0].path, "/tmp/a [x]  b   c (deleted)");
        assert_eq!(r[0].group, "a [x]  b   c (deleted)");
        assert_eq!(
            (r[0].offset, r[0].inode, r[0].dev.as_str()),
            (0x1000, 7, "08:01")
        );
        assert_eq!(r[1].path, "");
        assert_eq!(r[1].group, "anon");
        assert_eq!(r[2].path, "");
        assert_eq!(r[3].path, "[anon:my  name]");
        // The `maps` row and its filters see the real name.
        let row = crate::debug::MapEntry::from(&r[0]);
        assert_eq!(row.path, "/tmp/a [x]  b   c (deleted)");
    }

    /// A mapped file whose name is not UTF-8 costs only its own bytes (lossy), and a
    /// name ending in `\r` keeps it (#736); every other row reads as before.
    #[test]
    fn non_utf8_and_trailing_cr_paths_keep_the_rest_of_the_map() {
        let mut bytes = b"00400000-00401000 r-xp 00001000 08:01 7 /opt/petard/fix\n".to_vec();
        bytes.extend_from_slice(b"00402000-00403000 r--s 00000000 08:01 9 /tmp/a\xff\xfe b\r\n");
        bytes.extend_from_slice(b"00403000-00404000 rw-p 00000000 08:01 10 /tmp/cr\r\r\n");
        bytes.extend_from_slice(b"7ffd1b3d0000-7ffd1b3f1000 rw-p 00000000 00:00 0 [stack]\n");
        assert!(std::str::from_utf8(&bytes).is_err());
        let r = parse_maps_bytes(&bytes);
        assert_eq!(r.len(), 4, "{r:?}");
        assert_eq!(r[0].path, "/opt/petard/fix");
        assert_eq!(r[1].path, "/tmp/a\u{fffd}\u{fffd} b\r");
        assert_eq!(r[1].group, "a\u{fffd}\u{fffd} b\r");
        assert_eq!((r[1].perms.as_str(), r[1].inode), ("r--s", 9));
        assert_eq!(r[2].path, "/tmp/cr\r\r");
        assert_eq!(r[3].path, "[stack]");
        let row = crate::debug::MapEntry::from(&r[1]);
        assert_eq!(row.path, "/tmp/a\u{fffd}\u{fffd} b\r");
        // The text parser splits on \n only, too.
        let text = parse_maps_text("00400000-00401000 r--p 00000000 08:01 7 /tmp/x\r\n");
        assert_eq!(text[0].path, "/tmp/x\r");
    }

    #[test]
    fn hash_and_delta_track_changes() {
        let a = parse_maps_text(MAPS);
        let mut b = a.clone();
        assert_eq!(regions_hash(&a), regions_hash(&b));
        assert_eq!(regions_delta(&a, &b), (0, 0));
        b.remove(4);
        b.push(parse_maps_line("7f0000000000-7f0010000000 rw-p 00000000 00:00 0").unwrap());
        b.push(parse_maps_line("7f0010000000-7f0020000000 rw-p 00000000 00:00 0").unwrap());
        assert_ne!(regions_hash(&a), regions_hash(&b));
        assert_eq!(regions_delta(&a, &b), (2, 1));
    }

    #[test]
    fn target_ids_round_trip() {
        assert_eq!(target_id(40), "pid:40");
        assert_eq!(parse_target("pid:40"), Some(40));
        for bad in ["40", "pid:", "pid:-1", "pid:0", "tid:4", "pid:4x"] {
            assert_eq!(parse_target(bad), None, "{bad}");
        }
    }

    fn q(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn view_with_fixture() -> MemoryView {
        let v = MemoryView::default();
        v.launched(
            40,
            "memfixture",
            "launch",
            parse_maps_text(MAPS),
            Some((40, json!({ "rip": 4198400u64 }))),
        );
        v
    }

    #[test]
    fn maps_route_pages_filters_and_skips_unchanged() {
        let v = view_with_fixture();
        let (s, all) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("limit", "4")]),
        );
        assert_eq!(s, 200, "{all}");
        assert_eq!(all["total"], 10);
        assert_eq!(all["matched"], 10);
        assert_eq!(all["regions"].as_array().unwrap().len(), 4);
        assert_eq!(all["next_cursor"], "4");
        assert_eq!(all["fresh"], true);
        let (_, last) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("limit", "4"), ("cursor", "8")]),
        );
        assert_eq!(last["regions"].as_array().unwrap().len(), 2);
        assert_eq!(last["next_cursor"], Value::Null);

        let (_, g) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("group", "memfixture")]),
        );
        assert_eq!(g["matched"], 3);
        let (_, addr) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("q", "0x401234")]),
        );
        assert_eq!(addr["matched"], 1);
        assert_eq!(addr["regions"][0]["perms"], "r-xp");
        let (_, text) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("q", "LIBC")]),
        );
        assert_eq!(text["matched"], 1);

        let hash = all["hash"].as_str().unwrap().to_string();
        let (_, same) = handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("since_hash", &hash)]),
        );
        assert_eq!(same["unchanged"], true);
        assert!(same.get("regions").is_none());
    }

    #[test]
    fn routes_validate_target_and_method() {
        let v = view_with_fixture();
        let cases = [
            ("GET", "/api/memory/maps", q(&[]), 400, "target_required"),
            (
                "GET",
                "/api/memory/maps",
                q(&[("target", "40")]),
                400,
                "bad_target",
            ),
            (
                "GET",
                "/api/memory/regs",
                q(&[("target", "pid:41")]),
                404,
                "unknown_target",
            ),
            (
                "GET",
                "/api/memory/maps",
                q(&[("target", "pid:40"), ("cursor", "x")]),
                400,
                "bad_cursor",
            ),
            (
                "POST",
                "/api/memory/targets",
                q(&[]),
                405,
                "method_not_allowed",
            ),
            ("GET", "/api/memory/nope", q(&[]), 404, "not_found"),
            (
                "POST",
                "/api/memory/read",
                q(&[]),
                405,
                "method_not_allowed",
            ),
            ("GET", "/api/memory/eval", q(&[]), 405, "method_not_allowed"),
            ("GET", "/api/memory/read", q(&[]), 400, "target_required"),
            (
                "GET",
                "/api/memory/read",
                q(&[("target", "pid:40"), ("addr", "0x1000")]),
                400,
                "len_required",
            ),
            (
                "GET",
                "/api/memory/read",
                q(&[("target", "pid:40"), ("addr", "zz"), ("len", "8")]),
                400,
                "bad_addr",
            ),
            (
                "GET",
                "/api/memory/read",
                q(&[("target", "pid:40"), ("addr", "0x1000"), ("len", "65537")]),
                400,
                "bad_len",
            ),
            (
                "GET",
                "/api/memory/read",
                q(&[
                    ("target", "pid:40"),
                    ("addr", "0xffffffffffffffff"),
                    ("len", "2"),
                ]),
                400,
                "bad_range",
            ),
            (
                "GET",
                "/api/memory/read",
                q(&[("target", "pid:41"), ("addr", "0x1000"), ("len", "8")]),
                404,
                "unknown_target",
            ),
        ];
        for (m, p, params, status, err) in cases {
            let (s, body) = handle(&v, m, p, &params);
            assert_eq!(
                (s, body["error"].as_str()),
                (status, Some(err)),
                "{m} {p} {body}"
            );
            assert_eq!(body["schema"], 1);
            assert_eq!(body["sandbox_backend"], "docker");
        }
    }

    #[test]
    fn byte_routes_gate_on_state_epoch_and_caps() {
        let v = view_with_fixture();
        let read = |extra: &[(&str, &str)]| {
            let mut p = q(&[("target", "pid:40"), ("addr", "0x401000"), ("len", "8")]);
            p.extend(q(extra));
            handle(&v, "GET", "/api/memory/read", &p)
        };
        let post = |path: &str, body: Value| {
            handle_with_body(&v, "POST", path, &q(&[]), body.to_string().as_bytes())
        };
        let (s, b) = read(&[("epoch", "7")]);
        assert_eq!(
            (s, b["reason"].as_str()),
            (409, Some("epoch_mismatch")),
            "{b}"
        );
        assert_eq!(b["current_epoch"], 0);
        let (s, b) = post(
            "/api/memory/read_batch",
            json!({ "target": "pid:40", "ranges": [] }),
        );
        assert_eq!((s, b["error"].as_str()), (400, Some("bad_ranges")), "{b}");
        let many: Vec<Value> = (0..5)
            .map(|_| json!({ "addr": "0x1000", "len": 65536 }))
            .collect();
        let (s, b) = post(
            "/api/memory/read_batch",
            json!({ "target": "pid:40", "ranges": many }),
        );
        assert_eq!(
            (s, b["error"].as_str()),
            (400, Some("batch_too_large")),
            "{b}"
        );
        let (s, b) = post(
            "/api/memory/read_batch",
            json!({ "ranges": [{ "addr": 1, "len": 1 }] }),
        );
        assert_eq!(
            (s, b["error"].as_str()),
            (400, Some("target_required")),
            "{b}"
        );
        let (s, b) = handle_with_body(&v, "POST", "/api/memory/eval", &q(&[]), b"{");
        assert_eq!((s, b["error"].as_str()), (400, Some("bad_body")));
        assert_eq!(b["schema"], 1);

        v.resumed(40);
        let (s, b) = read(&[]);
        assert_eq!((s, b["reason"].as_str()), (409, Some("running")), "{b}");
        assert_eq!(b["current_epoch"], 1);
        let (s, b) = post(
            "/api/memory/eval",
            json!({ "target": "pid:40", "expr": "$rip" }),
        );
        assert_eq!((s, b["reason"].as_str()), (409, Some("running")), "{b}");
        let (s, b) = post(
            "/api/memory/eval",
            json!({ "target": "pid:40", "expr": "1", "live": true }),
        );
        assert_eq!(s, 409, "eval has no live mode: {b}");

        v.gone(40, "exited", Some(0));
        let (s, b) = read(&[("live", "1")]);
        assert_eq!((s, b["reason"].as_str()), (409, Some("exited")), "{b}");
    }

    #[test]
    fn eval_route_uses_captured_regs() {
        let v = view_with_fixture();
        let (s, b) = handle_with_body(
            &v,
            "POST",
            "/api/memory/eval",
            &q(&[]),
            br#"{"target":"pid:40","expr":"$rip + 0x10","epoch":0}"#,
        );
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["result"]["value"], 4198416u64);
        assert_eq!(b["result"]["kind"], "expr");
        assert_eq!(b["consistency"], "stopped");
        let (s, b) = handle_with_body(
            &v,
            "POST",
            "/api/memory/eval",
            &q(&[]),
            br#"{"target":"pid:40","expr":"$nope"}"#,
        );
        assert_eq!((s, b["error"].as_str()), (400, Some("eval_failed")), "{b}");
    }

    #[test]
    fn regs_route_is_stopped_only_and_per_tid() {
        let v = view_with_fixture();
        let (s, body) = handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")]));
        assert_eq!(s, 200);
        assert_eq!(body["tid"], 40);
        assert_eq!(body["regs"]["rip"], 4198400u64);
        let (s, body) = handle(
            &v,
            "GET",
            "/api/memory/regs",
            &q(&[("target", "pid:40"), ("tid", "41")]),
        );
        assert_eq!(
            (s, body["reason"].as_str()),
            (404, Some("tid_not_captured"))
        );

        v.resumed(40);
        let (s, body) = handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")]));
        assert_eq!((s, body["reason"].as_str()), (409, Some("running")));
        let (s, maps) = handle(&v, "GET", "/api/memory/maps", &q(&[("target", "pid:40")]));
        assert_eq!(s, 200, "maps stay browsable while running");
        assert_eq!(maps["fresh"], false);

        v.gone(40, "exited", Some(0));
        let (s, body) = handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")]));
        assert_eq!((s, body["reason"].as_str()), (409, Some("exited")));
        let (s, maps) = handle(&v, "GET", "/api/memory/maps", &q(&[("target", "pid:40")]));
        assert_eq!(
            (s, maps["total"].as_u64()),
            (200, Some(10)),
            "post-mortem map kept"
        );
    }
}
