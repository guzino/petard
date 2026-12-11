// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `heap_chunk` and `heap_bins` (#497): glibc ptmalloc's heap as glibc sees it, read
//! from the stopped target's memory. Nothing runs in the target.
//!
//! Layouts are those of glibc 2.34 to 2.41 on x86_64 (one layout for that range:
//! `malloc_state` of 0x898 bytes, `tcache_perthread_struct` of 64 `u16` counts and 64
//! entries, safe-linked singly linked lists, the random tcache key). The version is read
//! from the mapped libc's own "stable release version" string; any other version, a
//! target with no `libc.so.6` mapped (static or non-glibc), or a target that never
//! allocated is refused with the reason, never decoded by guess.
//!
//! - `main_arena` comes from libc's symbols when they are loaded (`libc6-dbg`), else from
//!   a scan of libc's writable data (`scan_main_arena`): every 8-byte offset is checked,
//!   and a candidate must have a `top` chunk that runs to the end of `[heap]` (brk), an
//!   arena list that comes back to it, a `system_mem` that fits the heap, and bins
//!   that are each empty (pointing at themselves) or link two aligned chunks. Two
//!   survivors are refused as ambiguous rather than guessed between.
//!   Other arenas follow `next`; their heaps are the 64 MiB-aligned `heap_info` blocks.
//! - A thread's tcache is its `tcache` TLS variable: a word of its static TLS (below
//!   `fs_base`) that points at a `tcache_perthread_struct` chunk (0x290 bytes) of a
//!   heap whose every non-empty entry is a chunk of that bin's size. Of several, the
//!   first chunk of a heap wins (where glibc allocates it), then the one nearest the
//!   thread's `thread_arena` word (both are libc's TLS).
//!   When brk cannot grow, glibc mmaps a stretch for the main arena and moves `top`
//!   there: a `top` that runs to the end of an anonymous mapping is accepted too, and
//!   that stretch is one more heap of the main arena (#846).
//! - Chunks are found by walking a heap from its first chunk by size, every size checked
//!   (alignment, minimum, inside the heap): the first bad header ends the walk as
//!   `corrupt`, with the last good chunk before it (an overflow's usual source).
//!   Fenceposts (the 0x10 markers glibc writes where a run of chunks ends: a foreign
//!   sbrk, a brk that could not grow) are stepped over, and the walk resumes at the
//!   next run: the first offset after them whose chunks lead to `top` or to another
//!   fencepost. What lies between is a `gap`, never `corrupt` (#846).
//! - Free lists are walked with a bound and a visited set: a list that comes back to a
//!   chunk (a double free) is reported as a cycle, a link out of the heap as corrupt.

use super::*;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// glibc minor versions whose layouts this module decodes (2.x).
pub(super) const SUPPORTED_MINORS: std::ops::RangeInclusive<u32> = 34..=41;
const MINSIZE: u64 = 0x20;
const PREV_INUSE: u64 = 1;
const IS_MMAPPED: u64 = 2;
const NON_MAIN_ARENA: u64 = 4;
const SIZE_BITS: u64 = 7;
/// A chunk header (`prev_size` and `size`): the step of a fencepost.
const CHUNK_HDR: u64 = 0x10;
/// Bytes past a fencepost searched for the arena's next run of chunks.
const RESYNC_SCAN: u64 = 64 << 20;
/// `struct malloc_state` on x86_64, 2.34..2.41.
const ARENA_SIZE: u64 = 0x898;
const OFF_FASTBINS: u64 = 16;
const NFASTBINS: u64 = 10;
const OFF_TOP: u64 = 96;
const OFF_BINS: u64 = 112;
const NBINS: u64 = 128;
const OFF_NEXT: u64 = 2160;
const OFF_SYSTEM_MEM: u64 = 2184;
const TCACHE_BINS: u64 = 64;
/// `tcache_perthread_struct` (128 bytes of counts, 512 of entries) as a chunk.
const TCACHE_CHUNK: u64 = 0x290;
const HEAP_MAX_SIZE: u64 = 64 << 20;
/// Chunks a heap walk visits at most.
const MAX_WALK: usize = 2_000_000;
/// Nodes one free list walk visits at most.
const MAX_LIST: usize = 100_000;
/// Arenas followed through `next` at most.
const MAX_ARENAS: usize = 256;
/// Bytes of a thread's static TLS (below `fs_base`) searched for `tcache`: room for an
/// executable and libraries with large `__thread` blocks before libc's.
const TLS_SCAN: u64 = 0x10000;
/// Pages the target memory cache holds (`Mem`): 1 MiB however large the heap.
const CACHE_PAGES: usize = 256;
/// Pages searched below an address for its mmapped chunk's header (1 GiB).
const MMAP_SCAN_PAGES: u64 = 1 << 18;
/// Bytes past an mmapped chunk's mapping start searched for a `memalign`ed chunk.
const MEMALIGN_GAP: u64 = 1 << 20;

/// Target memory, read through a page cache (a heap walk reads one word per chunk).
/// The cache is direct-mapped, `CACHE_PAGES` pages, so a walk over a heap of any size
/// holds 1 MiB at most; a read copies out of the cached page, never the page itself.
pub(super) struct Mem<'a> {
    read: &'a dyn Fn(u64, &mut [u8]) -> bool,
    /// Slot `(page / PAGE) % CACHE_PAGES`: the page held, and its bytes (None when it
    /// could not be read).
    slots: RefCell<Vec<Option<CachedPage>>>,
}

/// A cached page: its address and its bytes (None when unreadable).
type CachedPage = (u64, Option<Box<[u8]>>);

const PAGE: u64 = 0x1000;

impl<'a> Mem<'a> {
    pub(super) fn new(read: &'a dyn Fn(u64, &mut [u8]) -> bool) -> Self {
        Self {
            read,
            slots: RefCell::new(vec![None; CACHE_PAGES]),
        }
    }

    /// Copy `out.len()` bytes at `off` of `page` (all within it) out of the cache.
    fn copy_from_page(&self, page: u64, off: usize, out: &mut [u8]) -> Option<()> {
        let mut slots = self.slots.borrow_mut();
        let slot = &mut slots[((page / PAGE) as usize) % CACHE_PAGES];
        if !matches!(slot, Some((p, _)) if *p == page) {
            let mut buf = match slot.take() {
                Some((_, Some(b))) => b,
                _ => vec![0u8; PAGE as usize].into_boxed_slice(),
            };
            let ok = (self.read)(page, &mut buf);
            *slot = Some((page, ok.then_some(buf)));
        }
        let buf = slot.as_ref()?.1.as_ref()?;
        out.copy_from_slice(&buf[off..off + out.len()]);
        Some(())
    }

    /// Pages held now (at most `CACHE_PAGES`).
    #[cfg(test)]
    fn cached_pages(&self) -> usize {
        self.slots.borrow().iter().filter(|s| s.is_some()).count()
    }

    fn bytes(&self, addr: u64, out: &mut [u8]) -> Option<()> {
        let mut done = 0usize;
        while done < out.len() {
            let a = addr.checked_add(done as u64)?;
            let page = a & !(PAGE - 1);
            let off = (a - page) as usize;
            let n = (PAGE as usize - off).min(out.len() - done);
            self.copy_from_page(page, off, &mut out[done..done + n])?;
            done += n;
        }
        Some(())
    }

    pub(super) fn u64(&self, addr: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.bytes(addr, &mut b)?;
        Some(u64::from_le_bytes(b))
    }

    fn u16(&self, addr: u64) -> Option<u16> {
        let mut b = [0u8; 2];
        self.bytes(addr, &mut b)?;
        Some(u16::from_le_bytes(b))
    }
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

/// glibc's safe-linking: a singly linked `next` stored at `pos` is `(pos >> 12) ^ next`.
pub(super) fn reveal(pos: u64, stored: u64) -> u64 {
    (pos >> 12) ^ stored
}

/// The chunk size field's flag names.
fn flag_names(size_field: u64) -> Vec<&'static str> {
    let mut f = Vec::new();
    if size_field & PREV_INUSE != 0 {
        f.push("PREV_INUSE");
    }
    if size_field & IS_MMAPPED != 0 {
        f.push("IS_MMAPPED");
    }
    if size_field & NON_MAIN_ARENA != 0 {
        f.push("NON_MAIN_ARENA");
    }
    f
}

/// `2.36` from libc's "stable release version 2.36" banner: (major, minor).
pub(super) fn glibc_version_in(bytes: &[u8]) -> Option<(u32, u32)> {
    let needle = b"stable release version ";
    let at = bytes.windows(needle.len()).position(|w| w == needle)? + needle.len();
    let rest = &bytes[at..bytes.len().min(at + 16)];
    let text: String = rest
        .iter()
        .take_while(|b| b.is_ascii_digit() || **b == b'.')
        .map(|&b| b as char)
        .collect();
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Refuses a glibc whose layouts are not the ones decoded here.
pub(super) fn check_version(v: (u32, u32)) -> Result<()> {
    if v.0 != 2 || !SUPPORTED_MINORS.contains(&v.1) {
        bail!(
            "glibc {}.{} is not supported: heap_chunk and heap_bins decode the ptmalloc layouts of glibc 2.{}..2.{} on x86_64 only, and do not guess at others",
            v.0,
            v.1,
            SUPPORTED_MINORS.start(),
            SUPPORTED_MINORS.end()
        );
    }
    Ok(())
}

/// One heap: the main arena's `[heap]` or a non-main arena's `heap_info` block.
#[derive(Debug, Clone)]
pub(super) struct HeapRegion {
    pub start: u64,
    pub end: u64,
    /// First chunk.
    pub first: u64,
    pub arena: Option<u64>,
    pub main: bool,
}

impl HeapRegion {
    fn contains(&self, a: u64) -> bool {
        a >= self.start && a < self.end
    }
}

/// Where a chunk is on a free list.
#[derive(Debug, Clone)]
pub(super) struct FreeAt {
    pub bin: String,
    pub position: usize,
    pub thread: Option<i32>,
    pub arena: Option<u64>,
    pub in_cycle: bool,
}

/// One free list as walked.
#[derive(Debug, Clone, Default)]
pub(super) struct ListWalk {
    pub chunks: Vec<u64>,
    pub cycle_at: Option<u64>,
    pub corrupt: Option<String>,
    pub truncated: bool,
}

impl ListWalk {
    fn json(&self, name: &str, count: Option<u64>, shown: usize) -> Value {
        let mut v = json!({
            "bin": name,
            "length": self.chunks.len(),
            "chunks": self.chunks.iter().take(shown).map(|c| hex(*c)).collect::<Vec<_>>(),
        });
        if let Some(c) = count {
            v["count"] = c.into();
            if !self.truncated
                && self.cycle_at.is_none()
                && self.corrupt.is_none()
                && c != self.chunks.len() as u64
            {
                v["count_mismatch"] = true.into();
            }
        }
        if let Some(c) = self.cycle_at {
            v["cycle"] = true.into();
            v["cycle_at"] = hex(c).into();
            v["note"] = "the list comes back to a chunk it already passed: a double free (or a corrupted link)".into();
        }
        if let Some(c) = &self.corrupt {
            v["corrupt"] = c.clone().into();
        }
        if self.truncated {
            v["truncated"] = true.into();
        }
        v
    }
}

/// The decoded state the two tools share.
pub(super) struct Heap<'a> {
    pub mem: &'a Mem<'a>,
    pub version: (u32, u32),
    pub regions: Vec<HeapRegion>,
    pub main_arena: Option<u64>,
    pub main_arena_from: &'static str,
    /// With `main_arena_from` "ambiguous": every `malloc_state` the scan accepted.
    pub main_arena_candidates: Vec<u64>,
    pub arenas: Vec<u64>,
    /// (tid, tcache struct user address or None, arena of the thread or None).
    pub threads: Vec<(i32, Option<u64>, Option<u64>)>,
}

impl<'a> Heap<'a> {
    fn in_heap(&self, a: u64) -> bool {
        self.regions.iter().any(|r| r.contains(a))
    }

    fn region_of(&self, a: u64) -> Option<&HeapRegion> {
        self.regions.iter().find(|r| r.contains(a))
    }

    fn top_of(&self, arena: Option<u64>) -> Option<u64> {
        self.mem.u64(arena? + OFF_TOP)
    }

    /// A singly linked, safe-linked list whose head value is `first`. Each value is a
    /// chunk address plus `bias` (16 for tcache, which links user pointers; 0 for
    /// fastbins, which link chunks); a chunk's link is stored at its user memory.
    fn walk_single(&self, first: u64, bias: u64, limit: usize) -> ListWalk {
        let mut w = ListWalk::default();
        let mut seen = HashSet::new();
        let mut value = first;
        while value != 0 {
            if w.chunks.len() >= limit {
                w.truncated = true;
                break;
            }
            let chunk = value.wrapping_sub(bias);
            if !value.is_multiple_of(16) || !self.in_heap(chunk) {
                w.corrupt = Some(format!(
                    "link {} is not a chunk of a heap (misaligned or outside every heap)",
                    hex(value)
                ));
                break;
            }
            if !seen.insert(chunk) {
                w.cycle_at = Some(chunk);
                break;
            }
            w.chunks.push(chunk);
            let pos = chunk + 16;
            let Some(stored) = self.mem.u64(pos) else {
                w.corrupt = Some(format!("cannot read the link at {}", hex(pos)));
                break;
            };
            value = reveal(pos, stored);
        }
        w
    }

    /// A doubly linked bin whose head is `bin` (the fake chunk `bin_at`): follow `fd`
    /// until it comes back to the head.
    fn walk_double(&self, bin: u64, limit: usize) -> ListWalk {
        let mut w = ListWalk::default();
        let mut seen = HashSet::new();
        let Some(mut c) = self.mem.u64(bin + 16) else {
            w.corrupt = Some("cannot read the bin".into());
            return w;
        };
        let mut prev = bin;
        while c != bin {
            if w.chunks.len() >= limit {
                w.truncated = true;
                break;
            }
            if !c.is_multiple_of(16) || !self.in_heap(c) {
                w.corrupt = Some(format!(
                    "fd {} (after {}) is not a chunk of a heap",
                    hex(c),
                    hex(prev)
                ));
                break;
            }
            if !seen.insert(c) {
                w.cycle_at = Some(c);
                break;
            }
            w.chunks.push(c);
            if let Some(bk) = self.mem.u64(c + 24) {
                if bk != prev && w.corrupt.is_none() {
                    w.corrupt = Some(format!(
                        "{}'s bk is {}, not the chunk before it ({})",
                        hex(c),
                        hex(bk),
                        hex(prev)
                    ));
                }
            }
            prev = c;
            match self.mem.u64(c + 16) {
                Some(n) => c = n,
                None => {
                    w.corrupt = Some(format!("cannot read {}'s fd", hex(c)));
                    break;
                }
            }
        }
        w
    }

    /// Every thread's tcache lists: (tid, size, count, walk).
    fn tcache_lists(&self) -> Vec<(i32, u64, u64, u64, ListWalk)> {
        let mut out = Vec::new();
        let mut done = HashSet::new();
        for &(tid, tc, _) in &self.threads {
            let Some(tc) = tc else { continue };
            if !done.insert(tc) {
                continue;
            }
            for i in 0..TCACHE_BINS {
                let count = self.mem.u16(tc + 2 * i).unwrap_or(0) as u64;
                let first = self.mem.u64(tc + 2 * TCACHE_BINS + 8 * i).unwrap_or(0);
                if count == 0 && first == 0 {
                    continue;
                }
                // tcache entries point at the user memory; `next` is its first word.
                let walk = self.walk_single(first, 16, MAX_LIST);
                out.push((tid, tc, MINSIZE + 16 * i, count, walk));
            }
        }
        out
    }

    fn fastbin_lists(&self, arena: u64) -> Vec<(u64, ListWalk)> {
        (0..NFASTBINS)
            .filter_map(|i| {
                let first = self.mem.u64(arena + OFF_FASTBINS + 8 * i)?;
                // fastbins hold chunk pointers; `fd` is at +16.
                (first != 0).then(|| (MINSIZE + 16 * i, self.walk_single(first, 0, MAX_LIST)))
            })
            .collect()
    }

    /// Non-empty doubly linked bins of `arena`: (index, walk). 1 is unsorted.
    fn normal_bins(&self, arena: u64) -> Vec<(u64, ListWalk)> {
        (1..NBINS)
            .filter_map(|i| {
                let bin = arena + OFF_BINS + (i - 1) * 16 - 16;
                let fd = self.mem.u64(bin + 16)?;
                (fd != bin).then(|| (i, self.walk_double(bin, MAX_LIST)))
            })
            .collect()
    }

    /// Every chunk on a free list, with where.
    fn free_index(&self) -> HashMap<u64, FreeAt> {
        let mut idx = HashMap::new();
        for (tid, _, size, _, walk) in self.tcache_lists() {
            for (pos, c) in walk.chunks.iter().enumerate() {
                idx.entry(*c).or_insert(FreeAt {
                    bin: format!("tcache[0x{size:x}]"),
                    position: pos,
                    thread: Some(tid),
                    arena: None,
                    in_cycle: walk.cycle_at.is_some(),
                });
            }
        }
        for &arena in &self.arenas {
            for (size, walk) in self.fastbin_lists(arena) {
                for (pos, c) in walk.chunks.iter().enumerate() {
                    idx.entry(*c).or_insert(FreeAt {
                        bin: format!("fastbin[0x{size:x}]"),
                        position: pos,
                        thread: None,
                        arena: Some(arena),
                        in_cycle: walk.cycle_at.is_some(),
                    });
                }
            }
            for (i, walk) in self.normal_bins(arena) {
                for (pos, c) in walk.chunks.iter().enumerate() {
                    idx.entry(*c).or_insert(FreeAt {
                        bin: bin_name(i),
                        position: pos,
                        thread: None,
                        arena: Some(arena),
                        in_cycle: walk.cycle_at.is_some(),
                    });
                }
            }
        }
        idx
    }
}

/// `unsorted`, `smallbin[0x90]` or `largebin[64]`.
fn bin_name(i: u64) -> String {
    match i {
        1 => "unsorted".into(),
        2..=63 => format!("smallbin[0x{:x}]", i * 16),
        _ => format!("largebin[{i}]"),
    }
}

/// Where a heap walk ended for `addr`.
#[derive(Debug)]
pub(super) enum Walk {
    Found {
        chunk: u64,
        size_field: u64,
        prev: Option<u64>,
        next: Option<(u64, u64)>,
        top: bool,
    },
    Corrupt {
        at: u64,
        size_field: u64,
        prev: Option<u64>,
        why: String,
    },
    /// Before the first chunk (`heap_info` / `malloc_state` of a non-main heap).
    Header,
    /// On a fencepost (`at`, the marker holding `addr`); `prev` is the last chunk
    /// before the fenceposts.
    Fencepost { at: u64, prev: Option<u64> },
    /// Past fenceposts ending at `start` and before the arena's next run of chunks
    /// (`next`; None when no run follows in this heap): memory malloc never handed out.
    Gap { start: u64, next: Option<u64> },
}

/// A fencepost's size field. Where a run of chunks ends, the main arena writes two
/// headers of 0x10 with `PREV_INUSE`, a non-main heap one of those and then a 0-size
/// header (`PREV_INUSE` alone). Freeing the old top before them clears the first one's
/// `PREV_INUSE`. No chunk has any of these sizes.
fn is_fencepost(size_field: u64) -> bool {
    size_field & !PREV_INUSE == CHUNK_HDR || size_field == PREV_INUSE
}

/// Why the header `sf` at `c` is no chunk of `region`, or None when it is one.
fn bad_chunk(c: u64, sf: u64, region: &HeapRegion) -> Option<&'static str> {
    let size = sf & !SIZE_BITS;
    if size < MINSIZE {
        Some("size below the 0x20 minimum")
    } else if !size.is_multiple_of(16) {
        Some("size not a multiple of 16")
    } else if c.checked_add(size).is_none_or(|e| e > region.end) {
        Some("size runs past the end of the heap")
    } else if sf & IS_MMAPPED != 0 {
        Some("IS_MMAPPED set on a chunk inside a heap")
    } else {
        None
    }
}

/// `from` starts a run of the arena's chunks: its header has `PREV_INUSE` (a run's
/// first chunk always does) and chunks lead from it by size to `top` or to a fencepost.
fn starts_run(mem: &Mem, region: &HeapRegion, top: Option<u64>, from: u64) -> bool {
    if mem
        .u64(from + 8)
        .is_none_or(|sf| sf & PREV_INUSE == 0 || is_fencepost(sf))
    {
        return false;
    }
    let mut c = from;
    for _ in 0..MAX_WALK {
        if top == Some(c) {
            return true;
        }
        let Some(sf) = mem.u64(c + 8) else {
            return false;
        };
        if is_fencepost(sf) {
            return true;
        }
        if bad_chunk(c, sf, region).is_some() {
            return false;
        }
        c += sf & !SIZE_BITS;
    }
    false
}

/// The arena's next run of chunks after fenceposts ending at `from`: the first 16-byte
/// offset, up to `RESYNC_SCAN` bytes on, that `starts_run`. What lies between belongs
/// to someone else (a foreign sbrk) or to no one.
fn next_run(mem: &Mem, region: &HeapRegion, top: Option<u64>, from: u64) -> Option<u64> {
    let end = region.end.min(from.saturating_add(RESYNC_SCAN));
    let mut c = from;
    while c + CHUNK_HDR <= end {
        if starts_run(mem, region, top, c) {
            return Some(c);
        }
        c += 16;
    }
    None
}

/// Walk `region` by chunk size to the chunk holding `addr`.
pub(super) fn walk_to(mem: &Mem, region: &HeapRegion, top: Option<u64>, addr: u64) -> Walk {
    if addr < region.first {
        return Walk::Header;
    }
    let mut c = region.first;
    let mut prev = None;
    for _ in 0..MAX_WALK {
        let Some(sf) = mem.u64(c + 8) else {
            return Walk::Corrupt {
                at: c,
                size_field: 0,
                prev,
                why: "the chunk header cannot be read".into(),
            };
        };
        let size = sf & !SIZE_BITS;
        let is_top = top == Some(c);
        if !is_top && is_fencepost(sf) {
            // The run ends here: its fenceposts, then up to the next run, not malloc's.
            let mut end = c;
            while end + CHUNK_HDR <= region.end && mem.u64(end + 8).is_some_and(is_fencepost) {
                if addr < end + CHUNK_HDR {
                    return Walk::Fencepost { at: end, prev };
                }
                end += CHUNK_HDR;
            }
            match next_run(mem, region, top, end) {
                Some(n) if addr >= n => {
                    c = n;
                    prev = None;
                    continue;
                }
                next => return Walk::Gap { start: end, next },
            }
        }
        if let Some(why) = bad_chunk(c, sf, region) {
            return Walk::Corrupt {
                at: c,
                size_field: sf,
                prev,
                why: why.into(),
            };
        }
        if addr < c + size || is_top {
            let next = (!is_top && c + size + 16 <= region.end)
                .then(|| mem.u64(c + size + 8).map(|n| (c + size, n)))
                .flatten();
            return Walk::Found {
                chunk: c,
                size_field: sf,
                prev,
                next,
                top: is_top,
            };
        }
        prev = Some(c);
        c += size;
    }
    Walk::Corrupt {
        at: c,
        size_field: 0,
        prev,
        why: format!("more than {MAX_WALK} chunks before the address"),
    }
}

/// What the scan of libc's data for `main_arena` found.
#[derive(Debug, PartialEq)]
pub(super) enum ArenaScan {
    Found(u64),
    /// More than one `malloc_state` passed every check: none is taken.
    Ambiguous(Vec<u64>),
    NotFound,
}

/// `main_arena` in libc's writable data `data`, for the main heap `heap` (the `[heap]`
/// mapping) and the anonymous writable mappings `anon` (where the arena continues when
/// brk cannot grow): every 8-byte offset that passes `is_main_arena`. One is the arena;
/// two or more are refused, never chosen between.
pub(super) fn scan_main_arena(
    mem: &Mem,
    data: &[(u64, u64)],
    heap: (u64, u64),
    anon: &[(u64, u64)],
) -> ArenaScan {
    let mut found = Vec::new();
    for &(start, end) in data {
        let mut a = start;
        while a + ARENA_SIZE <= end {
            if is_main_arena(mem, a, heap, anon) {
                found.push(a);
            }
            a += 8;
        }
    }
    match found.len() {
        0 => ArenaScan::NotFound,
        1 => ArenaScan::Found(found[0]),
        _ => ArenaScan::Ambiguous(found),
    }
}

/// `a` is the main arena of the heap `heap`:
/// - `top` is an aligned chunk with `PREV_INUSE` set (always so for top). In `[heap]`,
///   its size runs exactly to brk: the end of `[heap]`, which the kernel rounds up to a
///   page. A `malloc_state` read at the wrong offset takes a fastbin or bin pointer for
///   `top`, and a free chunk never ends there.
/// - `system_mem` (the bytes sbrk gave the arena) is no more than `[heap]` and at
///   least half of the heap up to brk (a foreign sbrk or a trim can make them differ).
/// - When brk could not grow, glibc mmapped a stretch for the arena (#846): `top` is
///   then in one of the anonymous mappings `anon` and runs to a page boundary inside
///   it (the stretch's end), and `system_mem` covers `top` and fits `[heap]` plus that
///   mapping.
/// - `next` comes back to `a` within `MAX_ARENAS` arenas (itself for one arena), each
///   with a readable `top`.
/// - every fastbin is null or aligned, and every bin is empty (fd and bk both itself)
///   or links two aligned chunks. How many bins are in use is not a criterion: a
///   fragmented heap can fill most of them.
fn is_main_arena(mem: &Mem, a: u64, heap: (u64, u64), anon: &[(u64, u64)]) -> bool {
    let check = || -> Option<bool> {
        let top = mem.u64(a + OFF_TOP)?;
        if !top.is_multiple_of(16) {
            return Some(false);
        }
        let top_sf = mem.u64(top + 8)?;
        if top_sf & (PREV_INUSE | IS_MMAPPED) != PREV_INUSE {
            return Some(false);
        }
        let end = top.checked_add(top_sf & !SIZE_BITS)?;
        let sys = mem.u64(a + OFF_SYSTEM_MEM)?;
        let fits = if top >= heap.0 && top < heap.1 {
            end <= heap.1
                && heap.1 - end < PAGE
                && sys <= heap.1 - heap.0
                && sys >= (end - heap.0) / 2
        } else if let Some(&(lo, hi)) = anon.iter().find(|m| m.0 <= top && top < m.1) {
            end <= hi
                && end.is_multiple_of(PAGE)
                && sys >= end - top
                && sys <= (heap.1 - heap.0) + (hi - lo)
        } else {
            false
        };
        if !fits {
            return Some(false);
        }
        let mut n = mem.u64(a + OFF_NEXT)?;
        let mut closes = false;
        for _ in 0..MAX_ARENAS {
            if n == a {
                closes = true;
                break;
            }
            if n == 0 || !n.is_multiple_of(8) {
                return Some(false);
            }
            mem.u64(n + OFF_TOP)?;
            n = mem.u64(n + OFF_NEXT)?;
        }
        if !closes {
            return Some(false);
        }
        for i in 0..NFASTBINS {
            if !mem.u64(a + OFF_FASTBINS + 8 * i)?.is_multiple_of(16) {
                return Some(false);
            }
        }
        for i in 1..NBINS {
            let bin = a + OFF_BINS + (i - 1) * 16 - 16;
            let (fd, bk) = (mem.u64(bin + 16)?, mem.u64(bin + 24)?);
            let empty = fd == bin && bk == bin;
            let linked = fd != bin
                && bk != bin
                && fd != 0
                && bk != 0
                && fd.is_multiple_of(16)
                && bk.is_multiple_of(16);
            if !empty && !linked {
                return Some(false);
            }
        }
        Some(true)
    };
    check().unwrap_or(false)
}

/// The libc symbol `main_arena` taken as it is: only that it reads as memory.
fn symbol_arena_readable(mem: &Mem, a: u64) -> bool {
    mem.u64(a + OFF_TOP).is_some() && mem.u64(a + OFF_NEXT).is_some()
}

/// The mmapped chunk holding `addr` in the anonymous mapping `[lo, hi)` (adjacent
/// anonymous mappings merge, so it is not the mapping's start): `(chunk, size field)`.
/// An mmapped chunk's header has `IS_MMAPPED` alone, its size and `prev_size` (the
/// offset from its mapping, nonzero after `memalign`) add up to whole pages, and that
/// mapping starts on a page. `addr` as a user pointer is tried first (its header just
/// below), then each page boundary below `addr` (a plain mmapped chunk starts on one),
/// nearest first, up to `MMAP_SCAN_PAGES`. A header found there may be the stale one
/// `memalign` left at its mapping's start: the chunk it made, up to `MEMALIGN_GAP`
/// further, is taken when it covers `addr`.
pub(super) fn find_mmapped(mem: &Mem, lo: u64, hi: u64, addr: u64) -> Option<(u64, u64)> {
    let header = |c: u64| -> Option<(u64, u64)> {
        let sf = mem.u64(c + 8)?;
        let size = sf & !SIZE_BITS;
        let prev = mem.u64(c)?;
        let base = c.checked_sub(prev)?;
        let ok = sf & SIZE_BITS == IS_MMAPPED
            && size >= PAGE / 2
            && base >= lo
            && base.is_multiple_of(PAGE)
            && (prev + size).is_multiple_of(PAGE)
            && c.checked_add(size).is_some_and(|e| e <= hi);
        ok.then_some((c, sf))
    };
    if addr.is_multiple_of(16) && addr >= lo + 16 {
        if let Some((c, sf)) = header(addr - 16) {
            return Some((c, sf));
        }
    }
    let mut p = addr & !(PAGE - 1);
    for _ in 0..MMAP_SCAN_PAGES {
        if p < lo {
            break;
        }
        if let Some((c, sf)) = header(p).filter(|_| mem.u64(p) == Some(0)) {
            // The nearest header below: it holds `addr`, or `addr` is in no chunk.
            let total = sf & !SIZE_BITS;
            if addr >= c + total {
                return None;
            }
            // `memalign` moved the chunk up its mapping and left this header stale: the
            // real one, nearest below `addr`, has `prev_size` back to here and the rest.
            let mut q = (addr & !15).min(p + MEMALIGN_GAP);
            while q > p {
                if let Some((c2, sf2)) = header(q) {
                    if q - p + (sf2 & !SIZE_BITS) == total && mem.u64(q) == Some(q - p) {
                        return Some((c2, sf2));
                    }
                }
                q -= 16;
            }
            return Some((c, sf));
        }
        p = p.checked_sub(PAGE)?;
    }
    None
}

/// `tc` (the user memory of a 0x290-byte chunk) reads as a `tcache_perthread_struct`:
/// every non-null entry is the user memory of a heap chunk of that bin's size. Counts
/// are not checked (a corrupted count is reported, not hidden). The number of non-empty
/// entries, or None.
fn tcache_entries_valid(mem: &Mem, tc: u64, in_heap: &dyn Fn(u64) -> bool) -> Option<u64> {
    let mut used = 0;
    for i in 0..TCACHE_BINS {
        let e = mem.u64(tc + 2 * TCACHE_BINS + 8 * i)?;
        if e == 0 {
            continue;
        }
        let size = mem.u64(e.checked_sub(8)?)? & !SIZE_BITS;
        if !e.is_multiple_of(16) || !in_heap(e - 16) || size != MINSIZE + 16 * i {
            return None;
        }
        used += 1;
    }
    Some(used)
}

/// A thread's `tcache` in its static TLS and its `thread_arena`.
/// - `thread_arena`: the word nearest `fs_base` (below it) equal to a known arena.
/// - `tcache`: of the words below `fs_base` that point at the user memory of a 0x290-byte
///   heap chunk whose entries are valid (`tcache_entries_valid`), the first chunk of a
///   heap (`is_first`: glibc allocates the struct first), then the nearest to the
///   `thread_arena` word (both are libc's TLS; an executable's or another library's
///   `__thread` pointer to a 0x290-byte object is elsewhere).
pub(super) fn thread_tcache_and_arena(
    mem: &Mem,
    fs_base: u64,
    in_heap: &dyn Fn(u64) -> bool,
    is_first: &dyn Fn(u64) -> bool,
    arenas: &[u64],
) -> (Option<u64>, Option<u64>) {
    let mut arena: Option<(u64, u64)> = None;
    let mut candidates = Vec::new();
    let lo = fs_base.saturating_sub(TLS_SCAN);
    let mut a = fs_base;
    while a > lo {
        a -= 8;
        let Some(v) = mem.u64(a) else { continue };
        if v == 0 {
            continue;
        }
        if arenas.contains(&v) {
            arena.get_or_insert((a, v));
            continue;
        }
        if v.is_multiple_of(16)
            && in_heap(v - 16)
            && mem.u64(v - 8).map(|s| s & !SIZE_BITS) == Some(TCACHE_CHUNK)
            && !candidates.iter().any(|&(_, c)| c == v)
            && tcache_entries_valid(mem, v, in_heap).is_some()
        {
            candidates.push((a, v));
        }
    }
    let near = |at: u64| arena.map_or(u64::MAX, |(w, _)| w.abs_diff(at));
    let tcache = candidates
        .iter()
        .min_by_key(|&&(at, v)| (!is_first(v - 16), near(at)))
        .map(|&(_, v)| v);
    (tcache, arena.map(|(_, v)| v))
}

/// glibc's (major, minor) of the libc at `path` in the target's mount namespace
/// (`/proc/<pid>/root`), read once per file: cached by device, inode, size and mtime.
fn libc_version(pid: i32, path: &str) -> Result<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, OnceLock};
    /// (device, inode, size, mtime) of a libc file.
    type FileId = (u64, u64, u64, i64);
    static CACHE: OnceLock<Mutex<HashMap<FileId, (u32, u32)>>> = OnceLock::new();
    let at = format!("/proc/{pid}/root{path}");
    let meta = std::fs::metadata(&at).with_context(|| format!("stat {path}"))?;
    let key = (meta.dev(), meta.ino(), meta.size(), meta.mtime());
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(*v);
    }
    // libc is a few MiB; a file far larger is not one.
    if meta.size() > 64 << 20 {
        bail!(
            "{path} is {} bytes: not a libc this tool reads",
            meta.size()
        );
    }
    let bytes = std::fs::read(&at).with_context(|| format!("read {path}"))?;
    let v = glibc_version_in(&bytes).ok_or_else(|| {
        anyhow!("{path} has no \"stable release version\" banner: not a glibc this tool knows")
    })?;
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 64 {
        map.clear();
    }
    map.insert(key, v);
    Ok(v)
}

/// The stretch of the main arena holding `top` when brk could not grow and glibc
/// mmapped it instead (`sysmalloc`'s fallback): in the anonymous mapping holding `top`,
/// from the lowest page whose chunks lead to `top` (the mapping may have merged with
/// others below it) to `top`'s end; `top` alone when no page does. A stretch mmapped
/// before this one (a second fallback) is not found.
fn main_stretch(mem: &Mem, anon: &[(u64, u64)], top: u64) -> Option<(u64, u64)> {
    let &(lo, hi) = anon.iter().find(|m| m.0 <= top && top < m.1)?;
    let end = top.checked_add(mem.u64(top + 8)? & !SIZE_BITS)?.min(hi);
    let mut p = lo;
    for _ in 0..MMAP_SCAN_PAGES {
        if p >= top {
            break;
        }
        let region = HeapRegion {
            start: p,
            end,
            first: p,
            arena: None,
            main: true,
        };
        if starts_run(mem, &region, Some(top), p) {
            return Some((p, end));
        }
        p += PAGE;
    }
    Some((top, end))
}

/// What the heap tools take from the target's mappings.
struct HeapMaps {
    /// libc's path, as mapped.
    libc: String,
    version: (u32, u32),
    /// `[heap]`.
    heap: (u64, u64),
    /// libc's writable data and the anonymous mapping right after it (.bss).
    data: Vec<(u64, u64)>,
    /// Anonymous writable mappings: where the main arena continues when brk cannot grow.
    anon: Vec<(u64, u64)>,
}

impl DebugSession {
    /// The mappings the heap tools read, with libc's version checked.
    fn heap_maps(&mut self) -> Result<HeapMaps> {
        let maps = self.maps().map_err(|e| self.escalate_gone(e))?;
        let libc = maps
            .iter()
            .find(|m| {
                let name = m.path.rsplit('/').next().unwrap_or("");
                name == "libc.so.6" || (name.starts_with("libc-2.") && name.ends_with(".so"))
            })
            .ok_or_else(|| {
                anyhow!(
                    "no glibc (libc.so.6) is mapped in the target: a static or non-glibc \
                     (musl, ...) binary. heap_chunk and heap_bins read the ptmalloc state of a \
                     dynamically linked glibc only"
                )
            })?
            .path
            .clone();
        let version = libc_version(self.require_pid()?.as_raw(), &libc)?;
        check_version(version)?;
        let heap = maps.iter().find(|m| m.path == "[heap]").ok_or_else(|| {
            anyhow!(
                "the target has no [heap] mapping yet: the main arena never grew (no malloc \
                 from the main thread so far)"
            )
        })?;
        // libc's writable data and the anonymous mapping right after it (.bss).
        let mut data = Vec::new();
        for (i, m) in maps.iter().enumerate() {
            if m.path == libc && m.perms.starts_with("rw") {
                data.push((m.start, m.end));
                if let Some(n) = maps
                    .get(i + 1)
                    .filter(|n| n.path.is_empty() && n.start == m.end)
                {
                    data.push((n.start, n.end));
                }
            }
        }
        let anon = maps
            .iter()
            .filter(|m| m.path.is_empty() && m.perms.starts_with("rw"))
            .map(|m| (m.start, m.end))
            .collect();
        Ok(HeapMaps {
            libc,
            version,
            heap: (heap.start, heap.end),
            data,
            anon,
        })
    }

    /// `main_arena` from libc's symbols, when they are loaded and it reads as memory: a
    /// file-local symbol, so only libc's debug file (libc6-dbg) names it (#846).
    fn main_arena_symbol(&mut self, mem: &Mem, libc: &str) -> Option<u64> {
        let module = libc.rsplit('/').next().unwrap_or(libc);
        self.resolver()
            .ok()
            .and_then(|r| {
                r.debug_local_data(module, "main_arena")
                    .or_else(|| r.resolve_str("main_arena").ok())
            })
            .filter(|&a| symbol_arena_readable(mem, a))
    }

    /// #846: `main_arena` of the active target from libc's symbols and from the scan,
    /// each on its own, so a test can hold the two to each other.
    #[cfg(test)]
    pub fn heap_main_arena_sources(&mut self) -> Result<(Option<u64>, Option<u64>)> {
        let via = self.mem_pid()?;
        let read = move |a: u64, buf: &mut [u8]| read_proc_mem(via, a, buf).is_ok();
        let mem = Mem::new(&read);
        let maps = self.heap_maps()?;
        let symbol = self.main_arena_symbol(&mem, &maps.libc);
        let scan = match scan_main_arena(&mem, &maps.data, maps.heap, &maps.anon) {
            ArenaScan::Found(a) => Some(a),
            _ => None,
        };
        Ok((symbol, scan))
    }

    /// The decoded heap context of the active, stopped target.
    fn heap_context<'m>(&mut self, mem: &'m Mem<'m>) -> Result<Heap<'m>> {
        let HeapMaps {
            libc,
            version,
            heap,
            data,
            anon,
        } = self.heap_maps()?;
        let mut candidates = Vec::new();
        let (main_arena, from) = match self.main_arena_symbol(mem, &libc) {
            Some(a) => (Some(a), "symbol"),
            None => match scan_main_arena(mem, &data, heap, &anon) {
                ArenaScan::Found(a) => (Some(a), "scan"),
                ArenaScan::Ambiguous(all) => {
                    candidates = all;
                    (None, "ambiguous")
                }
                ArenaScan::NotFound => (None, "not_found"),
            },
        };
        let mut arenas = Vec::new();
        if let Some(m) = main_arena {
            let mut a = m;
            for _ in 0..MAX_ARENAS {
                if arenas.contains(&a) {
                    break;
                }
                arenas.push(a);
                match mem.u64(a + OFF_NEXT) {
                    Some(n) if n != 0 => a = n,
                    _ => break,
                }
            }
        }
        let mut regions = vec![HeapRegion {
            start: heap.0,
            end: heap.1,
            first: heap.0,
            arena: main_arena,
            main: true,
        }];
        // brk could not grow: the main arena went on in a stretch it mmapped (#846).
        if let Some(m) = main_arena {
            if let Some((start, end)) = mem
                .u64(m + OFF_TOP)
                .filter(|&t| !regions[0].contains(t))
                .and_then(|t| main_stretch(mem, &anon, t))
            {
                regions.push(HeapRegion {
                    start,
                    end,
                    first: start,
                    arena: Some(m),
                    main: true,
                });
            }
        }
        for &a in arenas.iter().skip(1) {
            let base = a & !(HEAP_MAX_SIZE - 1);
            // Its heaps: the one holding the arena, and those before it (`prev`).
            let mut h = mem
                .u64(a + OFF_TOP)
                .map(|t| t & !(HEAP_MAX_SIZE - 1))
                .unwrap_or(base);
            for _ in 0..64 {
                let size = mem.u64(h + 16).unwrap_or(0);
                if size == 0 || size > HEAP_MAX_SIZE {
                    break;
                }
                let first = if h == base {
                    (a + ARENA_SIZE + 15) & !15
                } else {
                    // `heap_info` is as long as the gap before the arena in its own heap.
                    (h + (a - base) + 15) & !15
                };
                regions.push(HeapRegion {
                    start: h,
                    end: h + size,
                    first,
                    arena: Some(a),
                    main: false,
                });
                match mem.u64(h + 8) {
                    Some(p) if p != 0 && p != h => h = p,
                    _ => break,
                }
            }
        }
        let pid = self.require_pid()?.as_raw();
        let tids: Vec<i32> = read_task_threads(pid)
            .map_err(|e| self.escalate_gone(e))?
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        let mut threads = Vec::new();
        {
            let in_heap = |x: u64| regions.iter().any(|r| r.contains(x));
            let is_first = |c: u64| regions.iter().any(|r| r.first == c);
            for tid in tids {
                let fs = read_user_regs(Pid::from_raw(tid))
                    .map(|r| r.fs_base)
                    .unwrap_or(0);
                let (mut tc, arena) = if fs == 0 {
                    (None, None)
                } else {
                    thread_tcache_and_arena(mem, fs, &in_heap, &is_first, &arenas)
                };
                // The main thread's tcache is the first chunk of [heap].
                if tc.is_none()
                    && tid == pid
                    && mem.u64(heap.0 + 8).map(|s| s & !SIZE_BITS) == Some(TCACHE_CHUNK)
                    && tcache_entries_valid(mem, heap.0 + 16, &in_heap).is_some()
                {
                    tc = Some(heap.0 + 16);
                }
                threads.push((tid, tc, arena));
            }
        }
        Ok(Heap {
            mem,
            version,
            regions,
            main_arena,
            main_arena_from: from,
            main_arena_candidates: candidates,
            arenas,
            threads,
        })
    }

    fn heap_header(heap: &Heap) -> Value {
        let mut out = json!({
            "allocator": "glibc ptmalloc",
            "glibc": format!("{}.{}", heap.version.0, heap.version.1),
            "main_arena": heap.main_arena.map(hex),
            "main_arena_from": heap.main_arena_from,
        });
        if !heap.main_arena_candidates.is_empty() {
            out["main_arena_candidates"] = json!(heap
                .main_arena_candidates
                .iter()
                .map(|a| hex(*a))
                .collect::<Vec<_>>());
        }
        out
    }

    /// `heap_chunk {addr}`: the chunk holding `addr`, its header, state and bin.
    pub fn heap_chunk(&mut self, addr: u64) -> Result<Value> {
        let via = self.mem_pid()?;
        let read = move |a: u64, buf: &mut [u8]| read_proc_mem(via, a, buf).is_ok();
        let mem = Mem::new(&read);
        let heap = self.heap_context(&mem)?;
        let mut out = Self::heap_header(&heap);
        out["addr"] = hex(addr).into();
        let Some(region) = heap.region_of(addr).cloned() else {
            // An mmapped chunk: its own mapping, the chunk at its start.
            let maps = self.maps()?;
            if let Some((c, sf)) = maps
                .iter()
                .find(|m| m.start <= addr && addr < m.end && m.path.is_empty())
                .and_then(|m| find_mmapped(&mem, m.start, m.end, addr))
            {
                out["state"] = "mmapped".into();
                out["chunk"] = hex(c).into();
                out["user"] = hex(c + 16).into();
                out["size"] = hex(sf & !SIZE_BITS).into();
                out["flags"] = json!(flag_names(sf));
                out["offset_in_user"] = offset_in_user(addr, c).into();
                let prev = mem.u64(c).unwrap_or(0);
                if prev != 0 {
                    out["prev_size"] = hex(prev).into();
                    out["mapping_start"] = hex(c - prev).into();
                }
                out["note"] = "a chunk malloc mmapped on its own (above the mmap threshold): in use while mapped; free unmaps it".into();
                return Ok(out);
            }
            out["state"] = "not_heap".into();
            out["note"] = if heap.main_arena.is_none() {
                "the address is in no heap of a known arena and no mmapped chunk (main_arena was not found, so of the main arena only [heap] is known): see addr_info"
            } else {
                "the address is in no heap of a known arena and no mmapped chunk: see addr_info"
            }
            .into();
            return Ok(out);
        };
        out["heap"] = json!({
            "start": hex(region.start),
            "end": hex(region.end),
            "arena": region.arena.map(hex),
            "main": region.main,
        });
        let top = heap.top_of(region.arena);
        match walk_to(&mem, &region, top, addr) {
            Walk::Header => {
                out["state"] = "heap_metadata".into();
                out["note"] = "before the heap's first chunk: its heap_info and, in the arena's first heap, the malloc_state".into();
            }
            Walk::Fencepost { at, prev } => {
                out["state"] = "fencepost".into();
                out["chunk"] = hex(at).into();
                out["size_field"] = mem.u64(at + 8).map(hex).into();
                out["previous_chunk"] = prev.map(hex).into();
                out["note"] = "a fencepost: the 0x10 marker glibc writes where a run of the arena's chunks ends (its old top was cut there because the heap could not grow in place: the program's own sbrk, a brk that could not grow, a thread arena's new heap); not a chunk, not corruption".into();
            }
            Walk::Gap { start, next } => {
                out["state"] = "gap".into();
                out["gap_start"] = hex(start).into();
                out["gap_end"] = next.map(hex).into();
                out["note"] = if next.is_some() {
                    "between the fenceposts ending one run of the arena's chunks and its next run (gap_end): memory malloc never handed out, most likely the program's own sbrk"
                } else {
                    "past the fenceposts ending the arena's last run of chunks in this heap: memory malloc never handed out"
                }
                .into();
            }
            Walk::Corrupt {
                at,
                size_field,
                prev,
                why,
            } => {
                out["state"] = "corrupt".into();
                out["corrupt_at"] = hex(at).into();
                out["size_field"] = hex(size_field).into();
                out["why"] = why.into();
                out["previous_chunk"] = prev.map(hex).into();
                out["note"] = "the walk by size stops at the first bad header: the chunk before it (previous_chunk) most likely overflowed into it".into();
            }
            Walk::Found {
                chunk,
                size_field,
                prev,
                next,
                top: is_top,
            } => {
                let size = size_field & !SIZE_BITS;
                out["chunk"] = hex(chunk).into();
                out["user"] = hex(chunk + 16).into();
                out["size"] = hex(size).into();
                out["flags"] = json!(flag_names(size_field));
                out["offset_in_user"] = offset_in_user(addr, chunk).into();
                out["prev_chunk"] = prev.map(hex).into();
                if size_field & PREV_INUSE == 0 {
                    out["prev_size"] = mem.u64(chunk).map(hex).into();
                }
                if let Some((n, nsf)) = next {
                    out["next_chunk"] = json!({
                        "chunk": hex(n),
                        "size": hex(nsf & !SIZE_BITS),
                        "flags": flag_names(nsf),
                    });
                }
                let free = heap.free_index();
                if is_top {
                    out["state"] = "top".into();
                    out["note"] =
                        "the arena's top chunk (the wilderness): free space not yet carved".into();
                } else if let Some(f) = free.get(&chunk) {
                    out["state"] = "freed".into();
                    out["bin"] = f.bin.clone().into();
                    out["position"] = f.position.into();
                    if let Some(t) = f.thread {
                        out["thread"] = t.into();
                    }
                    if let Some(a) = f.arena {
                        out["arena"] = hex(a).into();
                    }
                    let fd = mem.u64(chunk + 16).unwrap_or(0);
                    if f.bin.starts_with("tcache") || f.bin.starts_with("fastbin") {
                        out["fd"] = hex(reveal(chunk + 16, fd)).into();
                        out["fd_stored"] = hex(fd).into();
                    } else {
                        out["fd"] = hex(fd).into();
                        out["bk"] = mem.u64(chunk + 24).map(hex).into();
                    }
                    let mut notes = Vec::new();
                    if f.bin.starts_with("tcache") {
                        notes.push("bytes +0x0..+0x7 of the user memory hold the safe-linked next pointer, +0x8..+0xf the tcache key (a freed-object marker that overwrites the first fields)".to_string());
                    }
                    if f.in_cycle {
                        notes.push("its list has a cycle: a double free".into());
                    }
                    if !notes.is_empty() {
                        out["note"] = notes.join("; ").into();
                    }
                } else {
                    let next_prev_inuse = next.map(|(_, nsf)| nsf & PREV_INUSE != 0);
                    match next_prev_inuse {
                        Some(false) => {
                            out["state"] = "freed".into();
                            out["bin"] = Value::Null;
                            out["note"] = "the next chunk's PREV_INUSE is clear, so this chunk is free, but it is on no bin list walked (main_arena not found, or a list is corrupt)".into();
                        }
                        _ => out["state"] = "in_use".into(),
                    }
                }
            }
        }
        Ok(out)
    }

    /// `heap_bins {thread?, max_chunks}`: every non-empty free list.
    pub fn heap_bins(&mut self, thread: Option<i32>, shown: usize) -> Result<Value> {
        let via = self.mem_pid()?;
        let read = move |a: u64, buf: &mut [u8]| read_proc_mem(via, a, buf).is_ok();
        let mem = Mem::new(&read);
        let heap = self.heap_context(&mem)?;
        if let Some(t) = thread {
            if !heap.threads.iter().any(|(tid, _, _)| *tid == t) {
                bail!(
                    "thread {t} is not a thread of the target; threads: {:?}",
                    heap.threads.iter().map(|t| t.0).collect::<Vec<_>>()
                );
            }
        }
        let mut out = Self::heap_header(&heap);
        let lists = heap.tcache_lists();
        let mut tcache = Vec::new();
        for &(tid, tc, arena) in &heap.threads {
            if thread.is_some_and(|t| t != tid) {
                continue;
            }
            let bins: Vec<Value> = lists
                .iter()
                .filter(|(_, s, ..)| Some(*s) == tc)
                .map(|(_, _, size, count, walk)| {
                    walk.json(&format!("tcache[0x{size:x}]"), Some(*count), shown)
                })
                .collect();
            tcache.push(json!({
                "tid": tid,
                "tcache": tc.map(|t| hex(t - 16)),
                "arena": arena.map(hex),
                "bins": bins,
            }));
        }
        out["tcache"] = tcache.into();
        let mut arenas = Vec::new();
        for &a in &heap.arenas {
            let fast: Vec<Value> = heap
                .fastbin_lists(a)
                .iter()
                .map(|(size, w)| w.json(&format!("fastbin[0x{size:x}]"), None, shown))
                .collect();
            let mut unsorted = Value::Null;
            let mut small = Vec::new();
            let mut large = Vec::new();
            for (i, w) in heap.normal_bins(a) {
                let v = w.json(&bin_name(i), None, shown);
                match i {
                    1 => unsorted = v,
                    2..=63 => small.push(v),
                    _ => large.push(v),
                }
            }
            arenas.push(json!({
                "arena": hex(a),
                "main": Some(a) == heap.main_arena,
                "top": heap.top_of(Some(a)).map(hex),
                "fastbins": fast,
                "unsorted": unsorted,
                "smallbins": small,
                "largebins": large,
            }));
        }
        out["arenas"] = arenas.into();
        if heap.main_arena_from == "ambiguous" {
            out["note"] = "main_arena is ambiguous (no libc symbols, and more than one malloc_state in libc's data passed every check: main_arena_candidates): none is guessed, only the tcaches are listed".into();
        } else if heap.main_arena.is_none() {
            out["note"] = "main_arena was not found: no malloc_state in libc's data has a top chunk running to brk (the end of [heap]) or to the end of a stretch malloc mmapped, a closed arena list and consistent bins, and libc's symbols (libc6-dbg) are not loaded to name it: only the tcaches are listed".into();
        }
        Ok(out)
    }
}

fn offset_in_user(addr: u64, chunk: u64) -> String {
    let user = chunk + 16;
    if addr >= user {
        format!("+0x{:x}", addr - user)
    } else {
        format!("header -0x{:x}", user - addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Sparse little-endian memory of 8-byte words.
    struct Fake(BTreeMap<u64, u8>);

    impl Fake {
        fn put(&mut self, a: u64, v: u64) {
            for (i, b) in v.to_le_bytes().iter().enumerate() {
                self.0.insert(a + i as u64, *b);
            }
        }
        fn reader(&self) -> impl Fn(u64, &mut [u8]) -> bool + '_ {
            move |a, buf| {
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = self.0.get(&(a + i as u64)).copied().unwrap_or(0);
                }
                true
            }
        }
    }

    const H: u64 = 0x5555_0000;

    fn region() -> HeapRegion {
        HeapRegion {
            start: H,
            end: H + 0x1000,
            first: H,
            arena: None,
            main: true,
        }
    }

    #[test]
    fn version_banner_and_range() {
        let banner =
            b"xxGNU C Library (Debian GLIBC 2.36-9+deb12u4) stable release version 2.36.\n";
        assert_eq!(glibc_version_in(banner), Some((2, 36)));
        assert!(check_version((2, 36)).is_ok());
        let err = check_version((2, 28)).unwrap_err().to_string();
        assert!(err.contains("2.28 is not supported"), "{err}");
        assert!(check_version((2, 43)).is_err());
        assert_eq!(glibc_version_in(b"no banner"), None);
    }

    fn walk(m: &Fake, top: Option<u64>, addr: u64) -> Walk {
        let r = m.reader();
        let mem = Mem::new(&r);
        walk_to(&mem, &region(), top, addr)
    }

    fn single(m: &Fake, first: u64) -> ListWalk {
        let r = m.reader();
        let mem = Mem::new(&r);
        let heap = Heap {
            mem: &mem,
            version: (2, 36),
            regions: vec![region()],
            main_arena: None,
            main_arena_from: "test",
            main_arena_candidates: vec![],
            arenas: vec![],
            threads: vec![],
        };
        heap.walk_single(first, 16, 100)
    }

    #[test]
    fn walk_finds_chunks_and_stops_at_a_corrupt_size() {
        let mut m = Fake(BTreeMap::new());
        m.put(H + 8, 0x291); // tcache struct
        m.put(H + 0x290 + 8, 0x21); // A
        m.put(H + 0x2b0 + 8, 0x31); // B
        m.put(H + 0x2e0 + 8, 0xd21); // top
        match walk(&m, Some(H + 0x2e0), H + 0x2b0 + 0x18) {
            Walk::Found {
                chunk, prev, next, ..
            } => {
                assert_eq!(chunk, H + 0x2b0);
                assert_eq!(prev, Some(H + 0x290));
                assert_eq!(next.map(|n| n.0), Some(H + 0x2e0));
            }
            other => panic!("{other:?}"),
        }
        // A overflows into B's size.
        m.put(H + 0x2b0 + 8, 0x4141_4141_4141_4141);
        match walk(&m, Some(H + 0x2e0), H + 0x2b0 + 0x18) {
            Walk::Corrupt { at, prev, .. } => {
                assert_eq!(at, H + 0x2b0);
                assert_eq!(prev, Some(H + 0x290));
            }
            other => panic!("{other:?}"),
        }
        // Misaligned sizes are refused, never followed.
        m.put(H + 0x2b0 + 8, 0x38);
        assert!(matches!(walk(&m, None, H + 0x2c0), Walk::Corrupt { .. }));
    }

    #[test]
    fn safe_linked_double_free_is_a_cycle() {
        let mut m = Fake(BTreeMap::new());
        let a = H + 0x2a0; // user pointer of a chunk
        let b = H + 0x2d0;
        m.put(a - 8, 0x31);
        m.put(b - 8, 0x31);
        // a -> b -> a (a freed twice).
        m.put(a, (a >> 12) ^ b);
        m.put(b, (b >> 12) ^ a);
        let w = single(&m, a);
        assert_eq!(w.chunks, vec![a - 16, b - 16]);
        assert_eq!(w.cycle_at, Some(a - 16));
        // A link out of the heap is corrupt, not followed.
        m.put(b, (b >> 12) ^ 0x4141_4141_4140);
        let w = single(&m, a);
        assert!(w.corrupt.is_some(), "{w:?}");
        assert_eq!(w.chunks.len(), 2);
    }

    /// A main arena at `a` over the heap `[H, H + 0x10000)`: every bin empty, `top` the
    /// last 0x1000 bytes, one 0x80 fastbin chunk, the binmap in use.
    fn arena_at(m: &mut Fake, a: u64) {
        for i in 1..NBINS {
            let bin = a + OFF_BINS + (i - 1) * 16 - 16;
            m.put(bin + 16, bin);
            m.put(bin + 24, bin);
        }
        m.put(a + OFF_FASTBINS + 8 * 6, H + 0x5000);
        m.put(H + 0x5000 + 8, 0x81);
        m.put(a + OFF_TOP, H + 0xf000);
        m.put(H + 0xf000 + 8, 0x1001);
        m.put(a + 2144, 1 << 40); // binmap
        m.put(a + OFF_NEXT, a);
        m.put(a + OFF_SYSTEM_MEM, 0x10000);
    }

    // #836: an empty bin points at itself, so the bins of a malloc_state read 0x20 bytes
    // early look as good; its `top` (a fastbin chunk) does not run to brk.
    #[test]
    fn scan_takes_the_arena_not_a_shifted_copy() {
        let mut m = Fake(BTreeMap::new());
        let a = 0x7000_1060;
        arena_at(&mut m, a);
        let r = m.reader();
        let mem = Mem::new(&r);
        let data = [(0x7000_0000, 0x7000_4000)];
        assert_eq!(
            scan_main_arena(&mem, &data, (H, H + 0x10000), &[]),
            ArenaScan::Found(a)
        );
        // Most bins in use is no reason to refuse it.
        let mut m2 = Fake(BTreeMap::new());
        arena_at(&mut m2, a);
        for i in 2..100 {
            let bin = a + OFF_BINS + (i - 1) * 16 - 16;
            m2.put(bin + 16, H + 0x100 * i);
            m2.put(bin + 24, H + 0x100 * i);
        }
        let r2 = m2.reader();
        let mem2 = Mem::new(&r2);
        assert_eq!(
            scan_main_arena(&mem2, &data, (H, H + 0x10000), &[]),
            ArenaScan::Found(a)
        );
        // Two that pass every check: neither is taken.
        let mut m3 = Fake(BTreeMap::new());
        arena_at(&mut m3, a);
        arena_at(&mut m3, a + 0x1000);
        let r3 = m3.reader();
        let mem3 = Mem::new(&r3);
        assert_eq!(
            scan_main_arena(&mem3, &data, (H, H + 0x10000), &[]),
            ArenaScan::Ambiguous(vec![a, a + 0x1000])
        );
    }

    // #846: when brk could not grow, glibc mmaps a stretch for the main arena and moves
    // top there: the arena is still found, and the stretch starts at its first chunk
    // even when its mapping merged with others below.
    #[test]
    fn main_arena_with_top_in_an_mmapped_stretch() {
        let mut m = Fake(BTreeMap::new());
        let a = 0x7000_1060;
        let l = 0x7f00_0000;
        arena_at(&mut m, a);
        m.put(l + 8, 0x1001);
        m.put(l + 0x1000 + 8, 0x2001);
        m.put(a + OFF_TOP, l + 0x3000);
        m.put(l + 0x3000 + 8, 0xf_d001);
        m.put(a + OFF_SYSTEM_MEM, 0x11_0000);
        let data = [(0x7000_0000, 0x7000_4000)];
        let anon = [(l - 0x4000, l + 0x10_0000)];
        {
            let r = m.reader();
            let mem = Mem::new(&r);
            assert_eq!(
                scan_main_arena(&mem, &data, (H, H + 0x10000), &anon),
                ArenaScan::Found(a)
            );
            assert_eq!(
                main_stretch(&mem, &anon, l + 0x3000),
                Some((l, l + 0x10_0000))
            );
        }
        // A top that runs to no page boundary is no stretch's.
        m.put(l + 0x3000 + 8, 0xf_c801);
        let r = m.reader();
        let mem = Mem::new(&r);
        assert_eq!(
            scan_main_arena(&mem, &data, (H, H + 0x10000), &anon),
            ArenaScan::NotFound
        );
    }

    // #846: the program's own sbrk between mallocs: glibc cuts the old top with two
    // fenceposts and starts a new run past the foreign memory. A thread arena's old heap
    // ends with a fencepost and a 0-size header. Neither is corrupt.
    #[test]
    fn walk_steps_over_fenceposts_and_foreign_memory() {
        let mut m = Fake(BTreeMap::new());
        m.put(H + 8, 0x291);
        m.put(H + 0x290 + 8, 0x101); // the old top, freed
        m.put(H + 0x390 + 8, 0x10); // PREV_INUSE cleared: the old top is free
        m.put(H + 0x3a0 + 8, 0x11);
        for w in (H + 0x3b0..H + 0x600).step_by(8) {
            m.put(w, 0x5a5a_5a5a_5a5a_5a5a); // someone else's sbrk
        }
        m.put(H + 0x600 + 8, 0x41);
        m.put(H + 0x640 + 8, 0x9c1); // top
        let top = Some(H + 0x640);
        match walk(&m, top, H + 0x610) {
            Walk::Found { chunk, prev, .. } => assert_eq!((chunk, prev), (H + 0x600, None)),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            walk(&m, top, H + 0x700),
            Walk::Found { top: true, .. }
        ));
        match walk(&m, top, H + 0x3a8) {
            Walk::Fencepost { at, prev } => assert_eq!((at, prev), (H + 0x3a0, Some(H + 0x290))),
            other => panic!("{other:?}"),
        }
        match walk(&m, top, H + 0x400) {
            Walk::Gap { start, next } => assert_eq!((start, next), (H + 0x3b0, Some(H + 0x600))),
            other => panic!("{other:?}"),
        }
        let mut t = Fake(BTreeMap::new());
        t.put(H + 8, 0x291);
        t.put(H + 0x290 + 8, 0xd51);
        t.put(H + 0xfe0 + 8, 0x11);
        t.put(H + 0xff0 + 8, 0x1);
        assert!(
            matches!(walk(&t, None, H + 0x300), Walk::Found { chunk, .. } if chunk == H + 0x290)
        );
        assert!(matches!(walk(&t, None, H + 0xff8), Walk::Fencepost { at, .. } if at == H + 0xff0));
    }

    // #836: the cache holds CACHE_PAGES pages however many are read.
    #[test]
    fn the_page_cache_is_bounded() {
        let reads = std::cell::Cell::new(0u64);
        let r = |a: u64, buf: &mut [u8]| {
            reads.set(reads.get() + 1);
            for (i, b) in buf.iter_mut().enumerate() {
                *b = ((a + i as u64) >> 12) as u8;
            }
            true
        };
        let mem = Mem::new(&r);
        for page in 0..10_000u64 {
            assert_eq!(mem.u64(page * PAGE + 8).map(|v| v as u8), Some(page as u8));
        }
        assert!(mem.cached_pages() <= CACHE_PAGES, "{}", mem.cached_pages());
        // A page read again while cached is not read from the target again.
        let before = reads.get();
        mem.u64(9_999 * PAGE + 16);
        assert_eq!(reads.get(), before);
    }

    // #836: adjacent mmapped chunks share one merged mapping; a memalign'ed one leaves a
    // stale header at its mapping's start.
    #[test]
    fn mmapped_chunks_are_found_by_their_own_headers() {
        let mut m = Fake(BTreeMap::new());
        let lo = 0x7f00_0000_0000u64;
        m.put(lo + 8, 0x31002); // chunk 1: 0x31000
        m.put(lo + 0x31000 + 8, 0x4a002); // chunk 2: 0x4a000
                                          // memalign: mapping at 0x7b000 of 0x58000, chunk at +0xff0.
        let base = lo + 0x7b000;
        m.put(base + 8, 0x58002);
        m.put(base + 0xff0, 0xff0);
        m.put(base + 0xff0 + 8, 0x57012);
        let r = m.reader();
        let mem = Mem::new(&r);
        let hi = lo + 0xd3000;
        let at = |a| find_mmapped(&mem, lo, hi, a).map(|(c, sf)| (c, sf & !SIZE_BITS));
        assert_eq!(at(lo + 0x40000), Some((lo + 0x31000, 0x4a000)));
        assert_eq!(at(lo + 0x31010), Some((lo + 0x31000, 0x4a000)));
        assert_eq!(at(lo + 0x100), Some((lo, 0x31000)));
        assert_eq!(at(base + 0x1000), Some((base + 0xff0, 0x57010)));
        assert_eq!(at(base + 0x20000), Some((base + 0xff0, 0x57010)));
    }

    // #836: an executable's `__thread` pointer to a zeroed 0x290-byte object is not the
    // tcache; libc's, past 16 KiB of executable TLS, is.
    #[test]
    fn tcache_is_the_valid_first_chunk_not_an_executable_tls_pointer() {
        let mut m = Fake(BTreeMap::new());
        let fs = 0x7fff_0010_0000u64;
        let arena = 0x7fff_f7fb_0c60u64;
        m.put(H + 8, 0x291); // the tcache struct, first chunk
        m.put(H + 0x290 + 8, 0x21);
        m.put(H + 0x10 + 2 * TCACHE_BINS, H + 0x2a0); // entries[0]: the 0x20 chunk
        m.put(H + 0x2000 + 8, 0x291); // the executable's object
        m.put(fs - 8, H + 0x2010);
        m.put(fs - 0x4010, arena);
        m.put(fs - 0x4020, H + 0x10);
        let in_heap = |a: u64| (H..H + 0x10000).contains(&a);
        let is_first = |c: u64| c == H;
        {
            let r = m.reader();
            let mem = Mem::new(&r);
            assert_eq!(
                thread_tcache_and_arena(&mem, fs, &in_heap, &is_first, &[arena]),
                (Some(H + 0x10), Some(arena))
            );
        }
        // An entry of the wrong size class: not a tcache.
        m.put(H + 0x290 + 8, 0x31);
        let r = m.reader();
        let mem = Mem::new(&r);
        assert_eq!(tcache_entries_valid(&mem, H + 0x10, &in_heap), None);
    }
}
