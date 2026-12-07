// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x86-64 instruction decoding for the `disassemble` tool (#311). Pure: bytes in,
//! instructions out; the debugger reads the bytes (breakpoints masked) and annotates them.

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Formatter, IntelFormatter, MemorySizeOptions, Mnemonic,
    OpKind, Register,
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
    let mut formatter = IntelFormatter::new();
    {
        let o = formatter.options_mut();
        o.set_space_after_operand_separator(false);
        o.set_hex_prefix("0x");
        o.set_hex_suffix("");
        o.set_uppercase_hex(false);
        o.set_branch_leading_zeros(false);
        o.set_show_branch_size(false);
        // objdump-like: operand sizes always shown, every number in hex.
        o.set_memory_size_options(MemorySizeOptions::Always);
        o.set_small_hex_numbers_in_decimal(false);
        o.set_rip_relative_addresses(true);
    }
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
