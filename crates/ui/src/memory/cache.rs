// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Bounded LRU cache of 4 KiB debuggee pages keyed by `(target_id, epoch, write_seq, page)`.
//!
//! Pages from an older epoch stay readable as `stale` until the refetch for the current epoch
//! lands, so a resume/stop never blanks the viewer. `Peek live` pages live in a separate slot
//! (`live = true`) and are always reported as torn.

use super::api::{ChunkDto, HoleDto};
use std::collections::{HashMap, HashSet};

pub const PAGE: u64 = 4096;
pub const CACHE_CAP_BYTES: usize = 16 * 1024 * 1024;
pub const READ_MAX: u64 = 64 * 1024;
pub const BATCH_MAX_RANGES: usize = 64;
pub const BATCH_MAX_TOTAL: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoleReason {
    Eperm,
    Unmapped,
    Eio,
}

impl HoleReason {
    pub fn parse(s: &str) -> Self {
        match s {
            "eperm" => Self::Eperm,
            "unmapped" => Self::Unmapped,
            _ => Self::Eio,
        }
    }

    pub fn explain(self) -> &'static str {
        match self {
            Self::Eperm => "mapping is not readable (eperm)",
            Self::Unmapped => "no mapping at this address (unmapped)",
            Self::Eio => "mapped, but the read failed (eio)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Byte(u8),
    /// A software breakpoint site; the value is the original byte (the `int3` is masked).
    Masked(u8),
    Hole(HoleReason),
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub kind: CellKind,
    /// Served from an older epoch or write sequence than the one requested.
    pub stale: bool,
    /// Served from a `Peek live` read of a running target.
    pub torn: bool,
}

impl Cell {
    pub const MISSING: Cell = Cell {
        kind: CellKind::Missing,
        stale: false,
        torn: false,
    };

    pub fn value(&self) -> Option<u8> {
        match self.kind {
            CellKind::Byte(b) | CellKind::Masked(b) => Some(b),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageKey {
    pub target_id: String,
    pub epoch: u64,
    pub write_seq: u64,
    pub page: u64,
    pub live: bool,
}

/// Which snapshot of a target the viewer wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub target_id: String,
    pub epoch: u64,
    pub write_seq: u64,
}

impl Version {
    pub fn key(&self, page: u64, live: bool) -> PageKey {
        PageKey {
            target_id: self.target_id.clone(),
            epoch: self.epoch,
            write_seq: self.write_seq,
            page,
            live,
        }
    }
}

#[derive(Debug, Clone)]
struct Page {
    bytes: Vec<u8>,
    holes: Vec<(u16, u16, HoleReason)>,
    masked: Vec<u16>,
    last_used: u64,
}

impl Page {
    fn cell(&self, off: usize, stale: bool, torn: bool) -> Cell {
        let kind = if let Some((_, _, r)) = self
            .holes
            .iter()
            .find(|(s, l, _)| off >= *s as usize && off < *s as usize + *l as usize)
        {
            CellKind::Hole(*r)
        } else if self.masked.contains(&(off as u16)) {
            CellKind::Masked(self.bytes[off])
        } else {
            CellKind::Byte(self.bytes[off])
        };
        Cell { kind, stale, torn }
    }
}

#[derive(Debug, Clone)]
pub struct PageCache {
    pages: HashMap<PageKey, Page>,
    /// Newest `(epoch, write_seq)` held per `(target, page, live)`, for stale fallback.
    latest: HashMap<(String, u64, bool), (u64, u64)>,
    tick: u64,
    cap_pages: usize,
}

impl Default for PageCache {
    fn default() -> Self {
        Self::with_capacity_bytes(CACHE_CAP_BYTES)
    }
}

pub fn page_floor(addr: u64) -> u64 {
    addr & !(PAGE - 1)
}

impl PageCache {
    pub fn with_capacity_bytes(bytes: usize) -> Self {
        Self {
            pages: HashMap::new(),
            latest: HashMap::new(),
            tick: 0,
            cap_pages: (bytes / PAGE as usize).max(1),
        }
    }

    pub fn bytes(&self) -> usize {
        self.pages.len() * PAGE as usize
    }

    #[cfg(test)]
    pub fn pages(&self) -> usize {
        self.pages.len()
    }

    #[cfg(test)]
    pub fn contains(&self, key: &PageKey) -> bool {
        self.pages.contains_key(key)
    }

    /// Splits a read reply into whole pages; partial pages at either end are dropped.
    pub fn insert_chunk(&mut self, version: &Version, live: bool, chunk: &ChunkDto) -> usize {
        let Ok(bytes) = chunk.bytes() else {
            return 0;
        };
        if bytes.len() as u64 != chunk.len {
            return 0;
        }
        self.insert_bytes(
            version,
            live,
            chunk.addr,
            &bytes,
            &chunk.holes,
            &chunk
                .masked_breakpoints
                .iter()
                .map(|m| m.addr)
                .collect::<Vec<_>>(),
        )
    }

    pub fn insert_bytes(
        &mut self,
        version: &Version,
        live: bool,
        addr: u64,
        bytes: &[u8],
        holes: &[HoleDto],
        masked: &[u64],
    ) -> usize {
        let end = addr.saturating_add(bytes.len() as u64);
        let mut page = page_floor(addr);
        if page < addr {
            page += PAGE;
        }
        let mut inserted = 0;
        while page.checked_add(PAGE).is_some_and(|p_end| p_end <= end) {
            let off = (page - addr) as usize;
            let mut p = Page {
                bytes: bytes[off..off + PAGE as usize].to_vec(),
                holes: Vec::new(),
                masked: Vec::new(),
                last_used: 0,
            };
            for h in holes {
                let (s, e) = (
                    h.addr.max(page),
                    h.addr.saturating_add(h.len).min(page + PAGE),
                );
                if s < e {
                    p.holes.push((
                        (s - page) as u16,
                        (e - s) as u16,
                        HoleReason::parse(&h.reason),
                    ));
                }
            }
            for &m in masked {
                if m >= page && m < page + PAGE {
                    p.masked.push((m - page) as u16);
                }
            }
            self.put(version.key(page, live), p);
            inserted += 1;
            page += PAGE;
        }
        inserted
    }

    fn put(&mut self, key: PageKey, mut page: Page) {
        self.tick += 1;
        page.last_used = self.tick;
        let slot = (key.target_id.clone(), key.page, key.live);
        let ver = (key.epoch, key.write_seq);
        if self.latest.get(&slot).is_none_or(|v| *v <= ver) {
            self.latest.insert(slot, ver);
        }
        self.pages.insert(key, page);
        while self.pages.len() > self.cap_pages {
            self.evict_one();
        }
    }

    fn evict_one(&mut self) {
        let Some(victim) = self
            .pages
            .iter()
            .min_by_key(|(_, p)| p.last_used)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        self.remove(&victim);
    }

    /// Drops these pages of exactly `version` so the next frame refetches them (`R`).
    pub fn invalidate(&mut self, version: &Version, pages: &[u64], live: bool) -> usize {
        pages
            .iter()
            .filter(|p| self.remove(&version.key(**p, live)))
            .count()
    }

    fn remove(&mut self, victim: &PageKey) -> bool {
        if self.pages.remove(victim).is_none() {
            return false;
        }
        let slot = (victim.target_id.clone(), victim.page, victim.live);
        if self.latest.get(&slot) == Some(&(victim.epoch, victim.write_seq)) {
            let next = self
                .pages
                .keys()
                .filter(|k| {
                    k.target_id == victim.target_id
                        && k.page == victim.page
                        && k.live == victim.live
                })
                .map(|k| (k.epoch, k.write_seq))
                .max();
            match next {
                Some(v) => {
                    self.latest.insert(slot, v);
                }
                None => {
                    self.latest.remove(&slot);
                }
            }
        }
        true
    }

    /// Drops every page of a target (e.g. a reset reused the pid).
    pub fn forget_target(&mut self, target_id: &str) {
        self.pages.retain(|k, _| k.target_id != target_id);
        self.latest.retain(|k, _| k.0 != target_id);
    }

    fn resolve(
        &mut self,
        version: &Version,
        page: u64,
        live: bool,
    ) -> Option<(PageKey, bool, bool)> {
        if live {
            let key = version.key(page, true);
            if self.pages.contains_key(&key) {
                return Some((key, false, true));
            }
            if let Some((e, w)) = self
                .latest
                .get(&(version.target_id.clone(), page, true))
                .copied()
            {
                let key = PageKey {
                    epoch: e,
                    write_seq: w,
                    ..version.key(page, true)
                };
                return Some((key, true, true));
            }
        }
        let key = version.key(page, false);
        if self.pages.contains_key(&key) {
            return Some((key, false, false));
        }
        let (e, w) = self
            .latest
            .get(&(version.target_id.clone(), page, false))
            .copied()?;
        let key = PageKey {
            epoch: e,
            write_seq: w,
            ..version.key(page, false)
        };
        Some((key, true, false))
    }

    /// Cells for `[addr, addr + len)`, touching the pages used (LRU).
    pub fn cells(&mut self, version: &Version, addr: u64, len: usize, live: bool) -> Vec<Cell> {
        let mut out = Vec::with_capacity(len);
        let mut cur = addr;
        let end = addr.saturating_add(len as u64);
        while cur < end {
            let page = page_floor(cur);
            let page_end = page.saturating_add(PAGE).min(end);
            let span = (page_end - cur) as usize;
            match self.resolve(version, page, live) {
                Some((key, stale, torn)) => {
                    self.tick += 1;
                    let tick = self.tick;
                    let p = self.pages.get_mut(&key).expect("resolved page");
                    p.last_used = tick;
                    let off = (cur - page) as usize;
                    out.extend((off..off + span).map(|o| p.cell(o, stale, torn)));
                }
                None => out.extend(std::iter::repeat_n(Cell::MISSING, span)),
            }
            if page_end == cur {
                break;
            }
            cur = page_end;
        }
        out
    }

    /// Bytes at `addr` when every one is readable (stale allowed), plus whether any was stale.
    #[cfg(test)]
    pub fn read_exact(
        &mut self,
        version: &Version,
        addr: u64,
        len: usize,
    ) -> Option<(Vec<u8>, bool)> {
        let cells = self.cells(version, addr, len, false);
        let stale = cells.iter().any(|c| c.stale);
        let bytes: Option<Vec<u8>> = cells.iter().map(Cell::value).collect();
        bytes.filter(|b| b.len() == len).map(|b| (b, stale))
    }

    /// Pages of `pages` with no entry for exactly this version (and not already in flight).
    pub fn missing(
        &self,
        version: &Version,
        pages: &[u64],
        live: bool,
        inflight: &HashSet<PageKey>,
    ) -> Vec<u64> {
        pages
            .iter()
            .copied()
            .filter(|p| {
                let key = version.key(*p, live);
                !self.pages.contains_key(&key) && !inflight.contains(&key)
            })
            .collect()
    }

    /// True when every page has an entry for exactly this version.
    pub fn all_loaded(&self, version: &Version, pages: &[u64], live: bool) -> bool {
        pages
            .iter()
            .all(|p| self.pages.contains_key(&version.key(*p, live)))
    }
}

/// Pages covering `[start, end)`, page-aligned and clamped to `[lo, hi)`.
pub fn pages_for(start: u64, end: u64, lo: u64, hi: u64) -> Vec<u64> {
    let start = start.max(lo);
    let end = end.min(hi);
    if start >= end {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut p = page_floor(start);
    while p < end {
        out.push(p);
        match p.checked_add(PAGE) {
            Some(n) => p = n,
            None => break,
        }
    }
    out
}

/// Coalesces pages into read requests: contiguous runs up to 64 KiB per range, and batches of
/// at most 64 ranges / 256 KiB (the control's `read_batch` caps).
pub fn plan_batches(mut pages: Vec<u64>) -> Vec<Vec<(u64, u64)>> {
    pages.sort_unstable();
    pages.dedup();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for p in pages {
        match ranges.last_mut() {
            Some((a, l)) if *a + *l == p && *l + PAGE <= READ_MAX => *l += PAGE,
            _ => ranges.push((p, PAGE)),
        }
    }
    let mut batches: Vec<Vec<(u64, u64)>> = Vec::new();
    let mut total = 0;
    for r in ranges {
        let fits = batches
            .last()
            .is_some_and(|b| b.len() < BATCH_MAX_RANGES && total + r.1 <= BATCH_MAX_TOTAL);
        if !fits {
            batches.push(Vec::new());
            total = 0;
        }
        total += r.1;
        batches.last_mut().expect("batch").push(r);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(epoch: u64) -> Version {
        Version {
            target_id: "pid:40".into(),
            epoch,
            write_seq: 0,
        }
    }

    fn fill(cache: &mut PageCache, ver: &Version, page: u64, byte: u8) {
        cache.insert_bytes(ver, false, page, &vec![byte; PAGE as usize], &[], &[]);
    }

    #[test]
    fn lru_evicts_least_recently_used_and_stays_within_cap() {
        let mut c = PageCache::with_capacity_bytes(3 * PAGE as usize);
        let ver = v(0);
        for (i, p) in [0x1000u64, 0x2000, 0x3000].iter().enumerate() {
            fill(&mut c, &ver, *p, i as u8);
        }
        let _ = c.cells(&ver, 0x1000, 1, false);
        fill(&mut c, &ver, 0x4000, 9);
        assert_eq!(c.pages(), 3);
        assert_eq!(c.bytes(), 3 * PAGE as usize);
        assert!(
            c.contains(&ver.key(0x1000, false)),
            "recently read page kept"
        );
        assert!(!c.contains(&ver.key(0x2000, false)), "LRU page evicted");
        assert_eq!(c.cells(&ver, 0x2000, 1, false)[0], Cell::MISSING);
    }

    #[test]
    fn default_cap_is_16_mib_of_4k_pages() {
        let mut c = PageCache::default();
        let ver = v(0);
        let chunk = vec![0u8; 64 * 1024];
        for i in 0..300u64 {
            c.insert_bytes(&ver, false, i * 64 * 1024, &chunk, &[], &[]);
        }
        assert_eq!(c.bytes(), CACHE_CAP_BYTES);
        assert_eq!(c.pages(), 4096);
    }

    #[test]
    fn epoch_change_serves_old_pages_as_stale_until_refetch() {
        let mut c = PageCache::default();
        fill(&mut c, &v(1), 0x1000, 0xAA);
        let cell = c.cells(&v(2), 0x1004, 1, false)[0];
        assert_eq!((cell.kind, cell.stale), (CellKind::Byte(0xAA), true));
        assert_eq!(
            c.missing(&v(2), &[0x1000], false, &HashSet::new()),
            vec![0x1000]
        );
        assert!(!c.all_loaded(&v(2), &[0x1000], false));
        fill(&mut c, &v(2), 0x1000, 0xBB);
        let cell = c.cells(&v(2), 0x1004, 1, false)[0];
        assert_eq!((cell.kind, cell.stale), (CellKind::Byte(0xBB), false));
        let cell = c.cells(&v(1), 0x1004, 1, false)[0];
        assert_eq!(
            cell.kind,
            CellKind::Byte(0xAA),
            "exact old version still addressable"
        );
    }

    #[test]
    fn holes_masked_and_live_slot_classify_cells() {
        let mut c = PageCache::default();
        let ver = v(0);
        let holes = [HoleDto {
            addr: 0x2000,
            len: 0x1000,
            reason: "eperm".into(),
        }];
        let mut bytes = vec![0x11u8; 3 * PAGE as usize];
        bytes[0x10] = 0x55;
        assert_eq!(
            c.insert_bytes(&ver, false, 0x1000, &bytes, &holes, &[0x1010]),
            3
        );
        let cells = c.cells(&ver, 0x1ffe, 4, false);
        assert_eq!(cells[0].kind, CellKind::Byte(0x11));
        assert_eq!(cells[2].kind, CellKind::Hole(HoleReason::Eperm));
        assert_eq!(
            c.cells(&ver, 0x1010, 1, false)[0].kind,
            CellKind::Masked(0x55)
        );
        assert!(
            c.read_exact(&ver, 0x1ffc, 8).is_none(),
            "hole breaks an exact read"
        );
        assert_eq!(c.read_exact(&ver, 0x1000, 2).unwrap().0, vec![0x11, 0x11]);

        c.insert_bytes(&ver, true, 0x1000, &vec![0x77u8; PAGE as usize], &[], &[]);
        let live = c.cells(&ver, 0x1000, 1, true)[0];
        assert_eq!((live.kind, live.torn), (CellKind::Byte(0x77), true));
        assert_eq!(
            c.cells(&ver, 0x1000, 1, false)[0].kind,
            CellKind::Byte(0x11)
        );
    }

    #[test]
    fn invalidate_drops_exact_version_and_falls_back_to_older() {
        let mut c = PageCache::default();
        fill(&mut c, &v(1), 0x1000, 1);
        fill(&mut c, &v(2), 0x1000, 2);
        assert_eq!(c.invalidate(&v(2), &[0x1000, 0x2000], false), 1);
        let cell = c.cells(&v(2), 0x1000, 1, false)[0];
        assert_eq!((cell.kind, cell.stale), (CellKind::Byte(1), true));
    }

    #[test]
    fn partial_pages_are_dropped_and_forget_clears_target() {
        let mut c = PageCache::default();
        let ver = v(0);
        assert_eq!(
            c.insert_bytes(&ver, false, 0x1800, &vec![1u8; PAGE as usize], &[], &[]),
            0
        );
        fill(&mut c, &ver, 0x1000, 1);
        c.forget_target("pid:40");
        assert_eq!(c.pages(), 0);
        assert_eq!(c.cells(&ver, 0x1000, 1, false)[0], Cell::MISSING);
    }

    #[test]
    fn batches_coalesce_contiguous_pages_within_server_caps() {
        let pages: Vec<u64> = (0..20)
            .map(|i| 0x10000 + i * PAGE)
            .chain([0x90000])
            .collect();
        let b = plan_batches(pages);
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0],
            vec![(0x10000, READ_MAX), (0x20000, 4 * PAGE), (0x90000, PAGE)]
        );

        let many: Vec<u64> = (0..200).map(|i| i * 2 * PAGE).collect();
        let b = plan_batches(many);
        assert!(b.iter().all(|x| x.len() <= BATCH_MAX_RANGES));
        assert!(b
            .iter()
            .all(|x| x.iter().map(|r| r.1).sum::<u64>() <= BATCH_MAX_TOTAL));
        assert_eq!(b.iter().map(Vec::len).sum::<usize>(), 200);
    }

    #[test]
    fn pages_for_clamps_to_region_and_top_of_address_space() {
        assert_eq!(
            pages_for(0x1800, 0x3001, 0x1000, 0x3000),
            vec![0x1000, 0x2000]
        );
        assert_eq!(
            pages_for(u64::MAX - 10, u64::MAX, 0, u64::MAX),
            vec![page_floor(u64::MAX)]
        );
        assert!(pages_for(0x5000, 0x6000, 0x1000, 0x2000).is_empty());
    }
}
