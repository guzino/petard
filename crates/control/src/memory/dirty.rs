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
//! can be told from one the program wrote as well.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

pub const PAGE: u64 = 4096;
const SOFT_DIRTY: u64 = 1 << 55;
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
    let mut buf = vec![0u8; PM_ENTRIES * 8];
    let mut page = start / PAGE;
    let last = end.div_ceil(PAGE);
    while page < last {
        let n = ((last - page) as usize).min(PM_ENTRIES);
        f.read_exact_at(&mut buf[..n * 8], page * 8)?;
        for (i, e) in buf[..n * 8].chunks_exact(8).enumerate() {
            if u64::from_le_bytes(e.try_into().unwrap()) & SOFT_DIRTY != 0 {
                let s = (page + i as u64) * PAGE;
                push_range(out, s, s + PAGE);
            }
        }
        page += n as u64;
    }
    Ok(())
}

/// A page Petard wrote while its target was armed.
pub struct PetardPage {
    /// The page's bytes before Petard's first write to it, when they could be read.
    pub before: Option<Box<[u8]>>,
    /// Which bytes Petard wrote, one bit per byte.
    pub written: Box<[u64; (PAGE / 64) as usize]>,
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
    ANY_ARMED.store(true, Ordering::Release);
}

/// Stop recording Petard's writes into `tgid`.
pub fn disarm_petard_writes(tgid: i32) {
    let mut r = recorder().lock().unwrap();
    r.armed.remove(&tgid);
    r.tgids.retain(|_, g| *g != tgid);
    ANY_ARMED.store(!r.armed.is_empty(), Ordering::Release);
}

/// Before Petard writes `len` bytes at `addr` through task `tid`: when its process is
/// armed, keep each page's bytes from before Petard's first write to it, and mark the
/// bytes written. Nothing happens while no target is armed.
pub fn before_petard_write(tid: i32, addr: u64, len: usize) {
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
    let Some(pages) = r.armed.get_mut(&tgid) else {
        return;
    };
    let end = addr.saturating_add(len as u64);
    let mut at = addr;
    while at < end {
        let page = at / PAGE * PAGE;
        let stop = end.min(page + PAGE);
        if !pages.contains_key(&page) && pages.len() < PETARD_PAGES {
            let before = read_page(tid, page);
            pages.insert(
                page,
                PetardPage {
                    before,
                    written: Box::new([0; (PAGE / 64) as usize]),
                },
            );
        }
        if let Some(p) = pages.get_mut(&page) {
            for off in (at - page) as usize..(stop - page) as usize {
                p.written[off / 64] |= 1 << (off % 64);
            }
        }
        at = stop;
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

    #[test]
    fn pagemap_scan_ioctl_number_matches_the_kernel_header() {
        // _IOWR('f', 16, struct pm_scan_arg) with a 96-byte struct.
        assert_eq!(std::mem::size_of::<PmScanArg>(), 96);
        assert_eq!(PAGEMAP_SCAN, 0xc060_6610);
    }

    #[test]
    fn ranges_coalesce_adjacent_pages() {
        let mut out = Vec::new();
        push_range(&mut out, 0x1000, 0x2000);
        push_range(&mut out, 0x2000, 0x3000);
        push_range(&mut out, 0x5000, 0x6000);
        assert_eq!(out, vec![(0x1000, 0x3000), (0x5000, 0x6000)]);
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
