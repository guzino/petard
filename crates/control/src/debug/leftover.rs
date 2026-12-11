// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Threads left behind by an attach or detach: detach them once stopped,
//! reclaim them on the next attach, and deliver or drop their leftover traps.

use super::*;

/// Threads detached while still running (a timed-out `continue` whose SIGSTOP they had
/// not taken, an attach given up on). PTRACE_DETACH needs a stopped tracee, so the
/// tracer thread detaches each one at its next stop; until then it would sit in a
/// traced stop forever. A traced leader that has exited is a zombie that never stops:
/// it is reaped once its process ends, which hands its exit to its parent.
static DETACH_WHEN_STOPPED: Mutex<Vec<Leftover>> = Mutex::new(Vec::new());

/// A thread queued on `DETACH_WHEN_STOPPED`, with the addresses of the software
/// breakpoints its session had planted (#618): an `int3` trap one byte past one of them
/// is the session's, any other is the program's own (`leftover_trap_signal`).
pub(super) struct Leftover {
    pub(super) tid: i32,
    pub(super) soft_breakpoints: Arc<[u64]>,
}

/// `tid` is still traced by this thread, queued for the leftover poller: an exited
/// leader a session detached from (#609), left to be reaped, or a thread an attach gave
/// up on or a timed-out `continue` left running, to be detached at its next stop
/// (#613). It is taken off that list for the attaching session to own, with the
/// addresses of the software breakpoints its last session planted (#625); `None` if it
/// is not ours.
pub(super) fn reclaim_traced(tid: i32) -> Option<Arc<[u64]>> {
    is_traced_by_us(tid).then(|| stop_detaching(tid).unwrap_or_else(|| Arc::new([])))
}

/// `tid`'s tracer is this thread (`TracerPid` in /proc).
pub(super) fn is_traced_by_us(tid: i32) -> bool {
    let tracer: Option<i32> = fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("TracerPid:")?.trim().parse().ok())
        });
    tracer == Some(nix::unistd::gettid().as_raw())
}

/// Queue the threads cloned during an attach (`AttachStop::threads_born`) to be taken
/// over after the ones already listed: `born` keeps them all, for `let_go_born`.
pub(super) fn add_born(to_attach: &mut Vec<i32>, born: &mut Vec<i32>, leader: i32, new: &[i32]) {
    for &tid in new {
        born.push(tid);
        if tid != leader && !to_attach.contains(&tid) {
            to_attach.push(tid);
        }
    }
}

/// Once every listed thread is attached: the threads of `pid` cloned since the list was
/// read, by a thread not attached yet then, are untraced and were never listed. They
/// would die of the first int3 they meet, and the process with them (#628). Listed now;
/// the list stops growing once every thread is attached and stopped.
pub(super) fn add_threads_cloned_since(to_attach: &mut Vec<i32>, pid: i32) {
    let fresh: Vec<i32> = read_task_threads(pid)
        .unwrap_or_default()
        .into_iter()
        .filter(|(tid, state)| {
            *tid != pid && !matches!(state.as_str(), "Z" | "X") && !to_attach.contains(tid)
        })
        .map(|(tid, _)| tid)
        .collect();
    to_attach.extend(fresh);
}

/// An attach that fails lets go of the threads born traced during it that it had not
/// taken over yet: each is detached at its start-up stop, which a SIGSTOP of ours makes
/// sure comes should `release_attached`'s SIGCONT have discarded it.
pub(super) fn let_go_born(tasks: &Tasks, born: &[i32]) {
    let left: Vec<i32> = born
        .iter()
        .copied()
        .filter(|t| !tasks.contains(*t))
        .collect();
    detach_when_stopped(&left, &[]);
    for tid in left {
        keep_stop_queued(tid);
    }
}

/// `tid`, refused by PTRACE_ATTACH, is gone or exiting, now or within a moment: a
/// thread that cannot be traced while it lives fails the attach instead.
pub(super) fn thread_ends_soon(tid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        if !matches!(task_state(tid), Some(s) if s != 'Z' && s != 'X') {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `tid`, queued to be detached at its next stop, gets a SIGSTOP again if the one that
/// was to make that stop was discarded (a SIGCONT). Only while it is still queued: an
/// untraced thread would group-stop its process.
pub(super) fn keep_stop_queued(tid: i32) {
    let list = DETACH_WHEN_STOPPED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if list.iter().any(|l| l.tid == tid) && !sigstop_pending(tid) {
        // SAFETY: tgkill takes plain integers.
        unsafe { libc::syscall(libc::SYS_tgkill, tgid_of(tid), tid, libc::SIGSTOP) };
    }
}

/// `pid` is owned by a session again: its leftover entry goes, or the poller would take
/// reports the session waits for. Returns that entry's software breakpoint addresses.
fn stop_detaching(pid: i32) -> Option<Arc<[u64]>> {
    let mut list = DETACH_WHEN_STOPPED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let soft_breakpoints = list
        .iter()
        .find(|l| l.tid == pid)
        .map(|l| Arc::clone(&l.soft_breakpoints));
    list.retain(|l| l.tid != pid);
    soft_breakpoints
}

/// Let go of the tasks an attach that fails has traced: each in its attach stop, with
/// the signals held for its first resume, and a traced leader that has exited once it
/// can be reaped. Generating SIGCONT discards a SIGSTOP of ours still queued.
pub(super) fn release_attached(tasks: &Tasks, leader_traced_exited: bool) {
    let tids = tasks.tids();
    if tids
        .iter()
        .any(|t| tasks.get(*t).is_some_and(|t| t.sigstop_pending))
    {
        let _ = signals::kill(Pid::from_raw(tasks.leader), Signal::SIGCONT);
    }
    for tid in tids {
        let deliver = tasks.get(tid).and_then(|t| t.deliver);
        let _ = signals::detach(Pid::from_raw(tid), deliver);
    }
    if leader_traced_exited {
        detach_when_stopped(&[tasks.leader], &[]);
    }
}

/// Queue `tids` for the leftover poller. `soft_breakpoints` are the addresses of the
/// software breakpoints their session planted (none for an attach that gave up): a
/// thread that hit one before its byte was restored is moved back onto it (#618).
pub(super) fn detach_when_stopped(tids: &[i32], soft_breakpoints: &[u64]) {
    if !tids.is_empty() {
        let soft_breakpoints: Arc<[u64]> = soft_breakpoints.into();
        let mut list = DETACH_WHEN_STOPPED
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        list.extend(tids.iter().map(|&tid| Leftover {
            tid,
            soft_breakpoints: Arc::clone(&soft_breakpoints),
        }));
    }
}

/// After a detach from `pid`: let go of every thread of it this thread still traces and
/// the leftover poller does not have yet, the ones the session never knew of (#656)
/// above all. Each is detached now if it is stopped, at its next stop otherwise.
pub(super) fn release_unannounced(pid: i32, soft_breakpoints: &[u64]) {
    for tid in traced_threads(pid) {
        if queued_to_detach(tid) {
            continue;
        }
        let mut born = Vec::new();
        if detach_if_stopped(tid, soft_breakpoints, &mut born) {
            detach_when_stopped(&[tid], soft_breakpoints);
        }
        detach_when_stopped(&born, soft_breakpoints);
    }
}

fn queued_to_detach(tid: i32) -> bool {
    DETACH_WHEN_STOPPED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|l| l.tid == tid)
}

/// Detach every thread queued by `detach_when_stopped` that has stopped since. Runs on
/// the tracer thread between jobs. A thread stopping for something else first (SIGCHLD
/// from the vfork child, a ptrace event) while our SIGSTOP is still pending is resumed
/// and kept: detached then, it would take that SIGSTOP as a real stop. Our SIGSTOP is
/// dropped; any other signal is delivered. Children it forked or cloned meanwhile start
/// traced and are detached too.
pub fn detach_stopped_leftovers() {
    let mut list = DETACH_WHEN_STOPPED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if list.is_empty() {
        return;
    }
    let mut born = Vec::new();
    list.retain(|l| {
        let mut children = Vec::new();
        let keep = detach_if_stopped(l.tid, &l.soft_breakpoints, &mut children);
        // A clone shares the memory, and a fork child has a copy of it: the same sites.
        born.extend(children.into_iter().map(|tid| Leftover {
            tid,
            soft_breakpoints: Arc::clone(&l.soft_breakpoints),
        }));
        keep
    });
    list.extend(born);
}

/// One pass of `detach_stopped_leftovers` over `tid`: `true` while it must stay queued.
/// Children it reported forking or cloning go to `born`. `soft_breakpoints` as for
/// `detach_when_stopped`.
pub(super) fn detach_if_stopped(tid: i32, soft_breakpoints: &[u64], born: &mut Vec<i32>) -> bool {
    let p = Pid::from_raw(tid);
    let status = match waitpid(p, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
        Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => return true,
        Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) | Err(_) => return false,
        Ok(status) => status,
    };
    // Its session's watchpoints and hardware breakpoints would trap it again, with no
    // tracer then: SIGTRAP's default action kills the process.
    disarm_debug_regs(p);
    let deliver = match status {
        WaitStatus::Stopped(_, Signal::SIGSTOP) => {
            let _ = signals::detach(p, None);
            return false;
        }
        WaitStatus::Stopped(_, Signal::SIGTRAP) => leftover_trap_signal(p, soft_breakpoints),
        WaitStatus::Stopped(_, sig) => Some(sig),
        WaitStatus::PtraceEvent(_, _, event) => {
            if matches!(
                event,
                libc::PTRACE_EVENT_CLONE | libc::PTRACE_EVENT_FORK | libc::PTRACE_EVENT_VFORK
            ) {
                if let Ok(child) = ptrace::getevent(p) {
                    born.push(child as i32);
                }
            }
            None
        }
        _ => None,
    };
    if sigstop_pending(tid) {
        return signals::cont(p, deliver).is_ok();
    }
    let _ = signals::detach(p, deliver);
    false
}

/// The signal the leftover poller detaches `tid` with from a SIGTRAP stop. A SIGTRAP a
/// process sent is the target's own and is delivered, as a session delivers it
/// (`report_task_stop`, #489). An `int3` trap (`SI_KERNEL`) one byte past one of the
/// session's software breakpoints (`soft_breakpoints`) hit it before its byte was
/// restored: RIP goes back onto the restored instruction and the trap is dropped. Any
/// other `int3` trap is the program's own (`CC`, or the two-byte `int $3`, `CD 03`,
/// #618) and delivered. So are a single-step trap (`TRAP_TRACE`, #614) and a
/// `TRAP_BRKPT` (a debug exception with no DR6 bit, the program's `int1`; also the
/// syscall report of a ptrace single-step): Petard never single-steps a thread it has
/// let go of or not taken yet, they are only resumed with `PTRACE_CONT`, so the step is
/// the program's own, with `EFLAGS.TF` set. Everything else is the debugger's and
/// dropped: a hardware breakpoint or watchpoint of the session (`TRAP_HWBKPT`), a
/// ptrace notification, and the legacy exec SIGTRAP of a task attached in the middle
/// of `execve` (`SI_USER` from the task itself).
///
/// Limitation (#625): a session breakpoint planted on the `03` byte of a program's
/// `int $3` (`CD 03`), mid-instruction, takes that instruction's trap for a hit, as
/// both leave RIP one byte past the breakpoint once the byte is restored, and moves
/// RIP onto the `03` byte. Telling them apart by the bytes around RIP would misread a
/// real hit on an instruction starting with `03` right after a `CD` byte instead.
///
/// When the siginfo or the registers cannot be read the trap is dropped: delivered with
/// no tracer left, a trap that was the session's would kill the process (SIGTRAP's
/// default action), while a dropped program `int3` only runs on past it, as when a
/// debugger swallows it. The thread is in a ptrace stop, so these reads fail only when
/// it is being killed.
pub(super) fn leftover_trap_signal(tid: Pid, soft_breakpoints: &[u64]) -> Option<Signal> {
    let si = ptrace::getsiginfo(tid).ok().map(SigInfo::from)?;
    if siginfo::is_sent_trap(Some(si)) {
        return (!is_legacy_exec_trap(tid)).then_some(Signal::SIGTRAP);
    }
    if matches!(si.code(), TRAP_TRACE | TRAP_BRKPT) {
        return Some(Signal::SIGTRAP);
    }
    if si.code() != libc::SI_KERNEL {
        return None;
    }
    if soft_breakpoints.is_empty() {
        return Some(Signal::SIGTRAP);
    }
    let mut regs = get_user_regs(tid).ok()?;
    let rip = regs.get("rip").and_then(Value::as_u64)?;
    let Some(site) = rip
        .checked_sub(1)
        .filter(|site| soft_breakpoints.contains(site))
    else {
        return Some(Signal::SIGTRAP);
    };
    regs["rip"] = serde_json::json!(site);
    if let Err(e) = set_user_regs(tid, &regs) {
        tracing::warn!(
            tid = tid.as_raw(),
            "leftover int3 hit: could not rewind: {e:#}"
        );
    }
    None
}

/// SIGSTOP queued for `tid` or its thread group (`SigPnd` / `ShdPnd` in /proc).
pub(super) fn sigstop_pending(tid: i32) -> bool {
    let (own, shared) = pending_in(tid, libc::SIGSTOP);
    own || shared
}

/// `signo` queued for `tid` itself (`SigPnd`) and for its thread group (`ShdPnd`).
pub(super) fn pending_in(tid: i32, signo: i32) -> (bool, bool) {
    let bit = 1u64 << (signo - 1);
    let (own, group) = pending_masks(tid);
    (own & bit != 0, group & bit != 0)
}

/// The signals queued for `tid` itself (`SigPnd`) and for its thread group (`ShdPnd`).
pub(super) fn pending_masks(tid: i32) -> (u64, u64) {
    let status = fs::read_to_string(format!("/proc/{tid}/status")).unwrap_or_default();
    let mask = |field: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(field))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .unwrap_or(0)
    };
    (mask("SigPnd:"), mask("ShdPnd:"))
}

/// The signals `tid` blocks (`SigBlk` in /proc; 0 when it cannot be read).
pub(super) fn blocked_mask(tid: i32) -> u64 {
    fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|l| l.strip_prefix("SigBlk:"))
                .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        })
        .unwrap_or(0)
}

/// SIGSTOP is in the queue `pending` and is the signal taken from it first by a thread
/// that blocks `blocked`: the kernel takes only unblocked signals (SIGSTOP cannot be
/// blocked), the synchronous ones (SIGSEGV, SIGBUS, SIGILL, SIGTRAP, SIGFPE, SIGSYS)
/// first, then the lowest number (#676).
pub(super) fn dequeues_sigstop_first(pending: u64, blocked: u64) -> bool {
    let bit = |sig: i32| 1u64 << (sig - 1);
    let stop = bit(libc::SIGSTOP);
    let takeable = pending & !blocked;
    pending & stop != 0 && takeable & ((stop - 1) | bit(libc::SIGSYS)) == 0
}

/// The leftover poller and an `int3` trap (#618): only one at a session's software
/// breakpoint is rewound and dropped; the program's own `int3` (`CC`) and `int $3`
/// (`CD 03`) are delivered with RIP left where the kernel put it.
/// Targets this process launched (its own children) while a session holds them (#842).
static LAUNCHED: Mutex<Vec<i32>> = Mutex::new(Vec::new());
/// Launched targets a `detach` let go of (#842). They are still this process's
/// children, so one that exits stays a zombie until it is waited for: the tracer thread
/// reaps it between jobs (`reap_detached_children`).
static DETACHED_CHILDREN: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// `pid` was just spawned by `launch`: a child of this process.
pub(super) fn note_launched(pid: i32) {
    let mut launched = LAUNCHED.lock().unwrap_or_else(|e| e.into_inner());
    if !launched.contains(&pid) {
        launched.push(pid);
    }
}

/// `pid` left its session (`state` as `forget_pid` has it). A launched target let go
/// alive by `detach` is kept to be reaped once it exits; any other end was waited for
/// already (or the pid was not ours).
pub(super) fn note_let_go(pid: i32, state: &str) {
    let launched = {
        let mut launched = LAUNCHED.lock().unwrap_or_else(|e| e.into_inner());
        let had = launched.contains(&pid);
        launched.retain(|&p| p != pid);
        had
    };
    if launched && state == "detached" {
        let mut detached = DETACHED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        if !detached.contains(&pid) {
            detached.push(pid);
        }
    }
}

/// Reap every detached launched target that has exited (#842), so none stays a zombie.
/// Runs on the tracer thread between jobs, so it never races a `waitpid` of the ptrace
/// loop. Only a zombie whose parent is this process is waited for, and only while no
/// thread of this process traces it and the leftover poller does not hold it: a pid
/// attached again is the session's to wait for, and `waitpid` would take its ptrace
/// stops. A pid that is no longer this process's child is dropped.
pub fn reap_detached_children() {
    let mut detached = DETACHED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    if detached.is_empty() {
        return;
    }
    let me = std::process::id() as i32;
    detached.retain(|&pid| {
        let Some((state, ppid)) = state_and_parent(pid) else {
            return false;
        };
        if ppid != me {
            return false;
        }
        if state != 'Z' || is_traced_by_us(pid) || queued_to_detach(pid) {
            return true;
        }
        let mut status = 0;
        // SAFETY: `status` is writable; `pid` is a zombie child of this process.
        match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
            0 => true,
            r if r == pid => {
                #[cfg(test)]
                note_reaped(pid, status);
                false
            }
            _ => Errno::last() != Errno::ECHILD,
        }
    });
}

/// The raw wait statuses `reap_detached_children` took, newest last, for the tests
/// that check how a detached target ended.
#[cfg(test)]
static REAPED: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn note_reaped(pid: i32, status: i32) {
    let mut reaped = REAPED.lock().unwrap_or_else(|e| e.into_inner());
    reaped.retain(|&(p, _)| p != pid);
    if reaped.len() >= 64 {
        reaped.remove(0);
    }
    reaped.push((pid, status));
}

/// The raw wait status of `pid` if `reap_detached_children` reaped it.
#[cfg(test)]
pub(crate) fn reaped_status(pid: i32) -> Option<i32> {
    REAPED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .find(|&&(p, _)| p == pid)
        .map(|&(_, s)| s)
}

/// `pid`'s state letter and parent pid, from `/proc/<pid>/stat`.
fn state_and_parent(pid: i32) -> Option<(char, i32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut rest = stat.rsplit_once(')')?.1.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((state, ppid))
}

#[cfg(test)]
mod leftover_trap_tests {
    use super::*;

    /// A child that traces itself and runs `int3` (`CC`) or `int $3` (`CD 03`).
    /// `soft_breakpoints` gets the address of that instruction and returns the
    /// session's software breakpoint addresses. Returns (the signal
    /// `leftover_trap_signal` chose, RIP before, RIP after, the instruction's address).
    fn run(
        two_byte: bool,
        soft_breakpoints: impl Fn(u64) -> Vec<u64>,
    ) -> (Option<Signal>, u64, u64, u64) {
        // SAFETY: the child only makes raw syscalls and runs the trap before _exit.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
                if two_byte {
                    std::arch::asm!(".byte 0xcd, 0x03", "nop", "nop", "nop");
                } else {
                    std::arch::asm!("int3", "nop", "nop", "nop");
                }
                libc::_exit(0);
            }
        }
        let p = Pid::from_raw(child);
        let st = waitpid(p, None).unwrap();
        assert!(
            matches!(st, WaitStatus::Stopped(_, Signal::SIGTRAP)),
            "{st:?}"
        );
        let si = ptrace::getsiginfo(p).unwrap();
        assert_eq!(si.si_code, libc::SI_KERNEL);
        let before = ptrace::getregs(p).unwrap().rip;
        let insn = before - if two_byte { 2 } else { 1 };
        let sig = leftover_trap_signal(p, &soft_breakpoints(insn));
        let after = ptrace::getregs(p).unwrap().rip;
        let _ = signals::kill(p, Signal::SIGKILL);
        let _ = waitpid(p, None);
        (sig, before, after, insn)
    }

    #[test]
    fn leftover_program_int3_forms_are_delivered() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // The two-byte form: RIP-1 is the `03` byte, never a site, even with a breakpoint
        // on the instruction itself. Main moved RIP onto the `03` byte and dropped the
        // trap.
        let none: fn(u64) -> Vec<u64> = |_| Vec::new();
        let elsewhere: fn(u64) -> Vec<u64> = |insn| vec![insn + 0x40];
        let at_insn: fn(u64) -> Vec<u64> = |insn| vec![insn];
        for bps in [none, elsewhere, at_insn] {
            let (sig, before, after, _) = run(true, bps);
            assert_eq!(sig, Some(Signal::SIGTRAP), "CD 03 swallowed");
            assert_eq!(after, before, "CD 03: RIP moved");
        }
        // A one-byte `int3` that is no session breakpoint.
        for bps in [none, elsewhere] {
            let (sig, before, after, _) = run(false, bps);
            assert_eq!(sig, Some(Signal::SIGTRAP), "CC swallowed");
            assert_eq!(after, before, "CC: RIP moved");
        }
    }

    #[test]
    fn leftover_breakpoint_hit_is_rewound_and_dropped() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // An `int3` at one of the session's software breakpoints (its byte was restored
        // after the hit): RIP goes back onto the site and the trap is not delivered.
        let (sig, before, after, insn) = run(false, |insn| vec![insn - 0x10, insn]);
        assert_eq!(sig, None, "a session breakpoint's trap was delivered");
        assert_eq!(after, insn, "RIP not rewound onto the site");
        assert_eq!(after, before - 1);
    }
}
