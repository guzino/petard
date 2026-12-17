// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `step_over`, `step_out` and `run_to` (#493): run the target to an internal
//! breakpoint, then remove it.
//!
//! The internal breakpoint is a software breakpoint like the user's (same int3 site
//! sharing, step-off and held-trap handling), with an id outside the user's range and
//! a [`TempStop`]: only the hit in its frame (`rsp` after the return) ends `step_over` and
//! `step_out`, on any thread while the thread that started it lives (a goroutine or fiber
//! can come back on another one, #997), and only `tid`'s ends `run_to {tid}`. A hit in
//! another frame (another thread's stack, or a deeper recursive call returning to the same
//! address) is stepped past without counting (`AutoResume::Internal`). It is never listed
//! (`breakpoint_limits`, IR) and is removed however the operation ends: a user
//! breakpoint, a signal, the exit or the timeout end it first with their own stop.

use super::*;

impl DebugSession {
    /// `step_over`: a `call` (any form) or a `rep`-prefixed string instruction at the
    /// current thread's pc runs to the next instruction, in this frame; anything else is
    /// one `step`. A system call (`syscall`, `sysenter`, `int n`) is not a call here: it
    /// may never come back to the next instruction (`rt_sigreturn`, `execve`, `exit`),
    /// so it is one `step` too.
    pub fn step_over(&mut self, timeout: Option<Duration>) -> Result<Value> {
        let tid = self.current_tid()?;
        let regs = read_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let bytes = self.read_code_unpatched(regs.rip, crate::disasm::MAX_INSN_LEN)?;
        let insn = crate::disasm::decode(&bytes, regs.rip, 1)
            .into_iter()
            .next()
            .filter(|i| !i.invalid);
        let over = insn.as_ref().filter(|i| {
            i.flow == Some("call") && !is_system_call(&i.text)
                || i.text.starts_with("rep") && is_string_op(&i.text)
        });
        let Some(insn) = over else {
            let mut out = self.step_with(timeout)?;
            out["operation"] = serde_json::json!({
                "kind": "step_over",
                "over": false,
                "note": "not a call or rep string instruction (system calls are stepped, not run over): one instruction was stepped",
            });
            return Ok(out);
        };
        let next = regs.rip + insn.bytes.len() as u64;
        let temp = TempStop {
            tid: Some(tid.as_raw()),
            rsp: Some(regs.rsp),
        };
        let info = serde_json::json!({ "over": insn.text });
        self.run_with_temp("step_over", next, temp, timeout, info)
    }

    /// `step_out {frame}`: run until frame `frame` (0: the current function) returns to
    /// its caller, in the caller's frame, and report the return registers. Fails before
    /// resuming anything when the stack does not unwind that far.
    pub fn step_out(&mut self, frame: usize, timeout: Option<Duration>) -> Result<Value> {
        if frame >= 256 {
            bail!("frame {frame} is past the 256 frames backtrace numbers");
        }
        let via = self.mem_pid()?;
        let tid = self.current_tid()?;
        let regs = read_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let resolver = self.resolver()?;
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let (mut pc, mut sp, mut bp) = (regs.rip, regs.rsp, regs.rbp);
        let mut compat = regs.cs == super::unwind::USER32_CS;
        let mut depth = 0;
        let (ret, caller_sp) = loop {
            let (ra, new_sp, new_bp, how) =
                unwind_step(&resolver, &read_u64, depth, pc, sp, bp, compat).map_err(|why| {
                    anyhow!("step_out: frame {depth} does not unwind ({why}); nothing was resumed")
                })?;
            if ra < 0x1000 || new_sp <= sp {
                bail!("step_out: frame {depth} is the outermost_frame; nothing was resumed");
            }
            if how == super::unwind::FP_UNVERIFIED {
                // rbp is an outer frame's: its chain would skip frames and run them to
                // completion (#902).
                let name = resolver
                    .locate_frame(pc, depth)
                    .map_or_else(|| format!("0x{pc:x}"), |l| l.label());
                bail!(
                    "step_out: frame {depth} ({name}) has no CFI and its function does not \
                     set up a frame pointer (or the pc is before it does), so where it \
                     returns is unknown: the frame-pointer chain is an outer frame's; \
                     nothing was resumed. Use run_to on the caller's return address, or \
                     step until the function returns"
                );
            }
            compat |= how == super::unwind::FAR_CALL;
            if depth == frame {
                break (ra, new_sp);
            }
            (pc, sp, bp) = (ra, new_sp, new_bp);
            depth += 1;
        };
        let returned_from = resolver
            .locate_frame(pc, frame)
            .map(|l| l.symbol.clone().unwrap_or_else(|| l.label()));
        let temp = TempStop {
            tid: Some(tid.as_raw()),
            rsp: Some(caller_sp),
        };
        let info = serde_json::json!({ "frame": frame, "returned_from": returned_from });
        let mut out = self.run_with_temp("step_out", ret, temp, timeout, info)?;
        if out["operation"]["completed"] == true {
            // The thread the frame returned on: another one than it left from when a
            // goroutine or fiber moved meanwhile (#997).
            let on = out["stop_reason"]["tid"]
                .as_i64()
                .and_then(|t| i32::try_from(t).ok())
                .map_or(tid, Pid::from_raw);
            out["return_value"] = return_value(on);
            out["returned_from"] = serde_json::json!(returned_from);
        }
        Ok(out)
    }

    /// `run_to {addr, tid?}`: run until `addr` is reached (by `tid` only, when given).
    pub fn run_to(
        &mut self,
        addr: u64,
        tid: Option<i32>,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        self.require_live_pid()?;
        if let Some(t) = tid {
            let slot = self.active_slot()?;
            if !slot.tasks.contains(t) {
                bail!(
                    "unknown thread {t}; threads: {:?} (call list_threads)",
                    slot.tasks.tids()
                );
            }
        }
        let mut info = serde_json::json!({ "tid": tid });
        match self.instruction_boundary(addr) {
            InstructionBoundary::Starts => {}
            InstructionBoundary::Inside(why) => {
                bail!("run_to: {why}; the internal breakpoint goes on an instruction start")
            }
            // Executable (checked in `run_with_temp`), but no sized symbol to decode from.
            InstructionBoundary::Unchecked(reason) => {
                info["boundary_check"] = serde_json::json!(format!("skipped: {reason}"));
            }
        }
        let temp = TempStop { tid, rsp: None };
        self.run_with_temp("run_to", addr, temp, timeout, info)
    }

    /// Plant the internal breakpoint at `addr`, `continue`, and remove it again. The
    /// result is `continue`'s, with `operation {kind, target_hex, location, completed}`;
    /// a stop at the internal breakpoint is reported as `kind`, without a breakpoint id.
    fn run_with_temp(
        &mut self,
        kind: &'static str,
        addr: u64,
        temp: TempStop,
        timeout: Option<Duration>,
        info: Value,
    ) -> Result<Value> {
        let pid = self.require_live_pid()?.as_raw();
        // Only code: an int3 in data would corrupt what the program reads there, and
        // restoring the saved byte afterwards could undo the program's own write.
        let maps = self.maps().map_err(|e| self.escalate_gone(e))?;
        match maps.iter().find(|m| m.start <= addr && addr < m.end) {
            Some(m) if m.perms.as_bytes().get(2) == Some(&b'x') => {}
            Some(m) => bail!(
                "{kind}: 0x{addr:x} is not in an executable mapping ({} {}): the internal \
                 breakpoint goes on code only; nothing was resumed",
                m.perms,
                if m.path.is_empty() {
                    "anonymous"
                } else {
                    m.path.as_str()
                }
            ),
            None => bail!("{kind}: 0x{addr:x} is not mapped; nothing was resumed"),
        }
        // In a `no_agent_write` range the internal int3 goes on code only, as
        // `set_breakpoint`'s (#878): writable code (a JIT buffer, RWX data) is refused.
        self.refuse_guarded_int3(pid, addr, kind)?;
        // Already there (`run_to` the current pc, or into a recursion from its entry):
        // leave it first, so the operation stops at the next arrival, not in place. The
        // thread checked is the one the operation waits for (`run_to {tid}`), stepped as
        // the current thread for that one step.
        let current = self.current_tid()?;
        let tid = temp.tid.map(Pid::from_raw).unwrap_or(current);
        let mut carried: Option<Value> = None;
        if read_user_regs(tid).map_err(|e| self.escalate_gone(e))?.rip == addr {
            self.active_slot_mut()?.tasks.current = tid.as_raw();
            let first = self.step_with(timeout);
            // The previous current thread comes back only after a plain step: a step that
            // stopped on anything else (a breakpoint, watchpoint, signal, a thread's exit)
            // is reported on the thread that stopped, which the stop made current, and
            // stays so: what follows (`get_regs`, `step`, `backtrace`) acts on it (#831).
            let plain_step = first
                .as_ref()
                .map_or(true, |f| f["stop_reason"]["kind"] == "step");
            if plain_step {
                if let Some(slot) = self.targets.get_mut(&pid) {
                    if slot.tasks.contains(current.as_raw()) {
                        slot.tasks.current = current.as_raw();
                    }
                }
            }
            let mut first = first?;
            if first["stop_reason"]["kind"] == "step" {
                // Discarded below: its once-only guard notices go on the stop reported.
                carried = Some(first["stop_reason"].clone());
            }
            if first["stop_reason"]["kind"] != "step" {
                first["operation"] = serde_json::json!({
                    "kind": kind,
                    "target": addr,
                    "target_hex": format!("0x{addr:x}"),
                    "completed": false,
                    "note": "the step off the current pc stopped first; nothing was planted",
                });
                return Ok(first);
            }
        }
        let via = self.mem_pid()?;
        let original = match self.active_slot()?.planted_original(addr) {
            Some(o) => o,
            None => {
                let mut byte = [0u8; 1];
                read_proc_mem(via, addr, &mut byte)
                    .map_err(|e| anyhow!("{kind}: cannot read the code at 0x{addr:x}: {e:#}"))?;
                byte[0]
            }
        };
        if !self.int3_lifted() {
            write_proc_mem(via, addr, &[0xCC])
                .map_err(|e| anyhow!("{kind}: cannot plant at 0x{addr:x}: {e:#}"))?;
        }
        self.active_slot_mut()?.breakpoints.insert(
            TEMP_BP_ID,
            Breakpoint {
                id: TEMP_BP_ID,
                addr,
                original: Some(original),
                hw_slot: None,
                kind: BreakpointKind::Software,
                enabled: true,
                hit_count: 0,
                last_bytes: None,
                condition: None,
                log: false,
                captures: None,
                capture_exprs: None,
                origin: None,
                plan_id: None,
                threads: None,
                temp: Some(temp),
            },
        );
        let out = self.cont(timeout);
        // However it ended: gone with the process, or removed (int3 restored, a held hit
        // of another thread rewound).
        let passed = self
            .targets
            .get(&pid)
            .and_then(|s| s.breakpoints.get(&TEMP_BP_ID))
            .map(|b| b.hit_count);
        if passed.is_some() {
            let _ = self.remove_any_breakpoint(TEMP_BP_ID);
        }
        let mut out = out?;
        if let Some(first) = &carried {
            super::guards::carry_guard_notices(first, &mut out["stop_reason"]);
        }
        let reason = &mut out["stop_reason"];
        let mut completed = false;
        if reason["breakpoint_id"].as_u64().is_some_and(is_temp_bp) {
            completed = true;
            reason["kind"] = serde_json::json!(kind);
            if let Some(obj) = reason.as_object_mut() {
                obj.remove("breakpoint_id");
            }
        }
        if let Some(also) = reason["also_hit"].as_array_mut() {
            let before = also.len();
            also.retain(|id| !id.as_u64().is_some_and(is_temp_bp));
            // A user breakpoint on the same instruction stopped too: reached all the same.
            completed |= also.len() != before;
            if also.is_empty() {
                if let Some(obj) = reason.as_object_mut() {
                    obj.remove("also_hit");
                }
            }
        }
        let location = self.resolver().ok().and_then(|r| r.label(addr));
        let mut op = serde_json::json!({
            "kind": kind,
            "target": addr,
            "target_hex": format!("0x{addr:x}"),
            "location": location,
            "completed": completed,
            // Hits by other threads or deeper frames, stepped past.
            // (Every trap at the site counts as a hit, the one that ended it too.)
            "passed": passed.unwrap_or(0).saturating_sub(u64::from(completed)),
        });
        if let (Some(op), Some(extra)) = (op.as_object_mut(), info.as_object()) {
            for (k, v) in extra {
                op.insert(k.clone(), v.clone());
            }
        }
        if !completed {
            op["note"] = serde_json::json!(
                "another stop came first (breakpoint, signal, exit or timeout): the operation \
                 ended there and its internal breakpoint was removed"
            );
        }
        out["operation"] = op;
        Ok(out)
    }
}

/// `syscall`, `sysenter` and `int n` (iced counts the first two as calls).
fn is_system_call(text: &str) -> bool {
    let op = text.split_whitespace().next().unwrap_or_default();
    matches!(
        op,
        "syscall" | "sysenter" | "int" | "int1" | "int3" | "into"
    )
}

/// `movs`, `stos`, `cmps`, `scas`, `lods`, `ins`, `outs` after a `rep` prefix.
fn is_string_op(text: &str) -> bool {
    let op = text.split_whitespace().nth(1).unwrap_or_default();
    ["movs", "stos", "cmps", "scas", "lods", "ins", "outs"]
        .iter()
        .any(|s| op.starts_with(s))
}

/// The registers a function returns in (SysV x86-64): `rax`, `rdx` (the upper half of a
/// 128-bit value or a second word), and `xmm0` as a double and a float.
fn return_value(tid: Pid) -> Value {
    let Ok(regs) = read_user_regs(tid) else {
        return Value::Null;
    };
    let mut out = serde_json::json!({
        "rax": regs.rax,
        "rax_hex": format!("0x{:x}", regs.rax),
        "rax_i64": regs.rax as i64,
        "eax_i32": regs.rax as u32 as i32,
        "rdx": regs.rdx,
    });
    if let Ok(x) = super::fp_regs::xmm0_of(tid) {
        let f64v = f64::from_le_bytes(x[..8].try_into().unwrap_or_default());
        let f32v = f32::from_le_bytes(x[..4].try_into().unwrap_or_default());
        out["xmm0_f64"] = float(f64v);
        out["xmm0_f32"] = float(f64::from(f32v));
        out["xmm0_hex"] = serde_json::json!(x
            .iter()
            .rev()
            .map(|b| format!("{b:02x}"))
            .collect::<String>());
    }
    out
}

/// A float as JSON; non-finite values as strings (`NaN`, `inf`).
fn float(x: f64) -> Value {
    if x.is_finite() {
        serde_json::json!(x)
    } else {
        serde_json::json!(x.to_string())
    }
}
