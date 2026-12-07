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
mod force_return;
mod hit_log;
mod hwdebug;
mod leftover;
mod mem_regs;
mod resume;
mod signal_ops;
mod step;
mod step_off;
mod stop_report;
mod symbols_view;
mod tasks;
mod type_layout;
mod unwind;
#[cfg(test)]
use self::attach::*;
#[cfg(test)]
pub(crate) use self::attach_stop::ATTACH_STOP_LIMIT_FOR;
use self::attach_stop::*;
pub use self::breakpoints::symbolic_spec;
use self::breakpoints::*;
use self::force_return::*;
pub use self::force_return::{ForceFloat, ForceReturn};
pub use self::hit_log::HitLogQuery;
use self::hit_log::*;
use self::hwdebug::*;
pub use self::leftover::detach_stopped_leftovers;
use self::leftover::*;
use self::mem_regs::*;
use self::resume::*;
use self::signal_ops::*;
use self::step::*;
#[cfg(test)]
pub(crate) use self::tasks::ABANDON_WAIT;
use self::tasks::*;
use self::type_layout::*;
use self::unwind::*;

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

#[cfg(test)]
pub(crate) mod tests;
