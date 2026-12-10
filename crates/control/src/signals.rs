// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Signal numbers, wait statuses and ptrace resumes that cover every Linux signal,
//! real-time ones (32..=64) included (#636).
//!
//! `nix`'s `Signal` is an enum of the standard signals only, and its `waitpid` decodes
//! a stop or death by a real-time signal into `EINVAL`, after the kernel has already
//! handed the status over: the stop was lost and `continue` failed with
//! `waitpid N: EINVAL`. The types here keep `nix`'s names and shapes (`Signal::SIGSEGV`,
//! `WaitStatus::Stopped(pid, sig)`) so the debugger code reads the same, and decode the
//! raw status themselves.

use nix::errno::Errno;
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

/// Highest signal number (`_NSIG - 1` on Linux).
const MAX_SIGNO: i32 = 64;

/// A Linux signal number, 1..=64: the standard signals and the real-time ones.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Signal(i32);

macro_rules! standard_signals {
    ($($name:ident = $no:expr),* $(,)?) => {
        #[allow(dead_code)]
        impl Signal {
            $(pub const $name: Signal = Signal($no);)*
        }
        /// The standard signals by number, with their names.
        const STANDARD: &[(i32, &str)] = &[$(($no, stringify!($name))),*];
    };
}

standard_signals! {
    SIGHUP = libc::SIGHUP,
    SIGINT = libc::SIGINT,
    SIGQUIT = libc::SIGQUIT,
    SIGILL = libc::SIGILL,
    SIGTRAP = libc::SIGTRAP,
    SIGABRT = libc::SIGABRT,
    SIGBUS = libc::SIGBUS,
    SIGFPE = libc::SIGFPE,
    SIGKILL = libc::SIGKILL,
    SIGUSR1 = libc::SIGUSR1,
    SIGSEGV = libc::SIGSEGV,
    SIGUSR2 = libc::SIGUSR2,
    SIGPIPE = libc::SIGPIPE,
    SIGALRM = libc::SIGALRM,
    SIGTERM = libc::SIGTERM,
    SIGSTKFLT = libc::SIGSTKFLT,
    SIGCHLD = libc::SIGCHLD,
    SIGCONT = libc::SIGCONT,
    SIGSTOP = libc::SIGSTOP,
    SIGTSTP = libc::SIGTSTP,
    SIGTTIN = libc::SIGTTIN,
    SIGTTOU = libc::SIGTTOU,
    SIGURG = libc::SIGURG,
    SIGXCPU = libc::SIGXCPU,
    SIGXFSZ = libc::SIGXFSZ,
    SIGVTALRM = libc::SIGVTALRM,
    SIGPROF = libc::SIGPROF,
    SIGWINCH = libc::SIGWINCH,
    SIGIO = libc::SIGIO,
    SIGPWR = libc::SIGPWR,
    SIGSYS = libc::SIGSYS,
}

/// `SIGRTMIN` as the C library reports it (34 with glibc, which keeps 32 and 33 for
/// itself: thread cancellation and `setxid`). Real-time names count from it.
pub fn rtmin() -> i32 {
    libc::SIGRTMIN()
}

/// `SIGRTMAX` (64).
pub fn rtmax() -> i32 {
    libc::SIGRTMAX()
}

/// Name of signal `signo` (valid): `SIGSEGV`, `SIGRTMIN`, `SIGRTMIN+3`, `SIGRTMAX`, and
/// `SIG32` / `SIG33` for the real-time signals below the C library's `SIGRTMIN`.
fn name_of(signo: i32) -> String {
    if let Some((_, name)) = STANDARD.iter().find(|(no, _)| *no == signo) {
        return (*name).to_string();
    }
    let (min, max) = (rtmin(), rtmax());
    if signo == max {
        "SIGRTMAX".to_string()
    } else if signo == min {
        "SIGRTMIN".to_string()
    } else if signo > min && signo < max {
        format!("SIGRTMIN+{}", signo - min)
    } else {
        format!("SIG{signo}")
    }
}

impl Signal {
    pub fn as_i32(self) -> i32 {
        self.0
    }

    /// Bit of this signal in a 64-bit `sigset_t` (`SigBlk`, `PTRACE_SETSIGMASK`).
    pub fn mask_bit(self) -> u64 {
        1u64 << (self.0 - 1)
    }

    /// A real-time signal (32..=64), queued once per send with its value.
    pub fn is_realtime(self) -> bool {
        self.0 >= 32
    }

    /// The signal's name (`"SIGUSR1"`, `"SIGRTMIN+2"`).
    pub fn as_str(self) -> &'static str {
        static NAMES: OnceLock<Vec<String>> = OnceLock::new();
        let names = NAMES.get_or_init(|| (0..=MAX_SIGNO).map(name_of).collect());
        names[self.0 as usize].as_str()
    }

    /// Every signal in number order: the standard ones, then the real-time ones.
    pub fn iterator() -> impl Iterator<Item = Signal> {
        (1..=MAX_SIGNO).filter_map(|n| Signal::try_from(n).ok())
    }
}

impl TryFrom<i32> for Signal {
    type Error = Errno;

    fn try_from(signo: i32) -> Result<Self, Errno> {
        let standard = STANDARD.iter().any(|(no, _)| *no == signo);
        if standard || (32..=MAX_SIGNO).contains(&signo) {
            Ok(Signal(signo))
        } else {
            Err(Errno::EINVAL)
        }
    }
}

impl fmt::Debug for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `"SIGUSR1"`, and for real-time signals `"SIGRTMIN"`, `"SIGRTMIN+n"`, `"SIGRTMAX"`,
/// `"SIGRTMAX-n"` (relative to the C library's range) and `"SIG<n>"` for any number
/// 32..=64. Upper case with the `SIG` prefix, as `nix` parses.
impl FromStr for Signal {
    type Err = Errno;

    fn from_str(s: &str) -> Result<Self, Errno> {
        if let Some((no, _)) = STANDARD.iter().find(|(_, name)| *name == s) {
            return Ok(Signal(*no));
        }
        let (min, max) = (rtmin(), rtmax());
        // A plain decimal number: no sign of its own (`str::parse` takes `+1`), not empty.
        let number = |digits: &str| -> Result<i32, Errno> {
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Errno::EINVAL);
            }
            digits.parse::<i32>().map_err(|_| Errno::EINVAL)
        };
        // `SIGRTMIN`, `SIGRTMIN+n`; `SIGRTMAX`, `SIGRTMAX-n` (#642: not `SIGRTMIN1`,
        // `SIGRTMIN+`, `SIGRTMAX-+1`).
        let signo = if let Some(rest) = s.strip_prefix("SIGRTMIN") {
            match rest {
                "" => min,
                _ => min
                    .checked_add(number(rest.strip_prefix('+').ok_or(Errno::EINVAL)?)?)
                    .ok_or(Errno::EINVAL)?,
            }
        } else if let Some(rest) = s.strip_prefix("SIGRTMAX") {
            match rest {
                "" => max,
                _ => max - number(rest.strip_prefix('-').ok_or(Errno::EINVAL)?)?,
            }
        } else if let Some(n) = s.strip_prefix("SIG").and_then(|n| number(n).ok()) {
            if !(32..=MAX_SIGNO).contains(&n) {
                return Err(Errno::EINVAL);
            }
            n
        } else {
            return Err(Errno::EINVAL);
        };
        if s.starts_with("SIGRT") && !(min..=max).contains(&signo) {
            return Err(Errno::EINVAL);
        }
        Signal::try_from(signo)
    }
}

/// `nix::sys::wait::WaitStatus` with this module's `Signal`: a stop or death by a
/// real-time signal decodes too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitStatus {
    Exited(Pid, i32),
    Signaled(Pid, Signal, bool),
    Stopped(Pid, Signal),
    PtraceEvent(Pid, Signal, libc::c_int),
    PtraceSyscall(Pid),
    Continued(Pid),
    StillAlive,
}

impl WaitStatus {
    /// Decode a raw `waitpid` status of `pid`, as `nix` does for the standard signals
    /// (`PTRACE_O_TRACESYSGOOD` syscall stops, `PTRACE_EVENT_*` stops).
    pub fn from_raw(pid: Pid, status: i32) -> Result<WaitStatus, Errno> {
        let sig = |n: i32| Signal::try_from(n);
        Ok(if libc::WIFEXITED(status) {
            WaitStatus::Exited(pid, libc::WEXITSTATUS(status))
        } else if libc::WIFSIGNALED(status) {
            WaitStatus::Signaled(pid, sig(libc::WTERMSIG(status))?, libc::WCOREDUMP(status))
        } else if libc::WIFSTOPPED(status) {
            let stop = libc::WSTOPSIG(status);
            let event = status >> 16;
            if stop == libc::SIGTRAP | 0x80 {
                WaitStatus::PtraceSyscall(pid)
            } else if event != 0 {
                WaitStatus::PtraceEvent(pid, sig(stop)?, event)
            } else {
                WaitStatus::Stopped(pid, sig(stop)?)
            }
        } else if libc::WIFCONTINUED(status) {
            WaitStatus::Continued(pid)
        } else {
            return Err(Errno::EINVAL);
        })
    }

    #[allow(dead_code)]
    pub fn pid(&self) -> Option<Pid> {
        match *self {
            WaitStatus::Exited(p, _)
            | WaitStatus::Signaled(p, _, _)
            | WaitStatus::Stopped(p, _)
            | WaitStatus::PtraceEvent(p, _, _)
            | WaitStatus::PtraceSyscall(p)
            | WaitStatus::Continued(p) => Some(p),
            WaitStatus::StillAlive => None,
        }
    }
}

/// `waitpid(2)` on `pid`, decoding every signal number (`WaitStatus::from_raw`).
pub fn waitpid(pid: Pid, options: Option<WaitPidFlag>) -> Result<WaitStatus, Errno> {
    let mut status: libc::c_int = 0;
    let flags = options.map_or(0, |o| o.bits());
    // SAFETY: `status` is a valid out pointer for the call.
    let res = unsafe { libc::waitpid(pid.as_raw(), &mut status, flags) };
    match Errno::result(res)? {
        0 => Ok(WaitStatus::StillAlive),
        res => WaitStatus::from_raw(Pid::from_raw(res), status),
    }
}

/// Tests only: when non-zero, the pc at which the next `PTRACE_CONT` or `PTRACE_SYSCALL`
/// of a thread meets a SIGTRAP sent as a POSIX timer sends it (`SI_TIMER`), queued to the
/// thread just before the resume, after the debugger read SIGTRAP's state for it (#742).
/// Whether a 200 us SIGTRAP storm stops a thread at a loop head right past a
/// breakpoint's entry push (#674) depends on the timer firing with the thread on that
/// very instruction; on a fast runner none may in a whole test. Keyed on the resumed
/// pc, so whichever path resumes the thread there (a `continue`, a quiet pass-through)
/// meets it, before its first instruction: a sent SIGTRAP one past the site that the
/// resume did not see coming. Reset to 0 once queued.
#[cfg(test)]
pub(crate) static SIGTRAP_AT_RESUME_PC_FOR_TEST: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Tests only: the thread group whose threads `SIGTRAP_AT_RESUME_PC_FOR_TEST` applies to
/// (the target's pid); any other process's resumes are left alone.
#[cfg(test)]
pub(crate) static SIGTRAP_AT_RESUME_TGID_FOR_TEST: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(0);

/// Tests only: what each resume did while `SIGTRAP_AT_RESUME_PC_FOR_TEST` was armed: its
/// request, thread, pc, injected signal and SIGTRAP's pending state (#742).
#[cfg(test)]
pub(crate) static RESUME_LOG_FOR_TEST: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());

/// Tests only: append `line()` to `RESUME_LOG_FOR_TEST` while
/// `SIGTRAP_AT_RESUME_PC_FOR_TEST` is armed.
#[cfg(test)]
pub(crate) fn log_resume_for_test(line: impl FnOnce() -> String) {
    if SIGTRAP_AT_RESUME_PC_FOR_TEST.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        if let Ok(mut log) = RESUME_LOG_FOR_TEST.lock() {
            log.push(line());
        }
    }
}

/// Tests only: before a `PTRACE_CONT` / `PTRACE_SYSCALL` (`request`) of `pid` injecting
/// `sig`, see `SIGTRAP_AT_RESUME_PC_FOR_TEST` (only for a thread of
/// `SIGTRAP_AT_RESUME_TGID_FOR_TEST`).
#[cfg(test)]
fn sigtrap_at_resume_pc_for_test(request: libc::c_uint, pid: Pid, sig: Option<Signal>) {
    use std::sync::atomic::Ordering::SeqCst;
    let want = SIGTRAP_AT_RESUME_PC_FOR_TEST.load(SeqCst);
    if want == 0 || (request != libc::PTRACE_CONT && request != libc::PTRACE_SYSCALL) {
        return;
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let tgid: i32 = field("Tgid:").parse().unwrap_or(pid.as_raw());
    if tgid != SIGTRAP_AT_RESUME_TGID_FOR_TEST.load(SeqCst) {
        return;
    }
    let bit = 1u64 << (libc::SIGTRAP - 1);
    let pending = |name: &str| u64::from_str_radix(&field(name), 16).unwrap_or(0) & bit != 0;
    let (own, shared) = (pending("SigPnd:"), pending("ShdPnd:"));
    let pc = nix::sys::ptrace::getregs(pid).map(|r| r.rip).ok();
    let name = if request == libc::PTRACE_CONT {
        "CONT"
    } else {
        "SYSCALL"
    };
    let mut line = format!(
        "{name} {pid} at {pc:x?} sig {sig:?}, SIGTRAP pending {own}/{shared}",
        sig = sig.map(Signal::as_i32)
    );
    if pc == Some(want) && !own && !shared {
        // SAFETY: an all-zero siginfo_t is valid; only its number and code are set.
        let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
        si.si_signo = libc::SIGTRAP;
        si.si_code = libc::SI_TIMER;
        // SAFETY: plain integers and a valid siginfo_t that outlives the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_rt_tgsigqueueinfo,
                tgid,
                pid.as_raw(),
                libc::SIGTRAP,
                &si as *const libc::siginfo_t,
            )
        };
        line.push_str(&format!(": queued a SIGTRAP (rc {rc})"));
        if rc == 0 {
            SIGTRAP_AT_RESUME_PC_FOR_TEST.store(0, SeqCst);
        }
    }
    if let Ok(mut log) = RESUME_LOG_FOR_TEST.lock() {
        log.push(line);
    }
}

/// A signal a resume handed to a thread (#436), and where the thread was then: a
/// handler's signal frame keeps those registers in its `uc_mcontext`, so `backtrace` names
/// the signal of a frame from this record, not from guesses. The tracer sees every
/// delivery (each one is a signal-delivery-stop it resumes from).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivery {
    pub rsp: u64,
    pub rip: u64,
    pub signo: i32,
}

/// Deliveries kept per thread, the latest last.
const DELIVERIES_KEPT: usize = 64;

static DELIVERIES: std::sync::Mutex<
    std::collections::BTreeMap<i32, std::collections::VecDeque<Delivery>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn note_delivery(pid: Pid, sig: Signal) {
    let mut regs = std::mem::MaybeUninit::<libc::user_regs_struct>::zeroed();
    // SAFETY: PTRACE_GETREGS writes one `user_regs_struct` into `regs`.
    let rc = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGS,
            pid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            regs.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return;
    }
    // SAFETY: the call succeeded, so the struct is written.
    let regs = unsafe { regs.assume_init() };
    let mut all = DELIVERIES.lock().unwrap_or_else(|e| e.into_inner());
    let kept = all.entry(pid.as_raw()).or_default();
    if kept.len() >= DELIVERIES_KEPT {
        kept.pop_front();
    }
    kept.push_back(Delivery {
        rsp: regs.rsp,
        rip: regs.rip,
        signo: sig.as_i32(),
    });
}

/// The signals resumes handed to thread `tid` since it became a task, the latest last.
pub fn deliveries(tid: i32) -> Vec<Delivery> {
    DELIVERIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&tid)
        .map(|d| d.iter().copied().collect())
        .unwrap_or_default()
}

/// Thread `tid` is a new task (launched, attached or born): records of an earlier
/// thread with its number are not its.
pub fn forget_deliveries(tid: i32) {
    DELIVERIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&tid);
}

fn resume(request: libc::c_uint, pid: Pid, sig: Option<Signal>) -> Result<(), Errno> {
    #[cfg(test)]
    sigtrap_at_resume_pc_for_test(request, pid, sig);
    if let Some(sig) = sig.filter(|_| request != libc::PTRACE_DETACH) {
        note_delivery(pid, sig);
    }
    let data = sig.map_or(0, Signal::as_i32) as libc::c_long;
    // SAFETY: a ptrace resume request takes plain integers.
    let res = unsafe {
        libc::ptrace(
            request,
            pid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            data as *mut libc::c_void,
        )
    };
    Errno::result(res).map(drop)
}

/// `PTRACE_CONT`, injecting `sig` (any signal number).
pub fn cont(pid: Pid, sig: Option<Signal>) -> Result<(), Errno> {
    resume(libc::PTRACE_CONT, pid, sig)
}

/// `PTRACE_SINGLESTEP`, injecting `sig`.
pub fn step(pid: Pid, sig: Option<Signal>) -> Result<(), Errno> {
    resume(libc::PTRACE_SINGLESTEP, pid, sig)
}

/// `PTRACE_SYSCALL`, injecting `sig`.
pub fn syscall(pid: Pid, sig: Option<Signal>) -> Result<(), Errno> {
    resume(libc::PTRACE_SYSCALL, pid, sig)
}

/// `PTRACE_DETACH`, injecting `sig`.
pub fn detach(pid: Pid, sig: Option<Signal>) -> Result<(), Errno> {
    resume(libc::PTRACE_DETACH, pid, sig)
}

/// `kill(2)`.
pub fn kill(pid: Pid, sig: Signal) -> Result<(), Errno> {
    // SAFETY: plain integers.
    Errno::result(unsafe { libc::kill(pid.as_raw(), sig.as_i32()) }).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_for_every_signal() {
        let all: Vec<Signal> = Signal::iterator().collect();
        assert_eq!(all.len(), 64, "{all:?}");
        for sig in all {
            let name = sig.as_str();
            assert_eq!(name.parse::<Signal>(), Ok(sig), "{name}");
            assert_eq!(format!("{sig:?}"), name);
        }
        assert_eq!(Signal::SIGSEGV.as_str(), "SIGSEGV");
        let min = rtmin();
        assert_eq!(Signal::try_from(min).unwrap().as_str(), "SIGRTMIN");
        assert_eq!(Signal::try_from(min + 2).unwrap().as_str(), "SIGRTMIN+2");
        assert_eq!(Signal::try_from(64).unwrap().as_str(), "SIGRTMAX");
        assert_eq!("SIGRTMAX-1".parse::<Signal>().unwrap().as_i32(), 63);
        assert_eq!("SIG40".parse::<Signal>().unwrap().as_i32(), 40);
        assert_eq!("SIG32".parse::<Signal>().unwrap().as_i32(), 32);
        assert!("SIGRTMIN+40".parse::<Signal>().is_err());
        assert!("SIGRTMIN-1".parse::<Signal>().is_err());
        assert_eq!("SIGRTMIN+0".parse::<Signal>().unwrap().as_i32(), min);
        assert_eq!("SIGRTMAX-0".parse::<Signal>().unwrap().as_i32(), 64);
    }

    // #642: only `SIGRTMIN+n` and `SIGRTMAX-n` with a plain decimal `n`, and `SIG<n>`.
    #[test]
    fn malformed_real_time_names_are_refused() {
        for bad in [
            "SIGRTMIN1",
            "SIGRTMIN+",
            "SIGRTMIN++1",
            "SIGRTMIN+-1",
            "SIGRTMIN+ 1",
            "SIGRTMIN+1x",
            "SIGRTMIN-+1",
            "SIGRTMAX1",
            "SIGRTMAX-",
            "SIGRTMAX-+1",
            "SIGRTMAX--1",
            "SIGRTMAX+1",
            "SIGRTMAX+0",
            "SIGRTMAX-1x",
            "SIG+40",
            "SIG-40",
            "SIG 40",
            "SIG",
            "SIGRTMIN+99999999999",
            "SIGRTMIN+2147483647",
            "SIGRTMIN+2147483630",
            "SIGRTMAX-2147483647",
        ] {
            assert!(bad.parse::<Signal>().is_err(), "{bad}");
        }
        assert_eq!(
            "SIGRTMIN+1".parse::<Signal>().unwrap().as_i32(),
            rtmin() + 1
        );
        assert_eq!("SIGRTMAX-2".parse::<Signal>().unwrap().as_i32(), 62);
        assert_eq!("SIG040".parse::<Signal>().unwrap().as_i32(), 40);
        assert!("SIG65".parse::<Signal>().is_err());
        assert!("SIG0".parse::<Signal>().is_err());
        assert!(Signal::try_from(0).is_err());
        assert!(Signal::try_from(65).is_err());
    }

    #[test]
    fn raw_statuses_decode_real_time_signals() {
        let p = Pid::from_raw(7);
        let stopped = |sig: i32| (sig << 8) | 0x7f;
        let rt = rtmin() + 1;
        assert_eq!(
            WaitStatus::from_raw(p, stopped(rt)),
            Ok(WaitStatus::Stopped(p, Signal::try_from(rt).unwrap()))
        );
        assert_eq!(
            WaitStatus::from_raw(p, stopped(libc::SIGTRAP | 0x80)),
            Ok(WaitStatus::PtraceSyscall(p))
        );
        assert_eq!(
            WaitStatus::from_raw(p, stopped(libc::SIGTRAP) | (libc::PTRACE_EVENT_EXIT << 16)),
            Ok(WaitStatus::PtraceEvent(
                p,
                Signal::SIGTRAP,
                libc::PTRACE_EVENT_EXIT
            ))
        );
        assert_eq!(
            WaitStatus::from_raw(p, 40),
            Ok(WaitStatus::Signaled(
                p,
                Signal::try_from(40).unwrap(),
                false
            ))
        );
        assert_eq!(
            WaitStatus::from_raw(p, 3 << 8),
            Ok(WaitStatus::Exited(p, 3))
        );
    }
}
