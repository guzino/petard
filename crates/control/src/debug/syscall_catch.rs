// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Syscall catchpoints (`catch_syscall`, #480): stops (or logged hits) at the entry
//! and/or exit of chosen system calls, with the arguments decoded and the result.
//!
//! While a catchpoint is enabled for a thread, that thread is resumed with
//! `PTRACE_SYSCALL` (`resume_task`), so it stops at every syscall entry and exit. Each
//! syscall stop is classified with `PTRACE_GET_SYSCALL_INFO`, whose `op` says entry or
//! exit, so no entry/exit parity is tracked; the entry's number and arguments are kept
//! on the thread (`Task::in_syscall`) for its exit stop. A stop no catchpoint wants, or
//! whose condition is false, resumes the thread at once (`absorb_task_event`), without
//! an all-stop; a logging one records a hit-log row and resumes too.

use super::*;
use crate::syscall_decode::{self, Probe};
use crate::threads::SyscallEntry;

const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// The kernel's `-ERESTART_RESTARTBLOCK`: the call continues as `restart_syscall`.
const ERESTART_RESTARTBLOCK: i64 = -516;

/// Calls that never return to the caller, so they have no exit stop (#851):
/// `rt_sigreturn` (after it `orig_rax` is -1 and the thread is back in the interrupted
/// code), `exit` and `exit_group`.
const NO_EXIT: [&str; 3] = ["rt_sigreturn", "exit", "exit_group"];

/// Which stops of a call a catchpoint takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatchWhen {
    Entry,
    Exit,
    Both,
}

impl CatchWhen {
    pub(super) fn parse(s: Option<&str>) -> Result<CatchWhen> {
        Ok(match s.map(str::trim) {
            None | Some("exit") => CatchWhen::Exit,
            Some("entry") => CatchWhen::Entry,
            Some("both") => CatchWhen::Both,
            Some(other) => bail!("when must be entry, exit or both, got {other}"),
        })
    }

    fn name(self) -> &'static str {
        match self {
            CatchWhen::Entry => "entry",
            CatchWhen::Exit => "exit",
            CatchWhen::Both => "both",
        }
    }

    fn takes(self, entry: bool) -> bool {
        match self {
            CatchWhen::Entry => entry,
            CatchWhen::Exit => !entry,
            CatchWhen::Both => true,
        }
    }
}

pub(super) struct SyscallCatch {
    pub(super) id: u64,
    /// x86_64 call numbers, from the names and numbers given.
    numbers: BTreeSet<u64>,
    /// The names given: an `int 0x80` (i386) call matches by name.
    names: BTreeSet<String>,
    tid: Option<i32>,
    when: CatchWhen,
    condition: Option<Arc<crate::eval::CompiledExpr>>,
    condition_text: Option<String>,
    log: bool,
    pub(super) hit_count: u64,
    /// Its kept spec (#438): planted again by the next launch of the binary.
    pub(super) plan_id: Option<u64>,
}

impl SyscallCatch {
    fn admits(&self, tid: i32) -> bool {
        self.tid.is_none_or(|t| t == tid)
    }

    fn matches(&self, abi: Abi, nr: u64) -> bool {
        match abi {
            Abi::X86_64 => self.numbers.contains(&nr),
            Abi::I386 => abi.name(nr).is_some_and(|n| self.names.contains(n)),
        }
    }

    fn calls(&self) -> Vec<Value> {
        self.numbers
            .iter()
            .map(|nr| serde_json::json!({ "nr": nr, "name": syscalls::syscall_name(*nr) }))
            .collect()
    }

    pub(super) fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "kind": "syscall",
            "syscalls": self.calls(),
            "when": self.when.name(),
            "tid": self.tid,
            "condition": self.condition_text,
            "action": if self.log { "log" } else { "stop" },
            "hit_count": self.hit_count,
        })
    }
}

/// Arguments of `catch_syscall`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CatchSyscallArgs {
    pub names: Vec<String>,
    pub numbers: Vec<u64>,
    pub tid: Option<i32>,
    pub when: Option<String>,
    pub condition: Option<String>,
    pub action: Option<String>,
}

/// The variables a catchpoint condition sees besides the registers: `nr`, `arg0` ..
/// `arg5`, and at an exit stop `ret` (the raw 64-bit result) and `errno` (the error
/// number of a failed call, else 0). Both are 0 at an entry stop.
fn add_call_vars(regs: &mut Value, nr: u64, args: &[u64; 6], ret: Option<i64>) {
    let Some(obj) = regs.as_object_mut() else {
        return;
    };
    obj.insert("nr".into(), Value::from(nr));
    for (i, a) in args.iter().enumerate() {
        obj.insert(format!("arg{i}"), Value::from(*a));
    }
    let ret = ret.unwrap_or(0);
    obj.insert("ret".into(), Value::from(ret as u64));
    let errno = if (-4095..0).contains(&ret) { -ret } else { 0 };
    obj.insert("errno".into(), Value::from(errno as u64));
}

/// PTRACE_GET_SYSCALL_INFO of a syscall-entry or syscall-exit stop.
struct SysInfo {
    entry: bool,
    abi: Abi,
    nr: u64,
    args: [u64; 6],
    rval: i64,
    is_error: bool,
}

fn syscall_info(tid: i32) -> Option<SysInfo> {
    let mut info = [0u8; 88];
    // SAFETY: the kernel writes at most `info.len()` bytes into `info`.
    let n = unsafe {
        libc::ptrace(
            PTRACE_GET_SYSCALL_INFO,
            tid,
            info.len() as libc::c_ulong,
            info.as_mut_ptr() as *mut libc::c_void,
        )
    };
    // op, pad, arch, instruction_pointer, stack_pointer, then the entry or exit union.
    if n < 33 {
        return None;
    }
    let word = |at: usize| u64::from_ne_bytes(info[at..at + 8].try_into().unwrap_or_default());
    let arch = u32::from_ne_bytes([info[4], info[5], info[6], info[7]]);
    let abi = if arch == AUDIT_ARCH_I386 {
        Abi::I386
    } else {
        Abi::X86_64
    };
    match info[0] {
        SYSCALL_INFO_ENTRY if n >= 80 => Some(SysInfo {
            entry: true,
            abi,
            nr: word(24),
            args: std::array::from_fn(|i| word(32 + 8 * i)),
            rval: 0,
            is_error: false,
        }),
        SYSCALL_INFO_EXIT => Some(SysInfo {
            entry: false,
            abi,
            nr: 0,
            args: [0; 6],
            rval: word(24) as i64,
            is_error: info[32] != 0,
        }),
        _ => None,
    }
}

/// Reads for decoding: the stopped thread's memory and its fd table.
///
/// Memory is read with `process_vm_readv`, which obeys the target's page protections
/// (#851, #871): a `PROT_NONE` page fails with EFAULT, as the kernel's own copy from user
/// memory does, so a path running into one shows as cut (`<arg>_truncated`) at that page's
/// boundary (`read_cstr` reads page by page). That is one call per read and no maps
/// read, however many mappings the target has. `/proc/<pid>/mem` (and ptrace) would read
/// pages the program cannot.
///
/// `process_vm_readv` also refuses a write-only mapping, which the kernel's copy reads on
/// x86 (a writable page is readable in the page tables). So when it fails, the range is
/// read through `/proc/<pid>/mem`: an unmapped address (a bad pointer) fails there too and
/// costs nothing more (#871). Only when that read succeeds (a `PROT_NONE` or write-only
/// page) is each page's mapping asked for, with `PROCMAP_QUERY` (Linux 6.11+), or from the
/// maps (read once per decode) on an older kernel; the read counts when every page is
/// mapped readable or writable.
struct TaskProbe {
    tid: i32,
    /// `/proc/<tid>/maps` as `(start, end, the kernel can read it)`, read at the first
    /// check `PROCMAP_QUERY` cannot answer. `None` inside: it could not be read.
    maps: Option<Option<Vec<(u64, u64, bool)>>>,
}

impl TaskProbe {
    fn new(tid: i32) -> Self {
        TaskProbe { tid, maps: None }
    }

    /// Whether every page of `[addr, addr + len)` is mapped readable or writable: the
    /// kernel's copy reads it on x86 though `process_vm_readv` refuses a write-only one.
    fn kernel_readable(&mut self, addr: u64, len: usize) -> bool {
        let end = addr.saturating_add(len as u64);
        let mut at = addr;
        while at < end {
            match self.mapping_at(at) {
                Some((e, true)) if e > at => at = e,
                _ => return false,
            }
        }
        true
    }

    /// The end of the mapping holding `at` and whether the kernel can read it.
    fn mapping_at(&mut self, at: u64) -> Option<(u64, bool)> {
        use crate::memory::dirty::{vma_at, PROCMAP_VMA_READABLE, PROCMAP_VMA_WRITABLE};
        if self.maps.is_none() {
            if let Ok(found) = vma_at(self.tid, at) {
                let readable =
                    |flags: u64| flags & (PROCMAP_VMA_READABLE | PROCMAP_VMA_WRITABLE) != 0;
                return found.map(|(end, flags)| (end, readable(flags)));
            }
        }
        let tid = self.tid;
        let maps = self.maps.get_or_insert_with(|| {
            fs::read_to_string(format!("/proc/{tid}/maps"))
                .ok()
                .map(|t| kernel_readable_mappings(&t))
        });
        let maps = maps.as_ref()?;
        maps.iter()
            .find(|(s, e, _)| *s <= at && at < *e)
            .map(|&(_, e, readable)| (e, readable))
    }
}

/// `(start, end, readable or writable)` of each line of a `/proc/<pid>/maps` text.
fn kernel_readable_mappings(maps: &str) -> Vec<(u64, u64, bool)> {
    maps.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (a, b) = parts.next()?.split_once('-')?;
            let start = u64::from_str_radix(a, 16).ok()?;
            let end = u64::from_str_radix(b, 16).ok()?;
            let perms = parts.next()?.as_bytes();
            let readable = perms.first() == Some(&b'r') || perms.get(1) == Some(&b'w');
            Some((start, end, readable))
        })
        .collect()
}

impl Probe for TaskProbe {
    fn read(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let local = std::io::IoSliceMut::new(&mut buf);
        let remote = nix::sys::uio::RemoteIoVec {
            base: addr as usize,
            len,
        };
        let pid = Pid::from_raw(self.tid);
        match nix::sys::uio::process_vm_readv(pid, &mut [local], &[remote]) {
            Ok(n) if n == len => Some(buf),
            // A page it refuses: unmapped or PROT_NONE (the kernel's copy fails there
            // too) or write-only (the kernel's copy reads it). /proc/<pid>/mem fails on
            // an unmapped one, so a bad pointer is settled without asking for mappings.
            Ok(_) | Err(nix::errno::Errno::EFAULT) => {
                read_proc_mem(pid, addr, &mut buf).ok()?;
                self.kernel_readable(addr, len).then_some(buf)
            }
            // Not allowed in this sandbox (EPERM, ENOSYS): read through /proc/<pid>/mem
            // instead, as before #851. A string that runs into a page the program cannot
            // read may then show whole where the kernel saw EFAULT; the decode is a
            // display of the call's arguments only, never fed back to the target, so
            // that is acceptable where the precise read is not available.
            Err(_) => {
                read_proc_mem(pid, addr, &mut buf).ok()?;
                Some(buf)
            }
        }
    }

    fn fd_path(&mut self, fd: i64) -> Option<String> {
        fs::read_link(format!("/proc/{}/fd/{fd}", self.tid))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }
}

/// One catchpoint matched at a stop: its id, condition and action.
type Firing = (u64, Option<Arc<crate::eval::CompiledExpr>>, bool);

impl DebugSession {
    /// A catchpoint's `condition`, normalized and compiled as `catch_syscall` sets it:
    /// `None` when absent or blank, an error for one it refuses (also before a claim, #891).
    pub(super) fn compile_catch_condition(
        &mut self,
        condition: Option<&str>,
        when: CatchWhen,
    ) -> Result<Option<(String, Arc<crate::eval::CompiledExpr>)>> {
        let Some(cond) = condition
            .map(|c| crate::eval::normalize_expr(c).map_err(|e| anyhow!("condition: {e:#}")))
            .transpose()?
            .filter(|c| !c.is_empty())
        else {
            return Ok(None);
        };
        let mentions_result = cond
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| w == "ret" || w == "errno");
        if when == CatchWhen::Entry && mentions_result {
            bail!("ret and errno exist only at the exit stop: use when: \"exit\" or \"both\"");
        }
        let tid = self.current_tid()?;
        let mut regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        add_call_vars(&mut regs, 0, &[0; 6], None);
        let mut lookup = self.symbol_lookup();
        let compiled = Arc::new(compile_condition(&cond, &regs, &mut lookup)?);
        Ok(Some((cond, compiled)))
    }

    /// `catch_syscall`: a catchpoint in the breakpoint id space. `remove_breakpoint`
    /// removes it, `hit_summary` and `hit_log` show its logged hits.
    pub fn catch_syscall(&mut self, a: CatchSyscallArgs) -> Result<Value> {
        self.require_live_pid()?;
        if a.names.is_empty() && a.numbers.is_empty() {
            bail!("names or numbers required: the system calls to catch (\"write\", 1)");
        }
        let mut numbers = BTreeSet::new();
        let mut names = BTreeSet::new();
        for name in &a.names {
            let name = name.trim();
            let nr = syscalls::syscall_number(name).ok_or_else(|| {
                anyhow!("unknown system call `{name}` (x86_64 names, as in asm/unistd_64.h)")
            })?;
            numbers.insert(nr);
            names.insert(name.to_string());
        }
        for nr in &a.numbers {
            if *nr > 1023 {
                bail!("system call number {nr} is out of range");
            }
            numbers.insert(*nr);
            if let Some(name) = syscalls::syscall_name(*nr) {
                names.insert(name.to_string());
            }
        }
        let when = CatchWhen::parse(a.when.as_deref())?;
        let no_exit: Vec<&str> = NO_EXIT
            .iter()
            .copied()
            .filter(|n| names.contains(*n))
            .collect();
        if when == CatchWhen::Exit && !no_exit.is_empty() {
            bail!(
                "{} never return{}, so there is no exit stop to catch: use when: \"entry\" \
                 (or \"both\" with calls that return)",
                no_exit.join(", "),
                if no_exit.len() == 1 { "s" } else { "" }
            );
        }
        let log = match a.action.as_deref().map(str::trim) {
            None | Some("stop") => false,
            Some("log") => true,
            Some(other) => bail!("action must be stop or log, got {other}"),
        };
        if let Some(tid) = a.tid {
            if !self.active_slot()?.tasks.contains(tid) {
                bail!("thread {tid} is not a thread of the target (list_threads)");
            }
        }
        let (condition, compiled) =
            match self.compile_catch_condition(a.condition.as_deref(), when)? {
                Some((text, compiled)) => (Some(text), Some(compiled)),
                None => (None, None),
            };
        let slot = self.active_slot_mut()?;
        let id = slot.next_bp_id;
        slot.next_bp_id += 1;
        let catch = SyscallCatch {
            id,
            numbers,
            names,
            tid: a.tid,
            when,
            condition: compiled,
            condition_text: condition,
            log,
            hit_count: 0,
            plan_id: None,
        };
        let mut out = catch.to_json();
        slot.syscall_catches.insert(id, catch);
        let mut note = String::from(
            "every thread the catchpoint covers now runs with syscall stops (PTRACE_SYSCALL) \
             until it is removed: each of its system calls costs two extra stops. A thread \
             blocked in a call was interrupted by the stop: a call the kernel restarts from \
             the start (read) is entered again and seen whole; one it continues as \
             restart_syscall (nanosleep, clock_nanosleep, poll with a timeout) is seen as \
             restart_syscall with restart_of naming it, and a catchpoint on that name \
             matches it. An exit whose entry was not seen has entry_seen: false.",
        );
        if when == CatchWhen::Both && !no_exit.is_empty() {
            note.push_str(&format!(
                " {} never return: only {} entry is reported.",
                no_exit.join(", "),
                if no_exit.len() == 1 { "its" } else { "their" }
            ));
        }
        out["note"] = Value::from(note);
        Ok(out)
    }

    /// `remove_breakpoint` of a syscall catchpoint: `None` when `id` is none. A stop it
    /// left held on another thread is dropped once no other catchpoint of that stop is
    /// left.
    pub(super) fn remove_syscall_catch(&mut self, id: u64) -> Option<Result<Value>> {
        let slot = self.active_slot_mut().ok()?;
        let removed = slot.syscall_catches.remove(&id)?;
        let catches: BTreeSet<u64> = slot.syscall_catches.keys().copied().collect();
        let mut dropped = Vec::new();
        for tid in slot.tasks.tids() {
            let Some(t) = slot.tasks.get_mut(tid) else {
                continue;
            };
            let Some((ids, _)) = t.syscall_hit.as_mut() else {
                continue;
            };
            ids.retain(|i| catches.contains(i));
            if ids.is_empty() {
                t.syscall_hit = None;
                if matches!(t.held, Some(WaitStatus::PtraceSyscall(_))) {
                    t.held = None;
                    dropped.push(tid);
                }
            }
        }
        let mut out = serde_json::json!({ "ok": true, "kind": "syscall" });
        if !dropped.is_empty() {
            out["dropped_held_stops"] = serde_json::json!(dropped);
        }
        // Removing it drops its kept spec too (#438), only this project's (#865).
        self.bp_plan.drop_spec(removed.plan_id, &mut out);
        Some(Ok(out))
    }

    /// The syscall catchpoints of the active target, for `breakpoint_limits`.
    pub(super) fn syscall_catch_list(&self) -> Vec<Value> {
        self.active_slot()
            .map(|s| s.syscall_catches.values().map(|c| c.to_json()).collect())
            .unwrap_or_default()
    }

    /// Whether `tid` is to be resumed with syscall stops: a catchpoint covers it.
    pub(super) fn traces_syscalls(&self, tid: i32) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.syscall_catches.values().any(|c| c.admits(tid)))
    }

    /// `tid` is in a syscall-entry or syscall-exit stop (#480): pair it with the
    /// thread's call, then evaluate the catchpoints that take it. Logging ones record a
    /// hit; true when one stops, its ids and the stop's detail in `Task::syscall_hit`.
    /// False for any other syscall stop (a seccomp stop, one no catchpoint wants, a
    /// false condition): the caller resumes the thread.
    pub(super) fn take_syscall_stop(&mut self, tid: i32) -> Result<bool> {
        let Some(info) = syscall_info(tid) else {
            return Ok(false);
        };
        let exit_regs = if info.entry {
            None
        } else {
            read_user_regs(Pid::from_raw(tid)).ok()
        };
        let slot = self.active_slot_mut()?;
        let Some(task) = slot.tasks.get_mut(tid) else {
            return Ok(false);
        };
        let mut entry_seen = true;
        let call = if info.entry {
            // A call interrupted with -ERESTART_RESTARTBLOCK goes on as restart_syscall.
            // Its exit with that code was seen when the thread ran with syscall stops;
            // otherwise (blocked in it when the catchpoint was set, the all-stop
            // interrupted it) the stop's registers named it at the resume (#851).
            let restart_of = (info.nr == info.abi.restart_syscall_nr())
                .then(|| {
                    task.restartable.take().or_else(|| {
                        task.restart_block
                            .as_ref()
                            .filter(|c| c.abi == info.abi)
                            .map(|c| c.nr)
                    })
                })
                .flatten();
            let call = SyscallEntry {
                abi: info.abi,
                nr: info.nr,
                args: info.args,
                restart_of,
                decoded: None,
            };
            task.in_syscall = Some(call.clone());
            call
        } else {
            // The exit of the call its entry stop saw. A thread already in the call when
            // it was first resumed with syscall stops (or resumed without them since)
            // has no entry: its exit is named from orig_rax, and on x86_64 the argument
            // registers still hold the arguments (the kernel restores them on return).
            let orig = exit_regs.map(|r| r.orig_rax);
            let paired = task
                .in_syscall
                .take()
                .filter(|e| orig.is_none_or(|o| o == e.nr));
            let call = match paired {
                Some(call) => call,
                None => {
                    entry_seen = false;
                    let args = exit_regs.map_or([0; 6], |r| {
                        let s = sys_regs(&r);
                        if info.abi == Abi::I386 {
                            s.args32.map(|a| a & 0xffff_ffff)
                        } else {
                            s.args64
                        }
                    });
                    SyscallEntry {
                        abi: info.abi,
                        nr: orig.unwrap_or(u64::MAX),
                        args,
                        restart_of: None,
                        decoded: None,
                    }
                }
            };
            if info.rval == ERESTART_RESTARTBLOCK {
                task.restartable = Some(call.restart_of.unwrap_or(call.nr));
            }
            call
        };
        if slot.syscall_catches.is_empty() {
            return Ok(false);
        }
        let covers = |c: &SyscallCatch| {
            c.admits(tid)
                && (c.matches(call.abi, call.nr)
                    || call.restart_of.is_some_and(|r| c.matches(call.abi, r)))
        };
        let relevant: Vec<&SyscallCatch> = slot
            .syscall_catches
            .values()
            .filter(|c| covers(c))
            .collect();
        if relevant.is_empty() {
            return Ok(false);
        }
        let firing: Vec<Firing> = relevant
            .iter()
            .filter(|c| c.when.takes(info.entry))
            .map(|c| (c.id, c.condition.clone(), c.log))
            .collect();
        // Strings are read at the entry, also for a catchpoint that takes only the exit:
        // an execve's are gone by then.
        let name = call.abi.name(call.nr);
        let decoded = match (&call.decoded, name) {
            (Some(d), _) => Some(d.clone()),
            (None, Some(n)) if call.abi == Abi::X86_64 => {
                syscall_decode::decode_args(n, &call.args, &mut TaskProbe::new(tid))
            }
            _ => None,
        };
        if info.entry {
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                if let Some(e) = t.in_syscall.as_mut() {
                    e.decoded = decoded.clone();
                }
            }
        }
        if firing.is_empty() {
            return Ok(false);
        }
        let slot = self.active_slot_mut()?;
        for (id, _, _) in &firing {
            if let Some(c) = slot.syscall_catches.get_mut(id) {
                c.hit_count += 1;
            }
        }
        let ret = (!info.entry).then_some(info.rval);
        let tp = Pid::from_raw(tid);
        let mut regs = match get_user_regs(tp) {
            Ok(r) => r,
            Err(_) => return Ok(false),
        };
        let pc = regs.get("rip").and_then(Value::as_u64).unwrap_or(0);
        add_call_vars(&mut regs, call.nr, &call.args, ret);
        let mut stops = Vec::new();
        let mut logged = 0u64;
        let mut digest = None;
        for (id, condition, log) in firing {
            if let Some(cond) = &condition {
                let holds = self
                    .with_cond_ctx(tp, &regs, |ctx, read| cond.holds_in(&regs, read, ctx))
                    .unwrap_or(true);
                if !holds {
                    continue;
                }
            }
            if log {
                let d = digest.get_or_insert_with(|| {
                    let outcome = ret.map(|r| outcome_text(r, info.is_error));
                    syscall_decode::digest(
                        name.unwrap_or("syscall"),
                        decoded.as_ref(),
                        outcome.as_deref(),
                    )
                });
                self.log_syscall_hit(id, tid, pc, d.clone());
                logged += 1;
            } else {
                stops.push(id);
            }
        }
        if stops.is_empty() {
            if logged > 0 {
                self.syscall_auto.0 += logged;
            } else {
                self.syscall_auto.1 += 1;
            }
            return Ok(false);
        }
        let mut detail = serde_json::json!({
            "nr": call.nr,
            "name": name,
            "abi": call.abi.as_str(),
            "when": if info.entry { "entry" } else { "exit" },
            "args": call.args,
        });
        let mut decoded = decoded;
        if let Some(r) = ret {
            detail["ret"] = Value::from(r);
            detail["ret_hex"] = Value::from(format!("0x{:x}", r as u64));
            if info.is_error {
                let errno = -r;
                detail["errno"] = Value::from(errno);
                detail["errno_name"] = syscall_decode::errno_name(errno).into();
                if syscall_decode::is_restart_code(errno) {
                    detail["note"] = Value::from(
                        "interrupted by a signal: the program never sees this code; after \
                         the signal is handled the kernel runs the call again (as \
                         restart_syscall for ERESTART_RESTARTBLOCK) or returns EINTR",
                    );
                }
            } else if call.abi == Abi::X86_64 {
                let more = syscall_decode::decode_result(
                    name.unwrap_or(""),
                    &call.args,
                    r,
                    &mut TaskProbe::new(tid),
                );
                if !more.is_empty() {
                    let d = decoded.get_or_insert_with(|| Value::Object(Default::default()));
                    if let Some(obj) = d.as_object_mut() {
                        obj.extend(more);
                    }
                }
                if matches!(name, Some("execve" | "execveat")) && r == 0 {
                    detail["note"] = Value::from(
                        "the exec succeeded: this thread runs the new image now (its first \
                         stop there); decoded was read at the entry, from the old image",
                    );
                }
            }
            if !entry_seen {
                detail["entry_seen"] = Value::from(false);
                detail["note"] = Value::from(
                    "the call's entry stop was not seen (the thread was already in it when \
                     syscall stops began, or it ran without them): nr is orig_rax and args \
                     are the argument registers at the exit",
                );
            }
        }
        if let Some(d) = decoded {
            detail["decoded"] = d;
        }
        if let Some(r) = call.restart_of {
            detail["restart_of"] = serde_json::json!({ "nr": r, "name": call.abi.name(r) });
        }
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.syscall_hit = Some((stops, detail));
        }
        Ok(true)
    }

    pub(super) fn has_syscall_hit(&self, tid: i32) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.tasks.get(tid).is_some_and(|t| t.syscall_hit.is_some()))
    }

    /// The `kind: "syscall"` stop of a catchpoint hit `take_syscall_stop` kept for `tid`.
    /// `None` when there is none (or its catchpoints were removed since).
    pub(super) fn syscall_catch_reason(&mut self, tid: i32) -> Option<StopReason> {
        let slot = self.active_slot_mut().ok()?;
        let threads_total = slot.tasks.len();
        let (mut ids, detail) = slot.tasks.get_mut(tid)?.syscall_hit.take()?;
        ids.retain(|i| slot.syscall_catches.contains_key(i));
        let (&first, rest) = ids.split_first()?;
        let also_hit = (!rest.is_empty()).then(|| rest.to_vec());
        self.sync_ir_process("stopped");
        let _ = self.refresh_threads_ir(&self.ir.process_node_id().unwrap_or_default());
        Some(StopReason {
            kind: "syscall".into(),
            breakpoint_id: Some(first),
            also_hit,
            tid: Some(tid),
            threads: (threads_total > 1).then_some(threads_total),
            syscall: Some(detail),
            ..Default::default()
        })
    }
}

/// `ok`, or the error name, for a logged exit's digest: per call and path, not per
/// result value (a new fd's number would split the counts).
fn outcome_text(ret: i64, is_error: bool) -> String {
    if is_error {
        syscall_decode::errno_name(-ret).unwrap_or_else(|| format!("errno {}", -ret))
    } else {
        "ok".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_parses_and_takes_its_stops() {
        assert_eq!(CatchWhen::parse(None).unwrap(), CatchWhen::Exit);
        assert!(CatchWhen::parse(Some("sometimes")).is_err());
        assert!(CatchWhen::Both.takes(true) && CatchWhen::Both.takes(false));
        assert!(CatchWhen::Entry.takes(true) && !CatchWhen::Entry.takes(false));
        assert!(!CatchWhen::Exit.takes(true) && CatchWhen::Exit.takes(false));
    }

    /// #871: the kernel reads a write-only page on x86, not a PROT_NONE one.
    #[test]
    fn write_only_pages_are_readable_to_the_kernel() {
        let maps = kernel_readable_mappings(
            "7f000000-7f001000 rw-p 00000000 00:00 0\n\
             7f001000-7f002000 -w-p 00000000 00:00 0\n\
             7f002000-7f003000 ---p 00000000 00:00 0\n",
        );
        assert_eq!(
            maps,
            [
                (0x7f00_0000, 0x7f00_1000, true),
                (0x7f00_1000, 0x7f00_2000, true),
                (0x7f00_2000, 0x7f00_3000, false),
            ]
        );
    }

    #[test]
    fn call_vars_hold_the_errno_of_a_failed_call() {
        let mut regs = serde_json::json!({ "rip": 1 });
        add_call_vars(&mut regs, 1, &[7, 0, 3, 0, 0, 0], Some(-32));
        assert_eq!(regs["nr"], 1);
        assert_eq!(regs["arg0"], 7);
        assert_eq!(regs["errno"], 32);
        assert_eq!(regs["ret"], (-32i64) as u64);
        add_call_vars(&mut regs, 1, &[7, 0, 3, 0, 0, 0], Some(3));
        assert_eq!(regs["errno"], 0);
        assert_eq!(regs["ret"], 3);
    }
}
