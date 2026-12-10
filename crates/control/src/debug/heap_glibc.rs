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
//!   a scan of libc's writable data for the one `malloc_state` whose `top` lies in
//!   `[heap]`, whose arena list closes, and whose empty bins point at themselves.
//!   Other arenas follow `next`; their heaps are the 64 MiB-aligned `heap_info` blocks.
//! - A thread's tcache is its `tcache` TLS variable: the word of its static TLS (below
//!   `fs_base`) that points at a `tcache_perthread_struct` chunk (0x290 bytes) of a
//!   heap. Its arena is the word there that names a known arena (`thread_arena`).
//! - Chunks are found by walking a heap from its first chunk by size, every size checked
//!   (alignment, minimum, inside the heap): the first bad header ends the walk as
//!   `corrupt`, with the last good chunk before it (an overflow's usual source).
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
/// Bytes of a thread's static TLS (below `fs_base`) searched for `tcache`.
const TLS_SCAN: u64 = 0x2000;

/// Target memory, read through a page cache (a heap walk reads one word per chunk).
pub(super) struct Mem<'a> {
    read: &'a dyn Fn(u64, &mut [u8]) -> bool,
    pages: RefCell<HashMap<u64, Option<Vec<u8>>>>,
}

const PAGE: u64 = 0x1000;

impl<'a> Mem<'a> {
    pub(super) fn new(read: &'a dyn Fn(u64, &mut [u8]) -> bool) -> Self {
        Self {
            read,
            pages: RefCell::new(HashMap::new()),
        }
    }

    fn byte_page(&self, page: u64) -> Option<Vec<u8>> {
        let mut pages = self.pages.borrow_mut();
        pages
            .entry(page)
            .or_insert_with(|| {
                let mut buf = vec![0u8; PAGE as usize];
                (self.read)(page, &mut buf).then_some(buf)
            })
            .clone()
    }

    fn bytes(&self, addr: u64, out: &mut [u8]) -> Option<()> {
        let mut done = 0usize;
        while done < out.len() {
            let a = addr.checked_add(done as u64)?;
            let page = a & !(PAGE - 1);
            let off = (a - page) as usize;
            let buf = self.byte_page(page)?;
            let n = (PAGE as usize - off).min(out.len() - done);
            out[done..done + n].copy_from_slice(&buf[off..off + n]);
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
        let bad = if size < MINSIZE {
            Some("size below the 0x20 minimum")
        } else if !size.is_multiple_of(16) {
            Some("size not a multiple of 16")
        } else if c.checked_add(size).is_none_or(|e| e > region.end) {
            Some("size runs past the end of the heap")
        } else if sf & IS_MMAPPED != 0 {
            Some("IS_MMAPPED set on a chunk inside a heap")
        } else {
            None
        };
        if let Some(why) = bad {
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

/// `main_arena` in libc's writable data: the `malloc_state` whose `top` is in
/// `heap`, whose `next` list closes within known arenas, whose `system_mem` is sane,
/// and whose empty bins point at themselves.
pub(super) fn scan_main_arena(mem: &Mem, data: &[(u64, u64)], heap: (u64, u64)) -> Option<u64> {
    for &(start, end) in data {
        let mut a = start;
        while a + ARENA_SIZE <= end {
            if looks_like_main_arena(mem, a, heap) {
                return Some(a);
            }
            a += 8;
        }
    }
    None
}

fn looks_like_main_arena(mem: &Mem, a: u64, heap: (u64, u64)) -> bool {
    let Some(top) = mem.u64(a + OFF_TOP) else {
        return false;
    };
    if top < heap.0 || top >= heap.1 || !top.is_multiple_of(16) {
        return false;
    }
    let Some(sys) = mem.u64(a + OFF_SYSTEM_MEM) else {
        return false;
    };
    if sys == 0 || sys > heap.1 - heap.0 + (1 << 20) {
        return false;
    }
    let Some(next) = mem.u64(a + OFF_NEXT) else {
        return false;
    };
    if next == 0 {
        return false;
    }
    // Every bin either empty (fd == bk == itself) or pointing into a heap-ish address.
    let mut empty = 0;
    for i in 1..NBINS {
        let bin = a + OFF_BINS + (i - 1) * 16 - 16;
        let (Some(fd), Some(bk)) = (mem.u64(bin + 16), mem.u64(bin + 24)) else {
            return false;
        };
        if fd == bin && bk == bin {
            empty += 1;
        } else if fd == bin || bk == bin || !fd.is_multiple_of(16) || !bk.is_multiple_of(16) {
            return false;
        }
    }
    empty >= 64
}

/// A thread's `tcache` in its static TLS: the word below `fs_base` that points at the
/// user memory of a 0x290-byte chunk of a heap. And its `thread_arena`: the word there
/// equal to a known arena.
pub(super) fn thread_tcache_and_arena(
    mem: &Mem,
    fs_base: u64,
    in_heap: &dyn Fn(u64) -> bool,
    arenas: &[u64],
) -> (Option<u64>, Option<u64>) {
    let mut tcache = None;
    let mut arena = None;
    let lo = fs_base.saturating_sub(TLS_SCAN);
    let mut a = fs_base;
    while a > lo && (tcache.is_none() || arena.is_none()) {
        a -= 8;
        let Some(v) = mem.u64(a) else { continue };
        if v == 0 {
            continue;
        }
        if arena.is_none() && arenas.contains(&v) {
            arena = Some(v);
            continue;
        }
        if tcache.is_none()
            && v.is_multiple_of(16)
            && in_heap(v - 16)
            && mem.u64(v - 8).map(|s| s & !SIZE_BITS) == Some(TCACHE_CHUNK)
        {
            tcache = Some(v);
        }
    }
    (tcache, arena)
}

impl DebugSession {
    /// The decoded heap context of the active, stopped target.
    fn heap_context<'m>(&mut self, mem: &'m Mem<'m>) -> Result<Heap<'m>> {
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
        let bytes = std::fs::read(&libc).with_context(|| format!("read {libc}"))?;
        let version = glibc_version_in(&bytes).ok_or_else(|| {
            anyhow!("{libc} has no \"stable release version\" banner: not a glibc this tool knows")
        })?;
        check_version(version)?;
        let heap = maps.iter().find(|m| m.path == "[heap]").ok_or_else(|| {
            anyhow!(
                "the target has no [heap] mapping yet: the main arena never grew (no malloc \
                 from the main thread so far)"
            )
        })?;
        let heap_range = (heap.start, heap.end);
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
        let (main_arena, from) = match self
            .resolver()
            .ok()
            .and_then(|r| r.resolve_str("main_arena").ok())
            .filter(|&a| looks_like_main_arena(mem, a, heap_range))
        {
            Some(a) => (Some(a), "symbol"),
            None => match scan_main_arena(mem, &data, heap_range) {
                Some(a) => (Some(a), "scan"),
                None => (None, "not_found"),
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
            start: heap.start,
            end: heap.end,
            first: heap.start,
            arena: main_arena,
            main: true,
        }];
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
            for tid in tids {
                let fs = read_user_regs(Pid::from_raw(tid))
                    .map(|r| r.fs_base)
                    .unwrap_or(0);
                let (mut tc, arena) = if fs == 0 {
                    (None, None)
                } else {
                    thread_tcache_and_arena(mem, fs, &in_heap, &arenas)
                };
                // The main thread's tcache is the first chunk of [heap].
                if tc.is_none()
                    && tid == pid
                    && mem.u64(heap.start + 8).map(|s| s & !SIZE_BITS) == Some(TCACHE_CHUNK)
                {
                    tc = Some(heap.start + 16);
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
            arenas,
            threads,
        })
    }

    fn heap_header(heap: &Heap) -> Value {
        json!({
            "allocator": "glibc ptmalloc",
            "glibc": format!("{}.{}", heap.version.0, heap.version.1),
            "main_arena": heap.main_arena.map(hex),
            "main_arena_from": heap.main_arena_from,
        })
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
            if let Some(m) = maps
                .iter()
                .find(|m| m.start <= addr && addr < m.end && m.path.is_empty())
            {
                if let Some(sf) = mem.u64(m.start + 8).filter(|sf| sf & IS_MMAPPED != 0) {
                    let size = sf & !SIZE_BITS;
                    if size >= PAGE && size <= m.end - m.start + PAGE {
                        out["state"] = "mmapped".into();
                        out["chunk"] = hex(m.start).into();
                        out["user"] = hex(m.start + 16).into();
                        out["size"] = hex(size).into();
                        out["flags"] = json!(flag_names(sf));
                        out["offset_in_user"] = offset_in_user(addr, m.start).into();
                        out["note"] = "a chunk malloc mmapped on its own (above the mmap threshold): in use while mapped; free unmaps it".into();
                        return Ok(out);
                    }
                }
            }
            out["state"] = "not_heap".into();
            out["note"] =
                "the address is in no heap of a known arena and no mmapped chunk: see addr_info"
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
        if heap.main_arena.is_none() {
            out["note"] = "main_arena was not found (no libc symbols and no malloc_state in libc's data matched): only the tcaches are listed".into();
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
}
