// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Syscalls the container's seccomp profile denied to the target (#492), as evidence.
//!
//! With the audit on (`launch {audit_sandbox: true}`, or `sandbox_audit {enabled: true}`
//! on a live target), every thread is resumed with PTRACE_SYSCALL. At each
//! syscall-entry stop the call is named in the ABI it was made in (x86_64, i386 through
//! `int 0x80` or `sysenter`, x32) and checked against the embedded profile
//! (`crate::sandbox_profile`), and the thread resumed at once. At its exit stop a call
//! the profile denies is recorded only when the kernel refused it the way the profile
//! does: it returned the profile's errno (EPERM), or ENOSYS (runc's stub for calls newer
//! than the profile, and `clone3`'s rule). Nothing is recorded as denied on a guess: a
//! call whose number has no name is counted apart (`unresolved`), and one the profile
//! denies but the kernel ran is counted apart too (`unconfirmed`: the loaded filter is
//! not this profile). A `step` over a system call instruction, which makes no syscall
//! stops, is checked the same way from the instruction and the result in rax.
//!
//! The records are evidence only. Nothing in MCP clears or writes them: turning the
//! audit off keeps them, `record_trace` refuses their key prefix, a `restore_snapshot`
//! keeps them, and they reach the IR as a `Trace` node with Petard's own provenance
//! (`sandbox_denials:...`), linked from the process and frozen with every revision's IR.
//! Fork children are not audited (the audit is per traced target).

use super::*;
use std::collections::{BTreeMap, VecDeque};

/// Denials kept one by one (`sandbox_denials` records); counts per syscall are kept for
/// all of them.
const MAX_RECORDS: usize = 1024;
/// Rows of `by_syscall` (one per distinct name); denials of other names are counted in
/// `other` and `by_syscall_dropped`.
const MAX_BY_SYSCALL: usize = 256;
/// Rows of `by_syscall` on the IR trace node, which is rewritten at every stop.
const IR_BY_SYSCALL: usize = 32;
/// Audit on/off intervals kept.
const MAX_INTERVALS: usize = 64;

/// IR trace keys the audit owns: nothing else may write them (`IrGraph::record_trace`).
const TRACE_KEY_PREFIX: &str = crate::ir::SANDBOX_DENIALS_KEY_PREFIX;

const EPERM: i64 = libc::EPERM as i64;
const ENOSYS: i64 = libc::ENOSYS as i64;

#[derive(Debug, Clone, Default)]
struct Tally {
    count: u64,
    /// The errno the program got (the last one).
    errno: i64,
    first_at_ms: u64,
    first_pc_location: Option<String>,
    last_args: [u64; 6],
}

/// The ABI a call was made in: x86_64 `syscall`, i386 (`int 0x80`, `sysenter`), or x32
/// (`syscall` with `__X32_SYSCALL_BIT` in rax).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallAbi {
    X86_64,
    I386,
    X32,
}

impl CallAbi {
    fn as_str(self) -> &'static str {
        match self {
            CallAbi::X86_64 => "x86_64",
            CallAbi::I386 => "i386",
            CallAbi::X32 => "x32",
        }
    }

    /// The kernel's name for call `nr` in this ABI; `None` when its tables have none.
    fn name(self, nr: u64) -> Option<&'static str> {
        match self {
            CallAbi::X86_64 => crate::syscalls::syscall_name(nr),
            CallAbi::I386 => crate::syscalls::Abi::I386.name(nr),
            CallAbi::X32 => crate::syscalls::x32_syscall_name(nr),
        }
    }
}

/// A call seen entering (or about to run under a step), waiting for its result.
#[derive(Debug, Clone)]
pub(super) struct Pending {
    abi: CallAbi,
    nr: u64,
    name: Option<&'static str>,
    args: [u64; 6],
    /// The address after the system call instruction (as the kernel reports it).
    ip: u64,
    /// `Some(errno)`: the profile denies it with that errno.
    denied: Option<i64>,
}

impl Pending {
    /// An i386 call's number and arguments are their low 32 bits, as the kernel and the
    /// profile's 32-bit rules read them, wherever they come from (#866): an entry stop
    /// reports the full registers, and `int 0x80` from 64-bit code may leave garbage in
    /// their upper halves.
    fn new(abi: CallAbi, nr: u64, args: [u64; 6], ip: u64) -> Option<Self> {
        let (nr, args) = match abi {
            CallAbi::I386 => (nr & 0xffff_ffff, args.map(|a| a & 0xffff_ffff)),
            _ => (nr, args),
        };
        let name = abi.name(nr);
        let profile = crate::sandbox_profile::container().ok()?;
        let denied = name
            .filter(|n| !profile.allows(n, &args))
            .map(|n| profile.denial_errno(n));
        Some(Self {
            abi,
            nr,
            name,
            args,
            ip,
            denied,
        })
    }
}

/// What a call's result says about it, given what the profile says (`classify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The profile denies it and the kernel refused it so: the errno the program got.
    Denied(i64),
    /// The profile denies it, yet the kernel ran it.
    Unconfirmed,
    /// No name in this ABI, and it failed with EPERM or ENOSYS.
    Unresolved(i64),
    /// Allowed, or nothing to say.
    Nothing,
}

/// The verdict for a call the profile denies with `denied` (`None`: allows), named
/// (`resolved`), that returned `rval`.
fn classify(denied: Option<i64>, resolved: bool, rval: i64) -> Verdict {
    let refused = rval == -EPERM || rval == -ENOSYS;
    match denied {
        Some(e) if rval == -e || rval == -ENOSYS => Verdict::Denied(-rval),
        Some(_) => Verdict::Unconfirmed,
        None if !resolved && refused => Verdict::Unresolved(-rval),
        None => Verdict::Nothing,
    }
}

/// One target's audit: on or off, and every denial since it was first turned on.
#[derive(Debug, Clone)]
pub(super) struct SandboxAudit {
    pub(super) enabled: bool,
    /// When it was first turned on (part of the IR trace key).
    enabled_at_ms: u64,
    /// `[on_ms, off_ms?]`: when it was on (the latest `MAX_INTERVALS`).
    intervals: VecDeque<(u64, Option<u64>)>,
    total: u64,
    by_name: BTreeMap<String, Tally>,
    /// Denials of names past `MAX_BY_SYSCALL` rows, and how many such names.
    other: u64,
    other_names: std::collections::BTreeSet<String>,
    records: VecDeque<Value>,
    records_dropped: u64,
    since_last_stop: u64,
    /// Calls the profile denies that the kernel ran (the last one's name).
    unconfirmed: u64,
    last_unconfirmed: Option<String>,
    /// Calls with no name in their ABI that failed with EPERM or ENOSYS.
    unresolved: u64,
    last_unresolved: Option<Value>,
    /// Calls entered, waiting for their exit stop.
    pending: HashMap<i32, Pending>,
    /// Denials not yet written to the IR.
    ir_stale: bool,
}

impl SandboxAudit {
    fn new() -> Self {
        let now = crate::ir::now_ms();
        Self {
            enabled: true,
            enabled_at_ms: now,
            intervals: VecDeque::from([(now, None)]),
            total: 0,
            by_name: BTreeMap::new(),
            other: 0,
            other_names: Default::default(),
            records: VecDeque::new(),
            records_dropped: 0,
            since_last_stop: 0,
            unconfirmed: 0,
            last_unconfirmed: None,
            unresolved: 0,
            last_unresolved: None,
            pending: HashMap::new(),
            ir_stale: false,
        }
    }

    fn set_enabled(&mut self, on: bool) {
        if on == self.enabled {
            return;
        }
        self.enabled = on;
        let now = crate::ir::now_ms();
        if on {
            if self.intervals.len() >= MAX_INTERVALS {
                self.intervals.pop_front();
            }
            self.intervals.push_back((now, None));
        } else {
            if let Some(last) = self.intervals.back_mut() {
                last.1.get_or_insert(now);
            }
            self.pending.clear();
        }
        self.ir_stale = true;
    }

    fn intervals_json(&self) -> Value {
        Value::Array(
            self.intervals
                .iter()
                .map(|(on, off)| serde_json::json!({ "on_ms": on, "off_ms": off }))
                .collect(),
        )
    }

    /// `[{name, count, errno, errno_name, first_at_ms, first_pc_location, last_args}]`,
    /// most denied first, at most `limit` rows.
    fn by_syscall(&self, limit: usize) -> Vec<Value> {
        let mut rows: Vec<(&String, &Tally)> = self.by_name.iter().collect();
        rows.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.cmp(b.0)));
        rows.into_iter()
            .take(limit)
            .map(|(name, t)| {
                serde_json::json!({
                    "name": name,
                    "count": t.count,
                    // Every denial counted was confirmed by the errno the kernel returned.
                    "confirmed": t.count,
                    "errno": t.errno,
                    "errno_name": errno_name(t.errno),
                    "first_at_ms": t.first_at_ms,
                    "first_pc_location": t.first_pc_location,
                    "last_args": t.last_args.iter().map(|a| format!("0x{a:x}")).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    fn summary(&self) -> String {
        let top: Vec<String> = self
            .by_syscall(5)
            .iter()
            .map(|r| format!("{} x{}", text_of(&r["name"]), r["count"]))
            .collect();
        format!(
            "{} syscall(s) denied by the container's seccomp profile: {}",
            self.total,
            top.join(", ")
        )
    }

    /// The counts every view shares.
    fn counts(&self, rows: usize) -> Value {
        serde_json::json!({
            "total": self.total,
            "by_syscall": self.by_syscall(rows),
            "by_syscall_rows": self.by_name.len(),
            "other": self.other,
            "by_syscall_dropped": self.other_names.len(),
            "records_dropped": self.records_dropped,
            "unconfirmed": self.unconfirmed,
            "last_unconfirmed": self.last_unconfirmed,
            "unresolved": self.unresolved,
            "last_unresolved": self.last_unresolved,
            "intervals": self.intervals_json(),
        })
    }

    /// Count a denial of `name` in `by_name`, or in `other` past `MAX_BY_SYSCALL` names.
    fn tally(
        &mut self,
        name: &str,
        errno: i64,
        now: u64,
        pc_location: &Option<String>,
        args: [u64; 6],
    ) {
        if !self.by_name.contains_key(name) && self.by_name.len() >= MAX_BY_SYSCALL {
            self.other += 1;
            if self.other_names.len() < MAX_BY_SYSCALL * 4 {
                self.other_names.insert(name.to_string());
            }
            return;
        }
        let t = self
            .by_name
            .entry(name.to_string())
            .or_insert_with(|| Tally {
                first_at_ms: now,
                first_pc_location: pc_location.clone(),
                ..Default::default()
            });
        t.count += 1;
        t.errno = errno;
        t.last_args = args;
    }
}

fn text_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn errno_name(e: i64) -> &'static str {
    match e {
        1 => "EPERM",
        13 => "EACCES",
        38 => "ENOSYS",
        _ => "",
    }
}

/// PTRACE_GET_SYSCALL_INFO at a syscall stop: op, arch, ip, then `nr` and `args` at an
/// entry or the return value at an exit (in `nr_or_rval`).
struct SyscallInfo {
    op: u8,
    arch: u32,
    ip: u64,
    nr_or_rval: u64,
    args: [u64; 6],
}

fn syscall_info(tid: i32) -> Option<SyscallInfo> {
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
    if n < 32 {
        return None;
    }
    let word = |at: usize| {
        info.get(at..at + 8)
            .map_or(0, |b| u64::from_ne_bytes(b.try_into().unwrap_or_default()))
    };
    Some(SyscallInfo {
        op: info[0],
        arch: u32::from_ne_bytes([info[4], info[5], info[6], info[7]]),
        ip: word(8),
        nr_or_rval: word(24),
        args: std::array::from_fn(|i| word(32 + 8 * i)),
    })
}

/// Whether orig_rax `orig` at an exit stop names the call `nr` entered (an i386 call's
/// number is in the low 32 bits).
fn same_nr(abi: CallAbi, orig: u64, nr: u64) -> bool {
    match abi {
        CallAbi::I386 => orig as u32 == nr as u32,
        _ => orig == nr,
    }
}

/// `AUDIT_ARCH_I386`: a 32-bit call (`int 0x80`, `sysenter`, or a 32-bit process).
const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// The ABI of a call the kernel reports with audit arch `arch` and number `nr`.
fn call_abi(arch: u32, nr: u64) -> CallAbi {
    if arch == AUDIT_ARCH_I386 {
        CallAbi::I386
    } else if nr & crate::syscalls::X32_SYSCALL_BIT != 0 {
        CallAbi::X32
    } else {
        CallAbi::X86_64
    }
}

impl DebugSession {
    /// The audit is on for the active target: its threads resume with PTRACE_SYSCALL.
    pub(super) fn sandbox_audit_on(&self) -> bool {
        self.active_slot()
            .ok()
            .and_then(|s| s.sandbox_audit.as_ref())
            .is_some_and(|a| a.enabled)
    }

    fn audit_mut(&mut self) -> Option<&mut SandboxAudit> {
        self.active_slot_mut()
            .ok()
            .and_then(|s| s.sandbox_audit.as_mut())
            .filter(|a| a.enabled)
    }

    /// At thread `tid`'s syscall stop: note the call at its entry, judge it at its exit
    /// (`audit_result`). Nothing else is done; the caller resumes.
    pub(super) fn audit_syscall_stop(&mut self, tid: i32) {
        if !self.sandbox_audit_on() {
            return;
        }
        let Some(info) = syscall_info(tid) else {
            return;
        };
        if info.op == threads_info::SYSCALL_INFO_ENTRY {
            let abi = call_abi(info.arch, info.nr_or_rval);
            let call = Pending::new(abi, info.nr_or_rval, info.args, info.ip);
            if let Some(audit) = self.audit_mut() {
                match call {
                    Some(c) => audit.pending.insert(tid, c),
                    None => audit.pending.remove(&tid),
                };
            }
        } else if info.op == threads_info::SYSCALL_INFO_EXIT {
            // Paired as syscall catchpoints pair it (`Task::in_syscall`, #480): the exit
            // of the call its entry stop saw, by orig_rax. An exit with no entry (a call
            // entered before the audit was on, or while the thread ran without syscall
            // stops) is not judged.
            let orig = read_user_regs(Pid::from_raw(tid)).ok().map(|r| r.orig_rax);
            let call = self
                .audit_mut()
                .and_then(|a| a.pending.remove(&tid))
                .filter(|c| orig.is_none_or(|o| same_nr(c.abi, o, c.nr)));
            if let Some(call) = call {
                self.audit_result(tid, call, info.nr_or_rval as i64);
            }
        }
    }

    /// Before a single-step of `tid` with the audit on: the call the step runs, if it
    /// runs one. At a syscall-entry stop, the call already entered (a step makes no exit
    /// stop); otherwise a system call instruction at rip, with the call it makes.
    pub(super) fn audit_step_probe(&mut self, tid: i32) -> Option<Pending> {
        if !self.sandbox_audit_on() {
            return None;
        }
        if threads_info::at_syscall_entry_stop(tid) {
            return self.audit_mut()?.pending.remove(&tid);
        }
        let regs = read_user_regs(Pid::from_raw(tid)).ok()?;
        let via = self.active_slot().ok()?.mem_task();
        let mut code = [0u8; 2];
        read_proc_mem(via, regs.rip, &mut code).ok()?;
        // `Pending::new` masks an i386 call's number and arguments to 32 bits.
        let (abi, args) = match code {
            [0x0f, 0x05] => (
                call_abi(0, regs.rax),
                [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
            ),
            [0xcd, 0x80] | [0x0f, 0x34] => (
                CallAbi::I386,
                [regs.rbx, regs.rcx, regs.rdx, regs.rsi, regs.rdi, regs.rbp],
            ),
            _ => return None,
        };
        Pending::new(abi, regs.rax, args, regs.rip + 2)
    }

    /// After the step `audit_step_probe` saw run a call: judge it by rax, when the
    /// thread stopped past the call (not before it ran, for a signal).
    pub(super) fn audit_step_result(&mut self, tid: i32, call: Pending, end: &StepEnd) {
        let StepEnd::Stopped(t, _) = end else {
            return;
        };
        if *t != tid {
            return;
        }
        let Ok(regs) = read_user_regs(Pid::from_raw(tid)) else {
            return;
        };
        if regs.rip < call.ip {
            return;
        }
        self.audit_result(tid, call, regs.rax as i64);
    }

    /// Judge `call` by its result `rval` (`classify`) and record what it says.
    fn audit_result(&mut self, tid: i32, call: Pending, rval: i64) {
        let rval = if call.abi == CallAbi::I386 {
            rval as i32 as i64
        } else {
            rval
        };
        let verdict = classify(call.denied, call.name.is_some(), rval);
        let errno = match verdict {
            Verdict::Nothing => return,
            Verdict::Unconfirmed => {
                if let Some(a) = self.audit_mut() {
                    a.unconfirmed += 1;
                    a.last_unconfirmed = call.name.map(str::to_string);
                }
                return;
            }
            Verdict::Unresolved(e) => {
                if let Some(a) = self.audit_mut() {
                    a.unresolved += 1;
                    a.last_unresolved = Some(serde_json::json!({
                        "abi": call.abi.as_str(),
                        "nr": call.nr,
                        "errno": e,
                        "tid": tid,
                    }));
                }
                return;
            }
            Verdict::Denied(e) => e,
        };
        let name = call.name.unwrap_or_default();
        let pc_location = self.resolver().ok().and_then(|r| r.label(call.ip));
        let now = crate::ir::now_ms();
        let Some(audit) = self.audit_mut() else {
            return;
        };
        audit.total += 1;
        audit.since_last_stop += 1;
        audit.ir_stale = true;
        audit.tally(name, errno, now, &pc_location, call.args);
        if audit.records.len() >= MAX_RECORDS {
            audit.records.pop_front();
            audit.records_dropped += 1;
        }
        audit.records.push_back(serde_json::json!({
            "at_ms": now,
            "name": name,
            "nr": call.nr,
            "abi": call.abi.as_str(),
            "args": call.args.iter().map(|a| format!("0x{a:x}")).collect::<Vec<_>>(),
            "tid": tid,
            "pc": format!("0x{:x}", call.ip),
            "pc_location": pc_location,
            "errno": errno,
            "errno_name": errno_name(errno),
            "profile_errno": call.denied,
        }));
    }

    /// At a stop of `pid`: the denials since the last stop (None when none), and the IR
    /// trace brought up to date (small and bounded: totals, the top rows).
    pub(super) fn take_sandbox_denials(&mut self, pid: i32) -> Option<u64> {
        let audit = self.targets.get_mut(&pid)?.sandbox_audit.as_mut()?;
        let n = std::mem::take(&mut audit.since_last_stop);
        if std::mem::take(&mut audit.ir_stale) && (audit.total > 0 || audit.unconfirmed > 0) {
            let key = format!("{TRACE_KEY_PREFIX}:pid{pid}:{}", audit.enabled_at_ms);
            let summary = audit.summary();
            let mut props = audit.counts(IR_BY_SYSCALL);
            props["source"] = "container".into();
            props["profile_hash"] = crate::sandbox_profile::container()
                .ok()
                .map(|p| p.hash().to_string())
                .into();
            self.ir.record_sandbox_denials(&key, &summary, props);
        }
        (n > 0).then_some(n)
    }

    /// `sandbox_audit {enabled?}`: turn the audit on or off for the active target, or
    /// read it. Off keeps the records.
    pub fn sandbox_audit(&mut self, enabled: Option<bool>) -> Result<Value> {
        let pid = self.require_live_pid()?.as_raw();
        let profile = crate::sandbox_profile::container()?;
        let slot = self.active_slot_mut()?;
        match (enabled, slot.sandbox_audit.as_mut()) {
            (Some(true), None) => slot.sandbox_audit = Some(SandboxAudit::new()),
            (Some(on), Some(a)) => a.set_enabled(on),
            (Some(false), None) | (None, _) => {}
        }
        let audit = slot.sandbox_audit.as_ref();
        Ok(serde_json::json!({
            "pid": pid,
            "enabled": audit.is_some_and(|a| a.enabled),
            "total": audit.map_or(0, |a| a.total),
            "intervals": audit.map(|a| a.intervals_json()),
            "source": "container",
            "profile": "seccomp/ptrace.json (embedded at build time)",
            "profile_hash": profile.hash(),
            "seccomp_filters": seccomp_filters(),
            "note": "while on, every thread stops at each syscall's entry and exit (PTRACE_SYSCALL): \
                     slower for syscall-heavy targets. A call the profile denies is recorded once \
                     the kernel refused it with the profile's errno (or ENOSYS); the thread is \
                     never held. Off keeps the records (sandbox_denials). Fork children are not \
                     audited. profile_hash is of the embedded profile; the kernel's loaded filter \
                     cannot be read back to compare.",
        }))
    }

    /// `sandbox_denials {since_ms?}`: the syscalls the profile denied to the active target.
    pub fn sandbox_denials(&mut self, since_ms: Option<u64>) -> Result<Value> {
        let pid = self.require_pid()?.as_raw();
        let profile_hash = crate::sandbox_profile::container()?.hash().to_string();
        let Some(audit) = self
            .targets
            .get(&pid)
            .and_then(|s| s.sandbox_audit.as_ref())
        else {
            return Ok(serde_json::json!({
                "pid": pid,
                "enabled": false,
                "total": 0,
                "by_syscall": [],
                "source": "container",
                "profile_hash": profile_hash,
                "note": "the audit was never on for this target: launch {audit_sandbox: true} or sandbox_audit {enabled: true}",
            }));
        };
        let mut out = audit.counts(MAX_BY_SYSCALL);
        out["pid"] = pid.into();
        out["enabled"] = audit.enabled.into();
        out["enabled_at_ms"] = audit.enabled_at_ms.into();
        out["source"] = "container".into();
        out["profile_hash"] = profile_hash.into();
        let records: Vec<&Value> = audit
            .records
            .iter()
            .filter(|r| since_ms.is_none_or(|s| r["at_ms"].as_u64().unwrap_or(0) >= s))
            .collect();
        if let Some(s) = since_ms {
            let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
            for r in &records {
                *counts.entry(text_of(&r["name"])).or_default() += 1;
            }
            out["since_ms"] = s.into();
            out["since"] = serde_json::json!({
                "total": records.len(),
                "by_syscall": counts,
            });
        }
        out["records"] = serde_json::json!(records);
        Ok(out)
    }
}

/// `Seccomp_filters` of the control process (`/proc/self/status`): the filters Docker
/// loaded, which the target inherits; 0 or absent means no container profile is on.
fn seccomp_filters() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("Seccomp_filters:"))
        .and_then(|v| v.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denial_is_recorded_only_when_the_kernel_refused_it_so() {
        // Denied with EPERM: EPERM, or ENOSYS (runc's stub, clone3's rule).
        assert_eq!(classify(Some(EPERM), true, -EPERM), Verdict::Denied(EPERM));
        assert_eq!(
            classify(Some(EPERM), true, -ENOSYS),
            Verdict::Denied(ENOSYS)
        );
        assert_eq!(
            classify(Some(ENOSYS), true, -ENOSYS),
            Verdict::Denied(ENOSYS)
        );
        // The profile denies it but the kernel ran it: not a denial.
        assert_eq!(classify(Some(EPERM), true, 0), Verdict::Unconfirmed);
        assert_eq!(
            classify(Some(EPERM), true, -(libc::EBADF as i64)),
            Verdict::Unconfirmed
        );
        // No name: never a denial, counted apart when it failed so.
        assert_eq!(classify(None, false, -EPERM), Verdict::Unresolved(EPERM));
        assert_eq!(classify(None, false, 0), Verdict::Nothing);
        // Allowed and failing on its own.
        assert_eq!(classify(None, true, -EPERM), Verdict::Nothing);
    }

    #[test]
    fn calls_are_named_in_their_abi() {
        use crate::syscalls::X32_SYSCALL_BIT;
        assert_eq!(call_abi(AUDIT_ARCH_I386, 64), CallAbi::I386);
        assert_eq!(CallAbi::I386.name(64), Some("getppid"));
        assert_eq!(CallAbi::I386.name(45), Some("brk"));
        assert_eq!(CallAbi::I386.name(122), Some("uname"));
        assert_eq!(CallAbi::I386.name(310), Some("unshare"));
        let x32 = X32_SYSCALL_BIT | 39;
        assert_eq!(call_abi(0xc000_003e, x32), CallAbi::X32);
        assert_eq!(CallAbi::X32.name(x32), Some("getpid"));
        assert_eq!(call_abi(0xc000_003e, 39), CallAbi::X86_64);
        // The profile allows them in every ABI, by name.
        let p = crate::sandbox_profile::container().unwrap();
        for (abi, nr) in [
            (CallAbi::I386, 64),
            (CallAbi::I386, 45),
            (CallAbi::I386, 122),
            (CallAbi::X32, x32),
        ] {
            let c = Pending::new(abi, nr, [0; 6], 0).unwrap();
            assert_eq!(c.denied, None, "{abi:?} {nr}: {:?}", c.name);
        }
        let c = Pending::new(CallAbi::I386, 310, [0x1000_0000, 0, 0, 0, 0, 0], 0).unwrap();
        assert_eq!((c.name, c.denied), (Some("unshare"), Some(EPERM)));
        assert!(p.allows("getppid", &[0; 6]));
    }

    // #866: an i386 call's upper register halves are not its arguments.
    #[test]
    fn i386_arguments_are_their_low_32_bits() {
        let garbage = 0xdead_beef_0000_0000u64;
        let c = Pending::new(CallAbi::I386, garbage | 136, [garbage | 0xffff_ffff; 6], 0).unwrap();
        assert_eq!((c.nr, c.name), (136, Some("personality")));
        assert_eq!(c.args, [0xffff_ffff; 6]);
        assert_eq!(c.denied, None, "personality(0xffffffff) is allowed");
        let x64 = Pending::new(CallAbi::X86_64, 135, [garbage | 0xffff_ffff; 6], 0).unwrap();
        assert_eq!(x64.name, Some("personality"));
        assert_eq!(
            x64.args[0],
            garbage | 0xffff_ffff,
            "x86_64 keeps all 64 bits"
        );
        assert!(x64.denied.is_some());
    }

    #[test]
    fn by_syscall_is_capped() {
        let mut a = SandboxAudit::new();
        for i in 0..(MAX_BY_SYSCALL + 40) {
            a.tally(&format!("call{i}"), EPERM, 1, &None, [0; 6]);
            a.tally(&format!("call{i}"), EPERM, 1, &None, [0; 6]);
        }
        assert_eq!(a.by_name.len(), MAX_BY_SYSCALL);
        assert_eq!(a.other, 80);
        assert_eq!(a.other_names.len(), 40);
        let ir = a.counts(IR_BY_SYSCALL);
        assert_eq!(
            ir["by_syscall"].as_array().map(Vec::len),
            Some(IR_BY_SYSCALL)
        );
        assert_eq!(ir["by_syscall_dropped"], 40);
        assert!(ir.to_string().len() < 16 * 1024, "{}", ir.to_string().len());
    }

    #[test]
    fn on_and_off_times_are_kept() {
        let mut a = SandboxAudit::new();
        a.set_enabled(false);
        a.set_enabled(true);
        let iv = a.intervals_json();
        assert_eq!(iv.as_array().map(Vec::len), Some(2));
        assert!(iv[0]["off_ms"].is_u64());
        assert!(iv[1]["off_ms"].is_null());
    }
}
