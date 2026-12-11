// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A `continue` that can never return on its own (#468): every thread of the target
//! waits (`wait4`, `waitid`) for a child that is itself a target Petard holds stopped.
//! No event can come: the child runs only when the agent resumes it, and the agent is
//! blocked in this `continue`. Petard made the deadlock, so it ends it: the wait loop
//! looks for it about once a second and stops the target with a stop that names the
//! child.

use super::*;

/// How often a `continue` that saw no event looks for the deadlock.
pub(super) const BLOCKED_CHECK_EVERY: Duration = Duration::from_secs(1);

/// The child a target was found blocked on, and the call it waits in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedOn {
    /// The child waited for; for a wait on any child, the lowest-numbered one.
    pub child_pid: i32,
    /// `wait4`, `waitpid` (i386) or `waitid` (`wait` when only the kernel's `wchan` said
    /// so).
    pub syscall: String,
    /// Every held child the waits are for, sorted (#821): one for a wait on a pid, all
    /// of them for a wait on any child, those of the group for a wait on a process
    /// group.
    #[serde(default)]
    pub children: Vec<i32>,
}

/// Which children a waiting thread waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitsFor {
    /// One child (`wait4(pid > 0)`, `waitid(P_PID)`).
    Pid(i32),
    /// Any child (`wait4(-1)`, `waitid(P_ALL)`): every child must be held stopped.
    AnyChild,
    /// Any child in process group `pgid` (`wait4(-pgid)`, `waitid(P_PGID, pgid)`); 0: the
    /// caller's own group (`wait4(0)`, `waitid(P_PGID, 0)`). Every child in it must be
    /// held stopped; children in other groups do not matter.
    Group(i32),
    /// The child a pidfd refers to (`waitid(P_PIDFD, fd)`), resolved through the
    /// waiting thread's `fdinfo`.
    PidFd(i32),
}

/// `waitid` id types (`include/uapi/linux/wait.h`).
const P_ALL: u32 = 0;
const P_PID: u32 = 1;
const P_PGID: u32 = 2;
const P_PIDFD: u32 = 3;

/// i386 numbers of the wait calls (`arch/x86/entry/syscalls/syscall_32.tbl`).
const I386_WAITPID: i64 = 7;
const I386_WAIT4: i64 = 114;
const I386_WAITID: i64 = 284;

/// Whether the call `/proc/<pid>/task/<tid>/syscall` reports (pc last) is an i386 one, so
/// its number is from the i386 table (#821): `int 0x80` just before the pc (from 32- or
/// 64-bit code), or a 32-bit process (`sysenter` through its vDSO). Read with the target
/// running: its memory through `process_vm_readv`, its executable's ELF class.
fn i386_call(pid: i32, tid: i32, line: &str) -> bool {
    let pc = line
        .split_whitespace()
        .last()
        .and_then(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16).ok());
    let mut code = [0u8; 2];
    let int80 = pc.is_some_and(|pc| {
        read_proc_mem(Pid::from_raw(tid), pc.wrapping_sub(2), &mut code).is_ok()
            && code == [0xcd, 0x80]
    });
    int80 || elf32_process(pid)
}

/// Whether `pid` runs a 32-bit ELF (`EI_CLASS` of `/proc/<pid>/exe`).
fn elf32_process(pid: i32) -> bool {
    use std::io::Read as _;
    let mut ident = [0u8; 5];
    fs::File::open(format!("/proc/{pid}/exe"))
        .and_then(|mut f| f.read_exact(&mut ident))
        .is_ok_and(|()| ident[..4] == *b"\x7fELF" && ident[4] == 1)
}

/// The wait `tid` of `pid` sleeps in, if it sleeps in one that can block (no `WNOHANG`).
fn thread_wait(pid: i32, tid: i32) -> Option<(&'static str, WaitsFor)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    if stat.rsplit_once(')')?.1.trim_start().chars().next()? != 'S' {
        return None;
    }
    let Ok(syscall) = fs::read_to_string(format!("/proc/{pid}/task/{tid}/syscall")) else {
        // No syscall file (an older or restricted kernel): the wait channel still says
        // whether the thread sleeps in a wait, though not for which child.
        let wchan = fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan")).ok()?;
        return (wchan.trim() == "do_wait").then_some(("wait", WaitsFor::AnyChild));
    };
    // Only a line with a number is a call; "running" and "-1 sp pc" need no ABI.
    let numbered = syscall
        .split_whitespace()
        .next()
        .is_some_and(|nr| nr.parse::<i64>().is_ok_and(|n| n >= 0));
    parse_wait_syscall(&syscall, numbered && i386_call(pid, tid, &syscall))
}

/// Read `/proc/<pid>/task/<tid>/syscall` ("nr arg0 .. arg5 sp pc", hex args): a
/// blocking wait, and which children it waits for. `i386`: the number is from the i386
/// table (`waitpid` 7, `wait4` 114, `waitid` 284), and the arguments are 32-bit.
fn parse_wait_syscall(line: &str, i386: bool) -> Option<(&'static str, WaitsFor)> {
    let mut fields = line.split_whitespace();
    let nr: i64 = fields.next()?.parse().ok()?;
    let mut args: Vec<u64> = fields
        .take(6)
        .map(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16))
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    if args.len() < 6 {
        return None;
    }
    let (wait4, waitid) = if i386 {
        for a in &mut args {
            *a &= 0xffff_ffff;
        }
        (
            [(I386_WAIT4, "wait4"), (I386_WAITPID, "waitpid")]
                .into_iter()
                .find(|(n, _)| *n == nr)
                .map(|(_, name)| name),
            nr == I386_WAITID,
        )
    } else {
        (
            (nr == libc::SYS_wait4).then_some("wait4"),
            nr == libc::SYS_waitid,
        )
    };
    if let Some(name) = wait4 {
        // wait4(pid, status, options, rusage); waitpid(pid, status, options)
        if args[2] as i32 & libc::WNOHANG != 0 {
            return None;
        }
        let pid = args[0] as i32;
        return Some((
            name,
            match pid {
                1.. => WaitsFor::Pid(pid),
                -1 => WaitsFor::AnyChild,
                // 0: the caller's group; -pgid: that group (#897).
                _ => WaitsFor::Group(pid.wrapping_neg()),
            },
        ));
    }
    if waitid {
        // waitid(idtype, id, infop, options, rusage)
        if args[3] as i32 & libc::WNOHANG != 0 {
            return None;
        }
        let id = args[1] as i32;
        let waits = match args[0] as u32 {
            P_PID => WaitsFor::Pid(id),
            P_ALL => WaitsFor::AnyChild,
            P_PGID => WaitsFor::Group(id),
            P_PIDFD => WaitsFor::PidFd(id),
            // An id type the kernel refuses (EINVAL): it does not wait.
            _ => return None,
        };
        return Some(("waitid", waits));
    }
    None
}

/// The parent pid of `pid` (field 4 of `/proc/<pid>/stat`).
fn parent_of(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The process group of `pid` (field 5 of `/proc/<pid>/stat`).
fn pgrp_of(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(2)?
        .parse()
        .ok()
}

/// The pid that pidfd `fd` of thread `tid` of `pid` refers to (`Pid:` of its
/// `fdinfo`). `None` when it cannot be read, or the process is gone (`-1`).
fn pidfd_target(pid: i32, tid: i32, fd: i32) -> Option<i32> {
    let info = fs::read_to_string(format!("/proc/{pid}/task/{tid}/fdinfo/{fd}")).ok()?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:"))?
        .trim()
        .parse()
        .ok()
        .filter(|&p: &i32| p > 0)
}

/// Every child of `pid`, from each thread's `children` list. `None` when the kernel
/// does not list them: then no wait on any child can be judged.
fn children_of(pid: i32) -> Option<Vec<i32>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let tid = entry.ok()?.file_name();
        let list = fs::read_to_string(format!(
            "/proc/{pid}/task/{}/children",
            tid.to_string_lossy()
        ))
        .ok()?;
        out.extend(
            list.split_whitespace()
                .filter_map(|c| c.parse::<i32>().ok()),
        );
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

impl DebugSession {
    /// The active target can never make progress on its own: every one of its threads
    /// sleeps in a blocking wait, at least one, and each waits only for children that
    /// are other targets of this session with every thread held stopped. A thread that
    /// runs, sleeps in anything else, or waits for a child Petard does not hold (or any
    /// child, while one of them runs) means no deadlock.
    pub(super) fn blocked_on_session_target(&self) -> Option<BlockedOn> {
        let leader = self.active_pid?;
        let held = |child: i32| {
            child != leader
                && parent_of(child) == Some(leader)
                && matches!(threads_info::task_state(child), Some('t' | 'T'))
                && self
                    .targets
                    .get(&child)
                    .is_some_and(|slot| slot.tasks.all_stopped())
        };
        let mut children: Option<Vec<i32>> = None;
        let mut found: Option<BlockedOn> = None;
        for entry in fs::read_dir(format!("/proc/{leader}/task")).ok()? {
            let tid: i32 = entry.ok()?.file_name().to_string_lossy().parse().ok()?;
            let (syscall, waits) = thread_wait(leader, tid)?;
            let mut all = || -> Option<Vec<i32>> {
                Some(match &children {
                    Some(all) => all.clone(),
                    None => children.insert(children_of(leader)?).clone(),
                })
            };
            let waited: Vec<i32> = match waits {
                WaitsFor::Pid(child) => vec![child],
                // An unreadable pidfd: which child it waits for is not known, so no
                // deadlock is claimed.
                WaitsFor::PidFd(fd) => vec![pidfd_target(leader, tid, fd)?],
                WaitsFor::AnyChild => all()?,
                WaitsFor::Group(pgid) => {
                    let pgid = match pgid {
                        0 => pgrp_of(leader)?,
                        g => g,
                    };
                    all()?
                        .into_iter()
                        .filter(|&c| pgrp_of(c) == Some(pgid))
                        .collect()
                }
            };
            // No child to wait for fails at once (ECHILD); one Petard does not hold may
            // end the wait any time.
            if waited.is_empty() || !waited.iter().all(|&c| held(c)) {
                return None;
            }
            let b = found.get_or_insert_with(|| BlockedOn {
                child_pid: waited[0],
                syscall: syscall.into(),
                children: Vec::new(),
            });
            b.children.extend(waited);
        }
        let mut found = found?;
        found.children.sort_unstable();
        found.children.dedup();
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(nr: i64, args: [u64; 6]) -> String {
        let args: Vec<String> = args.iter().map(|a| format!("{a:#x}")).collect();
        format!("{nr} {} 0x7ffc0000 0x401000", args.join(" "))
    }

    #[test]
    fn wait_syscalls_are_read_with_their_children() {
        let any = u64::MAX; // -1
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [42, 0x10, 0, 0, 0, 0]), false),
            Some(("wait4", WaitsFor::Pid(42)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [any, 0x10, 0, 0, 0, 0]), false),
            Some(("wait4", WaitsFor::AnyChild))
        );
        let p_pid = libc::P_PID as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [p_pid, 42, 0x10, 4, 0, 0]), false),
            Some(("waitid", WaitsFor::Pid(42)))
        );
        let p_all = libc::P_ALL as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [p_all, 0, 0x10, 4, 0, 0]), false),
            Some(("waitid", WaitsFor::AnyChild))
        );
        // #897: a process group is no "any child": wait4(0) and waitid(P_PGID, 0) are
        // the caller's group, wait4(-pgid) and waitid(P_PGID, pgid) that one.
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [0, 0x10, 0, 0, 0, 0]), false),
            Some(("wait4", WaitsFor::Group(0)))
        );
        assert_eq!(
            parse_wait_syscall(
                &line(libc::SYS_wait4, [(-77i64) as u64, 0, 0, 0, 0, 0]),
                false
            ),
            Some(("wait4", WaitsFor::Group(77)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [2, 77, 0x10, 4, 0, 0]), false),
            Some(("waitid", WaitsFor::Group(77)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [2, 0, 0x10, 4, 0, 0]), false),
            Some(("waitid", WaitsFor::Group(0)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [3, 5, 0x10, 4, 0, 0]), false),
            Some(("waitid", WaitsFor::PidFd(5)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [9, 5, 0x10, 4, 0, 0]), false),
            None
        );
        // WNOHANG never blocks; other calls, a running thread, garbage: no wait.
        let nohang = libc::WNOHANG as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [42, 0x10, nohang, 0, 0, 0]), false),
            None
        );
        assert_eq!(
            parse_wait_syscall(
                &line(libc::SYS_waitid, [p_pid, 42, 0x10, nohang | 4, 0, 0]),
                false
            ),
            None
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_nanosleep, [0x10, 0, 0, 0, 0, 0]), false),
            None
        );
        assert_eq!(parse_wait_syscall("running", false), None);
        assert_eq!(parse_wait_syscall("-1 0x7ffc0000 0x401000", false), None);
    }

    // #821: an i386 call's number is from the i386 table, its arguments 32-bit.
    #[test]
    fn i386_wait_syscalls_use_the_i386_numbers() {
        let high = 0xdead_beef_0000_0000u64;
        assert_eq!(
            parse_wait_syscall(&line(114, [high | 42, 0, 0, 0, 0, 0]), true),
            Some(("wait4", WaitsFor::Pid(42)))
        );
        assert_eq!(
            parse_wait_syscall(&line(7, [0xffff_ffff, 0, 0, 0, 0, 0]), true),
            Some(("waitpid", WaitsFor::AnyChild))
        );
        assert_eq!(
            parse_wait_syscall(&line(7, [high | 0xffff_ffb3, 0, 0, 0, 0, 0]), true),
            Some(("waitpid", WaitsFor::Group(77)))
        );
        let p_pid = libc::P_PID as u64;
        assert_eq!(
            parse_wait_syscall(&line(284, [p_pid, 42, 0, 4, 0, 0]), true),
            Some(("waitid", WaitsFor::Pid(42)))
        );
        let nohang = libc::WNOHANG as u64;
        assert_eq!(
            parse_wait_syscall(&line(114, [42, 0, nohang, 0, 0, 0]), true),
            None
        );
        // i386 247 is io_getevents, not waitid; x86_64 114 is setpgid, not wait4.
        assert_eq!(
            parse_wait_syscall(&line(247, [p_pid, 42, 0, 4, 0, 0]), true),
            None
        );
        assert_eq!(
            parse_wait_syscall(&line(114, [42, 0, 0, 0, 0, 0]), false),
            None
        );
    }
}
