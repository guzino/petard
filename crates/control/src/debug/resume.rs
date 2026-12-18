// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `stop` and `continue`: the resume loop, timeouts, and held stops.

use super::*;

/// After a `continue` deadline SIGSTOPs the target, how long to wait for that stop. A
/// task in uninterruptible sleep only takes it when the sleep ends.
pub(super) const TIMEOUT_STOP_GRACE: Duration = Duration::from_secs(2);

/// `kind` of the internal result of `resume_and_wait` for the trap of a restarted call
/// (`absorb_restart_trap`, #722): never reported, `cont_inner` resumes again.
const RESTARTED_CALL: &str = "internal:restarted_call";

fn restarted_call() -> StopReason {
    StopReason {
        kind: RESTARTED_CALL.into(),
        ..Default::default()
    }
}

impl DebugSession {
    pub fn stop(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        // The SIGSTOP of a timed-out `continue` is still on its way: wait (bounded) for
        // that one instead of sending another.
        if self.timeout_stop_outstanding() {
            let out = self.cont(Some(TIMEOUT_STOP_GRACE))?;
            return Ok(serde_json::json!({ "ok": true, "stop_reason": out["stop_reason"] }));
        }
        // Between tool calls the target is always all-stopped: a SIGSTOP would stay queued
        // and a wait for it would block forever.
        if self.active_slot()?.tasks.all_stopped() {
            let mut out = serde_json::json!({ "ok": true, "already_stopped": true });
            self.add_pending_proc_events(&mut out, pid.as_raw());
            return Ok(out);
        }
        match signals::kill(pid, Signal::SIGSTOP) {
            Ok(()) => {}
            Err(Errno::ESRCH) => {
                self.forget_pid(pid.as_raw(), "gone");
                return Ok(serde_json::json!({ "ok": true, "reset": true, "reason": "ESRCH" }));
            }
            Err(e) => return Err(anyhow!("SIGSTOP: {e}")),
        }
        match wait_for_stop(pid) {
            Ok(status) => {
                if matches!(
                    status,
                    WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)
                ) {
                    self.note_process_gone(pid, &status);
                    return Ok(
                        serde_json::json!({ "ok": true, "reset": true, "status": format!("{status:?}") }),
                    );
                }
                self.sync_ir_process("stopped");
                self.mem_stopped(pid.as_raw(), "signal");
                let mut out = serde_json::json!({ "ok": true });
                self.add_pending_proc_events(&mut out, pid.as_raw());
                Ok(out)
            }
            Err(e) => {
                if is_esrch_anyhow(&e) || !process_alive(pid) {
                    self.forget_pid(pid.as_raw(), "gone");
                    Ok(serde_json::json!({ "ok": true, "reset": true, "reason": format!("{e:#}") }))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// `continue`. With `timeout`, the target is stopped (all-stop) and handed back as
    /// `kind: "timeout"` when it has not stopped by itself in time.
    pub fn cont(&mut self, timeout: Option<Duration>) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?.as_raw();
        // MCP tool calls made while this runs fail fast with `target_running` (#468).
        // `write_stdin` meanwhile goes to the target's pipe or pty directly (#495).
        let stdin = self
            .active_slot()?
            .input
            .as_ref()
            .filter(|i| matches!(i.mode(), "pipe" | "pty"))
            .map(|i| i.writer());
        let _executing = InterruptGate::continue_executing(&self.gate, pid, stdin);
        self.memory.resumed(pid);
        let out = self.cont_auto(pid, timeout);
        self.mem_settle(pid, &out);
        // A thread a breakpoint is scoped to may have ended (#459): IR `orphaned`.
        if self.targets.contains_key(&pid) && self.has_thread_scoped_breakpoints() {
            self.sync_ir_breakpoints();
        }
        out
    }

    /// `continue {trigger}` (#655): start `spec` once every thread of the target is
    /// resumed by the next `cont`. `take_trigger_report` hands back what became of it.
    pub fn arm_trigger(&mut self, spec: crate::trigger::TriggerSpec) {
        self.trigger_armed = Some(spec);
        self.trigger_started = None;
    }

    /// The `trigger` field of the `continue` that armed one, read now: the call never
    /// waits for the trigger. Disarms a trigger the call never started.
    pub fn take_trigger_report(&mut self) -> Option<Value> {
        let armed = self.trigger_armed.take();
        match self.trigger_started.take() {
            Some(Ok(trigger)) => Some(trigger.report()),
            Some(Err(e)) => {
                let mut out =
                    crate::trigger::not_started("spawn_failed", "the trigger could not start");
                out["error"] = serde_json::json!(e);
                Some(out)
            }
            None => armed.map(|_| {
                crate::trigger::not_started(
                    "target_not_resumed",
                    "the target was not resumed: this continue reported a stop (or end) it \
                     already held before any thread ran, so the trigger did not run; call \
                     continue {trigger} again",
                )
            }),
        }
    }

    /// Every thread runs: start the armed trigger, if any (once per `continue`).
    fn start_armed_trigger(&mut self) {
        if let Some(spec) = self.trigger_armed.take() {
            let started = crate::trigger::start(&spec);
            if let Ok(trigger) = &started {
                // Kept so `detach` / `reset` of this target can stop it (#771).
                let pid = self.active_pid.unwrap_or(0);
                self.triggers.retain(|(_, t)| !t.ended());
                self.triggers.push((pid, trigger.clone()));
            }
            self.trigger_started = Some(started.map_err(|e| format!("{e:#}")));
        }
    }

    /// SIGKILL the process group of each trigger still running that a `continue` of
    /// `pid` (every target when `None`) started (#771), and wait briefly for their
    /// reapers: only the ids that died of it are reported killed (#807).
    pub(super) fn kill_triggers(
        &mut self,
        pid: Option<i32>,
        why: &'static str,
    ) -> crate::trigger::Killed {
        let mut signalled = Vec::new();
        self.triggers.retain(|(owner, trigger)| {
            if pid.is_some_and(|p| p != *owner) {
                return !trigger.ended();
            }
            if trigger.kill(why) {
                signalled.push(trigger.clone());
            }
            false
        });
        crate::trigger::confirm_kills(&signalled, crate::trigger::KILL_CONFIRM_WAIT)
    }

    /// `continue`, resuming by itself past false conditions and logging breakpoints.
    fn cont_auto(&mut self, pid: i32, timeout: Option<Duration>) -> Result<serde_json::Value> {
        let started = Instant::now();
        let deadline = timeout.map(|t| started + t);
        // `logged`: hit_log rows written, those of the hit that stops included (#579).
        // `resumed`: hits resumed past (the cap counts these); `skipped`: the ones of
        // them where no id's condition held; `scoped`: the ones where every id is scoped
        // to other threads (#459).
        let (mut logged, mut skipped, mut resumed) = (0u64, 0u64, 0u64);
        let mut scoped = 0u64;
        // `internal`: hits of a step_over / step_out / run_to breakpoint by another
        // thread or frame (#493); reported here only when they reached the cap.
        let mut internal = 0u64;
        let mut capped: Option<(&'static str, Option<u64>)> = None;
        self.syscall_auto = (0, 0);
        let mut reason = loop {
            let mut reason = self.cont_inner(deadline)?;
            match self.auto_resume(&mut reason, &mut logged)? {
                AutoResume::Stop => break reason,
                AutoResume::Logged => resumed += 1,
                AutoResume::Skipped => {
                    resumed += 1;
                    skipped += 1;
                }
                AutoResume::ScopedOut => {
                    resumed += 1;
                    scoped += 1;
                }
                AutoResume::Internal => {
                    resumed += 1;
                    internal += 1;
                }
            }
            // A thread that did not take its SIGSTOP in time (#628) must be collected
            // before anything resumes: hand back rather than wait on it.
            let unstopped = self
                .active_slot()
                .is_ok_and(|s| !s.tasks.all_stopped() && !s.timeout_stop_unanswered);
            let cap = if unstopped {
                Some("unstopped_threads")
            } else {
                auto_resume_cap(resumed, started.elapsed())
            };
            if let Some(cap) = cap {
                let (r, resumed_bp) = hand_back_at_cap(reason);
                capped = Some((cap, resumed_bp));
                break r;
            }
            if !self.targets.contains_key(&pid) {
                break reason;
            }
        };
        // Syscall catchpoint hits logged or skipped without a stop (#480).
        let (sys_logged, sys_skipped) = std::mem::take(&mut self.syscall_auto);
        logged += sys_logged;
        skipped += sys_skipped;
        if logged + skipped + scoped > 0 || (internal > 0 && capped.is_some()) {
            let mut info = serde_json::json!({
                "logged_hits": logged,
                "condition_false_hits": skipped,
                "seconds": started.elapsed().as_secs_f32(),
                "details": "hit_summary",
            });
            if scoped > 0 {
                info["scoped_skips"] = serde_json::json!(scoped);
            }
            if internal > 0 {
                info["internal_passes"] = serde_json::json!(internal);
            }
            if let Some((cap, resumed_bp)) = capped {
                info["cap"] = serde_json::json!(cap);
                info["last_resumed_breakpoint_id"] = serde_json::json!(resumed_bp);
            } else if reason.kind == "timeout" {
                info["cap"] = serde_json::json!("timeout");
            }
            reason.logged = Some(info);
        }
        // Any other stop can leave threads that did not take their SIGSTOP within the
        // grace too (#628): listed as a timeout lists them, with the thread summary.
        if reason.kind != "timeout" && reason.unstopped_tids.is_none() {
            let unstopped = match self.targets.get(&pid) {
                Some(slot) if !slot.timeout_stop_unanswered => slot.tasks.stoppable(),
                _ => Vec::new(),
            };
            if !unstopped.is_empty() {
                reason.unstopped_tids = Some(unstopped);
                if reason.thread_summary.is_none() {
                    reason.thread_summary = self.thread_summary();
                }
            }
        }
        if reason.kind == "timeout" {
            reason.timeout_ms = timeout.map(|t| t.as_millis() as u64);
            reason.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            if reason.stopped.is_none() {
                reason.thread_summary = self.thread_summary();
                // Threads that did not take the stop are not known to be blocked.
                if reason.unstopped_tids.is_none() {
                    (reason.idle, reason.wakes_by_itself) = reason
                        .thread_summary
                        .as_ref()
                        .map_or((None, None), Self::idle_of);
                }
            }
        }
        let reason = self.annotate_stop(reason, pid);
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    /// `kind: "timeout"` for a target stopped at `tid`. Threads that did not take their
    /// SIGSTOP in time are listed in `unstopped_tids`; the next `continue` or `stop`
    /// collects them.
    pub(super) fn timeout_reason(&mut self, tid: i32) -> StopReason {
        let (threads, unstopped) = match self.active_slot_mut() {
            Ok(slot) => {
                slot.tasks.current = tid;
                (slot.tasks.len(), slot.tasks.stoppable())
            }
            Err(_) => (1, Vec::new()),
        };
        self.sync_ir_process("stopped");
        StopReason {
            kind: "timeout".into(),
            signal: Some("SIGSTOP".into()),
            tid: Some(tid),
            threads: (threads > 1).then_some(threads),
            unstopped_tids: (!unstopped.is_empty()).then_some(unstopped),
            ..Default::default()
        }
    }

    /// A timed-out `continue` left threads that had not taken their SIGSTOP: wait for
    /// them (until `deadline`) and report the target as a timeout stop again, without
    /// resuming anything.
    fn finish_timeout_all_stop(&mut self, deadline: Option<Instant>) -> Result<StopReason> {
        let tid = self.active_slot()?.tasks.current;
        if let Some(gone) = self.stop_other_tasks(tid, deadline)? {
            return Ok(self.process_gone_reason(gone));
        }
        Ok(self.timeout_reason(tid))
    }

    /// True when a timed-out `continue` left the target (or some of its threads) running
    /// with a SIGSTOP still on its way.
    pub(super) fn timeout_stop_outstanding(&self) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.timeout_stop_unanswered || !s.tasks.all_stopped())
    }

    /// `[{tid, state, pc_location, syscall?}]` of every thread of the active target:
    /// `syscall` names the call a thread was blocked in when its stop interrupted it.
    pub(super) fn thread_summary(&mut self) -> Option<Value> {
        let listed = self.list_threads_with(false, false).ok()?;
        let summary = listed["threads"]
            .as_array()?
            .iter()
            .map(|t| {
                let mut row = serde_json::json!({
                    "tid": t["tid"],
                    "state": t["state"],
                    "pc_location": t["pc_location"],
                });
                // A thread at a syscall-entry stop has not entered its call: not blocked.
                let sc = &t["syscall"];
                if sc["interrupted"] == true {
                    row["syscall"] = match sc["name"].as_str() {
                        Some(name) => Value::from(name),
                        None => Value::from(format!("syscall {}", sc["nr"])),
                    };
                    // A call with a timeout returns by itself (#722).
                    let args = sc["args"]
                        .as_array()
                        .map(|a| a.iter().map(|v| v.as_u64().unwrap_or(0)).collect())
                        .and_then(|a: Vec<u64>| <[u64; 6]>::try_from(a).ok());
                    let timed = match (sc["name"].as_str(), args) {
                        (Some(name), Some(args)) => syscalls::wakes_by_itself(name, &args),
                        _ => false,
                    };
                    if timed {
                        row["wakes_by_itself"] = Value::Bool(true);
                    }
                }
                row
            })
            .collect();
        Some(Value::Array(summary))
    }

    /// `idle` and `wakes_by_itself` of a timeout's `thread_summary`, when every thread was
    /// blocked in a call: `idle` when none of those calls has a timeout (only something
    /// outside the target ends the wait), `wakes_by_itself` when one has (#722).
    pub(super) fn idle_of(summary: &Value) -> (Option<bool>, Option<bool>) {
        let Some(rows) = summary.as_array() else {
            return (None, None);
        };
        if rows.is_empty() || !rows.iter().all(|t| t.get("syscall").is_some()) {
            return (None, None);
        }
        if rows.iter().any(|t| t["wakes_by_itself"] == true) {
            (None, Some(true))
        } else {
            (Some(true), None)
        }
    }

    /// Report a stop held while the last one was taken, without resuming anything.
    pub(super) fn report_held_stop(&mut self) -> Option<Result<StopReason>> {
        self.report_held_stop_or_restart(false)
    }

    /// `report_held_stop`; with `restart_traps`, a held trap of a restarted call
    /// (`absorb_restart_trap`, #722) is no stop: `RESTARTED_CALL` is returned for it.
    fn report_held_stop_or_restart(&mut self, restart_traps: bool) -> Option<Result<StopReason>> {
        let (tid, status) = self.active_slot_mut().ok()?.tasks.take_held()?;
        if restart_traps {
            match self.absorb_restart_trap(tid, status) {
                Ok(true) => return Some(Ok(restarted_call())),
                Ok(false) => {}
                Err(e) => return Some(Err(e)),
            }
        }
        let seen = self
            .active_slot()
            .ok()?
            .tasks
            .get(tid)
            .map_or(0, |t| t.held_t_ns);
        self.last_stop_at = (seen, true);
        Some(self.report_task_stop(tid, status))
    }

    /// Resume every thread and wait for the next stop. At `deadline` the target is sent
    /// one SIGSTOP through the interrupt gate (stale-SIGSTOP accounting included) and
    /// that stop is reported as `kind: "timeout"`.
    ///
    /// The trap of a call the kernel restarted onto a planted `syscall` site is no stop
    /// (`absorb_restart_trap`, #722): the target is resumed again, the restart entered
    /// by the step-off of the site.
    pub(super) fn cont_inner(&mut self, deadline: Option<Instant>) -> Result<StopReason> {
        loop {
            let reason = self.resume_and_wait(deadline);
            // A deadlock's SIGSTOP (#468) is reported by the stop it brings, or lost
            // to another stop (then owed, taken below): either way it is spent.
            self.blocked_on = None;
            let reason = reason?;
            // The process's owed SIGSTOP first: while it is queued, a user's `kill -STOP`
            // merges into it, and each thread's take below is a resume and a wait (#676).
            self.take_owed_interrupt_sigstop();
            self.take_own_queued_sigstops();
            if reason.kind != RESTARTED_CALL {
                return Ok(reason);
            }
        }
    }

    /// A SIGSTOP of Petard's still queued to a stopped thread (`sigstop_pending`): the
    /// all-stop sent it, and the thread stopped for something else first (a trap or a
    /// signal it took first, which it holds to report). A user's SIGSTOP sent to that
    /// thread (`tgkill`) while the target is stopped would merge into it (one is queued
    /// per signal number), be taken for Petard's on the next resume and swallowed, and
    /// be lost at `detach` (#676). So the thread takes it now (`swallow_queued_sigstop`),
    /// before it runs an instruction, and the user's is queued on its own. Not while a
    /// timed-out `continue` left the target running. Run after the owed interrupt's
    /// SIGSTOP is taken: a user's `kill -STOP` sent during these takes would merge into
    /// that one, still queued, and be swallowed with it.
    pub(super) fn take_own_queued_sigstops(&mut self) {
        let Some(slot) = self.active_pid.and_then(|p| self.targets.get(&p)) else {
            return;
        };
        if slot.timeout_stop_unanswered {
            return;
        }
        let tids: Vec<i32> = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|&tid| {
                slot.tasks
                    .get(tid)
                    .is_some_and(|t| t.stopped && t.sigstop_pending)
            })
            .collect();
        for tid in tids {
            if pending_in(tid, libc::SIGSTOP).0 {
                let _ = self.swallow_queued_sigstop(tid, false, false);
            }
        }
    }

    /// An interrupt's SIGSTOP that lost the race to another stop is still queued for the
    /// whole process, owed to the gate as stale. A `kill -STOP` the user sends while the
    /// target is stopped merges into it (one is queued per signal number), and nothing
    /// could tell them apart any more: `detach` would discard both (#664). So a stopped
    /// thread takes it now (`swallow_queued_sigstop`), not with a SIGCONT, which the
    /// program would see and a user's SIGCONT would merge into (#675). Only with every
    /// thread stopped, and not when the one queued is someone else's that ours merged
    /// into. Other threads are tried before the one the stop is reported for.
    fn take_owed_interrupt_sigstop(&mut self) {
        let Some(pid) = self.active_pid.filter(|&p| self.gate.owes_sigstop(p)) else {
            return;
        };
        let Some(slot) = self.targets.get(&pid) else {
            return;
        };
        let current = slot.tasks.current;
        if !slot.tasks.all_stopped() || !pending_in(current, libc::SIGSTOP).1 {
            return;
        }
        let mut tids = slot.tasks.tids();
        tids.sort_by_key(|&tid| tid == current);
        self.swallow_owed_sigstop(pid, &tids, false);
    }

    /// The gate's SIGSTOP still queued for process `pid`, taken by one of `tids`.
    pub(super) fn swallow_owed_sigstop(&mut self, pid: i32, tids: &[i32], letting_go: bool) {
        for &tid in tids {
            let free = self
                .active_slot()
                .ok()
                .and_then(|s| s.tasks.get(tid))
                .is_some_and(|t| t.holds_nothing_for_resume());
            if !free {
                continue;
            }
            if !pending_in(tid, libc::SIGSTOP).1 {
                return;
            }
            if self
                .swallow_queued_sigstop(tid, true, letting_go)
                .unwrap_or(false)
            {
                self.gate.sigstops_discarded(pid);
                #[cfg(test)]
                OWED_SIGSTOPS_TAKEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return;
            }
        }
    }

    fn resume_and_wait(&mut self, deadline: Option<Instant>) -> Result<StopReason> {
        let still_running = std::mem::take(&mut self.active_slot_mut()?.timeout_stop_unanswered);
        if !still_running {
            // A kill since the last stop (#582): its exit stops and deaths come first.
            if let Some(reason) = self.settle_reports()? {
                return Ok(reason);
            }
            // Threads a timed-out `continue` left running are collected first; not when
            // the stop being resumed from is an exit stop, which ends them anyway (#541).
            let slot = self.active_slot()?;
            let at_exit_stop = slot
                .tasks
                .get(slot.tasks.current)
                .is_some_and(|t| t.exiting);
            if !slot.tasks.all_stopped() && !at_exit_stop {
                return self.finish_timeout_all_stop(deadline);
            }
        }
        let pid = if still_running {
            self.require_live_pid()?
        } else {
            // Classic soft-BP: step off the restored site before re-planting int3. Once
            // every thread is killed (#540) or a thread made the process's exit stop,
            // none runs target code again and the dying ones take no ptrace writes: no
            // step-off, no re-plant.
            self.guards.clear_fresh_gate();
            if self.group_ending() {
                self.active_slot_mut()?.pending_rearm = None;
            } else if let Some(reason) = self.step_past_pending_rearm()? {
                return Ok(reason);
            }
            let pid = self.require_live_pid()?;
            if !self.group_ending() {
                // Calls Petard's own SIGSTOPs ended with EINTR are made anew (#907).
                self.own_stop_eintrs_as_restarts();
                self.apply_all_breakpoints()
                    .map_err(|e| self.escalate_gone(e))?;
                // A call the resume restarts onto a breakpoint site is entered first, so
                // the restart is not reported as a hit (#707).
                if let Some(reason) = self.step_into_restarted_calls()? {
                    return Ok(reason);
                }
                // Nor onto a hardware execute breakpoint (#901).
                let tids = self.active_slot()?.tasks.tids();
                self.pass_restarted_hw_sites(&tids);
            }
            // A second thread stopped while the first stop was being reported: report it
            // now without resuming anything.
            if let Some(reason) = self.report_held_stop_or_restart(true) {
                return reason;
            }
            self.gate.enter(pid.as_raw());
            if let Err(e) = self.resume_all_tasks() {
                self.gate.leave(pid.as_raw());
                return Err(self.escalate_gone(e));
            }
            pid
        };
        // Every thread is running now (resumed above, or still running after a timed-out
        // `continue`): a trigger starts only from here (#655).
        self.start_armed_trigger();
        let mut timeout_sigstop_sent = still_running;
        let mut deadline = deadline;
        let reason = loop {
            let (tid, status) = match self.wait_any_task(deadline) {
                Ok(Some(x)) => x,
                Ok(None) if !timeout_sigstop_sent => {
                    timeout_sigstop_sent = true;
                    if let Err(e) = self.gate.interrupt() {
                        self.gate.leave(pid.as_raw());
                        return Err(e);
                    }
                    deadline = Some(Instant::now() + TIMEOUT_STOP_GRACE);
                    continue;
                }
                Ok(None) => {
                    // The gate stays armed: the stop is collected by the next call.
                    self.active_slot_mut()?.timeout_stop_unanswered = true;
                    break StopReason {
                        kind: "timeout".into(),
                        stopped: Some(false),
                        ..Default::default()
                    };
                }
                Err(e) => {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
            };
            // A test makes the deadline's SIGSTOP lose the race to this trap
            // (`INTERRUPT_AT_TRAP_FOR`): sent as at the deadline above, but now.
            #[cfg(test)]
            if !timeout_sigstop_sent && self.interrupt_at_trap_due(pid.as_raw(), tid, status)? {
                timeout_sigstop_sent = true;
                if let Err(e) = self.gate.interrupt() {
                    self.gate.leave(pid.as_raw());
                    return Err(e);
                }
                deadline = Some(Instant::now() + TIMEOUT_STOP_GRACE);
            }
            let stop = match self.absorb_task_event(tid, status) {
                Ok(Some(stop)) => stop,
                Ok(None) => continue,
                Err(e) => {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
            };
            self.gate.leave(pid.as_raw());
            let (tid, status, interrupted) = match stop {
                TaskStop::Gone(status) => break self.process_gone_reason(status),
                TaskStop::Interrupted(tid) => (tid, None, true),
                TaskStop::Exiting(tid) => (tid, None, false),
                TaskStop::Stopped(tid, status) => (tid, Some(status), false),
            };
            let timed_out = interrupted && timeout_sigstop_sent;
            // A thread in uninterruptible sleep (a vfork parent whose child neither execs
            // nor exits) takes no SIGSTOP until the sleep ends, so the all-stop is bounded
            // for every stop, not only a timeout's (#628): the stop is reported with that
            // thread in `unstopped_tids`, its SIGSTOP still on its way.
            let all_stop_deadline = Some(Instant::now() + TIMEOUT_STOP_GRACE);
            if let Some(gone) = self.stop_other_tasks(tid, all_stop_deadline)? {
                break self.process_gone_reason(gone);
            }
            // Only SIGKILL wakes a thread out of a ptrace stop: one that left the stop
            // being taken was killed in it, with the group (#589). The other threads'
            // deaths then need not have been reaped yet (a zombie leader no longer holds
            // `stop_other_tasks` back): take its exit stop or death, and theirs, first.
            if status.is_some() && task_state(tid) != Some('t') {
                if let Some(reason) = self.settle_reports()? {
                    break reason;
                }
            }
            // A thread's fatal signal or `exit_group` killed the group while this stop
            // was being taken (#540): it is a stop the thread was killed in (or never
            // left, reaped), not one to report. Report a held exit stop, or the end.
            let killed = self.active_slot()?.tasks.group_killed;
            if let (Some(kill), Some(WaitStatus::Stopped(..))) = (killed, status) {
                if let Some(reason) = self.report_held_stop() {
                    break reason?;
                }
                break self.reap_dying_group(pid, kill);
            }
            // The thread that stopped died meanwhile, killed in its stop by another
            // thread's `execve` (#575): its stop went with it. Report one held meanwhile,
            // or resume and wait on.
            if !self.active_slot()?.tasks.contains(tid) {
                if let Some(reason) = self.report_held_stop() {
                    break reason?;
                }
                self.gate.enter(pid.as_raw());
                if let Err(e) = self.resume_all_tasks() {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
                continue;
            }
            if timed_out {
                break self.timeout_reason(tid);
            }
            if interrupted {
                if let Ok(slot) = self.active_slot_mut() {
                    slot.tasks.current = tid;
                }
                self.sync_ir_process("stopped");
                if let Some(blocked) = self.blocked_on.take() {
                    break blocked_reason(pid.as_raw(), tid, blocked);
                }
                break StopReason {
                    kind: "interrupted".into(),
                    signal: Some("SIGSTOP".into()),
                    tid: Some(tid),
                    ..Default::default()
                };
            }
            break match status {
                Some(status) if self.absorb_restart_trap(tid, status)? => restarted_call(),
                Some(status) => self.report_task_stop(tid, status)?,
                None => self.report_exiting(tid)?,
            };
        };
        Ok(reason)
    }
}

/// The stop of a target found blocked on a stopped target of the session (#468): Petard
/// SIGSTOPped it, as nothing else could ever have ended the `continue`.
fn blocked_reason(pid: i32, tid: i32, blocked: blocked::BlockedOn) -> StopReason {
    let child = blocked.child_pid;
    // Every held child an any-child wait is for (#821), not only the first.
    let held = match &blocked.children[..] {
        [] | [_] => format!("pid {child}, which Petard holds"),
        many => {
            // At most 8 named; `blocked_on.children` lists them all (#897).
            let mut pids: Vec<String> = many.iter().take(8).map(i32::to_string).collect();
            if many.len() > 8 {
                pids.push(format!("and {} more", many.len() - 8));
            }
            format!("any of pids {}, which Petard all holds", pids.join(", "))
        }
    };
    // Not "never": a signal from outside the wait (an alarm, a timer, a kill) may still
    // end it (#821, owner's wording).
    StopReason {
        kind: "blocked_on_stopped_target".into(),
        signal: Some("SIGSTOP".into()),
        tid: Some(tid),
        note: Some(format!(
            "pid {pid} is waiting ({}) for {held} stopped: blocked on a held child; \
             only a signal or a timer can end this wait. select_target {child} and \
             continue or detach it, then select_target {pid} and continue",
            blocked.syscall
        )),
        blocked_on: Some(blocked),
        ..Default::default()
    }
}

/// Tests only: the next `continue` of the target `pid` that stops at a trap (a
/// breakpoint hit) sends the SIGSTOP of its deadline right then, before the stop is
/// taken, as if the deadline had passed while the thread trapped (#712). That SIGSTOP
/// loses the race to the trap: it stays queued for the process, owed to the interrupt
/// gate, as it does when the real race comes. `mode` says which outcome of the race is
/// made. `outcome` is filled in when the hook is used, which is once.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InterruptAtTrap {
    pub pid: i32,
    pub mode: InterruptAtTrapMode,
    pub outcome: Option<InterruptAtTrapOutcome>,
}

/// Tests only: the state `INTERRUPT_AT_TRAP_FOR` leaves the other threads in.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptAtTrapMode {
    /// Every thread traps first (each fixture thread hits the breakpoint every few ms),
    /// so none is running to take the SIGSTOP. Petard's own SIGSTOPs for the workers
    /// then queue behind their traps.
    EveryThreadTrapped,
    /// Sent at the first trap while other threads still run (#717). Each of them is
    /// first sent the SIGSTOP `stop_other_tasks` sends it, so it stops on that one: a
    /// thread takes its own pending signals before the process's, as when the real race
    /// lets its own SIGSTOP reach it before it takes the process's. The process's stays
    /// queued, owed. A thread that never hits the breakpoint (a busy loop) is sure to be
    /// running then.
    ThreadsRunning,
}

/// Tests only: what `INTERRUPT_AT_TRAP_FOR` did at the trap.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptAtTrapOutcome {
    /// The SIGSTOP was sent, the other threads in the state `mode` asks for.
    Sent,
    /// The other threads were not in that state (not every one trapped within 1 s, or
    /// none was running): nothing was sent, the `continue` went on as without the hook,
    /// and the test tries again (#717).
    NotReached,
}

/// Tests only: see `InterruptAtTrap`. Cleared by the test. The `AppState` lock is held
/// while the hook waits for the threads to trap, as it is for the whole `continue`,
/// whose own wait for a stop blocks under it: the hook's wait is bounded (1 s) and adds
/// nothing a `continue` with a deadline does not already do (#717).
#[cfg(test)]
pub(crate) static INTERRUPT_AT_TRAP_FOR: std::sync::Mutex<Option<InterruptAtTrap>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
impl DebugSession {
    /// Tests only: `swallow_owed_sigstop` of the active target, tried by `tids` in that
    /// order, as `take_owed_interrupt_sigstop` tries its own: the target stays stopped
    /// (#676).
    pub(crate) fn swallow_owed_sigstop_by(&mut self, tids: &[i32]) {
        if let Some(pid) = self.active_pid {
            self.swallow_owed_sigstop(pid, tids, false);
        }
    }

    /// Tests only: `requeue_signal_with` of `sig` to thread `tid` of the active target,
    /// named as every caller names it (with the leader's pid), as a signal a thread took
    /// and cannot be delivered on its next resume is queued to it again.
    pub(crate) fn requeue_signal_for_test(&mut self, tid: i32, sig: i32, si: Option<SigInfo>) {
        let tgid = self.active_pid.expect("a target");
        let sig = Signal::try_from(sig).expect("a signal");
        requeue_signal_with(tgid, tid, sig, si);
    }

    /// Tests only: `swallow_queued_sigstop` of stopped thread `tid`'s own SIGSTOP of
    /// Petard's, as `take_own_queued_sigstops` takes it. True once taken.
    pub(crate) fn swallow_own_sigstop_for_test(&mut self, tid: i32) -> bool {
        self.swallow_queued_sigstop(tid, false, false)
            .unwrap_or(false)
    }

    /// `status`, the first stop of a `continue` of `pid`, reported by `tid`, is a trap
    /// that a test wants the deadline's SIGSTOP to lose to (`INTERRUPT_AT_TRAP_FOR`), with
    /// the other threads in the state it asks for: the caller sends that SIGSTOP.
    fn interrupt_at_trap_due(&mut self, pid: i32, tid: i32, status: WaitStatus) -> Result<bool> {
        if !matches!(status, WaitStatus::Stopped(_, Signal::SIGTRAP)) {
            return Ok(false);
        }
        let hook = || {
            INTERRUPT_AT_TRAP_FOR
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        let mode = match *hook() {
            Some(h) if h.pid == pid && h.outcome.is_none() => h.mode,
            _ => return Ok(false),
        };
        let reached = match mode {
            InterruptAtTrapMode::EveryThreadTrapped => {
                // Stopped at a breakpoint's trap, each of them: a thread stopped in a clone
                // event, or a new one in its first SIGSTOP stop, is `t` too, and holds no
                // trap (#1012: under load the main thread could still be in
                // `pthread_create` at the first worker's hit).
                let at_int3 = |t: i32| {
                    ptrace::getsiginfo(Pid::from_raw(t)).is_ok_and(|si| {
                        si.si_signo == libc::SIGTRAP
                            && matches!(si.si_code, libc::SI_KERNEL | hwdebug::TRAP_BRKPT)
                    })
                };
                let trapped = || {
                    read_task_threads(pid)
                        .is_ok_and(|t| t.iter().all(|(t, state)| state == "t" && at_int3(*t)))
                };
                let until = Instant::now() + Duration::from_secs(1);
                while !trapped() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(1));
                }
                trapped()
            }
            InterruptAtTrapMode::ThreadsRunning => {
                let running: Vec<i32> = {
                    let tasks = &self.active_slot()?.tasks;
                    tasks
                        .stoppable()
                        .into_iter()
                        .filter(|&t| {
                            t != tid
                                && task_state(t).is_some_and(|s| s != 't')
                                && tasks
                                    .get(t)
                                    .is_some_and(|t| !t.awaiting_initial_stop && !t.sigstop_pending)
                        })
                        .collect()
                };
                for &t in &running {
                    self.send_own_sigstop(pid, t)?;
                }
                !running.is_empty()
            }
        };
        if let Some(h) = hook().as_mut().filter(|h| h.pid == pid) {
            h.outcome = Some(if reached {
                InterruptAtTrapOutcome::Sent
            } else {
                InterruptAtTrapOutcome::NotReached
            });
        }
        Ok(reached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #897: the note names at most 8 children; `blocked_on.children` keeps them all.
    #[test]
    fn blocked_note_caps_the_children_it_names() {
        let children: Vec<i32> = (100..150).collect();
        let reason = blocked_reason(
            10,
            10,
            blocked::BlockedOn {
                child_pid: 100,
                syscall: "wait4".into(),
                children: children.clone(),
            },
        );
        let note = reason.note.unwrap();
        assert!(
            note.contains("any of pids 100, 101, 102, 103, 104, 105, 106, 107, and 42 more,"),
            "{note}"
        );
        assert!(!note.contains("108"), "{note}");
        assert_eq!(reason.blocked_on.unwrap().children, children);
    }
}
