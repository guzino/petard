// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Software breakpoints: planting, placement checks, kinds and limits,
//! removal, and restoring original bytes.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BreakpointKind {
    Software,
    Hardware,
    /// Data watchpoint in a DR slot: stops after a write (or read/write) of `len` bytes.
    Watch {
        rw: WatchRw,
        len: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchRw {
    Write,
    ReadWrite,
}

impl BreakpointKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            BreakpointKind::Software => "software",
            BreakpointKind::Hardware => "hardware",
            BreakpointKind::Watch {
                rw: WatchRw::Write, ..
            } => "watch_write",
            BreakpointKind::Watch {
                rw: WatchRw::ReadWrite,
                ..
            } => "watch_rw",
        }
    }
}

pub(super) struct Breakpoint {
    pub(super) id: u64,
    pub(super) addr: u64,
    /// Original byte for software (int3) breakpoints.
    pub(super) original: Option<u8>,
    /// DR0..DR3 slot for hardware breakpoints.
    pub(super) hw_slot: Option<u8>,
    pub(super) kind: BreakpointKind,
    pub(super) enabled: bool,
    pub(super) hit_count: u64,
    /// Watchpoints: bytes at the watched address when last seen (set or last hit).
    pub(super) last_bytes: Option<Vec<u8>>,
    /// Only stop (or log) when this condition holds: compiled when set (symbols bound
    /// to addresses), so a hit only evaluates it; its text is what the agent passed,
    /// normalized.
    pub(super) condition: Option<Arc<crate::eval::CompiledExpr>>,
    /// `action: "log"`: record the hit and resume instead of stopping.
    pub(super) log: bool,
    /// `capture`: expressions evaluated on the hitting thread at each logged hit.
    pub(super) captures: Option<Arc<[String]>>,
    /// `captures`, compiled when set, in the same order.
    pub(super) capture_exprs: Option<Arc<[crate::eval::CompiledExpr]>>,
    /// Set by symbol or file:line: looked up again when the target execs.
    pub(super) origin: Option<SymbolicOrigin>,
    /// Its kept spec (#438): planted again by the next launch of the binary.
    pub(super) plan_id: Option<u64>,
    /// `threads` (#459): only these tids hit it. A DR slot is programmed on them only;
    /// an int3 traps every thread, and the others are stepped past it uncounted.
    pub(super) threads: Option<BTreeSet<i32>>,
    /// An internal stop of `step_over`, `step_out` or `run_to` (#493): never listed,
    /// removed when the operation ends.
    pub(super) temp: Option<TempStop>,
}

/// Which hits end a `step_over`, `step_out` or `run_to` (#493) at its internal
/// breakpoint. With `rsp` (`step_over`, `step_out`): the hits whose `rsp` is `rsp`, the
/// frame the operation returns to, so a deeper recursive return to the same address is
/// passed by. The frame is its stack, not the OS thread: a goroutine, fiber or coroutine
/// resumed on another thread returns there all the same (#997), and no other thread can
/// have that `rsp` at that address while it does. That holds only while the thread that
/// started the operation lives: once it has reached its exit (its PTRACE_EVENT_EXIT stop,
/// before the kernel frees its tid for `pthread_join`), its stack can be another thread's
/// (glibc caches thread stacks), so then only `tid`'s own hit counts, as before. Without
/// `rsp` (`run_to`): the hits of `tid` (any thread when `None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TempStop {
    pub(super) tid: Option<i32>,
    pub(super) rsp: Option<u64>,
}

impl TempStop {
    /// `live`: whether a thread of the target has not reached its exit.
    pub(super) fn admits(&self, tid: i32, rsp: Option<u64>, live: impl Fn(i32) -> bool) -> bool {
        let own = self.tid.is_none_or(|t| t == tid);
        match self.rsp {
            Some(r) => Some(r) == rsp && (own || self.tid.is_some_and(&live)),
            None => own,
        }
    }
}

/// The symbolic address a breakpoint was set with (#543).
pub(super) struct SymbolicOrigin {
    /// `symbol`, `symbol+off`, `module!symbol` or `file:line`, as the agent passed it.
    pub(super) spec: String,
    /// It resolved inside the main executable. Shared libraries are not mapped yet at
    /// the exec stop, so only these can be planted in the new image there.
    pub(super) in_main: bool,
}

/// `addr` of `set_breakpoint` when it names a symbol or source line rather than a number
/// or a register expression: the form an exec can look up again in the new image.
pub fn symbolic_spec(addr: &Value) -> Option<String> {
    let s = addr.as_str()?.trim();
    let numeric = crate::symbols::parse_number(s).is_some();
    let expression = s.contains('$') || s.contains("*(");
    let jit = s.starts_with("perf-map!");
    (!s.is_empty() && !numeric && !expression && !jit).then(|| s.to_string())
}

impl DebugSession {
    /// `condition` of `set_breakpoint`, normalized and compiled as it plants it: an error
    /// for a spelling it refuses, so a claim never takes it for a planted one (#891).
    pub(super) fn check_breakpoint_condition(&mut self, condition: &str) -> Result<()> {
        let cond =
            crate::eval::normalize_expr(condition).map_err(|e| anyhow!("condition: {e:#}"))?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let mut lookup = self.symbol_lookup();
        compile_condition(&cond, &regs, &mut lookup)?;
        Ok(())
    }

    /// Like [`Self::set_breakpoint_kind`], with the watch length and the resolved
    /// `symbol+off (file:line)` of `addr` in the result. A software breakpoint inside an
    /// instruction is refused unless `force`; a hardware one there only warns.
    #[allow(clippy::too_many_arguments)]
    pub fn set_breakpoint(
        &mut self,
        mut addr: u64,
        kind: &str,
        len: Option<u8>,
        condition: Option<&str>,
        log: bool,
        capture: &[String],
        force: bool,
        spec: Option<&str>,
    ) -> Result<serde_json::Value> {
        let captures = check_captures(capture, log)?;
        // Stored, echoed and parsed on every hit in its normalized form (#755).
        let condition = condition
            .map(|c| crate::eval::normalize_expr(c).map_err(|e| anyhow!("condition: {e:#}")))
            .transpose()?;
        // Compiled now (#441): a malformed condition or capture, or a symbol that does not
        // resolve (on a short-circuited side too), is refused here, not at the first
        // hit; hits evaluate the compiled form without looking symbols up again.
        let mut compiled_condition = None;
        let mut capture_exprs = None;
        if condition.is_some() || captures.is_some() {
            let tid = self.current_tid()?;
            let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
            let mut lookup = self.symbol_lookup();
            if let Some(cond) = &condition {
                compiled_condition = Some(Arc::new(compile_condition(cond, &regs, &mut lookup)?));
            }
            if let Some(caps) = &captures {
                let exprs = caps
                    .iter()
                    .map(|expr| {
                        crate::eval::compile(expr, &regs, &mut lookup)
                            .map_err(|e| anyhow!("capture `{expr}`: {e:#}"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                capture_exprs = Some(Arc::from(exprs));
            }
        }
        let condition = condition.as_deref();
        let mut prologue_note = None;
        let mut out = match kind.trim().to_ascii_lowercase().as_str() {
            k @ ("watch" | "watch_write" | "watch_rw" | "watch_readwrite") => {
                let rw = if k.starts_with("watch_r") {
                    WatchRw::ReadWrite
                } else {
                    WatchRw::Write
                };
                self.set_watchpoint(addr, rw, len.unwrap_or(8))?
            }
            k => {
                let software = matches!(k, "software" | "soft" | "");
                if let Some(body) = self.past_go_prologue(spec, addr) {
                    let name = spec.unwrap_or_default().trim();
                    prologue_note = Some((
                        addr,
                        format!(
                            "placed right after {name}'s Go stack check (cmp [r14+0x10]; jbe to \
                             runtime.morestack), before its frame is set up: a goroutine that \
                             grows its stack or is preempted at the check runs the entry again, \
                             which would stop twice for one call. The return address is still \
                             at [rsp] and the arguments in their registers. Set {name}+0 to \
                             stop at the entry itself."
                        ),
                    ));
                    addr = body;
                }
                let boundary = self.instruction_boundary(addr);
                if let InstructionBoundary::Inside(why) = &boundary {
                    if software && !force {
                        bail!(
                            "{why}. Pass force: true to plant anyway; if this function embeds data in .text, check with disassemble and pass force."
                        );
                    }
                }
                let mut out = self.set_breakpoint_kind(addr, kind)?;
                match boundary {
                    InstructionBoundary::Starts => {}
                    InstructionBoundary::Inside(why) if software => {
                        out["warning"] = serde_json::json!(format!(
                            "{why}; planted with force: executing it runs a corrupted instruction"
                        ));
                    }
                    InstructionBoundary::Inside(why) => {
                        out["warning"] = serde_json::json!(format!(
                            "{why}; a hardware execute breakpoint there never fires"
                        ));
                    }
                    InstructionBoundary::Unchecked(reason) => {
                        out["boundary_check"] = serde_json::json!(format!("skipped: {reason}"));
                    }
                }
                out
            }
        };
        if let Some(label) = self.resolver().ok().and_then(|r| r.label(addr)) {
            out["location"] = serde_json::json!(label);
        }
        out["addr_hex"] = serde_json::json!(format!("0x{addr:x}"));
        if let Some((entry, note)) = prologue_note {
            out["function_entry_hex"] = serde_json::json!(format!("0x{entry:x}"));
            out["placement"] = serde_json::json!(note);
        }
        if let Some(id) = out["id"].as_u64() {
            let origin = spec.and_then(|spec| {
                let resolver = self.resolver().ok()?;
                let main = resolver.main_module_path().ok();
                let in_main = resolver.module_of(addr).is_some_and(|m| Some(m.0) == main);
                Some(SymbolicOrigin {
                    spec: spec.to_string(),
                    in_main,
                })
            });
            if let Some(syms) = compiled_condition.as_ref().and_then(|c| c.symbols_json()) {
                out["condition_symbols"] = syms;
            }
            if let Some(bp) = self.active_slot_mut()?.breakpoints.get_mut(&id) {
                bp.condition = compiled_condition;
                bp.log = log;
                bp.captures = captures.clone();
                bp.capture_exprs = capture_exprs;
                bp.origin = origin;
            }
            if let Some(cond) = condition {
                out["condition"] = serde_json::json!(cond);
            }
            if let Some(c) = &captures {
                out["capture"] = serde_json::json!(c.as_ref());
            }
            if log {
                out["action"] = serde_json::json!("log");
            }
        }
        Ok(out)
    }

    /// Where a breakpoint on the bare function name `spec`, resolved to `addr`, goes past
    /// a Go function's stack check (#622), or `None` to stay on `addr`. A Go function
    /// opens with `cmp rsp|r12,[r14+0x10]; jbe` to a call of `runtime.morestack*`: a
    /// goroutine whose stack must grow, or that is asked to yield there (`stackguard0` set
    /// to `stackPreempt`), comes back to the first instruction and runs it again, so a
    /// breakpoint there reports one call twice. The breakpoint goes right after the `jbe`
    /// instead, which each call passes once. Nothing before it writes rsp or memory, so
    /// the frame is still the entry's: return address at `[rsp]`, arguments in their
    /// registers, `force_return` exact (`at_entry_frame`). Only when the entry is exactly
    /// that check (`disasm::go_stack_check`) and its slow path calls `runtime.morestack*`.
    /// A function without one (an optimized leaf, `//go:nosplit`), `name+0`, `file:line`,
    /// an address, and C, C++ or Go assembly functions stay on `addr`. Returns the
    /// address after the check.
    pub(super) fn past_go_prologue(&mut self, spec: Option<&str>, addr: u64) -> Option<u64> {
        let spec = spec?.trim();
        if spec.is_empty() || spec.contains(['+', ':']) {
            return None;
        }
        let resolver = self.resolver().ok()?;
        let loc = resolver.locate(addr)?;
        if loc.symbol.is_none() || loc.offset != 0 || !loc.file.as_deref()?.ends_with(".go") {
            return None;
        }
        let (start, size) = resolver.function_bounds(addr)?;
        let entry = self.read_code_unpatched(addr, 32).ok()?;
        let (after, slow) = crate::disasm::go_stack_check(&entry, addr)?;
        if after >= start + size {
            return None;
        }
        // The slow path spills the argument registers, then calls morestack.
        let slow_code = self.read_code_unpatched(slow, 96).ok()?;
        let call = crate::disasm::decode(&slow_code, slow, 16)
            .into_iter()
            .find(|i| i.flow.is_some())?;
        let callee = call.target.and_then(|t| resolver.locate(t)?.symbol)?;
        (call.flow == Some("call") && callee.starts_with("runtime.morestack")).then_some(after)
    }

    /// Whether `addr` starts an instruction. Symbol starts and DWARF line-table rows are
    /// known starts; otherwise the function is decoded linearly from the nearest known
    /// start below `addr`, so data embedded in `.text` only misleads the sweep up to the
    /// next line row. `force` covers what is left.
    pub(super) fn instruction_boundary(&mut self, addr: u64) -> InstructionBoundary {
        const MAX_FUNCTION: u64 = 64 * 1024;
        let Ok(resolver) = self.resolver() else {
            return InstructionBoundary::Unchecked("no symbols for the target");
        };
        let known = resolver.known_insn_start_at_or_before(addr);
        if known == Some(addr) {
            return InstructionBoundary::Starts;
        }
        let Some((start, size)) = resolver.function_bounds(addr) else {
            return InstructionBoundary::Unchecked("no sized symbol covers this address");
        };
        if size > MAX_FUNCTION {
            return InstructionBoundary::Unchecked("the covering function is over 64 KiB");
        }
        let sweep_from = known.filter(|&k| k >= start).unwrap_or(start);
        let window = (addr - sweep_from) as usize + crate::disasm::MAX_INSN_LEN;
        let Ok(bytes) = self.read_code_unpatched(sweep_from, window) else {
            return InstructionBoundary::Unchecked("the covering function is not readable");
        };
        let insns = crate::disasm::decode(&bytes, sweep_from, usize::MAX);
        let Some(i) = insns
            .iter()
            .position(|i| i.addr + i.bytes.len() as u64 > addr)
        else {
            return InstructionBoundary::Unchecked("decoding stopped before this address");
        };
        let insn = &insns[i];
        if insn.addr == addr {
            return InstructionBoundary::Starts;
        }
        let at = |a: u64| {
            resolver
                .locate(a)
                .and_then(|l| Some(format!("{}{}", l.symbol_offset()?, l.origin_marker())))
                .unwrap_or_else(|| format!("0x{a:x}"))
        };
        let next = insn.addr + insn.bytes.len() as u64;
        InstructionBoundary::Inside(format!(
            "0x{addr:x} ({}) is inside the instruction at {} ({}, {} bytes); nearest boundaries: {}, {}",
            at(addr),
            at(insn.addr),
            insn.text,
            insn.bytes.len(),
            at(insn.addr),
            at(next),
        ))
    }

    /// Planted int3s of the active target: address -> original byte. Empty without one.
    pub(super) fn breakpoint_shadow(&self) -> BTreeMap<u64, u8> {
        self.active_slot().map_or_else(
            |_| BTreeMap::new(),
            |slot| {
                slot.breakpoints
                    .values()
                    .filter_map(|bp| Some((bp.addr, bp.original?)))
                    .collect()
            },
        )
    }

    /// Target code at `[addr, addr + len)` up to the first unreadable byte, with planted
    /// int3s read back as the original bytes.
    pub(super) fn read_code_unpatched(&mut self, addr: u64, len: usize) -> Result<Vec<u8>> {
        let regions = memory::read_regions(self.mem_pid()?.as_raw())?;
        self.read_code_unpatched_in(&regions, addr, len)
    }

    /// `read_code_unpatched` with the target's mappings already read.
    pub(super) fn read_code_unpatched_in(
        &mut self,
        regions: &[memory::MemRegion],
        addr: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let via = self.mem_pid()?;
        let shadow = self.breakpoint_shadow();
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            addr,
            len,
            regions,
            &shadow,
        );
        let readable = chunk
            .holes
            .iter()
            .map(|h| h.addr.saturating_sub(addr) as usize)
            .min()
            .unwrap_or(chunk.bytes.len())
            .min(chunk.bytes.len());
        let mut bytes = chunk.bytes;
        bytes.truncate(readable);
        Ok(bytes)
    }

    /// Whether the instruction at breakpoint site `addr` is a system call instruction
    /// (`disasm::is_syscall`), planted int3s read as their original bytes. Asked on
    /// every step-off, so it reads only the instruction's bytes (up to the page end if
    /// the next page is unreadable). Unreadable code counts as not one.
    pub(super) fn syscall_insn_at(&self, addr: u64) -> bool {
        const LEN: usize = crate::disasm::MAX_INSN_LEN;
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let via = slot.mem_task();
        let to_page_end = (0x1000 - (addr & 0xfff)) as usize;
        let mut bytes = [0u8; LEN];
        let Some(n) = [LEN, to_page_end.min(LEN)]
            .into_iter()
            .find(|&n| read_proc_mem(via, addr, &mut bytes[..n]).is_ok())
        else {
            return false;
        };
        for bp in slot.breakpoints.values().filter(|bp| bp.addr >= addr) {
            let at = (bp.addr - addr) as usize;
            if let (Some(original), true) = (bp.original, at < n) {
                bytes[at] = original;
            }
        }
        crate::disasm::is_syscall(&bytes[..n])
    }

    /// For a crash: a planted software breakpoint inside (not at the start of) the
    /// instruction at the faulting pc, whose int3 is the likely cause.
    pub(super) fn breakpoint_inside_faulting_insn(&mut self, tid: Pid) -> Option<String> {
        let rip = get_user_regs(tid).ok()?.get("rip")?.as_u64()?;
        let bytes = self
            .read_code_unpatched(rip, crate::disasm::MAX_INSN_LEN)
            .ok()?;
        let insn = crate::disasm::decode(&bytes, rip, 1).into_iter().next()?;
        let end = rip + insn.bytes.len() as u64;
        let bp = self.active_slot().ok()?.breakpoints.values().find(|bp| {
            bp.enabled
                && matches!(bp.kind, BreakpointKind::Software)
                && bp.addr > rip
                && bp.addr < end
        })?;
        Some(format!(
            "the faulting instruction contains software breakpoint {} at +0x{:x}; its 0xCC changed this instruction",
            bp.id,
            bp.addr - rip
        ))
    }

    /// `kind` is `software` (int3) or `hardware` (DR0..DR3, max 4).
    pub fn set_breakpoint_kind(&mut self, addr: u64, kind: &str) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let kind = kind.trim().to_ascii_lowercase();
        match kind.as_str() {
            "software" | "soft" | "" => {
                // A second breakpoint on one address shares the first one's site: its
                // int3 is no program text (#576).
                // The internal ASan report breakpoint (#499) is not the agent's to see.
                let mut sharing = self.active_slot()?.software_ids_at(addr);
                sharing.retain(|&id| !is_internal_bp(id));
                // Not into data a memory guard protects (#845).
                let pid = self.require_pid()?.as_raw();
                self.refuse_guarded_int3(pid, addr, "set_breakpoint")?;
                let original = match self.active_slot()?.planted_original(addr) {
                    Some(o) => o,
                    None => {
                        let mut byte = [0u8; 1];
                        read_proc_mem(via, addr, &mut byte).map_err(|e| self.escalate_gone(e))?;
                        byte[0]
                    }
                };
                // While a vfork child shares the memory, `end_vfork` plants it.
                if !self.int3_lifted() {
                    write_proc_mem(via, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
                }
                let slot = self.active_slot_mut()?;
                let id = slot.next_bp_id;
                slot.next_bp_id += 1;
                slot.breakpoints.insert(
                    id,
                    Breakpoint {
                        id,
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
                        temp: None,
                    },
                );
                self.sync_ir_breakpoints();
                let mut out = serde_json::json!({
                    "id": id,
                    "addr": addr,
                    "kind": "software",
                    "hw_slot": Value::Null,
                });
                if !sharing.is_empty() {
                    out["shares_site_with"] = serde_json::json!(sharing);
                    out["note"] = format!(
                        "same address as breakpoint {}: one int3 serves both; each hit counts for every id there, each id's condition and action is evaluated, and the lowest stopping id is reported (others in also_hit)",
                        sharing[0]
                    )
                    .into();
                }
                Ok(out)
            }
            "hardware" | "hw" => {
                let slot_idx = self.free_hw_slot()?;
                install_hw_breakpoint(via, slot_idx as u8, addr)
                    .map_err(|e| self.escalate_gone(e))?;
                for tid in self.active_slot()?.tasks.tids() {
                    if tid != via.as_raw() {
                        let _ = install_hw_breakpoint(Pid::from_raw(tid), slot_idx as u8, addr);
                    }
                }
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
                        kind: BreakpointKind::Hardware,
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
                        temp: None,
                    },
                );
                self.sync_ir_breakpoints();
                Ok(serde_json::json!({
                    "id": id,
                    "addr": addr,
                    "kind": "hardware",
                    "hw_slot": slot_idx,
                    "hw_slots_remaining": HW_BREAKPOINT_SLOTS
                        - self
                            .active_slot()
                            .map(|s| s.hw_slots.iter().filter(|x| x.is_some()).count())
                            .unwrap_or(0),
                }))
            }
            other => bail!(
                "breakpoint kind must be software, hardware, watch_write or watch_rw, got {other}"
            ),
        }
    }

    pub fn breakpoint_limits(&self) -> Result<serde_json::Value> {
        let slot = self.active_slot().ok();
        let (scoped, slots) = self.scope_limits();
        let hw_used = slot
            .map(|s| s.hw_slots.iter().filter(|x| x.is_some()).count())
            .unwrap_or(0);
        let soft = slot
            .map(|s| {
                s.breakpoints
                    .values()
                    .filter(|b| matches!(b.kind, BreakpointKind::Software) && !is_internal_bp(b.id))
                    .count()
            })
            .unwrap_or(0);
        Ok(serde_json::json!({
            "arch": "x86_64",
            "software": {
                "limit": null,
                "used": soft,
                "note": "int3 soft breakpoints; unlimited aside from process memory"
            },
            "hardware": {
                "limit": HW_BREAKPOINT_SLOTS,
                "used": hw_used,
                "remaining": HW_BREAKPOINT_SLOTS.saturating_sub(hw_used),
                "slots": slots,
                "note": "DR0..DR3 shared by hardware breakpoints (execute) and data watchpoints (kind=watch_write or watch_rw, len 1/2/4/8, address aligned to len). A used slot lists threads (its breakpoint's thread scope, null for every thread) and armed_tids (the threads whose DR7 enables it, read back)"
            },
            "thread_scoped": scoped,
            "syscall_catches": self.syscall_catch_list(),
        }))
    }

    pub fn remove_breakpoint(&mut self, id: u64) -> Result<serde_json::Value> {
        // Petard's own breakpoints (ASan report stops, an operation's stop) are not the
        // agent's to remove.
        if is_internal_bp(id) {
            bail!("unknown breakpoint id {id}");
        }
        self.remove_any_breakpoint(id)
    }

    /// `remove_breakpoint` without the agent's id check: also removes an internal one.
    pub(super) fn remove_any_breakpoint(&mut self, id: u64) -> Result<serde_json::Value> {
        if let Some(out) = self.remove_syscall_catch(id) {
            return out;
        }
        let via = self.mem_pid()?;
        // A site left as the program has it (#880): its 0xCC may be the program's, so
        // removing the breakpoint writes nothing there.
        let left_site = self
            .require_pid()
            .is_ok_and(|pid| self.forget_left_site(pid.as_raw(), id));
        let slot = self.active_slot_mut()?;
        let bp = slot
            .breakpoints
            .remove(&id)
            .ok_or_else(|| anyhow!("unknown breakpoint id {id}"))?;
        // Another software breakpoint at this address keeps the int3, and the step-off
        // and any held traps there pass to it (#576).
        let mut left = None;
        let heir = if bp.original.is_some() {
            slot.software_ids_at(bp.addr).first().copied()
        } else {
            None
        };
        if let Some((bp_id, tid)) = slot.pending_rearm {
            if bp_id == id {
                slot.pending_rearm = heir.map(|h| (h, tid));
            }
        }
        if let Some(hw) = bp.hw_slot {
            if (hw as usize) < HW_BREAKPOINT_SLOTS {
                slot.hw_slots[hw as usize] = None;
            }
            for tid in slot.tasks.tids() {
                if tid != via.as_raw() {
                    let _ = clear_hw_breakpoint(Pid::from_raw(tid), hw);
                }
            }
            clear_hw_breakpoint(via, hw).map_err(|e| self.escalate_gone(e))?;
        } else if let (Some(original), None, false) = (bp.original, heir, left_site) {
            left = restore_int3(via, bp.addr, original).map_err(|e| self.escalate_gone(e))?;
            // The page no longer holds what Petard left there (#880).
            if let Ok(pid) = self.require_pid() {
                self.forget_page_copy(pid.as_raw(), bp.addr);
            }
        }
        let rewound = if bp.original.is_some() && heir.is_none() {
            self.rewind_held_traps(bp.addr)
        } else {
            Vec::new()
        };
        let dropped = match bp.hw_slot {
            Some(hw) if (hw as usize) < HW_BREAKPOINT_SLOTS => self.drop_held_dr_stops(hw),
            _ => Vec::new(),
        };
        let mut out = serde_json::json!({ "ok": true, "kind": bp.kind.name() });
        // Removing it drops its kept spec too (#438), only this project's (#865).
        self.bp_plan.drop_spec(bp.plan_id, &mut out);
        self.sync_ir_breakpoints();
        if !rewound.is_empty() {
            out["rewound_threads"] = serde_json::json!(rewound);
        }
        if !dropped.is_empty() {
            out["dropped_held_stops"] = serde_json::json!(dropped);
        }
        if let Some(found) = left {
            // The program wrote over the int3 since it was planted (#845).
            out["original_not_restored"] = serde_json::json!({
                "addr_hex": format!("0x{:x}", bp.addr),
                "found_hex": format!("{found:02x}"),
                "note": "the site no longer held 0xCC: the program wrote it since, so its byte was left as it is",
            });
        }
        Ok(out)
    }

    /// Other threads holding a stop from the freed debug-register slot `hw` would report
    /// it later against nothing (or against a breakpoint that reuses the slot): clear
    /// that DR6 bit and drop the stop when no other slot fired. Returns the tids.
    fn drop_held_dr_stops(&mut self, hw: u8) -> Vec<i32> {
        let Ok(slot) = self.active_slot_mut() else {
            return Vec::new();
        };
        let bit = 1u64 << hw;
        let mut dropped = Vec::new();
        for tid in slot.tasks.tids() {
            let Some(task) = slot.tasks.get_mut(tid) else {
                continue;
            };
            if !matches!(task.held, Some(WaitStatus::Stopped(_, Signal::SIGTRAP))) {
                continue;
            }
            let tp = Pid::from_raw(tid);
            let Ok(dr6) = peek_debug_reg(tp, 6) else {
                continue;
            };
            if dr6 & bit == 0 || poke_debug_reg(tp, 6, dr6 & !bit).is_err() {
                continue;
            }
            // A SIGTRAP the program sent is its own (#489): its stop stays.
            let sent = siginfo::is_sent_trap(task.held_siginfo);
            if (dr6 & !bit) & 0xF == 0 && !is_int3_trap(tp) && !sent {
                task.held = None;
                task.held_siginfo = None;
                dropped.push(tid);
            }
        }
        dropped
    }

    /// Other threads that executed a software breakpoint's int3 in the same run as the
    /// reported stop hold a SIGTRAP with RIP one byte past `addr`. Once that breakpoint
    /// is gone, nothing would rewind them: put RIP back on `addr` (the restored
    /// original instruction) and drop the held stop, which belonged to the removed
    /// breakpoint. Returns the rewound tids.
    pub(super) fn rewind_held_traps(&mut self, addr: u64) -> Vec<i32> {
        let Ok(slot) = self.active_slot() else {
            return Vec::new();
        };
        let tgid = slot.pid.as_raw();
        let held_traps: Vec<i32> = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|&tid| {
                slot.tasks.get(tid).is_some_and(|t| {
                    matches!(t.held, Some(WaitStatus::Stopped(_, Signal::SIGTRAP)))
                })
            })
            .collect();
        let mut rewound = Vec::new();
        for tid in held_traps {
            let tp = Pid::from_raw(tid);
            let Ok(mut regs) = get_user_regs(tp) else {
                continue;
            };
            if regs.get("rip").and_then(Value::as_u64) != Some(addr.wrapping_add(1)) {
                continue;
            }
            // Only an int3 trap belongs to the breakpoint. A data watchpoint after a
            // 1-byte instruction at `addr`, or a SIGTRAP the program sent itself, also
            // leaves RIP there: those stops are kept. A sent SIGTRAP proven to be an int3
            // hit merged with the program's (#657, #661) is the breakpoint's: the
            // program's SIGTRAP goes back to it, blocked (`program_trap`) or, its handler
            // still in place, queued again now.
            let held_si = self
                .active_slot()
                .ok()
                .and_then(|s| s.tasks.get(tid))
                .and_then(|t| t.held_siginfo);
            let (hit, merged) = if is_int3_trap(tp) {
                (true, None)
            } else if siginfo::is_sent_trap(held_si)
                && self.sent_trap_past_site(tid, addr.wrapping_add(1)) == PastSite::Hit
            {
                (true, held_si.filter(|_| sigtrap_reset_by_kernel(tid)))
            } else {
                (false, None)
            };
            if !hit {
                continue;
            }
            regs["rip"] = serde_json::json!(addr);
            if set_user_regs(tp, &regs).is_err() {
                continue;
            }
            if siginfo::is_sent_trap(held_si) && merged.is_none() {
                requeue_signal_with(tgid, tid, Signal::SIGTRAP, held_si);
            }
            if let Some(task) = self
                .active_slot_mut()
                .ok()
                .and_then(|s| s.tasks.get_mut(tid))
            {
                task.held = None;
                task.held_siginfo = None;
                task.program_trap = merged;
            }
            rewound.push(tid);
        }
        rewound
    }
}

/// Where an execute breakpoint address falls in the decoded code of its function.
pub(super) enum InstructionBoundary {
    Starts,
    /// Inside an instruction: the containing instruction and the nearest boundaries.
    Inside(String),
    /// Not checked, and why.
    Unchecked(&'static str),
}

pub(super) fn restore_slot_originals(slot: &TargetSlot) {
    let via = slot.mem_task();
    for bp in slot.breakpoints.values() {
        if let Some(original) = bp.original {
            let _ = restore_int3(via, bp.addr, original);
        }
        if let Some(hw) = bp.hw_slot {
            for tid in slot.tasks.tids() {
                let _ = clear_hw_breakpoint(Pid::from_raw(tid), hw);
            }
        }
    }
}
