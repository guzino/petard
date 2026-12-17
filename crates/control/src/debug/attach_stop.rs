// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Waiting for each thread's attach SIGSTOP while passing or holding the
//! signals and traps that arrive first.

use super::*;

/// What `wait_attach_stop` saw before a task's attach SIGSTOP (#588).
#[derive(Debug, Default)]
pub(super) struct AttachStop {
    /// The legacy exec SIGTRAP came first: the task was attached in the middle of
    /// `execve` and is in the new image now.
    pub(super) exec: bool,
    /// Signals the task took before the SIGSTOP, held back for its first resume.
    pub(super) signals: Vec<Signal>,
    /// The task is kept in another stop than the SIGSTOP one, which is still queued.
    pub(super) sigstop_pending: bool,
    /// Threads it cloned on the way, traced from birth: an adopted thread keeps the
    /// ptrace options of its last session until its first stop here (#614).
    pub(super) threads_born: Vec<i32>,
    /// The attach stop is someone else's SIGSTOP, pending before the attach: the
    /// attach's own merged into it (#614). Held, with this siginfo, to be reported.
    pub(super) foreign_stop: Option<SigInfo>,
}

impl AttachStop {
    /// The task was traced before this attach (`reclaim_traced`): its attach stop is a
    /// SIGSTOP Petard queued, or the start-up one of a thread born traced, which reads
    /// as `SI_USER` from pid 0 like one sent from outside the pid namespace. Not taken
    /// for someone else's.
    pub(super) fn not_freshly_attached(&mut self) {
        self.foreign_stop = None;
    }

    /// Fold another thread's findings into this summary (exec seen, signals held back).
    pub(super) fn merge(&mut self, other: AttachStop) {
        self.exec |= other.exec;
        for sig in other.signals {
            if !self.signals.contains(&sig) {
                self.signals.push(sig);
            }
        }
    }

    /// Record on `tid`'s task what its attach found: the first held-back signal is
    /// delivered on its first resume, any others are queued to it again (once resumed
    /// it stops for them, as for any signal), a still-queued SIGSTOP is absorbed when it
    /// arrives, and someone else's SIGSTOP taken as the attach stop is held: the first
    /// `continue` reports it and `detach` keeps it, as for one sent later.
    pub(super) fn apply(&self, tasks: &mut Tasks, tid: i32) {
        let tgid = tasks.leader;
        let Some(task) = tasks.get_mut(tid) else {
            return;
        };
        task.sigstop_pending = self.sigstop_pending;
        if let Some(si) = self.foreign_stop {
            task.hold(WaitStatus::Stopped(Pid::from_raw(tid), Signal::SIGSTOP));
            task.held_siginfo = Some(si);
        }
        let mut signals = self.signals.iter();
        task.deliver = signals.next().copied();
        for &sig in signals {
            // SAFETY: tgkill takes plain integers.
            unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, sig.as_i32()) };
        }
    }
}

/// Wait for the attach SIGSTOP of `tid`, just `PTRACE_ATTACH`ed (#588). Its first stop
/// need not be that one: a task attached in the middle of `execve` (PTRACE_O_TRACEEXEC
/// is not set yet) takes the legacy exec SIGTRAP first, and a synchronous signal, or a
/// lower-numbered one queued to the task, is dequeued before the SIGSTOP too. Taking
/// such a stop as the attach stop left the SIGSTOP queued, for the first `continue` to
/// report. So the task is resumed past them until the SIGSTOP arrives: the exec
/// SIGTRAP is only noted (a SIGTRAP is the debugger's and never delivered), any other
/// signal is suppressed now and kept for the first resume. A fault cannot be passed
/// without delivering it (the instruction would fault again): that stop is kept as the
/// attach stop, its signal kept for the first resume, and the SIGSTOP left queued for
/// the wait loop to absorb (`Task::sigstop_pending`).
///
/// A SIGCONT sent around the attach discards the queued SIGSTOP, so before each pass
/// the SIGSTOP must still be pending: if it is not, the stop at hand is kept as the
/// attach stop (its signal, the SIGCONT among them, kept for the first resume).
///
/// Every wait is bounded, the first one included (#609). On an error the task is let
/// go (`let_go_unstopped`), never left traced with no tracer acting on it (#604), and
/// so are the threads it cloned on the way.
///
/// A task this thread still traced (`reclaim_traced`) keeps the ptrace options of its
/// last session until its first stop here, where they are cleared (#614): a clone or
/// fork before it reports an event stop, its child traced from birth. A cloned thread
/// is returned (`AttachStop::threads_born`) for the attach to take over; a forked child
/// is let go at once (a vfork parent waits for it). An `int3` trap one byte past one of
/// `soft_breakpoints`, the software breakpoints that session planted, is its hit taken
/// before the byte was restored: rewound and dropped as the leftover poller does
/// (`leftover_trap_signal`, #625). Any other trap the program caused (its own `int3`, a
/// trap it sent, a single step of its own) is held for the first resume.
pub(super) fn wait_attach_stop(tid: Pid, soft_breakpoints: &[u64]) -> Result<AttachWait> {
    let mut found = AttachStop::default();
    let out = pass_to_attach_stop(tid, soft_breakpoints, &mut found);
    if out.is_err() {
        let_go_unstopped(tid.as_raw(), &found.signals, soft_breakpoints);
        detach_when_stopped(&found.threads_born, soft_breakpoints);
    }
    out
}

/// Let go of `tid`, attached but given up on before its attach stop: it may be running
/// (a SIGCONT discarded its SIGSTOP and it went into a long killable sleep) or in a
/// stop not collected yet. The signals passed on the way (`held`) are queued to it
/// again, so they still reach it; then it is detached at once if it is stopped, else at
/// its next stop (`detach_when_stopped`), which those signals, or a SIGSTOP of ours
/// when there are none, make sure comes. `soft_breakpoints` are those of the session
/// that last traced it (an attach plants none before it succeeds).
fn let_go_unstopped(tid: i32, held: &[Signal], soft_breakpoints: &[u64]) {
    let tgid = tgid_of(tid);
    let requeue: Vec<i32> = if held.is_empty() && !sigstop_pending(tid) {
        vec![libc::SIGSTOP]
    } else {
        held.iter().map(|&s| s.as_i32()).collect()
    };
    for sig in requeue {
        // SAFETY: tgkill takes plain integers.
        unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, sig) };
    }
    let mut born = Vec::new();
    if detach_if_stopped(tid, soft_breakpoints, &mut born) {
        detach_when_stopped(&[tid], soft_breakpoints);
    }
    detach_when_stopped(&born, soft_breakpoints);
}

/// `child`, forked by a task `wait_attach_stop` passed while it still had its last
/// session's ptrace options (#614), starts traced: it is detached at its start-up stop,
/// waited for briefly (a vfork parent cannot take its attach stop until the child has
/// run), else queued for the leftover poller. It has a copy of the memory, so it gets
/// the same breakpoint sites.
fn let_go_child(child: i32, soft_breakpoints: &[u64]) {
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut born = Vec::new();
    while detach_if_stopped(child, soft_breakpoints, &mut born) {
        if Instant::now() >= deadline {
            detach_when_stopped(&[child], soft_breakpoints);
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    detach_when_stopped(&born, soft_breakpoints);
}

/// How `wait_attach_stop` found a task it just attached.
#[derive(Debug)]
pub(super) enum AttachWait {
    /// In its attach stop, or the stop kept as such.
    Stopped(AttachStop),
    /// It died first.
    Died(WaitStatus),
    /// A thread-group leader that exited (`pthread_exit`) before taking its attach
    /// SIGSTOP (#609). It stays traced, a zombie the kernel reports only once every
    /// other thread has ended.
    LeaderExited,
}

/// `wait_attach_stop`'s passes, until the attach stop. `found` collects what they
/// passed, also when they fail.
fn pass_to_attach_stop(
    tid: Pid,
    soft_breakpoints: &[u64],
    found: &mut AttachStop,
) -> Result<AttachWait> {
    /// Stops passed before the one at hand is kept instead.
    const MAX_PASSED: usize = 64;
    let mut passed = 0;
    let mut resent = false;
    let Some(mut status) = wait_first_attach_stop(tid, &mut resent)? else {
        return Ok(AttachWait::LeaderExited);
    };
    // Set again with this session's options once the attach stop is reached.
    let _ = ptrace::setoptions(tid, ptrace::Options::empty());
    loop {
        match status {
            WaitStatus::Stopped(_, Signal::SIGSTOP) => {
                let si = ptrace::getsiginfo(tid).ok().map(SigInfo::from);
                if threads::is_foreign_sigstop(si, petard_pid_seen_by(tid.as_raw())) {
                    found.foreign_stop = si;
                }
                // The SIGSTOP queued again after a lost one, when the first came after
                // all: still queued, absorbed as ours when it arrives.
                if resent && sigstop_pending(tid.as_raw()) {
                    found.sigstop_pending = true;
                }
                return Ok(AttachWait::Stopped(std::mem::take(found)));
            }
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                return Ok(AttachWait::Died(status))
            }
            WaitStatus::Stopped(_, Signal::SIGTRAP) => {
                if is_legacy_exec_trap(tid) {
                    found.exec = true;
                } else if leftover_trap_signal(tid, soft_breakpoints).is_some()
                    && !found.signals.contains(&Signal::SIGTRAP)
                {
                    // The program's own trap (#489, #625): kept, as any signal it was sent.
                    found.signals.push(Signal::SIGTRAP);
                }
            }
            WaitStatus::Stopped(_, sig) if threads::is_fault(sig) => {
                found.signals.push(sig);
                found.sigstop_pending = true;
                return Ok(AttachWait::Stopped(std::mem::take(found)));
            }
            WaitStatus::Stopped(_, sig) => {
                if !found.signals.contains(&sig) {
                    found.signals.push(sig);
                }
            }
            // Only under the options of an earlier session, before they were cleared.
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXEC) => found.exec = true,
            WaitStatus::PtraceEvent(
                _,
                _,
                libc::PTRACE_EVENT_CLONE | libc::PTRACE_EVENT_FORK | libc::PTRACE_EVENT_VFORK,
            ) => {
                if let Ok(child) = ptrace::getevent(tid) {
                    let child = child as i32;
                    if tgid_of(child) == tgid_of(tid.as_raw()) {
                        found.threads_born.push(child);
                    } else {
                        let_go_child(child, soft_breakpoints);
                    }
                }
            }
            _ => {}
        }
        passed += 1;
        if !sigstop_pending(tid.as_raw()) {
            // Discarded by a SIGCONT: no SIGSTOP is coming, this stop is the one.
            return Ok(AttachWait::Stopped(std::mem::take(found)));
        }
        if passed >= MAX_PASSED {
            found.sigstop_pending = true;
            return Ok(AttachWait::Stopped(std::mem::take(found)));
        }
        // ESRCH: killed in the stop. The next wait sees its death.
        let _ = signals::cont(tid, None);
        status = match wait_passed_stop(tid)? {
            Some(s) => s,
            // Still running (its SIGSTOP went between the check and the resume): stop it
            // with another, once.
            None if passed < MAX_PASSED => {
                // SAFETY: tgkill takes plain integers.
                unsafe {
                    libc::syscall(
                        libc::SYS_tgkill,
                        tgid_of(tid.as_raw()),
                        tid.as_raw(),
                        libc::SIGSTOP,
                    )
                };
                passed = MAX_PASSED;
                match wait_passed_stop(tid)? {
                    Some(s) => s,
                    None => bail!("attach: thread {} did not stop", tid.as_raw()),
                }
            }
            None => bail!("attach: thread {} did not stop", tid.as_raw()),
        };
    }
}

/// How long `wait_attach_stop` waits for a leader's first stop. A running or sleeping
/// task takes its SIGSTOP at once; one in uninterruptible sleep (a vfork parent, a hung
/// filesystem) only when the sleep ends, and attach gives up on a leader that takes
/// longer rather than hold the tracer thread.
const ATTACH_STOP_LIMIT: Duration = Duration::from_secs(10);

/// The same for another thread, longer: attach traces every thread or fails as a whole
/// (`release_attached`, #612), so a worker in a long vfork is waited for, not given up.
const ATTACH_THREAD_STOP_LIMIT: Duration = Duration::from_secs(60);

/// Tests only: `(tgid, limit)` replaces both limits above for that process's threads,
/// so a test can make an attach give up without waiting a minute.
#[cfg(test)]
pub(crate) static ATTACH_STOP_LIMIT_FOR: Mutex<Option<(i32, Duration)>> = Mutex::new(None);

/// The first status of `tid`, just attached; `None` if it is a thread-group leader that
/// has exited (#609). Polled: once the leader has exited, a blocking wait on it would
/// not return while any other thread of its process lives. `resent` is set when the
/// attach SIGSTOP was lost to a SIGCONT and queued again.
fn wait_first_attach_stop(tid: Pid, resent: &mut bool) -> Result<Option<WaitStatus>> {
    let raw = tid.as_raw();
    let leader = tgid_of(raw) == raw;
    let limit = if leader {
        ATTACH_STOP_LIMIT
    } else {
        ATTACH_THREAD_STOP_LIMIT
    };
    #[cfg(test)]
    let limit = match *ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    {
        Some((tgid, short)) if tgid == tgid_of(raw) => short,
        _ => limit,
    };
    let deadline = Instant::now() + limit;
    let mut nap = Duration::from_micros(20);
    // Since when the task has slept with no SIGSTOP pending (#628).
    let mut lost_since: Option<Instant> = None;
    loop {
        match waitpid(tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
            other => return Ok(Some(other.context("waitpid")?)),
        }
        let state = task_state(raw);
        if leader && matches!(state, Some('Z' | 'X')) {
            return Ok(None);
        }
        // A SIGCONT sent right after PTRACE_ATTACH discards the attach SIGSTOP: a task
        // asleep then never stops, and the attach waited out its limit (#628). A task
        // between taking the SIGSTOP and its ptrace stop is running, never asleep, so a
        // sleeping task with none pending for a while lost it: queue another (Petard's
        // own, `SI_TKILL`). Should the first still come, the second stays queued and
        // is absorbed as ours (`resent_sigstop_still_queued`).
        if matches!(state, Some('S' | 'D')) && !sigstop_pending(raw) {
            let since = *lost_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= ATTACH_SIGSTOP_LOST_AFTER {
                // SAFETY: tgkill takes plain integers.
                unsafe { libc::syscall(libc::SYS_tgkill, tgid_of(raw), raw, libc::SIGSTOP) };
                *resent = true;
                lost_since = None;
            }
        } else {
            lost_since = None;
        }
        wait_abandoned()?;
        if Instant::now() >= deadline {
            bail!(
                "attach: thread {raw} did not take its attach stop within {limit:?} (state {}); it is detached when it does",
                task_state(raw).map_or("gone".to_string(), |s| s.to_string())
            );
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(5));
    }
}

/// How long a task just attached sleeps with no SIGSTOP pending before
/// `wait_first_attach_stop` takes its attach SIGSTOP for discarded by a SIGCONT.
const ATTACH_SIGSTOP_LOST_AFTER: Duration = Duration::from_millis(20);

/// How long `wait_any_task` polls an untraced leader's pid with no traced task running.
pub(super) const UNTRACED_LEADER_LIMIT: Duration = Duration::from_secs(2);

/// How long `wait_attach_stop` waits for the next stop after passing one. It comes at
/// once: the queued SIGSTOP is dequeued before the task returns to user space.
const ATTACH_PASS_LIMIT: Duration = Duration::from_secs(2);

/// The next status of `tid`, resumed past a stop by `wait_attach_stop`; `None` if it
/// took longer than `ATTACH_PASS_LIMIT`.
fn wait_passed_stop(tid: Pid) -> Result<Option<WaitStatus>> {
    let deadline = Instant::now() + ATTACH_PASS_LIMIT;
    let mut nap = Duration::from_micros(20);
    loop {
        match waitpid(tid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
            other => return Ok(Some(other.context("waitpid")?)),
        }
        wait_abandoned()?;
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(5));
    }
}

/// Petard's pid as `tid`'s pid namespace shows it: its own pid when they share the
/// namespace; `None` when they do not (from outside a pid namespace Petard shows as pid
/// 0 in it) or the namespace cannot be read (`threads::is_foreign_sigstop`).
pub(super) fn petard_pid_seen_by(tid: i32) -> Option<i32> {
    let ours = fs::read_link("/proc/self/ns/pid").ok()?;
    let theirs = fs::read_link(format!("/proc/{tid}/ns/pid")).ok()?;
    (ours == theirs).then(|| std::process::id() as i32)
}

/// `tid` is in a SIGSTOP stop someone else sent (`threads::is_foreign_sigstop`).
pub(super) fn stopped_by_foreign_sigstop(tid: i32, petard_pid: Option<i32>) -> bool {
    let si = ptrace::getsiginfo(Pid::from_raw(tid))
        .ok()
        .map(SigInfo::from);
    threads::is_foreign_sigstop(si, petard_pid)
}

/// Thread group of `tid` from `/proc/<tid>/status`, if it can be read.
fn read_tgid(tid: i32) -> Option<i32> {
    fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Tgid:")?.trim().parse().ok())
        })
}

/// Thread group of `tid`, read only when `tid` is traced by this process: its
/// `TracerPid` (the tracing thread's tid) is one of this process's threads. Any other
/// task, a stranger included, gives `None`.
fn read_traced_tgid(tid: i32) -> Option<i32> {
    let status = fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    let field = |name: &str| -> Option<i32> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name)?.trim().parse().ok())
    };
    let tracer = field("TracerPid:").filter(|&t| t > 0)?;
    let ours = std::path::Path::new(&format!("/proc/self/task/{tracer}")).exists();
    ours.then(|| field("Tgid:")).flatten()
}

/// Thread group of `tid`, from `/proc/<tid>/status` (`tid` itself if unreadable).
pub(super) fn tgid_of(tid: i32) -> i32 {
    read_tgid(tid).unwrap_or(tid)
}

/// The thread group to name with `tid` in `tgkill` or `rt_tgsigqueueinfo`, for a caller
/// with no task table at hand (the signal requeue): `leader`'s, but a task in another
/// thread group (a raw `clone(CLONE_VM)` child kept as a task, #810) is in its own, and
/// with the leader's the call fails with ESRCH. Its own group is used only for a task
/// this process traces: any other `tid` (gone, reused by another process, or never
/// Petard's) gets `leader`, so the call fails with ESRCH and signals no stranger.
/// `TargetSlot::tgid_of_task` reads the task table.
pub(super) fn tgid_for(leader: i32, tid: i32) -> i32 {
    if tid == leader {
        return leader;
    }
    read_traced_tgid(tid).unwrap_or(leader)
}

/// `tid`, in a SIGTRAP stop before its attach SIGSTOP, took the legacy exec SIGTRAP:
/// `send_sig(SIGTRAP, current, 0)` from the exec, so SI_USER from its own pid, with the
/// task still on the new image's first instruction, its stack pointer at the
/// `start_stack` the exec set up (`/proc/<tid>/stat` field 28). A `kill(getpid(),
/// SIGTRAP)` from the program has the same siginfo but runs on a deeper stack.
pub(super) fn is_legacy_exec_trap(tid: Pid) -> bool {
    let Ok(si) = ptrace::getsiginfo(tid).map(SigInfo::from) else {
        return false;
    };
    if si.code() != libc::SI_USER || si.sender().map(|s| s.0) != Some(tgid_of(tid.as_raw())) {
        return false;
    }
    let start_stack = fs::read_to_string(format!("/proc/{}/stat", tid.as_raw()))
        .ok()
        .and_then(|s| {
            let (_, rest) = s.rsplit_once(')')?;
            // Fields after `comm` start at 3 (state).
            rest.split_whitespace().nth(28 - 3)?.parse::<u64>().ok()
        });
    let rsp = ptrace::getregs(tid).ok().map(|r| r.rsp);
    start_stack.is_some_and(|s| s != 0 && Some(s) == rsp)
}

/// #614, #625: the siginfo of Petard's own SIGSTOPs; the attach wait past a trap, or
/// past a fork or clone of a tracee still under an earlier session's ptrace options;
/// and a program's own single-step trap in the leftover poller.
#[cfg(test)]
mod attach_signal_edge_tests {
    use super::*;

    fn wait_state(pid: i32, want: char) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while task_state(pid) != Some(want) {
            assert!(
                Instant::now() < deadline,
                "{pid} never in state {want}: {:?}",
                task_state(pid)
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn tgkill(tid: i32, sig: i32) {
        // SAFETY: tgkill takes plain integers.
        unsafe { libc::syscall(libc::SYS_tgkill, tgid_of(tid), tid, sig) };
    }

    fn kill_and_reap(tids: &[i32]) {
        for &tid in tids {
            let _ = signals::kill(Pid::from_raw(tid), Signal::SIGKILL);
        }
        for &tid in tids {
            let _ = waitpid(Pid::from_raw(tid), Some(WaitPidFlag::__WALL));
        }
    }

    /// The siginfo of the SIGSTOP stop `send` makes `p` take.
    fn stop_with(p: Pid, send: impl FnOnce()) -> Option<SigInfo> {
        send();
        let st = waitpid(p, Some(WaitPidFlag::__WALL)).unwrap();
        assert_eq!(st, WaitStatus::Stopped(p, Signal::SIGSTOP));
        ptrace::getsiginfo(p).ok().map(SigInfo::from)
    }

    /// #614: Petard's own SIGSTOPs, read back from a real tracee: the attach one is
    /// `SI_KERNEL` and the `tgkill` / `kill` ones carry Petard's pid, so taking a
    /// sender pid 0 for someone else's never takes them. Only another process's is
    /// foreign. (A sender in another pid namespace needs CAP_SYS_ADMIN to set up; its
    /// pid 0 is covered with synthetic siginfo in `threads`.)
    #[test]
    fn petards_own_sigstops_are_never_foreign() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // SAFETY: the child only makes raw syscalls.
        let child = unsafe { libc::fork() };
        if child == 0 {
            loop {
                unsafe { libc::pause() };
            }
        }
        let p = Pid::from_raw(child);
        let own = std::process::id() as i32;
        let petard = petard_pid_seen_by(child);
        assert_eq!(
            petard,
            Some(own),
            "the test shares the child's pid namespace"
        );
        let sender = |si: Option<SigInfo>| si.and_then(|si| si.sender()).map(|s| s.0);
        let attach = stop_with(p, || ptrace::attach(p).unwrap());
        assert_eq!(attach.map(|si| si.code()), Some(libc::SI_KERNEL));
        assert!(!threads::is_foreign_sigstop(attach, petard));
        signals::cont(p, None).unwrap();
        let tgkilled = stop_with(p, || tgkill(child, libc::SIGSTOP));
        assert_eq!(tgkilled.map(|si| si.code()), Some(libc::SI_TKILL));
        assert_eq!(sender(tgkilled), Some(own));
        assert!(!threads::is_foreign_sigstop(tgkilled, petard));
        signals::cont(p, None).unwrap();
        let killed = stop_with(p, || signals::kill(p, Signal::SIGSTOP).unwrap());
        assert_eq!(killed.map(|si| si.code()), Some(libc::SI_USER));
        assert_eq!(sender(killed), Some(own));
        assert!(!threads::is_foreign_sigstop(killed, petard));
        signals::cont(p, None).unwrap();
        let mut helper = 0;
        let foreign = stop_with(p, || {
            // SAFETY: the helper only makes a raw syscall and exits.
            helper = unsafe { libc::fork() };
            if helper == 0 {
                unsafe {
                    libc::_exit(libc::syscall(libc::SYS_tgkill, child, child, libc::SIGSTOP) as i32)
                };
            }
            let mut st = 0;
            unsafe { libc::waitpid(helper, &mut st, 0) };
        });
        assert_eq!(sender(foreign), Some(helper));
        assert!(threads::is_foreign_sigstop(foreign, petard));
        kill_and_reap(&[child]);
    }

    /// #614: a program that single-steps itself (`EFLAGS.TF`) while its thread waits
    /// for the leftover poller keeps its trap: Petard never steps such a thread.
    #[test]
    fn leftover_delivers_the_programs_own_single_step_trap() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // SAFETY: the child only makes raw syscalls and runs the step before _exit.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
                std::arch::asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq", "nop", "nop");
                libc::_exit(0);
            }
        }
        let p = Pid::from_raw(child);
        let st = waitpid(p, None).unwrap();
        assert_eq!(st, WaitStatus::Stopped(p, Signal::SIGTRAP));
        let si = ptrace::getsiginfo(p).unwrap();
        assert_eq!(si.si_code, TRAP_TRACE);
        let rip = ptrace::getregs(p).unwrap().rip;
        for soft_breakpoints in [vec![], vec![rip - 1]] {
            assert_eq!(
                leftover_trap_signal(p, &soft_breakpoints),
                Some(Signal::SIGTRAP),
                "{soft_breakpoints:x?}"
            );
            assert_eq!(ptrace::getregs(p).unwrap().rip, rip);
        }
        kill_and_reap(&[child]);
    }

    /// A child that traces itself and runs `int3`, its SIGTRAP stop left uncollected
    /// with a SIGSTOP queued behind it: what `wait_attach_stop` meets in a task that
    /// took a trap before its attach stop. Returns it and RIP past the `int3`.
    fn trapped_before_its_attach_stop() -> (Pid, u64) {
        // SAFETY: the child only makes raw syscalls.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
                std::arch::asm!("int3", "nop", "nop", "nop");
                loop {
                    libc::pause();
                }
            }
        }
        wait_state(child, 't');
        let p = Pid::from_raw(child);
        let rip = ptrace::getregs(p).unwrap().rip;
        tgkill(child, libc::SIGSTOP);
        (p, rip)
    }

    /// #625: a task taken over (`reclaim_traced`) that still holds a hit on one of its
    /// last session's software breakpoints, whose byte that session restored: the
    /// attach wait moves RIP back onto the instruction and drops the trap.
    #[test]
    fn attach_wait_rewinds_a_breakpoint_hit_of_the_last_session() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let (p, rip) = trapped_before_its_attach_stop();
        let insn = rip - 1;
        write_proc_mem(p, insn, &[0x90]).unwrap();
        let out = wait_attach_stop(p, &[insn - 0x10, insn]).unwrap();
        let AttachWait::Stopped(found) = out else {
            panic!("{out:?}");
        };
        let after = ptrace::getregs(p).unwrap().rip;
        kill_and_reap(&[p.as_raw()]);
        assert!(found.signals.is_empty(), "{found:?}");
        assert_eq!(after, insn, "RIP not rewound onto the restored instruction");
    }

    /// #625: the program's own `int3` taken in the attach window reaches it: held for
    /// the first resume, RIP left past it.
    #[test]
    fn attach_wait_holds_the_programs_own_int3_for_the_first_resume() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        for elsewhere in [false, true] {
            let (p, rip) = trapped_before_its_attach_stop();
            let soft_breakpoints = if elsewhere { vec![rip + 0x40] } else { vec![] };
            let out = wait_attach_stop(p, &soft_breakpoints).unwrap();
            let AttachWait::Stopped(found) = out else {
                panic!("{out:?}");
            };
            let after = ptrace::getregs(p).unwrap().rip;
            kill_and_reap(&[p.as_raw()]);
            assert_eq!(
                found.signals,
                vec![Signal::SIGTRAP],
                "elsewhere={elsewhere}"
            );
            assert_eq!(after, rip, "elsewhere={elsewhere}");
        }
    }

    extern "C" fn park(_: *mut libc::c_void) -> *mut libc::c_void {
        loop {
            unsafe { libc::pause() };
        }
    }

    /// A child that traces itself and, once its tracer has set the options an earlier
    /// session left (`PTRACE_O_TRACECLONE` and the fork ones), runs `spawn`. That event
    /// stop is left uncollected with a SIGSTOP queued behind it, and `wait_attach_stop`
    /// passes it. Returns the child and the attach wait's outcome.
    fn spawns_before_its_attach_stop(spawn: fn()) -> (Pid, AttachWait) {
        // SAFETY: the child makes raw syscalls, and `spawn` a fork or a thread.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
                libc::raise(libc::SIGSTOP);
                spawn();
                loop {
                    libc::pause();
                }
            }
        }
        let p = Pid::from_raw(child);
        assert_eq!(
            waitpid(p, None).unwrap(),
            WaitStatus::Stopped(p, Signal::SIGSTOP)
        );
        ptrace::setoptions(
            p,
            ptrace::Options::PTRACE_O_TRACECLONE
                | ptrace::Options::PTRACE_O_TRACEFORK
                | ptrace::Options::PTRACE_O_TRACEVFORK,
        )
        .unwrap();
        signals::cont(p, None).unwrap();
        // In the event stop of the spawn, once the new task exists.
        let deadline = Instant::now() + Duration::from_secs(10);
        while children_of(child).is_empty()
            && read_task_threads(child).unwrap_or_default().len() < 2
        {
            assert!(Instant::now() < deadline, "{child} spawned nothing");
            std::thread::sleep(Duration::from_millis(1));
        }
        wait_state(child, 't');
        tgkill(child, libc::SIGSTOP);
        let out = wait_attach_stop(p, &[]).unwrap();
        (p, out)
    }

    /// `pid`'s children (`/proc/<pid>/task/<pid>/children`).
    fn children_of(pid: i32) -> Vec<i32> {
        fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|c| c.parse().ok())
            .collect()
    }

    fn tracer_of(tid: i32) -> Option<i32> {
        fs::read_to_string(format!("/proc/{tid}/status"))
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("TracerPid:")?.trim().parse().ok())
    }

    /// #614: a process a task forks (or clones as a process) during the attach wait,
    /// under an earlier session's options, is let go: not left traced in its start-up
    /// stop with nothing tracking it.
    #[test]
    fn attach_wait_lets_go_of_a_child_forked_under_old_options() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let forks: [fn(); 2] = [
            || unsafe {
                if libc::fork() == 0 {
                    loop {
                        libc::pause();
                    }
                }
            },
            // A clone with no exit signal: PTRACE_EVENT_CLONE, but its own process.
            || unsafe {
                if libc::syscall(libc::SYS_clone, 0 as libc::c_ulong, 0 as libc::c_ulong) == 0 {
                    loop {
                        libc::pause();
                    }
                }
            },
        ];
        for (i, spawn) in forks.into_iter().enumerate() {
            let (p, out) = spawns_before_its_attach_stop(spawn);
            let child = p.as_raw();
            let grandchild = children_of(child).first().copied();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut seen = (None, None);
            if let Some(g) = grandchild {
                loop {
                    seen = (tracer_of(g), task_state(g));
                    if seen.0 == Some(0) && seen.1 != Some('t') || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            kill_and_reap(&[child]);
            if let Some(g) = grandchild {
                kill_and_reap(&[g]);
            }
            let AttachWait::Stopped(found) = out else {
                panic!("{i}: {out:?}");
            };
            assert!(found.threads_born.is_empty(), "{i}: {found:?}");
            assert!(grandchild.is_some(), "{i}: no child forked");
            assert_eq!(seen.0, Some(0), "{i}: child still traced ({:?})", seen.1);
            assert_ne!(seen.1, Some('t'), "{i}: child left in a ptrace stop");
        }
    }

    /// #628: a SIGCONT generated right after PTRACE_ATTACH discards the attach SIGSTOP.
    /// Here the task sleeps in `vfork` meanwhile and blocks SIGCONT, so no stop comes for
    /// it either (as when another, untraced thread takes a process-directed SIGCONT).
    /// It gets another SIGSTOP and stops soon after its vfork child exits.
    ///
    /// Without that SIGSTOP the attach does not wait out its limit here: the first stop
    /// comes when the vfork child exits, for that child's SIGCHLD, and with no SIGSTOP
    /// pending it is taken as the attach stop, the SIGCHLD held (`found.signals`), so
    /// that is the assertion that fails (#637). With it, the thread-directed SIGSTOP is
    /// dequeued before the process-directed SIGCHLD and is the attach stop. A thread
    /// that sleeps on with no signal coming would wait out the limit.
    #[test]
    fn attach_wait_queues_a_sigstop_a_sigcont_discarded() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // SAFETY: the child makes raw syscalls; its vfork child only sleeps and exits.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGCONT);
                libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                // `vfork` on a stack of its own: the parent sleeps in `D` until it exits.
                extern "C" fn vfork_child(_: *mut libc::c_void) -> libc::c_int {
                    unsafe {
                        libc::usleep(400_000);
                        libc::_exit(0)
                    }
                }
                // No allocation after a fork of a threaded process.
                let mut stack = [0u8; 64 * 1024];
                let top = stack.as_mut_ptr().add(stack.len()).cast::<libc::c_void>();
                libc::clone(
                    vfork_child,
                    top,
                    libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
                    std::ptr::null_mut(),
                );
                loop {
                    libc::pause();
                }
            }
        }
        wait_state(child, 'D');
        let p = Pid::from_raw(child);
        ptrace::attach(p).unwrap();
        signals::kill(p, Signal::SIGCONT).unwrap();
        assert!(
            !sigstop_pending(child),
            "the SIGCONT discarded the attach SIGSTOP"
        );
        let started = Instant::now();
        let out = wait_attach_stop(p, &[]);
        let elapsed = started.elapsed();
        let pending = sigstop_pending(child);
        kill_and_reap(&[child]);
        let out = out.unwrap();
        let AttachWait::Stopped(found) = out else {
            panic!("{out:?}");
        };
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(found.signals.is_empty(), "{found:?}");
        assert!(!found.sigstop_pending && !pending, "{found:?}");
    }

    /// #614: a thread a task clones during the attach wait, under an earlier session's
    /// options, is returned for the attach to take over.
    #[test]
    fn attach_wait_returns_a_thread_cloned_under_old_options() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let (p, out) = spawns_before_its_attach_stop(|| unsafe {
            let mut t: libc::pthread_t = 0;
            libc::pthread_create(&mut t, std::ptr::null(), park, std::ptr::null_mut());
        });
        let child = p.as_raw();
        let threads: Vec<i32> = read_task_threads(child)
            .unwrap_or_default()
            .into_iter()
            .map(|(tid, _)| tid)
            .filter(|&tid| tid != child)
            .collect();
        let mut all = threads.clone();
        all.push(child);
        kill_and_reap(&all);
        let AttachWait::Stopped(found) = out else {
            panic!("{out:?}");
        };
        assert_eq!(threads.len(), 1, "{threads:?}");
        assert_eq!(found.threads_born, threads);
    }
}
