// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Stepping a thread off a planted breakpoint before resuming, with
//! signals blocked, re-queued or reported as they arrive.

use super::*;

/// How many times a step-off retries a step that a signal stopped before the
/// instruction ran.
const STEP_OFF_PASSES: usize = 64;

/// Tests only: the target whose next step-off re-plant through `mem_task` fails with
/// ESRCH without writing, as it does when that task just ended (#525, #777), so the
/// retry through another stopped task runs.
#[cfg(test)]
pub(crate) static REPLANT_ESRCH_ONCE_FOR: Mutex<Option<i32>> = Mutex::new(None);

#[cfg(test)]
fn replant_esrch_forced_for_test(pid: Pid) -> bool {
    let mut wanted = REPLANT_ESRCH_ONCE_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if *wanted == Some(pid.as_raw()) {
        *wanted = None;
        return true;
    }
    false
}

/// Tests only: when non-zero, the step-off's retry cap in place of `STEP_OFF_PASSES`,
/// so a test can make a signal storm outlast it (#693).
#[cfg(test)]
pub(crate) static STEP_OFF_PASSES_FOR_TEST: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The step-off's retry cap: `STEP_OFF_PASSES`, or `STEP_OFF_PASSES_FOR_TEST`.
fn step_off_passes() -> usize {
    #[cfg(test)]
    {
        let n = STEP_OFF_PASSES_FOR_TEST.load(std::sync::atomic::Ordering::SeqCst);
        if n > 0 {
            return n;
        }
    }
    STEP_OFF_PASSES
}

/// Tests only: how many step-off retries still wait, before their step, for a SIGTRAP
/// to be pending on the thread (#729). Whether a 200 us SIGTRAP storm stops a retry
/// depends on the timer firing within the tracer's round trip from the attempt before;
/// on a fast runner none may in a whole test. Waiting makes the retry meet one, so a
/// test can make the storm outlast a forced cap (`STEP_OFF_PASSES_FOR_TEST`) for sure.
#[cfg(test)]
pub(crate) static STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tests only: before a step-off retry of `tid`, while
/// `STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST` is non-zero, take one off it and wait up
/// to a second for a SIGTRAP pending on `tid` or its process.
#[cfg(test)]
fn await_sigtrap_before_retry_for_test(tid: i32) {
    use std::sync::atomic::Ordering::SeqCst;
    let take = |n: usize| n.checked_sub(1);
    if STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST
        .fetch_update(SeqCst, SeqCst, take)
        .is_err()
    {
        return;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while pending_in(tid, libc::SIGTRAP) == (false, false) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_micros(20));
    }
}

impl DebugSession {
    /// True while a vfork child shares the target's memory: software breakpoints are
    /// lifted and must not be planted until `end_vfork`, or the child runs into them.
    pub(super) fn int3_lifted(&self) -> bool {
        self.active_slot()
            .map(TargetSlot::int3_lifted)
            .unwrap_or(false)
    }

    /// Plant every enabled breakpoint before a resume. A user software breakpoint in a
    /// `no_agent_write` range goes back only while it still lands in code (#878,
    /// [`Self::plant_guarded_int3`]).
    pub(super) fn apply_all_breakpoints(&mut self) -> Result<()> {
        // Right after a step-off, its gate is still current: no target code ran since.
        let pid = self.require_pid()?.as_raw();
        let gate = match self.guards.take_fresh_gate(pid) {
            Some(gate) => gate,
            None => self.int3_gate(pid),
        };
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        let sites: Vec<(u64, u64)> = if slot.int3_lifted() {
            Vec::new()
        } else {
            slot.breakpoints
                .values()
                .filter(|bp| bp.enabled && matches!(bp.kind, BreakpointKind::Software))
                .map(|bp| (bp.id, bp.addr))
                .collect()
        };
        for (id, addr) in sites {
            if is_internal_bp(id) {
                write_proc_mem(via, addr, &[0xCCu8])?;
            } else {
                self.plant_guarded_int3(via, gate.as_ref(), id, addr)?;
            }
        }
        self.finish_int3_pass();
        let slot = self.active_slot()?;
        // DR slots are per thread.
        install_hw_all(via, slot)?;
        for tid in slot.tasks.tids() {
            if tid != via.as_raw() {
                let _ = install_hw_all(Pid::from_raw(tid), slot);
            }
        }
        Ok(())
    }

    /// Plant every software breakpoint before `tid` is single-stepped, except the one
    /// under its RIP, whose instruction the step runs. A thread at its syscall-entry stop
    /// (#636) runs the call, not the instruction at RIP (the one after the `syscall`):
    /// the step ends before it, so a breakpoint there is planted too, and the step lands
    /// on it as a hit instead of the next `continue` reporting it.
    /// A user software breakpoint in a `no_agent_write` range goes back only while it
    /// still lands in code (#878, [`Self::plant_guarded_int3`]).
    pub(super) fn apply_breakpoints_except_rip(&mut self, tid: Pid) -> Result<()> {
        let regs = get_user_regs(tid)?;
        let rip = regs.get("rip").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let rip = if at_syscall_entry_stop(tid.as_raw()) {
            u64::MAX
        } else {
            rip
        };
        let gate = self.int3_gate(self.require_pid()?.as_raw());
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        let lifted = slot.int3_lifted();
        let sites: Vec<(u64, u64, u8)> = slot
            .breakpoints
            .values()
            .filter(|bp| bp.enabled && matches!(bp.kind, BreakpointKind::Software))
            .map(|bp| (bp.id, bp.addr, bp.original.unwrap_or(0x90)))
            .collect();
        for (id, addr, original) in sites {
            if addr == rip {
                write_proc_mem(via, addr, &[original])?;
            } else if lifted {
            } else if is_internal_bp(id) {
                write_proc_mem(via, addr, &[0xCCu8])?;
            } else {
                self.plant_guarded_int3(via, gate.as_ref(), id, addr)?;
            }
        }
        self.finish_int3_pass();
        Ok(())
    }

    /// If a soft-BP was just hit (original restored, RIP on site), single-step
    /// one instruction then re-plant 0xCC so a following CONT does not re-trap.
    /// Returns a stop to report instead of resuming: the instruction faulted, or the
    /// process ended during the step.
    pub(super) fn step_past_pending_rearm(&mut self) -> Result<Option<StopReason>> {
        let (bp_id, tid) = {
            let slot = self.active_slot_mut()?;
            match slot.pending_rearm.take() {
                Some(p) => p,
                None => return Ok(None),
            }
        };
        let pid = self.require_live_pid()?;
        let (addr, original) = {
            let slot = self.active_slot()?;
            let bp = slot
                .breakpoints
                .get(&bp_id)
                .ok_or_else(|| anyhow!("pending_rearm id {bp_id} missing"))?;
            let original = bp
                .original
                .ok_or_else(|| anyhow!("pending_rearm id {bp_id} is not a software breakpoint"))?;
            (bp.addr, original)
        };
        let via = self.active_slot()?.mem_task();
        write_proc_mem(via, addr, &[original]).map_err(|e| self.escalate_gone(e))?;
        if !self.active_slot()?.tasks.contains(tid) {
            // The thread that hit it is gone; just re-plant.
            if !self.int3_lifted() && self.guard_allows_replant(bp_id, addr) {
                write_proc_mem(via, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
            }
            return Ok(None);
        }
        // A signal queued for the thread is taken on this step, before the instruction
        // runs. The step-off must still run that instruction before int3 goes back in:
        // re-arming with RIP on `addr` makes the thread (or a handler returning there)
        // hit the same breakpoint again. So nothing is injected into the step-off;
        // a signal that stops it before the instruction ran is held (sent signals: this
        // `continue` reports it, the way `stop_other_tasks` holds one) or kept for the
        // next resume (pass-through signals), and the step is retried.
        // The exception is a fault this step-off already reported: it belongs to the
        // instruction, so it is delivered on this step.
        let tgid = pid.as_raw();
        let mut later = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| match t.deliver {
                Some(d) if threads::is_fault(d) => {
                    // Delivered into a handler, the fault ends this step at the handler's
                    // entry, a ptrace notification: a resume from there injects nothing.
                    // A signal stop held since that step-off would be delivered from
                    // there, and lost (#622): queue it to the thread again with its
                    // siginfo instead, to be taken (and reported) from a stop of its own.
                    requeue_held_signal(tgid, tid, t);
                    None
                }
                _ => t.deliver.take(),
            });
        // The siginfo `later` was taken with, when a retry took it: injected from the
        // step's SIGTRAP stop it would otherwise read as the tracer's SI_USER, its
        // sender and `sigqueue` value lost (#636). A signal kept from the stop reported
        // last (an unfinished step-off's, #693) has it on the task: read now, as the
        // step's resume clears it, and the program's handler must never see the step's
        // TRAP_TRACE (#657) nor a re-queue lose its sender and value.
        let mut later_si: Option<SigInfo> = later.and_then(|d| {
            self.active_slot()
                .ok()?
                .tasks
                .get(tid)?
                .siginfo_for(d)
                .filter(|si| si.signo() == d.as_i32())
        });
        let policy = self.active_slot()?.signal_policy.clone();
        let petard_pid = self.active_slot()?.tasks.petard_pid;
        let siginfo_of = |tid: i32| {
            ptrace::getsiginfo(Pid::from_raw(tid))
                .ok()
                .map(SigInfo::from)
        };
        // Further signals the retries took, queued to the thread again once the
        // instruction has run: one resume injects only `later` (#561).
        let mut requeue: Vec<(Signal, Option<SigInfo>)> = Vec::new();
        let syscall = self.syscall_insn_at(addr);
        let how = if syscall {
            StepHow::ToSyscallEntry
        } else {
            StepHow::Insn
        };
        // A system call instruction's first attempt is blocked too (#636): what it would
        // take is handed back to the kernel anyway (below), and taken off the queue and
        // queued again it would go behind the signals sent after it, so two real-time
        // signals of one number would be delivered out of their order.
        let (mut end, mut watch_hit) = if syscall {
            self.step_off_blocked(tid, addr, how)?
        } else {
            self.step_off_once(tid, addr, how)?
        };
        // Each retry without a block takes one pending signal off the thread. The other
        // threads are stopped, but kernel timers (`setitimer`, `timer_create`) and other
        // processes can keep sending, so the pending set need not shrink: a 35 µs
        // ITIMER_REAL refills it faster than a step round trip (#622). So the retries
        // block every signal the instruction cannot raise itself (`step_off_block_mask`)
        // for their step: whatever arrives stays pending, in the kernel with its own
        // siginfo, and is taken on the next resume, after the instruction, as the thread
        // would have taken it a moment later anyway. The instruction then runs on the
        // first retry, unless it faults (`report_step_off_fault` keeps the original byte
        // and the re-arm pending) or a SIGSTOP or sent SIGTRAP (neither blockable here)
        // comes first.
        //
        // A system call instruction (`syscall`, `sysenter`, `int 0x80`) is stepped off
        // only up to its syscall-entry stop (PTRACE_SYSCALL), its retries blocked the
        // same way (#631). The step-off must not wait inside the call: a blocking `read`
        // would hold `continue` (and, the other threads being stopped, the whole
        // process) until it returns, for ever if a stopped thread was to end it.
        // Stepped whole, a blocked signal could not interrupt the call either (an
        // `alarm` timeout on a blocking `read` would hang it) and the mask restore
        // would undo an `rt_sigprocmask` it made; unblocked, a storm keeps it from ever
        // entering. At the entry stop the call has not run yet: the thread's own mask
        // goes back first, so the call runs under it, and what is pending interrupts it
        // (EINTR, or a restart) or is taken when it returns, as a signal arriving just
        // after entry would be. The signal the first attempt took is not held or kept
        // for later: it is injected into the blocked retry, which makes the kernel
        // queue it again with its own siginfo (sender, code, value; `ptrace_signal`
        // requeues a blocked signal) to be taken (and reported) from a stop of its own
        // after entry. It is still delivered once.
        //
        // A storm the masks cannot hold off (a SIGTRAP sent by a timer every 200 us, which
        // the step's own trap rules out blocking, or SIGSTOPs from another process) can
        // stop every retry before the instruction runs. The retries end after
        // `step_off_passes` passes then, and int3 must not go back under the thread on
        // `addr` (#693): a handler returning there, or the next resume, would report the
        // same hit again. See `report_unfinished_step_off`.
        let max_passes = step_off_passes();
        let (mut passes, mut own_stops) = (0, 0);
        loop {
            let StepEnd::Stopped(stepped, status @ WaitStatus::Stopped(_, sig)) = end else {
                break;
            };
            if stepped != tid {
                break;
            }
            // The step's own trap ends it; a SIGTRAP the program sent (#489) is a sent
            // signal like any other.
            let si = siginfo_of(tid);
            if sig == Signal::SIGTRAP && !siginfo::is_sent_trap(si) {
                break;
            }
            // Retry only while the instruction has not run. A signal the instruction
            // raised itself (`syscall` doing `kill`) stops the thread past `addr`.
            let rip = get_user_regs(Pid::from_raw(tid))
                .ok()
                .and_then(|r| r.get("rip").and_then(|v| v.as_u64()));
            if rip != Some(addr) {
                break;
            }
            let report = threads::report_during_step_off(sig, si, &policy);
            let passed = !policy.stops(sig) && policy.passes(sig) && !threads::is_fault(sig);
            let blockable = syscall_step_block_mask() & sig.mask_bit() != 0;
            // Back to the kernel with its siginfo (see above): this stop is its delivery
            // stop, so the injection keeps that siginfo. So is a SIGSEGV / SIGBUS (...)
            // another process sent (#636): not the fault of the instruction, which has
            // not run. Delivered here, into a handler, it would end the step-off at the
            // handler's first system call (its `rt_sigreturn`), and the handler's return
            // would run into int3 again: the hit reported twice for one execution. It is
            // blocked for the retry only (`step_off_blocked`): up to the syscall-entry
            // stop the instruction raises no fault, so the block cannot turn one of its
            // own into a reset of the handler. It is taken (and reported) once the call
            // returns.
            let back_to_kernel = syscall
                && (blockable && (report || passed)
                    || threads::is_fault(sig) && siginfo::is_sent(si));
            let retry = sig == Signal::SIGSTOP
                || back_to_kernel
                || report
                || !policy.stops(sig) && !threads::is_fault(sig);
            if !retry {
                // A fault from the instruction itself would recur on every retry.
                break;
            }
            // A SIGSTOP of Petard's own does not count against the cap (#701): the
            // thread has at most one pending and Petard sends none during the step, so
            // it cannot keep stopping the retries. Ending them on it would report it as
            // a SIGSTOP signal stop, a signal that is never delivered. Its own budget
            // keeps the loop bounded should another sender pose as Petard.
            let own_stop = sig == Signal::SIGSTOP && !threads::is_foreign_sigstop(si, petard_pid);
            let budget = if own_stop {
                &mut own_stops
            } else {
                &mut passes
            };
            if *budget == max_passes {
                break;
            }
            *budget += 1;
            let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) else {
                break;
            };
            if sig == Signal::SIGSTOP {
                // Never delivered: a SIGSTOP of Petard's own is absorbed by the step,
                // which is retried. One someone else sent (#622) is held, to be reported
                // and kept by `detach` as #614 keeps one, and the step goes on; a second
                // one while another stop is held goes back to the thread with its
                // sender, still foreign.
                if threads::is_foreign_sigstop(si, petard_pid) {
                    if t.held.is_none() {
                        t.hold(status);
                    } else {
                        requeue.push((sig, si));
                    }
                }
            } else if back_to_kernel {
                t.deliver = Some(sig);
            } else if report && t.held.is_none() {
                t.hold(status);
            } else if !policy.stops(sig) && !policy.passes(sig) {
                // Dropped (`pass: false`), as a `continue` drops it.
            } else {
                // A pass-through signal, or a second one to report while the first is
                // held. Stopping the retries here would re-arm int3 under the thread,
                // still on `addr`: the next resume would report this hit again (#561).
                // The first pass-through one is delivered on the next resume; the rest
                // go back to the thread. Each was sent anew after the one before was
                // taken, so a repeat is a send of its own.
                if !policy.stops(sig) && later.is_none() {
                    later = Some(sig);
                    later_si = si;
                } else {
                    requeue.push((sig, si));
                }
            }
            #[cfg(test)]
            await_sigtrap_before_retry_for_test(tid);
            (end, watch_hit) = self.step_off_blocked(tid, addr, how)?;
        }
        // A resume from a syscall stop cannot inject a signal with its siginfo (the
        // kernel sends it anew as SI_KERNEL): one still kept is queued again instead.
        if matches!(end, StepEnd::Stopped(_, WaitStatus::PtraceSyscall(_))) {
            if let Some(sig) = later.take() {
                requeue.push((sig, later_si.take()));
            }
        }
        for (sig, si) in requeue {
            requeue_signal_with(tgid, tid, sig, si);
        }
        // The retries ended with the thread in a signal stop still on `addr`, the
        // instruction not run (#693): int3 stays out and the step-off pending.
        if let StepEnd::Stopped(stepped, status @ WaitStatus::Stopped(_, sig)) = end {
            let own_trap = sig == Signal::SIGTRAP && !siginfo::is_sent_trap(siginfo_of(tid));
            let on_site = || {
                get_user_regs(Pid::from_raw(tid))
                    .ok()
                    .and_then(|r| r.get("rip").and_then(|v| v.as_u64()))
                    == Some(addr)
            };
            let known = self.active_slot()?.tasks.contains(tid);
            if stepped == tid && known && !threads::is_fault(sig) && !own_trap && on_site() {
                return self.report_unfinished_step_off(bp_id, tid, addr, later, later_si, status);
            }
        }
        let status = match end {
            // A worker's exec (#541): the old image went with the breakpoint, which
            // `rebind_breakpoints_at_exec` planted again in the new one if it could. The
            // leader, current now, stopped one instruction into the new image.
            StepEnd::Stopped(stepped, _) if stepped != tid => return Ok(None),
            StepEnd::Stopped(_, status) => status,
            StepEnd::LeaderExited => {
                self.note_lone_exit(tid);
                WaitStatus::StillAlive
            }
            other => return self.step_end_reason(pid, other),
        };
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if self.group_dying_after(tid, status) {
                    return Ok(Some(self.reap_dying_group(pid, status)));
                }
                self.note_lone_exit(tid);
            }
            WaitStatus::Stopped(_, sig) if threads::is_fault(sig) => {
                return self.report_step_off_fault(bp_id, tid, addr, later, later_si, status);
            }
            WaitStatus::Stopped(_, sig) => {
                // A signal raised by the stepped instruction itself: a sent one is
                // reported, anything else is delivered on resume.
                let si = siginfo_of(tid);
                let petard_pid = self.active_slot()?.tasks.petard_pid;
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    // A SIGSTOP someone else sent is reported too (#614), not lost.
                    let report = threads::report_during_step_off(sig, si, &policy)
                        || threads::is_foreign_sigstop(si, petard_pid);
                    if report && t.held.is_none() {
                        t.hold(status);
                    } else if let Some(d) =
                        threads::deliverable(sig, si).filter(|&d| policy.passes(d))
                    {
                        // One resume injects one signal: an earlier pass-through one
                        // is queued to the thread again rather than lost (#617).
                        if let Some(prev) = later.replace(d).filter(|&p| p != d) {
                            requeue_signal_with(pid.as_raw(), tid, prev, later_si);
                        }
                        later_si = si;
                    }
                }
            }
            _ => {}
        }
        if let Some(d) = later {
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                t.deliver = Some(d);
                // The resume's `restore_siginfo` puts it back. Kept apart from the
                // siginfo of the stop reported next (a held SIGSTOP, a watch hit), which
                // would otherwise replace it (#645, #657).
                t.deliver_siginfo = later_si.filter(|si| si.signo() == d.as_i32());
            }
        }
        // The step ended in an exit stop to report (#490): `exit_group`, the delivered
        // fatal fault, or the thread's own exit. The other threads may be on their way
        // out of their stops, so re-plant through the stepped thread, the one task
        // known to be stopped, and report the exit stop instead of resuming past it.
        let exit_stop = matches!(
            status,
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT)
        );
        let via = if exit_stop {
            Pid::from_raw(tid)
        } else {
            self.active_slot()?.mem_task()
        };
        let replant_at = self.active_slot_mut().ok().and_then(|slot| {
            let lifted = slot.int3_lifted();
            let addr = slot.breakpoints.get_mut(&bp_id).map(|bp| {
                bp.enabled = true;
                bp.addr
            });
            addr.filter(|_| !lifted)
        });
        let replant_at = replant_at.filter(|&at| self.guard_allows_replant(bp_id, at));
        if let Ok(slot) = self.active_slot_mut() {
            if let Some(addr) = replant_at {
                #[cfg(test)]
                let forced = replant_esrch_forced_for_test(pid);
                #[cfg(not(test))]
                let forced = false;
                let mut planted = if forced {
                    Err(anyhow!("forced for a test: {}", Errno::ESRCH))
                } else {
                    write_proc_mem(via, addr, &[0xCCu8])
                };
                // ESRCH from one task is no proof the process is gone: a zombie leader
                // or a thread that just ended gives it too (#525). Any other task still
                // in a ptrace stop holds the memory; only with none left is the group
                // going down, and only then is it reaped.
                if !exit_stop && planted.as_ref().is_err_and(is_esrch_anyhow) {
                    if let Some(other) = slot.stopped_task_besides(via) {
                        planted = write_proc_mem(other, addr, &[0xCCu8]);
                    }
                }
                if let Err(e) = planted {
                    // A thread that ran `exit_group` took the whole process with it.
                    if exit_stop {
                        tracing::warn!(addr, "re-plant at an exit stop: {e:#}");
                    } else if is_esrch_anyhow(&e) {
                        return Ok(Some(self.reap_dying_group(pid, status)));
                    } else {
                        return Err(self.escalate_gone(e));
                    }
                }
            }
        }
        self.sync_ir_breakpoints();
        // The stepped instruction met a data watchpoint's condition (#598): that is the
        // stop to report, in place of the resume. The step-off is complete and int3 is
        // back, so the next resume runs on normally.
        if exit_stop || watch_hit {
            return self.report_task_stop(tid, status).map(Some);
        }
        Ok(None)
    }

    /// Before a resume of the all-stopped target (#707): every thread whose stop
    /// interrupted a system call that the kernel restarts on that resume, on a planted
    /// software breakpoint, is first stepped into the restarted call.
    ///
    /// A thread blocked in a call (a `read` with no input) that a stop interrupts (the
    /// SIGSTOP of a timeout, of the all-stop, ...) holds `-ERESTARTSYS` (or another
    /// restart code) in rax. Resumed with no signal for a handler, the kernel restarts
    /// the call by moving RIP back onto its system call instruction. With int3 planted
    /// there, the thread would trap on it at once and the next stop report a breakpoint
    /// hit the program never made: on an idle target every `continue` after a timeout,
    /// and with two such threads each one's trap interrupting the other's call.
    ///
    /// So the site's original byte goes back and the thread alone is resumed up to its
    /// syscall-entry stop (PTRACE_SYSCALL, as the step-off of a system call instruction
    /// is, #631): the kernel restarts the call as it would, under the thread's own signal
    /// mask (nothing is blocked: a call such as `ppoll` restores a saved mask on the
    /// way), and int3 goes back once the call is entered. A genuine later hit (the
    /// program loops back to the instruction) traps as before.
    ///
    /// A signal pending for the thread is taken before the restart, as it would be on the
    /// resume. One the resume would not deliver (`pass: false`, or one the program
    /// ignores) is dropped and the step retried. Any other one ends the step: held to be
    /// reported (`stop: true`, any SIGSTOP, a SIGTRAP) or delivered by the resume
    /// (pass-through), with its siginfo, from its own delivery stop. Petard's own
    /// SIGSTOPs never get here: the step's wait takes them (`sigstop_pending`, the
    /// gate's stale one), so any SIGSTOP left is a job-control stop to report, whoever
    /// its siginfo names (#901); int3 goes back, and the next resume restarts nothing the kernel
    /// would not. A signal that comes after the kernel moved RIP back finds the thread on
    /// the site with the instruction not run: the state of a breakpoint hit, finished by
    /// the step-off (`step_past_pending_rearm`).
    ///
    /// Threads with a signal to deliver, a stop to report or a SIGTRAP of the program's
    /// to give back are left alone: a handler runs before any restart.
    pub(super) fn step_into_restarted_calls(&mut self) -> Result<Option<StopReason>> {
        let planted = self.active_slot()?.breakpoints.values().any(|bp| {
            bp.enabled && bp.original.is_some() && matches!(bp.kind, BreakpointKind::Software)
        });
        if !planted || self.int3_lifted() {
            return Ok(None);
        }
        let shadow = self.breakpoint_shadow();
        for tid in self.active_slot()?.tasks.tids() {
            let Some((bp_id, site)) = self.restart_onto_site(tid, &shadow) else {
                continue;
            };
            if let Some(reason) = self.step_into_restarted_call(tid, bp_id, site, false)? {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }

    /// A SIGTRAP stop of `tid` (`status`) taken while a resume was waited on: when it is
    /// the trap of a call the kernel restarted onto a planted `syscall` site, it is no
    /// hit (#722). Its RIP is moved back onto the site and the original byte put back, as
    /// for a hit but with no hit counted, and true is returned: the caller resumes again,
    /// whose step-off enters the call (`ToSyscallEntry`, #631) before int3 goes back. Any
    /// other stop is left alone (false).
    ///
    /// Only a trap known to be that restart counts: the thread was resumed so that the
    /// site's instruction is the first it runs (`Task::restart_onto`: a resume from inside
    /// the call with no handler to run, a pass-through signal or a stale SIGSTOP of
    /// Petard's included, or from its handler's `rt_sigreturn` back onto the site,
    /// `advance_restart_watch`), and this is its first stop: on the site with that RSP,
    /// SIGTRAP's siginfo the int3's (`SI_KERNEL`, nothing of the program's merged), the
    /// other threads all stopped. Nothing is read from the stack.
    ///
    /// A trap on the site with the RSP of a call whose handler is still watched
    /// (`Task::restart_watch`) is a new call: the handler left by `siglongjmp`, or a
    /// restart would have come through its `rt_sigreturn`. It is reported, and the watch
    /// ends.
    pub(super) fn absorb_restart_trap(&mut self, tid: i32, status: WaitStatus) -> Result<bool> {
        if !matches!(status, WaitStatus::Stopped(_, Signal::SIGTRAP)) {
            return Ok(false);
        }
        let tp = Pid::from_raw(tid);
        let regs = read_user_regs(tp).ok();
        let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) else {
            return Ok(false);
        };
        let onto = t.restart_onto.take();
        if let (Some(w), Some(r)) = (t.restart_watch, regs) {
            if r.rip == w.site + 1 && r.rsp == w.rsp {
                t.restart_watch = None;
            }
        }
        let (Some(onto), Some(regs)) = (onto, regs) else {
            return Ok(false);
        };
        let slot = self.active_slot()?;
        let clean = slot.tasks.all_stopped()
            && !slot.int3_lifted()
            && slot.tasks.get(tid).is_some_and(|t| {
                t.held.is_none()
                    && t.deliver.is_none()
                    && t.program_trap.is_none()
                    && t.owed_program_trap.is_none()
            });
        let Some(&id) = slot.software_ids_at(onto.site).first().filter(|_| clean) else {
            return Ok(false);
        };
        let Some(original) = slot.breakpoints.get(&id).and_then(|b| b.original) else {
            return Ok(false);
        };
        let int3 = ptrace::getsiginfo(tp)
            .ok()
            .map(SigInfo::from)
            .is_some_and(|si| si.signo() == libc::SIGTRAP && si.code() == libc::SI_KERNEL);
        if !int3 || regs.rip != onto.site + 1 || regs.rsp != onto.rsp {
            return Ok(false);
        }
        write_proc_mem(tp, onto.site, &[original]).map_err(|e| self.escalate_gone(e))?;
        set_user_regs(tp, &serde_json::json!({ "rip": onto.site }))
            .map_err(|e| self.escalate_gone(e))?;
        let slot = self.active_slot_mut()?;
        slot.pending_rearm = Some((id, tid));
        if let Some(t) = slot.tasks.get_mut(tid) {
            // A held trap's siginfo goes with it, not to the thread's next stop.
            t.held_siginfo = None;
            // As for a hit: the trap unblocked a SIGTRAP the program had blocked.
            t.reblock_sigtrap = sigtrap_unblocked_by_trap(t, tid);
            if t.reblock_sigtrap {
                block_sigtrap(tid);
            }
        }
        Ok(true)
    }

    /// The software breakpoint (lowest id, address) that stopped thread `tid` would run
    /// into on a resume with no signal: its stop interrupted a call the kernel restarts
    /// (`-ERESTARTSYS`, `-ERESTARTNOINTR`, `-ERESTARTNOHAND`, `-ERESTART_RESTARTBLOCK`)
    /// and the system call instruction just before RIP is a planted site.
    fn restart_onto_site(&self, tid: i32, shadow: &BTreeMap<u64, u8>) -> Option<(u64, u64)> {
        let site = self.restart_site(tid, shadow)?;
        let id = *self.active_slot().ok()?.software_ids_at(site).first()?;
        Some((id, site))
    }

    /// The system call instruction thread `tid` runs again on a resume with no signal:
    /// its stop interrupted a call the kernel restarts there (`-ERESTART*` in rax, a
    /// timed-out call's `-EINTR` made `-ERESTARTNOHAND` included, #901).
    fn restart_site(&self, tid: i32, shadow: &BTreeMap<u64, u8>) -> Option<u64> {
        let slot = self.active_slot().ok()?;
        if !slot.tasks.get(tid)?.holds_nothing_for_resume() {
            return None;
        }
        self.restart_site_unchecked(tid, shadow)
    }

    /// `restart_site` without the check that `tid` holds nothing for its resume.
    fn restart_site_unchecked(&self, tid: i32, shadow: &BTreeMap<u64, u8>) -> Option<u64> {
        let regs = read_user_regs(Pid::from_raw(tid)).ok()?;
        interrupted_syscall_of(tid, &regs, None, shadow)?.restart?;
        let site = regs.rip.checked_sub(SYSCALL_INSN_LEN)?;
        self.syscall_insn_at(site).then_some(site)
    }

    /// `step_into_restarted_calls` for the one thread a `step` resumes (#901): a call
    /// the step restarts onto a planted site (a bounded step's or a timeout's) is
    /// entered from the original byte, so the restart is no hit. The step then goes on
    /// from the syscall-entry stop through the call.
    pub(super) fn step_into_restarted_call_of(&mut self, tid: i32) -> Result<Option<StopReason>> {
        if self.int3_lifted() {
            return Ok(None);
        }
        let shadow = self.breakpoint_shadow();
        match self.restart_onto_site(tid, &shadow) {
            Some((bp_id, site)) => self.step_into_restarted_call(tid, bp_id, site, true),
            None => Ok(None),
        }
    }

    /// Before resuming threads `tids` (#901): each one whose call the kernel restarts
    /// onto an enabled hardware execute breakpoint gets RF (EFLAGS bit 16), so the
    /// restarted system call instruction runs without tripping it, as the CPU leaves RF
    /// after a breakpoint's own trap. The call was counted when it was first reached;
    /// its restart is the same call.
    ///
    /// A thread with a signal to deliver gets it too when no handler runs for it: a
    /// signal the program ignores, or whose default is to continue or be ignored (a
    /// SIGCONT after a SIGSTOP), restarts the call onto the site just the same. Not for
    /// a signal the program catches: the kernel saves RF in the handler's frame and
    /// `rt_sigreturn` restores it, so a call that ended with EINTR would pass the next
    /// instruction's hardware breakpoint unseen (`drop_restart_rf_for_handler`).
    pub(super) fn pass_restarted_hw_sites(&self, tids: &[i32]) {
        let Ok(slot) = self.active_slot() else {
            return;
        };
        if !slot.breakpoints.values().any(|bp| {
            bp.enabled && bp.hw_slot.is_some() && matches!(bp.kind, BreakpointKind::Hardware)
        }) {
            return;
        }
        let shadow = self.breakpoint_shadow();
        for &tid in tids {
            let Some(task) = slot
                .tasks
                .get(tid)
                .filter(|t| t.holds_nothing_for_resume_but_a_delivery())
            else {
                continue;
            };
            if task.deliver.is_some_and(|sig| caught_by_program(tid, sig)) {
                continue;
            }
            let Some(site) = self.restart_site_unchecked(tid, &shadow) else {
                continue;
            };
            if slot.hw_exec_ids_at(site).is_empty() {
                continue;
            }
            let tp = Pid::from_raw(tid);
            let Ok(mut regs) = read_user_regs(tp) else {
                continue;
            };
            if regs.eflags & EFLAGS_RF == 0 {
                regs.eflags |= EFLAGS_RF;
                if let Err(e) = write_user_regs(tp, &regs) {
                    tracing::warn!(tid, site, "restart onto hardware breakpoint: RF: {e:#}");
                }
            }
        }
    }

    /// Before a resume of `tid` that delivers `sig` (#901): when the program catches it
    /// and the thread's interrupted call would restart onto an enabled hardware execute
    /// breakpoint, RF is cleared. It was set for that restart (`pass_restarted_hw_sites`,
    /// before a signal stop came in its place), and the kernel saves it in the handler's
    /// frame: `rt_sigreturn` puts it back, so the first instruction after the handler
    /// would run past a hardware breakpoint unseen, the instruction after the call when
    /// the handler ends it with EINTR. Kept for `-ERESTARTNOINTR`, which restarts the
    /// call after any handler. A `-ERESTARTSYS` call restarted by an `SA_RESTART`
    /// handler (its flags are not known here) trips the breakpoint again on the restart,
    /// as without Petard's RF: a repeated hit rather than a lost one.
    pub(super) fn drop_restart_rf_for_handler(&self, tid: i32, sig: Option<Signal>) {
        if !sig.is_some_and(|s| caught_by_program(tid, s)) {
            return;
        }
        let tp = Pid::from_raw(tid);
        let Ok(mut regs) = read_user_regs(tp) else {
            return;
        };
        if regs.eflags & EFLAGS_RF == 0 {
            return;
        }
        let Ok(slot) = self.active_slot() else {
            return;
        };
        let shadow = self.breakpoint_shadow();
        let restart = interrupted_syscall_of(tid, &regs, None, &shadow).and_then(|i| i.restart);
        let Some(code) = restart.filter(|&c| c != "ERESTARTNOINTR") else {
            return;
        };
        let Some(site) = regs.rip.checked_sub(SYSCALL_INSN_LEN) else {
            return;
        };
        if slot.hw_exec_ids_at(site).is_empty() {
            return;
        }
        regs.eflags &= !EFLAGS_RF;
        if let Err(e) = write_user_regs(tp, &regs) {
            tracing::warn!(tid, site, code, "handler over a restart site: RF: {e:#}");
        }
    }

    /// `step_into_restarted_calls` for thread `tid`, restarting onto breakpoint `bp_id`
    /// at `site`. Returns a stop to report instead of resuming (the process ended, a
    /// fault of the step-off).
    ///
    /// `hold_passed` (a `step`, #901): a signal the resume would deliver without a stop
    /// is held instead, so the step reports it as a step from that stop does.
    fn step_into_restarted_call(
        &mut self,
        tid: i32,
        bp_id: u64,
        site: u64,
        hold_passed: bool,
    ) -> Result<Option<StopReason>> {
        let pid = self.require_live_pid()?;
        let original = self
            .active_slot()?
            .breakpoints
            .get(&bp_id)
            .and_then(|bp| bp.original)
            .ok_or_else(|| anyhow!("breakpoint {bp_id} is not a software breakpoint"))?;
        let via = self.active_slot()?.mem_task();
        write_proc_mem(via, site, &[original]).map_err(|e| self.escalate_gone(e))?;
        let policy = self.active_slot()?.signal_policy.clone();
        let tp = Pid::from_raw(tid);
        let rip_of = || read_user_regs(tp).ok().map(|r| r.rip);
        let siginfo_of = || ptrace::getsiginfo(tp).ok().map(SigInfo::from);
        // Taken before the restart (RIP still past the instruction) or after it (RIP on
        // the site): either way the instruction has not run.
        let unrun = |rip: Option<u64>| rip == Some(site) || rip == Some(site + SYSCALL_INSN_LEN);
        let max_passes = step_off_passes();
        let mut passes = 0;
        let end = loop {
            let end = self.step_off_masked(tid, site, StepHow::ToSyscallEntry)?;
            let StepEnd::Stopped(stepped, WaitStatus::Stopped(_, sig)) = end else {
                break end;
            };
            if stepped != tid || !unrun(rip_of()) || passes == max_passes {
                break end;
            }
            let quiet = sig != Signal::SIGTRAP
                && sig != Signal::SIGSTOP
                && !policy.stops(sig)
                && (!policy.passes(sig) || ignored_by_program(tid, sig));
            if !quiet {
                break end;
            }
            passes += 1;
        };
        let replant = |this: &mut Self, via: Pid| -> Result<()> {
            if this.int3_lifted() || !this.guard_allows_replant(bp_id, site) {
                return Ok(());
            }
            write_proc_mem(via, site, &[0xCCu8]).map_err(|e| this.escalate_gone(e))
        };
        match end {
            // Entered: the call runs on the resume.
            StepEnd::Stopped(stepped, WaitStatus::PtraceSyscall(_)) if stepped == tid => {
                replant(self, via)?;
                Ok(None)
            }
            StepEnd::Stopped(stepped, status @ WaitStatus::Stopped(_, sig)) if stepped == tid => {
                let rip = rip_of();
                let si = siginfo_of();
                let dropped = sig != Signal::SIGTRAP
                    && sig != Signal::SIGSTOP
                    && !policy.stops(sig)
                    && !policy.passes(sig);
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    if dropped {
                        // Absorbed, or dropped as a resume drops it.
                    } else if sig == Signal::SIGTRAP
                        || sig == Signal::SIGSTOP
                        || policy.stops(sig)
                        || hold_passed
                    {
                        if t.held.is_none() {
                            t.hold(status);
                        } else {
                            requeue_signal_with(pid.as_raw(), tid, sig, si);
                        }
                    } else {
                        t.deliver = Some(sig);
                        t.deliver_siginfo = si.filter(|si| si.signo() == sig.as_i32());
                    }
                }
                if rip == Some(site) {
                    // The kernel moved RIP back before the signal came: on the site, the
                    // original byte in place, as after a hit.
                    self.active_slot_mut()?.pending_rearm = Some((bp_id, tid));
                    return self.step_past_pending_rearm();
                }
                // Not on the site: the call is restarted (or not) on the resume as the
                // kernel decides for that signal.
                replant(self, via)?;
                Ok(None)
            }
            // A worker's exec (#541): the old image went with the breakpoint.
            StepEnd::Stopped(stepped, _) if stepped != tid => Ok(None),
            StepEnd::Stopped(_, status) => {
                match status {
                    WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                        if self.group_dying_after(tid, status) {
                            return Ok(Some(self.reap_dying_group(pid, status)));
                        }
                        self.note_lone_exit(tid);
                        let via = self.active_slot()?.mem_task();
                        replant(self, via)?;
                        Ok(None)
                    }
                    // Killed in the step (#490): its exit stop is reported, int3 put back
                    // through it, the one task known to be stopped.
                    WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                        if let Err(e) = replant(self, tp) {
                            tracing::warn!(addr = site, "re-plant at an exit stop: {e:#}");
                        }
                        self.report_task_stop(tid, status).map(Some)
                    }
                    other => {
                        replant(self, via)?;
                        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                            if t.held.is_none() {
                                t.hold(other);
                            }
                        }
                        Ok(None)
                    }
                }
            }
            StepEnd::LeaderExited => {
                self.note_lone_exit(tid);
                let via = self.active_slot()?.mem_task();
                replant(self, via)?;
                Ok(None)
            }
            other => self.step_end_reason(pid, other),
        }
    }

    /// One step of `tid` over the original instruction restored at `addr` (a step-off).
    /// A hardware execute breakpoint on `addr` fires before that instruction runs: the
    /// step would end in its SIGTRAP (DR6 B<n> without BS) with RIP still on `addr`, and
    /// int3 would go back under the thread (#578). Its DR7 enable bits are masked on
    /// `tid` for the step; that trip was already reported (or merged into this stop).
    ///
    /// The step's own trap is consumed here, so its DR6 is too (#598): left set, a B<n>
    /// bit would classify the next int3 trap (which does not touch DR6) as that slot's
    /// stop. DR6 is cleared, except when the stepped instruction tripped an enabled data
    /// watchpoint: then only that slot's bits are kept, and the second value is true,
    /// for `report_task_stop` to report that hit.
    fn step_off_once(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<(StepEnd, bool)> {
        let end = self.step_off_masked(tid, addr, how)?;
        let watch_hit = match &end {
            StepEnd::Stopped(stepped, WaitStatus::Stopped(_, sig)) if *stepped == tid => {
                let tp = Pid::from_raw(tid);
                let watch = self.active_slot().map_or(0, TargetSlot::watch_dr6_bits);
                match peek_debug_reg(tp, 6) {
                    Ok(dr6) => {
                        let mut keep = if *sig == Signal::SIGTRAP {
                            dr6 & watch
                        } else {
                            0
                        };
                        // With the watch hit, an execute breakpoint where the step
                        // ended, should the trap name it too: the kernel then set RF,
                        // so this is its only trip (#607).
                        if keep != 0 {
                            let rip = get_user_regs(tp)
                                .ok()
                                .and_then(|r| r.get("rip").and_then(Value::as_u64));
                            let exec = rip.map_or(0, |rip| {
                                self.active_slot().map_or(0, |s| s.hw_exec_dr6_bits_at(rip))
                            });
                            keep |= dr6 & exec;
                        }
                        if dr6 & (DR6_B0_B3 | DR6_BS) != keep {
                            let _ = poke_debug_reg(tp, 6, keep);
                        }
                        keep != 0
                    }
                    Err(_) => false,
                }
            }
            _ => false,
        };
        Ok((end, watch_hit))
    }

    /// `step_off_once` with every signal in `step_off_block_mask` blocked on `tid` for
    /// the step, its own mask put back as soon as it stops (#622). Unblocked if the
    /// mask cannot be read or set. To a syscall-entry stop, SIGTRAP and SIGSYS are
    /// blocked too (`syscall_step_block_mask`).
    fn step_off_blocked(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<(StepEnd, bool)> {
        let Ok(mask) = sigmask_of(tid) else {
            return self.step_off_once(tid, addr, how);
        };
        let block = match how {
            StepHow::Insn => step_off_block_mask(),
            // A sent fault injected into this retry from its own delivery stop (#636) is
            // blocked for it too, to be queued again with its siginfo. A fault of the
            // instruction's own never is: blocked, it would reset the handler.
            StepHow::ToSyscallEntry => {
                let sent = |d: Signal| {
                    let si = ptrace::getsiginfo(Pid::from_raw(tid))
                        .ok()
                        .map(SigInfo::from);
                    si.is_some_and(|si| si.signo() == d.as_i32()) && siginfo::is_sent(si)
                };
                let fault = self
                    .active_slot()?
                    .tasks
                    .get(tid)
                    .and_then(|t| t.deliver)
                    .filter(|&d| threads::is_fault(d) && sent(d));
                syscall_step_block_mask() | fault.map_or(0, Signal::mask_bit)
            }
        };
        let blocked = set_sigmask(tid, mask | block).is_ok();
        let out = self.step_off_once(tid, addr, how);
        // The step ends in a ptrace stop of `tid`, its exit stop or its death; only the
        // last refuses the write, and then nothing is left to restore.
        if blocked {
            if let Err(e) = set_sigmask(tid, mask) {
                tracing::debug!(tid, "step-off: signal mask not restored: {e:#}");
            }
        }
        out
    }

    /// `step_off_once` without the DR6 bookkeeping: the step with the hardware execute
    /// breakpoints on `addr` masked.
    fn step_off_masked(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<StepEnd> {
        let mask = self.active_slot()?.hw_exec_enables_at(addr);
        if mask == 0 {
            return self.step_task(tid, how);
        }
        let tp = Pid::from_raw(tid);
        let masked = match peek_debug_reg(tp, 7) {
            Ok(dr7) if dr7 & mask != 0 => match poke_debug_reg(tp, 7, dr7 & !mask) {
                Ok(()) => dr7 & mask,
                Err(e) => {
                    tracing::warn!(tid, addr, "step-off: could not mask DR7: {e:#}");
                    0
                }
            },
            _ => 0,
        };
        let end = self.step_task(tid, how);
        // Re-enable the slots still on `addr`: the thread may have ended, or exec'd
        // (which drops its debug registers; the breakpoints were re-planted or removed).
        let still = self.active_slot().map_or(0, |s| s.hw_exec_enables_at(addr));
        let restore = masked & still;
        if restore != 0 {
            if let Ok(dr7) = peek_debug_reg(tp, 7) {
                let _ = poke_debug_reg(tp, 7, dr7 | restore);
            }
        }
        end
    }

    /// A thread of `pid` ended with `status` while the others were stopped, and the
    /// process is going down with it (fatal signal, `exit_group`): reap every thread,
    /// the leader last (its end is only reported once the others are reaped), and
    /// report how the process ended.
    pub(super) fn reap_dying_group(&mut self, pid: Pid, status: WaitStatus) -> StopReason {
        // Another thread already made the process's exit stop (#490) while this one
        // was being stepped: report that stop; the next resume finishes the exit.
        if let Some(reason) = self.report_held_process_exit(status) {
            return reason;
        }
        let others: Vec<i32> = self
            .active_slot()
            .map(|s| s.tasks.tids())
            .unwrap_or_default()
            .into_iter()
            .filter(|t| *t != pid.as_raw())
            .collect();
        for tid in others {
            reap_killed(Pid::from_raw(tid));
        }
        let leader_traced = self.active_slot().is_ok_and(|s| s.tasks.leader_traced());
        let leader_status = leader_traced.then(|| reap_killed(pid)).flatten();
        let leader_status = leader_status.unwrap_or(match status {
            WaitStatus::Signaled(_, sig, core) => WaitStatus::Signaled(pid, sig, core),
            WaitStatus::Exited(_, code) => WaitStatus::Exited(pid, code),
            _ => WaitStatus::Signaled(pid, Signal::SIGKILL, false),
        });
        self.process_gone_reason(leader_status)
    }

    /// The held exit stop that ends the process, if a thread made it: reported now, with
    /// the thread whose death `status` is (not the leader) dropped from the table.
    pub(super) fn report_held_process_exit(&mut self, status: WaitStatus) -> Option<StopReason> {
        let slot = self.active_slot_mut().ok()?;
        let leader = slot.pid.as_raw();
        let tid = slot.tasks.held_process_exit()?;
        if let WaitStatus::Exited(dead, _) | WaitStatus::Signaled(dead, _, _) = status {
            if dead.as_raw() != leader && dead.as_raw() != tid {
                slot.tasks.remove(dead.as_raw());
            }
        }
        let held = slot.tasks.get_mut(tid)?.held.take()?;
        self.report_task_stop(tid, held).ok()
    }

    /// The step-off of breakpoint `bp_id` gave up with thread `tid` in `status`, a signal
    /// stop still on `addr`: signals kept stopping its retries before the instruction ran
    /// (#693). Re-planted now, int3 would be under the thread: the handler of the signal
    /// it takes on resume would return onto it, or the resume itself run into it, and the
    /// hit already reported would be reported again. Nothing may resume past it either,
    /// with the breakpoint lifted for the other threads. So the original byte stays, the
    /// re-arm stays pending, and a stop is reported in place of the resume: the one held
    /// during the retries, else `status` (its signal delivered on the next resume as
    /// usual). The next `continue` or `step` steps off again, with a fresh set of retries.
    /// `later`, the pass-through signal the retries kept, goes back to the thread.
    fn report_unfinished_step_off(
        &mut self,
        bp_id: u64,
        tid: i32,
        addr: u64,
        later: Option<Signal>,
        later_si: Option<SigInfo>,
        status: WaitStatus,
    ) -> Result<Option<StopReason>> {
        let tgid = self.require_live_pid()?.as_raw();
        if let Some(sig) = later {
            requeue_signal_with(tgid, tid, sig, later_si);
        }
        let policy = self.active_slot()?.signal_policy.clone();
        let petard_pid = self.active_slot()?.tasks.petard_pid;
        let held = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| t.held.take().map(|held| (held, t.held_t_ns)));
        let stop = match held {
            Some((held, seen)) => {
                // `status`'s signal goes back to the thread, unless it is dropped
                // (`pass: false`) or a SIGSTOP of Petard's own.
                if let WaitStatus::Stopped(_, sig) = status {
                    let si = ptrace::getsiginfo(Pid::from_raw(tid))
                        .ok()
                        .map(SigInfo::from);
                    let own_stop =
                        sig == Signal::SIGSTOP && !threads::is_foreign_sigstop(si, petard_pid);
                    let dropped = !policy.stops(sig) && !policy.passes(sig);
                    if !own_stop && !dropped {
                        requeue_signal_with(tgid, tid, sig, si);
                    }
                }
                self.last_stop_at = (seen, true);
                held
            }
            None => status,
        };
        self.active_slot_mut()?.pending_rearm = Some((bp_id, tid));
        self.sync_ir_breakpoints();
        let mut reason = self.report_task_stop(tid, stop)?;
        let note = format!(
            "signals kept stopping the step-off of breakpoint {bp_id} before its \
             instruction at {addr:#x} ran: the breakpoint stays lifted, and the next \
             `continue` or `step` steps off again"
        );
        reason.note = Some(match reason.note.take() {
            Some(n) => format!("{n} {note}"),
            None => note,
        });
        Ok(Some(reason))
    }

    /// The step-off of breakpoint `bp_id` stopped thread `tid` with a fault: report it
    /// as a signal stop, delivered on the next resume. A fault before the instruction
    /// ran (RIP still on `addr`) keeps the original byte in place and the re-arm
    /// pending, so the instruction re-executes intact; otherwise int3 goes back now.
    fn report_step_off_fault(
        &mut self,
        bp_id: u64,
        tid: i32,
        addr: u64,
        later: Option<Signal>,
        later_si: Option<SigInfo>,
        status: WaitStatus,
    ) -> Result<Option<StopReason>> {
        let pid = self.require_live_pid()?;
        let rip = get_user_regs(Pid::from_raw(tid))
            .ok()
            .and_then(|r| r.get("rip").and_then(|v| v.as_u64()));
        let instruction_ran = rip != Some(addr);
        // `deliver` holds the fault now. Queue the pass-through signal the step-off took
        // again: the thread takes it after the fault (a resume from the stop at a
        // handler's entry cannot inject it).
        if let Some(sig) = later {
            requeue_signal_with(pid.as_raw(), tid, sig, later_si);
        }
        let slot = self.active_slot_mut()?;
        if !instruction_ran {
            slot.pending_rearm = Some((bp_id, tid));
        }
        let rearm = instruction_ran
            && slot
                .breakpoints
                .get_mut(&bp_id)
                .map(|bp| bp.enabled = true)
                .is_some();
        // While a vfork child shares the memory, `end_vfork` plants it. In guarded
        // memory only while it is still code (#878).
        let (lifted, via) = (slot.int3_lifted(), slot.mem_task());
        if rearm && !lifted {
            let gate = self.int3_gate(pid.as_raw());
            self.plant_guarded_int3(via, gate.as_ref(), bp_id, addr)
                .map_err(|e| self.escalate_gone(e))?;
            self.finish_int3_pass();
        }
        self.sync_ir_breakpoints();
        self.report_task_stop(tid, status).map(Some)
    }
}
