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

use crate::siginfo::SigInfo;
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::WaitStatus;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct Task {
    /// In a ptrace stop: ptrace requests on it are allowed.
    pub stopped: bool,
    /// We sent this task SIGSTOP (to stop it with the others) and it is still queued.
    pub sigstop_pending: bool,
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
    /// `siginfo_t` of the stop reported for this task, until it is resumed.
    pub siginfo: Option<SigInfo>,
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
    /// Reported in its PTRACE_EVENT_EXIT stop: the next resume ends it.
    pub exiting: bool,
    /// Seen in its PTRACE_EVENT_EXIT stop (#490). Once resumed from it the task is
    /// dying: it never takes a SIGSTOP again and only its death is left to reap (a
    /// leader that called `pthread_exit` stays a zombie until the last thread ends).
    pub exit_seen: bool,
    /// Its exit stop is the one that ends the whole process (`kind: "exiting"`).
    pub group_exit: bool,
}

impl Task {
    /// Resumed from its PTRACE_EVENT_EXIT stop: nothing but its death is left to see.
    pub fn dying(&self) -> bool {
        self.exit_seen && !self.stopped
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
    /// it is in but has not reported yet (`held`), else the one held for its next
    /// resume. Never a SIGTRAP stop's, which is the debugger's, nor a SIGSTOP's unless
    /// another process sent it (a user's job-control stop, kept).
    pub fn signal_on_release(&self) -> Option<Signal> {
        match self.held {
            Some(WaitStatus::Stopped(_, Signal::SIGSTOP)) if self.held_stop_is_foreign() => {
                Some(Signal::SIGSTOP)
            }
            Some(WaitStatus::Stopped(_, sig))
                if !matches!(sig, Signal::SIGSTOP | Signal::SIGTRAP) =>
            {
                Some(sig)
            }
            _ if self.deliver.is_none() && is_foreign_sigstop(self.siginfo) => {
                Some(Signal::SIGSTOP)
            }
            _ => self.deliver,
        }
    }

    fn held_stop_is_foreign(&self) -> bool {
        is_foreign_sigstop(self.held_siginfo)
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

/// A SIGSTOP another process sent (`kill`, `tgkill` with a sender pid): a user's
/// job-control stop. Petard's own SIGSTOPs come from its pid, the attach one from the
/// kernel, and a new thread's start-up one with no sender.
fn is_foreign_sigstop(si: Option<SigInfo>) -> bool {
    let own = std::process::id() as i32;
    si.filter(|si| si.signo() == libc::SIGSTOP)
        .and_then(|si| si.sender())
        .is_some_and(|(pid, _)| pid != 0 && pid != own)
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
    map: BTreeMap<i32, Task>,
}

impl Tasks {
    /// A freshly launched or attached leader, stopped.
    pub fn new(leader: i32) -> Self {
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
        self.map.entry(tid).or_insert(Task {
            awaiting_initial_stop: true,
            ..Task::default()
        });
    }

    /// An existing thread attached with PTRACE_ATTACH (already stopped).
    pub fn add_stopped(&mut self, tid: i32) {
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

    /// Tasks not in a ptrace stop (to wait on).
    pub fn running(&self) -> Vec<i32> {
        self.map
            .iter()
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

/// Signals passed straight through without reporting a stop (gdb's `nostop` defaults):
/// child, timer and window noise a target expects to receive.
pub fn pass_silently(sig: Signal) -> bool {
    matches!(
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

/// A stop signal that belongs to the target and must be delivered when it resumes.
/// SIGTRAP and SIGSTOP are the debugger's own and are never delivered.
pub fn deliverable(sig: Signal) -> Option<Signal> {
    (!matches!(sig, Signal::SIGTRAP | Signal::SIGSTOP)).then_some(sig)
}

/// A signal that stopped the step-off of a re-armed breakpoint and must be reported
/// as its own stop: sent to the target, not raised by the stepped instruction
/// (retrying the step would fault again) and not one passed through silently.
pub fn report_during_step_off(sig: Signal) -> bool {
    deliverable(sig).is_some() && !pass_silently(sig) && !is_fault(sig)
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

    #[test]
    fn debugger_signals_are_never_delivered() {
        assert_eq!(deliverable(Signal::SIGTRAP), None);
        assert_eq!(deliverable(Signal::SIGSTOP), None);
        assert_eq!(deliverable(Signal::SIGSEGV), Some(Signal::SIGSEGV));
        assert!(pass_silently(Signal::SIGCHLD));
        assert!(!pass_silently(Signal::SIGSEGV));
    }

    #[test]
    fn only_sent_signals_are_reported_from_a_step_off() {
        for sig in [
            Signal::SIGPIPE,
            Signal::SIGUSR1,
            Signal::SIGHUP,
            Signal::SIGTERM,
        ] {
            assert!(report_during_step_off(sig), "{sig:?}");
        }
        for sig in [
            Signal::SIGTRAP,
            Signal::SIGSTOP,
            Signal::SIGWINCH,
            Signal::SIGCHLD,
            Signal::SIGSEGV,
            Signal::SIGBUS,
        ] {
            assert!(!report_during_step_off(sig), "{sig:?}");
        }
    }
}
