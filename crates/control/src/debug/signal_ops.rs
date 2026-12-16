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
        // A reported SIGSTOP someone else sent is the stop `signal` acts on, not a
        // pass-through signal a step-off left in `deliver` for the resume (#665): that one
        // keeps its siginfo and is delivered as it would have been.
        let foreign_stop = (task.withheld.is_none()
            && threads::is_foreign_sigstop(task.siginfo, self.active_slot()?.tasks.petard_pid))
        .then_some(task.siginfo)
        .flatten();
        let pass_through = task
            .deliver
            .filter(|_| foreign_stop.is_some())
            .map(|sig| (sig, task.siginfo_for(sig)));
        let Some(pending) = foreign_stop
            .map(|_| Signal::SIGSTOP)
            .or(task.deliver)
            .or(task.withheld)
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
        let pc = get_user_regs(tp)
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let tgid = self.active_slot()?.pid.as_raw();
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            if foreign_stop.is_some() {
                // No longer the stop `detach` keeps.
                t.siginfo = None;
                if let Some(new) = replacement {
                    // One resume injects one signal: the pass-through one waits in the
                    // thread's queue instead.
                    if let Some((sig, si)) = pass_through {
                        requeue_signal_with(tgid, tid, sig, si);
                    }
                    t.deliver = Some(new);
                    t.deliver_siginfo = None;
                }
            } else {
                t.deliver = replacement;
                t.deliver_siginfo = None;
                t.withheld = None;
            }
            // An ambiguous stop resolved as the note says (RIP back on the site, the
            // signal suppressed) was the hit: it had merged into the program's blocked,
            // pending SIGTRAP and the kernel reset SIGTRAP. SIGTRAP is blocked again before
            // the site's `int3` traps, and the program's SIGTRAP is owed back (#665).
            let resolved_as_hit = t
                .ambiguous_trap
                .filter(|&(site, _)| replacement.is_none() && pc == Some(site));
            if resolved_as_hit.is_some() {
                t.owed_program_trap = resolved_as_hit;
                t.reblock_sigtrap = true;
            }
        }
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
            // A replacement took `deliver` (its pass-through signal was queued to the
            // thread again); a suppression left it alone.
            if applied.original.is_some() {
                task.deliver = None;
            }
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
        // A task in another thread group is named with its own tgid (#810).
        let tgid = tid.map_or(pid, |t| super::attach_stop::tgid_for(pid, t));
        // SAFETY: plain integers, and `info` outlives the call.
        let rc = unsafe {
            match (tid, &info) {
                (Some(t), None) => libc::syscall(libc::SYS_tgkill, tgid, t, signo),
                (None, None) => libc::kill(pid, signo) as libc::c_long,
                (Some(t), Some(info)) => libc::syscall(
                    libc::SYS_rt_tgsigqueueinfo,
                    tgid,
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
    // A task in another thread group is named with its own tgid (#810).
    let tgid = super::attach_stop::tgid_for(tgid, tid);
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
    let tgid = super::attach_stop::tgid_for(tgid, tid);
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
/// replacement already set, nothing changes. A program's SIGTRAP delivered from the
/// step's own SIGTRAP stop gets its siginfo back too: that stop's is the step's trap
/// (`TRAP_TRACE`), which the program's handler must never see (#657).
pub(super) fn restore_siginfo(tid: i32, sig: Signal, si: Option<SigInfo>) {
    let Some(si) = si.filter(|si| si.signo() == sig.as_i32()) else {
        return;
    };
    let tp = Pid::from_raw(tid);
    let stale = |now: libc::siginfo_t| {
        now.si_signo != sig.as_i32()
            || sig == Signal::SIGTRAP && !siginfo::is_sent_trap(Some(SigInfo::from(now)))
    };
    if ptrace::getsiginfo(tp).is_ok_and(stale) {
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
/// `PTRACE_CONT` (not a step's) at `stop_pc`. For a debug-register hit, which DR6
/// proves; one byte past an `int3` of ours, `DebugSession::sent_trap_past_site` decides
/// whether it is a hit at all (#661).
///
/// A SIGTRAP already deliverable when `PTRACE_CONT` resumed the thread (pending and
/// unblocked, `SigtrapAtCont::Deliverable`) is taken before any instruction runs: a stop
/// at the resume's own RIP is then that signal.
pub(super) fn merged_program_trap(
    task: &threads::Task,
    tid: i32,
    si: Option<SigInfo>,
    stop_pc: Option<u64>,
) -> Option<SigInfo> {
    let at_cont = task.sigtrap_at_cont?;
    if !siginfo::is_sent_trap(si) || task.taken_at_resume(at_cont, stop_pc) {
        return None;
    }
    si.filter(|_| sigtrap_reset_by_kernel(tid))
}

/// A debugger trap of `tid`, a stop of a `PTRACE_CONT`, met the program's SIGTRAP
/// blocked (#657): `force_sig` unblocked it and reset it to SIG_DFL, and the program's
/// mask must get SIGTRAP back. Told by SIGTRAP being in that reset state now, and still
/// pending (a pending SIGTRAP left unblocked would have been taken before the trap) or
/// blocked at the resume and, as far as can be told, still blocked when the trap came
/// (`still_blocked_at_trap`). A process-directed SIGTRAP stays pending, unmerged, beside
/// an `int3`'s: the trap is reported as it is, but the next resume would take it.
pub(super) fn sigtrap_unblocked_by_trap(task: &threads::Task, tid: i32) -> bool {
    let Some(at_cont) = task.sigtrap_at_cont else {
        return false;
    };
    let status = proc_status_sigsets(tid);
    sigtrap_reset_in(&status)
        && (still_blocked_at_trap(at_cont, &status) || sigtrap_pending_in(&status))
}

/// SIGTRAP, blocked when `PTRACE_CONT` resumed the thread (`at_cont`), was still blocked
/// when a debugger trap met it, the thread's /proc `status` now showing SIGTRAP
/// unblocked and at SIG_DFL (#719). Nothing in the kernel's state tells a program's own
/// unblocking of SIGTRAP since the resume from `force_sig`'s, so:
/// - the program had a SIGTRAP handler at the resume and it is gone now: `force_sig`
///   reset it, which it does only to a SIGTRAP blocked (or ignored, never with a
///   handler) when the trap came. Still blocked.
/// - every other signal blocked at the resume is still blocked: the mask lost nothing
///   but SIGTRAP, as `force_sig` leaves it (a handler's entry only adds to it). Still
///   blocked. Signals 32 to 34 (`LIBC_RESERVED_SIGNALS`) do not count.
/// - otherwise the program restored or replaced its mask since: SIGTRAP as it is now
///   is the program's own, not the kernel's doing.
///
/// The C library's block-all around `clone` (`pthread_create`, `posix_spawn`), which
/// a new thread also starts with, would make the mask at a resume from inside it say
/// nothing of the program's: `watch_for_mask_restore` resumes such a thread to its
/// syscall stops until the C library has put the program's mask back, and that mask is
/// what `at_cont` holds. What is still open:
/// - a program that changes its mask by itself between a resume and a trap, SIGTRAP at
///   SIG_DFL or SIG_IGN (which `force_sig` resets whether blocked or not, so it proves
///   nothing) blocked through the change while its blocked set shrinks (other than by
///   signals 32 to 34), is left with SIGTRAP unblocked. One that blocks SIGTRAP after a
///   resume was always left so (#657).
/// - one that unblocks SIGTRAP and signals 32 to 34 only (glibc's 34 is SIGRTMIN), or
///   sets 32 or 33 with raw syscalls, gets SIGTRAP blocked again, as before #719.
/// - a block-all window the watch gives up on (`MASK_WATCH_STOPS` syscall stops) counts
///   as the program's mask, but for 32 to 34.
///
/// A thread resumed into a block-all while no breakpoint or watchpoint was set is not
/// watched (#734). One set later while the thread still runs (a timed-out `continue`,
/// or a thread in uninterruptible sleep that a stop left running, #628) does not leave
/// it trapping with that stale state: the stop's SIGSTOP is still pending for it, so
/// it stops before it runs on, and is resumed through `watch_for_mask_restore` with the
/// breakpoint armed.
fn still_blocked_at_trap(at_cont: threads::SigtrapAtCont, status: &str) -> bool {
    let threads::SigtrapAtCont::Blocked { mask, handled } = at_cont else {
        return false;
    };
    let ignore = Signal::SIGTRAP.mask_bit() | LIBC_RESERVED_SIGNALS;
    let now = sigset_in(status, "SigBlk:").unwrap_or(0) | ignore;
    handled || now & mask == mask
}

/// Signals 32 and 33, glibc's SIGCANCEL and SIGSETXID, two of musl's three reserved
/// ones. The block-all of either C library around `clone` has both; a program's own
/// mask never does: glibc's `sigfillset` leaves them out and `pthread_sigmask` refuses
/// them (#719).
const LIBC_INTERNAL_SIGNALS: u64 = 0b11 << 31;

/// Signals 32 to 34, which musl keeps for itself. glibc's 34 is SIGRTMIN, which its
/// `sigfillset` includes and a program may block; musl's is not a program's to block.
const LIBC_RESERVED_SIGNALS: u64 = 0b111 << 31;

/// Syscall stops a thread resumed inside the C library's block-all is watched for
/// (`watch_for_mask_restore`): `pthread_create` restores the mask in the call after
/// `clone`, a new glibc thread after a few calls of its start-up.
const MASK_WATCH_STOPS: u8 = 16;

/// `mask` is the C library's block-all around `clone`: `LIBC_INTERNAL_SIGNALS` blocked.
fn inside_block_all(mask: u64) -> bool {
    mask & LIBC_INTERNAL_SIGNALS == LIBC_INTERNAL_SIGNALS
}

/// `task`, about to resume, would be watched (`watch_for_mask_restore`) if its mask is
/// the C library's block-all: it is not dying and its watch has stops left.
pub(super) fn watch_possible(task: &threads::Task) -> bool {
    !task.exiting && !task.exit_seen && task.mask_watch != Some(0)
}

/// `task` is being resumed by `PTRACE_CONT` with SIGTRAP as `at_cont` says: true to
/// resume it with `PTRACE_SYSCALL` instead (#719). Inside the C library's block-all
/// (`LIBC_INTERNAL_SIGNALS` blocked), the mask is not the program's: the thread stops
/// at its syscalls, each stop resumed through here again, until its mask is the
/// program's once more (put back by the C library's `rt_sigprocmask`, which shows at its
/// exit stop) and `at_cont` the program's SIGTRAP state; at most `MASK_WATCH_STOPS`
/// stops, after which the block-all mask stands. At the entry stop of that
/// `rt_sigprocmask`, the mask it sets is known already: the thread is resumed by
/// `PTRACE_CONT` from there (`sigtrap_after_mask_restore`). A thread dying is not
/// watched, and neither is one resumed while the target has no breakpoint or
/// watchpoint (`traps_armed`): no trap of Petard's can come before its next stop, and
/// one set at a stop is set before every thread is resumed through here again (a
/// thread a stop left running has the stop's SIGSTOP pending, and stops for it first;
/// see `still_blocked_at_trap`). Each
/// block-all has its own stops: the clone, fork or vfork event the C library's
/// block-all is around starts the count again (`start_mask_watch`, #734).
pub(super) fn watch_for_mask_restore(
    task: &mut threads::Task,
    at_cont: threads::SigtrapAtCont,
    traps_armed: bool,
) -> bool {
    let inside = matches!(at_cont, threads::SigtrapAtCont::Blocked { mask, .. }
        if inside_block_all(mask));
    if !inside || !traps_armed || task.exiting || task.exit_seen {
        task.mask_watch = None;
        return false;
    }
    let left = task.mask_watch.get_or_insert(MASK_WATCH_STOPS);
    if *left == 0 {
        return false;
    }
    *left -= 1;
    true
}

/// `task` is in a clone, fork or vfork event stop: inside a new block-all of the C
/// library's, if any, whatever the watch of an earlier one spent (#734). A budget spent
/// in one block-all would otherwise stay spent while the thread, resumed by
/// `PTRACE_CONT`, restores its mask without a stop, and leave its next block-all
/// (another `pthread_create`) unwatched.
pub(super) fn start_mask_watch(task: &mut threads::Task) {
    task.mask_watch = None;
}

/// The program has a handler installed for `sig` (`SigCgt`): delivering it runs that
/// handler (#722).
pub(super) fn caught_by_program(tid: i32, sig: Signal) -> bool {
    sigset_in(&proc_status_sigsets(tid), "SigCgt:").is_some_and(|m| m & sig.mask_bit() != 0)
}

/// `/proc/<tid>/status`, for its signal sets.
fn proc_status_sigsets(tid: i32) -> String {
    fs::read_to_string(format!("/proc/{tid}/status")).unwrap_or_default()
}

/// The signal set `name` (`SigBlk:`, `ShdPnd:`, ...) of a /proc status text.
fn sigset_in(status: &str, name: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| u64::from_str_radix(l.strip_prefix(name)?.trim(), 16).ok())
}

/// SIGTRAP is unblocked, not ignored and has no handler (`SigBlk`, `SigIgn`, `SigCgt`):
/// as `force_sig` leaves it after a trap met it blocked.
fn sigtrap_reset_in(status: &str) -> bool {
    let bit = Signal::SIGTRAP.mask_bit();
    ["SigBlk:", "SigIgn:", "SigCgt:"]
        .into_iter()
        .all(|name| sigset_in(status, name).is_some_and(|m| m & bit == 0))
}

/// SIGTRAP is pending on the thread or its process (`SigPnd`, `ShdPnd`).
fn sigtrap_pending_in(status: &str) -> bool {
    let bit = Signal::SIGTRAP.mask_bit();
    ["SigPnd:", "ShdPnd:"]
        .into_iter()
        .any(|name| sigset_in(status, name).is_some_and(|m| m & bit != 0))
}

/// Put SIGTRAP back into `tid`'s blocked mask (#657).
pub(super) fn block_sigtrap(tid: i32) {
    let bit = Signal::SIGTRAP.mask_bit();
    let blocked = match sigmask_of(tid) {
        Ok(m) => m & bit != 0 || set_sigmask(tid, m | bit).is_ok(),
        Err(_) => false,
    };
    if !blocked {
        tracing::warn!(tid, "SIGTRAP could not be blocked again");
    }
}

/// Delivering `sig` to `tid` changes nothing: the program ignores it (`SigIgn`), or has
/// no handler for it (`SigCgt`) and its default action is to ignore it (#707).
pub(super) fn ignored_by_program(tid: i32, sig: Signal) -> bool {
    ignored_in(&proc_status_sigsets(tid), sig)
}

pub(super) fn ignored_in(status: &str, sig: Signal) -> bool {
    let bit = sig.mask_bit();
    let ignored_by_default = matches!(
        sig,
        Signal::SIGCHLD | Signal::SIGCONT | Signal::SIGURG | Signal::SIGWINCH
    );
    match (sigset_in(status, "SigIgn:"), sigset_in(status, "SigCgt:")) {
        (Some(ign), _) if ign & bit != 0 => true,
        (Some(_), Some(cgt)) => cgt & bit == 0 && ignored_by_default,
        _ => false,
    }
}

/// SIGTRAP of `tid` is unblocked, not ignored and has no handler, as `force_sig` leaves
/// it after a trap met it blocked.
pub(super) fn sigtrap_reset_by_kernel(tid: i32) -> bool {
    sigtrap_reset_in(&proc_status_sigsets(tid))
}

/// Before `PTRACE_CONT` or detach of `tid` (#657): SIGTRAP goes back into the
/// thread's mask when a debugger trap unblocked it (`reblock`, `Task::reblock_sigtrap`),
/// and the program's SIGTRAP that trap merged into (`Task::program_trap`) is queued to
/// the thread again, blocked and pending as the program left it. Its siginfo is kept,
/// as `SI_QUEUE` when it was `SI_USER` or `SI_TKILL` (`requeue_signal_with`). Returns
/// SIGTRAP's state for the resume (`Task::sigtrap_at_cont`).
///
/// `watched`: inside the C library's block-all, the thread is resumed to its next
/// syscall stop (`watch_for_mask_restore`), or no trap of Petard's is armed, and
/// SIGTRAP's handler is not read (#734). That state is replaced at the next stop's
/// resume, and a trap before then meets the block-all mask unchanged, which
/// `still_blocked_at_trap` takes as blocked whatever the handler.
pub(super) fn restore_program_sigtrap(
    tgid: i32,
    tid: i32,
    trap: Option<SigInfo>,
    reblock: bool,
    watched: bool,
) -> threads::SigtrapAtCont {
    if trap.is_some() || reblock {
        block_sigtrap(tid);
    }
    if let Some(si) = trap {
        requeue_signal_with(tgid, tid, Signal::SIGTRAP, Some(si));
    }
    // Every `PTRACE_CONT` comes here, a signal storm's pass-throughs too: two ptrace
    // calls, not a /proc read, which would slow each round trip past a 50 µs timer.
    sigtrap_state(tid, sigmask_of(tid).unwrap_or(0), watched)
}

/// SIGTRAP's state for a `PTRACE_CONT` of `tid` with blocked mask `mask`
/// (`restore_program_sigtrap`).
fn sigtrap_state(tid: i32, mask: u64, watched: bool) -> threads::SigtrapAtCont {
    let bit = Signal::SIGTRAP.mask_bit();
    if mask & bit != 0 {
        // Only with SIGTRAP blocked, and not at each stop of a watched block-all: a
        // /proc read, for its handler (#719).
        let handled = !(watched && inside_block_all(mask))
            && sigset_in(&proc_status_sigsets(tid), "SigCgt:").is_some_and(|m| m & bit != 0);
        threads::SigtrapAtCont::Blocked { mask, handled }
    } else if sigtrap_queued(tid) {
        threads::SigtrapAtCont::Deliverable
    } else {
        threads::SigtrapAtCont::Unblocked
    }
}

/// A thread watched inside the C library's block-all (`at_cont`, `watch_for_mask_restore`)
/// sits in the syscall-entry stop of the `rt_sigprocmask` that puts the program's mask
/// back (#734): SIGTRAP's state once that call has returned, for the thread to be
/// resumed by `PTRACE_CONT` with it, without the call's exit stop. The call has not run
/// yet: its new mask is worked out from its arguments, as the kernel does (an x86-64
/// call with an 8-byte set it can read; SIGKILL and SIGSTOP are never blocked). `None`
/// at any other stop, or for a call that leaves the block-all in place.
///
/// Not handled: a seccomp filter that fails `rt_sigprocmask` with an error (or a
/// signal or trace verdict) does so after the entry stop, so the block-all would stay
/// while its state is taken as the program's mask, as in `still_blocked_at_trap`'s
/// gaps. Telling such a filter apart is not possible without CAP_SYS_ADMIN
/// (`PTRACE_SECCOMP_GET_FILTER`), and every process in a container (Docker's default
/// profile, Petard's sandbox) runs under a filter: skipping this for any filtered
/// thread would give the watch back its exit stops wherever it matters. A possible later
/// refinement, not implemented: compare the thread's `Seccomp_filters` count in /proc
/// with the one it had at launch or attach, and skip this only for filters the program
/// installed itself.
pub(super) fn sigtrap_after_mask_restore(
    tid: i32,
    at_cont: threads::SigtrapAtCont,
) -> Option<threads::SigtrapAtCont> {
    let threads::SigtrapAtCont::Blocked { mask, .. } = at_cont else {
        return None;
    };
    let after = mask_after_sigprocmask_entry(tid, mask)?;
    (!inside_block_all(after)).then(|| sigtrap_state(tid, after, false))
}

/// `AUDIT_ARCH_X86_64`, PTRACE_GET_SYSCALL_INFO's `arch` of a 64-bit call.
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// The blocked mask `tid`, now blocking `mask` and in the syscall-entry stop of an
/// x86-64 `rt_sigprocmask` that changes it, has once the call has run. `None` at any
/// other stop, for another call, or one that fails (a sigset size other than 8, a set
/// that cannot be read, an unknown `how`). The set is read as the call reads it
/// (`read_as_tracee`): a page the call could not read, such as a `PROT_NONE` one, fails
/// it with EFAULT and leaves the mask as it is.
fn mask_after_sigprocmask_entry(tid: i32, mask: u64) -> Option<u64> {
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
    // `struct ptrace_syscall_info`: op (1: entry), arch, then `entry.nr` at 24 and
    // `entry.args` from 32.
    if n < 64 || info[0] != 1 {
        return None;
    }
    let word = |at: usize| {
        let bytes: [u8; 8] = info[at..at + 8].try_into().expect("8 bytes");
        u64::from_ne_bytes(bytes)
    };
    let arch = u32::from_ne_bytes(info[4..8].try_into().expect("4 bytes"));
    if arch != AUDIT_ARCH_X86_64 || word(24) != libc::SYS_rt_sigprocmask as u64 {
        return None;
    }
    let (how, set, size) = (word(32), word(40), word(56));
    if size != 8 || set == 0 {
        return None;
    }
    let set = read_as_tracee(tid, set)?;
    let after = match how as i32 {
        libc::SIG_BLOCK => mask | set,
        libc::SIG_UNBLOCK => mask & !set,
        libc::SIG_SETMASK => set,
        _ => return None,
    };
    Some(after & !(Signal::SIGKILL.mask_bit() | Signal::SIGSTOP.mask_bit()))
}

/// The 8 bytes at `addr` in `tid`'s memory, read with `process_vm_readv`, which honours
/// the page's protection as the tracee's own access does (unlike `PTRACE_PEEKDATA` or
/// /proc/<tid>/mem, which force it). `None` on any failure or a short read.
fn read_as_tracee(tid: i32, addr: u64) -> Option<u64> {
    let mut word = [0u8; 8];
    let local = libc::iovec {
        iov_base: word.as_mut_ptr() as *mut libc::c_void,
        iov_len: word.len(),
    };
    let remote = libc::iovec {
        iov_base: addr as *mut libc::c_void,
        iov_len: word.len(),
    };
    // SAFETY: `local` describes `word`, valid for 8 bytes; the kernel checks `remote`.
    let n = unsafe { libc::process_vm_readv(tid, &local, 1, &remote, 1, 0) };
    (n == word.len() as isize).then(|| u64::from_ne_bytes(word))
}

/// `PTRACE_PEEKSIGINFO` (Linux 3.10) and its flag for the process-wide queue.
const PTRACE_PEEKSIGINFO: libc::c_uint = 0x4209;
const PTRACE_PEEKSIGINFO_SHARED: u32 = 1;

/// A SIGTRAP is queued to stopped tracee `tid` or its process (`PTRACE_PEEKSIGINFO`).
/// A queue too long to scan falls back to /proc's pending sets.
fn sigtrap_queued(tid: i32) -> bool {
    for shared in [false, true] {
        match peek_queued(tid, libc::SIGTRAP, shared) {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(()) => return sigtrap_pending_in(&proc_status_sigsets(tid)),
        }
    }
    false
}

/// The siginfo `signo` is queued with for the stopped tracee `tid`: in its own queue,
/// or (`shared`) its process's. `None` when none is queued, or the queue cannot be
/// read. A signal below SIGRTMIN is queued at most once per queue (one sent while it is
/// pending there is dropped), so this is the first one sent.
pub(super) fn queued_siginfo(tid: i32, signo: i32, shared: bool) -> Option<SigInfo> {
    peek_queued(tid, signo, shared).ok().flatten()
}

/// `queued_siginfo` (`PTRACE_PEEKSIGINFO`). `Err` when the queue cannot be read, or is
/// too long to scan.
fn peek_queued(tid: i32, signo: i32, shared: bool) -> Result<Option<SigInfo>, ()> {
    #[repr(C)]
    struct PeekArgs {
        off: u64,
        flags: u32,
        nr: i32,
    }
    const PAGE: usize = 16;
    // SAFETY: an all-zero siginfo_t is a valid value (plain integers and padding).
    let mut buf: [libc::siginfo_t; PAGE] = unsafe { std::mem::zeroed() };
    let flags = if shared { PTRACE_PEEKSIGINFO_SHARED } else { 0 };
    let mut off = 0u64;
    for _ in 0..16 {
        let args = PeekArgs {
            off,
            flags,
            nr: PAGE as i32,
        };
        // SAFETY: the kernel reads `args` and writes at most `nr` entries to `buf`.
        let n = unsafe {
            libc::ptrace(
                PTRACE_PEEKSIGINFO,
                tid,
                &args as *const PeekArgs as *mut libc::c_void,
                buf.as_mut_ptr() as *mut libc::c_void,
            )
        };
        if n < 0 {
            return Err(());
        }
        let n = n as usize;
        if let Some(si) = buf[..n.min(PAGE)].iter().find(|si| si.si_signo == signo) {
            return Ok(Some(SigInfo::from(*si)));
        }
        if n < PAGE {
            return Ok(None);
        }
        off += n as u64;
    }
    Err(())
}

/// `signo` is in `tid`'s blocked mask (`SigBlk` in /proc): sent to it, it stays pending.
pub(super) fn signal_blocked(tid: i32, signo: i32) -> bool {
    blocked_mask(tid) & (1u64 << (signo - 1)) != 0
}
