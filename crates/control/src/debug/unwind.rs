// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Backtraces and per-frame locals.

use super::*;

impl DebugSession {
    /// Unwind the active thread's stack: `.eh_frame` rules where the module has them,
    /// frame pointers otherwise, and kernel signal frames through their `ucontext`
    /// (#436, `unwind_regs`).
    ///
    /// Frames are one line each (`#3 0x55d0… array_construct+0x101 (py/objarray.c:164)`)
    /// so a deep stack fits the model's tool-result cap (#310); `detail` returns the full
    /// per-frame fields (pc, sp, symbol, file, line, unwind method) instead.
    pub fn backtrace(&mut self, max_frames: usize, detail: bool) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let max = max_frames.clamp(1, 256);
        let exec = self.executable_ranges();
        let (mut walked, ended) = super::unwind_regs::unwind_frames(
            &resolver,
            &read_u64,
            &|pc| exec.iter().any(|&(s, e)| s <= pc && pc < e),
            &regs,
            max,
            blocked_mask(tid.as_raw()),
            &crate::signals::deliveries(tid.as_raw()),
        );
        let end = match ended {
            Some(why) if walked.len() <= max => why,
            _ => "max_frames",
        };
        walked.truncate(max);
        let mut frames = Vec::new();
        for (depth, f) in walked.iter().enumerate() {
            let (pc, sp) = (f.pc(), f.sp());
            let loc = resolver.locate_frame(pc, f.locate_depth(depth));
            let signal = f.signal.map(crate::siginfo::signal_name);
            if !detail {
                let label = loc.as_ref().map_or_else(|| "??".to_string(), |l| l.label());
                let mut line = format!("#{depth} 0x{pc:x} {label}");
                if f.from_signal_frame {
                    line.push_str(&format!(
                        " [interrupted by {}]",
                        signal.as_deref().unwrap_or("a signal")
                    ));
                }
                frames.push(serde_json::json!(line));
            } else {
                let mut row = serde_json::json!({
                "frame": depth,
                "pc": pc,
                "pc_hex": format!("0x{pc:x}"),
                "label": loc.as_ref().map(|l| l.label()),
                "symbol": loc.as_ref().and_then(|l| l.symbol.clone()),
                "file": loc.as_ref().and_then(|l| l.file.clone()),
                "line": loc.as_ref().and_then(|l| l.line),
                "sp": sp,
                "unwound_by": f.how,
                });
                if f.from_signal_frame {
                    row["signal_frame"] = serde_json::json!(true);
                    row["signal"] = serde_json::json!(signal);
                    row["signal_source"] = serde_json::json!(f.signal_source);
                }
                frames.push(row);
            }
        }
        Ok(serde_json::json!({
            "pid": pid.as_raw(),
            "tid": tid.as_raw(),
            "frames": frames,
            "end": end,
        }))
    }

    /// The target's executable mappings `[start, end)`: a pc outside them ends an unwind
    /// (#902). Empty (nothing ends it) when the maps cannot be read.
    pub(super) fn executable_ranges(&mut self) -> Vec<(u64, u64)> {
        self.maps()
            .map(|maps| {
                maps.iter()
                    .filter(|m| m.perms.as_bytes().get(2) == Some(&b'x'))
                    .map(|m| (m.start, m.end))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The return addresses of frames 1..=n of the thread whose registers are `regs`,
    /// with the unwinder `backtrace` uses (#458): what `caller()` compares. Fewer when the
    /// unwind ends first.
    pub(super) fn caller_pcs(&mut self, regs: &Value, n: usize) -> Result<Vec<u64>> {
        let via = self.mem_pid()?;
        let resolver = self.resolver()?;
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (mut pc, mut sp, mut bp) = (reg("rip"), reg("rsp"), reg("rbp"));
        let mut compat = runs_32_bit(regs);
        let mut out = Vec::with_capacity(n);
        for depth in 0..n {
            let Ok((ra, new_sp, new_bp, how)) =
                unwind_step(&resolver, &read_u64, depth, pc, sp, bp, compat)
            else {
                break;
            };
            if ra < 0x1000 || new_sp <= sp {
                break;
            }
            compat |= how == FAR_CALL;
            out.push(ra);
            (pc, sp, bp) = (ra, new_sp, new_bp);
        }
        Ok(out)
    }

    /// The thread atoms of a condition or `evaluate` (#458) for thread `tid` (registers
    /// `regs`): `f` runs with its [`crate::eval::CondCtx`] and a memory reader.
    pub(super) fn with_cond_ctx<T>(
        &mut self,
        tid: Pid,
        regs: &Value,
        f: impl FnOnce(
            &mut crate::eval::CondCtx<'_>,
            &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
        ) -> T,
    ) -> T {
        let pid = self.active_pid().unwrap_or(tid.as_raw());
        let mut name = || thread_comm(pid, tid.as_raw());
        let mut callers = |n: usize| self.caller_pcs(regs, n);
        let mut ctx = crate::eval::CondCtx {
            tid: tid.as_raw() as u64,
            thread_name: &mut name,
            caller_pcs: &mut callers,
        };
        let mut read = |a: u64, l: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0u8; l];
            read_proc_mem(tid, a, &mut buf)?;
            Ok(buf)
        };
        f(&mut ctx, &mut read)
    }

    /// `frame_locals`: parameters and locals of stack frame `frame` (0 = innermost) by name,
    /// from DWARF, with where each lives and, for scalars, its current value (#309).
    ///
    /// Frame-base and stack-slot variables work in every frame. A variable held in a
    /// register is read in frame 0, in a caller from the callee-saved registers the
    /// unwinder recovered (rbx, rbp, r12-r15; caller-saved ones are gone), and in a frame
    /// a signal interrupted from its `ucontext` (#436).
    /// `names` keeps only these variables: the exact name if one matches, else names
    /// containing it (case ignored) (#478).
    pub fn frame_locals(
        &mut self,
        frame: usize,
        names: &[String],
        detail: bool,
    ) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        // Same numbering limit as `backtrace`.
        if frame >= 256 {
            return Err(anyhow!(
                "frame {frame} is past the 256 frames backtrace numbers"
            ));
        }
        // Frames 0..=frame with their registers (#436), and one more for this frame's CFA.
        let exec = self.executable_ranges();
        let (walked, ended) = super::unwind_regs::unwind_frames(
            &resolver,
            &read_u64,
            &|pc| exec.iter().any(|&(s, e)| s <= pc && pc < e),
            &regs,
            frame + 1,
            blocked_mask(tid.as_raw()),
            &crate::signals::deliveries(tid.as_raw()),
        );
        let Some(this) = walked.get(frame).cloned() else {
            let depth = walked.len() - 1;
            bail!(
                "frame {frame} is past the stack: {} at frame {depth}",
                ended.unwrap_or("it ends")
            );
        };
        let pc = this.pc();
        // This frame's CFA is the caller's sp after one more unwind step (not across a
        // signal frame: the interrupted code's sp is not this frame's CFA).
        let cfa = walked
            .get(frame + 1)
            .filter(|f| !f.from_signal_frame)
            .map(super::unwind_regs::FrameRegs::sp);
        // A caller's pc is a return address, past the call: look up the call itself
        // (code a signal interrupted is looked up as is).
        let lookup = this.lookup();
        let (path, rel, bias) = resolver
            .module_of(lookup)
            .ok_or_else(|| anyhow!("pc 0x{pc:x} is outside every mapped ELF file"))?;
        // The scope, and the types of the variables shown beyond a scalar (#445):
        // aggregates, strings and enums, from one read of the DWARF.
        let found = crate::symbols::dwarf_types::frame_variables_with_graphs(
            &path,
            rel,
            crate::value_render::Budget::COMPACT.depth,
            |scope| {
                let wanted =
                    NameFilter::new(names, scope.vars.iter().map(|v| v.name.as_str()), false);
                scope
                    .vars
                    .iter()
                    .filter(|v| wanted.keeps(&v.name))
                    .filter_map(|v| v.type_die)
                    .collect()
            },
        );
        let (scope, graphs) = match found {
            Ok(found) => found,
            // A frame in a library without DWARF (libc's start code): name it, list nothing.
            Err(e) => {
                let loc = resolver.locate_frame(pc, this.locate_depth(frame));
                let mut out = serde_json::json!({
                    "frame": frame,
                    "pc_hex": format!("0x{pc:x}"),
                    "label": loc.as_ref().map(|l| l.label()),
                    "var_count": 0,
                    "vars": [],
                    "note": format!("no variables: {e:#}"),
                });
                mark_call_line(&mut out, frame, loc.as_ref());
                return Ok(out);
            }
        };
        // Stopped on a function's first instructions (a breakpoint on its name): the
        // prologue has not stored parameters or set up the frame yet, so stack slots hold
        // stale data. Their values are withheld rather than shown wrong.
        // Before the body only stack slots are stale; a function whose variables all live in
        // registers or location lists (optimized code) reads fine at entry.
        let in_prologue = (frame == 0 || this.from_signal_frame)
            && scope.body_start.is_some_and(|b| rel < b)
            && scope.vars.iter().any(|v| {
                !v.location_listed
                    && matches!(
                        v.location,
                        crate::symbols::VarLocation::FrameBase(_)
                            | crate::symbols::VarLocation::RegisterOffset(..)
                    )
            });
        // Registers known in this frame (#436): all of them in frame 0 and in a frame a
        // signal interrupted; in a caller rsp, rip and the callee-saved registers the
        // unwinder recovered.
        let reg_value = |n: u16| -> Option<u64> { this.regs.get(n as usize).copied().flatten() };
        // Why a register variable has no value: vector / x87 registers (DWARF 17+) are not
        // read at all; caller-saved ones are not preserved across a call.
        let missing_reg = |n: u16| super::unwind_regs::missing_reg_reason(n, frame, &this);
        // Where an outer frame's register value comes from, for `detail`.
        let reg_source = |n: u16| -> Option<String> {
            let name = crate::symbols::dwarf_reg_name(n)?;
            (frame > 0 && reg_value(n).is_some()).then(|| {
                if this.from_signal_frame {
                    format!("signal frame {name}")
                } else {
                    format!("unwound {name}")
                }
            })
        };
        let frame_base = match scope.frame_base {
            crate::symbols::FrameBaseRule::Cfa => cfa,
            crate::symbols::FrameBaseRule::Register(n, off) => {
                reg_value(n).map(|v| v.wrapping_add_signed(off))
            }
            crate::symbols::FrameBaseRule::Unknown => None,
        };
        let wanted = NameFilter::new(names, scope.vars.iter().map(|v| v.name.as_str()), false);
        let total = scope.vars.len();
        let vars: Vec<Value> = scope
            .vars
            .iter()
            .filter(|v| wanted.keeps(&v.name))
            .map(|v| {
                use crate::symbols::VarLocation as L;
                let reg_label = |n: u16| {
                    crate::symbols::dwarf_reg_name(n)
                        .map_or_else(|| format!("reg{n}"), str::to_string)
                };
                let stale = in_prologue && !v.location_listed;
                let reg_via = match &v.location {
                    L::Register(n) | L::RegisterOffset(n, _) => reg_source(*n),
                    _ => None,
                };
                let (addr, raw, location, note): (Option<u64>, Option<u64>, String, Option<&str>) =
                    match &v.location {
                        L::FrameBase(off) if stale => (
                            None,
                            None,
                            format!("frame_base{off:+}"),
                            Some(PROLOGUE_NOTE),
                        ),
                        L::RegisterOffset(n, off) if stale => (
                            None,
                            None,
                            format!("{}{off:+}", reg_label(*n)),
                            Some(PROLOGUE_NOTE),
                        ),
                        L::FrameBase(off) => (
                            frame_base.map(|b| b.wrapping_add_signed(*off)),
                            None,
                            format!("frame_base{off:+}"),
                            frame_base.is_none().then_some("frame base unknown here"),
                        ),
                        L::Static(a) => (Some(a.wrapping_add(bias)), None, "static".into(), None),
                        L::RegisterOffset(n, off) => (
                            reg_value(*n).map(|r| r.wrapping_add_signed(*off)),
                            None,
                            format!("{}{off:+}", reg_label(*n)),
                            reg_value(*n).is_none().then(|| missing_reg(*n)),
                        ),
                        L::Register(n) => (
                            None,
                            reg_value(*n),
                            format!("in {}", reg_label(*n)),
                            reg_value(*n).is_none().then(|| missing_reg(*n)),
                        ),
                        L::Const(c) => (None, Some(*c as u64), "constant".into(), None),
                        L::Unavailable => (None, None, "optimized out".into(), None),
                        L::Unsupported(what) => (None, None, format!("unsupported: {what}"), None),
                    };
                // Scalars up to 8 bytes read from their address; register values as held.
                let raw = raw.or_else(|| {
                    let (at, n @ 1..=8) = (addr?, v.size?) else {
                        return None;
                    };
                    v.kind?;
                    let mut buf = vec![0u8; n as usize];
                    read_proc_mem(via, at, &mut buf).ok()?;
                    let mut word = [0u8; 8];
                    word[..buf.len()].copy_from_slice(&buf);
                    Some(u64::from_le_bytes(word))
                });
                let shown = match (raw, v.size, v.kind) {
                    (Some(r), Some(n), Some(k)) => Some(kind_value(r, n, k.as_str())),
                    (Some(r), _, _) => Some(format!("{}", r as i64)),
                    _ => None,
                };
                // Structs, arrays and strings compactly; an enum by its name.
                let rendered = match (addr, v.type_die.and_then(|d| graphs.get(&d))) {
                    (Some(at), Some(g))
                        if note.is_none() && (shown.is_none() || g.reads_as_text(g.root)) =>
                    {
                        Some(super::print_value::render_compact(
                            via, &resolver, g, g.root, at,
                        ))
                    }
                    _ => None,
                };
                // An enum held in a register (or a constant) by its name too.
                let named = match (addr, raw, v.type_die.and_then(|d| graphs.get(&d))) {
                    (None, Some(r), Some(g)) if note.is_none() => {
                        crate::value_render::enum_value_text(g, g.root, r)
                    }
                    _ => None,
                };
                let shown = rendered
                    .as_ref()
                    .map(|r| r.text.clone())
                    .or(named)
                    .or(shown);
                let role = if v.is_param { "param" } else { "local" };
                if detail {
                    serde_json::json!({
                        "name": v.name,
                        "role": role,
                        "type": v.type_name,
                        "size": v.size,
                        "kind": v.kind.map(|k| k.as_str()),
                        "location": location,
                        "addr": addr,
                        "addr_hex": addr.map(|a| format!("0x{a:x}")),
                        "value": shown,
                        "raw_hex": raw.map(|r| format!("0x{r:x}")),
                        "truncated": rendered.as_ref().map(|r| !r.truncated_by.is_empty()),
                        "decl_line": v.decl_line,
                        "note": note,
                        "via": reg_via,
                    })
                } else {
                    let mut s = format!("{role} {}: {}", v.name, v.type_name);
                    match addr {
                        Some(a) => s.push_str(&format!(" @0x{a:x}")),
                        None => s.push_str(&format!(" ({location})")),
                    }
                    if let Some(val) = &shown {
                        s.push_str(&format!(" = {val}"));
                    } else if let Some(why) = note {
                        s.push_str(&format!(" ({why})"));
                    }
                    serde_json::json!(s)
                }
            })
            .collect();
        let loc = resolver.locate_frame(pc, this.locate_depth(frame));
        let mut out = serde_json::json!({
            "frame": frame,
            "pc_hex": format!("0x{pc:x}"),
            "function": scope.function,
            "label": loc.as_ref().map(|l| l.label()),
            "frame_base_hex": frame_base.map(|b| format!("0x{b:x}")),
            "var_count": total,
            "vars": vars,
        });
        if this.from_signal_frame {
            out["signal_frame"] = serde_json::json!(true);
            out["signal"] = serde_json::json!(this.signal.map(crate::siginfo::signal_name));
            out["signal_source"] = serde_json::json!(this.signal_source);
        } else if frame == 0 || !this.exact_pc {
            mark_call_line(&mut out, frame, loc.as_ref());
        }
        if in_prologue {
            let body = scope.body_start.map(|b| b.wrapping_add(bias));
            out["in_prologue"] = serde_json::json!(true);
            out["body_start_hex"] = serde_json::json!(body.map(|b| format!("0x{b:x}")));
            out["note"] = serde_json::json!(format!(
                "stopped in {}'s prologue: stack parameters and locals are not stored yet; step \
                 or set a breakpoint at {} to read them",
                scope.function,
                body.and_then(|b| resolver.locate(b))
                    .map_or_else(|| "the first statement".into(), |l| l.label()),
            ));
        }
        if !wanted.is_empty() {
            out["names"] = wanted.echo();
            out["vars_filtered_out"] = serde_json::json!(total - vars.len());
        }
        Ok(out)
    }
}

/// Thread `tid`'s name: `/proc/<pid>/task/<tid>/comm` without its newline.
pub(super) fn thread_comm(pid: i32, tid: i32) -> Result<String> {
    let comm = fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"))
        .map_err(|e| anyhow!("thread {tid}'s name (comm): {e}"))?;
    Ok(comm.trim_end_matches('\n').to_string())
}

/// One unwind step from frame `depth` at (pc, sp, bp): the caller's pc, sp and bp (that sp
/// is this frame's CFA) and how it was found, or why unwinding ends here. `.eh_frame` rules
/// first, then the frame-pointer chain.
pub(super) fn unwind_step(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    depth: usize,
    pc: u64,
    sp: u64,
    bp: u64,
    compat: bool,
) -> std::result::Result<(u64, u64, u64, &'static str), &'static str> {
    unwind_step_with(
        resolver,
        &|at| resolver.frame_rule(at),
        read_u64,
        depth,
        pc,
        sp,
        bp,
        compat,
    )
}

/// The thread runs 32-bit code: its CS is the 32-bit user code segment (#899).
pub(super) const USER32_CS: u64 = 0x23;

/// Whether the registers (`get_user_regs` JSON) are of a thread running 32-bit code.
pub(super) fn runs_32_bit(regs: &Value) -> bool {
    regs.get("cs").and_then(Value::as_u64) == Some(USER32_CS)
}

/// One stack word at `addr`: 4 bytes in 32-bit code, 8 otherwise (#899). A 4-byte word
/// in the stack's last 4 bytes is read as the high half of the 8 bytes before it.
pub(super) fn read_word(
    read_u64: &dyn Fn(u64) -> Option<u64>,
    addr: u64,
    word: u64,
) -> Option<u64> {
    if word == 8 {
        return read_u64(addr);
    }
    read_u64(addr)
        .map(|v| v & 0xffff_ffff)
        .or_else(|| read_u64(addr.checked_sub(4)?).map(|v| v >> 32))
}

/// The stack word size of a frame at `pc` unwound without CFI: 4 in an ELF32 module or
/// when the thread runs 32-bit code (`compat`, CS 0x23: a 64-bit ELF's `.code32` code),
/// else 8.
pub(super) fn fallback_word(resolver: &crate::symbols::Resolver, pc: u64, compat: bool) -> u64 {
    if compat || resolver.is_elf32_at(pc) {
        4
    } else {
        8
    }
}

/// How a frame unwound by the frame-pointer chain is marked when that chain cannot be
/// shown to be its own (#902): its function sets up no frame pointer (no `push %rbp;
/// mov %rsp,%rbp` / `push %ebp; mov %esp,%ebp` prologue), the pc is before that `mov`, or
/// no function symbol covers it. rbp is then an outer frame's, so the chain skips
/// frames: `backtrace` shows it, `step_out` and `force_return` refuse it.
pub(super) const FP_UNVERIFIED: &str = "frame_pointer (unverified)";

/// How a frame entered by a far call from 32-bit code (`lcall $0x33`) is reached (#902):
/// its return slot holds EIP and, above it, CS 0x23, read as one 8-byte word.
pub(super) const FAR_CALL: &str = "far_call";

/// Where the frame pointer of the function covering `lookup` is set: right after its
/// `push %rbp; mov %rsp,%rbp` (or 32-bit `push %ebp; mov %esp,%ebp`, either `mov`
/// encoding, after an `endbr64`/`endbr32`). `None`: no symbol covers it, or it has no
/// such prologue.
pub(super) fn frame_pointer_set_at(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    lookup: u64,
) -> Option<u64> {
    let (start, _) = resolver.function_bounds(lookup)?;
    let mut b = [0u8; 40];
    b[..8].copy_from_slice(&read_u64(start)?.to_le_bytes());
    for k in 1..5 {
        let word = read_u64(start + 8 * k as u64).unwrap_or(0);
        b[8 * k..8 * k + 8].copy_from_slice(&word.to_le_bytes());
    }
    let mut i = 0;
    if b[..3] == [0xf3, 0x0f, 0x1e] && matches!(b[3], 0xfa | 0xfb) {
        i = 4;
    } else if let Some((after, _)) = crate::disasm::go_stack_check(&b[..32], start) {
        // Go: the stack check (`cmp rsp|r12,[r14+0x10]; jbe` to morestack) comes first,
        // then `push rbp; mov rbp,rsp` (#902).
        i = (after - start) as usize;
        if i + 4 > b.len() {
            return None;
        }
    }
    if b[i] != 0x55 {
        return None;
    }
    i += 1;
    if b[i..i + 3] == [0x48, 0x89, 0xe5] || b[i..i + 3] == [0x48, 0x8b, 0xec] {
        i += 3;
    } else if b[i..i + 2] == [0x89, 0xe5] || b[i..i + 2] == [0x8b, 0xec] {
        i += 2;
    } else {
        return None;
    }
    Some(start + i as u64)
}

/// Whether a frame-pointer unwind of the frame at `lookup` uses its own frame pointer
/// ([`frame_pointer_set_at`]).
pub(super) fn frame_pointer_verified(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    lookup: u64,
) -> bool {
    frame_pointer_set_at(resolver, read_u64, lookup).is_some_and(|at| lookup >= at)
}

/// A return address read as an 8-byte word in 64-bit code that is a far-call slot from
/// 32-bit code: EIP below CS 0x23 (#902). The 32-bit EIP when it is one: only when the
/// whole word is not executable and the EIP is, so a near return into code mapped at
/// 0x23_xxxx_xxxx (a JIT page) stays a near return.
pub(super) fn far_call_eip(
    resolver: &crate::symbols::Resolver,
    ra: u64,
    word: u64,
    compat: bool,
) -> Option<u64> {
    let eip = ra & 0xffff_ffff;
    (word == 8
        && !compat
        && ra >> 32 == USER32_CS
        && eip >= 0x1000
        && resolver.executable(ra) == Some(false)
        && resolver.executable(eip) == Some(true))
    .then_some(eip)
}

/// [`unwind_step`] with the `.eh_frame` rule at an address from `rule_at`: a caller
/// unwinding many threads through the same code caches it (`thread_census`, #830), as
/// each lookup scans `.eh_frame`.
#[allow(clippy::too_many_arguments)]
pub(super) fn unwind_step_with(
    resolver: &crate::symbols::Resolver,
    rule_at: &dyn Fn(u64) -> Option<crate::symbols::FrameRule>,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    depth: usize,
    pc: u64,
    sp: u64,
    bp: u64,
    compat: bool,
) -> std::result::Result<(u64, u64, u64, &'static str), &'static str> {
    // A return address points after the call; look up the call itself.
    let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
    let word = fallback_word(resolver, lookup, compat);
    match rule_at(lookup) {
        Some(rule) => {
            let base = match rule.cfa_reg {
                CfaReg::Rsp => sp,
                CfaReg::Rbp => bp,
            };
            let cfa = base.wrapping_add_signed(rule.cfa_offset);
            // No return-address rule: the outermost frame (e.g. _start).
            let off = rule.ra_offset.ok_or("outermost_frame")?;
            let read = |at: u64| read_word(read_u64, at, rule.word);
            let ra = read(cfa.wrapping_add_signed(off)).ok_or("unreadable_frame")?;
            let saved_bp = rule
                .rbp_offset
                .and_then(|o| read(cfa.wrapping_add_signed(o)))
                .unwrap_or(bp);
            if let Some(eip) = far_call_eip(resolver, ra, rule.word, compat) {
                return Ok((eip, cfa, saved_bp, FAR_CALL));
            }
            Ok((ra, cfa, saved_bp, "cfi"))
        }
        // Frame 0 still with its entry's frame (no CFI, as in Go): rbp is the caller's, so
        // the frame-pointer chain would skip the caller (#622).
        None if depth == 0
            && resolver
                .function_bounds(pc)
                .is_some_and(|(start, _)| at_entry_frame(read_u64, start, pc)) =>
        {
            let ra = read_word(read_u64, sp, word).ok_or("unreadable_frame")?;
            Ok((ra, sp.wrapping_add(word), bp, "entry"))
        }
        None if bp != 0 && bp > sp.saturating_sub(1) => {
            match (
                read_word(read_u64, bp.wrapping_add(word), word),
                read_word(read_u64, bp, word),
            ) {
                (Some(ra), Some(saved)) => {
                    let cfa = bp.wrapping_add(2 * word);
                    if let Some(eip) = far_call_eip(resolver, ra, word, compat) {
                        return Ok((eip, cfa, saved, FAR_CALL));
                    }
                    let how = if frame_pointer_verified(resolver, read_u64, lookup) {
                        "frame_pointer"
                    } else {
                        FP_UNVERIFIED
                    };
                    Ok((ra, cfa, saved, how))
                }
                _ => Err("unreadable_frame"),
            }
        }
        None => Err("no_unwind_info"),
    }
}

/// A caller frame's `frame_locals` label shows the line of the call, not the line its
/// pc (the return address) is about to execute; a label without a line has nothing to mark.
fn mark_call_line(out: &mut serde_json::Value, frame: usize, loc: Option<&Location>) {
    if frame > 0 && loc.is_some_and(|l| l.line.is_some()) {
        out["call_line"] = serde_json::Value::Bool(true);
    }
}

const PROLOGUE_NOTE: &str = "in prologue: not stored yet";
