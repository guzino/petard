// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Thread listing and per-thread state: /proc task stats, syscall-entry
//! state and what each blocked thread waits on.

use super::*;

impl DebugSession {
    pub fn list_threads(&mut self) -> Result<serde_json::Value> {
        self.list_threads_with(true, true)
    }

    /// `list_threads`; without `run_stats`, each thread's `/proc` run statistics (comm,
    /// stat, status: three file reads per thread) are left out. A stop's
    /// `thread_summary` shows none of them, and at about 2000 threads they were half
    /// its cost (#676). Without `wait_for_lines`, `pc_location` has a line only when the
    /// module's line table is at hand (a stop's `thread_summary`, #892).
    pub(super) fn list_threads_with(
        &mut self,
        run_stats: bool,
        wait_for_lines: bool,
    ) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        let threads = read_task_threads(pid.as_raw())?;
        let process_id = self.ir.process_node_id().unwrap_or_default();
        if !process_id.is_empty() {
            let view: Vec<(i32, &str)> = threads.iter().map(|t| (t.0, t.1.as_str())).collect();
            self.ir.sync_threads(&process_id, &view);
        }
        let resolver = self.symbols_for_threads();
        let shadow = self.breakpoint_shadow();
        let slot = self.active_slot()?;
        let current = slot.tasks.current;
        let entries = threads
            .iter()
            .map(|(tid, state)| {
                let task = slot.tasks.get(*tid);
                let regs = read_user_regs(Pid::from_raw(*tid));
                let pc = regs.as_ref().ok().map(|r| r.rip);
                let mut entry = serde_json::json!({
                    "tid": tid,
                    "state": state,
                    "current": *tid == current,
                    "traced": task.is_some(),
                    "held_stop": task.and_then(|t| t.held.map(|h| format!("{h:?}"))),
                    "pc": pc,
                    "pc_location": pc.and_then(|pc| {
                        let r = resolver.as_ref()?;
                        match wait_for_lines {
                            true => r.label(pc),
                            false => r.label_now(pc),
                        }
                    }),
                    // A thread parked at its syscall-entry stop (#636) is about to make
                    // the call; any other stop inside one interrupted it.
                    "syscall": syscall_entry_of(*tid).or_else(|| regs.as_ref().ok().and_then(|r| {
                        blocked_syscall(
                            pid.as_raw(),
                            *tid,
                            r,
                            resolver.as_ref(),
                            task.and_then(|t| t.restart_block.as_ref()),
                            &shadow,
                        )
                    })),
                    "wchan_before_stop": task.and_then(|t| t.wchan_before_stop.clone()),
                });
                let (stats, mut unavailable) = if run_stats {
                    thread_run_stats(pid.as_raw(), *tid)
                } else {
                    Default::default()
                };
                if let Err(e) = &regs {
                    unavailable.insert("regs".into(), Value::String(format!("{e:#}")));
                }
                if let Some(obj) = entry.as_object_mut() {
                    obj.extend(stats);
                    if !unavailable.is_empty() {
                        obj.insert("unavailable".into(), Value::Object(unavailable));
                    }
                }
                entry
            })
            .collect::<Vec<_>>();
        if !process_id.is_empty() {
            let waits: Vec<(i32, Option<&str>, Option<u64>)> = threads
                .iter()
                .zip(&entries)
                .map(|((tid, _), e)| {
                    // Not yet in the call at its entry stop: no wait to note.
                    let sc = &e["syscall"];
                    let sc = if sc["at_entry"] == true {
                        &Value::Null
                    } else {
                        sc
                    };
                    (*tid, sc["name"].as_str(), sc["futex"]["uaddr"].as_u64())
                })
                .collect();
            self.ir.note_thread_waits(&waits);
        }
        Ok(serde_json::json!({
            "pid": pid.as_raw(),
            "current_tid": current,
            "threads": entries,
        }))
    }

    fn symbols_for_threads(&mut self) -> Option<Resolver> {
        self.resolver().ok()
    }

    /// Make `tid` the current thread for registers, memory-relative work, backtrace
    /// and step.
    pub fn select_thread(&mut self, tid: i32) -> Result<serde_json::Value> {
        self.require_live_pid()?;
        let slot = self.active_slot_mut()?;
        if !slot.tasks.contains(tid) {
            bail!(
                "unknown thread {tid}; threads: {:?} (call list_threads)",
                slot.tasks.tids()
            );
        }
        slot.tasks.current = tid;
        let pc = get_user_regs(Pid::from_raw(tid))
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let label = pc.and_then(|pc| self.resolver().ok()?.label(pc));
        Ok(serde_json::json!({ "ok": true, "current_tid": tid, "pc": pc, "pc_location": label }))
    }

    pub(super) fn refresh_threads_ir(&mut self, process_id: &str) -> Result<()> {
        if process_id.is_empty() {
            return Ok(());
        }
        let pid = match self.active_pid {
            Some(p) => p,
            None => return Ok(()),
        };
        if let Ok(threads) = read_task_threads(pid) {
            let view: Vec<(i32, &str)> = threads.iter().map(|t| (t.0, t.1.as_str())).collect();
            self.ir.sync_threads(process_id, &view);
        }
        Ok(())
    }
}

pub(super) fn process_alive(pid: Pid) -> bool {
    Path::new(&format!("/proc/{}/stat", pid.as_raw())).exists()
}

/// State letter of task `tid` in /proc (`t`: tracing stop, `Z`: zombie), `None` once it
/// is gone. Read from the thread's own `task/<tid>/stat`: `/proc/<tid>/stat` sums CPU
/// times over every thread of the process, so reading it for each thread took time
/// growing with the square of their number (#664).
pub(super) fn task_state(tid: i32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{tid}/task/{tid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

pub(super) fn read_task_threads(pid: i32) -> Result<Vec<(i32, String)>> {
    let task_dir = format!("/proc/{pid}/task");
    let mut out = Vec::new();
    for entry in fs::read_dir(&task_dir).with_context(|| format!("read {task_dir}"))? {
        let entry = entry?;
        let name = entry.file_name();
        let tid: i32 = match name.to_string_lossy().parse() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let state = fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|s| {
                // /proc/pid/task/tid/stat: ... ) STATE ...
                let after = s.rsplit(')').next()?.trim_start();
                after.chars().next().map(|c| c.to_string())
            })
            .unwrap_or_else(|| "?".into());
        out.push((tid, state));
    }
    out.sort_by_key(|(tid, _)| *tid);
    Ok(out)
}

/// Kernel wait channel of a sleeping thread; `None` while it runs ("0") or when hidden.
pub(super) fn read_wchan(pid: i32, tid: i32) -> Option<String> {
    let wchan = fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan")).ok()?;
    let wchan = wchan.trim();
    (!wchan.is_empty() && wchan != "0").then(|| wchan.to_string())
}

/// `/proc/<pid>/stat` field 4 (ppid).
pub(super) fn parent_pid(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

pub(super) const PTRACE_GET_SYSCALL_INFO: libc::c_uint = 0x420e;

const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// PTRACE_GET_SYSCALL_INFO's op at a syscall-entry stop and at a syscall-exit stop.
pub(super) const SYSCALL_INFO_ENTRY: u8 = 1;
pub(super) const SYSCALL_INFO_EXIT: u8 = 2;

/// PTRACE_GET_SYSCALL_INFO's op for `tid`'s stop: `SYSCALL_INFO_ENTRY`,
/// `SYSCALL_INFO_EXIT`, 3 at a seccomp stop, 0 at any other stop (or before Linux 5.3).
pub(super) fn syscall_stop_op(tid: i32) -> u8 {
    let mut info = [0u8; 88];
    // SAFETY: the kernel writes at most `info.len()` bytes into `info`.
    let n = unsafe {
        libc::ptrace(
            PTRACE_GET_SYSCALL_INFO,
            tid,
            info.len() as libc::c_ulong,
            info.as_mut_ptr() as *mut libc::c_void,
        )
    };
    if n >= 1 {
        info[0]
    } else {
        0
    }
}

/// Whether `tid` may be resumed with PTRACE_CONT from the ptrace stop it is in to take a
/// signal queued for it, which it dequeues on its way back to user mode (#676). From a
/// signal-delivery-stop or a syscall-exit stop (the call is over) it takes it before it
/// runs anything. From a syscall-entry stop it makes the call first: never while the
/// target is to stay stopped, where the call's effects would come while the agent
/// sees a stopped target, only when it is being let go (`letting_go`, `detach`), where
/// the call is the next thing the thread does anyway (one that would sleep returns at
/// once, with that signal pending). Never from a ptrace event stop
/// (`PTRACE_EVENT_VFORK`: the thread waits for the vfork child first; an exec, exit or
/// seccomp stop carries on with its own work), a group-stop, or a stop whose siginfo
/// cannot be read. A syscall stop PTRACE_GET_SYSCALL_INFO cannot tell (before Linux
/// 5.3) counts as an entry.
pub(super) fn resumes_into_signal_queue(tid: i32, letting_go: bool) -> bool {
    let Ok(si) = ptrace::getsiginfo(Pid::from_raw(tid)) else {
        return false;
    };
    if si.si_signo != libc::SIGTRAP {
        return true;
    }
    let code = si.si_code;
    if code == libc::SIGTRAP | 0x80 {
        return letting_go || syscall_stop_op(tid) == SYSCALL_INFO_EXIT;
    }
    // An event stop's code is SIGTRAP | event << 8; the kernel's own SIGTRAP codes are
    // below 0x100, and those a process sends are 0 or negative.
    code <= 0 || code >> 8 == 0
}

/// Whether `tid` sits in a syscall-entry stop (PTRACE_GET_SYSCALL_INFO's op is
/// PTRACE_SYSCALL_INFO_ENTRY; Linux 5.3+, false before).
pub(super) fn at_syscall_entry_stop(tid: i32) -> bool {
    let mut info = [0u8; 88];
    // SAFETY: the kernel writes at most `info.len()` bytes into `info`.
    let n = unsafe {
        libc::ptrace(
            PTRACE_GET_SYSCALL_INFO,
            tid,
            info.len() as libc::c_ulong,
            info.as_mut_ptr() as *mut libc::c_void,
        )
    };
    n >= 1 && info[0] == 1
}

/// The call thread `tid` is about to make, when it sits in a syscall-entry stop (#636):
/// a syscall breakpoint's step-off ends there when another stop comes first (a `step`
/// of another thread, a held SIGSTOP, #631). The call has not run: its number and
/// arguments are PTRACE_GET_SYSCALL_INFO's, and `rax` reads `-ENOSYS` (the kernel's
/// placeholder) until it returns, which is no result. `None` at any other stop.
pub(super) fn syscall_entry_of(tid: i32) -> Option<Value> {
    let mut info = [0u8; 88];
    // SAFETY: the kernel writes at most `info.len()` bytes into `info`.
    let n = unsafe {
        libc::ptrace(
            PTRACE_GET_SYSCALL_INFO,
            tid,
            info.len() as libc::c_ulong,
            info.as_mut_ptr() as *mut libc::c_void,
        )
    };
    // op ENTRY; `entry.nr` and `entry.args[6]` follow op, arch, ip and sp.
    if n < 80 || info[0] != 1 {
        return None;
    }
    let word = |at: usize| u64::from_ne_bytes(info[at..at + 8].try_into().unwrap_or_default());
    let arch = u32::from_ne_bytes([info[4], info[5], info[6], info[7]]);
    let abi = if arch == AUDIT_ARCH_I386 {
        Abi::I386
    } else {
        Abi::X86_64
    };
    let call = SyscallCall {
        abi,
        nr: word(24),
        args: std::array::from_fn(|i| word(32 + 8 * i)),
    };
    Some(serde_json::json!({
        "abi": abi.as_str(),
        "nr": call.nr,
        "name": call.name(),
        "args": call.args,
        "at_entry": true,
        "executed": false,
        "state": "at syscall entry: not yet executed",
        "note": "stopped at the call's syscall-entry stop: the call has not run and runs on \
                 the next resume (continue or step). rax reads -ENOSYS until it returns, \
                 which is not a result; a write to rax is overwritten by the call's result. \
                 The arguments are the registers above: set_regs on them, or on orig_rax \
                 (the call number), changes the call that runs.",
    }))
}

/// ABI of the syscall a stopped thread entered the kernel with, and whether the stop is
/// a syscall entry/exit/seccomp stop. PTRACE_GET_SYSCALL_INFO (Linux 5.3+) gives the
/// arch at any stop; the bytes before the pc (`cd 80`, `int 0x80`) confirm or replace it,
/// read with the int3s in `shadow` as their original bytes: a breakpoint on the
/// `int 0x80` itself plants 0xCC over its `cd` (#631).
pub(super) fn syscall_stop_abi(tid: i32, rip: u64, shadow: &BTreeMap<u64, u8>) -> (Abi, bool) {
    let mut info = [0u8; 88];
    let n = unsafe {
        libc::ptrace(
            PTRACE_GET_SYSCALL_INFO,
            tid,
            info.len() as libc::c_ulong,
            info.as_mut_ptr() as *mut libc::c_void,
        )
    };
    let (arch_i386, at_syscall_stop) = if n >= 8 {
        let arch = u32::from_ne_bytes([info[4], info[5], info[6], info[7]]);
        (arch == AUDIT_ARCH_I386, matches!(info[0], 1..=3))
    } else {
        (false, false)
    };
    // A syscall instruction (`0f 05` or `cd 80`) ends at the pc of a thread stopped
    // inside the call: the kernel moves the pc back only when it restarts the call.
    let int80 = || {
        read_u64_unpatched(Pid::from_raw(tid), shadow, rip.wrapping_sub(2))
            .is_some_and(|w| w & 0xffff == 0x80cd)
    };
    let abi = if arch_i386 || int80() {
        Abi::I386
    } else {
        Abi::X86_64
    };
    (abi, at_syscall_stop)
}

pub(super) fn sys_regs(r: &libc::user_regs_struct) -> SysRegs {
    SysRegs {
        rax: r.rax,
        orig_rax: r.orig_rax,
        args64: [r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9],
        args32: [r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rbp],
    }
}

/// The syscall a stopped thread was blocked in, if its stop interrupted one.
pub(super) fn interrupted_syscall_of(
    tid: i32,
    regs: &libc::user_regs_struct,
    restart_block: Option<&SyscallCall>,
    shadow: &BTreeMap<u64, u8>,
) -> Option<syscalls::Interrupted> {
    let sys = sys_regs(regs);
    if !syscalls::may_be_interrupted(&sys) {
        return None;
    }
    let (abi, at_syscall_stop) = syscall_stop_abi(tid, regs.rip, shadow);
    syscalls::interrupted_syscall(&sys, abi, at_syscall_stop, restart_block)
}

/// The syscall a stopped thread was blocked in. A signal (our SIGSTOP) that interrupts
/// a sleeping syscall leaves `orig_rax` at the syscall number and `rax` at the call's
/// return value until the thread resumes: a kernel restart code for a call the kernel
/// restarts, `-EINTR` for one that returns EINTR to the program (epoll_wait, semop,
/// sigtimedwait, ...). Any other stop (user space, breakpoint, syscall boundary) is
/// `None`.
fn blocked_syscall(
    pid: i32,
    tid: i32,
    regs: &libc::user_regs_struct,
    resolver: Option<&Resolver>,
    restart_block: Option<&SyscallCall>,
    shadow: &BTreeMap<u64, u8>,
) -> Option<Value> {
    let interrupted = interrupted_syscall_of(tid, regs, restart_block, shadow)?;
    let call = &interrupted.call;
    let args = call.args;
    let name = call.name();
    let mut out = serde_json::json!({
        "abi": call.abi.as_str(),
        "nr": call.nr,
        "name": name,
        "args": args,
        "interrupted": true,
        "restart": interrupted.restart,
        "restarted": interrupted.restarted,
    });
    match name {
        Some("futex" | "futex_time64") => {
            out["futex"] = serde_json::json!({
                "uaddr": args[0],
                "op_name": futex_op_name(args[1]),
                "val": args[2] as u32,
                "uaddr_location": resolver.and_then(|r| r.label(args[0])),
            });
        }
        Some(
            "read" | "write" | "readv" | "writev" | "pread64" | "pwrite64" | "preadv" | "pwritev"
            | "preadv2" | "pwritev2" | "recvfrom" | "recvmsg" | "recvmmsg" | "sendto" | "sendmsg"
            | "sendmmsg" | "accept" | "accept4" | "connect" | "epoll_wait" | "epoll_pwait"
            | "epoll_pwait2" | "flock" | "fcntl" | "ioctl",
        ) => {
            let fd = args[0] as i32;
            let target = fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                .ok()
                .map(|p| p.display().to_string());
            out["fd"] = serde_json::json!({ "fd": fd, "target": target });
        }
        _ => {}
    }
    Some(out)
}

/// `FUTEX_WAIT_PRIVATE`, `FUTEX_WAIT_BITSET_PRIVATE|FUTEX_CLOCK_REALTIME`, ...
fn futex_op_name(op: u64) -> String {
    const CMDS: [&str; 14] = [
        "WAIT",
        "WAKE",
        "FD",
        "REQUEUE",
        "CMP_REQUEUE",
        "WAKE_OP",
        "LOCK_PI",
        "UNLOCK_PI",
        "TRYLOCK_PI",
        "WAIT_BITSET",
        "WAKE_BITSET",
        "WAIT_REQUEUE_PI",
        "CMP_REQUEUE_PI",
        "LOCK_PI2",
    ];
    const PRIVATE: u64 = 128;
    const CLOCK_REALTIME: u64 = 256;
    let cmd = op & !(PRIVATE | CLOCK_REALTIME);
    let mut name = match CMDS.get(cmd as usize) {
        Some(c) => format!("FUTEX_{c}"),
        None => format!("FUTEX_OP_{cmd}"),
    };
    if op & PRIVATE != 0 {
        name.push_str("_PRIVATE");
    }
    if op & CLOCK_REALTIME != 0 {
        name.push_str("|FUTEX_CLOCK_REALTIME");
    }
    name
}

/// Name, cpu, cpu time, context switches and blocked signals of one thread from
/// `/proc/<pid>/task/<tid>/{comm,stat,status}`. Every key is present; a value that
/// could not be read is `null` and its file is named in the second map with the error.
fn thread_run_stats(
    pid: i32,
    tid: i32,
) -> (
    serde_json::Map<String, Value>,
    serde_json::Map<String, Value>,
) {
    let dir = format!("/proc/{pid}/task/{tid}");
    let mut unavailable = serde_json::Map::new();
    let mut read = |file: &str| match fs::read_to_string(format!("{dir}/{file}")) {
        Ok(s) => Some(s),
        Err(e) => {
            unavailable.insert(file.into(), Value::String(e.to_string()));
            None
        }
    };
    let comm = read("comm");
    let stat = read("stat");
    let status = read("status");

    // Fields after the parenthesised comm, starting at field 3 (state).
    let stat_fields: Vec<u64> = stat
        .as_deref()
        .and_then(|s| s.rsplit_once(')'))
        .map(|(_, rest)| {
            rest.split_whitespace()
                .map(|f| f.parse().unwrap_or(0))
                .collect()
        })
        .unwrap_or_default();
    let stat_field = |n: usize| stat_fields.get(n - 3).copied();
    let ticks_per_sec = match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        t if t > 0 => t as u64,
        _ => 100,
    };
    let ticks_ms = |ticks: u64| ticks * 1000 / ticks_per_sec;
    let status_field = |key: &str| {
        status.as_deref()?.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            (k == key).then(|| v.trim().to_string())
        })
    };

    let mut stats = serde_json::Map::new();
    stats.insert(
        "name".into(),
        serde_json::json!(comm.map(|c| c.trim_end_matches('\n').to_string())),
    );
    stats.insert("cpu".into(), serde_json::json!(stat_field(39)));
    stats.insert(
        "utime_ms".into(),
        serde_json::json!(stat_field(14).map(ticks_ms)),
    );
    stats.insert(
        "stime_ms".into(),
        serde_json::json!(stat_field(15).map(ticks_ms)),
    );
    for key in ["voluntary_ctxt_switches", "nonvoluntary_ctxt_switches"] {
        let count = status_field(key).and_then(|v| v.parse::<u64>().ok());
        stats.insert(key.into(), serde_json::json!(count));
    }
    stats.insert(
        "sig_blocked".into(),
        serde_json::json!(status_field("SigBlk").map(|m| format!("0x{m}"))),
    );
    (stats, unavailable)
}
