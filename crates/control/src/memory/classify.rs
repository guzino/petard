// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `addr_info`: what a raw address is. Module image (section and symbol), heap, the
//! stack of which thread, the guard page below a stack, shared memory, JIT code,
//! anonymous memory, the null page, or unmapped.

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
const DELETED: &str = " (deleted)";

#[derive(Debug, Clone, Serialize)]
pub struct AddrClass {
    pub addr: u64,
    pub addr_hex: String,
    /// `module`, `heap`, `stack`, `guard`, `no_access`, `shared_anon`, `sysv_shm`,
    /// `memfd`, `jit`, `anon`, `special`, `file`, `null_page` or `unmapped`.
    pub class: &'static str,
    pub summary: String,
    pub region: Option<MemRegion>,
    pub section: Option<String>,
    /// `Location::to_json` of the covering symbol, for module addresses.
    pub symbol: Option<Value>,
    pub thread_stack_of: Option<i32>,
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

/// One traced thread: its sp and its TCB (`fs_base`). glibc puts the TCB
/// (`struct pthread`) at the top of every thread stack, default or user-supplied.
#[derive(Debug, Clone, Copy)]
pub struct ThreadStack {
    pub tid: i32,
    pub sp: u64,
    pub tcb: u64,
}

impl ThreadStack {
    /// The TCB bounds the stack from above when it sits above sp in the same mapping.
    fn top_in(&self, r: &MemRegion) -> Option<u64> {
        (self.tcb >= self.sp && r.contains(self.tcb)).then_some(self.tcb)
    }
}

/// The traced threads and the largest stack one can have.
pub struct Threads<'a> {
    pub stacks: &'a [ThreadStack],
    pub stack_cap: u64,
}

/// The thread whose stack holds `addr` inside `r`.
struct StackHit {
    tid: i32,
    sp: u64,
    ambiguous: bool,
}

impl StackHit {
    fn of(t: &ThreadStack, ambiguous: bool) -> Self {
        Self {
            tid: t.tid,
            sp: t.sp,
            ambiguous,
        }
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

    /// Thread whose stack holds `addr` in an unnamed or heap mapping `r`, in order:
    /// between its sp (less the red zone) and its TCB; above the greatest sp at or below
    /// `addr` when that thread's TCB is unknown (a guess); else, below every such sp,
    /// the unused part of the nearest stack above.
    fn stack_hit(&self, addr: u64, r: &MemRegion) -> Option<StackHit> {
        let stacks = self.in_region(r);
        let bounded = stacks
            .iter()
            .filter(|t| t.top_in(r).is_some_and(|top| addr <= top))
            .filter(|t| addr.saturating_add(RED_ZONE) >= t.sp)
            .max_by_key(|t| t.sp);
        if let Some(t) = bounded {
            return Some(StackHit::of(t, false));
        }
        let below = stacks.iter().filter(|t| t.sp <= addr).max_by_key(|t| t.sp);
        if let Some(t) = below.filter(|t| t.top_in(r).is_none()) {
            return Some(StackHit::of(t, true));
        }
        let above = stacks.iter().filter(|t| t.sp > addr).min_by_key(|t| t.sp)?;
        Some(StackHit::of(
            above,
            stacks.len() > 1 || above.top_in(r).is_none(),
        ))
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
    let (class, summary) = if r.path == "[heap]" {
        // Not below an sp: heap data under a stack buffer is not that stack.
        let hit = threads
            .stack_hit(addr, r)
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
        .stack_hit(addr, r)
        .filter(|h| anon && h.sp.abs_diff(addr) <= threads.stack_cap)
    {
        out.thread_stack_of = Some(h.tid);
        out.ambiguous = h.ambiguous;
        let at = sp_relative(addr, h.sp);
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
7f0001000000-7f0003000000 rw-p 00000000 00:00 0
7ffc00000000-7ffc00021000 rw-p 00000000 00:00 0 [stack]
7ffc00100000-7ffc00102000 r-xp 00000000 00:00 0 [vdso]
";

    const fn t(tid: i32, sp: u64, tcb: u64) -> ThreadStack {
        ThreadStack { tid, sp, tcb }
    }

    /// 100 is the main thread (TCB outside `[stack]`), 101 a glibc thread. 102-104 run
    /// on custom stacks carved from one 32 MiB mmap (one VMA): 102 and 103 in adjacent
    /// 1 MiB slices at the bottom with their TCBs at each slice's top, then unrelated
    /// memory up to 104, whose TCB is unknown. 105 runs on a stack malloc'd in [heap].
    const STACKS: &[ThreadStack] = &[
        t(100, 0x7ffc_0002_0000, 0x7f00_00d0_0000),
        t(101, 0x7f00_0080_0000, 0x7f00_0080_0f00),
        t(102, 0x7f00_010f_0000, 0x7f00_010f_f000),
        t(103, 0x7f00_011f_0000, 0x7f00_011f_f000),
        t(104, 0x7f00_02ff_0000, 0),
        t(105, 0x55d0_c001_0000, 0x55d0_c001_1000),
    ];

    fn class_of(addr: u64) -> AddrClass {
        let regions = parse_maps_text(MAPS);
        let threads = Threads {
            stacks: STACKS,
            stack_cap: 1 << 20,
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
    fn stack_inside_heap_stays_heap_and_names_the_thread() {
        let local = class_of(0x55d0_c001_0020);
        assert_eq!(local.class, "heap");
        assert_eq!(local.thread_stack_of, Some(105));
        assert_eq!(
            local.summary,
            "[heap] +0x10020 (stack of thread 105, sp+0x20)"
        );
        assert!(!local.ambiguous);
        // Above its TCB, below its sp, and the last heap byte: plain heap.
        for addr in [0x55d0_c001_1100, 0x55d0_c000_f000, 0x55d0_c002_0fff] {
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
