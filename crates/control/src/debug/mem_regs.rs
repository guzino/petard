// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory and register access through /proc/<pid>/mem and ptrace regsets.

use super::*;

impl DebugSession {
    #[allow(dead_code)]
    pub fn read_memory(&mut self, addr: u64, len: usize) -> Result<serde_json::Value> {
        let (val, _, _) = self.read_memory_for_op(addr, len, None)?;
        Ok(val)
    }

    /// Reads memory and records a single `op_id`-keyed IR `AddressRange` node with SHA-256 digest.
    pub fn read_memory_for_op(
        &mut self,
        addr: u64,
        len: usize,
        op_id: Option<&str>,
    ) -> Result<(serde_json::Value, Vec<u8>, String)> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        if len == 0 || len > 1024 * 1024 {
            bail!("len must be 1..=1048576");
        }
        let snap = self.memory.get(pid.as_raw());
        let shadow = snap
            .as_ref()
            .map(|t| t.bp_shadow.clone())
            .unwrap_or_default();
        let mut buf = vec![0u8; len];
        let (holes, masked) = match read_proc_mem(via, addr, &mut buf) {
            Ok(()) => (
                Vec::new(),
                crate::memory::source::mask_breakpoints(addr, &mut buf, &shadow),
            ),
            Err(e) => {
                let regions = snap.map(|t| t.regions).unwrap_or_default();
                let chunk = crate::memory::source::ProcPtraceSource::read(
                    via.as_raw(),
                    addr,
                    len,
                    &regions,
                    &shadow,
                );
                if chunk.fully_unreadable() {
                    return Err(self.escalate_gone(e));
                }
                buf = chunk.bytes;
                (chunk.holes, chunk.masked)
            }
        };
        let digest = crate::memory::ledger::sha256_hex(&buf);
        let process_id = self.ir.process_node_id();
        let node_id = self.ir.record_memory_op_with_meta(
            addr,
            len,
            "read_memory",
            process_id.as_deref(),
            &crate::ir::MemoryOpIrMeta {
                op_id,
                bytes_digest: Some(&digest),
                before_digest: None,
                after_digest: None,
                truncated: len > crate::memory::ledger::PAYLOAD_BYTE_CAP,
            },
        );
        let val = serde_json::json!({
            "addr": addr,
            "len": len,
            "data_hex": hex::encode(&buf),
            "holes": holes,
            "masked_breakpoints": masked,
        });
        Ok((val, buf, node_id))
    }

    /// Best-effort read of `before` bytes right before `write_memory`, without mutating IR or view.
    pub fn read_raw_bytes_for_ledger(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        if len == 0 || len > 1024 * 1024 {
            return None;
        }
        let via = self.mem_pid().ok()?;
        let mut buf = vec![0u8; len];
        read_proc_mem(via, addr, &mut buf).ok()?;
        // Armed int3s are ours, not the target's: record the original bytes, so reverting a
        // patch from this "before" image never writes 0xCC back as program text.
        if let Ok(slot) = self.active_slot() {
            let end = addr.saturating_add(len as u64);
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original {
                    if bp.addr >= addr && bp.addr < end {
                        let i = (bp.addr - addr) as usize;
                        if buf[i] == 0xCC {
                            buf[i] = original;
                        }
                    }
                }
            }
        }
        Some(buf)
    }

    #[allow(dead_code)]
    pub fn write_memory(&mut self, addr: u64, data_hex: &str) -> Result<serde_json::Value> {
        let (val, _, _) = self.write_memory_for_op(addr, data_hex, None, None)?;
        Ok(val)
    }

    /// Writes memory and records a single `op_id`-keyed IR `Patch` node with before/after digests.
    ///
    /// Every agent write to target memory must go through this or `write_memory_as`: they
    /// enforce the exit-stop refusal and the `no_agent_write` memory guards (#503), keep
    /// planted breakpoints armed, and record the write (memory view, IR `Patch` node). A
    /// new tool that writes target memory calls `write_memory_as` with its own name.
    pub fn write_memory_for_op(
        &mut self,
        addr: u64,
        data_hex: &str,
        op_id: Option<&str>,
        before_bytes: Option<&[u8]>,
    ) -> Result<(serde_json::Value, Vec<u8>, String)> {
        self.write_memory_as("write_memory", addr, data_hex, op_id, before_bytes)
    }

    /// `write_memory_for_op` for another tool's memory write (`asan_poison`): refusals (the
    /// exit stop's and a memory guard's) and the IR `Patch` node name `tool`. Every agent
    /// write path must go through here (`write_memory_for_op`).
    pub fn write_memory_as(
        &mut self,
        tool: &str,
        addr: u64,
        data_hex: &str,
        op_id: Option<&str>,
        before_bytes: Option<&[u8]>,
    ) -> Result<(serde_json::Value, Vec<u8>, String)> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        self.refuse_at_exit_stop(tool, false)?;
        let data = hex::decode(data_hex).context("data must be hex")?;
        if data.is_empty() || data.len() > 1024 * 1024 {
            bail!("data length must be 1..=1048576");
        }
        // Memory guards (#503): refused before a byte is written.
        self.refuse_guarded_write(pid.as_raw(), addr, data.len(), tool)?;
        write_proc_mem(via, addr, &data).map_err(|e| self.escalate_gone(e))?;
        let rearmed = self.keep_breakpoints_armed(via, addr, &data)?;
        self.memory.wrote(pid.as_raw(), None);
        let before_digest = before_bytes.map(crate::memory::ledger::sha256_hex);
        let after_digest = crate::memory::ledger::sha256_hex(&data);
        let process_id = self.ir.process_node_id();
        let node_id = self.ir.record_memory_op_with_meta(
            addr,
            data.len(),
            tool,
            process_id.as_deref(),
            &crate::ir::MemoryOpIrMeta {
                op_id,
                bytes_digest: None,
                before_digest: before_digest.as_deref(),
                after_digest: Some(&after_digest),
                truncated: data.len() > crate::memory::ledger::PAYLOAD_BYTE_CAP
                    || before_bytes
                        .is_some_and(|b| b.len() > crate::memory::ledger::PAYLOAD_BYTE_CAP),
            },
        );
        let mut val = serde_json::json!({ "ok": true, "addr": addr, "len": data.len() });
        if !rearmed.is_empty() {
            val["breakpoints_kept"] = serde_json::json!(rearmed);
            val["note"] = serde_json::json!(
                "The write covered software breakpoints: they stay armed over the new bytes, which they restore when removed."
            );
        }
        Ok((val, data, node_id))
    }

    /// A write over software breakpoints replaced their int3: adopt the written byte as
    /// each one's original (so removing it restores the patch, not the stale byte) and put
    /// the int3 back unless that breakpoint is the one currently stepped over. Returns the
    /// ids kept armed.
    fn keep_breakpoints_armed(&mut self, via: Pid, addr: u64, data: &[u8]) -> Result<Vec<u64>> {
        let end = addr.saturating_add(data.len() as u64);
        let slot = self.active_slot_mut()?;
        let stepping = slot.pending_rearm.map(|(id, _)| id);
        let mut kept = Vec::new();
        let mut rewrite = Vec::new();
        for bp in slot.breakpoints.values_mut() {
            if bp.original.is_none() || bp.addr < addr || bp.addr >= end {
                continue;
            }
            // Writing an int3 over a breakpoint is not new program text: keep the original.
            let written = data[(bp.addr - addr) as usize];
            if written != 0xCC {
                bp.original = Some(written);
            }
            if bp.enabled && stepping != Some(bp.id) {
                rewrite.push(bp.addr);
            }
            kept.push(bp.id);
        }
        if !self.int3_lifted() {
            for at in rewrite {
                write_proc_mem(via, at, &[0xCC]).map_err(|e| self.escalate_gone(e))?;
            }
        }
        if !kept.is_empty() {
            self.sync_ir_breakpoints();
        }
        kept.sort_unstable();
        Ok(kept)
    }

    pub fn get_regs(&mut self) -> Result<serde_json::Value> {
        self.require_live_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let pc_location = regs
            .get("rip")
            .and_then(Value::as_u64)
            .and_then(|rip| self.resolver().ok()?.label(rip));
        let mut out = serde_json::json!({
            "regs_hex": regs_hex(&regs),
            "regs": regs,
            "pc_location": pc_location,
            "tid": tid.as_raw(),
        });
        // At a syscall-entry stop rax is no result yet (#636): say what the thread is at.
        if let Some(entry) = syscall_entry_of(tid.as_raw()) {
            out["syscall_entry"] = entry;
        }
        Ok(out)
    }

    /// `get_regs {set, view}` (#491): `set` gp (the default: [`Self::get_regs`]), fp,
    /// sse, avx or all; `view` the lanes xmm and ymm are shown in. fp, sse and avx
    /// leave out `regs` / `regs_hex`; all keeps them.
    pub fn get_regs_in(
        &mut self,
        set: Option<&Value>,
        view: Option<&Value>,
    ) -> Result<serde_json::Value> {
        let set = fp_regs::RegSet::parse(set)?;
        let view = fp_regs::LaneView::parse(view, set)?;
        let mut out = self.get_regs()?;
        if set == fp_regs::RegSet::Gp {
            return Ok(out);
        }
        let tid = self.current_tid()?;
        let fp = fp_regs::read_sets(tid, set, view).map_err(|e| self.escalate_gone(e))?;
        let obj = out.as_object_mut().expect("get_regs gives an object");
        if set != fp_regs::RegSet::All {
            obj.remove("regs");
            obj.remove("regs_hex");
        }
        obj.extend(fp);
        Ok(out)
    }

    /// Refuse a state-changing `tool` at an exit stop (#556): the exit cannot be
    /// cancelled, so a write there would only be lost. At the process's `exiting` stop
    /// every write is refused; at one thread's exit stop (`thread_exiting`, or a thread
    /// killed by another's `exit_group`) only writes to that thread's registers
    /// (`thread_regs`), since memory stays shared with the threads that live on.
    pub(super) fn refuse_at_exit_stop(&self, tool: &str, thread_regs: bool) -> Result<()> {
        let slot = self.active_slot()?;
        let exiting = slot
            .tasks
            .tids()
            .into_iter()
            .find(|&t| slot.tasks.get(t).is_some_and(|x| x.exiting && x.group_exit));
        if let Some(tid) = exiting {
            bail!(
                "the process is at its exiting stop (thread {tid}): the exit cannot be cancelled, so {tool} would change nothing. Reads still work; continue to let the exit finish, or launch again to rerun"
            );
        }
        let current = slot.tasks.current;
        if thread_regs
            && slot
                .tasks
                .get(current)
                .is_some_and(|t| t.exiting || t.exit_seen)
        {
            bail!(
                "thread {current} is at its exit stop: its exit cannot be cancelled, so {tool} would change nothing. Reads still work; select_thread another thread, or continue"
            );
        }
        Ok(())
    }

    pub fn set_regs(&mut self, regs: &serde_json::Value) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        self.refuse_at_exit_stop("set_regs", true)?;
        let tid = self.current_tid()?;
        set_all_regs(tid, regs).map_err(|e| self.escalate_gone(e))?;
        let now = get_user_regs(tid).ok().map(|r| (tid.as_raw(), r));
        self.memory.wrote(pid.as_raw(), now);
        let mut out = serde_json::json!({ "ok": true });
        // A call not yet run overwrites rax with its result (#636).
        if let Some(entry) = syscall_entry_of(tid.as_raw()) {
            if regs.get("rax").is_some() {
                out["note"] = serde_json::json!(
                    "the thread is at a syscall-entry stop: the call has not run yet, and its \
                     result will overwrite rax; set orig_rax or the argument registers to change \
                     the call"
                );
            }
            out["syscall_entry"] = entry;
        }
        Ok(out)
    }

    pub fn maps(&mut self) -> Result<Vec<MapEntry>> {
        let via = self.mem_pid()?.as_raw();
        let pid = self.require_pid()?.as_raw();
        let regions = memory::read_regions(via).map_err(|e| self.escalate_gone(e))?;
        let maps = regions.iter().map(MapEntry::from).collect();
        self.memory.refresh_regions(pid, via, regions);
        Ok(maps)
    }
}

pub(super) fn parse_maps(pid: i32) -> Result<Vec<MapEntry>> {
    Ok(memory::read_regions(pid)?
        .iter()
        .map(MapEntry::from)
        .collect())
}

impl MapEntry {
    /// The `maps` tool row: the numeric bounds plus `start_hex` / `end_hex` (#671), so
    /// alignment and page or cage boundaries read without arithmetic.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "start": self.start,
            "end": self.end,
            "start_hex": format!("0x{:x}", self.start),
            "end_hex": format!("0x{:x}", self.end),
            "perms": self.perms,
            "path": self.path,
        })
    }
}

/// `get_regs`' `regs_hex` (#671): each numeric register of `regs` as a lowercase
/// `"0x..."` string under the same key. `regs` itself stays numeric for `set_regs`.
pub(super) fn regs_hex(regs: &serde_json::Value) -> serde_json::Value {
    let hex = regs
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), format!("0x{:x}", v.as_u64()?).into())));
    serde_json::Value::Object(hex.collect())
}

impl From<&memory::MemRegion> for MapEntry {
    fn from(r: &memory::MemRegion) -> Self {
        Self {
            start: r.start,
            end: r.end,
            perms: r.perms.clone(),
            path: r.path.clone(),
        }
    }
}

/// 8 bytes of `pid`'s memory at `addr` (little-endian), with each planted int3 in
/// `shadow` (address -> original byte) read back as the original. The unwinders read
/// code through this too: a breakpoint on a Go function's `name+0` would otherwise hide
/// the stack check `at_entry_frame` matches (#631).
pub(super) fn read_u64_unpatched(pid: Pid, shadow: &BTreeMap<u64, u8>, addr: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    read_proc_mem(pid, addr, &mut b).ok()?;
    for (&at, &original) in shadow.range(addr..addr.saturating_add(8)) {
        b[(at - addr) as usize] = original;
    }
    Some(u64::from_le_bytes(b))
}

pub(super) fn read_proc_mem(pid: Pid, addr: u64, buf: &mut [u8]) -> Result<()> {
    let want = buf.len();
    {
        let local = IoSliceMut::new(buf);
        let remote = nix::sys::uio::RemoteIoVec {
            base: addr as usize,
            len: want,
        };
        match nix::sys::uio::process_vm_readv(pid, &mut [local], &[remote]) {
            Ok(n) if n == want => return Ok(()),
            Ok(_) | Err(_) => {}
        }
    }
    let mut offset = 0usize;
    while offset < buf.len() {
        let word = ptrace::read(pid, (addr as usize + offset) as ptrace::AddressType)
            .map_err(|e| anyhow!("ptrace read: {e}"))? as u64;
        let bytes = word.to_ne_bytes();
        let take = (buf.len() - offset).min(8);
        buf[offset..offset + take].copy_from_slice(&bytes[..take]);
        offset += take;
    }
    Ok(())
}

/// Put back the byte an int3 replaced at `addr`, only while the site still holds 0xCC
/// (#845): a program write over the int3 since then stays. Returns the byte found when
/// it was left alone; when the site cannot be read, the byte is written as before.
pub(super) fn restore_int3(pid: Pid, addr: u64, original: u8) -> Result<Option<u8>> {
    let mut now = [0u8; 1];
    if read_proc_mem(pid, addr, &mut now).is_ok() && now[0] != 0xCC {
        return Ok(Some(now[0]));
    }
    write_proc_mem(pid, addr, &[original]).map(|()| None)
}

pub(super) fn write_proc_mem(pid: Pid, addr: u64, data: &[u8]) -> Result<()> {
    // Pages written by a run (#502): Petard's own writes are told apart from the program's.
    crate::memory::dirty::before_petard_write(pid.as_raw(), addr, data);
    super::guards::note_petard_write(pid.as_raw(), addr, data.len());
    let local = IoSlice::new(data);
    let remote = nix::sys::uio::RemoteIoVec {
        base: addr as usize,
        len: data.len(),
    };
    match nix::sys::uio::process_vm_writev(pid, &[local], &[remote]) {
        Ok(n) if n == data.len() => return Ok(()),
        Ok(_) | Err(_) => {}
    }
    let mut offset = 0usize;
    while offset < data.len() {
        let aligned = (addr as usize + offset) & !7;
        let mut word = if aligned == addr as usize + offset && data.len() - offset >= 8 {
            0u64
        } else {
            ptrace::read(pid, aligned as ptrace::AddressType).unwrap_or(0) as u64
        };
        let mut bytes = word.to_ne_bytes();
        while offset < data.len() {
            let bi = (addr as usize + offset) - aligned;
            if bi >= 8 {
                break;
            }
            bytes[bi] = data[offset];
            offset += 1;
        }
        word = u64::from_ne_bytes(bytes);
        unsafe {
            let ret = libc::ptrace(
                libc::PTRACE_POKEDATA,
                pid.as_raw(),
                aligned as *const libc::c_void,
                word as *const libc::c_void,
            );
            if ret == -1 {
                return Err(anyhow!("PTRACE_POKEDATA failed: {}", Errno::last()));
            }
        }
    }
    Ok(())
}

pub(super) fn get_user_regs(pid: Pid) -> Result<serde_json::Value> {
    let regs = read_user_regs(pid)?;
    Ok(serde_json::json!({
        "r15": regs.r15,
        "r14": regs.r14,
        "r13": regs.r13,
        "r12": regs.r12,
        "rbp": regs.rbp,
        "rbx": regs.rbx,
        "r11": regs.r11,
        "r10": regs.r10,
        "r9": regs.r9,
        "r8": regs.r8,
        "rax": regs.rax,
        "rcx": regs.rcx,
        "rdx": regs.rdx,
        "rsi": regs.rsi,
        "rdi": regs.rdi,
        "orig_rax": regs.orig_rax,
        "rip": regs.rip,
        "cs": regs.cs,
        "eflags": regs.eflags,
        "rsp": regs.rsp,
        "ss": regs.ss,
        "fs_base": regs.fs_base,
        "gs_base": regs.gs_base,
        "ds": regs.ds,
        "es": regs.es,
        "fs": regs.fs,
        "gs": regs.gs,
    }))
}

/// `NT_PRSTATUS` is the tracee's own layout: a 32-bit process's (`-m32`) is the 68-byte
/// i386 `user_regs_struct`, and the kernel shortens the read to it. `PTRACE_GETREGS` and
/// `PTRACE_SETREGS` always use the tracer's 64-bit layout, so they are used for such a
/// process (#866): reading its regset as 64-bit registers gave garbage (rip 0, orig_rax
/// 0), and writing a 64-bit layout into it would scramble its registers.
fn regset_is_short(pid: Pid) -> bool {
    let mut probe: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: &mut probe as *mut _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&probe),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &mut iov as *mut _ as *mut libc::c_void,
        )
    };
    ret != -1 && iov.iov_len < std::mem::size_of_val(&probe)
}

pub(super) fn read_user_regs(pid: Pid) -> Result<libc::user_regs_struct> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: &mut regs as *mut _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&regs),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &mut iov as *mut _ as *mut libc::c_void,
        )
    };
    // A 32-bit process's regset came back short (see `regset_is_short`).
    if ret == -1 || iov.iov_len < std::mem::size_of_val(&regs) {
        regs = unsafe { std::mem::zeroed() };
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                &mut regs as *mut _ as *mut libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("get regs failed: {}", Errno::last()));
        }
    }
    Ok(regs)
}

/// The EFLAGS to write with `rip` over the registers `current`: `eflags` without RF when
/// the write moves rip and does not change RF itself (#646). RF belongs to the
/// instruction it was set for: the kernel sets it after a hardware execute breakpoint's
/// trap, Petard when a watch trap or a step landing takes that hit, so the instruction
/// runs once without tripping it again. Left set at a new rip (`force_return`,
/// `set_regs`), it would let the instruction there past its own hardware execute
/// breakpoint. A write that sets or clears RF on purpose keeps its value.
pub(super) fn moved_rip_eflags(current: &Value, rip: u64, eflags: u64) -> u64 {
    let was = |k: &str| current.get(k).and_then(Value::as_u64);
    let moved = was("rip").is_some_and(|r| r != rip);
    let rf_unchanged = was("eflags").is_none_or(|f| (f ^ eflags) & EFLAGS_RF == 0);
    if moved && rf_unchanged {
        eflags & !EFLAGS_RF
    } else {
        eflags
    }
}

/// A `set_regs` value as the register's 64 bits (#681): a non-negative integer, a
/// negative one as its two's complement (`-1` is `0xffffffffffffffff`), or a `"0x..."`
/// string of at most 64 bits, as `get_regs`' `regs_hex` gives it. Anything else is an
/// error naming `name`, never a silent keep of the current value.
pub(super) fn reg_value(name: &str, v: &Value) -> Result<u64> {
    if let Some(n) = v.as_u64() {
        return Ok(n);
    }
    if let Some(n) = v.as_i64() {
        return Ok(n as u64);
    }
    let hex = v
        .as_str()
        .and_then(|s| s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")))
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()));
    match hex.map(|h| u64::from_str_radix(h, 16)) {
        Some(Ok(n)) => Ok(n),
        Some(Err(_)) => bail!("register {name}: {v} is wider than 64 bits"),
        None => bail!(
            "register {name}: {v} is not a register value; pass an integer (a negative one \
             as two's complement) or a \"0x...\" string of at most 64 bits"
        ),
    }
}

/// `set_regs`: the general-purpose registers and (#491) the x87, mxcsr, xmm and ymm ones
/// named in `regs_json`. Every name and value of both kinds is checked before anything
/// is written, so an entry refused by that check changes nothing. The FP state is
/// written first; if the kernel then refuses the general-purpose write (`EIO` for a bad
/// value such as `cs: 0`), the FP state is put back. The general-purpose registers are
/// not: the kernel's `genregs_set` stores fields in order before it refuses one, so
/// those before the bad field may already have changed, as on a GP-only write.
pub(super) fn set_all_regs(pid: Pid, regs_json: &serde_json::Value) -> Result<()> {
    let given = regs_json
        .as_object()
        .ok_or_else(|| anyhow!("regs must be an object of register names to values"))?;
    let (fp, gp): (Vec<_>, Vec<_>) = given.iter().partition(|(n, _)| fp_regs::is_fp_name(n));
    if fp.is_empty() {
        return set_user_regs(pid, regs_json);
    }
    let gp: serde_json::Map<String, Value> = gp
        .into_iter()
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect();
    let gp_regs = plan_user_regs(pid, &gp)?;
    let plan = fp_regs::plan(&fp)?;
    let undo = fp_regs::write(pid, &plan)?;
    if gp.is_empty() {
        return Ok(());
    }
    if let Err(e) = write_user_regs(pid, &gp_regs) {
        return Err(match undo.restore(pid) {
            Ok(()) => e,
            Err(r) => e.context(format!("and {r:#}")),
        });
    }
    Ok(())
}

/// Write the registers named in `regs_json` over the thread's current ones. Every name
/// and value is checked before anything is written, so a bad entry changes nothing.
pub(super) fn set_user_regs(pid: Pid, regs_json: &serde_json::Value) -> Result<()> {
    let given = regs_json
        .as_object()
        .ok_or_else(|| anyhow!("regs must be an object of register names to values"))?;
    let regs = plan_user_regs(pid, given)?;
    write_user_regs(pid, &regs)
}

/// The thread's general-purpose registers with the checked values of `given` in place.
fn plan_user_regs(
    pid: Pid,
    given: &serde_json::Map<String, Value>,
) -> Result<libc::user_regs_struct> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let current = get_user_regs(pid)?;
    let mut wanted = HashMap::new();
    for (name, v) in given {
        if current.get(name).is_none() {
            bail!(
                "unknown register {name:?}: get_regs lists the names set_regs takes (set: all \
                 for st0-7, xmm0-15, ymm0-15, mxcsr, fcw, fsw, ftw and fop)"
            );
        }
        wanted.insert(name.as_str(), reg_value(name, v)?);
    }
    macro_rules! set_reg {
        ($field:ident) => {
            regs.$field = wanted
                .get(stringify!($field))
                .copied()
                .or_else(|| current.get(stringify!($field)).and_then(|v| v.as_u64()))
                .unwrap_or(0);
        };
    }
    set_reg!(r15);
    set_reg!(r14);
    set_reg!(r13);
    set_reg!(r12);
    set_reg!(rbp);
    set_reg!(rbx);
    set_reg!(r11);
    set_reg!(r10);
    set_reg!(r9);
    set_reg!(r8);
    set_reg!(rax);
    set_reg!(rcx);
    set_reg!(rdx);
    set_reg!(rsi);
    set_reg!(rdi);
    set_reg!(orig_rax);
    set_reg!(rip);
    set_reg!(cs);
    set_reg!(eflags);
    set_reg!(rsp);
    set_reg!(ss);
    set_reg!(fs_base);
    set_reg!(gs_base);
    set_reg!(ds);
    set_reg!(es);
    set_reg!(fs);
    set_reg!(gs);
    regs.eflags = moved_rip_eflags(&current, regs.rip, regs.eflags);
    Ok(regs)
}

pub(super) fn write_user_regs(pid: Pid, regs: &libc::user_regs_struct) -> Result<()> {
    let iov = libc::iovec {
        iov_base: regs as *const libc::user_regs_struct as *mut libc::c_void,
        iov_len: std::mem::size_of_val(regs),
    };
    // A 32-bit process's regset has the i386 layout: write the 64-bit one with SETREGS.
    let ret = if regset_is_short(pid) {
        -1
    } else {
        unsafe {
            libc::ptrace(
                libc::PTRACE_SETREGSET,
                pid.as_raw(),
                libc::NT_PRSTATUS as *const libc::c_void,
                &iov as *const _ as *const libc::c_void,
            )
        }
    };
    if ret == -1 {
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_SETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                regs as *const libc::user_regs_struct as *const libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("set regs failed: {}", Errno::last()));
        }
    }
    Ok(())
}
