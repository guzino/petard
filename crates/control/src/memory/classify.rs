// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `addr_info`: what a raw address is. Module image (section and symbol), heap, the
//! stack of which thread, the guard page below a stack, JIT code, anonymous memory,
//! the null page, or unmapped.

use super::MemRegion;
use crate::symbols::Resolver;
use serde::Serialize;
use serde_json::Value;

/// Addresses below this sit in the null page: `vm.mmap_min_addr` keeps them unmapped.
const NULL_PAGE_END: u64 = 0x10000;

#[derive(Debug, Clone, Serialize)]
pub struct AddrClass {
    pub addr: u64,
    pub addr_hex: String,
    /// `module`, `heap`, `stack`, `guard`, `no_access`, `jit`, `anon`, `special`,
    /// `file`, `null_page` or `unmapped`.
    pub class: &'static str,
    pub summary: String,
    pub region: Option<MemRegion>,
    pub section: Option<String>,
    /// `Location::to_json` of the covering symbol, for module addresses.
    pub symbol: Option<Value>,
    pub thread_stack_of: Option<i32>,
}

/// Classify `addr` against the target's regions, its symbols, and the stack pointer of
/// each traced thread (`(tid, rsp)`).
pub fn classify(
    addr: u64,
    regions: &[MemRegion],
    resolver: Option<&Resolver>,
    thread_sps: &[(i32, u64)],
) -> AddrClass {
    let idx = regions.iter().position(|r| r.contains(addr));
    let region = idx.map(|i| &regions[i]);
    let mut out = AddrClass {
        addr,
        addr_hex: format!("0x{addr:x}"),
        class: "unmapped",
        summary: "unmapped".into(),
        region: region.cloned(),
        section: None,
        symbol: None,
        thread_stack_of: None,
    };
    // The resolver also covers a module's anonymous `.bss` tail past its file pages.
    if let Some(loc) = resolver.and_then(|r| r.locate(addr)) {
        let section = resolver.and_then(|r| r.section_at(addr));
        let module = loc.module.rsplit('/').next().unwrap_or(&loc.module);
        out.class = "module";
        out.summary = match &section {
            Some(s) => format!("{module} {s} {}", loc.label()),
            None => format!("{module} {}", loc.label()),
        };
        out.section = section;
        out.symbol = Some(loc.to_json());
        return out;
    }
    let Some((i, r)) = idx.zip(region) else {
        if addr < NULL_PAGE_END {
            out.class = "null_page";
            out.summary = format!("null page (NULL+0x{addr:x})");
        }
        return out;
    };
    let off = addr - r.start;
    let stack_owner = |r: &MemRegion| {
        thread_sps
            .iter()
            .find(|(_, sp)| r.contains(*sp))
            .map(|(tid, _)| *tid)
    };
    let is_stack = |r: &MemRegion| r.path == "[stack]" || stack_owner(r).is_some();
    let (class, summary) = if r.path == "[heap]" {
        ("heap", format!("[heap] +0x{off:x}"))
    } else if is_stack(r) {
        let owner = stack_owner(r);
        out.thread_stack_of = owner;
        let sp = owner.and_then(|tid| thread_sps.iter().find(|(t, _)| *t == tid));
        let who = match owner {
            Some(tid) => format!("stack of thread {tid}"),
            None => "[stack]".to_string(),
        };
        let at = match sp {
            Some((_, sp)) if addr >= *sp => format!("sp+0x{:x}", addr - sp),
            Some((_, sp)) => format!("0x{:x} below sp", sp - addr),
            None => format!("+0x{off:x}"),
        };
        ("stack", format!("{who} ({at})"))
    } else if r.perms.starts_with("---") && r.path.is_empty() {
        match regions
            .get(i + 1)
            .filter(|next| next.start == r.end && is_stack(next))
        {
            Some(next) => {
                out.thread_stack_of = stack_owner(next);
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
    } else if r.path.starts_with('[') {
        ("special", format!("{} +0x{off:x}", r.path))
    } else if r.path.is_empty() {
        ("anon", format!("anon {} +0x{off:x}", r.perms))
    } else {
        let file = r.path.rsplit('/').next().unwrap_or(&r.path);
        ("file", format!("{file} file offset 0x{:x}", r.offset + off))
    };
    out.class = class;
    out.summary = summary;
    out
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
7ffc00000000-7ffc00021000 rw-p 00000000 00:00 0 [stack]
7ffc00100000-7ffc00102000 r-xp 00000000 00:00 0 [vdso]
";

    fn class_of(addr: u64) -> AddrClass {
        let regions = parse_maps_text(MAPS);
        classify(
            addr,
            &regions,
            None,
            &[(100, 0x7ffc_0002_0000), (101, 0x7f00_0080_0000)],
        )
    }

    #[test]
    fn classifies_heap_stacks_guard_and_null() {
        let heap = class_of(0x55d0_c000_3a10);
        assert_eq!(
            (heap.class, heap.summary.as_str()),
            ("heap", "[heap] +0x3a10")
        );

        let local = class_of(0x7f00_0080_0018);
        assert_eq!(local.class, "stack");
        assert_eq!(local.thread_stack_of, Some(101));
        assert_eq!(local.summary, "stack of thread 101 (sp+0x18)");

        let main = class_of(0x7ffc_0001_fff8);
        assert_eq!(main.thread_stack_of, Some(100));
        assert_eq!(main.summary, "stack of thread 100 (0x8 below sp)");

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
