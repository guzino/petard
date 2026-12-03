// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x86-64 instruction decoding for the `disassemble` tool (#311). Pure: bytes in,
//! instructions out; the debugger reads the bytes (breakpoints masked) and annotates them.

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Formatter, IntelFormatter, MemorySizeOptions, OpKind,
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

#[cfg(test)]
mod tests {
    use super::*;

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
