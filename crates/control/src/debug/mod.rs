// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Linux ptrace + /proc session for the target process.

use crate::ir::IrGraph;
use crate::launch_env;
use crate::memory::{self, MemoryView};
use crate::siginfo::{self, SigInfo, SignalAction};
use crate::signals::{self, waitpid, Signal, WaitStatus};
use crate::symbols::{CfaReg, Location, Resolver, ScalarKind, SymbolCache};
use crate::syscalls::{self, Abi, SysRegs, SyscallCall};
use crate::target_output::OutputCapture;
use crate::threads::{self, SignalPolicy, Tasks};
use anyhow::{anyhow, bail, Context, Result};
use nix::errno::Errno;
use nix::sys::ptrace;
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod attach;
mod attach_stop;
mod breakpoints;
mod hit_log;
mod hwdebug;
mod leftover;
mod resume;
mod signal_ops;
mod step;
mod step_off;
mod stop_report;
mod tasks;
#[cfg(test)]
use self::attach::*;
#[cfg(test)]
pub(crate) use self::attach_stop::ATTACH_STOP_LIMIT_FOR;
use self::attach_stop::*;
pub use self::breakpoints::symbolic_spec;
use self::breakpoints::*;
pub use self::hit_log::HitLogQuery;
use self::hit_log::*;
use self::hwdebug::*;
pub use self::leftover::detach_stopped_leftovers;
use self::leftover::*;
use self::resume::*;
use self::signal_ops::*;
use self::step::*;
#[cfg(test)]
pub(crate) use self::tasks::ABANDON_WAIT;
use self::tasks::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapEntry {
    pub start: u64,
    pub end: u64,
    pub perms: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopReason {
    pub kind: String,
    pub signal: Option<String>,
    pub exit_code: Option<i32>,
    pub breakpoint_id: Option<u64>,
    /// Further breakpoint ids at the same address that would also stop here (#576).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also_hit: Option<Vec<u64>>,
    /// `symbol+0xoff (file:line)` of the stop pc, when symbols are available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Data watchpoint hit: address, length, old and new bytes, writing instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Value>,
    /// One trap hit several data watchpoints that stop here (a 16-byte store over two
    /// watched fields, #602): each one's `watch` detail, lowest id first. `watch` is the
    /// reported id's entry, the others' ids are in `also_hit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watches: Option<Vec<Value>>,
    /// Target stdout/stderr printed since the previous stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Thread that stopped (now the current thread for registers, backtrace, step).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<i32>,
    /// Number of threads, when the target has more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<usize>,
    /// Hits recorded by `action: "log"` breakpoints (and skipped by false conditions)
    /// during this continue; details via `hit_summary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged: Option<Value>,
    /// `kind: "timeout"`: the `timeout_ms` the caller passed and how long the call ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// `kind: "timeout"`: false when the target did not take the SIGSTOP within the
    /// grace period (uninterruptible sleep); it is still running and the next
    /// `continue` or `stop` waits for that stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<bool>,
    /// `kind: "timeout"`: threads that did not take their SIGSTOP within the grace
    /// period (uninterruptible sleep). They still run; the next `continue` or `stop`
    /// collects them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unstopped_tids: Option<Vec<i32>>,
    /// `kind: "timeout"`: `[{tid, state, pc_location}]` for every thread, to classify
    /// the hang without a `select_thread` + `backtrace` per thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_summary: Option<Value>,
    /// Hint linking a crash to the debugger, e.g. a software breakpoint planted inside
    /// the faulting instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Fork, vfork and exec events the target went through since the previous stop,
    /// oldest first, at most `PROC_EVENTS_PER_STOP` (#485).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<Value>>,
    /// Events after the first `PROC_EVENTS_PER_STOP`, counted by kind, not kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_dropped: Option<BTreeMap<String, u64>>,
    /// Threads the target created (clone events) since the previous stop; they are in
    /// `list_threads`, so they get no `events` row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads_created: Option<u64>,
    /// `kind: "signal"`: the stop's `siginfo_t`, `{signo, name, code, code_name, addr?,
    /// addr_hex?, sender_pid?, sender_uid?, timer_id?, errno?}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub siginfo: Option<Value>,
    /// The reported thread sits at the syscall-entry stop of a call it has not made yet
    /// (#636): `{abi, nr, name, args, at_entry, executed: false, state, note}`. Its rax
    /// reads -ENOSYS until the call runs on the next resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall_entry: Option<Value>,
    /// Breakpoints an exec in the target looked up again and planted in the new image
    /// (same id): `[{id, kind, spec, old_addr_hex, addr, addr_hex, location}]` (#543).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoints_reresolved: Option<Vec<Value>>,
    /// Breakpoints and watchpoints an exec removed: `[{id, kind, addr_hex, spec?,
    /// reason}]`. Nothing was planted for them in the new image (#543).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoints_dropped: Option<Vec<Value>>,
    /// A single-step landed on an armed software breakpoint site (#596): the hit was
    /// taken without a rewind, and `step` still evaluates conditions and log actions.
    #[serde(skip)]
    pub(crate) landed: bool,
    /// A watchpoint trap whose DR6 also names the hardware execute breakpoint on the
    /// instruction after the store (#607): that id first, then the software ids of a
    /// site there it merged. Counted already; still to be evaluated for the stop.
    #[serde(skip)]
    pub(crate) exec_hits: Vec<u64>,
}

/// Most process events one stop result carries; later ones only count as dropped.
const PROC_EVENTS_PER_STOP: usize = 32;

/// Process events absorbed while a target ran, held for its next stop result.
#[derive(Default)]
struct ProcEvents {
    rows: Vec<Value>,
    dropped: BTreeMap<&'static str, u64>,
    threads_created: u64,
    /// What execs did to the breakpoints (`rebind_breakpoints_at_exec`); not capped
    /// like `rows`, so a burst of forks never hides a dropped breakpoint.
    breakpoints_reresolved: Vec<Value>,
    breakpoints_dropped: Vec<Value>,
}

/// What `apply_signal_action` did, kept until the resume returns so a failed resume
/// can undo it.
pub struct AppliedSignal {
    pid: i32,
    tid: i32,
    /// The signal that was pending, and its siginfo when it was replaced.
    pending: Signal,
    /// It was withheld by the signal policy (`pass: false`), not set to be delivered.
    withheld: bool,
    original: Option<SigInfo>,
    /// It was a SIGSTOP someone else sent (`Task::foreign_stop`), with this siginfo.
    foreign_stop: Option<SigInfo>,
    /// `Task::resumes` when it was applied.
    resumes: u64,
    /// Pushed to `signal_events`.
    recorded: bool,
    /// `signal_action` of the tool result.
    pub event: Value,
}

/// Sanitizer option variables whose `detect_leaks` `launch` defaults to 0 (#473).
const LEAK_OPTION_VARS: [&str; 2] = ["ASAN_OPTIONS", "LSAN_OPTIONS"];

/// LeakSanitizer stops the world with its own ptrace, which fails while Petard is the
/// tracer, so an ASan target would end in a fatal LSan error instead of its real exit.
/// For each of `LEAK_OPTION_VARS` (the caller's `env`, else `inherited`): unset gets
/// `detect_leaks=0`, set without `detect_leaks` gets `:detect_leaks=0` appended, and an
/// explicit `detect_leaks` is kept. An explicit `detect_leaks=1` adds a warning and leaves
/// the other variable alone, since a default there would override the caller's choice.
/// Returns only the variables Petard set or changed, with their full new values.
fn sanitizer_env_defaults(
    env: &HashMap<String, String>,
    inherited: impl Fn(&str) -> Option<String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let effective: Vec<(&str, Option<String>)> = LEAK_OPTION_VARS
        .iter()
        .map(|key| (*key, env.get(*key).cloned().or_else(|| inherited(key))))
        .collect();
    let enabled: Vec<&str> = effective
        .iter()
        .filter(|(_, v)| v.as_deref().and_then(detect_leaks_flag) == Some(true))
        .map(|(key, _)| *key)
        .collect();
    if !enabled.is_empty() {
        let warning = format!(
            "{} sets detect_leaks=1: LeakSanitizer fails under ptrace; expect a fatal LSan error at exit",
            enabled.join(" and ")
        );
        return (BTreeMap::new(), vec![warning]);
    }
    let mut defaults = BTreeMap::new();
    for (key, value) in effective {
        let merged = match value.as_deref() {
            None | Some("") => "detect_leaks=0".to_string(),
            Some(v) if detect_leaks_flag(v).is_some() => continue,
            Some(v) => format!("{v}:detect_leaks=0"),
        };
        defaults.insert(key.to_string(), merged);
    }
    (defaults, Vec::new())
}

/// The last `detect_leaks` value in a sanitizer options string, if any. Sanitizers split
/// options on `:`, `,` and whitespace and read 1/true/yes as on.
fn detect_leaks_flag(options: &str) -> Option<bool> {
    options
        .split(|c: char| c == ':' || c == ',' || c.is_whitespace())
        .filter_map(|o| o.strip_prefix("detect_leaks="))
        .next_back()
        .map(|v| {
            matches!(
                v.trim_matches(|c| c == '"' || c == '\''),
                "1" | "true" | "yes"
            )
        })
}

struct TargetSlot {
    pid: Pid,
    binary: Option<String>,
    args: Vec<String>,
    breakpoints: HashMap<u64, Breakpoint>,
    /// Which breakpoint id owns each DR slot.
    hw_slots: [Option<u64>; HW_BREAKPOINT_SLOTS],
    next_bp_id: u64,
    /// Soft-BP id (and the thread sitting on it) whose original byte is restored.
    pending_rearm: Option<(u64, i32)>,
    /// Threads suspended in vfork whose child still shares this target's memory:
    /// software breakpoints stay lifted until each reports `PTRACE_EVENT_VFORK_DONE`.
    /// A thread that dies first (another thread's execve kills it without VFORK_DONE)
    /// stops counting once it leaves `tasks`, and the next resume re-plants.
    vforking: Vec<i32>,
    /// Every thread of the target and its ptrace state (all-stop).
    tasks: Tasks,
    /// A `continue` timed out before the target took its SIGSTOP: the target still runs
    /// and the next `continue` or `stop` waits for that stop instead of resuming.
    timeout_stop_unanswered: bool,
    /// stdout/stderr of a launched target (attach has none).
    output: Option<Arc<OutputCapture>>,
    /// Environment variables `launch` set or changed (sanitizer defaults, #473).
    env_defaults: BTreeMap<String, String>,
    stop_at_exit: StopAtExit,
    /// Exit status, tid and pc recorded at the `exiting` stop (#490), kept on the IR
    /// process node through `exited`.
    final_state: Option<Value>,
    /// The exit stop that ends the process has been picked (reported or held): any
    /// later exit stop is one thread's (#490).
    process_exit_claimed: bool,
    /// `ADDR_NO_RANDOMIZE` in the target's persona at launch/attach (#496).
    aslr_disabled: Option<bool>,
    /// `force_return` calls on this target (#481), kept on the IR process node as evidence
    /// (the last `MAX_PROCESS_EVENTS`).
    forced_returns: Vec<Value>,
    /// Fatal signals the agent suppressed or replaced (`continue {signal}`), changes of
    /// `signal_policy` and signals sent with `send_signal` (#489), kept as evidence on
    /// the IR process node (the last `MAX_PROCESS_EVENTS`).
    signal_events: Vec<Value>,
    /// Which signals stop `continue` and which are delivered (`signal_policy`, #489).
    /// Every launch or attach starts from the defaults.
    signal_policy: SignalPolicy,
}

impl TargetSlot {
    /// True while a live thread waits on a vfork child that shares the memory.
    fn int3_lifted(&self) -> bool {
        self.vforking.iter().any(|&t| self.tasks.contains(t))
    }

    /// The task to reach the process's memory through (`process_vm_*`, `/proc/<tid>/mem`
    /// and `maps`, PTRACE_PEEK/POKE): one in a ptrace stop, the current thread first,
    /// else a live running one. A leader that ended before the others (`pthread_exit`,
    /// or killed first by a worker's `exit_group`) stays a zombie without memory until
    /// the last thread ends (#570), so it cannot be assumed. PTRACE_POKEDATA needs a
    /// ptrace-stopped tracee: the running-thread fallback serves reads only, and a write
    /// through it fails with ESRCH.
    fn mem_task(&self) -> Pid {
        let leader = self.pid.as_raw();
        let mut order = vec![self.tasks.current, leader];
        order.extend(self.tasks.tids());
        let in_ptrace_stop = |t: &&i32| {
            self.tasks.get(**t).is_some_and(|x| x.stopped) && task_state(**t) == Some('t')
        };
        let live = |t: &&i32| {
            self.tasks.get(**t).is_some_and(|x| !x.dying())
                && !matches!(task_state(**t), None | Some('Z' | 'X'))
        };
        let via = order.iter().find(in_ptrace_stop);
        Pid::from_raw(*via.or_else(|| order.iter().find(live)).unwrap_or(&leader))
    }

    /// Enabled software breakpoint ids at `addr`, lowest first. They share one int3
    /// site (#576): a hit there counts for each, every id's condition and action is
    /// evaluated, the lowest stopping id is reported, and the int3 stays while any id
    /// does.
    fn software_ids_at(&self, addr: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .breakpoints
            .values()
            .filter(|b| b.addr == addr && b.enabled && b.original.is_some())
            .map(|b| b.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// DR7 enable bits (local and global) of the enabled hardware execute breakpoints
    /// at `addr`.
    fn hw_exec_enables_at(&self, addr: u64) -> u64 {
        self.breakpoints
            .values()
            .filter(|b| b.addr == addr && b.enabled)
            .filter(|b| matches!(b.kind, BreakpointKind::Hardware))
            .filter_map(|b| b.hw_slot)
            .fold(0, |mask, hw| mask | (0b11u64 << (2 * hw)))
    }

    /// Ids of the enabled hardware execute breakpoints at `addr`, lowest first.
    fn hw_exec_ids_at(&self, addr: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .breakpoints
            .values()
            .filter(|b| b.addr == addr && b.enabled && b.hw_slot.is_some())
            .filter(|b| matches!(b.kind, BreakpointKind::Hardware))
            .map(|b| b.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The DR6 B0..B3 bits of the slots holding an enabled data watchpoint.
    fn watch_dr6_bits(&self) -> u64 {
        self.breakpoints
            .values()
            .filter(|b| b.enabled && matches!(b.kind, BreakpointKind::Watch { .. }))
            .filter_map(|b| b.hw_slot)
            .fold(0, |mask, hw| mask | (1u64 << hw))
    }

    /// The DR6 B0..B3 bits of the slots holding an enabled hardware execute breakpoint
    /// at `addr`.
    fn hw_exec_dr6_bits_at(&self, addr: u64) -> u64 {
        self.breakpoints
            .values()
            .filter(|b| b.addr == addr && b.enabled)
            .filter(|b| matches!(b.kind, BreakpointKind::Hardware))
            .filter_map(|b| b.hw_slot)
            .fold(0, |mask, hw| mask | (1u64 << hw))
    }

    /// The program byte under the int3 a software breakpoint already planted at `addr`.
    /// A second breakpoint there must not read that int3 as program text (#576).
    fn planted_original(&self, addr: u64) -> Option<u8> {
        self.breakpoints
            .values()
            .filter(|b| b.addr == addr)
            .find_map(|b| b.original)
    }
}

/// Which PTRACE_EVENT_EXIT stops `continue` reports (#490).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAtExit {
    /// One stop when the whole process ends: `exit_group` (and so `exit()`), a fatal
    /// signal, or the last thread leaving. A thread that ends alone (`pthread_exit`,
    /// the leader's too) or is killed by another thread's `exit_group` or `execve` does
    /// not stop.
    Process,
    /// The process stop plus one `thread_exiting` stop per thread that ends by itself
    /// (`pthread_exit`) or by the fatal signal that ends the process.
    Threads,
    Never,
}

impl StopAtExit {
    pub fn parse(value: Option<&str>, default: StopAtExit) -> Result<StopAtExit> {
        match value {
            None => Ok(default),
            Some("process") => Ok(StopAtExit::Process),
            Some("threads") => Ok(StopAtExit::Threads),
            Some("never") => Ok(StopAtExit::Never),
            Some(other) => bail!("stop_at_exit must be process, threads or never, not {other:?}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StopAtExit::Process => "process",
            StopAtExit::Threads => "threads",
            StopAtExit::Never => "never",
        }
    }

    fn ptrace_options(self, base: ptrace::Options) -> ptrace::Options {
        match self {
            StopAtExit::Never => base,
            _ => base | ptrace::Options::PTRACE_O_TRACEEXIT,
        }
    }
}

/// Human interrupt for a target that is inside `PTRACE_CONT`.
///
/// `cont` holds the `AppState` lock while it blocks in `waitpid`, so the surface
/// must reach the running pid without that lock. This gate has its own tiny mutex,
/// never held across a wait. `kill(SIGSTOP)` is legal from any thread, unlike
/// ptrace requests, which only the tracer thread may issue.
///
/// An interrupt can race a breakpoint hit: the SIGSTOP is then still queued when
/// `cont` returns. Such signals are recorded as stale per pid and swallowed the
/// next time the target is resumed, so a later `continue` or `step` never stops
/// on a SIGSTOP nobody asked for.
#[derive(Default)]
pub struct InterruptGate {
    inner: Mutex<GateInner>,
}

#[derive(Default)]
struct GateInner {
    running: Option<i32>,
    pending: u32,
    stale: HashMap<i32, u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted {
    pub pid: Option<i32>,
    pub was_running: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum StopDisposition {
    Interrupted,
    Stale,
    Normal,
}

impl InterruptGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// SIGSTOP the pid currently inside `PTRACE_CONT`, if any.
    pub fn interrupt(&self) -> Result<Interrupted> {
        let mut g = self.lock();
        let Some(pid) = g.running else {
            return Ok(Interrupted {
                pid: None,
                was_running: false,
            });
        };
        match signals::kill(Pid::from_raw(pid), Signal::SIGSTOP) {
            Ok(()) => {
                g.pending += 1;
                Ok(Interrupted {
                    pid: Some(pid),
                    was_running: true,
                })
            }
            Err(Errno::ESRCH) => Ok(Interrupted {
                pid: Some(pid),
                was_running: false,
            }),
            Err(e) => Err(anyhow!("SIGSTOP {pid}: {e}")),
        }
    }

    #[cfg(test)]
    pub fn running_pid(&self) -> Option<i32> {
        self.lock().running
    }

    fn enter(&self, pid: i32) {
        self.lock().running = Some(pid);
    }

    fn leave_locked(g: &mut GateInner, pid: i32) {
        g.running = None;
        if g.pending > 0 {
            *g.stale.entry(pid).or_default() += g.pending;
            g.pending = 0;
        }
    }

    fn leave(&self, pid: i32) {
        Self::leave_locked(&mut self.lock(), pid);
    }

    fn on_stop(&self, pid: i32, sigstop: bool) -> StopDisposition {
        let mut g = self.lock();
        if sigstop && g.pending > 0 {
            g.pending -= 1;
            Self::leave_locked(&mut g, pid);
            return StopDisposition::Interrupted;
        }
        if sigstop {
            if let Some(n) = g.stale.get_mut(&pid).filter(|n| **n > 0) {
                *n -= 1;
                return StopDisposition::Stale;
            }
        }
        Self::leave_locked(&mut g, pid);
        StopDisposition::Normal
    }

    /// A SIGCONT was generated for `pid`: it discarded every pending SIGSTOP, the
    /// interrupt ones still owed as stale among them, so none is waited for any more.
    fn sigstops_discarded(&self, pid: i32) {
        self.lock().stale.remove(&pid);
    }

    fn forget(&self, pid: i32) {
        let mut g = self.lock();
        g.stale.remove(&pid);
        if g.running == Some(pid) {
            g.running = None;
            g.pending = 0;
        }
    }
}

pub struct DebugSession {
    targets: std::collections::BTreeMap<i32, TargetSlot>,
    active_pid: Option<i32>,
    gate: Arc<InterruptGate>,
    memory: Arc<MemoryView>,
    pub ir: IrGraph,
    symbols: SymbolCache,
    /// Output of the most recent launched target, kept after it exits for `read_output`.
    last_output: Option<(i32, Arc<OutputCapture>)>,
    hit_log: HitLog,
    /// The last run's log once a new launch/attach replaced it, if it had hits.
    previous_hit_log: Option<HitLog>,
    /// Logs of other live targets while another is selected, by pid: each target keeps
    /// its own counts across `select_target`.
    parked_hit_logs: HashMap<i32, HitLog>,
    /// `CLOCK_MONOTONIC` of the stop being reported and whether it was a held one.
    last_stop_at: (u64, bool),
    /// Fork/vfork/exec/clone events per target pid, drained into the next stop result.
    /// Kept outside `TargetSlot` so the exit stop still carries them.
    proc_events: HashMap<i32, ProcEvents>,
}

impl DebugSession {
    pub fn new() -> Self {
        Self {
            targets: std::collections::BTreeMap::new(),
            active_pid: None,
            gate: Arc::new(InterruptGate::default()),
            memory: Arc::new(MemoryView::default()),
            ir: IrGraph::new(),
            symbols: SymbolCache::default(),
            last_output: None,
            hit_log: HitLog::default(),
            previous_hit_log: None,
            parked_hit_logs: HashMap::new(),
            last_stop_at: (0, false),
            proc_events: HashMap::new(),
        }
    }

    pub fn interrupt_gate(&self) -> Arc<InterruptGate> {
        Arc::clone(&self.gate)
    }

    /// Tests only: queue a SIGSTOP of Petard's to `tid`, stopped, as `stop_other_tasks`
    /// leaves one when the thread takes a trap the moment it is sent (the synchronous
    /// trap is dequeued first and the SIGSTOP stays queued behind it).
    #[cfg(test)]
    pub(crate) fn queue_own_sigstop_for_test(&mut self, tid: i32) {
        let tgid = self.active_pid.expect("a target");
        // SAFETY: tgkill takes plain integers.
        unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, libc::SIGSTOP) };
        let task = self.active_slot_mut().unwrap().tasks.get_mut(tid).unwrap();
        task.sigstop_pending = true;
    }

    pub fn memory_view(&self) -> Arc<MemoryView> {
        Arc::clone(&self.memory)
    }

    fn active_slot(&self) -> Result<&TargetSlot> {
        let pid = self
            .active_pid
            .ok_or_else(|| anyhow!("no target process; call launch or attach first"))?;
        self.targets
            .get(&pid)
            .ok_or_else(|| anyhow!("active target {pid} missing from session"))
    }

    fn active_slot_mut(&mut self) -> Result<&mut TargetSlot> {
        let pid = self
            .active_pid
            .ok_or_else(|| anyhow!("no target process; call launch or attach first"))?;
        self.targets
            .get_mut(&pid)
            .ok_or_else(|| anyhow!("active target {pid} missing from session"))
    }

    pub fn active_pid(&self) -> Option<i32> {
        self.active_pid
    }

    /// Display name for the active target (basename of binary / resolved exe).
    pub fn active_program(&self) -> Option<String> {
        let slot = self.active_slot().ok()?;
        let raw = slot.binary.as_deref().unwrap_or("");
        if raw.is_empty() {
            return Some(format!("pid:{}", slot.pid.as_raw()));
        }
        let path = Path::new(raw);
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(raw)
            .to_string();
        Some(name)
    }

    pub fn list_targets(&self) -> serde_json::Value {
        let targets: Vec<_> = self
            .targets
            .values()
            .map(|t| {
                serde_json::json!({
                    "pid": t.pid.as_raw(),
                    "parent_pid": parent_pid(t.pid.as_raw()),
                    "binary": t.binary,
                    "args": t.args,
                    "active": Some(t.pid.as_raw()) == self.active_pid,
                    "breakpoints": t.breakpoints.len(),
                })
            })
            .collect();
        serde_json::json!({
            "active_pid": self.active_pid,
            "count": targets.len(),
            "targets": targets,
        })
    }

    pub fn select_target(&mut self, pid: i32) -> Result<serde_json::Value> {
        if !self.targets.contains_key(&pid) {
            bail!("unknown target pid {pid}; call list_targets");
        }
        self.active_pid = Some(pid);
        self.switch_hit_log(pid);
        let via = self.targets[&pid].mem_task().as_raw();
        if let Ok(regions) = memory::read_regions(via) {
            self.memory.refresh_regions(pid, via, regions);
        }
        let process_id = self.sync_ir_process("stopped");
        self.refresh_threads_ir(&process_id)?;
        Ok(serde_json::json!({
            "ok": true,
            "active_pid": pid,
            "process_id": process_id,
        }))
    }

    pub fn list_threads(&mut self) -> Result<serde_json::Value> {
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
                    "pc_location": pc.and_then(|pc| resolver.as_ref()?.label(pc)),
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
                let (stats, mut unavailable) = thread_run_stats(pid.as_raw(), *tid);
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

    fn refresh_threads_ir(&mut self, process_id: &str) -> Result<()> {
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

    /// Launch `binary` under ptrace in `cwd` (the project root when the caller has one).
    /// A relative `binary` resolves against `cwd`; stdout/stderr are captured. With
    /// `aslr` false the target runs with `ADDR_NO_RANDOMIZE` (gdb's default).
    pub fn launch(
        &mut self,
        binary: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        aslr: bool,
        stop_at_exit: StopAtExit,
    ) -> Result<serde_json::Value> {
        // Phase 3: allow multiple live targets; new launch becomes active.
        self.sweep_dead_targets();
        let resolved = match cwd {
            Some(dir) if Path::new(binary).is_relative() => dir.join(binary),
            _ => Path::new(binary).to_path_buf(),
        };
        if !resolved.exists() {
            bail!(
                "binary not found: {}{}",
                resolved.display(),
                cwd.map(|d| format!(" (relative paths resolve against {})", d.display()))
                    .unwrap_or_default()
            );
        }
        let binary = resolved.to_string_lossy().into_owned();
        let (env_defaults, warnings) = sanitizer_env_defaults(env, |k| std::env::var(k).ok());

        // Use Command::pre_exec (runs in the child after fork) so we never
        // call fork() directly from the multithreaded tokio runtime.
        let mut cmd = Command::new(&binary);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .envs(env_defaults.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut persona_pipe = launch_env::PersonaPipe::new().context("persona pipe")?;
        let report_fd = persona_pipe.child_fd();
        unsafe {
            cmd.pre_exec(move || {
                ptrace::traceme().map_err(std::io::Error::other)?;
                launch_env::apply_in_child(aslr, report_fd);
                Ok(())
            });
        }
        let spawned = cmd.spawn();
        persona_pipe.close_write();
        let mut child_proc = spawned.context("spawn target under ptrace")?;
        let child = Pid::from_raw(child_proc.id() as i32);
        let output = OutputCapture::spawn(child_proc.stdout.take(), child_proc.stderr.take());
        // Drop Child without waiting; we own the process via ptrace.
        std::mem::forget(child_proc);
        let binary = binary.as_str();

        let status = wait_for_stop(child).inspect_err(|_| {
            self.forget_pid(child.as_raw(), "launch_wait_failed");
        })?;
        if matches!(
            status,
            WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)
        ) {
            self.note_process_gone(child, &status);
            bail!("target exited during launch: {status:?}");
        }
        ptrace::setoptions(
            child,
            stop_at_exit.ptrace_options(
                ptrace::Options::PTRACE_O_TRACEEXEC
                    | ptrace::Options::PTRACE_O_EXITKILL
                    | ptrace::Options::PTRACE_O_TRACESYSGOOD
                    | ptrace::Options::PTRACE_O_TRACECLONE
                    | ptrace::Options::PTRACE_O_TRACEFORK
                    | ptrace::Options::PTRACE_O_TRACEVFORK
                    | ptrace::Options::PTRACE_O_TRACEVFORKDONE,
            ),
        )
        .context("setoptions")?;

        let raw = child.as_raw();
        let persona = launch_env::read_personality(raw);
        let aslr_fields = launch_env::aslr_report(aslr, persona, persona_pipe.failure());
        let aslr_disabled = aslr_fields.get("aslr_disabled").and_then(Value::as_bool);
        self.symbols.forget_process(raw);
        self.proc_events.remove(&raw);
        let mut tasks = Tasks::new(raw);
        tasks.petard_pid = petard_pid_seen_by(raw);
        self.targets.insert(
            raw,
            TargetSlot {
                pid: child,
                binary: Some(binary.to_string()),
                args: args.to_vec(),
                breakpoints: HashMap::new(),
                hw_slots: [None; HW_BREAKPOINT_SLOTS],
                next_bp_id: 1,
                pending_rearm: None,
                vforking: Vec::new(),
                tasks,
                timeout_stop_unanswered: false,
                output: Some(Arc::clone(&output)),
                env_defaults: env_defaults.clone(),
                stop_at_exit,
                final_state: None,
                process_exit_claimed: false,
                aslr_disabled,
                forced_returns: Vec::new(),
                signal_events: Vec::new(),
                signal_policy: SignalPolicy::default(),
            },
        );
        self.last_output = Some((raw, output));
        self.active_pid = Some(raw);
        self.mem_launched(raw, "launch");
        self.start_hit_log(raw, "launch");
        let process_id = self.sync_ir_process("stopped");
        let maps = self.maps().map_err(|e| self.escalate_gone(e))?;
        self.sync_ir_maps(&maps, &process_id);
        let _ = self.refresh_threads_ir(&process_id);
        let mut result = serde_json::json!({
            "pid": raw,
            "binary": binary,
            "cwd": cwd.map(|d| d.display().to_string()),
            "maps": maps,
            "active_pid": raw,
            "target_count": self.targets.len(),
            "env_defaults": env_defaults,
            "stop_at_exit": stop_at_exit.name(),
            "auxv_random": self.auxv_random(child),
            "env_digest": launch_env::env_digest(raw),
        });
        let mut warnings = warnings;
        if let Some(err) = aslr_fields.get("aslr_error").and_then(Value::as_str) {
            warnings.push(err.to_string());
        }
        if let Some(obj) = result.as_object_mut() {
            obj.extend(aslr_fields);
        }
        if !warnings.is_empty() {
            result["warnings"] = serde_json::json!(warnings);
        }
        Ok(result)
    }

    /// Kill all live targets and clear the session.
    pub fn reset(&mut self) -> Result<serde_json::Value> {
        let pids: Vec<i32> = self.targets.keys().copied().collect();
        for &pid in &pids {
            if let Some(slot) = self.targets.get(&pid) {
                restore_slot_originals(slot);
            }
            let p = Pid::from_raw(pid);
            let others: Vec<i32> = self
                .targets
                .get(&pid)
                .map(|s| s.tasks.tids().into_iter().filter(|t| *t != pid).collect())
                .unwrap_or_default();
            // A process already exiting (parked at its `exiting` stop, #490) drops this
            // SIGKILL: its tasks only end once resumed, which `reap_killed` does. The
            // leader's death is only reported once every traced thread is reaped.
            let leader_traced = self
                .targets
                .get(&pid)
                .is_some_and(|s| s.tasks.leader_traced());
            let _ = signals::kill(p, Signal::SIGKILL);
            for tid in others {
                reap_killed(Pid::from_raw(tid));
            }
            // A leader that had exited before the attach is not ours to reap (#593).
            if leader_traced {
                reap_killed(p);
                let _ = signals::detach(p, None);
            }
            self.forget_pid(pid, "reset");
        }
        self.active_pid = None;
        self.ir.clear_session_runtime();
        Ok(serde_json::json!({ "ok": true, "killed": pids }))
    }

    #[allow(dead_code)]
    pub fn read_memory(&mut self, addr: u64, len: usize) -> Result<serde_json::Value> {
        let (val, _, _) = self.read_memory_for_op(addr, len, None)?;
        Ok(val)
    }

    /// Reads memory and records a single `op_id`-keyed IR `AddressRange` node with SHA-256 digest.
    pub fn read_memory_for_op(
        &mut self,
        addr: u64,
        len: usize,
        op_id: Option<&str>,
    ) -> Result<(serde_json::Value, Vec<u8>, String)> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        if len == 0 || len > 1024 * 1024 {
            bail!("len must be 1..=1048576");
        }
        let snap = self.memory.get(pid.as_raw());
        let shadow = snap
            .as_ref()
            .map(|t| t.bp_shadow.clone())
            .unwrap_or_default();
        let mut buf = vec![0u8; len];
        let (holes, masked) = match read_proc_mem(via, addr, &mut buf) {
            Ok(()) => (
                Vec::new(),
                crate::memory::source::mask_breakpoints(addr, &mut buf, &shadow),
            ),
            Err(e) => {
                let regions = snap.map(|t| t.regions).unwrap_or_default();
                let chunk = crate::memory::source::ProcPtraceSource::read(
                    via.as_raw(),
                    addr,
                    len,
                    &regions,
                    &shadow,
                );
                if chunk.fully_unreadable() {
                    return Err(self.escalate_gone(e));
                }
                buf = chunk.bytes;
                (chunk.holes, chunk.masked)
            }
        };
        let digest = crate::memory::ledger::sha256_hex(&buf);
        let process_id = self.ir.process_node_id();
        let node_id = self.ir.record_memory_op_with_meta(
            addr,
            len,
            "read_memory",
            process_id.as_deref(),
            &crate::ir::MemoryOpIrMeta {
                op_id,
                bytes_digest: Some(&digest),
                before_digest: None,
                after_digest: None,
                truncated: len > crate::memory::ledger::PAYLOAD_BYTE_CAP,
            },
        );
        let val = serde_json::json!({
            "addr": addr,
            "len": len,
            "data_hex": hex::encode(&buf),
            "holes": holes,
            "masked_breakpoints": masked,
        });
        Ok((val, buf, node_id))
    }

    /// Best-effort read of `before` bytes right before `write_memory`, without mutating IR or view.
    pub fn read_raw_bytes_for_ledger(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        if len == 0 || len > 1024 * 1024 {
            return None;
        }
        let via = self.mem_pid().ok()?;
        let mut buf = vec![0u8; len];
        read_proc_mem(via, addr, &mut buf).ok()?;
        // Armed int3s are ours, not the target's: record the original bytes, so reverting a
        // patch from this "before" image never writes 0xCC back as program text.
        if let Ok(slot) = self.active_slot() {
            let end = addr.saturating_add(len as u64);
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original {
                    if bp.addr >= addr && bp.addr < end {
                        let i = (bp.addr - addr) as usize;
                        if buf[i] == 0xCC {
                            buf[i] = original;
                        }
                    }
                }
            }
        }
        Some(buf)
    }

    #[allow(dead_code)]
    pub fn write_memory(&mut self, addr: u64, data_hex: &str) -> Result<serde_json::Value> {
        let (val, _, _) = self.write_memory_for_op(addr, data_hex, None, None)?;
        Ok(val)
    }

    /// Writes memory and records a single `op_id`-keyed IR `Patch` node with before/after digests.
    pub fn write_memory_for_op(
        &mut self,
        addr: u64,
        data_hex: &str,
        op_id: Option<&str>,
        before_bytes: Option<&[u8]>,
    ) -> Result<(serde_json::Value, Vec<u8>, String)> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        self.refuse_at_exit_stop("write_memory", false)?;
        let data = hex::decode(data_hex).context("data must be hex")?;
        if data.is_empty() || data.len() > 1024 * 1024 {
            bail!("data length must be 1..=1048576");
        }
        write_proc_mem(via, addr, &data).map_err(|e| self.escalate_gone(e))?;
        let rearmed = self.keep_breakpoints_armed(via, addr, &data)?;
        self.memory.wrote(pid.as_raw(), None);
        let before_digest = before_bytes.map(crate::memory::ledger::sha256_hex);
        let after_digest = crate::memory::ledger::sha256_hex(&data);
        let process_id = self.ir.process_node_id();
        let node_id = self.ir.record_memory_op_with_meta(
            addr,
            data.len(),
            "write_memory",
            process_id.as_deref(),
            &crate::ir::MemoryOpIrMeta {
                op_id,
                bytes_digest: None,
                before_digest: before_digest.as_deref(),
                after_digest: Some(&after_digest),
                truncated: data.len() > crate::memory::ledger::PAYLOAD_BYTE_CAP
                    || before_bytes
                        .is_some_and(|b| b.len() > crate::memory::ledger::PAYLOAD_BYTE_CAP),
            },
        );
        let mut val = serde_json::json!({ "ok": true, "addr": addr, "len": data.len() });
        if !rearmed.is_empty() {
            val["breakpoints_kept"] = serde_json::json!(rearmed);
            val["note"] = serde_json::json!(
                "The write covered software breakpoints: they stay armed over the new bytes, which they restore when removed."
            );
        }
        Ok((val, data, node_id))
    }

    /// A write over software breakpoints replaced their int3: adopt the written byte as
    /// each one's original (so removing it restores the patch, not the stale byte) and put
    /// the int3 back unless that breakpoint is the one currently stepped over. Returns the
    /// ids kept armed.
    fn keep_breakpoints_armed(&mut self, via: Pid, addr: u64, data: &[u8]) -> Result<Vec<u64>> {
        let end = addr.saturating_add(data.len() as u64);
        let slot = self.active_slot_mut()?;
        let stepping = slot.pending_rearm.map(|(id, _)| id);
        let mut kept = Vec::new();
        let mut rewrite = Vec::new();
        for bp in slot.breakpoints.values_mut() {
            if bp.original.is_none() || bp.addr < addr || bp.addr >= end {
                continue;
            }
            // Writing an int3 over a breakpoint is not new program text: keep the original.
            let written = data[(bp.addr - addr) as usize];
            if written != 0xCC {
                bp.original = Some(written);
            }
            if bp.enabled && stepping != Some(bp.id) {
                rewrite.push(bp.addr);
            }
            kept.push(bp.id);
        }
        if !self.int3_lifted() {
            for at in rewrite {
                write_proc_mem(via, at, &[0xCC]).map_err(|e| self.escalate_gone(e))?;
            }
        }
        if !kept.is_empty() {
            self.sync_ir_breakpoints();
        }
        kept.sort_unstable();
        Ok(kept)
    }

    pub fn get_regs(&mut self) -> Result<serde_json::Value> {
        self.require_live_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let pc_location = regs
            .get("rip")
            .and_then(Value::as_u64)
            .and_then(|rip| self.resolver().ok()?.label(rip));
        let mut out =
            serde_json::json!({ "regs": regs, "pc_location": pc_location, "tid": tid.as_raw() });
        // At a syscall-entry stop rax is no result yet (#636): say what the thread is at.
        if let Some(entry) = syscall_entry_of(tid.as_raw()) {
            out["syscall_entry"] = entry;
        }
        Ok(out)
    }

    /// Refuse a state-changing `tool` at an exit stop (#556): the exit cannot be
    /// cancelled, so a write there would only be lost. At the process's `exiting` stop
    /// every write is refused; at one thread's exit stop (`thread_exiting`, or a thread
    /// killed by another's `exit_group`) only writes to that thread's registers
    /// (`thread_regs`), since memory stays shared with the threads that live on.
    fn refuse_at_exit_stop(&self, tool: &str, thread_regs: bool) -> Result<()> {
        let slot = self.active_slot()?;
        let exiting = slot
            .tasks
            .tids()
            .into_iter()
            .find(|&t| slot.tasks.get(t).is_some_and(|x| x.exiting && x.group_exit));
        if let Some(tid) = exiting {
            bail!(
                "the process is at its exiting stop (thread {tid}): the exit cannot be cancelled, so {tool} would change nothing. Reads still work; continue to let the exit finish, or launch again to rerun"
            );
        }
        let current = slot.tasks.current;
        if thread_regs
            && slot
                .tasks
                .get(current)
                .is_some_and(|t| t.exiting || t.exit_seen)
        {
            bail!(
                "thread {current} is at its exit stop: its exit cannot be cancelled, so {tool} would change nothing. Reads still work; select_thread another thread, or continue"
            );
        }
        Ok(())
    }

    pub fn set_regs(&mut self, regs: &serde_json::Value) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        self.refuse_at_exit_stop("set_regs", true)?;
        let tid = self.current_tid()?;
        set_user_regs(tid, regs).map_err(|e| self.escalate_gone(e))?;
        let now = get_user_regs(tid).ok().map(|r| (tid.as_raw(), r));
        self.memory.wrote(pid.as_raw(), now);
        let mut out = serde_json::json!({ "ok": true });
        // A call not yet run overwrites rax with its result (#636).
        if let Some(entry) = syscall_entry_of(tid.as_raw()) {
            if regs.get("rax").is_some() {
                out["note"] = serde_json::json!(
                    "the thread is at a syscall-entry stop: the call has not run yet, and its \
                     result will overwrite rax; set orig_rax or the argument registers to change \
                     the call"
                );
            }
            out["syscall_entry"] = entry;
        }
        Ok(out)
    }

    /// `force_return` (#481): pop frames `0..=frame` of the current thread as if the
    /// function in `frame` returned now, with `rax` (and `rdx`, `xmm0`) set to the chosen
    /// value. The caller's pc, sp and callee-saved registers come from `.eh_frame` (at a
    /// function's first instruction without CFI, from `[rsp]`); no frame pointer is
    /// assumed. A pop that cannot restore every callee-saved register is refused as
    /// `unsafe_pop` unless `force`. The skipped code does not run.
    pub fn force_return(&mut self, req: &ForceReturn) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        self.refuse_at_exit_stop("force_return", true)?;
        let tid = self.current_tid()?;
        let raw_tid = tid.as_raw();
        if req.frame >= 256 {
            bail!(
                "frame {} is past the 256 frames backtrace numbers",
                req.frame
            );
        }
        {
            let slot = self.active_slot()?;
            if slot.timeout_stop_unanswered {
                bail!("the target is still running (a continue timed out before it stopped): collect the stop with stop or continue {{timeout_ms}} first");
            }
            match slot.tasks.get(raw_tid) {
                None => bail!("thread {raw_tid} is not traced"),
                Some(t) if !t.stopped => bail!(
                    "thread {raw_tid} is not stopped: stop the target (stop or continue {{timeout_ms}}) first"
                ),
                Some(t) if t.held.is_some() => bail!(
                    "thread {raw_tid} has a stop that was not reported yet: continue or step reports it first"
                ),
                Some(_) => {}
            }
        }
        if let Some(features) = shadow_stack_features(raw_tid) {
            bail!(
                "thread {raw_tid} runs with a user shadow stack (x86_Thread_features: {features}): \
                 popping a frame without ret would fault at the caller's next ret"
            );
        }
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (old_pc, old_sp) = (reg("rip"), reg("rsp"));
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let mut pop = plan_frame_pop(&resolver, &read_u64, &regs, req.frame)
            .map_err(|why| anyhow!("cannot pop frame {}: {why}", req.frame))?;
        // Only scalar, {rax, rdx} and xmm0 returns are filled in: an sret or x87 return
        // is refused like an unrestorable register; an unknown return type is a warning.
        let &(top_depth, top_pc, _, _) = pop.popped.last().expect("at least one popped frame");
        let mut warnings = Vec::new();
        let gave_int = req.rax.is_some() || req.rdx.is_some();
        let (issue, float_width) =
            return_type_issue(&resolver, top_pc, top_depth, gave_int, req.float.as_ref());
        match issue {
            Some(ReturnIssue::Unsafe(why)) => pop.unsafe_reasons.push(why),
            Some(ReturnIssue::Warn(why)) => warnings.push(why),
            None => {}
        }
        if !pop.unsafe_reasons.is_empty() && !req.force {
            bail!(
                "unsafe_pop: {}. Pass force: true to pop anyway; registers the unwinder cannot \
                 restore keep their current values",
                pop.unsafe_reasons.join("; ")
            );
        }

        // Write the caller's registers and the return value, then xmm0. orig_rax = -1 so
        // a thread stopped inside an interrupted syscall does not restart it at the new pc.
        let mut new_regs = serde_json::json!({
            "rip": pop.rip,
            "rsp": pop.rsp,
            "orig_rax": u64::MAX,
        });
        for (name, v) in crate::symbols::CALLEE_SAVED.iter().zip(pop.callee) {
            new_regs[*name] = serde_json::json!(v);
        }
        if let Some(rax) = req.rax {
            new_regs["rax"] = serde_json::json!(rax);
        }
        if let Some(rdx) = req.rdx {
            new_regs["rdx"] = serde_json::json!(rdx);
        }
        set_user_regs(tid, &new_regs).map_err(|e| self.escalate_gone(e))?;
        if let Some(f) = &req.float {
            if let Err(e) = set_xmm0(tid, f.bits(float_width)) {
                // Put the frame back so a failed call changes nothing.
                let _ = set_user_regs(tid, &regs);
                return Err(self.escalate_gone(e));
            }
        }

        // The thread sat on a breakpoint whose original byte is restored for its step-off.
        // It leaves that address now, so the int3 goes back without a step.
        let mut rearmed = None;
        let replant = {
            let slot = self.active_slot_mut()?;
            match slot.pending_rearm {
                Some((bp_id, t)) if t == raw_tid => {
                    let bp = slot.breakpoints.get(&bp_id);
                    match bp.map(|b| (b.addr, b.enabled && b.original.is_some())) {
                        // Returning onto the breakpoint itself: it stays stepped over.
                        Some((addr, _)) if addr == pop.rip => None,
                        Some((addr, armed)) => {
                            slot.pending_rearm = None;
                            armed.then_some((bp_id, addr))
                        }
                        None => {
                            slot.pending_rearm = None;
                            None
                        }
                    }
                }
                _ => None,
            }
        };
        if let Some((bp_id, addr)) = replant {
            // While a vfork child shares the memory, `end_vfork` plants it.
            if !self.int3_lifted() {
                write_proc_mem(via, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
            }
            self.sync_ir_breakpoints();
            rearmed = Some(bp_id);
        }
        // A fault raised inside the popped code belongs to it: do not deliver it at the
        // caller.
        let dropped_signal = self
            .active_slot_mut()?
            .tasks
            .get_mut(raw_tid)
            .and_then(|t| match t.deliver {
                Some(sig) if threads::is_fault(sig) => t.deliver.take(),
                _ => None,
            });
        let now = get_user_regs(tid).ok();
        self.memory
            .wrote(pid.as_raw(), now.clone().map(|r| (tid.as_raw(), r)));

        let hex = |v: u64| format!("0x{v:x}");
        let popped: Vec<Value> = pop
            .popped
            .iter()
            .map(|&(depth, pc, sp, how)| {
                let loc = resolver.locate_frame(pc, depth);
                serde_json::json!({
                    "frame": depth,
                    "pc_hex": hex(pc),
                    "sp_hex": hex(sp),
                    "label": loc.as_ref().map(|l| l.label()),
                    "unwound_by": how,
                })
            })
            .collect();
        let returned_from = resolver
            .locate_frame(top_pc, top_depth)
            .and_then(|l| l.symbol)
            .unwrap_or_else(|| hex(top_pc));
        let to = resolver
            .locate_frame(pop.rip, top_depth + 1)
            .map(|l| l.label())
            .unwrap_or_else(|| hex(pop.rip));
        let mut changed = serde_json::Map::new();
        let after = now.as_ref().unwrap_or(&new_regs);
        for name in ["rip", "rsp", "rax", "rdx", "orig_rax"]
            .into_iter()
            .chain(crate::symbols::CALLEE_SAVED)
        {
            let (old, new) = (reg(name), after.get(name).and_then(Value::as_u64));
            if let Some(new) = new.filter(|&n| n != old) {
                changed.insert(
                    name.to_string(),
                    serde_json::json!({ "old": hex(old), "new": hex(new) }),
                );
            }
        }
        let mut value = serde_json::Map::new();
        if let Some(rax) = req.rax {
            value.insert("rax".into(), serde_json::json!(rax));
            value.insert("rax_hex".into(), serde_json::json!(hex(rax)));
            value.insert("rax_i64".into(), serde_json::json!(rax as i64));
        }
        if let Some(rdx) = req.rdx {
            value.insert("rdx".into(), serde_json::json!(rdx));
            value.insert("rdx_hex".into(), serde_json::json!(hex(rdx)));
        }
        if let Some(f) = &req.float {
            value.insert("xmm0".into(), f.given.clone());
            value.insert("float_size".into(), serde_json::json!(float_width));
        }
        let exact = pop.unsafe_reasons.is_empty() && warnings.is_empty();
        let mut out = serde_json::json!({
            "ok": true,
            "tid": raw_tid,
            "returned_from": returned_from,
            "to": to,
            "value": if value.is_empty() { Value::Null } else { Value::Object(value) },
            "popped_frames": pop.popped.len(),
            "popped": popped,
            "old": { "pc": old_pc, "pc_hex": hex(old_pc), "sp_hex": hex(old_sp) },
            "new": { "pc": pop.rip, "pc_hex": hex(pop.rip), "sp_hex": hex(pop.rsp) },
            "restored": pop.restored,
            "registers": changed,
            "exact": exact,
            "note": "The popped code did not run: its stores, frees, unlocks and cleanups did not happen.",
        });
        if !exact {
            let all: Vec<&String> = pop.unsafe_reasons.iter().chain(&warnings).collect();
            out["warnings"] = serde_json::json!(all);
        }
        if let Some(id) = rearmed {
            out["breakpoint_rearmed"] = serde_json::json!(id);
        }
        if let Some(sig) = dropped_signal {
            out["dropped_signal"] = serde_json::json!(sig.as_str());
        }

        // Evidence on the IR process node: the proof shows which function was forced.
        let event = serde_json::json!({
            "function": returned_from,
            "to": to,
            "value": out["value"].clone(),
            "pc": hex(old_pc),
            "tid": raw_tid,
            "popped_frames": pop.popped.len(),
            "exact": exact,
        });
        push_process_event(&mut self.active_slot_mut()?.forced_returns, event);
        self.sync_ir_process("stopped");
        Ok(out)
    }

    /// `type_layout`: a struct's DWARF members; with `addr`, each member's address and
    /// (for scalars up to 8 bytes) its current value.
    ///
    /// `fields` keeps only matching members (#320), so one field of a large struct can be read
    /// without the rest: an exact name if one matches, else names containing it (#478).
    /// Members are one line each (`+0x8 b: long [8] @0x55d0… = 2`) unless `detail`.
    /// `depth` expands nested struct/union members (`hdr.len`) that many levels (#309); a
    /// pointer value that lands on a symbol is labelled with it (`= 0x55d0… <g_pair>`).
    pub fn type_layout(
        &mut self,
        name: &str,
        addr: Option<u64>,
        fields: &[String],
        detail: bool,
        depth: usize,
    ) -> Result<serde_json::Value> {
        let resolver = self.resolver()?;
        let path = resolver
            .main_module_path()
            .ok_or_else(|| anyhow!("no mapped ELF module for the target"))?;
        let (resolved, size, members) = crate::symbols::type_layout(&path, name, depth)?;
        let total = members.len();
        let wanted = NameFilter::new(fields, members.iter().map(|m| m.name.as_str()), true);
        let tid = self.current_tid().ok();
        let members: Vec<Value> = members
            .into_iter()
            .filter(|m| wanted.keeps(&m.name))
            .map(|m| {
                let mut v = serde_json::json!({
                    "name": m.name,
                    "offset": m.offset,
                    "size": m.size,
                    "type": m.type_name,
                });
                if let Some(kind) = m.kind {
                    v["kind"] = serde_json::json!(kind.as_str());
                }
                if let Some(bits) = m.bit_size {
                    v["bit_size"] = serde_json::json!(bits);
                    v["bit_offset"] = serde_json::json!(m.bit_offset);
                }
                if let (Some(base), Some(offset)) = (addr, m.offset) {
                    let at = base.wrapping_add(offset);
                    v["addr"] = serde_json::json!(at);
                    v["addr_hex"] = serde_json::json!(format!("0x{at:x}"));
                    // Scalars only: an aggregate that happens to fit in 8 bytes has no value.
                    if let (Some(n @ 1..=8), Some(t), None, Some(_)) =
                        (m.size, tid, m.bit_size, m.kind)
                    {
                        let mut buf = vec![0u8; n as usize];
                        if read_proc_mem(t, at, &mut buf).is_ok() {
                            let mut word = [0u8; 8];
                            word[..buf.len()].copy_from_slice(&buf);
                            let raw = u64::from_le_bytes(word);
                            v["value"] = serde_json::json!(raw);
                            if m.kind == Some(ScalarKind::Pointer) && raw != 0 {
                                if let Some(sym) = resolver
                                    .locate(raw)
                                    .filter(|l| l.symbol.is_some())
                                    .map(|l| l.label())
                                {
                                    v["points_to"] = serde_json::json!(sym);
                                }
                            }
                        }
                    }
                }
                if detail {
                    // The decoded value, with the raw little-endian word beside it.
                    if let (Some(raw), Some(n), Some(kind)) = (v["value"].as_u64(), m.size, m.kind)
                    {
                        let shown = kind_value(raw, n, kind.as_str());
                        v["raw_hex"] = serde_json::json!(format!("0x{raw:x}"));
                        v["value"] = shown
                            .parse::<i64>()
                            .map(Value::from)
                            .or_else(|_| shown.parse::<u64>().map(Value::from))
                            // NaN/inf have no JSON number: keep them as text, as compact does.
                            .or_else(|_| {
                                shown
                                    .parse::<f64>()
                                    .ok()
                                    .filter(|f| f.is_finite())
                                    .map(Value::from)
                                    .ok_or(())
                            })
                            .unwrap_or(Value::from(shown));
                    }
                    v
                } else {
                    serde_json::json!(member_line(&v))
                }
            })
            .collect();
        let mut out = serde_json::json!({
            "type": resolved,
            "size": size,
            "module": path,
            "addr": addr,
            "member_count": total,
            "members": members,
        });
        if !wanted.is_empty() {
            out["fields"] = wanted.echo();
            out["members_filtered_out"] = serde_json::json!(total - members.len());
        }
        Ok(out)
    }

    /// `write_memory` by field name (#309): the address and little-endian bytes that set
    /// member `field` (dotted for nested structs, `hdr.len`) of the `type_name` instance at
    /// `base` to `value`, plus a note for the result. Scalars only; a value that does not fit
    /// the field is refused rather than truncated.
    pub fn plan_field_write(
        &mut self,
        type_name: &str,
        base: u64,
        field: &str,
        value: &Value,
    ) -> Result<(u64, String, Value)> {
        let resolver = self.resolver()?;
        let path = resolver
            .main_module_path()
            .ok_or_else(|| anyhow!("no mapped ELF module for the target"))?;
        let depth = field.matches('.').count();
        let (resolved, _, members) = crate::symbols::type_layout(&path, type_name, depth)?;
        let m = members.iter().find(|m| m.name == field).ok_or_else(|| {
            let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            anyhow!(
                "no member `{field}` in {resolved}; members: {}",
                names.join(", ")
            )
        })?;
        if m.bit_size.is_some() {
            bail!("`{field}` is a bitfield; write its containing bytes with data instead");
        }
        let (Some(kind), Some(size @ 1..=8)) = (m.kind, m.size) else {
            bail!(
                "`{field}` is {} and not a scalar; write a scalar member, or bytes with data",
                m.type_name
            );
        };
        let bytes = encode_field_value(value, kind, size)
            .map_err(|e| anyhow!("value for `{field}` ({}, {size} bytes): {e}", m.type_name))?;
        let Some(offset) = m.offset else {
            bail!(
                "`{field}` has no known offset in {resolved}: DWARF places it with a \
                 location expression Petard does not evaluate"
            );
        };
        let at = base.wrapping_add(offset);
        let note = serde_json::json!({
            "type": resolved,
            "field": field,
            "field_type": m.type_name,
            "offset": offset,
            "size": size,
            "value": value,
        });
        Ok((at, hex::encode(bytes), note))
    }

    /// Symbols and line tables for the active target's mapped files.
    fn resolver(&mut self) -> Result<Resolver> {
        Ok(self.regions_and_resolver()?.1)
    }

    fn regions_and_resolver(&mut self) -> Result<(Vec<memory::MemRegion>, Resolver)> {
        let slot = self.active_slot()?;
        let pid = slot.pid.as_raw();
        let via = slot.mem_task().as_raw();
        let binary = slot.binary.clone();
        let regions = memory::read_regions(via)?;
        let resolver = self.symbols.resolver(pid, via, &regions, binary.as_deref());
        Ok((regions, resolver))
    }

    /// Address argument → runtime address: an integer, or a string holding a number,
    /// `symbol`, `symbol+off`, `module!symbol`, `file:line`, or a register expression
    /// (`$rip`, `$rsp+0x20`, `*(u64)$rsp`) over frame 0 of the current thread.
    pub fn resolve_addr(&mut self, v: &Value) -> Result<u64> {
        if let Some(n) = v.as_u64() {
            return Ok(n);
        }
        if v.is_null() {
            bail!("address required");
        }
        let resolver = self
            .resolver()
            .context("resolving a symbolic address needs a live target")?;
        let symbolic = resolver.resolve(v);
        // Symbols win, so a symbol named like a register (`rip`) still resolves; only an
        // explicit `$` or a load switches to the expression evaluator.
        let expr = match v.as_str() {
            Some(s) if symbolic.is_err() && (s.contains('$') || s.contains("*(")) => s.trim(),
            _ => return symbolic,
        };
        let evaluated = self.evaluate(expr).map_err(|e| {
            anyhow!(
                "unknown symbol or expression `{expr}` ({e}): use a symbol, symbol+off, \
                 file:line, 0x.., or a register expression like $rsp+0x20"
            )
        })?;
        evaluated["value"]
            .as_u64()
            .ok_or_else(|| anyhow!("expression `{expr}` has no integer value"))
    }

    /// `lookup_symbol`: an address → its symbol and line; a name, `symbol+off` or
    /// `file:line` → its address; otherwise a substring search over symbol names.
    pub fn lookup_symbol(&mut self, query: &str, limit: usize) -> Result<serde_json::Value> {
        let resolver = self.resolver()?;
        let q = query.trim();
        match resolver.resolve_str(q) {
            Ok(addr) => {
                let loc = resolver.locate(addr);
                let mut out = serde_json::json!({
                    "query": q,
                    "addr": addr,
                    "addr_hex": format!("0x{addr:x}"),
                    "location": loc.as_ref().map(|l| l.to_json()),
                });
                if let (None, Some(note)) = (loc, resolver.perf_map_reading()) {
                    out["note"] = note.into();
                }
                return Ok(out);
            }
            // A `file:line` that does not resolve is not a name to search for: say why.
            Err(e) if crate::symbols::split_file_line(q).is_some() => {
                return Ok(serde_json::json!({
                    "query": q,
                    "matches": [],
                    "modules": resolver.module_count(),
                    "note": format!("{e:#}"),
                }));
            }
            Err(_) => {}
        }
        let matches = resolver.search(q, limit.clamp(1, 200));
        let mut out = serde_json::json!({
            "query": q,
            "matches": matches,
            "modules": resolver.module_count(),
        });
        if let Some(note) = resolver.perf_map_reading() {
            out["note"] = note.into();
        }
        Ok(out)
    }

    /// `addr_info` (#455): classify any address as module image (section and symbol),
    /// heap, a thread's stack, a guard page, JIT, anonymous, null page or unmapped.
    pub fn addr_info(&mut self, addr: u64) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(self.addr_class(addr)?)?)
    }

    fn addr_class(&mut self, addr: u64) -> Result<memory::classify::AddrClass> {
        self.require_live_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        self.classify_with(addr, &regions, &resolver)
    }

    fn classify_with(
        &self,
        addr: u64,
        regions: &[memory::MemRegion],
        resolver: &Resolver,
    ) -> Result<memory::classify::AddrClass> {
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        let stacks: Vec<memory::classify::ThreadStack> = slot
            .tasks
            .tids()
            .into_iter()
            .filter_map(|tid| {
                let regs = get_user_regs(Pid::from_raw(tid)).ok()?;
                let tcb = regs.get("fs_base").and_then(Value::as_u64).unwrap_or(0);
                let glibc = glibc_tcb(via, tcb);
                let tls = glibc.then(|| static_tls_start(via, tcb)).flatten();
                Some(memory::classify::ThreadStack {
                    tid,
                    sp: regs.get("rsp")?.as_u64()?,
                    tcb,
                    tls: tls.unwrap_or(0),
                    glibc,
                })
            })
            .collect();
        let threads = memory::classify::Threads {
            stacks: &stacks,
            stack_cap: stack_rlimit(via.as_raw()).unwrap_or(memory::classify::DEFAULT_STACK_CAP),
            tcb_size: tcb_size(via, resolver),
            main: slot.pid.as_raw(),
        };
        Ok(memory::classify::classify(
            addr,
            regions,
            Some(resolver),
            &threads,
        ))
    }

    /// `disassemble` (#311): decode `count` instructions from `addr`, or every instruction in
    /// the next `byte_len` bytes. Software breakpoints are masked back to their original byte
    /// and flagged; each instruction carries `symbol+offset`, a source line where it changes,
    /// and its branch target's symbol. Without `addr` (#476) it starts a few instructions
    /// before the current pc, so the flagged pc row has context.
    pub fn disassemble(
        &mut self,
        addr: Option<u64>,
        count: usize,
        byte_len: Option<usize>,
    ) -> Result<serde_json::Value> {
        const MAX_INSNS: usize = 512;
        const MAX_BYTES: usize = 8192;
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let slot = self.active_slot()?;
        let mut shadow = std::collections::BTreeMap::new();
        let mut bp_ids = HashMap::new();
        for bp in slot.breakpoints.values() {
            if let Some(original) = bp.original {
                shadow.insert(bp.addr, original);
            }
            // Execution breakpoints only: a watchpoint's address is data, not this code.
            if !matches!(bp.kind, BreakpointKind::Watch { .. }) {
                let id = bp_ids.entry(bp.addr).or_insert(bp.id);
                *id = (*id).min(bp.id);
            }
        }
        let regions = memory::read_regions(via.as_raw())?;
        let pc = self
            .current_tid()
            .ok()
            .and_then(|tid| get_user_regs(tid).ok())
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let addr = match (addr, pc) {
            (Some(a), _) => a,
            (None, Some(pc)) => self.lead_in_before_pc(via, pc, &regions, &shadow)?,
            (None, None) => bail!("no current pc to disassemble at; pass addr"),
        };
        let (max, window) = match byte_len {
            Some(n) => (MAX_INSNS, n.clamp(1, MAX_BYTES)),
            None => {
                let c = count.clamp(1, MAX_INSNS);
                (c, (c * crate::disasm::MAX_INSN_LEN).min(MAX_BYTES))
            }
        };
        // Never past the top of the address space.
        let window = window.min((u64::MAX - addr).max(1) as usize);
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            addr,
            window,
            &regions,
            &shadow,
        );
        // Decode only up to the first unreadable byte.
        let readable = chunk
            .holes
            .iter()
            .map(|h| h.addr.saturating_sub(addr) as usize)
            .min()
            .unwrap_or(chunk.bytes.len())
            .min(chunk.bytes.len());
        if readable == 0 {
            bail!("0x{addr:x} is not readable in pid {}", pid.as_raw());
        }
        let insns = crate::disasm::decode(&chunk.bytes[..readable], addr, max);
        let resolver = self.resolver()?;
        let mut last_line: Option<(Option<String>, Option<u32>)> = None;
        let mut out = Vec::with_capacity(insns.len());
        for i in &insns {
            let loc = resolver.locate(i.addr);
            let mut row = serde_json::json!({
                "addr_hex": format!("0x{:x}", i.addr),
                "bytes": i.bytes_hex(),
                "text": i.text,
            });
            if let Some(l) = &loc {
                row["at"] = Value::from(match l.symbol_offset() {
                    Some(sym) => format!("{sym}{}", l.origin_marker()),
                    None => format!("+0x{:x}", l.offset),
                });
                let line = (l.file.clone(), l.line);
                if line.1.is_some() && last_line.as_ref() != Some(&line) {
                    row["source"] = Value::from(format!(
                        "{}:{}",
                        l.file
                            .as_deref()
                            .map(crate::symbols::short_path)
                            .unwrap_or_default(),
                        l.line.unwrap_or(0)
                    ));
                }
                last_line = Some(line);
            }
            // `0x.. <symbol+0x10>`, then ` [perf-map]` for a target-written name.
            let pointee = |a: u64| {
                resolver
                    .locate(a)
                    .and_then(|t| {
                        let sym = t.symbol_offset()?;
                        Some(format!("0x{a:x} <{sym}>{}", t.origin_marker()))
                    })
                    .unwrap_or_else(|| format!("0x{a:x}"))
            };
            if let Some(mem) = i.rip_target {
                row["rip_target"] = Value::from(pointee(mem));
            }
            if let Some(target) = i.target {
                row["target"] = Value::from(pointee(target));
            }
            if let Some(flow) = i.flow {
                row["flow"] = Value::from(flow);
            }
            if let Some(id) = bp_ids.get(&i.addr) {
                row["breakpoint"] = Value::from(*id);
            }
            if pc == Some(i.addr) {
                row["pc"] = Value::from(true);
            }
            if i.invalid {
                row["invalid"] = Value::from(true);
            }
            out.push(row);
        }
        let next = insns
            .last()
            .map(|i| i.addr + i.bytes.len() as u64)
            .unwrap_or(addr);
        Ok(serde_json::json!({
            "pid": pid.as_raw(),
            "addr_hex": format!("0x{addr:x}"),
            "instructions": out,
            "count": insns.len(),
            "next_addr_hex": format!("0x{next:x}"),
            "masked_breakpoints": chunk.masked.len(),
            "truncated_at_unreadable": readable < chunk.bytes.len(),
            "note": "Breakpoint bytes are shown as the original instruction. To patch, write the new encoding with write_memory at addr_hex (breakpoints there stay armed over it) and disassemble again to check it. Starting mid-instruction decodes misaligned bytes: start at a symbol or a previous row's addr_hex.",
        }))
    }

    /// Start of the default `disassemble` window: a few instructions before `pc`, found by
    /// decoding from the containing symbol's start so the boundaries are real. Falls back to
    /// `pc` itself without a symbol, past a long function prefix, or when decoding from the
    /// symbol does not land on `pc`.
    fn lead_in_before_pc(
        &mut self,
        via: Pid,
        pc: u64,
        regions: &[memory::MemRegion],
        shadow: &std::collections::BTreeMap<u64, u8>,
    ) -> Result<u64> {
        const LEAD_INSNS: usize = 4;
        const MAX_SCAN: u64 = 4096;
        let Some(offset) = self
            .resolver()?
            .locate(pc)
            .filter(|l| l.symbol.is_some() && l.offset > 0 && l.offset <= MAX_SCAN)
            .map(|l| l.offset)
        else {
            return Ok(pc);
        };
        let start = pc - offset;
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            start,
            offset as usize,
            regions,
            shadow,
        );
        if !chunk.holes.is_empty() {
            return Ok(pc);
        }
        let insns = crate::disasm::decode(&chunk.bytes, start, usize::MAX);
        let lands_on_pc = insns
            .last()
            .is_some_and(|i| i.addr + i.bytes.len() as u64 == pc);
        if !lands_on_pc {
            return Ok(pc);
        }
        Ok(insns[insns.len().saturating_sub(LEAD_INSNS)].addr)
    }

    /// Unwind the active thread's stack: `.eh_frame` rules where the module has them,
    /// frame pointers otherwise.
    ///
    /// Frames are one line each (`#3 0x55d0… array_construct+0x101 (py/objarray.c:164)`)
    /// so a deep stack fits the model's tool-result cap (#310); `detail` returns the full
    /// per-frame fields (pc, sp, symbol, file, line, unwind method) instead.
    pub fn backtrace(&mut self, max_frames: usize, detail: bool) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (mut pc, mut sp, mut bp) = (reg("rip"), reg("rsp"), reg("rbp"));
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let mut frames = Vec::new();
        let mut how = "registers";
        let mut end = "max_frames";
        for depth in 0..max_frames.clamp(1, 256) {
            let loc = resolver.locate_frame(pc, depth);
            if !detail {
                let label = loc.as_ref().map_or_else(|| "??".to_string(), |l| l.label());
                frames.push(serde_json::json!(format!("#{depth} 0x{pc:x} {label}")));
            } else {
                frames.push(serde_json::json!({
                "frame": depth,
                "pc": pc,
                "pc_hex": format!("0x{pc:x}"),
                "label": loc.as_ref().map(|l| l.label()),
                "symbol": loc.as_ref().and_then(|l| l.symbol.clone()),
                "file": loc.as_ref().and_then(|l| l.file.clone()),
                "line": loc.as_ref().and_then(|l| l.line),
                "sp": sp,
                "unwound_by": how,
                }));
            }
            let (ra, new_sp, new_bp, method) =
                match unwind_step(&resolver, &read_u64, depth, pc, sp, bp) {
                    Ok(next) => next,
                    Err(why) => {
                        end = why;
                        break;
                    }
                };
            if ra < 0x1000 {
                end = "outermost_frame";
                break;
            }
            if new_sp <= sp {
                end = "stack_not_advancing";
                break;
            }
            pc = ra;
            sp = new_sp;
            bp = new_bp;
            how = method;
        }
        Ok(serde_json::json!({
            "pid": pid.as_raw(),
            "tid": tid.as_raw(),
            "frames": frames,
            "end": end,
        }))
    }

    /// `frame_locals`: parameters and locals of stack frame `frame` (0 = innermost) by name,
    /// from DWARF, with where each lives and, for scalars, its current value (#309).
    ///
    /// Frame-base and stack-slot variables work in every frame; a variable held in a
    /// register is read only in frame 0, since callee-saved registers are not unwound.
    /// `names` keeps only these variables: the exact name if one matches, else names
    /// containing it (case ignored) (#478).
    pub fn frame_locals(
        &mut self,
        frame: usize,
        names: &[String],
        detail: bool,
    ) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64);
        let (mut pc, mut sp, mut bp) = (
            reg("rip").unwrap_or(0),
            reg("rsp").unwrap_or(0),
            reg("rbp").unwrap_or(0),
        );
        let resolver = self.resolver()?;
        // Code is decoded through this too (`at_entry_frame`): planted int3s read back
        // as the original bytes (#631).
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        // Same numbering limit as `backtrace`.
        if frame >= 256 {
            return Err(anyhow!(
                "frame {frame} is past the 256 frames backtrace numbers"
            ));
        }
        for depth in 0..frame {
            let (ra, new_sp, new_bp, _) = unwind_step(&resolver, &read_u64, depth, pc, sp, bp)
                .map_err(|why| {
                    anyhow!("frame {frame} is past the stack: {why} at frame {depth}")
                })?;
            if ra < 0x1000 || new_sp <= sp {
                bail!("frame {frame} is past the stack: it ends at frame {depth}");
            }
            (pc, sp, bp) = (ra, new_sp, new_bp);
        }
        // This frame's CFA is the caller's sp after one more unwind step.
        let cfa = unwind_step(&resolver, &read_u64, frame, pc, sp, bp)
            .ok()
            .map(|(_, new_sp, _, _)| new_sp);
        // A caller's pc is a return address, past the call: look up the call itself.
        let lookup = if frame == 0 { pc } else { pc.saturating_sub(1) };
        let (path, rel, bias) = resolver
            .module_of(lookup)
            .ok_or_else(|| anyhow!("pc 0x{pc:x} is outside every mapped ELF file"))?;
        let scope = match crate::symbols::frame_variables(&path, rel) {
            Ok(scope) => scope,
            // A frame in a library without DWARF (libc's start code): name it, list nothing.
            Err(e) => {
                let loc = resolver.locate_frame(pc, frame);
                let mut out = serde_json::json!({
                    "frame": frame,
                    "pc_hex": format!("0x{pc:x}"),
                    "label": loc.as_ref().map(|l| l.label()),
                    "var_count": 0,
                    "vars": [],
                    "note": format!("no variables: {e:#}"),
                });
                mark_call_line(&mut out, frame, loc.as_ref());
                return Ok(out);
            }
        };
        // Stopped on a function's first instructions (a breakpoint on its name): the
        // prologue has not stored parameters or set up the frame yet, so stack slots hold
        // stale data. Their values are withheld rather than shown wrong.
        // Before the body only stack slots are stale; a function whose variables all live in
        // registers or location lists (optimized code) reads fine at entry.
        let in_prologue = frame == 0
            && scope.body_start.is_some_and(|b| rel < b)
            && scope.vars.iter().any(|v| {
                !v.location_listed
                    && matches!(
                        v.location,
                        crate::symbols::VarLocation::FrameBase(_)
                            | crate::symbols::VarLocation::RegisterOffset(..)
                    )
            });
        // Registers known in this frame: all of them in frame 0, else only sp, bp and pc.
        let reg_value = |n: u16| -> Option<u64> {
            match crate::symbols::dwarf_reg_name(n)? {
                "rsp" => Some(sp),
                "rbp" => Some(bp),
                "rip" => Some(pc),
                name if frame == 0 => reg(name),
                _ => None,
            }
        };
        // Why a register variable has no value: vector / x87 registers (DWARF 17+) are not
        // read at all; general registers are known only in frame 0 (and rsp/rbp/rip above).
        let missing_reg = |n: u16| {
            if crate::symbols::dwarf_reg_name(n).is_none() {
                "register not readable (vector/FP)"
            } else {
                "register not unwound past frame 0"
            }
        };
        let frame_base = match scope.frame_base {
            crate::symbols::FrameBaseRule::Cfa => cfa,
            crate::symbols::FrameBaseRule::Register(n, off) => {
                reg_value(n).map(|v| v.wrapping_add_signed(off))
            }
            crate::symbols::FrameBaseRule::Unknown => None,
        };
        let wanted = NameFilter::new(names, scope.vars.iter().map(|v| v.name.as_str()), false);
        let total = scope.vars.len();
        let vars: Vec<Value> = scope
            .vars
            .iter()
            .filter(|v| wanted.keeps(&v.name))
            .map(|v| {
                use crate::symbols::VarLocation as L;
                let reg_label = |n: u16| {
                    crate::symbols::dwarf_reg_name(n)
                        .map_or_else(|| format!("reg{n}"), str::to_string)
                };
                let stale = in_prologue && !v.location_listed;
                let (addr, raw, location, note): (Option<u64>, Option<u64>, String, Option<&str>) =
                    match &v.location {
                        L::FrameBase(off) if stale => (
                            None,
                            None,
                            format!("frame_base{off:+}"),
                            Some(PROLOGUE_NOTE),
                        ),
                        L::RegisterOffset(n, off) if stale => (
                            None,
                            None,
                            format!("{}{off:+}", reg_label(*n)),
                            Some(PROLOGUE_NOTE),
                        ),
                        L::FrameBase(off) => (
                            frame_base.map(|b| b.wrapping_add_signed(*off)),
                            None,
                            format!("frame_base{off:+}"),
                            frame_base.is_none().then_some("frame base unknown here"),
                        ),
                        L::Static(a) => (Some(a.wrapping_add(bias)), None, "static".into(), None),
                        L::RegisterOffset(n, off) => (
                            reg_value(*n).map(|r| r.wrapping_add_signed(*off)),
                            None,
                            format!("{}{off:+}", reg_label(*n)),
                            reg_value(*n).is_none().then(|| missing_reg(*n)),
                        ),
                        L::Register(n) => (
                            None,
                            reg_value(*n),
                            format!("in {}", reg_label(*n)),
                            reg_value(*n).is_none().then(|| missing_reg(*n)),
                        ),
                        L::Const(c) => (None, Some(*c as u64), "constant".into(), None),
                        L::Unavailable => (None, None, "optimized out".into(), None),
                        L::Unsupported(what) => (None, None, format!("unsupported: {what}"), None),
                    };
                // Scalars up to 8 bytes read from their address; register values as held.
                let raw = raw.or_else(|| {
                    let (at, n @ 1..=8) = (addr?, v.size?) else {
                        return None;
                    };
                    v.kind?;
                    let mut buf = vec![0u8; n as usize];
                    read_proc_mem(via, at, &mut buf).ok()?;
                    let mut word = [0u8; 8];
                    word[..buf.len()].copy_from_slice(&buf);
                    Some(u64::from_le_bytes(word))
                });
                let shown = match (raw, v.size, v.kind) {
                    (Some(r), Some(n), Some(k)) => Some(kind_value(r, n, k.as_str())),
                    (Some(r), _, _) => Some(format!("{}", r as i64)),
                    _ => None,
                };
                let role = if v.is_param { "param" } else { "local" };
                if detail {
                    serde_json::json!({
                        "name": v.name,
                        "role": role,
                        "type": v.type_name,
                        "size": v.size,
                        "kind": v.kind.map(|k| k.as_str()),
                        "location": location,
                        "addr": addr,
                        "addr_hex": addr.map(|a| format!("0x{a:x}")),
                        "value": shown,
                        "raw_hex": raw.map(|r| format!("0x{r:x}")),
                        "decl_line": v.decl_line,
                        "note": note,
                    })
                } else {
                    let mut s = format!("{role} {}: {}", v.name, v.type_name);
                    match addr {
                        Some(a) => s.push_str(&format!(" @0x{a:x}")),
                        None => s.push_str(&format!(" ({location})")),
                    }
                    if let Some(val) = &shown {
                        s.push_str(&format!(" = {val}"));
                    } else if let Some(why) = note {
                        s.push_str(&format!(" ({why})"));
                    }
                    serde_json::json!(s)
                }
            })
            .collect();
        let loc = resolver.locate_frame(pc, frame);
        let mut out = serde_json::json!({
            "frame": frame,
            "pc_hex": format!("0x{pc:x}"),
            "function": scope.function,
            "label": loc.as_ref().map(|l| l.label()),
            "frame_base_hex": frame_base.map(|b| format!("0x{b:x}")),
            "var_count": total,
            "vars": vars,
        });
        mark_call_line(&mut out, frame, loc.as_ref());
        if in_prologue {
            let body = scope.body_start.map(|b| b.wrapping_add(bias));
            out["in_prologue"] = serde_json::json!(true);
            out["body_start_hex"] = serde_json::json!(body.map(|b| format!("0x{b:x}")));
            out["note"] = serde_json::json!(format!(
                "stopped in {}'s prologue: stack parameters and locals are not stored yet; step \
                 or set a breakpoint at {} to read them",
                scope.function,
                body.and_then(|b| resolver.locate(b))
                    .map_or_else(|| "the first statement".into(), |l| l.label()),
            ));
        }
        if !wanted.is_empty() {
            out["names"] = wanted.echo();
            out["vars_filtered_out"] = serde_json::json!(total - vars.len());
        }
        Ok(out)
    }

    /// Captured stdout/stderr tail of the active target, or of the last launched one
    /// after it exited.
    pub fn read_output(&mut self, max_bytes: usize) -> Result<serde_json::Value> {
        let pid = self
            .active_pid
            .or_else(|| self.last_output.as_ref().map(|(p, _)| *p))
            .ok_or_else(|| {
                anyhow!("no launched target; output is captured for launch, not attach")
            })?;
        let cap = self.output_for(pid).ok_or_else(|| {
            anyhow!("target {pid} was attached, not launched; its output is not captured")
        })?;
        // Between tool calls a live target is stopped: everything it printed is in the
        // pipes already (#628).
        cap.sync();
        let mut out = cap.snapshot(max_bytes);
        out["pid"] = serde_json::json!(pid);
        out["live"] = serde_json::json!(self.targets.contains_key(&pid));
        Ok(out)
    }

    fn output_for(&self, pid: i32) -> Option<Arc<OutputCapture>> {
        if let Some(cap) = self.targets.get(&pid).and_then(|t| t.output.clone()) {
            return Some(cap);
        }
        self.last_output
            .as_ref()
            .filter(|(p, _)| *p == pid)
            .map(|(_, c)| Arc::clone(c))
    }

    /// Add the stop pc's `symbol+off (file:line)` and any new target output.
    fn annotate_stop(&mut self, mut reason: StopReason, pid: i32) -> StopReason {
        let gone = matches!(reason.kind.as_str(), "exited" | "signaled");
        if !gone && self.targets.contains_key(&pid) {
            let tid = self.current_tid().unwrap_or(Pid::from_raw(pid));
            reason.syscall_entry = syscall_entry_of(tid.as_raw());
            if let Ok((regions, resolver)) = self.regions_and_resolver() {
                let tid = self.current_tid().unwrap_or(Pid::from_raw(pid));
                let rip = get_user_regs(tid)
                    .ok()
                    .and_then(|r| r.get("rip").and_then(Value::as_u64));
                reason.location = rip.and_then(|rip| resolver.label(rip));
                let details = reason
                    .watch
                    .iter_mut()
                    .chain(reason.watches.iter_mut().flatten());
                for w in details {
                    if let Some(pc) = w["pc_after"].as_u64() {
                        w["pc_after_location"] = serde_json::json!(resolver.label(pc));
                        // The trap fires after the access: pc_after - 1 is inside the
                        // instruction that made it, so its line is the writer's line.
                        w["writer_location"] = serde_json::json!(resolver.label(pc - 1));
                    }
                    // Heap and stack addresses have no symbol: fall back to the region
                    // summary.
                    if let Some(addr) = w["addr"].as_u64() {
                        let location = resolver.label(addr).or_else(|| {
                            Some(self.classify_with(addr, &regions, &resolver).ok()?.summary)
                        });
                        w["addr_location"] = serde_json::json!(location);
                    }
                }
            }
        }
        if let Some(cap) = self.output_for(pid) {
            if gone {
                cap.settle(Duration::from_millis(300));
            } else {
                // Stopped: what it wrote before the stop is all in the pipes, maybe not
                // read by the capture threads yet (an `exiting` stop's last line, #628).
                cap.sync();
            }
            reason.output = cap.take_new();
        }
        self.drain_proc_events(&mut reason, pid);
        reason
    }

    /// `stop` without a stop reason: put the queued process events (`events`,
    /// `events_dropped`, `threads_created`) on its result so the next stop does not
    /// report them as new.
    fn add_pending_proc_events(&mut self, out: &mut Value, pid: i32) {
        let mut reason = StopReason::default();
        self.drain_proc_events(&mut reason, pid);
        if let (Ok(Value::Object(fields)), Some(obj)) =
            (serde_json::to_value(&reason), out.as_object_mut())
        {
            for key in [
                "events",
                "events_dropped",
                "threads_created",
                "breakpoints_reresolved",
                "breakpoints_dropped",
            ] {
                if let Some(v) = fields.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
        }
    }

    /// Move the process events queued for `pid` into `reason`.
    fn drain_proc_events(&mut self, reason: &mut StopReason, pid: i32) {
        let Some(q) = self.proc_events.remove(&pid) else {
            return;
        };
        reason.events = (!q.rows.is_empty()).then_some(q.rows);
        reason.events_dropped = (!q.dropped.is_empty()).then(|| {
            q.dropped
                .into_iter()
                .map(|(k, n)| (k.to_string(), n))
                .collect()
        });
        reason.threads_created = (q.threads_created > 0).then_some(q.threads_created);
        reason.breakpoints_reresolved =
            (!q.breakpoints_reresolved.is_empty()).then_some(q.breakpoints_reresolved);
        reason.breakpoints_dropped =
            (!q.breakpoints_dropped.is_empty()).then_some(q.breakpoints_dropped);
    }

    pub fn maps(&mut self) -> Result<Vec<MapEntry>> {
        let via = self.mem_pid()?.as_raw();
        let pid = self.require_pid()?.as_raw();
        let regions = memory::read_regions(via).map_err(|e| self.escalate_gone(e))?;
        let maps = regions.iter().map(MapEntry::from).collect();
        self.memory.refresh_regions(pid, via, regions);
        Ok(maps)
    }

    pub fn snapshot_ir(&self) -> serde_json::Value {
        serde_json::to_value(&self.ir).unwrap_or_else(|_| serde_json::json!({}))
    }

    pub fn snapshot_ir_delta(&self, since_version: u32) -> serde_json::Value {
        self.ir.delta_since(since_version)
    }

    /// JIT / dynamic-language hints from the binary path, maps and loaded symbols.
    pub fn runtime_info(&mut self) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let maps = parse_maps(via.as_raw()).map_err(|e| self.escalate_gone(e))?;
        let binary = self
            .active_slot()
            .ok()
            .and_then(|s| s.binary.clone())
            .unwrap_or_default();
        let resolver = self.resolver().ok();
        let has_symbol = |name: &str| resolver.as_ref().is_some_and(|r| r.has_symbol(name));
        let go_build = go_build_info(&format!("/proc/{}/exe", via.as_raw()));
        let (hints, evidence) = runtime_language_hints(
            &binary,
            &maps,
            &has_symbol,
            go_build.as_ref().map(|g| g.section),
        );
        let go_version = if hints.iter().any(|h| h == "go") {
            resolver
                .as_ref()
                .and_then(|r| r.resolve_str("runtime.buildVersion").ok())
                .and_then(|addr| read_go_version(via, addr))
                .or_else(|| go_build.and_then(|g| g.version))
        } else {
            None
        };
        let luajit = hints.iter().any(|h| h == "luajit");
        let jit_regions: Vec<_> = maps
            .iter()
            .filter(|m| m.perms.contains('x') && (m.path.is_empty() || m.path == "[anon]"))
            .map(|m| {
                let mut region = serde_json::json!({
                    "start": m.start,
                    "end": m.end,
                    "start_hex": format!("0x{:x}", m.start),
                    "end_hex": format!("0x{:x}", m.end),
                    "perms": m.perms,
                    "path": m.path,
                    "perf_map_entries": resolver
                        .as_ref()
                        .map_or(0, |r| r.perf_map_entries_in(m.start, m.end)),
                });
                if luajit && m.perms.starts_with("r-x") {
                    region["tag"] = "luajit_mcode_candidate".into();
                }
                region
            })
            .collect();
        let perf_map = resolver.as_ref().and_then(|r| r.perf_map_summary());
        let mut notes = vec![
            "Executable anonymous maps often hold JIT/dynamic code",
            "Software breakpoints in JIT regions can be invalidated on recompile; prefer hardware breakpoints or re-plant after codegen",
        ];
        if perf_map.is_none() && !jit_regions.is_empty() {
            notes.push(
                "No /tmp/perf-<pid>.map names this JIT code; enable one with PYTHONPERFSUPPORT=1 or python -X perf, node --perf-basic-prof, LuaJIT built with XCFLAGS=-DLUAJIT_USE_PERFTOOLS, or HotSpot jcmd <pid> Compiler.perfmap",
            );
        }
        let process_id = self.ir.process_node_id();
        if let Some(ref pid_node) = process_id {
            self.ir
                .note_runtime_hints(pid_node, &hints, jit_regions.len());
            let view: Vec<(u64, u64, &str, &str)> = maps
                .iter()
                .filter(|m| m.perms.contains('x') && (m.path.is_empty() || m.path.starts_with('[')))
                .take(32)
                .map(|m| (m.start, m.end, m.perms.as_str(), m.path.as_str()))
                .collect();
            self.ir.tag_jit_regions(pid_node, &view);
        }
        let mut out = serde_json::json!({
            "pid": pid.as_raw(),
            "binary": binary,
            "hints": hints,
            "evidence": evidence,
            "jit_like_executable_anon": jit_regions.len(),
            "jit_regions": jit_regions,
            "perf_map": perf_map,
            "notes": notes,
        });
        if let Some(v) = go_version {
            out["go_version"] = v.into();
        }
        Ok(out)
    }

    pub fn evaluate(&mut self, expr: &str) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        crate::eval::evaluate_expr(expr, &regs, |addr, len| {
            let mut buf = vec![0u8; len];
            read_proc_mem(via, addr, &mut buf)?;
            Ok(buf)
        })
    }

    /// True when any live debuggee pid is held.
    pub fn has_live_target(&self) -> bool {
        !self.targets.is_empty()
    }

    fn sweep_dead_targets(&mut self) {
        let dead: Vec<i32> = self
            .targets
            .iter()
            .filter(|(_, t)| !process_alive(t.pid))
            .map(|(k, _)| *k)
            .collect();
        for pid in dead {
            self.forget_pid(pid, "dead");
        }
    }

    fn require_pid(&self) -> Result<Pid> {
        Ok(self.active_slot()?.pid)
    }

    /// The live target's task to read and write its memory through
    /// (`TargetSlot::mem_task`).
    fn mem_pid(&mut self) -> Result<Pid> {
        self.require_live_pid()?;
        Ok(self.active_slot()?.mem_task())
    }

    fn require_live_pid(&mut self) -> Result<Pid> {
        let pid = self.require_pid()?;
        if !process_alive(pid) {
            self.forget_pid(pid.as_raw(), "gone");
            bail!("target process gone (ESRCH); session reset — call launch or attach");
        }
        Ok(pid)
    }

    fn escalate_gone(&mut self, err: anyhow::Error) -> anyhow::Error {
        if is_esrch_anyhow(&err) {
            if let Some(pid) = self.active_pid {
                if !process_alive(Pid::from_raw(pid)) {
                    self.forget_pid(pid, "gone");
                    return anyhow!("target process gone (ESRCH); session reset: {err:#}");
                }
            }
        }
        err
    }

    fn forget_pid(&mut self, pid: i32, state: &str) {
        self.ir_set_process(pid, state, "session_clear");
        self.memory.gone(pid, state, None);
        self.gate.forget(pid);
        self.symbols.forget_process(pid);
        self.proc_events.remove(&pid);
        self.targets.remove(&pid);
        if self.active_pid == Some(pid) {
            self.active_pid = self.targets.keys().next().copied();
            if self.active_pid.is_none() {
                self.ir.clear_session_runtime();
            } else {
                let _ = self.sync_ir_process("stopped");
            }
        }
    }

    fn note_process_gone(&mut self, pid: Pid, status: &WaitStatus) {
        let state = match status {
            WaitStatus::Exited(_, _) => "exited",
            WaitStatus::Signaled(_, _, _) => "signaled",
            _ => "gone",
        };
        let process_id = self.ir_set_process(pid.as_raw(), state, "process_gone");
        let exit_code = match status {
            WaitStatus::Exited(_, code) => Some(*code),
            _ => None,
        };
        if let Some(code) = exit_code {
            if let Some(node) = self.ir.nodes.get_mut(&process_id) {
                node.props
                    .insert("exit_code".into(), serde_json::json!(code));
            }
        }
        self.memory.gone(pid.as_raw(), state, exit_code);
        self.gate.forget(pid.as_raw());
        self.symbols.forget_process(pid.as_raw());
        self.targets.remove(&pid.as_raw());
        if self.active_pid == Some(pid.as_raw()) {
            self.active_pid = self.targets.keys().next().copied();
            if self.active_pid.is_none() {
                self.ir.clear_session_runtime();
            }
        }
    }

    fn sync_ir_process(&mut self, state: &str) -> String {
        let Some(raw) = self.active_pid else {
            return String::new();
        };
        if !self.targets.contains_key(&raw) {
            return String::new();
        }
        self.ir_set_process(raw, state, "sync_process")
    }

    /// Upsert the IR process node for `pid`, keeping what `launch` recorded on it
    /// (`env_defaults`, `aslr_disabled`), the exiting stop's `final_state` and the
    /// `forced_returns` and `signal_events` events and the `signal_policy` changes, so
    /// the evidence survives later state changes.
    fn ir_set_process(&mut self, pid: i32, state: &str, source: &str) -> String {
        let (binary, args, env_defaults, aslr_disabled, final_state, forced_returns, signal_events) =
            self.targets
                .get(&pid)
                .map(|t| {
                    let binary = t.binary.clone().unwrap_or_default();
                    (
                        binary,
                        t.args.clone(),
                        t.env_defaults.clone(),
                        t.aslr_disabled,
                        t.final_state.clone(),
                        t.forced_returns.clone(),
                        t.signal_events.clone(),
                    )
                })
                .unwrap_or_default();
        let policy_changes = self
            .targets
            .get(&pid)
            .map(|t| t.signal_policy.changes())
            .filter(|c| c.as_object().is_some_and(|o| !o.is_empty()));
        let process_id = self.ir.set_process(pid, &binary, &args, state, source);
        if let Some(node) = self.ir.nodes.get_mut(&process_id) {
            if let Some(changes) = policy_changes {
                node.props.insert("signal_policy".into(), changes);
            }
            if !env_defaults.is_empty() {
                node.props
                    .insert("env_defaults".into(), serde_json::json!(env_defaults));
            }
            if let Some(disabled) = aslr_disabled {
                node.props
                    .insert("aslr_disabled".into(), serde_json::json!(disabled));
            }
            if let Some(final_state) = final_state {
                node.props.insert("final_state".into(), final_state);
            }
            if !forced_returns.is_empty() {
                node.props
                    .insert("forced_returns".into(), Value::Array(forced_returns));
            }
            if !signal_events.is_empty() {
                node.props
                    .insert("signal_events".into(), Value::Array(signal_events));
            }
        }
        process_id
    }

    fn sync_ir_breakpoints(&mut self) {
        let process_id = self.ir.process_node_id();
        let bps: Vec<_> = self
            .active_slot()
            .map(|s| {
                s.breakpoints
                    .values()
                    .map(|b| {
                        let kind = b.kind.name().to_string();
                        (b.id, b.addr, b.enabled, b.hit_count, kind, b.hw_slot)
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.ir
            .sync_breakpoints(bps.into_iter(), process_id.as_deref());
        if let Ok(slot) = self.active_slot() {
            let shadow = self.breakpoint_shadow();
            self.memory.set_breakpoints(slot.pid.as_raw(), shadow);
        }
    }

    fn mem_launched(&self, pid: i32, reason: &str) {
        let program = self
            .active_program()
            .unwrap_or_else(|| format!("pid:{pid}"));
        // Through a live thread, as `mem_stopped`: an attached leader may be a zombie
        // with neither memory nor registers (#593).
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let regions = memory::read_regions(via).unwrap_or_default();
        let regs = get_user_regs(Pid::from_raw(via)).ok().map(|r| (via, r));
        self.memory.launched(pid, &program, reason, regions, regs);
    }

    fn mem_stopped(&self, pid: i32, reason: &str) {
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let regions = memory::read_regions(via).ok();
        let regs = get_user_regs(Pid::from_raw(via)).ok().map(|r| (via, r));
        self.memory.stopped(pid, via, reason, regions, regs);
    }

    /// After a resume returns: record the stop, unless the target is already gone.
    fn mem_settle(&self, pid: i32, out: &Result<serde_json::Value>) {
        if !self.targets.contains_key(&pid) {
            return;
        }
        let stop = out.as_ref().ok().map(|v| &v["stop_reason"]);
        if stop.is_some_and(|r| r["stopped"] == false) {
            return;
        }
        let reason = stop.and_then(|r| r["kind"].as_str()).unwrap_or("error");
        self.mem_stopped(pid, reason);
    }

    fn sync_ir_maps(&mut self, maps: &[MapEntry], process_id: &str) {
        const IR_MAP_LIMIT: usize = 64;
        let slice: Vec<_> = maps
            .iter()
            .take(IR_MAP_LIMIT)
            .map(|m| (m.start, m.end, m.perms.as_str(), m.path.as_str()))
            .collect();
        self.ir.sync_memory_maps(&slice, process_id);
        if let Some(node) = self.ir.nodes.get_mut(process_id) {
            node.props
                .insert("ir_map_regions".into(), serde_json::json!(slice.len()));
            node.props
                .insert("ir_map_limit".into(), serde_json::json!(IR_MAP_LIMIT));
            node.props
                .insert("maps_total".into(), serde_json::json!(maps.len()));
        }
    }

    /// New threads join the task table (and count in `threads_created`); forked children
    /// are let go. Fork, vfork and exec are recorded for the next stop result
    /// (`record_proc_event`). Returns true for an exit stop `stop_at_exit` asks to
    /// report (`note_exit_stop`).
    fn track_ptrace_event(&mut self, tid: i32, event: i32) -> bool {
        let new_task = || ptrace::getevent(Pid::from_raw(tid)).ok().map(|v| v as i32);
        if event == libc::PTRACE_EVENT_EXIT {
            return self.note_exit_stop(tid);
        } else if event == libc::PTRACE_EVENT_CLONE {
            if let Some(child) = new_task() {
                if let Ok(slot) = self.active_slot_mut() {
                    slot.tasks.add_new_thread(child);
                }
                if let Some(pid) = self.active_pid {
                    self.proc_events.entry(pid).or_default().threads_created += 1;
                }
            }
        } else if event == libc::PTRACE_EVENT_FORK {
            if let Some(child) = new_task() {
                self.release_fork_child(child);
                self.record_proc_event(tid, "fork", |e| e["child_pid"] = child.into());
            }
        } else if event == libc::PTRACE_EVENT_VFORK {
            if let Some(child) = new_task() {
                self.release_vfork_child(tid, child);
                self.record_proc_event(tid, "vfork", |e| e["child_pid"] = child.into());
            }
        } else if event == libc::PTRACE_EVENT_VFORK_DONE {
            self.end_vfork(tid);
        } else if event == libc::PTRACE_EVENT_EXEC {
            // execve killed every other thread, including any waiting on a vfork
            // child (they never report VFORK_DONE), and the exec'ing thread took the
            // leader's tid, so a bare tid in `vforking` can look alive. No vfork child
            // shares the new image: nothing is lifted any more. The leader's tid now
            // names the exec'ing thread, alive whatever exit stop the old leader made.
            let former_tid = new_task().filter(|&t| t != tid);
            if let Ok(slot) = self.active_slot_mut() {
                slot.vforking.clear();
                slot.process_exit_claimed = false;
                let leader = slot.pid.as_raw();
                // A worker that exec'd is the leader now (#541): its own tid is gone, and
                // the leader's entry takes over a SIGSTOP of ours it has not taken yet.
                let former = former_tid.and_then(|t| slot.tasks.get(t).cloned());
                if let Some(t) = former_tid {
                    slot.tasks.remove(t);
                }
                if let Some(t) = slot.tasks.get_mut(leader) {
                    t.exit_seen = false;
                    t.exiting = false;
                    t.group_exit = false;
                    if let Some(former) = former {
                        t.sigstop_pending = former.sigstop_pending;
                        t.held = None;
                        t.deliver = None;
                        t.withheld = None;
                    }
                }
            }
            let path = fs::read_link(format!("/proc/{tid}/exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            self.record_proc_event(tid, "exec", |e| {
                e["path"] = path.clone().into();
                if let Some(t) = former_tid {
                    e["former_tid"] = t.into();
                }
            });
            self.rebind_breakpoints_at_exec(tid, path);
        }
        false
    }

    /// `tid` is in its PTRACE_EVENT_EXEC stop. The old image is gone with every int3
    /// planted in it, so nothing is restored, and the kernel cleared the debug registers.
    /// Breakpoints set by symbol or file:line in the main executable are looked up in the
    /// new one and planted there under the same id; the rest are dropped (raw addresses
    /// and register expressions name nothing in the new image, watchpoints watch the old
    /// image's data, shared libraries are not mapped yet). The hit log starts over, since
    /// its pcs and labels describe the old image. Both lists go on the next stop result.
    fn rebind_breakpoints_at_exec(&mut self, tid: i32, path: Option<String>) {
        let Some(pid) = self.active_pid else {
            return;
        };
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        if path.is_some() {
            slot.binary = path;
        }
        slot.pending_rearm = None;
        slot.hw_slots = [None; HW_BREAKPOINT_SLOTS];
        let mut old: Vec<Breakpoint> = slot.breakpoints.drain().map(|(_, bp)| bp).collect();
        old.sort_by_key(|bp| bp.id);
        self.symbols.forget_process(pid);
        self.start_hit_log(pid, "exec");
        let t = Pid::from_raw(tid);
        let mut reresolved = Vec::new();
        let mut dropped = Vec::new();
        for bp in old {
            let (id, kind, old_addr) = (bp.id, bp.kind.name(), bp.addr);
            let spec = bp.origin.as_ref().map(|o| o.spec.clone());
            let planted = self
                .exec_address_of(&bp)
                .and_then(|addr| self.plant_after_exec(t, bp, addr));
            match planted {
                Ok(addr) => {
                    let location = self.resolver().ok().and_then(|r| r.label(addr));
                    reresolved.push(serde_json::json!({
                        "id": id,
                        "kind": kind,
                        "spec": spec,
                        "old_addr_hex": format!("0x{old_addr:x}"),
                        "addr": addr,
                        "addr_hex": format!("0x{addr:x}"),
                        "location": location,
                    }));
                }
                Err(reason) => {
                    let mut row = serde_json::json!({
                        "id": id,
                        "kind": kind,
                        "addr_hex": format!("0x{old_addr:x}"),
                        "reason": reason,
                    });
                    if let Some(spec) = spec {
                        row["spec"] = spec.into();
                    }
                    dropped.push(row);
                }
            }
        }
        self.sync_ir_breakpoints();
        let queue = self.proc_events.entry(pid).or_default();
        queue.breakpoints_reresolved.extend(reresolved);
        queue.breakpoints_dropped.extend(dropped);
    }

    /// Where `bp` goes in the image just exec'd, or why it has no place there.
    fn exec_address_of(&mut self, bp: &Breakpoint) -> Result<u64, String> {
        if matches!(bp.kind, BreakpointKind::Watch { .. }) {
            return Err("watchpoint: the data it watched belonged to the old image".into());
        }
        let Some(origin) = &bp.origin else {
            return Err(
                "set by address or register expression, which names nothing in the new image"
                    .into(),
            );
        };
        let spec = &origin.spec;
        if !origin.in_main {
            return Err(format!(
                "`{spec}` was in a shared library, not loaded yet when the new image starts; set it again once it is"
            ));
        }
        let resolver = self.resolver().map_err(|e| format!("{e:#}"))?;
        let addr = resolver
            .resolve_str(spec)
            .map_err(|e| format!("`{spec}` does not resolve in the new image: {e:#}"))?;
        if resolver.module_of(addr).map(|m| m.0) != resolver.main_module_path() {
            return Err(format!(
                "`{spec}` resolves outside the new main executable (0x{addr:x})"
            ));
        }
        let spec = spec.clone();
        let addr = self.past_go_prologue(Some(&spec), addr).unwrap_or(addr);
        if matches!(bp.kind, BreakpointKind::Software) {
            if let InstructionBoundary::Inside(why) = self.instruction_boundary(addr) {
                return Err(format!("{why}; set it again with force"));
            }
        }
        Ok(addr)
    }

    /// Plant `bp` at `addr` in the new image through the exec'ing thread `t`, keeping
    /// its id, DR slot, condition, action and hit count. Returns `addr`.
    fn plant_after_exec(&mut self, t: Pid, bp: Breakpoint, addr: u64) -> Result<u64, String> {
        let slot = self.active_slot_mut().map_err(|e| format!("{e:#}"))?;
        let original = match bp.kind {
            BreakpointKind::Software => {
                // A second breakpoint on one address: the first one's int3 is no program text.
                let original = match slot.planted_original(addr) {
                    Some(o) => o,
                    None => {
                        let mut byte = [0u8; 1];
                        read_proc_mem(t, addr, &mut byte).map_err(|e| format!("{e:#}"))?;
                        byte[0]
                    }
                };
                write_proc_mem(t, addr, &[0xCCu8]).map_err(|e| format!("{e:#}"))?;
                Some(original)
            }
            _ => {
                let hw = bp.hw_slot.ok_or("hardware breakpoint without a DR slot")?;
                install_hw_breakpoint(t, hw, addr).map_err(|e| format!("{e:#}"))?;
                slot.hw_slots[hw as usize] = Some(bp.id);
                None
            }
        };
        slot.breakpoints.insert(
            bp.id,
            Breakpoint {
                addr,
                original,
                ..bp
            },
        );
        Ok(addr)
    }

    /// Queue `{kind, tid, at, caller, ...}` for the active target's next stop result.
    /// `at` labels the reporting thread's pc (in libc, just after the syscall) and
    /// `caller` the return address of the first frame outside libc. An exec has neither:
    /// its pc is in the new image, which the cached symbols do not describe yet.
    fn record_proc_event(&mut self, tid: i32, kind: &'static str, fill: impl FnOnce(&mut Value)) {
        let Some(pid) = self.active_pid else {
            return;
        };
        let queue = self.proc_events.entry(pid).or_default();
        if queue.rows.len() >= PROC_EVENTS_PER_STOP {
            *queue.dropped.entry(kind).or_default() += 1;
            return;
        }
        let mut row = serde_json::json!({ "kind": kind, "tid": tid });
        if kind != "exec" {
            if let Ok(regs) = read_user_regs(Pid::from_raw(tid)) {
                let symbols = self.regions_and_resolver().ok();
                let shadow = self.breakpoint_shadow();
                let label = |pc: u64| {
                    symbols
                        .as_ref()
                        .and_then(|(_, r)| r.label(pc))
                        .unwrap_or_else(|| format!("0x{pc:x}"))
                };
                row["at"] = label(regs.rip).into();
                let caller = symbols.as_ref().and_then(|(regions, r)| {
                    first_pc_outside_libc(tid, &regs, regions, r, &shadow)
                });
                // A static binary has no separate libc: the caller would be `at` again.
                if let Some(pc) = caller.filter(|&pc| pc != regs.rip) {
                    row["caller"] = label(pc).into();
                }
            }
        }
        fill(&mut row);
        self.proc_events.entry(pid).or_default().rows.push(row);
    }

    /// A vfork child (`vfork`, and `posix_spawn`, which glibc's `system` and `popen`
    /// use) runs in the parent's memory until it execs or exits, so its int3 bytes are
    /// the parent's. Lift every software breakpoint so the child cannot trap on one,
    /// let the child go, and re-plant at `PTRACE_EVENT_VFORK_DONE` (`end_vfork`). The
    /// kernel keeps the vforking thread suspended meanwhile; other threads of the
    /// parent run without software breakpoints for that short window, as under gdb,
    /// and nothing plants int3 until then (`int3_lifted`).
    ///
    /// Writes go through the stopped child: the leader may be running when another
    /// thread vforks, and `PTRACE_POKEDATA` (needed for read-only text) only works on a
    /// task in a ptrace stop.
    fn release_vfork_child(&mut self, tid: i32, child: i32) {
        let c = Pid::from_raw(child);
        let _ = waitpid(c, Some(WaitPidFlag::__WALL));
        if let Ok(slot) = self.active_slot_mut() {
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original {
                    if let Err(e) = write_proc_mem(c, bp.addr, &[original]) {
                        tracing::warn!(addr = bp.addr, "lift for vfork child: {e:#}");
                    }
                }
                if let Some(hw) = bp.hw_slot {
                    let _ = clear_hw_breakpoint(c, hw);
                }
            }
            let tasks = &slot.tasks;
            slot.vforking.retain(|&t| tasks.contains(t));
            slot.vforking.push(tid);
        }
        let _ = signals::detach(c, None);
    }

    /// The vfork child exec'd or exited: once no vfork child shares the memory any
    /// more, put int3 back on every enabled software breakpoint. The one being stepped
    /// off (`pending_rearm`) keeps its original byte; the step-off re-plants it. Writes
    /// go through `tid`, the vforking thread, which is in its VFORK_DONE ptrace stop.
    fn end_vfork(&mut self, tid: i32) {
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        let Some(at) = slot.vforking.iter().position(|&t| t == tid) else {
            return;
        };
        slot.vforking.remove(at);
        if slot.int3_lifted() {
            return;
        }
        let t = Pid::from_raw(tid);
        let stepping_off = slot.pending_rearm.map(|(id, _)| id);
        for bp in slot.breakpoints.values() {
            if bp.enabled
                && matches!(bp.kind, BreakpointKind::Software)
                && Some(bp.id) != stepping_off
            {
                if let Err(e) = write_proc_mem(t, bp.addr, &[0xCCu8]) {
                    tracing::warn!(addr = bp.addr, "re-plant after vfork: {e:#}");
                }
            }
        }
    }

    /// A forked child starts traced (PTRACE_O_TRACEFORK) with its own copy of our int3
    /// bytes and debug registers. Put the original bytes back and detach so it runs
    /// normally. Not for vfork children, which share the parent's memory.
    fn release_fork_child(&mut self, child: i32) {
        let c = Pid::from_raw(child);
        let _ = waitpid(c, Some(WaitPidFlag::__WALL));
        if let Ok(slot) = self.active_slot() {
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original {
                    let _ = write_proc_mem(c, bp.addr, &[original]);
                }
                if let Some(hw) = bp.hw_slot {
                    let _ = clear_hw_breakpoint(c, hw);
                }
            }
        }
        let _ = signals::detach(c, None);
    }
}

fn process_alive(pid: Pid) -> bool {
    Path::new(&format!("/proc/{}/stat", pid.as_raw())).exists()
}

/// State letter of task `tid` in /proc (`t`: tracing stop, `Z`: zombie), `None` once it
/// is gone.
fn task_state(tid: i32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{tid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

/// Language/runtime hints from the binary path, the maps and the loaded symbols
/// (`has_symbol` asks whether any loaded module defines a name), with the evidence
/// behind each hint.
fn runtime_language_hints(
    binary: &str,
    maps: &[MapEntry],
    has_symbol: &dyn Fn(&str) -> bool,
    go_section: Option<&str>,
) -> (Vec<String>, serde_json::Map<String, serde_json::Value>) {
    let mut found: Vec<(&str, String)> = Vec::new();
    let mut add = |hint: &'static str, why: String| found.push((hint, why));
    let mapped = |needle: &str| maps.iter().find(|m| m.path.contains(needle));
    let lower = binary.to_ascii_lowercase();
    if lower.contains("python") {
        add("python", "binary path".into());
    } else if let Some(m) = mapped("libpython") {
        add("python", format!("mapped {}", m.path));
    }
    if lower.contains("node") {
        add("javascript/node", "binary path".into());
    } else if let Some(m) = maps
        .iter()
        .find(|m| m.path.contains("libnode") || m.path.contains("v8"))
    {
        add("javascript/node", format!("mapped {}", m.path));
    }
    // The Go linker names assembly functions with their ABI: `runtime.goexit.abi0`.
    let go_exit = ["runtime.goexit", "runtime.goexit.abi0"]
        .into_iter()
        .find(|s| has_symbol(s));
    if let (true, Some(exit)) = (has_symbol("runtime.main"), go_exit) {
        add("go", format!("symbols runtime.main and {exit}"));
    } else if let Some(section) = go_section {
        add("go", format!("section {section}"));
    }
    // LuaJIT also exports the Lua C API (`lua_newstate`), so it is checked first.
    if let Some(sym) = ["luaJIT_setmode", "lj_vm_exit_handler"]
        .into_iter()
        .find(|s| has_symbol(s))
    {
        add("luajit", format!("symbol {sym}"));
    } else if let Some(m) = mapped("libluajit") {
        add("luajit", format!("mapped {}", m.path));
    } else if has_symbol("lua_newstate") {
        add("lua", "symbol lua_newstate".into());
    } else if let Some(m) = mapped("liblua") {
        add("lua", format!("mapped {}", m.path));
    }
    if maps
        .iter()
        .any(|m| m.perms.contains('x') && (m.path.is_empty() || m.path.starts_with("[anon")))
    {
        add(
            "jit_or_anon_executable",
            "executable anonymous mapping".into(),
        );
    }
    if found.is_empty() {
        found.push(("native_or_unknown", "no runtime marker matched".into()));
    }
    let hints = found.iter().map(|(h, _)| h.to_string()).collect();
    let evidence = found
        .into_iter()
        .map(|(h, why)| (h.to_string(), why.into()))
        .collect();
    (hints, evidence)
}

/// What the main executable's Go-only sections say: which one marks it as Go, and the
/// toolchain version from `.go.buildinfo` (both survive `strip`).
struct GoBuildInfo {
    section: &'static str,
    version: Option<String>,
}

fn go_build_info(exe: &str) -> Option<GoBuildInfo> {
    use object::{Object, ObjectSection};
    let file = std::fs::File::open(exe).ok()?;
    let cache = object::read::ReadCache::new(file);
    let elf = object::File::parse(&cache).ok()?;
    if let Some(section) = elf.section_by_name(".go.buildinfo") {
        let version = section.data().ok().and_then(go_buildinfo_version);
        return Some(GoBuildInfo {
            section: ".go.buildinfo",
            version,
        });
    }
    elf.section_by_name(".note.go.buildid")
        .map(|_| GoBuildInfo {
            section: ".note.go.buildid",
            version: None,
        })
}

/// The version string of a Go 1.18+ `.go.buildinfo` header (`"\xff Go buildinf:"`, pointer
/// size, flags with bit 2 = strings inline, padding to 32 bytes, then a uvarint length and
/// the bytes). Older layouts store pointers instead and give `None`.
fn go_buildinfo_version(data: &[u8]) -> Option<String> {
    const MAGIC: &[u8] = b"\xff Go buildinf:";
    const FLAGS_VERSION_INLINE: u8 = 2;
    if !data.starts_with(MAGIC) || data.get(MAGIC.len() + 1)? & FLAGS_VERSION_INLINE == 0 {
        return None;
    }
    let rest = data.get(32..)?;
    let (mut len, mut shift, mut used) = (0usize, 0u32, 0usize);
    for &b in rest.iter().take(4) {
        len |= usize::from(b & 0x7f) << shift;
        used += 1;
        if b & 0x80 == 0 {
            let version = rest.get(used..used + len)?;
            let version = std::str::from_utf8(version).ok()?;
            return (!version.is_empty()).then(|| version.to_string());
        }
        shift += 7;
    }
    None
}

/// Go's `runtime.buildVersion` string header (ptr, len) at `addr`, read from the live
/// target; at most 32 bytes of the string.
fn read_go_version(pid: Pid, addr: u64) -> Option<String> {
    let mut header = [0u8; 16];
    read_proc_mem(pid, addr, &mut header).ok()?;
    let ptr = u64::from_le_bytes(header[..8].try_into().ok()?);
    let len = u64::from_le_bytes(header[8..].try_into().ok()?);
    if ptr == 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len.min(32) as usize];
    read_proc_mem(pid, ptr, &mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_task_threads(pid: i32) -> Result<Vec<(i32, String)>> {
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
fn read_wchan(pid: i32, tid: i32) -> Option<String> {
    let wchan = fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan")).ok()?;
    let wchan = wchan.trim();
    (!wchan.is_empty() && wchan != "0").then(|| wchan.to_string())
}

/// Frames to unwind through libc before giving up on an event's caller.
const EVENT_CALLER_MAX_FRAMES: usize = 8;

/// The pc of the first frame of stopped thread `tid` that is not in libc: the return
/// address into the program's call of `fork`, say. `None` when unwinding fails first, or
/// when that pc is not code a symbol covers: glibc's `clone` (the vfork of `system` and
/// `posix_spawn`) is marked outermost, so the frame-pointer fallback reads stack data,
/// and glibc's `vfork` pops its return address before the syscall.
fn first_pc_outside_libc(
    tid: i32,
    regs: &libc::user_regs_struct,
    regions: &[memory::MemRegion],
    resolver: &Resolver,
    shadow: &BTreeMap<u64, u8>,
) -> Option<u64> {
    let in_libc = |pc: u64| {
        regions.iter().any(|r| {
            pc >= r.start
                && pc < r.end
                && Path::new(&r.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libc.so") || n.starts_with("libc-"))
        })
    };
    let t = Pid::from_raw(tid);
    let read_u64 = |addr: u64| read_u64_unpatched(t, shadow, addr);
    let is_code = |pc: u64| {
        regions
            .iter()
            .any(|r| pc >= r.start && pc < r.end && r.perms.contains('x'))
            && resolver.locate(pc).is_some_and(|l| l.symbol.is_some())
    };
    let (mut pc, mut sp, mut bp) = (regs.rip, regs.rsp, regs.rbp);
    for depth in 0..EVENT_CALLER_MAX_FRAMES {
        if !in_libc(pc) {
            return is_code(pc).then_some(pc);
        }
        let (ra, new_sp, new_bp, _) = unwind_step(resolver, &read_u64, depth, pc, sp, bp).ok()?;
        if ra < 0x1000 || new_sp <= sp {
            return None;
        }
        (pc, sp, bp) = (ra, new_sp, new_bp);
    }
    None
}

/// `/proc/<pid>/stat` field 4 (ppid).
fn parent_pid(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

const PTRACE_GET_SYSCALL_INFO: libc::c_uint = 0x420e;
const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// Whether `tid` sits in a syscall-entry stop (PTRACE_GET_SYSCALL_INFO's op is
/// PTRACE_SYSCALL_INFO_ENTRY; Linux 5.3+, false before).
fn at_syscall_entry_stop(tid: i32) -> bool {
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
fn syscall_entry_of(tid: i32) -> Option<Value> {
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
fn syscall_stop_abi(tid: i32, rip: u64, shadow: &BTreeMap<u64, u8>) -> (Abi, bool) {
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

fn sys_regs(r: &libc::user_regs_struct) -> SysRegs {
    SysRegs {
        rax: r.rax,
        orig_rax: r.orig_rax,
        args64: [r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9],
        args32: [r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rbp],
    }
}

/// The syscall a stopped thread was blocked in, if its stop interrupted one.
fn interrupted_syscall_of(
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

fn is_esrch_anyhow(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    s.contains("ESRCH") || s.contains("No such process") || s.contains("os error 3")
}

/// Reap a SIGKILLed tracee so it does not linger as a zombie in `ps`: its final
/// status, unless it was already reaped.
///
/// Never a blocking wait: a task in a ptrace stop we already collected (its exit stop,
/// #490, most of all) reports nothing more until it is resumed, and a process already
/// exiting drops the SIGKILL that would wake it. So every pass resumes the task
/// (PTRACE_CONT fails harmlessly on one that is not stopped) and polls. Gives up after
/// `REAP_KILLED_LIMIT` rather than wedge the session.
fn reap_killed(pid: Pid) -> Option<WaitStatus> {
    let deadline = Instant::now() + REAP_KILLED_LIMIT;
    let mut nap = Duration::from_micros(50);
    loop {
        let _ = signals::cont(pid, None);
        match waitpid(pid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(s @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) => return Some(s),
            Ok(_) | Err(Errno::EINTR) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            tracing::warn!(pid = pid.as_raw(), "killed task not reaped in time");
            return None;
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(5));
    }
}

/// How long `reap_killed` waits for one killed task to die.
const REAP_KILLED_LIMIT: Duration = Duration::from_secs(5);

fn wait_for_stop(pid: Pid) -> Result<WaitStatus> {
    loop {
        let status = waitpid(pid, Some(WaitPidFlag::empty())).context("waitpid")?;
        match status {
            WaitStatus::StillAlive => continue,
            s => return Ok(s),
        }
    }
}

/// Soft `RLIMIT_STACK` of `pid` in bytes, from `/proc/<pid>/limits`; `None` if unlimited.
fn stack_rlimit(pid: i32) -> Option<u64> {
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let line = limits.lines().find(|l| l.starts_with("Max stack size"))?;
    line["Max stack size".len()..]
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// `sizeof(struct pthread)` from the target's glibc, which exports it for libthread_db:
/// libc.so.6's definition, else (a static program) the program's own.
fn tcb_size(pid: Pid, resolver: &Resolver) -> u64 {
    const NAME: &str = "_thread_db_sizeof_pthread";
    let read = || {
        let at = resolver
            .resolve_str(&format!("libc.so.6!{NAME}"))
            .or_else(|_| resolver.resolve_str(NAME))
            .ok()?;
        let mut buf = [0u8; 4];
        read_proc_mem(pid, at, &mut buf).ok()?;
        let size = u64::from(u32::from_le_bytes(buf));
        (0x100..=0x10000).contains(&size).then_some(size)
    };
    read().unwrap_or(memory::classify::DEFAULT_TCB_SIZE)
}

fn read_word(pid: Pid, at: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    read_proc_mem(pid, at, &mut buf).ok()?;
    Some(u64::from_le_bytes(buf))
}

/// `fs_base` points at a glibc TCB: its `tcbhead_t` (`{tcb, dtv, self, ...}`) has
/// `tcb` and `self` pointing at itself.
fn glibc_tcb(pid: Pid, tcb: u64) -> bool {
    let at = |off: u64| tcb.checked_add(off).and_then(|a| read_word(pid, a));
    tcb != 0 && at(0) == Some(tcb) && at(16) == Some(tcb)
}

/// Lowest address of the static TLS below the glibc TCB at `tcb` ([`glibc_tcb`];
/// x86-64: TLS blocks sit below the thread pointer), from its DTV at `tcb + 8`:
/// `dtv[-1]` counts the module slots, and each 16-byte slot is `{block, to_free}`.
/// Static blocks have no `to_free`; blocks `__tls_get_addr` allocated later do, and
/// unused or unallocated slots hold 0 or -1.
fn static_tls_start(pid: Pid, tcb: u64) -> Option<u64> {
    /// Larger static TLS than this is not believed.
    const CAP: u64 = 16 << 20;
    const MAX_SLOTS: u64 = 4096;
    let dtv = read_word(pid, tcb.checked_add(8)?)?;
    let slots = read_word(pid, dtv.checked_sub(16)?)?;
    if slots == 0 || slots > MAX_SLOTS {
        return None;
    }
    let mut buf = vec![0u8; slots as usize * 16];
    read_proc_mem(pid, dtv.checked_add(16)?, &mut buf).ok()?;
    buf.chunks_exact(16)
        .map(|s| {
            let half = |i: usize| u64::from_le_bytes(s[i..i + 8].try_into().unwrap());
            (half(0), half(8))
        })
        // fs_base itself may sit below CAP (a non-PIE static program's brk heap).
        .filter(|&(block, to_free)| to_free == 0 && block != 0 && block < tcb && tcb - block <= CAP)
        .map(|(block, _)| block)
        .min()
}

fn parse_maps(pid: i32) -> Result<Vec<MapEntry>> {
    Ok(memory::read_regions(pid)?
        .iter()
        .map(MapEntry::from)
        .collect())
}

impl From<&memory::MemRegion> for MapEntry {
    fn from(r: &memory::MemRegion) -> Self {
        Self {
            start: r.start,
            end: r.end,
            perms: r.perms.clone(),
            path: r.path.clone(),
        }
    }
}

/// 8 bytes of `pid`'s memory at `addr` (little-endian), with each planted int3 in
/// `shadow` (address -> original byte) read back as the original. The unwinders read
/// code through this too: a breakpoint on a Go function's `name+0` would otherwise hide
/// the stack check `at_entry_frame` matches (#631).
fn read_u64_unpatched(pid: Pid, shadow: &BTreeMap<u64, u8>, addr: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    read_proc_mem(pid, addr, &mut b).ok()?;
    for (&at, &original) in shadow.range(addr..addr.saturating_add(8)) {
        b[(at - addr) as usize] = original;
    }
    Some(u64::from_le_bytes(b))
}

fn read_proc_mem(pid: Pid, addr: u64, buf: &mut [u8]) -> Result<()> {
    let want = buf.len();
    {
        let local = IoSliceMut::new(buf);
        let remote = nix::sys::uio::RemoteIoVec {
            base: addr as usize,
            len: want,
        };
        match nix::sys::uio::process_vm_readv(pid, &mut [local], &[remote]) {
            Ok(n) if n == want => return Ok(()),
            Ok(_) | Err(_) => {}
        }
    }
    let mut offset = 0usize;
    while offset < buf.len() {
        let word = ptrace::read(pid, (addr as usize + offset) as ptrace::AddressType)
            .map_err(|e| anyhow!("ptrace read: {e}"))? as u64;
        let bytes = word.to_ne_bytes();
        let take = (buf.len() - offset).min(8);
        buf[offset..offset + take].copy_from_slice(&bytes[..take]);
        offset += take;
    }
    Ok(())
}

fn write_proc_mem(pid: Pid, addr: u64, data: &[u8]) -> Result<()> {
    let local = IoSlice::new(data);
    let remote = nix::sys::uio::RemoteIoVec {
        base: addr as usize,
        len: data.len(),
    };
    match nix::sys::uio::process_vm_writev(pid, &[local], &[remote]) {
        Ok(n) if n == data.len() => return Ok(()),
        Ok(_) | Err(_) => {}
    }
    let mut offset = 0usize;
    while offset < data.len() {
        let aligned = (addr as usize + offset) & !7;
        let mut word = if aligned == addr as usize + offset && data.len() - offset >= 8 {
            0u64
        } else {
            ptrace::read(pid, aligned as ptrace::AddressType).unwrap_or(0) as u64
        };
        let mut bytes = word.to_ne_bytes();
        while offset < data.len() {
            let bi = (addr as usize + offset) - aligned;
            if bi >= 8 {
                break;
            }
            bytes[bi] = data[offset];
            offset += 1;
        }
        word = u64::from_ne_bytes(bytes);
        unsafe {
            let ret = libc::ptrace(
                libc::PTRACE_POKEDATA,
                pid.as_raw(),
                aligned as *const libc::c_void,
                word as *const libc::c_void,
            );
            if ret == -1 {
                return Err(anyhow!("PTRACE_POKEDATA failed: {}", Errno::last()));
            }
        }
    }
    Ok(())
}

fn get_user_regs(pid: Pid) -> Result<serde_json::Value> {
    let regs = read_user_regs(pid)?;
    Ok(serde_json::json!({
        "r15": regs.r15,
        "r14": regs.r14,
        "r13": regs.r13,
        "r12": regs.r12,
        "rbp": regs.rbp,
        "rbx": regs.rbx,
        "r11": regs.r11,
        "r10": regs.r10,
        "r9": regs.r9,
        "r8": regs.r8,
        "rax": regs.rax,
        "rcx": regs.rcx,
        "rdx": regs.rdx,
        "rsi": regs.rsi,
        "rdi": regs.rdi,
        "orig_rax": regs.orig_rax,
        "rip": regs.rip,
        "cs": regs.cs,
        "eflags": regs.eflags,
        "rsp": regs.rsp,
        "ss": regs.ss,
        "fs_base": regs.fs_base,
        "gs_base": regs.gs_base,
        "ds": regs.ds,
        "es": regs.es,
        "fs": regs.fs,
        "gs": regs.gs,
    }))
}

fn read_user_regs(pid: Pid) -> Result<libc::user_regs_struct> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let iov = libc::iovec {
        iov_base: &mut regs as *mut _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&regs),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &iov as *const _ as *const libc::c_void,
        )
    };
    if ret == -1 {
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                &mut regs as *mut _ as *mut libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("get regs failed: {}", Errno::last()));
        }
    }
    Ok(regs)
}

fn set_user_regs(pid: Pid, regs_json: &serde_json::Value) -> Result<()> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let current = get_user_regs(pid)?;
    macro_rules! set_reg {
        ($field:ident) => {
            regs.$field = regs_json
                .get(stringify!($field))
                .and_then(|v| v.as_u64())
                .or_else(|| current.get(stringify!($field)).and_then(|v| v.as_u64()))
                .unwrap_or(0);
        };
    }
    set_reg!(r15);
    set_reg!(r14);
    set_reg!(r13);
    set_reg!(r12);
    set_reg!(rbp);
    set_reg!(rbx);
    set_reg!(r11);
    set_reg!(r10);
    set_reg!(r9);
    set_reg!(r8);
    set_reg!(rax);
    set_reg!(rcx);
    set_reg!(rdx);
    set_reg!(rsi);
    set_reg!(rdi);
    set_reg!(orig_rax);
    set_reg!(rip);
    set_reg!(cs);
    set_reg!(eflags);
    set_reg!(rsp);
    set_reg!(ss);
    set_reg!(fs_base);
    set_reg!(gs_base);
    set_reg!(ds);
    set_reg!(es);
    set_reg!(fs);
    set_reg!(gs);

    let iov = libc::iovec {
        iov_base: &regs as *const _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&regs),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_SETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &iov as *const _ as *const libc::c_void,
        )
    };
    if ret == -1 {
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_SETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                &regs as *const _ as *const libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("set regs failed: {}", Errno::last()));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;

/// A `force_return` request (#481).
#[derive(Debug, Default)]
pub struct ForceReturn {
    /// Innermost frame to keep popping through (0 = the current function).
    pub frame: usize,
    pub rax: Option<u64>,
    pub rdx: Option<u64>,
    /// The value for xmm0 as given.
    pub float: Option<ForceFloat>,
    /// Pop even when some callee-saved register cannot be restored.
    pub force: bool,
}

/// A floating-point `force_return` value for xmm0 (#552).
#[derive(Debug)]
pub struct ForceFloat {
    pub value: f64,
    /// `float_size` as given (4 or 8); `None` takes the DWARF return type's width.
    pub size: Option<u64>,
    /// The value as the caller wrote it, echoed in the result.
    pub given: Value,
}

impl ForceFloat {
    /// Low 64 bits of xmm0 holding the value as a `width`-byte float (4: a float in the
    /// low 32 bits, else a double).
    fn bits(&self, width: u64) -> u64 {
        if width == 4 {
            u64::from((self.value as f32).to_bits())
        } else {
            self.value.to_bits()
        }
    }
}

/// The caller state after popping frames `0..=frame`.
#[derive(Debug)]
struct FramePop {
    rip: u64,
    rsp: u64,
    /// Callee-saved registers as the caller sees them, in `CALLEE_SAVED` order.
    callee: [u64; 6],
    /// Callee-saved registers recovered from the popped frames (not left as they were).
    restored: Vec<&'static str>,
    /// Each popped frame: depth, pc, sp and how its caller was found.
    popped: Vec<(usize, u64, u64, &'static str)>,
    /// Why the pop may leave the caller with wrong registers; empty when it is exact.
    unsafe_reasons: Vec<String>,
}

/// `pc` in the function starting at `start` still has the entry's frame: it is the first
/// instruction, or the one right after Go's stack check (`disasm::go_stack_check`), which
/// touches only r12 and flags. Go binaries have no `.eh_frame`, so without this a
/// `force_return` at a Go function-name breakpoint would have no exact unwind (#622).
/// `read_u64` must read planted int3s back as the original bytes
/// (`read_u64_unpatched`): with a `name+0` breakpoint too, the check starts with 0xCC
/// and would not match (#631).
fn at_entry_frame(read_u64: &dyn Fn(u64) -> Option<u64>, start: u64, pc: u64) -> bool {
    if pc == start {
        return true;
    }
    let mut code = Vec::with_capacity(32);
    for i in 0..4 {
        match read_u64(start + i * 8) {
            Some(word) => code.extend_from_slice(&word.to_le_bytes()),
            None => break,
        }
    }
    crate::disasm::go_stack_check(&code, start).is_some_and(|(after, _)| after == pc)
}

/// Unwind frames `0..=frame` from the registers `regs`, tracking the callee-saved
/// registers each frame restores. `.eh_frame` rules first; without CFI, a pc at its
/// function's first instruction, or right after a Go stack check, pops exactly
/// (`rip = [rsp]`, `rsp += 8`), and anything
/// else falls back to the frame-pointer chain and is marked unsafe. Errors are frames
/// that cannot be popped at all.
fn plan_frame_pop(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    regs: &Value,
    frame: usize,
) -> std::result::Result<FramePop, String> {
    use crate::symbols::{dwarf_reg_name, SavedRule, CALLEE_SAVED};
    let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut callee = CALLEE_SAVED.map(reg);
    let (mut pc, mut sp) = (reg("rip"), reg("rsp"));
    let mut out = FramePop {
        rip: 0,
        rsp: 0,
        callee,
        restored: Vec::new(),
        popped: Vec::new(),
        unsafe_reasons: Vec::new(),
    };
    for depth in 0..=frame {
        let name = resolver
            .locate_frame(pc, depth)
            .map(|l| l.label())
            .unwrap_or_else(|| format!("0x{pc:x}"));
        let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
        let mut restore = |i: usize, v: u64, callee: &mut [u64; 6]| {
            callee[i] = v;
            if !out.restored.contains(&CALLEE_SAVED[i]) {
                out.restored.push(CALLEE_SAVED[i]);
            }
        };
        let (ra, cfa, how) = match resolver.frame_rule_or_why(lookup) {
            Ok(rule) => {
                let base = match rule.cfa_reg {
                    CfaReg::Rsp => sp,
                    CfaReg::Rbp => callee[1],
                };
                let cfa = base.wrapping_add_signed(rule.cfa_offset);
                let off = rule.ra_offset.ok_or_else(|| {
                    format!("frame {depth} ({name}) is the outermost frame: no caller to return to")
                })?;
                let ra = read_u64(cfa.wrapping_add_signed(off)).ok_or_else(|| {
                    format!("return address of frame {depth} ({name}) is unreadable")
                })?;
                let before = callee;
                for (i, rule) in rule.saved.iter().enumerate() {
                    let reg_name = CALLEE_SAVED[i];
                    let value = match *rule {
                        SavedRule::Unchanged => continue,
                        SavedRule::At(o) => {
                            let at = cfa.wrapping_add_signed(o);
                            read_u64(at).ok_or_else(|| {
                                format!("{reg_name} saved by frame {depth} ({name}) at 0x{at:x} is unreadable")
                            })?
                        }
                        SavedRule::CfaPlus(o) => cfa.wrapping_add_signed(o),
                        SavedRule::InRegister(n) => {
                            let src = dwarf_reg_name(n);
                            let slot = src.and_then(|s| CALLEE_SAVED.iter().position(|c| *c == s));
                            match (slot, src) {
                                (Some(j), _) => before[j],
                                // Caller-saved registers are only known in the innermost frame.
                                (None, Some(s)) if depth == 0 => reg(s),
                                _ => {
                                    out.unsafe_reasons.push(format!(
                                        "callee-saved {reg_name} of frame {depth} ({name}) is held in a register that is not recovered"
                                    ));
                                    continue;
                                }
                            }
                        }
                        SavedRule::Unknown(why) => {
                            out.unsafe_reasons.push(format!(
                                "callee-saved {reg_name} not described by CFI in frame {depth} ({name}): {why}"
                            ));
                            continue;
                        }
                    };
                    restore(i, value, &mut callee);
                }
                (ra, cfa, "cfi")
            }
            Err(_)
                if depth == 0
                    && resolver
                        .function_bounds(pc)
                        .is_some_and(|(start, _)| at_entry_frame(read_u64, start, pc)) =>
            {
                // First instruction, or right past a Go stack check (where a breakpoint on
                // a Go function's name sits, #622): nothing pushed yet, the return
                // address is at [rsp].
                let ra = read_u64(sp)
                    .ok_or_else(|| format!("return address at [rsp] 0x{sp:x} is unreadable"))?;
                (ra, sp.wrapping_add(8), "entry")
            }
            Err(why) => {
                let bp = callee[1];
                // `no CFI`, or CFI whose CFA this unwinder cannot evaluate.
                let why = why.unwrap_or("no CFI");
                out.unsafe_reasons.push(format!(
                    "{why} for frame {depth} ({name}) and it is past its first instruction: callee-saved registers it saved (rbx, r12-r15) cannot be restored"
                ));
                if bp == 0 || bp < sp {
                    return Err(format!(
                        "{why} for frame {depth} ({name}) and rbp 0x{bp:x} is not a frame pointer above sp 0x{sp:x} (force cannot override this)"
                    ));
                }
                let (Some(ra), Some(saved)) = (read_u64(bp.wrapping_add(8)), read_u64(bp)) else {
                    return Err(format!(
                        "frame pointer chain of frame {depth} ({name}) is unreadable"
                    ));
                };
                restore(1, saved, &mut callee);
                (ra, bp.wrapping_add(16), "frame_pointer")
            }
        };
        if ra < 0x1000 {
            return Err(format!(
                "frame {depth} ({name}) is the outermost frame: no caller to return to"
            ));
        }
        if cfa <= sp {
            return Err(format!(
                "the stack does not advance past frame {depth} ({name})"
            ));
        }
        out.popped.push((depth, pc, sp, how));
        pc = ra;
        sp = cfa;
    }
    out.rip = pc;
    out.rsp = sp;
    out.callee = callee;
    Ok(out)
}

/// Why a forced return value may not reach the caller: `Unsafe` is refused unless
/// `force`, `Warn` only marks the result inexact.
#[derive(Debug, PartialEq, Eq)]
enum ReturnIssue {
    Unsafe(String),
    Warn(String),
}

/// Check the DWARF return type of the function in frame `depth` at `pc`: `force_return`
/// fills only scalar, {rax, rdx} and xmm0 returns. A struct over 16 bytes, or a C++ class
/// that is non-trivial for the purposes of calls at any size, comes back through a hidden
/// sret pointer and a `long double` (or 128-bit float) in x87 st(0) / a full xmm0, so
/// neither would be set; a class the DWARF cannot classify may be sret. A value given only
/// in the register the type does not use (`value` alone for a float, `float` alone for an
/// integer or pointer) leaves the register the caller reads stale. Without DWARF the type
/// is unknown. Also returns the width `float` is written at: the DWARF `float` / `double`
/// width when known (a `float_size` that disagrees is converted with a warning), else
/// `float_size` or 8.
fn return_type_issue(
    resolver: &crate::symbols::Resolver,
    pc: u64,
    depth: usize,
    gave_int: bool,
    float: Option<&ForceFloat>,
) -> (Option<ReturnIssue>, u64) {
    use crate::symbols::{CallPassing, ScalarKind};
    let given_width = float.and_then(|f| f.size).unwrap_or(8);
    let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
    let func = resolver
        .locate_frame(pc, depth)
        .and_then(|l| l.symbol)
        .unwrap_or_else(|| format!("0x{pc:x}"));
    // Only an aggregate return is classified (it may read the whole DWARF), and only here,
    // not for every frame_variables call.
    let found = resolver
        .module_of(lookup)
        .and_then(|(path, rel, _)| crate::symbols::return_passing(&path, rel).ok());
    let Some((return_type, passing)) = found else {
        return (
            Some(ReturnIssue::Warn(format!(
                "return type of {func} unknown (no DWARF): an sret struct or long double \
                 return would not be detected; only rax, rdx and xmm0 are set"
            ))),
            given_width,
        );
    };
    let Some((name, size, kind)) = return_type else {
        return (None, given_width);
    };
    let s = size.map(|s| format!(" ({s} bytes)")).unwrap_or_default();
    match passing {
        CallPassing::Value => {}
        CallPassing::Reference(why) => {
            return (
                Some(ReturnIssue::Unsafe(format!(
                    "{func} returns {name}{s} through a hidden sret pointer: {why}, so it is \
                     non-trivial for the purposes of calls (Itanium C++ ABI); the caller's \
                     buffer would not be filled"
                ))),
                given_width,
            )
        }
        CallPassing::Uncertain(why) => {
            return (
                Some(ReturnIssue::Unsafe(format!(
                    "{func} may return {name}{s} through a hidden sret pointer: {why}, so \
                     whether it is trivial for the purposes of calls is unknown; if it is not, \
                     the caller's buffer would not be filled"
                ))),
                given_width,
            )
        }
    }
    let issue = match (kind, size) {
        (Some(ScalarKind::Float), Some(s)) if s > 8 => Some(ReturnIssue::Unsafe(format!(
            "{func} returns {name} ({s} bytes) in x87 st(0) or a full xmm0, which force_return \
             does not set"
        ))),
        // _Float16 and the like: not a width force_return writes.
        (Some(ScalarKind::Float), s) if !matches!(s, Some(4 | 8)) => {
            let s = s
                .map(|s| format!("{s} bytes"))
                .unwrap_or("unknown size".into());
            Some(ReturnIssue::Unsafe(format!(
                "{func} returns {name} ({s}): force_return writes only a 4-byte float or an \
                 8-byte double to xmm0"
            )))
        }
        (None, Some(s)) if s > 16 => Some(ReturnIssue::Unsafe(format!(
            "{func} returns {name} ({s} bytes) through a hidden sret pointer: the caller's \
             buffer would not be filled"
        ))),
        (None, _) => Some(ReturnIssue::Warn(format!(
            "{func} returns the aggregate {name}: only rax, rdx and xmm0 are set, not placed \
             per the ABI classification of its fields"
        ))),
        (Some(ScalarKind::Float), _) if gave_int && float.is_none() => {
            Some(ReturnIssue::Warn(format!(
                "{func} returns {name} in xmm0, but only value (rax) was given: the caller \
                 reads a stale xmm0; pass float instead"
            )))
        }
        (Some(ScalarKind::Float), Some(w @ (4 | 8))) => {
            let f = float.map(|f| (f.size, f.value));
            let kind = if w == 4 { "float" } else { "double" };
            let issue = match f {
                Some((Some(g), _)) if g != w => Some(ReturnIssue::Warn(format!(
                    "{func} returns {name} ({w} bytes) but float_size {g} was given: the \
                     value was converted to a {w}-byte {kind}, which may round it"
                ))),
                Some((_, x)) if w == 4 && x.is_finite() && !(x as f32).is_finite() => {
                    Some(ReturnIssue::Warn(format!(
                        "{func} returns {name} (4 bytes): {x} is out of float range and \
                         became infinity"
                    )))
                }
                // Underflow: to zero, or to a denormal that keeps fewer bits.
                Some((_, x))
                    if w == 4
                        && x.is_finite()
                        && x != 0.0
                        && ((x as f32) == 0.0 || (x as f32).is_subnormal()) =>
                {
                    Some(ReturnIssue::Warn(format!(
                        "{func} returns {name} (4 bytes): {x} is below the normal float range \
                         and became {}",
                        x as f32
                    )))
                }
                _ => None,
            };
            return (issue, w);
        }
        (Some(k), _) if k != ScalarKind::Float && float.is_some() && !gave_int => {
            Some(ReturnIssue::Warn(format!(
                "{func} returns {name} in rax, but only float (xmm0) was given: the caller \
                 reads a stale rax; pass value instead"
            )))
        }
        _ => None,
    };
    (issue, given_width)
}

/// The thread's `x86_Thread_features` when they include a user shadow stack (CET `shstk`).
fn shadow_stack_features(tid: i32) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    let features = status
        .lines()
        .find_map(|l| l.strip_prefix("x86_Thread_features:"))?
        .trim();
    features
        .split_whitespace()
        .any(|f| f == "shstk")
        .then(|| features.to_string())
}

/// Set the low 64 bits of xmm0 to `low` and clear its high half.
fn set_xmm0(tid: Pid, low: u64) -> Result<()> {
    let mut fp: libc::user_fpregs_struct = unsafe { std::mem::zeroed() };
    let fp_ptr = &mut fp as *mut libc::user_fpregs_struct as *mut libc::c_void;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETFPREGS,
            tid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            fp_ptr,
        )
    };
    if ret == -1 {
        bail!("get fp regs failed: {}", Errno::last());
    }
    fp.xmm_space[0] = low as u32;
    fp.xmm_space[1] = (low >> 32) as u32;
    fp.xmm_space[2] = 0;
    fp.xmm_space[3] = 0;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_SETFPREGS,
            tid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            fp_ptr,
        )
    };
    if ret == -1 {
        bail!("set fp regs failed: {}", Errno::last());
    }
    Ok(())
}

/// One unwind step from frame `depth` at (pc, sp, bp): the caller's pc, sp and bp (that sp
/// is this frame's CFA) and how it was found, or why unwinding ends here. `.eh_frame` rules
/// first, then the frame-pointer chain.
fn unwind_step(
    resolver: &crate::symbols::Resolver,
    read_u64: &dyn Fn(u64) -> Option<u64>,
    depth: usize,
    pc: u64,
    sp: u64,
    bp: u64,
) -> std::result::Result<(u64, u64, u64, &'static str), &'static str> {
    // A return address points after the call; look up the call itself.
    let lookup = if depth == 0 { pc } else { pc.saturating_sub(1) };
    match resolver.frame_rule(lookup) {
        Some(rule) => {
            let base = match rule.cfa_reg {
                CfaReg::Rsp => sp,
                CfaReg::Rbp => bp,
            };
            let cfa = base.wrapping_add_signed(rule.cfa_offset);
            // No return-address rule: the outermost frame (e.g. _start).
            let off = rule.ra_offset.ok_or("outermost_frame")?;
            let ra = read_u64(cfa.wrapping_add_signed(off)).ok_or("unreadable_frame")?;
            let saved_bp = rule
                .rbp_offset
                .and_then(|o| read_u64(cfa.wrapping_add_signed(o)))
                .unwrap_or(bp);
            Ok((ra, cfa, saved_bp, "cfi"))
        }
        // Frame 0 still with its entry's frame (no CFI, as in Go): rbp is the caller's, so
        // the frame-pointer chain would skip the caller (#622).
        None if depth == 0
            && resolver
                .function_bounds(pc)
                .is_some_and(|(start, _)| at_entry_frame(read_u64, start, pc)) =>
        {
            let ra = read_u64(sp).ok_or("unreadable_frame")?;
            Ok((ra, sp.wrapping_add(8), bp, "entry"))
        }
        None if bp != 0 && bp > sp.saturating_sub(1) => {
            match (read_u64(bp.wrapping_add(8)), read_u64(bp)) {
                (Some(ra), Some(saved)) => Ok((ra, bp.wrapping_add(16), saved, "frame_pointer")),
                _ => Err("unreadable_frame"),
            }
        }
        None => Err("no_unwind_info"),
    }
}

/// A caller frame's `frame_locals` label shows the line of the call, not the line its
/// pc (the return address) is about to execute; a label without a line has nothing to mark.
fn mark_call_line(out: &mut serde_json::Value, frame: usize, loc: Option<&Location>) {
    if frame > 0 && loc.is_some_and(|l| l.line.is_some()) {
        out["call_line"] = serde_json::Value::Bool(true);
    }
}

/// Little-endian bytes of `value` for a scalar field of `size` bytes and `kind`. Integers
/// may be JSON numbers or strings (`-3`, `0x10`); pointers also take a symbol-free address.
fn encode_field_value(value: &Value, kind: ScalarKind, size: u64) -> Result<Vec<u8>> {
    let n = size as usize;
    if kind == ScalarKind::Float {
        let f = match value {
            Value::Number(x) => x.as_f64(),
            Value::String(t) => t.trim().parse::<f64>().ok(),
            _ => None,
        }
        .ok_or_else(|| anyhow!("expected a number, got {value}"))?;
        let fits = match n {
            4 => (f as f32).is_finite() || !f.is_finite(),
            _ => true,
        };
        if !fits {
            bail!("{f} does not fit a 4-byte float");
        }
        return match n {
            4 => Ok((f as f32).to_le_bytes().to_vec()),
            8 => Ok(f.to_le_bytes().to_vec()),
            _ => bail!("float of {n} bytes is not supported"),
        };
    }
    let int: i128 = match value {
        Value::Number(x) => x
            .as_i64()
            .map(i128::from)
            .or_else(|| x.as_u64().map(i128::from))
            .ok_or_else(|| anyhow!("expected an integer, got {value}"))?,
        Value::Bool(b) => i128::from(*b),
        Value::String(t) => {
            let t = t.trim();
            let (neg, digits) = match t.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, t),
            };
            let mag = match digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                Some(h) => u64::from_str_radix(h, 16),
                None => digits.parse::<u64>(),
            }
            .map_err(|_| anyhow!("expected an integer, got {t:?}"))?;
            if neg {
                -i128::from(mag)
            } else {
                i128::from(mag)
            }
        }
        _ => bail!("expected an integer, got {value}"),
    };
    let bits = 8 * n as u32;
    let (lo, hi) = match kind {
        ScalarKind::Signed => (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1),
        _ => (0, (1i128 << bits) - 1),
    };
    if int < lo || int > hi {
        bail!("{int} does not fit ({lo}..={hi})");
    }
    Ok((int as u64).to_le_bytes()[..n].to_vec())
}

const PROLOGUE_NOTE: &str = "in prologue: not stored yet";

/// The `frame_locals` `names` / `type_layout` `fields` filter (#478), one rule per entry:
/// an entry that equals some name exactly (case-sensitive) keeps only those exact names,
/// so `L` does not also pick `val` and `loop`. Any other entry keeps names containing it,
/// case ignored. With `paths` (`type_layout` member paths like `hdr.a`), the whole path or
/// its last component counts as exact, and an exact parent also keeps its `parent.*`
/// descendants, so `hdr` at depth 1 lists `hdr` and `hdr.a`, `hdr.b`, ...
struct NameFilter {
    /// Each entry with whether it matched a name exactly, and its lowercase form.
    entries: Vec<(String, bool, String)>,
    paths: bool,
}

impl NameFilter {
    fn new<'a>(
        wanted: &[String],
        names: impl Iterator<Item = &'a str> + Clone,
        paths: bool,
    ) -> Self {
        let entries = wanted
            .iter()
            .map(|w| {
                let exact = names.clone().any(|n| Self::same(n, w, paths));
                (w.clone(), exact, w.to_lowercase())
            })
            .collect();
        Self { entries, paths }
    }

    /// `name` is `entry`; for a member path, also when its last component is.
    fn same(name: &str, entry: &str, paths: bool) -> bool {
        name == entry || (paths && name.rsplit('.').next() == Some(entry))
    }

    /// `name` or, for a member path, one of its parent paths is exactly `entry`.
    fn exact(&self, name: &str, entry: &str) -> bool {
        if !self.paths {
            return name == entry;
        }
        let ends = name.match_indices('.').map(|(i, _)| i);
        ends.chain([name.len()])
            .any(|end| Self::same(&name[..end], entry, true))
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn keeps(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        self.is_empty()
            || self.entries.iter().any(|(w, exact, lw)| {
                if *exact {
                    self.exact(name, w)
                } else {
                    lower.contains(lw.as_str())
                }
            })
    }

    /// The entries echoed back with the rule each used: `{name, matched}`.
    fn echo(&self) -> Value {
        self.entries
            .iter()
            .map(|(w, exact, _)| {
                serde_json::json!({
                    "name": w,
                    "matched": if *exact { "exact" } else { "substring" },
                })
            })
            .collect()
    }
}

/// One `type_layout` member as a line: `+0x8 b: long [8] @0x55d0… = 2`, with
/// `bits a..b of the struct (bytes c..d, type size n)` for bitfields in place of `[n]`;
/// address and value appear only when an instance was given. An unknown offset is `+?`.
fn member_line(m: &Value) -> String {
    let mut s = match m["offset"].as_u64() {
        Some(offset) => format!("+0x{offset:x}"),
        None => "+?".to_string(),
    };
    s.push_str(&format!(
        " {}: {}",
        m["name"].as_str().unwrap_or("?"),
        m["type"].as_str().unwrap_or("?"),
    ));
    let size = m["size"].as_u64();
    if let Some(bits) = m["bit_size"].as_u64() {
        // The bits and the bytes they span; `size` is the declared type's, not a span.
        let mut about = Vec::new();
        match m["bit_offset"].as_u64() {
            Some(from) => {
                let to = from + bits;
                s.push_str(&format!(" bits {from}..{to} of the struct"));
                about.push(format!("bytes {}..{}", from / 8, to.div_ceil(8)));
            }
            None => s.push_str(&format!(" {bits} bits at an unknown position")),
        }
        if let Some(n) = size {
            about.push(format!("type size {n}"));
        }
        if !about.is_empty() {
            s.push_str(&format!(" ({})", about.join(", ")));
        }
    } else if let Some(n) = size {
        s.push_str(&format!(" [{n}]"));
    }
    if let Some(at) = m["addr_hex"].as_str() {
        s.push_str(&format!(" @{at}"));
    }
    if let (Some(v), Some(n)) = (m["value"].as_u64(), m["size"].as_u64()) {
        s.push_str(&format!(
            " = {}",
            match m["kind"].as_str() {
                Some(kind) => kind_value(v, n, kind),
                None => typed_value(v, n, m["type"].as_str().unwrap_or("")),
            }
        ));
        if let Some(sym) = m["points_to"].as_str() {
            s.push_str(&format!(" <{sym}>"));
        }
    }
    s
}

/// A little-endian scalar of `size` bytes shown by its DWARF encoding (`signed`,
/// `unsigned`, `float`, `pointer`), which already follows typedefs and qualifiers.
fn kind_value(raw: u64, size: u64, kind: &str) -> String {
    match (kind, size) {
        ("float", 4) => format!("{}", f32::from_bits(raw as u32)),
        ("float", 8) => format!("{}", f64::from_bits(raw)),
        ("pointer", _) => format!("0x{raw:x}"),
        ("signed", 1..=8) => {
            let shift = 64 - 8 * size as u32;
            format!("{}", ((raw << shift) as i64) >> shift)
        }
        _ => format!("{raw}"),
    }
}

/// Fallback when DWARF gave no encoding. A little-endian scalar of `size` bytes shown by its C type: floats as floats, signed
/// integers sign-extended, pointers in hex, everything else unsigned.
fn typed_value(raw: u64, size: u64, ty: &str) -> String {
    let t = ty.trim();
    if t.ends_with('*') {
        return format!("0x{raw:x}");
    }
    match (t, size) {
        ("float", 4) => return format!("{}", f32::from_bits(raw as u32)),
        ("double", 8) => return format!("{}", f64::from_bits(raw)),
        _ => {}
    }
    let unsigned = t.contains("unsigned")
        || t.starts_with("uint")
        || t.starts_with("u_")
        || matches!(
            t,
            "size_t" | "uintptr_t" | "bool" | "_Bool" | "u8" | "u16" | "u32" | "u64"
        );
    let signed = !unsigned
        && (t.starts_with("int")
            || t.starts_with("signed")
            || matches!(
                t,
                "char"
                    | "short"
                    | "long"
                    | "long long"
                    | "long int"
                    | "short int"
                    | "ssize_t"
                    | "intptr_t"
                    | "ptrdiff_t"
                    | "off_t"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
            ));
    if signed && (1..=8).contains(&size) {
        let shift = 64 - 8 * size as u32;
        return format!("{}", ((raw << shift) as i64) >> shift);
    }
    format!("{raw}")
}

#[cfg(test)]
mod typed_value_tests {
    use super::{kind_value, member_line, typed_value, Value};

    #[test]
    fn scalars_show_by_their_c_type() {
        assert_eq!(typed_value(0xffff_fffb, 4, "int"), "-5");
        assert_eq!(typed_value(0xfb, 1, "char"), "-5");
        assert_eq!(typed_value(0xffff_fffb, 4, "unsigned int"), "4294967291");
        assert_eq!(typed_value(0xffff_fffb, 4, "uint32_t"), "4294967291");
        assert_eq!(typed_value(u64::MAX, 8, "int64_t"), "-1");
        assert_eq!(typed_value(1.5f64.to_bits(), 8, "double"), "1.5");
        assert_eq!(
            typed_value(u64::from(2.25f32.to_bits()), 4, "float"),
            "2.25"
        );
        assert_eq!(typed_value(0x5555_0000, 8, "struct node *"), "0x55550000");
        assert_eq!(typed_value(7, 4, "enum color"), "7");
        assert_eq!(kind_value(0xffff_fff5, 4, "signed"), "-11");
        assert_eq!(kind_value(u64::MAX - 5, 8, "signed"), "-6");
        assert_eq!(kind_value(0xffff_fff5, 4, "unsigned"), "4294967285");
        assert_eq!(kind_value(1.5f64.to_bits(), 8, "float"), "1.5");
        assert_eq!(kind_value(0x10, 8, "pointer"), "0x10");
        // A bitfield line shows its bits and the bytes they span; `size` is the type's.
        let bf = |offset: Value, bit_offset: Value| {
            member_line(&serde_json::json!({
                "name": "y", "type": "unsigned int", "offset": offset, "size": 4,
                "bit_size": 20, "bit_offset": bit_offset,
            }))
        };
        assert_eq!(
            bf(3.into(), 28.into()),
            "+0x3 y: unsigned int bits 28..48 of the struct (bytes 3..6, type size 4)"
        );
        assert_eq!(
            bf(Value::Null, Value::Null),
            "+? y: unsigned int 20 bits at an unknown position (type size 4)"
        );
        assert_eq!(
            member_line(&serde_json::json!({
                "name": "a", "type": "long", "offset": 8, "size": 8,
            })),
            "+0x8 a: long [8]"
        );
    }
}
