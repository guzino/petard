// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `dirty_pages` (#502): which pages a run wrote, between two stops.
//!
//! `dirty_pages {arm: true}` at a stop clears the target's soft-dirty bits
//! (`crate::memory::dirty`); `dirty_pages {}` at a later stop lists the writable pages
//! written since, per mapping, as coalesced ranges with their `addr_info` label and, in a
//! module image, the data symbols they hold. Pages only Petard wrote (a `write_memory`,
//! an int3 in writable memory) are left out and counted; a page both wrote is listed with
//! `also_petard`. With `diff: true` at arm time, writable memory is copied (capped) and a
//! later report byte-diffs the written pages against that copy (#501's span rows).
//!
//! An arm belongs to a target pid. An exec drops it (the old address space is gone); a
//! report after the target exited says so.

use super::*;
use crate::memory::dirty::{self as sd, Method, PAGE};

/// The report lists at most this many ranges; `ranges_total` counts them all.
const MAX_RANGES: usize = 50;
/// Writable regions larger than this are skipped unless `include_large` (ASan shadow,
/// huge `MAP_NORESERVE` arenas).
const LARGE_REGION: u64 = 256 << 20;
/// At most this many bytes of writable memory are copied at arm time for `diff`.
const DIFF_COPY_CAP: u64 = 32 << 20;
/// Diffs are made only when at most this many pages were written.
const DIFF_PAGES: u64 = 256;
/// At most this many diff rows.
const DIFF_ROWS: usize = 100;
/// Data symbols named per range.
const SYMBOLS_PER_RANGE: usize = 8;

pub(super) struct Arm {
    epoch: u64,
    at_ms: u64,
    method: Method,
    include_large: bool,
    /// Writable memory at arm time, by region start, for `diff`.
    copy: Option<Vec<(u64, Vec<u8>)>>,
}

#[derive(Default)]
pub(super) struct DirtyStore {
    arms: HashMap<i32, Arm>,
    next_epoch: u64,
    /// Why a pid's arm was dropped (`exec`), until it is armed again.
    dropped: HashMap<i32, &'static str>,
}

impl DirtyStore {
    /// An exec in `pid`: its arm names the old address space, so it goes.
    pub(super) fn exec(&mut self, pid: i32) {
        if self.arms.remove(&pid).is_some() {
            sd::disarm_petard_writes(pid);
            self.dropped.insert(pid, "exec");
        }
    }

    fn not_armed(&self, pid: i32) -> anyhow::Error {
        match self.dropped.get(&pid) {
            Some(why) => anyhow!(
                "target {pid} {why}'d since dirty_pages armed it: the old image's pages are gone; arm again with dirty_pages {{arm: true}}"
            ),
            None => anyhow!("not armed: call dirty_pages {{arm: true}} at a stop first"),
        }
    }
}

/// A written page range kept in the report: start, end, and whether Petard wrote there too.
type KeptRange = (u64, u64, bool);

fn writable(r: &memory::MemRegion) -> bool {
    r.perms.as_bytes().get(1) == Some(&b'w')
}

fn region_name(r: &memory::MemRegion) -> String {
    if r.path.is_empty() {
        r.group.clone()
    } else {
        r.path.rsplit('/').next().unwrap_or(&r.path).to_string()
    }
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

impl DebugSession {
    /// MCP `dirty_pages`: arm (`arm: true`) or report the pages written since the arm.
    pub fn dirty_pages(&mut self, args: &Value) -> Result<Value> {
        let flag = |k: &str| args.get(k).and_then(Value::as_bool);
        let live = self.active_pid.filter(|p| self.targets.contains_key(p));
        let Some(pid) = live else {
            let gone: Vec<i32> = self.dirty.arms.keys().copied().collect();
            for p in &gone {
                self.dirty.arms.remove(p);
                sd::disarm_petard_writes(*p);
            }
            if let Some(p) = gone.first() {
                bail!(
                    "target {p} exited since dirty_pages armed it: its pages are gone with it; launch and arm again"
                );
            }
            bail!("no live target: launch or attach first");
        };
        let support = sd::support();
        if let Err(why) = &support.soft_dirty {
            return Ok(serde_json::json!({
                "supported": false,
                "status": "unsupported",
                "reason": why,
            }));
        }
        let method = match args.get("method").and_then(Value::as_str).unwrap_or("auto") {
            "auto" => support.best(),
            "pagemap" => Method::Pagemap,
            "pagemap_scan" => {
                if let Err(why) = &support.scan {
                    bail!("method pagemap_scan: {why}");
                }
                Method::Scan
            }
            other => bail!("method must be auto, pagemap or pagemap_scan, got {other:?}"),
        };
        if flag("arm") == Some(true) {
            return self.dirty_arm(
                pid,
                method,
                flag("diff") == Some(true),
                flag("include_large") == Some(true),
            );
        }
        let explicit = args.get("method").is_some();
        let mut out = self.dirty_report(pid, explicit.then_some(method), flag("diff"))?;
        if flag("rearm") == Some(true) {
            let (include_large, diff) = self
                .dirty
                .arms
                .get(&pid)
                .map(|a| (a.include_large, a.copy.is_some()))
                .unwrap_or_default();
            let armed = self.dirty_arm(pid, method, diff, include_large)?;
            out["rearmed"] = armed["epoch"].clone();
        }
        Ok(out)
    }

    fn dirty_arm(
        &mut self,
        pid: i32,
        method: Method,
        diff: bool,
        include_large: bool,
    ) -> Result<Value> {
        let via = self.targets[&pid].mem_task();
        let regions = memory::read_regions(via.as_raw()).map_err(|e| self.escalate_gone(e))?;
        let mut scanned = 0usize;
        let mut scanned_bytes = 0u64;
        let mut skipped = Vec::new();
        let mut copy = diff.then(Vec::new);
        let mut copied = 0u64;
        let mut not_copied = Vec::new();
        for r in regions.iter().filter(|r| writable(r)) {
            if !include_large && r.size > LARGE_REGION {
                skipped.push(serde_json::json!({
                    "region": region_name(r),
                    "start_hex": r.start_hex,
                    "size": r.size,
                    "reason": "over 256 MiB: pass include_large to scan it",
                }));
                continue;
            }
            scanned += 1;
            scanned_bytes += r.size;
            if let Some(copy) = copy.as_mut() {
                let mut bytes = vec![0u8; r.size as usize];
                if copied + r.size > DIFF_COPY_CAP {
                    not_copied.push(format!("{} (over the 32 MiB copy cap)", region_name(r)));
                } else if read_proc_mem(via, r.start, &mut bytes).is_ok() {
                    copied += r.size;
                    copy.push((r.start, bytes));
                } else {
                    not_copied.push(format!("{} (unreadable)", region_name(r)));
                }
            }
        }
        // Copy first: clearing afterwards keeps the copy's reads out of the bits.
        sd::clear_refs(via.as_raw()).with_context(|| format!("clear soft-dirty bits of {pid}"))?;
        sd::arm_petard_writes(pid);
        self.dirty.next_epoch += 1;
        let epoch = self.dirty.next_epoch;
        self.dirty.dropped.remove(&pid);
        self.dirty.arms.insert(
            pid,
            Arm {
                epoch,
                at_ms: now_unix_ms(),
                method,
                include_large,
                copy,
            },
        );
        let mut out = serde_json::json!({
            "armed": true,
            "pid": pid,
            "epoch": epoch,
            "method": method.name(),
            "scanned_regions": scanned,
            "scanned_bytes": scanned_bytes,
        });
        if !skipped.is_empty() {
            out["skipped"] = skipped.into();
        }
        if diff {
            out["diff_copy"] = serde_json::json!({
                "bytes": copied,
                "not_copied": not_copied,
            });
        }
        Ok(out)
    }

    fn dirty_report(
        &mut self,
        pid: i32,
        method: Option<Method>,
        diff: Option<bool>,
    ) -> Result<Value> {
        let Some(arm) = self.dirty.arms.get(&pid) else {
            return Err(self.dirty.not_armed(pid));
        };
        let (epoch, at_ms, include_large) = (arm.epoch, arm.at_ms, arm.include_large);
        let method = method.unwrap_or(arm.method);
        let via = self.targets[&pid].mem_task();
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        let mut skipped = Vec::new();
        // Per writable region: its kept ranges (start, end, also_petard).
        let mut found: Vec<(&memory::MemRegion, Vec<KeptRange>)> = Vec::new();
        let mut petard_only = 0u64;
        for r in regions.iter().filter(|r| writable(r)) {
            if !include_large && r.size > LARGE_REGION {
                skipped.push(serde_json::json!({
                    "region": region_name(r),
                    "start_hex": r.start_hex,
                    "size": r.size,
                    "reason": "over 256 MiB: arm with include_large to scan it",
                }));
                continue;
            }
            let mut ranges = Vec::new();
            if let Err(e) = sd::dirty_ranges(via.as_raw(), r.start, r.end, method, &mut ranges) {
                skipped.push(serde_json::json!({
                    "region": region_name(r),
                    "start_hex": r.start_hex,
                    "reason": format!("pagemap: {e}"),
                }));
                continue;
            }
            let (kept, only) = without_petard_only(pid, via, ranges);
            petard_only += only;
            if !kept.is_empty() {
                found.push((r, kept));
            }
        }
        let total_pages: u64 = found
            .iter()
            .flat_map(|(_, k)| k.iter())
            .map(|(s, e, _)| (e - s) / PAGE)
            .sum();
        let ranges_total: usize = found.iter().map(|(_, k)| k.len()).sum();
        let mut shown = 0usize;
        let mut rows = Vec::new();
        for (r, kept) in &found {
            let mut range_rows = Vec::new();
            for &(s, e, also) in kept {
                if shown >= MAX_RANGES {
                    break;
                }
                shown += 1;
                let mut row = serde_json::json!({
                    "start_hex": hex(s),
                    "end_hex": hex(e),
                    "pages": (e - s) / PAGE,
                });
                if let Ok(class) = self.classify_with(s, &regions, &resolver) {
                    row["label"] = class.summary.into();
                    row["class"] = class.class.into();
                    if class.class == "module" {
                        // Every section the pages hold, not only the first page's start.
                        let sections = resolver.sections_in(s, e);
                        if !sections.is_empty() {
                            row["sections"] = sections.into();
                        }
                        let syms = resolver.data_symbols_in(s, e, SYMBOLS_PER_RANGE);
                        if !syms.is_empty() {
                            row["symbols"] = syms.into();
                        }
                    }
                }
                if also {
                    row["also_petard"] = true.into();
                }
                range_rows.push(row);
            }
            let pages: u64 = kept.iter().map(|(s, e, _)| (e - s) / PAGE).sum();
            rows.push(serde_json::json!({
                "region": region_name(r),
                "path": r.path,
                "perms": r.perms,
                "start_hex": r.start_hex,
                "end_hex": r.end_hex,
                "pages": pages,
                "ranges": range_rows,
            }));
        }
        let mut out = serde_json::json!({
            "pid": pid,
            "since_epoch": epoch,
            "armed_ms_ago": now_unix_ms().saturating_sub(at_ms),
            "method": method.name(),
            "regions": rows,
            "total_pages": total_pages,
            "ranges_total": ranges_total,
        });
        if shown < ranges_total {
            out["truncated"] = true.into();
        }
        if petard_only > 0 {
            out["petard_only_pages"] = petard_only.into();
        }
        if !skipped.is_empty() {
            out["skipped"] = skipped.into();
        }
        let copy = self.dirty.arms.get(&pid).and_then(|a| a.copy.as_ref());
        match (diff, copy) {
            (Some(false), _) | (None, None) => {}
            (Some(true), None) => {
                out["diff_note"] =
                    "no copy to diff against: arm with diff: true to copy writable memory".into();
            }
            (_, Some(_)) if total_pages > DIFF_PAGES => {
                out["diff_note"] =
                    format!("{total_pages} pages written: over the {DIFF_PAGES}-page diff budget")
                        .into();
            }
            (_, Some(copy)) => {
                let all: Vec<(u64, u64)> = found
                    .iter()
                    .flat_map(|(_, k)| k.iter().map(|&(s, e, _)| (s, e)))
                    .collect();
                let (rows, truncated, uncopied) = diff_against(via, copy, &all);
                out["diff"] = rows.into();
                if truncated {
                    out["diff_truncated"] = true.into();
                }
                if uncopied > 0 {
                    out["diff_uncopied_pages"] = uncopied.into();
                }
            }
        }
        Ok(out)
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `ranges` without the pages only Petard wrote: a page Petard wrote stays when a byte it
/// did not write differs from the page before Petard's first write (the program wrote
/// it too: `also_petard`), or when that copy could not be taken. Returns the kept ranges
/// and how many pages were left out.
fn without_petard_only(pid: i32, via: Pid, ranges: Vec<(u64, u64)>) -> (Vec<KeptRange>, u64) {
    sd::with_petard_pages(pid, |pages| {
        let mut kept = Vec::new();
        let mut only = 0u64;
        let mut now = vec![0u8; PAGE as usize];
        for (s, e) in ranges {
            let Some(pages) = pages else {
                kept.push((s, e, false));
                continue;
            };
            let mut cur = s;
            let mut also = false;
            for (&page, rec) in pages.range(s..e) {
                let program_too = match &rec.before {
                    Some(before) => {
                        read_proc_mem(via, page, &mut now).is_err()
                            || (0..PAGE as usize).any(|i| !rec.wrote(i) && now[i] != before[i])
                    }
                    None => true,
                };
                if program_too {
                    also = true;
                    continue;
                }
                if cur < page {
                    kept.push((cur, page, also));
                }
                also = false;
                cur = page + PAGE;
                only += 1;
            }
            if cur < e {
                kept.push((cur, e, also));
            }
        }
        (kept, only)
    })
}

/// Byte-diff rows of the written `ranges` against the arm-time `copy`: at most
/// [`DIFF_ROWS`]; also whether rows were cut and how many pages had no copy.
fn diff_against(
    via: Pid,
    copy: &[(u64, Vec<u8>)],
    ranges: &[(u64, u64)],
) -> (Vec<Value>, bool, u64) {
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut uncopied = 0u64;
    let mut now = vec![0u8; PAGE as usize];
    for &(s, e) in ranges {
        let mut page = s;
        while page < e {
            let held = copy
                .iter()
                .find(|(start, bytes)| *start <= page && page + PAGE <= start + bytes.len() as u64);
            match held {
                Some((start, bytes)) if read_proc_mem(via, page, &mut now).is_ok() => {
                    let off = (page - start) as usize;
                    let old = &bytes[off..off + PAGE as usize];
                    for row in super::pins::byte_spans(page, old, &now) {
                        if rows.len() >= DIFF_ROWS {
                            truncated = true;
                            break;
                        }
                        rows.push(row);
                    }
                }
                _ => uncopied += 1,
            }
            page += PAGE;
        }
    }
    (rows, truncated, uncopied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_drops_the_arm_and_says_so() {
        let mut store = DirtyStore::default();
        assert!(store
            .not_armed(7)
            .to_string()
            .starts_with("not armed: call dirty_pages {arm: true}"));
        store.arms.insert(
            7,
            Arm {
                epoch: 1,
                at_ms: 0,
                method: Method::Pagemap,
                include_large: false,
                copy: None,
            },
        );
        store.exec(7);
        assert!(store.arms.is_empty());
        assert!(store
            .not_armed(7)
            .to_string()
            .starts_with("target 7 exec'd since dirty_pages armed it"));
        // Another pid's exec drops nothing.
        store.exec(8);
        assert!(!store.dropped.contains_key(&8));
    }
}
