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
/// and the kernel's bits together.
#[derive(Default)]
struct Folded {
    /// Soft-dirty page ranges then (in a flagged mapping, its present ones), sorted and
    /// coalesced.
    ranges: Vec<(u64, u64)>,
    /// Mappings the kernel had flagged soft-dirty whole then (#841): the clear unflags
    /// them, so they are still read as flagged.
    flagged: Vec<(u64, u64)>,
}

impl Folded {
    fn has(&self, page: u64) -> bool {
        let i = self.ranges.partition_point(|&(_, e)| e <= page);
        self.ranges.get(i).is_some_and(|&(s, _)| s <= page)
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

/// Keep what the soft-dirty bits of armed `tgid`'s address space say (`ranges`, and the
/// mappings flagged whole, `flagged`) before Petard clears them after a plant (#878).
/// Nothing is kept for a process not armed.
pub fn fold_soft_dirty(tgid: i32, ranges: &[(u64, u64)], flagged: &[(u64, u64)]) {
    let mut r = recorder().lock().unwrap();
    if !r.armed.contains_key(&tgid) {
        return;
    }
    let f = r.folded.entry(tgid).or_default();
    f.ranges = union_ranges(&f.ranges, ranges);
    f.flagged = union_ranges(&f.flagged, flagged);
}

/// What was folded for armed `tgid` within `[start, end)` ([`fold_soft_dirty`]): its
/// soft-dirty ranges there, and whether a mapping flagged whole overlaps it.
pub fn folded_in(tgid: i32, start: u64, end: u64) -> (Vec<(u64, u64)>, bool) {
    if !ANY_ARMED.load(Ordering::Acquire) {
        return (Vec::new(), false);
    }
    let r = recorder().lock().unwrap();
    let Some(f) = r.folded.get(&tgid) else {
        return (Vec::new(), false);
    };
    let ranges = f
        .ranges
        .iter()
        .filter(|&&(s, e)| s < end && e > start)
        .map(|&(s, e)| (s.max(start), e.min(end)))
        .collect();
    let flagged = f.flagged.iter().any(|&(s, e)| s < end && e > start);
    (ranges, flagged)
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

    /// #878: folded ranges join the kernel's, overlapping or touching ones coalesced; a
    /// page lookup and a window clip read them back.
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
            ranges: u,
            flagged: Vec::new(),
        };
        for (page, has) in [
            (0, true),
            (p, true),
            (2 * p, false),
            (3 * p, true),
            (4 * p, true),
            (5 * p, false),
        ] {
            assert_eq!(f.has(page), has, "page {page:#x}");
        }
        // Not armed: nothing is kept, nothing read back.
        fold_soft_dirty(-7, &[(0, p)], &[(0, p)]);
        assert_eq!(folded_in(-7, 0, p), (Vec::new(), false));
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
