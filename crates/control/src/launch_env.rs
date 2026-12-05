// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Address randomization of launched targets (`personality(ADDR_NO_RANDOMIZE)`, as
//! gdb's `disable-randomization`) and the inputs that still move addresses when it
//! is off: the environment and the `AT_RANDOM` bytes.

use serde_json::{json, Map, Value};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

const PERSONA_QUERY: libc::c_ulong = 0xffff_ffff;
const ADDR_NO_RANDOMIZE: u32 = libc::ADDR_NO_RANDOMIZE as u32;
const AT_RANDOM: u64 = 25;
/// `cur, want, errno` as three native-endian u32.
const FAILURE_LEN: usize = 12;

/// The persona the child must switch to, or `None` when it already has it.
fn wanted_persona(cur: u32, aslr: bool) -> Option<u32> {
    let want = if aslr {
        cur & !ADDR_NO_RANDOMIZE
    } else {
        cur | ADDR_NO_RANDOMIZE
    };
    (want != cur).then_some(want)
}

/// A refused `personality` call in the child, reported through the pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PersonaFailure {
    /// Inherited persona; `u32::MAX` if even the query failed.
    pub cur: u32,
    pub want: u32,
    pub errno: i32,
}

/// Carries a `personality` failure from the forked child back to the tracer. The
/// pipe is close-on-exec and non-blocking, so after the exec stop the read end holds
/// either nothing (the call succeeded or was not needed) or one failure record.
pub(crate) struct PersonaPipe {
    read: OwnedFd,
    write: Option<OwnedFd>,
}

impl PersonaPipe {
    pub(crate) fn new() -> std::io::Result<Self> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a valid two-element array for pipe2 to fill.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: pipe2 succeeded, so both descriptors are open and owned by us.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(Self {
            read,
            write: Some(write),
        })
    }

    /// Descriptor the child writes a failure to; valid until `close_write`.
    pub(crate) fn child_fd(&self) -> RawFd {
        self.write.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }

    /// Drop the parent's write end once the child is forked.
    pub(crate) fn close_write(&mut self) {
        self.write = None;
    }

    /// Read the child's failure record, if it wrote one. Call after the exec stop.
    pub(crate) fn failure(&self) -> Option<PersonaFailure> {
        let mut buf = [0u8; FAILURE_LEN];
        // SAFETY: reads at most `buf.len()` bytes into `buf` from an fd we own.
        let n = unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n != FAILURE_LEN as isize {
            return None;
        }
        let word = |i: usize| u32::from_ne_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap());
        Some(PersonaFailure {
            cur: word(0),
            want: word(1),
            errno: word(2) as i32,
        })
    }
}

/// Set or clear `ADDR_NO_RANDOMIZE` in the forked child before `execve`. Never fails
/// the launch: a refusal (the sandbox seccomp profile allows only exact persona
/// values) is written to `report_fd` and the target runs with the persona it has.
///
/// Runs between fork and exec, so it only makes raw syscalls.
pub(crate) fn apply_in_child(aslr: bool, report_fd: RawFd) {
    // SAFETY: personality and write are async-signal-safe syscalls on plain values.
    unsafe {
        let cur = libc::personality(PERSONA_QUERY);
        let (cur, want) = if cur == -1 {
            (u32::MAX, u32::MAX)
        } else {
            let cur = cur as u32;
            let Some(want) = wanted_persona(cur, aslr) else {
                return;
            };
            if libc::personality(want as libc::c_ulong) != -1 {
                return;
            }
            (cur, want)
        };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        let mut rec = [0u8; FAILURE_LEN];
        rec[0..4].copy_from_slice(&cur.to_ne_bytes());
        rec[4..8].copy_from_slice(&want.to_ne_bytes());
        rec[8..12].copy_from_slice(&errno.to_ne_bytes());
        libc::write(report_fd, rec.as_ptr().cast(), rec.len());
    }
}

/// Persona of `pid` from `/proc/<pid>/personality` (hex; tracer access needed).
pub(crate) fn read_personality(pid: i32) -> Option<u32> {
    let text = fs::read_to_string(format!("/proc/{pid}/personality")).ok()?;
    u32::from_str_radix(text.trim(), 16).ok()
}

pub(crate) fn is_aslr_disabled(persona: u32) -> bool {
    persona & ADDR_NO_RANDOMIZE != 0
}

fn errno_name(errno: i32) -> String {
    let e = nix::errno::Errno::from_raw(errno);
    if e == nix::errno::Errno::UnknownErrno {
        format!("errno {errno}")
    } else {
        format!("{e:?}")
    }
}

/// Launch-result fields for the ASLR request: `aslr_disabled` (the effective state,
/// from `/proc/<pid>/personality` when readable), `personality`, and `aslr_error`
/// when the effective state is not the requested one.
pub(crate) fn aslr_report(
    aslr: bool,
    persona: Option<u32>,
    failure: Option<PersonaFailure>,
) -> Map<String, Value> {
    let disabled = match (persona, failure) {
        (Some(p), _) => is_aslr_disabled(p),
        (None, Some(_)) => aslr,
        (None, None) => !aslr,
    };
    let mut out = Map::new();
    out.insert("aslr_disabled".into(), json!(disabled));
    if let Some(p) = persona {
        out.insert("personality".into(), json!(format!("{p:#x}")));
    }
    if disabled == aslr {
        let state = if aslr { "on" } else { "off" };
        let why = match failure {
            Some(f) if f.cur == u32::MAX => {
                format!("the personality query failed: {}", errno_name(f.errno))
            }
            Some(f) => format!(
                "personality({:#x}) refused for inherited persona {:#x}: {}{}",
                f.want,
                f.cur,
                errno_name(f.errno),
                if f.errno == libc::EPERM {
                    " (the sandbox seccomp profile allows only the exact personas 0, 0x8, \
                     0x20000, 0x20008 and 0x40000)"
                } else {
                    ""
                }
            ),
            None => format!(
                "the target's persona is {} after exec",
                persona.map_or_else(|| "unreadable".to_string(), |p| format!("{p:#x}"))
            ),
        };
        out.insert(
            "aslr_error".into(),
            json!(format!(
                "could not turn ASLR {state}: {why}; the target runs with ASLR {}",
                if disabled { "off" } else { "on" }
            )),
        );
    }
    out
}

/// The 16 `AT_RANDOM` bytes' address from `/proc/<pid>/auxv` (canary and pointer
/// guard seed; ASLR off does not fix them).
pub(crate) fn auxv_random_addr(pid: i32) -> Option<u64> {
    let raw = fs::read(format!("/proc/{pid}/auxv")).ok()?;
    raw.chunks_exact(16).find_map(|pair| {
        let key = u64::from_ne_bytes(pair[..8].try_into().unwrap());
        let val = u64::from_ne_bytes(pair[8..].try_into().unwrap());
        (key == AT_RANDOM).then_some(val)
    })
}

/// sha256 of the target's environment (`/proc/<pid>/environ`), entries sorted and
/// NUL-joined: with ASLR off the initial stack still moves with the env size.
pub(crate) fn env_digest(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(sorted_env_digest(&raw))
}

fn sorted_env_digest(environ: &[u8]) -> String {
    let mut entries: Vec<&[u8]> = environ
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .collect();
    entries.sort_unstable();
    crate::memory::ledger::sha256_hex(&entries.join(&0u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_persona_sets_or_clears_only_addr_no_randomize() {
        assert_eq!(wanted_persona(0, false), Some(0x40000));
        assert_eq!(wanted_persona(0, true), None);
        assert_eq!(wanted_persona(0x8, false), Some(0x40008));
        assert_eq!(wanted_persona(0x40000, false), None);
        assert_eq!(wanted_persona(0x40008, true), Some(0x8));
    }

    #[test]
    fn report_names_the_refused_persona() {
        let refused = PersonaFailure {
            cur: 0x8,
            want: 0x40008,
            errno: libc::EPERM,
        };
        let r = aslr_report(false, Some(0x8), Some(refused));
        assert_eq!(r["aslr_disabled"], false);
        assert_eq!(r["personality"], "0x8");
        let err = r["aslr_error"].as_str().unwrap();
        assert!(
            err.contains("personality(0x40008) refused for inherited persona 0x8: EPERM"),
            "{err}"
        );
        assert!(err.contains("seccomp"), "{err}");
        assert!(err.ends_with("the target runs with ASLR on"), "{err}");

        let ok = aslr_report(false, Some(0x40000), None);
        assert_eq!(ok["aslr_disabled"], true);
        assert!(ok.get("aslr_error").is_none());
        let on = aslr_report(true, Some(0), None);
        assert_eq!(on["aslr_disabled"], false);
        assert!(on.get("aslr_error").is_none());
    }

    #[test]
    fn pipe_carries_a_child_failure_and_nothing_on_success() {
        let mut pipe = PersonaPipe::new().unwrap();
        assert_eq!(pipe.failure(), None);
        let rec: Vec<u8> = [0x8u32, 0x40008, libc::EPERM as u32]
            .iter()
            .flat_map(|w| w.to_ne_bytes())
            .collect();
        // SAFETY: writes `rec` to the pipe's own write end.
        unsafe { libc::write(pipe.child_fd(), rec.as_ptr().cast(), rec.len()) };
        pipe.close_write();
        assert_eq!(
            pipe.failure(),
            Some(PersonaFailure {
                cur: 0x8,
                want: 0x40008,
                errno: libc::EPERM
            })
        );
    }

    #[test]
    fn env_digest_ignores_order() {
        assert_eq!(
            sorted_env_digest(b"A=1\0B=2\0"),
            sorted_env_digest(b"B=2\0A=1\0")
        );
        assert_ne!(sorted_env_digest(b"A=1\0"), sorted_env_digest(b"A=2\0"));
    }
}
