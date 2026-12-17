// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Per-thread ptrace bookkeeping for all-stop debugging of multi-threaded targets.
//!
//! Every task (thread) of a traced process is a separate tracee: it stops, reports and
//! is resumed on its own. The debugger keeps the process "all-stop": while the agent
//! inspects a stop, every task is in a ptrace stop; `continue` resumes them all and the
//! first real stop (breakpoint, watchpoint, signal, interrupt) stops the rest again.
//! A second thread that hits a breakpoint while the others are being stopped keeps its
//! stop in `held`, and the next `continue` reports it without resuming anything.

use crate::siginfo::{self, SigInfo};
use crate::signals::{Signal, WaitStatus};
use anyhow::{bail, Result};
use nix::sys::ptrace;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// A call with a timeout that Petard's own stop ended with EINTR and that Petard has the
/// kernel restart (#907). The restart starts its whole timeout again, so the call is
/// ended as timed out once that timeout has passed since Petard first stopped it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PetardRestart {
    /// RIP (past the system call instruction), `orig_rax`, RSP and the six arguments.
    pub call: (u64, u64, u64, [u64; 6]),
    /// The call's own timeout.
    pub timeout: std::time::Duration,
    /// What the call returns when it times out (0 events, or `-EAGAIN`).
    pub timed_out: i64,
    /// When Petard first stopped the thread in this call.
    pub first_stop: std::time::Instant,
    /// When the thread was last resumed into the restart.
    pub resumed: Option<std::time::Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct Task {
    /// In a ptrace stop: ptrace requests on it are allowed.
    pub stopped: bool,
    /// We sent this task SIGSTOP (to stop it with the others) and it is still queued.
    pub sigstop_pending: bool,
    /// The call with a timeout Petard is restarting after its own stop (#907).
    pub petard_restart: Option<PetardRestart>,
    /// New thread (from PTRACE_EVENT_CLONE) whose start-up SIGSTOP has not arrived.
    pub awaiting_initial_stop: bool,
    /// A stop seen while the other tasks were being stopped; reported on the next resume.
    pub held: Option<WaitStatus>,
    /// `CLOCK_MONOTONIC` when `held` was taken from `waitpid` (its report comes later).
    pub held_t_ns: u64,
    /// `siginfo_t` of `held`, read when the stop was seen: a step-off retry can move
    /// the thread out of that signal-delivery-stop before the stop is reported.
    pub held_siginfo: Option<SigInfo>,
    /// A real signal to deliver when the task is resumed (SIGSEGV, SIGCHLD, ...).
    pub deliver: Option<Signal>,
    /// The signal of the reported stop when `signal_policy` says `pass: false` for it
    /// (#489): pending, but dropped on the next resume unless `continue` / `detach`
    /// `{signal}` says otherwise (`"deliver"` delivers it).
    pub withheld: Option<Signal>,
    /// `siginfo_t` of the stop reported for this task, until it is resumed.
    pub siginfo: Option<SigInfo>,
    /// `siginfo_t` to inject `deliver` with when it is not the reported stop's signal:
    /// a pass-through signal a step-off took (#636) while it held another stop, such
    /// as a foreign SIGSTOP (#657). Used only while its signal number is `deliver`'s.
    pub deliver_siginfo: Option<SigInfo>,
    /// RIP when this task was last resumed.
    pub resume_pc: Option<u64>,
    /// SIGTRAP's state when `PTRACE_CONT` last resumed this thread; `None` once a
    /// single-step resumed it since. A debugger trap that meets a blocked, pending
    /// SIGTRAP of the program's merges into it (#657).
    pub sigtrap_at_cont: Option<SigtrapAtCont>,
    /// A debugger trap unblocked the program's blocked SIGTRAP (`force_sig`, #657): it
    /// goes back into the mask on the next `PTRACE_CONT` or detach.
    pub reblock_sigtrap: bool,
    /// Syscall stops left to watch for the C library to restore this thread's mask
    /// after its block-all around `clone` (#719); `None` while it is not inside one.
    pub mask_watch: Option<u8>,
    /// The program's own SIGTRAP, blocked and pending, that a debugger trap merged into
    /// (#657): taken out of that stop, it is queued to the thread again, blocked again,
    /// on the next `PTRACE_CONT` or detach, not on a single-step (whose own trap would
    /// merge into it once more).
    pub program_trap: Option<SigInfo>,
    /// The stop just reported is an ambiguous SIGTRAP one past the software breakpoint at
    /// this site (#661) that met SIGTRAP reset by the kernel: if it was the site's hit, it
    /// merged into this SIGTRAP of the program's, blocked and pending (#665).
    pub ambiguous_trap: Option<(u64, SigInfo)>,
    /// `ambiguous_trap` resolved as the hit (`set_regs rip=site`, then `continue {signal:
    /// "suppress"}`): the program's SIGTRAP is owed back to it, blocked and pending (#665).
    /// It becomes `program_trap` at the thread's next debugger trap (the site's `int3`,
    /// which would merge into it again if it were queued before), or is queued on any
    /// other `PTRACE_CONT` (not from the site with its `int3` in place), or on detach.
    pub owed_program_trap: Option<(u64, SigInfo)>,
    /// Resumed by `PTRACE_CONT` (or `PTRACE_SYSCALL`) onto this site of an `int3` of ours,
    /// at this RSP, with SIGTRAP blocked, no signal delivered and no call to restart: the
    /// first instruction the thread runs is that `int3` (#677). Set anew at each resume,
    /// cleared at a step and once its next stop is reported.
    pub resumed_onto_int3: Option<(u64, u64)>,
    /// RIP when that stop was reported: the faulting instruction of a fault, kept
    /// because `set_regs` may move RIP before the resume.
    pub signal_pc: Option<u64>,
    /// Times this task was resumed (`PTRACE_CONT` / `PTRACE_SINGLESTEP`): tells a failed
    /// `continue` whether it got as far as resuming it.
    pub resumes: u64,
    /// `/proc/<tid>/wchan` sampled just before we sent the SIGSTOP of this stop: once
    /// stopped, the kernel reports `ptrace_stop` instead of where the thread slept.
    pub wchan_before_stop: Option<String>,
    /// The syscall this task was in when it was last resumed from a stop that
    /// interrupted it with `-ERESTART_RESTARTBLOCK`. The kernel continues it as
    /// `restart_syscall`, whose own registers no longer say what it waits for.
    pub restart_block: Option<crate::syscalls::SyscallCall>,
    /// Resumed so that the first instruction it runs is the `syscall` instruction of a
    /// planted breakpoint site, onto which the kernel restarted (or restarts on this
    /// resume) the call the thread was in, with no handler in between (#722): the trap
    /// that comes first is that restart, no hit (`absorb_restart_trap`). Set anew at
    /// each resume (`note_restart_block`).
    pub restart_onto: Option<RestartOnto>,
    /// Resumed into a signal handler from a call the kernel may restart onto a planted
    /// `syscall` site when the handler returns (#722): the thread runs to its syscall
    /// stops (`PTRACE_SYSCALL`) until its handler's `rt_sigreturn` shows where it
    /// returns (`advance_restart_watch`).
    pub restart_watch: Option<RestartWatch>,
    /// Reported in its PTRACE_EVENT_EXIT stop: the next resume ends it.
    pub exiting: bool,
    /// Seen in its PTRACE_EVENT_EXIT stop (#490). Once resumed from it the task is
    /// dying: it never takes a SIGSTOP again and only its death is left to reap (a
    /// leader that called `pthread_exit` stays a zombie until the last thread ends).
    pub exit_seen: bool,
    /// Its exit stop is the one that ends the whole process (`kind: "exiting"`).
    pub group_exit: bool,
    /// The task's own thread group when it is not the target's: a raw
    /// `clone(CLONE_VM)` child kept as a task (#810), or a thread of one. Its
    /// `exit_group` or fatal signal ends that group only, never the target.
    pub other_tgid: Option<i32>,
    /// A thread born traced under an earlier session's options and taken over by an
    /// attach in another stop, its start-up SIGSTOP still queued (#628). The kernel
    /// queues that one with no siginfo, so it reads as `SI_USER` from pid 0, like a
    /// SIGSTOP sent from outside the pid namespace: the one it next takes so is its
    /// start-up stop, not someone else's.
    pub startup_sigstop_queued: bool,
    /// Syscall catchpoints (#480): the call this thread's last syscall-entry stop
    /// entered, until its exit stop pairs with it. Cleared when the thread is resumed
    /// without syscall stops (its exit would go unseen).
    pub in_syscall: Option<SyscallEntry>,
    /// Number of the call this thread's last syscall-exit stop showed interrupted with
    /// `-ERESTART_RESTARTBLOCK` (#480): the `restart_syscall` it enters next continues it.
    pub restartable: Option<u64>,
    /// The syscall catchpoints this thread's syscall stop matched (ids, lowest first)
    /// and the stop's `syscall` detail, until it is reported (#480).
    pub syscall_hit: Option<(Vec<u64>, Value)>,
}

/// A call seen at its syscall-entry stop (#480): what its exit stop reports with it.
#[derive(Debug, Clone)]
pub struct SyscallEntry {
    pub abi: crate::syscalls::Abi,
    pub nr: u64,
    pub args: [u64; 6],
    /// Entered as `restart_syscall`: the number of the call it continues.
    pub restart_of: Option<u64>,
    /// The arguments decoded at entry (strings read then), when a catchpoint wanted it.
    pub decoded: Option<Value>,
}

/// Where a restarted call traps (`Task::restart_onto`, #722).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartOnto {
    /// The planted `syscall` instruction the kernel moves RIP back onto.
    pub site: u64,
    /// RSP at the stop inside the call: the restart traps with it unchanged.
    pub rsp: u64,
}

/// A handler's return watched for a restart (`Task::restart_watch`, #722).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartWatch {
    /// The planted `syscall` instruction of the interrupted call.
    pub site: u64,
    /// RSP in the call: the handler's `rt_sigreturn` restores it.
    pub rsp: u64,
    /// RAX a restart restores: the call's number (`orig_rax`), or the RAX of a thread
    /// that the kernel had already moved back onto the site.
    pub rax: u64,
    /// Syscall stops left before the watch gives up (`RESTART_WATCH_STOPS`). Only the
    /// thread's own calls count: not the exit and restart of a call that a SIGSTOP of
    /// Petard's interrupted (`petard_interrupted`).
    pub stops_left: u16,
    /// The last syscall stop was the entry of an `rt_sigreturn`: the next is its exit.
    pub in_sigreturn: bool,
    /// The thread was seen at a stop with an RSP below the call's: the handler runs on
    /// the call's stack. A stop above it after that is past the call's frame.
    pub seen_below: bool,
    /// Handlers nested in the watched one that have not returned yet: entered at a
    /// resume delivering a caught signal, left at an `rt_sigreturn` restoring another RSP
    /// than the call's. While one runs, a stop above the call's RSP (an `SA_ONSTACK`
    /// handler there) does not end the watch.
    pub nested: u16,
    /// RIP and RSP at the exit stop of a call (in the handler) that a SIGSTOP of Petard's
    /// interrupted with a restart code: the entry stop of its restart, with the same
    /// RIP and RSP, is not counted either.
    pub petard_interrupted: Option<(u64, u64)>,
}

/// SIGTRAP in a thread's mask and pending sets when `PTRACE_CONT` resumed it (#657).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigtrapAtCont {
    /// Blocked, with the thread's whole blocked mask then and whether the program had a
    /// handler installed for SIGTRAP (`SigCgt`): what tells, at a later trap, whether the
    /// program itself unblocked SIGTRAP since (#719).
    Blocked {
        mask: u64,
        handled: bool,
    },
    /// Unblocked and pending: taken before the thread runs an instruction.
    Deliverable,
    Unblocked,
}

/// A SIGSTOP stop's siginfo reads as the start-up SIGSTOP of a new thread: `SI_USER`
/// from pid 0 (`Task::startup_sigstop_queued`).
pub fn reads_as_startup_sigstop(si: Option<SigInfo>) -> bool {
    si.is_some_and(|si| {
        si.signo() == libc::SIGSTOP
            && si.code() == libc::SI_USER
            && si.sender().is_some_and(|(pid, _)| pid == 0)
    })
}

impl Task {
    /// Resumed from its PTRACE_EVENT_EXIT stop: nothing but its death is left to see.
    pub fn dying(&self) -> bool {
        self.exit_seen && !self.stopped
    }

    /// A sent SIGTRAP stop at `stop_pc` is the one already deliverable when `PTRACE_CONT`
    /// resumed the thread (`at_cont`), taken before any instruction ran (#657).
    pub fn taken_at_resume(&self, at_cont: SigtrapAtCont, stop_pc: Option<u64>) -> bool {
        at_cont == SigtrapAtCont::Deliverable && stop_pc.is_some() && stop_pc == self.resume_pc
    }

    /// In a stop that holds nothing for its next resume: no stop to report, no signal
    /// to deliver, drop or put back, not exiting, not new. Resuming it with no signal
    /// and stopping it again before it runs an instruction changes nothing for it (a
    /// SIGTRAP to block again, `reblock_sigtrap`, waits for the resume that runs it). A
    /// program SIGTRAP owed back, or an ambiguous merge the user may resolve as a hit
    /// (#665), is something held: the resume would queue it back or settle it.
    pub fn holds_nothing_for_resume(&self) -> bool {
        self.held.is_none() && self.holds_nothing_besides_held()
    }

    /// `holds_nothing_for_resume` but for a signal stop seen while the other threads were
    /// being stopped and kept to report (`held`, a trap or a signal, not a SIGSTOP): the
    /// thread is in that stop's signal-delivery-stop, and its stop and siginfo are kept
    /// in `held` and `held_siginfo` (#676). Resumed with no signal, it leaves that stop
    /// for the next signal it dequeues, before it runs an instruction; its siginfo is
    /// put back there, so its next resume injects the held signal as it would have.
    pub fn holds_only_a_signal_stop(&self) -> bool {
        matches!(self.held, Some(WaitStatus::Stopped(_, sig)) if sig != Signal::SIGSTOP)
            && self.holds_nothing_besides_held()
    }

    fn holds_nothing_besides_held(&self) -> bool {
        self.deliver.is_none() && self.holds_nothing_besides_held_and_delivery()
    }

    /// `holds_nothing_for_resume`, but a signal to deliver (`deliver`) is allowed: the
    /// resume delivers it, and the kernel restarts an interrupted call unless a handler
    /// runs (#901).
    pub fn holds_nothing_for_resume_but_a_delivery(&self) -> bool {
        self.held.is_none() && self.holds_nothing_besides_held_and_delivery()
    }

    fn holds_nothing_besides_held_and_delivery(&self) -> bool {
        self.stopped
            && self.withheld.is_none()
            && self.program_trap.is_none()
            && self.owed_program_trap.is_none()
            && self.ambiguous_trap.is_none()
            && !self.exiting
            && !self.exit_seen
            && !self.awaiting_initial_stop
            && !self.startup_sigstop_queued
    }

    /// Keep `status` to report on the next resume, stamped with the time it was seen.
    pub fn hold(&mut self, status: WaitStatus) {
        self.held_siginfo = match status {
            WaitStatus::Stopped(tid, _) => ptrace::getsiginfo(tid).ok().map(SigInfo::from),
            _ => None,
        };
        self.held = Some(status);
        self.held_t_ns = monotonic_ns();
    }

    /// The signal this task takes when it is let go (`detach`): that of a signal stop
    /// it is in but has not reported yet (`held`), unless `policy` drops that signal
    /// (`pass: false`), else the one held for its next resume, as a resume would
    /// deliver them. Never a SIGTRAP stop's that is the debugger's (a program-sent one is
    /// the target's, #489), nor a SIGSTOP's unless another process sent it (a user's
    /// job-control stop, kept, unless `detach {signal: "suppress"}` dropped it). A
    /// signal `withheld` by the policy is not delivered. `petard_pid` as for
    /// `is_foreign_sigstop`.
    pub fn signal_on_release(
        &self,
        policy: &SignalPolicy,
        petard_pid: Option<i32>,
    ) -> Option<Signal> {
        match self.held {
            Some(WaitStatus::Stopped(_, Signal::SIGSTOP))
                if is_foreign_sigstop(self.held_siginfo, petard_pid) =>
            {
                return Some(Signal::SIGSTOP);
            }
            Some(WaitStatus::Stopped(_, sig)) if deliverable(sig, self.held_siginfo).is_some() => {
                if policy.passes(sig) {
                    return Some(sig);
                }
            }
            _ => {}
        }
        if self.foreign_stop(petard_pid) || self.passed_beside_foreign_stop(petard_pid).is_some() {
            return Some(Signal::SIGSTOP);
        }
        self.deliver
    }

    /// A pass-through signal a step-off took (`deliver`, with its `deliver_siginfo`)
    /// while it held the foreign SIGSTOP just reported (#657). A resume delivers the
    /// signal and drops the stop; `detach` must keep both (#665): it lets the thread go
    /// with the SIGSTOP and queues this signal to it again, with its siginfo.
    pub fn passed_beside_foreign_stop(&self, petard_pid: Option<i32>) -> Option<(Signal, SigInfo)> {
        let sig = self.deliver?;
        let si = self
            .deliver_siginfo
            .filter(|si| si.signo() == sig.as_i32())?;
        (self.withheld.is_none() && is_foreign_sigstop(self.siginfo, petard_pid))
            .then_some((sig, si))
    }

    /// The stop just reported is a SIGSTOP someone else sent, still pending as such:
    /// no signal was set to go with the next resume instead.
    pub fn foreign_stop(&self, petard_pid: Option<i32>) -> bool {
        self.deliver.is_none()
            && self.withheld.is_none()
            && is_foreign_sigstop(self.siginfo, petard_pid)
    }

    /// The signal of the stop just reported is pending for the next resume: delivered
    /// then, or `withheld` (dropped) when `pass` is false. One resume injects one
    /// signal, and `continue {signal}` acts on the reported one: another signal already
    /// waiting in `deliver` (a pass-through one a step-off took, #617) is taken out and
    /// returned, for the caller to queue to the thread again so it is not lost.
    /// The displaced signal comes with its `deliver_siginfo`.
    #[must_use = "a displaced signal must be queued again"]
    pub fn set_pending(&mut self, sig: Signal, pass: bool) -> Option<(Signal, Option<SigInfo>)> {
        let displaced_si = self.deliver_siginfo.take();
        let displaced = self
            .deliver
            .take()
            .filter(|&d| d != sig)
            .map(|d| (d, displaced_si.filter(|si| si.signo() == d.as_i32())));
        if pass {
            self.deliver = Some(sig);
            self.withheld = None;
        } else {
            self.withheld = Some(sig);
        }
        displaced
    }

    /// Resumed: the pending signal is taken (delivered), with the siginfo to inject it
    /// with (`siginfo_for`); a withheld one is dropped. The reported stop's siginfo goes.
    pub fn take_resume_signal(&mut self) -> Option<(Signal, Option<SigInfo>)> {
        self.withheld = None;
        let sig = self.deliver.take();
        let si = sig.and_then(|sig| self.siginfo_for(sig));
        self.siginfo = None;
        self.deliver_siginfo = None;
        self.ambiguous_trap = None;
        sig.map(|sig| (sig, si))
    }

    /// The siginfo `sig` is pending with: `deliver_siginfo`, else the reported stop's.
    pub fn siginfo_for(&self, sig: Signal) -> Option<SigInfo> {
        [self.deliver_siginfo, self.siginfo]
            .into_iter()
            .flatten()
            .find(|si| si.signo() == sig.as_i32())
    }

    /// Forget a held signal stop the task has left (killed in it, #540). Held exit
    /// and other event stops stay.
    pub fn drop_held_signal_stop(&mut self) {
        if matches!(self.held, Some(WaitStatus::Stopped(..))) {
            self.held = None;
            self.held_siginfo = None;
        }
    }
}

/// A SIGSTOP another process sent (`kill`, `tgkill`, `sigqueue`): a user's job-control
/// stop. Petard's own come with its pid (`kill`, `tgkill`), the attach one from the
/// kernel (`SI_KERNEL`, no sender). `petard_pid` is Petard's pid as the target's pid
/// namespace shows it (`petard_pid_seen_by`): a sender outside that namespace shows as
/// pid 0, so with Petard inside it pid 0 is someone else's (a host-side `kill -STOP`, a
/// sandbox supervisor). With Petard outside it (`None`, or not known) its own SIGSTOPs
/// show as pid 0 too: the kernel zeroes `si_pid` for any sender in an ancestor pid
/// namespace and keeps `si_code`, so Petard's `kill` and `tgkill` read as `SI_USER` and
/// `SI_TKILL` from pid 0, exactly as a host-side `kill -STOP` or `tgkill` does (the
/// `si_uid` too, under one uid). Those two are taken for Petard's (#727). Any other code
/// from pid 0 is someone else's: Petard sends no SIGSTOP with `SI_QUEUE` but the one it
/// queues again for another sender (`requeue_signal_with`), whose pid the kernel zeroes
/// on the way. A new thread's start-up SIGSTOP also reads as `SI_USER` from pid 0 (the
/// kernel queues it with no siginfo), but it is absorbed by `Task::awaiting_initial_stop`
/// and never classified here.
pub fn is_foreign_sigstop(si: Option<SigInfo>, petard_pid: Option<i32>) -> bool {
    is_foreign_signal(si, libc::SIGSTOP, petard_pid)
}

/// `si` is a `signo` sent by another process, by `is_foreign_sigstop`'s rule.
pub fn is_foreign_signal(si: Option<SigInfo>, signo: i32, petard_pid: Option<i32>) -> bool {
    let own = std::process::id() as i32;
    si.filter(|si| si.signo() == signo)
        .and_then(|si| si.sender().map(|(pid, _)| (pid, si.code())))
        .is_some_and(|(pid, code)| match petard_pid {
            Some(petard) => pid != petard,
            None if pid == 0 => !matches!(code, libc::SI_USER | libc::SI_TKILL),
            None => pid != own,
        })
}

/// `CLOCK_MONOTONIC` in nanoseconds: the time base of logged hits (`hit_log`).
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec; CLOCK_MONOTONIC always exists on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

#[derive(Debug, Clone)]
pub struct Tasks {
    pub leader: i32,
    /// The thread the agent inspects: the one that caused the last stop, or `select_thread`.
    pub current: i32,
    /// How the process is ending, once a fatal signal or `exit_group` killed every
    /// thread (#540). From then on no thread takes a signal stop again, so any signal
    /// stop seen before it is stale: that thread was killed in the stop, or is on its
    /// way out. Exit stops still come, and are still reported.
    pub group_killed: Option<WaitStatus>,
    /// Petard's pid as the target's pid namespace shows it, `None` when Petard is not in
    /// that namespace or it is not known (`is_foreign_sigstop`).
    pub petard_pid: Option<i32>,
    /// The task `wait_any_task` took its last report from: the next poll starts after
    /// it, so every running task gets its turn (#637).
    pub wait_cursor: i32,
    map: BTreeMap<i32, Task>,
}

impl Tasks {
    /// A freshly launched or attached leader, stopped.
    pub fn new(leader: i32) -> Self {
        crate::signals::forget_deliveries(leader);
        let mut map = BTreeMap::new();
        map.insert(
            leader,
            Task {
                stopped: true,
                ..Task::default()
            },
        );
        Self {
            leader,
            current: leader,
            group_killed: None,
            petard_pid: None,
            wait_cursor: 0,
            map,
        }
    }

    /// A process whose leader had already exited when it was attached (#593): the
    /// kernel refuses to trace a zombie leader, so only its live threads are tasks,
    /// added with `add_stopped`. `current` is set to one of them.
    pub fn without_leader(leader: i32) -> Self {
        Self {
            leader,
            current: leader,
            group_killed: None,
            petard_pid: None,
            wait_cursor: 0,
            map: BTreeMap::new(),
        }
    }

    /// The leader, traced but exited before its attach stop (#609): dying, as a leader
    /// resumed from its exit stop, its death reaped with the process's.
    pub fn add_exited_leader(&mut self) {
        self.map.insert(
            self.leader,
            Task {
                exit_seen: true,
                ..Task::default()
            },
        );
    }

    /// The thread-group leader is one of the traced tasks (it is not when it had
    /// exited before the attach).
    pub fn leader_traced(&self) -> bool {
        self.map.contains_key(&self.leader)
    }

    /// The process is going down with `status` (the first one noted is kept): drop
    /// every held signal stop, which the kill made stale.
    pub fn note_group_killed(&mut self, status: WaitStatus) {
        self.group_killed.get_or_insert(status);
        for t in self.map.values_mut() {
            t.drop_held_signal_stop();
        }
    }

    pub fn tids(&self) -> Vec<i32> {
        self.map.keys().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn contains(&self, tid: i32) -> bool {
        self.map.contains_key(&tid)
    }

    pub fn get(&self, tid: i32) -> Option<&Task> {
        self.map.get(&tid)
    }

    pub fn get_mut(&mut self, tid: i32) -> Option<&mut Task> {
        self.map.get_mut(&tid)
    }

    /// Thread announced by PTRACE_EVENT_CLONE: running until its start-up SIGSTOP.
    pub fn add_new_thread(&mut self, tid: i32) {
        if !self.map.contains_key(&tid) {
            crate::signals::forget_deliveries(tid);
        }
        self.map.entry(tid).or_insert(Task {
            awaiting_initial_stop: true,
            ..Task::default()
        });
    }

    /// An existing thread attached with PTRACE_ATTACH (already stopped).
    pub fn add_stopped(&mut self, tid: i32) {
        crate::signals::forget_deliveries(tid);
        self.map.insert(
            tid,
            Task {
                stopped: true,
                ..Task::default()
            },
        );
    }

    pub fn remove(&mut self, tid: i32) {
        self.map.remove(&tid);
        if self.current == tid {
            self.current = match self.map.keys().next() {
                Some(&first) if !self.leader_traced() => first,
                _ => self.leader,
            };
        }
    }

    /// Tasks not in a ptrace stop (to wait on): those after `wait_cursor` first, then
    /// the rest from the lowest tid.
    pub fn running(&self) -> Vec<i32> {
        let after = self.wait_cursor.saturating_add(1);
        self.map
            .range(after..)
            .chain(self.map.range(..after))
            .filter(|(_, t)| !t.stopped)
            .map(|(tid, _)| *tid)
            .collect()
    }

    /// Every task is in a ptrace stop or dying past its exit stop.
    pub fn all_stopped(&self) -> bool {
        self.map.values().all(|t| t.stopped || t.dying())
    }

    /// Running tasks that can still take a SIGSTOP (not dying past their exit stop).
    pub fn stoppable(&self) -> Vec<i32> {
        self.map
            .iter()
            .filter(|(_, t)| !t.stopped && !t.dying())
            .map(|(tid, _)| *tid)
            .collect()
    }

    /// The task holding the exit stop that ends the process (`group_exit`), if one does.
    pub fn held_process_exit(&self) -> Option<i32> {
        self.map
            .iter()
            .find(|(_, t)| {
                t.group_exit
                    && matches!(
                        t.held,
                        Some(WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT))
                    )
            })
            .map(|(tid, _)| *tid)
    }

    /// The oldest held stop, current thread first, removed from its task. Once the
    /// group is killed, held signal stops are stale and dropped instead.
    pub fn take_held(&mut self) -> Option<(i32, WaitStatus)> {
        if let Some(status) = self.group_killed {
            self.note_group_killed(status);
        }
        let current = self.current;
        let tid = self
            .map
            .iter()
            .filter(|(_, t)| t.held.is_some())
            .map(|(tid, _)| *tid)
            .min_by_key(|tid| (*tid != current, *tid))?;
        let status = self.map.get_mut(&tid)?.held.take()?;
        // `held_siginfo` stays for `report_task_stop` to pick up.
        Some((tid, status))
    }
}

/// Signals passed straight through without reporting a stop by default (gdb's
/// `nostop` defaults): child, timer and window noise a target expects to receive, and
/// the real-time signals below the C library's `SIGRTMIN` (glibc's own `SIG32` for
/// thread cancellation and `SIG33` for `setuid` across threads, #636).
fn quiet_by_default(sig: Signal) -> bool {
    (sig.is_realtime() && sig.as_i32() < crate::signals::rtmin())
        || matches!(
            sig,
            Signal::SIGCHLD
                | Signal::SIGWINCH
                | Signal::SIGURG
                | Signal::SIGALRM
                | Signal::SIGPROF
                | Signal::SIGVTALRM
                | Signal::SIGIO
                | Signal::SIGPWR
        )
}

/// What a signal does to a traced target (gdb `handle SIG stop|nostop pass|nopass`):
/// `stop` reports it as a `kind: "signal"` stop; `pass` delivers it on the next resume
/// (else it is dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disposition {
    pub stop: bool,
    pub pass: bool,
}

impl Disposition {
    fn default_for(sig: Signal) -> Self {
        match sig {
            // Petard's own stop signal: a foreign one is reported, never delivered by a
            // resume (`detach` keeps a user's job-control stop).
            Signal::SIGSTOP => Self {
                stop: true,
                pass: false,
            },
            // Never seen by a tracer: it ends the process at once.
            Signal::SIGKILL => Self {
                stop: false,
                pass: true,
            },
            _ => Self {
                stop: !quiet_by_default(sig),
                pass: true,
            },
        }
    }
}

/// Why `signal_policy` cannot change a signal: the debugger's own or not catchable.
fn fixed_reason(sig: Signal) -> Option<&'static str> {
    match sig {
        Signal::SIGKILL => Some("cannot be caught or reported; use reset to kill the target"),
        Signal::SIGSTOP => Some(
            "Petard's own stop signal; one another process sends is reported, and kept by detach",
        ),
        _ => None,
    }
}

/// What a change of SIGTRAP applies to (#657): the table's `note` for it.
const SIGTRAP_NOTE: &str = "applies only to a SIGTRAP the program sent (si_code <= 0: SI_USER, \
    SI_TKILL, SI_QUEUE, SI_TIMER, ...) that no breakpoint claims; breakpoints, watchpoints and \
    steps are the debugger's own: they always stop and are never delivered";

/// Per-target stop/pass table (`signal_policy`, #489), seeded with the defaults: every
/// signal stops and is delivered, except the child, timer and window signals above,
/// which pass through without a stop. A new launch or attach starts from the defaults.
#[derive(Debug, Clone, Default)]
pub struct SignalPolicy {
    changed: BTreeMap<i32, Disposition>,
}

impl SignalPolicy {
    pub fn get(&self, sig: Signal) -> Disposition {
        self.changed
            .get(&(sig.as_i32()))
            .copied()
            .unwrap_or_else(|| Disposition::default_for(sig))
    }

    /// A `continue` that meets `sig` stops and reports it.
    pub fn stops(&self, sig: Signal) -> bool {
        self.get(sig).stop
    }

    /// The next resume delivers `sig` (else it is dropped).
    pub fn passes(&self, sig: Signal) -> bool {
        self.get(sig).pass
    }

    /// Check a change of `stop` and/or `pass` for every signal in `sigs` without
    /// applying it: SIGKILL and SIGSTOP are refused, and so is a fault that would neither
    /// stop nor be delivered (it would be raised again forever, with `continue` never
    /// returning). A SIGTRAP's disposition is that of the SIGTRAPs the program sends
    /// (#657): a timer-driven storm of them can pass through without a stop.
    pub fn check(sigs: &[Signal], stop: Option<bool>, pass: Option<bool>) -> Result<()> {
        if stop.is_none() && pass.is_none() {
            bail!("give stop and/or pass to change the signals, or no arguments to read the table");
        }
        for &sig in sigs {
            if let Some(why) = fixed_reason(sig) {
                bail!("{} cannot be changed: {why}", sig.as_str());
            }
        }
        Ok(())
    }

    /// Apply a change `check` accepted. Returns the new disposition of each signal.
    pub fn set(
        &mut self,
        sigs: &[Signal],
        stop: Option<bool>,
        pass: Option<bool>,
    ) -> Result<Vec<(Signal, Disposition)>> {
        Self::check(sigs, stop, pass)?;
        let mut next = self.clone();
        let mut out = Vec::new();
        for &sig in sigs {
            let mut d = next.get(sig);
            d.stop = stop.unwrap_or(d.stop);
            d.pass = pass.unwrap_or(d.pass);
            if is_fault(sig) && !d.stop && !d.pass {
                bail!(
                    "{} with stop=false and pass=false would be dropped and raised again by the \
                     same instruction forever; keep stop=true (and continue {{signal: \"suppress\"}} \
                     after moving rip) or pass=true",
                    sig.as_str()
                );
            }
            if d == Disposition::default_for(sig) {
                next.changed.remove(&(sig.as_i32()));
            } else {
                next.changed.insert(sig.as_i32(), d);
            }
            out.push((sig, d));
        }
        *self = next;
        Ok(out)
    }

    /// The signals whose disposition differs from the default, `{name: {stop, pass}}`
    /// (the IR process node's `signal_policy`).
    pub fn changes(&self) -> Value {
        let map: serde_json::Map<String, Value> = self
            .changed
            .iter()
            .filter_map(|(&signo, d)| {
                let sig = Signal::try_from(signo).ok()?;
                Some((
                    sig.as_str().to_string(),
                    json!({ "stop": d.stop, "pass": d.pass }),
                ))
            })
            .collect();
        Value::Object(map)
    }

    /// Every signal: `[{signal, signo, stop, pass, default, fixed?, note?}]` in signal
    /// number order. `default` is false for a signal changed from its default.
    pub fn table(&self) -> Vec<Value> {
        Signal::iterator()
            .map(|sig| {
                let d = self.get(sig);
                let mut row = json!({
                    "signal": sig.as_str(),
                    "signo": sig.as_i32(),
                    "stop": d.stop,
                    "pass": d.pass,
                    "default": d == Disposition::default_for(sig),
                });
                if let Some(why) = fixed_reason(sig) {
                    row["fixed"] = json!(true);
                    row["note"] = json!(why);
                } else if sig == Signal::SIGTRAP {
                    row["note"] = json!(SIGTRAP_NOTE);
                }
                row
            })
            .collect()
    }
}

/// A stop signal that belongs to the target and is delivered when it resumes, unless
/// the signal policy drops it. SIGSTOP is the debugger's own and never delivered, and
/// so is a SIGTRAP, except one sent from userspace (`si` with `si_code <= 0`: `SI_USER`,
/// `SI_TKILL`, `SI_QUEUE`, `SI_TIMER`, ..., #489, #642): `raise(SIGTRAP)` and JIT or
/// sanitizer debug hooks.
pub fn deliverable(sig: Signal, si: Option<SigInfo>) -> Option<Signal> {
    match sig {
        Signal::SIGSTOP => None,
        Signal::SIGTRAP => siginfo::is_sent_trap(si).then_some(sig),
        _ => Some(sig),
    }
}

/// A signal that stopped the step-off of a re-armed breakpoint and must be reported
/// as its own stop: sent to the target, not raised by the stepped instruction
/// (retrying the step would fault again) and one `policy` stops on.
pub fn report_during_step_off(sig: Signal, si: Option<SigInfo>, policy: &SignalPolicy) -> bool {
    deliverable(sig, si).is_some() && policy.stops(sig) && !is_fault(sig)
}

/// A signal the CPU raises for the instruction at RIP: delivering it is part of
/// running that instruction, so it is never held back past it.
pub fn is_fault(sig: Signal) -> bool {
    matches!(
        sig,
        Signal::SIGSEGV | Signal::SIGBUS | Signal::SIGILL | Signal::SIGFPE
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::unistd::Pid;

    #[test]
    fn new_threads_wait_for_their_start_up_stop_and_removal_resets_current() {
        let mut t = Tasks::new(10);
        assert!(t.all_stopped());
        t.add_new_thread(11);
        assert_eq!(t.running(), vec![11]);
        // #637: polled in turn, from after the task that reported last.
        t.add_new_thread(12);
        t.add_new_thread(13);
        assert_eq!(t.running(), vec![11, 12, 13]);
        t.wait_cursor = 12;
        assert_eq!(t.running(), vec![13, 11, 12]);
        t.wait_cursor = 13;
        assert_eq!(t.running(), vec![11, 12, 13]);
        t.remove(12);
        t.remove(13);
        t.wait_cursor = 0;
        assert!(t.get(11).unwrap().awaiting_initial_stop);
        t.current = 11;
        t.remove(11);
        assert_eq!(t.current, 10);
        assert_eq!(t.tids(), vec![10]);
    }

    #[test]
    fn without_a_traced_leader_removal_moves_current_to_a_traced_thread() {
        let mut t = Tasks::without_leader(10);
        assert!(!t.leader_traced());
        t.add_stopped(12);
        t.add_stopped(11);
        t.current = 12;
        t.remove(12);
        assert_eq!(t.current, 11);
        assert_eq!(t.tids(), vec![11]);
        assert!(t.all_stopped());
    }

    #[test]
    fn an_exited_traced_leader_is_waited_for_but_never_stopped() {
        let mut t = Tasks::without_leader(10);
        t.add_stopped(11);
        t.current = 11;
        t.add_exited_leader();
        assert!(t.leader_traced());
        assert!(t.get(10).unwrap().dying());
        assert!(t.all_stopped());
        assert_eq!(t.running(), vec![10]);
        assert!(t.stoppable().is_empty());
        assert_eq!(t.current, 11);
    }

    #[test]
    fn held_stops_are_reported_current_thread_first() {
        let mut t = Tasks::new(10);
        t.add_stopped(11);
        t.add_stopped(12);
        let trap = |tid| WaitStatus::Stopped(Pid::from_raw(tid), Signal::SIGTRAP);
        t.get_mut(11).unwrap().held = Some(trap(11));
        t.get_mut(12).unwrap().held = Some(trap(12));
        t.current = 12;
        assert_eq!(t.take_held().map(|(tid, _)| tid), Some(12));
        assert_eq!(t.take_held().map(|(tid, _)| tid), Some(11));
        assert!(t.take_held().is_none());
    }

    #[test]
    fn a_killed_group_keeps_held_exit_stops_but_not_signal_stops() {
        let mut t = Tasks::new(10);
        t.add_stopped(11);
        t.add_stopped(12);
        let trap = WaitStatus::Stopped(Pid::from_raw(10), Signal::SIGTRAP);
        let exit = WaitStatus::PtraceEvent(Pid::from_raw(12), Signal::SIGTRAP, 6);
        t.get_mut(10).unwrap().held = Some(trap);
        t.get_mut(12).unwrap().held = Some(exit);
        t.group_killed = Some(WaitStatus::Signaled(
            Pid::from_raw(11),
            Signal::SIGSEGV,
            true,
        ));
        // A signal stop held after the kill was noted is dropped too.
        t.get_mut(11).unwrap().held = Some(trap);
        assert_eq!(t.take_held(), Some((12, exit)));
        assert!(t.take_held().is_none());
    }

    fn trap(code: i32) -> Option<SigInfo> {
        // SAFETY: plain old data.
        let mut raw: libc::siginfo_t = unsafe { std::mem::zeroed() };
        raw.si_signo = libc::SIGTRAP;
        raw.si_code = code;
        Some(SigInfo::from(raw))
    }

    #[test]
    fn debugger_signals_are_never_delivered_but_a_sent_sigtrap_is() {
        assert_eq!(deliverable(Signal::SIGTRAP, None), None);
        assert_eq!(deliverable(Signal::SIGTRAP, trap(libc::SI_KERNEL)), None);
        assert_eq!(deliverable(Signal::SIGTRAP, trap(4)), None);
        for code in [libc::SI_USER, libc::SI_TKILL, libc::SI_QUEUE] {
            assert_eq!(
                deliverable(Signal::SIGTRAP, trap(code)),
                Some(Signal::SIGTRAP)
            );
        }
        assert_eq!(deliverable(Signal::SIGSTOP, None), None);
        assert_eq!(deliverable(Signal::SIGSEGV, None), Some(Signal::SIGSEGV));
        let policy = SignalPolicy::default();
        assert!(!policy.stops(Signal::SIGCHLD) && policy.passes(Signal::SIGCHLD));
        assert!(policy.stops(Signal::SIGSEGV) && policy.passes(Signal::SIGSEGV));
        assert!(policy.stops(Signal::SIGTRAP));
    }

    #[test]
    fn only_sent_signals_are_reported_from_a_step_off() {
        let policy = SignalPolicy::default();
        for sig in [
            Signal::SIGPIPE,
            Signal::SIGUSR1,
            Signal::SIGHUP,
            Signal::SIGTERM,
        ] {
            assert!(report_during_step_off(sig, None, &policy), "{sig:?}");
        }
        assert!(report_during_step_off(
            Signal::SIGTRAP,
            trap(libc::SI_TKILL),
            &policy
        ));
        for sig in [
            Signal::SIGTRAP,
            Signal::SIGSTOP,
            Signal::SIGWINCH,
            Signal::SIGCHLD,
            Signal::SIGSEGV,
            Signal::SIGBUS,
        ] {
            assert!(!report_during_step_off(sig, trap(2), &policy), "{sig:?}");
        }
        // Not stopping on it: kept for the resume instead.
        let mut quiet = SignalPolicy::default();
        quiet.set(&[Signal::SIGPIPE], Some(false), None).unwrap();
        assert!(!report_during_step_off(Signal::SIGPIPE, None, &quiet));
    }

    #[test]
    fn signal_policy_changes_refuses_fixed_signals_and_resets_to_defaults() {
        let mut p = SignalPolicy::default();
        assert_eq!(p.changes(), json!({}));
        let out = p
            .set(&[Signal::SIGALRM, Signal::SIGUSR1], Some(true), None)
            .unwrap();
        assert_eq!(out.len(), 2);
        assert!(p.stops(Signal::SIGALRM) && p.passes(Signal::SIGALRM));
        // SIGUSR1 already stopped: unchanged from its default, not listed.
        assert_eq!(
            p.changes(),
            json!({ "SIGALRM": { "stop": true, "pass": true } })
        );
        p.set(&[Signal::SIGPIPE], Some(false), Some(false)).unwrap();
        assert!(!p.stops(Signal::SIGPIPE) && !p.passes(Signal::SIGPIPE));
        for fixed in [Signal::SIGKILL, Signal::SIGSTOP] {
            let err = p.set(&[Signal::SIGPIPE, fixed], Some(true), None);
            assert!(format!("{:#}", err.unwrap_err()).contains(fixed.as_str()));
        }
        // A refused change changes nothing, the signals before it included.
        let err = p.set(
            &[Signal::SIGALRM, Signal::SIGSEGV],
            Some(false),
            Some(false),
        );
        assert!(format!("{:#}", err.unwrap_err()).contains("forever"));
        assert!(p.stops(Signal::SIGALRM));
        assert!(p.set(&[Signal::SIGALRM], None, None).is_err());
        // Back to the default: no longer a change.
        p.set(&[Signal::SIGALRM], Some(false), None).unwrap();
        assert_eq!(
            p.changes(),
            json!({ "SIGPIPE": { "stop": false, "pass": false } })
        );
        let table = p.table();
        let row = |name: &str| table.iter().find(|r| r["signal"] == name).unwrap().clone();
        assert_eq!(row("SIGPIPE")["default"], false);
        assert_eq!(row("SIGCHLD")["stop"], false);
        assert!(row("SIGTRAP").get("fixed").is_none());
        assert!(text_of(&row("SIGTRAP")["note"]).contains("program sent"));
        assert_eq!(row("SIGKILL")["fixed"], true);
        assert_eq!(row("SIGUSR1")["stop"], true);
        assert!(row("SIGUSR1").get("fixed").is_none());
        // #657: a SIGTRAP storm the program sends can pass through.
        p.set(&[Signal::SIGTRAP], Some(false), None).unwrap();
        assert!(!p.stops(Signal::SIGTRAP) && p.passes(Signal::SIGTRAP));
        p.set(&[Signal::SIGTRAP], None, Some(false)).unwrap();
        assert!(!p.passes(Signal::SIGTRAP));
    }

    fn text_of(v: &Value) -> &str {
        v.as_str().unwrap_or_default()
    }

    #[test]
    fn release_takes_a_held_sent_trap_and_honours_pass_false() {
        let policy = SignalPolicy::default();
        let p = Pid::from_raw(10);
        let held = |sig, si| Task {
            held: Some(WaitStatus::Stopped(p, sig)),
            held_siginfo: si,
            ..Task::default()
        };
        assert_eq!(
            held(Signal::SIGTRAP, trap(libc::SI_TKILL)).signal_on_release(&policy, None),
            Some(Signal::SIGTRAP)
        );
        assert_eq!(
            held(Signal::SIGTRAP, trap(libc::SI_KERNEL)).signal_on_release(&policy, None),
            None
        );
        let mut nopass = SignalPolicy::default();
        nopass.set(&[Signal::SIGUSR1], None, Some(false)).unwrap();
        assert_eq!(
            held(Signal::SIGUSR1, None).signal_on_release(&policy, None),
            Some(Signal::SIGUSR1)
        );
        assert_eq!(
            held(Signal::SIGUSR1, None).signal_on_release(&nopass, None),
            None
        );
        // A reported stop's signal withheld by the policy is not delivered either.
        let mut t = Task::default();
        assert!(t.set_pending(Signal::SIGUSR1, false).is_none());
        assert_eq!(t.signal_on_release(&nopass, None), None);
        assert!(t.take_resume_signal().is_none());
        assert!(t.withheld.is_none());
        assert!(t.set_pending(Signal::SIGUSR2, true).is_none());
        assert_eq!(t.signal_on_release(&nopass, None), Some(Signal::SIGUSR2));
        assert_eq!(
            t.take_resume_signal().map(|(sig, _)| sig),
            Some(Signal::SIGUSR2)
        );
        // #617: a pass-through signal a step-off left in `deliver` is handed back, so
        // the reported signal is the pending one, withheld or not.
        for pass in [false, true] {
            let mut t = Task {
                deliver: Some(Signal::SIGCHLD),
                ..Task::default()
            };
            let displaced = t.set_pending(Signal::SIGUSR1, pass);
            assert_eq!(displaced.map(|(sig, _)| sig), Some(Signal::SIGCHLD));
            assert_eq!(t.deliver, pass.then_some(Signal::SIGUSR1));
            assert_eq!(t.withheld, (!pass).then_some(Signal::SIGUSR1));
        }
        // The same signal pending again is not displaced.
        let mut t = Task {
            deliver: Some(Signal::SIGSEGV),
            ..Task::default()
        };
        assert!(t.set_pending(Signal::SIGSEGV, true).is_none());
    }

    /// A SIGSTOP from `pid` with `si_code` `code`, as the target sees it.
    fn stop_from(code: i32, pid: i32) -> Option<SigInfo> {
        let mut raw = SigInfo::sent_by(libc::SIGSTOP, pid, 0).raw();
        raw.si_code = code;
        Some(SigInfo::from(raw))
    }

    /// #614: a SIGSTOP sent from outside the target's pid namespace reads as pid 0. With
    /// Petard in that namespace it is someone else's, kept by `detach`; with Petard
    /// outside it, Petard's own read as pid 0 too and pid 0 stays Petard's for the codes
    /// they carry (`SI_USER`, `SI_TKILL`, #727).
    #[test]
    fn a_sigstop_from_outside_the_pid_namespace_is_foreign() {
        let own = std::process::id() as i32;
        let other = own + 1;
        for petard in [Some(own), None] {
            // The attach SIGSTOP, and Petard's own `kill` and `tgkill` ones.
            assert!(!is_foreign_sigstop(stop_from(libc::SI_KERNEL, 0), petard));
            assert!(!is_foreign_sigstop(stop_from(libc::SI_USER, own), petard));
            assert!(!is_foreign_sigstop(stop_from(libc::SI_TKILL, own), petard));
            assert!(!is_foreign_sigstop(None, petard));
            // Another process in the namespace.
            for code in [libc::SI_USER, libc::SI_TKILL, libc::SI_QUEUE] {
                assert!(is_foreign_sigstop(stop_from(code, other), petard));
            }
            // Not a SIGSTOP.
            let usr1 = SigInfo::sent_by(libc::SIGUSR1, 0, 0);
            assert!(!is_foreign_sigstop(Some(usr1), petard));
        }
        for code in [libc::SI_USER, libc::SI_TKILL, libc::SI_QUEUE] {
            assert!(is_foreign_sigstop(stop_from(code, 0), Some(own)), "{code}");
        }
        // #727: from outside, Petard's own `kill` and `tgkill` read as pid 0, as a
        // host-side `kill -STOP` does; a `sigqueue`, or one Petard queued again for
        // another sender, is someone else's.
        for code in [libc::SI_USER, libc::SI_TKILL] {
            assert!(!is_foreign_sigstop(stop_from(code, 0), None), "{code}");
        }
        for code in [libc::SI_QUEUE, libc::SI_MESGQ] {
            assert!(is_foreign_sigstop(stop_from(code, 0), None), "{code}");
        }
        // Reported or held, it goes with the detach.
        let policy = SignalPolicy::default();
        let reported = Task {
            siginfo: stop_from(libc::SI_USER, 0),
            ..Task::default()
        };
        assert_eq!(
            reported.signal_on_release(&policy, Some(own)),
            Some(Signal::SIGSTOP)
        );
        assert_eq!(reported.signal_on_release(&policy, None), None);
        let held = Task {
            held: Some(WaitStatus::Stopped(Pid::from_raw(10), Signal::SIGSTOP)),
            held_siginfo: stop_from(libc::SI_TKILL, 0),
            ..Task::default()
        };
        assert_eq!(
            held.signal_on_release(&policy, Some(own)),
            Some(Signal::SIGSTOP)
        );
        assert_eq!(held.signal_on_release(&policy, None), None);
        // A pass-through signal a step-off took beside the reported stop (#665): the
        // stop goes with the detach, the signal is queued again.
        let usr1 = SigInfo::sent_by(libc::SIGUSR1, 77, 0);
        let beside = Task {
            siginfo: stop_from(libc::SI_USER, 0),
            deliver: Some(Signal::SIGUSR1),
            deliver_siginfo: Some(usr1),
            ..Task::default()
        };
        assert_eq!(
            beside.signal_on_release(&policy, Some(own)),
            Some(Signal::SIGSTOP)
        );
        let (sig, si) = beside.passed_beside_foreign_stop(Some(own)).unwrap();
        assert_eq!((sig, si.sender()), (Signal::SIGUSR1, usr1.sender()));
        // `detach {signal}` replaced the signal: its siginfo went with it.
        let replaced = Task {
            deliver_siginfo: None,
            ..beside.clone()
        };
        assert_eq!(
            replaced.signal_on_release(&policy, Some(own)),
            Some(Signal::SIGUSR1)
        );
        assert!(replaced.passed_beside_foreign_stop(Some(own)).is_none());
    }

    // #665: a program SIGTRAP owed back, or an ambiguous merge waiting to be resolved,
    // is held for the next resume: the SIGSTOP swallow must not resume such a thread.
    #[test]
    fn an_owed_or_ambiguous_program_trap_is_held_for_resume() {
        let trap = SigInfo::sent_by(libc::SIGTRAP, 7, 0);
        let idle = Task {
            stopped: true,
            ..Task::default()
        };
        assert!(idle.holds_nothing_for_resume());
        let owed = Task {
            owed_program_trap: Some((0x1000, trap)),
            ..idle.clone()
        };
        assert!(!owed.holds_nothing_for_resume());
        let ambiguous = Task {
            ambiguous_trap: Some((0x1000, trap)),
            ..idle
        };
        assert!(!ambiguous.holds_nothing_for_resume());
    }
}
