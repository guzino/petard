// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `force_return`: pop the current frame with a typed return value.

use super::*;

impl DebugSession {
    /// `force_return` (#481): pop frames `0..=frame` of the current thread as if the
    /// function in `frame` returned now, with `rax` (and `rdx`, `xmm0`) set to the chosen
    /// value. The caller's pc, sp and callee-saved registers come from `.eh_frame` (at a
    /// function's first instruction without CFI, from `[rsp]`); no frame pointer is
    /// assumed. A pop that cannot restore every callee-saved register is refused as
    /// `unsafe_pop` unless `force`. The skipped code does not run.
    pub fn force_return(&mut self, req: &ForceReturn) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        self.refuse_at_exit_stop("force_return", true)?;
        let tid = self.current_tid()?;
        let raw_tid = tid.as_raw();
        if req.frame >= 256 {
            bail!(
                "frame {} is past the 256 frames backtrace numbers",
                req.frame
            );
        }
        {
            let slot = self.active_slot()?;
            if slot.timeout_stop_unanswered {
                bail!("the target is still running (a continue timed out before it stopped): collect the stop with stop or continue {{timeout_ms}} first");
            }
            match slot.tasks.get(raw_tid) {
                None => bail!("thread {raw_tid} is not traced"),
                Some(t) if !t.stopped => bail!(
                    "thread {raw_tid} is not stopped: stop the target (stop or continue {{timeout_ms}}) first"
                ),
                Some(t) if t.held.is_some() => bail!(
                    "thread {raw_tid} has a stop that was not reported yet: continue or step reports it first"
                ),
                Some(_) => {}
            }
        }
        if let Some(features) = shadow_stack_features(raw_tid) {
            bail!(
                "thread {raw_tid} runs with a user shadow stack (x86_Thread_features: {features}): \
                 popping a frame without ret would fault at the caller's next ret"
            );
        }
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (old_pc, old_sp) = (reg("rip"), reg("rsp"));
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let mut pop = plan_frame_pop(&resolver, &read_u64, &regs, req.frame)
            .map_err(|why| anyhow!("cannot pop frame {}: {why}", req.frame))?;
        // Only scalar, {rax, rdx} and xmm0 returns are filled in: an sret or x87 return
        // is refused like an unrestorable register; an unknown return type is a warning.
        let &(top_depth, top_pc, _, _) = pop.popped.last().expect("at least one popped frame");
        let mut warnings = Vec::new();
        let gave_int = req.rax.is_some() || req.rdx.is_some();
        let i386 = super::unwind::fallback_word(
            &resolver,
            if top_depth == 0 {
                top_pc
            } else {
                top_pc.saturating_sub(1)
            },
            super::unwind::runs_32_bit(&regs),
        ) == 4;
        let (issue, float_width) = return_type_issue(
            &resolver,
            top_pc,
            top_depth,
            gave_int,
            req.float.as_ref(),
            i386,
        );
        match issue {
            Some(ReturnIssue::Unsafe(why)) => pop.unsafe_reasons.push(why),
            Some(ReturnIssue::Warn(why)) => warnings.push(why),
            None => {}
        }
        if !pop.unsafe_reasons.is_empty() && !req.force {
            bail!(
                "unsafe_pop: {}. Pass force: true to pop anyway; registers the unwinder cannot \
                 restore keep their current values",
                pop.unsafe_reasons.join("; ")
            );
        }

        // Write the caller's registers and the return value, then xmm0. orig_rax = -1 so
        // a thread stopped inside an interrupted syscall does not restart it at the new pc.
        let mut new_regs = serde_json::json!({
            "rip": pop.rip,
            "rsp": pop.rsp,
            "orig_rax": u64::MAX,
        });
        for (name, v) in crate::symbols::CALLEE_SAVED.iter().zip(pop.callee) {
            new_regs[*name] = serde_json::json!(v);
        }
        // esi and edi, which i386 code preserves, when a popped frame saved them (#899).
        for (name, v) in ["rsi", "rdi"].into_iter().zip(pop.esi_edi) {
            if let Some(v) = v {
                new_regs[name] = serde_json::json!(v);
            }
        }
        if let Some(rax) = req.rax {
            new_regs["rax"] = serde_json::json!(rax);
        }
        if let Some(rdx) = req.rdx {
            new_regs["rdx"] = serde_json::json!(rdx);
        }
        set_user_regs(tid, &new_regs).map_err(|e| self.escalate_gone(e))?;
        if let Some(f) = &req.float {
            if let Err(e) = set_xmm0(tid, f.bits(float_width)) {
                // Put the frame back so a failed call changes nothing.
                let _ = set_user_regs(tid, &regs);
                return Err(self.escalate_gone(e));
            }
        }

        // The thread sat on a breakpoint whose original byte is restored for its step-off.
        // It leaves that address now, so the int3 goes back without a step.
        let mut rearmed = None;
        let replant = {
            let slot = self.active_slot_mut()?;
            match slot.pending_rearm {
                Some((bp_id, t)) if t == raw_tid => {
                    let bp = slot.breakpoints.get(&bp_id);
                    match bp.map(|b| (b.addr, b.enabled && b.original.is_some())) {
                        // Returning onto the breakpoint itself: it stays stepped over.
                        Some((addr, _)) if addr == pop.rip => None,
                        Some((addr, armed)) => {
                            slot.pending_rearm = None;
                            armed.then_some((bp_id, addr))
                        }
                        None => {
                            slot.pending_rearm = None;
                            None
                        }
                    }
                }
                _ => None,
            }
        };
        if let Some((bp_id, addr)) = replant {
            // While a vfork child shares the memory, `end_vfork` plants it. In guarded
            // memory only while it is still code (#878): else it is disabled.
            let planted = if self.int3_lifted() {
                true
            } else {
                let gate = self.int3_gate(self.require_pid()?.as_raw());
                let planted = self
                    .plant_guarded_int3(via, gate.as_ref(), bp_id, addr)
                    .map_err(|e| self.escalate_gone(e))?;
                self.finish_int3_pass();
                planted
            };
            self.sync_ir_breakpoints();
            if planted {
                rearmed = Some(bp_id);
            }
        }
        // A fault raised inside the popped code belongs to it: do not deliver it at the
        // caller.
        let dropped_signal = self
            .active_slot_mut()?
            .tasks
            .get_mut(raw_tid)
            .and_then(|t| match t.deliver {
                Some(sig) if threads::is_fault(sig) => t.deliver.take(),
                _ => None,
            });
        let now = get_user_regs(tid).ok();
        self.memory
            .wrote(pid.as_raw(), now.clone().map(|r| (tid.as_raw(), r)));

        let hex = |v: u64| format!("0x{v:x}");
        let popped: Vec<Value> = pop
            .popped
            .iter()
            .map(|&(depth, pc, sp, how)| {
                let loc = resolver.locate_frame(pc, depth);
                serde_json::json!({
                    "frame": depth,
                    "pc_hex": hex(pc),
                    "sp_hex": hex(sp),
                    "label": loc.as_ref().map(|l| l.label()),
                    "unwound_by": how,
                })
            })
            .collect();
        let returned_from = resolver
            .locate_frame(top_pc, top_depth)
            .and_then(|l| l.symbol)
            .unwrap_or_else(|| hex(top_pc));
        let to = resolver
            .locate_frame(pop.rip, top_depth + 1)
            .map(|l| l.label())
            .unwrap_or_else(|| hex(pop.rip));
        let mut changed = serde_json::Map::new();
        let after = now.as_ref().unwrap_or(&new_regs);
        for name in ["rip", "rsp", "rax", "rdx", "orig_rax"]
            .into_iter()
            .chain(crate::symbols::CALLEE_SAVED)
            .chain(["rsi", "rdi"])
        {
            let (old, new) = (reg(name), after.get(name).and_then(Value::as_u64));
            if let Some(new) = new.filter(|&n| n != old) {
                changed.insert(
                    name.to_string(),
                    serde_json::json!({ "old": hex(old), "new": hex(new) }),
                );
            }
        }
        let mut value = serde_json::Map::new();
        if let Some(rax) = req.rax {
            value.insert("rax".into(), serde_json::json!(rax));
            value.insert("rax_hex".into(), serde_json::json!(hex(rax)));
            value.insert("rax_i64".into(), serde_json::json!(rax as i64));
        }
        if let Some(rdx) = req.rdx {
            value.insert("rdx".into(), serde_json::json!(rdx));
            value.insert("rdx_hex".into(), serde_json::json!(hex(rdx)));
        }
        if let Some(f) = &req.float {
            value.insert("xmm0".into(), f.given.clone());
            value.insert("float_size".into(), serde_json::json!(float_width));
        }
        let exact = pop.unsafe_reasons.is_empty() && warnings.is_empty();
        let mut out = serde_json::json!({
            "ok": true,
            "tid": raw_tid,
            "returned_from": returned_from,
            "to": to,
            "value": if value.is_empty() { Value::Null } else { Value::Object(value) },
            "popped_frames": pop.popped.len(),
            "popped": popped,
            "old": { "pc": old_pc, "pc_hex": hex(old_pc), "sp_hex": hex(old_sp) },
            "new": { "pc": pop.rip, "pc_hex": hex(pop.rip), "sp_hex": hex(pop.rsp) },
            "restored": pop.restored,
            "registers": changed,
            "exact": exact,
            "note": "The popped code did not run: its stores, frees, unlocks and cleanups did not happen.",
        });
        if !exact {
            let all: Vec<&String> = pop.unsafe_reasons.iter().chain(&warnings).collect();
            out["warnings"] = serde_json::json!(all);
        }
        if let Some(id) = rearmed {
            out["breakpoint_rearmed"] = serde_json::json!(id);
        }
        if let Some(sig) = dropped_signal {
            out["dropped_signal"] = serde_json::json!(sig.as_str());
        }

        // Evidence on the IR process node: the proof shows which function was forced.
        let event = serde_json::json!({
            "function": returned_from,
            "to": to,
            "value": out["value"].clone(),
            "pc": hex(old_pc),
            "tid": raw_tid,
            "popped_frames": pop.popped.len(),
            "exact": exact,
        });
        push_process_event(&mut self.active_slot_mut()?.forced_returns, event);
        self.sync_ir_process("stopped");
        Ok(out)
    }
}

/// A `force_return` request (#481).
#[derive(Debug, Default)]
pub struct ForceReturn {
    /// Innermost frame to keep popping through (0 = the current function).
    pub frame: usize,
    pub rax: Option<u64>,
    pub rdx: Option<u64>,
    /// The value for xmm0 as given.
    pub float: Option<ForceFloat>,
    /// Pop even when some callee-saved register cannot be restored.
    pub force: bool,
}

/// A floating-point `force_return` value for xmm0 (#552).
#[derive(Debug)]
pub struct ForceFloat {
    pub value: f64,
    /// `float_size` as given (4 or 8); `None` takes the DWARF return type's width.
    pub size: Option<u64>,
    /// The value as the caller wrote it, echoed in the result.
    pub given: Value,
}

impl ForceFloat {
    /// Low 64 bits of xmm0 holding the value as a `width`-byte float (4: a float in the
    /// low 32 bits, else a double).
    pub(super) fn bits(&self, width: u64) -> u64 {
        if width == 4 {
            u64::from((self.value as f32).to_bits())
        } else {
            self.value.to_bits()
        }
    }
}

/// The caller state after popping frames `0..=frame`.
#[derive(Debug)]
pub(super) struct FramePop {
    pub(super) rip: u64,
    pub(super) rsp: u64,
    /// Callee-saved registers as the caller sees them, in `CALLEE_SAVED` order.
    pub(super) callee: [u64; 6],
    /// Callee-saved registers recovered from the popped frames (not left as they were).
    pub(super) restored: Vec<&'static str>,
    /// esi and edi as the caller sees them, when a popped i386 frame saved them (#899):
    /// callee-saved in 32-bit code, held in rsi and rdi.
    pub(super) esi_edi: [Option<u64>; 2],
    /// Each popped frame: depth, pc, sp and how its caller was found.
    popped: Vec<(usize, u64, u64, &'static str)>,
    /// Why the pop may leave the caller with wrong registers; empty when it is exact.
    unsafe_reasons: Vec<String>,
}

/// `pc` in the function starting at `start` still has the entry's frame: it is the first
/// instruction, or the one right after Go's stack check (`disasm::go_stack_check`), which
/// touches only r12 and flags. Go binaries have no `.eh_frame`, so without this a
/// `force_return` at a Go function-name breakpoint would have no exact unwind (#622).
/// `read_u64` must read planted int3s back as the original bytes
/// (`read_u64_unpatched`): with a `name+0` breakpoint too, the check starts with 0xCC
/// and would not match (#631).
pub(super) fn at_entry_frame(read_u64: &dyn Fn(u64) -> Option<u64>, start: u64, pc: u64) -> bool {
    if pc == start {
        return true;
    }
    let mut code = Vec::with_capacity(32);
    for i in 0..4 {
        match read_u64(start + i * 8) {
            Some(word) => code.extend_from_slice(&word.to_le_bytes()),
            None => break,
        }
    }
    crate::disasm::go_stack_check(&code, start).is_some_and(|(after, _)| after == pc)
}

/// Unwind frames `0..=frame` from the registers `regs`, tracking the callee-saved
/// registers each frame restores. `.eh_frame` rules first; without CFI, a pc at its
/// function's first instruction, or right after a Go stack check, pops exactly
/// (`rip = [rsp]`, `rsp += 8`), and anything
/// else falls back to the frame-pointer chain and is marked unsafe. Errors are frames
/// that cannot be popped at all. In 32-bit code (an ELF32 module, or CS 0x23) stack
/// words are 4 bytes and esi and edi are callee-saved too (#899).
fn plan_frame_pop(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    regs: &Value,
    frame: usize,
) -> std::result::Result<FramePop, String> {
    use super::unwind::{fallback_word, read_word};
    use crate::symbols::{dwarf_reg_name, SavedRule, CALLEE_SAVED};
    let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
    let compat = super::unwind::runs_32_bit(regs);
    let mut callee = CALLEE_SAVED.map(reg);
    let (mut pc, mut sp) = (reg("rip"), reg("rsp"));
    let mut out = FramePop {
        rip: 0,
        rsp: 0,
        callee,
        restored: Vec::new(),
        esi_edi: [None; 2],
        popped: Vec::new(),
        unsafe_reasons: Vec::new(),
    };
    for depth in 0..=frame {
        let name = resolver
            .locate_frame(pc, depth)
            .map(|l| l.label())
            .unwrap_or_else(|| format!("0x{pc:x}"));
        let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
        let word = fallback_word(resolver, lookup, compat);
        let mut restore = |i: usize, v: u64, callee: &mut [u64; 6]| {
            callee[i] = v;
            if !out.restored.contains(&CALLEE_SAVED[i]) {
                out.restored.push(CALLEE_SAVED[i]);
            }
        };
        let (ra, cfa, how) = match resolver.frame_rule_or_why(lookup) {
            Ok(rule) => {
                let base = match rule.cfa_reg {
                    CfaReg::Rsp => sp,
                    CfaReg::Rbp => callee[1],
                };
                let cfa = base.wrapping_add_signed(rule.cfa_offset);
                let off = rule.ra_offset.ok_or_else(|| {
                    format!("frame {depth} ({name}) is the outermost frame: no caller to return to")
                })?;
                let read = |at: u64| read_word(read_u64, at, rule.word);
                let ra = read(cfa.wrapping_add_signed(off)).ok_or_else(|| {
                    format!("return address of frame {depth} ({name}) is unreadable")
                })?;
                let before = callee;
                for (i, rule) in rule.saved.iter().enumerate() {
                    let reg_name = CALLEE_SAVED[i];
                    let value = match *rule {
                        SavedRule::Unchanged => continue,
                        SavedRule::At(o) => {
                            let at = cfa.wrapping_add_signed(o);
                            read(at).ok_or_else(|| {
                                format!("{reg_name} saved by frame {depth} ({name}) at 0x{at:x} is unreadable")
                            })?
                        }
                        SavedRule::CfaPlus(o) => cfa.wrapping_add_signed(o),
                        SavedRule::InRegister(n) => {
                            let src = dwarf_reg_name(n);
                            let slot = src.and_then(|s| CALLEE_SAVED.iter().position(|c| *c == s));
                            match (slot, src) {
                                (Some(j), _) => before[j],
                                // Caller-saved registers are only known in the innermost frame.
                                (None, Some(s)) if depth == 0 => reg(s),
                                _ => {
                                    out.unsafe_reasons.push(format!(
                                        "callee-saved {reg_name} of frame {depth} ({name}) is held in a register that is not recovered"
                                    ));
                                    continue;
                                }
                            }
                        }
                        SavedRule::Unknown(why) => {
                            out.unsafe_reasons.push(format!(
                                "callee-saved {reg_name} not described by CFI in frame {depth} ({name}): {why}"
                            ));
                            continue;
                        }
                    };
                    restore(i, value, &mut callee);
                }
                for (i, rule) in rule.esi_edi.iter().flatten().enumerate() {
                    let reg_name = ["esi", "edi"][i];
                    let value = match *rule {
                        SavedRule::Unchanged => continue,
                        SavedRule::At(o) => {
                            let at = cfa.wrapping_add_signed(o);
                            read(at).ok_or_else(|| {
                                format!("{reg_name} saved by frame {depth} ({name}) at 0x{at:x} is unreadable")
                            })?
                        }
                        SavedRule::CfaPlus(o) => cfa.wrapping_add_signed(o),
                        _ => {
                            out.unsafe_reasons.push(format!(
                                "callee-saved {reg_name} of frame {depth} ({name}) is not restored by its CFI rule"
                            ));
                            continue;
                        }
                    };
                    out.esi_edi[i] = Some(value);
                    if !out.restored.contains(&reg_name) {
                        out.restored.push(reg_name);
                    }
                }
                (ra, cfa, "cfi")
            }
            Err(_)
                if depth == 0
                    && resolver
                        .function_bounds(pc)
                        .is_some_and(|(start, _)| at_entry_frame(read_u64, start, pc)) =>
            {
                // First instruction, or right past a Go stack check (where a breakpoint on
                // a Go function's name sits, #622): nothing pushed yet, the return
                // address is at [rsp].
                let ra = read_word(read_u64, sp, word)
                    .ok_or_else(|| format!("return address at [rsp] 0x{sp:x} is unreadable"))?;
                (ra, sp.wrapping_add(word), "entry")
            }
            Err(why) => {
                let bp = callee[1];
                // `no CFI`, or CFI whose CFA this unwinder cannot evaluate.
                let why = why.unwrap_or("no CFI");
                // rbp must be this frame's own: else its chain is an outer frame's and
                // the pop would skip frames (#902).
                if !super::unwind::frame_pointer_verified(resolver, read_u64, lookup) {
                    return Err(format!(
                        "{why} for frame {depth} ({name}) and its function does not set up a \
                         frame pointer (or the pc is before it does): the frame-pointer chain \
                         is an outer frame's, so where it returns is unknown (force cannot \
                         override this)"
                    ));
                }
                let saved = if word == 4 {
                    "ebx, esi, edi"
                } else {
                    "rbx, r12-r15"
                };
                out.unsafe_reasons.push(format!(
                    "{why} for frame {depth} ({name}) and it is past its first instruction: callee-saved registers it saved ({saved}) cannot be restored"
                ));
                if bp == 0 || bp < sp {
                    return Err(format!(
                        "{why} for frame {depth} ({name}) and rbp 0x{bp:x} is not a frame pointer above sp 0x{sp:x} (force cannot override this)"
                    ));
                }
                let (Some(ra), Some(saved)) = (
                    read_word(read_u64, bp.wrapping_add(word), word),
                    read_word(read_u64, bp, word),
                ) else {
                    return Err(format!(
                        "frame pointer chain of frame {depth} ({name}) is unreadable"
                    ));
                };
                restore(1, saved, &mut callee);
                (ra, bp.wrapping_add(2 * word), "frame_pointer")
            }
        };
        if ra < 0x1000 {
            return Err(format!(
                "frame {depth} ({name}) is the outermost frame: no caller to return to"
            ));
        }
        let word_read = if how == "cfi" { 8 } else { word };
        if super::unwind::far_call_eip(resolver, ra, word_read, compat).is_some() {
            return Err(format!(
                "frame {depth} ({name}) was entered by a far call from 32-bit code (lcall): \
                 force_return pops near frames only (force cannot override this)"
            ));
        }
        if cfa <= sp {
            return Err(format!(
                "the stack does not advance past frame {depth} ({name})"
            ));
        }
        out.popped.push((depth, pc, sp, how));
        pc = ra;
        sp = cfa;
    }
    out.rip = pc;
    out.rsp = sp;
    out.callee = callee;
    Ok(out)
}

/// A 32-bit function whose return type is unknown (#902): `force: true` writes eax
/// only, which is right for an integer or pointer return, not for a float (x87 st(0)) or
/// a struct (through a hidden pointer the callee pops).
fn unknown_i386_return(func: &str) -> ReturnIssue {
    ReturnIssue::Unsafe(format!(
        "return type of {func} unknown (no DWARF type): force: true writes eax only, which \
         is right for an integer or pointer return, not for a float (x87 st(0)) or a struct"
    ))
}

/// Why a forced return value may not reach the caller: `Unsafe` is refused unless
/// `force`, `Warn` only marks the result inexact.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReturnIssue {
    Unsafe(String),
    Warn(String),
}

/// Check the DWARF return type of the function in frame `depth` at `pc`: `force_return`
/// fills only scalar, {rax, rdx} and xmm0 returns. A struct over 16 bytes, or a C++ class
/// that is non-trivial for the purposes of calls at any size, comes back through a hidden
/// sret pointer and a `long double` (or 128-bit float) in x87 st(0) / a full xmm0, so
/// neither would be set; a class the DWARF cannot classify may be sret. A value given only
/// in the register the type does not use (`value` alone for a float, `float` alone for an
/// integer or pointer) leaves the register the caller reads stale. Without DWARF the type
/// is unknown. Also returns the width `float` is written at: the DWARF `float` / `double`
/// width when known (a `float_size` that disagrees is converted with a warning), else
/// `float_size` or 8.
fn return_type_issue(
    resolver: &crate::symbols::Resolver,
    pc: u64,
    depth: usize,
    gave_int: bool,
    float: Option<&ForceFloat>,
    i386: bool,
) -> (Option<ReturnIssue>, u64) {
    use crate::symbols::{CallPassing, ScalarKind};
    let given_width = float.and_then(|f| f.size).unwrap_or(8);
    let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
    let func = resolver
        .locate_frame(pc, depth)
        .and_then(|l| l.symbol)
        .unwrap_or_else(|| format!("0x{pc:x}"));
    // 32-bit code (#899) returns floating point in x87 st(0), never xmm0.
    if i386 && float.is_some() {
        return (
            Some(ReturnIssue::Unsafe(format!(
                "{func} is 32-bit code, which returns floating point in x87 st(0): \
                 force_return sets only xmm0"
            ))),
            given_width,
        );
    }
    // Only an aggregate return is classified (it may read the whole DWARF), and only here,
    // not for every frame_variables call.
    let found = resolver
        .module_of(lookup)
        .and_then(|(path, rel, _)| crate::symbols::return_passing(&path, rel).ok());
    let Some((return_type, passing)) = found else {
        if i386 {
            return (Some(unknown_i386_return(&func)), given_width);
        }
        return (
            Some(ReturnIssue::Warn(format!(
                "return type of {func} unknown (no DWARF): an sret struct or long double \
                 return would not be detected; only rax, rdx and xmm0 are set"
            ))),
            given_width,
        );
    };
    let Some((name, size, kind)) = return_type else {
        return (None, given_width);
    };
    let s = size.map(|s| format!(" ({s} bytes)")).unwrap_or_default();
    if i386 {
        let issue = match kind {
            Some(ScalarKind::Float) => Some(ReturnIssue::Unsafe(format!(
                "{func} is 32-bit code and returns {name}{s} in x87 st(0), which force_return \
                 does not set"
            ))),
            // A type with no size (no DWARF type for it): unknown, not an aggregate.
            None if size.is_none() => Some(unknown_i386_return(&func)),
            None => Some(ReturnIssue::Unsafe(format!(
                "{func} is 32-bit code and returns {name}{s} through a hidden pointer it pops \
                 on return (i386 ABI): the caller's buffer would not be filled"
            ))),
            Some(_) => None,
        };
        return (issue, given_width);
    }
    match passing {
        CallPassing::Value => {}
        CallPassing::Reference(why) => {
            return (
                Some(ReturnIssue::Unsafe(format!(
                    "{func} returns {name}{s} through a hidden sret pointer: {why}, so it is \
                     non-trivial for the purposes of calls (Itanium C++ ABI); the caller's \
                     buffer would not be filled"
                ))),
                given_width,
            )
        }
        CallPassing::Uncertain(why) => {
            return (
                Some(ReturnIssue::Unsafe(format!(
                    "{func} may return {name}{s} through a hidden sret pointer: {why}, so \
                     whether it is trivial for the purposes of calls is unknown; if it is not, \
                     the caller's buffer would not be filled"
                ))),
                given_width,
            )
        }
    }
    let issue = match (kind, size) {
        (Some(ScalarKind::Float), Some(s)) if s > 8 => Some(ReturnIssue::Unsafe(format!(
            "{func} returns {name} ({s} bytes) in x87 st(0) or a full xmm0, which force_return \
             does not set"
        ))),
        // _Float16 and the like: not a width force_return writes.
        (Some(ScalarKind::Float), s) if !matches!(s, Some(4 | 8)) => {
            let s = s
                .map(|s| format!("{s} bytes"))
                .unwrap_or("unknown size".into());
            Some(ReturnIssue::Unsafe(format!(
                "{func} returns {name} ({s}): force_return writes only a 4-byte float or an \
                 8-byte double to xmm0"
            )))
        }
        (None, Some(s)) if s > 16 => Some(ReturnIssue::Unsafe(format!(
            "{func} returns {name} ({s} bytes) through a hidden sret pointer: the caller's \
             buffer would not be filled"
        ))),
        (None, _) => Some(ReturnIssue::Warn(format!(
            "{func} returns the aggregate {name}: only rax, rdx and xmm0 are set, not placed \
             per the ABI classification of its fields"
        ))),
        (Some(ScalarKind::Float), _) if gave_int && float.is_none() => {
            Some(ReturnIssue::Warn(format!(
                "{func} returns {name} in xmm0, but only value (rax) was given: the caller \
                 reads a stale xmm0; pass float instead"
            )))
        }
        (Some(ScalarKind::Float), Some(w @ (4 | 8))) => {
            let f = float.map(|f| (f.size, f.value));
            let kind = if w == 4 { "float" } else { "double" };
            let issue = match f {
                Some((Some(g), _)) if g != w => Some(ReturnIssue::Warn(format!(
                    "{func} returns {name} ({w} bytes) but float_size {g} was given: the \
                     value was converted to a {w}-byte {kind}, which may round it"
                ))),
                Some((_, x)) if w == 4 && x.is_finite() && !(x as f32).is_finite() => {
                    Some(ReturnIssue::Warn(format!(
                        "{func} returns {name} (4 bytes): {x} is out of float range and \
                         became infinity"
                    )))
                }
                // Underflow: to zero, or to a denormal that keeps fewer bits.
                Some((_, x))
                    if w == 4
                        && x.is_finite()
                        && x != 0.0
                        && ((x as f32) == 0.0 || (x as f32).is_subnormal()) =>
                {
                    Some(ReturnIssue::Warn(format!(
                        "{func} returns {name} (4 bytes): {x} is below the normal float range \
                         and became {}",
                        x as f32
                    )))
                }
                _ => None,
            };
            return (issue, w);
        }
        (Some(k), _) if k != ScalarKind::Float && float.is_some() && !gave_int => {
            Some(ReturnIssue::Warn(format!(
                "{func} returns {name} in rax, but only float (xmm0) was given: the caller \
                 reads a stale rax; pass value instead"
            )))
        }
        _ => None,
    };
    (issue, given_width)
}

/// The thread's `x86_Thread_features` when they include a user shadow stack (CET `shstk`).
fn shadow_stack_features(tid: i32) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    let features = status
        .lines()
        .find_map(|l| l.strip_prefix("x86_Thread_features:"))?
        .trim();
    features
        .split_whitespace()
        .any(|f| f == "shstk")
        .then(|| features.to_string())
}

/// Set the low 64 bits of xmm0 to `low` and clear its high half.
fn set_xmm0(tid: Pid, low: u64) -> Result<()> {
    let mut fp: libc::user_fpregs_struct = unsafe { std::mem::zeroed() };
    let fp_ptr = &mut fp as *mut libc::user_fpregs_struct as *mut libc::c_void;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETFPREGS,
            tid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            fp_ptr,
        )
    };
    if ret == -1 {
        bail!("get fp regs failed: {}", Errno::last());
    }
    fp.xmm_space[0] = low as u32;
    fp.xmm_space[1] = (low >> 32) as u32;
    fp.xmm_space[2] = 0;
    fp.xmm_space[3] = 0;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_SETFPREGS,
            tid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            fp_ptr,
        )
    };
    if ret == -1 {
        bail!("set fp regs failed: {}", Errno::last());
    }
    Ok(())
}
