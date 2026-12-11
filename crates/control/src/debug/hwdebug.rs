// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x86-64 debug registers (DR0-DR7): hardware breakpoints and watchpoints,
//! DR6 hit decoding and SIGTRAP cause classification.

use super::*;

/// x86_64 debug-register hardware breakpoint capacity (DR0..DR3).
pub const HW_BREAKPOINT_SLOTS: usize = 4;

impl DebugSession {
    pub(super) fn free_hw_slot(&self) -> Result<usize> {
        let slot = self.active_slot()?;
        slot.hw_slots.iter().position(|s| s.is_none()).ok_or_else(|| {
            anyhow!(
                "hardware slot limit reached ({HW_BREAKPOINT_SLOTS} DR slots on x86_64, shared by hardware breakpoints and watchpoints); remove one first"
            )
        })
    }

    /// Data watchpoint in a free DR slot. x86 traps after the access, so the stop's
    /// pc is the instruction after the one that touched the address.
    pub(super) fn set_watchpoint(
        &mut self,
        addr: u64,
        rw: WatchRw,
        len: u8,
    ) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let rw_len = dr7_rw_len(Some((rw, len)))?;
        if !addr.is_multiple_of(u64::from(len)) {
            bail!(
                "watch address 0x{addr:x} must be aligned to len {len}; watch 0x{:x} (len {len}) or use a smaller len",
                addr & !(u64::from(len) - 1)
            );
        }
        let slot_idx = self.free_hw_slot()?;
        install_hw_slot(via, slot_idx as u8, addr, rw_len).map_err(|e| self.escalate_gone(e))?;
        for tid in self.active_slot()?.tasks.tids() {
            if tid != via.as_raw() {
                let _ = install_hw_slot(Pid::from_raw(tid), slot_idx as u8, addr, rw_len);
            }
        }
        let mut current = vec![0u8; len as usize];
        let current = read_proc_mem(via, addr, &mut current)
            .ok()
            .map(|()| current);
        let kind = BreakpointKind::Watch { rw, len };
        let slot = self.active_slot_mut()?;
        let id = slot.next_bp_id;
        slot.next_bp_id += 1;
        slot.hw_slots[slot_idx] = Some(id);
        slot.breakpoints.insert(
            id,
            Breakpoint {
                id,
                addr,
                original: None,
                hw_slot: Some(slot_idx as u8),
                kind,
                enabled: true,
                hit_count: 0,
                last_bytes: current.clone(),
                condition: None,
                log: false,
                captures: None,
                capture_exprs: None,
                origin: None,
                plan_id: None,
                threads: None,
                temp: None,
            },
        );
        self.sync_ir_breakpoints();
        Ok(serde_json::json!({
            "id": id,
            "addr": addr,
            "kind": kind.name(),
            "len": len,
            "hw_slot": slot_idx,
            "current_hex": current.map(hex::encode),
            "note": "Stops after the access in any thread (the stop names the tid); the stop's pc is the next instruction.",
        }))
    }

    /// Program every enabled hardware breakpoint and watchpoint into one task's DR slots
    /// (debug registers are per thread; new threads start without them). One scoped to
    /// other threads (#459) is left out: a new thread never gets it.
    pub(super) fn install_hw_on(&self, tid: i32) {
        let Ok(slot) = self.active_slot() else {
            return;
        };
        let t = Pid::from_raw(tid);
        for bp in slot
            .breakpoints
            .values()
            .filter(|b| b.enabled && b.admits(tid))
        {
            let Some(hw) = bp.hw_slot else { continue };
            let rw_len = match bp.kind {
                BreakpointKind::Watch { rw, len } => dr7_rw_len(Some((rw, len))).unwrap_or(0),
                _ => 0,
            };
            let _ = install_hw_slot(t, hw, bp.addr, rw_len);
        }
    }

    /// Every enabled data watchpoint whose DR6 bit is set in `dr6` (one instruction can
    /// touch several, #602): count the hit, read the bytes now and return each one's
    /// `watch` detail, lowest id first. `pc_after` is the trap's RIP.
    pub(super) fn take_watch_hits(
        &mut self,
        tp: Pid,
        dr6: u64,
        pc_after: Option<u64>,
    ) -> Vec<Value> {
        let Ok(slot) = self.active_slot_mut() else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = (0..HW_BREAKPOINT_SLOTS)
            .filter(|i| dr6 & (1u64 << i) != 0)
            .filter_map(|i| slot.hw_slots[i])
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut hits = Vec::new();
        for id in ids {
            let Some(bp) = slot.breakpoints.get_mut(&id) else {
                continue;
            };
            let BreakpointKind::Watch { len, .. } = bp.kind else {
                continue;
            };
            if !bp.enabled {
                continue;
            }
            bp.hit_count += 1;
            let mut now = vec![0u8; len as usize];
            let read_ok = read_proc_mem(tp, bp.addr, &mut now).is_ok();
            let before = if read_ok {
                bp.last_bytes.replace(now.clone())
            } else {
                bp.last_bytes.clone()
            };
            let changed = before
                .as_ref()
                .filter(|_| read_ok)
                .map(|b| b.as_slice() != now.as_slice());
            let addr = bp.addr;
            hits.push(serde_json::json!({
                "breakpoint_id": id,
                "watch": bp.kind.name(),
                "addr": addr,
                "addr_hex": format!("0x{addr:x}"),
                "len": len,
                "hit_count": bp.hit_count,
                "old_hex": before.map(hex::encode),
                "new_hex": read_ok.then(|| hex::encode(&now)),
                "changed": changed,
                "pc_after": pc_after,
                "tid": tp.as_raw(),
            }));
        }
        hits
    }

    /// The hardware execute breakpoint site of the lowest DR6-flagged slot of `dr6` that
    /// holds an enabled one (at `at` only, when given): its address and the ids of every
    /// enabled hardware execute breakpoint there (never empty), lowest first, each hit
    /// counted. Like
    /// the ids sharing a software site (#576), each id on the address counts the trip,
    /// and each id's condition and action is evaluated (#646).
    pub(super) fn take_hw_exec_hit(
        &mut self,
        dr6: u64,
        at: Option<u64>,
    ) -> Option<(Vec<u64>, u64)> {
        let slot = self.active_slot_mut().ok()?;
        let addr = (0..HW_BREAKPOINT_SLOTS)
            .filter(|i| dr6 & (1u64 << i) != 0)
            .filter_map(|i| slot.hw_slots[i])
            .find_map(|id| {
                let bp = slot.breakpoints.get(&id)?;
                let here = at.is_none_or(|a| a == bp.addr);
                (bp.enabled && here && matches!(bp.kind, BreakpointKind::Hardware))
                    .then_some(bp.addr)
            })?;
        let ids = slot.count_hw_exec_hit(addr);
        (!ids.is_empty()).then_some((ids, addr))
    }

    /// A data watchpoint trap (not a single-step) of `tp` stopped with RIP on `at`, an
    /// enabled hardware execute breakpoint there, and DR6 does not name it (#643). Intel
    /// reports the instruction breakpoint of the next instruction in the same #DB, and
    /// the kernel then sets RF; AMD reports only the data breakpoint, so the execute
    /// breakpoint would fault on the next resume, a second stop for the same trip. Take
    /// its hit now (every id there, as `take_hw_exec_hit`) and set RF, as the kernel
    /// would have: the instruction then runs once without tripping it. Only when one of
    /// those slots is armed in this thread's DR7 (#646): a slot the thread does not have
    /// (masked for a step-off, not installed in a new thread) would not fault on resume,
    /// so there is no trip to take.
    pub(super) fn take_unflagged_hw_exec(&mut self, tp: Pid, at: u64) -> Option<Vec<u64>> {
        let enables = self.active_slot().ok()?.hw_exec_enables_at(at);
        if !hw_exec_armed(peek_debug_reg(tp, 7).ok()?, enables) {
            return None;
        }
        let mut regs = get_user_regs(tp).ok()?;
        let flags = regs.get("eflags").and_then(Value::as_u64)?;
        if flags & EFLAGS_RF == 0 {
            regs["eflags"] = serde_json::json!(flags | EFLAGS_RF);
            if let Err(e) = set_user_regs(tp, &regs) {
                // Without RF the breakpoint fires on resume: leave that stop to count it.
                tracing::warn!(tid = tp.as_raw(), at, "watch trap: could not set RF: {e:#}");
                return None;
            }
        }
        let ids = self.active_slot_mut().ok()?.count_hw_exec_hit(at);
        (!ids.is_empty()).then_some(ids)
    }
}

/// True when DR7 value `dr7` arms any of the slots whose enable bits are `enables`
/// (`hw_exec_enables_at`): an execute breakpoint there faults when RIP reaches it.
pub(super) fn hw_exec_armed(dr7: u64, enables: u64) -> bool {
    dr7 & enables != 0
}

/// Program every enabled DR-slot breakpoint and watchpoint of `slot` into one thread,
/// except those scoped to other threads (#459).
pub(super) fn install_hw_all(tid: Pid, slot: &TargetSlot) -> Result<()> {
    for bp in slot
        .breakpoints
        .values()
        .filter(|b| b.enabled && b.admits(tid.as_raw()))
    {
        let Some(hw) = bp.hw_slot else { continue };
        match bp.kind {
            BreakpointKind::Software => {}
            BreakpointKind::Hardware => install_hw_breakpoint(tid, hw, bp.addr)?,
            BreakpointKind::Watch { rw, len } => {
                install_hw_slot(tid, hw, bp.addr, dr7_rw_len(Some((rw, len)))?)?
            }
        }
    }
    Ok(())
}

fn debugreg_user_offset(index: usize) -> Result<usize> {
    // glibc x86_64 struct user ends with u_debugreg[8].
    let base = std::mem::offset_of!(libc::user, u_debugreg);
    Ok(base + index * std::mem::size_of::<libc::c_ulong>())
}

/// True when `tid`'s current SIGTRAP stop came from an `int3` (si_code SI_KERNEL), not
/// a debug-register hit (TRAP_HWBKPT) or a SIGTRAP sent by the program (any si_code
/// <= 0: SI_TKILL, SI_USER, SI_TIMER, ...).
pub(super) fn is_int3_trap(tid: Pid) -> bool {
    ptrace::getsiginfo(tid).is_ok_and(|si| si.si_code == libc::SI_KERNEL)
}

/// SIGTRAP `si_code`s (`<asm-generic/siginfo.h>`): a breakpoint trap the kernel names
/// without DR6, and a single-step.
pub(super) const TRAP_BRKPT: i32 = 1;

pub(super) const TRAP_TRACE: i32 = 2;

/// What raised a SIGTRAP stop, for the software-breakpoint paths of `report_task_stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrapCause {
    /// An `int3`: RIP is one byte past it.
    Int3,
    /// A single-step: RIP is where the stepped instruction left it.
    Step,
    /// Anything else: a debug-register hit, a SIGTRAP the program sent itself.
    Other,
}

/// Classify a SIGTRAP from its `si_code` (`None`: no siginfo could be read) and DR6.BS
/// (`None`: DR6 could not be read). The kernel reports an `int3` as SI_KERNEL and a
/// single-step as TRAP_TRACE (TRAP_BRKPT with DR6.BS on some kernels). Without a
/// siginfo, DR6.BS decides; with neither, the stop is taken as an `int3`, as before
/// #596: a stop whose RIP is one past a site is then rewound, which is right for every
/// trap except a single-step, and a single-step always leaves DR6.BS readable.
pub(super) fn sigtrap_cause(code: Option<i32>, dr6_bs: Option<bool>) -> TrapCause {
    match (code, dr6_bs) {
        (Some(libc::SI_KERNEL), _) => TrapCause::Int3,
        (Some(TRAP_TRACE), _) | (Some(TRAP_BRKPT), Some(true)) => TrapCause::Step,
        (Some(_), _) => TrapCause::Other,
        (None, Some(true)) => TrapCause::Step,
        (None, _) => TrapCause::Int3,
    }
}

/// A `step` whose stop is the kernel's own trap for that step (#636) is reported as
/// `kind: "step"` (`signal: "SIGTRAP"`, its `siginfo` kept), not as a signal: a
/// single-step trap (`TRAP_TRACE`), the trap a step over a system call raises at the
/// call's return (`TRAP_BRKPT`: `syscall`, `vfork`, the call entered at a syscall
/// breakpoint, a call interrupted with ERESTARTSYS that the step restarts, #691) and the ptrace notification of a step into a signal handler
/// (`si_code` `SIGTRAP`). A SIGTRAP the program sent (`si_code <= 0`: `SI_USER`, `SI_TKILL`, ...)
/// or raised with its own `int3` (`SI_KERNEL`) stays a `signal` stop.
pub(super) fn mark_plain_step(reason: &mut StopReason) {
    if reason.kind != "signal" || reason.signal.as_deref() != Some("SIGTRAP") {
        return;
    }
    let code = reason
        .siginfo
        .as_ref()
        .and_then(|si| si["code"].as_i64())
        .and_then(|c| i32::try_from(c).ok());
    if matches!(code, Some(TRAP_TRACE | TRAP_BRKPT | libc::SIGTRAP)) {
        reason.kind = "step".into();
    }
}

/// DR6 B0..B3: the debug-register slots whose condition was met.
pub(super) const DR6_B0_B3: u64 = 0xF;

/// EFLAGS.RF: the next instruction does not trip a debug-register execute breakpoint.
pub(super) const EFLAGS_RF: u64 = 1 << 16;

/// DR6 BS: the trap came from single-stepping.
pub(super) const DR6_BS: u64 = 1 << 14;

pub(super) fn peek_debug_reg(pid: Pid, index: usize) -> Result<u64> {
    let off = debugreg_user_offset(index)?;
    unsafe {
        *libc::__errno_location() = 0;
    }
    let word = unsafe {
        libc::ptrace(
            libc::PTRACE_PEEKUSER,
            pid.as_raw(),
            off as *const libc::c_void,
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    let err = unsafe { *libc::__errno_location() };
    if word == -1 && err != 0 {
        return Err(anyhow!("PEEKUSER DR{index}: {}", Errno::from_raw(err)));
    }
    Ok(word as u64)
}

pub(super) fn poke_debug_reg(pid: Pid, index: usize, value: u64) -> Result<()> {
    let off = debugreg_user_offset(index)?;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_POKEUSER,
            pid.as_raw(),
            off as *const libc::c_void,
            value as *const libc::c_void,
        )
    };
    if ret == -1 {
        return Err(anyhow!("POKEUSER DR{index}: {}", Errno::last()));
    }
    Ok(())
}

pub(super) fn install_hw_breakpoint(pid: Pid, slot: u8, addr: u64) -> Result<()> {
    install_hw_slot(pid, slot, addr, 0)
}

/// DR7 condition and length bits (`RW` low, `LEN` high) for one slot: execute is `0`.
pub(super) fn dr7_rw_len(watch: Option<(WatchRw, u8)>) -> Result<u64> {
    let Some((rw, len)) = watch else {
        return Ok(0);
    };
    let rw_bits = match rw {
        WatchRw::Write => 0b01,
        WatchRw::ReadWrite => 0b11,
    };
    let len_bits = match len {
        1 => 0b00,
        2 => 0b01,
        4 => 0b11,
        8 => 0b10,
        other => bail!("watchpoint len must be 1, 2, 4 or 8, got {other}"),
    };
    Ok(rw_bits | (len_bits << 2))
}

/// Program DRn with `addr` and its 4 condition/length bits, then enable it in DR7.
fn install_hw_slot(pid: Pid, slot: u8, addr: u64, rw_len: u64) -> Result<()> {
    if slot as usize >= HW_BREAKPOINT_SLOTS {
        bail!("invalid hardware slot {slot}");
    }
    poke_debug_reg(pid, slot as usize, addr)?;
    let dr7 = peek_debug_reg(pid, 7).unwrap_or(0);
    poke_debug_reg(pid, 7, dr7_with_slot(dr7, slot, rw_len))?;
    Ok(())
}

/// DR7 with slot `slot` locally enabled (bit 2n) and its RW/LEN nibble at bit 16+4n.
pub(super) fn dr7_with_slot(dr7: u64, slot: u8, rw_len: u64) -> u64 {
    let enable = 1u64 << (2 * slot);
    let cond_shift = 16 + 4 * slot as u64;
    (dr7 | enable) & !(0b1111u64 << cond_shift) | ((rw_len & 0b1111) << cond_shift)
}

pub(super) fn clear_hw_breakpoint(pid: Pid, slot: u8) -> Result<()> {
    if slot as usize >= HW_BREAKPOINT_SLOTS {
        return Ok(());
    }
    let mut dr7 = peek_debug_reg(pid, 7).unwrap_or(0);
    let enable = 1u64 << (2 * slot);
    dr7 &= !enable;
    let cond_shift = 16 + 4 * slot as u64;
    dr7 &= !(0b1111u64 << cond_shift);
    poke_debug_reg(pid, 7, dr7)?;
    poke_debug_reg(pid, slot as usize, 0)?;
    Ok(())
}

/// Turn off the hardware breakpoints and watchpoints a session armed in `tid`'s debug
/// registers, and clear its debug status: a thread let go of, or taken over by a new
/// session (#613), must not trap on the old ones.
pub(super) fn disarm_debug_regs(tid: Pid) {
    let _ = poke_debug_reg(tid, 7, 0);
    let _ = poke_debug_reg(tid, 6, 0);
}
