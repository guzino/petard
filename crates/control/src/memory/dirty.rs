// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pages a target wrote, from the kernel's soft-dirty bits (#502).
//!
//! Writing `4` to `/proc/<pid>/clear_refs` clears the soft-dirty bit of every page of
//! the process; a later write to a page sets it again (bit 55 of the page's
//! `/proc/<pid>/pagemap` entry). Two ways to read the bits:
//! - `PAGEMAP_SCAN` (Linux 6.7+): one ioctl on the pagemap file returns the soft-dirty
//!   page ranges, at most [`SCAN_VEC`] ranges per call.
//! - the pagemap fallback: 8-byte entries read [`PM_ENTRIES`] at a time through one fixed
//!   buffer, bit 55 tested per page.
//!
//! Whether soft-dirty works at all, and whether `PAGEMAP_SCAN` does, is probed once on a
//! page of this process ([`support`]).
//!
//! Petard's own writes into the target (`/proc/<pid>/mem`, `process_vm_writev`,
//! `PTRACE_POKEDATA`) set soft-dirty too. While a target is armed, every Petard write
//! goes through [`before_petard_write`], which keeps the page's bytes from before
//! Petard's first write to it and which bytes Petard wrote, so a page only Petard wrote
//! can be told from one the program wrote as well. Before that first write it reads the
//! page's soft-dirty bit (#841): already set, the program wrote the page since the arm,
//! and the page is never Petard's alone. It also keeps the bytes Petard last wrote, so a
//! program write onto those same bytes afterwards (`x += 1` over Petard's value) keeps
//! the page too. Before each later Petard write to a page it already recorded, the page
//! is read again: a program write in between shows as a byte that differs from what the
//! record expects, and the page is never Petard's alone, even once Petard's new write
//! covers that byte. Two program writes are invisible to Petard (#861): a write of the
//! very value already there, and a write of a new value that the program restores to the
//! original before Petard's next write to that page (or before the report). Soft-dirty
//! cannot tell either from a page only Petard wrote: Petard's write already set the bit,
//! and a compare finds the bytes it expects.
//!
//! A write through a `vfork` child, which shares the armed parent's address space, is
//! recorded against the parent. A forked child's writes to `MAP_SHARED` pages set the
//! child's soft-dirty bits, not the parent's, so they are not reported for the parent.
//!
//! The kernel marks a whole mapping soft-dirty (`VM_SOFTDIRTY`, `sd` in the smaps
//! `VmFlags`) when it is created or grown after the clear (a new `mmap`, a thread stack,
//! `brk` growth), and pagemap then reports every page of it, untouched holes included.
//! [`vma_info`] reads those flags, and [`present_dirty_ranges`] keeps only the pages that
//! are present or swapped, for the caller to tell written pages from new ones.
//!
//! Petard's int3 bytes go through [`before_petard_write`] too, and so does any Petard
//! write into a mapping without write permission (`PTRACE_POKEDATA` and
//! `/proc/<pid>/mem` force it). Such a page is recorded on Petard's first write like any
//! other: its soft-dirty bit is set by that write, and the program can make the mapping
//! writable later (a W^X JIT flipping RX to RW, `mprotect` of `.rodata` or RELRO), when
//! the page is reported and must still say Petard wrote it (#869). What is skipped is
//! the re-read before each later write (#861): while the mapping was not writable at
//! Petard's previous write and is not writable now, as with the int3 of a breakpoint on
//! every hit, the program had no way to write it in between short of flipping it
//! writable and back between two Petard writes, which is not looked for. The mapping's
//! permissions come from `PROCMAP_QUERY` (Linux 6.11+); before that kernel nothing is
//! skipped, since a full maps read costs more than the re-read.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

pub const PAGE: u64 = 4096;
const SOFT_DIRTY: u64 = 1 << 55;
/// Pagemap: the page is present in RAM / swapped out.
const PRESENT: u64 = 1 << 63;
const SWAPPED: u64 = 1 << 62;
/// Pagemap entries read per `pread` in the fallback (32 KiB).
pub const PM_ENTRIES: usize = 4096;
/// Ranges returned per `PAGEMAP_SCAN` call.
pub const SCAN_VEC: usize = 256;
/// Pages whose pre-write bytes are kept per armed target.
const PETARD_PAGES: usize = 1024;

/// `PAGE_IS_SOFT_DIRTY` of `PAGEMAP_SCAN`.
const PAGE_IS_SOFT_DIRTY: u64 = 1 << 7;

#[repr(C)]
#[derive(Default)]
struct PmScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}

/// `_IOWR('f', 16, struct pm_scan_arg)`.
const PAGEMAP_SCAN: u64 =
    (3 << 30) | ((std::mem::size_of::<PmScanArg>() as u64) << 16) | ((b'f' as u64) << 8) | 16;

/// `struct procmap_query` of the `PROCMAP_QUERY` ioctl on `/proc/<pid>/maps` (Linux 6.11+).
#[repr(C)]
#[derive(Default)]
struct ProcmapQuery {
    size: u64,
    query_flags: u64,
    query_addr: u64,
    vma_start: u64,
    vma_end: u64,
    vma_flags: u64,
    vma_page_size: u64,
    vma_offset: u64,
    inode: u64,
    dev_major: u32,
    dev_minor: u32,
    vma_name_size: u32,
    build_id_size: u32,
    vma_name_addr: u64,
    build_id_addr: u64,
}

/// `_IOWR('f', 17, struct procmap_query)`.
const PROCMAP_QUERY: u64 =
    (3 << 30) | ((std::mem::size_of::<ProcmapQuery>() as u64) << 16) | ((b'f' as u64) << 8) | 17;
/// `PROCMAP_QUERY_VMA_READABLE`.
pub const PROCMAP_VMA_READABLE: u64 = 0x1;
/// `PROCMAP_QUERY_VMA_WRITABLE`.
pub const PROCMAP_VMA_WRITABLE: u64 = 0x2;

/// `PROCMAP_QUERY` answered `ENOTTY` (before Linux 6.11): not asked again.
static NO_PROCMAP_QUERY: AtomicBool = AtomicBool::new(false);

/// Whether the mapping holding `addr` in `pid` is writable (#861), from `PROCMAP_QUERY`.
/// `None` when it cannot be told: no mapping there, unreadable maps, or a kernel without
/// the ioctl (the caller then assumes the page may be written).
fn writable_at(pid: i32, addr: u64) -> Option<bool> {
    let (_, flags) = vma_at(pid, addr).ok()??;
    Some(flags & PROCMAP_VMA_WRITABLE != 0)
}

/// The mapping of `pid` (a process or one of its threads) holding `addr`, from
/// `PROCMAP_QUERY`: `Ok(Some((end, flags)))` (`PROCMAP_VMA_*` flags), `Ok(None)` when no
/// mapping holds it, `Err(())` when it cannot be asked (a kernel without the ioctl, before
/// Linux 6.11, or unreadable maps).
pub fn vma_at(pid: i32, addr: u64) -> Result<Option<(u64, u64)>, ()> {
    if NO_PROCMAP_QUERY.load(Ordering::Relaxed) {
        return Err(());
    }
    let f = File::open(format!("/proc/{pid}/maps")).map_err(|_| ())?;
    let mut q = ProcmapQuery {
        size: std::mem::size_of::<ProcmapQuery>() as u64,
        query_addr: addr,
        ..ProcmapQuery::default()
    };
    // SAFETY: PROCMAP_QUERY reads and fills `q`, sized by `q.size`; the name and build-id
    // buffers are not asked for (sizes 0).
    let n = unsafe { libc::ioctl(f.as_raw_fd(), PROCMAP_QUERY as _, &mut q) };
    if n == 0 {
        return Ok(Some((q.vma_end, q.vma_flags)));
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOENT) => Ok(None),
        Some(libc::ENOTTY | libc::EINVAL) => {
            NO_PROCMAP_QUERY.store(true, Ordering::Relaxed);
            Err(())
        }
        _ => Err(()),
    }
}

/// How the soft-dirty bits are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Scan,
    Pagemap,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Method::Scan => "pagemap_scan",
            Method::Pagemap => "pagemap",
        }
    }
}

/// What the kernel offers, probed once.
#[derive(Debug, Clone)]
pub struct Support {
    /// `Err(reason)` when soft-dirty bits cannot be used.
    pub soft_dirty: Result<(), String>,
    /// `PAGEMAP_SCAN` works; else why not (`ENOTTY` before Linux 6.7).
    pub scan: Result<(), String>,
}

impl Support {
    /// The method `auto` picks.
    pub fn best(&self) -> Method {
        if self.scan.is_ok() {
            Method::Scan
        } else {
            Method::Pagemap
        }
    }
}

/// Probe soft-dirty and `PAGEMAP_SCAN` once, on a page of this process.
pub fn support() -> &'static Support {
    static SUPPORT: OnceLock<Support> = OnceLock::new();
    SUPPORT.get_or_init(probe)
}

fn probe() -> Support {
    let pid = std::process::id() as i32;
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if page == libc::MAP_FAILED {
        let e = io::Error::last_os_error();
        return Support {
            soft_dirty: Err(format!("probe mmap: {e}")),
            scan: Err("not probed".into()),
        };
    }
    let addr = page as u64;
    let write = |v: u8| unsafe { std::ptr::write_volatile(page as *mut u8, v) };
    let bit = || -> io::Result<bool> {
        let f = File::open("/proc/self/pagemap")?;
        let mut e = [0u8; 8];
        f.read_exact_at(&mut e, addr / PAGE * 8)?;
        Ok(u64::from_le_bytes(e) & SOFT_DIRTY != 0)
    };
    write(1);
    let soft_dirty = (|| -> Result<(), String> {
        clear_refs(pid).map_err(|e| format!("cannot clear soft-dirty bits (clear_refs): {e}"))?;
        if bit().map_err(|e| format!("cannot read /proc/self/pagemap: {e}"))? {
            return Err("clear_refs did not clear the soft-dirty bit".into());
        }
        write(2);
        if !bit().map_err(|e| format!("cannot read /proc/self/pagemap: {e}"))? {
            return Err(
                "the soft-dirty bit never set after a write (kernel without CONFIG_MEM_SOFT_DIRTY)"
                    .into(),
            );
        }
        Ok(())
    })();
    let scan = File::open("/proc/self/pagemap")
        .map_err(|e| e.to_string())
        .and_then(|f| {
            let mut out = Vec::new();
            scan_ranges(&f, addr, addr + PAGE, &mut out).map_err(|e| match e.raw_os_error() {
                Some(libc::ENOTTY) => "PAGEMAP_SCAN unsupported (ENOTTY: Linux before 6.7)".into(),
                _ => format!("PAGEMAP_SCAN: {e}"),
            })
        });
    unsafe { libc::munmap(page, PAGE as usize) };
    Support { soft_dirty, scan }
}

/// Clear the soft-dirty bit of every page of `pid`.
pub fn clear_refs(pid: i32) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/{pid}/clear_refs"))?
        .write_at(b"4", 0)
        .map(|_| ())
}

/// Append the soft-dirty page ranges in `[start, end)` of `pid` to `out` (coalesced with a
/// range `out` ends with).
pub fn dirty_ranges(
    pid: i32,
    start: u64,
    end: u64,
    method: Method,
    out: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
    let f = File::open(format!("/proc/{pid}/pagemap"))?;
    match method {
        Method::Scan => scan_ranges(&f, start, end, out),
        Method::Pagemap => pagemap_ranges(&f, start, end, out),
    }
}

fn push_range(out: &mut Vec<(u64, u64)>, s: u64, e: u64) {
    match out.last_mut() {
        Some(last) if last.1 == s => last.1 = e,
        _ => out.push((s, e)),
    }
}

fn scan_ranges(f: &File, start: u64, end: u64, out: &mut Vec<(u64, u64)>) -> io::Result<()> {
    let mut vec = [PageRegion::default(); SCAN_VEC];
    let mut at = start;
    while at < end {
        let mut arg = PmScanArg {
            size: std::mem::size_of::<PmScanArg>() as u64,
            start: at,
            end,
            vec: vec.as_mut_ptr() as u64,
            vec_len: SCAN_VEC as u64,
            category_mask: PAGE_IS_SOFT_DIRTY,
            return_mask: PAGE_IS_SOFT_DIRTY,
            ..PmScanArg::default()
        };
        let n = unsafe { libc::ioctl(f.as_raw_fd(), PAGEMAP_SCAN as _, &mut arg) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        for r in &vec[..n as usize] {
            push_range(out, r.start, r.end);
        }
        if arg.walk_end <= at {
            break;
        }
        at = arg.walk_end;
    }
    Ok(())
}

fn pagemap_ranges(f: &File, start: u64, end: u64, out: &mut Vec<(u64, u64)>) -> io::Result<()> {
    pagemap_matching(f, start, end, |e| e & SOFT_DIRTY != 0, out)
}

/// Pages of `[start, end)` whose pagemap entry `keep` accepts, coalesced into `out`.
fn pagemap_matching(
    f: &File,
    start: u64,
    end: u64,
    keep: impl Fn(u64) -> bool,
    out: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
    let mut buf = vec![0u8; PM_ENTRIES * 8];
    let mut page = start / PAGE;
    let last = end.div_ceil(PAGE);
    while page < last {
        let n = ((last - page) as usize).min(PM_ENTRIES);
        f.read_exact_at(&mut buf[..n * 8], page * 8)?;
        for (i, e) in buf[..n * 8].chunks_exact(8).enumerate() {
            if keep(u64::from_le_bytes(e.try_into().unwrap())) {
                let s = (page + i as u64) * PAGE;
                push_range(out, s, s + PAGE);
            }
        }
        page += n as u64;
    }
    Ok(())
}

/// The soft-dirty pages of `[start, end)` that are present or swapped: in a mapping the
/// kernel flagged soft-dirty whole, the pages that exist at all (#841).
pub fn present_dirty_ranges(
    pid: i32,
    start: u64,
    end: u64,
    out: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
    let f = File::open(format!("/proc/{pid}/pagemap"))?;
    pagemap_matching(
        &f,
        start,
        end,
        |e| e & SOFT_DIRTY != 0 && e & (PRESENT | SWAPPED) != 0,
        out,
    )
}

/// The present or swapped pages of `[start, end)` of `pid`, whatever their soft-dirty
/// bits: where Petard cleared the bits unread, a page there may have been written (#878).
pub fn present_ranges(pid: i32, start: u64, end: u64, out: &mut Vec<(u64, u64)>) -> io::Result<()> {
    let f = File::open(format!("/proc/{pid}/pagemap"))?;
    pagemap_matching(&f, start, end, |e| e & (PRESENT | SWAPPED) != 0, out)
}

/// What smaps says about one mapping (#841).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmaInfo {
    pub start: u64,
    pub end: u64,
    /// `sd` in `VmFlags`: the kernel marked the whole mapping soft-dirty.
    pub soft_dirty: bool,
    /// `AnonHugePages`, KiB: transparent huge pages back part of it.
    pub anon_huge_kib: u64,
    /// `KernelPageSize`, KiB (4 for ordinary pages, 2048 for hugetlb).
    pub kernel_page_kib: u64,
    /// `Rss`, `Swap`, `Private_Hugetlb` and `Shared_Hugetlb` together, KiB: the pages it
    /// holds, present or swapped (#878); `None` without an `Rss` line.
    pub held_kib: Option<u64>,
    /// `pf`, `io` or `mm` in `VmFlags`: raw page frames, which `Rss` does not count.
    pub raw_frames: bool,
}

impl VmaInfo {
    /// It holds no page whose soft-dirty bit could be set: nothing present or swapped
    /// and no raw page frames, so pagemap has nothing to say for it unless the kernel
    /// flagged it whole, and then only about pages it holds (#878). A page the program
    /// wrote since the arm stays present or swapped until it is unmapped, and an
    /// unmapped page has lost its bit to any read.
    pub fn holds_no_pages(&self) -> bool {
        self.held_kib == Some(0) && !self.raw_frames
    }
}

/// Every mapping's [`VmaInfo`] from `/proc/<pid>/smaps`, read line by line.
pub fn vma_info(pid: i32) -> io::Result<Vec<VmaInfo>> {
    use std::io::BufRead;
    let f = File::open(format!("/proc/{pid}/smaps"))?;
    let mut out: Vec<VmaInfo> = Vec::new();
    for line in io::BufReader::new(f).lines() {
        let line = line?;
        let kib = |rest: &str| {
            rest.split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        if let Some(rest) = line.strip_prefix("VmFlags:") {
            if let Some(v) = out.last_mut() {
                v.soft_dirty = rest.split_whitespace().any(|f| f == "sd");
                v.raw_frames = rest
                    .split_whitespace()
                    .any(|f| matches!(f, "pf" | "io" | "mm"));
            }
        } else if let Some(rest) = line.strip_prefix("Rss:") {
            if let Some(v) = out.last_mut() {
                v.held_kib = Some(v.held_kib.unwrap_or(0) + kib(rest));
            }
        } else if let Some(rest) = ["Swap:", "Private_Hugetlb:", "Shared_Hugetlb:"]
            .iter()
            .find_map(|k| line.strip_prefix(k))
        {
            // Never below `Rss`, which every kernel prints first.
            if let Some(held) = out.last_mut().and_then(|v| v.held_kib.as_mut()) {
                *held += kib(rest);
            }
        } else if let Some(rest) = line.strip_prefix("AnonHugePages:") {
            if let Some(v) = out.last_mut() {
                v.anon_huge_kib = kib(rest);
            }
        } else if let Some(rest) = line.strip_prefix("KernelPageSize:") {
            if let Some(v) = out.last_mut() {
                v.kernel_page_kib = kib(rest);
            }
        } else if let Some((range, _)) = line.split_once(' ') {
            // A mapping's header: `start-end perms offset dev inode path`.
            if let Some((a, b)) = range.split_once('-') {
                if let (Ok(start), Ok(end)) =
                    (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16))
                {
                    out.push(VmaInfo {
                        start,
                        end,
                        ..VmaInfo::default()
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Whether `page`'s soft-dirty bit is set in `pid` now; `None` when it cannot be read.
fn soft_dirty_now(pid: i32, page: u64) -> Option<bool> {
    let f = File::open(format!("/proc/{pid}/pagemap")).ok()?;
    let mut e = [0u8; 8];
    f.read_exact_at(&mut e, page / PAGE * 8).ok()?;
    Some(u64::from_le_bytes(e) & SOFT_DIRTY != 0)
}

/// A page Petard wrote while its target was armed.
pub struct PetardPage {
    /// The page's bytes before Petard's first write to it, when they could be read.
    pub before: Option<Box<[u8]>>,
    /// Its soft-dirty bit was already set before Petard's first write (or could not be
    /// read): the program wrote it since the arm, so it is never Petard's alone (#841).
    pub program_wrote: bool,
    /// Which bytes Petard wrote, one bit per byte.
    pub written: Box<[u64; (PAGE / 64) as usize]>,
    /// The values Petard last wrote, at the bytes `written` marks.
    pub petard: Box<[u8]>,
}

impl PetardPage {
    pub fn wrote(&self, off: usize) -> bool {
        self.written[off / 64] & (1 << (off % 64)) != 0
    }
}

#[derive(Default)]
struct Recorder {
    /// Armed tgid -> the pages Petard wrote since its arm.
    armed: HashMap<i32, BTreeMap<u64, PetardPage>>,
    /// tid -> tgid.
    tgids: HashMap<i32, i32>,
    /// Armed tgid -> its recorded pages whose mapping was not writable at Petard's last
    /// write there (#869).
    read_only: HashMap<i32, std::collections::HashSet<u64>>,
    /// Armed tgid -> what its soft-dirty bits said when Petard cleared them after a plant
    /// (#878).
    folded: HashMap<i32, Folded>,
}

/// The soft-dirty state since an arm that a clear by Petard after a plant wiped from the
/// kernel's bits (#878), kept for the report and the recorder: the bits are read as this
/// and the kernel's bits together. One entry per mapping and fold.
#[derive(Default)]
struct Folded {
    maps: Vec<FoldedMap>,
}

/// A mapping as `/proc/<pid>/maps` names it: an entry folded for it applies only to the
/// same mapping, or a part of it left by a split or shrink, never to another mapping at
/// the same addresses (#878).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapId {
    pub start: u64,
    pub end: u64,
    pub dev: String,
    pub inode: u64,
    /// The file offset in bytes, as `maps` shows it (0 for an anonymous mapping).
    pub offset: u64,
}

impl MapId {
    /// Whether `other` is this mapping or a part of it: overlapping, the same file, and
    /// for a file the same offset at the same address. `maps` shows no offset for an
    /// anonymous mapping, so one made anew at the same addresses is told only by the
    /// kernel flagging it soft-dirty whole ([`folded_for`]).
    fn holds(&self, other: &MapId) -> bool {
        self.start < other.end
            && other.start < self.end
            && self.dev == other.dev
            && self.inode == other.inode
            && (self.inode == 0
                || self.offset.wrapping_sub(self.start) == other.offset.wrapping_sub(other.start))
    }
}

/// One mapping's soft-dirty state when Petard cleared the bits (#878).
#[derive(Debug, Clone)]
pub struct FoldedMap {
    pub id: MapId,
    /// The kernel had flagged it soft-dirty whole (#841): the clear unflags it, so it is
    /// still read as flagged.
    pub flagged: bool,
    /// Its soft-dirty pages then (present ones, when flagged), sorted and coalesced.
    pub ranges: Vec<(u64, u64)>,
    /// Its part whose bits could not be read before the clear (past the pagemap
    /// method's cap): a write there before the clear cannot be told from none.
    pub unread: Option<(u64, u64)>,
}

impl FoldedMap {
    fn has(&self, page: u64) -> bool {
        let i = self.ranges.partition_point(|&(_, e)| e <= page);
        self.ranges.get(i).is_some_and(|&(s, _)| s <= page)
            || self.unread.is_some_and(|(s, e)| s <= page && page < e)
    }
}

impl Folded {
    /// Whether `page` was soft-dirty, or unread, at a fold. Any entry holding it counts,
    /// also one whose mapping changed since: the answer is never "clean" by mistake.
    fn has(&self, page: u64) -> bool {
        self.maps.iter().any(|m| m.has(page))
    }
}

/// `a` and `b` together, sorted, overlapping and touching ranges coalesced.
pub fn union_ranges(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut all: Vec<(u64, u64)> = a.iter().chain(b).copied().filter(|(s, e)| s < e).collect();
    all.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(all.len());
    for (s, e) in all {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Keep what the soft-dirty bits of armed `tgid`'s address space say, per mapping
/// (`maps`, every mapping there now), before Petard clears them after a plant (#878).
/// An earlier fold's entry is merged into the entry of the same mapping, kept while a
/// part of its mapping is still there, and dropped once its mapping is gone. Nothing is
/// kept for a process not armed.
pub fn fold_soft_dirty(tgid: i32, maps: Vec<FoldedMap>) {
    let mut r = recorder().lock().unwrap();
    if !r.armed.contains_key(&tgid) {
        return;
    }
    let f = r.folded.entry(tgid).or_default();
    let mut maps = maps;
    for old in std::mem::take(&mut f.maps) {
        if let Some(m) = maps.iter_mut().find(|m| m.id == old.id) {
            m.flagged |= old.flagged;
            m.ranges = union_ranges(&m.ranges, &old.ranges);
            m.unread = match (m.unread, old.unread) {
                (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
                (a, b) => a.or(b),
            };
        } else if maps.iter().any(|m| old.id.holds(&m.id)) {
            maps.push(old);
        }
    }
    f.maps = maps;
}

/// What was folded for a mapping of armed `tgid`, within `[start, end)` of it
/// ([`fold_soft_dirty`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FoldedView {
    pub ranges: Vec<(u64, u64)>,
    /// A folded mapping it is part of was flagged soft-dirty whole.
    pub flagged: bool,
    /// Its parts whose bits were cleared unread.
    pub unread: Vec<(u64, u64)>,
}

/// The folded state of mapping `id` of armed `tgid`, clipped to `[start, end)`. Only
/// entries of the same mapping count ([`MapId`]). A mapping the kernel flags soft-dirty
/// whole now (`kernel_flagged`) that was not flagged at the fold is new since the clear
/// (or grew, its pages then read as new or grown): what was folded at its addresses was
/// another mapping's.
pub fn folded_for(tgid: i32, id: &MapId, kernel_flagged: bool, start: u64, end: u64) -> FoldedView {
    let mut view = FoldedView::default();
    if !ANY_ARMED.load(Ordering::Acquire) {
        return view;
    }
    let r = recorder().lock().unwrap();
    let Some(f) = r.folded.get(&tgid) else {
        return view;
    };
    let clip = |&(s, e): &(u64, u64)| (s.max(start), e.min(end));
    for m in f.maps.iter().filter(|m| m.id.holds(id)) {
        if kernel_flagged && !m.flagged {
            continue;
        }
        view.flagged |= m.flagged;
        let ranges: Vec<_> = m.ranges.iter().map(clip).collect();
        view.ranges = union_ranges(&view.ranges, &ranges);
        if let Some(u) = m.unread.as_ref().map(clip) {
            view.unread = union_ranges(&view.unread, &[u]);
        }
    }
    view
}

/// Whether `page` of the address space of `pid` was soft-dirty (or unread) when Petard
/// folded and cleared the bits of its armed process ([`fold_soft_dirty`]).
pub fn folded_dirty(pid: i32, page: u64) -> bool {
    let Some(tgid) = armed_in_mm(pid) else {
        return false;
    };
    let r = recorder().lock().unwrap();
    r.folded
        .get(&tgid)
        .is_some_and(|f| f.has(page / PAGE * PAGE))
}

static ANY_ARMED: AtomicBool = AtomicBool::new(false);

fn recorder() -> &'static Mutex<Recorder> {
    static R: OnceLock<Mutex<Recorder>> = OnceLock::new();
    R.get_or_init(Mutex::default)
}

fn tgid_of(tid: i32) -> Option<i32> {
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Tgid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// Start recording Petard's writes into `tgid` (forgetting earlier ones).
pub fn arm_petard_writes(tgid: i32) {
    let mut r = recorder().lock().unwrap();
    r.armed.insert(tgid, BTreeMap::new());
    r.read_only.remove(&tgid);
    r.folded.remove(&tgid);
    ANY_ARMED.store(true, Ordering::Release);
}

/// The armed process whose address space `pid` uses: `pid` itself, or another process
/// sharing it (`CLONE_VM`, a vfork child). Its record owns the soft-dirty bits of every
/// process in that address space, which a clear by anyone else would wipe (#880).
pub fn armed_in_mm(pid: i32) -> Option<i32> {
    if !ANY_ARMED.load(Ordering::Acquire) {
        return None;
    }
    let r = recorder().lock().unwrap();
    if r.armed.contains_key(&pid) {
        return Some(pid);
    }
    r.armed.keys().copied().find(|&g| same_mm(pid, g))
}

/// Whether Petard wrote `page` of the address space of `pid` since the arm of the armed
/// process using it ([`armed_in_mm`]); `None` when none is armed there.
pub fn petard_wrote_page(pid: i32, page: u64) -> Option<bool> {
    let tgid = armed_in_mm(pid)?;
    let r = recorder().lock().unwrap();
    // A full record may have missed the write: taken for one.
    r.armed
        .get(&tgid)
        .map(|pages| pages.contains_key(&(page / PAGE * PAGE)) || pages.len() >= PETARD_PAGES)
}

/// Stop recording Petard's writes into `tgid`.
pub fn disarm_petard_writes(tgid: i32) {
    let mut r = recorder().lock().unwrap();
    r.armed.remove(&tgid);
    r.read_only.remove(&tgid);
    r.folded.remove(&tgid);
    r.tgids.retain(|_, g| *g != tgid);
    ANY_ARMED.store(!r.armed.is_empty(), Ordering::Release);
}

/// Before Petard writes `data` at `addr` through task `tid`: when its process is armed,
/// keep each page's bytes from before Petard's first write to it, mark the bytes written
/// and keep the values written. Nothing happens while no target is armed.
pub fn before_petard_write(tid: i32, addr: u64, data: &[u8]) {
    let len = data.len();
    if !ANY_ARMED.load(Ordering::Acquire) || len == 0 {
        return;
    }
    let mut r = recorder().lock().unwrap();
    let tgid = match r.tgids.get(&tid) {
        Some(g) => *g,
        None => match tgid_of(tid) {
            Some(g) => {
                r.tgids.insert(tid, g);
                g
            }
            None => return,
        },
    };
    // A vfork child shares its parent's address space until it execs or exits: Petard's
    // write through it lands in the armed parent's pages, so it is recorded there. Asked
    // on every write, never cached, since the child's address space changes at its exec.
    let tgid = if r.armed.contains_key(&tgid) {
        tgid
    } else {
        match r.armed.keys().copied().find(|&g| same_mm(tgid, g)) {
            Some(g) => g,
            None => return,
        }
    };
    let Recorder {
        armed,
        read_only,
        folded,
        ..
    } = &mut *r;
    let folded = folded.get(&tgid);
    let Some(pages) = armed.get_mut(&tgid) else {
        return;
    };
    let read_only = read_only.entry(tgid).or_default();
    let end = addr.saturating_add(len as u64);
    let mut at = addr;
    while at < end {
        let page = at / PAGE * PAGE;
        let stop = end.min(page + PAGE);
        // Not writable now (code: int3 bytes). Unknown counts as writable.
        let ro_now = writable_at(tgid, page) == Some(false);
        let mut fresh = false;
        if !pages.contains_key(&page) && pages.len() < PETARD_PAGES {
            fresh = true;
            // A bit Petard cleared after a plant counts as it was then (#878).
            let program_wrote =
                soft_dirty_now(tgid, page).unwrap_or(true) || folded.is_some_and(|f| f.has(page));
            let before = read_page(tid, page);
            pages.insert(
                page,
                PetardPage {
                    before,
                    program_wrote,
                    written: Box::new([0; (PAGE / 64) as usize]),
                    petard: vec![0u8; PAGE as usize].into_boxed_slice(),
                },
            );
        }
        if let Some(p) = pages.get_mut(&page) {
            // Petard wrote this page before: a program write since then shows as a byte that
            // no longer holds what Petard wrote there, or what was there before elsewhere.
            // Checked before this write covers it (#841). The soft-dirty bit tells nothing
            // here, as Petard's own earlier write set it.
            // Not writable at the last Petard write nor now: the program could not have
            // written it in between (short of flipping it writable and back), so the
            // re-read is skipped (#861, #869).
            let stayed_ro = ro_now && read_only.contains(&page);
            if !fresh
                && !stayed_ro
                && !p.program_wrote
                && changed_since(p, read_page(tid, page).as_deref())
            {
                p.program_wrote = true;
            }
            if ro_now {
                read_only.insert(page);
            } else {
                read_only.remove(&page);
            }
            for off in (at - page) as usize..(stop - page) as usize {
                p.written[off / 64] |= 1 << (off % 64);
                p.petard[off] = data[(page + off as u64 - addr) as usize];
            }
        }
        at = stop;
    }
}

/// Whether `now`, the page as it reads before another Petard write, differs from what the
/// record expects: Petard's values where Petard wrote, the earlier bytes elsewhere (only
/// Petard's bytes when the earlier ones could not be read). An unreadable page counts as
/// changed, so a program write is never claimed for Petard.
///
/// Compared 64 bytes at a time (one `written` word): a chunk Petard did not touch, or
/// wrote whole, is one slice compare, so the re-read stays cheap on every hit (#869).
fn changed_since(p: &PetardPage, now: Option<&[u8]>) -> bool {
    let Some(now) = now else {
        return true;
    };
    (0..(PAGE / 64) as usize).any(|i| {
        let span = i * 64..(i + 1) * 64;
        match p.written[i] {
            0 => p
                .before
                .as_ref()
                .is_some_and(|b| now[span.clone()] != b[span]),
            u64::MAX => now[span.clone()] != p.petard[span],
            mask => span.clone().any(|off| {
                if mask & (1 << (off % 64)) != 0 {
                    now[off] != p.petard[off]
                } else {
                    p.before.as_ref().is_some_and(|b| now[off] != b[off])
                }
            }),
        }
    })
}

/// Whether processes `a` and `b` share one address space: `kcmp(KCMP_VM)`.
fn same_mm(a: i32, b: i32) -> bool {
    const KCMP_VM: libc::c_long = 1;
    // SAFETY: kcmp takes two pids, a type and two unused indices; it reads nothing of ours.
    unsafe {
        libc::syscall(
            libc::SYS_kcmp,
            a as libc::c_long,
            b as libc::c_long,
            KCMP_VM,
            0,
            0,
        ) == 0
    }
}

fn read_page(tid: i32, page: u64) -> Option<Box<[u8]>> {
    let mut buf = vec![0u8; PAGE as usize];
    let local = std::io::IoSliceMut::new(&mut buf);
    let remote = nix::sys::uio::RemoteIoVec {
        base: page as usize,
        len: PAGE as usize,
    };
    match nix::sys::uio::process_vm_readv(nix::unistd::Pid::from_raw(tid), &mut [local], &[remote])
    {
        Ok(n) if n == PAGE as usize => Some(buf.into_boxed_slice()),
        _ => None,
    }
}

/// Run `f` over the pages Petard wrote into `tgid` since its arm.
pub fn with_petard_pages<T>(
    tgid: i32,
    f: impl FnOnce(Option<&BTreeMap<u64, PetardPage>>) -> T,
) -> T {
    let r = recorder().lock().unwrap();
    f(r.armed.get(&tgid))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mapping of `[start, end)` at file offset page `offset` (`maps` shows 0 for an
    /// anonymous one).
    fn id(start: u64, end: u64, inode: u64, offset: u64) -> MapId {
        MapId {
            start,
            end,
            dev: if inode == 0 { "00:00" } else { "08:01" }.into(),
            inode,
            offset: offset * PAGE,
        }
    }

    /// #878: ranges join, overlapping or touching ones coalesced; a page is folded when
    /// it is in an entry's ranges or its unread part.
    #[test]
    fn folded_ranges_union_and_lookup() {
        let p = PAGE;
        let u = union_ranges(
            &[(0, p), (4 * p, 5 * p)],
            &[(p, 2 * p), (3 * p, 4 * p), (9 * p, 9 * p)],
        );
        assert_eq!(u, vec![(0, 2 * p), (3 * p, 5 * p)]);
        assert_eq!(union_ranges(&[(0, 3 * p)], &[(p, 2 * p)]), vec![(0, 3 * p)]);
        let f = Folded {
            maps: vec![FoldedMap {
                id: id(0, 100 * p, 0, 0),
                flagged: false,
                ranges: u,
                unread: Some((50 * p, 100 * p)),
            }],
        };
        for (page, has) in [
            (0, true),
            (p, true),
            (2 * p, false),
            (3 * p, true),
            (4 * p, true),
            (5 * p, false),
            (49 * p, false),
            (50 * p, true),
            (99 * p, true),
            (100 * p, false),
        ] {
            assert_eq!(f.has(page), has, "page {page:#x}");
        }
        // Not armed: nothing is kept, nothing read back.
        fold_soft_dirty(-7, f.maps.clone());
        assert_eq!(
            folded_for(-7, &id(0, 100 * p, 0, 0), false, 0, 100 * p),
            FoldedView::default()
        );
    }

    /// #878: an entry applies to its mapping and to what a split or shrink left of it,
    /// never to another mapping at its addresses: another file, another offset, or a
    /// new mapping the kernel flags whole (unless it was flagged at the fold too). Its
    /// ranges and unread part are clipped to the window asked. A later fold merges the
    /// same mapping's entry and drops one whose mapping is gone.
    #[test]
    fn folded_entries_follow_their_mapping() {
        let p = PAGE;
        // A tgid no process has: the record is keyed by it alone.
        let me = -42;
        let big = id(1000 * p, 1100 * p, 0, 0);
        let file = id(2000 * p, 2010 * p, 77, 0);
        let gone = id(3000 * p, 3010 * p, 0, 0);
        arm_petard_writes(me);
        fold_soft_dirty(
            me,
            vec![
                FoldedMap {
                    id: big.clone(),
                    flagged: false,
                    ranges: vec![(1001 * p, 1002 * p)],
                    unread: Some((1080 * p, 1100 * p)),
                },
                FoldedMap {
                    id: file.clone(),
                    flagged: true,
                    ranges: vec![(2003 * p, 2004 * p)],
                    unread: None,
                },
                FoldedMap {
                    id: gone.clone(),
                    flagged: false,
                    ranges: vec![(3001 * p, 3002 * p)],
                    unread: None,
                },
            ],
        );
        // The big mapping shrunk to its first 50 pages, and its tail split off.
        let head = id(1000 * p, 1050 * p, 0, 0);
        let got = folded_for(me, &head, false, head.start, head.end);
        assert_eq!(got.ranges, vec![(1001 * p, 1002 * p)]);
        assert!(got.unread.is_empty() && !got.flagged);
        let tail = id(1090 * p, 1100 * p, 0, 0);
        let got = folded_for(me, &tail, false, tail.start, tail.end);
        assert_eq!(got.unread, vec![(1090 * p, 1100 * p)]);
        // A window: the report's scan cap.
        let got = folded_for(me, &big, false, big.start, 1001 * p);
        assert!(got.ranges.is_empty());
        // Another mapping at the same addresses: an anonymous one made anew (the kernel
        // flags it), the file at another offset, another file.
        let empty = FoldedView::default();
        assert_eq!(folded_for(me, &big, true, big.start, big.end), empty);
        let moved = id(2000 * p, 2010 * p, 77, 5);
        assert_eq!(folded_for(me, &moved, false, file.start, file.end), empty);
        let other = id(1000 * p, 1100 * p, 78, 0);
        assert_eq!(folded_for(me, &other, false, big.start, big.end), empty);
        // The file mapping's part from page 3 on, split off: its offset is in step.
        let file_part = id(2003 * p, 2010 * p, 77, 3);
        let got = folded_for(me, &file_part, false, file_part.start, file_part.end);
        assert_eq!(got.ranges, vec![(2003 * p, 2004 * p)]);
        // Flagged at the fold: still flagged, also when the kernel flags it again.
        let got = folded_for(me, &file, true, file.start, file.end);
        assert!(got.flagged);
        assert_eq!(got.ranges, vec![(2003 * p, 2004 * p)]);
        // A second fold: the file mapping again, the big one shrunk to its tail, `gone`
        // unmapped.
        fold_soft_dirty(
            me,
            vec![
                FoldedMap {
                    id: file.clone(),
                    flagged: false,
                    ranges: vec![(2005 * p, 2006 * p)],
                    unread: None,
                },
                FoldedMap {
                    id: tail.clone(),
                    flagged: false,
                    ranges: Vec::new(),
                    unread: None,
                },
            ],
        );
        let got = folded_for(me, &file, false, file.start, file.end);
        assert!(got.flagged);
        assert_eq!(got.ranges, vec![(2003 * p, 2004 * p), (2005 * p, 2006 * p)]);
        assert_eq!(folded_for(me, &gone, false, gone.start, gone.end), empty);
        let got = folded_for(me, &tail, false, tail.start, tail.end);
        assert_eq!(got.unread, vec![(1090 * p, 1100 * p)]);
        disarm_petard_writes(me);
        assert_eq!(folded_for(me, &file, false, file.start, file.end), empty);
    }

    #[test]
    fn pagemap_scan_ioctl_number_matches_the_kernel_header() {
        // _IOWR('f', 16, struct pm_scan_arg) with a 96-byte struct.
        assert_eq!(std::mem::size_of::<PmScanArg>(), 96);
        assert_eq!(PAGEMAP_SCAN, 0xc060_6610);
    }

    #[test]
    fn procmap_query_ioctl_number_matches_the_kernel_header() {
        // _IOWR('f', 17, struct procmap_query) with a 104-byte struct.
        assert_eq!(std::mem::size_of::<ProcmapQuery>(), 104);
        assert_eq!(PROCMAP_QUERY, 0xc068_6611);
    }

    /// #861: this process's own code page reads as not writable, a stack page as
    /// writable, where the kernel has `PROCMAP_QUERY`; nothing is claimed without it.
    #[test]
    fn writable_at_tells_code_from_data_of_a_live_process() {
        let me = std::process::id() as i32;
        let code = changed_since as *const () as u64;
        let local = 0u64;
        let stack = &local as *const u64 as u64;
        match writable_at(me, stack) {
            Some(w) => {
                assert!(w);
                assert_eq!(writable_at(me, code), Some(false));
            }
            None => assert_eq!(writable_at(me, code), None),
        }
    }

    /// #869: the chunked compare finds a change in an untouched chunk, in a chunk Petard
    /// wrote whole, and in a partly written one, and nothing when the page is as expected.
    #[test]
    fn changed_since_compares_by_chunk() {
        let mut p = PetardPage {
            before: Some(vec![1u8; PAGE as usize].into_boxed_slice()),
            program_wrote: false,
            written: Box::new([0; (PAGE / 64) as usize]),
            petard: vec![0u8; PAGE as usize].into_boxed_slice(),
        };
        // Petard wrote chunk 2 whole (9s) and byte 200 (chunk 3) as 5.
        p.written[2] = u64::MAX;
        p.petard[128..192].fill(9);
        p.written[3] = 1 << (200 % 64);
        p.petard[200] = 5;
        let mut now = vec![1u8; PAGE as usize];
        now[128..192].fill(9);
        now[200] = 5;
        assert!(!changed_since(&p, Some(&now)));
        for (off, v) in [(4000, 2u8), (150, 1), (200, 1), (201, 3)] {
            let mut n = now.clone();
            n[off] = v;
            assert!(changed_since(&p, Some(&n)), "byte {off}");
        }
        assert!(changed_since(&p, None));
        p.before = None;
        let mut n = now.clone();
        n[4000] = 2;
        assert!(
            !changed_since(&p, Some(&n)),
            "no baseline outside Petard's bytes"
        );
    }

    #[test]
    fn ranges_coalesce_adjacent_pages() {
        let mut out = Vec::new();
        push_range(&mut out, 0x1000, 0x2000);
        push_range(&mut out, 0x2000, 0x3000);
        push_range(&mut out, 0x5000, 0x6000);
        assert_eq!(out, vec![(0x1000, 0x3000), (0x5000, 0x6000)]);
    }

    /// Tests that clear this process's own bits run one at a time.
    static SELF_CLEAR: Mutex<()> = Mutex::new(());

    /// A mapping made after the clear is soft-dirty whole (`sd` in smaps, every page in
    /// pagemap, holes included); only its present pages are kept (#841).
    #[test]
    fn a_mapping_made_after_the_clear_is_soft_dirty_whole() {
        if let Err(why) = &support().soft_dirty {
            eprintln!("soft-dirty unsupported here, skipped: {why}");
            return;
        }
        let pid = std::process::id() as i32;
        let _one = SELF_CLEAR.lock().unwrap_or_else(|e| e.into_inner());
        clear_refs(pid).unwrap();
        let len = 8 * PAGE;
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let start = p as u64;
        unsafe { std::ptr::write_volatile((p as *mut u8).add(2 * PAGE as usize), 1) };
        let info = vma_info(pid).unwrap();
        let v = info
            .iter()
            .find(|v| v.start <= start && start < v.end)
            .expect("the new mapping in smaps");
        assert!(v.soft_dirty, "{v:?}");
        assert_eq!(v.kernel_page_kib, 4);
        let mut all = Vec::new();
        dirty_ranges(pid, start, start + len, Method::Pagemap, &mut all).unwrap();
        assert_eq!(
            all,
            vec![(start, start + len)],
            "every page, holes included"
        );
        let mut present = Vec::new();
        present_dirty_ranges(pid, start, start + len, &mut present).unwrap();
        assert_eq!(present, vec![(start + 2 * PAGE, start + 3 * PAGE)]);
        unsafe { libc::munmap(p, len as usize) };
    }

    /// smaps counts the pages a mapping holds (#878): none for a fresh `PROT_NONE`
    /// reservation, so the fold may skip it; a page written before `PROT_NONE` stays held.
    #[test]
    fn vma_info_counts_held_pages_whatever_the_protection() {
        let len = 64 * PAGE;
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let start = p as u64;
        let info_of = |start: u64| {
            vma_info(std::process::id() as i32)
                .unwrap()
                .into_iter()
                .find(|v| v.start <= start && start < v.end)
                .expect("the mapping in smaps")
        };
        let v = info_of(start);
        assert_eq!(v.held_kib, Some(0), "{v:?}");
        assert!(v.holds_no_pages(), "{v:?}");
        unsafe {
            assert_eq!(
                libc::mprotect(p, len as usize, libc::PROT_READ | libc::PROT_WRITE),
                0
            );
            std::ptr::write_volatile((p as *mut u8).add(3 * PAGE as usize), 1);
            assert_eq!(libc::mprotect(p, len as usize, libc::PROT_NONE), 0);
        }
        let v = info_of(start);
        assert_eq!(v.held_kib, Some(4), "{v:?}");
        assert!(!v.holds_no_pages(), "{v:?}");
        unsafe { libc::munmap(p, len as usize) };
    }

    /// This process's own pages: after a clear, only the page written since is
    /// soft-dirty, by both methods where the kernel has them.
    #[test]
    fn soft_dirty_finds_the_page_written_after_a_clear() {
        let s = support();
        if let Err(why) = &s.soft_dirty {
            eprintln!("soft-dirty unsupported here, skipped: {why}");
            return;
        }
        let pages = 8u64;
        let mut buf = vec![0u8; ((pages + 1) * PAGE) as usize];
        let base = (buf.as_ptr() as u64).div_ceil(PAGE) * PAGE;
        let off = (base - buf.as_ptr() as u64) as usize;
        for p in 0..pages {
            buf[off + (p * PAGE) as usize] = 1;
        }
        let pid = std::process::id() as i32;
        let _one = SELF_CLEAR.lock().unwrap_or_else(|e| e.into_inner());
        clear_refs(pid).unwrap();
        unsafe { std::ptr::write_volatile(buf.as_mut_ptr().add(off + 5 * PAGE as usize), 9) };
        let mut methods = vec![Method::Pagemap];
        if s.scan.is_ok() {
            methods.push(Method::Scan);
        }
        for m in methods {
            let mut out = Vec::new();
            dirty_ranges(pid, base, base + pages * PAGE, m, &mut out).unwrap();
            assert_eq!(
                out,
                vec![(base + 5 * PAGE, base + 6 * PAGE)],
                "{}",
                m.name()
            );
        }
    }
}
