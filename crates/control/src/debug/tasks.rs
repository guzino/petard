// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! All-stop task control: resume every task, wait for the first event,
//! stop the others and collect what each reported.

use super::*;

/// Tests only: set by a test whose bounded debugger call timed out. The wedged wait loop
/// then fails instead of keeping the one tracer thread busy, so later tests' calls do
/// not queue behind it until the outer timeout (#589).
#[cfg(test)]
pub(crate) static ABANDON_WAIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tests only: interrupt SIGSTOPs that lost the race to another stop and that a thread
/// took out of the process's queue (`swallow_owed_sigstop`): tells a test that the race
/// it looks for came, once nothing is left queued to show for it.
#[cfg(test)]
pub(crate) static OWED_SIGSTOPS_TAKEN: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tests only: the next this many `swallow_queued_sigstop` calls find the tracer late
/// (#676): preempted past `SWALLOW_GRACE` right after its first look, as if before the
/// thread stopped, it sends the prod although the thread has stopped meanwhile. With
/// `PETARD_TEST_SWALLOW_LATE` set in the environment, every call does.
#[cfg(test)]
pub(crate) static SWALLOW_LATE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tests only: how many prods `resume_to_take_sigstop` has sent that `tgkill` accepted
/// (#810: a task in another thread group was named with the leader's tgid, ESRCH).
#[cfg(test)]
pub(crate) static SWALLOW_PRODS_SENT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tests only: the next this many `swallow_queued_sigstop` calls send the prod right
/// after the first resume, before the first look, whether or not the thread has stopped
/// by then (#810): the prod's `tgkill` is made every time, not only when the tracer
/// happens to look before the thread stops. Either way the SIGSTOP is taken: a prod sent
/// before the thread dequeued it merges with it, one sent after is taken next round.
#[cfg(test)]
pub(crate) static SWALLOW_PROD_AT_ONCE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tests only: a signal another process sends (#676) when `swallow_queued_sigstop` is
/// about to resume a thread that holds a trap or signal stop to take its own SIGSTOP of
/// Petard's: after the pending checks, before the resume. Sent once, from a forked
/// sender: `sig` to that thread (`tgkill`), or with `to_process` to the whole process
/// (`kill`). `sent_to` names the thread once it is sent.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SendInHoldingSwallow {
    pub sig: i32,
    pub to_process: bool,
    pub sent_to: Option<i32>,
}

/// Tests only: see `SendInHoldingSwallow`. Cleared by the test.
#[cfg(test)]
pub(crate) static SEND_IN_HOLDING_SWALLOW: std::sync::Mutex<Option<SendInHoldingSwallow>> =
    std::sync::Mutex::new(None);

/// Tests only: send `SEND_IN_HOLDING_SWALLOW`'s signal, if one is armed and not sent.
#[cfg(test)]
fn send_in_holding_swallow(tgid: i32, tid: i32) {
    let mut hook = SEND_IN_HOLDING_SWALLOW
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(h) = hook.as_mut().filter(|h| h.sent_to.is_none()) else {
        return;
    };
    // SAFETY: the child only makes one raw syscall and exits.
    let sender = unsafe { libc::fork() };
    if sender == 0 {
        let rc = if h.to_process {
            unsafe { libc::kill(tgid, h.sig) as libc::c_long }
        } else {
            unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, h.sig) }
        };
        unsafe { libc::_exit(rc as i32) };
    }
    let mut status = -1;
    // SAFETY: plain integers and a valid out pointer.
    unsafe { libc::waitpid(sender, &mut status, 0) };
    h.sent_to = Some(tid);
}

/// Tests only: whether this `swallow_queued_sigstop` call finds the tracer late
/// (`SWALLOW_LATE`).
#[cfg(test)]
fn swallow_late_for_test() -> bool {
    use std::sync::atomic::Ordering;
    let armed = SWALLOW_LATE
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok();
    armed || std::env::var_os("PETARD_TEST_SWALLOW_LATE").is_some()
}

/// Tests only: with `signals::SIGTRAP_AT_RESUME_PC_FOR_TEST` armed, log SIGTRAP's state
/// `at_cont` that `resume_task` read for `tid`'s `PTRACE_CONT` (#742), beside what the
/// resume itself logs.
#[cfg(test)]
fn note_cont_for_test(tid: i32, at_cont: threads::SigtrapAtCont) {
    signals::log_resume_for_test(|| format!("resume_task {tid}: at_cont {at_cont:?}"));
}

/// Syscall stops a thread resumed into a signal handler is watched for, waiting for the
/// handler's `rt_sigreturn` (`advance_restart_watch`, #722).
const RESTART_WATCH_STOPS: u16 = 64;

/// What one resume of a watched thread makes of its watch (`advance_restart_watch`).
enum WatchStep {
    Keep(threads::RestartWatch),
    /// The handler returned onto the site: the next instruction is the restart.
    Restart(threads::RestartOnto),
    Clear,
}

/// An unbounded wait loop's check, between polls: see `ABANDON_WAIT`.
pub(super) fn wait_abandoned() -> Result<()> {
    #[cfg(test)]
    if ABANDON_WAIT.load(std::sync::atomic::Ordering::SeqCst) {
        bail!("wait abandoned: a test's call timed out");
    }
    Ok(())
}

impl DebugSession {
    /// Thread the agent inspects (registers, backtrace, step): the one that caused the
    /// last stop, or the one picked with `select_thread`.
    pub(super) fn current_tid(&self) -> Result<Pid> {
        Ok(Pid::from_raw(self.active_slot()?.tasks.current))
    }

    /// Resume every stopped task of the active target, delivering pending real signals.
    /// The leader goes last: once it runs it may `exit_group` straight away, and every
    /// thread still stopped then is killed before it is resumed.
    pub(super) fn resume_all_tasks(&mut self) -> Result<()> {
        let leader = self.active_slot()?.pid.as_raw();
        let mut tids = self.active_slot()?.tasks.tids();
        // Stable sort on a bool key: `false` (every other thread) before `true` (the
        // leader), the others keeping their order.
        tids.sort_by_key(|tid| *tid == leader);
        for tid in tids {
            if self
                .active_slot()?
                .tasks
                .get(tid)
                .is_some_and(|t| t.stopped)
            {
                self.resume_task(tid)?;
            }
        }
        Ok(())
    }

    /// Before `tid` resumes: remember the call its stop interrupted with
    /// `-ERESTART_RESTARTBLOCK`, so a later stop inside `restart_syscall` can name it.
    /// Also sets what the resume means for a restart onto a planted `syscall` site
    /// (#722): `Task::restart_onto` and `Task::restart_watch`. Returns true when the
    /// thread is to be resumed to its next syscall stop for that watch.
    pub(super) fn note_restart_block(&mut self, tid: i32) -> bool {
        let regs = read_user_regs(Pid::from_raw(tid)).ok();
        // Only a stop inside a call reads code (its ABI); the other resumes skip that.
        let shadow = regs
            .filter(|r| syscalls::may_be_interrupted(&sys_regs(r)))
            .map(|_| self.breakpoint_shadow())
            .unwrap_or_default();
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let Some(task) = slot.tasks.get(tid) else {
            return false;
        };
        // At the syscall-entry stop of a `restart_syscall` that a stepped restart entered
        // (#707), the call it continues is still the one remembered.
        let entering = regs.is_some_and(|r| r.rax as i64 == -(libc::ENOSYS as i64))
            && task.restart_block.is_some()
            && at_syscall_entry_stop(tid);
        let interrupted = regs.filter(|_| !entering).and_then(|regs| {
            interrupted_syscall_of(tid, &regs, task.restart_block.as_ref(), &shadow)
        });
        let (deliver, onto_before, watch_before) =
            (task.deliver, task.restart_onto, task.restart_watch);
        let (onto, watch) = match regs {
            Some(regs) => self.restart_marks(
                tid,
                &regs,
                interrupted.as_ref(),
                deliver,
                onto_before,
                watch_before,
            ),
            None => (None, None),
        };
        self.end_petard_restart_unless_into(tid, regs.as_ref(), deliver);
        let Some(task) = self
            .active_slot_mut()
            .ok()
            .and_then(|slot| slot.tasks.get_mut(tid))
        else {
            return false;
        };
        task.resume_pc = regs.map(|r| r.rip);
        task.restart_onto = onto;
        task.restart_watch = watch;
        if !entering {
            task.restart_block = syscalls::restart_block_after_resume(interrupted.as_ref());
        }
        watch.is_some()
    }

    /// `Task::restart_onto` and `Task::restart_watch` for thread `tid`, about to resume
    /// with `deliver` from a stop with `regs` (#722). Nothing is guessed: either the
    /// first instruction the thread runs is known to be a restart on a planted site, or
    /// the handler that runs first is watched until its `rt_sigreturn` shows where it
    /// returns.
    ///
    /// A restart is pending when the stop interrupted a call the kernel restarts (a
    /// restart code in rax) whose `syscall` instruction, just before RIP, is a planted
    /// site; or when the kernel already moved RIP back onto that site (the thread was
    /// marked so and stops there with the same RSP: a signal came before it ran the
    /// instruction). Then:
    /// - with no handler to run (no signal, or one the program has no handler for), the
    ///   kernel restarts the call as it resumes: the next instruction is the site
    ///   (`restart_onto`);
    /// - with a handler, a call interrupted with `-ERESTARTNOHAND` or
    ///   `-ERESTART_RESTARTBLOCK` returns EINTR: nothing. One with `-ERESTARTSYS` (restarted
    ///   with `SA_RESTART` only) or `-ERESTARTNOINTR`, or already on the site, is watched
    ///   (`restart_watch`, 64-bit code only).
    ///
    /// A watch already running goes on (`advance_restart_watch`); a new one replaces it.
    fn restart_marks(
        &self,
        tid: i32,
        regs: &libc::user_regs_struct,
        interrupted: Option<&syscalls::Interrupted>,
        deliver: Option<Signal>,
        onto_before: Option<threads::RestartOnto>,
        watch_before: Option<threads::RestartWatch>,
    ) -> (Option<threads::RestartOnto>, Option<threads::RestartWatch>) {
        let (mut onto, mut watch) = (None, None);
        if let Some(w) = watch_before {
            match self.advance_restart_watch(tid, w, regs, deliver) {
                WatchStep::Keep(w) => watch = Some(w),
                WatchStep::Restart(o) => onto = Some(o),
                WatchStep::Clear => {}
            }
        }
        if self.int3_lifted() {
            return (None, None);
        }
        // (site, rax a restart restores, whether a handler ends the call, 64-bit code)
        let pending = match interrupted {
            Some(i) => i.restart.and_then(|code| {
                let site = regs.rip.checked_sub(SYSCALL_INSN_LEN)?;
                let handler_ends = matches!(code, "ERESTARTNOHAND" | "ERESTART_RESTARTBLOCK");
                let x86_64 = i.call.abi == syscalls::Abi::X86_64;
                Some((site, regs.orig_rax, handler_ends, x86_64))
            }),
            None => onto_before
                .filter(|o| regs.rip == o.site && regs.rsp == o.rsp)
                .map(|o| (o.site, regs.rax, false, true)),
        };
        let Some((site, rax, handler_ends, x86_64)) = pending else {
            return (onto, watch);
        };
        let planted = self
            .active_slot()
            .is_ok_and(|slot| !slot.software_ids_at(site).is_empty())
            && self.syscall_insn_at(site);
        if !planted {
            return (onto, watch);
        }
        let handled = deliver.is_some_and(|sig| caught_by_program(tid, sig));
        if !handled {
            onto = Some(threads::RestartOnto {
                site,
                rsp: regs.rsp,
            });
        } else if !handler_ends && x86_64 {
            watch = Some(threads::RestartWatch {
                site,
                rsp: regs.rsp,
                rax,
                stops_left: RESTART_WATCH_STOPS,
                in_sigreturn: false,
                seen_below: false,
                nested: 0,
                petard_interrupted: None,
            });
        }
        (onto, watch)
    }

    /// One resume of a thread watched for its handler's return (`Task::restart_watch`,
    /// #722), from the stop it is in:
    /// - the exit stop of an `rt_sigreturn` that restored the RSP of the call: the
    ///   handler returns there. On the planted site with the call's RAX it is the
    ///   restart, the site's instruction the next one to run (`Restart`); anywhere else
    ///   (past the instruction, as without `SA_RESTART`) no restart comes (`Clear`).
    ///   The `rt_sigreturn` of a handler nested in it restores another RSP: watched on.
    ///   A restart is whatever that `rt_sigreturn` restores: a handler that writes the
    ///   site into its `ucontext`'s RIP and the call's number into its RAX (with no
    ///   `SA_RESTART`) makes the same return as the kernel's restart, and is taken as one.
    /// - the entry stop of an `rt_sigreturn`: its exit stop comes next.
    /// - any stop (not only a syscall stop) with an RSP above the call's, once a stop
    ///   below it was seen: the thread left the handler for a frame outside the call's
    ///   (`siglongjmp` to a caller), and the handler never returns (`Clear`). A handler on
    ///   the call's stack runs below the call's RSP (its signal frame and the red zone
    ///   are there), so a restart is never cut off by this. Until a stop below was seen
    ///   (a handler on an alternate stack above the call's frame), or while a handler
    ///   nested in it runs (below), nothing is cleared so.
    /// - any syscall stop counts against `RESTART_WATCH_STOPS`: a handler that leaves by
    ///   `siglongjmp` never returns, and the watch ends (`Clear`) once they are spent.
    ///   A restart after that traps on the site and is reported as a hit, as before.
    ///   The stops Petard causes do not count: the exit stop of a call (in the handler)
    ///   that a SIGSTOP of Petard's interrupted (a `continue` timeout, another thread's
    ///   stop), and the entry stop of that call's restart, so a handler blocked across
    ///   any number of timeouts is still watched.
    ///
    /// Handlers nested in the watched one are counted (`RestartWatch::nested`): one more
    /// at each resume that delivers a signal the program catches (its handler runs on
    /// that resume), one less at each `rt_sigreturn` that restores another RSP than the
    /// call's (a nested handler's return). While one runs, a stop above the call's RSP
    /// is no exit from the call's frame: an `SA_ONSTACK` handler on an alternate stack
    /// above it. A nested handler that leaves by `siglongjmp` leaves the count up; the
    /// watch is then bounded by `RESTART_WATCH_STOPS` alone, as before.
    fn advance_restart_watch(
        &self,
        tid: i32,
        mut w: threads::RestartWatch,
        regs: &libc::user_regs_struct,
        deliver: Option<Signal>,
    ) -> WatchStep {
        let op = syscall_stop_op(tid);
        let sigreturn_exit = std::mem::take(&mut w.in_sigreturn) && op == SYSCALL_INFO_EXIT;
        if sigreturn_exit && regs.rsp == w.rsp {
            let planted = self
                .active_slot()
                .is_ok_and(|slot| !slot.software_ids_at(w.site).is_empty())
                && !self.int3_lifted();
            return if regs.rip == w.site && regs.rax == w.rax && planted {
                WatchStep::Restart(threads::RestartOnto {
                    site: w.site,
                    rsp: w.rsp,
                })
            } else {
                WatchStep::Clear
            };
        }
        if sigreturn_exit {
            w.nested = w.nested.saturating_sub(1);
        }
        if regs.rsp < w.rsp {
            w.seen_below = true;
        } else if regs.rsp > w.rsp && w.seen_below && w.nested == 0 {
            return WatchStep::Clear;
        }
        if deliver.is_some_and(|sig| caught_by_program(tid, sig)) {
            w.nested = w.nested.saturating_add(1);
        }
        if op == SYSCALL_INFO_ENTRY && regs.orig_rax == libc::SYS_rt_sigreturn as u64 {
            w.in_sigreturn = true;
        }
        if op == 0 {
            return WatchStep::Keep(w);
        }
        let interrupted = std::mem::take(&mut w.petard_interrupted);
        let at = (regs.rip, regs.rsp);
        if op == SYSCALL_INFO_EXIT
            && matches!(regs.rax as i64, -512 | -513 | -514 | -516)
            && self.own_sigstop_queued(tid)
        {
            w.petard_interrupted = Some(at);
            return WatchStep::Keep(w);
        }
        if op == SYSCALL_INFO_ENTRY && interrupted == Some(at) {
            return WatchStep::Keep(w);
        }
        if w.stops_left == 0 {
            return WatchStep::Clear;
        }
        w.stops_left -= 1;
        WatchStep::Keep(w)
    }

    /// A SIGSTOP of Petard's is queued for `tid` (stopped), in its own queue or its
    /// process's: the signal that interrupted its call, if it carries a restart code.
    fn own_sigstop_queued(&self, tid: i32) -> bool {
        let petard_pid = self.active_slot().ok().and_then(|s| s.tasks.petard_pid);
        [false, true].into_iter().any(|shared| {
            queued_siginfo(tid, libc::SIGSTOP, shared)
                .is_some_and(|si| !threads::is_foreign_sigstop(Some(si), petard_pid))
        })
    }

    /// Tests only: thread `tid`'s `Task::restart_watch`.
    #[cfg(test)]
    pub(crate) fn restart_watch_of(&self, tid: i32) -> Option<threads::RestartWatch> {
        self.active_slot().ok()?.tasks.get(tid)?.restart_watch
    }

    /// The site of an `int3` of ours that thread `tid` is about to resume onto (its
    /// `resume_pc`), with its RSP, unless the resume restarts a call (`orig_rax` a call
    /// number): the kernel would then move RIP back onto the call's `syscall` first.
    fn int3_under_resume_pc(&self, tid: i32) -> Option<(u64, u64)> {
        let tp = Pid::from_raw(tid);
        let pc = self.active_slot().ok()?.tasks.get(tid)?.resume_pc?;
        if !self.int3_planted_before(tp, pc.checked_add(1)?) {
            return None;
        }
        let regs = read_user_regs(tp).ok()?;
        ((regs.orig_rax as i64) < 0 && regs.rip == pc).then_some((pc, regs.rsp))
    }

    fn resume_task(&mut self, tid: i32) -> Result<()> {
        let restart_watch = self.note_restart_block(tid);
        // On an `int3` of ours the owed SIGTRAP waits for that trap: queued now, the trap
        // would merge into it again (#665).
        let resumed_on_owed_site = self
            .active_slot()?
            .tasks
            .get(tid)
            .and_then(|t| Some((t.owed_program_trap?.0, t.resume_pc?)))
            .and_then(|(site, pc)| (site == pc).then_some(site));
        let owed_waits = resumed_on_owed_site
            .is_some_and(|site| self.int3_planted_before(Pid::from_raw(tid), site + 1));
        let onto_int3 = self.int3_under_resume_pc(tid);
        // A syscall catchpoint covers it (#480): resumed to its next syscall stop.
        let catching = self.traces_syscalls(tid);
        // So does the sandbox audit (#492): every thread then makes syscall stops.
        let audit_on = self.sandbox_audit_on();
        // With no breakpoint or watchpoint of ours, no trap of ours can come before the
        // thread's next stop, and nothing reads SIGTRAP's state for the resume until
        // then: a thread inside the C library's block-all is not watched (#734). Every
        // trap source of ours must count here: an int3 or debug register Petard plants
        // for itself outside `slot.breakpoints` would have to be added.
        let traps_armed = !self.active_slot()?.breakpoints.is_empty();
        let sig = {
            let task = self
                .active_slot_mut()?
                .tasks
                .get_mut(tid)
                .ok_or_else(|| anyhow!("unknown thread {tid}"))?;
            task.stopped = false;
            if !catching && !audit_on {
                // Its exit stop goes unseen: no entry to pair with later (#480).
                task.in_syscall = None;
            }
            task.wchan_before_stop = None;
            task.signal_pc = None;
            task.resumes += 1;
            let owed = if owed_waits {
                None
            } else {
                task.owed_program_trap.take().map(|(_, si)| si)
            };
            let program_trap = task.program_trap.take().or(owed);
            let reblock = std::mem::take(&mut task.reblock_sigtrap);
            let resume = task.take_resume_signal();
            let delivers = resume.is_some();
            if let Some((sig, si)) = resume {
                restore_siginfo(tid, sig, si);
            }
            let watched = !traps_armed || watch_possible(task);
            let tgid = self.active_slot()?.pid.as_raw();
            let at_cont = restore_program_sigtrap(tgid, tid, program_trap, reblock, watched);
            #[cfg(test)]
            note_cont_for_test(tid, at_cont);
            let mut watch = false;
            if let Some(task) = self.active_slot_mut()?.tasks.get_mut(tid) {
                task.sigtrap_at_cont = Some(at_cont);
                watch = watch_for_mask_restore(task, at_cont, traps_armed);
                // The C library's restore of the mask, at its entry stop (#734).
                if let Some(after) = watch
                    .then(|| sigtrap_after_mask_restore(tid, at_cont))
                    .flatten()
                {
                    task.sigtrap_at_cont = Some(after);
                    task.mask_watch = None;
                    watch = false;
                }
                // Onto an `int3` of ours with SIGTRAP blocked and no signal delivered: no
                // handler runs and no SIGTRAP of the program's is taken before the `int3`
                // does, so it is the first instruction the thread runs (#677).
                let blocked = matches!(
                    task.sigtrap_at_cont,
                    Some(threads::SigtrapAtCont::Blocked { .. })
                );
                task.resumed_onto_int3 = onto_int3.filter(|_| blocked && !delivers);
            }
            (resume.map(|(sig, _)| sig), watch)
        };
        let (sig, watch) = sig;
        // Its syscall stop comes within microseconds: the wait spins for it (#734). So
        // for a handler's return watched for a restart (#722): a handler that returns
        // at once makes its `rt_sigreturn` stops within microseconds too.
        // A syscall catchpoint's thread too (#480): its next syscall stop is usually as
        // close.
        self.watch_resumed |= watch || restart_watch || catching;
        // With the sandbox audit on, every syscall stops too (#492); the wait does not
        // spin for those stops.
        // A handler's frame must not carry RF set for a restart onto a hardware
        // breakpoint (#901).
        self.drop_restart_rf_for_handler(tid, sig);
        let resumed = if watch || restart_watch || catching || audit_on {
            signals::syscall(Pid::from_raw(tid), sig)
        } else {
            signals::cont(Pid::from_raw(tid), sig)
        };
        match resumed {
            Ok(()) => Ok(()),
            // The thread was killed (another thread ran `exit_group`, or a fatal signal)
            // while in its ptrace stop. It is not gone: it becomes a zombie only we can
            // reap, and the leader's exit is not reported until it is. Keep it as running
            // so `wait_any_task` reaps it; that wait drops a non-leader on ECHILD if it
            // really is gone (ECHILD on the leader is an error).
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(anyhow!("PTRACE_CONT {tid}: {e}")),
        }
    }

    /// Wait until any running task of the active target reports. Each task is polled
    /// with a non-blocking `__WALL` wait: a blocking wait on one task would never see
    /// the others (and would deadlock on a leader whose threads are unreaped zombies).
    /// Returns `None` once `deadline` has passed.
    ///
    /// Under a thread-creation storm some task always has a report (#637), so the
    /// deadline is checked on entry, not only after a pass that found none: the caller
    /// absorbs one report per call, and a `continue {timeout_ms}` would otherwise never
    /// time out. Each pass starts after the task that reported last
    /// (`Tasks::wait_cursor`): starting from the lowest tid, the creating threads' clone
    /// events starved every later task, so new threads sat in their start-up stop and
    /// dead ones went unreaped, by the thousand.
    ///
    /// After a thread was resumed to its next syscall stop (`watch_for_mask_restore`, or
    /// a handler watched for a restart, `Task::restart_watch`), passes yield instead of
    /// napping for up to `WATCH_SPIN`: that stop comes within microseconds, and a thread
    /// creation or a handler's return takes several such round trips (#734, #722).
    pub(super) fn wait_any_task(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<(i32, WaitStatus)>> {
        let mut nap = Duration::from_micros(100);
        let spin_until =
            std::mem::take(&mut self.watch_resumed).then(|| Instant::now() + WATCH_SPIN);
        let mut idle_since = None;
        // A `continue` that sees no event looks for a deadlock on a stopped target about
        // once a second (#468).
        let mut blocked_check_due = Instant::now() + blocked::BLOCKED_CHECK_EVERY;
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            if let Some((tid, status)) = self.adopt_unannounced_if_due()? {
                self.note_wait_report(tid, status)?;
                return Ok(Some((tid, status)));
            }
            let slot = self.active_slot()?;
            let leader = slot.pid.as_raw();
            let running = slot.tasks.running();
            if running.is_empty() {
                // Only an untraced leader's pid is left to poll, for the exec of a
                // worker that took it over (`poll_untraced_leader`): that report comes
                // at once, or never.
                let since = *idle_since.get_or_insert_with(Instant::now);
                if slot.tasks.leader_traced() || since.elapsed() >= UNTRACED_LEADER_LIMIT {
                    bail!("internal: no running thread to wait for");
                }
            }
            if let Some(status) = self.poll_untraced_leader()? {
                self.last_stop_at = (threads::monotonic_ns(), false);
                return Ok(Some((leader, status)));
            }
            // A pass over thousands of threads costs a `waitpid` each: skipped when no
            // report waits at all (#664).
            let running = if report_waiting() {
                running
            } else {
                Vec::new()
            };
            for tid in running {
                match waitpid(
                    Pid::from_raw(tid),
                    Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
                ) {
                    Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                    Ok(status) => {
                        self.note_wait_report(tid, status)?;
                        return Ok(Some((tid, status)));
                    }
                    Err(Errno::ECHILD) if tid != leader => {
                        self.active_slot_mut()?.tasks.remove(tid);
                    }
                    Err(e) => return Err(anyhow!("waitpid {tid}: {e} (ESRCH)")),
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            wait_abandoned()?;
            if spin_until.is_some_and(|t| Instant::now() < t) {
                std::thread::yield_now();
                continue;
            }
            if nap >= MAX_NAP && Instant::now() >= blocked_check_due {
                blocked_check_due = Instant::now() + blocked::BLOCKED_CHECK_EVERY;
                self.stop_if_blocked_on_session_target(leader)?;
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(MAX_NAP);
        }
    }

    /// Inside a `continue` of `leader` (the interrupt gate has it running), with no
    /// SIGSTOP of this kind sent yet: when the target is blocked on a stopped target of
    /// this session, SIGSTOP it through the gate, as a human interrupt does. The wait
    /// loop then takes that stop, and `cont_inner` reports it with `blocked_on` (#468).
    fn stop_if_blocked_on_session_target(&mut self, leader: i32) -> Result<()> {
        if self.blocked_on.is_some() || self.gate.lock().running != Some(leader) {
            return Ok(());
        }
        if let Some(blocked) = self.blocked_on_session_target() {
            if self.gate.interrupt()?.was_running {
                self.blocked_on = Some(blocked);
            }
        }
        Ok(())
    }

    /// `wait_any_task` took `status` from `tid`: the next pass starts after it, and a
    /// task that is not gone is in a ptrace stop.
    fn note_wait_report(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        self.last_stop_at = (threads::monotonic_ns(), false);
        let tasks = &mut self.active_slot_mut()?.tasks;
        tasks.wait_cursor = tid;
        if !matches!(status, WaitStatus::Exited(..) | WaitStatus::Signaled(..)) {
            if let Some(t) = tasks.get_mut(tid) {
                t.stopped = true;
            }
        }
        Ok(())
    }

    /// `adopt_unannounced`, at most once every `unannounced_scan_interval`: the wait
    /// loops call it on every pass.
    pub(super) fn adopt_unannounced_if_due(&mut self) -> Result<Option<(i32, WaitStatus)>> {
        let now = Instant::now();
        if now < self.unannounced_scan_due {
            return Ok(None);
        }
        let threads = self.active_slot()?.tasks.len();
        self.unannounced_scan_due = now + unannounced_scan_interval(threads);
        self.adopt_unannounced()
    }

    /// Take the active target's `unannounced_tracees` into the task table, each as a
    /// new thread waiting for its start-up stop (#656), all of them in one scan (#664).
    /// The first one with a report pending hands it back, for the caller to absorb as
    /// any other task's: its start-up SIGSTOP, its exit stop, or its death. The rest
    /// are waited for with the other running tasks.
    pub(super) fn adopt_unannounced(&mut self) -> Result<Option<(i32, WaitStatus)>> {
        let mut report = None;
        for tid in unannounced_tracees(&self.active_slot()?.tasks) {
            // Not the leftover poller's any more: its stops are ours to take.
            reclaim_traced(tid);
            if report.is_some() {
                self.active_slot_mut()?.tasks.add_new_thread(tid);
                continue;
            }
            let status = waitpid(
                Pid::from_raw(tid),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
            );
            let tasks = &mut self.active_slot_mut()?.tasks;
            match status {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => tasks.add_new_thread(tid),
                Ok(status) => {
                    tasks.add_new_thread(tid);
                    if let Some(t) = tasks.get_mut(tid) {
                        t.awaiting_initial_stop =
                            matches!(status, WaitStatus::Stopped(_, Signal::SIGSTOP));
                    }
                    tracing::debug!(tid, ?status, "took over an unannounced thread");
                    report = Some((tid, status));
                }
                Err(_) => {}
            }
        }
        Ok(report)
    }

    /// Handle one report from a running target. Thread births and exits, forks, execs,
    /// start-up SIGSTOPs, stale SIGSTOPs and pass-through signals are absorbed (the task
    /// is resumed and `None` returned); anything the agent must see is returned.
    pub(super) fn absorb_task_event(
        &mut self,
        tid: i32,
        status: WaitStatus,
    ) -> Result<Option<TaskStop>> {
        let leader = self.active_slot()?.pid.as_raw();
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if let Some(end) = self.process_end(tid, status) {
                    return Ok(Some(TaskStop::Gone(end)));
                }
                self.note_thread_death(tid, status)?;
                Ok(None)
            }
            WaitStatus::PtraceEvent(_, _, event) => {
                if self.track_ptrace_event(tid, event) {
                    return Ok(Some(TaskStop::Exiting(tid)));
                }
                self.resume_task(tid)?;
                Ok(None)
            }
            WaitStatus::PtraceSyscall(_) => {
                // Both on every syscall stop: the sandbox audit (#492) records even
                // when a catchpoint (#480) takes the stop.
                self.audit_syscall_stop(tid);
                // A syscall catchpoint's stop (#480); any other is resumed at once,
                // without an all-stop.
                if self.take_syscall_stop(tid)? {
                    self.gate.on_stop(leader, false);
                    return Ok(Some(TaskStop::Stopped(tid, status)));
                }
                self.resume_task(tid)?;
                Ok(None)
            }
            WaitStatus::Stopped(_, sig) => {
                let (initial, ours) = self
                    .active_slot()?
                    .tasks
                    .get(tid)
                    .map(|t| (t.awaiting_initial_stop, t.sigstop_pending))
                    .unwrap_or((false, false));
                if sig == Signal::SIGSTOP && initial {
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        t.awaiting_initial_stop = false;
                    }
                    self.install_hw_on(tid);
                    self.resume_task(tid)?;
                    return Ok(None);
                }
                if sig == Signal::SIGSTOP && ours {
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        t.sigstop_pending = false;
                    }
                    // Someone else's SIGSTOP that ours merged into (#614) is reported.
                    if !self.merged_sigstop_is_foreign(tid)? {
                        self.resume_task(tid)?;
                        return Ok(None);
                    }
                }
                if sig == Signal::SIGSTOP {
                    return match self.gate.on_stop(leader, true) {
                        StopDisposition::Interrupted => Ok(Some(TaskStop::Interrupted(tid))),
                        StopDisposition::Stale => {
                            self.resume_task(tid)?;
                            Ok(None)
                        }
                        StopDisposition::Normal => Ok(Some(TaskStop::Stopped(tid, status))),
                    };
                }
                // `signal_policy` stop=false: passed through (or dropped, pass=false)
                // without a stop. A debugger SIGTRAP always stops.
                if self.passes_quietly(tid, sig) {
                    let pass = self.active_slot()?.signal_policy.passes(sig);
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        if pass {
                            t.deliver = Some(sig);
                        }
                    }
                    self.resume_task(tid)?;
                    return Ok(None);
                }
                self.gate.on_stop(leader, false);
                Ok(Some(TaskStop::Stopped(tid, status)))
            }
            _ => Ok(None),
        }
    }

    /// SIGSTOP every other running task and wait until each is in a ptrace stop. A task
    /// that stops for another reason first (a breakpoint in a second thread) keeps that
    /// stop in `held`. Returns the leader's exit status if the process died meanwhile.
    /// With `deadline`, gives up then and leaves the threads that have not stopped
    /// running (with their SIGSTOP pending); the caller checks `tasks.all_stopped()`.
    pub(super) fn stop_other_tasks(
        &mut self,
        except: i32,
        deadline: Option<Instant>,
    ) -> Result<Option<WaitStatus>> {
        let leader = self.active_slot()?.pid.as_raw();
        // A task dying past its exit stop takes no SIGSTOP: it is neither signalled
        // nor waited for here, and `wait_any_task` reaps it later.
        let to_signal: Vec<i32> = {
            let tasks = &self.active_slot()?.tasks;
            tasks
                .stoppable()
                .into_iter()
                .filter(|tid| {
                    *tid != except
                        && tasks.get(*tid).is_some_and(|t| {
                            !t.awaiting_initial_stop
                                && (!t.sigstop_pending || own_sigstop_discarded(*tid))
                        })
                })
                .collect()
        };
        for tid in to_signal {
            self.send_own_sigstop(leader, tid)?;
        }
        let mut nap = Duration::from_micros(50);
        let mut adopted_all = false;
        loop {
            // Every task is polled, `except` and those already stopped included: a thread
            // killed in its ptrace stop by another's `exit_group` or `execve` stops again
            // at its exit or dies, and the leader's end (or the exec) waits for it.
            if let Some(Collected::Gone(gone)) = self.collect_reports(None)? {
                return Ok(Some(gone));
            }
            let waiting = self
                .active_slot()?
                .tasks
                .stoppable()
                .into_iter()
                .any(|tid| tid != except);
            if !waiting && !adopted_all {
                // Unannounced threads are in a ptrace stop already: once in the table
                // (#664), they are stopped threads like the others, and the next pass
                // collects their stops.
                adopted_all = true;
                let known = self.active_slot()?.tasks.len();
                if let Some((tid, status)) = self.adopt_unannounced()? {
                    if let Some(Collected::Gone(gone)) = self.absorb_bystander(tid, status)? {
                        return Ok(Some(gone));
                    }
                }
                if self.active_slot()?.tasks.len() != known {
                    continue;
                }
            }
            if !waiting {
                return Ok(None);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            wait_abandoned()?;
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(2));
        }
    }

    /// SIGSTOP task `tid` of `leader`'s group to stop it with the others, noted as
    /// Petard's own (`sigstop_pending`), as `stop_other_tasks` does.
    ///
    /// A task in another thread group (a raw `clone(CLONE_VM)` child kept as a task,
    /// #810) is sent it with its own tgid: with the leader's, `tgkill` fails with ESRCH,
    /// read as an exiting task, and the child is never stopped.
    pub(super) fn send_own_sigstop(&mut self, leader: i32, tid: i32) -> Result<()> {
        let tgid = match self.active_slot() {
            Ok(slot) if slot.pid.as_raw() == leader => slot.tgid_of_task(tid),
            _ => super::attach_stop::tgid_for(leader, tid),
        };
        let wchan = read_wchan(tgid, tid);
        let r = unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, libc::SIGSTOP) };
        let failed = (r != 0).then(Errno::last);
        let slot = self.active_slot_mut()?;
        match failed {
            None => {
                if let Some(t) = slot.tasks.get_mut(tid) {
                    t.sigstop_pending = true;
                    t.wchan_before_stop = wchan;
                }
            }
            // Exiting: it stays running, so the all-stop's wait reaps it (or drops it on
            // ECHILD). Dropping it unreaped would hide the leader's exit.
            Some(Errno::ESRCH) => {}
            Some(_) => slot.tasks.remove(tid),
        }
        Ok(())
    }

    /// Poll every task but `skip` once and take what it reported while the target is
    /// meant to be all-stopped (`absorb_bystander`). Reaped threads leave the table.
    /// Returns the leader's end, or the leader's PTRACE_EVENT_EXEC (its stop is kept).
    pub(super) fn collect_reports(&mut self, skip: Option<i32>) -> Result<Option<Collected>> {
        if let Some(status) = self.poll_untraced_leader()? {
            let leader = self.active_slot()?.pid.as_raw();
            if let Some(collected) = self.absorb_bystander(leader, status)? {
                return Ok(Some(collected));
            }
        }
        let slot = self.active_slot()?;
        let leader = slot.pid.as_raw();
        let tids: Vec<i32> = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|tid| Some(*tid) != skip)
            .collect();
        for tid in tids {
            let status = match waitpid(
                Pid::from_raw(tid),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
            ) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => continue,
                Ok(s) => s,
                Err(Errno::ECHILD) if tid != leader => {
                    self.active_slot_mut()?.tasks.remove(tid);
                    continue;
                }
                Err(e) => bail!("waitpid leader {tid}: {e}"),
            };
            if let Some(collected) = self.absorb_bystander(tid, status)? {
                return Ok(Some(collected));
            }
        }
        if let Some((tid, status)) = self.adopt_unannounced_if_due()? {
            if let Some(collected) = self.absorb_bystander(tid, status)? {
                return Ok(Some(collected));
            }
        }
        self.note_silent_deaths(skip)?;
        Ok(None)
    }

    /// A thread the group's kill (a fatal signal, `exit_group`) took while it ran can
    /// become a zombie without an exit stop: with the kill's SIGKILL pending, the kernel
    /// skips its `PTRACE_EVENT_EXIT` stop. It never stops again, so it counts as dying,
    /// as if resumed from its exit stop, and nothing waits for it to take a SIGSTOP
    /// (#589). A zombie leader is reaped once the others are.
    fn note_silent_deaths(&mut self, skip: Option<i32>) -> Result<()> {
        let tasks = &mut self.active_slot_mut()?.tasks;
        for tid in tasks.tids() {
            if Some(tid) == skip {
                continue;
            }
            let Some(t) = tasks.get_mut(tid) else {
                continue;
            };
            if !t.stopped && !t.exit_seen && matches!(task_state(tid), Some('Z' | 'X')) {
                t.exit_seen = true;
                t.sigstop_pending = false;
            }
        }
        Ok(())
    }

    /// `tid` reported `status` while another thread's stop is being taken or stepped.
    /// Deaths are reaped. An exit stop (a thread killed in its stop by `exit_group`, a
    /// fatal signal or another thread's `execve`) is held if `stop_at_exit` asks for it
    /// and any held signal stop is dropped as stale (#540); otherwise the thread is let
    /// go at once: `de_thread` and the leader's end both wait for it (#575). Any other
    /// stop leaves the task stopped, a real signal held for the next `continue`.
    fn absorb_bystander(&mut self, tid: i32, status: WaitStatus) -> Result<Option<Collected>> {
        let leader = self.active_slot()?.pid.as_raw();
        if matches!(status, WaitStatus::PtraceSyscall(_)) {
            // A denied call entered while the threads were being stopped counts too.
            self.audit_syscall_stop(tid);
        }
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if let Some(end) = self.process_end(tid, status) {
                    return Ok(Some(Collected::Gone(end)));
                }
                self.note_thread_death(tid, status)?;
                return Ok(None);
            }
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                let report = self.track_ptrace_event(tid, libc::PTRACE_EVENT_EXIT);
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    t.stopped = true;
                    t.drop_held_signal_stop();
                    if report && t.held.is_none() {
                        t.hold(status);
                    }
                }
                if !report {
                    self.let_exit(tid);
                }
                return Ok(None);
            }
            WaitStatus::PtraceEvent(_, _, event) => {
                self.track_ptrace_event(tid, event);
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    t.stopped = true;
                }
                if event == libc::PTRACE_EVENT_EXEC && tid == leader {
                    return Ok(Some(Collected::Exec));
                }
                return Ok(None);
            }
            // A syscall stop (#480): a catchpoint's is held to report, any other leaves
            // the thread stopped there, resumed with the others.
            WaitStatus::PtraceSyscall(_) => {
                let hit = self.take_syscall_stop(tid)?;
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    t.stopped = true;
                    if hit && t.held.is_none() {
                        t.hold(status);
                    } else if hit {
                        t.syscall_hit = None;
                    }
                }
                return Ok(None);
            }
            _ => {}
        }
        let merged = self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.sigstop_pending);
        let foreign_stop = matches!(status, WaitStatus::Stopped(_, Signal::SIGSTOP))
            && if merged {
                self.merged_sigstop_is_foreign(tid)?
            } else {
                stopped_by_foreign_sigstop(tid, self.active_slot()?.tasks.petard_pid)
            };
        let quiet = matches!(status, WaitStatus::Stopped(_, sig) if self.passes_quietly(tid, sig));
        let mut new_thread = false;
        let slot = self.active_slot_mut()?;
        let policy = &slot.signal_policy;
        if let Some(t) = slot.tasks.get_mut(tid) {
            t.stopped = true;
            if let WaitStatus::Stopped(_, sig) = status {
                if sig == Signal::SIGSTOP && t.sigstop_pending {
                    // Ours, unless someone else's SIGSTOP was pending first and ours
                    // merged into it (#614): that one is held, to be reported and kept
                    // by `detach` as any SIGSTOP someone else sends.
                    t.sigstop_pending = false;
                    if foreign_stop && t.held.is_none() {
                        t.hold(status);
                    }
                } else if sig == Signal::SIGSTOP && t.awaiting_initial_stop {
                    t.awaiting_initial_stop = false;
                    new_thread = true;
                } else if quiet {
                    // Passed through on the next resume, or dropped (`pass: false`).
                    if policy.passes(sig) {
                        t.deliver = Some(sig);
                    }
                } else if (sig != Signal::SIGSTOP || foreign_stop) && t.held.is_none() {
                    t.hold(status);
                }
            }
        }
        if new_thread {
            self.install_hw_on(tid);
        }
        Ok(None)
    }

    /// Take a SIGSTOP of Petard's out of a queue without a SIGCONT (#675): `tid`'s own
    /// queue, or the process's (`shared`). A SIGCONT discards it too, but the program's
    /// SIGCONT handler runs for that one, and a user's SIGCONT sent meanwhile merges into
    /// it. Instead the stopped thread is resumed with that SIGSTOP the first signal it
    /// dequeues: it stops in the SIGSTOP's signal-delivery-stop before it runs an
    /// instruction, and the SIGSTOP is suppressed there, at its next resume. Only a thread
    /// whose stop holds nothing for that resume, and whose stop goes straight to its
    /// signal queue when resumed (`resumes_into_signal_queue`, #676): never one at a
    /// ptrace event stop, and one at a syscall-entry stop, which makes its call first,
    /// only when the target is being let go (`letting_go`). Its stop's siginfo is put
    /// back. True once taken. Another stop that comes instead is held as a bystander's.
    /// The thread is prodded with a SIGSTOP of its own when it does not stop at once; a
    /// prod left queued once it took the SIGSTOP it was resumed for (the tracer looked
    /// too late) is taken as well, or stays Petard's (`sigstop_pending`, #676).
    pub(super) fn swallow_queued_sigstop(
        &mut self,
        tid: i32,
        shared: bool,
        letting_go: bool,
    ) -> Result<bool> {
        let slot = self.active_slot()?;
        // A task in another thread group is prodded and sent its signals back with its own
        // tgid (#810).
        let tgid = slot.tgid_of_task(tid);
        let petard_pid = slot.tasks.petard_pid;
        let Some(task) = slot.tasks.get(tid) else {
            return Ok(false);
        };
        // A thread's own SIGSTOP is dequeued before any signal of the process's: one
        // that holds a trap or signal to report takes it too (#676).
        let holding = !shared && task.holds_only_a_signal_stop();
        if !(task.holds_nothing_for_resume() || holding)
            || !resumes_into_signal_queue(tid, letting_go)
        {
            return Ok(false);
        }
        // Blocked signals stay queued: they are not taken before the SIGSTOP (#676).
        let (own, group) = pending_masks(tid);
        let blocked = blocked_mask(tid);
        let first = if shared {
            own & !blocked == 0 && dequeues_sigstop_first(group, blocked)
        } else {
            dequeues_sigstop_first(own, blocked)
        };
        let queued = queued_siginfo(tid, libc::SIGSTOP, shared);
        if !first || queued.is_none() || threads::is_foreign_sigstop(queued, petard_pid) {
            return Ok(false);
        }
        let tp = Pid::from_raw(tid);
        let before = ptrace::getsiginfo(tp).ok();
        #[cfg(test)]
        if holding {
            send_in_holding_swallow(tgid, tid);
        }
        // Round 0 takes the queued SIGSTOP. A thread prodded with a SIGSTOP of its own
        // after it took that one (the tracer was late to look, #676) has the prod still
        // queued to it: the next rounds take that one too, from its own queue.
        let mut taken = false;
        let mut from_shared = shared;
        for round in 0..SWALLOW_ROUNDS {
            let Some((status, prodded)) = self.resume_to_take_sigstop(tid, tgid, round == 0)?
            else {
                let resumed = self
                    .active_slot()?
                    .tasks
                    .get(tid)
                    .is_some_and(|t| !t.stopped);
                if resumed {
                    tracing::warn!(
                        tid,
                        "a thread resumed to take a queued SIGSTOP did not stop"
                    );
                }
                return Ok(taken);
            };
            let ours = matches!(status, WaitStatus::Stopped(_, Signal::SIGSTOP))
                && !threads::is_foreign_sigstop(
                    ptrace::getsiginfo(tp).ok().map(SigInfo::from),
                    petard_pid,
                );
            // The prod is queued to the thread itself, whose own queue it takes from
            // first, and only one SIGSTOP is queued per queue: one still in its own queue
            // now is the prod, so the SIGSTOP this stop took is the one it was resumed
            // for. With none left there, a prodded thread took the prod instead of the
            // process's SIGSTOP (its own queued one merges with the prod: taken).
            let own_left = pending_in(tid, libc::SIGSTOP).0;
            if holding && !ours {
                // A signal sent to it meanwhile, dequeued first: it holds a stop already,
                // so the signal is queued to it again, and its held stop's siginfo put
                // back. An exit stop or death is taken as any bystander's.
                if let WaitStatus::Stopped(_, sig) = status {
                    let si = ptrace::getsiginfo(tp).ok().map(SigInfo::from);
                    requeue_signal_with(tgid, tid, sig, si);
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        t.stopped = true;
                    }
                    if let Some(si) = before {
                        let _ = ptrace::setsiginfo(tp, &si);
                    }
                } else {
                    let _ = self.absorb_bystander(tid, status)?;
                }
                return Ok(taken);
            }
            if !ours || (prodded && from_shared && !own_left) {
                // Held, or Petard's prod taken as such (`sigstop_pending`).
                let _ = self.absorb_bystander(tid, status)?;
                return Ok(taken);
            }
            taken = true;
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                t.stopped = true;
                t.sigstop_pending = own_left;
            }
            if !own_left {
                break;
            }
            from_shared = false;
        }
        if let Some(si) = before {
            let _ = ptrace::setsiginfo(tp, &si);
        }
        Ok(taken)
    }

    /// One round of `swallow_queued_sigstop`: resume `tid` with PTRACE_CONT and wait for
    /// its next stop. Not stopped within `SWALLOW_GRACE`, it is sent a SIGSTOP of
    /// Petard's (the prod, `sigstop_pending`) and waited for as long again. Returns the
    /// stop and whether the prod was sent; `None` when it did not stop.
    fn resume_to_take_sigstop(
        &mut self,
        tid: i32,
        tgid: i32,
        first_round: bool,
    ) -> Result<Option<(WaitStatus, bool)>> {
        let tp = Pid::from_raw(tid);
        if signals::cont(tp, None).is_err() {
            return Ok(None);
        }
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.stopped = false;
        }
        #[cfg(test)]
        let mut late = first_round && swallow_late_for_test();
        #[cfg(not(test))]
        let (mut late, _) = (false, first_round);
        let poll = || waitpid(tp, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG));
        let mut deadline = Instant::now() + SWALLOW_GRACE;
        let mut prodded = false;
        #[cfg(test)]
        if first_round
            && SWALLOW_PROD_AT_ONCE
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                )
                .is_ok()
        {
            self.send_take_prod(tgid, tid)?;
            prodded = true;
        }
        loop {
            match poll() {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                Ok(status) => return Ok(Some((status, prodded))),
                Err(_) => return Ok(None),
            }
            // Tests only: the tracer is preempted past the grace before it looks again,
            // its last look made before the thread stopped (#676).
            if std::mem::take(&mut late) {
                std::thread::sleep(SWALLOW_GRACE + Duration::from_millis(50));
                deadline = Instant::now();
            } else if Instant::now() >= deadline {
                if prodded {
                    return Ok(None);
                }
                // Look once more: a tracer that was late to look finds the thread stopped
                // already, with no prod sent.
                match poll() {
                    Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                    Ok(status) => return Ok(Some((status, prodded))),
                    Err(_) => return Ok(None),
                }
            }
            if Instant::now() >= deadline {
                // Not stopped at once: stopped as any other thread is.
                self.send_take_prod(tgid, tid)?;
                prodded = true;
                deadline = Instant::now() + SWALLOW_GRACE;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    /// The prod of `resume_to_take_sigstop`: a SIGSTOP of Petard's to `tid`, named with
    /// `tgid` (the task's own for one in another thread group, #810), noted as Petard's
    /// (`sigstop_pending`).
    fn send_take_prod(&mut self, tgid: i32, tid: i32) -> Result<()> {
        // SAFETY: tgkill takes plain integers.
        let sent = unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, libc::SIGSTOP) };
        #[cfg(test)]
        if sent == 0 {
            SWALLOW_PRODS_SENT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        #[cfg(not(test))]
        let _ = sent;
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.sigstop_pending = true;
        }
        Ok(())
    }

    /// `tid` is in a SIGSTOP stop while a SIGSTOP of Petard's was queued for it: true
    /// when the stop is someone else's that ours merged into (#614). A thread taken over
    /// with its start-up SIGSTOP still queued (`Task::startup_sigstop_queued`) reads its
    /// first `SI_USER` from pid 0 as that one, not as a sender outside the pid namespace
    /// (#628).
    pub(super) fn merged_sigstop_is_foreign(&mut self, tid: i32) -> Result<bool> {
        let si = ptrace::getsiginfo(Pid::from_raw(tid))
            .ok()
            .map(SigInfo::from);
        let tasks = &mut self.active_slot_mut()?.tasks;
        let petard_pid = tasks.petard_pid;
        if let Some(t) = tasks.get_mut(tid) {
            if std::mem::take(&mut t.startup_sigstop_queued)
                && threads::reads_as_startup_sigstop(si)
            {
                return Ok(false);
            }
        }
        Ok(threads::is_foreign_sigstop(si, petard_pid))
    }

    /// Resume `tid` from an exit stop nobody is shown: it dies, and its death is reaped
    /// by the next poll.
    fn let_exit(&mut self, tid: i32) {
        if let Ok(slot) = self.active_slot_mut() {
            if let Some(t) = slot.tasks.get_mut(tid) {
                t.stopped = false;
            }
        }
        let _ = signals::cont(Pid::from_raw(tid), None);
    }

    /// Before a resume: take what the tasks reported since the last stop. A SIGKILL
    /// (from outside, or with `exit_group` or `execve` of another thread) wakes a task
    /// out of its ptrace stop; it stops again at its exit or dies. Tasks seen stopped
    /// that are no longer in a tracing stop are waited for (up to `SETTLE_LIMIT`), so
    /// their exit stop or death is known before anything is written or stepped (#582).
    /// Returns the process's end if it is over.
    pub(super) fn settle_reports(&mut self) -> Result<Option<StopReason>> {
        let deadline = Instant::now() + SETTLE_LIMIT;
        let mut nap = Duration::from_micros(50);
        loop {
            let woken: Vec<i32> = {
                let tasks = &self.active_slot()?.tasks;
                tasks
                    .tids()
                    .into_iter()
                    .filter(|t| tasks.get(*t).is_some_and(|x| x.stopped))
                    .filter(|t| task_state(*t) != Some('t'))
                    .collect()
            };
            if let Some(Collected::Gone(status)) = self.collect_reports(None)? {
                return Ok(Some(self.process_gone_reason(status)));
            }
            if woken.is_empty() || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(2));
        }
    }
}

/// The SIGSTOP Petard queued for `tid` (`Task::sigstop_pending`), which has not stopped
/// it yet, is gone: a SIGCONT discarded it (#637). Nothing would ever stop the thread
/// then, and every later `continue` handed back with it in `unstopped_tids` without
/// resuming the target. Another is sent, as the attach does (#628). `SigPnd`/`ShdPnd`
/// are read under the signal lock, which the thread holds from dequeuing a SIGSTOP to
/// entering its stop (`t`): read before the state, a SIGSTOP taken but not collected
/// yet shows as either queued or `t`, never as lost.
fn own_sigstop_discarded(tid: i32) -> bool {
    !sigstop_pending(tid) && !matches!(task_state(tid), Some('t' | 'Z' | 'X') | None)
}

/// Thread ids of `pid`'s process in /proc, the leader included.
fn task_tids(pid: i32) -> Vec<i32> {
    let Ok(dir) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

/// Threads of `pid`'s process whose tracer is this thread, the leader included.
pub(super) fn traced_threads(pid: i32) -> Vec<i32> {
    task_tids(pid)
        .into_iter()
        .filter(|&tid| is_traced_by_us(tid))
        .collect()
}

/// Threads of the process of `tasks` traced by this thread but missing from the table
/// (#656). The kernel attaches every new thread of a traced process, but Petard learns
/// of it from its creator's PTRACE_EVENT_CLONE stop, and a creator killed in or before
/// that stop (by another thread's `execve` or `exit_group`, or a fatal signal) never
/// reports it. Such a thread sits in its start-up stop, or, killed too, in its exit
/// stop or as a zombie only its tracer can reap; `de_thread` and the leader's end wait
/// for it for ever. The leader's pid is left to `poll_untraced_leader`.
pub(super) fn unannounced_tracees(tasks: &Tasks) -> Vec<i32> {
    task_tids(tasks.leader)
        .into_iter()
        .filter(|&tid| tid != tasks.leader && !tasks.contains(tid) && is_traced_by_us(tid))
        .collect()
}

/// What a running target reported that the agent must see.
pub(super) enum TaskStop {
    Stopped(i32, WaitStatus),
    Interrupted(i32),
    /// PTRACE_EVENT_EXIT stop that `stop_at_exit` asks for.
    Exiting(i32),
    Gone(WaitStatus),
}

/// What `collect_reports` hands back instead of absorbing.
pub(super) enum Collected {
    /// The leader's end.
    Gone(WaitStatus),
    /// The leader's PTRACE_EVENT_EXEC (tracked; the leader stays in that stop).
    Exec,
}

/// The longest nap between two `wait_any_task` passes.
const MAX_NAP: Duration = Duration::from_millis(5);

/// How long `wait_any_task` yields rather than naps after a watched thread was resumed
/// to its next syscall stop (#734, #722).
const WATCH_SPIN: Duration = Duration::from_micros(200);

/// How long `settle_reports` waits for killed tasks to reach their exit stop or die.
const SETTLE_LIMIT: Duration = Duration::from_secs(2);

/// How long `swallow_queued_sigstop` waits for the thread it resumed to stop again: at
/// once, as it takes the SIGSTOP before it runs an instruction.
const SWALLOW_GRACE: Duration = Duration::from_millis(100);

/// Rounds of `swallow_queued_sigstop`: the queued SIGSTOP, then a prod left queued
/// behind it (#676).
const SWALLOW_ROUNDS: usize = 3;

/// How often the wait loops look for `unannounced_tracees` in a process of `threads`
/// threads. The look reads a `/proc` entry per thread (about 1 ms for 2000 in a debug
/// build), and a `/proc` status per thread missing from the table: the interval grows
/// with the threads, so the look stays a small part of the loop (#664).
pub(super) fn unannounced_scan_interval(threads: usize) -> Duration {
    const BASE: Duration = Duration::from_millis(10);
    const PER_THREAD: Duration = Duration::from_micros(50);
    const LIMIT: Duration = Duration::from_millis(250);
    (PER_THREAD * u32::try_from(threads).unwrap_or(u32::MAX)).clamp(BASE, LIMIT)
}

/// Some child or tracee of this process has a report waiting: `waitid` with `WNOWAIT`
/// leaves it to be collected. Any error but "no child at all" counts as one waiting.
fn report_waiting() -> bool {
    // SAFETY: an all-zero siginfo_t is a valid value; waitid writes it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid for the kernel to write.
    let rc = unsafe {
        libc::waitid(
            libc::P_ALL,
            0,
            &mut info,
            libc::WEXITED | libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL,
        )
    };
    if rc != 0 {
        return Errno::last() != Errno::ECHILD;
    }
    // SAFETY: waitid filled `info` (si_pid is 0 when no child had a report).
    unsafe { info.si_pid() != 0 }
}
