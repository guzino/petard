// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Syscalls the container's seccomp profile denied to the target (#492), as evidence.
//!
//! With the audit on (`launch {audit_sandbox: true}`, or `sandbox_audit {enabled: true}`
//! on a live target), every thread is resumed with PTRACE_SYSCALL. At each
//! syscall-entry stop the call is checked against the embedded profile
//! (`crate::sandbox_profile`): the kernel runs ptrace before seccomp at entry, so the
//! stop comes for a call seccomp then refuses. A denied call is recorded
//! (`{name, nr, args, tid, pc, pc_location}`) and the thread resumed at once, without a
//! stop or an agent round; at its exit stop the errno the program saw is checked
//! against the profile's. Allowed calls cost the two stops and nothing else.
//!
//! The records are evidence only. Nothing in MCP clears or writes them: turning the
//! audit off keeps them, `record_trace` refuses their key prefix, and they reach the IR
//! as a `Trace` node with Petard's own provenance (`sandbox_denials:...`), linked
//! from the process and frozen with every revision's IR.

use super::*;
use std::collections::{BTreeMap, VecDeque};

/// Denials kept one by one (`sandbox_denials` records); counts per syscall are kept for
/// all of them.
const MAX_RECORDS: usize = 1024;

/// IR trace keys the audit owns: nothing else may write them (`IrGraph::record_trace`).
const TRACE_KEY_PREFIX: &str = crate::ir::SANDBOX_DENIALS_KEY_PREFIX;

#[derive(Debug, Clone, Default)]
struct Tally {
    count: u64,
    errno: i64,
    /// Exit stops whose result was the profile's errno.
    confirmed: u64,
    first_at_ms: u64,
    first_pc_location: Option<String>,
    last_args: [u64; 6],
}

/// One target's audit: on or off, and every denial since it was first turned on.
#[derive(Debug, Clone)]
pub(super) struct SandboxAudit {
    pub(super) enabled: bool,
    /// When it was first turned on (part of the IR trace key).
    enabled_at_ms: u64,
    total: u64,
    by_name: BTreeMap<String, Tally>,
    records: VecDeque<Value>,
    records_dropped: u64,
    since_last_stop: u64,
    /// Denied calls whose exit stop is still to come: (name, errno expected).
    pending: HashMap<i32, (String, i64)>,
    /// Denials not yet written to the IR.
    ir_stale: bool,
}

impl SandboxAudit {
    fn new() -> Self {
        Self {
            enabled: true,
            enabled_at_ms: crate::ir::now_ms(),
            total: 0,
            by_name: BTreeMap::new(),
            records: VecDeque::new(),
            records_dropped: 0,
            since_last_stop: 0,
            pending: HashMap::new(),
            ir_stale: false,
        }
    }

    /// `[{name, count, errno, errno_name, confirmed, first_at_ms, first_pc_location,
    /// last_args}]`, most denied first.
    fn by_syscall(&self) -> Vec<Value> {
        let mut rows: Vec<(&String, &Tally)> = self.by_name.iter().collect();
        rows.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.cmp(b.0)));
        rows.into_iter()
            .map(|(name, t)| {
                serde_json::json!({
                    "name": name,
                    "count": t.count,
                    "errno": t.errno,
                    "errno_name": errno_name(t.errno),
                    "confirmed": t.confirmed,
                    "first_at_ms": t.first_at_ms,
                    "first_pc_location": t.first_pc_location,
                    "last_args": t.last_args.iter().map(|a| format!("0x{a:x}")).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    fn summary(&self) -> String {
        let top: Vec<String> = self
            .by_syscall()
            .iter()
            .take(5)
            .map(|r| format!("{} x{}", text_of(&r["name"]), r["count"]))
            .collect();
        format!(
            "{} syscall(s) denied by the container's seccomp profile: {}",
            self.total,
            top.join(", ")
        )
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

/// PTRACE_GET_SYSCALL_INFO at a syscall stop: (op, abi, ip, nr, args) at an entry,
/// (op, abi, ip, rval) at an exit (`nr` then holds the return value).
struct SyscallInfo {
    op: u8,
    abi: crate::syscalls::Abi,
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
    let arch = u32::from_ne_bytes([info[4], info[5], info[6], info[7]]);
    Some(SyscallInfo {
        op: info[0],
        abi: if arch == 0x4000_0003 {
            crate::syscalls::Abi::I386
        } else {
            crate::syscalls::Abi::X86_64
        },
        ip: word(8),
        nr_or_rval: word(24),
        args: std::array::from_fn(|i| word(32 + 8 * i)),
    })
}

impl DebugSession {
    /// The audit is on for the active target: its threads resume with PTRACE_SYSCALL.
    pub(super) fn sandbox_audit_on(&self) -> bool {
        self.active_slot()
            .ok()
            .and_then(|s| s.sandbox_audit.as_ref())
            .is_some_and(|a| a.enabled)
    }

    /// At thread `tid`'s syscall stop: record a call the profile denies (entry), and
    /// check the errno it returned (exit). Nothing else is done; the caller resumes.
    pub(super) fn audit_syscall_stop(&mut self, tid: i32) {
        if !self.sandbox_audit_on() {
            return;
        }
        let Some(info) = syscall_info(tid) else {
            return;
        };
        if info.op == threads_info::SYSCALL_INFO_EXIT {
            if let Some(audit) = self
                .active_slot_mut()
                .ok()
                .and_then(|s| s.sandbox_audit.as_mut())
            {
                if let Some((name, errno)) = audit.pending.remove(&tid) {
                    if info.nr_or_rval as i64 == -errno {
                        if let Some(t) = audit.by_name.get_mut(&name) {
                            t.confirmed += 1;
                        }
                    }
                }
            }
            return;
        }
        if info.op != threads_info::SYSCALL_INFO_ENTRY {
            return;
        }
        let Ok(profile) = crate::sandbox_profile::container() else {
            return;
        };
        let nr = info.nr_or_rval;
        let name = info
            .abi
            .name(nr)
            .map_or_else(|| format!("syscall_{nr}"), str::to_string);
        if profile.allows(&name, &info.args) {
            return;
        }
        let errno = profile.denial_errno(&name);
        let pc_location = self.resolver().ok().and_then(|r| r.label(info.ip));
        let now = crate::ir::now_ms();
        let Some(audit) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.sandbox_audit.as_mut())
        else {
            return;
        };
        audit.total += 1;
        audit.since_last_stop += 1;
        audit.ir_stale = true;
        audit.pending.insert(tid, (name.clone(), errno));
        let t = audit.by_name.entry(name.clone()).or_insert_with(|| Tally {
            errno,
            first_at_ms: now,
            first_pc_location: pc_location.clone(),
            ..Default::default()
        });
        t.count += 1;
        t.last_args = info.args;
        if audit.records.len() >= MAX_RECORDS {
            audit.records.pop_front();
            audit.records_dropped += 1;
        }
        audit.records.push_back(serde_json::json!({
            "at_ms": now,
            "name": name,
            "nr": nr,
            "abi": info.abi.as_str(),
            "args": info.args.iter().map(|a| format!("0x{a:x}")).collect::<Vec<_>>(),
            "tid": tid,
            "pc": format!("0x{:x}", info.ip),
            "pc_location": pc_location,
            "errno": errno,
            "errno_name": errno_name(errno),
        }));
    }

    /// At a stop of `pid`: the denials since the last stop (None when none), and the IR
    /// trace brought up to date.
    pub(super) fn take_sandbox_denials(&mut self, pid: i32) -> Option<u64> {
        let audit = self.targets.get_mut(&pid)?.sandbox_audit.as_mut()?;
        let n = std::mem::take(&mut audit.since_last_stop);
        if std::mem::take(&mut audit.ir_stale) {
            let key = format!("{TRACE_KEY_PREFIX}:pid{pid}:{}", audit.enabled_at_ms);
            let summary = audit.summary();
            let props = serde_json::json!({
                "source": "container",
                "profile_hash": crate::sandbox_profile::container().ok().map(|p| p.hash().to_string()),
                "total": audit.total,
                "by_syscall": audit.by_syscall(),
                "records_dropped": audit.records_dropped,
            });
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
            (Some(on), Some(a)) => a.enabled = on,
            (Some(false), None) | (None, _) => {}
        }
        let audit = slot.sandbox_audit.as_ref();
        Ok(serde_json::json!({
            "pid": pid,
            "enabled": audit.is_some_and(|a| a.enabled),
            "total": audit.map_or(0, |a| a.total),
            "source": "container",
            "profile": "seccomp/ptrace.json (embedded at build time)",
            "profile_hash": profile.hash(),
            "seccomp_filters": seccomp_filters(),
            "note": "while on, every thread stops at each syscall's entry and exit (PTRACE_SYSCALL): \
                     slower for syscall-heavy targets. A call the profile denies is recorded and \
                     the thread resumed at once; the program still sees the profile's errno. \
                     Off keeps the records (sandbox_denials).",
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
        let mut out = serde_json::json!({
            "pid": pid,
            "enabled": audit.enabled,
            "enabled_at_ms": audit.enabled_at_ms,
            "total": audit.total,
            "by_syscall": audit.by_syscall(),
            "source": "container",
            "profile_hash": profile_hash,
            "records_dropped": audit.records_dropped,
        });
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
