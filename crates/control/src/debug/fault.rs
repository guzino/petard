// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `stop_reason.fault` (#504): what a SIGSEGV, SIGBUS, SIGILL or SIGFPE stop means for
//! memory. The faulting address, the access the instruction made (read or write, size,
//! operand, effective address from the registers), what lives at the address (NULL
//! page, unmapped, a stack guard, read-only image data, ...) and a software breakpoint
//! planted inside the instruction.

use super::*;
use crate::disasm::{self, MemAccess};
use crate::memory::classify::AddrClass;

/// Addresses below this sit in the null page (`vm.mmap_min_addr`).
const NULL_PAGE_END: u64 = 0x10000;
/// How far below a stack a fault still counts as its overflow: the kernel's default
/// `stack_guard_gap` (256 pages) keeps other mappings that far below a growing stack.
const STACK_OVERFLOW_REACH: u64 = 256 << 12;

/// Register of `regs` by the name `disasm::fault_access` asks for.
fn reg_value(regs: &libc::user_regs_struct, name: &str) -> Option<u64> {
    Some(match name {
        "rax" => regs.rax,
        "rbx" => regs.rbx,
        "rcx" => regs.rcx,
        "rdx" => regs.rdx,
        "rsi" => regs.rsi,
        "rdi" => regs.rdi,
        "rbp" => regs.rbp,
        "rsp" => regs.rsp,
        "r8" => regs.r8,
        "r9" => regs.r9,
        "r10" => regs.r10,
        "r11" => regs.r11,
        "r12" => regs.r12,
        "r13" => regs.r13,
        "r14" => regs.r14,
        "r15" => regs.r15,
        "rip" => regs.rip,
        "fs_base" => regs.fs_base,
        "gs_base" => regs.gs_base,
        _ => return None,
    })
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

/// The mapping holding `addr`.
fn region_at(regions: &[memory::MemRegion], addr: u64) -> Option<&memory::MemRegion> {
    regions.iter().find(|r| r.start <= addr && addr < r.end)
}

/// `addr`, which no usable mapping holds (unmapped, or a `---p` guard), lies at most
/// `STACK_OVERFLOW_REACH` below the writable mapping above it (past a guard right
/// below that mapping), and the faulting thread's `rsp` is in that mapping or as near
/// `addr`: the thread ran off the bottom of its stack. Returns that mapping.
fn overflowed_stack(
    regions: &[memory::MemRegion],
    addr: u64,
    rsp: u64,
) -> Option<&memory::MemRegion> {
    if region_at(regions, addr).is_some_and(|r| !r.perms.starts_with("---")) {
        return None;
    }
    let i = regions.iter().position(|r| r.start > addr)?;
    let mut stack = &regions[i];
    if stack.perms.starts_with("---") {
        stack = regions.get(i + 1).filter(|n| n.start == stack.end)?;
    }
    let writable = stack.perms.as_bytes().get(1) == Some(&b'w');
    let near = stack.start - addr <= STACK_OVERFLOW_REACH;
    let sp_there = rsp < stack.end && rsp.abs_diff(addr) <= STACK_OVERFLOW_REACH;
    (writable && near && sp_there).then_some(stack)
}

/// `class` for an address `classify` placed in a mapping the access was allowed in.
fn region_class(c: &AddrClass) -> &'static str {
    match c.class {
        "module" => "image",
        "heap" => "heap",
        "stack" | "tcb" | "tls" => "stack",
        "file" | "shared_anon" | "sysv_shm" | "memfd" => "file",
        "guard" => "guard_page",
        "no_access" => "no_access",
        "null_page" => "null_page",
        "unmapped" => "unmapped",
        _ => "anon",
    }
}

impl DebugSession {
    /// `fault` for a `kind = "signal"` stop of thread `tid` with `siginfo` `si`, or
    /// `None` when it is no fault of an instruction (another signal, or one a process
    /// sent: `si_code <= 0`).
    pub(super) fn fault_detail(
        &mut self,
        tid: Pid,
        si: &Value,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
    ) -> Option<Value> {
        let signo = si["signo"].as_i64()? as i32;
        let code = si["code"].as_i64()? as i32;
        let memory_fault = matches!(signo, libc::SIGSEGV | libc::SIGBUS);
        if !(memory_fault || matches!(signo, libc::SIGILL | libc::SIGFPE)) || code <= 0 {
            return None;
        }
        let regs = read_user_regs(tid).ok()?;
        let rip = regs.rip;
        // BUS_ADRALN (#AC with EFLAGS.AC, a fatal split lock) and SEGV_CPERR (a shadow
        // stack violation) carry si_addr 0, not the data address: none is reported.
        let si_addr = si["addr"]
            .as_u64()
            .filter(|_| !matches!((signo, code), (libc::SIGBUS, 1) | (libc::SIGSEGV, 10)));
        let mut out = serde_json::json!({
            "code": code,
            "code_name": siginfo::code_name(signo, code),
        });
        if let Some(addr) = si_addr {
            out["addr"] = serde_json::json!(addr);
            out["addr_hex"] = serde_json::json!(hex(addr));
        }
        // Decoded with planted int3s read as their original bytes: an int3 inside the
        // instruction changed what ran, which `executed_insn` then shows.
        let original = self
            .read_code_unpatched_in(regions, rip, disasm::MAX_INSN_LEN)
            .ok()
            .and_then(|b| disasm::fault_access(&b, rip, |r| reg_value(&regs, r), si_addr));
        let len = original.as_ref().map_or(1, |(_, len, _)| *len as u64);
        let planted = self.active_slot().ok().and_then(|slot| {
            slot.breakpoints
                .values()
                .filter(|bp| {
                    bp.enabled
                        && matches!(bp.kind, BreakpointKind::Software)
                        && bp.addr > rip
                        && bp.addr < rip + len
                })
                .min_by_key(|bp| bp.id)
                .map(|bp| (bp.id, bp.addr))
        });
        let mut access = None;
        if let Some((text, _, decoded)) = &original {
            out["insn"] = serde_json::json!(text);
            access = decoded.clone();
        }
        if let Some((id, at)) = planted {
            out["planted_breakpoint"] = serde_json::json!({
                "id": id,
                "addr": at,
                "addr_hex": hex(at),
                "offset": at - rip,
            });
            let mut ran = [0u8; disasm::MAX_INSN_LEN];
            let n = (0..=disasm::MAX_INSN_LEN)
                .rev()
                .find(|&n| read_proc_mem(tid, rip, &mut ran[..n]).is_ok())
                .unwrap_or(0);
            if let Some((text, _, decoded)) =
                disasm::fault_access(&ran[..n], rip, |r| reg_value(&regs, r), si_addr)
            {
                out["executed_insn"] = serde_json::json!(text);
                access = decoded;
            }
        }
        if !memory_fault {
            // SIGILL and SIGFPE report the instruction's own address.
            if let Some(loc) = si_addr.and_then(|a| resolver.label(a)) {
                out["where"] = serde_json::json!(loc);
            }
            return Some(out);
        }
        // An instruction fetch: si_addr is the pc, or a later byte of the instruction
        // (one that straddles into the next page), where nothing executable is mapped.
        // A decoded instruction bounds it by its length; only bytes that cannot be read
        // or decoded at rip (straddling onto an unmapped page) leave the longest one.
        let insn_end = original
            .as_ref()
            .map_or(disasm::MAX_INSN_LEN, |(_, len, _)| *len) as u64;
        let fetch = si_addr.is_some_and(|a| {
            a >= rip
                && a - rip < insn_end
                && region_at(regions, a).is_none_or(|r| r.perms.as_bytes().get(2) != Some(&b'x'))
        });
        let alignment_check = signo == libc::SIGBUS && code == 1;
        if let Some(a) = access.as_ref().filter(|_| !fetch) {
            put_access(&mut out, a, si_addr, alignment_check);
        } else if fetch {
            out["access"] = serde_json::json!("exec");
        }
        let effective = access.as_ref().and_then(|a| a.effective_addr);
        let Some(addr) = si_addr.or(if fetch { None } else { effective }) else {
            return Some(out);
        };
        let (class, place) = self.fault_class(addr, &out, &regs, tid, regions, resolver);
        out["class"] = serde_json::json!(class);
        out["where"] = serde_json::json!(place);
        Some(out)
    }

    /// `(class, where)` of faulting address `addr`, given the access already in `out`.
    fn fault_class(
        &self,
        addr: u64,
        out: &Value,
        regs: &libc::user_regs_struct,
        tid: Pid,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
    ) -> (&'static str, String) {
        if !disasm::is_canonical(addr) {
            return (
                "non_canonical",
                format!(
                    "non-canonical address {} (no mapping can hold it: a #GP, si_addr not reported)",
                    hex(addr)
                ),
            );
        }
        let region = region_at(regions, addr);
        if region.is_none() && addr < NULL_PAGE_END {
            return ("null_page", format!("NULL+0x{addr:x}"));
        }
        let classified = self.classify_with(addr, regions, resolver).ok();
        if let Some(stack) = overflowed_stack(regions, addr, regs.rsp) {
            let whose = if stack.path == "[stack]" {
                "[stack]".to_string()
            } else {
                format!("the stack of thread {}", tid.as_raw())
            };
            let guard = if region.is_some() { "guard page, " } else { "" };
            let place = format!("{guard}0x{:x} below {whose}", stack.start - addr);
            return ("stack_overflow", place);
        }
        let Some(r) = region else {
            return ("unmapped", unmapped_where(regions, addr));
        };
        let summary = classified
            .as_ref()
            .map_or_else(|| format!("{} {}", r.perms, r.path), |c| c.summary.clone());
        let perms = r.perms.as_bytes();
        let allows = |i: usize, c: u8| perms.get(i) == Some(&c);
        let class = match out["access"].as_str() {
            _ if r.perms.starts_with("---") => {
                if classified.as_ref().is_some_and(|c| c.class == "guard") {
                    "guard_page"
                } else {
                    "no_access"
                }
            }
            Some("exec") if !allows(2, b'x') => "no_exec",
            Some("write" | "read_write") if !allows(1, b'w') => "read_only",
            Some("read" | "read_write") if !allows(0, b'r') => "no_access",
            _ => classified.as_ref().map_or("anon", region_class),
        };
        (class, summary)
    }
}

/// `where` of an unmapped address: its distance from the mappings on either side.
fn unmapped_where(regions: &[memory::MemRegion], addr: u64) -> String {
    let below = regions.iter().rev().find(|r| r.end <= addr);
    let above = regions.iter().find(|r| r.start > addr);
    let name = |r: &memory::MemRegion| {
        if r.path.is_empty() {
            format!("anon {}", r.perms)
        } else {
            r.path.rsplit('/').next().unwrap_or(&r.path).to_string()
        }
    };
    let mut parts = Vec::new();
    if let Some(b) = below {
        parts.push(format!(
            "0x{:x} past the end of {} ({})",
            addr - b.end,
            name(b),
            hex(b.start)
        ));
    }
    if let Some(a) = above {
        parts.push(format!(
            "0x{:x} below {} ({})",
            a.start - addr,
            name(a),
            hex(a.start)
        ));
    }
    if parts.is_empty() {
        "unmapped".into()
    } else {
        format!("unmapped: {}", parts.join(", "))
    }
}

/// The access fields of `fault`: `access`, `size`, `operand`, `base_reg` / `base_value`,
/// `index_reg` / `index_value` / `scale`, `effective_addr` and, when that is not
/// `si_addr`'s, `effective_addr_note` (`addr` stays the kernel's `si_addr`).
/// `alignment_note` only where misalignment is the cause: a BUS_ADRALN
/// (`alignment_check`) whose operand is not naturally aligned, or a fault without
/// `si_addr` (`SI_KERNEL`, a #GP) at a canonical address that misses the alignment the
/// instruction itself demands (`movaps`, `vmovdqa`, `fxsave`, ...).
fn put_access(out: &mut Value, a: &MemAccess, si_addr: Option<u64>, alignment_check: bool) {
    out["access"] = serde_json::json!(a.access);
    if let Some(size) = a.size {
        out["size"] = serde_json::json!(size);
    }
    out["operand"] = serde_json::json!(a.operand);
    if let Some((name, v)) = a.base {
        out["base_reg"] = serde_json::json!(name);
        out["base_value"] = serde_json::json!(hex(v));
    }
    if let Some((name, v)) = a.index {
        out["index_reg"] = serde_json::json!(name);
        out["index_value"] = serde_json::json!(hex(v));
        out["scale"] = serde_json::json!(a.scale);
    }
    let Some(ea) = a.effective_addr else {
        return;
    };
    out["effective_addr"] = serde_json::json!(hex(ea));
    let natural = a
        .size
        .filter(|&n| n > 1 && n.is_power_of_two() && n <= 64)
        .filter(|&n| ea % n as u64 != 0);
    let demanded = a
        .align
        .filter(|&n| si_addr.is_none() && disasm::is_canonical(ea) && ea % n as u64 != 0);
    if let (true, Some(n)) = (alignment_check, natural) {
        out["alignment_note"] = serde_json::json!(format!(
            "effective_addr {} is not aligned to the operand's {n} bytes: an alignment check \
             (#AC with EFLAGS.AC set) or a split lock",
            hex(ea)
        ));
    } else if let Some(n) = demanded {
        out["alignment_note"] = serde_json::json!(format!(
            "effective_addr {} is not aligned to the {n} bytes this instruction requires \
             (#GP)",
            hex(ea)
        ));
    }
    let within = |addr: u64| addr >= ea && addr - ea < a.size.unwrap_or(1).max(1) as u64;
    if let Some(addr) = si_addr.filter(|&addr| !within(addr)) {
        out["effective_addr_note"] = serde_json::json!(format!(
            "the operand's address {} is not si_addr {}: the kernel reported another byte of \
             the access (a page boundary it crossed, a string op's element) or another access \
             of the instruction; addr is the kernel's",
            hex(ea),
            hex(addr)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::parse_maps_text;

    fn text_of(v: &Value) -> &str {
        v.as_str().unwrap_or_default()
    }

    const MAPS: &str = "\
555500000000-555500001000 r--p 00000000 08:01 42 /bin/fault
7f0000000000-7f0000001000 ---p 00000000 00:00 0
7f0000001000-7f0000801000 rw-p 00000000 00:00 0
7ffc00100000-7ffc00200000 rw-p 00000000 00:00 0 [stack]
";

    #[test]
    fn overflow_below_a_stack_or_into_its_guard() {
        let regions = parse_maps_text(MAPS);
        // Just below [stack], sp right above: the main thread's overflow.
        let s = overflowed_stack(&regions, 0x7ffc000ffff8, 0x7ffc00100000).unwrap();
        assert_eq!(s.path, "[stack]");
        // Into a thread stack's guard page.
        let s = overflowed_stack(&regions, 0x7f0000000ff8, 0x7f0000001000).unwrap();
        assert_eq!(s.start, 0x7f0000001000);
        // The sp is nowhere near: a wild pointer below the stack, no overflow.
        assert!(overflowed_stack(&regions, 0x7ffc000ffff8, 0x7f0000400000).is_none());
        // Too far below.
        assert!(overflowed_stack(&regions, 0x7ffb00000000, 0x7ffb00000008).is_none());
        // Mapped and usable: no overflow.
        assert!(overflowed_stack(&regions, 0x7f0000002000, 0x7f0000002000).is_none());
        // Below a read-only image: no stack there.
        assert!(overflowed_stack(&regions, 0x5554ffffff00, 0x5554ffffff08).is_none());
    }

    #[test]
    fn unmapped_addresses_name_their_neighbours() {
        let regions = parse_maps_text(MAPS);
        assert_eq!(
            unmapped_where(&regions, 0x7f0000802000),
            "unmapped: 0x1000 past the end of anon rw-p (0x7f0000001000), \
             0xfbff8fe000 below [stack] (0x7ffc00100000)"
        );
    }

    #[test]
    fn access_fields_keep_si_addr_and_flag_a_mismatch() {
        let a = MemAccess {
            access: "write",
            size: Some(4),
            operand: "dword ptr [rax+0x18]".into(),
            explicit: true,
            effective_addr: Some(0x18),
            base: Some(("rax", 0)),
            index: None,
            scale: 1,
            displacement: 0x18,
            align: None,
        };
        let mut out = serde_json::json!({});
        put_access(&mut out, &a, Some(0x1a), false);
        assert_eq!(out["effective_addr"], "0x18");
        assert_eq!(out["base_reg"], "rax");
        assert_eq!(out["base_value"], "0x0");
        assert!(out.get("effective_addr_note").is_none(), "{out}");
        let mut out = serde_json::json!({});
        put_access(&mut out, &a, None, true);
        assert!(out.get("alignment_note").is_none(), "{out}");
        let odd = MemAccess {
            effective_addr: Some(0x19),
            ..a.clone()
        };
        // BUS_ADRALN: a misaligned operand is the cause.
        let mut out = serde_json::json!({});
        put_access(&mut out, &odd, None, true);
        assert!(text_of(&out["alignment_note"]).contains("0x19"), "{out}");
        // A #GP of a plain mov: misalignment is not why it faulted.
        let mut out = serde_json::json!({});
        put_access(&mut out, &odd, None, false);
        assert!(out.get("alignment_note").is_none(), "{out}");
        // movaps demands 16 bytes: noted at a canonical address, never a non-canonical one.
        let movaps = MemAccess {
            size: Some(16),
            align: Some(16),
            effective_addr: Some(0x1008),
            ..a.clone()
        };
        let mut out = serde_json::json!({});
        put_access(&mut out, &movaps, None, false);
        assert!(
            text_of(&out["alignment_note"]).contains("16 bytes"),
            "{out}"
        );
        let wild = MemAccess {
            effective_addr: Some(0x8000_0000_0000_0008),
            ..movaps.clone()
        };
        let mut out = serde_json::json!({});
        put_access(&mut out, &wild, None, false);
        assert!(out.get("alignment_note").is_none(), "{out}");
        let mut out = serde_json::json!({});
        put_access(&mut out, &a, Some(0x1000), false);
        assert!(out["effective_addr_note"]
            .as_str()
            .unwrap()
            .contains("0x1000"));
    }
}
