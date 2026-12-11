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
//! A mapping created or grown since the arm (a new `mmap`, a thread stack, `brk` growth)
//! is one the kernel marks soft-dirty whole (#841): its pages that do not exist are
//! dropped, and its present pages are written only when the arm-time copy shows they
//! changed. Without a copy for them they are listed apart, in `new_or_grown_since_arm`,
//! never as written.
//!
//! An arm belongs to a target pid. An exec drops it (the old address space is gone), and
//! so do an exit, `detach` and `reset`: the next call says which.

use super::*;
use crate::memory::dirty::{self as sd, Method, VmaInfo, PAGE};

/// The report lists at most this many ranges; `ranges_total` counts them all.
const MAX_RANGES: usize = 50;
/// Writable regions larger than this are skipped unless `include_large` (ASan shadow,
/// huge `MAP_NORESERVE` arenas).
const LARGE_REGION: u64 = 256 << 20;
/// With the pagemap fallback, at most this many bytes of one region are scanned, even
/// with `include_large`: 8 bytes of pagemap per page make a TiB-scale reservation a
/// minutes-long read (`PAGEMAP_SCAN` skips holes and has no such cap).
const PAGEMAP_SCAN_CAP: u64 = 16 << 30;
/// At most this many bytes of writable memory are copied at arm time for `diff`.
const DIFF_COPY_CAP: u64 = 32 << 20;
/// Diffs are made only when at most this many pages were written.
const DIFF_PAGES: u64 = 256;
/// At most this many diff rows.
const DIFF_ROWS: usize = 100;
/// Data symbols named per range.
const SYMBOLS_PER_RANGE: usize = 8;
/// Present pages of mappings flagged soft-dirty whole that are compared with the
/// arm-time copy per report; the rest are listed as new or grown.
const COMPARE_PAGES: u64 = 4096;
/// `new_or_grown_since_arm` lists at most this many mappings, each with at most this many
/// ranges.
const NEW_ROWS: usize = 50;
const NEW_RANGES: usize = 8;

pub(super) struct Arm {
    epoch: u64,
    at_ms: u64,
    method: Method,
    include_large: bool,
    /// Writable memory at arm time, by region start, for `diff`.
    copy: Option<Vec<(u64, Vec<u8>)>>,
    /// Every mapping at arm time, to tell new and grown ones (#841).
    vmas: Vec<(u64, u64)>,
}

#[derive(Default)]
pub(super) struct DirtyStore {
    arms: HashMap<i32, Arm>,
    next_epoch: u64,
    /// Why a pid's arm was dropped (`exec'd`, `exited`, `detached`), until it is armed
    /// again.
    dropped: HashMap<i32, String>,
    /// The last target whose arm went with it, for a call with no live target.
    last_gone: Option<(i32, String)>,
}

impl DirtyStore {
    /// An exec in `pid`: its arm names the old address space, so it goes.
    pub(super) fn exec(&mut self, pid: i32) {
        self.drop_arm(pid, "exec'd");
    }

    /// `pid` left the session (`state`: `exited`, `signaled`, `detached`, `reset`, ...):
    /// its arm and its copy go now, not at the next `dirty_pages`.
    pub(super) fn forget(&mut self, pid: i32, state: &str) {
        let why = match state {
            "detached" => "detached",
            "reset" => "was killed by reset",
            "signaled" => "was killed by a signal",
            _ => "exited",
        };
        if self.drop_arm(pid, why) {
            self.last_gone = Some((pid, why.to_string()));
        }
    }

    fn drop_arm(&mut self, pid: i32, why: &str) -> bool {
        if self.arms.remove(&pid).is_none() {
            return false;
        }
        sd::disarm_petard_writes(pid);
        self.dropped.insert(pid, why.to_string());
        true
    }

    fn not_armed(&self, pid: i32) -> anyhow::Error {
        match self.dropped.get(&pid).map(String::as_str) {
            Some(why @ "exec'd") => anyhow!(
                "target {pid} {why} since dirty_pages armed it: the old image's pages are gone; arm again with dirty_pages {{arm: true}}"
            ),
            Some(why) => anyhow!(
                "target {pid} {why} since dirty_pages armed it, and the arm went with it; arm again with dirty_pages {{arm: true}}"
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

/// The arm-time copy's bytes of `page`, when it holds the whole page.
fn copied_page(copy: Option<&[(u64, Vec<u8>)]>, page: u64) -> Option<&[u8]> {
    copy?.iter().find_map(|(start, bytes)| {
        (*start <= page && page + PAGE <= start + bytes.len() as u64).then(|| {
            let off = (page - start) as usize;
            &bytes[off..off + PAGE as usize]
        })
    })
}

/// How a mapping the kernel flagged soft-dirty whole came about, from the arm-time
/// mappings: `new` (nothing there at arm), `grown` (it overlaps one but is not the same),
/// `flagged` (the same extent: merged or re-flagged by the kernel).
fn vma_change(vmas: &[(u64, u64)], r: &memory::MemRegion) -> &'static str {
    if vmas.contains(&(r.start, r.end)) {
        "flagged"
    } else if vmas.iter().any(|&(s, e)| s < r.end && r.start < e) {
        "grown"
    } else {
        "new"
    }
}

impl DebugSession {
    /// MCP `dirty_pages`: arm (`arm: true`) or report the pages written since the arm.
    pub fn dirty_pages(&mut self, args: &Value) -> Result<Value> {
        let flag = |k: &str| args.get(k).and_then(Value::as_bool);
        let live = self.active_pid.filter(|p| self.targets.contains_key(p));
        let Some(pid) = live else {
            // Arms whose target left without a word (it was not forgotten yet).
            let gone: Vec<i32> = self.dirty.arms.keys().copied().collect();
            for p in gone {
                self.dirty.forget(p, "exited");
            }
            if let Some((p, why)) = &self.dirty.last_gone {
                bail!(
                    "target {p} {why} since dirty_pages armed it: its pages are gone with it; launch or attach and arm again"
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
        // The previous arm's copy goes before a new one is taken.
        self.dirty.arms.remove(&pid);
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
                // The cap is checked before anything is allocated.
                if copied + r.size > DIFF_COPY_CAP {
                    not_copied.push(format!("{} (over the 32 MiB copy cap)", region_name(r)));
                    continue;
                }
                let mut bytes = vec![0u8; r.size as usize];
                if read_proc_mem(via, r.start, &mut bytes).is_ok() {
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
        // Guarded pages copied at a plant can no longer tell a write by their bits.
        self.soft_dirty_cleared(pid);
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
                vmas: regions.iter().map(|r| (r.start, r.end)).collect(),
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
        // Which mappings the kernel flagged soft-dirty whole, and which are THP-backed.
        let vma_info: Vec<VmaInfo> = sd::vma_info(via.as_raw()).unwrap_or_default();
        let info_of = |r: &memory::MemRegion| vma_info.iter().find(|v| v.start == r.start);
        let arm = &self.dirty.arms[&pid];
        let copy = arm.copy.as_deref();
        let mut skipped = Vec::new();
        // Per writable region: its kept ranges (start, end, also_petard).
        let mut found: Vec<(&memory::MemRegion, Vec<KeptRange>)> = Vec::new();
        let mut new_rows = Vec::new();
        let mut new_pages = 0u64;
        let mut unchanged_pages = 0u64;
        let mut compared = 0u64;
        let mut petard_only = 0u64;
        let mut petard_unknown = 0u64;
        let mut fold_unread = 0u64;
        let mut now = vec![0u8; PAGE as usize];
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
            let mut end = r.end;
            if method == Method::Pagemap && r.size > PAGEMAP_SCAN_CAP {
                end = r.start + PAGEMAP_SCAN_CAP;
                skipped.push(serde_json::json!({
                    "region": region_name(r),
                    "start_hex": r.start_hex,
                    "size": r.size,
                    "scanned_bytes": PAGEMAP_SCAN_CAP,
                    "reason": "only its first 16 GiB scanned: the pagemap fallback reads 8 bytes per page (PAGEMAP_SCAN, Linux 6.7+, has no cap)",
                }));
            }
            let info = info_of(r);
            // What a clear by Petard after a plant wiped since the arm (#878).
            let kernel_flagged = info.is_some_and(|v| v.soft_dirty);
            let folded = sd::folded_for(pid, &map_id(r), kernel_flagged, r.start, end);
            let flagged = kernel_flagged || folded.flagged;
            let mut ranges = Vec::new();
            let read = if flagged {
                sd::present_dirty_ranges(via.as_raw(), r.start, end, &mut ranges)
            } else {
                sd::dirty_ranges(via.as_raw(), r.start, end, method, &mut ranges)
            };
            if let Err(e) = read {
                skipped.push(serde_json::json!({
                    "region": region_name(r),
                    "start_hex": r.start_hex,
                    "reason": format!("pagemap: {e}"),
                }));
                continue;
            }
            if !folded.ranges.is_empty() {
                ranges = sd::union_ranges(&ranges, &folded.ranges);
            }
            // Bits cleared unread: every present page there may have been written, so
            // none is taken for clean.
            let mut unread = Vec::new();
            for &(s, e) in &folded.unread {
                let _ = sd::present_ranges(via.as_raw(), s, e, &mut unread);
            }
            if !unread.is_empty() {
                fold_unread += unread.iter().map(|(s, e)| (e - s) / PAGE).sum::<u64>();
                ranges = sd::union_ranges(&ranges, &unread);
            }
            if flagged {
                // Only pages the copy shows changed are written; the others are new.
                let mut written = Vec::new();
                let mut fresh: Vec<(u64, u64)> = Vec::new();
                for &(s, e) in &ranges {
                    let mut page = s;
                    while page < e {
                        let old = (compared < COMPARE_PAGES)
                            .then(|| copied_page(copy, page))
                            .flatten();
                        match old {
                            Some(old) if read_proc_mem(via, page, &mut now).is_ok() => {
                                compared += 1;
                                if old != now.as_slice() {
                                    match written.last_mut() {
                                        Some((_, last)) if *last == page => *last = page + PAGE,
                                        _ => written.push((page, page + PAGE)),
                                    }
                                } else {
                                    unchanged_pages += 1;
                                }
                            }
                            _ => match fresh.last_mut() {
                                Some((_, last)) if *last == page => *last = page + PAGE,
                                _ => fresh.push((page, page + PAGE)),
                            },
                        }
                        page += PAGE;
                    }
                }
                if !fresh.is_empty() {
                    let pages: u64 = fresh.iter().map(|(s, e)| (e - s) / PAGE).sum();
                    new_pages += pages;
                    if new_rows.len() < NEW_ROWS {
                        let mut row = serde_json::json!({
                            "region": region_name(r),
                            "path": r.path,
                            "start_hex": r.start_hex,
                            "end_hex": r.end_hex,
                            "change": vma_change(&arm.vmas, r),
                            "present_pages": pages,
                            "ranges": fresh.iter().take(NEW_RANGES).map(|&(s, e)| serde_json::json!({
                                "start_hex": hex(s),
                                "end_hex": hex(e),
                                "pages": (e - s) / PAGE,
                            })).collect::<Vec<_>>(),
                        });
                        if fresh.len() > NEW_RANGES {
                            row["ranges_total"] = fresh.len().into();
                        }
                        if let Ok(class) = self.classify_with(r.start, &regions, &resolver) {
                            row["label"] = class.summary.into();
                            row["class"] = class.class.into();
                        }
                        new_rows.push(row);
                    }
                }
                ranges = written;
            }
            let (kept, only, unknown) = without_petard_only(pid, via, ranges, flagged, copy);
            petard_only += only;
            petard_unknown += unknown;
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
            let mut region = serde_json::json!({
                "region": region_name(r),
                "path": r.path,
                "perms": r.perms,
                "start_hex": r.start_hex,
                "end_hex": r.end_hex,
                "pages": pages,
                "ranges": range_rows,
            });
            match info_of(r) {
                Some(v) if v.kernel_page_kib > 4 => {
                    region["page_kib"] = v.kernel_page_kib.into();
                    region["granularity_note"] = format!(
                        "huge pages of {} KiB: soft-dirty is tracked per huge page, so one write marks all of its 4 KiB pages",
                        v.kernel_page_kib
                    )
                    .into();
                }
                Some(v) if v.anon_huge_kib > 0 => {
                    region["thp_kib"] = v.anon_huge_kib.into();
                    region["granularity_note"] = "transparent huge pages back part of it: soft-dirty is tracked per 2 MiB huge page there, so one write marks all 512 of its pages".into();
                }
                _ => {}
            }
            rows.push(region);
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
        if petard_unknown > 0 {
            // Kept as also_petard rather than claimed for the program or for Petard.
            out["petard_unknown_pages"] = petard_unknown.into();
            out["petard_unknown_note"] = "pages Petard wrote whose other writer cannot be told (no copy from before Petard's first write or from the arm, or unreadable now): kept as also_petard, which may be Petard alone".into();
        }
        if fold_unread > 0 {
            out["fold_unread_pages"] = fold_unread.into();
            out["fold_unread_note"] = "present pages whose soft-dirty bits Petard cleared after a breakpoint plant without reading them (past the pagemap method's 16 GiB cap): counted as written, as a write there cannot be told from none".into();
        }
        if new_pages > 0 {
            out["new_or_grown_since_arm"] = new_rows.into();
            out["new_or_grown_pages"] = new_pages.into();
            out["new_or_grown_note"] = if copy.is_some() {
                "mappings created or grown since the arm: the kernel marks them soft-dirty whole, and these present pages have no arm-time copy to tell a write from a new page; they are not counted as written"
            } else {
                "mappings created or grown since the arm: the kernel marks them soft-dirty whole, so their present pages cannot be told written from new; they are not counted as written (arm with diff: true to compare the parts that existed at arm)"
            }
            .into();
        }
        if unchanged_pages > 0 {
            out["unchanged_flagged_pages"] = unchanged_pages.into();
        }
        if !skipped.is_empty() {
            out["skipped"] = skipped.into();
        }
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

impl DebugSession {
    /// Before a plant pass clears the soft-dirty bits of armed `tgid`'s address space
    /// (#878): keep what they say since the arm in its record ([`sd::fold_soft_dirty`]),
    /// read as the report reads them (the same regions and caps), so the clear loses no
    /// write to the report. `via` is a task in that address space. False when they cannot
    /// be read: then nothing may be cleared.
    pub(super) fn fold_dirty_bits(&self, tgid: i32, via: i32) -> bool {
        let Some(arm) = self.dirty.arms.get(&tgid) else {
            return false;
        };
        let (Ok(regions), Ok(vma_info)) = (memory::read_regions(via), sd::vma_info(via)) else {
            return false;
        };
        let mut maps = Vec::new();
        // Every user mapping, not only writable ones (one may be made writable later),
        // and large ones too, whether or not the arm scans them: a large mapping may
        // shrink below the cap before a report (#878).
        for r in regions.iter().filter(|r| r.start < 1 << 47) {
            let mut end = r.end;
            let mut unread = None;
            if arm.method == Method::Pagemap && r.size > PAGEMAP_SCAN_CAP {
                // Past the cap the bits are cleared unread: marked so ([`sd::FoldedMap`]).
                end = r.start + PAGEMAP_SCAN_CAP;
                unread = Some((end, r.end));
            }
            let whole = vma_info.iter().any(|v| v.start == r.start && v.soft_dirty);
            let vma = vma_info
                .iter()
                .find(|v| v.start == r.start && v.end == r.end);
            let mut ranges = Vec::new();
            // An anonymous mapping that holds no page has no soft-dirty page to keep: its
            // bits are not read, PROT_NONE reservations of many GiB included, whose pages
            // the pagemap method would read one by one (#878). Not by its protection: a
            // mapping made PROT_NONE after a write still holds the written page.
            if r.inode == 0 && vma.is_some_and(|v| v.holds_no_pages()) {
                maps.push(sd::FoldedMap {
                    id: map_id(r),
                    flagged: whole,
                    ranges,
                    unread: None,
                });
                continue;
            }
            let read = if whole {
                sd::present_dirty_ranges(via, r.start, end, &mut ranges)
            } else {
                sd::dirty_ranges(via, r.start, end, arm.method, &mut ranges)
            };
            if read.is_err() {
                return false;
            }
            maps.push(sd::FoldedMap {
                id: map_id(r),
                flagged: whole,
                ranges,
                unread,
            });
        }
        sd::fold_soft_dirty(tgid, maps);
        true
    }
}

/// The identity of mapping `r`, which a folded entry must match ([`sd::MapId`]).
fn map_id(r: &memory::MemRegion) -> sd::MapId {
    sd::MapId {
        start: r.start,
        end: r.end,
        dev: r.dev.clone(),
        inode: r.inode,
        offset: r.offset,
    }
}

/// Whether the program wrote page `page` too, not Petard alone (`also_petard`), given
/// the page `now`. It did when a byte Petard wrote no longer holds what Petard last
/// wrote there (a program write onto Petard's bytes, e.g. `x += 1`), or when a byte
/// Petard did not write differs from its baseline. In a mapping the kernel flagged
/// soft-dirty whole (`flagged`), the page's own bit says nothing, so the baseline is the
/// arm-time copy; elsewhere it is the page before Petard's first write, and the bit read
/// then counts. `None` when there is no baseline to tell by.
fn program_wrote_too(
    rec: &sd::PetardPage,
    now: &[u8],
    flagged: bool,
    arm_copy: Option<&[u8]>,
) -> Option<bool> {
    let onto_petard = (0..PAGE as usize).any(|i| rec.wrote(i) && now[i] != rec.petard[i]);
    let base = if flagged {
        arm_copy
    } else {
        if rec.program_wrote {
            return Some(true);
        }
        rec.before.as_deref()
    };
    match base {
        Some(base) => {
            Some(onto_petard || (0..PAGE as usize).any(|i| !rec.wrote(i) && now[i] != base[i]))
        }
        None if onto_petard => Some(true),
        None => None,
    }
}

/// `ranges` without the pages only Petard wrote ([`program_wrote_too`]). A page that
/// cannot be read or told is kept as `also_petard` and counted as unknown. Returns the
/// kept ranges, how many pages were left out and how many could not be told.
fn without_petard_only(
    pid: i32,
    via: Pid,
    ranges: Vec<(u64, u64)>,
    flagged: bool,
    copy: Option<&[(u64, Vec<u8>)]>,
) -> (Vec<KeptRange>, u64, u64) {
    sd::with_petard_pages(pid, |pages| {
        let mut kept = Vec::new();
        let mut only = 0u64;
        let mut unknown = 0u64;
        let mut now = vec![0u8; PAGE as usize];
        for (s, e) in ranges {
            let Some(pages) = pages else {
                kept.push((s, e, false));
                continue;
            };
            let mut cur = s;
            let mut also = false;
            for (&page, rec) in pages.range(s..e) {
                let told = if read_proc_mem(via, page, &mut now).is_ok() {
                    program_wrote_too(rec, &now, flagged, copied_page(copy, page))
                } else {
                    None
                };
                if told.is_none() {
                    unknown += 1;
                }
                let program_too = told.unwrap_or(true);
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
        (kept, only, unknown)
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
            match copied_page(Some(copy), page) {
                Some(old) if read_proc_mem(via, page, &mut now).is_ok() => {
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

    fn arm() -> Arm {
        Arm {
            epoch: 1,
            at_ms: 0,
            method: Method::Pagemap,
            include_large: false,
            copy: None,
            vmas: Vec::new(),
        }
    }

    #[test]
    fn exec_drops_the_arm_and_says_so() {
        let mut store = DirtyStore::default();
        assert!(store
            .not_armed(7)
            .to_string()
            .starts_with("not armed: call dirty_pages {arm: true}"));
        store.arms.insert(7, arm());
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

    #[test]
    fn detach_and_reset_drop_the_arm_and_say_which() {
        let mut store = DirtyStore::default();
        store.arms.insert(7, arm());
        store.arms.insert(9, arm());
        store.forget(7, "detached");
        assert_eq!(store.last_gone, Some((7, "detached".to_string())));
        assert!(store
            .not_armed(7)
            .to_string()
            .starts_with("target 7 detached since"));
        store.forget(9, "reset");
        assert!(store.arms.is_empty());
        assert!(store
            .not_armed(9)
            .to_string()
            .starts_with("target 9 was killed by reset since"));
        // Forgetting a pid that was never armed changes nothing.
        store.forget(11, "exited");
        assert_eq!(store.last_gone.as_ref().map(|g| g.0), Some(9));
    }

    fn petard_wrote_7_at_0(before: Option<u8>, program_wrote: bool) -> sd::PetardPage {
        let mut rec = sd::PetardPage {
            before: before.map(|b| vec![b; PAGE as usize].into_boxed_slice()),
            program_wrote,
            written: Box::new([0; (PAGE / 64) as usize]),
            petard: vec![0u8; PAGE as usize].into_boxed_slice(),
        };
        rec.written[0] = 1;
        rec.petard[0] = 7;
        rec
    }

    /// #841 re-test: who else wrote a page Petard wrote.
    #[test]
    fn a_program_write_onto_petards_bytes_is_the_programs() {
        let page = |first: u8, rest: u8| {
            let mut p = vec![rest; PAGE as usize];
            p[0] = first;
            p
        };
        let rec = petard_wrote_7_at_0(Some(1), false);
        // Petard's 7 still there, the rest as before: Petard's alone.
        assert_eq!(
            program_wrote_too(&rec, &page(7, 1), false, None),
            Some(false)
        );
        // The program wrote over Petard's byte (`+= 1`), or another byte.
        assert_eq!(
            program_wrote_too(&rec, &page(8, 1), false, None),
            Some(true)
        );
        let mut other = page(7, 1);
        other[100] = 9;
        assert_eq!(program_wrote_too(&rec, &other, false, None), Some(true));
        // Its soft-dirty bit was set before Petard's first write.
        let early = petard_wrote_7_at_0(Some(1), true);
        assert_eq!(
            program_wrote_too(&early, &page(7, 1), false, None),
            Some(true)
        );
        // No copy from before Petard's write: unknown, unless Petard's byte changed.
        let blind = petard_wrote_7_at_0(None, false);
        assert_eq!(program_wrote_too(&blind, &page(7, 1), false, None), None);
        assert_eq!(
            program_wrote_too(&blind, &page(8, 1), false, None),
            Some(true)
        );
        // In a flagged mapping the page's bit is no evidence: the arm copy decides, and
        // without one it is unknown rather than the program's.
        let flagged = petard_wrote_7_at_0(Some(1), true);
        let copy = page(1, 1);
        assert_eq!(
            program_wrote_too(&flagged, &page(7, 1), true, Some(&copy)),
            Some(false)
        );
        assert_eq!(
            program_wrote_too(&flagged, &other, true, Some(&copy)),
            Some(true)
        );
        assert_eq!(program_wrote_too(&flagged, &page(7, 1), true, None), None);
    }

    #[test]
    fn mappings_are_new_grown_or_flagged_against_the_arm() {
        let region = |start: u64, end: u64| memory::MemRegion {
            start,
            end,
            start_hex: hex(start),
            end_hex: hex(end),
            size: end - start,
            perms: "rw-p".into(),
            offset: 0,
            dev: "00:00".into(),
            inode: 0,
            path: String::new(),
            group: "anon".into(),
            jit_like: false,
            rwx: false,
        };
        let vmas = [(0x1000, 0x3000), (0x8000, 0x9000)];
        assert_eq!(vma_change(&vmas, &region(0x1000, 0x3000)), "flagged");
        assert_eq!(vma_change(&vmas, &region(0x1000, 0x5000)), "grown");
        assert_eq!(vma_change(&vmas, &region(0x4000, 0x6000)), "new");
    }
}
