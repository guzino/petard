// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `addr_info`: what a raw address is. Module image (section and symbol), heap, the
//! stack, TCB or static TLS of which thread, the guard page below a stack, shared
//! memory, JIT code, anonymous memory, the null page, or unmapped.

use super::MemRegion;
use crate::symbols::{Resolver, PERF_MAP_MODULE};
use serde::Serialize;
use serde_json::Value;

/// Addresses below this sit in the null page: `vm.mmap_min_addr` keeps them unmapped.
const NULL_PAGE_END: u64 = 0x10000;
/// Thread stack size assumed when the target's `RLIMIT_STACK` is unknown or unlimited.
pub const DEFAULT_STACK_CAP: u64 = 8 << 20;
/// x86-64 SysV red zone: a leaf function's locals may sit this far below sp.
const RED_ZONE: u64 = 128;
/// `sizeof(struct pthread)` on x86-64 glibc 2.36, for a target whose libc does not export
/// `_thread_db_sizeof_pthread`.
pub const DEFAULT_TCB_SIZE: u64 = 0x940;
const DELETED: &str = " (deleted)";

#[derive(Debug, Clone, Serialize)]
pub struct AddrClass {
    pub addr: u64,
    pub addr_hex: String,
    /// `module`, `heap`, `stack`, `guard`, `no_access`, `shared_anon`, `sysv_shm`,
    /// `memfd`, `jit`, `anon`, `special`, `file`, `null_page`, `unmapped`, `tcb` or
    /// `tls`.
    pub class: &'static str,
    pub summary: String,
    pub region: Option<MemRegion>,
    pub section: Option<String>,
    /// `Location::to_json` of the covering symbol, for module addresses.
    pub symbol: Option<Value>,
    pub thread_stack_of: Option<i32>,
    /// The thread whose TCB (glibc `struct pthread`, from its `fs_base` up) holds `addr`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcb_of: Option<i32>,
    /// The thread whose static TLS (right below its `fs_base`) holds `addr`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_of: Option<i32>,
    /// `thread_stack_of` is a guess: the thread's stack top is unknown, or several
    /// stacks share the mapping and `addr` is below the nearest sp.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ambiguous: bool,
    /// Anonymous memory in a mapping holding this thread's sp, but outside its stack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_thread_stack: Option<i32>,
    /// Perf map name covering `addr` although its mapping is not executable: stale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_perf_map: Option<String>,
}

/// One traced thread: its sp, its TCB (`fs_base`) and the start of its static TLS.
/// glibc puts the TCB (`struct pthread`) at the top of every thread stack, default or
/// user-supplied, with the static TLS blocks right below it.
#[derive(Debug, Clone, Copy)]
pub struct ThreadStack {
    pub tid: i32,
    pub sp: u64,
    pub tcb: u64,
    /// Lowest address of the static TLS, `[tls, tcb)`; 0 when unknown.
    pub tls: u64,
    /// `tcb` points at a glibc `tcbhead_t` (its `tcb` and `self` point at itself), so
    /// it tops a stack even while sp is elsewhere.
    pub glibc: bool,
}

impl ThreadStack {
    /// The TCB bounds the stack from above when it sits above sp in the same mapping.
    fn top_in(&self, r: &MemRegion) -> Option<u64> {
        (self.tcb >= self.sp && r.contains(self.tcb)).then_some(self.tcb)
    }
}

/// The traced threads, the largest stack one can have, the size of a TCB, and the main
/// thread, whose TCB is not at the top of its stack.
pub struct Threads<'a> {
    pub stacks: &'a [ThreadStack],
    pub stack_cap: u64,
    pub tcb_size: u64,
    pub main: i32,
}

/// The thread whose stack holds `addr` inside `r`.
struct StackHit {
    tid: i32,
    sp: u64,
    ambiguous: bool,
    /// The thread's sp is off this stack (a handler on its sigaltstack): the hit is
    /// below its TCB at this `fs_base`.
    off_stack_tcb: Option<u64>,
}

impl StackHit {
    fn of(t: &ThreadStack, ambiguous: bool) -> Self {
        Self {
            tid: t.tid,
            sp: t.sp,
            ambiguous,
            off_stack_tcb: None,
        }
    }

    /// Where `addr` sits on the stack: sp-relative, or below `fs_base` when sp is off it.
    fn position(&self, addr: u64) -> String {
        match self.off_stack_tcb {
            Some(tcb) => format!("0x{:x} below fs_base, sp off this stack", tcb - addr),
            None => sp_relative(addr, self.sp),
        }
    }

    /// The point `stack_cap` is measured from.
    fn anchor(&self) -> u64 {
        self.off_stack_tcb.unwrap_or(self.sp)
    }
}

impl Threads<'_> {
    fn in_region(&self, r: &MemRegion) -> Vec<ThreadStack> {
        self.stacks
            .iter()
            .filter(|t| r.contains(t.sp))
            .copied()
            .collect()
    }

    /// Thread whose TCB (`[fs_base, fs_base + tcb_size)`) holds `addr`, wherever its sp
    /// is (the main thread's sp is in `[stack]`, a signal handler's on its sigaltstack),
    /// and the offset from that `fs_base`.
    fn tcb_hit(&self, addr: u64) -> Option<(i32, u64)> {
        self.stacks
            .iter()
            .find(|t| t.tcb != 0 && addr >= t.tcb && addr - t.tcb < self.tcb_size)
            .map(|t| (t.tid, addr - t.tcb))
    }

    /// Thread whose static TLS (`[tls, fs_base)`) holds `addr`, and the distance below
    /// that `fs_base`.
    fn tls_hit(&self, addr: u64) -> Option<(i32, u64)> {
        self.stacks
            .iter()
            .find(|t| t.tls != 0 && addr >= t.tls && addr < t.tcb)
            .map(|t| (t.tid, t.tcb - addr))
    }

    /// Known TCBs in `r` that top a stack: all but the main thread's.
    fn stack_tcbs<'s>(&'s self, r: &'s MemRegion) -> impl Iterator<Item = &'s ThreadStack> {
        self.stacks
            .iter()
            .filter(move |t| t.tid != self.main && t.tcb != 0 && r.contains(t.tcb))
    }

    /// End of the highest stack-topping TCB in `r` below `at`, other than `tid`'s.
    fn tcb_end_below(&self, at: u64, r: &MemRegion, tid: i32) -> Option<u64> {
        self.stack_tcbs(r)
            .filter(|o| o.tid != tid && o.tcb < at)
            .map(|o| o.tcb.saturating_add(self.tcb_size))
            .max()
    }

    /// Bottom of the slice the TCB at `top` ends when another TCB sits above it in `r`
    /// (slices of one buffer): one slice of that size below the end of the TCB, assuming
    /// equal slices.
    fn slice_bottom(&self, top: u64, r: &MemRegion) -> Option<u64> {
        let next = self
            .stack_tcbs(r)
            .map(|o| o.tcb)
            .filter(|&o| o > top)
            .min()?;
        Some(top.saturating_add(self.tcb_size).saturating_sub(next - top))
    }

    /// Thread whose stack holds `addr` in an unnamed or heap mapping `r` outside every
    /// TCB and static TLS ([`Self::tcb_hit`] and [`Self::tls_hit`] go first), in order:
    /// from its sp (less the red zone) up to its TCB; below the TCB of a thread whose sp
    /// is off its stack ([`Self::off_stack_hit`], a guess); above the greatest sp at or
    /// below `addr` when that thread's TCB is unknown (a guess); else the unused part of
    /// the nearest stack above, down to its [`Self::floor`]. `guarded`: `r` starts right
    /// above a no-access mapping.
    fn stack_hit(&self, addr: u64, r: &MemRegion, guarded: bool) -> Option<StackHit> {
        let stacks = self.in_region(r);
        let bounded = stacks
            .iter()
            .filter(|t| t.top_in(r).is_some_and(|top| addr < top))
            .filter(|t| addr.saturating_add(RED_ZONE) >= t.sp)
            .max_by_key(|t| t.sp);
        if let Some(t) = bounded {
            return Some(StackHit::of(t, false));
        }
        if let Some(hit) = self.off_stack_hit(addr, r, guarded) {
            return Some(hit);
        }
        let below = stacks.iter().filter(|t| t.sp <= addr).max_by_key(|t| t.sp);
        if let Some(t) = below.filter(|t| t.top_in(r).is_none()) {
            return Some(StackHit::of(t, true));
        }
        let above = stacks.iter().filter(|t| t.sp > addr).min_by_key(|t| t.sp)?;
        if addr < self.floor(above, below, r, guarded) {
            return None;
        }
        Some(StackHit::of(
            above,
            stacks.len() > 1 || above.top_in(r).is_none(),
        ))
    }

    /// A glibc thread whose sp is off its stack (a handler on its sigaltstack) keeps the stack
    /// below its TCB in an unnamed mapping `r`, where its interrupted frames are: below
    /// the nearest such TCB above `addr`, down to the end of any other TCB or the
    /// greatest other sp below it, one slice below the end of its TCB
    /// ([`Self::slice_bottom`]), or the start of a guarded `r` when nothing else is
    /// below. How deep the frames go is unknown, so the hit is a guess.
    fn off_stack_hit(&self, addr: u64, r: &MemRegion, guarded: bool) -> Option<StackHit> {
        if !r.path.is_empty() {
            return None;
        }
        let t = self
            .stack_tcbs(r)
            .filter(|t| t.glibc && !(r.contains(t.sp) && t.sp <= t.tcb) && addr < t.tcb)
            .min_by_key(|t| t.tcb)?;
        let sp_below = self
            .in_region(r)
            .into_iter()
            .filter(|o| o.tid != t.tid && o.sp < t.tcb)
            .map(|o| o.sp)
            .max();
        let lower = self.tcb_end_below(t.tcb, r, t.tid).max(sp_below);
        let bottom = match self.slice_bottom(t.tcb, r) {
            Some(b) => b,
            None if guarded && lower.is_none() => r.start,
            None => 0,
        };
        if addr < lower.unwrap_or(0).max(bottom) {
            return None;
        }
        Some(StackHit {
            tid: t.tid,
            sp: t.sp,
            ambiguous: true,
            off_stack_tcb: Some(t.tcb),
        })
    }

    /// Lowest address of `t`'s stack in `r`, never inside the TCB of `below` (the thread
    /// with the next lower sp, whose TCB is known) or of any other thread below `t`'s
    /// sp. The bottom itself: when another TCB sits above `t`'s in `r`, one slice below
    /// the end of `t`'s TCB ([`Self::slice_bottom`]); else the start of `r` when `t` is
    /// the lowest stack and a guard sits below `r` (glibc allocates the stack block
    /// right above it); else unknown, and only `stack_cap` bounds it.
    fn floor(
        &self,
        t: &ThreadStack,
        below: Option<&ThreadStack>,
        r: &MemRegion,
        guarded: bool,
    ) -> u64 {
        let past_lower_tcb = below
            .map_or(0, |b| b.tcb.saturating_add(self.tcb_size))
            .max(self.tcb_end_below(t.sp, r, t.tid).unwrap_or(0));
        let slice_below = t.top_in(r).and_then(|top| self.slice_bottom(top, r));
        let bottom = match slice_below {
            Some(b) => b,
            None if guarded && below.is_none() => r.start,
            None => 0,
        };
        past_lower_tcb.max(bottom)
    }

    /// In the kernel-named `[stack]`: the greatest sp at or below `addr`, else the
    /// lowest sp (a guess when several threads run there).
    fn kernel_stack_hit(&self, addr: u64, r: &MemRegion) -> Option<StackHit> {
        let stacks = self.in_region(r);
        let below = stacks.iter().filter(|t| t.sp <= addr).max_by_key(|t| t.sp);
        let t = below.or_else(|| stacks.iter().min_by_key(|t| t.sp))?;
        Some(StackHit::of(t, below.is_none() && stacks.len() > 1))
    }

    /// Thread owning the lowest stack in `r`, the one a guard page below `r` protects.
    fn bottom_stack(&self, r: &MemRegion) -> Option<i32> {
        self.in_region(r)
            .into_iter()
            .min_by_key(|t| t.sp)
            .map(|t| t.tid)
    }

    /// Thread with the sp nearest `addr` among those in `r`.
    fn nearest_sp(&self, addr: u64, r: &MemRegion) -> Option<(i32, u64)> {
        self.in_region(r)
            .into_iter()
            .min_by_key(|t| t.sp.abs_diff(addr))
            .map(|t| (t.tid, t.sp))
    }
}

fn sp_relative(addr: u64, sp: u64) -> String {
    if addr >= sp {
        format!("sp+0x{:x}", addr - sp)
    } else {
        format!("0x{:x} below sp", sp - addr)
    }
}

fn executable(r: &MemRegion) -> bool {
    r.jit_like || r.perms.as_bytes().get(2) == Some(&b'x')
}

/// Classify `addr` against the target's regions, its symbols and its threads' stacks.
pub fn classify(
    addr: u64,
    regions: &[MemRegion],
    resolver: Option<&Resolver>,
    threads: &Threads<'_>,
) -> AddrClass {
    let idx = regions.iter().position(|r| r.contains(addr));
    let mut out = AddrClass {
        addr,
        addr_hex: format!("0x{addr:x}"),
        class: "unmapped",
        summary: "unmapped".into(),
        region: idx.map(|i| regions[i].clone()),
        section: None,
        symbol: None,
        thread_stack_of: None,
        tcb_of: None,
        tls_of: None,
        ambiguous: false,
        near_thread_stack: None,
        stale_perf_map: None,
    };
    // The resolver also covers a module's anonymous `.bss` tail past its file pages.
    if let Some(loc) = resolver.and_then(|r| r.locate(addr)) {
        if loc.module != PERF_MAP_MODULE {
            let section = resolver.and_then(|r| r.section_at(addr));
            let module = loc.module.rsplit('/').next().unwrap_or(&loc.module);
            out.class = "module";
            out.summary = match (&section, &loc.symbol) {
                (Some(s), Some(_)) => format!("{module} {s} {}", loc.label()),
                (Some(s), None) => format!("{module} {s} +0x{:x}", loc.offset),
                (None, _) => loc.label(),
            };
            out.section = section;
            out.symbol = Some(loc.to_json());
            return out;
        }
        // The target writes its perf map: trust a name only over mapped executable code.
        if idx.is_some_and(|i| executable(&regions[i])) {
            out.class = "jit";
            out.summary = format!("jit code {}", loc.label());
            out.symbol = Some(loc.to_json());
            return out;
        }
        out.stale_perf_map = Some(loc.label());
    }
    let Some(i) = idx else {
        if addr < NULL_PAGE_END {
            out.class = "null_page";
            out.summary = format!("null page (NULL+0x{addr:x})");
        }
        return out;
    };
    let r = &regions[i];
    let off = addr - r.start;
    let anon = r.path.is_empty();
    let guarded = i
        .checked_sub(1)
        .map(|j| &regions[j])
        .is_some_and(|g| g.end == r.start && g.perms.starts_with("---"));
    let thread_area =
        (anon || r.path == "[heap]" || r.path == "[stack]") && r.perms.starts_with('r');
    let tcb = threads.tcb_hit(addr).filter(|_| thread_area);
    let tls = threads.tls_hit(addr).filter(|_| thread_area);
    let (class, summary) = if let Some((tid, at)) = tcb {
        out.tcb_of = Some(tid);
        if r.path == "[heap]" {
            let s = format!("[heap] +0x{off:x} (TCB of thread {tid}, fs_base+0x{at:x})");
            ("heap", s)
        } else {
            ("tcb", format!("TCB of thread {tid} (fs_base+0x{at:x})"))
        }
    } else if let Some((tid, below)) = tls {
        out.tls_of = Some(tid);
        if r.path == "[heap]" {
            let s = format!("[heap] +0x{off:x} (static TLS of thread {tid}, fs_base-0x{below:x})");
            ("heap", s)
        } else {
            (
                "tls",
                format!("static TLS of thread {tid} (fs_base-0x{below:x})"),
            )
        }
    } else if r.path == "[heap]" {
        // Not below an sp: heap data under a stack buffer is not that stack.
        let hit = threads
            .stack_hit(addr, r, guarded)
            .filter(|h| addr.saturating_add(RED_ZONE) >= h.sp);
        match hit {
            Some(h) => {
                out.thread_stack_of = Some(h.tid);
                out.ambiguous = h.ambiguous;
                let at = sp_relative(addr, h.sp);
                let s = format!("[heap] +0x{off:x} (stack of thread {}, {at})", h.tid);
                ("heap", s)
            }
            None => ("heap", format!("[heap] +0x{off:x}")),
        }
    } else if r.path == "[stack]" {
        // The kernel names the main stack, so distance from sp does not matter.
        match threads.kernel_stack_hit(addr, r) {
            Some(h) => {
                out.thread_stack_of = Some(h.tid);
                out.ambiguous = h.ambiguous;
                let at = sp_relative(addr, h.sp);
                ("stack", format!("stack of thread {} ({at})", h.tid))
            }
            None => ("stack", format!("[stack] +0x{off:x}")),
        }
    } else if let Some(h) = threads
        .stack_hit(addr, r, guarded)
        .filter(|h| anon && h.anchor().abs_diff(addr) <= threads.stack_cap)
    {
        out.thread_stack_of = Some(h.tid);
        out.ambiguous = h.ambiguous;
        let at = h.position(addr);
        ("stack", format!("stack of thread {} ({at})", h.tid))
    } else if anon && r.perms.starts_with("---") {
        let above = regions.get(i + 1).filter(|n| n.start == r.end);
        match above.filter(|n| n.path == "[stack]" || threads.bottom_stack(n).is_some()) {
            Some(n) => {
                out.thread_stack_of = threads.bottom_stack(n);
                let whose = match out.thread_stack_of {
                    Some(tid) => format!("thread {tid} stack"),
                    None => "[stack]".to_string(),
                };
                ("guard", format!("guard page below {whose}"))
            }
            None => ("no_access", format!("no-access anon mapping +0x{off:x}")),
        }
    } else if r.jit_like {
        ("jit", format!("jit code {} +0x{off:x}", r.perms))
    } else if anon {
        match threads.nearest_sp(addr, r) {
            Some((tid, sp)) => {
                out.near_thread_stack = Some(tid);
                let s = format!(
                    "anon {} +0x{off:x} (outside thread {tid} stack, {})",
                    r.perms,
                    sp_relative(addr, sp)
                );
                ("anon", s)
            }
            None => ("anon", format!("anon {} +0x{off:x}", r.perms)),
        }
    } else if r.path.starts_with('[') {
        ("special", format!("{} +0x{off:x}", r.path))
    } else {
        file_backed(r, off)
    };
    out.class = class;
    out.summary = summary;
    out
}

/// Named mappings outside every ELF module. A `(deleted)` path has no file left to
/// hold an offset into, so none is reported.
fn file_backed(r: &MemRegion, off: u64) -> (&'static str, String) {
    let path = r.path.strip_suffix(DELETED).unwrap_or(&r.path);
    if path == "/dev/zero" {
        // MAP_SHARED | MAP_ANONYMOUS is backed by an unlinked shmem file named so.
        ("shared_anon", format!("shared anon {} +0x{off:x}", r.perms))
    } else if let Some(key) = path.strip_prefix("/SYSV") {
        ("sysv_shm", format!("SysV shm key 0x{key} +0x{off:x}"))
    } else if let Some(name) = path.strip_prefix("/memfd:") {
        ("memfd", format!("memfd:{name} +0x{off:x}"))
    } else if r.path.ends_with(DELETED) {
        let file = r.path.rsplit('/').next().unwrap_or(&r.path);
        ("file", format!("{file} +0x{off:x}"))
    } else {
        let file = r.path.rsplit('/').next().unwrap_or(&r.path);
        ("file", format!("{file} file offset 0x{:x}", r.offset + off))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::parse_maps_text;

    const MAPS: &str = "\
55d0c0000000-55d0c0021000 rw-p 00000000 00:00 0 [heap]
7f0000000000-7f0000001000 ---p 00000000 00:00 0
7f0000001000-7f0000801000 rw-p 00000000 00:00 0
7f0000900000-7f0000901000 ---p 00000000 00:00 0
7f0000a00000-7f0000a01000 rwxp 00000000 00:00 0
7f0000b00000-7f0000b02000 r--p 00002000 08:01 42 /data/blob.bin
7f0000c00000-7f0000c01000 rw-s 00000000 00:01 5120 /dev/zero (deleted)
7f0000c10000-7f0000c11000 rw-s 00000000 00:01 7 /SYSV0000162e (deleted)
7f0000c20000-7f0000c21000 rw-s 00003000 00:01 8 /memfd:ring (deleted)
7f0000c30000-7f0000c31000 r--p 00004000 08:01 9 /tmp/gone.dat (deleted)
7f0000d00000-7f0000d01000 rw-p 00000000 00:00 0
7f0001000000-7f0003000000 rw-p 00000000 00:00 0
7f0004000000-7f0004100000 rw-p 00000000 00:00 0
7f0005000000-7f0005001000 ---p 00000000 00:00 0
7f0005001000-7f0005200000 rw-p 00000000 00:00 0
7f0006000000-7f0006001000 ---p 00000000 00:00 0
7f0006001000-7f0006101000 rw-p 00000000 00:00 0
7f0006f00000-7f0006f08000 rw-p 00000000 00:00 0
7f0007000000-7f0007001000 ---p 00000000 00:00 0
7f0007001000-7f0007101000 rw-p 00000000 00:00 0
7ffc00000000-7ffc00021000 rw-p 00000000 00:00 0 [stack]
7ffc00100000-7ffc00102000 r-xp 00000000 00:00 0 [vdso]
";

    const fn t(tid: i32, sp: u64, tcb: u64) -> ThreadStack {
        ThreadStack {
            tid,
            sp,
            tcb,
            tls: 0,
            glibc: true,
        }
    }

    const fn with_tls(t: ThreadStack, tls: u64) -> ThreadStack {
        ThreadStack { tls, ..t }
    }

    /// 100 is the main thread (TCB and static TLS outside `[stack]`), 101 a glibc thread. 102-104 run
    /// on custom stacks carved from one 32 MiB mmap (one VMA): 102 and 103 in adjacent
    /// 1 MiB slices at the bottom with their TCBs at each slice's top, then unrelated
    /// memory up to 104, whose TCB is unknown. 105 runs on a stack malloc'd in [heap].
    /// 106 and 107 run on the middle two 256 KiB slices of a 1 MiB mmap, unrelated memory
    /// merged below and above, each TCB (0x940 bytes) at the top of its slice. 108 runs
    /// on a glibc stack above a guard; 109 and 110 on 256 KiB slices of an mmap the
    /// kernel merged on top of it, one unrelated slice above 108's TCB. 111 and 112 run
    /// on the top two of four 256 KiB slices of an mmap with a guard page below it. 113
    /// runs a handler on a sigaltstack mmap'd apart from its glibc stack, whose top holds
    /// its static TLS and TCB.
    const STACKS: &[ThreadStack] = &[
        with_tls(t(100, 0x7ffc_0002_0000, 0x7f00_00d0_0800), 0x7f00_00d0_0700),
        t(101, 0x7f00_0080_0000, 0x7f00_0080_0f00),
        t(102, 0x7f00_010f_0000, 0x7f00_010f_f000),
        t(103, 0x7f00_011f_0000, 0x7f00_011f_f000),
        t(104, 0x7f00_02ff_0000, 0),
        t(105, 0x55d0_c001_0000, 0x55d0_c001_1000),
        t(106, 0x7f00_0407_0000, 0x7f00_0407_f6c0),
        t(107, 0x7f00_040b_0000, 0x7f00_040b_f6c0),
        t(108, 0x7f00_0508_0000, 0x7f00_050f_f6c0),
        t(109, 0x7f00_0517_0000, 0x7f00_0517_f6c0),
        t(110, 0x7f00_051b_0000, 0x7f00_051b_f6c0),
        t(111, 0x7f00_060b_0000, 0x7f00_060c_06c0),
        t(112, 0x7f00_060f_0000, 0x7f00_0610_06c0),
        with_tls(t(113, 0x7f00_06f0_7000, 0x7f00_0710_06c0), 0x7f00_0710_0600),
    ];

    fn class_of(addr: u64) -> AddrClass {
        class_among(addr, STACKS)
    }

    fn class_among(addr: u64, stacks: &[ThreadStack]) -> AddrClass {
        let regions = parse_maps_text(MAPS);
        let threads = Threads {
            stacks,
            stack_cap: 1 << 20,
            tcb_size: DEFAULT_TCB_SIZE,
            main: 100,
        };
        classify(addr, &regions, None, &threads)
    }

    #[test]
    fn classifies_heap_stacks_guard_and_null() {
        let heap = class_of(0x55d0_c000_3a10);
        assert_eq!(
            (heap.class, heap.summary.as_str()),
            ("heap", "[heap] +0x3a10")
        );
        assert_eq!(heap.thread_stack_of, None);

        let local = class_of(0x7f00_0080_0018);
        assert_eq!(local.class, "stack");
        assert_eq!(local.thread_stack_of, Some(101));
        assert_eq!(local.summary, "stack of thread 101 (sp+0x18)");

        let main = class_of(0x7ffc_0001_fff8);
        assert_eq!(main.thread_stack_of, Some(100));
        assert_eq!(main.summary, "stack of thread 100 (0x8 below sp)");
        assert!(!main.ambiguous);

        let guard = class_of(0x7f00_0000_0ff8);
        assert_eq!(guard.class, "guard");
        assert_eq!(guard.summary, "guard page below thread 101 stack");
        assert_eq!(guard.thread_stack_of, Some(101));

        let null = class_of(8);
        assert_eq!(
            (null.class, null.summary.as_str()),
            ("null_page", "null page (NULL+0x8)")
        );
        assert!(null.region.is_none());
    }

    #[test]
    fn merged_custom_stacks_are_bounded_by_each_tcb() {
        let lo = class_of(0x7f00_010f_0044);
        assert_eq!((lo.class, lo.thread_stack_of), ("stack", Some(102)));
        assert_eq!(lo.summary, "stack of thread 102 (sp+0x44)");
        assert!(!lo.ambiguous);
        let hi = class_of(0x7f00_011f_0044);
        assert_eq!(hi.summary, "stack of thread 103 (sp+0x44)");
        let red_zone = class_of(0x7f00_011e_fff8);
        assert_eq!(red_zone.thread_stack_of, Some(103));

        // Above 103's TCB: unrelated memory merged into the VMA, not its stack.
        let extra = class_of(0x7f00_0120_0100);
        assert_eq!(extra.class, "anon", "{extra:?}");
        assert_eq!(extra.thread_stack_of, None);
        assert_eq!(extra.near_thread_stack, Some(103));

        // Below every sp in the VMA: the nearest one above, flagged as a guess.
        let low = class_of(0x7f00_010e_0000);
        assert_eq!((low.class, low.thread_stack_of), ("stack", Some(102)));
        assert!(low.ambiguous, "{low:?}");

        // No usable TCB: the greatest sp below, flagged as a guess.
        let top = class_of(0x7f00_02ff_0100);
        assert_eq!((top.class, top.thread_stack_of), ("stack", Some(104)));
        assert!(top.ambiguous, "{top:?}");
    }

    #[test]
    fn tcbs_are_named_and_stacks_without_a_guard_are_bounded_from_below() {
        // #538: struct pthread above fs_base at the top of a default stack mapping.
        let top = class_of(0x7f00_0080_0f80);
        assert_eq!((top.class, top.tcb_of), ("tcb", Some(101)), "{top:?}");
        assert_eq!(top.summary, "TCB of thread 101 (fs_base+0x80)");
        assert_eq!(top.thread_stack_of, None);
        // The TCB starts exactly at fs_base and ends tcb_size later.
        for (addr, at) in [(0x7f00_0407_f6c0, 0), (0x7f00_0407_f6c0 + 0x93f, 0x93f)] {
            let c = class_of(addr);
            assert_eq!((c.class, c.tcb_of), ("tcb", Some(106)), "{c:?}");
            assert_eq!(c.summary, format!("TCB of thread 106 (fs_base+0x{at:x})"));
        }
        assert_eq!(class_of(0x7f00_0407_f6bf).thread_stack_of, Some(106));
        // The main thread's sp is in [stack], its TCB in an anonymous mapping elsewhere.
        let main = class_of(0x7f00_00d0_0810);
        assert_eq!((main.class, main.tcb_of), ("tcb", Some(100)), "{main:?}");
        assert_eq!(main.near_thread_stack, None);

        // Unrelated memory merged below the pair is one slice below 106's TCB.
        let under = class_of(0x7f00_0400_0100);
        assert_eq!(
            (under.class, under.thread_stack_of),
            ("anon", None),
            "{under:?}"
        );
        assert_eq!(under.near_thread_stack, Some(106));
        // The slice ends at the end of 106's TCB: the floor is 0x40000 below that.
        let just_under = class_of(0x7f00_0403_ff00);
        assert_eq!(just_under.thread_stack_of, None, "{just_under:?}");
        let bottom = class_of(0x7f00_0404_0100);
        assert_eq!((bottom.class, bottom.thread_stack_of), ("stack", Some(106)));
        assert!(bottom.ambiguous, "{bottom:?}");

        // 106's TCB is its own, not the unused bottom of 107's slice above it.
        let tcb = class_of(0x7f00_0407_fff0);
        assert_eq!((tcb.class, tcb.tcb_of), ("tcb", Some(106)), "{tcb:?}");
        assert_eq!(tcb.summary, "TCB of thread 106 (fs_base+0x930)");
        assert_eq!(tcb.thread_stack_of, None);
        let next = class_of(0x7f00_0408_0100);
        assert_eq!((next.class, next.thread_stack_of), ("stack", Some(107)));
        assert_eq!(next.tcb_of, None);

        // Slices merged on top of a guarded glibc stack: the slice between 108's TCB and
        // 109's is nobody's.
        let gap = class_of(0x7f00_0510_0100);
        assert_eq!((gap.class, gap.thread_stack_of), ("anon", None), "{gap:?}");
        let slice = class_of(0x7f00_0514_0100);
        assert_eq!(slice.thread_stack_of, Some(109), "{slice:?}");

        // A guard below a sliced buffer does not make its unused lower slices a stack.
        for addr in [0x7f00_0600_2000, 0x7f00_0604_2000] {
            let c = class_of(addr);
            assert_eq!((c.class, c.thread_stack_of), ("anon", None), "{c:?}");
        }
        let low = class_of(0x7f00_0608_2000);
        assert_eq!(low.thread_stack_of, Some(111), "{low:?}");
    }

    #[test]
    fn static_tls_is_named_and_a_stack_stays_its_threads_while_sp_is_elsewhere() {
        // #564: the main thread's static TLS, right below its fs_base; below that, its
        // TCB tops no stack, so plain anon.
        let tls = class_of(0x7f00_00d0_07f0);
        assert_eq!((tls.class, tls.tls_of), ("tls", Some(100)), "{tls:?}");
        assert_eq!(tls.summary, "static TLS of thread 100 (fs_base-0x10)");
        assert_eq!((tls.thread_stack_of, tls.tcb_of), (None, None));
        let lowest = class_of(0x7f00_00d0_0700);
        assert_eq!(lowest.tls_of, Some(100), "{lowest:?}");
        let under = class_of(0x7f00_00d0_06f8);
        assert_eq!(
            (under.class, under.tls_of, under.thread_stack_of),
            ("anon", None, None),
            "{under:?}"
        );

        // 113 runs on its sigaltstack: its regular stack still holds its interrupted
        // frames, a guess down to the guard.
        for addr in [0x7f00_0710_05f8, 0x7f00_0700_1000] {
            let c = class_of(addr);
            assert_eq!((c.class, c.thread_stack_of), ("stack", Some(113)), "{c:?}");
            assert!(c.ambiguous, "{c:?}");
        }
        assert_eq!(
            class_of(0x7f00_0710_0500).summary,
            "stack of thread 113 (0x1c0 below fs_base, sp off this stack)"
        );
        let tls = class_of(0x7f00_0710_0680);
        assert_eq!((tls.class, tls.tls_of), ("tls", Some(113)), "{tls:?}");
        assert_eq!(tls.summary, "static TLS of thread 113 (fs_base-0x40)");
        assert_eq!(class_of(0x7f00_0710_06c0).tcb_of, Some(113));
        // The sigaltstack it runs on is the stack it is on now.
        let alt = class_of(0x7f00_06f0_7010);
        assert_eq!((alt.class, alt.thread_stack_of), ("stack", Some(113)));
        assert_eq!(alt.summary, "stack of thread 113 (sp+0x10)");

        // fs_base that is no glibc TCB (musl, a coroutine runtime): no stack below it
        // while sp is elsewhere.
        let foreign: Vec<_> = STACKS
            .iter()
            .map(|&s| ThreadStack {
                glibc: s.tid != 113,
                tls: 0,
                ..s
            })
            .collect();
        let c = class_among(0x7f00_0710_0500, &foreign);
        assert_eq!((c.class, c.thread_stack_of), ("anon", None), "{c:?}");
    }

    #[test]
    fn stack_inside_heap_stays_heap_and_names_the_thread() {
        let local = class_of(0x55d0_c001_0020);
        assert_eq!(local.class, "heap");
        assert_eq!(local.thread_stack_of, Some(105));
        assert_eq!(
            local.summary,
            "[heap] +0x10020 (stack of thread 105, sp+0x20)"
        );
        assert!(!local.ambiguous);
        let at_fs_base = class_of(0x55d0_c001_1000);
        assert_eq!(at_fs_base.tcb_of, Some(105), "{at_fs_base:?}");
        let tcb = class_of(0x55d0_c001_1100);
        assert_eq!((tcb.class, tcb.tcb_of), ("heap", Some(105)), "{tcb:?}");
        assert_eq!(
            tcb.summary,
            "[heap] +0x11100 (TCB of thread 105, fs_base+0x100)"
        );
        assert_eq!(tcb.thread_stack_of, None);
        // Above its TCB, below its sp, and the last heap byte: plain heap.
        for addr in [0x55d0_c001_1a00, 0x55d0_c000_f000, 0x55d0_c002_0fff] {
            let c = class_of(addr);
            assert_eq!((c.class, c.thread_stack_of), ("heap", None), "{c:?}");
        }
    }

    #[test]
    fn shared_memory_and_deleted_files_report_no_file_offset() {
        let shared = class_of(0x7f00_00c0_0010);
        assert_eq!(
            (shared.class, shared.summary.as_str()),
            ("shared_anon", "shared anon rw-s +0x10")
        );
        let sysv = class_of(0x7f00_00c1_0010);
        assert_eq!(
            (sysv.class, sysv.summary.as_str()),
            ("sysv_shm", "SysV shm key 0x0000162e +0x10")
        );
        let memfd = class_of(0x7f00_00c2_0010);
        assert_eq!(
            (memfd.class, memfd.summary.as_str()),
            ("memfd", "memfd:ring +0x10")
        );
        let gone = class_of(0x7f00_00c3_0010);
        assert_eq!(
            (gone.class, gone.summary.as_str()),
            ("file", "gone.dat (deleted) +0x10")
        );
    }

    #[test]
    fn classifies_other_regions() {
        assert_eq!(class_of(0x7f00_0090_0010).class, "no_access");
        assert_eq!(class_of(0x7f00_00a0_0010).class, "jit");
        assert_eq!(class_of(0x7ffc_0010_0010).summary, "[vdso] +0x10");
        assert_eq!(
            class_of(0x7f00_00b0_0010).summary,
            "blob.bin file offset 0x2010"
        );
        let gap = class_of(0x6000_0000_0000);
        assert_eq!((gap.class, gap.summary.as_str()), ("unmapped", "unmapped"));
    }
}
