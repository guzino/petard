// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Turning each task's wait status into a reported stop: breakpoint, watchpoint,
//! signal, exit and process-end reports.

use super::*;

/// `note` of a breakpoint, hardware breakpoint or watchpoint stop whose trap merged into
/// the program's blocked, pending SIGTRAP (#657).
const MERGED_PROGRAM_TRAP_NOTE: &str = "the program had SIGTRAP blocked and pending: this \
    trap merged into it, and the kernel unblocked SIGTRAP and reset its handler to SIG_DFL. \
    Petard queues the program's SIGTRAP again, blocked, on the next continue (or detach); \
    the handler cannot be restored, so the program dies of that SIGTRAP if it unblocks it \
    without installing its handler again";

/// The syscall a thread at its PTRACE_EVENT_EXIT stop was in, in its own ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitSyscall {
    /// `exit_group`: this thread ends the process.
    Group,
    /// `exit`: this thread ends alone (`pthread_exit`).
    Thread,
    Other,
}

impl DebugSession {
    /// `tid` is in its PTRACE_EVENT_EXIT stop. Works out whether this exit ends the
    /// whole process: a fatal signal (the exit status says so), `exit_group` (the
    /// syscall the task is in), or the last live thread leaving. A thread in plain
    /// `exit` ends alone (`pthread_exit`, the leader's included: it stays a zombie);
    /// any other exit is a thread killed by another's `exit_group` (that thread makes
    /// the process stop) or by an `execve` in another thread (no process exit at all).
    /// Only the first exit that ends the process is the `exiting` stop. Returns true
    /// when `stop_at_exit` asks to report this one.
    ///
    /// The syscall numbers follow the ABI the thread entered the kernel with (#556): an
    /// ia32 task, or a 64-bit one using `int 0x80`, ends with `exit_group` 252 / `exit` 1.
    pub(super) fn note_exit_stop(&mut self, tid: i32) -> bool {
        let tp = Pid::from_raw(tid);
        let status = ptrace::getevent(tp).map(|v| v as i32).unwrap_or(0);
        let shadow = self.breakpoint_shadow();
        let syscall = read_user_regs(tp).ok().map(|r| {
            let (abi, _) = syscall_stop_abi(tid, r.rip, &shadow);
            let (exit, exit_group) = match abi {
                Abi::X86_64 => (libc::SYS_exit, libc::SYS_exit_group),
                Abi::I386 => (1, 252),
            };
            match r.orig_rax as i64 {
                nr if nr == exit_group => ExitSyscall::Group,
                nr if nr == exit => ExitSyscall::Thread,
                _ => ExitSyscall::Other,
            }
        });
        let Ok(slot) = self.active_slot_mut() else {
            return false;
        };
        let last_thread = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|t| *t != tid)
            .all(|t| slot.tasks.get(t).is_some_and(|x| x.exit_seen));
        let signaled = libc::WIFSIGNALED(status);
        let ends_process = signaled || syscall == Some(ExitSyscall::Group) || last_thread;
        let own_exit = syscall == Some(ExitSyscall::Thread);
        let group_exit = ends_process && !slot.process_exit_claimed;
        // A thread that is last only because another's exit_group already ended the
        // process (claimed) was killed by it: no stop of its own (#556).
        let report = match slot.stop_at_exit {
            StopAtExit::Process => group_exit,
            StopAtExit::Threads => group_exit || own_exit || signaled,
            StopAtExit::Never => false,
        };
        if report && group_exit {
            slot.process_exit_claimed = true;
        }
        // A fatal signal or `exit_group` killed every other thread before this exit
        // stop (#540). SIGKILL is left out: on older kernels an `execve` in another
        // thread kills with it, and that process goes on.
        let kill = if signaled && libc::WTERMSIG(status) != libc::SIGKILL {
            Signal::try_from(libc::WTERMSIG(status))
                .ok()
                .map(|sig| WaitStatus::Signaled(tp, sig, false))
        } else if syscall == Some(ExitSyscall::Group) {
            Some(WaitStatus::Exited(tp, libc::WEXITSTATUS(status)))
        } else {
            None
        };
        if let Some(kill) = kill {
            slot.tasks.note_group_killed(kill);
        }
        if let Some(t) = slot.tasks.get_mut(tid) {
            // An exiting task never takes a SIGSTOP we queued.
            t.sigstop_pending = false;
            t.exit_seen = true;
            t.group_exit = report && group_exit;
        }
        report
    }

    /// True once nothing of the target runs its own code again: every thread was killed
    /// (#540), or a thread made the exit stop that ends the process.
    pub(super) fn group_ending(&self) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.tasks.group_killed.is_some() || s.process_exit_claimed)
    }

    /// How the process ended, if `tid` dying with `status` ends it: the leader's own
    /// end, or the last traced thread's when the leader had exited before the attach
    /// and was never traced (#593), given under the leader's pid.
    pub(super) fn process_end(&self, tid: i32, status: WaitStatus) -> Option<WaitStatus> {
        let slot = self.active_slot().ok()?;
        let leader = slot.pid;
        // A worker's `execve` kills the other threads and hands its pid over: the leader's
        // pid then names that live thread, about to report its exec (`poll_untraced_leader`).
        let last_traced = !slot.tasks.leader_traced()
            && slot.tasks.tids() == [tid]
            && matches!(task_state(leader.as_raw()), None | Some('Z' | 'X'));
        if tid != leader.as_raw() && !last_traced {
            return None;
        }
        match status {
            WaitStatus::Exited(_, code) => Some(WaitStatus::Exited(leader, code)),
            WaitStatus::Signaled(_, sig, core) => Some(WaitStatus::Signaled(leader, sig, core)),
            _ => None,
        }
    }

    /// A leader that had exited before the attach is not traced (#593), but a worker's
    /// `execve` gives the exec'ing thread, still traced, the leader's pid: its
    /// PTRACE_EVENT_EXEC comes from that pid. Polls it while it is untraced; a report
    /// takes the thread into the table as the (traced, stopped) leader, and the exec is
    /// then handled as any worker's exec (#541). Until the exec, the zombie leader is not
    /// ours to wait for (ECHILD), or, while its threads live, still alive.
    pub(super) fn poll_untraced_leader(&mut self) -> Result<Option<WaitStatus>> {
        let slot = self.active_slot_mut()?;
        if slot.tasks.leader_traced() {
            return Ok(None);
        }
        let leader = slot.pid;
        match waitpid(leader, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(_) => Ok(None),
            Ok(status) => {
                if !matches!(status, WaitStatus::Exited(..) | WaitStatus::Signaled(..)) {
                    slot.tasks.add_stopped(leader.as_raw());
                }
                Ok(Some(status))
            }
        }
    }

    /// The leader is a zombie (or gone) while every other thread sits in a tracing stop:
    /// its end cannot be reported before theirs.
    pub(super) fn leader_zombie_beside_stopped_threads(&self) -> bool {
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let leader = slot.pid.as_raw();
        matches!(task_state(leader), None | Some('Z' | 'X'))
            && slot.tasks.tids().into_iter().all(|t| {
                t == leader
                    || slot.tasks.get(t).is_some_and(|x| x.stopped) && task_state(t) == Some('t')
            })
    }

    /// The stepped thread `tid` (not the leader) died. Alone (`pthread_exit`), the other
    /// threads still sit in their ptrace stops; killed with the process (`exit_group`,
    /// a fatal signal), they were woken out of them by the kill. The last traced thread
    /// of a process whose leader exited before the attach ends it either way (#593).
    pub(super) fn group_dying_after(&self, tid: i32, status: WaitStatus) -> bool {
        if matches!(status, WaitStatus::Signaled(..)) || self.process_end(tid, status).is_some() {
            return true;
        }
        self.active_slot().is_ok_and(|s| {
            s.tasks.tids().into_iter().any(|t| {
                t != tid && s.tasks.get(t).is_some_and(|x| x.stopped) && task_state(t) != Some('t')
            })
        })
    }

    /// Thread `tid` (not the leader) was reaped with `status`: it leaves the table. A
    /// thread killed by a signal took the whole group with it (#540); SIGKILL is left
    /// out, as an `execve` in another thread also kills with it on older kernels.
    pub(super) fn note_thread_death(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        let tasks = &mut self.active_slot_mut()?.tasks;
        tasks.remove(tid);
        if matches!(status, WaitStatus::Signaled(_, sig, _) if sig != Signal::SIGKILL) {
            tasks.note_group_killed(status);
        }
        Ok(())
    }

    /// Stop reason for an exited or killed process; forgets the target.
    pub(super) fn process_gone_reason(&mut self, status: WaitStatus) -> StopReason {
        let pid = match status {
            WaitStatus::Exited(p, _) | WaitStatus::Signaled(p, _, _) => p,
            _ => return StopReason::default(),
        };
        self.note_process_gone(pid, &status);
        match status {
            WaitStatus::Exited(_, code) => StopReason {
                kind: "exited".into(),
                exit_code: Some(code),
                ..Default::default()
            },
            WaitStatus::Signaled(_, sig, _) => StopReason {
                kind: "signaled".into(),
                signal: Some(format!("{sig:?}")),
                ..Default::default()
            },
            _ => StopReason::default(),
        }
    }

    /// `tid` is in its PTRACE_EVENT_EXIT stop (all other threads already stopped):
    /// `exiting` when this exit ends the process (`note_exit_stop`), `thread_exiting`
    /// for one thread ending. Memory and registers stay readable; the exit cannot be
    /// cancelled and the next resume completes it.
    pub(super) fn report_exiting(&mut self, tid: i32) -> Result<StopReason> {
        let tp = Pid::from_raw(tid);
        let status = ptrace::getevent(tp).map(|v| v as i32).unwrap_or(0);
        let (exit_code, signal) = if libc::WIFSIGNALED(status) {
            let sig = Signal::try_from(libc::WTERMSIG(status))
                .map(|s| format!("{s:?}"))
                .unwrap_or_else(|_| format!("signal {}", libc::WTERMSIG(status)));
            (None, Some(sig))
        } else {
            (Some(libc::WEXITSTATUS(status)), None)
        };
        let slot = self.active_slot_mut()?;
        slot.tasks.current = tid;
        let mut group_exit = false;
        if let Some(t) = slot.tasks.get_mut(tid) {
            t.exiting = true;
            group_exit = t.group_exit;
        }
        let threads_total = slot.tasks.len();
        let kind = if group_exit {
            let pc = get_user_regs(tp)
                .ok()
                .and_then(|r| r.get("rip").and_then(Value::as_u64));
            slot.final_state = Some(serde_json::json!({
                "tid": tid,
                "pc": pc,
                "exit_code": exit_code,
                "signal": signal,
            }));
            "exiting"
        } else {
            "thread_exiting"
        };
        self.sync_ir_process("stopped");
        let _ = self.refresh_threads_ir(&self.ir.process_node_id().unwrap_or_default());
        Ok(StopReason {
            kind: kind.into(),
            signal,
            exit_code,
            tid: Some(tid),
            threads: (threads_total > 1).then_some(threads_total),
            ..Default::default()
        })
    }

    /// Classify a stop of thread `tid` (all other threads already stopped): software
    /// breakpoint (RIP rewound, rearm pending), hardware breakpoint, data watchpoint,
    /// single-step or signal. Makes `tid` the current thread.
    pub(super) fn report_task_stop(&mut self, tid: i32, status: WaitStatus) -> Result<StopReason> {
        let tp = Pid::from_raw(tid);
        if let Ok(slot) = self.active_slot_mut() {
            slot.tasks.current = tid;
        }
        let threads_total = self.active_slot().map(|s| s.tasks.len()).unwrap_or(1);
        let sig = match status {
            WaitStatus::Stopped(_, sig) => sig,
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                return Ok(self.process_gone_reason(status));
            }
            // A held exit stop, or the one a step ran into.
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                return self.report_exiting(tid);
            }
            other => {
                self.sync_ir_process("stopped");
                return Ok(StopReason {
                    kind: format!("other:{other:?}"),
                    tid: Some(tid),
                    ..Default::default()
                });
            }
        };
        // A held stop's siginfo was read when it was seen; the thread may have left that
        // signal-delivery-stop since (step-off retry). While `held` is still set, the
        // stop reported is another one (the fault of a step-off that held a signal,
        // #622): the held one keeps its siginfo for its own report.
        let held_siginfo = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .filter(|t| t.held.is_none())
            .and_then(|t| t.held_siginfo.take());
        let si = held_siginfo
            .or_else(|| ptrace::getsiginfo(tp).ok().map(SigInfo::from))
            .filter(|si| si.signo() == sig.as_i32());
        let stop_pc = get_user_regs(tp)
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        // A debugger trap merged into the program's blocked, pending SIGTRAP (#657): an
        // int3 of a breakpoint of ours, RIP one byte past it, is that breakpoint's hit.
        let program_trap = self
            .active_slot()?
            .tasks
            .get(tid)
            .filter(|_| sig == Signal::SIGTRAP)
            .and_then(|t| merged_program_trap(t, tid, si, stop_pc));
        // Or one the program's unblocked SIGTRAP merged into as it trapped (a thread-
        // directed timer's, say): that signal goes back to the program, pending.
        let raced = program_trap.is_none()
            && sig == Signal::SIGTRAP
            && stop_pc.is_some_and(|pc| self.int3_raced_by_program_trap(tid, si, pc));
        let int3_site = raced
            || program_trap.is_some() && stop_pc.is_some_and(|pc| self.int3_planted_before(tp, pc));
        let slot = self.active_slot_mut()?;
        let pass = slot.signal_policy.passes(sig);
        let tgid = slot.pid.as_raw();
        if let Some(t) = slot.tasks.get_mut(tid) {
            // A SIGTRAP is pending only once no breakpoint claims it (below).
            if let Some(d) = threads::deliverable(sig, si).filter(|_| sig != Signal::SIGTRAP) {
                if let Some((other, other_si)) = t.set_pending(d, pass) {
                    requeue_signal_with(tgid, tid, other, other_si);
                }
            }
            t.siginfo = si;
            t.signal_pc = stop_pc;
        }
        let mut breakpoint_id = None;
        let mut kind = "signal".to_string();
        let mut watch = None;
        let mut watches = None;
        let mut also_hit = None;
        let mut landed = false;
        let mut exec_hits = Vec::new();
        if sig == Signal::SIGTRAP {
            // DR6.BS of this stop: the trap came from a single-step.
            let mut dr6_bs = None;
            // DR6 names the debug-register slot that fired: an execute breakpoint
            // (RIP on the instruction, no rearm) or a data watchpoint (RIP after
            // the instruction that touched the address).
            if let Ok(dr6) = peek_debug_reg(tp, 6) {
                // The CPU never clears DR6: a stale bit would misread a later stop.
                if dr6 != 0 {
                    let _ = poke_debug_reg(tp, 6, 0);
                }
                dr6_bs = Some(dr6 & DR6_BS != 0);
                // An int3 trap does not touch DR6: any B<n> bit there is left over from
                // an earlier trap nobody classified, never this stop's (#598).
                let int3 = int3_site || si.is_some_and(|si| si.code() == libc::SI_KERNEL);
                let dr6 = if int3 { 0 } else { dr6 };
                let hits = self.take_watch_hits(tp, dr6, stop_pc);
                if let Some((first, rest)) = hits.split_first() {
                    kind = "watchpoint".into();
                    breakpoint_id = first["breakpoint_id"].as_u64();
                    watch = Some(first.clone());
                    let rest: Vec<u64> = rest
                        .iter()
                        .filter_map(|w| w["breakpoint_id"].as_u64())
                        .collect();
                    also_hit = (!rest.is_empty()).then_some(rest);
                    watches = (hits.len() > 1).then_some(hits);
                    // The same trap names the hardware execute breakpoint on the next
                    // instruction (#607): the kernel set RF, so it never traps there by
                    // itself. Take its hit (and an int3 site's there) with this stop.
                    // AMD does not name it (#643): take it all the same and set RF.
                    let step = sigtrap_cause(si.map(|si| si.code()), dr6_bs) == TrapCause::Step;
                    if let Some(at) = stop_pc {
                        let hit = self
                            .take_hw_exec_hit(dr6, Some(at))
                            .map(|(ids, _)| ids)
                            .or_else(|| {
                                if step {
                                    None
                                } else {
                                    self.take_unflagged_hw_exec(tp, at)
                                }
                            });
                        if let Some(ids) = hit {
                            exec_hits.extend(ids);
                            exec_hits
                                .extend(self.merge_software_site(tp, at)?.into_iter().flatten());
                        }
                    }
                    self.sync_ir_breakpoints();
                } else if let Some((ids, addr)) = self.take_hw_exec_hit(dr6, None) {
                    // Every hardware id on the site counts the trip (#646): the lowest is
                    // reported, the others (and the int3 site's) in `also_hit`.
                    breakpoint_id = Some(ids[0]);
                    kind = "hardware_breakpoint".into();
                    let mut also = ids[1..].to_vec();
                    if stop_pc == Some(addr) {
                        let sw = self.merge_software_site(tp, addr)?;
                        // A step whose trap also names the hardware execute breakpoint
                        // of a site it landed on: that stop merged the int3 hit, a
                        // landing (#596).
                        landed = sw.is_some();
                        also.extend(sw.into_iter().flatten());
                    }
                    also_hit = (!also.is_empty()).then_some(also);
                    self.sync_ir_breakpoints();
                }
            }
            let trap = if int3_site {
                TrapCause::Int3
            } else {
                sigtrap_cause(si.map(|si| si.code()), dr6_bs)
            };
            landed &= trap == TrapCause::Step;
            // Only an int3 trap leaves RIP one byte past a site and needs the rewind. A
            // single-step that ran the original instruction restored under RIP ends
            // there too, one byte into `push rbp` for example: rewinding it would run
            // that instruction twice (#596).
            if breakpoint_id.is_none() && trap == TrapCause::Int3 {
                if let Ok(regs) = get_user_regs(tp) {
                    if let Some(rip) = regs.get("rip").and_then(|v| v.as_u64()) {
                        let hit_addr = rip.saturating_sub(1);
                        let hit = self.active_slot_mut().ok().and_then(|slot| {
                            // Several ids on one site: the hit counts for each; the
                            // lowest carries the step-off, `auto_resume` picks the
                            // reported id (#576).
                            let ids = slot.software_ids_at(hit_addr);
                            let first = *ids.first()?;
                            for id in &ids {
                                if let Some(b) = slot.breakpoints.get_mut(id) {
                                    b.hit_count += 1;
                                }
                            }
                            let b = slot.breakpoints.get(&first)?;
                            Some((first, b.addr, b.original.unwrap_or(0x90)))
                        });
                        if let Some((id, addr, original)) = hit {
                            write_proc_mem(tp, addr, &[original])?;
                            let mut new_regs = regs.clone();
                            new_regs["rip"] = serde_json::json!(hit_addr);
                            set_user_regs(tp, &new_regs)?;
                            if let Ok(slot) = self.active_slot_mut() {
                                slot.pending_rearm = Some((id, tid));
                            }
                            breakpoint_id = Some(id);
                            kind = "breakpoint".into();
                            self.sync_ir_breakpoints();
                        }
                    }
                }
            }
            // A SIGTRAP the program sent itself (`raise`, `kill`, `sigqueue`: #489) that
            // no breakpoint or watchpoint claimed is the target's own signal: reported as
            // `kind: "signal"` and delivered on the next resume, to its handler (dropped
            // there for `signal_policy` pass=false).
            if raced && kind != "signal" {
                let tgid = self.active_slot()?.pid.as_raw();
                requeue_signal_with(tgid, tid, sig, si);
            }
            if kind == "signal" && siginfo::is_sent_trap(si) {
                let slot = self.active_slot_mut()?;
                let tgid = slot.pid.as_raw();
                if let Some((other, other_si)) = slot
                    .tasks
                    .get_mut(tid)
                    .and_then(|t| t.set_pending(sig, pass))
                {
                    requeue_signal_with(tgid, tid, other, other_si);
                }
            }
        }
        // The program's SIGTRAP a trap of ours merged into goes back to it, blocked and
        // pending, on the next continue; the kernel's reset of its handler stands. A trap
        // of ours that only unblocked it (one pending for the process, #657) gets it
        // blocked again too.
        let ours = sig == Signal::SIGTRAP && kind != "signal";
        let merged_note = program_trap.filter(|_| ours).map(|trap| {
            if let Some(t) = self
                .active_slot_mut()
                .ok()
                .and_then(|s| s.tasks.get_mut(tid))
            {
                t.program_trap = Some(trap);
            }
            MERGED_PROGRAM_TRAP_NOTE.to_string()
        });
        if ours {
            if let Some(t) = self
                .active_slot_mut()
                .ok()
                .and_then(|s| s.tasks.get_mut(tid))
            {
                t.reblock_sigtrap = merged_note.is_some() || sigtrap_unblocked_by_trap(t, tid);
                // At once too: unblocked, a SIGTRAP pending for the process would be taken
                // by the step-off, before the instruction runs. Each trap of ours unblocks
                // it again; the next `PTRACE_CONT` blocks it once more.
                if t.reblock_sigtrap {
                    block_sigtrap(tid);
                }
            }
        }
        // A sent one is no instruction's fault.
        let note = (matches!(sig, Signal::SIGSEGV | Signal::SIGBUS | Signal::SIGILL)
            && !siginfo::is_sent(si))
        .then(|| self.breakpoint_inside_faulting_insn(tp))
        .flatten()
        .or(merged_note);
        self.sync_ir_process("stopped");
        let _ = self.refresh_threads_ir(&self.ir.process_node_id().unwrap_or_default());
        let siginfo = (kind == "signal")
            .then(|| si.map(|si| si.to_json()))
            .flatten();
        Ok(StopReason {
            kind,
            signal: Some(format!("{sig:?}")),
            siginfo,
            exit_code: None,
            breakpoint_id,
            watch,
            watches,
            also_hit,
            tid: Some(tid),
            threads: (threads_total > 1).then_some(threads_total),
            note,
            landed,
            exec_hits,
            ..Default::default()
        })
    }

    /// `signal_policy` stop=false lets `sig`, the signal stop `tid` is in, through without
    /// a stop. A SIGTRAP only when the program sent it (#657) and it is no trap of ours
    /// that merged into one: no `int3` of ours just before RIP, no debug-register hit or
    /// single-step in DR6 (a stale bit stops it, to be classified), no merge, no race
    /// with an `int3` of ours (`int3_raced_by_program_trap`).
    pub(super) fn passes_quietly(&mut self, tid: i32, sig: Signal) -> bool {
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        if slot.signal_policy.stops(sig) {
            return false;
        }
        if sig != Signal::SIGTRAP {
            return true;
        }
        let tp = Pid::from_raw(tid);
        let si = ptrace::getsiginfo(tp).ok().map(SigInfo::from);
        if !siginfo::is_sent_trap(si) {
            return false;
        }
        let Some(pc) = read_user_regs(tp).ok().map(|r| r.rip) else {
            return false;
        };
        let debug_trap = peek_debug_reg(tp, 6).map_or(true, |dr6| dr6 & (DR6_B0_B3 | DR6_BS) != 0);
        let task = slot.tasks.get(tid);
        let merged = task
            .and_then(|t| merged_program_trap(t, tid, si, Some(pc)))
            .is_some();
        // Still at the RIP the thread was resumed from: one past an `int3` of ours after
        // the step-off of a 1-byte instruction (`push rbp`), the thread took the SIGTRAP
        // there, at once or when the handler of the one before returned. Reaching that
        // RIP through the `int3` would take a loop back to the site.
        let at_resume_pc = task.is_some_and(|t| t.resume_pc == Some(pc));
        !debug_trap
            && !merged
            && (at_resume_pc || !self.int3_planted_before(tp, pc))
            && !self.int3_raced_by_program_trap(tid, si, pc)
    }

    /// A sent SIGTRAP stop of `tid` at `pc` is an `int3` of ours the program's own
    /// unblocked SIGTRAP merged into (#657): queued to the thread (a thread-directed
    /// timer, `tgkill`) while it ran, it was still pending when the `int3` trapped, and
    /// `force_sig` dropped the trap's siginfo for it. Nothing in the stop tells it from
    /// that signal arriving at `pc` one byte past the site, so it is decided by where
    /// `pc` is: inside the function holding the site, not its entry and not the RIP the
    /// thread was resumed from (the B1 case, `passes_quietly`), only the `int3` gets
    /// there. Reached by a jump into the middle of that function, right after a 1-byte
    /// instruction with a breakpoint on it, the signal is taken for a hit; with no
    /// sized function symbol there, it stays a signal.
    fn int3_raced_by_program_trap(&mut self, tid: i32, si: Option<SigInfo>, pc: u64) -> bool {
        let Some(task) = self.active_slot().ok().and_then(|s| s.tasks.get(tid)) else {
            return false;
        };
        if task.sigtrap_at_cont.is_none()
            || task.resume_pc == Some(pc)
            || !siginfo::is_sent_trap(si)
            || !self.int3_planted_before(Pid::from_raw(tid), pc)
        {
            return false;
        }
        let site = pc - 1;
        self.resolver()
            .ok()
            .and_then(|r| r.function_bounds(site))
            .is_some_and(|(start, size)| start <= site && pc < start.saturating_add(size))
    }

    /// An `int3` of one of our enabled software breakpoints is in memory one byte before
    /// `pc`: a stop at `pc` may be that breakpoint's hit.
    pub(super) fn int3_planted_before(&self, tp: Pid, pc: u64) -> bool {
        let Some(site) = pc.checked_sub(1) else {
            return false;
        };
        let ours = self
            .active_slot()
            .is_ok_and(|s| !s.software_ids_at(site).is_empty());
        let mut byte = [0u8; 1];
        ours && read_proc_mem(tp, site, &mut byte).is_ok() && byte[0] == 0xCC
    }

    /// Thread `tp` stopped on a hardware execute breakpoint at `addr`, before running
    /// the instruction there. An int3 planted on that instruction would trap as soon as
    /// it resumes: the same trip, reported as a second stop (#578). Take that hit now:
    /// count it for every software id there, restore the original byte and leave the
    /// step-off pending, as an int3 stop does. Returns the software ids, for `also_hit`.
    pub(super) fn merge_software_site(&mut self, tp: Pid, addr: u64) -> Result<Option<Vec<u64>>> {
        let mut byte = [0u8; 1];
        if read_proc_mem(tp, addr, &mut byte).is_err() || byte[0] != 0xCC {
            return Ok(None);
        }
        let slot = self.active_slot_mut()?;
        let ids = slot.software_ids_at(addr);
        let Some(original) = ids
            .first()
            .and_then(|id| slot.breakpoints.get(id))
            .and_then(|b| b.original)
        else {
            return Ok(None);
        };
        for id in &ids {
            if let Some(b) = slot.breakpoints.get_mut(id) {
                b.hit_count += 1;
            }
        }
        slot.pending_rearm = Some((ids[0], tp.as_raw()));
        write_proc_mem(tp, addr, &[original])?;
        Ok(Some(ids))
    }
}
