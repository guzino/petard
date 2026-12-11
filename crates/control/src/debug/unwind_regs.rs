// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Unwinding with registers (#436): every frame's general registers as far as they are
//! known, for `backtrace` and `frame_locals`.
//!
//! - Frame 0 has all of them (the thread's registers).
//! - A CFI step recovers the callee-saved registers (rbx, rbp, r12-r15) by the rules
//!   `.eh_frame` gives (`FrameRule::saved`): one the callee did not touch keeps its value,
//!   one it saved is read from its slot. Caller-saved registers (rax, rcx, rdx, rsi, rdi,
//!   r8-r11) are unknown in every caller: nothing preserves them across a call.
//! - A frame-pointer or entry step knows rsp, rbp and rip only (and, at an entry, the
//!   callee-saved registers, untouched yet).
//! - A signal frame: a frame whose pc is an `rt_sigreturn` trampoline (glibc's
//!   `__restore_rt`, or a hand-written `SA_RESTORER` without CFI) sits on the kernel's
//!   `struct rt_sigframe`: its `ucontext`'s `uc_mcontext` holds every register of the
//!   interrupted code, which is the next frame, with its exact pc (not a return address).
//!   The code is a trampoline only when its FDE says so (`S` augmentation) or, with no
//!   FDE, when a symbol starts there: the same bytes after a `call` are not one.
//! - Its signal is the one Petard delivered to the thread there (`signals::deliveries`,
//!   matched on the interrupted rsp and rip). Without that record (a frame from before
//!   an attach), the masks name it only when they are unambiguous and the frame's
//!   `siginfo` agrees; otherwise it is unknown (`signal: null`), never a guess.

use super::*;

/// DWARF numbers of the callee-saved registers, in `CALLEE_SAVED` order.
const CALLEE_DWARF: [usize; 6] = [3, 6, 12, 13, 14, 15];
/// DWARF numbers: rsp, rip (the return-address column).
const RSP: usize = 7;
const RIP: usize = 16;

/// One frame's registers, by DWARF number (0..=16: rax..r15, rip).
#[derive(Debug, Clone)]
pub(super) struct FrameRegs {
    pub regs: [Option<u64>; 17],
    /// The pc is where execution is (frame 0, or code a signal interrupted), or an
    /// `rt_sigreturn` trampoline's first instruction, which nothing called: look it up
    /// as is, not at `pc - 1`.
    pub exact_pc: bool,
    /// How this frame was reached from the one below.
    pub how: &'static str,
    /// Set on the frame a signal interrupted: its number (`name_signals`).
    pub signal: Option<i32>,
    /// Where `signal` comes from: `delivery` (Petard delivered it there) or
    /// `sigmask_and_siginfo`.
    pub signal_source: Option<&'static str>,
    /// A signal frame's `uc_sigmask` (the mask before delivery) and `siginfo.si_signo`
    /// (written only for an `SA_SIGINFO` handler: may be stale).
    pub sigmask: Option<u64>,
    pub siginfo_signo: Option<i32>,
    /// The frame's registers all come from a signal frame's `ucontext`.
    pub from_signal_frame: bool,
}

impl FrameRegs {
    pub fn pc(&self) -> u64 {
        self.regs[RIP].unwrap_or(0)
    }
    pub fn sp(&self) -> u64 {
        self.regs[RSP].unwrap_or(0)
    }
    pub fn bp(&self) -> u64 {
        self.regs[6].unwrap_or(0)
    }
    /// The address to look the pc up at: the call itself for a return address.
    pub fn lookup(&self) -> u64 {
        if self.exact_pc {
            self.pc()
        } else {
            self.pc().saturating_sub(1)
        }
    }
    /// The depth to give `locate_frame`: 0 (as is) for an exact pc.
    pub fn locate_depth(&self, depth: usize) -> usize {
        if self.exact_pc {
            0
        } else {
            depth
        }
    }

    /// Frame 0 from `get_user_regs` JSON.
    pub fn innermost(regs: &Value) -> Self {
        let mut out = [None; 17];
        for (n, slot) in out.iter_mut().enumerate() {
            if let Some(name) = crate::symbols::dwarf_reg_name(n as u16) {
                *slot = regs.get(name).and_then(Value::as_u64);
            }
        }
        Self {
            regs: out,
            exact_pc: true,
            how: "registers",
            signal: None,
            signal_source: None,
            sigmask: None,
            siginfo_signo: None,
            from_signal_frame: false,
        }
    }
}

/// `mov $15, %rax; syscall` (glibc's `__restore_rt`) or `mov $15, %eax; syscall`.
fn sigreturn_code_at(read_u64: &dyn Fn(u64) -> Option<u64>, pc: u64) -> bool {
    let (Some(a), Some(b)) = (read_u64(pc), read_u64(pc + 8)) else {
        return false;
    };
    let mut code = [0u8; 16];
    code[..8].copy_from_slice(&a.to_le_bytes());
    code[8..].copy_from_slice(&b.to_le_bytes());
    code.starts_with(&[0x48, 0xc7, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05])
        || code.starts_with(&[0xb8, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05])
}

/// `pc` is an `rt_sigreturn` trampoline: its code, and either an FDE marked as a
/// signal frame (`S`) or, with no FDE, a symbol starting at `pc` (a hand-written
/// `SA_RESTORER`). The same bytes after a `call` in CFI-less code are not one.
pub(super) fn is_sigreturn_trampoline(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    pc: u64,
) -> bool {
    if !sigreturn_code_at(read_u64, pc) {
        return false;
    }
    trampoline_by_unwind_info(resolver.fde_is_signal_frame(pc), || {
        resolver
            .locate(pc)
            .is_some_and(|l| l.symbol.is_some() && l.offset == 0)
    })
}

/// `fde`: whether the FDE at the pc is a signal frame's (`None`: no FDE);
/// `symbol_starts`: a symbol starts at the pc.
fn trampoline_by_unwind_info(fde: Option<bool>, symbol_starts: impl FnOnce() -> bool) -> bool {
    match fde {
        Some(signal) => signal,
        None => symbol_starts(),
    }
}

/// `struct rt_sigframe` past its `pretcode` (the trampoline's sp): `ucontext` at 0, its
/// `uc_mcontext` (the kernel's `struct sigcontext`) at 40, `uc_sigmask` at 296,
/// `siginfo` at 304.
const UC_MCONTEXT: u64 = 40;
const UC_SIGMASK: u64 = 296;
const SIGINFO: u64 = 304;
/// `struct sigcontext` x86-64: r8..r15, rdi, rsi, rbp, rbx, rdx, rax, rcx, rsp, rip, as
/// DWARF numbers.
const SIGCONTEXT_DWARF: [usize; 17] = [8, 9, 10, 11, 12, 13, 14, 15, 5, 4, 6, 3, 1, 0, 2, 7, 16];

/// The frame the signal interrupted, from the `rt_sigframe` at `sp` (the trampoline's).
pub(super) fn signal_frame(read_u64: &dyn Fn(u64) -> Option<u64>, sp: u64) -> Option<FrameRegs> {
    let mut regs = [None; 17];
    let mc = sp.wrapping_add(UC_MCONTEXT);
    for (i, &n) in SIGCONTEXT_DWARF.iter().enumerate() {
        regs[n] = Some(read_u64(mc + 8 * i as u64)?);
    }
    let signo = read_u64(sp.wrapping_add(SIGINFO))
        .map(|w| w as u32 as i32)
        .filter(|s| (1..=64).contains(s));
    Some(FrameRegs {
        regs,
        exact_pc: true,
        how: "signal_frame",
        signal: None,
        signal_source: None,
        sigmask: read_u64(sp.wrapping_add(UC_SIGMASK)),
        siginfo_signo: signo,
        from_signal_frame: true,
    })
}

/// The signal a handler runs for, without a delivery record: from the mask it runs with
/// (`running`) and the mask before delivery (`before`, its frame's `uc_sigmask`). The
/// kernel adds the signal and the handler's `sa_mask` (the signal itself not with
/// `SA_NODEFER`), and a handler may change its mask (unblock its signal before a
/// `siglongjmp`, block another), so the masks alone prove nothing. A signal is named only
/// when the handler removed nothing, exactly one bit was added, and the frame's `siginfo`
/// (written only for an `SA_SIGINFO` handler, else stale stack) is that same signal.
fn signal_of(running: u64, before: u64, siginfo: Option<i32>) -> Option<i32> {
    let added = running & !before;
    if before & !running != 0 || added.count_ones() != 1 {
        return None;
    }
    let s = added.trailing_zeros() as i32 + 1;
    (siginfo == Some(s)).then_some(s)
}

/// The latest delivery whose registers are the ones `frame` (interrupted code, from a
/// signal frame) was interrupted with: the same rsp, and the same rip or the `syscall`
/// before it (a restarted call is rewound by its 2 bytes when the handler is set up).
fn delivered_signal(deliveries: &[crate::signals::Delivery], frame: &FrameRegs) -> Option<i32> {
    let (sp, pc) = (frame.sp(), frame.pc());
    deliveries
        .iter()
        .rev()
        .find(|d| d.rsp == sp && (d.rip == pc || d.rip == pc.wrapping_add(2)))
        .map(|d| d.signo)
}

/// One step from `cur` (frame `depth`) to its caller, or why the walk ends. `compat`:
/// the thread runs 32-bit code (`unwind::runs_32_bit`), so frames without CFI have
/// 4-byte stack words (#899).
pub(super) fn step_regs(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    depth: usize,
    cur: &FrameRegs,
    compat: bool,
) -> std::result::Result<FrameRegs, &'static str> {
    use super::unwind::{fallback_word, read_word};
    use crate::symbols::SavedRule;
    let (pc, sp) = (cur.pc(), cur.sp());
    let word = fallback_word(resolver, cur.lookup(), compat);
    // A signal frame: the trampoline the handler returns to, on the kernel's frame.
    if is_sigreturn_trampoline(resolver, read_u64, pc) {
        return signal_frame(read_u64, sp).ok_or("unreadable_frame");
    }
    let mut next = [None; 17];
    match resolver.frame_rule(cur.lookup()) {
        Some(rule) => {
            let base = match rule.cfa_reg {
                CfaReg::Rsp => Some(sp),
                CfaReg::Rbp => cur.regs[6],
            }
            .ok_or("unreadable_frame")?;
            let cfa = base.wrapping_add_signed(rule.cfa_offset);
            let off = rule.ra_offset.ok_or("outermost_frame")?;
            let read = |at: u64| read_word(read_u64, at, rule.word);
            let ra = read(cfa.wrapping_add_signed(off)).ok_or("unreadable_frame")?;
            let recover = |n: usize, saved: SavedRule| match saved {
                SavedRule::Unchanged => cur.regs[n],
                SavedRule::At(o) => read(cfa.wrapping_add_signed(o)),
                SavedRule::CfaPlus(o) => Some(cfa.wrapping_add_signed(o)),
                SavedRule::InRegister(r) => cur.regs.get(r as usize).copied().flatten(),
                SavedRule::Unknown(_) => None,
            };
            for (i, saved) in rule.saved.iter().enumerate() {
                let n = CALLEE_DWARF[i];
                next[n] = recover(n, *saved);
            }
            // i386 code preserves esi and edi too: rsi and rdi in the 64-bit view.
            if let Some([esi, edi]) = rule.esi_edi {
                next[4] = recover(4, esi);
                next[5] = recover(5, edi);
            }
            next[RSP] = Some(cfa);
            let far = super::unwind::far_call_eip(resolver, ra, rule.word, compat);
            let ra = far.unwrap_or(ra);
            next[RIP] = Some(ra);
            // Without a usable rbp rule keep the old behaviour: rbp unchanged.
            if next[6].is_none() {
                next[6] = rule
                    .rbp_offset
                    .and_then(|o| read(cfa.wrapping_add_signed(o)))
                    .or(cur.regs[6]);
            }
            Ok(FrameRegs {
                exact_pc: is_sigreturn_trampoline(resolver, read_u64, ra),
                regs: next,
                how: if far.is_some() {
                    super::unwind::FAR_CALL
                } else {
                    "cfi"
                },
                signal: None,
                signal_source: None,
                sigmask: None,
                siginfo_signo: None,
                from_signal_frame: false,
            })
        }
        // Frame 0 still with its entry's frame (no CFI): nothing saved yet.
        None if depth == 0
            && resolver
                .function_bounds(pc)
                .is_some_and(|(start, _)| at_entry_frame(read_u64, start, pc)) =>
        {
            for n in CALLEE_DWARF {
                next[n] = cur.regs[n];
            }
            let ra = read_word(read_u64, sp, word).ok_or("unreadable_frame")?;
            next[RIP] = Some(ra);
            next[RSP] = Some(sp.wrapping_add(word));
            Ok(FrameRegs {
                exact_pc: is_sigreturn_trampoline(resolver, read_u64, ra),
                regs: next,
                how: "entry",
                signal: None,
                signal_source: None,
                sigmask: None,
                siginfo_signo: None,
                from_signal_frame: false,
            })
        }
        None if cur.bp() != 0 && cur.bp() > sp.saturating_sub(1) => {
            let bp = cur.bp();
            match (
                read_word(read_u64, bp.wrapping_add(word), word),
                read_word(read_u64, bp, word),
            ) {
                (Some(ra), Some(saved)) => {
                    // Where this frame saved rbx or r12-r15, if it did, is unknown.
                    let far = super::unwind::far_call_eip(resolver, ra, word, compat);
                    let how = if far.is_some() {
                        super::unwind::FAR_CALL
                    } else if super::unwind::frame_pointer_verified(
                        resolver,
                        read_u64,
                        cur.lookup(),
                    ) {
                        "frame_pointer"
                    } else {
                        super::unwind::FP_UNVERIFIED
                    };
                    let ra = far.unwrap_or(ra);
                    next[RIP] = Some(ra);
                    next[RSP] = Some(bp.wrapping_add(2 * word));
                    next[6] = Some(saved);
                    Ok(FrameRegs {
                        exact_pc: is_sigreturn_trampoline(resolver, read_u64, ra),
                        regs: next,
                        how,
                        signal: None,
                        signal_source: None,
                        sigmask: None,
                        siginfo_signo: None,
                        from_signal_frame: false,
                    })
                }
                _ => Err("unreadable_frame"),
            }
        }
        None => Err("no_unwind_info"),
    }
}

/// Frames 0..=`upto` (fewer when the walk ends), and why it ended (`None`: it reached
/// `upto`). `blocked` is the thread's signal mask now (`SigBlk`, the innermost
/// handler's) and `deliveries` the signals Petard delivered to it (`name_signals`).
/// `executable`: whether a pc is in an executable mapping; the walk ends before a pc
/// that is not (`pc_not_executable`), instead of showing it and going on (#902). Past a
/// far call from 32-bit code (`far_call`) frames have 4-byte words.
pub(super) fn unwind_frames(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    executable: &dyn Fn(u64) -> bool,
    regs: &Value,
    upto: usize,
    blocked: u64,
    deliveries: &[crate::signals::Delivery],
) -> (Vec<FrameRegs>, Option<&'static str>) {
    let mut frames = vec![FrameRegs::innermost(regs)];
    let mut compat = super::unwind::runs_32_bit(regs);
    let mut end = None;
    for depth in 0..upto {
        let cur = &frames[depth];
        let next = match step_regs(resolver, read_u64, depth, cur, compat) {
            Ok(n) => n,
            Err(why) => {
                end = Some(why);
                break;
            }
        };
        if next.pc() < 0x1000 {
            end = Some("outermost_frame");
            break;
        }
        // A signal frame's sp may be anywhere (an alternate signal stack); otherwise the
        // stack must grow towards the caller.
        if !next.from_signal_frame && next.sp() <= cur.sp() {
            end = Some("stack_not_advancing");
            break;
        }
        if !executable(next.pc()) {
            end = Some("pc_not_executable");
            break;
        }
        compat |= next.how == super::unwind::FAR_CALL;
        frames.push(next);
    }
    name_signals(&mut frames, blocked, deliveries);
    (frames, end)
}

/// Each signal frame's signal: the one Petard delivered there (`delivered_signal`), else
/// `signal_of` from the masks: each handler runs with the mask the next signal frame
/// inward saved (the innermost with the thread's own, `blocked`).
fn name_signals(frames: &mut [FrameRegs], blocked: u64, deliveries: &[crate::signals::Delivery]) {
    let mut running = Some(blocked);
    for f in frames.iter_mut().filter(|f| f.from_signal_frame) {
        if let Some(s) = delivered_signal(deliveries, f) {
            f.signal = Some(s);
            f.signal_source = Some("delivery");
        } else {
            f.signal = running.and_then(|r| signal_of(r, f.sigmask?, f.siginfo_signo));
            f.signal_source = f.signal.map(|_| "sigmask_and_siginfo");
        }
        running = f.sigmask;
    }
}

/// Why register `n` has no value in frame `frame` reached `how`.
pub(super) fn missing_reg_reason(n: u16, frame: usize, regs: &FrameRegs) -> &'static str {
    match crate::symbols::dwarf_reg_name(n) {
        None => "register not readable (vector/FP)",
        Some(_) if frame == 0 || regs.from_signal_frame => "register not readable",
        Some("rax" | "rcx" | "rdx" | "rsi" | "rdi" | "r8" | "r9" | "r10" | "r11") => {
            "caller-saved register, not preserved across the call"
        }
        Some(_) if regs.how == "frame_pointer" || regs.how == super::unwind::FP_UNVERIFIED => {
            "callee-saved register not recovered: a frame below has no CFI (frame-pointer unwind)"
        }
        Some(_) => "callee-saved register not recovered: no CFI rule restores it here",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_frame_reads_every_register_from_the_ucontext() {
        let sp = 0x7000_0000u64;
        let mc = sp + UC_MCONTEXT;
        let mut mem = std::collections::HashMap::new();
        for (i, &n) in SIGCONTEXT_DWARF.iter().enumerate() {
            mem.insert(mc + 8 * i as u64, 0x1000 + n as u64);
        }
        mem.insert(sp + SIGINFO, 11u64);
        mem.insert(sp + UC_SIGMASK, 0x2);
        let read = |a: u64| mem.get(&a).copied().or(Some(0));
        let f = signal_frame(&read, sp).unwrap();
        for n in 0..17 {
            assert_eq!(f.regs[n], Some(0x1000 + n as u64), "reg {n}");
        }
        assert_eq!((f.sigmask, f.siginfo_signo), (Some(0x2), Some(11)));
        assert!(f.exact_pc && f.from_signal_frame);
        assert_eq!(f.lookup(), 0x1000 + 16);
    }

    #[test]
    fn masks_name_a_signal_only_when_unambiguous_and_siginfo_agrees() {
        let bit = |s: i32| 1u64 << (s - 1);
        // SIGSEGV (11) added to a mask holding SIGUSR1 (10), siginfo agreeing.
        assert_eq!(signal_of(bit(10) | bit(11), bit(10), Some(11)), Some(11));
        // The same masks with a stale siginfo (no SA_SIGINFO): unknown.
        assert_eq!(signal_of(bit(10) | bit(11), bit(10), Some(1)), None);
        assert_eq!(signal_of(bit(10) | bit(11), bit(10), None), None);
        // An sa_mask adds SIGINT (2) too: two bits, unknown whatever siginfo says.
        assert_eq!(signal_of(bit(2) | bit(14), 0, Some(14)), None);
        // A SIGSEGV handler that unblocked SIGSEGV and blocked SIGTERM (15): not SIGTERM.
        assert_eq!(signal_of(bit(15), bit(11), Some(15)), None);
        // SA_NODEFER with sa_mask {SIGINT} for SIGUSR1: only SIGINT added, siginfo says
        // SIGUSR1: unknown, never SIGINT.
        assert_eq!(signal_of(bit(2), 0, Some(10)), None);
        // SA_NODEFER and no sa_mask: nothing added, unknown.
        assert_eq!(signal_of(bit(10), bit(10), Some(10)), None);
    }

    fn frame_at(sp: u64, pc: u64, sigmask: u64, siginfo: Option<i32>) -> FrameRegs {
        let mut regs = [None; 17];
        regs[RSP] = Some(sp);
        regs[RIP] = Some(pc);
        FrameRegs {
            regs,
            exact_pc: true,
            how: "signal_frame",
            signal: None,
            signal_source: None,
            sigmask: Some(sigmask),
            siginfo_signo: siginfo,
            from_signal_frame: true,
        }
    }

    #[test]
    fn a_delivery_names_the_signal_over_the_masks() {
        use crate::signals::Delivery;
        let bit = |s: i32| 1u64 << (s - 1);
        let d = |rsp, rip, signo| Delivery { rsp, rip, signo };
        // The handler unblocked SIGSEGV and blocked SIGTERM; Petard delivered SIGSEGV.
        let mut frames = vec![frame_at(0x7000, 0x401000, 0, Some(15))];
        name_signals(&mut frames, bit(15), &[d(0x7000, 0x401000, 11)]);
        assert_eq!(frames[0].signal, Some(11));
        assert_eq!(frames[0].signal_source, Some("delivery"));
        // The latest delivery at those registers wins (a frame left by siglongjmp, then
        // another signal at the same place); another place's does not match.
        let mut frames = vec![frame_at(0x7000, 0x401000, 0, None)];
        let log = [
            d(0x7000, 0x401000, 10),
            d(0x7100, 0x401000, 2),
            d(0x7000, 0x401000, 12),
        ];
        name_signals(&mut frames, bit(12), &log);
        assert_eq!(frames[0].signal, Some(12));
        // A restarted call is rewound by 2 bytes when the handler is set up.
        let mut frames = vec![frame_at(0x7000, 0x401000, 0, None)];
        name_signals(&mut frames, bit(10), &[d(0x7000, 0x401002, 10)]);
        assert_eq!(frames[0].signal, Some(10));
        // No record anywhere near: the masks, which here prove nothing.
        let mut frames = vec![frame_at(0x7000, 0x401000, 0, None)];
        name_signals(&mut frames, bit(2), &[d(0x7008, 0x401000, 10)]);
        assert_eq!((frames[0].signal, frames[0].signal_source), (None, None));
        // Nested: each frame its own record; the outer one's running mask is the inner
        // frame's saved mask.
        let mut frames = vec![
            frame_at(0x6000, 0x402000, bit(10), None),
            frame_at(0x7000, 0x401000, 0, Some(10)),
        ];
        name_signals(&mut frames, bit(10) | bit(14), &[d(0x6000, 0x402000, 14)]);
        assert_eq!(frames[0].signal, Some(14));
        assert_eq!(frames[1].signal, Some(10));
        assert_eq!(frames[1].signal_source, Some("sigmask_and_siginfo"));
    }

    #[test]
    fn trampoline_code_is_recognised() {
        let glibc = u64::from_le_bytes([0x48, 0xc7, 0xc0, 0x0f, 0, 0, 0, 0x0f]);
        let raw = u64::from_le_bytes([0xb8, 0x0f, 0, 0, 0, 0x0f, 0x05, 0x90]);
        let mem = [(0x100u64, glibc), (0x108, 0x05), (0x200, raw), (0x208, 0)];
        let read = |a: u64| mem.iter().find(|m| m.0 == a).map(|m| m.1);
        assert!(sigreturn_code_at(&read, 0x100));
        assert!(sigreturn_code_at(&read, 0x200));
        assert!(!sigreturn_code_at(&read, 0x108));
    }

    #[test]
    fn trampoline_needs_a_signal_fde_or_a_symbol_start() {
        // An FDE decides: `S` or not, whatever symbol is there.
        assert!(trampoline_by_unwind_info(Some(true), || false));
        assert!(!trampoline_by_unwind_info(Some(false), || true));
        // No FDE: a hand-written restorer is a symbol; bytes after a call are not.
        assert!(trampoline_by_unwind_info(None, || true));
        assert!(!trampoline_by_unwind_info(None, || false));
    }

    #[test]
    fn caller_saved_registers_say_so_in_outer_frames() {
        let cfi = FrameRegs {
            regs: [None; 17],
            exact_pc: false,
            how: "cfi",
            signal: None,
            signal_source: None,
            sigmask: None,
            siginfo_signo: None,
            from_signal_frame: false,
        };
        assert_eq!(
            missing_reg_reason(5, 1, &cfi),
            "caller-saved register, not preserved across the call"
        );
        assert!(missing_reg_reason(3, 1, &cfi).starts_with("callee-saved"));
        assert!(missing_reg_reason(17, 1, &cfi).contains("vector"));
    }
}
