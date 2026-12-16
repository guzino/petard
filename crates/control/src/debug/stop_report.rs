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

/// A sent SIGTRAP stop one byte past an `int3` of ours (`sent_trap_past_site`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PastSite {
    /// The breakpoint's hit (the program's SIGTRAP merged into it): rewound.
    Hit,
    /// The program's own SIGTRAP.
    Program,
    /// Either: reported as the program's signal, with `ambiguous_trap_note`.
    Ambiguous,
}

/// A near `call` instruction, by its encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NearCall {
    /// `e8 rel32`.
    Direct,
    /// `ff /2`, through a register or memory.
    Indirect,
}

/// The near `call` a return address follows, against the function whose entry trapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallBefore {
    /// A direct call of that function.
    Into,
    /// A direct call of another function (which may tail-call it).
    Elsewhere,
    /// An indirect call: its target is not known.
    Indirect,
}

/// The kind of near `call` `code` encodes, after any segment, address-size or `notrack`
/// prefixes and a REX prefix. Far calls (`ff /3`, `9a`) and anything else are `None`, as
/// are encodings with prefixes not handled here (`f2` (`bnd`), `66`, a legacy prefix after
/// REX): a call written so is not taken for one, which only makes a stop ambiguous.
fn near_call_opcode(code: &[u8]) -> Option<NearCall> {
    let legacy = code
        .iter()
        .take_while(|b| matches!(b, 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x67))
        .count();
    let rest = &code[legacy..];
    let rest = match rest.first() {
        Some(0x40..=0x4f) => &rest[1..],
        _ => rest,
    };
    match rest {
        [0xe8, ..] => Some(NearCall::Direct),
        [0xff, modrm, ..] if (modrm >> 3) & 7 == 2 => Some(NearCall::Indirect),
        _ => None,
    }
}

/// The `note` of a sent SIGTRAP stop one byte past breakpoint site `site` that cannot be
/// told from that breakpoint's hit (#661). `reset`: SIGTRAP is now unblocked at SIG_DFL,
/// as a hit that merged into the program's blocked, pending SIGTRAP leaves it (#665).
fn ambiguous_trap_note(site: u64, reset: bool) -> String {
    let (merged, after_hit, otherwise) = if reset {
        (
            "the program's SIGTRAP, blocked and pending (the kernel then unblocked SIGTRAP \
             and reset its handler to SIG_DFL, as SIGTRAP is now)",
            "the breakpoint then reports its hit, and Petard blocks SIGTRAP again and queues \
             the program's SIGTRAP back to it, blocked and pending; a later hit, also after \
             a step or a hit whose condition is false, can merge into it again and stop \
             like this once more, to be resolved the same way",
            "it is the program's: continue delivers it, at SIG_DFL, which ends the target",
        )
    } else {
        (
            "a SIGTRAP of the program's pending as it trapped",
            "the breakpoint then reports its hit; send_signal can send the program its \
             SIGTRAP again",
            "continue delivers the program's SIGTRAP",
        )
    };
    format!(
        "this SIGTRAP, sent by the program, stopped one byte past the software breakpoint \
         at 0x{site:x}, whose instruction is 1 byte long: it is either the program's own \
         SIGTRAP or that breakpoint's int3 hit, merged with {merged}. Petard cannot tell \
         them apart and did not rewind. If the instruction at 0x{site:x} has not run (check \
         the registers and memory it changes), it was the hit: set_regs rip=0x{site:x} and \
         continue with signal \"suppress\" ({after_hit}). Otherwise {otherwise}. For a \
         push at a function's entry, entered as the ABI enters one (a call, a signal \
         handler's delivery): rsp 8 mod 16 here means the push has not run (it was the \
         hit), 0 mod 16 that it has. A hint only: it does not hold for a function entered \
         with a misaligned stack (a call from inline asm, code built with \
         -mpreferred-stack-boundary=3)"
    )
}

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
        // A task in a thread group of its own (a `clone(CLONE_VM)` child kept as a task,
        // #810) ends that group at most: its `exit_group` or fatal signal is not the
        // target's, so the target's exit is neither reported nor claimed, and the
        // target's threads are not taken for killed. It ends as a thread does.
        if slot.tasks.get(tid).is_some_and(|t| t.other_tgid.is_some()) {
            let report = match slot.stop_at_exit {
                StopAtExit::Threads => true,
                StopAtExit::Process | StopAtExit::Never => false,
            };
            if let Some(t) = slot.tasks.get_mut(tid) {
                t.sigstop_pending = false;
                t.exit_seen = true;
                t.group_exit = false;
            }
            return report;
        }
        let last_thread = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|t| *t != tid)
            .all(|t| {
                slot.tasks
                    .get(t)
                    .is_some_and(|x| x.exit_seen || x.other_tgid.is_some())
            });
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
    ///
    /// A task in a thread group of its own (a `clone(CLONE_VM)` child kept as a task,
    /// or a thread of one, #810) takes at most that group with it, never the target:
    /// its death is a lone exit here, whatever killed it. Nor does such a task, killed
    /// out of its stop with its own group, say that the target is dying.
    pub(super) fn group_dying_after(&self, tid: i32, status: WaitStatus) -> bool {
        let other_group =
            |s: &TargetSlot, t: i32| s.tasks.get(t).is_some_and(|x| x.other_tgid.is_some());
        if self.active_slot().is_ok_and(|s| other_group(s, tid)) {
            return false;
        }
        if matches!(status, WaitStatus::Signaled(..)) || self.process_end(tid, status).is_some() {
            return true;
        }
        self.active_slot().is_ok_and(|s| {
            s.tasks.tids().into_iter().any(|t| {
                t != tid
                    && !other_group(s, t)
                    && s.tasks.get(t).is_some_and(|x| x.stopped)
                    && task_state(t) != Some('t')
            })
        })
    }

    /// Thread `tid` (not the leader) was reaped with `status`: it leaves the table. A
    /// thread killed by a signal took the whole group with it (#540); SIGKILL is left
    /// out, as an `execve` in another thread also kills with it on older kernels.
    pub(super) fn note_thread_death(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        let tasks = &mut self.active_slot_mut()?.tasks;
        // A task in a thread group of its own took only that group with it (#810).
        let other_group = tasks.get(tid).is_some_and(|t| t.other_tgid.is_some());
        tasks.remove(tid);
        if !other_group
            && matches!(status, WaitStatus::Signaled(_, sig, _) if sig != Signal::SIGKILL)
        {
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
            // A syscall catchpoint's stop (#480).
            WaitStatus::PtraceSyscall(_) if self.has_syscall_hit(tid) => {
                if let Some(reason) = self.syscall_catch_reason(tid) {
                    return Ok(reason);
                }
                self.sync_ir_process("stopped");
                return Ok(StopReason {
                    kind: format!("other:{status:?}"),
                    tid: Some(tid),
                    ..Default::default()
                });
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
        // A sent SIGTRAP one byte past an int3 of ours (#657, #661): the program's own,
        // or that breakpoint's hit merged with a SIGTRAP of the program's pending as it
        // trapped (`sent_trap_past_site`). Rewound only when the hit is proven.
        let past_site = match stop_pc {
            Some(pc)
                if sig == Signal::SIGTRAP
                    && siginfo::is_sent_trap(si)
                    && self.int3_planted_before(tp, pc) =>
            {
                Some(self.sent_trap_past_site(tid, pc))
            }
            _ => None,
        };
        // Only the first stop after a resume onto an `int3` of ours is that `int3`'s.
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.resumed_onto_int3 = None;
        }
        let int3_site = past_site == Some(PastSite::Hit);
        // The program's SIGTRAP a debugger trap merged into. Blocked when it merged, the
        // kernel reset SIGTRAP to SIG_DFL and unblocked it: it goes back to the program
        // blocked and pending (`program_trap`). With its handler still in place it was
        // not blocked (a thread-directed timer's, landing as the int3 trapped): it is
        // queued again for the handler (`raced`). A hardware breakpoint or watchpoint
        // merge is told by DR6 (below).
        let program_trap = if int3_site {
            si.filter(|_| sigtrap_reset_by_kernel(tid))
        } else if past_site.is_none() {
            self.active_slot()?
                .tasks
                .get(tid)
                .filter(|_| sig == Signal::SIGTRAP)
                .and_then(|t| merged_program_trap(t, tid, si, stop_pc))
        } else {
            None
        };
        let raced = int3_site && program_trap.is_none();
        // An ambiguous stop with SIGTRAP reset: if it was the hit, the program's blocked,
        // pending SIGTRAP is `si` (#665).
        let ambiguous = match (past_site, stop_pc) {
            (Some(PastSite::Ambiguous), Some(pc)) => Some((pc - 1, sigtrap_reset_by_kernel(tid))),
            _ => None,
        };
        let ambiguous_trap = ambiguous
            .filter(|&(_, reset)| reset)
            .and_then(|(site, _)| si.map(|si| (site, si)));
        let ambiguous_note = ambiguous.map(|(site, reset)| ambiguous_trap_note(site, reset));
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
            t.ambiguous_trap = ambiguous_trap;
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
                        // A disabled site left with its 0xCC and Petard's record of the
                        // byte (#880): its trap is still this breakpoint's, never resumed
                        // one byte into the instruction, unless the program wrote that
                        // 0xCC itself and catches SIGTRAP: then the trap is the program's,
                        // and its SIGTRAP goes to it, as its own int3 would raise it.
                        let left = match self.active_slot() {
                            Ok(slot) if slot.software_ids_at(hit_addr).is_empty() => {
                                let pid = slot.pid.as_raw();
                                self.left_site_hit(pid, tid, hit_addr)
                            }
                            _ => None,
                        };
                        let (left, programs) = match left {
                            Some((_, super::guards::LeftSite::Program)) => (None, true),
                            Some((id, _)) => (Some(id), false),
                            None => (None, false),
                        };
                        if programs {
                            if let Ok(slot) = self.active_slot_mut() {
                                let pass = slot.signal_policy.passes(Signal::SIGTRAP);
                                let tgid = slot.pid.as_raw();
                                if let Some((other, other_si)) = slot
                                    .tasks
                                    .get_mut(tid)
                                    .and_then(|t| t.set_pending(Signal::SIGTRAP, pass))
                                {
                                    requeue_signal_with(tgid, tid, other, other_si);
                                }
                            }
                        }
                        let hit = self.active_slot_mut().ok().and_then(|slot| {
                            // Several ids on one site: the hit counts for each; the
                            // lowest carries the step-off, `auto_resume` picks the
                            // reported id (#576).
                            let ids = match left {
                                Some(id) => vec![id],
                                None => slot.software_ids_at(hit_addr),
                            };
                            let first = *ids.first()?;
                            for id in &ids {
                                // Not for a thread it is scoped away from (#459).
                                if let Some(b) = slot.breakpoints.get_mut(id) {
                                    b.hit_count += u64::from(b.admits(tp.as_raw()));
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
        // So does one owed since an ambiguous stop resolved as the hit (#665): the site's
        // `int3` has trapped by now, with SIGTRAP blocked and nothing pending to merge into.
        let ours = sig == Signal::SIGTRAP && kind != "signal";
        let owed = if ours {
            self.active_slot_mut()
                .ok()
                .and_then(|s| s.tasks.get_mut(tid))
                .and_then(|t| t.owed_program_trap.take())
                .map(|(_, si)| si)
        } else {
            None
        };
        let merged_note = program_trap.or(owed).filter(|_| ours).map(|trap| {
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
        .or(merged_note)
        .or(ambiguous_note);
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
    /// that merged into one: no debug-register hit or single-step in DR6 (a stale bit
    /// stops it, to be classified), and one byte past an `int3` of ours only
    /// when it is proven the program's (`sent_trap_past_site`): delivering a merged hit
    /// would skip the site's instruction, so an ambiguous one is reported (#661).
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
        if debug_trap {
            return false;
        }
        // Under `continue`, a trap of ours that merged into the program's SIGTRAP left
        // either a debug-register bit or RIP one past an `int3` of ours.
        !self.int3_planted_before(tp, pc) || self.sent_trap_past_site(tid, pc) == PastSite::Program
    }

    /// What a sent SIGTRAP stop of `tid` at `pc`, one byte past an `int3` of ours, is
    /// (#657, #661). The program's own SIGTRAP can stop there; so can the `int3`'s trap
    /// when a SIGTRAP of the program's was pending as it trapped (blocked, or queued to
    /// the thread at that very moment): the kernel then drops the trap's siginfo for
    /// the program's. Only what proves one or the other counts:
    /// - SIGTRAP was deliverable (pending, unblocked) when `PTRACE_CONT` resumed the
    ///   thread from `pc`: taken before any instruction ran, it is the program's.
    /// - The thread was resumed onto the site's `int3` itself, with SIGTRAP blocked, no
    ///   signal delivered and no call to restart (`Task::resumed_onto_int3`), and this is
    ///   its first stop since, RSP unchanged: no handler ran (a signal taken first stops
    ///   the thread before its handler does) and no SIGTRAP of the program's could be
    ///   taken first, so the `int3` was the first instruction to run. A hit (#677). The
    ///   ambiguous stop's resolution resumes a thread so: a SIGTRAP timer that posts again
    ///   during every stop, with SIGTRAP blocked at the site, would otherwise merge into
    ///   each resolution's `int3` and stop it ambiguously again, forever. Left: an rseq
    ///   critical section's abort, which moves RIP without a stop, followed by code that
    ///   reaches `pc` without the `int3` and unblocks SIGTRAP right there (a hand-built
    ///   `rt_sigreturn` frame).
    /// - The site's instruction is longer than one byte: `pc` is inside it, where only
    ///   the `int3` leaves a thread. A hit.
    /// - It is `push rbp` or `push rbx` (64-bit code) at a function's entry (its symbol's
    ///   start, or just past an `endbr64` there): not run, the top of the stack is the
    ///   return address of a call into the function, with the caller's frame above; run,
    ///   it is the register as pushed (which a loop whose head is `pc` may have changed
    ///   since, #674) with that return address above. A return address of a direct call
    ///   of the function (executable, right after its `e8 rel32`) on top that is not the
    ///   register, with no code pointer above (outside every executable mapping) and
    ///   rsp 8 mod 16 (as the ABI enters a function; 0 once the push has run), is a hit;
    ///   the register on top that is no return address of any call, with a direct call
    ///   of the function's above, is the program's; anything else is ambiguous (a saved
    ///   register can itself be a return address; once the push has run, the slot above
    ///   is the function's own return address, a code pointer however it was entered: a
    ///   call, a tail call, a PLT stub, a signal handler's `__restore_rt`, a context's or
    ///   thread's start routine, unless its page was made non-executable meanwhile; a
    ///   function entered by an indirect call, a PLT stub or a tail call has no return
    ///   address that proves anything, and a hit whose caller's slot holds a code pointer
    ///   proves nothing either). Away from the entry the top of the stack before the push
    ///   can equal the register (`push r14; push rbp` with `r14 == rbp`, #665).
    ///
    /// Anything else is `Ambiguous`: a handler's return, or the step-off of a 1-byte
    /// instruction, puts the thread at `pc` as well. A `nop` changes nothing to tell by,
    /// and a `pop`, `leave` or `ret` leaves no proof the thread did not reach `pc` by a
    /// branch (an epilogue's shared tail, the next block or function).
    pub(super) fn sent_trap_past_site(&mut self, tid: i32, pc: u64) -> PastSite {
        let site = pc.wrapping_sub(1);
        let taken_at_resume = self
            .active_slot()
            .ok()
            .and_then(|s| s.tasks.get(tid))
            .and_then(|t| t.sigtrap_at_cont.map(|at| t.taken_at_resume(at, Some(pc))))
            .unwrap_or(false);
        if taken_at_resume {
            return PastSite::Program;
        }
        // Resumed onto the site's `int3` with SIGTRAP blocked and no signal delivered
        // (`Task::resumed_onto_int3`): this is the thread's first stop since, so the
        // `int3` ran first, and RIP one past it with RSP unchanged is its trap (#677).
        let onto_int3 = self
            .active_slot()
            .ok()
            .and_then(|s| s.tasks.get(tid))
            .and_then(|t| t.resumed_onto_int3)
            .filter(|&(at, _)| at == site);
        if let Some((_, rsp)) = onto_int3 {
            if read_user_regs(Pid::from_raw(tid)).is_ok_and(|r| r.rsp == rsp) {
                return PastSite::Hit;
            }
        }
        // The target's mappings, read once for every lookup below.
        let Some(regions) = self
            .mem_pid()
            .ok()
            .and_then(|pid| memory::read_regions(pid.as_raw()).ok())
        else {
            return PastSite::Ambiguous;
        };
        let Ok(bytes) = self.read_code_unpatched_in(&regions, site, crate::disasm::MAX_INSN_LEN)
        else {
            return PastSite::Ambiguous;
        };
        let Some(insn) = crate::disasm::decode(&bytes, site, 1).into_iter().next() else {
            return PastSite::Ambiguous;
        };
        if insn.bytes.len() > 1 {
            return PastSite::Hit;
        }
        let tp = Pid::from_raw(tid);
        let Ok(regs) = read_user_regs(tp) else {
            return PastSite::Ambiguous;
        };
        // 64-bit code only (CS 0x33): a 32-bit `push` stores 4 bytes.
        let pushed = match insn.bytes[..] {
            [0x55] => regs.rbp,
            [0x53] => regs.rbx,
            _ => return PastSite::Ambiguous,
        };
        let Some(function) = self
            .function_entered_at(&regions, site)
            .filter(|_| regs.cs == 0x33)
        else {
            return PastSite::Ambiguous;
        };
        let mut slots = [0u8; 16];
        if read_proc_mem(tp, regs.rsp, &mut slots).is_err() {
            return PastSite::Ambiguous;
        }
        let top = u64::from_le_bytes(slots[..8].try_into().unwrap_or_default());
        let above = u64::from_le_bytes(slots[8..].try_into().unwrap_or_default());
        // Not run, the push leaves the return address of the call into the function on
        // top, the caller's frame above it. Run, it leaves the register on top, which the
        // code after it may have changed since (`pc` a loop head, #674), with the return
        // address above. A saved register can itself be a return address (one the caller
        // keeps live, #674): only the slot above tells the two apart. Only a direct call
        // of the function proves a return address into it: after an indirect one (or a
        // call of a PLT stub or of a function that tail-calls it) the slot above can be
        // anything, the function's own return address included. The function's entry
        // reached by a tail call leaves the return address of a call of another function
        // on top, before the push, or above, after it (the function's own, with a saved
        // register on top that a direct call of the function returned, #674). Nor does a
        // return address that follows no recognised call: a signal handler returns to
        // `__restore_rt`, which glibc pads (#674). Once the push has run the slot above
        // is the function's own return address, in executable memory however it was
        // entered: Hit needs a slot above that is no code pointer at all, Program a top
        // that is no return address of any call. A hit whose caller's slot holds a code
        // pointer is ambiguous.
        // The slot above can stop being code while the function runs (its page made
        // non-executable, W^X patching, #674): Hit also needs the alignment the ABI
        // enters a function with, rsp 8 mod 16, which the push makes 0. Each proof alone
        // can fail; both must hold.
        // Left (N15): a false Program needs a hit whose return address follows no call
        // (pushed, then jumped to), equal to the register, with a return address of a
        // direct call of the function above it; a false Hit needs a function entered
        // with rsp 0 mod 16 and a slot above it that is not code. Only hand-written asm
        // (or a non-default `-mpreferred-stack-boundary`) builds either.
        let top_call = self.call_returning_to(&regions, top, function);
        let above_call = self.call_returning_to(&regions, above, function);
        let above_is_code = regions
            .iter()
            .any(|r| r.start <= above && above < r.end && r.perms.contains('x'));
        match (top_call, above_call, top == pushed) {
            (Some(CallBefore::Into), _, false) if !above_is_code && regs.rsp % 16 == 8 => {
                PastSite::Hit
            }
            (None, Some(CallBefore::Into), true) => PastSite::Program,
            _ => PastSite::Ambiguous,
        }
    }

    /// The start of the function whose entry `addr` is: its sized symbol's start, or the
    /// instruction after an `endbr64` there.
    fn function_entered_at(&mut self, regions: &[memory::MemRegion], addr: u64) -> Option<u64> {
        const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
        let (start, _) = self.resolver_in(regions).ok()?.function_bounds(addr)?;
        let entry = addr == start
            || addr == start + ENDBR64.len() as u64
                && self
                    .read_code_unpatched_in(regions, start, ENDBR64.len())
                    .is_ok_and(|b| b == ENDBR64);
        entry.then_some(start)
    }

    /// Which near `call` `ret` can be the return address of: it is in executable memory,
    /// right after an `e8 rel32` whose target is `function` (`Into`) or another address
    /// (`Elsewhere`), or an `ff /2` through a register or memory (`Indirect`). `Indirect`
    /// when the bytes before `ret` decode as both; `None` when they decode as no call.
    fn call_returning_to(
        &mut self,
        regions: &[memory::MemRegion],
        ret: u64,
        function: u64,
    ) -> Option<CallBefore> {
        const MAX_CALL_LEN: usize = 7;
        let from = ret.checked_sub(MAX_CALL_LEN as u64)?;
        let executable = regions
            .iter()
            .any(|r| r.start <= from && ret <= r.end && r.perms.contains('x'));
        if !executable {
            return None;
        }
        let bytes = self
            .read_code_unpatched_in(regions, from, MAX_CALL_LEN)
            .ok()
            .filter(|b| b.len() == MAX_CALL_LEN)?;
        let calls: Vec<CallBefore> = (2..=MAX_CALL_LEN)
            .filter_map(|len| {
                let code = &bytes[MAX_CALL_LEN - len..];
                let insn = crate::disasm::decode(code, ret - len as u64, 1)
                    .into_iter()
                    .next()?;
                if insn.invalid || insn.bytes.len() != len || insn.flow != Some("call") {
                    return None;
                }
                Some(match near_call_opcode(code)? {
                    NearCall::Direct if insn.target == Some(function) => CallBefore::Into,
                    NearCall::Direct => CallBefore::Elsewhere,
                    NearCall::Indirect => CallBefore::Indirect,
                })
            })
            .collect();
        if calls.contains(&CallBefore::Indirect) {
            Some(CallBefore::Indirect)
        } else {
            calls.first().copied()
        }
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
                b.hit_count += u64::from(b.admits(tp.as_raw()));
            }
        }
        slot.pending_rearm = Some((ids[0], tp.as_raw()));
        write_proc_mem(tp, addr, &[original])?;
        Ok(Some(ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_near_calls_count_as_calls() {
        assert_eq!(
            near_call_opcode(&[0xe8, 0, 0, 0, 0]),
            Some(NearCall::Direct)
        );
        // call rax, call [rip+x], call r11 (REX), notrack call [rax].
        for code in [
            &[0xff, 0xd0][..],
            &[0xff, 0x15, 0, 0, 0, 0],
            &[0x41, 0xff, 0xd3],
            &[0x3e, 0xff, 0x10],
        ] {
            assert_eq!(
                near_call_opcode(code),
                Some(NearCall::Indirect),
                "{code:x?}"
            );
        }
        // Far calls (`ff /3`, `9a`), a near jump (`ff /4`) and `e9`.
        for code in [
            &[0xff, 0x18][..],
            &[0x9a, 0, 0, 0, 0, 0, 0],
            &[0xff, 0xe0],
            &[0xe9, 0, 0, 0, 0],
        ] {
            assert_eq!(near_call_opcode(code), None, "{code:x?}");
        }
    }
}
