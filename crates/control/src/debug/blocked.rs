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
    pub child_pid: i32,
    /// `wait4` or `waitid` (`wait` when only the kernel's `wchan` said so).
    pub syscall: String,
}

/// Which children a waiting thread waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitsFor {
    /// One child (`wait4(pid > 0)`, `waitid(P_PID)`).
    Pid(i32),
    /// Any child, or a process group of them: every child must be held stopped.
    AnyChild,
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
    parse_wait_syscall(&syscall)
}

/// Read `/proc/<pid>/task/<tid>/syscall` ("nr arg0 .. arg5 sp pc", hex args): a
/// blocking `wait4` or `waitid`, and which children it waits for.
fn parse_wait_syscall(line: &str) -> Option<(&'static str, WaitsFor)> {
    let mut fields = line.split_whitespace();
    let nr: i64 = fields.next()?.parse().ok()?;
    let args: Vec<u64> = fields
        .take(6)
        .map(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16))
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    if args.len() < 6 {
        return None;
    }
    if nr == libc::SYS_wait4 {
        // wait4(pid, status, options, rusage)
        if args[2] as i32 & libc::WNOHANG != 0 {
            return None;
        }
        let pid = args[0] as i32;
        return Some((
            "wait4",
            if pid > 0 {
                WaitsFor::Pid(pid)
            } else {
                WaitsFor::AnyChild
            },
        ));
    }
    if nr == libc::SYS_waitid {
        // waitid(idtype, id, infop, options, rusage)
        if args[3] as i32 & libc::WNOHANG != 0 {
            return None;
        }
        let waits = if args[0] as u32 == libc::P_PID {
            WaitsFor::Pid(args[1] as i32)
        } else {
            WaitsFor::AnyChild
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
        let mut found = None;
        for entry in fs::read_dir(format!("/proc/{leader}/task")).ok()? {
            let tid: i32 = entry.ok()?.file_name().to_string_lossy().parse().ok()?;
            let (syscall, waits) = thread_wait(leader, tid)?;
            let child = match waits {
                WaitsFor::Pid(child) => held(child).then_some(child)?,
                WaitsFor::AnyChild => {
                    let all = match &children {
                        Some(all) => all,
                        None => children.insert(children_of(leader)?),
                    };
                    if all.is_empty() || !all.iter().all(|&c| held(c)) {
                        return None;
                    }
                    all[0]
                }
            };
            found.get_or_insert(BlockedOn {
                child_pid: child,
                syscall: syscall.into(),
            });
        }
        found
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
            parse_wait_syscall(&line(libc::SYS_wait4, [42, 0x10, 0, 0, 0, 0])),
            Some(("wait4", WaitsFor::Pid(42)))
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [any, 0x10, 0, 0, 0, 0])),
            Some(("wait4", WaitsFor::AnyChild))
        );
        let p_pid = libc::P_PID as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [p_pid, 42, 0x10, 4, 0, 0])),
            Some(("waitid", WaitsFor::Pid(42)))
        );
        let p_all = libc::P_ALL as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [p_all, 0, 0x10, 4, 0, 0])),
            Some(("waitid", WaitsFor::AnyChild))
        );
        // WNOHANG never blocks; other calls, a running thread, garbage: no wait.
        let nohang = libc::WNOHANG as u64;
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_wait4, [42, 0x10, nohang, 0, 0, 0])),
            None
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_waitid, [p_pid, 42, 0x10, nohang | 4, 0, 0])),
            None
        );
        assert_eq!(
            parse_wait_syscall(&line(libc::SYS_nanosleep, [0x10, 0, 0, 0, 0, 0])),
            None
        );
        assert_eq!(parse_wait_syscall("running"), None);
        assert_eq!(parse_wait_syscall("-1 0x7ffc0000 0x401000"), None);
    }
}
