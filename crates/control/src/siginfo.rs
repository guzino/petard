// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The `siginfo_t` of a signal stop (`stop_reason.siginfo`) and the `signal` argument
//! of `continue` / `step`, which delivers, suppresses or replaces the pending signal.

use crate::signals::Signal;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::fmt;

/// x86_64 `siginfo_t` layout: `si_signo`, `si_errno`, `si_code`, padding, then the
/// union. Its members used here: `si_addr` (faults), `si_pid` + `si_uid` (sent
/// signals), `si_timerid` (POSIX timers).
const ERRNO: usize = 4;
const CODE: usize = 8;
const UNION: usize = 16;
const SIZE: usize = std::mem::size_of::<libc::siginfo_t>();

/// Raw `siginfo_t` bytes of a stop, kept on the task so a replacement can be built from
/// it. Bytes rather than `libc::siginfo_t`, whose pointer member is not `Send`.
#[derive(Clone, Copy)]
pub struct SigInfo([u8; SIZE]);

impl fmt::Debug for SigInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigInfo")
            .field("signo", &self.signo())
            .field("code", &self.code())
            .finish()
    }
}

impl From<libc::siginfo_t> for SigInfo {
    fn from(raw: libc::siginfo_t) -> Self {
        let mut bytes = [0u8; SIZE];
        // SAFETY: siginfo_t is plain old data of exactly SIZE bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw as *const libc::siginfo_t).cast::<u8>(),
                bytes.as_mut_ptr(),
                SIZE,
            )
        };
        Self(bytes)
    }
}

impl SigInfo {
    /// `signo` sent by `kill` from `pid`/`uid` (`si_code = SI_USER`), the form a
    /// replacement signal is delivered in.
    pub fn sent_by(signo: i32, pid: i32, uid: u32) -> Self {
        let mut si = Self([0u8; SIZE]);
        si.write_i32(0, signo);
        si.write_i32(CODE, libc::SI_USER);
        si.write_i32(UNION, pid);
        si.write_i32(UNION + 4, uid as i32);
        si
    }

    /// `signo` queued by `sigqueue` from `pid`/`uid` with `value` (`si_code = SI_QUEUE`),
    /// the form `send_signal {value}` sends with `rt_tgsigqueueinfo`.
    pub fn queued(signo: i32, pid: i32, uid: u32, value: u64) -> Self {
        let mut si = Self::sent_by(signo, pid, uid);
        si.write_i32(CODE, libc::SI_QUEUE);
        si.0[UNION + 8..UNION + 16].copy_from_slice(&value.to_ne_bytes());
        si
    }

    pub fn raw(&self) -> libc::siginfo_t {
        // SAFETY: SIZE bytes of a siginfo_t; any bit pattern is a valid siginfo_t.
        unsafe { std::ptr::read_unaligned(self.0.as_ptr().cast::<libc::siginfo_t>()) }
    }

    pub fn signo(&self) -> i32 {
        self.read_i32(0)
    }

    pub fn code(&self) -> i32 {
        self.read_i32(CODE)
    }

    fn read_i32(&self, off: usize) -> i32 {
        i32::from_ne_bytes(self.0[off..off + 4].try_into().unwrap())
    }

    fn read_u64(&self, off: usize) -> u64 {
        u64::from_ne_bytes(self.0[off..off + 8].try_into().unwrap())
    }

    fn write_i32(&mut self, off: usize, v: i32) {
        self.0[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    }

    /// Sent by a process (`kill`, `tgkill`, `sigqueue`, message queue) or a ptrace
    /// notification: the union holds the sender's pid and uid.
    fn has_sender(&self) -> bool {
        matches!(
            self.code(),
            libc::SI_USER | libc::SI_QUEUE | libc::SI_TKILL | libc::SI_MESGQ
        ) || is_ptrace_notify(self.signo(), self.code())
    }

    /// `si_addr`: the faulting address of a fault, or the pc of a hardware trap.
    /// Not for `SI_KERNEL` (a #GP from a non-canonical pointer, an `int3`), where the
    /// kernel leaves it 0, and not for a ptrace notification, whose union holds a pid.
    pub fn addr(&self) -> Option<u64> {
        let code = self.code();
        let has_addr = match self.signo() {
            libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGFPE => {
                code > 0 && code != libc::SI_KERNEL
            }
            // TRAP_BRKPT, TRAP_TRACE, TRAP_BRANCH, TRAP_HWBKPT.
            libc::SIGTRAP => (1..=4).contains(&code),
            _ => false,
        };
        has_addr.then(|| self.read_u64(UNION))
    }

    pub fn sender(&self) -> Option<(i32, u32)> {
        self.has_sender()
            .then(|| (self.read_i32(UNION), self.read_i32(UNION + 4) as u32))
    }

    fn timer_id(&self) -> Option<i32> {
        (self.code() == libc::SI_TIMER).then(|| self.read_i32(UNION))
    }

    /// `si_value` of `sigqueue` and POSIX timers (after pid/uid or timer id/overrun).
    fn value(&self) -> Option<u64> {
        matches!(self.code(), libc::SI_QUEUE | libc::SI_TIMER).then(|| self.read_u64(UNION + 8))
    }

    /// `{signo, name, code, code_name, addr?, addr_hex?, sender_pid?, sender_uid?,
    /// timer_id?, value?, errno?}`.
    pub fn to_json(self) -> Value {
        let mut out = json!({
            "signo": self.signo(),
            "name": signal_name(self.signo()),
            "code": self.code(),
            "code_name": code_name(self.signo(), self.code()),
        });
        if let Some(addr) = self.addr() {
            out["addr"] = json!(addr);
            out["addr_hex"] = json!(format!("0x{addr:x}"));
        }
        if let Some((pid, uid)) = self.sender() {
            out["sender_pid"] = json!(pid);
            out["sender_uid"] = json!(uid);
        }
        if let Some(id) = self.timer_id() {
            out["timer_id"] = json!(id);
        }
        if let Some(v) = self.value() {
            out["value"] = json!(v);
        }
        let errno = self.read_i32(ERRNO);
        if errno != 0 {
            out["errno"] = json!(errno);
        }
        out
    }
}

pub fn signal_name(signo: i32) -> String {
    Signal::try_from(signo)
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|_| format!("SIG{signo}"))
}

/// A SIGTRAP the kernel raised for the tracer (`ptrace_notify`: a signal handler
/// entered while single-stepping, a ptrace event): `si_code` is the stop's exit code
/// (`SIGTRAP`, `SIGTRAP | 0x80`, `SIGTRAP | event << 8`) and the union holds the
/// tracee's pid and uid, not an address.
fn is_ptrace_notify(signo: i32, code: i32) -> bool {
    signo == libc::SIGTRAP && code > 0 && code & 0x7f == libc::SIGTRAP
}

/// Symbolic `si_code`: the sender kinds shared by every signal, else the signal's own
/// codes (`<asm-generic/siginfo.h>`). `PTRACE_NOTIFY` (not a kernel constant) names
/// a ptrace notification SIGTRAP. `None` for a code Linux does not define.
pub fn code_name(signo: i32, code: i32) -> Option<&'static str> {
    if is_ptrace_notify(signo, code) {
        return Some("PTRACE_NOTIFY");
    }
    let generic = match code {
        libc::SI_USER => Some("SI_USER"),
        libc::SI_KERNEL => Some("SI_KERNEL"),
        libc::SI_QUEUE => Some("SI_QUEUE"),
        libc::SI_TIMER => Some("SI_TIMER"),
        libc::SI_MESGQ => Some("SI_MESGQ"),
        libc::SI_ASYNCIO => Some("SI_ASYNCIO"),
        libc::SI_SIGIO => Some("SI_SIGIO"),
        libc::SI_TKILL => Some("SI_TKILL"),
        -7 => Some("SI_DETHREAD"),
        -60 => Some("SI_ASYNCNL"),
        _ => None,
    };
    if generic.is_some() || code <= 0 {
        return generic;
    }
    let names: &[&str] = match signo {
        libc::SIGILL => &[
            "ILL_ILLOPC",
            "ILL_ILLOPN",
            "ILL_ILLADR",
            "ILL_ILLTRP",
            "ILL_PRVOPC",
            "ILL_PRVREG",
            "ILL_COPROC",
            "ILL_BADSTK",
            "ILL_BADIADDR",
        ],
        libc::SIGFPE => &[
            "FPE_INTDIV",
            "FPE_INTOVF",
            "FPE_FLTDIV",
            "FPE_FLTOVF",
            "FPE_FLTUND",
            "FPE_FLTRES",
            "FPE_FLTINV",
            "FPE_FLTSUB",
            "",
            "",
            "",
            "",
            "",
            "FPE_FLTUNK",
            "FPE_CONDTRAP",
        ],
        libc::SIGSEGV => &[
            "SEGV_MAPERR",
            "SEGV_ACCERR",
            "SEGV_BNDERR",
            "SEGV_PKUERR",
            "SEGV_ACCADI",
            "SEGV_ADIDERR",
            "SEGV_ADIPERR",
            "SEGV_MTEAERR",
            "SEGV_MTESERR",
            "SEGV_CPERR",
        ],
        libc::SIGBUS => &[
            "BUS_ADRALN",
            "BUS_ADRERR",
            "BUS_OBJERR",
            "BUS_MCEERR_AR",
            "BUS_MCEERR_AO",
        ],
        libc::SIGTRAP => &[
            "TRAP_BRKPT",
            "TRAP_TRACE",
            "TRAP_BRANCH",
            "TRAP_HWBKPT",
            // 5 would be TRAP_UNK, which x86 never raises: it is a ptrace notification.
            "",
            "TRAP_PERF",
        ],
        libc::SIGCHLD => &[
            "CLD_EXITED",
            "CLD_KILLED",
            "CLD_DUMPED",
            "CLD_TRAPPED",
            "CLD_STOPPED",
            "CLD_CONTINUED",
        ],
        libc::SIGIO => &[
            "POLL_IN", "POLL_OUT", "POLL_MSG", "POLL_ERR", "POLL_PRI", "POLL_HUP",
        ],
        libc::SIGSYS => &["SYS_SECCOMP", "SYS_USER_DISPATCH"],
        _ => &[],
    };
    names
        .get(code as usize - 1)
        .copied()
        .filter(|n| !n.is_empty())
}

/// Fatal by default and raised for the program's own fault or abort: dropping or
/// replacing one is recorded as evidence on the IR process node.
pub fn is_fatal_fault(signo: i32) -> bool {
    matches!(
        signo,
        libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGFPE | libc::SIGABRT
    )
}

/// A SIGTRAP a process sent (`raise`, `kill`, `tgkill`, `sigqueue`, a POSIX timer:
/// `is_sent`), the target's own signal (#489). Every other SIGTRAP is the debugger's:
/// an `int3` (`SI_KERNEL`), a hardware breakpoint or watchpoint, a single-step, a ptrace
/// notification. Without a siginfo it is not a sent one.
pub fn is_sent_trap(si: Option<SigInfo>) -> bool {
    si.is_some_and(|si| si.signo() == libc::SIGTRAP) && is_sent(si)
}

/// A signal from userspace, not one the kernel raised for an instruction: any
/// `si_code <= 0`, the kernel's own `SI_FROMUSER` test. That is `kill` (`SI_USER`),
/// `sigqueue` (`SI_QUEUE`), `tgkill` (`SI_TKILL`), a POSIX timer (`SI_TIMER`), a
/// message queue (`SI_MESGQ`), async I/O (`SI_ASYNCIO`, `SI_SIGIO`, `SI_ASYNCNL`). A
/// sent SIGSEGV or SIGBUS is not the fault of the instruction at RIP (#636, #642).
pub fn is_sent(si: Option<SigInfo>) -> bool {
    si.is_some_and(|si| si.code() <= 0)
}

/// A signal by name, with or without the `SIG` prefix, in any case (`"SIGUSR1"`,
/// `"usr1"`). Real-time signals go by `"SIGRTMIN+n"`, `"SIGRTMAX-n"` or `"SIG<n>"`
/// (32..=64).
pub fn parse_signal_name(s: &str) -> Result<Signal> {
    let upper = s.trim().to_ascii_uppercase();
    let name = if upper.starts_with("SIG") {
        upper
    } else {
        format!("SIG{upper}")
    };
    name.parse()
        .map_err(|_| anyhow!("unknown signal name {s:?} (SIGUSR1, SIGALRM, ...)"))
}

/// What `continue` / `step` / `detach` do with the current thread's pending signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignalAction {
    /// No `signal` given: the target's `signal_policy` decides (delivered unless the
    /// signal is `pass: false` there).
    #[default]
    Policy,
    /// `"deliver"`: delivered, also when the policy says `pass: false`.
    Deliver,
    Suppress,
    Replace(Signal),
}

impl SignalAction {
    /// `"deliver"`, `"suppress"`, or a signal name (`"SIGTERM"`, `"TERM"`); absent is
    /// `Policy`.
    pub fn parse(v: Option<&Value>) -> Result<Self> {
        let s = match v {
            None | Some(Value::Null) => return Ok(Self::Policy),
            Some(Value::String(s)) => s.trim(),
            Some(other) => {
                bail!("signal must be \"deliver\", \"suppress\" or a signal name, got {other}")
            }
        };
        match s.to_ascii_lowercase().as_str() {
            "deliver" => return Ok(Self::Deliver),
            "suppress" => return Ok(Self::Suppress),
            _ => {}
        }
        let upper = s.to_ascii_uppercase();
        let name = if upper.starts_with("SIG") {
            upper
        } else {
            format!("SIG{upper}")
        };
        let sig: Signal = name.parse().map_err(|_| {
            anyhow!("signal must be \"deliver\", \"suppress\" or a signal name, got {s:?}")
        })?;
        if matches!(sig, Signal::SIGTRAP | Signal::SIGSTOP) {
            bail!("{name} is the debugger's own signal and cannot be delivered as a replacement");
        }
        Ok(Self::Replace(sig))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_named_per_signal_and_generic_codes_win() {
        assert_eq!(code_name(libc::SIGSEGV, 1), Some("SEGV_MAPERR"));
        assert_eq!(code_name(libc::SIGSEGV, 2), Some("SEGV_ACCERR"));
        assert_eq!(code_name(libc::SIGBUS, 1), Some("BUS_ADRALN"));
        assert_eq!(code_name(libc::SIGFPE, 14), Some("FPE_FLTUNK"));
        assert_eq!(code_name(libc::SIGFPE, 9), None);
        assert_eq!(code_name(libc::SIGTRAP, 4), Some("TRAP_HWBKPT"));
        assert_eq!(code_name(libc::SIGTRAP, 5), Some("PTRACE_NOTIFY"));
        assert_eq!(code_name(libc::SIGTRAP, 0x85), Some("PTRACE_NOTIFY"));
        assert_eq!(code_name(libc::SIGTRAP, 0x405), Some("PTRACE_NOTIFY"));
        assert_eq!(code_name(libc::SIGSEGV, 0), Some("SI_USER"));
        assert_eq!(code_name(libc::SIGUSR1, libc::SI_TKILL), Some("SI_TKILL"));
        assert_eq!(code_name(libc::SIGTRAP, libc::SI_KERNEL), Some("SI_KERNEL"));
        assert_eq!(code_name(libc::SIGUSR1, 3), None);
        assert_eq!(code_name(libc::SIGSEGV, -99), None);
    }

    #[test]
    fn sent_signals_carry_the_sender_and_faults_the_address() {
        let si = SigInfo::sent_by(libc::SIGTERM, 1234, 1000);
        let j = si.to_json();
        assert_eq!(j["name"], "SIGTERM");
        assert_eq!(j["code_name"], "SI_USER");
        assert_eq!(j["sender_pid"], 1234);
        assert_eq!(j["sender_uid"], 1000);
        assert!(j.get("addr").is_none(), "{j}");

        // SAFETY: plain old data.
        let mut raw: libc::siginfo_t = unsafe { std::mem::zeroed() };
        raw.si_signo = libc::SIGSEGV;
        raw.si_code = 1;
        let mut fault = SigInfo::from(raw);
        fault.write_i32(UNION, 0x10);
        assert_eq!(fault.raw().si_signo, libc::SIGSEGV);
        let j = fault.to_json();
        assert_eq!(j["code_name"], "SEGV_MAPERR");
        assert_eq!(j["addr"], 0x10);
        assert_eq!(j["addr_hex"], "0x10");
        assert!(j.get("sender_pid").is_none(), "{j}");

        // A #GP (non-canonical pointer) or an int3: SI_KERNEL, si_addr is not meaningful.
        let mut gp = fault;
        gp.write_i32(CODE, libc::SI_KERNEL);
        let j = gp.to_json();
        assert_eq!(j["code_name"], "SI_KERNEL");
        assert!(j.get("addr").is_none(), "{j}");

        // ptrace notification: pid and uid in the union, no address.
        let mut notify = SigInfo::sent_by(libc::SIGTRAP, 77, 1000);
        notify.write_i32(CODE, libc::SIGTRAP);
        let j = notify.to_json();
        assert_eq!(j["code_name"], "PTRACE_NOTIFY");
        assert_eq!(j["sender_pid"], 77);
        assert!(j.get("addr").is_none(), "{j}");

        // sigqueue: sender and value.
        let mut queued = SigInfo::sent_by(libc::SIGUSR1, 5, 6);
        queued.write_i32(CODE, libc::SI_QUEUE);
        queued.write_i32(UNION + 8, 42);
        let j = queued.to_json();
        assert_eq!(j["sender_pid"], 5);
        assert_eq!(j["value"], 42);
        let j = SigInfo::queued(libc::SIGUSR1, 5, 6, 0x1_0000_0007).to_json();
        assert_eq!(j["code_name"], "SI_QUEUE");
        assert_eq!(j["sender_pid"], 5);
        assert_eq!(j["value"], 0x1_0000_0007u64);
    }

    // #642: every userspace si_code (<= 0) is a sent signal, not only kill, tgkill and
    // sigqueue: a POSIX timer's or a message queue's SIGSEGV is no instruction's fault.
    #[test]
    fn every_userspace_si_code_is_sent() {
        let with_code = |signo, code| {
            let mut si = SigInfo::sent_by(signo, 1, 0);
            si.write_i32(CODE, code);
            Some(si)
        };
        let user = [
            libc::SI_USER,
            libc::SI_QUEUE,
            libc::SI_TIMER,
            libc::SI_MESGQ,
            libc::SI_ASYNCIO,
            libc::SI_SIGIO,
            libc::SI_TKILL,
            -7,  // SI_DETHREAD
            -60, // SI_ASYNCNL
        ];
        for signo in [libc::SIGSEGV, libc::SIGBUS] {
            for code in user {
                assert!(is_sent(with_code(signo, code)), "{signo} {code}");
            }
            // SEGV_MAPERR / BUS_ADRALN, SEGV_ACCERR / BUS_ADRERR, SI_KERNEL (a #GP).
            for code in [1, 2, 3, libc::SI_KERNEL] {
                assert!(!is_sent(with_code(signo, code)), "{signo} {code}");
            }
        }
        assert!(!is_sent(None));
    }

    #[test]
    fn only_traps_a_process_sent_are_the_targets() {
        let sent = |code| {
            let mut si = SigInfo::sent_by(libc::SIGTRAP, 1, 0);
            si.write_i32(CODE, code);
            Some(si)
        };
        for code in [
            libc::SI_USER,
            libc::SI_TKILL,
            libc::SI_QUEUE,
            libc::SI_TIMER,
        ] {
            assert!(is_sent_trap(sent(code)), "{code}");
        }
        // int3, TRAP_BRKPT, TRAP_TRACE, TRAP_HWBKPT, a ptrace notification.
        for code in [libc::SI_KERNEL, 1, 2, 4, libc::SIGTRAP | 0x80] {
            assert!(!is_sent_trap(sent(code)), "{code}");
        }
        assert!(!is_sent_trap(None));
        assert!(!is_sent_trap(Some(SigInfo::sent_by(libc::SIGUSR1, 1, 0))));
        assert_eq!(parse_signal_name("alrm").unwrap(), Signal::SIGALRM);
        assert_eq!(parse_signal_name(" SIGPIPE ").unwrap(), Signal::SIGPIPE);
        assert!(parse_signal_name("SIGNOPE").is_err());
        // #642: a real-time name takes `+n` after SIGRTMIN and `-n` after SIGRTMAX only.
        for bad in [
            "SIGRTMIN1",
            "rtmin1",
            "SIGRTMAX-+1",
            "rtmax-+1",
            "SIGRTMIN+",
        ] {
            assert!(parse_signal_name(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_signal_name("rtmax-1").unwrap().as_i32(), 63);
    }

    #[test]
    fn signal_argument_parses_actions_and_names() {
        assert_eq!(SignalAction::parse(None).unwrap(), SignalAction::Policy);
        assert_eq!(
            SignalAction::parse(Some(&json!("deliver"))).unwrap(),
            SignalAction::Deliver
        );
        assert_eq!(
            SignalAction::parse(Some(&json!("suppress"))).unwrap(),
            SignalAction::Suppress
        );
        assert_eq!(
            SignalAction::parse(Some(&json!("SIGTERM"))).unwrap(),
            SignalAction::Replace(Signal::SIGTERM)
        );
        assert_eq!(
            SignalAction::parse(Some(&json!("usr2"))).unwrap(),
            SignalAction::Replace(Signal::SIGUSR2)
        );
        assert!(SignalAction::parse(Some(&json!("SIGNOPE"))).is_err());
        assert!(SignalAction::parse(Some(&json!("SIGSTOP"))).is_err());
        assert!(SignalAction::parse(Some(&json!(15))).is_err());
    }
}
