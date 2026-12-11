// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Address and symbol lookups, address classification and disassembly.

use super::*;

impl DebugSession {
    /// Symbols and line tables for the active target's mapped files.
    pub(super) fn resolver(&mut self) -> Result<Resolver> {
        Ok(self.regions_and_resolver()?.1)
    }

    pub(super) fn regions_and_resolver(&mut self) -> Result<(Vec<memory::MemRegion>, Resolver)> {
        let regions = memory::read_regions(self.active_slot()?.mem_task().as_raw())?;
        let resolver = self.resolver_in(&regions)?;
        Ok((regions, resolver))
    }

    /// `debug_info_status`: where each mapped module's DWARF comes from (its own sections,
    /// a separate file by build-id or `.gnu_debuglink`, or none) and the debug dirs searched.
    pub fn debug_info_status(&mut self) -> Result<Value> {
        let resolver = self
            .resolver()
            .context("debug_info_status needs a live target")?;
        Ok(serde_json::json!({
            "modules": resolver.debug_info_status(),
            "debug_dirs": crate::symbols::debug_file::debug_dirs(),
        }))
    }

    /// `resolver` over the target's mappings already read.
    pub(super) fn resolver_in(&mut self, regions: &[memory::MemRegion]) -> Result<Resolver> {
        let slot = self.active_slot()?;
        let pid = slot.pid.as_raw();
        let via = slot.mem_task().as_raw();
        let binary = slot.binary.clone();
        Ok(self.symbols.resolver(pid, via, regions, binary.as_deref()))
    }

    /// Address argument → runtime address: an integer, or a string holding a number,
    /// `symbol`, `symbol+off`, `module!symbol`, `file:line`, or a register expression
    /// (`$rip`, `$rsp+0x20`, `*(u64)$rsp`) over frame 0 of the current thread.
    pub fn resolve_addr(&mut self, v: &Value) -> Result<u64> {
        if let Some(n) = v.as_u64() {
            return Ok(n);
        }
        if v.is_null() {
            bail!("address required");
        }
        let resolver = self
            .resolver()
            .context("resolving a symbolic address needs a live target")?;
        let symbolic = resolver.resolve(v);
        // Symbols win, so a symbol named like a register (`rip`) still resolves; only an
        // explicit `$` or a load switches to the expression evaluator.
        let expr = match v.as_str() {
            Some(s) if symbolic.is_err() && (s.contains('$') || s.contains("*(")) => s.trim(),
            _ => return symbolic,
        };
        let evaluated = self.evaluate(expr).map_err(|e| {
            anyhow!(
                "unknown symbol or expression `{expr}` ({e}): use a symbol, symbol+off, \
                 file:line, 0x.., or a register expression like $rsp+0x20"
            )
        })?;
        evaluated["value"]
            .as_u64()
            .ok_or_else(|| anyhow!("expression `{expr}` has no integer value"))
    }

    /// `lookup_symbol`: an address → its symbol and line; a name, `symbol+off` or
    /// `file:line` → its address; otherwise a substring search over symbol names.
    pub fn lookup_symbol(&mut self, query: &str, limit: usize) -> Result<serde_json::Value> {
        let resolver = self.resolver()?;
        let q = query.trim();
        match resolver.resolve_str(q) {
            Ok(addr) => {
                let loc = resolver.locate(addr);
                let mut out = serde_json::json!({
                    "query": q,
                    "addr": addr,
                    "addr_hex": format!("0x{addr:x}"),
                    "location": loc.as_ref().map(|l| l.to_json()),
                });
                if let (None, Some(note)) = (loc, resolver.perf_map_reading()) {
                    out["note"] = note.into();
                }
                return Ok(out);
            }
            // A `file:line` that does not resolve is not a name to search for: say why.
            Err(e) if crate::symbols::split_file_line(q).is_some() => {
                return Ok(serde_json::json!({
                    "query": q,
                    "matches": [],
                    "modules": resolver.module_count(),
                    "note": format!("{e:#}"),
                }));
            }
            Err(_) => {}
        }
        let matches = resolver.search(q, limit.clamp(1, 200));
        let mut out = serde_json::json!({
            "query": q,
            "matches": matches,
            "modules": resolver.module_count(),
        });
        if let Some(note) = resolver.perf_map_reading() {
            out["note"] = note.into();
        }
        Ok(out)
    }

    /// `addr_info` (#455): classify any address as module image (section and symbol),
    /// heap, a thread's stack, a guard page, JIT, anonymous, null page or unmapped.
    pub fn addr_info(&mut self, addr: u64) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(self.addr_class(addr)?)?)
    }

    fn addr_class(&mut self, addr: u64) -> Result<memory::classify::AddrClass> {
        self.require_live_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        self.classify_with(addr, &regions, &resolver)
    }

    pub(super) fn classify_with(
        &self,
        addr: u64,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
    ) -> Result<memory::classify::AddrClass> {
        let threads = self.classify_threads(resolver)?;
        Ok(threads.classify(addr, regions, resolver))
    }

    /// The traced threads' stacks, TCBs and TLS, read once: a caller classifying many
    /// addresses (`thread_census`, #830) reads every thread's registers once, not once per
    /// address.
    pub(super) fn classify_threads(&self, resolver: &Resolver) -> Result<ClassifyThreads> {
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        let stacks: Vec<memory::classify::ThreadStack> = slot
            .tasks
            .tids()
            .into_iter()
            .filter_map(|tid| {
                let regs = get_user_regs(Pid::from_raw(tid)).ok()?;
                let tcb = regs.get("fs_base").and_then(Value::as_u64).unwrap_or(0);
                let glibc = glibc_tcb(via, tcb);
                let tls = glibc.then(|| static_tls_start(via, tcb)).flatten();
                Some(memory::classify::ThreadStack {
                    tid,
                    sp: regs.get("rsp")?.as_u64()?,
                    tcb,
                    tls: tls.unwrap_or(0),
                    glibc,
                })
            })
            .collect();
        Ok(ClassifyThreads {
            stacks,
            stack_cap: stack_rlimit(via.as_raw()).unwrap_or(memory::classify::DEFAULT_STACK_CAP),
            tcb_size: tcb_size(via, resolver),
            main: slot.pid.as_raw(),
        })
    }

    /// `disassemble` (#311): decode `count` instructions from `addr`, or every instruction in
    /// the next `byte_len` bytes. Software breakpoints are masked back to their original byte
    /// and flagged; each instruction carries `symbol+offset`, a source line where it changes,
    /// and its branch target's symbol. Without `addr` (#476) it starts a few instructions
    /// before the current pc, so the flagged pc row has context.
    pub fn disassemble(
        &mut self,
        addr: Option<u64>,
        count: usize,
        byte_len: Option<usize>,
    ) -> Result<serde_json::Value> {
        const MAX_INSNS: usize = 512;
        const MAX_BYTES: usize = 8192;
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let slot = self.active_slot()?;
        let mut shadow = std::collections::BTreeMap::new();
        let mut bp_ids = HashMap::new();
        for bp in slot.breakpoints.values() {
            if let Some(original) = bp.original {
                shadow.insert(bp.addr, original);
            }
            // Execution breakpoints only: a watchpoint's address is data, not this code.
            if !matches!(bp.kind, BreakpointKind::Watch { .. }) && !is_internal_bp(bp.id) {
                let id = bp_ids.entry(bp.addr).or_insert(bp.id);
                *id = (*id).min(bp.id);
            }
        }
        let regions = memory::read_regions(via.as_raw())?;
        let pc = self
            .current_tid()
            .ok()
            .and_then(|tid| get_user_regs(tid).ok())
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let addr = match (addr, pc) {
            (Some(a), _) => a,
            (None, Some(pc)) => self.lead_in_before_pc(via, pc, &regions, &shadow)?,
            (None, None) => bail!("no current pc to disassemble at; pass addr"),
        };
        let (max, window) = match byte_len {
            Some(n) => (MAX_INSNS, n.clamp(1, MAX_BYTES)),
            None => {
                let c = count.clamp(1, MAX_INSNS);
                (c, (c * crate::disasm::MAX_INSN_LEN).min(MAX_BYTES))
            }
        };
        // Never past the top of the address space.
        let window = window.min((u64::MAX - addr).max(1) as usize);
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            addr,
            window,
            &regions,
            &shadow,
        );
        // Decode only up to the first unreadable byte.
        let readable = chunk
            .holes
            .iter()
            .map(|h| h.addr.saturating_sub(addr) as usize)
            .min()
            .unwrap_or(chunk.bytes.len())
            .min(chunk.bytes.len());
        if readable == 0 {
            bail!("0x{addr:x} is not readable in pid {}", pid.as_raw());
        }
        let insns = crate::disasm::decode(&chunk.bytes[..readable], addr, max);
        let resolver = self.resolver()?;
        let mut last_line: Option<(Option<String>, Option<u32>)> = None;
        let mut out = Vec::with_capacity(insns.len());
        for i in &insns {
            let loc = resolver.locate(i.addr);
            let mut row = serde_json::json!({
                "addr_hex": format!("0x{:x}", i.addr),
                "bytes": i.bytes_hex(),
                "text": i.text,
            });
            if let Some(l) = &loc {
                row["at"] = Value::from(match l.symbol_offset() {
                    Some(sym) => format!("{sym}{}", l.origin_marker()),
                    None => format!("+0x{:x}", l.offset),
                });
                let line = (l.file.clone(), l.line);
                if line.1.is_some() && last_line.as_ref() != Some(&line) {
                    row["source"] = Value::from(format!(
                        "{}:{}",
                        l.file
                            .as_deref()
                            .map(crate::symbols::short_path)
                            .unwrap_or_default(),
                        l.line.unwrap_or(0)
                    ));
                }
                last_line = Some(line);
            }
            // `0x.. <symbol+0x10>`, then ` [perf-map]` for a target-written name.
            let pointee = |a: u64| {
                resolver
                    .locate(a)
                    .and_then(|t| {
                        let sym = t.symbol_offset()?;
                        Some(format!("0x{a:x} <{sym}>{}", t.origin_marker()))
                    })
                    .unwrap_or_else(|| format!("0x{a:x}"))
            };
            if let Some(mem) = i.rip_target {
                row["rip_target"] = Value::from(pointee(mem));
            }
            if let Some(target) = i.target {
                row["target"] = Value::from(pointee(target));
            }
            if let Some(flow) = i.flow {
                row["flow"] = Value::from(flow);
            }
            if let Some(id) = bp_ids.get(&i.addr) {
                row["breakpoint"] = Value::from(*id);
            }
            if pc == Some(i.addr) {
                row["pc"] = Value::from(true);
            }
            if i.invalid {
                row["invalid"] = Value::from(true);
            }
            out.push(row);
        }
        let next = insns
            .last()
            .map(|i| i.addr + i.bytes.len() as u64)
            .unwrap_or(addr);
        Ok(serde_json::json!({
            "pid": pid.as_raw(),
            "addr_hex": format!("0x{addr:x}"),
            "instructions": out,
            "count": insns.len(),
            "next_addr_hex": format!("0x{next:x}"),
            "masked_breakpoints": chunk.masked.len(),
            "truncated_at_unreadable": readable < chunk.bytes.len(),
            "note": "Breakpoint bytes are shown as the original instruction. To patch, write the new encoding with write_memory at addr_hex (breakpoints there stay armed over it) and disassemble again to check it. Starting mid-instruction decodes misaligned bytes: start at a symbol or a previous row's addr_hex.",
        }))
    }

    /// Start of the default `disassemble` window: a few instructions before `pc`, found by
    /// decoding from the containing symbol's start so the boundaries are real. Falls back to
    /// `pc` itself without a symbol, past a long function prefix, or when decoding from the
    /// symbol does not land on `pc`.
    fn lead_in_before_pc(
        &mut self,
        via: Pid,
        pc: u64,
        regions: &[memory::MemRegion],
        shadow: &std::collections::BTreeMap<u64, u8>,
    ) -> Result<u64> {
        const LEAD_INSNS: usize = 4;
        const MAX_SCAN: u64 = 4096;
        let Some(offset) = self
            .resolver()?
            .locate(pc)
            .filter(|l| l.symbol.is_some() && l.offset > 0 && l.offset <= MAX_SCAN)
            .map(|l| l.offset)
        else {
            return Ok(pc);
        };
        let start = pc - offset;
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            start,
            offset as usize,
            regions,
            shadow,
        );
        if !chunk.holes.is_empty() {
            return Ok(pc);
        }
        let insns = crate::disasm::decode(&chunk.bytes, start, usize::MAX);
        let lands_on_pc = insns
            .last()
            .is_some_and(|i| i.addr + i.bytes.len() as u64 == pc);
        if !lands_on_pc {
            return Ok(pc);
        }
        Ok(insns[insns.len().saturating_sub(LEAD_INSNS)].addr)
    }
}

/// Soft `RLIMIT_STACK` of `pid` in bytes, from `/proc/<pid>/limits`; `None` if unlimited.
/// [`DebugSession::classify_threads`]: the threads an address is classified against.
pub(super) struct ClassifyThreads {
    stacks: Vec<memory::classify::ThreadStack>,
    stack_cap: u64,
    tcb_size: u64,
    main: i32,
}

impl ClassifyThreads {
    pub(super) fn classify(
        &self,
        addr: u64,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
    ) -> memory::classify::AddrClass {
        let threads = memory::classify::Threads {
            stacks: &self.stacks,
            stack_cap: self.stack_cap,
            tcb_size: self.tcb_size,
            main: self.main,
        };
        memory::classify::classify(addr, regions, Some(resolver), &threads)
    }
}

fn stack_rlimit(pid: i32) -> Option<u64> {
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let line = limits.lines().find(|l| l.starts_with("Max stack size"))?;
    line["Max stack size".len()..]
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// `sizeof(struct pthread)` from the target's glibc, which exports it for libthread_db:
/// libc.so.6's definition, else (a static program) the program's own.
fn tcb_size(pid: Pid, resolver: &Resolver) -> u64 {
    const NAME: &str = "_thread_db_sizeof_pthread";
    let read = || {
        let at = resolver
            .resolve_str(&format!("libc.so.6!{NAME}"))
            .or_else(|_| resolver.resolve_str(NAME))
            .ok()?;
        let mut buf = [0u8; 4];
        read_proc_mem(pid, at, &mut buf).ok()?;
        let size = u64::from(u32::from_le_bytes(buf));
        (0x100..=0x10000).contains(&size).then_some(size)
    };
    read().unwrap_or(memory::classify::DEFAULT_TCB_SIZE)
}

fn read_word(pid: Pid, at: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    read_proc_mem(pid, at, &mut buf).ok()?;
    Some(u64::from_le_bytes(buf))
}

/// `fs_base` points at a glibc TCB: its `tcbhead_t` (`{tcb, dtv, self, ...}`) has
/// `tcb` and `self` pointing at itself.
fn glibc_tcb(pid: Pid, tcb: u64) -> bool {
    let at = |off: u64| tcb.checked_add(off).and_then(|a| read_word(pid, a));
    tcb != 0 && at(0) == Some(tcb) && at(16) == Some(tcb)
}

/// Lowest address of the static TLS below the glibc TCB at `tcb` ([`glibc_tcb`];
/// x86-64: TLS blocks sit below the thread pointer), from its DTV at `tcb + 8`:
/// `dtv[-1]` counts the module slots, and each 16-byte slot is `{block, to_free}`.
/// Static blocks have no `to_free`; blocks `__tls_get_addr` allocated later do, and
/// unused or unallocated slots hold 0 or -1.
fn static_tls_start(pid: Pid, tcb: u64) -> Option<u64> {
    /// Larger static TLS than this is not believed.
    const CAP: u64 = 16 << 20;
    const MAX_SLOTS: u64 = 4096;
    let dtv = read_word(pid, tcb.checked_add(8)?)?;
    let slots = read_word(pid, dtv.checked_sub(16)?)?;
    if slots == 0 || slots > MAX_SLOTS {
        return None;
    }
    let mut buf = vec![0u8; slots as usize * 16];
    read_proc_mem(pid, dtv.checked_add(16)?, &mut buf).ok()?;
    buf.chunks_exact(16)
        .map(|s| {
            let half = |i: usize| u64::from_le_bytes(s[i..i + 8].try_into().unwrap());
            (half(0), half(8))
        })
        // fs_base itself may sit below CAP (a non-PIE static program's brk heap).
        .filter(|&(block, to_free)| to_free == 0 && block != 0 && block < tcb && tcb - block <= CAP)
        .map(|(block, _)| block)
        .min()
}
