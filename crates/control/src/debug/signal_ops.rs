// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Signal policy, `send_signal`, and the re-queue / sigmask helpers that keep
//! signals intact across Petard's own stops.

use super::*;

/// Most events kept in each per-target evidence list on the IR process node
/// (`forced_returns`, `signal_events`): the oldest goes first (#618).
const MAX_PROCESS_EVENTS: usize = 64;

/// Append `event` to a per-target evidence list, dropping the oldest past
/// `MAX_PROCESS_EVENTS`.
pub(super) fn push_process_event(list: &mut Vec<Value>, event: Value) {
    if list.len() >= MAX_PROCESS_EVENTS {
        list.drain(..=list.len() - MAX_PROCESS_EVENTS);
    }
    list.push(event);
}

impl DebugSession {
    /// `continue` / `step` / `detach` with `signal`: before the resume, drop the current
    /// thread's pending signal or replace it with `SI_USER` `new` from Petard's pid, or
    /// (`"deliver"`) deliver one the signal policy withholds (`pass: false`): an explicit
    /// action wins over the policy. Applies to any signal stop except a SIGTRAP of the
    /// debugger's own (a SIGTRAP the program sent is pending like any signal, #489), and
    /// to a SIGSTOP stop someone else sent, which `detach` keeps (#614): suppressed, the
    /// process is not left stopped. A dropped or replaced fatal signal is recorded on the
    /// IR process node. Returns what was done, for `undo_signal_action` should the
    /// resume fail.
    pub fn apply_signal_action(&mut self, action: SignalAction) -> Result<Option<AppliedSignal>> {
        let replacement = match action {
            SignalAction::Policy => return Ok(None),
            SignalAction::Deliver => None,
            SignalAction::Suppress => None,
            SignalAction::Replace(new) => Some(new),
        };
        self.require_live_pid()?;
        let tid = self.active_slot()?.tasks.current;
        let task = self
            .active_slot()?
            .tasks
            .get(tid)
            .ok_or_else(|| anyhow!("unknown thread {tid}"))?;
        let withheld = task.deliver.is_none() && task.withheld.is_some();
        if action == SignalAction::Deliver && !withheld {
            // Delivered anyway, as without `signal`.
            return Ok(None);
        }
        let foreign_stop = task
            .foreign_stop(self.active_slot()?.tasks.petard_pid)
            .then_some(task.siginfo)
            .flatten();
        let Some(pending) = task
            .deliver
            .or(task.withheld)
            .or(foreign_stop.map(|_| Signal::SIGSTOP))
        else {
            bail!(
                "thread {tid} has no pending signal: `signal` applies to the signal stop \
                 just reported on the current thread (not a SIGTRAP of the debugger's own, \
                 which is never delivered)"
            );
        };
        let si = task.siginfo_for(pending);
        let (fault_pc, resumes) = (task.signal_pc, task.resumes);
        if action == SignalAction::Deliver {
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                t.withheld = None;
                t.deliver = Some(pending);
            }
            let event = serde_json::json!({
                "kind": "signal_delivered",
                "tid": tid,
                "signo": pending.as_i32(),
                "signal": pending.as_str(),
                "code": si.map(|si| si.code()),
                "code_name": si.and_then(|si| siginfo::code_name(si.signo(), si.code())),
                "policy_pass": false,
            });
            return Ok(Some(AppliedSignal {
                pid: self.require_live_pid()?.as_raw(),
                tid,
                pending,
                withheld,
                original: None,
                foreign_stop: None,
                resumes,
                recorded: false,
                event,
            }));
        }
        let tp = Pid::from_raw(tid);
        if let Some(new) = replacement {
            // SAFETY: getuid cannot fail.
            let uid = unsafe { libc::getuid() };
            let info = SigInfo::sent_by(new.as_i32(), std::process::id() as i32, uid);
            // The restart signal must match si_signo (ptrace(2)). Outside a
            // signal-delivery-stop this fails, and the kernel builds the same SI_USER
            // siginfo from the tracer itself.
            if let Err(e) = ptrace::setsiginfo(tp, &info.raw()) {
                tracing::debug!(tid, %e, "PTRACE_SETSIGINFO for a replacement signal");
            }
        }
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.deliver = replacement;
            t.deliver_siginfo = None;
            t.withheld = None;
            if foreign_stop.is_some() {
                // No longer the stop `detach` keeps.
                t.siginfo = None;
            }
        }
        let pc = get_user_regs(tp)
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let mut event = serde_json::json!({
            "kind": if replacement.is_some() { "signal_replaced" } else { "signal_suppressed" },
            "tid": tid,
            "signo": pending.as_i32(),
            "signal": pending.as_str(),
            "code": si.map(|si| si.code()),
            "code_name": si.and_then(|si| siginfo::code_name(si.signo(), si.code())),
            "addr": si.and_then(|si| si.addr()),
            "fault_pc": fault_pc,
            "pc": pc,
        });
        if let Some(new) = replacement {
            event["replacement"] = serde_json::json!(new.as_str());
        }
        // Recorded before the resume: a target that exits on it loses its slot.
        let recorded = siginfo::is_fatal_fault(pending.as_i32());
        if recorded {
            push_process_event(&mut self.active_slot_mut()?.signal_events, event.clone());
            self.sync_ir_process("stopped");
        }
        Ok(Some(AppliedSignal {
            pid: self.require_live_pid()?.as_raw(),
            tid,
            pending,
            withheld,
            original: si.filter(|_| replacement.is_some()),
            foreign_stop,
            resumes,
            recorded,
            event,
        }))
    }

    /// After the resume `applied` prepared returned an error: if it failed before that
    /// thread was resumed, its signal is pending again (with its original siginfo) and
    /// the IR event is withdrawn, as if `signal` had not been passed.
    pub fn undo_signal_action(&mut self, applied: AppliedSignal) {
        let Some(slot) = self.targets.get_mut(&applied.pid) else {
            return;
        };
        let Some(task) = slot
            .tasks
            .get_mut(applied.tid)
            .filter(|t| t.resumes == applied.resumes && t.stopped)
        else {
            return;
        };
        if applied.foreign_stop.is_some() {
            task.deliver = None;
            task.withheld = None;
            task.siginfo = applied.foreign_stop;
        } else if applied.withheld {
            task.deliver = None;
            task.withheld = Some(applied.pending);
        } else {
            task.deliver = Some(applied.pending);
        }
        if let Some(original) = applied.original {
            let _ = ptrace::setsiginfo(Pid::from_raw(applied.tid), &original.raw());
        }
        if applied.recorded {
            slot.signal_events.pop();
            self.ir_set_process(applied.pid, "stopped", "sync_process");
        }
    }

    /// `signal_policy` (#489): read the active target's stop/pass table, or change
    /// `stop` and/or `pass` for `sigs` (all or nothing). A change is appended to
    /// `signal_events` and the table's differences from the defaults are kept as
    /// `signal_policy` on the IR process node. Returns the full table.
    pub fn signal_policy(
        &mut self,
        sigs: &[Signal],
        stop: Option<bool>,
        pass: Option<bool>,
    ) -> Result<Value> {
        let pid = self.require_live_pid()?.as_raw();
        let read_only = sigs.is_empty() && stop.is_none() && pass.is_none();
        let mut changed = Vec::new();
        if !read_only {
            if sigs.is_empty() {
                bail!("signals is required to change stop or pass (no arguments reads the table)");
            }
            let slot = self.active_slot_mut()?;
            for (sig, d) in slot.signal_policy.set(sigs, stop, pass)? {
                changed.push(serde_json::json!({
                    "signal": sig.as_str(),
                    "signo": sig.as_i32(),
                    "stop": d.stop,
                    "pass": d.pass,
                }));
            }
            let mut event = serde_json::json!({
                "kind": "signal_policy",
                "signals": sigs.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            });
            if let Some(stop) = stop {
                event["stop"] = serde_json::json!(stop);
            }
            if let Some(pass) = pass {
                event["pass"] = serde_json::json!(pass);
            }
            push_process_event(&mut slot.signal_events, event);
            self.sync_ir_process("stopped");
        }
        let slot = self.active_slot()?;
        let mut out = serde_json::json!({
            "ok": true,
            "pid": pid,
            "changes": slot.signal_policy.changes(),
            "table": slot.signal_policy.table(),
        });
        if !read_only {
            out["changed"] = Value::Array(changed);
        }
        Ok(out)
    }

    /// `send_signal` (#489): queue `sig` for the stopped target, from Petard's pid: to
    /// thread `tid` (`tgkill`), else to the process (`kill`, any thread not blocking it
    /// takes it). With `value` it is queued with `SI_QUEUE` and that `si_value`
    /// (`rt_tgsigqueueinfo` / `rt_sigqueueinfo`). Nothing runs: the next `continue`
    /// sees it, as the signal policy says (a `stop` signal is reported first). SIGSTOP
    /// is refused (it would confuse the interrupt gate's stale-SIGSTOP accounting), and
    /// so is SIGKILL (it ends the target at once, with no stop to report: that is
    /// `reset`). Recorded in `signal_events` on the IR process node.
    pub fn send_signal(
        &mut self,
        sig: Signal,
        tid: Option<i32>,
        value: Option<u64>,
    ) -> Result<Value> {
        match sig {
            Signal::SIGSTOP => bail!(
                "SIGSTOP is refused: it is Petard's own stop signal (use stop to interrupt a \
                 running target)"
            ),
            Signal::SIGKILL => bail!(
                "SIGKILL is refused: it ends the target at once, with no stop to report or \
                 continue to deliver it. Use reset to kill the target and clear the session"
            ),
            _ => {}
        }
        let pid = self.require_live_pid()?.as_raw();
        self.refuse_at_exit_stop("send_signal", false)?;
        let slot = self.active_slot()?;
        if slot.timeout_stop_unanswered || !slot.tasks.all_stopped() {
            bail!(
                "the target is still running (a continue timed out before it stopped): collect \
                 the stop with stop or continue {{timeout_ms}} first"
            );
        }
        if let Some(t) = tid {
            match slot.tasks.get(t) {
                None => bail!(
                    "thread {t} is not a thread of target {pid}: pass a tid from list_threads"
                ),
                Some(task) if task.exit_seen => {
                    bail!("thread {t} is exiting and can take no signal")
                }
                Some(_) => {}
            }
        }
        let policy = slot.signal_policy.get(sig);
        let me = std::process::id() as i32;
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let signo = sig.as_i32();
        let info = value.map(|v| SigInfo::queued(signo, me, uid, v).raw());
        // SAFETY: plain integers, and `info` outlives the call.
        let rc = unsafe {
            match (tid, &info) {
                (Some(t), None) => libc::syscall(libc::SYS_tgkill, pid, t, signo),
                (None, None) => libc::kill(pid, signo) as libc::c_long,
                (Some(t), Some(info)) => libc::syscall(
                    libc::SYS_rt_tgsigqueueinfo,
                    pid,
                    t,
                    signo,
                    info as *const libc::siginfo_t,
                ),
                (None, Some(info)) => libc::syscall(
                    libc::SYS_rt_sigqueueinfo,
                    pid,
                    signo,
                    info as *const libc::siginfo_t,
                ),
            }
        };
        if rc != 0 {
            let e = Errno::last();
            bail!("sending {} to {}: {e}", sig.as_str(), tid.unwrap_or(pid));
        }
        if sig == Signal::SIGCONT {
            // Generating SIGCONT discards every pending stop signal, our own SIGSTOPs
            // among them: no task, and not the interrupt gate's stale count, waits for
            // one that will never come.
            self.gate.sigstops_discarded(pid);
            let slot = self.active_slot_mut()?;
            for t in slot.tasks.tids() {
                if let Some(task) = slot.tasks.get_mut(t) {
                    if task.sigstop_pending && !sigstop_pending(t) {
                        task.sigstop_pending = false;
                    }
                }
            }
        }
        let code_name = match (tid, value) {
            (_, Some(_)) => "SI_QUEUE",
            (Some(_), None) => "SI_TKILL",
            (None, None) => "SI_USER",
        };
        let blocked = match tid {
            Some(t) => signal_blocked(t, signo),
            None => {
                let tasks = &self.active_slot()?.tasks;
                tasks
                    .tids()
                    .into_iter()
                    .filter(|t| tasks.get(*t).is_some_and(|x| !x.exit_seen))
                    .all(|t| signal_blocked(t, signo))
            }
        };
        let (status, next) = match (policy.stop, policy.pass) {
            _ if blocked => (
                "queued; blocked by the target's signal mask",
                "it stays pending until the target unblocks it (sigprocmask), then a continue \
                 sees it",
            ),
            (true, true) => (
                "queued; delivered on next continue",
                "the next continue stops with kind=signal (siginfo.sender_pid = Petard's pid); \
                 continue again to deliver it to the target, or continue {signal: \"suppress\"} \
                 to drop it",
            ),
            (false, true) => (
                "queued; delivered on next continue",
                "signal_policy stop=false: the next continue delivers it without a stop",
            ),
            (true, false) => (
                "queued; dropped on next continue (signal_policy pass=false)",
                "the next continue stops with kind=signal; the resume after drops it unless \
                 continue {signal: \"deliver\"}",
            ),
            (false, false) => (
                "queued; dropped on next continue (signal_policy pass=false)",
                "signal_policy stop=false pass=false: the target never sees it",
            ),
        };
        let mut event = serde_json::json!({
            "kind": "signal_sent",
            "signal": sig.as_str(),
            "signo": signo,
            "tid": tid,
            "code_name": code_name,
            "sender_pid": me,
        });
        if let Some(v) = value {
            event["value"] = serde_json::json!(v);
        }
        push_process_event(&mut self.active_slot_mut()?.signal_events, event);
        self.sync_ir_process("stopped");
        Ok(serde_json::json!({
            "ok": true,
            "queued": true,
            "status": status,
            "next": next,
            "pid": pid,
            "signal": sig.as_str(),
            "signo": signo,
            "tid": tid,
            "directed": if tid.is_some() { "thread" } else { "process" },
            "code_name": code_name,
            "sender_pid": me,
            "value": value,
            "blocked": blocked,
            "policy": { "stop": policy.stop, "pass": policy.pass },
        }))
    }
}

/// Queue `sig` to thread `tid` of `tgid` again (`tgkill`): a signal it already took
/// that cannot ride on its next resume, which injects only one (#617). The thread
/// dequeues it once resumed, and `continue` treats it as the signal policy says. Its
/// siginfo is now Petard's `SI_TKILL` (the kernel refuses a positive `si_code` such as
/// `CLD_*` from another process). It stays on this thread even if it was sent to the
/// process (#618): a displaced signal's siginfo is not kept, so its direction is not
/// known, and moving a thread-directed one (SIGPIPE, `tgkill`) to another thread would
/// be worse than the rare loss of one the thread blocks and then exits with. Both
/// limits are in docs/tools.md.
pub(super) fn requeue_signal(tgid: i32, tid: i32, sig: Signal) {
    // SAFETY: tgkill takes plain integers.
    let rc = unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, sig.as_i32()) };
    if rc != 0 {
        tracing::warn!(?sig, tid, "could not queue a displaced signal again");
    }
}

/// `requeue_signal` keeping what siginfo `si` says (#622): its sender's pid and uid and
/// its value, so the stop it makes reads as the first one did (a user's SIGSTOP stays
/// foreign, a sent SIGTRAP stays the program's). `kill`'s `SI_USER` and `tgkill`'s
/// `SI_TKILL` cannot be forged for another process, so those go as `SI_QUEUE` from the
/// same sender; other user codes (`SI_QUEUE`, `SI_TIMER`, `SI_MESGQ`) go as they were. A
/// kernel's own code (`SI_KERNEL`, `CLD_*`) cannot be sent at all: `requeue_signal`.
pub(super) fn requeue_signal_with(tgid: i32, tid: i32, sig: Signal, si: Option<SigInfo>) {
    let Some(mut raw) = si
        .filter(|si| si.signo() == sig.as_i32())
        .map(|si| si.raw())
    else {
        return requeue_signal(tgid, tid, sig);
    };
    match raw.si_code {
        libc::SI_USER | libc::SI_TKILL => raw.si_code = libc::SI_QUEUE,
        code if code < 0 => {}
        _ => return requeue_signal(tgid, tid, sig),
    }
    // SAFETY: plain integers and a valid siginfo_t that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_tgsigqueueinfo,
            tgid,
            tid,
            sig.as_i32(),
            &raw as *const libc::siginfo_t,
        )
    };
    if rc != 0 {
        tracing::warn!(?sig, tid, "could not queue a signal again with its siginfo");
        requeue_signal(tgid, tid, sig);
    }
}

/// The signal stop thread `tid` holds, if it is the target's signal (a SIGSTOP held is
/// always someone else's), queued to the thread again with its siginfo and dropped from
/// `held` (#622): the thread is about to move to a stop a resume cannot inject from, so
/// it takes the signal from a stop of its own instead, reported as the held one would
/// have been. A held debugger trap stays.
pub(super) fn requeue_held_signal(tgid: i32, tid: i32, t: &mut threads::Task) {
    let Some(WaitStatus::Stopped(_, sig)) = t.held else {
        return;
    };
    if sig != Signal::SIGSTOP && threads::deliverable(sig, t.held_siginfo).is_none() {
        return;
    }
    requeue_signal_with(tgid, tid, sig, t.held_siginfo);
    t.held = None;
    t.held_siginfo = None;
}

/// `PTRACE_GETSIGMASK` / `PTRACE_SETSIGMASK` (Linux 3.11): the blocked mask of a
/// stopped tracee, bit `n - 1` for signal `n`.
const PTRACE_GETSIGMASK: libc::c_uint = 0x420a;

const PTRACE_SETSIGMASK: libc::c_uint = 0x420b;

pub(super) fn sigmask_of(tid: i32) -> Result<u64> {
    let mut mask = 0u64;
    // SAFETY: the kernel writes the 8-byte sigset into `mask`.
    let rc = unsafe {
        libc::ptrace(
            PTRACE_GETSIGMASK,
            tid,
            std::mem::size_of::<u64>() as *mut libc::c_void,
            &mut mask as *mut u64,
        )
    };
    if rc == -1 {
        bail!("PTRACE_GETSIGMASK: {}", Errno::last());
    }
    Ok(mask)
}

pub(super) fn set_sigmask(tid: i32, mask: u64) -> Result<()> {
    // SAFETY: the kernel reads the 8-byte sigset from `mask`.
    let rc = unsafe {
        libc::ptrace(
            PTRACE_SETSIGMASK,
            tid,
            std::mem::size_of::<u64>() as *mut libc::c_void,
            &mask as *const u64,
        )
    };
    if rc == -1 {
        bail!("PTRACE_SETSIGMASK: {}", Errno::last());
    }
    Ok(())
}

/// The signals a step-off retry blocks (#622): every one but those the stepped
/// instruction raises itself (its fault, its trap, SIGSYS), which a block would turn
/// into a reset of the handler, and SIGKILL and SIGSTOP, which cannot be blocked.
pub(super) fn step_off_block_mask() -> u64 {
    let raised = [
        Signal::SIGKILL,
        Signal::SIGSTOP,
        Signal::SIGTRAP,
        Signal::SIGSEGV,
        Signal::SIGBUS,
        Signal::SIGILL,
        Signal::SIGFPE,
        Signal::SIGSYS,
    ];
    raised
        .iter()
        .fold(u64::MAX, |mask, &sig| mask & !sig.mask_bit())
}

/// What a step-off blocks up to a system call instruction's syscall-entry stop (#631):
/// `step_off_block_mask` and SIGTRAP and SIGSYS too. Before entry, the instruction
/// raises neither (no single-step trap; seccomp's SIGSYS comes after the entry stop,
/// under the thread's own mask again), so only a fault, SIGKILL and SIGSTOP get through.
pub(super) fn syscall_step_block_mask() -> u64 {
    step_off_block_mask() | Signal::SIGTRAP.mask_bit() | Signal::SIGSYS.mask_bit()
}

/// Before `tid` resumes or is detached with `sig`, whose stop had siginfo `si`: a
/// thread no longer in that signal's delivery-stop (a step-off stepped on past it and
/// held the stop, #489) is in the step's SIGTRAP stop, and the kernel would hand the
/// target a made-up SI_USER siginfo from the tracer thread. Put back the one the
/// signal was sent with (sender, code, value). In the signal's own stop, or one a
/// replacement already set, nothing changes.
pub(super) fn restore_siginfo(tid: i32, sig: Signal, si: Option<SigInfo>) {
    let Some(si) = si.filter(|si| si.signo() == sig.as_i32()) else {
        return;
    };
    let tp = Pid::from_raw(tid);
    if ptrace::getsiginfo(tp).is_ok_and(|now| now.si_signo != sig.as_i32()) {
        if let Err(e) = ptrace::setsiginfo(tp, &si.raw()) {
            tracing::debug!(tid, %e, "PTRACE_SETSIGINFO for a held signal");
        }
    }
}

/// The program's own SIGTRAP that a debugger trap of `tid` (whose stop has siginfo `si`)
/// merged into (#657), if it did. With SIGTRAP blocked and pending, an `int3`, a
/// hardware breakpoint, a watchpoint or a single-step trap is forced onto the thread
/// (`force_sig`): the kernel unblocks SIGTRAP, resets its handler to SIG_DFL and, the
/// signal being pending already, drops the trap's own siginfo. The stop then reads as
/// the program's sent SIGTRAP, with SIGTRAP unblocked and at SIG_DFL. Only a stop of a
/// `PTRACE_CONT` (not a step's) at `stop_pc`; where it is (an `int3` site of ours one
/// byte before, a debug-register hit) is the caller's to check. A sent SIGTRAP taken
/// at once on that resume, before any instruction ran, stops at the resume's RIP with
/// SIGTRAP unblocked then: that one is the program's, even where an `int3` of ours
/// precedes RIP (a 1-byte instruction just stepped off).
pub(super) fn merged_program_trap(
    task: &threads::Task,
    tid: i32,
    si: Option<SigInfo>,
    stop_pc: Option<u64>,
) -> Option<SigInfo> {
    let blocked_at_cont = task.sigtrap_blocked_at_cont?;
    if !siginfo::is_sent_trap(si) || !(blocked_at_cont || stop_pc != task.resume_pc) {
        return None;
    }
    si.filter(|_| sigtrap_reset_by_kernel(tid))
}

/// SIGTRAP is unblocked, not ignored and has no handler on `tid` (`SigBlk`, `SigIgn`,
/// `SigCgt` in /proc): as `force_sig` leaves it after a trap met it blocked.
fn sigtrap_reset_by_kernel(tid: i32) -> bool {
    let bit = Signal::SIGTRAP.mask_bit();
    let status = fs::read_to_string(format!("/proc/{tid}/status")).unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| u64::from_str_radix(l.strip_prefix(name)?.trim(), 16).ok())
    };
    ["SigBlk:", "SigIgn:", "SigCgt:"]
        .into_iter()
        .all(|name| field(name).is_some_and(|m| m & bit == 0))
}

/// Before `PTRACE_CONT` or detach of `tid`: the program's SIGTRAP that a debugger trap
/// merged into (`Task::program_trap`, #657) goes back to the thread, blocked and
/// pending, as the program left it (the merge unblocked it). Its siginfo is kept, as
/// `SI_QUEUE` when it was `SI_USER` or `SI_TKILL` (`requeue_signal_with`). Returns
/// whether SIGTRAP is blocked for the resume (`Task::sigtrap_blocked_at_cont`).
pub(super) fn requeue_program_trap(tgid: i32, tid: i32, trap: Option<SigInfo>) -> bool {
    let bit = Signal::SIGTRAP.mask_bit();
    let mask = sigmask_of(tid).ok();
    let Some(si) = trap else {
        return mask.is_some_and(|m| m & bit != 0);
    };
    let blocked = match mask {
        Some(m) if m & bit != 0 => true,
        Some(m) => set_sigmask(tid, m | bit).is_ok(),
        None => false,
    };
    if !blocked {
        tracing::warn!(tid, "the program's SIGTRAP is queued again unblocked");
    }
    requeue_signal_with(tgid, tid, Signal::SIGTRAP, Some(si));
    blocked
}

/// `signo` is in `tid`'s blocked mask (`SigBlk` in /proc): sent to it, it stays pending.
pub(super) fn signal_blocked(tid: i32, signo: i32) -> bool {
    let bit = 1u64 << (signo - 1);
    fs::read_to_string(format!("/proc/{tid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| u64::from_str_radix(l.strip_prefix("SigBlk:")?.trim(), 16).ok())
        .is_some_and(|mask| mask & bit != 0)
}
