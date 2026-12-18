// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Single-stepping one thread: `step`, `step_over`, landing on breakpoints
//! and watchpoints.

use super::*;

impl DebugSession {
    /// `step {timeout_ms}`: the step's wait for its thread is bounded (#722). A step that
    /// runs a system call that blocks (a read of an empty pipe, a long sleep) would wait
    /// for as long as the call does; past `timeout`, Petard stops the thread with a
    /// SIGSTOP and reports a `timeout` stop. The call restarts when the thread resumes.
    pub fn step_with(&mut self, timeout: Option<Duration>) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?.as_raw();
        self.memory.resumed(pid);
        let started = Instant::now();
        let out = self.step_inner(timeout).map(|mut reason| {
            // A SIGSTOP of Petard's still queued to a thread the step left stopped (#930):
            // the all-stop's, queued to a thread that was at a syscall-entry stop, which
            // could not take it then, and the step ran that call to its exit, past which
            // it is still queued. Taken now, as after a `continue` (#676), so a user's
            // SIGSTOP sent to that thread does not merge into it. Not after a timeout: the
            // bound's SIGSTOP stays queued for the call's restart.
            if reason.kind != "timeout" {
                self.take_own_queued_sigstops();
            }
            if reason.kind == "timeout" {
                reason.timeout_ms = timeout.map(|t| t.as_millis() as u64);
                reason.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                reason.thread_summary = self.thread_summary();
                (reason.idle, reason.wakes_by_itself) = reason
                    .thread_summary
                    .as_ref()
                    .map_or((None, None), Self::idle_of);
            }
            // One maps read per step: the stop's annotation and its instruction share
            // it (#685).
            let (reason, regions) = self.annotate_stop_in(reason, pid);
            let insn = reason
                .pc
                .and_then(|pc| self.instruction_at(pc, regions.as_deref()));
            let mut out = serde_json::json!({ "stop_reason": reason });
            if let Some(insn) = insn {
                out["instruction"] = insn;
            }
            out
        });
        self.mem_settle(pid, &out);
        out
    }

    /// `{addr_hex, bytes, text}` of the instruction at `pc`, planted int3s read as
    /// their original bytes, as `disassemble` shows them (#668). `regions`: the
    /// target's mappings already read for the stop, read afresh when `None`. `None`
    /// when the code cannot be read or does not decode.
    fn instruction_at(
        &mut self,
        pc: u64,
        regions: Option<&[memory::MemRegion]>,
    ) -> Option<serde_json::Value> {
        self.active_pid?;
        let len = crate::disasm::MAX_INSN_LEN;
        let bytes = match regions {
            Some(regions) => self.read_code_unpatched_in(regions, pc, len),
            None => self.read_code_unpatched(pc, len),
        }
        .ok()?;
        let insn = crate::disasm::decode(&bytes, pc, 1).into_iter().next()?;
        (!insn.invalid).then(|| {
            serde_json::json!({
                "addr_hex": format!("0x{:x}", insn.addr),
                "bytes": insn.bytes_hex(),
                "text": insn.text,
            })
        })
    }

    /// The stop a step ends at, before `annotate_stop`.
    fn step_inner(&mut self, timeout: Option<Duration>) -> Result<StopReason> {
        let pid = self.require_live_pid()?;
        // A kill since the last stop (#582): its exit stops and deaths come first.
        if let Some(reason) = self.settle_reports()? {
            return Ok(reason);
        }
        if self.group_ending() {
            self.active_slot_mut()?.pending_rearm = None;
            if let Some(reason) = self.report_held_stop() {
                return reason;
            }
        }
        let tid = self.active_slot()?.tasks.current;
        let pending = self.active_slot().map(|s| s.pending_rearm).unwrap_or(None);
        let mut stepped_off = None;
        if pending.is_some_and(|(_, t)| t == tid) {
            stepped_off = Some(self.step_past_pending_rearm()?);
        }
        // A system call instruction stepped off only to its syscall-entry stop (a signal
        // came first, #631): the step goes on through the call below, as a step over a
        // `syscall` does.
        let entered_call = matches!(stepped_off, Some(None))
            && self.active_slot().is_ok_and(|s| s.tasks.current == tid)
            && at_syscall_entry_stop(tid);
        if let Some(stepped_off) = stepped_off.filter(|_| !entered_call) {
            let mut reason = match stepped_off {
                Some(reason) => reason,
                // On the current thread: the leader once a worker exec'd during the step.
                None => StopReason {
                    kind: "step".into(),
                    signal: Some("SIGTRAP".into()),
                    tid: Some(self.active_slot().map_or(tid, |s| s.tasks.current)),
                    ..Default::default()
                },
            };
            // The step-off can land on the next armed site (`tick` and `tick+1`).
            if self.active_pid.is_some() {
                self.take_step_landing(&mut reason)?;
                self.settle_step_landing(&mut reason)?;
            }
            mark_plain_step(&mut reason);
            if self.active_pid.is_some() {
                self.sync_ir_process("stopped");
            }
            return Ok(reason);
        }
        // At the process's exit stop, or the leader's own: stepping would wait forever,
        // because the leader's end is only reported once every other (stopped) thread
        // is reaped. The same goes for a thread already past its exit stop, and for any
        // thread once the process is ending. Finish the exit as `continue` does instead.
        let exiting = self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.exiting && (t.group_exit || tid == pid.as_raw()) || t.dying());
        if exiting || self.group_ending() {
            return self.cont_inner(None);
        }
        // Another thread sits on a restored breakpoint site: re-plant it first. A fault
        // there is reported in place of this step.
        if let Some(reason) = self.step_past_pending_rearm()? {
            return Ok(reason);
        }
        // The selected thread already stopped while another stop was being reported:
        // report that stop instead of stepping from it, as `continue` does.
        let held = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| t.held.take());
        if let Some(status) = held {
            return self.report_task_stop(tid, status);
        }
        // A call Petard's own SIGSTOP ended with EINTR is restarted by this step (#907).
        self.own_stop_eintr_as_restart(tid);
        // A call this step restarts onto a breakpoint site (a bounded step's, a
        // timeout's) is no hit (#901): entered from the original byte, or run under RF.
        if let Some(reason) = self.step_into_restarted_call_of(tid)? {
            return Ok(reason);
        }
        // A signal that came first was held for reporting (a program signal with
        // `stop: true`, #901): report it as above, without resuming; the int3 is back
        // and the call not restarted yet.
        let held = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| t.held.take());
        if let Some(status) = held {
            return self.report_task_stop(tid, status);
        }
        self.pass_restarted_hw_sites(&[tid]);
        self.apply_breakpoints_except_rip(Pid::from_raw(tid))
            .map_err(|e| self.escalate_gone(e))?;
        // The system call instruction this step runs, if it runs one: the one at RIP, or
        // the one just before it at a syscall-entry stop (the call entered, not run).
        let rip = get_user_regs(Pid::from_raw(tid))
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let syscall_insn = if at_syscall_entry_stop(tid) {
            rip.and_then(|r| r.checked_sub(SYSCALL_INSN_LEN))
        } else {
            rip.filter(|&r| self.syscall_insn_at(r))
        };
        // Bounded (#722): only a system call can keep a single step from ending.
        self.step_deadline = timeout.map(|t| Instant::now() + t);
        self.step_timed_out = None;
        let end = self.single_step_task(tid);
        self.step_deadline = None;
        let end = end?;
        if let Some(stopped) = self.step_timed_out.take() {
            let mut reason = self.timeout_reason(stopped);
            reason.note = Some(format!(
                "the step did not end within timeout_ms: thread {stopped} is blocked in a \
                 system call (thread_summary), so Petard stopped it with SIGSTOP. The call \
                 is made again when the thread resumes (its pc is on or just past the \
                 system call instruction), without an EINTR the program would see: step or \
                 continue again (with a longer timeout_ms) to let it run"
            ));
            return Ok(reason);
        }
        let end = match syscall_insn {
            Some(insn) => self.absorb_syscall_step_trap(end, insn)?,
            None => end,
        };
        Ok(match self.step_end_reason(pid, end)? {
            Some(mut reason) => {
                self.take_step_landing(&mut reason)?;
                self.settle_step_landing(&mut reason)?;
                mark_plain_step(&mut reason);
                reason
            }
            None => {
                // The stepped thread ended alone (pthread_exit); the others stay stopped.
                self.note_lone_exit(tid);
                StopReason {
                    kind: "thread_exited".into(),
                    tid: Some(tid),
                    ..Default::default()
                }
            }
        })
    }

    /// A step (or a step-off) of thread `reason.tid` stopped it with RIP on an armed
    /// software breakpoint site, before the instruction under the int3 ran (#596): the
    /// `call` into a function, a signal handler's entry, the instruction after a
    /// `syscall`, the next site after a step-off. That is a hit of the site, as in gdb
    /// and lldb: every software id there counts once, the original byte goes back and
    /// the step-off is left pending, so the next `step` or `continue` runs that
    /// instruction once and re-plants int3 without counting the hit again.
    ///
    /// An enabled hardware execute breakpoint there counts that hit too (#578), and the
    /// thread's RF flag is set, as the CPU leaves it after that breakpoint's own trap:
    /// the instruction then runs without tripping it again, even when the step-off is
    /// dropped (the software ids removed meanwhile).
    ///
    /// A plain step (`step`, or `signal` SIGTRAP of any si_code) becomes the hit's stop,
    /// evaluated by `settle_step_landing`. A data watchpoint the same step met stays the
    /// stop reported: the site's ids that would stop join its `also_hit`.
    fn take_step_landing(&mut self, reason: &mut StopReason) -> Result<()> {
        let watch = match reason.kind.as_str() {
            "step" | "signal" => false,
            "watchpoint" => true,
            _ => return Ok(()),
        };
        let Some(tid) = reason.tid else {
            return Ok(());
        };
        if reason.landed || reason.signal.as_deref() != Some("SIGTRAP") {
            return Ok(());
        }
        // The watch trap named the hardware execute breakpoint there and took the hit
        // already, the int3 site's too (#607). A single-step trap names only the watch
        // on the CPUs tested, leaving that breakpoint to fire on the next resume.
        if let Some((&hw, rest)) = reason.exec_hits.split_first() {
            let hit = StopReason {
                kind: "hardware_breakpoint".into(),
                signal: reason.signal.clone(),
                breakpoint_id: Some(hw),
                also_hit: (!rest.is_empty()).then(|| rest.to_vec()),
                tid: Some(tid),
                landed: true,
                ..Default::default()
            };
            return self.join_landing_to_watch(reason, hit);
        }
        if !self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.stopped && !t.exiting)
        {
            return Ok(());
        }
        let tp = Pid::from_raw(tid);
        let Ok(mut regs) = get_user_regs(tp) else {
            return Ok(());
        };
        let Some(rip) = regs.get("rip").and_then(Value::as_u64) else {
            return Ok(());
        };
        let Some(ids) = self.merge_software_site(tp, rip)? else {
            return Ok(());
        };
        // Every hardware id there counts too (#646); the lowest is reported.
        let hw_ids = self
            .active_slot_mut()
            .map(|slot| slot.count_hw_exec_hit(rip))
            .unwrap_or_default();
        let hw = hw_ids.first().copied();
        if hw.is_some() {
            if let Some(flags) = regs.get("eflags").and_then(Value::as_u64) {
                regs["eflags"] = serde_json::json!(flags | EFLAGS_RF);
                if let Err(e) = set_user_regs(tp, &regs) {
                    tracing::warn!(tid, rip, "landing: could not set RF: {e:#}");
                }
            }
        }
        self.sync_ir_breakpoints();
        let (kind, first, also_hit) = match hw {
            Some(hw) => {
                let mut also = hw_ids[1..].to_vec();
                also.extend(ids);
                ("hardware_breakpoint", hw, Some(also))
            }
            None => ("breakpoint", ids[0], None),
        };
        if !watch {
            reason.kind = kind.into();
            reason.breakpoint_id = Some(first);
            reason.also_hit = also_hit;
            reason.siginfo = None;
            reason.landed = true;
            return Ok(());
        }
        let hit = StopReason {
            kind: kind.into(),
            signal: reason.signal.clone(),
            breakpoint_id: Some(first),
            also_hit,
            tid: Some(tid),
            landed: true,
            ..Default::default()
        };
        self.join_landing_to_watch(reason, hit)
    }

    /// A step's watchpoint stop `reason` also took landing hit `hit` (#596, #607):
    /// evaluate its ids; the stopping ones join the watch stop's `also_hit`.
    fn join_landing_to_watch(
        &mut self,
        reason: &mut StopReason,
        mut hit: StopReason,
    ) -> Result<()> {
        self.settle_step_landing(&mut hit)?;
        if let Some(id) = hit.breakpoint_id {
            let mut stops = vec![id];
            stops.extend(hit.also_hit.into_iter().flatten());
            stops.extend(reason.also_hit.take().into_iter().flatten());
            stops.sort_unstable();
            stops.dedup();
            reason.also_hit = Some(stops);
        }
        if hit.logged.is_some() {
            reason.logged = hit.logged;
        }
        Ok(())
    }

    /// A step that landed on an armed software breakpoint site (#596) took that hit
    /// (`take_step_landing`, or a hardware stop there that merged it); evaluate its ids
    /// as `continue` does. A stopping id is the
    /// reported breakpoint (`also_hit`: the others); when none would stop (false
    /// conditions, log actions) the step is reported as a plain step, its log rows
    /// written. Either way the hit is counted once and the step-off stays pending.
    fn settle_step_landing(&mut self, reason: &mut StopReason) -> Result<()> {
        if !std::mem::take(&mut reason.landed) {
            return Ok(());
        }
        let mut rows = 0u64;
        let verdict = self.auto_resume(reason, &mut rows)?;
        let skipped = matches!(verdict, AutoResume::Skipped);
        let scoped = matches!(verdict, AutoResume::ScopedOut);
        if !matches!(verdict, AutoResume::Stop) {
            reason.kind = "signal".into();
            reason.breakpoint_id = None;
            reason.also_hit = None;
            let tid = self.active_slot()?.tasks.current;
            reason.siginfo = self
                .active_slot()?
                .tasks
                .get(tid)
                .and_then(|t| t.siginfo)
                .map(|si| si.to_json());
        }
        if rows > 0 || skipped || scoped {
            let mut info = serde_json::json!({
                "logged_hits": rows,
                "condition_false_hits": u64::from(skipped),
                "details": "hit_summary",
            });
            if scoped {
                info["scoped_skips"] = serde_json::json!(1);
            }
            reason.logged = Some(info);
        }
        Ok(())
    }

    /// Thread `tid` ended by itself during a step. A worker leaves the table; the leader
    /// stays, dying, as a zombie whose end is reaped with the process's.
    pub(super) fn note_lone_exit(&mut self, tid: i32) {
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        if tid != slot.pid.as_raw() {
            slot.tasks.remove(tid);
        } else if let Some(t) = slot.tasks.get_mut(tid) {
            t.exit_seen = true;
            t.stopped = false;
        }
    }

    /// The stop to report for how a step ended: the process's end (the leader's, or a
    /// worker's death that took the group with it, #541), a held exit stop that ends the
    /// process (#582), or the stepped thread's stop. `None`: the stepped thread ended on
    /// its own and the rest of the process lives on (`note_lone_exit`).
    pub(super) fn step_end_reason(&mut self, pid: Pid, end: StepEnd) -> Result<Option<StopReason>> {
        let (tid, status) = match end {
            StepEnd::Gone(status) => return Ok(Some(self.process_gone_reason(status))),
            StepEnd::HeldExit => {
                return self
                    .report_held_process_exit(WaitStatus::StillAlive)
                    .map(Some)
                    .ok_or_else(|| anyhow!("internal: the held exit stop could not be reported"));
            }
            StepEnd::Exec(_) => bail!("internal: exec not absorbed by the step"),
            StepEnd::LeaderExited => return Ok(None),
            StepEnd::Stopped(tid, status) => (tid, status),
        };
        Ok(match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if self.group_dying_after(tid, status) {
                    Some(self.reap_dying_group(pid, status))
                } else {
                    None
                }
            }
            other => Some(self.report_task_stop(tid, other)?),
        })
    }

    /// A single-step over the system call instruction at `insn` ended in a signal the
    /// kernel raised during the call (#642): seccomp's SECCOMP_RET_TRAP SIGSYS, queued
    /// at syscall entry. The step's own trap (a SIGTRAP the kernel forces, unblocked, at
    /// syscall exit) is then still pending behind it, and the next resume would report
    /// it as a stray `signal SIGTRAP` at the handler's entry. It is taken now: the
    /// thread leaves the signal's delivery stop without the signal, and the pending trap
    /// stops it again before any of its code runs. The signal is still the stop
    /// reported, with its siginfo (`held_siginfo`), and the next resume injects it from
    /// the trap's stop as from its own (`restore_siginfo`).
    ///
    /// Only when the call ran (RIP past `insn`) and SIGTRAP is pending and unblocked: a
    /// signal taken before the call (RIP still on `insn`) has no step trap behind it,
    /// and a blocked SIGTRAP the program raised is no step trap and would not stop the
    /// thread, which would run on into the call (#650 review).
    fn absorb_syscall_step_trap(&mut self, end: StepEnd, insn: u64) -> Result<StepEnd> {
        let StepEnd::Stopped(tid, status @ WaitStatus::Stopped(_, sig)) = end else {
            return Ok(end);
        };
        let tp = Pid::from_raw(tid);
        let rip_of = |tp| {
            get_user_regs(tp)
                .ok()
                .and_then(|r| r.get("rip").and_then(Value::as_u64))
        };
        let at = rip_of(tp);
        if sig == Signal::SIGTRAP
            || at != Some(insn + SYSCALL_INSN_LEN)
            || !thread_signal_pending(tid, libc::SIGTRAP)
            || signal_blocked(tid, libc::SIGTRAP)
        {
            return Ok(end);
        }
        // Only a kernel-raised signal (si_code > 0) is dequeued ahead of the trap; a sent
        // one would have come after it, and the step would have ended at the trap.
        let Some(si) = ptrace::getsiginfo(tp)
            .ok()
            .map(SigInfo::from)
            .filter(|si| si.signo() == sig.as_i32() && si.code() > 0)
        else {
            return Ok(end);
        };
        self.ptrace_step(tid, None, StepHow::Insn)?;
        // The pending, unblocked trap stops the thread at once. Should nothing come, it
        // is stopped with a SIGSTOP of Petard's, so the wait stays bounded.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut sent_stop = false;
        let waited = if self.syscall_step_trap_timeout_forced() {
            None
        } else {
            self.wait_step_until(tid, Some(deadline))?
        };
        let next = match waited {
            Some(next) => next,
            None => {
                tracing::warn!(tid, "step over a syscall: no step trap came; stopping it");
                // A task in another thread group is named with its own tgid (#810).
                let tgid = self.active_slot()?.tgid_of_task(tid);
                // SAFETY: tgkill takes plain integers.
                unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, libc::SIGSTOP) };
                sent_stop = true;
                self.wait_step(tid)?
            }
        };
        let landed = matches!(next, StepEnd::Stopped(t, _) if t == tid) && rip_of(tp) == at;
        let taken = match next {
            StepEnd::Stopped(_, WaitStatus::Stopped(_, Signal::SIGTRAP)) if landed => {
                !siginfo::is_sent_trap(ptrace::getsiginfo(tp).ok().map(SigInfo::from))
            }
            // Our own SIGSTOP, nothing else having come.
            StepEnd::Stopped(_, WaitStatus::Stopped(_, Signal::SIGSTOP)) if landed => {
                std::mem::take(&mut sent_stop)
            }
            _ => false,
        };
        if taken {
            // DR6.BS of that trap must not classify a later stop.
            if let Ok(dr6) = peek_debug_reg(tp, 6) {
                if dr6 & DR6_BS != 0 {
                    let _ = poke_debug_reg(tp, 6, dr6 & !DR6_BS);
                }
            }
            if let Some(task) = self.active_slot_mut()?.tasks.get_mut(tid) {
                task.held_siginfo = Some(si);
                // A SIGSTOP of ours still queued (the trap came first) is absorbed later.
                task.sigstop_pending |= sent_stop;
            }
            return Ok(StepEnd::Stopped(tid, status));
        }
        // Something else came first. The signal goes back to the thread, to be taken
        // after that stop. A kernel-raised siginfo (si_code > 0) cannot be queued again
        // by another process: it goes as a plain tgkill (SI_TKILL), its fields lost.
        tracing::debug!(
            tid,
            ?sig,
            "step over a syscall: another stop before the trap"
        );
        let tgid = self.active_slot()?.pid.as_raw();
        requeue_signal_with(tgid, tid, sig, Some(si));
        if sent_stop {
            if let Some(task) = self.active_slot_mut()?.tasks.get_mut(tid) {
                task.sigstop_pending = true;
            }
        }
        // That stop is handled as the step's own (exit stops, events, stale SIGSTOPs).
        self.step_loop(tid, StepHow::Insn, Some(next))
    }

    /// A test forces the timeout of `absorb_syscall_step_trap` for this target
    /// (`SYSCALL_STEP_TRAP_TIMEOUT_FOR`).
    fn syscall_step_trap_timeout_forced(&self) -> bool {
        #[cfg(test)]
        {
            let forced = *SYSCALL_STEP_TRAP_TIMEOUT_FOR
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            forced.is_some_and(|pid| self.active_slot().is_ok_and(|s| s.pid.as_raw() == pid))
        }
        #[cfg(not(test))]
        false
    }

    /// Single-step one task while the others stay stopped. Bookkeeping stops (a clone
    /// during the step, an exec, our own stale SIGSTOP) re-issue the step. Once a worker
    /// execs, the leader's pid names it (`StepEnd::Stopped` says which tid stopped).
    fn single_step_task(&mut self, tid: i32) -> Result<StepEnd> {
        self.step_task(tid, StepHow::Insn)
    }

    /// `single_step_task`, or with `StepHow::ToSyscallEntry` a PTRACE_SYSCALL that ends
    /// at the next syscall-entry stop (its `WaitStatus::PtraceSyscall`).
    ///
    /// A single-step makes no syscall stops, so with the sandbox audit on a system call
    /// instruction it runs is audited here, from the call before the step and rax after
    /// (#492): `step`, `step_over`, `step_out` and `run_to` all step through this.
    pub(super) fn step_task(&mut self, tid: i32, how: StepHow) -> Result<StepEnd> {
        let audited = match how {
            StepHow::Insn => self.audit_step_probe(tid),
            StepHow::ToSyscallEntry => None,
        };
        let end = self.step_task_unaudited(tid, how)?;
        if let Some(call) = audited {
            self.audit_step_result(tid, call, &end);
        }
        Ok(end)
    }

    fn step_task_unaudited(&mut self, tid: i32, how: StepHow) -> Result<StepEnd> {
        self.note_restart_block(tid);
        let deliver = self.active_slot_mut()?.tasks.get_mut(tid).and_then(|task| {
            task.wchan_before_stop = None;
            task.signal_pc = None;
            task.resumes += 1;
            let (sig, si) = task.take_resume_signal()?;
            restore_siginfo(tid, sig, si);
            Some(sig)
        });
        // A handler's frame must not carry RF set for a restart onto a hardware
        // breakpoint (#901).
        self.drop_restart_rf_for_handler(tid, deliver);
        self.ptrace_step(tid, deliver, how)?;
        self.step_loop(tid, how, None)
    }

    /// The rest of `step_task` once `tid` was resumed: wait for its stop and re-issue
    /// the step past bookkeeping stops. `first`: a stop already waited for, handled as
    /// the first one the wait would have returned.
    fn step_loop(&mut self, tid: i32, how: StepHow, mut first: Option<StepEnd>) -> Result<StepEnd> {
        let leader = self.active_slot()?.pid.as_raw();
        let mut tid = tid;
        // The SIGSTOP Petard sent at the step's bound (#722): its stop ends the step.
        let mut bound_stop_sent = false;
        loop {
            let got = match (first.take(), self.step_deadline) {
                (Some(end), _) => end,
                (None, None) => self.wait_step(tid)?,
                (None, Some(deadline)) => match self.wait_step_until(tid, Some(deadline))? {
                    Some(end) => end,
                    None => {
                        self.stop_timed_out_step(tid)?;
                        bound_stop_sent = true;
                        self.wait_step(tid)?
                    }
                },
            };
            let status = match got {
                StepEnd::Stopped(_, status) => status,
                // The worker's exec is absorbed as `continue` absorbs one; the leader's
                // tid now names it, and it steps on in the new image as the leader would.
                StepEnd::Exec(new_tid) => {
                    tid = new_tid;
                    self.ptrace_step(tid, None, how)?;
                    continue;
                }
                end => return Ok(end),
            };
            match status {
                // The step ran `exit_group` (or the thread's own exit): its exit stop.
                WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                    if self.track_ptrace_event(tid, libc::PTRACE_EVENT_EXIT) {
                        return Ok(StepEnd::Stopped(tid, status));
                    }
                    // Another thread's exit stop already ends the process (#582). Stepped
                    // on, this one becomes a zombie that is only reaped after that thread:
                    // it stays in its exit stop and the held one is reported.
                    if self.active_slot()?.tasks.held_process_exit().is_some() {
                        return Ok(StepEnd::HeldExit);
                    }
                }
                WaitStatus::PtraceEvent(_, _, event) => {
                    self.track_ptrace_event(tid, event);
                }
                WaitStatus::PtraceSyscall(_) if how == StepHow::ToSyscallEntry => {
                    // The call's entry, for the sandbox audit: its exit stop, after the
                    // resume, judges it (#492).
                    self.audit_syscall_stop(tid);
                    return Ok(StepEnd::Stopped(tid, status));
                }
                WaitStatus::PtraceSyscall(_) => {}
                WaitStatus::Stopped(_, Signal::SIGSTOP)
                    if self
                        .active_slot()?
                        .tasks
                        .get(tid)
                        .is_some_and(|x| x.sigstop_pending) =>
                {
                    if let Some(x) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        x.sigstop_pending = false;
                    }
                    if std::mem::take(&mut bound_stop_sent) {
                        self.step_timed_out = Some(tid);
                        return Ok(StepEnd::Stopped(tid, status));
                    }
                    // Someone else's SIGSTOP that ours merged into (#614) ends the step.
                    if self.merged_sigstop_is_foreign(tid)? {
                        return Ok(StepEnd::Stopped(tid, status));
                    }
                }
                WaitStatus::Stopped(_, Signal::SIGSTOP)
                    if self.gate.on_stop(leader, true) == StopDisposition::Stale => {}
                // The bound's SIGSTOP interrupted the call (#722): the step's trap, taken
                // at the call's return to user mode, comes before it (a synchronous
                // signal is dequeued first), with the call's restart still to be made
                // (rax -ERESTART*). The SIGSTOP stays queued, for the next resume.
                WaitStatus::Stopped(_, Signal::SIGTRAP)
                    if bound_stop_sent
                        && (call_awaits_restart(tid) || self.eintr_as_restart(tid)) =>
                {
                    self.step_timed_out = Some(tid);
                    return Ok(StepEnd::Stopped(tid, status));
                }
                other => return Ok(StepEnd::Stopped(tid, other)),
            }
            self.ptrace_step(tid, None, how)?;
        }
    }

    /// The step of `tid` passed its bound (`step_deadline`, #722): stop the thread with a
    /// SIGSTOP of Petard's, sent to it alone and noted as Petard's (`sigstop_pending`).
    /// The step's wait goes on: that SIGSTOP's stop ends the step as a timeout
    /// (`step_timed_out`); a stop that comes first (the step's trap, an exit, another
    /// signal) is the step's own, the SIGSTOP left for the next resume to absorb.
    fn stop_timed_out_step(&mut self, tid: i32) -> Result<()> {
        self.step_deadline = None;
        // A task in another thread group is named with its own tgid (#810).
        let tgid = self.active_slot()?.tgid_of_task(tid);
        // Where it waits, for `thread_summary`, as for a timed-out `continue`.
        let wchan = read_wchan(tgid, tid);
        // SAFETY: tgkill takes plain integers.
        let sent = unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, libc::SIGSTOP) } == 0;
        if let Some(task) = self.active_slot_mut()?.tasks.get_mut(tid) {
            task.sigstop_pending |= sent;
            task.wchan_before_stop = wchan;
        }
        Ok(())
    }

    /// Thread `tid`, stopped after a call that a signal of Petard's ended with `-EINTR`
    /// (#722, #907): a call the kernel does not restart after any signal, even a stop
    /// (`epoll_wait`, `epoll_pwait`, `sigtimedwait`, ...), which the program would not
    /// have seen fail without Petard. Its RAX becomes `-ERESTARTNOHAND`, RIP and
    /// `orig_rax` untouched, and the kernel decides at the resume exactly as for a call
    /// it restarts itself: with no handler to run the call is made anew (RIP back onto
    /// the instruction, RAX its number); a handler of a signal the program gets meanwhile
    /// runs and the call returns EINTR, as it would natively. True when it was set.
    ///
    /// A call made anew waits its whole timeout again (an `epoll_wait` of 1000 ms waits
    /// 1000 ms more). So a call with a timeout is noted (`Task::petard_restart`, #907),
    /// with when Petard first stopped the thread in it: the resume ends it as timed out
    /// once that timeout has passed (`finish_petard_restart`).
    pub(super) fn eintr_as_restart(&mut self, tid: i32) -> bool {
        let tp = Pid::from_raw(tid);
        let Ok(mut regs) = read_user_regs(tp) else {
            return false;
        };
        if regs.rax as i64 != -(libc::EINTR as i64) || (regs.orig_rax as i64) < 0 {
            return false;
        }
        let Some(insn) = regs.rip.checked_sub(SYSCALL_INSN_LEN) else {
            return false;
        };
        if !self.syscall_insn_at(insn) {
            return false;
        }
        let timeout = self.call_timeout(tid, &regs);
        regs.rax = ERESTARTNOHAND as u64;
        if write_user_regs(tp, &regs).is_err() {
            return false;
        }
        let call = (
            regs.rip,
            regs.orig_rax,
            regs.rsp,
            [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
        );
        let now = Instant::now();
        if let Some(t) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.tasks.get_mut(tid))
        {
            t.petard_restart = timeout.map(|(timeout, timed_out)| {
                // The same call when it was resumed into its restart less than its
                // timeout ago: it cannot have timed out and been made again since.
                let same = t.petard_restart.filter(|r| {
                    r.call == call && r.resumed.is_some_and(|at| now.duration_since(at) < timeout)
                });
                threads::PetardRestart {
                    call,
                    timeout,
                    timed_out,
                    first_stop: same.map_or(now, |r| r.first_stop),
                    resumed: None,
                }
            });
        }
        true
    }

    /// The timeout of the call thread `tid` (registers `regs`) is blocked in, and what it
    /// returns when that passes, for a call the kernel starts its timeout again when it is
    /// made anew (#907): `epoll_wait`, `epoll_pwait` (milliseconds), and on x86_64
    /// `epoll_pwait2`, `rt_sigtimedwait`, `semtimedop` (a timespec). `None` for no
    /// timeout (-1, NULL), an unreadable one, or any other call.
    fn call_timeout(&self, tid: i32, regs: &libc::user_regs_struct) -> Option<(Duration, i64)> {
        let shadow = self.breakpoint_shadow();
        let call = interrupted_syscall_of(tid, regs, None, &shadow)?.call;
        let ms = |v: u64| u64::try_from(v as i32).ok().map(Duration::from_millis);
        let x86_64 = call.abi == syscalls::Abi::X86_64;
        let eagain = -i64::from(libc::EAGAIN);
        match call.name()? {
            "epoll_wait" | "epoll_pwait" => Some((ms(call.args[3])?, 0)),
            "epoll_pwait2" if x86_64 => Some((self.timespec_at(call.args[3])?, 0)),
            "semtimedop" if x86_64 => Some((self.timespec_at(call.args[3])?, eagain)),
            "rt_sigtimedwait" if x86_64 => Some((self.timespec_at(call.args[2])?, eagain)),
            _ => None,
        }
    }

    /// The 64-bit `struct timespec` at `addr` in the target, `None` for NULL, an
    /// unreadable or an invalid one.
    fn timespec_at(&self, addr: u64) -> Option<Duration> {
        if addr == 0 {
            return None;
        }
        let via = self.active_slot().ok()?.mem_task();
        let mut ts = [0u8; 16];
        read_proc_mem(via, addr, &mut ts).ok()?;
        let secs = u64::try_from(i64::from_le_bytes(ts[..8].try_into().ok()?)).ok()?;
        let nsec = u32::try_from(i64::from_le_bytes(ts[8..].try_into().ok()?)).ok()?;
        (nsec < 1_000_000_000).then(|| Duration::new(secs, nsec))
    }

    /// Before thread `tid` is resumed (#907): a call Petard is restarting
    /// (`Task::petard_restart`) whose own timeout has passed since Petard first stopped
    /// the thread in it is ended as timed out instead (rax 0, or `-EAGAIN`; no restart),
    /// a result the call could have had; otherwise the resume is noted. Repeated
    /// timeouts then never keep such a call from returning.
    fn finish_petard_restart(&mut self, tid: i32) {
        let Some(r) = self
            .active_slot()
            .ok()
            .and_then(|s| s.tasks.get(tid))
            .filter(|t| t.stopped)
            .and_then(|t| t.petard_restart)
        else {
            return;
        };
        let tp = Pid::from_raw(tid);
        let Ok(mut regs) = read_user_regs(tp) else {
            return;
        };
        let call = (
            regs.rip,
            regs.orig_rax,
            regs.rsp,
            [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
        );
        if regs.rax as i64 != ERESTARTNOHAND || call != r.call {
            return;
        }
        let now = Instant::now();
        let done = now.duration_since(r.first_stop) >= r.timeout;
        if done {
            regs.rax = r.timed_out as u64;
            if write_user_regs(tp, &regs).is_err() {
                return;
            }
            tracing::debug!(
                tid,
                "call past its own timeout under Petard's stops: timed out"
            );
        }
        if let Some(t) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.tasks.get_mut(tid))
        {
            t.petard_restart = (!done).then_some(threads::PetardRestart {
                resumed: Some(now),
                ..r
            });
        }
    }

    /// As thread `tid` resumes from a stop with `regs`, `deliver` its signal (#1012): the
    /// call Petard is restarting (`Task::petard_restart`) is over unless this resume
    /// makes it anew, from that call with `-ERESTARTNOHAND` and no handler of the
    /// program's to run first (which ends it with EINTR). Its note goes, so the next call
    /// the program makes with the same arguments from the same frame (a loop's) is a new
    /// one, its timeout counted from its own start: kept, a stop of Petard's in that call
    /// took its timeout for passed and ended it with 0, while a signal the program got
    /// meanwhile ran its handler without the EINTR it would see natively.
    pub(super) fn end_petard_restart_unless_into(
        &mut self,
        tid: i32,
        regs: Option<&libc::user_regs_struct>,
        deliver: Option<Signal>,
    ) {
        let Some(r) = self
            .active_slot()
            .ok()
            .and_then(|s| s.tasks.get(tid))
            .and_then(|t| t.petard_restart)
        else {
            return;
        };
        let into = regs.is_some_and(|regs| {
            let call = (
                regs.rip,
                regs.orig_rax,
                regs.rsp,
                [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
            );
            regs.rax as i64 == ERESTARTNOHAND && call == r.call
        }) && !deliver.is_some_and(|sig| caught_by_program(tid, sig));
        if into {
            return;
        }
        if let Some(t) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.tasks.get_mut(tid))
        {
            t.petard_restart = None;
        }
    }

    /// Before thread `tid` is resumed (#907): when it sits in the stop of Petard's own
    /// SIGSTOP (a timed-out `continue`'s, or the all-stop's for another thread's stop)
    /// with nothing of the program's to deliver, and that SIGSTOP ended its call with
    /// `-EINTR` (`epoll_wait`, `epoll_pwait`, ...), the call gets `-ERESTARTNOHAND`
    /// (`eintr_as_restart`): the resume makes it anew unless a handler of the program's
    /// runs first. True when it was set.
    pub(super) fn own_stop_eintr_as_restart(&mut self, tid: i32) -> bool {
        let set = self.own_stop_eintr_set(tid);
        self.finish_petard_restart(tid);
        set
    }

    fn own_stop_eintr_set(&mut self, tid: i32) -> bool {
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let petard_pid = slot.tasks.petard_pid;
        if !slot
            .tasks
            .get(tid)
            .is_some_and(|t| t.stopped && t.holds_nothing_for_resume())
        {
            return false;
        }
        let own_stop = ptrace::getsiginfo(Pid::from_raw(tid))
            .ok()
            .map(SigInfo::from)
            .is_some_and(|si| {
                si.signo() == libc::SIGSTOP && !threads::is_foreign_sigstop(Some(si), petard_pid)
            });
        if !own_stop {
            return false;
        }
        let set = self.eintr_as_restart(tid);
        if set {
            tracing::debug!(tid, "call ended with EINTR by Petard's SIGSTOP: restarts");
        }
        set
    }

    /// `own_stop_eintr_as_restart` for every thread of the active target, before a resume.
    pub(super) fn own_stop_eintrs_as_restarts(&mut self) {
        let Ok(slot) = self.active_slot() else {
            return;
        };
        for tid in slot.tasks.tids() {
            self.own_stop_eintr_as_restart(tid);
        }
    }

    /// PTRACE_SINGLESTEP (PTRACE_SYSCALL for `StepHow::ToSyscallEntry`). A task killed
    /// in its stop (SIGKILL: an external one, or another thread's `exit_group` or
    /// `execve`) refuses it with ESRCH; its exit stop or death is then what the wait
    /// sees.
    fn ptrace_step(&mut self, tid: i32, sig: Option<Signal>, how: StepHow) -> Result<()> {
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.sigtrap_at_cont = None;
            t.resumed_onto_int3 = None;
        }
        let (done, what) = match how {
            StepHow::Insn => (signals::step(Pid::from_raw(tid), sig), "PTRACE_SINGLESTEP"),
            StepHow::ToSyscallEntry => {
                (signals::syscall(Pid::from_raw(tid), sig), "PTRACE_SYSCALL")
            }
        };
        match done {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(self.escalate_gone(anyhow!("{what}: {e}"))),
        }
    }

    /// Wait for the stepped thread `tid` to report. Not a blocking wait on `tid` alone:
    /// every other task is polled too (`collect_reports`), stopped or not. A step that
    /// runs `exit_group` kills them, and the leader's end is only reported once they are
    /// reaped; one that runs `execve` waits in `de_thread` until they are; a thread a
    /// timed-out `continue` left running (#541) dies with them.
    ///
    /// A worker's `execve` takes over the leader's pid (its own tid is gone, ECHILD): the
    /// leader's PTRACE_EVENT_EXEC is the step's stop, under the leader's tid.
    fn wait_step(&mut self, tid: i32) -> Result<StepEnd> {
        self.wait_step_until(tid, None)?
            .ok_or_else(|| anyhow!("internal: an unbounded wait timed out"))
    }

    /// `wait_step`, giving up (`None`) once `deadline` passes.
    fn wait_step_until(&mut self, tid: i32, deadline: Option<Instant>) -> Result<Option<StepEnd>> {
        let leader = self.active_slot()?.pid.as_raw();
        let mut nap = Duration::from_micros(5);
        loop {
            // Sampled before the polls below, so a thread that stops again meanwhile is
            // seen by them rather than taken for one that never left its stop.
            let zombie_leader = tid == leader && self.leader_zombie_beside_stopped_threads();
            match waitpid(
                Pid::from_raw(tid),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
            ) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                Ok(s @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) if tid == leader => {
                    return Ok(Some(StepEnd::Gone(s)));
                }
                Ok(s) => return Ok(Some(StepEnd::Stopped(tid, s))),
                Err(Errno::ECHILD) if tid != leader => {}
                Err(e) => return Err(self.escalate_gone(anyhow!("waitpid {tid}: {e}"))),
            }
            match self.collect_reports(Some(tid))? {
                Some(Collected::Gone(status)) => return Ok(Some(StepEnd::Gone(status))),
                Some(Collected::Exec) if tid != leader => return Ok(Some(StepEnd::Exec(leader))),
                _ => {}
            }
            // A zombie leader is only reaped once every other thread is: while those sit
            // in their stops nothing more comes from it until the next resume. Another
            // thread holds the process's exit stop (#582), or the leader ended alone.
            if zombie_leader {
                if self.active_slot()?.tasks.held_process_exit().is_some() {
                    return Ok(Some(StepEnd::HeldExit));
                }
                if self.leader_zombie_beside_stopped_threads() {
                    return Ok(Some(StepEnd::LeaderExited));
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            wait_abandoned()?;
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(1));
        }
    }
}

/// Tests only: for the target with this pid, `absorb_syscall_step_trap` does not wait
/// for the step's trap and takes the path of its timeout at once, stopping the thread
/// with a SIGSTOP of Petard's (#657). The trap is pending already, so it comes first
/// and that SIGSTOP stays queued, for the next resume or `detach` to absorb.
#[cfg(test)]
pub(crate) static SYSCALL_STEP_TRAP_TIMEOUT_FOR: std::sync::Mutex<Option<i32>> =
    std::sync::Mutex::new(None);

/// Length of every system call instruction (`syscall`, `sysenter`, `int 0x80`).
pub(super) const SYSCALL_INSN_LEN: u64 = 2;

/// Thread `tid`'s system call was interrupted by a signal and is to restart once the
/// signal is dealt with: rax holds one of the kernel's internal restart codes
/// (`-ERESTARTSYS`, `-ERESTARTNOINTR`, `-ERESTARTNOHAND`, `-ERESTART_RESTARTBLOCK`),
/// which a finished call never returns.
fn call_awaits_restart(tid: i32) -> bool {
    read_user_regs(Pid::from_raw(tid))
        .is_ok_and(|r| matches!(r.rax as i64, -516 | -514 | -513 | -512))
}

/// The kernel's restart code for a call made anew unless a handler runs.
const ERESTARTNOHAND: i64 = -514;

/// `signo` is pending on thread `tid` itself (`SigPnd` in /proc, not the process's).
fn thread_signal_pending(tid: i32, signo: i32) -> bool {
    let bit = 1u64 << (signo - 1);
    fs::read_to_string(format!("/proc/{tid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| u64::from_str_radix(l.strip_prefix("SigPnd:")?.trim(), 16).ok())
        .is_some_and(|pending| pending & bit != 0)
}

/// How `step_task` moves one thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepHow {
    /// One instruction (PTRACE_SINGLESTEP).
    Insn,
    /// Up to its next syscall-entry stop (PTRACE_SYSCALL): the step-off of a system
    /// call instruction (#631).
    ToSyscallEntry,
}

/// How a single-step of one thread ended.
pub(super) enum StepEnd {
    /// The stepped thread (under the leader's tid after its `execve`) reported this:
    /// a stop, its exit stop, or its own death when it is not the leader.
    Stopped(i32, WaitStatus),
    /// The process ended; the leader's status.
    Gone(WaitStatus),
    /// The stepped worker exec'd and took over the leader's tid (`wait_step` only).
    Exec(i32),
    /// The stepped thread sits at an exit stop nobody is shown, or is a zombie leader,
    /// while another thread holds the exit stop that ends the process: report that one.
    HeldExit,
    /// The stepped leader ended alone (`pthread_exit`): a zombie until the others end.
    LeaderExited,
}
