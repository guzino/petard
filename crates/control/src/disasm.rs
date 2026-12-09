// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x86-64 instruction decoding for the `disassemble` tool (#311). Pure: bytes in,
//! instructions out; the debugger reads the bytes (breakpoints masked) and annotates them.

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Formatter, InstructionInfoFactory, IntelFormatter,
    MemorySizeOptions, Mnemonic, OpAccess, OpKind, Register, UsedMemory,
};

/// Longest x86-64 instruction; reads for `count` instructions size their window by it.
pub const MAX_INSN_LEN: usize = 15;

/// One decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insn {
    pub addr: u64,
    pub bytes: Vec<u8>,
    /// Intel syntax, e.g. `cmp r12,rbx`.
    pub text: String,
    /// Direct branch or call target, when the instruction has one.
    pub target: Option<u64>,
    /// Absolute address a `[rip+disp]` operand refers to.
    pub rip_target: Option<u64>,
    /// `call`, `jump`, `cond_jump`, `return`, `interrupt` or `None` for straight-line code.
    pub flow: Option<&'static str>,
    /// The bytes do not decode (data, or a cut-off instruction at the end of the window).
    pub invalid: bool,
}

impl Insn {
    pub fn bytes_hex(&self) -> String {
        self.bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Decodes up to `max` instructions from `bytes`, which start at runtime address `base`.
/// Stops early at the end of `bytes`; a trailing cut-off instruction is dropped rather than
/// reported as invalid, since it is only cut off by the read window.
pub fn decode(bytes: &[u8], base: u64, max: usize) -> Vec<Insn> {
    let mut decoder = Decoder::with_ip(64, bytes, base, DecoderOptions::NONE);
    let mut formatter = intel_formatter();
    let mut out = Vec::new();
    let mut insn = iced_x86::Instruction::default();
    while decoder.can_decode() && out.len() < max {
        let pos = decoder.position();
        decoder.decode_out(&mut insn);
        let len = insn.len();
        let invalid = insn.is_invalid();
        if invalid && decoder.last_error() == iced_x86::DecoderError::NoMoreBytes {
            break;
        }
        let mut text = String::new();
        if invalid {
            text.push_str("(bad)");
        } else {
            formatter.format(&insn, &mut text);
        }
        let target = match insn.op0_kind() {
            OpKind::NearBranch64 | OpKind::NearBranch32 | OpKind::NearBranch16 if !invalid => {
                Some(insn.near_branch_target())
            }
            _ => None,
        };
        let rip_target =
            (!invalid && insn.is_ip_rel_memory_operand()).then(|| insn.ip_rel_memory_address());
        let flow = if invalid {
            None
        } else {
            match insn.flow_control() {
                FlowControl::Call | FlowControl::IndirectCall => Some("call"),
                FlowControl::UnconditionalBranch | FlowControl::IndirectBranch => Some("jump"),
                FlowControl::ConditionalBranch => Some("cond_jump"),
                FlowControl::Return => Some("return"),
                FlowControl::Interrupt => Some("interrupt"),
                _ => None,
            }
        };
        // Resync one byte past an undecodable byte, as objdump's `(bad)` does.
        let end = if invalid {
            decoder
                .set_position(pos + 1)
                .expect("position inside the buffer");
            decoder.set_ip(base + pos as u64 + 1);
            pos + 1
        } else {
            pos + len
        };
        out.push(Insn {
            addr: insn.ip(),
            bytes: bytes[pos..end].to_vec(),
            text,
            target,
            rip_target,
            flow,
            invalid,
        });
    }
    out
}

/// The Intel-syntax formatter `decode` uses: objdump-like, every operand size shown,
/// every number in hex.
fn intel_formatter() -> IntelFormatter {
    let mut formatter = IntelFormatter::new();
    let o = formatter.options_mut();
    o.set_space_after_operand_separator(false);
    o.set_hex_prefix("0x");
    o.set_hex_suffix("");
    o.set_uppercase_hex(false);
    o.set_branch_leading_zeros(false);
    o.set_show_branch_size(false);
    o.set_memory_size_options(MemorySizeOptions::Always);
    o.set_small_hex_numbers_in_decimal(false);
    o.set_rip_relative_addresses(true);
    formatter
}

/// The memory access of a faulting instruction (#504): one of its memory operands,
/// explicit (`dword ptr [rax+0xc]`) or implicit (the stack slot of a `push` or `call`,
/// the `[rsi]` / `[rdi]` of a string op), and where it points with the fault's registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemAccess {
    /// `read`, `write` or `read_write` (read-modify-write, `xchg`, `cmpxchg`).
    pub access: &'static str,
    /// Bytes accessed; `None` when the operand has no fixed size (`fxsave`, `xsave`).
    pub size: Option<usize>,
    /// Intel syntax: the instruction's own operand text, or one built for an implicit
    /// operand (`qword ptr [rsp-0x8]`).
    pub operand: String,
    /// The instruction's ModRM memory operand, not an implicit one.
    pub explicit: bool,
    /// base + index * scale + displacement (+ the fs/gs base), wrapped to the address
    /// size; the absolute target of a rip-relative operand.
    pub effective_addr: Option<u64>,
    pub base: Option<(&'static str, u64)>,
    pub index: Option<(&'static str, u64)>,
    pub scale: u32,
    pub displacement: i64,
    /// Alignment the instruction itself demands of this operand, whatever EFLAGS.AC
    /// says (#GP when missed): aligned SSE/AVX moves, `fxsave`, `cmpxchg16b`.
    pub align: Option<usize>,
}

/// Alignment `mnemonic` demands of its memory operand of `size` bytes, if any.
fn required_alignment(mnemonic: Mnemonic, size: Option<usize>) -> Option<usize> {
    use Mnemonic::*;
    match mnemonic {
        Movaps | Movapd | Movdqa | Vmovaps | Vmovapd | Vmovdqa | Vmovdqa32 | Vmovdqa64
        | Movntps | Movntpd | Movntdq | Movntdqa | Vmovntps | Vmovntpd | Vmovntdq | Vmovntdqa => {
            size
        }
        Fxsave | Fxsave64 | Fxrstor | Fxrstor64 | Cmpxchg16b => Some(16),
        _ => None,
    }
}

/// The decoded instruction at the start of `bytes` (runtime address `rip`): its text,
/// its length and the memory access that most likely faulted. That is the operand
/// whose `[effective_addr, effective_addr + size)` holds `si_addr`, else the one on its
/// page, else (no `si_addr`: a #GP or #SS, `SI_KERNEL`) the one whose address is
/// non-canonical, else the explicit operand, else the first. No access for an
/// instruction without memory operands (`lea` computes an address but reads nothing) or
/// with only vector-indexed ones (a gather has no single address). `reg` reads a 64-bit
/// general register (`rax`, ..., `r15`) or `fs_base` / `gs_base` by name. `None` when
/// the bytes do not decode.
pub fn fault_access(
    bytes: &[u8],
    rip: u64,
    mut reg: impl FnMut(&str) -> Option<u64>,
    si_addr: Option<u64>,
) -> Option<(String, usize, Option<MemAccess>)> {
    let mut decoder = Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE);
    if !decoder.can_decode() {
        return None;
    }
    let insn = decoder.decode();
    if insn.is_invalid() {
        return None;
    }
    let mut formatter = intel_formatter();
    let mut text = String::new();
    formatter.format(&insn, &mut text);
    let mut factory = InstructionInfoFactory::new();
    let used: Vec<UsedMemory> = factory
        .info(&insn)
        .used_memory()
        .iter()
        .filter(|m| m.access() != OpAccess::NoMemAccess && m.vsib_size() == 0)
        .copied()
        .collect();
    let explicit_op = (0..insn.op_count()).find(|&i| insn.op_kind(i) == OpKind::Memory);
    let (explicit_base, explicit_disp) = if insn.is_ip_rel_memory_operand() {
        (Register::None, insn.ip_rel_memory_address())
    } else {
        (insn.memory_base(), insn.memory_displacement64())
    };
    let is_explicit = |m: &UsedMemory| {
        explicit_op.is_some()
            && m.base() == explicit_base
            && m.index() == insn.memory_index()
            && (m.index() == Register::None || m.scale() == insn.memory_index_scale())
            && m.displacement() == explicit_disp
    };
    let mut value = |r: Register| -> Option<u64> {
        match r {
            Register::ES | Register::CS | Register::SS | Register::DS => Some(0),
            Register::FS => reg("fs_base"),
            Register::GS => reg("gs_base"),
            _ => {
                let v = reg(reg_name(r.full_register())?)?;
                Some(match r.size() {
                    4 => v & 0xffff_ffff,
                    2 => v & 0xffff,
                    _ => v,
                })
            }
        }
    };
    let mut accesses = Vec::with_capacity(used.len());
    for m in &used {
        let explicit = is_explicit(m);
        // A rep string op's operand has no fixed size (the count is in rcx): the
        // element it faults on is one of the instruction's width.
        let size = Some(m.memory_size().size()).filter(|&n| n > 0).or_else(|| {
            (insn.has_rep_prefix() || insn.has_repne_prefix())
                .then(|| insn.memory_size().size())
                .filter(|&n| n > 0)
        });
        let mut operand = String::new();
        let formatted = explicit
            && explicit_op.is_some_and(|i| {
                matches!(formatter.get_formatter_operand(&insn, i), Ok(Some(f))
                    if formatter.format_operand(&insn, &mut operand, f).is_ok())
            });
        if !formatted {
            operand = implicit_operand_text(m, size);
        }
        let named = |r: Register| reg_name(r.full_register()).filter(|_| r != Register::None);
        let base = named(m.base()).and_then(|n| Some((n, value(m.base())?)));
        let index = named(m.index()).and_then(|n| Some((n, value(m.index())?)));
        accesses.push(MemAccess {
            access: match m.access() {
                OpAccess::Read | OpAccess::CondRead => "read",
                OpAccess::Write | OpAccess::CondWrite => "write",
                _ => "read_write",
            },
            size,
            operand,
            explicit,
            effective_addr: m.virtual_address(0, |r, _, _| value(r)),
            base,
            index,
            scale: m.scale(),
            displacement: m.displacement() as i64,
            align: required_alignment(insn.mnemonic(), size),
        });
    }
    let holds = |a: &MemAccess, addr: u64| {
        a.effective_addr
            .is_some_and(|ea| addr >= ea && addr - ea < a.size.unwrap_or(1).max(1) as u64)
    };
    let same_page =
        |a: &MemAccess, addr: u64| a.effective_addr.is_some_and(|ea| ea >> 12 == addr >> 12);
    let chosen = match si_addr {
        Some(addr) => accesses
            .iter()
            .position(|a| holds(a, addr))
            .or_else(|| accesses.iter().position(|a| same_page(a, addr))),
        None => accesses
            .iter()
            .position(|a| a.effective_addr.is_some_and(|ea| !is_canonical(ea))),
    }
    .or_else(|| accesses.iter().position(|a| a.explicit))
    .or((!accesses.is_empty()).then_some(0));
    let access = chosen.map(|i| accesses.swap_remove(i));
    Some((text, insn.len(), access))
}

/// A canonical x86-64 address: bits 63..47 all equal (48-bit virtual addresses).
pub fn is_canonical(addr: u64) -> bool {
    matches!((addr as i64) >> 47, 0 | -1)
}

/// Lower-case name of a 64-bit general register (or `rip`).
fn reg_name(r: Register) -> Option<&'static str> {
    Some(match r {
        Register::RAX => "rax",
        Register::RBX => "rbx",
        Register::RCX => "rcx",
        Register::RDX => "rdx",
        Register::RSI => "rsi",
        Register::RDI => "rdi",
        Register::RBP => "rbp",
        Register::RSP => "rsp",
        Register::R8 => "r8",
        Register::R9 => "r9",
        Register::R10 => "r10",
        Register::R11 => "r11",
        Register::R12 => "r12",
        Register::R13 => "r13",
        Register::R14 => "r14",
        Register::R15 => "r15",
        Register::RIP => "rip",
        _ => return None,
    })
}

/// Intel-syntax text of an implicit memory operand: `qword ptr [rsp-0x8]`.
fn implicit_operand_text(m: &UsedMemory, size: Option<usize>) -> String {
    let ptr = match size {
        Some(1) => "byte ptr ",
        Some(2) => "word ptr ",
        Some(4) => "dword ptr ",
        Some(8) => "qword ptr ",
        Some(10) => "tbyte ptr ",
        Some(16) => "xmmword ptr ",
        Some(32) => "ymmword ptr ",
        Some(64) => "zmmword ptr ",
        _ => "",
    };
    let seg = match m.segment() {
        Register::FS => "fs:",
        Register::GS => "gs:",
        _ => "",
    };
    let name = |r: Register| {
        if r == Register::None {
            None
        } else {
            reg_name(r.full_register())
        }
    };
    let mut inner = Vec::new();
    if let Some(b) = name(m.base()) {
        inner.push(b.to_string());
    }
    if let Some(i) = name(m.index()) {
        inner.push(if m.scale() > 1 {
            format!("{i}*{}", m.scale())
        } else {
            i.to_string()
        });
    }
    let disp = m.displacement() as i64;
    let mut s = inner.join("+");
    if s.is_empty() {
        s = format!("0x{:x}", m.displacement());
    } else if disp > 0 {
        s.push_str(&format!("+0x{disp:x}"));
    } else if disp < 0 {
        s.push_str(&format!("-0x{:x}", disp.unsigned_abs()));
    }
    format!("{ptr}{seg}[{s}]")
}

/// Go's stack check at a function's entry (register ABI, Go 1.17+, `g` in r14), as in
/// `bytes` read from the entry `base`:
///
/// ```text
/// [lea r12,[rsp-N] | mov r12,rsp; sub r12,N; jb slow]   frames over a page or two
/// cmp rsp|r12,qword ptr [r14+0x10]                       g.stackguard0
/// jbe slow                                               to runtime.morestack*
/// ```
///
/// Returns the address right after the `jbe` and its target `slow`. Nothing before that
/// address writes rsp or memory: the frame is still exactly as at the entry (return address
/// at `[rsp]`, arguments in registers), only r12 and flags differ. `None` for anything
/// else: a function without the check (small leaves, `//go:nosplit`) or another shape.
pub fn go_stack_check(bytes: &[u8], base: u64) -> Option<(u64, u64)> {
    let mut decoder = Decoder::with_ip(64, bytes, base, DecoderOptions::NONE);
    let mut compared = false;
    for _ in 0..6 {
        if !decoder.can_decode() {
            return None;
        }
        let insn = decoder.decode();
        if insn.is_invalid() {
            return None;
        }
        let r12_dest = insn.op_count() >= 1
            && insn.op0_kind() == OpKind::Register
            && insn.op0_register() == Register::R12;
        match insn.mnemonic() {
            Mnemonic::Jbe if compared => {
                return matches!(insn.op0_kind(), OpKind::NearBranch64)
                    .then(|| (insn.next_ip(), insn.near_branch_target()));
            }
            _ if compared => return None,
            Mnemonic::Cmp
                if insn.op0_kind() == OpKind::Register
                    && matches!(insn.op0_register(), Register::RSP | Register::R12)
                    && insn.op1_kind() == OpKind::Memory
                    && insn.memory_base() == Register::R14
                    && insn.memory_index() == Register::None
                    && insn.memory_displacement64() == 0x10 =>
            {
                compared = true;
            }
            Mnemonic::Lea if r12_dest && insn.memory_base() == Register::RSP => {}
            Mnemonic::Mov
                if r12_dest
                    && insn.op1_kind() == OpKind::Register
                    && insn.op1_register() == Register::RSP => {}
            Mnemonic::Sub if r12_dest && insn.op1_kind() != OpKind::Memory => {}
            Mnemonic::Jb if matches!(insn.op0_kind(), OpKind::NearBranch64) => {}
            _ => return None,
        }
    }
    None
}

/// The instruction at the start of `bytes` is a system call (`syscall`, `sysenter`,
/// `int 0x80`), whatever legacy or REX prefixes come before its opcode (`2e 0f 05`).
pub fn is_syscall(bytes: &[u8]) -> bool {
    let mut decoder = Decoder::with_ip(64, bytes, 0, DecoderOptions::NONE);
    if !decoder.can_decode() {
        return false;
    }
    let insn = decoder.decode();
    match insn.mnemonic() {
        Mnemonic::Syscall | Mnemonic::Sysenter => true,
        Mnemonic::Int => insn.immediate8() == 0x80,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_stack_check_shapes() {
        // lea r12,[rsp-0x30]; cmp r12,[r14+0x10]; jbe +0x2b5; push rbp
        let medium = [
            0x4c, 0x8d, 0x64, 0x24, 0xd0, 0x4d, 0x3b, 0x66, 0x10, 0x0f, 0x86, 0xaf, 0x02, 0x00,
            0x00, 0x55,
        ];
        assert_eq!(
            go_stack_check(&medium, 0x4b8e80),
            Some((0x4b8e8f, 0x4b913e))
        );
        // cmp rsp,[r14+0x10]; jbe +0x20; push rbp
        let small = [0x49, 0x3b, 0x66, 0x10, 0x76, 0x20, 0x55];
        assert_eq!(go_stack_check(&small, 0x1000), Some((0x1006, 0x1026)));
        // An optimized leaf: test rax,rax; jle +6; mov eax,1; ret
        let leaf = [
            0x48, 0x85, 0xc0, 0x7e, 0x06, 0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3,
        ];
        assert_eq!(go_stack_check(&leaf, 0x1000), None);
        // A frame set up first: push rbp; cmp rsp,[r14+0x10]; jbe
        let pushed = [0x55, 0x49, 0x3b, 0x66, 0x10, 0x76, 0x20];
        assert_eq!(go_stack_check(&pushed, 0x1000), None);
        // The check against another register's g: cmp rsp,[rcx+0x10]; jbe
        let other_g = [0x48, 0x3b, 0x61, 0x10, 0x76, 0x20];
        assert_eq!(go_stack_check(&other_g, 0x1000), None);
    }

    #[test]
    fn syscall_instructions_with_prefixes() {
        assert!(is_syscall(&[0x0f, 0x05]));
        assert!(is_syscall(&[0x2e, 0x0f, 0x05]));
        assert!(is_syscall(&[0x48, 0x0f, 0x05]));
        assert!(is_syscall(&[0x66, 0x2e, 0x0f, 0x05]));
        assert!(is_syscall(&[0x0f, 0x34]));
        assert!(is_syscall(&[0xcd, 0x80]));
        assert!(!is_syscall(&[0xcd, 0x03]));
        assert!(!is_syscall(&[0x48, 0x85, 0xc0]));
        assert!(!is_syscall(&[0x0f]));
    }

    #[test]
    fn decodes_a_function_prologue_with_addresses_and_bytes() {
        // push rbp; mov rbp,rsp; test r12,r12; jne +5; cmp r12,rbx; jb -0x10; ret
        let code = [
            0x55, 0x48, 0x89, 0xe5, 0x4d, 0x85, 0xe4, 0x75, 0x05, 0x4c, 0x39, 0xe3, 0x72, 0xf2,
            0xc3,
        ];
        let insns = decode(&code, 0x401000, 32);
        let texts: Vec<&str> = insns.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "push rbp",
                "mov rbp,rsp",
                "test r12,r12",
                "jne 0x40100e",
                "cmp rbx,r12",
                "jb 0x401000",
                "ret"
            ]
        );
        assert_eq!(insns[1].addr, 0x401001);
        assert_eq!(insns[1].bytes_hex(), "48 89 e5");
        assert_eq!(insns[3].target, Some(0x40100e));
        assert_eq!(insns[3].flow, Some("cond_jump"));
        assert_eq!(insns[6].flow, Some("return"));
    }

    #[test]
    fn sizes_hex_and_rip_relative_operands() {
        // mov dword ptr [rbp-0x4],0x1 ; mov eax,dword ptr [rip+0x10]
        let code = [
            0xc7, 0x45, 0xfc, 0x01, 0x00, 0x00, 0x00, 0x8b, 0x05, 0x10, 0x00, 0x00, 0x00,
        ];
        let insns = decode(&code, 0x1000, 4);
        assert_eq!(insns[0].text, "mov dword ptr [rbp-0x4],0x1");
        assert_eq!(insns[0].rip_target, None);
        assert_eq!(insns[1].text, "mov eax,dword ptr [rip+0x10]");
        assert_eq!(insns[1].rip_target, Some(0x1007 + 6 + 0x10));
    }

    #[test]
    fn honours_the_count_and_drops_a_cut_off_tail() {
        // nop; nop; then the first two bytes of `mov rbp,rsp`.
        let code = [0x90, 0x90, 0x48, 0x89];
        assert_eq!(decode(&code, 0, 1).len(), 1);
        let all = decode(&code, 0, 10);
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all.iter().all(|i| !i.invalid));
    }

    fn regs<'a>(pairs: &'a [(&'static str, u64)]) -> impl FnMut(&str) -> Option<u64> + 'a {
        move |name| pairs.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
    }

    #[test]
    fn fault_access_decodes_explicit_implicit_and_rip_relative_operands() {
        // mov dword ptr [rax+0x18],0x5 with rax = NULL.
        let store = [0xc7, 0x40, 0x18, 0x05, 0x00, 0x00, 0x00];
        let (text, len, a) = fault_access(&store, 0x1000, regs(&[("rax", 0)]), Some(0x18)).unwrap();
        assert_eq!((text.as_str(), len), ("mov dword ptr [rax+0x18],0x5", 7));
        let a = a.unwrap();
        assert_eq!(
            (a.access, a.size, a.operand.as_str(), a.explicit),
            ("write", Some(4), "dword ptr [rax+0x18]", true)
        );
        assert_eq!((a.effective_addr, a.base), (Some(0x18), Some(("rax", 0))));

        // push rbp: the implicit stack slot below rsp.
        let (_, _, a) =
            fault_access(&[0x55], 0x1000, regs(&[("rsp", 0x8000)]), Some(0x7ff8)).unwrap();
        let a = a.unwrap();
        assert_eq!(
            (a.access, a.size, a.operand.as_str(), a.explicit),
            ("write", Some(8), "qword ptr [rsp-0x8]", false)
        );
        assert_eq!(a.effective_addr, Some(0x7ff8));

        // movsb: si_addr picks the source or the destination.
        let r = [("rsi", 0x2000), ("rdi", 0x3000)];
        let a = fault_access(&[0xa4], 0, regs(&r), Some(0x3000))
            .unwrap()
            .2
            .unwrap();
        assert_eq!((a.access, a.effective_addr), ("write", Some(0x3000)));
        let a = fault_access(&[0xa4], 0, regs(&r), Some(0x2000))
            .unwrap()
            .2
            .unwrap();
        assert_eq!((a.access, a.effective_addr), ("read", Some(0x2000)));
        // rep movsd: one 4-byte element at a time.
        let a = fault_access(&[0xf3, 0xa5], 0, regs(&r), Some(0x3000))
            .unwrap()
            .2
            .unwrap();
        assert_eq!((a.access, a.size), ("write", Some(4)), "{a:?}");

        // mov eax,dword ptr [rip+0x10]: the absolute target.
        let rip_rel = [0x8b, 0x05, 0x10, 0x00, 0x00, 0x00];
        let a = fault_access(&rip_rel, 0x1000, regs(&[]), None)
            .unwrap()
            .2
            .unwrap();
        assert_eq!(a.operand, "dword ptr [rip+0x10]");
        assert_eq!(a.effective_addr, Some(0x1016));

        // mov rax,qword ptr fs:[0x28]: the fs base counts.
        let tls = [0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0x00, 0x00, 0x00];
        let a = fault_access(&tls, 0, regs(&[("fs_base", 0x7000)]), None)
            .unwrap()
            .2
            .unwrap();
        assert_eq!(a.effective_addr, Some(0x7028));

        // add dword ptr [rbx+rcx*4],0x1: read-modify-write with an index.
        let rmw = [0x83, 0x04, 0x8b, 0x01];
        let a = fault_access(&rmw, 0, regs(&[("rbx", 0x100), ("rcx", 2)]), Some(0x108))
            .unwrap()
            .2
            .unwrap();
        assert_eq!(
            (a.access, a.index, a.scale),
            ("read_write", Some(("rcx", 2)), 4)
        );
        assert_eq!(a.effective_addr, Some(0x108));

        // A non-canonical index (B-36's mov rax,[rsp+rcx*8-0x8]) with no si_addr.
        let wide = [0x48, 0x8b, 0x44, 0xcc, 0xf8];
        let r = [("rsp", 0x7ffe0000), ("rcx", 0x0100_0000_0000_0000)];
        let a = fault_access(&wide, 0, regs(&r), None).unwrap().2.unwrap();
        assert!(!is_canonical(a.effective_addr.unwrap()), "{a:?}");

        // movaps xmm0,xmmword ptr [rcx] demands 16-byte alignment; a plain mov none.
        let a = fault_access(&[0x0f, 0x28, 0x01], 0, regs(&[("rcx", 8)]), None)
            .unwrap()
            .2
            .unwrap();
        assert_eq!((a.size, a.align), (Some(16), Some(16)), "{a:?}");
        assert_eq!(
            fault_access(&store, 0, regs(&[("rax", 0)]), None)
                .unwrap()
                .2
                .unwrap()
                .align,
            None
        );

        // lea reads nothing; undecodable bytes give nothing.
        let lea = [0x48, 0x8d, 0x40, 0x18];
        assert_eq!(
            fault_access(&lea, 0, regs(&[("rax", 0)]), None).unwrap().2,
            None
        );
        assert_eq!(fault_access(&[0x06], 0, regs(&[]), None), None);
    }

    #[test]
    fn marks_undecodable_bytes() {
        // 0x06 (push es) is invalid in 64-bit mode.
        let insns = decode(&[0x06, 0x90], 0x10, 8);
        assert_eq!(insns.len(), 2, "{insns:?}");
        assert!(insns[0].invalid);
        assert_eq!(insns[0].text, "(bad)");
        assert_eq!(insns[0].bytes, [0x06]);
        assert_eq!((insns[1].addr, insns[1].text.as_str()), (0x11, "nop"));
    }
}
