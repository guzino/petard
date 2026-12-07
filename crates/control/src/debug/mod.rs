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

/// Bounded record of logging-breakpoint hits for one launch or attach (#319): a new
/// target starts a fresh log and the old one stays readable as the previous run.
#[derive(Default)]
struct HitLog {
    /// Target this log belongs to and how it was started; `run` counts launches/attaches.
    pid: Option<i32>,
    started_by: &'static str,
    run: u64,
    total: u64,
    /// (breakpoint id, source pc, tid) -> hits.
    by_site: BTreeMap<(u64, u64, i32), u64>,
    /// (breakpoint id, old hex, new hex) -> hits, for watchpoints.
    changes: BTreeMap<(u64, String, String), u64>,
    /// The last `ring_rows()` hits in sequence order (`hit_log`, `hit_summary recent`).
    rows: VecDeque<HitRow>,
    /// Ring size set with `hit_summary {ring}`; 0 means `HIT_LOG_RING`.
    ring: usize,
    /// Rows evicted from the ring this run.
    dropped: u64,
    /// `symbol+off (file:line)` per logged pc, resolved while the target is alive.
    labels: HashMap<u64, Option<String>>,
}

impl HitLog {
    fn ring_rows(&self) -> usize {
        if self.ring == 0 {
            HIT_LOG_RING
        } else {
            self.ring
        }
    }

    /// Shrink the ring to `ring_rows()`, counting evicted rows as dropped.
    fn trim(&mut self) {
        while self.rows.len() > self.ring_rows() {
            self.rows.pop_front();
            self.dropped += 1;
        }
    }

    /// A fresh log for the same run, keeping its ring size.
    fn cleared(&self) -> HitLog {
        HitLog {
            pid: self.pid,
            started_by: self.started_by,
            run: self.run,
            ring: self.ring,
            ..HitLog::default()
        }
    }
}

/// One logged hit. Compact on purpose: at most about 256 bytes with 4 captures and
/// watch bytes, so the largest ring (`HIT_LOG_RING_MAX` rows) stays near 25 MB.
struct HitRow {
    n: u64,
    /// `CLOCK_MONOTONIC` when `waitpid` returned this stop.
    t_ns: u64,
    /// The stop was collected while the other threads were being stopped after another
    /// hit: `t_ns` is when it was collected, its hit happened at or before that.
    held: bool,
    breakpoint_id: u64,
    tid: i32,
    pc: u64,
    /// Watchpoints: bytes before and after the access, hex.
    watch: Option<Box<(String, String)>>,
    /// The breakpoint's capture expressions and their values (`None`: unreadable).
    captures: Option<Captures>,
}

/// Capture expressions and the values read at one hit (`None`: unreadable).
type Captures = (Arc<[String]>, Box<[Option<u64>]>);

impl HitRow {
    fn to_json(&self, at: String) -> Value {
        let mut row = serde_json::json!({
            "n": self.n,
            "t_ns": self.t_ns,
            "tid": self.tid,
            "at": at,
            "breakpoint_id": self.breakpoint_id,
        });
        if let Some((names, values)) = &self.captures {
            let captures: serde_json::Map<String, Value> = names
                .iter()
                .zip(values.iter())
                .map(|(name, v)| {
                    let v = match v {
                        Some(v) => serde_json::json!(format!("0x{v:x}")),
                        None => serde_json::json!("unreadable"),
                    };
                    (name.clone(), v)
                })
                .collect();
            row["captures"] = Value::Object(captures);
        }
        if let Some(w) = &self.watch {
            row["old_hex"] = serde_json::json!(w.0);
            row["new_hex"] = serde_json::json!(w.1);
        }
        if self.held {
            row["held"] = serde_json::json!(true);
        }
        row
    }
}

/// Arguments of `hit_log`.
pub struct HitLogQuery {
    pub since_n: Option<u64>,
    pub limit: usize,
    pub tid: Option<i32>,
    pub breakpoint_id: Option<u64>,
    pub previous: bool,
    pub record: bool,
}

/// Default logged-hit ring per launch/attach, and the most `hit_summary {ring}` allows.
const HIT_LOG_RING: usize = 200;
const HIT_LOG_RING_MAX: usize = 100_000;
/// Capture expressions per breakpoint, and rows per `hit_log` page.
const MAX_CAPTURES: usize = 4;
const HIT_LOG_PAGE_MAX: usize = 1000;
/// Most events kept in each per-target evidence list on the IR process node
/// (`forced_returns`, `signal_events`): the oldest goes first (#618).
const MAX_PROCESS_EVENTS: usize = 64;

/// Append `event` to a per-target evidence list, dropping the oldest past
/// `MAX_PROCESS_EVENTS`.
fn push_process_event(list: &mut Vec<Value>, event: Value) {
    if list.len() >= MAX_PROCESS_EVENTS {
        list.drain(..=list.len() - MAX_PROCESS_EVENTS);
    }
    list.push(event);
}
/// A logging `continue` hands back to the agent after this many hits or this long.
const MAX_AUTO_HITS: u64 = 100_000;
const MAX_AUTO_TIME: Duration = Duration::from_secs(120);
/// After a `continue` deadline SIGSTOPs the target, how long to wait for that stop. A
/// task in uninterruptible sleep only takes it when the sleep ends.
const TIMEOUT_STOP_GRACE: Duration = Duration::from_secs(2);

/// Tests only: set by a test whose bounded debugger call timed out. The wedged wait loop
/// then fails instead of keeping the one tracer thread busy, so later tests' calls do
/// not queue behind it until the outer timeout (#589).
#[cfg(test)]
pub(crate) static ABANDON_WAIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// An unbounded wait loop's check, between polls: see `ABANDON_WAIT`.
fn wait_abandoned() -> Result<()> {
    #[cfg(test)]
    if ABANDON_WAIT.load(std::sync::atomic::Ordering::SeqCst) {
        bail!("wait abandoned: a test's call timed out");
    }
    Ok(())
}

/// What `auto_resume` decided for one hit.
enum AutoResume {
    Stop,
    /// Resume: a logging id logged the hit.
    Logged,
    /// Resume: every id's condition was false.
    Skipped,
}

/// Which auto-resume cap a logging/conditional `continue` has reached, if any.
fn auto_resume_cap(hits: u64, elapsed: Duration) -> Option<&'static str> {
    if hits >= MAX_AUTO_HITS {
        Some("hits")
    } else if elapsed >= MAX_AUTO_TIME {
        Some("time")
    } else {
        None
    }
}

/// Validate a breakpoint condition when it is planted: grammar and register names only.
/// Loads read as zero instead of touching live memory, because the condition is meant
/// for the hit site: `*(u16)(rdi+16) != 128` on a function entry is valid even when
/// `rdi` is not a pointer where the target is stopped now.
fn check_condition_syntax(cond: &str, regs: &Value) -> Result<()> {
    crate::eval::eval_condition(cond, regs, |_, len| Ok(vec![0u8; len]))
        .map(|_| ())
        .map_err(|e| anyhow!("condition `{cond}`: {e:#}"))
}

/// `capture` of `set_breakpoint`: at most `MAX_CAPTURES` distinct, non-empty
/// expressions, only on logging breakpoints (a stopping one can be read with `evaluate`).
fn check_captures(capture: &[String], log: bool) -> Result<Option<Arc<[String]>>> {
    let exprs: Vec<String> = capture
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    if exprs.is_empty() {
        return Ok(None);
    }
    if !log {
        bail!("capture needs action: \"log\"; at a stopping breakpoint read values with evaluate");
    }
    if exprs.len() > MAX_CAPTURES {
        bail!(
            "at most {MAX_CAPTURES} capture expressions, got {}",
            exprs.len()
        );
    }
    for (i, e) in exprs.iter().enumerate() {
        if exprs[..i].contains(e) {
            bail!("capture `{e}` is listed twice");
        }
    }
    Ok(Some(exprs.into()))
}

/// Turn the last auto-resumed stop into a `log_limit` hand-back. That breakpoint only
/// logged or had a false condition, so the stop must not name it as `breakpoint_id`
/// nor carry its watchpoint bytes: agents read either as "this fired for me". Its id is
/// returned so the caller can report it under `logged.last_resumed_breakpoint_id`.
fn hand_back_at_cap(mut reason: StopReason) -> (StopReason, Option<u64>) {
    reason.kind = "log_limit".into();
    reason.watch = None;
    reason.watches = None;
    reason.also_hit = None;
    let resumed = reason.breakpoint_id.take();
    (reason, resumed)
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

/// x86_64 debug-register hardware breakpoint capacity (DR0..DR3).
pub const HW_BREAKPOINT_SLOTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakpointKind {
    Software,
    Hardware,
    /// Data watchpoint in a DR slot: stops after a write (or read/write) of `len` bytes.
    Watch {
        rw: WatchRw,
        len: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchRw {
    Write,
    ReadWrite,
}

impl BreakpointKind {
    fn name(self) -> &'static str {
        match self {
            BreakpointKind::Software => "software",
            BreakpointKind::Hardware => "hardware",
            BreakpointKind::Watch {
                rw: WatchRw::Write, ..
            } => "watch_write",
            BreakpointKind::Watch {
                rw: WatchRw::ReadWrite,
                ..
            } => "watch_rw",
        }
    }
}

struct Breakpoint {
    id: u64,
    addr: u64,
    /// Original byte for software (int3) breakpoints.
    original: Option<u8>,
    /// DR0..DR3 slot for hardware breakpoints.
    hw_slot: Option<u8>,
    kind: BreakpointKind,
    enabled: bool,
    hit_count: u64,
    /// Watchpoints: bytes at the watched address when last seen (set or last hit).
    last_bytes: Option<Vec<u8>>,
    /// Only stop (or log) when this register/memory condition holds.
    condition: Option<String>,
    /// `action: "log"`: record the hit and resume instead of stopping.
    log: bool,
    /// `capture`: expressions evaluated on the hitting thread at each logged hit.
    captures: Option<Arc<[String]>>,
    /// Set by symbol or file:line: looked up again when the target execs.
    origin: Option<SymbolicOrigin>,
}

/// The symbolic address a breakpoint was set with (#543).
struct SymbolicOrigin {
    /// `symbol`, `symbol+off`, `module!symbol` or `file:line`, as the agent passed it.
    spec: String,
    /// It resolved inside the main executable. Shared libraries are not mapped yet at
    /// the exec stop, so only these can be planted in the new image there.
    in_main: bool,
}

/// `addr` of `set_breakpoint` when it names a symbol or source line rather than a number
/// or a register expression: the form an exec can look up again in the new image.
pub fn symbolic_spec(addr: &Value) -> Option<String> {
    let s = addr.as_str()?.trim();
    let numeric = crate::symbols::parse_number(s).is_some();
    let expression = s.contains('$') || s.contains("*(");
    let jit = s.starts_with("perf-map!");
    (!s.is_empty() && !numeric && !expression && !jit).then(|| s.to_string())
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

/// The syscall a thread at its PTRACE_EVENT_EXIT stop was in, in its own ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitSyscall {
    /// `exit_group`: this thread ends the process.
    Group,
    /// `exit`: this thread ends alone (`pthread_exit`).
    Thread,
    Other,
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

    pub fn attach(&mut self, pid: i32, stop_at_exit: StopAtExit) -> Result<serde_json::Value> {
        self.sweep_dead_targets();
        if self.targets.contains_key(&pid) {
            bail!("pid {pid} already in session; call select_target");
        }
        let child = Pid::from_raw(pid);
        // The kernel refuses PTRACE_ATTACH on a leader that has exited (`pthread_exit`:
        // a zombie until its last thread ends) with EPERM. Its live threads are attached
        // instead, the leader treated as gone, as when it exits mid-session (#593).
        // A leader that exits after the attach but before its attach stop stays traced:
        // it is kept as a dying task, its death reported with the process's (#609).
        let mut leader_traced_exited = false;
        // One an earlier session traced that way and detached from is still traced by
        // this thread: this session takes it over (`reclaim_traced`).
        let found = if leader_exited_with_live_threads(pid) {
            leader_traced_exited = reclaim_traced(pid).is_some();
            None
        } else {
            // A live leader still traced by this thread (let go of by an attach that gave
            // up on it, not detached yet) is taken over the same way, with the software
            // breakpoints its last session planted (#625).
            let mut adopted = None;
            let attached = match ptrace::attach(child) {
                Err(Errno::EPERM) if !leader_exited_with_live_threads(pid) => {
                    adopted = reclaim_traced(pid);
                    adopted.as_ref().map(|_| ()).ok_or(Errno::EPERM)
                }
                other => other,
            };
            let soft_breakpoints = adopted.as_deref().unwrap_or_default();
            match attached {
                Ok(()) => match wait_attach_stop(child, soft_breakpoints) {
                    Ok(AttachWait::Stopped(mut found)) => {
                        if adopted.is_some() {
                            disarm_debug_regs(child);
                            found.not_freshly_attached();
                        }
                        Some(found)
                    }
                    Ok(AttachWait::Died(status)) => {
                        bail!("target exited during attach: {status:?}")
                    }
                    Ok(AttachWait::LeaderExited) => {
                        leader_traced_exited = true;
                        None
                    }
                    Err(e) => return Err(e),
                },
                Err(Errno::EPERM) if leader_exited_with_live_threads(pid) => {
                    leader_traced_exited = reclaim_traced(pid).is_some();
                    None
                }
                Err(e) => return Err(attach_error(pid, e)),
            }
        };
        let options = stop_at_exit.ptrace_options(
            ptrace::Options::PTRACE_O_TRACEEXEC
                | ptrace::Options::PTRACE_O_EXITKILL
                | ptrace::Options::PTRACE_O_TRACESYSGOOD
                | ptrace::Options::PTRACE_O_TRACECLONE
                | ptrace::Options::PTRACE_O_TRACEFORK
                | ptrace::Options::PTRACE_O_TRACEVFORK
                | ptrace::Options::PTRACE_O_TRACEVFORKDONE,
        );
        let mut tasks = match found {
            Some(_) => {
                ptrace::setoptions(child, options).ok();
                Tasks::new(pid)
            }
            None => Tasks::without_leader(pid),
        };
        // What the other threads' attach stops found, reported with the leader's.
        let mut threads_found = AttachStop::default();
        // Per thread, the signals held for its first resume.
        let mut held_by_thread: Vec<(i32, Vec<Signal>)> = Vec::new();
        if let Some(found) = found.as_ref().filter(|f| !f.signals.is_empty()) {
            held_by_thread.push((pid, found.signals.clone()));
        }
        let mut first_refusal = None;
        // Attach the process's other threads too, or they would run untraced and die
        // on the first int3 they meet. A thread one of them cloned on the way, still
        // under an earlier session's ptrace options, starts traced (#614): taken over
        // the same way.
        let mut to_attach: Vec<i32> = read_task_threads(pid)
            .unwrap_or_default()
            .into_iter()
            .filter(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
            .map(|(tid, _)| tid)
            .collect();
        let mut born: Vec<i32> = Vec::new();
        if let Some(found) = &found {
            add_born(&mut to_attach, &mut born, pid, &found.threads_born);
        }
        let mut next = 0;
        while let Some(&tid) = {
            if next == to_attach.len() {
                add_threads_cloned_since(&mut to_attach, pid);
            }
            to_attach.get(next)
        } {
            next += 1;
            let t = Pid::from_raw(tid);
            let adopted = match ptrace::attach(t) {
                Ok(()) => None,
                // Still traced by this thread: let go of by an attach that gave up on
                // it, or left running by a timed-out `continue`, and not detached yet
                // (`detach_when_stopped`), or born traced (above). This session takes it
                // over (#613).
                Err(Errno::EPERM) if is_traced_by_us(tid) => reclaim_traced(tid),
                // Gone, or exiting, meanwhile.
                Err(e) if thread_ends_soon(tid) => {
                    first_refusal.get_or_insert((tid, e));
                    continue;
                }
                // Never a session with a live thread untraced (#613).
                Err(e) => {
                    if let Some(found) = &found {
                        found.apply(&mut tasks, pid);
                    }
                    release_attached(&tasks, leader_traced_exited);
                    let_go_born(&tasks, &born);
                    let what = if found.is_none() {
                        format!("the thread-group leader of {pid} has exited; attaching thread {tid} failed")
                    } else {
                        format!("attach {pid}: thread {tid} cannot be traced")
                    };
                    return Err(
                        attach_error(tid, e).context(format!("{what}; every thread was let go"))
                    );
                }
            };
            match wait_attach_stop(t, adopted.as_deref().unwrap_or_default()) {
                Ok(AttachWait::Stopped(mut thread_found)) => {
                    if adopted.is_some() {
                        disarm_debug_regs(t);
                        thread_found.not_freshly_attached();
                    }
                    let _ = ptrace::setoptions(t, options);
                    tasks.add_stopped(tid);
                    thread_found.apply(&mut tasks, tid);
                    // Born traced on the way and kept in another stop: the SIGSTOP still
                    // queued is its start-up one (#628).
                    if thread_found.sigstop_pending && born.contains(&tid) {
                        if let Some(t) = tasks.get_mut(tid) {
                            t.startup_sigstop_queued = true;
                        }
                    }
                    add_born(&mut to_attach, &mut born, pid, &thread_found.threads_born);
                    if !thread_found.signals.is_empty() {
                        held_by_thread.push((tid, thread_found.signals.clone()));
                    }
                    threads_found.merge(thread_found);
                }
                // A thread that died on the way (an exec of another thread kills it) is
                // left out.
                Ok(AttachWait::Died(_) | AttachWait::LeaderExited) => {}
                // Never a session with a thread left untraced: it would die of the
                // first int3 it meets, and the target with it (#612).
                Err(e) => {
                    if let Some(found) = &found {
                        found.apply(&mut tasks, pid);
                    }
                    release_attached(&tasks, leader_traced_exited);
                    let_go_born(&tasks, &born);
                    // The SIGCONT of `release_attached` discards the SIGSTOP that makes
                    // this thread stop to be detached.
                    keep_stop_queued(tid);
                    return Err(e.context(format!(
                        "attach {pid}: thread {tid} did not take its attach stop; every thread was let go"
                    )));
                }
            }
        }
        let leader_exited = found.is_none();
        match &found {
            Some(found) => found.apply(&mut tasks, pid),
            None => {
                let Some(&first) = tasks.tids().first() else {
                    if leader_traced_exited {
                        detach_when_stopped(&[pid], &[]);
                    }
                    return Err(match first_refusal {
                        Some((tid, e)) => attach_error(tid, e).context(format!(
                            "the thread-group leader of {pid} has exited; attaching thread {tid} failed"
                        )),
                        None => anyhow!(
                            "ptrace attach {pid}: the thread-group leader has exited and no live thread is left to attach"
                        ),
                    });
                };
                tasks.current = first;
                if leader_traced_exited {
                    tasks.add_exited_leader();
                }
            }
        }
        let mut found = found.unwrap_or_default();
        found.merge(threads_found);
        // Read through a live thread: a zombie leader has no `exe` or memory (#570).
        let via = tasks.current;
        tasks.petard_pid = petard_pid_seen_by(via);
        let aslr_disabled = launch_env::read_personality(via).map(launch_env::is_aslr_disabled);
        // Read after the attach stop: an exec passed on the way (#588) already replaced
        // the image, so the binary, symbols and maps are the new one's.
        let exe = fs::read_link(format!("/proc/{via}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("pid:{pid}"));
        self.symbols.forget_process(pid);
        self.proc_events.remove(&pid);
        self.targets.insert(
            pid,
            TargetSlot {
                pid: child,
                binary: Some(exe.clone()),
                args: Vec::new(),
                breakpoints: HashMap::new(),
                hw_slots: [None; HW_BREAKPOINT_SLOTS],
                next_bp_id: 1,
                pending_rearm: None,
                vforking: Vec::new(),
                tasks,
                timeout_stop_unanswered: false,
                output: None,
                env_defaults: BTreeMap::new(),
                stop_at_exit,
                final_state: None,
                process_exit_claimed: false,
                aslr_disabled,
                forced_returns: Vec::new(),
                signal_events: Vec::new(),
                signal_policy: SignalPolicy::default(),
            },
        );
        self.active_pid = Some(pid);
        self.mem_launched(pid, "attach");
        self.start_hit_log(pid, "attach");
        let process_id = self.sync_ir_process("stopped");
        if let Ok(maps) = self.maps() {
            self.sync_ir_maps(&maps, &process_id);
        }
        let _ = self.refresh_threads_ir(&process_id);
        let mut out = serde_json::json!({
            "ok": true,
            "pid": pid,
            "active_pid": pid,
            "binary": exe,
            "stop_at_exit": stop_at_exit.name(),
            "aslr_disabled": aslr_disabled,
        });
        if leader_exited {
            out["leader_exited"] = true.into();
            out["current_tid"] = via.into();
        }
        if found.exec {
            out["exec_during_attach"] = true.into();
        }
        if !found.signals.is_empty() {
            let names: Vec<&str> = found.signals.iter().map(|s| s.as_str()).collect();
            out["signals_on_resume"] = names.into();
            out["signals_on_resume_by_thread"] = held_by_thread
                .iter()
                .map(|(tid, signals)| {
                    let names: Vec<&str> = signals.iter().map(|s| s.as_str()).collect();
                    serde_json::json!({ "tid": tid, "signals": names })
                })
                .collect();
        }
        Ok(out)
    }

    /// The target's `AT_RANDOM` bytes as hex, read at the exec stop.
    fn auxv_random(&self, pid: Pid) -> Option<String> {
        let addr = launch_env::auxv_random_addr(pid.as_raw())?;
        let mut bytes = [0u8; 16];
        read_proc_mem(pid, addr, &mut bytes).ok()?;
        Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Detach from the active target (restores soft-BP bytes).
    pub fn detach(&mut self) -> Result<serde_json::Value> {
        let mut still_running = Vec::new();
        if let Some(pid) = self.active_pid {
            // A running thread cannot be detached: give a timed-out `continue`'s SIGSTOP a
            // bounded chance to land first.
            if self.timeout_stop_outstanding() {
                let _ = self.cont_inner(Some(Instant::now() + TIMEOUT_STOP_GRACE));
                if !self.targets.contains_key(&pid) {
                    return Ok(serde_json::json!({ "ok": true, "active_pid": self.active_pid }));
                }
                if let Some(slot) = self.targets.get_mut(&pid) {
                    still_running = slot.tasks.stoppable();
                    slot.timeout_stop_unanswered = false;
                }
            }
            // Threads holding an int3 hit sit one byte into the restored instruction.
            let soft_breakpoints: Vec<u64> = self
                .targets
                .get(&pid)
                .map(|s| {
                    s.breakpoints
                        .values()
                        .filter(|b| b.original.is_some())
                        .map(|b| b.addr)
                        .collect()
                })
                .unwrap_or_default();
            for &addr in &soft_breakpoints {
                self.rewind_held_traps(addr);
            }
            if let Some(slot) = self.targets.get(&pid) {
                restore_slot_originals(slot);
                // A signal held for a thread's next resume (one it stopped for, or one
                // taken before its attach SIGSTOP, #588), or that of a signal stop it is
                // in but has not reported (#613), goes with the detach, as it would
                // have with that resume: a detach must not lose the target's signals.
                // The signal policy applies as on a resume: `pass: false` drops one, and
                // a SIGTRAP the program sent is delivered (#489).
                let policy = &slot.signal_policy;
                let petard_pid = slot.tasks.petard_pid;
                let keeps_a_users_stop = slot.tasks.tids().iter().any(|tid| {
                    !still_running.contains(tid)
                        && slot.tasks.get(*tid).is_some_and(|t| {
                            t.signal_on_release(policy, petard_pid) == Some(Signal::SIGSTOP)
                        })
                });
                // A thread that stopped for something else before our SIGSTOP still
                // has it pending and would group-stop the target once detached.
                // Generating SIGCONT discards pending stop signals. Not when a thread is
                // let go with someone else's SIGSTOP: a SIGCONT generated after that
                // stop signal was dequeued cancels it too (#614), and the stop it makes
                // holds every thread until the user's SIGCONT, which discards ours.
                if !keeps_a_users_stop
                    && slot
                        .tasks
                        .tids()
                        .iter()
                        .any(|t| slot.tasks.get(*t).is_some_and(|t| t.sigstop_pending))
                {
                    let _ = signals::kill(Pid::from_raw(pid), Signal::SIGCONT);
                }
                let held = |tid: i32| {
                    let t = slot.tasks.get(tid)?;
                    let sig = t.signal_on_release(policy, petard_pid)?;
                    let si = [t.held_siginfo, t.siginfo]
                        .into_iter()
                        .flatten()
                        .find(|si| si.signo() == sig.as_i32());
                    restore_siginfo(tid, sig, si);
                    Some(sig)
                };
                for tid in slot.tasks.tids() {
                    if tid != pid && !still_running.contains(&tid) {
                        let _ = signals::detach(Pid::from_raw(tid), held(tid));
                    }
                }
                if !still_running.contains(&pid) {
                    let detached = signals::detach(Pid::from_raw(pid), held(pid));
                    // A traced leader that has exited (#570, #609) cannot be detached:
                    // the tracer reaps it once the last thread ends, which hands its
                    // exit to its parent.
                    if detached == Err(Errno::ESRCH)
                        && slot.tasks.leader_traced()
                        && matches!(task_state(pid), Some('Z' | 'X'))
                    {
                        detach_when_stopped(&[pid], &soft_breakpoints);
                    }
                }
            } else if !still_running.contains(&pid) {
                let _ = signals::detach(Pid::from_raw(pid), None);
            }
            // A thread still running may hit an int3 before its byte is restored.
            detach_when_stopped(&still_running, &soft_breakpoints);
            self.forget_pid(pid, "detached");
        }
        let mut out = serde_json::json!({ "ok": true, "active_pid": self.active_pid });
        if !still_running.is_empty() {
            out["detach_pending_tids"] = serde_json::json!(still_running);
        }
        Ok(out)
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

    pub fn stop(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        // The SIGSTOP of a timed-out `continue` is still on its way: wait (bounded) for
        // that one instead of sending another.
        if self.timeout_stop_outstanding() {
            let out = self.cont(Some(TIMEOUT_STOP_GRACE))?;
            return Ok(serde_json::json!({ "ok": true, "stop_reason": out["stop_reason"] }));
        }
        // Between tool calls the target is always all-stopped: a SIGSTOP would stay queued
        // and a wait for it would block forever.
        if self.active_slot()?.tasks.all_stopped() {
            let mut out = serde_json::json!({ "ok": true, "already_stopped": true });
            self.add_pending_proc_events(&mut out, pid.as_raw());
            return Ok(out);
        }
        match signals::kill(pid, Signal::SIGSTOP) {
            Ok(()) => {}
            Err(Errno::ESRCH) => {
                self.forget_pid(pid.as_raw(), "gone");
                return Ok(serde_json::json!({ "ok": true, "reset": true, "reason": "ESRCH" }));
            }
            Err(e) => return Err(anyhow!("SIGSTOP: {e}")),
        }
        match wait_for_stop(pid) {
            Ok(status) => {
                if matches!(
                    status,
                    WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)
                ) {
                    self.note_process_gone(pid, &status);
                    return Ok(
                        serde_json::json!({ "ok": true, "reset": true, "status": format!("{status:?}") }),
                    );
                }
                self.sync_ir_process("stopped");
                self.mem_stopped(pid.as_raw(), "signal");
                let mut out = serde_json::json!({ "ok": true });
                self.add_pending_proc_events(&mut out, pid.as_raw());
                Ok(out)
            }
            Err(e) => {
                if is_esrch_anyhow(&e) || !process_alive(pid) {
                    self.forget_pid(pid.as_raw(), "gone");
                    Ok(serde_json::json!({ "ok": true, "reset": true, "reason": format!("{e:#}") }))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// `continue`. With `timeout`, the target is stopped (all-stop) and handed back as
    /// `kind: "timeout"` when it has not stopped by itself in time.
    pub fn cont(&mut self, timeout: Option<Duration>) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?.as_raw();
        self.memory.resumed(pid);
        let out = self.cont_auto(pid, timeout);
        self.mem_settle(pid, &out);
        out
    }

    /// `continue`, resuming by itself past false conditions and logging breakpoints.
    fn cont_auto(&mut self, pid: i32, timeout: Option<Duration>) -> Result<serde_json::Value> {
        let started = Instant::now();
        let deadline = timeout.map(|t| started + t);
        // `logged`: hit_log rows written, those of the hit that stops included (#579).
        // `resumed`: hits resumed past (the cap counts these); `skipped`: the ones of
        // them where no id's condition held.
        let (mut logged, mut skipped, mut resumed) = (0u64, 0u64, 0u64);
        let mut capped: Option<(&'static str, Option<u64>)> = None;
        let mut reason = loop {
            let mut reason = self.cont_inner(deadline)?;
            match self.auto_resume(&mut reason, &mut logged)? {
                AutoResume::Stop => break reason,
                AutoResume::Logged => resumed += 1,
                AutoResume::Skipped => {
                    resumed += 1;
                    skipped += 1;
                }
            }
            // A thread that did not take its SIGSTOP in time (#628) must be collected
            // before anything resumes: hand back rather than wait on it.
            let unstopped = self
                .active_slot()
                .is_ok_and(|s| !s.tasks.all_stopped() && !s.timeout_stop_unanswered);
            let cap = if unstopped {
                Some("unstopped_threads")
            } else {
                auto_resume_cap(resumed, started.elapsed())
            };
            if let Some(cap) = cap {
                let (r, resumed_bp) = hand_back_at_cap(reason);
                capped = Some((cap, resumed_bp));
                break r;
            }
            if !self.targets.contains_key(&pid) {
                break reason;
            }
        };
        if logged + skipped > 0 {
            let mut info = serde_json::json!({
                "logged_hits": logged,
                "condition_false_hits": skipped,
                "seconds": started.elapsed().as_secs_f32(),
                "details": "hit_summary",
            });
            if let Some((cap, resumed_bp)) = capped {
                info["cap"] = serde_json::json!(cap);
                info["last_resumed_breakpoint_id"] = serde_json::json!(resumed_bp);
            } else if reason.kind == "timeout" {
                info["cap"] = serde_json::json!("timeout");
            }
            reason.logged = Some(info);
        }
        // Any other stop can leave threads that did not take their SIGSTOP within the
        // grace too (#628): listed as a timeout lists them, with the thread summary.
        if reason.kind != "timeout" && reason.unstopped_tids.is_none() {
            let unstopped = match self.targets.get(&pid) {
                Some(slot) if !slot.timeout_stop_unanswered => slot.tasks.stoppable(),
                _ => Vec::new(),
            };
            if !unstopped.is_empty() {
                reason.unstopped_tids = Some(unstopped);
                if reason.thread_summary.is_none() {
                    reason.thread_summary = self.thread_summary();
                }
            }
        }
        if reason.kind == "timeout" {
            reason.timeout_ms = timeout.map(|t| t.as_millis() as u64);
            reason.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            if reason.stopped.is_none() {
                reason.thread_summary = self.thread_summary();
            }
        }
        let reason = self.annotate_stop(reason, pid);
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    /// `kind: "timeout"` for a target stopped at `tid`. Threads that did not take their
    /// SIGSTOP in time are listed in `unstopped_tids`; the next `continue` or `stop`
    /// collects them.
    fn timeout_reason(&mut self, tid: i32) -> StopReason {
        let (threads, unstopped) = match self.active_slot_mut() {
            Ok(slot) => {
                slot.tasks.current = tid;
                (slot.tasks.len(), slot.tasks.stoppable())
            }
            Err(_) => (1, Vec::new()),
        };
        self.sync_ir_process("stopped");
        StopReason {
            kind: "timeout".into(),
            signal: Some("SIGSTOP".into()),
            tid: Some(tid),
            threads: (threads > 1).then_some(threads),
            unstopped_tids: (!unstopped.is_empty()).then_some(unstopped),
            ..Default::default()
        }
    }

    /// A timed-out `continue` left threads that had not taken their SIGSTOP: wait for
    /// them (until `deadline`) and report the target as a timeout stop again, without
    /// resuming anything.
    fn finish_timeout_all_stop(&mut self, deadline: Option<Instant>) -> Result<StopReason> {
        let tid = self.active_slot()?.tasks.current;
        if let Some(gone) = self.stop_other_tasks(tid, deadline)? {
            return Ok(self.process_gone_reason(gone));
        }
        Ok(self.timeout_reason(tid))
    }

    /// True when a timed-out `continue` left the target (or some of its threads) running
    /// with a SIGSTOP still on its way.
    fn timeout_stop_outstanding(&self) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.timeout_stop_unanswered || !s.tasks.all_stopped())
    }

    /// `[{tid, state, pc_location}]` of every thread of the active target.
    fn thread_summary(&mut self) -> Option<Value> {
        let listed = self.list_threads().ok()?;
        let summary = listed["threads"]
            .as_array()?
            .iter()
            .map(|t| {
                serde_json::json!({
                    "tid": t["tid"],
                    "state": t["state"],
                    "pc_location": t["pc_location"],
                })
            })
            .collect();
        Some(Value::Array(summary))
    }

    /// Report a stop held while the last one was taken, without resuming anything.
    fn report_held_stop(&mut self) -> Option<Result<StopReason>> {
        let (tid, status) = self.active_slot_mut().ok()?.tasks.take_held()?;
        let seen = self
            .active_slot()
            .ok()?
            .tasks
            .get(tid)
            .map_or(0, |t| t.held_t_ns);
        self.last_stop_at = (seen, true);
        Some(self.report_task_stop(tid, status))
    }

    /// Resume every thread and wait for the next stop. At `deadline` the target is sent
    /// one SIGSTOP through the interrupt gate (stale-SIGSTOP accounting included) and
    /// that stop is reported as `kind: "timeout"`.
    fn cont_inner(&mut self, deadline: Option<Instant>) -> Result<StopReason> {
        let still_running = std::mem::take(&mut self.active_slot_mut()?.timeout_stop_unanswered);
        if !still_running {
            // A kill since the last stop (#582): its exit stops and deaths come first.
            if let Some(reason) = self.settle_reports()? {
                return Ok(reason);
            }
            // Threads a timed-out `continue` left running are collected first; not when
            // the stop being resumed from is an exit stop, which ends them anyway (#541).
            let slot = self.active_slot()?;
            let at_exit_stop = slot
                .tasks
                .get(slot.tasks.current)
                .is_some_and(|t| t.exiting);
            if !slot.tasks.all_stopped() && !at_exit_stop {
                return self.finish_timeout_all_stop(deadline);
            }
        }
        let pid = if still_running {
            self.require_live_pid()?
        } else {
            // Classic soft-BP: step off the restored site before re-planting int3. Once
            // every thread is killed (#540) or a thread made the process's exit stop,
            // none runs target code again and the dying ones take no ptrace writes: no
            // step-off, no re-plant.
            if self.group_ending() {
                self.active_slot_mut()?.pending_rearm = None;
            } else if let Some(reason) = self.step_past_pending_rearm()? {
                return Ok(reason);
            }
            let pid = self.require_live_pid()?;
            if !self.group_ending() {
                self.apply_all_breakpoints()
                    .map_err(|e| self.escalate_gone(e))?;
            }
            // A second thread stopped while the first stop was being reported: report it
            // now without resuming anything.
            if let Some(reason) = self.report_held_stop() {
                return reason;
            }
            self.gate.enter(pid.as_raw());
            if let Err(e) = self.resume_all_tasks() {
                self.gate.leave(pid.as_raw());
                return Err(self.escalate_gone(e));
            }
            pid
        };
        let mut timeout_sigstop_sent = still_running;
        let mut deadline = deadline;
        let reason = loop {
            let (tid, status) = match self.wait_any_task(deadline) {
                Ok(Some(x)) => x,
                Ok(None) if !timeout_sigstop_sent => {
                    timeout_sigstop_sent = true;
                    if let Err(e) = self.gate.interrupt() {
                        self.gate.leave(pid.as_raw());
                        return Err(e);
                    }
                    deadline = Some(Instant::now() + TIMEOUT_STOP_GRACE);
                    continue;
                }
                Ok(None) => {
                    // The gate stays armed: the stop is collected by the next call.
                    self.active_slot_mut()?.timeout_stop_unanswered = true;
                    break StopReason {
                        kind: "timeout".into(),
                        stopped: Some(false),
                        ..Default::default()
                    };
                }
                Err(e) => {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
            };
            let stop = match self.absorb_task_event(tid, status) {
                Ok(Some(stop)) => stop,
                Ok(None) => continue,
                Err(e) => {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
            };
            self.gate.leave(pid.as_raw());
            let (tid, status, interrupted) = match stop {
                TaskStop::Gone(status) => break self.process_gone_reason(status),
                TaskStop::Interrupted(tid) => (tid, None, true),
                TaskStop::Exiting(tid) => (tid, None, false),
                TaskStop::Stopped(tid, status) => (tid, Some(status), false),
            };
            let timed_out = interrupted && timeout_sigstop_sent;
            // A thread in uninterruptible sleep (a vfork parent whose child neither execs
            // nor exits) takes no SIGSTOP until the sleep ends, so the all-stop is bounded
            // for every stop, not only a timeout's (#628): the stop is reported with that
            // thread in `unstopped_tids`, its SIGSTOP still on its way.
            let all_stop_deadline = Some(Instant::now() + TIMEOUT_STOP_GRACE);
            if let Some(gone) = self.stop_other_tasks(tid, all_stop_deadline)? {
                break self.process_gone_reason(gone);
            }
            // Only SIGKILL wakes a thread out of a ptrace stop: one that left the stop
            // being taken was killed in it, with the group (#589). The other threads'
            // deaths then need not have been reaped yet (a zombie leader no longer holds
            // `stop_other_tasks` back): take its exit stop or death, and theirs, first.
            if status.is_some() && task_state(tid) != Some('t') {
                if let Some(reason) = self.settle_reports()? {
                    break reason;
                }
            }
            // A thread's fatal signal or `exit_group` killed the group while this stop
            // was being taken (#540): it is a stop the thread was killed in (or never
            // left, reaped), not one to report. Report a held exit stop, or the end.
            let killed = self.active_slot()?.tasks.group_killed;
            if let (Some(kill), Some(WaitStatus::Stopped(..))) = (killed, status) {
                if let Some(reason) = self.report_held_stop() {
                    break reason?;
                }
                break self.reap_dying_group(pid, kill);
            }
            // The thread that stopped died meanwhile, killed in its stop by another
            // thread's `execve` (#575): its stop went with it. Report one held meanwhile,
            // or resume and wait on.
            if !self.active_slot()?.tasks.contains(tid) {
                if let Some(reason) = self.report_held_stop() {
                    break reason?;
                }
                self.gate.enter(pid.as_raw());
                if let Err(e) = self.resume_all_tasks() {
                    self.gate.leave(pid.as_raw());
                    return Err(self.escalate_gone(e));
                }
                continue;
            }
            if timed_out {
                break self.timeout_reason(tid);
            }
            if interrupted {
                if let Ok(slot) = self.active_slot_mut() {
                    slot.tasks.current = tid;
                }
                self.sync_ir_process("stopped");
                break StopReason {
                    kind: "interrupted".into(),
                    signal: Some("SIGSTOP".into()),
                    tid: Some(tid),
                    ..Default::default()
                };
            }
            break match status {
                Some(status) => self.report_task_stop(tid, status)?,
                None => self.report_exiting(tid)?,
            };
        };
        Ok(reason)
    }

    pub fn step(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?.as_raw();
        self.memory.resumed(pid);
        let out = self.step_inner();
        self.mem_settle(pid, &out);
        out
    }

    fn step_inner(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        // A kill since the last stop (#582): its exit stops and deaths come first.
        if let Some(reason) = self.settle_reports()? {
            let reason = self.annotate_stop(reason, pid.as_raw());
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        if self.group_ending() {
            self.active_slot_mut()?.pending_rearm = None;
            if let Some(reason) = self.report_held_stop() {
                let reason = self.annotate_stop(reason?, pid.as_raw());
                return Ok(serde_json::json!({ "stop_reason": reason }));
            }
        }
        let tid = self.active_slot()?.tasks.current;
        let pending = self.active_slot().map(|s| s.pending_rearm).unwrap_or(None);
        let mut stepped_off = None;
        if pending.is_some_and(|(_, t)| t == tid) {
            stepped_off = Some(self.step_past_pending_rearm()?);
        }
        // A system call instruction stepped off only to its syscall-entry stop (a signal
        // came first, #631): the step goes on through the call below, as a step over a
        // `syscall` does.
        let entered_call = matches!(stepped_off, Some(None))
            && self.active_slot().is_ok_and(|s| s.tasks.current == tid)
            && at_syscall_entry_stop(tid);
        if let Some(stepped_off) = stepped_off.filter(|_| !entered_call) {
            let mut reason = match stepped_off {
                Some(reason) => reason,
                // On the current thread: the leader once a worker exec'd during the step.
                None => StopReason {
                    kind: "step".into(),
                    signal: Some("SIGTRAP".into()),
                    tid: Some(self.active_slot().map_or(tid, |s| s.tasks.current)),
                    ..Default::default()
                },
            };
            // The step-off can land on the next armed site (`tick` and `tick+1`).
            if self.active_pid.is_some() {
                self.take_step_landing(&mut reason)?;
                self.settle_step_landing(&mut reason)?;
            }
            mark_plain_step(&mut reason);
            if self.active_pid.is_some() {
                self.sync_ir_process("stopped");
            }
            let reason = self.annotate_stop(reason, pid.as_raw());
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        // At the process's exit stop, or the leader's own: stepping would wait forever,
        // because the leader's end is only reported once every other (stopped) thread
        // is reaped. The same goes for a thread already past its exit stop, and for any
        // thread once the process is ending. Finish the exit as `continue` does instead.
        let exiting = self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.exiting && (t.group_exit || tid == pid.as_raw()) || t.dying());
        if exiting || self.group_ending() {
            let reason = self.cont_inner(None)?;
            let reason = self.annotate_stop(reason, pid.as_raw());
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        // Another thread sits on a restored breakpoint site: re-plant it first. A fault
        // there is reported in place of this step.
        if let Some(reason) = self.step_past_pending_rearm()? {
            let reason = self.annotate_stop(reason, pid.as_raw());
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        // The selected thread already stopped while another stop was being reported:
        // report that stop instead of stepping from it, as `continue` does.
        let held = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| t.held.take());
        if let Some(status) = held {
            let reason = self.report_task_stop(tid, status)?;
            let reason = self.annotate_stop(reason, pid.as_raw());
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        self.apply_breakpoints_except_rip(Pid::from_raw(tid))
            .map_err(|e| self.escalate_gone(e))?;
        let end = self.single_step_task(tid)?;
        let reason = match self.step_end_reason(pid, end)? {
            Some(mut reason) => {
                self.take_step_landing(&mut reason)?;
                self.settle_step_landing(&mut reason)?;
                mark_plain_step(&mut reason);
                reason
            }
            None => {
                // The stepped thread ended alone (pthread_exit); the others stay stopped.
                self.note_lone_exit(tid);
                StopReason {
                    kind: "thread_exited".into(),
                    tid: Some(tid),
                    ..Default::default()
                }
            }
        };
        let reason = self.annotate_stop(reason, pid.as_raw());
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    /// A step (or a step-off) of thread `reason.tid` stopped it with RIP on an armed
    /// software breakpoint site, before the instruction under the int3 ran (#596): the
    /// `call` into a function, a signal handler's entry, the instruction after a
    /// `syscall`, the next site after a step-off. That is a hit of the site, as in gdb
    /// and lldb: every software id there counts once, the original byte goes back and
    /// the step-off is left pending, so the next `step` or `continue` runs that
    /// instruction once and re-plants int3 without counting the hit again.
    ///
    /// An enabled hardware execute breakpoint there counts that hit too (#578), and the
    /// thread's RF flag is set, as the CPU leaves it after that breakpoint's own trap:
    /// the instruction then runs without tripping it again, even when the step-off is
    /// dropped (the software ids removed meanwhile).
    ///
    /// A plain step (`step`, or `signal` SIGTRAP of any si_code) becomes the hit's stop,
    /// evaluated by `settle_step_landing`. A data watchpoint the same step met stays the
    /// stop reported: the site's ids that would stop join its `also_hit`.
    fn take_step_landing(&mut self, reason: &mut StopReason) -> Result<()> {
        let watch = match reason.kind.as_str() {
            "step" | "signal" => false,
            "watchpoint" => true,
            _ => return Ok(()),
        };
        let Some(tid) = reason.tid else {
            return Ok(());
        };
        if reason.landed || reason.signal.as_deref() != Some("SIGTRAP") {
            return Ok(());
        }
        // The watch trap named the hardware execute breakpoint there and took the hit
        // already, the int3 site's too (#607). A single-step trap names only the watch
        // on the CPUs tested, leaving that breakpoint to fire on the next resume.
        if let Some((&hw, sw)) = reason.exec_hits.split_first() {
            let hit = StopReason {
                kind: "hardware_breakpoint".into(),
                signal: reason.signal.clone(),
                breakpoint_id: Some(hw),
                also_hit: (!sw.is_empty()).then(|| sw.to_vec()),
                tid: Some(tid),
                landed: true,
                ..Default::default()
            };
            return self.join_landing_to_watch(reason, hit);
        }
        if !self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.stopped && !t.exiting)
        {
            return Ok(());
        }
        let tp = Pid::from_raw(tid);
        let Ok(mut regs) = get_user_regs(tp) else {
            return Ok(());
        };
        let Some(rip) = regs.get("rip").and_then(Value::as_u64) else {
            return Ok(());
        };
        let Some(ids) = self.merge_software_site(tp, rip)? else {
            return Ok(());
        };
        let hw = self.active_slot_mut().ok().and_then(|slot| {
            let id = slot.hw_exec_ids_at(rip).into_iter().next()?;
            slot.breakpoints.get_mut(&id)?.hit_count += 1;
            Some(id)
        });
        if hw.is_some() {
            if let Some(flags) = regs.get("eflags").and_then(Value::as_u64) {
                regs["eflags"] = serde_json::json!(flags | EFLAGS_RF);
                if let Err(e) = set_user_regs(tp, &regs) {
                    tracing::warn!(tid, rip, "landing: could not set RF: {e:#}");
                }
            }
        }
        self.sync_ir_breakpoints();
        let (kind, first, also_hit) = match hw {
            Some(hw) => ("hardware_breakpoint", hw, Some(ids)),
            None => ("breakpoint", ids[0], None),
        };
        if !watch {
            reason.kind = kind.into();
            reason.breakpoint_id = Some(first);
            reason.also_hit = also_hit;
            reason.siginfo = None;
            reason.landed = true;
            return Ok(());
        }
        let hit = StopReason {
            kind: kind.into(),
            signal: reason.signal.clone(),
            breakpoint_id: Some(first),
            also_hit,
            tid: Some(tid),
            landed: true,
            ..Default::default()
        };
        self.join_landing_to_watch(reason, hit)
    }

    /// A step's watchpoint stop `reason` also took landing hit `hit` (#596, #607):
    /// evaluate its ids; the stopping ones join the watch stop's `also_hit`.
    fn join_landing_to_watch(
        &mut self,
        reason: &mut StopReason,
        mut hit: StopReason,
    ) -> Result<()> {
        self.settle_step_landing(&mut hit)?;
        if let Some(id) = hit.breakpoint_id {
            let mut stops = vec![id];
            stops.extend(hit.also_hit.into_iter().flatten());
            stops.extend(reason.also_hit.take().into_iter().flatten());
            stops.sort_unstable();
            stops.dedup();
            reason.also_hit = Some(stops);
        }
        if hit.logged.is_some() {
            reason.logged = hit.logged;
        }
        Ok(())
    }

    /// A step that landed on an armed software breakpoint site (#596) took that hit
    /// (`take_step_landing`, or a hardware stop there that merged it); evaluate its ids
    /// as `continue` does. A stopping id is the
    /// reported breakpoint (`also_hit`: the others); when none would stop (false
    /// conditions, log actions) the step is reported as a plain step, its log rows
    /// written. Either way the hit is counted once and the step-off stays pending.
    fn settle_step_landing(&mut self, reason: &mut StopReason) -> Result<()> {
        if !std::mem::take(&mut reason.landed) {
            return Ok(());
        }
        let mut rows = 0u64;
        let verdict = self.auto_resume(reason, &mut rows)?;
        let skipped = matches!(verdict, AutoResume::Skipped);
        if !matches!(verdict, AutoResume::Stop) {
            reason.kind = "signal".into();
            reason.breakpoint_id = None;
            reason.also_hit = None;
            let tid = self.active_slot()?.tasks.current;
            reason.siginfo = self
                .active_slot()?
                .tasks
                .get(tid)
                .and_then(|t| t.siginfo)
                .map(|si| si.to_json());
        }
        if rows > 0 || skipped {
            reason.logged = Some(serde_json::json!({
                "logged_hits": rows,
                "condition_false_hits": u64::from(skipped),
                "details": "hit_summary",
            }));
        }
        Ok(())
    }

    /// Thread `tid` ended by itself during a step. A worker leaves the table; the leader
    /// stays, dying, as a zombie whose end is reaped with the process's.
    fn note_lone_exit(&mut self, tid: i32) {
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        if tid != slot.pid.as_raw() {
            slot.tasks.remove(tid);
        } else if let Some(t) = slot.tasks.get_mut(tid) {
            t.exit_seen = true;
            t.stopped = false;
        }
    }

    /// The stop to report for how a step ended: the process's end (the leader's, or a
    /// worker's death that took the group with it, #541), a held exit stop that ends the
    /// process (#582), or the stepped thread's stop. `None`: the stepped thread ended on
    /// its own and the rest of the process lives on (`note_lone_exit`).
    fn step_end_reason(&mut self, pid: Pid, end: StepEnd) -> Result<Option<StopReason>> {
        let (tid, status) = match end {
            StepEnd::Gone(status) => return Ok(Some(self.process_gone_reason(status))),
            StepEnd::HeldExit => {
                return self
                    .report_held_process_exit(WaitStatus::StillAlive)
                    .map(Some)
                    .ok_or_else(|| anyhow!("internal: the held exit stop could not be reported"));
            }
            StepEnd::Exec(_) => bail!("internal: exec not absorbed by the step"),
            StepEnd::LeaderExited => return Ok(None),
            StepEnd::Stopped(tid, status) => (tid, status),
        };
        Ok(match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if self.group_dying_after(tid, status) {
                    Some(self.reap_dying_group(pid, status))
                } else {
                    None
                }
            }
            other => Some(self.report_task_stop(tid, other)?),
        })
    }

    /// `continue` / `step` / `detach` with `signal`: before the resume, drop the current
    /// thread's pending signal or replace it with `SI_USER` `new` from Petard's pid, or
    /// (`"deliver"`) deliver one the signal policy withholds (`pass: false`): an explicit
    /// action wins over the policy. Applies to any signal stop except a SIGTRAP of the
    /// debugger's own (a SIGTRAP the program sent is pending like any signal, #489), and
    /// to a SIGSTOP stop someone else sent, which `detach` keeps (#614): suppressed, the
    /// process is not left stopped. A dropped or replaced fatal signal is recorded on the
    /// IR process node. Returns what was done, for `undo_signal_action` should the
    /// resume fail.
    pub fn apply_signal_action(&mut self, action: SignalAction) -> Result<Option<AppliedSignal>> {
        let replacement = match action {
            SignalAction::Policy => return Ok(None),
            SignalAction::Deliver => None,
            SignalAction::Suppress => None,
            SignalAction::Replace(new) => Some(new),
        };
        self.require_live_pid()?;
        let tid = self.active_slot()?.tasks.current;
        let task = self
            .active_slot()?
            .tasks
            .get(tid)
            .ok_or_else(|| anyhow!("unknown thread {tid}"))?;
        let withheld = task.deliver.is_none() && task.withheld.is_some();
        if action == SignalAction::Deliver && !withheld {
            // Delivered anyway, as without `signal`.
            return Ok(None);
        }
        let foreign_stop = task
            .foreign_stop(self.active_slot()?.tasks.petard_pid)
            .then_some(task.siginfo)
            .flatten();
        let Some(pending) = task
            .deliver
            .or(task.withheld)
            .or(foreign_stop.map(|_| Signal::SIGSTOP))
        else {
            bail!(
                "thread {tid} has no pending signal: `signal` applies to the signal stop \
                 just reported on the current thread (not a SIGTRAP of the debugger's own, \
                 which is never delivered)"
            );
        };
        let si = task.siginfo.filter(|si| si.signo() == pending.as_i32());
        let (fault_pc, resumes) = (task.signal_pc, task.resumes);
        if action == SignalAction::Deliver {
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                t.withheld = None;
                t.deliver = Some(pending);
            }
            let event = serde_json::json!({
                "kind": "signal_delivered",
                "tid": tid,
                "signo": pending.as_i32(),
                "signal": pending.as_str(),
                "code": si.map(|si| si.code()),
                "code_name": si.and_then(|si| siginfo::code_name(si.signo(), si.code())),
                "policy_pass": false,
            });
            return Ok(Some(AppliedSignal {
                pid: self.require_live_pid()?.as_raw(),
                tid,
                pending,
                withheld,
                original: None,
                foreign_stop: None,
                resumes,
                recorded: false,
                event,
            }));
        }
        let tp = Pid::from_raw(tid);
        if let Some(new) = replacement {
            // SAFETY: getuid cannot fail.
            let uid = unsafe { libc::getuid() };
            let info = SigInfo::sent_by(new.as_i32(), std::process::id() as i32, uid);
            // The restart signal must match si_signo (ptrace(2)). Outside a
            // signal-delivery-stop this fails, and the kernel builds the same SI_USER
            // siginfo from the tracer itself.
            if let Err(e) = ptrace::setsiginfo(tp, &info.raw()) {
                tracing::debug!(tid, %e, "PTRACE_SETSIGINFO for a replacement signal");
            }
        }
        if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
            t.deliver = replacement;
            t.withheld = None;
            if foreign_stop.is_some() {
                // No longer the stop `detach` keeps.
                t.siginfo = None;
            }
        }
        let pc = get_user_regs(tp)
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let mut event = serde_json::json!({
            "kind": if replacement.is_some() { "signal_replaced" } else { "signal_suppressed" },
            "tid": tid,
            "signo": pending.as_i32(),
            "signal": pending.as_str(),
            "code": si.map(|si| si.code()),
            "code_name": si.and_then(|si| siginfo::code_name(si.signo(), si.code())),
            "addr": si.and_then(|si| si.addr()),
            "fault_pc": fault_pc,
            "pc": pc,
        });
        if let Some(new) = replacement {
            event["replacement"] = serde_json::json!(new.as_str());
        }
        // Recorded before the resume: a target that exits on it loses its slot.
        let recorded = siginfo::is_fatal_fault(pending.as_i32());
        if recorded {
            push_process_event(&mut self.active_slot_mut()?.signal_events, event.clone());
            self.sync_ir_process("stopped");
        }
        Ok(Some(AppliedSignal {
            pid: self.require_live_pid()?.as_raw(),
            tid,
            pending,
            withheld,
            original: si.filter(|_| replacement.is_some()),
            foreign_stop,
            resumes,
            recorded,
            event,
        }))
    }

    /// After the resume `applied` prepared returned an error: if it failed before that
    /// thread was resumed, its signal is pending again (with its original siginfo) and
    /// the IR event is withdrawn, as if `signal` had not been passed.
    pub fn undo_signal_action(&mut self, applied: AppliedSignal) {
        let Some(slot) = self.targets.get_mut(&applied.pid) else {
            return;
        };
        let Some(task) = slot
            .tasks
            .get_mut(applied.tid)
            .filter(|t| t.resumes == applied.resumes && t.stopped)
        else {
            return;
        };
        if applied.foreign_stop.is_some() {
            task.deliver = None;
            task.withheld = None;
            task.siginfo = applied.foreign_stop;
        } else if applied.withheld {
            task.deliver = None;
            task.withheld = Some(applied.pending);
        } else {
            task.deliver = Some(applied.pending);
        }
        if let Some(original) = applied.original {
            let _ = ptrace::setsiginfo(Pid::from_raw(applied.tid), &original.raw());
        }
        if applied.recorded {
            slot.signal_events.pop();
            self.ir_set_process(applied.pid, "stopped", "sync_process");
        }
    }

    /// `signal_policy` (#489): read the active target's stop/pass table, or change
    /// `stop` and/or `pass` for `sigs` (all or nothing). A change is appended to
    /// `signal_events` and the table's differences from the defaults are kept as
    /// `signal_policy` on the IR process node. Returns the full table.
    pub fn signal_policy(
        &mut self,
        sigs: &[Signal],
        stop: Option<bool>,
        pass: Option<bool>,
    ) -> Result<Value> {
        let pid = self.require_live_pid()?.as_raw();
        let read_only = sigs.is_empty() && stop.is_none() && pass.is_none();
        let mut changed = Vec::new();
        if !read_only {
            if sigs.is_empty() {
                bail!("signals is required to change stop or pass (no arguments reads the table)");
            }
            let slot = self.active_slot_mut()?;
            for (sig, d) in slot.signal_policy.set(sigs, stop, pass)? {
                changed.push(serde_json::json!({
                    "signal": sig.as_str(),
                    "signo": sig.as_i32(),
                    "stop": d.stop,
                    "pass": d.pass,
                }));
            }
            let mut event = serde_json::json!({
                "kind": "signal_policy",
                "signals": sigs.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            });
            if let Some(stop) = stop {
                event["stop"] = serde_json::json!(stop);
            }
            if let Some(pass) = pass {
                event["pass"] = serde_json::json!(pass);
            }
            push_process_event(&mut slot.signal_events, event);
            self.sync_ir_process("stopped");
        }
        let slot = self.active_slot()?;
        let mut out = serde_json::json!({
            "ok": true,
            "pid": pid,
            "changes": slot.signal_policy.changes(),
            "table": slot.signal_policy.table(),
        });
        if !read_only {
            out["changed"] = Value::Array(changed);
        }
        Ok(out)
    }

    /// `send_signal` (#489): queue `sig` for the stopped target, from Petard's pid: to
    /// thread `tid` (`tgkill`), else to the process (`kill`, any thread not blocking it
    /// takes it). With `value` it is queued with `SI_QUEUE` and that `si_value`
    /// (`rt_tgsigqueueinfo` / `rt_sigqueueinfo`). Nothing runs: the next `continue`
    /// sees it, as the signal policy says (a `stop` signal is reported first). SIGSTOP
    /// is refused (it would confuse the interrupt gate's stale-SIGSTOP accounting), and
    /// so is SIGKILL (it ends the target at once, with no stop to report: that is
    /// `reset`). Recorded in `signal_events` on the IR process node.
    pub fn send_signal(
        &mut self,
        sig: Signal,
        tid: Option<i32>,
        value: Option<u64>,
    ) -> Result<Value> {
        match sig {
            Signal::SIGSTOP => bail!(
                "SIGSTOP is refused: it is Petard's own stop signal (use stop to interrupt a \
                 running target)"
            ),
            Signal::SIGKILL => bail!(
                "SIGKILL is refused: it ends the target at once, with no stop to report or \
                 continue to deliver it. Use reset to kill the target and clear the session"
            ),
            _ => {}
        }
        let pid = self.require_live_pid()?.as_raw();
        self.refuse_at_exit_stop("send_signal", false)?;
        let slot = self.active_slot()?;
        if slot.timeout_stop_unanswered || !slot.tasks.all_stopped() {
            bail!(
                "the target is still running (a continue timed out before it stopped): collect \
                 the stop with stop or continue {{timeout_ms}} first"
            );
        }
        if let Some(t) = tid {
            match slot.tasks.get(t) {
                None => bail!(
                    "thread {t} is not a thread of target {pid}: pass a tid from list_threads"
                ),
                Some(task) if task.exit_seen => {
                    bail!("thread {t} is exiting and can take no signal")
                }
                Some(_) => {}
            }
        }
        let policy = slot.signal_policy.get(sig);
        let me = std::process::id() as i32;
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let signo = sig.as_i32();
        let info = value.map(|v| SigInfo::queued(signo, me, uid, v).raw());
        // SAFETY: plain integers, and `info` outlives the call.
        let rc = unsafe {
            match (tid, &info) {
                (Some(t), None) => libc::syscall(libc::SYS_tgkill, pid, t, signo),
                (None, None) => libc::kill(pid, signo) as libc::c_long,
                (Some(t), Some(info)) => libc::syscall(
                    libc::SYS_rt_tgsigqueueinfo,
                    pid,
                    t,
                    signo,
                    info as *const libc::siginfo_t,
                ),
                (None, Some(info)) => libc::syscall(
                    libc::SYS_rt_sigqueueinfo,
                    pid,
                    signo,
                    info as *const libc::siginfo_t,
                ),
            }
        };
        if rc != 0 {
            let e = Errno::last();
            bail!("sending {} to {}: {e}", sig.as_str(), tid.unwrap_or(pid));
        }
        if sig == Signal::SIGCONT {
            // Generating SIGCONT discards every pending stop signal, our own SIGSTOPs
            // among them: no task, and not the interrupt gate's stale count, waits for
            // one that will never come.
            self.gate.sigstops_discarded(pid);
            let slot = self.active_slot_mut()?;
            for t in slot.tasks.tids() {
                if let Some(task) = slot.tasks.get_mut(t) {
                    if task.sigstop_pending && !sigstop_pending(t) {
                        task.sigstop_pending = false;
                    }
                }
            }
        }
        let code_name = match (tid, value) {
            (_, Some(_)) => "SI_QUEUE",
            (Some(_), None) => "SI_TKILL",
            (None, None) => "SI_USER",
        };
        let blocked = match tid {
            Some(t) => signal_blocked(t, signo),
            None => {
                let tasks = &self.active_slot()?.tasks;
                tasks
                    .tids()
                    .into_iter()
                    .filter(|t| tasks.get(*t).is_some_and(|x| !x.exit_seen))
                    .all(|t| signal_blocked(t, signo))
            }
        };
        let (status, next) = match (policy.stop, policy.pass) {
            _ if blocked => (
                "queued; blocked by the target's signal mask",
                "it stays pending until the target unblocks it (sigprocmask), then a continue \
                 sees it",
            ),
            (true, true) => (
                "queued; delivered on next continue",
                "the next continue stops with kind=signal (siginfo.sender_pid = Petard's pid); \
                 continue again to deliver it to the target, or continue {signal: \"suppress\"} \
                 to drop it",
            ),
            (false, true) => (
                "queued; delivered on next continue",
                "signal_policy stop=false: the next continue delivers it without a stop",
            ),
            (true, false) => (
                "queued; dropped on next continue (signal_policy pass=false)",
                "the next continue stops with kind=signal; the resume after drops it unless \
                 continue {signal: \"deliver\"}",
            ),
            (false, false) => (
                "queued; dropped on next continue (signal_policy pass=false)",
                "signal_policy stop=false pass=false: the target never sees it",
            ),
        };
        let mut event = serde_json::json!({
            "kind": "signal_sent",
            "signal": sig.as_str(),
            "signo": signo,
            "tid": tid,
            "code_name": code_name,
            "sender_pid": me,
        });
        if let Some(v) = value {
            event["value"] = serde_json::json!(v);
        }
        push_process_event(&mut self.active_slot_mut()?.signal_events, event);
        self.sync_ir_process("stopped");
        Ok(serde_json::json!({
            "ok": true,
            "queued": true,
            "status": status,
            "next": next,
            "pid": pid,
            "signal": sig.as_str(),
            "signo": signo,
            "tid": tid,
            "directed": if tid.is_some() { "thread" } else { "process" },
            "code_name": code_name,
            "sender_pid": me,
            "value": value,
            "blocked": blocked,
            "policy": { "stop": policy.stop, "pass": policy.pass },
        }))
    }

    /// Phase 0 naive step_over: single-step (no call-skip yet).
    pub fn step_over(&mut self) -> Result<serde_json::Value> {
        self.step()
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

    /// Like [`Self::set_breakpoint_kind`], with the watch length and the resolved
    /// `symbol+off (file:line)` of `addr` in the result. A software breakpoint inside an
    /// instruction is refused unless `force`; a hardware one there only warns.
    #[allow(clippy::too_many_arguments)]
    pub fn set_breakpoint(
        &mut self,
        mut addr: u64,
        kind: &str,
        len: Option<u8>,
        condition: Option<&str>,
        log: bool,
        capture: &[String],
        force: bool,
        spec: Option<&str>,
    ) -> Result<serde_json::Value> {
        let captures = check_captures(capture, log)?;
        if condition.is_some() || captures.is_some() {
            // Reject a malformed condition or capture now, not at the first hit.
            let tid = self.current_tid()?;
            let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
            if let Some(cond) = condition {
                check_condition_syntax(cond, &regs)?;
            }
            for expr in captures.iter().flat_map(|c| c.iter()) {
                crate::eval::evaluate_expr(expr, &regs, |_, len| Ok(vec![0u8; len]))
                    .map_err(|e| anyhow!("capture `{expr}`: {e:#}"))?;
            }
        }
        let mut prologue_note = None;
        let mut out = match kind.trim().to_ascii_lowercase().as_str() {
            k @ ("watch" | "watch_write" | "watch_rw" | "watch_readwrite") => {
                let rw = if k.starts_with("watch_r") {
                    WatchRw::ReadWrite
                } else {
                    WatchRw::Write
                };
                self.set_watchpoint(addr, rw, len.unwrap_or(8))?
            }
            k => {
                let software = matches!(k, "software" | "soft" | "");
                if let Some(body) = self.past_go_prologue(spec, addr) {
                    let name = spec.unwrap_or_default().trim();
                    prologue_note = Some((
                        addr,
                        format!(
                            "placed right after {name}'s Go stack check (cmp [r14+0x10]; jbe to \
                             runtime.morestack), before its frame is set up: a goroutine that \
                             grows its stack or is preempted at the check runs the entry again, \
                             which would stop twice for one call. The return address is still \
                             at [rsp] and the arguments in their registers. Set {name}+0 to \
                             stop at the entry itself."
                        ),
                    ));
                    addr = body;
                }
                let boundary = self.instruction_boundary(addr);
                if let InstructionBoundary::Inside(why) = &boundary {
                    if software && !force {
                        bail!(
                            "{why}. Pass force: true to plant anyway; if this function embeds data in .text, check with disassemble and pass force."
                        );
                    }
                }
                let mut out = self.set_breakpoint_kind(addr, kind)?;
                match boundary {
                    InstructionBoundary::Starts => {}
                    InstructionBoundary::Inside(why) if software => {
                        out["warning"] = serde_json::json!(format!(
                            "{why}; planted with force: executing it runs a corrupted instruction"
                        ));
                    }
                    InstructionBoundary::Inside(why) => {
                        out["warning"] = serde_json::json!(format!(
                            "{why}; a hardware execute breakpoint there never fires"
                        ));
                    }
                    InstructionBoundary::Unchecked(reason) => {
                        out["boundary_check"] = serde_json::json!(format!("skipped: {reason}"));
                    }
                }
                out
            }
        };
        if let Some(label) = self.resolver().ok().and_then(|r| r.label(addr)) {
            out["location"] = serde_json::json!(label);
        }
        out["addr_hex"] = serde_json::json!(format!("0x{addr:x}"));
        if let Some((entry, note)) = prologue_note {
            out["function_entry_hex"] = serde_json::json!(format!("0x{entry:x}"));
            out["placement"] = serde_json::json!(note);
        }
        if let Some(id) = out["id"].as_u64() {
            let origin = spec.and_then(|spec| {
                let resolver = self.resolver().ok()?;
                let in_main = resolver.module_of(addr).map(|m| m.0) == resolver.main_module_path();
                Some(SymbolicOrigin {
                    spec: spec.to_string(),
                    in_main,
                })
            });
            if let Some(bp) = self.active_slot_mut()?.breakpoints.get_mut(&id) {
                bp.condition = condition.map(str::to_string);
                bp.log = log;
                bp.captures = captures.clone();
                bp.origin = origin;
            }
            if let Some(cond) = condition {
                out["condition"] = serde_json::json!(cond);
            }
            if let Some(c) = &captures {
                out["capture"] = serde_json::json!(c.as_ref());
            }
            if log {
                out["action"] = serde_json::json!("log");
            }
        }
        Ok(out)
    }

    /// Where a breakpoint on the bare function name `spec`, resolved to `addr`, goes past
    /// a Go function's stack check (#622), or `None` to stay on `addr`. A Go function
    /// opens with `cmp rsp|r12,[r14+0x10]; jbe` to a call of `runtime.morestack*`: a
    /// goroutine whose stack must grow, or that is asked to yield there (`stackguard0` set
    /// to `stackPreempt`), comes back to the first instruction and runs it again, so a
    /// breakpoint there reports one call twice. The breakpoint goes right after the `jbe`
    /// instead, which each call passes once. Nothing before it writes rsp or memory, so
    /// the frame is still the entry's: return address at `[rsp]`, arguments in their
    /// registers, `force_return` exact (`at_entry_frame`). Only when the entry is exactly
    /// that check (`disasm::go_stack_check`) and its slow path calls `runtime.morestack*`.
    /// A function without one (an optimized leaf, `//go:nosplit`), `name+0`, `file:line`,
    /// an address, and C, C++ or Go assembly functions stay on `addr`. Returns the
    /// address after the check.
    fn past_go_prologue(&mut self, spec: Option<&str>, addr: u64) -> Option<u64> {
        let spec = spec?.trim();
        if spec.is_empty() || spec.contains(['+', ':']) {
            return None;
        }
        let resolver = self.resolver().ok()?;
        let loc = resolver.locate(addr)?;
        if loc.symbol.is_none() || loc.offset != 0 || !loc.file.as_deref()?.ends_with(".go") {
            return None;
        }
        let (start, size) = resolver.function_bounds(addr)?;
        let entry = self.read_code_unpatched(addr, 32).ok()?;
        let (after, slow) = crate::disasm::go_stack_check(&entry, addr)?;
        if after >= start + size {
            return None;
        }
        // The slow path spills the argument registers, then calls morestack.
        let slow_code = self.read_code_unpatched(slow, 96).ok()?;
        let call = crate::disasm::decode(&slow_code, slow, 16)
            .into_iter()
            .find(|i| i.flow.is_some())?;
        let callee = call.target.and_then(|t| resolver.locate(t)?.symbol)?;
        (call.flow == Some("call") && callee.starts_with("runtime.morestack")).then_some(after)
    }

    /// Whether `addr` starts an instruction. Symbol starts and DWARF line-table rows are
    /// known starts; otherwise the function is decoded linearly from the nearest known
    /// start below `addr`, so data embedded in `.text` only misleads the sweep up to the
    /// next line row. `force` covers what is left.
    fn instruction_boundary(&mut self, addr: u64) -> InstructionBoundary {
        const MAX_FUNCTION: u64 = 64 * 1024;
        let Ok(resolver) = self.resolver() else {
            return InstructionBoundary::Unchecked("no symbols for the target");
        };
        let known = resolver.known_insn_start_at_or_before(addr);
        if known == Some(addr) {
            return InstructionBoundary::Starts;
        }
        let Some((start, size)) = resolver.function_bounds(addr) else {
            return InstructionBoundary::Unchecked("no sized symbol covers this address");
        };
        if size > MAX_FUNCTION {
            return InstructionBoundary::Unchecked("the covering function is over 64 KiB");
        }
        let sweep_from = known.filter(|&k| k >= start).unwrap_or(start);
        let window = (addr - sweep_from) as usize + crate::disasm::MAX_INSN_LEN;
        let Ok(bytes) = self.read_code_unpatched(sweep_from, window) else {
            return InstructionBoundary::Unchecked("the covering function is not readable");
        };
        let insns = crate::disasm::decode(&bytes, sweep_from, usize::MAX);
        let Some(i) = insns
            .iter()
            .position(|i| i.addr + i.bytes.len() as u64 > addr)
        else {
            return InstructionBoundary::Unchecked("decoding stopped before this address");
        };
        let insn = &insns[i];
        if insn.addr == addr {
            return InstructionBoundary::Starts;
        }
        let at = |a: u64| {
            resolver
                .locate(a)
                .and_then(|l| Some(format!("{}{}", l.symbol_offset()?, l.origin_marker())))
                .unwrap_or_else(|| format!("0x{a:x}"))
        };
        let next = insn.addr + insn.bytes.len() as u64;
        InstructionBoundary::Inside(format!(
            "0x{addr:x} ({}) is inside the instruction at {} ({}, {} bytes); nearest boundaries: {}, {}",
            at(addr),
            at(insn.addr),
            insn.text,
            insn.bytes.len(),
            at(insn.addr),
            at(next),
        ))
    }

    /// Planted int3s of the active target: address -> original byte. Empty without one.
    fn breakpoint_shadow(&self) -> BTreeMap<u64, u8> {
        self.active_slot().map_or_else(
            |_| BTreeMap::new(),
            |slot| {
                slot.breakpoints
                    .values()
                    .filter_map(|bp| Some((bp.addr, bp.original?)))
                    .collect()
            },
        )
    }

    /// Target code at `[addr, addr + len)` up to the first unreadable byte, with planted
    /// int3s read back as the original bytes.
    fn read_code_unpatched(&mut self, addr: u64, len: usize) -> Result<Vec<u8>> {
        let via = self.mem_pid()?;
        let shadow = self.breakpoint_shadow();
        let regions = memory::read_regions(via.as_raw())?;
        let chunk = crate::memory::source::ProcPtraceSource::read(
            via.as_raw(),
            addr,
            len,
            &regions,
            &shadow,
        );
        let readable = chunk
            .holes
            .iter()
            .map(|h| h.addr.saturating_sub(addr) as usize)
            .min()
            .unwrap_or(chunk.bytes.len())
            .min(chunk.bytes.len());
        let mut bytes = chunk.bytes;
        bytes.truncate(readable);
        Ok(bytes)
    }

    /// Whether the instruction at breakpoint site `addr` is a system call instruction
    /// (`disasm::is_syscall`), planted int3s read as their original bytes. Asked on
    /// every step-off, so it reads only the instruction's bytes (up to the page end if
    /// the next page is unreadable). Unreadable code counts as not one.
    fn syscall_insn_at(&self, addr: u64) -> bool {
        const LEN: usize = crate::disasm::MAX_INSN_LEN;
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let via = slot.mem_task();
        let to_page_end = (0x1000 - (addr & 0xfff)) as usize;
        let mut bytes = [0u8; LEN];
        let Some(n) = [LEN, to_page_end.min(LEN)]
            .into_iter()
            .find(|&n| read_proc_mem(via, addr, &mut bytes[..n]).is_ok())
        else {
            return false;
        };
        for bp in slot.breakpoints.values().filter(|bp| bp.addr >= addr) {
            let at = (bp.addr - addr) as usize;
            if let (Some(original), true) = (bp.original, at < n) {
                bytes[at] = original;
            }
        }
        crate::disasm::is_syscall(&bytes[..n])
    }

    /// For a crash: a planted software breakpoint inside (not at the start of) the
    /// instruction at the faulting pc, whose int3 is the likely cause.
    fn breakpoint_inside_faulting_insn(&mut self, tid: Pid) -> Option<String> {
        let rip = get_user_regs(tid).ok()?.get("rip")?.as_u64()?;
        let bytes = self
            .read_code_unpatched(rip, crate::disasm::MAX_INSN_LEN)
            .ok()?;
        let insn = crate::disasm::decode(&bytes, rip, 1).into_iter().next()?;
        let end = rip + insn.bytes.len() as u64;
        let bp = self.active_slot().ok()?.breakpoints.values().find(|bp| {
            bp.enabled
                && matches!(bp.kind, BreakpointKind::Software)
                && bp.addr > rip
                && bp.addr < end
        })?;
        Some(format!(
            "the faulting instruction contains software breakpoint {} at +0x{:x}; its 0xCC changed this instruction",
            bp.id,
            bp.addr - rip
        ))
    }

    /// After a breakpoint/watchpoint stop: stop for the agent, or (false condition /
    /// logging breakpoint) resume automatically. Every enabled software id sharing the
    /// hit's address is evaluated (#576): each logging id whose condition holds logs the
    /// hit, and the lowest stopping id becomes `breakpoint_id` with the rest in
    /// `also_hit`. The process stops if any id would stop. Adds the hit_log rows it
    /// writes to `rows`, also on a hit that stops (#579).
    fn auto_resume(&mut self, reason: &mut StopReason, rows: &mut u64) -> Result<AutoResume> {
        let Some(id) = reason.breakpoint_id else {
            return Ok(AutoResume::Stop);
        };
        if !matches!(
            reason.kind.as_str(),
            "breakpoint" | "hardware_breakpoint" | "watchpoint"
        ) {
            return Ok(AutoResume::Stop);
        }
        type Plan = (u64, Option<String>, bool, Option<Arc<[String]>>);
        let plans: Vec<Plan> = {
            let slot = self.active_slot()?;
            let Some(bp) = slot.breakpoints.get(&id) else {
                return Ok(AutoResume::Stop);
            };
            let ids = match reason.kind.as_str() {
                "breakpoint" => slot.software_ids_at(bp.addr),
                // Software ids on the same instruction, hit with it (#578).
                "hardware_breakpoint" => {
                    let mut ids = vec![id];
                    ids.extend(reason.also_hit.iter().flatten());
                    ids.sort_unstable();
                    ids
                }
                // Every watchpoint the trap hit (#602), and the execute breakpoints on
                // the next instruction it took with them (#607).
                _ => {
                    let mut ids: Vec<u64> = match &reason.watches {
                        Some(all) => all
                            .iter()
                            .filter_map(|w| w["breakpoint_id"].as_u64())
                            .collect(),
                        None => vec![id],
                    };
                    ids.extend(&reason.exec_hits);
                    ids.sort_unstable();
                    ids
                }
            };
            let ids = if ids.is_empty() { vec![id] } else { ids };
            ids.iter()
                .filter_map(|i| slot.breakpoints.get(i))
                .map(|b| (b.id, b.condition.clone(), b.log, b.captures.clone()))
                .collect()
        };
        if plans.is_empty() {
            return Ok(AutoResume::Stop);
        }
        if plans.iter().all(|(_, c, log, _)| c.is_none() && !log) {
            return Ok(self.report_stops(reason, plans.iter().map(|p| p.0).collect()));
        }
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let mut stops = Vec::new();
        let mut logged = false;
        for (bp_id, condition, log, captures) in plans {
            if let Some(cond) = &condition {
                let holds = crate::eval::eval_condition(cond, &regs, |a, l| {
                    let mut buf = vec![0u8; l];
                    read_proc_mem(tid, a, &mut buf)?;
                    Ok(buf)
                })
                .unwrap_or(true);
                if !holds {
                    continue;
                }
            }
            if log {
                self.log_hit(reason, bp_id, tid, &regs, captures);
                *rows += 1;
                logged = true;
            } else {
                stops.push(bp_id);
            }
        }
        if !stops.is_empty() {
            Ok(self.report_stops(reason, stops))
        } else if logged {
            Ok(AutoResume::Logged)
        } else {
            Ok(AutoResume::Skipped)
        }
    }

    /// Report the lowest of the stopping ids `stops` (ascending, non-empty), the rest
    /// in `also_hit`. At a site with a hardware and a software breakpoint the kind is
    /// the reported id's (#578). Of several watchpoints one trap hit (#602), `watch` is
    /// the reported id's detail and `watches` keeps only the stopping ones; `watch` is
    /// dropped when none stops (an execute breakpoint after the store did, #607).
    fn report_stops(&self, reason: &mut StopReason, stops: Vec<u64>) -> AutoResume {
        if let Some((&first, rest)) = stops.split_first() {
            reason.breakpoint_id = Some(first);
            reason.also_hit = (!rest.is_empty()).then(|| rest.to_vec());
            let all = reason
                .watches
                .take()
                .or_else(|| reason.watch.take().map(|w| vec![w]));
            if let Some(all) = all {
                let kept: Vec<Value> = all
                    .into_iter()
                    .filter(|w| {
                        w["breakpoint_id"]
                            .as_u64()
                            .is_some_and(|id| stops.contains(&id))
                    })
                    .collect();
                reason.watch = kept.first().cloned();
                reason.watches = (kept.len() > 1).then_some(kept);
            }
            let kind = self
                .active_slot()
                .ok()
                .and_then(|s| s.breakpoints.get(&first));
            match kind.map(|b| b.kind) {
                Some(BreakpointKind::Software) => reason.kind = "breakpoint".into(),
                Some(BreakpointKind::Hardware) => reason.kind = "hardware_breakpoint".into(),
                Some(BreakpointKind::Watch { .. }) => reason.kind = "watchpoint".into(),
                None => {}
            }
        }
        AutoResume::Stop
    }

    /// One `hit_log` row for logging breakpoint `id`, hit by `tid` with `regs`.
    fn log_hit(
        &mut self,
        reason: &StopReason,
        id: u64,
        tid: Pid,
        regs: &Value,
        captures: Option<Arc<[String]>>,
    ) {
        // Source pc: the breakpoint site, or for a watchpoint the writing instruction
        // (the trap fires after it, so pc_after - 1 lies inside it).
        // Only `id`'s own detail: a hardware breakpoint evaluated with a watch stop
        // (#607) has none.
        let rip = regs.get("rip").and_then(Value::as_u64).unwrap_or(0);
        let watch = reason
            .watches
            .iter()
            .flatten()
            .chain(reason.watch.as_ref())
            .find(|w| w["breakpoint_id"].as_u64() == Some(id));
        let is_watch = watch.is_some();
        let (pc, old, new) = match watch {
            Some(w) => (
                w["pc_after"].as_u64().unwrap_or(rip).saturating_sub(1),
                w["old_hex"].as_str().unwrap_or("").to_string(),
                w["new_hex"].as_str().unwrap_or("").to_string(),
            ),
            None => (rip, String::new(), String::new()),
        };
        if !self.hit_log.labels.contains_key(&pc) {
            let label = self.resolver().ok().and_then(|r| r.label(pc));
            self.hit_log.labels.insert(pc, label);
        }
        // One `process_vm_readv` per load, on the hitting thread's registers.
        let captures = captures.map(|names| {
            let values = names
                .iter()
                .map(|expr| {
                    crate::eval::evaluate_expr(expr, regs, |a, l| {
                        let mut buf = vec![0u8; l];
                        read_proc_mem(tid, a, &mut buf)?;
                        Ok(buf)
                    })
                    .ok()
                    .and_then(|v| v["value"].as_u64())
                })
                .collect();
            (names, values)
        });
        let (t_ns, held) = self.last_stop_at;
        let log = &mut self.hit_log;
        log.total += 1;
        *log.by_site.entry((id, pc, tid.as_raw())).or_default() += 1;
        let watch = is_watch.then(|| {
            *log.changes
                .entry((id, old.clone(), new.clone()))
                .or_default() += 1;
            Box::new((old, new))
        });
        log.rows.push_back(HitRow {
            n: log.total,
            t_ns,
            held,
            breakpoint_id: id,
            tid: tid.as_raw(),
            pc,
            watch,
            captures,
        });
        log.trim();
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

    /// A new target gets a fresh hit log; the old one is kept as the previous run when
    /// it recorded anything, so relaunching never mixes two runs' counts.
    fn start_hit_log(&mut self, pid: i32, started_by: &'static str) {
        let run = self.hit_log.run + 1;
        let fresh = HitLog {
            pid: Some(pid),
            started_by,
            run,
            ..HitLog::default()
        };
        let old = std::mem::replace(&mut self.hit_log, fresh);
        match old.pid {
            // Another target still alive (multi-target): park its log, it is not a past run.
            Some(p) if p != pid && self.targets.contains_key(&p) => {
                self.parked_hit_logs.insert(p, old);
            }
            _ if old.total > 0 => self.previous_hit_log = Some(old),
            _ => {}
        }
    }

    /// `select_target`: make `pid`'s log the current one, parking the one it replaces.
    fn switch_hit_log(&mut self, pid: i32) {
        if self.hit_log.pid == Some(pid) {
            return;
        }
        self.parked_hit_logs
            .retain(|p, _| self.targets.contains_key(p));
        // A target with no log yet starts one, so its hits never land in another's.
        let log = self.parked_hit_logs.remove(&pid).unwrap_or_else(|| HitLog {
            pid: Some(pid),
            started_by: "select_target",
            run: self.hit_log.run + 1,
            ..HitLog::default()
        });
        let current = std::mem::replace(&mut self.hit_log, log);
        if let Some(p) = current.pid.filter(|p| self.targets.contains_key(p)) {
            self.parked_hit_logs.insert(p, current);
        }
    }

    /// `hit_summary`: logged hits grouped by breakpoint, source line and thread, for
    /// the current launch/attach, or with `previous` for the run before it.
    pub fn hit_summary(
        &mut self,
        breakpoint_id: Option<u64>,
        clear: bool,
        with_recent: bool,
        previous: bool,
        ring: Option<usize>,
    ) -> Result<serde_json::Value> {
        if let Some(rows) = ring {
            if previous {
                bail!("ring sets the current run's log; the previous run no longer records");
            }
            if !(1..=HIT_LOG_RING_MAX).contains(&rows) {
                bail!("ring must be 1..={HIT_LOG_RING_MAX} rows, got {rows}");
            }
            self.hit_log.ring = rows;
            self.hit_log.trim();
        }
        // The previous run's addresses may not map to today's modules (ASLR): only its
        // own labels, resolved while it was alive, describe them.
        let resolver = if previous { None } else { self.resolver().ok() };
        let log = if previous {
            self.previous_hit_log
                .as_ref()
                .ok_or_else(|| anyhow!("no previous run with logged hits"))?
        } else {
            &self.hit_log
        };
        let labels = log.labels.clone();
        let label = |pc: u64| {
            labels
                .get(&pc)
                .cloned()
                .flatten()
                .or_else(|| resolver.as_ref().and_then(|r| r.label(pc)))
        };
        let keep = |id: u64| breakpoint_id.is_none_or(|b| b == id);
        let mut by_line: BTreeMap<(u64, String), (u64, BTreeMap<i32, u64>)> = BTreeMap::new();
        for ((id, pc, tid), n) in &log.by_site {
            if !keep(*id) {
                continue;
            }
            let at = label(*pc).unwrap_or_else(|| format!("0x{pc:x}"));
            let entry = by_line.entry((*id, at)).or_default();
            entry.0 += n;
            *entry.1.entry(*tid).or_default() += n;
        }
        let mut sites: Vec<Value> = by_line
            .into_iter()
            .map(|((id, at), (hits, tids))| {
                serde_json::json!({
                    "breakpoint_id": id,
                    "at": at,
                    "hits": hits,
                    "by_tid": tids.into_iter().map(|(t, n)| serde_json::json!({ "tid": t, "hits": n })).collect::<Vec<_>>(),
                })
            })
            .collect();
        sites.sort_by(|a, b| b["hits"].as_u64().cmp(&a["hits"].as_u64()));
        let changes: Vec<Value> = log
            .changes
            .iter()
            .filter(|((id, _, _), _)| keep(*id))
            .map(|((id, old, new), n)| serde_json::json!({ "breakpoint_id": id, "old_hex": old, "new_hex": new, "hits": n }))
            .collect();
        let recent: Vec<Value> = log
            .rows
            .iter()
            .filter(|r| keep(r.breakpoint_id))
            .rev()
            .take(if with_recent { 10 } else { 0 })
            .map(|r| {
                let mut row = r.to_json(label(r.pc).unwrap_or_else(|| format!("0x{:x}", r.pc)));
                row["pc"] = serde_json::json!(r.pc);
                row
            })
            .collect();
        let total: u64 = sites.iter().filter_map(|s| s["hits"].as_u64()).sum();
        let mut out = serde_json::json!({
            "run": if previous { "previous" } else { "current" },
            "pid": log.pid,
            "started_by": log.pid.map(|_| log.started_by),
            "launch_number": log.run,
            "total_hits": total,
            "sites": sites,
            "watch_changes": changes,
            "recent": recent,
            "ring": { "rows": log.rows.len(), "max_rows": log.ring_rows(), "dropped": log.dropped },
            "cleared": clear,
        });
        if let (false, Some(prev)) = (previous, self.previous_hit_log.as_ref()) {
            out["previous_run"] = serde_json::json!({
                "pid": prev.pid,
                "started_by": prev.started_by,
                "launch_number": prev.run,
                "total_hits": prev.total,
                "read_with": "hit_summary previous=true",
            });
        }
        if clear {
            if previous {
                self.previous_hit_log = None;
            } else {
                self.hit_log = self.hit_log.cleared();
            }
        }
        Ok(out)
    }

    /// `hit_log`: logged hits one row each, in the tracer's sequence order, from `since_n`
    /// on. `next_n` pages on (every row exactly once); `dropped`/`missed` say what the
    /// ring evicted. `record` stores the page as a Trace IR node.
    pub fn hit_log(&mut self, q: HitLogQuery) -> Result<serde_json::Value> {
        let resolver = if q.previous {
            None
        } else {
            self.resolver().ok()
        };
        let log = if q.previous {
            self.previous_hit_log
                .as_ref()
                .ok_or_else(|| anyhow!("no previous run with logged hits"))?
        } else {
            &self.hit_log
        };
        let label = |pc: u64| {
            log.labels
                .get(&pc)
                .cloned()
                .flatten()
                .or_else(|| resolver.as_ref().and_then(|r| r.label(pc)))
                .unwrap_or_else(|| format!("0x{pc:x}"))
        };
        let since = q.since_n.unwrap_or(0);
        let limit = q.limit.clamp(1, HIT_LOG_PAGE_MAX);
        let matches = |r: &HitRow| {
            q.tid.is_none_or(|t| t == r.tid) && q.breakpoint_id.is_none_or(|b| b == r.breakpoint_id)
        };
        // Rows hold consecutive `n` from the oldest kept one: start at `since` directly,
        // and take the gap of the first row from the matching row before it.
        let start = log
            .rows
            .front()
            .map_or(0, |r| since.saturating_sub(r.n))
            .min(log.rows.len() as u64) as usize;
        let mut prev_t: Option<u64> = log
            .rows
            .range(..start)
            .rev()
            .find(|r| matches(r))
            .map(|r| r.t_ns);
        let mut rows: Vec<Value> = Vec::new();
        let mut more = false;
        for r in log.rows.range(start..).filter(|r| matches(r)) {
            if rows.len() == limit {
                more = true;
                break;
            }
            let mut row = r.to_json(label(r.pc));
            // Signed, in case clocks of rows ever disagree with their order.
            row["dt_us_since_prev"] = match prev_t {
                Some(p) => {
                    let us = (i128::from(r.t_ns) - i128::from(p)) as f64 / 1000.0;
                    serde_json::json!((us * 10.0).round() / 10.0)
                }
                None => Value::Null,
            };
            prev_t = Some(r.t_ns);
            rows.push(row);
        }
        let next_n = match rows.last() {
            Some(last) if more => last["n"].as_u64().unwrap_or(0) + 1,
            _ => log.total + 1,
        };
        let (pid, run, total, dropped, ring) =
            (log.pid, log.run, log.total, log.dropped, log.ring_rows());
        let oldest_n = log.rows.front().map(|r| r.n);
        let mut out = serde_json::json!({
            "run": if q.previous { "previous" } else { "current" },
            "pid": pid,
            "launch_number": run,
            "total_hits": total,
            "rows": rows,
            "next_n": next_n,
            "more": more,
            "oldest_n": oldest_n,
            "dropped": dropped,
            "ring": ring,
        });
        // `n` never skips, so a `since_n` past the next row comes from another run (a
        // relaunch or attach restarted the log) or a cleared log. Not clamped: say so.
        if since > total + 1 {
            out["note"] = serde_json::json!(format!(
                "since_n {since} is past this run's last row (n={total}, launch_number {run}): the log restarted (new launch/attach, or hit_summary clear) or no hits are that new; page this run from since_n=0, or continue from next_n={}",
                total + 1
            ));
        }
        // Rows the caller asked for that the ring no longer has.
        let first_kept = oldest_n.unwrap_or(total + 1);
        if dropped > 0 && since < first_kept {
            let missed = first_kept - since.max(1);
            out["missed"] = serde_json::json!(missed);
            out["note"] = serde_json::json!(format!(
                "{missed} earlier rows (before any filter) were evicted from the {ring}-row ring; raise it with hit_summary {{ring}} before the run"
            ));
        }
        if q.record {
            let (Some(first), Some(last)) = (
                out["rows"].as_array().and_then(|r| r.first()),
                out["rows"].as_array().and_then(|r| r.last()),
            ) else {
                bail!("nothing to record: no rows in this window");
            };
            let (a, b) = (
                first["n"].as_u64().unwrap_or(0),
                last["n"].as_u64().unwrap_or(0),
            );
            let pid = pid.unwrap_or(0);
            let key = format!("hit_log:pid{pid}:run{run}:n{a}-{b}");
            let summary = format!(
                "{} logged hits n={a}..{b} (pid {pid}, launch {run})",
                out["rows"].as_array().map_or(0, Vec::len)
            );
            let events = out["rows"].clone();
            let (node, _) = self
                .ir
                .record_trace(&key, &summary, Some(events), None)
                .map_err(|e| anyhow!(e))?;
            out["trace_node_id"] = serde_json::json!(node);
        }
        Ok(out)
    }

    fn free_hw_slot(&self) -> Result<usize> {
        let slot = self.active_slot()?;
        slot.hw_slots.iter().position(|s| s.is_none()).ok_or_else(|| {
            anyhow!(
                "hardware slot limit reached ({HW_BREAKPOINT_SLOTS} DR slots on x86_64, shared by hardware breakpoints and watchpoints); remove one first"
            )
        })
    }

    /// Data watchpoint in a free DR slot. x86 traps after the access, so the stop's
    /// pc is the instruction after the one that touched the address.
    fn set_watchpoint(&mut self, addr: u64, rw: WatchRw, len: u8) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let rw_len = dr7_rw_len(Some((rw, len)))?;
        if !addr.is_multiple_of(u64::from(len)) {
            bail!(
                "watch address 0x{addr:x} must be aligned to len {len}; watch 0x{:x} (len {len}) or use a smaller len",
                addr & !(u64::from(len) - 1)
            );
        }
        let slot_idx = self.free_hw_slot()?;
        install_hw_slot(via, slot_idx as u8, addr, rw_len).map_err(|e| self.escalate_gone(e))?;
        for tid in self.active_slot()?.tasks.tids() {
            if tid != via.as_raw() {
                let _ = install_hw_slot(Pid::from_raw(tid), slot_idx as u8, addr, rw_len);
            }
        }
        let mut current = vec![0u8; len as usize];
        let current = read_proc_mem(via, addr, &mut current)
            .ok()
            .map(|()| current);
        let kind = BreakpointKind::Watch { rw, len };
        let slot = self.active_slot_mut()?;
        let id = slot.next_bp_id;
        slot.next_bp_id += 1;
        slot.hw_slots[slot_idx] = Some(id);
        slot.breakpoints.insert(
            id,
            Breakpoint {
                id,
                addr,
                original: None,
                hw_slot: Some(slot_idx as u8),
                kind,
                enabled: true,
                hit_count: 0,
                last_bytes: current.clone(),
                condition: None,
                log: false,
                captures: None,
                origin: None,
            },
        );
        self.sync_ir_breakpoints();
        Ok(serde_json::json!({
            "id": id,
            "addr": addr,
            "kind": kind.name(),
            "len": len,
            "hw_slot": slot_idx,
            "current_hex": current.map(hex::encode),
            "note": "Stops after the access in any thread (the stop names the tid); the stop's pc is the next instruction.",
        }))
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

    /// `kind` is `software` (int3) or `hardware` (DR0..DR3, max 4).
    pub fn set_breakpoint_kind(&mut self, addr: u64, kind: &str) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let kind = kind.trim().to_ascii_lowercase();
        match kind.as_str() {
            "software" | "soft" | "" => {
                // A second breakpoint on one address shares the first one's site: its
                // int3 is no program text (#576).
                let sharing = self.active_slot()?.software_ids_at(addr);
                let original = match self.active_slot()?.planted_original(addr) {
                    Some(o) => o,
                    None => {
                        let mut byte = [0u8; 1];
                        read_proc_mem(via, addr, &mut byte).map_err(|e| self.escalate_gone(e))?;
                        byte[0]
                    }
                };
                // While a vfork child shares the memory, `end_vfork` plants it.
                if !self.int3_lifted() {
                    write_proc_mem(via, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
                }
                let slot = self.active_slot_mut()?;
                let id = slot.next_bp_id;
                slot.next_bp_id += 1;
                slot.breakpoints.insert(
                    id,
                    Breakpoint {
                        id,
                        addr,
                        original: Some(original),
                        hw_slot: None,
                        kind: BreakpointKind::Software,
                        enabled: true,
                        hit_count: 0,
                        last_bytes: None,
                        condition: None,
                        log: false,
                        captures: None,
                        origin: None,
                    },
                );
                self.sync_ir_breakpoints();
                let mut out = serde_json::json!({
                    "id": id,
                    "addr": addr,
                    "kind": "software",
                    "hw_slot": Value::Null,
                });
                if !sharing.is_empty() {
                    out["shares_site_with"] = serde_json::json!(sharing);
                    out["note"] = format!(
                        "same address as breakpoint {}: one int3 serves both; each hit counts for every id there, each id's condition and action is evaluated, and the lowest stopping id is reported (others in also_hit)",
                        sharing[0]
                    )
                    .into();
                }
                Ok(out)
            }
            "hardware" | "hw" => {
                let slot_idx = self.free_hw_slot()?;
                install_hw_breakpoint(via, slot_idx as u8, addr)
                    .map_err(|e| self.escalate_gone(e))?;
                for tid in self.active_slot()?.tasks.tids() {
                    if tid != via.as_raw() {
                        let _ = install_hw_breakpoint(Pid::from_raw(tid), slot_idx as u8, addr);
                    }
                }
                let slot = self.active_slot_mut()?;
                let id = slot.next_bp_id;
                slot.next_bp_id += 1;
                slot.hw_slots[slot_idx] = Some(id);
                slot.breakpoints.insert(
                    id,
                    Breakpoint {
                        id,
                        addr,
                        original: None,
                        hw_slot: Some(slot_idx as u8),
                        kind: BreakpointKind::Hardware,
                        enabled: true,
                        hit_count: 0,
                        last_bytes: None,
                        condition: None,
                        log: false,
                        captures: None,
                        origin: None,
                    },
                );
                self.sync_ir_breakpoints();
                Ok(serde_json::json!({
                    "id": id,
                    "addr": addr,
                    "kind": "hardware",
                    "hw_slot": slot_idx,
                    "hw_slots_remaining": HW_BREAKPOINT_SLOTS
                        - self
                            .active_slot()
                            .map(|s| s.hw_slots.iter().filter(|x| x.is_some()).count())
                            .unwrap_or(0),
                }))
            }
            other => bail!(
                "breakpoint kind must be software, hardware, watch_write or watch_rw, got {other}"
            ),
        }
    }

    /// `hit_count` of breakpoint `id` on the active target.
    #[cfg(test)]
    pub(crate) fn hit_count(&self, id: u64) -> Option<u64> {
        let slot = self.active_slot().ok()?;
        slot.breakpoints.get(&id).map(|b| b.hit_count)
    }

    pub fn breakpoint_limits(&self) -> Result<serde_json::Value> {
        let slot = self.active_slot().ok();
        let hw_used = slot
            .map(|s| s.hw_slots.iter().filter(|x| x.is_some()).count())
            .unwrap_or(0);
        let soft = slot
            .map(|s| {
                s.breakpoints
                    .values()
                    .filter(|b| matches!(b.kind, BreakpointKind::Software))
                    .count()
            })
            .unwrap_or(0);
        Ok(serde_json::json!({
            "arch": "x86_64",
            "software": {
                "limit": null,
                "used": soft,
                "note": "int3 soft breakpoints; unlimited aside from process memory"
            },
            "hardware": {
                "limit": HW_BREAKPOINT_SLOTS,
                "used": hw_used,
                "remaining": HW_BREAKPOINT_SLOTS.saturating_sub(hw_used),
                "slots": slot
                    .map(|s| {
                        s.hw_slots
                            .iter()
                            .enumerate()
                            .map(|(i, id)| {
                                serde_json::json!({
                                    "slot": i,
                                    "breakpoint_id": id,
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
                "note": "DR0..DR3 shared by hardware breakpoints (execute) and data watchpoints (kind=watch_write or watch_rw, len 1/2/4/8, address aligned to len)"
            }
        }))
    }

    pub fn remove_breakpoint(&mut self, id: u64) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let slot = self.active_slot_mut()?;
        let bp = slot
            .breakpoints
            .remove(&id)
            .ok_or_else(|| anyhow!("unknown breakpoint id {id}"))?;
        // Another software breakpoint at this address keeps the int3, and the step-off
        // and any held traps there pass to it (#576).
        let heir = if bp.original.is_some() {
            slot.software_ids_at(bp.addr).first().copied()
        } else {
            None
        };
        if let Some((bp_id, tid)) = slot.pending_rearm {
            if bp_id == id {
                slot.pending_rearm = heir.map(|h| (h, tid));
            }
        }
        if let Some(hw) = bp.hw_slot {
            if (hw as usize) < HW_BREAKPOINT_SLOTS {
                slot.hw_slots[hw as usize] = None;
            }
            for tid in slot.tasks.tids() {
                if tid != via.as_raw() {
                    let _ = clear_hw_breakpoint(Pid::from_raw(tid), hw);
                }
            }
            clear_hw_breakpoint(via, hw).map_err(|e| self.escalate_gone(e))?;
        } else if let (Some(original), None) = (bp.original, heir) {
            write_proc_mem(via, bp.addr, &[original]).map_err(|e| self.escalate_gone(e))?;
        }
        let rewound = if bp.original.is_some() && heir.is_none() {
            self.rewind_held_traps(bp.addr)
        } else {
            Vec::new()
        };
        let dropped = match bp.hw_slot {
            Some(hw) if (hw as usize) < HW_BREAKPOINT_SLOTS => self.drop_held_dr_stops(hw),
            _ => Vec::new(),
        };
        self.sync_ir_breakpoints();
        let mut out = serde_json::json!({ "ok": true, "kind": bp.kind.name() });
        if !rewound.is_empty() {
            out["rewound_threads"] = serde_json::json!(rewound);
        }
        if !dropped.is_empty() {
            out["dropped_held_stops"] = serde_json::json!(dropped);
        }
        Ok(out)
    }

    /// Other threads holding a stop from the freed debug-register slot `hw` would report
    /// it later against nothing (or against a breakpoint that reuses the slot): clear
    /// that DR6 bit and drop the stop when no other slot fired. Returns the tids.
    fn drop_held_dr_stops(&mut self, hw: u8) -> Vec<i32> {
        let Ok(slot) = self.active_slot_mut() else {
            return Vec::new();
        };
        let bit = 1u64 << hw;
        let mut dropped = Vec::new();
        for tid in slot.tasks.tids() {
            let Some(task) = slot.tasks.get_mut(tid) else {
                continue;
            };
            if !matches!(task.held, Some(WaitStatus::Stopped(_, Signal::SIGTRAP))) {
                continue;
            }
            let tp = Pid::from_raw(tid);
            let Ok(dr6) = peek_debug_reg(tp, 6) else {
                continue;
            };
            if dr6 & bit == 0 || poke_debug_reg(tp, 6, dr6 & !bit).is_err() {
                continue;
            }
            // A SIGTRAP the program sent is its own (#489): its stop stays.
            let sent = siginfo::is_sent_trap(task.held_siginfo);
            if (dr6 & !bit) & 0xF == 0 && !is_int3_trap(tp) && !sent {
                task.held = None;
                task.held_siginfo = None;
                dropped.push(tid);
            }
        }
        dropped
    }

    /// Other threads that executed a software breakpoint's int3 in the same run as the
    /// reported stop hold a SIGTRAP with RIP one byte past `addr`. Once that breakpoint
    /// is gone, nothing would rewind them: put RIP back on `addr` (the restored
    /// original instruction) and drop the held stop, which belonged to the removed
    /// breakpoint. Returns the rewound tids.
    fn rewind_held_traps(&mut self, addr: u64) -> Vec<i32> {
        let Ok(slot) = self.active_slot_mut() else {
            return Vec::new();
        };
        let mut rewound = Vec::new();
        for tid in slot.tasks.tids() {
            let Some(task) = slot.tasks.get_mut(tid) else {
                continue;
            };
            if !matches!(task.held, Some(WaitStatus::Stopped(_, Signal::SIGTRAP))) {
                continue;
            }
            let tp = Pid::from_raw(tid);
            // Only an int3 trap belongs to the breakpoint. A data watchpoint after a
            // 1-byte instruction at `addr`, or a SIGTRAP the program sent itself, also
            // leaves RIP there: those stops are kept.
            if !is_int3_trap(tp) {
                continue;
            }
            let Ok(mut regs) = get_user_regs(tp) else {
                continue;
            };
            if regs.get("rip").and_then(Value::as_u64) != Some(addr.wrapping_add(1)) {
                continue;
            }
            regs["rip"] = serde_json::json!(addr);
            if set_user_regs(tp, &regs).is_ok() {
                task.held = None;
                task.held_siginfo = None;
                rewound.push(tid);
            }
        }
        rewound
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

    /// True while a vfork child shares the target's memory: software breakpoints are
    /// lifted and must not be planted until `end_vfork`, or the child runs into them.
    fn int3_lifted(&self) -> bool {
        self.active_slot()
            .map(TargetSlot::int3_lifted)
            .unwrap_or(false)
    }

    fn apply_all_breakpoints(&self) -> Result<()> {
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        let lifted = slot.int3_lifted();
        for bp in slot.breakpoints.values() {
            if bp.enabled && !lifted && matches!(bp.kind, BreakpointKind::Software) {
                write_proc_mem(via, bp.addr, &[0xCCu8])?;
            }
        }
        // DR slots are per thread.
        install_hw_all(via, slot)?;
        for tid in slot.tasks.tids() {
            if tid != via.as_raw() {
                let _ = install_hw_all(Pid::from_raw(tid), slot);
            }
        }
        Ok(())
    }

    /// Plant every software breakpoint before `tid` is single-stepped, except the one
    /// under its RIP, whose instruction the step runs. A thread at its syscall-entry stop
    /// (#636) runs the call, not the instruction at RIP (the one after the `syscall`):
    /// the step ends before it, so a breakpoint there is planted too, and the step lands
    /// on it as a hit instead of the next `continue` reporting it.
    fn apply_breakpoints_except_rip(&self, tid: Pid) -> Result<()> {
        let regs = get_user_regs(tid)?;
        let rip = regs.get("rip").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let rip = if at_syscall_entry_stop(tid.as_raw()) {
            u64::MAX
        } else {
            rip
        };
        let slot = self.active_slot()?;
        let via = slot.mem_task();
        for bp in slot.breakpoints.values() {
            if !bp.enabled || !matches!(bp.kind, BreakpointKind::Software) {
                continue;
            }
            let original = bp.original.unwrap_or(0x90);
            if bp.addr == rip {
                write_proc_mem(via, bp.addr, &[original])?;
            } else if !slot.int3_lifted() {
                write_proc_mem(via, bp.addr, &[0xCCu8])?;
            }
        }
        Ok(())
    }

    /// If a soft-BP was just hit (original restored, RIP on site), single-step
    /// one instruction then re-plant 0xCC so a following CONT does not re-trap.
    /// Returns a stop to report instead of resuming: the instruction faulted, or the
    /// process ended during the step.
    fn step_past_pending_rearm(&mut self) -> Result<Option<StopReason>> {
        let (bp_id, tid) = {
            let slot = self.active_slot_mut()?;
            match slot.pending_rearm.take() {
                Some(p) => p,
                None => return Ok(None),
            }
        };
        let pid = self.require_live_pid()?;
        let (addr, original) = {
            let slot = self.active_slot()?;
            let bp = slot
                .breakpoints
                .get(&bp_id)
                .ok_or_else(|| anyhow!("pending_rearm id {bp_id} missing"))?;
            let original = bp
                .original
                .ok_or_else(|| anyhow!("pending_rearm id {bp_id} is not a software breakpoint"))?;
            (bp.addr, original)
        };
        let via = self.active_slot()?.mem_task();
        write_proc_mem(via, addr, &[original]).map_err(|e| self.escalate_gone(e))?;
        if !self.active_slot()?.tasks.contains(tid) {
            // The thread that hit it is gone; just re-plant.
            if !self.int3_lifted() {
                write_proc_mem(via, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
            }
            return Ok(None);
        }
        // A signal queued for the thread is taken on this step, before the instruction
        // runs. The step-off must still run that instruction before int3 goes back in:
        // re-arming with RIP on `addr` makes the thread (or a handler returning there)
        // hit the same breakpoint again. So nothing is injected into the step-off;
        // a signal that stops it before the instruction ran is held (sent signals: this
        // `continue` reports it, the way `stop_other_tasks` holds one) or kept for the
        // next resume (pass-through signals), and the step is retried.
        // The exception is a fault this step-off already reported: it belongs to the
        // instruction, so it is delivered on this step.
        let tgid = pid.as_raw();
        let mut later = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .and_then(|t| match t.deliver {
                Some(d) if threads::is_fault(d) => {
                    // Delivered into a handler, the fault ends this step at the handler's
                    // entry, a ptrace notification: a resume from there injects nothing.
                    // A signal stop held since that step-off would be delivered from
                    // there, and lost (#622): queue it to the thread again with its
                    // siginfo instead, to be taken (and reported) from a stop of its own.
                    requeue_held_signal(tgid, tid, t);
                    None
                }
                _ => t.deliver.take(),
            });
        // The siginfo `later` was taken with, when a retry took it: injected from the
        // step's SIGTRAP stop it would otherwise read as the tracer's SI_USER, its
        // sender and `sigqueue` value lost (#636).
        let mut later_si: Option<SigInfo> = None;
        let policy = self.active_slot()?.signal_policy.clone();
        let petard_pid = self.active_slot()?.tasks.petard_pid;
        let siginfo_of = |tid: i32| {
            ptrace::getsiginfo(Pid::from_raw(tid))
                .ok()
                .map(SigInfo::from)
        };
        // Further signals the retries took, queued to the thread again once the
        // instruction has run: one resume injects only `later` (#561).
        let mut requeue: Vec<(Signal, Option<SigInfo>)> = Vec::new();
        let syscall = self.syscall_insn_at(addr);
        let how = if syscall {
            StepHow::ToSyscallEntry
        } else {
            StepHow::Insn
        };
        // A system call instruction's first attempt is blocked too (#636): what it would
        // take is handed back to the kernel anyway (below), and taken off the queue and
        // queued again it would go behind the signals sent after it, so two real-time
        // signals of one number would be delivered out of their order.
        let (mut end, mut watch_hit) = if syscall {
            self.step_off_blocked(tid, addr, how)?
        } else {
            self.step_off_once(tid, addr, how)?
        };
        // Each retry without a block takes one pending signal off the thread. The other
        // threads are stopped, but kernel timers (`setitimer`, `timer_create`) and other
        // processes can keep sending, so the pending set need not shrink: a 35 µs
        // ITIMER_REAL refills it faster than a step round trip (#622). So the retries
        // block every signal the instruction cannot raise itself (`step_off_block_mask`)
        // for their step: whatever arrives stays pending, in the kernel with its own
        // siginfo, and is taken on the next resume, after the instruction, as the thread
        // would have taken it a moment later anyway. The instruction then runs on the
        // first retry, unless it faults (`report_step_off_fault` keeps the original byte
        // and the re-arm pending) or a SIGSTOP (which no mask blocks) comes first.
        //
        // A system call instruction (`syscall`, `sysenter`, `int 0x80`) is stepped off
        // only up to its syscall-entry stop (PTRACE_SYSCALL), its retries blocked the
        // same way (#631). The step-off must not wait inside the call: a blocking `read`
        // would hold `continue` (and, the other threads being stopped, the whole
        // process) until it returns, for ever if a stopped thread was to end it.
        // Stepped whole, a blocked signal could not interrupt the call either (an
        // `alarm` timeout on a blocking `read` would hang it) and the mask restore
        // would undo an `rt_sigprocmask` it made; unblocked, a storm keeps it from ever
        // entering. At the entry stop the call has not run yet: the thread's own mask
        // goes back first, so the call runs under it, and what is pending interrupts it
        // (EINTR, or a restart) or is taken when it returns, as a signal arriving just
        // after entry would be. The signal the first attempt took is not held or kept
        // for later: it is injected into the blocked retry, which makes the kernel
        // queue it again with its own siginfo (sender, code, value; `ptrace_signal`
        // requeues a blocked signal) to be taken (and reported) from a stop of its own
        // after entry. It is still delivered once.
        for _ in 0..64 {
            let StepEnd::Stopped(stepped, status @ WaitStatus::Stopped(_, sig)) = end else {
                break;
            };
            if stepped != tid {
                break;
            }
            // The step's own trap ends it; a SIGTRAP the program sent (#489) is a sent
            // signal like any other.
            let si = siginfo_of(tid);
            if sig == Signal::SIGTRAP && !siginfo::is_sent_trap(si) {
                break;
            }
            // Retry only while the instruction has not run. A signal the instruction
            // raised itself (`syscall` doing `kill`) stops the thread past `addr`.
            let rip = get_user_regs(Pid::from_raw(tid))
                .ok()
                .and_then(|r| r.get("rip").and_then(|v| v.as_u64()));
            if rip != Some(addr) {
                break;
            }
            let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) else {
                break;
            };
            let report = threads::report_during_step_off(sig, si, &policy);
            let passed = !policy.stops(sig) && policy.passes(sig) && !threads::is_fault(sig);
            let blockable = syscall_step_block_mask() & sig.mask_bit() != 0;
            if sig == Signal::SIGSTOP {
                // Never delivered: a SIGSTOP of Petard's own was absorbed by the step. One
                // someone else sent (#622) is held, to be reported and kept by `detach`
                // as #614 keeps one, and the step goes on; a second one while another
                // stop is held goes back to the thread with its sender, still foreign.
                if !threads::is_foreign_sigstop(si, petard_pid) {
                    break;
                }
                if t.held.is_none() {
                    t.hold(status);
                } else {
                    requeue.push((sig, si));
                }
            } else if syscall && blockable && (report || passed) {
                // Back to the kernel with its siginfo (see above): this stop is its
                // delivery stop, so the injection keeps that siginfo.
                t.deliver = Some(sig);
            } else if syscall && threads::is_fault(sig) && siginfo::is_sent(si) {
                // A SIGSEGV / SIGBUS (...) another process sent (#636) is not the fault
                // of the instruction, which has not run. Delivered here, into a handler,
                // it would end the step-off at the handler's first system call (its
                // `rt_sigreturn`), and the handler's return would run into int3 again:
                // the hit reported twice for one execution. It goes back to the kernel
                // like the signals above, blocked for the retry only
                // (`step_off_blocked`): up to the syscall-entry stop the instruction
                // raises no fault, so the block cannot turn one of its own into a reset
                // of the handler. It is taken (and reported) once the call returns.
                t.deliver = Some(sig);
            } else if report && t.held.is_none() {
                t.hold(status);
            } else if !policy.stops(sig) && !policy.passes(sig) && !threads::is_fault(sig) {
                // Dropped (`pass: false`), as a `continue` drops it.
            } else if report || (!policy.stops(sig) && !threads::is_fault(sig)) {
                // A pass-through signal, or a second one to report while the first is
                // held. Stopping the retries here would re-arm int3 under the thread,
                // still on `addr`: the next resume would report this hit again (#561).
                // The first pass-through one is delivered on the next resume; the rest
                // go back to the thread. Each was sent anew after the one before was
                // taken, so a repeat is a send of its own.
                if !policy.stops(sig) && later.is_none() {
                    later = Some(sig);
                    later_si = si;
                } else {
                    requeue.push((sig, si));
                }
            } else {
                // A fault from the instruction itself would recur on every retry.
                break;
            }
            (end, watch_hit) = self.step_off_blocked(tid, addr, how)?;
        }
        // A resume from a syscall stop cannot inject a signal with its siginfo (the
        // kernel sends it anew as SI_KERNEL): one still kept is queued again instead.
        if matches!(end, StepEnd::Stopped(_, WaitStatus::PtraceSyscall(_))) {
            if let Some(sig) = later.take() {
                requeue.push((sig, later_si.take()));
            }
        }
        for (sig, si) in requeue {
            requeue_signal_with(tgid, tid, sig, si);
        }
        let status = match end {
            // A worker's exec (#541): the old image went with the breakpoint, which
            // `rebind_breakpoints_at_exec` planted again in the new one if it could. The
            // leader, current now, stopped one instruction into the new image.
            StepEnd::Stopped(stepped, _) if stepped != tid => return Ok(None),
            StepEnd::Stopped(_, status) => status,
            StepEnd::LeaderExited => {
                self.note_lone_exit(tid);
                WaitStatus::StillAlive
            }
            other => return self.step_end_reason(pid, other),
        };
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if self.group_dying_after(tid, status) {
                    return Ok(Some(self.reap_dying_group(pid, status)));
                }
                self.note_lone_exit(tid);
            }
            WaitStatus::Stopped(_, sig) if threads::is_fault(sig) => {
                return self.report_step_off_fault(bp_id, tid, addr, later, later_si, status);
            }
            WaitStatus::Stopped(_, sig) => {
                // A signal raised by the stepped instruction itself: a sent one is
                // reported, anything else is delivered on resume.
                let si = siginfo_of(tid);
                let petard_pid = self.active_slot()?.tasks.petard_pid;
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    // A SIGSTOP someone else sent is reported too (#614), not lost.
                    let report = threads::report_during_step_off(sig, si, &policy)
                        || threads::is_foreign_sigstop(si, petard_pid);
                    if report && t.held.is_none() {
                        t.hold(status);
                    } else if let Some(d) =
                        threads::deliverable(sig, si).filter(|&d| policy.passes(d))
                    {
                        // One resume injects one signal: an earlier pass-through one
                        // is queued to the thread again rather than lost (#617).
                        if let Some(prev) = later.replace(d).filter(|&p| p != d) {
                            requeue_signal_with(pid.as_raw(), tid, prev, later_si);
                        }
                        later_si = si;
                    }
                }
            }
            _ => {}
        }
        if let Some(d) = later {
            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                t.deliver = Some(d);
                // The resume's `restore_siginfo` puts it back.
                if let Some(si) = later_si.filter(|si| si.signo() == d.as_i32()) {
                    t.siginfo = Some(si);
                }
            }
        }
        // The step ended in an exit stop to report (#490): `exit_group`, the delivered
        // fatal fault, or the thread's own exit. The other threads may be on their way
        // out of their stops, so re-plant through the stepped thread, the one task
        // known to be stopped, and report the exit stop instead of resuming past it.
        let exit_stop = matches!(
            status,
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT)
        );
        let via = if exit_stop {
            Pid::from_raw(tid)
        } else {
            self.active_slot()?.mem_task()
        };
        if let Ok(slot) = self.active_slot_mut() {
            let lifted = slot.int3_lifted();
            if let Some(bp) = slot.breakpoints.get_mut(&bp_id) {
                bp.enabled = true;
                // A thread that ran `exit_group` took the whole process with it.
                if !lifted {
                    if let Err(e) = write_proc_mem(via, bp.addr, &[0xCCu8]) {
                        if exit_stop {
                            tracing::warn!(addr = bp.addr, "re-plant at an exit stop: {e:#}");
                        } else if is_esrch_anyhow(&e) {
                            return Ok(Some(self.reap_dying_group(pid, status)));
                        } else {
                            return Err(self.escalate_gone(e));
                        }
                    }
                }
            }
        }
        self.sync_ir_breakpoints();
        // The stepped instruction met a data watchpoint's condition (#598): that is the
        // stop to report, in place of the resume. The step-off is complete and int3 is
        // back, so the next resume runs on normally.
        if exit_stop || watch_hit {
            return self.report_task_stop(tid, status).map(Some);
        }
        Ok(None)
    }

    /// One step of `tid` over the original instruction restored at `addr` (a step-off).
    /// A hardware execute breakpoint on `addr` fires before that instruction runs: the
    /// step would end in its SIGTRAP (DR6 B<n> without BS) with RIP still on `addr`, and
    /// int3 would go back under the thread (#578). Its DR7 enable bits are masked on
    /// `tid` for the step; that trip was already reported (or merged into this stop).
    ///
    /// The step's own trap is consumed here, so its DR6 is too (#598): left set, a B<n>
    /// bit would classify the next int3 trap (which does not touch DR6) as that slot's
    /// stop. DR6 is cleared, except when the stepped instruction tripped an enabled data
    /// watchpoint: then only that slot's bits are kept, and the second value is true,
    /// for `report_task_stop` to report that hit.
    fn step_off_once(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<(StepEnd, bool)> {
        let end = self.step_off_masked(tid, addr, how)?;
        let watch_hit = match &end {
            StepEnd::Stopped(stepped, WaitStatus::Stopped(_, sig)) if *stepped == tid => {
                let tp = Pid::from_raw(tid);
                let watch = self.active_slot().map_or(0, TargetSlot::watch_dr6_bits);
                match peek_debug_reg(tp, 6) {
                    Ok(dr6) => {
                        let mut keep = if *sig == Signal::SIGTRAP {
                            dr6 & watch
                        } else {
                            0
                        };
                        // With the watch hit, an execute breakpoint where the step
                        // ended, should the trap name it too: the kernel then set RF,
                        // so this is its only trip (#607).
                        if keep != 0 {
                            let rip = get_user_regs(tp)
                                .ok()
                                .and_then(|r| r.get("rip").and_then(Value::as_u64));
                            let exec = rip.map_or(0, |rip| {
                                self.active_slot().map_or(0, |s| s.hw_exec_dr6_bits_at(rip))
                            });
                            keep |= dr6 & exec;
                        }
                        if dr6 & (DR6_B0_B3 | DR6_BS) != keep {
                            let _ = poke_debug_reg(tp, 6, keep);
                        }
                        keep != 0
                    }
                    Err(_) => false,
                }
            }
            _ => false,
        };
        Ok((end, watch_hit))
    }

    /// `step_off_once` with every signal in `step_off_block_mask` blocked on `tid` for
    /// the step, its own mask put back as soon as it stops (#622). Unblocked if the
    /// mask cannot be read or set. To a syscall-entry stop, SIGTRAP and SIGSYS are
    /// blocked too (`syscall_step_block_mask`).
    fn step_off_blocked(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<(StepEnd, bool)> {
        let Ok(mask) = sigmask_of(tid) else {
            return self.step_off_once(tid, addr, how);
        };
        let block = match how {
            StepHow::Insn => step_off_block_mask(),
            // A sent fault injected into this retry from its own delivery stop (#636) is
            // blocked for it too, to be queued again with its siginfo. A fault of the
            // instruction's own never is: blocked, it would reset the handler.
            StepHow::ToSyscallEntry => {
                let sent = |d: Signal| {
                    let si = ptrace::getsiginfo(Pid::from_raw(tid))
                        .ok()
                        .map(SigInfo::from);
                    si.is_some_and(|si| si.signo() == d.as_i32()) && siginfo::is_sent(si)
                };
                let fault = self
                    .active_slot()?
                    .tasks
                    .get(tid)
                    .and_then(|t| t.deliver)
                    .filter(|&d| threads::is_fault(d) && sent(d));
                syscall_step_block_mask() | fault.map_or(0, Signal::mask_bit)
            }
        };
        let blocked = set_sigmask(tid, mask | block).is_ok();
        let out = self.step_off_once(tid, addr, how);
        // The step ends in a ptrace stop of `tid`, its exit stop or its death; only the
        // last refuses the write, and then nothing is left to restore.
        if blocked {
            if let Err(e) = set_sigmask(tid, mask) {
                tracing::debug!(tid, "step-off: signal mask not restored: {e:#}");
            }
        }
        out
    }

    /// `step_off_once` without the DR6 bookkeeping: the step with the hardware execute
    /// breakpoints on `addr` masked.
    fn step_off_masked(&mut self, tid: i32, addr: u64, how: StepHow) -> Result<StepEnd> {
        let mask = self.active_slot()?.hw_exec_enables_at(addr);
        if mask == 0 {
            return self.step_task(tid, how);
        }
        let tp = Pid::from_raw(tid);
        let masked = match peek_debug_reg(tp, 7) {
            Ok(dr7) if dr7 & mask != 0 => match poke_debug_reg(tp, 7, dr7 & !mask) {
                Ok(()) => dr7 & mask,
                Err(e) => {
                    tracing::warn!(tid, addr, "step-off: could not mask DR7: {e:#}");
                    0
                }
            },
            _ => 0,
        };
        let end = self.step_task(tid, how);
        // Re-enable the slots still on `addr`: the thread may have ended, or exec'd
        // (which drops its debug registers; the breakpoints were re-planted or removed).
        let still = self.active_slot().map_or(0, |s| s.hw_exec_enables_at(addr));
        let restore = masked & still;
        if restore != 0 {
            if let Ok(dr7) = peek_debug_reg(tp, 7) {
                let _ = poke_debug_reg(tp, 7, dr7 | restore);
            }
        }
        end
    }

    /// A thread of `pid` ended with `status` while the others were stopped, and the
    /// process is going down with it (fatal signal, `exit_group`): reap every thread,
    /// the leader last (its end is only reported once the others are reaped), and
    /// report how the process ended.
    fn reap_dying_group(&mut self, pid: Pid, status: WaitStatus) -> StopReason {
        // Another thread already made the process's exit stop (#490) while this one
        // was being stepped: report that stop; the next resume finishes the exit.
        if let Some(reason) = self.report_held_process_exit(status) {
            return reason;
        }
        let others: Vec<i32> = self
            .active_slot()
            .map(|s| s.tasks.tids())
            .unwrap_or_default()
            .into_iter()
            .filter(|t| *t != pid.as_raw())
            .collect();
        for tid in others {
            reap_killed(Pid::from_raw(tid));
        }
        let leader_traced = self.active_slot().is_ok_and(|s| s.tasks.leader_traced());
        let leader_status = leader_traced.then(|| reap_killed(pid)).flatten();
        let leader_status = leader_status.unwrap_or(match status {
            WaitStatus::Signaled(_, sig, core) => WaitStatus::Signaled(pid, sig, core),
            WaitStatus::Exited(_, code) => WaitStatus::Exited(pid, code),
            _ => WaitStatus::Signaled(pid, Signal::SIGKILL, false),
        });
        self.process_gone_reason(leader_status)
    }

    /// The held exit stop that ends the process, if a thread made it: reported now, with
    /// the thread whose death `status` is (not the leader) dropped from the table.
    fn report_held_process_exit(&mut self, status: WaitStatus) -> Option<StopReason> {
        let slot = self.active_slot_mut().ok()?;
        let leader = slot.pid.as_raw();
        let tid = slot.tasks.held_process_exit()?;
        if let WaitStatus::Exited(dead, _) | WaitStatus::Signaled(dead, _, _) = status {
            if dead.as_raw() != leader && dead.as_raw() != tid {
                slot.tasks.remove(dead.as_raw());
            }
        }
        let held = slot.tasks.get_mut(tid)?.held.take()?;
        self.report_task_stop(tid, held).ok()
    }

    /// The step-off of breakpoint `bp_id` stopped thread `tid` with a fault: report it
    /// as a signal stop, delivered on the next resume. A fault before the instruction
    /// ran (RIP still on `addr`) keeps the original byte in place and the re-arm
    /// pending, so the instruction re-executes intact; otherwise int3 goes back now.
    fn report_step_off_fault(
        &mut self,
        bp_id: u64,
        tid: i32,
        addr: u64,
        later: Option<Signal>,
        later_si: Option<SigInfo>,
        status: WaitStatus,
    ) -> Result<Option<StopReason>> {
        let pid = self.require_live_pid()?;
        let rip = get_user_regs(Pid::from_raw(tid))
            .ok()
            .and_then(|r| r.get("rip").and_then(|v| v.as_u64()));
        let instruction_ran = rip != Some(addr);
        // `deliver` holds the fault now. Queue the pass-through signal the step-off took
        // again: the thread takes it after the fault (a resume from the stop at a
        // handler's entry cannot inject it).
        if let Some(sig) = later {
            requeue_signal_with(pid.as_raw(), tid, sig, later_si);
        }
        let slot = self.active_slot_mut()?;
        if !instruction_ran {
            slot.pending_rearm = Some((bp_id, tid));
        }
        let rearm = instruction_ran
            && slot
                .breakpoints
                .get_mut(&bp_id)
                .map(|bp| bp.enabled = true)
                .is_some();
        // While a vfork child shares the memory, `end_vfork` plants it.
        if rearm && !slot.int3_lifted() {
            write_proc_mem(slot.mem_task(), addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
        }
        self.sync_ir_breakpoints();
        self.report_task_stop(tid, status).map(Some)
    }

    /// Thread the agent inspects (registers, backtrace, step): the one that caused the
    /// last stop, or the one picked with `select_thread`.
    fn current_tid(&self) -> Result<Pid> {
        Ok(Pid::from_raw(self.active_slot()?.tasks.current))
    }

    /// Resume every stopped task of the active target, delivering pending real signals.
    /// The leader goes last: once it runs it may `exit_group` straight away, and every
    /// thread still stopped then is killed before it is resumed.
    fn resume_all_tasks(&mut self) -> Result<()> {
        let leader = self.active_slot()?.pid.as_raw();
        let mut tids = self.active_slot()?.tasks.tids();
        // Stable sort on a bool key: `false` (every other thread) before `true` (the
        // leader), the others keeping their order.
        tids.sort_by_key(|tid| *tid == leader);
        for tid in tids {
            if self
                .active_slot()?
                .tasks
                .get(tid)
                .is_some_and(|t| t.stopped)
            {
                self.resume_task(tid)?;
            }
        }
        Ok(())
    }

    /// Before `tid` resumes: remember the call its stop interrupted with
    /// `-ERESTART_RESTARTBLOCK`, so a later stop inside `restart_syscall` can name it.
    fn note_restart_block(&mut self, tid: i32) {
        let regs = read_user_regs(Pid::from_raw(tid)).ok();
        // Only a stop inside a call reads code (its ABI); the other resumes skip that.
        let shadow = regs
            .filter(|r| syscalls::may_be_interrupted(&sys_regs(r)))
            .map(|_| self.breakpoint_shadow())
            .unwrap_or_default();
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        let Some(task) = slot.tasks.get_mut(tid) else {
            return;
        };
        task.restart_block = regs.and_then(|regs| {
            let interrupted =
                interrupted_syscall_of(tid, &regs, task.restart_block.as_ref(), &shadow);
            syscalls::restart_block_after_resume(interrupted.as_ref())
        });
    }

    fn resume_task(&mut self, tid: i32) -> Result<()> {
        self.note_restart_block(tid);
        let sig = {
            let task = self
                .active_slot_mut()?
                .tasks
                .get_mut(tid)
                .ok_or_else(|| anyhow!("unknown thread {tid}"))?;
            task.stopped = false;
            task.wchan_before_stop = None;
            let si = task.siginfo.take();
            task.signal_pc = None;
            task.resumes += 1;
            let sig = task.take_resume_signal();
            if let Some(sig) = sig {
                restore_siginfo(tid, sig, si);
            }
            sig
        };
        match signals::cont(Pid::from_raw(tid), sig) {
            Ok(()) => Ok(()),
            // The thread was killed (another thread ran `exit_group`, or a fatal signal)
            // while in its ptrace stop. It is not gone: it becomes a zombie only we can
            // reap, and the leader's exit is not reported until it is. Keep it as running
            // so `wait_any_task` reaps it; that wait drops a non-leader on ECHILD if it
            // really is gone (ECHILD on the leader is an error).
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(anyhow!("PTRACE_CONT {tid}: {e}")),
        }
    }

    /// Wait until any running task of the active target reports. Each task is polled
    /// with a non-blocking `__WALL` wait: a blocking wait on one task would never see
    /// the others (and would deadlock on a leader whose threads are unreaped zombies).
    /// Returns `None` once `deadline` has passed with no report.
    fn wait_any_task(&mut self, deadline: Option<Instant>) -> Result<Option<(i32, WaitStatus)>> {
        let mut nap = Duration::from_micros(100);
        let mut idle_since = None;
        loop {
            let slot = self.active_slot()?;
            let leader = slot.pid.as_raw();
            let running = slot.tasks.running();
            if running.is_empty() {
                // Only an untraced leader's pid is left to poll, for the exec of a
                // worker that took it over (`poll_untraced_leader`): that report comes
                // at once, or never.
                let since = *idle_since.get_or_insert_with(Instant::now);
                if slot.tasks.leader_traced() || since.elapsed() >= UNTRACED_LEADER_LIMIT {
                    bail!("internal: no running thread to wait for");
                }
            }
            if let Some(status) = self.poll_untraced_leader()? {
                self.last_stop_at = (threads::monotonic_ns(), false);
                return Ok(Some((leader, status)));
            }
            for tid in running {
                match waitpid(
                    Pid::from_raw(tid),
                    Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
                ) {
                    Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                    Ok(status) => {
                        self.last_stop_at = (threads::monotonic_ns(), false);
                        if !matches!(status, WaitStatus::Exited(..) | WaitStatus::Signaled(..)) {
                            if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                                t.stopped = true;
                            }
                        }
                        return Ok(Some((tid, status)));
                    }
                    Err(Errno::ECHILD) if tid != leader => {
                        self.active_slot_mut()?.tasks.remove(tid);
                    }
                    Err(e) => return Err(anyhow!("waitpid {tid}: {e} (ESRCH)")),
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            wait_abandoned()?;
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(5));
        }
    }

    /// Handle one report from a running target. Thread births and exits, forks, execs,
    /// start-up SIGSTOPs, stale SIGSTOPs and pass-through signals are absorbed (the task
    /// is resumed and `None` returned); anything the agent must see is returned.
    fn absorb_task_event(&mut self, tid: i32, status: WaitStatus) -> Result<Option<TaskStop>> {
        let leader = self.active_slot()?.pid.as_raw();
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if let Some(end) = self.process_end(tid, status) {
                    return Ok(Some(TaskStop::Gone(end)));
                }
                self.note_thread_death(tid, status)?;
                Ok(None)
            }
            WaitStatus::PtraceEvent(_, _, event) => {
                if self.track_ptrace_event(tid, event) {
                    return Ok(Some(TaskStop::Exiting(tid)));
                }
                self.resume_task(tid)?;
                Ok(None)
            }
            WaitStatus::PtraceSyscall(_) => {
                self.resume_task(tid)?;
                Ok(None)
            }
            WaitStatus::Stopped(_, sig) => {
                let (initial, ours) = self
                    .active_slot()?
                    .tasks
                    .get(tid)
                    .map(|t| (t.awaiting_initial_stop, t.sigstop_pending))
                    .unwrap_or((false, false));
                if sig == Signal::SIGSTOP && initial {
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        t.awaiting_initial_stop = false;
                    }
                    self.install_hw_on(tid);
                    self.resume_task(tid)?;
                    return Ok(None);
                }
                if sig == Signal::SIGSTOP && ours {
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        t.sigstop_pending = false;
                    }
                    // Someone else's SIGSTOP that ours merged into (#614) is reported.
                    if !self.merged_sigstop_is_foreign(tid)? {
                        self.resume_task(tid)?;
                        return Ok(None);
                    }
                }
                if sig == Signal::SIGSTOP {
                    return match self.gate.on_stop(leader, true) {
                        StopDisposition::Interrupted => Ok(Some(TaskStop::Interrupted(tid))),
                        StopDisposition::Stale => {
                            self.resume_task(tid)?;
                            Ok(None)
                        }
                        StopDisposition::Normal => Ok(Some(TaskStop::Stopped(tid, status))),
                    };
                }
                // `signal_policy` stop=false: passed through (or dropped, pass=false)
                // without a stop. SIGTRAP always stops.
                let policy = self.active_slot()?.signal_policy.get(sig);
                if !policy.stop {
                    if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        if policy.pass {
                            t.deliver = Some(sig);
                        }
                    }
                    self.resume_task(tid)?;
                    return Ok(None);
                }
                self.gate.on_stop(leader, false);
                Ok(Some(TaskStop::Stopped(tid, status)))
            }
            _ => Ok(None),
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

    /// `tid` is in its PTRACE_EVENT_EXIT stop. Works out whether this exit ends the
    /// whole process: a fatal signal (the exit status says so), `exit_group` (the
    /// syscall the task is in), or the last live thread leaving. A thread in plain
    /// `exit` ends alone (`pthread_exit`, the leader's included: it stays a zombie);
    /// any other exit is a thread killed by another's `exit_group` (that thread makes
    /// the process stop) or by an `execve` in another thread (no process exit at all).
    /// Only the first exit that ends the process is the `exiting` stop. Returns true
    /// when `stop_at_exit` asks to report this one.
    ///
    /// The syscall numbers follow the ABI the thread entered the kernel with (#556): an
    /// ia32 task, or a 64-bit one using `int 0x80`, ends with `exit_group` 252 / `exit` 1.
    fn note_exit_stop(&mut self, tid: i32) -> bool {
        let tp = Pid::from_raw(tid);
        let status = ptrace::getevent(tp).map(|v| v as i32).unwrap_or(0);
        let shadow = self.breakpoint_shadow();
        let syscall = read_user_regs(tp).ok().map(|r| {
            let (abi, _) = syscall_stop_abi(tid, r.rip, &shadow);
            let (exit, exit_group) = match abi {
                Abi::X86_64 => (libc::SYS_exit, libc::SYS_exit_group),
                Abi::I386 => (1, 252),
            };
            match r.orig_rax as i64 {
                nr if nr == exit_group => ExitSyscall::Group,
                nr if nr == exit => ExitSyscall::Thread,
                _ => ExitSyscall::Other,
            }
        });
        let Ok(slot) = self.active_slot_mut() else {
            return false;
        };
        let last_thread = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|t| *t != tid)
            .all(|t| slot.tasks.get(t).is_some_and(|x| x.exit_seen));
        let signaled = libc::WIFSIGNALED(status);
        let ends_process = signaled || syscall == Some(ExitSyscall::Group) || last_thread;
        let own_exit = syscall == Some(ExitSyscall::Thread);
        let group_exit = ends_process && !slot.process_exit_claimed;
        // A thread that is last only because another's exit_group already ended the
        // process (claimed) was killed by it: no stop of its own (#556).
        let report = match slot.stop_at_exit {
            StopAtExit::Process => group_exit,
            StopAtExit::Threads => group_exit || own_exit || signaled,
            StopAtExit::Never => false,
        };
        if report && group_exit {
            slot.process_exit_claimed = true;
        }
        // A fatal signal or `exit_group` killed every other thread before this exit
        // stop (#540). SIGKILL is left out: on older kernels an `execve` in another
        // thread kills with it, and that process goes on.
        let kill = if signaled && libc::WTERMSIG(status) != libc::SIGKILL {
            Signal::try_from(libc::WTERMSIG(status))
                .ok()
                .map(|sig| WaitStatus::Signaled(tp, sig, false))
        } else if syscall == Some(ExitSyscall::Group) {
            Some(WaitStatus::Exited(tp, libc::WEXITSTATUS(status)))
        } else {
            None
        };
        if let Some(kill) = kill {
            slot.tasks.note_group_killed(kill);
        }
        if let Some(t) = slot.tasks.get_mut(tid) {
            // An exiting task never takes a SIGSTOP we queued.
            t.sigstop_pending = false;
            t.exit_seen = true;
            t.group_exit = report && group_exit;
        }
        report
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

    /// SIGSTOP every other running task and wait until each is in a ptrace stop. A task
    /// that stops for another reason first (a breakpoint in a second thread) keeps that
    /// stop in `held`. Returns the leader's exit status if the process died meanwhile.
    /// With `deadline`, gives up then and leaves the threads that have not stopped
    /// running (with their SIGSTOP pending); the caller checks `tasks.all_stopped()`.
    fn stop_other_tasks(
        &mut self,
        except: i32,
        deadline: Option<Instant>,
    ) -> Result<Option<WaitStatus>> {
        let leader = self.active_slot()?.pid.as_raw();
        // A task dying past its exit stop takes no SIGSTOP: it is neither signalled
        // nor waited for here, and `wait_any_task` reaps it later.
        let to_signal: Vec<i32> = {
            let tasks = &self.active_slot()?.tasks;
            tasks
                .stoppable()
                .into_iter()
                .filter(|tid| {
                    *tid != except
                        && tasks
                            .get(*tid)
                            .is_some_and(|t| !t.awaiting_initial_stop && !t.sigstop_pending)
                })
                .collect()
        };
        for tid in to_signal {
            let wchan = read_wchan(leader, tid);
            let r = unsafe { libc::syscall(libc::SYS_tgkill, leader, tid, libc::SIGSTOP) };
            let failed = (r != 0).then(Errno::last);
            let slot = self.active_slot_mut()?;
            match failed {
                None => {
                    if let Some(t) = slot.tasks.get_mut(tid) {
                        t.sigstop_pending = true;
                        t.wchan_before_stop = wchan;
                    }
                }
                // Exiting: it stays running, so the wait below reaps it (or drops it on
                // ECHILD). Dropping it unreaped would hide the leader's exit.
                Some(Errno::ESRCH) => {}
                Some(_) => slot.tasks.remove(tid),
            }
        }
        let mut nap = Duration::from_micros(50);
        loop {
            // Every task is polled, `except` and those already stopped included: a thread
            // killed in its ptrace stop by another's `exit_group` or `execve` stops again
            // at its exit or dies, and the leader's end (or the exec) waits for it.
            if let Some(Collected::Gone(gone)) = self.collect_reports(None)? {
                return Ok(Some(gone));
            }
            let waiting = self
                .active_slot()?
                .tasks
                .stoppable()
                .into_iter()
                .any(|tid| tid != except);
            if !waiting {
                return Ok(None);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            wait_abandoned()?;
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(2));
        }
    }

    /// Program every enabled hardware breakpoint and watchpoint into one task's DR slots
    /// (debug registers are per thread; new threads start without them).
    fn install_hw_on(&self, tid: i32) {
        let Ok(slot) = self.active_slot() else {
            return;
        };
        let t = Pid::from_raw(tid);
        for bp in slot.breakpoints.values().filter(|b| b.enabled) {
            let Some(hw) = bp.hw_slot else { continue };
            let rw_len = match bp.kind {
                BreakpointKind::Watch { rw, len } => dr7_rw_len(Some((rw, len))).unwrap_or(0),
                _ => 0,
            };
            let _ = install_hw_slot(t, hw, bp.addr, rw_len);
        }
    }

    /// Single-step one task while the others stay stopped. Bookkeeping stops (a clone
    /// during the step, an exec, our own stale SIGSTOP) re-issue the step. Once a worker
    /// execs, the leader's pid names it (`StepEnd::Stopped` says which tid stopped).
    fn single_step_task(&mut self, tid: i32) -> Result<StepEnd> {
        self.step_task(tid, StepHow::Insn)
    }

    /// `single_step_task`, or with `StepHow::ToSyscallEntry` a PTRACE_SYSCALL that ends
    /// at the next syscall-entry stop (its `WaitStatus::PtraceSyscall`).
    fn step_task(&mut self, tid: i32, how: StepHow) -> Result<StepEnd> {
        let leader = self.active_slot()?.pid.as_raw();
        self.note_restart_block(tid);
        let deliver = self.active_slot_mut()?.tasks.get_mut(tid).and_then(|task| {
            task.wchan_before_stop = None;
            let si = task.siginfo.take();
            task.signal_pc = None;
            task.resumes += 1;
            let sig = task.take_resume_signal()?;
            restore_siginfo(tid, sig, si);
            Some(sig)
        });
        let mut tid = tid;
        self.ptrace_step(tid, deliver, how)?;
        loop {
            let status = match self.wait_step(tid)? {
                StepEnd::Stopped(_, status) => status,
                // The worker's exec is absorbed as `continue` absorbs one; the leader's
                // tid now names it, and it steps on in the new image as the leader would.
                StepEnd::Exec(new_tid) => {
                    tid = new_tid;
                    self.ptrace_step(tid, None, how)?;
                    continue;
                }
                end => return Ok(end),
            };
            match status {
                // The step ran `exit_group` (or the thread's own exit): its exit stop.
                WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                    if self.track_ptrace_event(tid, libc::PTRACE_EVENT_EXIT) {
                        return Ok(StepEnd::Stopped(tid, status));
                    }
                    // Another thread's exit stop already ends the process (#582). Stepped
                    // on, this one becomes a zombie that is only reaped after that thread:
                    // it stays in its exit stop and the held one is reported.
                    if self.active_slot()?.tasks.held_process_exit().is_some() {
                        return Ok(StepEnd::HeldExit);
                    }
                }
                WaitStatus::PtraceEvent(_, _, event) => {
                    self.track_ptrace_event(tid, event);
                }
                WaitStatus::PtraceSyscall(_) if how == StepHow::ToSyscallEntry => {
                    return Ok(StepEnd::Stopped(tid, status));
                }
                WaitStatus::PtraceSyscall(_) => {}
                WaitStatus::Stopped(_, Signal::SIGSTOP)
                    if self
                        .active_slot()?
                        .tasks
                        .get(tid)
                        .is_some_and(|x| x.sigstop_pending) =>
                {
                    if let Some(x) = self.active_slot_mut()?.tasks.get_mut(tid) {
                        x.sigstop_pending = false;
                    }
                    // Someone else's SIGSTOP that ours merged into (#614) ends the step.
                    if self.merged_sigstop_is_foreign(tid)? {
                        return Ok(StepEnd::Stopped(tid, status));
                    }
                }
                WaitStatus::Stopped(_, Signal::SIGSTOP)
                    if self.gate.on_stop(leader, true) == StopDisposition::Stale => {}
                other => return Ok(StepEnd::Stopped(tid, other)),
            }
            self.ptrace_step(tid, None, how)?;
        }
    }

    /// PTRACE_SINGLESTEP (PTRACE_SYSCALL for `StepHow::ToSyscallEntry`). A task killed
    /// in its stop (SIGKILL: an external one, or another thread's `exit_group` or
    /// `execve`) refuses it with ESRCH; its exit stop or death is then what the wait
    /// sees.
    fn ptrace_step(&mut self, tid: i32, sig: Option<Signal>, how: StepHow) -> Result<()> {
        let (done, what) = match how {
            StepHow::Insn => (signals::step(Pid::from_raw(tid), sig), "PTRACE_SINGLESTEP"),
            StepHow::ToSyscallEntry => {
                (signals::syscall(Pid::from_raw(tid), sig), "PTRACE_SYSCALL")
            }
        };
        match done {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(self.escalate_gone(anyhow!("{what}: {e}"))),
        }
    }

    /// Wait for the stepped thread `tid` to report. Not a blocking wait on `tid` alone:
    /// every other task is polled too (`collect_reports`), stopped or not. A step that
    /// runs `exit_group` kills them, and the leader's end is only reported once they are
    /// reaped; one that runs `execve` waits in `de_thread` until they are; a thread a
    /// timed-out `continue` left running (#541) dies with them.
    ///
    /// A worker's `execve` takes over the leader's pid (its own tid is gone, ECHILD): the
    /// leader's PTRACE_EVENT_EXEC is the step's stop, under the leader's tid.
    fn wait_step(&mut self, tid: i32) -> Result<StepEnd> {
        let leader = self.active_slot()?.pid.as_raw();
        let mut nap = Duration::from_micros(5);
        loop {
            // Sampled before the polls below, so a thread that stops again meanwhile is
            // seen by them rather than taken for one that never left its stop.
            let zombie_leader = tid == leader && self.leader_zombie_beside_stopped_threads();
            match waitpid(
                Pid::from_raw(tid),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
            ) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
                Ok(s @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) if tid == leader => {
                    return Ok(StepEnd::Gone(s));
                }
                Ok(s) => return Ok(StepEnd::Stopped(tid, s)),
                Err(Errno::ECHILD) if tid != leader => {}
                Err(e) => return Err(self.escalate_gone(anyhow!("waitpid {tid}: {e}"))),
            }
            match self.collect_reports(Some(tid))? {
                Some(Collected::Gone(status)) => return Ok(StepEnd::Gone(status)),
                Some(Collected::Exec) if tid != leader => return Ok(StepEnd::Exec(leader)),
                _ => {}
            }
            // A zombie leader is only reaped once every other thread is: while those sit
            // in their stops nothing more comes from it until the next resume. Another
            // thread holds the process's exit stop (#582), or the leader ended alone.
            if zombie_leader {
                if self.active_slot()?.tasks.held_process_exit().is_some() {
                    return Ok(StepEnd::HeldExit);
                }
                if self.leader_zombie_beside_stopped_threads() {
                    return Ok(StepEnd::LeaderExited);
                }
            }
            wait_abandoned()?;
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(1));
        }
    }

    /// Poll every task but `skip` once and take what it reported while the target is
    /// meant to be all-stopped (`absorb_bystander`). Reaped threads leave the table.
    /// Returns the leader's end, or the leader's PTRACE_EVENT_EXEC (its stop is kept).
    fn collect_reports(&mut self, skip: Option<i32>) -> Result<Option<Collected>> {
        if let Some(status) = self.poll_untraced_leader()? {
            let leader = self.active_slot()?.pid.as_raw();
            if let Some(collected) = self.absorb_bystander(leader, status)? {
                return Ok(Some(collected));
            }
        }
        let slot = self.active_slot()?;
        let leader = slot.pid.as_raw();
        let tids: Vec<i32> = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|tid| Some(*tid) != skip)
            .collect();
        for tid in tids {
            let status = match waitpid(
                Pid::from_raw(tid),
                Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG),
            ) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => continue,
                Ok(s) => s,
                Err(Errno::ECHILD) if tid != leader => {
                    self.active_slot_mut()?.tasks.remove(tid);
                    continue;
                }
                Err(e) => bail!("waitpid leader {tid}: {e}"),
            };
            if let Some(collected) = self.absorb_bystander(tid, status)? {
                return Ok(Some(collected));
            }
        }
        self.note_silent_deaths(skip)?;
        Ok(None)
    }

    /// A thread the group's kill (a fatal signal, `exit_group`) took while it ran can
    /// become a zombie without an exit stop: with the kill's SIGKILL pending, the kernel
    /// skips its `PTRACE_EVENT_EXIT` stop. It never stops again, so it counts as dying,
    /// as if resumed from its exit stop, and nothing waits for it to take a SIGSTOP
    /// (#589). A zombie leader is reaped once the others are.
    fn note_silent_deaths(&mut self, skip: Option<i32>) -> Result<()> {
        let tasks = &mut self.active_slot_mut()?.tasks;
        for tid in tasks.tids() {
            if Some(tid) == skip {
                continue;
            }
            let Some(t) = tasks.get_mut(tid) else {
                continue;
            };
            if !t.stopped && !t.exit_seen && matches!(task_state(tid), Some('Z' | 'X')) {
                t.exit_seen = true;
                t.sigstop_pending = false;
            }
        }
        Ok(())
    }

    /// `tid` reported `status` while another thread's stop is being taken or stepped.
    /// Deaths are reaped. An exit stop (a thread killed in its stop by `exit_group`, a
    /// fatal signal or another thread's `execve`) is held if `stop_at_exit` asks for it
    /// and any held signal stop is dropped as stale (#540); otherwise the thread is let
    /// go at once: `de_thread` and the leader's end both wait for it (#575). Any other
    /// stop leaves the task stopped, a real signal held for the next `continue`.
    fn absorb_bystander(&mut self, tid: i32, status: WaitStatus) -> Result<Option<Collected>> {
        let leader = self.active_slot()?.pid.as_raw();
        match status {
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                if let Some(end) = self.process_end(tid, status) {
                    return Ok(Some(Collected::Gone(end)));
                }
                self.note_thread_death(tid, status)?;
                return Ok(None);
            }
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                let report = self.track_ptrace_event(tid, libc::PTRACE_EVENT_EXIT);
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    t.stopped = true;
                    t.drop_held_signal_stop();
                    if report && t.held.is_none() {
                        t.hold(status);
                    }
                }
                if !report {
                    self.let_exit(tid);
                }
                return Ok(None);
            }
            WaitStatus::PtraceEvent(_, _, event) => {
                self.track_ptrace_event(tid, event);
                if let Some(t) = self.active_slot_mut()?.tasks.get_mut(tid) {
                    t.stopped = true;
                }
                if event == libc::PTRACE_EVENT_EXEC && tid == leader {
                    return Ok(Some(Collected::Exec));
                }
                return Ok(None);
            }
            _ => {}
        }
        let merged = self
            .active_slot()?
            .tasks
            .get(tid)
            .is_some_and(|t| t.sigstop_pending);
        let foreign_stop = matches!(status, WaitStatus::Stopped(_, Signal::SIGSTOP))
            && if merged {
                self.merged_sigstop_is_foreign(tid)?
            } else {
                stopped_by_foreign_sigstop(tid, self.active_slot()?.tasks.petard_pid)
            };
        let mut new_thread = false;
        let slot = self.active_slot_mut()?;
        let policy = &slot.signal_policy;
        if let Some(t) = slot.tasks.get_mut(tid) {
            t.stopped = true;
            if let WaitStatus::Stopped(_, sig) = status {
                if sig == Signal::SIGSTOP && t.sigstop_pending {
                    // Ours, unless someone else's SIGSTOP was pending first and ours
                    // merged into it (#614): that one is held, to be reported and kept
                    // by `detach` as any SIGSTOP someone else sends.
                    t.sigstop_pending = false;
                    if foreign_stop && t.held.is_none() {
                        t.hold(status);
                    }
                } else if sig == Signal::SIGSTOP && t.awaiting_initial_stop {
                    t.awaiting_initial_stop = false;
                    new_thread = true;
                } else if !policy.stops(sig) {
                    // Passed through on the next resume, or dropped (`pass: false`).
                    if policy.passes(sig) {
                        t.deliver = Some(sig);
                    }
                } else if (sig != Signal::SIGSTOP || foreign_stop) && t.held.is_none() {
                    t.hold(status);
                }
            }
        }
        if new_thread {
            self.install_hw_on(tid);
        }
        Ok(None)
    }

    /// `tid` is in a SIGSTOP stop while a SIGSTOP of Petard's was queued for it: true
    /// when the stop is someone else's that ours merged into (#614). A thread taken over
    /// with its start-up SIGSTOP still queued (`Task::startup_sigstop_queued`) reads its
    /// first `SI_USER` from pid 0 as that one, not as a sender outside the pid namespace
    /// (#628).
    fn merged_sigstop_is_foreign(&mut self, tid: i32) -> Result<bool> {
        let si = ptrace::getsiginfo(Pid::from_raw(tid))
            .ok()
            .map(SigInfo::from);
        let tasks = &mut self.active_slot_mut()?.tasks;
        let petard_pid = tasks.petard_pid;
        if let Some(t) = tasks.get_mut(tid) {
            if std::mem::take(&mut t.startup_sigstop_queued)
                && threads::reads_as_startup_sigstop(si)
            {
                return Ok(false);
            }
        }
        Ok(threads::is_foreign_sigstop(si, petard_pid))
    }

    /// Resume `tid` from an exit stop nobody is shown: it dies, and its death is reaped
    /// by the next poll.
    fn let_exit(&mut self, tid: i32) {
        if let Ok(slot) = self.active_slot_mut() {
            if let Some(t) = slot.tasks.get_mut(tid) {
                t.stopped = false;
            }
        }
        let _ = signals::cont(Pid::from_raw(tid), None);
    }

    /// Before a resume: take what the tasks reported since the last stop. A SIGKILL
    /// (from outside, or with `exit_group` or `execve` of another thread) wakes a task
    /// out of its ptrace stop; it stops again at its exit or dies. Tasks seen stopped
    /// that are no longer in a tracing stop are waited for (up to `SETTLE_LIMIT`), so
    /// their exit stop or death is known before anything is written or stepped (#582).
    /// Returns the process's end if it is over.
    fn settle_reports(&mut self) -> Result<Option<StopReason>> {
        let deadline = Instant::now() + SETTLE_LIMIT;
        let mut nap = Duration::from_micros(50);
        loop {
            let woken: Vec<i32> = {
                let tasks = &self.active_slot()?.tasks;
                tasks
                    .tids()
                    .into_iter()
                    .filter(|t| tasks.get(*t).is_some_and(|x| x.stopped))
                    .filter(|t| task_state(*t) != Some('t'))
                    .collect()
            };
            if let Some(Collected::Gone(status)) = self.collect_reports(None)? {
                return Ok(Some(self.process_gone_reason(status)));
            }
            if woken.is_empty() || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(2));
        }
    }

    /// True once nothing of the target runs its own code again: every thread was killed
    /// (#540), or a thread made the exit stop that ends the process.
    fn group_ending(&self) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.tasks.group_killed.is_some() || s.process_exit_claimed)
    }

    /// How the process ended, if `tid` dying with `status` ends it: the leader's own
    /// end, or the last traced thread's when the leader had exited before the attach
    /// and was never traced (#593), given under the leader's pid.
    fn process_end(&self, tid: i32, status: WaitStatus) -> Option<WaitStatus> {
        let slot = self.active_slot().ok()?;
        let leader = slot.pid;
        // A worker's `execve` kills the other threads and hands its pid over: the leader's
        // pid then names that live thread, about to report its exec (`poll_untraced_leader`).
        let last_traced = !slot.tasks.leader_traced()
            && slot.tasks.tids() == [tid]
            && matches!(task_state(leader.as_raw()), None | Some('Z' | 'X'));
        if tid != leader.as_raw() && !last_traced {
            return None;
        }
        match status {
            WaitStatus::Exited(_, code) => Some(WaitStatus::Exited(leader, code)),
            WaitStatus::Signaled(_, sig, core) => Some(WaitStatus::Signaled(leader, sig, core)),
            _ => None,
        }
    }

    /// A leader that had exited before the attach is not traced (#593), but a worker's
    /// `execve` gives the exec'ing thread, still traced, the leader's pid: its
    /// PTRACE_EVENT_EXEC comes from that pid. Polls it while it is untraced; a report
    /// takes the thread into the table as the (traced, stopped) leader, and the exec is
    /// then handled as any worker's exec (#541). Until the exec, the zombie leader is not
    /// ours to wait for (ECHILD), or, while its threads live, still alive.
    fn poll_untraced_leader(&mut self) -> Result<Option<WaitStatus>> {
        let slot = self.active_slot_mut()?;
        if slot.tasks.leader_traced() {
            return Ok(None);
        }
        let leader = slot.pid;
        match waitpid(leader, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(_) => Ok(None),
            Ok(status) => {
                if !matches!(status, WaitStatus::Exited(..) | WaitStatus::Signaled(..)) {
                    slot.tasks.add_stopped(leader.as_raw());
                }
                Ok(Some(status))
            }
        }
    }

    /// The leader is a zombie (or gone) while every other thread sits in a tracing stop:
    /// its end cannot be reported before theirs.
    fn leader_zombie_beside_stopped_threads(&self) -> bool {
        let Ok(slot) = self.active_slot() else {
            return false;
        };
        let leader = slot.pid.as_raw();
        matches!(task_state(leader), None | Some('Z' | 'X'))
            && slot.tasks.tids().into_iter().all(|t| {
                t == leader
                    || slot.tasks.get(t).is_some_and(|x| x.stopped) && task_state(t) == Some('t')
            })
    }

    /// The stepped thread `tid` (not the leader) died. Alone (`pthread_exit`), the other
    /// threads still sit in their ptrace stops; killed with the process (`exit_group`,
    /// a fatal signal), they were woken out of them by the kill. The last traced thread
    /// of a process whose leader exited before the attach ends it either way (#593).
    fn group_dying_after(&self, tid: i32, status: WaitStatus) -> bool {
        if matches!(status, WaitStatus::Signaled(..)) || self.process_end(tid, status).is_some() {
            return true;
        }
        self.active_slot().is_ok_and(|s| {
            s.tasks.tids().into_iter().any(|t| {
                t != tid && s.tasks.get(t).is_some_and(|x| x.stopped) && task_state(t) != Some('t')
            })
        })
    }

    /// Thread `tid` (not the leader) was reaped with `status`: it leaves the table. A
    /// thread killed by a signal took the whole group with it (#540); SIGKILL is left
    /// out, as an `execve` in another thread also kills with it on older kernels.
    fn note_thread_death(&mut self, tid: i32, status: WaitStatus) -> Result<()> {
        let tasks = &mut self.active_slot_mut()?.tasks;
        tasks.remove(tid);
        if matches!(status, WaitStatus::Signaled(_, sig, _) if sig != Signal::SIGKILL) {
            tasks.note_group_killed(status);
        }
        Ok(())
    }

    /// Stop reason for an exited or killed process; forgets the target.
    fn process_gone_reason(&mut self, status: WaitStatus) -> StopReason {
        let pid = match status {
            WaitStatus::Exited(p, _) | WaitStatus::Signaled(p, _, _) => p,
            _ => return StopReason::default(),
        };
        self.note_process_gone(pid, &status);
        match status {
            WaitStatus::Exited(_, code) => StopReason {
                kind: "exited".into(),
                exit_code: Some(code),
                ..Default::default()
            },
            WaitStatus::Signaled(_, sig, _) => StopReason {
                kind: "signaled".into(),
                signal: Some(format!("{sig:?}")),
                ..Default::default()
            },
            _ => StopReason::default(),
        }
    }

    /// `tid` is in its PTRACE_EVENT_EXIT stop (all other threads already stopped):
    /// `exiting` when this exit ends the process (`note_exit_stop`), `thread_exiting`
    /// for one thread ending. Memory and registers stay readable; the exit cannot be
    /// cancelled and the next resume completes it.
    fn report_exiting(&mut self, tid: i32) -> Result<StopReason> {
        let tp = Pid::from_raw(tid);
        let status = ptrace::getevent(tp).map(|v| v as i32).unwrap_or(0);
        let (exit_code, signal) = if libc::WIFSIGNALED(status) {
            let sig = Signal::try_from(libc::WTERMSIG(status))
                .map(|s| format!("{s:?}"))
                .unwrap_or_else(|_| format!("signal {}", libc::WTERMSIG(status)));
            (None, Some(sig))
        } else {
            (Some(libc::WEXITSTATUS(status)), None)
        };
        let slot = self.active_slot_mut()?;
        slot.tasks.current = tid;
        let mut group_exit = false;
        if let Some(t) = slot.tasks.get_mut(tid) {
            t.exiting = true;
            group_exit = t.group_exit;
        }
        let threads_total = slot.tasks.len();
        let kind = if group_exit {
            let pc = get_user_regs(tp)
                .ok()
                .and_then(|r| r.get("rip").and_then(Value::as_u64));
            slot.final_state = Some(serde_json::json!({
                "tid": tid,
                "pc": pc,
                "exit_code": exit_code,
                "signal": signal,
            }));
            "exiting"
        } else {
            "thread_exiting"
        };
        self.sync_ir_process("stopped");
        let _ = self.refresh_threads_ir(&self.ir.process_node_id().unwrap_or_default());
        Ok(StopReason {
            kind: kind.into(),
            signal,
            exit_code,
            tid: Some(tid),
            threads: (threads_total > 1).then_some(threads_total),
            ..Default::default()
        })
    }

    /// Classify a stop of thread `tid` (all other threads already stopped): software
    /// breakpoint (RIP rewound, rearm pending), hardware breakpoint, data watchpoint,
    /// single-step or signal. Makes `tid` the current thread.
    fn report_task_stop(&mut self, tid: i32, status: WaitStatus) -> Result<StopReason> {
        let tp = Pid::from_raw(tid);
        if let Ok(slot) = self.active_slot_mut() {
            slot.tasks.current = tid;
        }
        let threads_total = self.active_slot().map(|s| s.tasks.len()).unwrap_or(1);
        let sig = match status {
            WaitStatus::Stopped(_, sig) => sig,
            WaitStatus::Exited(..) | WaitStatus::Signaled(..) => {
                return Ok(self.process_gone_reason(status));
            }
            // A held exit stop, or the one a step ran into.
            WaitStatus::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
                return self.report_exiting(tid);
            }
            other => {
                self.sync_ir_process("stopped");
                return Ok(StopReason {
                    kind: format!("other:{other:?}"),
                    tid: Some(tid),
                    ..Default::default()
                });
            }
        };
        // A held stop's siginfo was read when it was seen; the thread may have left that
        // signal-delivery-stop since (step-off retry). While `held` is still set, the
        // stop reported is another one (the fault of a step-off that held a signal,
        // #622): the held one keeps its siginfo for its own report.
        let held_siginfo = self
            .active_slot_mut()?
            .tasks
            .get_mut(tid)
            .filter(|t| t.held.is_none())
            .and_then(|t| t.held_siginfo.take());
        let si = held_siginfo
            .or_else(|| ptrace::getsiginfo(tp).ok().map(SigInfo::from))
            .filter(|si| si.signo() == sig.as_i32());
        let stop_pc = get_user_regs(tp)
            .ok()
            .and_then(|r| r.get("rip").and_then(Value::as_u64));
        let slot = self.active_slot_mut()?;
        let pass = slot.signal_policy.passes(sig);
        let tgid = slot.pid.as_raw();
        if let Some(t) = slot.tasks.get_mut(tid) {
            // A SIGTRAP is pending only once no breakpoint claims it (below).
            if let Some(d) = threads::deliverable(sig, si).filter(|_| sig != Signal::SIGTRAP) {
                if let Some(other) = t.set_pending(d, pass) {
                    requeue_signal(tgid, tid, other);
                }
            }
            t.siginfo = si;
            t.signal_pc = stop_pc;
        }
        let mut breakpoint_id = None;
        let mut kind = "signal".to_string();
        let mut watch = None;
        let mut watches = None;
        let mut also_hit = None;
        let mut landed = false;
        let mut exec_hits = Vec::new();
        if sig == Signal::SIGTRAP {
            // DR6.BS of this stop: the trap came from a single-step.
            let mut dr6_bs = None;
            // DR6 names the debug-register slot that fired: an execute breakpoint
            // (RIP on the instruction, no rearm) or a data watchpoint (RIP after
            // the instruction that touched the address).
            if let Ok(dr6) = peek_debug_reg(tp, 6) {
                // The CPU never clears DR6: a stale bit would misread a later stop.
                if dr6 != 0 {
                    let _ = poke_debug_reg(tp, 6, 0);
                }
                dr6_bs = Some(dr6 & DR6_BS != 0);
                // An int3 trap does not touch DR6: any B<n> bit there is left over from
                // an earlier trap nobody classified, never this stop's (#598).
                let int3 = si.is_some_and(|si| si.code() == libc::SI_KERNEL);
                let dr6 = if int3 { 0 } else { dr6 };
                let hits = self.take_watch_hits(tp, dr6, stop_pc);
                if let Some((first, rest)) = hits.split_first() {
                    kind = "watchpoint".into();
                    breakpoint_id = first["breakpoint_id"].as_u64();
                    watch = Some(first.clone());
                    let rest: Vec<u64> = rest
                        .iter()
                        .filter_map(|w| w["breakpoint_id"].as_u64())
                        .collect();
                    also_hit = (!rest.is_empty()).then_some(rest);
                    watches = (hits.len() > 1).then_some(hits);
                    // The same trap names the hardware execute breakpoint on the next
                    // instruction (#607): the kernel set RF, so it never traps there by
                    // itself. Take its hit (and an int3 site's there) with this stop.
                    // AMD does not name it (#643): take it all the same and set RF.
                    let step = sigtrap_cause(si.map(|si| si.code()), dr6_bs) == TrapCause::Step;
                    if let Some(at) = stop_pc {
                        let hit = self
                            .take_hw_exec_hit(dr6, Some(at))
                            .map(|(id, _)| id)
                            .or_else(|| {
                                if step {
                                    None
                                } else {
                                    self.take_unflagged_hw_exec(tp, at)
                                }
                            });
                        if let Some(id) = hit {
                            exec_hits.push(id);
                            exec_hits
                                .extend(self.merge_software_site(tp, at)?.into_iter().flatten());
                        }
                    }
                    self.sync_ir_breakpoints();
                } else if let Some((id, addr)) = self.take_hw_exec_hit(dr6, None) {
                    breakpoint_id = Some(id);
                    kind = "hardware_breakpoint".into();
                    if stop_pc == Some(addr) {
                        also_hit = self.merge_software_site(tp, addr)?;
                        // A step whose trap also names the hardware execute breakpoint
                        // of a site it landed on: that stop merged the int3 hit, a
                        // landing (#596).
                        landed = also_hit.is_some();
                    }
                    self.sync_ir_breakpoints();
                }
            }
            let trap = sigtrap_cause(si.map(|si| si.code()), dr6_bs);
            landed &= trap == TrapCause::Step;
            // Only an int3 trap leaves RIP one byte past a site and needs the rewind. A
            // single-step that ran the original instruction restored under RIP ends
            // there too, one byte into `push rbp` for example: rewinding it would run
            // that instruction twice (#596).
            if breakpoint_id.is_none() && trap == TrapCause::Int3 {
                if let Ok(regs) = get_user_regs(tp) {
                    if let Some(rip) = regs.get("rip").and_then(|v| v.as_u64()) {
                        let hit_addr = rip.saturating_sub(1);
                        let hit = self.active_slot_mut().ok().and_then(|slot| {
                            // Several ids on one site: the hit counts for each; the
                            // lowest carries the step-off, `auto_resume` picks the
                            // reported id (#576).
                            let ids = slot.software_ids_at(hit_addr);
                            let first = *ids.first()?;
                            for id in &ids {
                                if let Some(b) = slot.breakpoints.get_mut(id) {
                                    b.hit_count += 1;
                                }
                            }
                            let b = slot.breakpoints.get(&first)?;
                            Some((first, b.addr, b.original.unwrap_or(0x90)))
                        });
                        if let Some((id, addr, original)) = hit {
                            write_proc_mem(tp, addr, &[original])?;
                            let mut new_regs = regs.clone();
                            new_regs["rip"] = serde_json::json!(hit_addr);
                            set_user_regs(tp, &new_regs)?;
                            if let Ok(slot) = self.active_slot_mut() {
                                slot.pending_rearm = Some((id, tid));
                            }
                            breakpoint_id = Some(id);
                            kind = "breakpoint".into();
                            self.sync_ir_breakpoints();
                        }
                    }
                }
            }
            // A SIGTRAP the program sent itself (`raise`, `kill`, `sigqueue`: #489) that
            // no breakpoint or watchpoint claimed is the target's own signal: reported as
            // `kind: "signal"` and delivered on the next resume, to its handler.
            if kind == "signal" && siginfo::is_sent_trap(si) {
                let slot = self.active_slot_mut()?;
                let tgid = slot.pid.as_raw();
                if let Some(other) = slot
                    .tasks
                    .get_mut(tid)
                    .and_then(|t| t.set_pending(sig, true))
                {
                    requeue_signal(tgid, tid, other);
                }
            }
        }
        // A sent one is no instruction's fault.
        let note = (matches!(sig, Signal::SIGSEGV | Signal::SIGBUS | Signal::SIGILL)
            && !siginfo::is_sent(si))
        .then(|| self.breakpoint_inside_faulting_insn(tp))
        .flatten();
        self.sync_ir_process("stopped");
        let _ = self.refresh_threads_ir(&self.ir.process_node_id().unwrap_or_default());
        let siginfo = (kind == "signal")
            .then(|| si.map(|si| si.to_json()))
            .flatten();
        Ok(StopReason {
            kind,
            signal: Some(format!("{sig:?}")),
            siginfo,
            exit_code: None,
            breakpoint_id,
            watch,
            watches,
            also_hit,
            tid: Some(tid),
            threads: (threads_total > 1).then_some(threads_total),
            note,
            landed,
            exec_hits,
            ..Default::default()
        })
    }

    /// Thread `tp` stopped on a hardware execute breakpoint at `addr`, before running
    /// the instruction there. An int3 planted on that instruction would trap as soon as
    /// it resumes: the same trip, reported as a second stop (#578). Take that hit now:
    /// count it for every software id there, restore the original byte and leave the
    /// step-off pending, as an int3 stop does. Returns the software ids, for `also_hit`.
    fn merge_software_site(&mut self, tp: Pid, addr: u64) -> Result<Option<Vec<u64>>> {
        let mut byte = [0u8; 1];
        if read_proc_mem(tp, addr, &mut byte).is_err() || byte[0] != 0xCC {
            return Ok(None);
        }
        let slot = self.active_slot_mut()?;
        let ids = slot.software_ids_at(addr);
        let Some(original) = ids
            .first()
            .and_then(|id| slot.breakpoints.get(id))
            .and_then(|b| b.original)
        else {
            return Ok(None);
        };
        for id in &ids {
            if let Some(b) = slot.breakpoints.get_mut(id) {
                b.hit_count += 1;
            }
        }
        slot.pending_rearm = Some((ids[0], tp.as_raw()));
        write_proc_mem(tp, addr, &[original])?;
        Ok(Some(ids))
    }

    /// Every enabled data watchpoint whose DR6 bit is set in `dr6` (one instruction can
    /// touch several, #602): count the hit, read the bytes now and return each one's
    /// `watch` detail, lowest id first. `pc_after` is the trap's RIP.
    fn take_watch_hits(&mut self, tp: Pid, dr6: u64, pc_after: Option<u64>) -> Vec<Value> {
        let Ok(slot) = self.active_slot_mut() else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = (0..HW_BREAKPOINT_SLOTS)
            .filter(|i| dr6 & (1u64 << i) != 0)
            .filter_map(|i| slot.hw_slots[i])
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut hits = Vec::new();
        for id in ids {
            let Some(bp) = slot.breakpoints.get_mut(&id) else {
                continue;
            };
            let BreakpointKind::Watch { len, .. } = bp.kind else {
                continue;
            };
            if !bp.enabled {
                continue;
            }
            bp.hit_count += 1;
            let mut now = vec![0u8; len as usize];
            let read_ok = read_proc_mem(tp, bp.addr, &mut now).is_ok();
            let before = if read_ok {
                bp.last_bytes.replace(now.clone())
            } else {
                bp.last_bytes.clone()
            };
            let changed = before
                .as_ref()
                .filter(|_| read_ok)
                .map(|b| b.as_slice() != now.as_slice());
            let addr = bp.addr;
            hits.push(serde_json::json!({
                "breakpoint_id": id,
                "watch": bp.kind.name(),
                "addr": addr,
                "addr_hex": format!("0x{addr:x}"),
                "len": len,
                "hit_count": bp.hit_count,
                "old_hex": before.map(hex::encode),
                "new_hex": read_ok.then(|| hex::encode(&now)),
                "changed": changed,
                "pc_after": pc_after,
                "tid": tp.as_raw(),
            }));
        }
        hits
    }

    /// The enabled hardware execute breakpoint in the lowest DR6-flagged slot of `dr6`
    /// (at `at` only, when given), its hit counted: `(id, addr)`.
    fn take_hw_exec_hit(&mut self, dr6: u64, at: Option<u64>) -> Option<(u64, u64)> {
        let slot = self.active_slot_mut().ok()?;
        let bp = (0..HW_BREAKPOINT_SLOTS)
            .filter(|i| dr6 & (1u64 << i) != 0)
            .filter_map(|i| slot.hw_slots[i])
            .find_map(|id| {
                let bp = slot.breakpoints.get(&id)?;
                let here = at.is_none_or(|a| a == bp.addr);
                (bp.enabled && here && matches!(bp.kind, BreakpointKind::Hardware)).then_some(id)
            })?;
        let bp = slot.breakpoints.get_mut(&bp)?;
        bp.hit_count += 1;
        Some((bp.id, bp.addr))
    }

    /// A data watchpoint trap (not a single-step) of `tp` stopped with RIP on `at`, an
    /// enabled hardware execute breakpoint there, and DR6 does not name it (#643). Intel
    /// reports the instruction breakpoint of the next instruction in the same #DB, and
    /// the kernel then sets RF; AMD reports only the data breakpoint, so the execute
    /// breakpoint would fault on the next resume, a second stop for the same trip. Take
    /// its hit now (the lowest id there, as `take_hw_exec_hit`) and set RF, as the
    /// kernel would have: the instruction then runs once without tripping it.
    fn take_unflagged_hw_exec(&mut self, tp: Pid, at: u64) -> Option<u64> {
        let slot = self.active_slot_mut().ok()?;
        let id = slot.hw_exec_ids_at(at).into_iter().next()?;
        let mut regs = get_user_regs(tp).ok()?;
        let flags = regs.get("eflags").and_then(Value::as_u64)?;
        if flags & EFLAGS_RF == 0 {
            regs["eflags"] = serde_json::json!(flags | EFLAGS_RF);
            if let Err(e) = set_user_regs(tp, &regs) {
                // Without RF the breakpoint fires on resume: leave that stop to count it.
                tracing::warn!(tid = tp.as_raw(), at, "watch trap: could not set RF: {e:#}");
                return None;
            }
        }
        let slot = self.active_slot_mut().ok()?;
        slot.breakpoints.get_mut(&id)?.hit_count += 1;
        Some(id)
    }
}

/// What a running target reported that the agent must see.
enum TaskStop {
    Stopped(i32, WaitStatus),
    Interrupted(i32),
    /// PTRACE_EVENT_EXIT stop that `stop_at_exit` asks for.
    Exiting(i32),
    Gone(WaitStatus),
}

/// How `step_task` moves one thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepHow {
    /// One instruction (PTRACE_SINGLESTEP).
    Insn,
    /// Up to its next syscall-entry stop (PTRACE_SYSCALL): the step-off of a system
    /// call instruction (#631).
    ToSyscallEntry,
}

/// How a single-step of one thread ended.
enum StepEnd {
    /// The stepped thread (under the leader's tid after its `execve`) reported this:
    /// a stop, its exit stop, or its own death when it is not the leader.
    Stopped(i32, WaitStatus),
    /// The process ended; the leader's status.
    Gone(WaitStatus),
    /// The stepped worker exec'd and took over the leader's tid (`wait_step` only).
    Exec(i32),
    /// The stepped thread sits at an exit stop nobody is shown, or is a zombie leader,
    /// while another thread holds the exit stop that ends the process: report that one.
    HeldExit,
    /// The stepped leader ended alone (`pthread_exit`): a zombie until the others end.
    LeaderExited,
}

/// What `collect_reports` hands back instead of absorbing.
enum Collected {
    /// The leader's end.
    Gone(WaitStatus),
    /// The leader's PTRACE_EVENT_EXEC (tracked; the leader stays in that stop).
    Exec,
}

/// Where an execute breakpoint address falls in the decoded code of its function.
enum InstructionBoundary {
    Starts,
    /// Inside an instruction: the containing instruction and the nearest boundaries.
    Inside(String),
    /// Not checked, and why.
    Unchecked(&'static str),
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

fn restore_slot_originals(slot: &TargetSlot) {
    let via = slot.mem_task();
    for bp in slot.breakpoints.values() {
        if let Some(original) = bp.original {
            let _ = write_proc_mem(via, bp.addr, &[original]);
        }
        if let Some(hw) = bp.hw_slot {
            for tid in slot.tasks.tids() {
                let _ = clear_hw_breakpoint(Pid::from_raw(tid), hw);
            }
        }
    }
}

/// Program every enabled DR-slot breakpoint and watchpoint of `slot` into one thread.
fn install_hw_all(tid: Pid, slot: &TargetSlot) -> Result<()> {
    for bp in slot.breakpoints.values().filter(|b| b.enabled) {
        let Some(hw) = bp.hw_slot else { continue };
        match bp.kind {
            BreakpointKind::Software => {}
            BreakpointKind::Hardware => install_hw_breakpoint(tid, hw, bp.addr)?,
            BreakpointKind::Watch { rw, len } => {
                install_hw_slot(tid, hw, bp.addr, dr7_rw_len(Some((rw, len)))?)?
            }
        }
    }
    Ok(())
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

fn debugreg_user_offset(index: usize) -> Result<usize> {
    // glibc x86_64 struct user ends with u_debugreg[8].
    let base = std::mem::offset_of!(libc::user, u_debugreg);
    Ok(base + index * std::mem::size_of::<libc::c_ulong>())
}

/// True when `tid`'s current SIGTRAP stop came from an `int3` (si_code SI_KERNEL), not
/// a debug-register hit (TRAP_HWBKPT) or a SIGTRAP sent by the program (SI_TKILL,
/// SI_USER).
fn is_int3_trap(tid: Pid) -> bool {
    ptrace::getsiginfo(tid).is_ok_and(|si| si.si_code == libc::SI_KERNEL)
}

/// SIGTRAP `si_code`s (`<asm-generic/siginfo.h>`): a breakpoint trap the kernel names
/// without DR6, and a single-step.
const TRAP_BRKPT: i32 = 1;
const TRAP_TRACE: i32 = 2;

/// What raised a SIGTRAP stop, for the software-breakpoint paths of `report_task_stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrapCause {
    /// An `int3`: RIP is one byte past it.
    Int3,
    /// A single-step: RIP is where the stepped instruction left it.
    Step,
    /// Anything else: a debug-register hit, a SIGTRAP the program sent itself.
    Other,
}

/// Classify a SIGTRAP from its `si_code` (`None`: no siginfo could be read) and DR6.BS
/// (`None`: DR6 could not be read). The kernel reports an `int3` as SI_KERNEL and a
/// single-step as TRAP_TRACE (TRAP_BRKPT with DR6.BS on some kernels). Without a
/// siginfo, DR6.BS decides; with neither, the stop is taken as an `int3`, as before
/// #596: a stop whose RIP is one past a site is then rewound, which is right for every
/// trap except a single-step, and a single-step always leaves DR6.BS readable.
fn sigtrap_cause(code: Option<i32>, dr6_bs: Option<bool>) -> TrapCause {
    match (code, dr6_bs) {
        (Some(libc::SI_KERNEL), _) => TrapCause::Int3,
        (Some(TRAP_TRACE), _) | (Some(TRAP_BRKPT), Some(true)) => TrapCause::Step,
        (Some(_), _) => TrapCause::Other,
        (None, Some(true)) => TrapCause::Step,
        (None, _) => TrapCause::Int3,
    }
}

/// A `step` whose stop is the kernel's own trap for that step (#636) is reported as
/// `kind: "step"` (`signal: "SIGTRAP"`, its `siginfo` kept), not as a signal: a
/// single-step trap (`TRAP_TRACE`), the trap a step over a system call raises at the
/// call's return (`TRAP_BRKPT`: `syscall`, `vfork`, the call entered at a syscall
/// breakpoint) and the ptrace notification of a step into a signal handler
/// (`si_code` `SIGTRAP`). A SIGTRAP the program sent (`SI_USER`, `SI_TKILL`, `SI_QUEUE`)
/// or raised with its own `int3` (`SI_KERNEL`) stays a `signal` stop.
fn mark_plain_step(reason: &mut StopReason) {
    if reason.kind != "signal" || reason.signal.as_deref() != Some("SIGTRAP") {
        return;
    }
    let code = reason
        .siginfo
        .as_ref()
        .and_then(|si| si["code"].as_i64())
        .and_then(|c| i32::try_from(c).ok());
    if matches!(code, Some(TRAP_TRACE | TRAP_BRKPT | libc::SIGTRAP)) {
        reason.kind = "step".into();
    }
}

/// DR6 B0..B3: the debug-register slots whose condition was met.
const DR6_B0_B3: u64 = 0xF;
/// EFLAGS.RF: the next instruction does not trip a debug-register execute breakpoint.
const EFLAGS_RF: u64 = 1 << 16;
/// DR6 BS: the trap came from single-stepping.
const DR6_BS: u64 = 1 << 14;

fn peek_debug_reg(pid: Pid, index: usize) -> Result<u64> {
    let off = debugreg_user_offset(index)?;
    unsafe {
        *libc::__errno_location() = 0;
    }
    let word = unsafe {
        libc::ptrace(
            libc::PTRACE_PEEKUSER,
            pid.as_raw(),
            off as *const libc::c_void,
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    let err = unsafe { *libc::__errno_location() };
    if word == -1 && err != 0 {
        return Err(anyhow!("PEEKUSER DR{index}: {}", Errno::from_raw(err)));
    }
    Ok(word as u64)
}

fn poke_debug_reg(pid: Pid, index: usize, value: u64) -> Result<()> {
    let off = debugreg_user_offset(index)?;
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_POKEUSER,
            pid.as_raw(),
            off as *const libc::c_void,
            value as *const libc::c_void,
        )
    };
    if ret == -1 {
        return Err(anyhow!("POKEUSER DR{index}: {}", Errno::last()));
    }
    Ok(())
}

fn install_hw_breakpoint(pid: Pid, slot: u8, addr: u64) -> Result<()> {
    install_hw_slot(pid, slot, addr, 0)
}

/// DR7 condition and length bits (`RW` low, `LEN` high) for one slot: execute is `0`.
fn dr7_rw_len(watch: Option<(WatchRw, u8)>) -> Result<u64> {
    let Some((rw, len)) = watch else {
        return Ok(0);
    };
    let rw_bits = match rw {
        WatchRw::Write => 0b01,
        WatchRw::ReadWrite => 0b11,
    };
    let len_bits = match len {
        1 => 0b00,
        2 => 0b01,
        4 => 0b11,
        8 => 0b10,
        other => bail!("watchpoint len must be 1, 2, 4 or 8, got {other}"),
    };
    Ok(rw_bits | (len_bits << 2))
}

/// Program DRn with `addr` and its 4 condition/length bits, then enable it in DR7.
fn install_hw_slot(pid: Pid, slot: u8, addr: u64, rw_len: u64) -> Result<()> {
    if slot as usize >= HW_BREAKPOINT_SLOTS {
        bail!("invalid hardware slot {slot}");
    }
    poke_debug_reg(pid, slot as usize, addr)?;
    let dr7 = peek_debug_reg(pid, 7).unwrap_or(0);
    poke_debug_reg(pid, 7, dr7_with_slot(dr7, slot, rw_len))?;
    Ok(())
}

/// DR7 with slot `slot` locally enabled (bit 2n) and its RW/LEN nibble at bit 16+4n.
fn dr7_with_slot(dr7: u64, slot: u8, rw_len: u64) -> u64 {
    let enable = 1u64 << (2 * slot);
    let cond_shift = 16 + 4 * slot as u64;
    (dr7 | enable) & !(0b1111u64 << cond_shift) | ((rw_len & 0b1111) << cond_shift)
}

fn clear_hw_breakpoint(pid: Pid, slot: u8) -> Result<()> {
    if slot as usize >= HW_BREAKPOINT_SLOTS {
        return Ok(());
    }
    let mut dr7 = peek_debug_reg(pid, 7).unwrap_or(0);
    let enable = 1u64 << (2 * slot);
    dr7 &= !enable;
    let cond_shift = 16 + 4 * slot as u64;
    dr7 &= !(0b1111u64 << cond_shift);
    poke_debug_reg(pid, 7, dr7)?;
    poke_debug_reg(pid, slot as usize, 0)?;
    Ok(())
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

/// Threads detached while still running (a timed-out `continue` whose SIGSTOP they had
/// not taken, an attach given up on). PTRACE_DETACH needs a stopped tracee, so the
/// tracer thread detaches each one at its next stop; until then it would sit in a
/// traced stop forever. A traced leader that has exited is a zombie that never stops:
/// it is reaped once its process ends, which hands its exit to its parent.
static DETACH_WHEN_STOPPED: Mutex<Vec<Leftover>> = Mutex::new(Vec::new());

/// A thread queued on `DETACH_WHEN_STOPPED`, with the addresses of the software
/// breakpoints its session had planted (#618): an `int3` trap one byte past one of them
/// is the session's, any other is the program's own (`leftover_trap_signal`).
struct Leftover {
    tid: i32,
    soft_breakpoints: Arc<[u64]>,
}

/// `tid` is still traced by this thread, queued for the leftover poller: an exited
/// leader a session detached from (#609), left to be reaped, or a thread an attach gave
/// up on or a timed-out `continue` left running, to be detached at its next stop
/// (#613). It is taken off that list for the attaching session to own, with the
/// addresses of the software breakpoints its last session planted (#625); `None` if it
/// is not ours.
fn reclaim_traced(tid: i32) -> Option<Arc<[u64]>> {
    is_traced_by_us(tid).then(|| stop_detaching(tid).unwrap_or_else(|| Arc::new([])))
}

/// `tid`'s tracer is this thread (`TracerPid` in /proc).
fn is_traced_by_us(tid: i32) -> bool {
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
fn add_born(to_attach: &mut Vec<i32>, born: &mut Vec<i32>, leader: i32, new: &[i32]) {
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
fn add_threads_cloned_since(to_attach: &mut Vec<i32>, pid: i32) {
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
fn let_go_born(tasks: &Tasks, born: &[i32]) {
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
fn thread_ends_soon(tid: i32) -> bool {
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
fn keep_stop_queued(tid: i32) {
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
fn release_attached(tasks: &Tasks, leader_traced_exited: bool) {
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
fn detach_when_stopped(tids: &[i32], soft_breakpoints: &[u64]) {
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
fn detach_if_stopped(tid: i32, soft_breakpoints: &[u64], born: &mut Vec<i32>) -> bool {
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

/// Turn off the hardware breakpoints and watchpoints a session armed in `tid`'s debug
/// registers, and clear its debug status: a thread let go of, or taken over by a new
/// session (#613), must not trap on the old ones.
fn disarm_debug_regs(tid: Pid) {
    let _ = poke_debug_reg(tid, 7, 0);
    let _ = poke_debug_reg(tid, 6, 0);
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
fn leftover_trap_signal(tid: Pid, soft_breakpoints: &[u64]) -> Option<Signal> {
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
fn sigstop_pending(tid: i32) -> bool {
    let bit = 1u64 << (libc::SIGSTOP - 1);
    fs::read_to_string(format!("/proc/{tid}/status"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mask = l
                .strip_prefix("SigPnd:")
                .or_else(|| l.strip_prefix("ShdPnd:"))?;
            u64::from_str_radix(mask.trim(), 16).ok()
        })
        .any(|mask| mask & bit != 0)
}

/// Queue `sig` to thread `tid` of `tgid` again (`tgkill`): a signal it already took
/// that cannot ride on its next resume, which injects only one (#617). The thread
/// dequeues it once resumed, and `continue` treats it as the signal policy says. Its
/// siginfo is now Petard's `SI_TKILL` (the kernel refuses a positive `si_code` such as
/// `CLD_*` from another process). It stays on this thread even if it was sent to the
/// process (#618): a displaced signal's siginfo is not kept, so its direction is not
/// known, and moving a thread-directed one (SIGPIPE, `tgkill`) to another thread would
/// be worse than the rare loss of one the thread blocks and then exits with. Both
/// limits are in docs/tools.md.
fn requeue_signal(tgid: i32, tid: i32, sig: Signal) {
    // SAFETY: tgkill takes plain integers.
    let rc = unsafe { libc::syscall(libc::SYS_tgkill, tgid, tid, sig.as_i32()) };
    if rc != 0 {
        tracing::warn!(?sig, tid, "could not queue a displaced signal again");
    }
}

/// `requeue_signal` keeping what siginfo `si` says (#622): its sender's pid and uid and
/// its value, so the stop it makes reads as the first one did (a user's SIGSTOP stays
/// foreign, a sent SIGTRAP stays the program's). `kill`'s `SI_USER` and `tgkill`'s
/// `SI_TKILL` cannot be forged for another process, so those go as `SI_QUEUE` from the
/// same sender; other user codes (`SI_QUEUE`, `SI_TIMER`, `SI_MESGQ`) go as they were. A
/// kernel's own code (`SI_KERNEL`, `CLD_*`) cannot be sent at all: `requeue_signal`.
fn requeue_signal_with(tgid: i32, tid: i32, sig: Signal, si: Option<SigInfo>) {
    let Some(mut raw) = si
        .filter(|si| si.signo() == sig.as_i32())
        .map(|si| si.raw())
    else {
        return requeue_signal(tgid, tid, sig);
    };
    match raw.si_code {
        libc::SI_USER | libc::SI_TKILL => raw.si_code = libc::SI_QUEUE,
        code if code < 0 => {}
        _ => return requeue_signal(tgid, tid, sig),
    }
    // SAFETY: plain integers and a valid siginfo_t that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_tgsigqueueinfo,
            tgid,
            tid,
            sig.as_i32(),
            &raw as *const libc::siginfo_t,
        )
    };
    if rc != 0 {
        tracing::warn!(?sig, tid, "could not queue a signal again with its siginfo");
        requeue_signal(tgid, tid, sig);
    }
}

/// The signal stop thread `tid` holds, if it is the target's signal (a SIGSTOP held is
/// always someone else's), queued to the thread again with its siginfo and dropped from
/// `held` (#622): the thread is about to move to a stop a resume cannot inject from, so
/// it takes the signal from a stop of its own instead, reported as the held one would
/// have been. A held debugger trap stays.
fn requeue_held_signal(tgid: i32, tid: i32, t: &mut threads::Task) {
    let Some(WaitStatus::Stopped(_, sig)) = t.held else {
        return;
    };
    if sig != Signal::SIGSTOP && threads::deliverable(sig, t.held_siginfo).is_none() {
        return;
    }
    requeue_signal_with(tgid, tid, sig, t.held_siginfo);
    t.held = None;
    t.held_siginfo = None;
}

/// `PTRACE_GETSIGMASK` / `PTRACE_SETSIGMASK` (Linux 3.11): the blocked mask of a
/// stopped tracee, bit `n - 1` for signal `n`.
const PTRACE_GETSIGMASK: libc::c_uint = 0x420a;
const PTRACE_SETSIGMASK: libc::c_uint = 0x420b;

fn sigmask_of(tid: i32) -> Result<u64> {
    let mut mask = 0u64;
    // SAFETY: the kernel writes the 8-byte sigset into `mask`.
    let rc = unsafe {
        libc::ptrace(
            PTRACE_GETSIGMASK,
            tid,
            std::mem::size_of::<u64>() as *mut libc::c_void,
            &mut mask as *mut u64,
        )
    };
    if rc == -1 {
        bail!("PTRACE_GETSIGMASK: {}", Errno::last());
    }
    Ok(mask)
}

fn set_sigmask(tid: i32, mask: u64) -> Result<()> {
    // SAFETY: the kernel reads the 8-byte sigset from `mask`.
    let rc = unsafe {
        libc::ptrace(
            PTRACE_SETSIGMASK,
            tid,
            std::mem::size_of::<u64>() as *mut libc::c_void,
            &mask as *const u64,
        )
    };
    if rc == -1 {
        bail!("PTRACE_SETSIGMASK: {}", Errno::last());
    }
    Ok(())
}

/// The signals a step-off retry blocks (#622): every one but those the stepped
/// instruction raises itself (its fault, its trap, SIGSYS), which a block would turn
/// into a reset of the handler, and SIGKILL and SIGSTOP, which cannot be blocked.
fn step_off_block_mask() -> u64 {
    let raised = [
        Signal::SIGKILL,
        Signal::SIGSTOP,
        Signal::SIGTRAP,
        Signal::SIGSEGV,
        Signal::SIGBUS,
        Signal::SIGILL,
        Signal::SIGFPE,
        Signal::SIGSYS,
    ];
    raised
        .iter()
        .fold(u64::MAX, |mask, &sig| mask & !sig.mask_bit())
}

/// What a step-off blocks up to a system call instruction's syscall-entry stop (#631):
/// `step_off_block_mask` and SIGTRAP and SIGSYS too. Before entry, the instruction
/// raises neither (no single-step trap; seccomp's SIGSYS comes after the entry stop,
/// under the thread's own mask again), so only a fault, SIGKILL and SIGSTOP get through.
fn syscall_step_block_mask() -> u64 {
    step_off_block_mask() | Signal::SIGTRAP.mask_bit() | Signal::SIGSYS.mask_bit()
}

/// Before `tid` resumes or is detached with `sig`, whose stop had siginfo `si`: a
/// thread no longer in that signal's delivery-stop (a step-off stepped on past it and
/// held the stop, #489) is in the step's SIGTRAP stop, and the kernel would hand the
/// target a made-up SI_USER siginfo from the tracer thread. Put back the one the
/// signal was sent with (sender, code, value). In the signal's own stop, or one a
/// replacement already set, nothing changes.
fn restore_siginfo(tid: i32, sig: Signal, si: Option<SigInfo>) {
    let Some(si) = si.filter(|si| si.signo() == sig.as_i32()) else {
        return;
    };
    let tp = Pid::from_raw(tid);
    if ptrace::getsiginfo(tp).is_ok_and(|now| now.si_signo != sig.as_i32()) {
        if let Err(e) = ptrace::setsiginfo(tp, &si.raw()) {
            tracing::debug!(tid, %e, "PTRACE_SETSIGINFO for a held signal");
        }
    }
}

/// `signo` is in `tid`'s blocked mask (`SigBlk` in /proc): sent to it, it stays pending.
fn signal_blocked(tid: i32, signo: i32) -> bool {
    let bit = 1u64 << (signo - 1);
    fs::read_to_string(format!("/proc/{tid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| u64::from_str_radix(l.strip_prefix("SigBlk:")?.trim(), 16).ok())
        .is_some_and(|mask| mask & bit != 0)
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

/// How long `settle_reports` waits for killed tasks to reach their exit stop or die.
const SETTLE_LIMIT: Duration = Duration::from_secs(2);

/// What `wait_attach_stop` saw before a task's attach SIGSTOP (#588).
#[derive(Debug, Default)]
struct AttachStop {
    /// The legacy exec SIGTRAP came first: the task was attached in the middle of
    /// `execve` and is in the new image now.
    exec: bool,
    /// Signals the task took before the SIGSTOP, held back for its first resume.
    signals: Vec<Signal>,
    /// The task is kept in another stop than the SIGSTOP one, which is still queued.
    sigstop_pending: bool,
    /// Threads it cloned on the way, traced from birth: an adopted thread keeps the
    /// ptrace options of its last session until its first stop here (#614).
    threads_born: Vec<i32>,
    /// The attach stop is someone else's SIGSTOP, pending before the attach: the
    /// attach's own merged into it (#614). Held, with this siginfo, to be reported.
    foreign_stop: Option<SigInfo>,
}

impl AttachStop {
    /// The task was traced before this attach (`reclaim_traced`): its attach stop is a
    /// SIGSTOP Petard queued, or the start-up one of a thread born traced, which reads
    /// as `SI_USER` from pid 0 like one sent from outside the pid namespace. Not taken
    /// for someone else's.
    fn not_freshly_attached(&mut self) {
        self.foreign_stop = None;
    }

    /// Fold another thread's findings into this summary (exec seen, signals held back).
    fn merge(&mut self, other: AttachStop) {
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
    fn apply(&self, tasks: &mut Tasks, tid: i32) {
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
fn wait_attach_stop(tid: Pid, soft_breakpoints: &[u64]) -> Result<AttachWait> {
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
enum AttachWait {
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
const UNTRACED_LEADER_LIMIT: Duration = Duration::from_secs(2);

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
fn petard_pid_seen_by(tid: i32) -> Option<i32> {
    let ours = fs::read_link("/proc/self/ns/pid").ok()?;
    let theirs = fs::read_link(format!("/proc/{tid}/ns/pid")).ok()?;
    (ours == theirs).then(|| std::process::id() as i32)
}

/// `tid` is in a SIGSTOP stop someone else sent (`threads::is_foreign_sigstop`).
fn stopped_by_foreign_sigstop(tid: i32, petard_pid: Option<i32>) -> bool {
    let si = ptrace::getsiginfo(Pid::from_raw(tid))
        .ok()
        .map(SigInfo::from);
    threads::is_foreign_sigstop(si, petard_pid)
}

/// Thread group of `tid`, from `/proc/<tid>/status` (`tid` itself if unreadable).
fn tgid_of(tid: i32) -> i32 {
    fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Tgid:")?.trim().parse().ok())
        })
        .unwrap_or(tid)
}

/// `tid`, in a SIGTRAP stop before its attach SIGSTOP, took the legacy exec SIGTRAP:
/// `send_sig(SIGTRAP, current, 0)` from the exec, so SI_USER from its own pid, with the
/// task still on the new image's first instruction, its stack pointer at the
/// `start_stack` the exec set up (`/proc/<tid>/stat` field 28). A `kill(getpid(),
/// SIGTRAP)` from the program has the same siginfo but runs on a deeper stack.
fn is_legacy_exec_trap(tid: Pid) -> bool {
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

/// The thread-group leader `pid` has exited (a zombie, or reaped) while other threads
/// of the process still run: it cannot be traced, they can (#593).
fn leader_exited_with_live_threads(pid: i32) -> bool {
    matches!(task_state(pid), Some('Z' | 'X'))
        && read_task_threads(pid)
            .unwrap_or_default()
            .iter()
            .any(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
}

/// What `/proc` says about a pid whose `PTRACE_ATTACH` failed with EPERM.
#[derive(Debug, Clone, Default, PartialEq)]
struct AttachFacts {
    /// State letter of the task (`None`: gone).
    state: Option<char>,
    /// Threads of its process other than it that have not exited.
    live_threads: usize,
    kernel_thread: bool,
    /// It is a thread of `petard-control` itself.
    own_process: bool,
    /// `TracerPid`: another tracer already holds it.
    tracer: Option<i32>,
    /// `/proc/sys/kernel/yama/ptrace_scope` (`None`: no Yama).
    yama_scope: Option<u8>,
    /// `petard-control` is an ancestor of the process.
    descendant: bool,
    /// `petard-control` has `CAP_SYS_PTRACE` in its effective set.
    cap_sys_ptrace: bool,
    /// Real uids of the target and of `petard-control`.
    uids: Option<(u32, u32)>,
}

impl AttachFacts {
    fn read(pid: i32) -> AttachFacts {
        /// `PF_KTHREAD` in the `flags` field of `/proc/<pid>/stat`.
        const PF_KTHREAD: u64 = 0x0020_0000;
        /// `CAP_SYS_PTRACE` in `CapEff`.
        const CAP_SYS_PTRACE: u64 = 1 << 19;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        let flags: u64 = fields.get(6).and_then(|f| f.parse().ok()).unwrap_or(0);
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let own = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |text: &str, key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .map(|v| v.trim().to_string())
        };
        let real_uid = |text: &str| {
            field(text, "Uid:").and_then(|v| v.split_whitespace().next()?.parse::<u32>().ok())
        };
        let me = std::process::id() as i32;
        AttachFacts {
            state: fields.first().and_then(|s| s.chars().next()),
            live_threads: read_task_threads(pid)
                .unwrap_or_default()
                .iter()
                .filter(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
                .count(),
            kernel_thread: flags & PF_KTHREAD != 0,
            own_process: field(&status, "Tgid:").and_then(|t| t.parse().ok()) == Some(me),
            tracer: field(&status, "TracerPid:")
                .and_then(|t| t.parse().ok())
                .filter(|&t| t != 0),
            yama_scope: fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
                .ok()
                .and_then(|s| s.trim().parse().ok()),
            descendant: is_descendant_of(pid, me),
            cap_sys_ptrace: field(&own, "CapEff:")
                .and_then(|c| u64::from_str_radix(&c, 16).ok())
                .is_some_and(|c| c & CAP_SYS_PTRACE != 0),
            uids: real_uid(&status).zip(real_uid(&own)),
        }
    }

    /// Yama refuses this attach: `ptrace_scope` 1 lets a tracer without
    /// `CAP_SYS_PTRACE` attach only to its descendants, 2 only with it, 3 never.
    fn yama_refuses(&self) -> bool {
        match self.yama_scope {
            Some(1) => !self.descendant && !self.cap_sys_ptrace,
            Some(2) => !self.cap_sys_ptrace,
            Some(3) => true,
            _ => false,
        }
    }
}

/// `pid` or one of its ancestors is `ancestor`.
fn is_descendant_of(pid: i32, ancestor: i32) -> bool {
    let mut p = pid;
    for _ in 0..4096 {
        if p == ancestor {
            return true;
        }
        match parent_pid(p) {
            Some(parent) if p > 1 => p = parent,
            _ => return false,
        }
    }
    false
}

/// Why `PTRACE_ATTACH` of `pid` failed with EPERM, from what `/proc` shows. The Yama
/// hint is given only when Yama's rule is what refuses it: under `ptrace_scope=1`
/// (Docker Desktop's VM, Ubuntu) a tracer without `CAP_SYS_PTRACE` may only attach to
/// its own descendants, and the sandbox runs `petard-control` with no effective
/// capabilities; processes the agent starts from its terminal are children of
/// `petard-host`.
fn explain_attach_eperm(pid: i32, f: &AttachFacts) -> String {
    let head = format!("ptrace attach {pid}: EPERM.");
    let scope = f
        .yama_scope
        .map_or_else(|| "none".to_string(), |s| s.to_string());
    let launch =
        "Start the program with `launch` instead (it is traced from its first instruction).";
    match f.state {
        None => return format!("{head} No such process."),
        Some('Z' | 'X') if f.live_threads == 0 => {
            return format!(
                "{head} Process {pid} has exited: it is a zombie its parent has not reaped yet, with no thread left to attach to."
            );
        }
        Some('Z' | 'X') => {
            return format!(
                "{head} Its thread-group leader has exited, and its {} live thread(s) could not be attached either.",
                f.live_threads
            );
        }
        _ => {}
    }
    if f.kernel_thread {
        return format!("{head} {pid} is a kernel thread, which cannot be traced.");
    }
    if f.own_process {
        return format!("{head} {pid} is petard-control itself.");
    }
    if let Some(tracer) = f.tracer {
        return format!(
            "{head} It is already traced by pid {tracer} (another debugger or tracer); only one tracer can attach at a time."
        );
    }
    if f.yama_refuses() {
        return match f.yama_scope {
            Some(1) => format!(
                "{head} Yama ptrace_scope=1: petard-control may only attach to processes it started, and processes started from the terminal are not its descendants. {launch}"
            ),
            Some(2) => format!(
                "{head} Yama ptrace_scope=2: only a tracer with CAP_SYS_PTRACE may attach, and petard-control has none. {launch}"
            ),
            _ => format!(
                "{head} Yama ptrace_scope={scope}: attaching is disabled on this system. {launch}"
            ),
        };
    }
    if let Some((target, own)) = f.uids.filter(|(t, o)| t != o && !f.cap_sys_ptrace) {
        return format!(
            "{head} The process runs as uid {target} and petard-control as uid {own}, without CAP_SYS_PTRACE."
        );
    }
    format!(
        "{head} Not refused by Yama (ptrace_scope={scope}): the kernel refuses to trace a process that is not dumpable (a setuid or setgid program, or prctl PR_SET_DUMPABLE 0), and a seccomp or LSM (AppArmor, SELinux) policy can block ptrace."
    )
}

/// Explain a refused `PTRACE_ATTACH`.
fn attach_error(pid: i32, e: Errno) -> anyhow::Error {
    match e {
        Errno::EPERM => anyhow!(explain_attach_eperm(pid, &AttachFacts::read(pid))),
        Errno::ESRCH => anyhow!("ptrace attach {pid}: ESRCH. No such process."),
        _ => anyhow!("ptrace attach {pid}: {e}"),
    }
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
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// #593: the Yama hint only when Yama's rule refuses the attach; every other EPERM
    /// names its own cause.
    #[test]
    fn attach_eperm_names_its_cause() {
        let running = AttachFacts {
            state: Some('S'),
            yama_scope: Some(1),
            uids: Some((1000, 1000)),
            ..AttachFacts::default()
        };
        let why = |f: AttachFacts| explain_attach_eperm(42, &f);
        let yama = why(running.clone());
        assert!(yama.starts_with("ptrace attach 42: EPERM."), "{yama}");
        assert!(
            yama.contains("ptrace_scope=1") && yama.contains("launch"),
            "{yama}"
        );

        let cases = [
            (
                AttachFacts {
                    state: Some('Z'),
                    ..running.clone()
                },
                "has exited",
            ),
            (
                AttachFacts {
                    state: Some('Z'),
                    live_threads: 2,
                    ..running.clone()
                },
                "leader has exited",
            ),
            (
                AttachFacts {
                    state: None,
                    ..running.clone()
                },
                "No such process",
            ),
            (
                AttachFacts {
                    kernel_thread: true,
                    ..running.clone()
                },
                "kernel thread",
            ),
            (
                AttachFacts {
                    own_process: true,
                    ..running.clone()
                },
                "petard-control itself",
            ),
            (
                AttachFacts {
                    tracer: Some(7),
                    ..running.clone()
                },
                "already traced by pid 7",
            ),
            (
                AttachFacts {
                    descendant: true,
                    ..running.clone()
                },
                "not dumpable",
            ),
            (
                AttachFacts {
                    cap_sys_ptrace: true,
                    ..running.clone()
                },
                "not dumpable",
            ),
            (
                AttachFacts {
                    yama_scope: None,
                    uids: Some((0, 1000)),
                    ..running.clone()
                },
                "uid 0 and petard-control as uid 1000",
            ),
            (
                AttachFacts {
                    yama_scope: Some(0),
                    ..running.clone()
                },
                "Not refused by Yama (ptrace_scope=0)",
            ),
        ];
        for (facts, says) in cases {
            let err = why(facts.clone());
            assert!(err.contains(says), "{facts:?}: {err}");
            assert!(!err.contains("may only attach"), "{facts:?}: {err}");
        }

        let admin = why(AttachFacts {
            yama_scope: Some(2),
            descendant: true,
            ..running.clone()
        });
        assert!(
            admin.contains("ptrace_scope=2") && admin.contains("CAP_SYS_PTRACE"),
            "{admin}"
        );
        let off = why(AttachFacts {
            yama_scope: Some(3),
            cap_sys_ptrace: true,
            ..running.clone()
        });
        assert!(
            off.contains("ptrace_scope=3") && off.contains("disabled"),
            "{off}"
        );

        let me = std::process::id() as i32;
        let parent = parent_pid(me).expect("ppid");
        assert!(is_descendant_of(me, parent));
        assert!(!is_descendant_of(1, me));
    }

    #[test]
    fn runtime_hints_come_from_symbols_maps_and_path_with_evidence() {
        let map = |perms: &str, path: &str| MapEntry {
            start: 0x1000,
            end: 0x2000,
            perms: perms.into(),
            path: path.into(),
        };
        let syms = |names: &'static str| move |n: &str| names.split_whitespace().any(|s| s == n);

        let (h, ev) = runtime_language_hints("/srv/app", &[], &syms(""), None);
        assert_eq!(h, ["native_or_unknown"]);
        assert_eq!(ev["native_or_unknown"], "no runtime marker matched");

        let (h, ev) =
            runtime_language_hints("/srv/app", &[], &syms("runtime.main runtime.goexit"), None);
        assert_eq!(h, ["go"]);
        assert_eq!(ev["go"], "symbols runtime.main and runtime.goexit");
        let (h, _) = runtime_language_hints("/srv/app", &[], &syms("runtime.main"), None);
        assert_eq!(h, ["native_or_unknown"], "both Go markers are required");
        let real_go = syms("runtime.main runtime.goexit.abi0");
        let (h, ev) = runtime_language_hints("/srv/app", &[], &real_go, None);
        assert_eq!(h, ["go"]);
        assert_eq!(ev["go"], "symbols runtime.main and runtime.goexit.abi0");
        let (h, ev) = runtime_language_hints("/srv/app", &[], &syms(""), Some(".go.buildinfo"));
        assert_eq!(h, ["go"], "a stripped Go binary keeps its sections");
        assert_eq!(ev["go"], "section .go.buildinfo");

        // LuaJIT exports the Lua C API too; it is reported as luajit only.
        let luajit_maps = [map("r-xp", "/usr/lib/libluajit-5.1.so.2"), map("r-xp", "")];
        let (h, ev) = runtime_language_hints(
            "/usr/bin/app",
            &luajit_maps,
            &syms("lua_newstate lj_vm_exit_handler"),
            None,
        );
        assert_eq!(h, ["luajit", "jit_or_anon_executable"]);
        assert_eq!(ev["luajit"], "symbol lj_vm_exit_handler");
        let (h, ev) = runtime_language_hints("/usr/bin/app", &luajit_maps[..1], &syms(""), None);
        assert_eq!(h, ["luajit"]);
        assert_eq!(ev["luajit"], "mapped /usr/lib/libluajit-5.1.so.2");

        let (h, ev) = runtime_language_hints("/opt/lua/lua", &[], &syms("lua_newstate"), None);
        assert_eq!(h, ["lua"]);
        assert_eq!(ev["lua"], "symbol lua_newstate");
        let (h, ev) = runtime_language_hints(
            "/usr/bin/python3",
            &[map("r-xp", "/usr/lib/liblua5.4.so.0")],
            &syms(""),
            None,
        );
        assert_eq!(h, ["python", "lua"]);
        assert_eq!(ev["python"], "binary path");
        assert_eq!(ev["lua"], "mapped /usr/lib/liblua5.4.so.0");
    }

    #[test]
    fn go_buildinfo_version_reads_the_inline_string_header() {
        let header = |flags: u8, version: &[u8]| {
            let mut data = b"\xff Go buildinf:".to_vec();
            data.extend([8, flags]);
            data.resize(32, 0);
            data.push(version.len() as u8);
            data.extend(version);
            data.extend(b"\x00path\tx");
            data
        };
        assert_eq!(
            go_buildinfo_version(&header(2, b"go1.27.4")).as_deref(),
            Some("go1.27.4")
        );
        assert_eq!(
            go_buildinfo_version(&header(0, b"go1.27.4")),
            None,
            "pre-1.18 pointers"
        );
        assert_eq!(go_buildinfo_version(&header(2, b"")), None);
        assert_eq!(
            go_buildinfo_version(b"\xff Go buildinf:"),
            None,
            "truncated"
        );
        assert_eq!(go_buildinfo_version(&[0u8; 64]), None);
    }

    #[test]
    fn condition_check_ignores_live_memory_but_rejects_bad_syntax() {
        // rdi = 0 at plant time: the load must not be attempted against the target.
        let regs = serde_json::json!({ "rdi": 0, "rax": 5, "rdx": 5 });
        check_condition_syntax("*(u16)(rdi+16) != 128", &regs).unwrap();
        check_condition_syntax("rax == rdx", &regs).unwrap();
        let bad = check_condition_syntax("rdi = 2", &regs).unwrap_err();
        assert!(bad.to_string().contains("condition `rdi = 2`"), "{bad}");
        let unknown = check_condition_syntax("rzz == 1", &regs).unwrap_err();
        assert!(
            unknown.to_string().contains("unknown register"),
            "{unknown}"
        );
    }

    #[test]
    fn sanitizer_defaults_merge_with_caller_and_inherited_options() {
        let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let none = |_: &str| None;
        let (set, warn) = sanitizer_env_defaults(&env(&[]), none);
        assert_eq!(set["ASAN_OPTIONS"], "detect_leaks=0");
        assert_eq!(set["LSAN_OPTIONS"], "detect_leaks=0");
        assert!(warn.is_empty());

        let (set, _) = sanitizer_env_defaults(&env(&[("ASAN_OPTIONS", "abort_on_error=1")]), none);
        assert_eq!(set["ASAN_OPTIONS"], "abort_on_error=1:detect_leaks=0");

        // The caller's env wins over the inherited value; an explicit 0 is left alone.
        let inherited = |k: &str| (k == "ASAN_OPTIONS").then(|| "halt_on_error=0".to_string());
        let (set, _) = sanitizer_env_defaults(&env(&[]), inherited);
        assert_eq!(set["ASAN_OPTIONS"], "halt_on_error=0:detect_leaks=0");
        let (set, _) = sanitizer_env_defaults(
            &env(&[("ASAN_OPTIONS", "detect_leaks=0,verbosity=1")]),
            inherited,
        );
        assert!(!set.contains_key("ASAN_OPTIONS"), "{set:?}");

        // detect_leaks=1 is kept, warned about, and not undone through LSAN_OPTIONS.
        let (set, warn) = sanitizer_env_defaults(&env(&[("ASAN_OPTIONS", "detect_leaks=1")]), none);
        assert!(set.is_empty(), "{set:?}");
        assert_eq!(warn.len(), 1);
        assert!(
            warn[0].contains("LeakSanitizer fails under ptrace"),
            "{warn:?}"
        );
        let (_, warn) =
            sanitizer_env_defaults(&env(&[("LSAN_OPTIONS", "detect_leaks=true")]), none);
        assert!(warn[0].starts_with("LSAN_OPTIONS"), "{warn:?}");
    }

    #[test]
    fn log_limit_hand_back_does_not_name_the_resumed_breakpoint() {
        assert_eq!(
            auto_resume_cap(MAX_AUTO_HITS - 1, Duration::from_secs(1)),
            None
        );
        assert_eq!(auto_resume_cap(MAX_AUTO_HITS, Duration::ZERO), Some("hits"));
        assert_eq!(auto_resume_cap(1, MAX_AUTO_TIME), Some("time"));
        let reason = StopReason {
            kind: "watchpoint".into(),
            signal: Some("SIGTRAP".into()),
            breakpoint_id: Some(2),
            watch: Some(serde_json::json!({ "old_hex": "00", "new_hex": "01" })),
            ..Default::default()
        };
        let (r, resumed) = hand_back_at_cap(reason);
        assert_eq!(r.kind, "log_limit");
        assert_eq!(r.breakpoint_id, None);
        assert!(r.watch.is_none(), "a capped watchpoint must not look fired");
        assert_eq!(resumed, Some(2));
    }

    /// `std::thread::sleep` panics when `clock_nanosleep` fails with anything but EINTR, and
    /// the ptrace profile answers unknown syscalls with EPERM.
    #[test]
    fn ptrace_seccomp_profile_allows_std_sleep() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seccomp/ptrace.json");
        let profile: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let allowed: Vec<&str> = profile["syscalls"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| rule["action"] == "SCMP_ACT_ALLOW")
            .flat_map(|rule| rule["names"].as_array().unwrap().iter())
            .filter_map(Value::as_str)
            .collect();
        // splice: GNU grep drains piped input with it when stdout is /dev/null, so
        // autoconf's `... | $EGREP pat >/dev/null` checks failed with EPERM.
        // setsid: a terminal command runs as its own session with the pty as its
        // controlling terminal; without it every terminal command failed to spawn.
        for syscall in [
            "nanosleep",
            "clock_nanosleep",
            "wait4",
            "kill",
            "splice",
            "setsid",
        ] {
            assert!(
                allowed.contains(&syscall),
                "{syscall} missing from ptrace.json"
            );
        }
    }

    /// Targets are ordinary programs: POSIX timers, sigwait, SysV/POSIX IPC, thread
    /// pinning, memfd, inotify, signalfd and their own seccomp filters must not fail
    /// with an EPERM the sandbox caused. Namespaces stay closed: `clone` is allowed
    /// only without namespace flags (Docker's mask) and `clone3`, whose flags seccomp
    /// cannot read, returns ENOSYS so glibc falls back to `clone`.
    #[test]
    fn ptrace_seccomp_profile_runs_ordinary_targets_and_blocks_namespaces() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seccomp/ptrace.json");
        let profile: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let rules = profile["syscalls"].as_array().unwrap();
        let unconditional: Vec<&str> = rules
            .iter()
            .filter(|r| r["action"] == "SCMP_ACT_ALLOW" && r.get("args").is_none())
            .flat_map(|r| r["names"].as_array().unwrap().iter())
            .filter_map(Value::as_str)
            .collect();
        for syscall in [
            "timer_create",
            "setitimer",
            "rt_sigtimedwait",
            "getrusage",
            "times",
            "msync",
            "shmget",
            "semget",
            "mq_open",
            "sched_setaffinity",
            "memfd_create",
            "membarrier",
            "seccomp",
            "pidfd_open",
            "signalfd4",
            "inotify_init1",
            "close_range",
            "shutdown",
            "readv",
            "preadv2",
            "fsetxattr",
            "mbind",
            "pkey_mprotect",
        ] {
            assert!(
                unconditional.contains(&syscall),
                "{syscall} missing from ptrace.json"
            );
        }
        for blocked in [
            "clone",
            "clone3",
            "unshare",
            "setns",
            "mount",
            "personality",
        ] {
            assert!(
                !unconditional.contains(&blocked),
                "{blocked} must not be allowed unconditionally"
            );
        }
        let rule = |name: &'static str| -> Vec<&Value> {
            rules
                .iter()
                .filter(|r| r["names"].as_array().unwrap().iter().any(|n| n == name))
                .collect()
        };
        let clone = rule("clone");
        assert_eq!(clone.len(), 1);
        assert_eq!(clone[0]["args"][0]["op"], "SCMP_CMP_MASKED_EQ");
        let ns_flags = libc::CLONE_NEWNS
            | libc::CLONE_NEWCGROUP
            | libc::CLONE_NEWUTS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWUSER
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNET;
        assert_eq!(clone[0]["args"][0]["value"], ns_flags as u64);
        assert_eq!(clone[0]["args"][0]["valueTwo"], 0);
        let clone3 = rule("clone3");
        assert_eq!(clone3.len(), 1);
        assert_eq!(clone3[0]["action"], "SCMP_ACT_ERRNO");
        assert_eq!(clone3[0]["errnoRet"], libc::ENOSYS);
        // ASLR off for reproducible launches (`setarch -R`, gdb's disable-randomization).
        let personality: Vec<u64> = rule("personality")
            .iter()
            .map(|r| r["args"][0]["value"].as_u64().unwrap())
            .collect();
        assert!(personality.contains(&(libc::ADDR_NO_RANDOMIZE as u64)));
        assert!(personality.contains(&0xffff_ffff), "query form");
    }

    /// The legacy exec SIGTRAP is told apart from a program's own `kill(getpid(),
    /// SIGTRAP)`, whose siginfo is the same (#588): only the exec trap sits on the new
    /// image's first instruction.
    #[test]
    fn a_self_sent_sigtrap_is_not_taken_for_the_exec_trap() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // The tracer is the thread that forks: wait and inspect from that thread.
        std::thread::spawn(|| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "kill -TRAP $$; exit 0"]);
            // SAFETY: only async-signal-safe ptrace(PTRACE_TRACEME) in the child.
            unsafe {
                cmd.pre_exec(|| ptrace::traceme().map_err(std::io::Error::other));
            }
            let mut child = cmd.spawn().expect("spawn sh");
            let pid = Pid::from_raw(child.id() as i32);
            // No options set: the exec reports the legacy SIGTRAP.
            let first = waitpid(pid, Some(WaitPidFlag::__WALL)).unwrap();
            assert_eq!(first, WaitStatus::Stopped(pid, Signal::SIGTRAP));
            let exec_trap = is_legacy_exec_trap(pid);
            signals::cont(pid, None).unwrap();
            let second = waitpid(pid, Some(WaitPidFlag::__WALL)).unwrap();
            let self_sent = matches!(second, WaitStatus::Stopped(_, Signal::SIGTRAP)).then(|| {
                let si = ptrace::getsiginfo(pid).map(SigInfo::from).unwrap();
                (
                    si.code(),
                    si.sender().map(|s| s.0),
                    is_legacy_exec_trap(pid),
                )
            });
            let _ = child.kill();
            let _ = child.wait();
            assert!(exec_trap, "the exec SIGTRAP");
            // Same siginfo as the exec trap, but not one.
            assert_eq!(
                self_sent,
                Some((libc::SI_USER, Some(pid.as_raw()), false)),
                "{second:?}"
            );
        })
        .join()
        .unwrap();
    }

    /// The profile allows only exact personas, so a tracer thread with `PER_LINUX32`
    /// (0x8) cannot add `ADDR_NO_RANDOMIZE`: the launch still runs and says why.
    #[test]
    fn refused_personality_is_reported_and_the_launch_goes_on() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let seccomp_filtered = fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["Seccomp:", "2"]);
        // Persona is per thread: only this thread's children inherit it.
        let result = std::thread::spawn(|| {
            const PER_LINUX32: libc::c_ulong = 0x8;
            // SAFETY: changes this short-lived thread's own persona.
            assert_ne!(unsafe { libc::personality(PER_LINUX32) }, -1);
            let mut s = DebugSession::new();
            let out = s
                .launch(
                    "/bin/true",
                    &[],
                    &HashMap::new(),
                    None,
                    false,
                    StopAtExit::Process,
                )
                .expect("launch goes on");
            let _ = s.reset();
            out
        })
        .join()
        .unwrap();
        if seccomp_filtered {
            assert_eq!(result["aslr_disabled"], false, "{result}");
            assert_eq!(result["personality"], "0x8", "{result}");
            let err = result["aslr_error"].as_str().unwrap_or_default();
            assert!(
                err.contains("personality(0x40008) refused for inherited persona 0x8: EPERM"),
                "{result}"
            );
            assert_eq!(result["warnings"][0], err, "{result}");
        } else {
            assert_eq!(result["aslr_disabled"], true, "{result}");
            assert_eq!(result["personality"], "0x40008", "{result}");
        }
    }

    /// Owns a `DebugSession` on one thread: Linux only accepts ptrace requests
    /// from the tracer thread, while interrupts may come from anywhere.
    pub(crate) struct Owner {
        pub pid: i32,
        pub gate: Arc<InterruptGate>,
        cmd: mpsc::Sender<&'static str>,
        reply: mpsc::Receiver<Result<serde_json::Value>>,
    }

    impl Owner {
        pub(crate) fn busy_loop() -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel::<&'static str>();
            let (reply_tx, reply_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut s = DebugSession::new();
                let args = ["-c".to_string(), "while :; do :; done".to_string()];
                let pid = s
                    .launch(
                        "/bin/sh",
                        &args,
                        &HashMap::new(),
                        None,
                        false,
                        StopAtExit::Process,
                    )
                    .expect("launch")["pid"]
                    .as_i64()
                    .unwrap() as i32;
                ready_tx.send((pid, s.interrupt_gate())).unwrap();
                for cmd in cmd_rx {
                    let out = match cmd {
                        "cont" => s.cont(None),
                        "step" => s.step(),
                        "reset" => s.reset(),
                        _ => unreachable!(),
                    };
                    if reply_tx.send(out).is_err() {
                        break;
                    }
                }
                let _ = s.reset();
            });
            let (pid, gate) = ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("launched");
            Self {
                pid,
                gate,
                cmd: cmd_tx,
                reply: reply_rx,
            }
        }

        pub(crate) fn send(&self, cmd: &'static str) {
            self.cmd.send(cmd).unwrap();
        }

        pub(crate) fn wait(&self, within: Duration) -> serde_json::Value {
            self.reply
                .recv_timeout(within)
                .expect("owner replied in time")
                .expect("debug op ok")
        }

        pub(crate) fn still_busy(&self) -> bool {
            matches!(self.reply.try_recv(), Err(mpsc::TryRecvError::Empty))
        }
    }

    pub(crate) fn proc_state(pid: i32) -> Option<char> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    fn kind(v: &serde_json::Value) -> &str {
        v["stop_reason"]["kind"].as_str().unwrap_or("")
    }

    #[test]
    fn interrupt_stops_runaway_continue_and_resume_has_no_stray_stop() {
        let o = Owner::busy_loop();
        o.send("cont");
        std::thread::sleep(Duration::from_millis(150));
        assert!(o.still_busy(), "busy loop must not stop on its own");
        assert_eq!(o.gate.running_pid(), Some(o.pid));

        let t0 = Instant::now();
        let out = o.gate.interrupt().unwrap();
        assert_eq!(
            out,
            Interrupted {
                pid: Some(o.pid),
                was_running: true
            }
        );
        let stopped = o.wait(Duration::from_secs(2));
        let latency = t0.elapsed();
        eprintln!("interrupt latency: {latency:?}");
        assert!(
            latency < Duration::from_millis(300),
            "interrupt took {latency:?}"
        );
        assert_eq!(kind(&stopped), "interrupted");
        assert_eq!(stopped["stop_reason"]["signal"], "SIGSTOP");
        assert_eq!(o.gate.running_pid(), None);
        assert_eq!(proc_state(o.pid), Some('t'), "tracee held in ptrace stop");
        assert_eq!(
            o.gate.interrupt().unwrap(),
            Interrupted {
                pid: None,
                was_running: false
            },
            "nothing to interrupt while stopped"
        );

        o.send("cont");
        std::thread::sleep(Duration::from_millis(300));
        assert!(o.still_busy(), "resume must not stop on a stray SIGSTOP");
        assert_eq!(proc_state(o.pid), Some('R'));
        let t1 = Instant::now();
        assert!(o.gate.interrupt().unwrap().was_running);
        assert_eq!(kind(&o.wait(Duration::from_secs(2))), "interrupted");
        assert!(t1.elapsed() < Duration::from_millis(300));

        o.send("reset");
        let reset = o.wait(Duration::from_secs(3));
        assert_eq!(reset["killed"], serde_json::json!([o.pid]));
        assert!(
            !Path::new(&format!("/proc/{}", o.pid)).exists(),
            "reset must kill and reap (no zombie)"
        );
    }

    #[test]
    fn stale_sigstop_from_raced_interrupt_is_swallowed_on_resume() {
        let o = Owner::busy_loop();
        // Replay the race: the interrupt lands just after the target stopped on
        // its own, so its SIGSTOP is still queued when `cont` returns.
        o.gate.enter(o.pid);
        assert!(o.gate.interrupt().unwrap().was_running);
        o.gate.leave(o.pid);

        o.send("cont");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            o.still_busy(),
            "the stale SIGSTOP must be swallowed, not reported"
        );
        assert_eq!(proc_state(o.pid), Some('R'));
        assert!(o.gate.interrupt().unwrap().was_running);
        assert_eq!(kind(&o.wait(Duration::from_secs(2))), "interrupted");

        // A stale stop must not be mistaken for a single-step result either.
        o.gate.enter(o.pid);
        assert!(o.gate.interrupt().unwrap().was_running);
        o.gate.leave(o.pid);
        o.send("step");
        let stepped = o.wait(Duration::from_secs(2));
        assert_eq!(stepped["stop_reason"]["signal"], "SIGTRAP");
        // The step's own trap: a step (#636), not a signal.
        assert_eq!(kind(&stepped), "step");

        o.send("reset");
        o.wait(Duration::from_secs(3));
    }

    #[test]
    fn dr7_encodes_watch_condition_and_length_per_slot() {
        assert_eq!(dr7_rw_len(None).unwrap(), 0);
        // Write = 01, len 4 = 11: nibble 0b1101 at bit 16 + 4 * slot.
        let w4 = dr7_rw_len(Some((WatchRw::Write, 4))).unwrap();
        assert_eq!(w4, 0b1101);
        assert_eq!(dr7_with_slot(0, 1, w4), (1 << 2) | (0b1101 << 20));
        // Read/write = 11, len 8 = 10.
        assert_eq!(dr7_rw_len(Some((WatchRw::ReadWrite, 8))).unwrap(), 0b1011);
        // Re-programming a slot replaces its nibble and keeps other slots.
        let both = dr7_with_slot(dr7_with_slot(0, 0, 0b1111), 1, 0);
        assert_eq!(dr7_with_slot(both, 0, 0b0001), 0b0101 | (0b0001 << 16));
        assert!(dr7_rw_len(Some((WatchRw::Write, 3))).is_err());
    }

    #[test]
    fn gate_bookkeeping_without_a_process() {
        let g = InterruptGate::default();
        assert_eq!(
            g.on_stop(7, true),
            StopDisposition::Normal,
            "external SIGSTOP"
        );
        {
            let mut inner = g.lock();
            inner.running = Some(7);
            inner.pending = 2;
        }
        assert_eq!(g.on_stop(7, true), StopDisposition::Interrupted);
        assert_eq!(
            g.lock().stale.get(&7),
            Some(&1),
            "double interrupt leaves one stale"
        );
        assert_eq!(g.on_stop(7, false), StopDisposition::Normal);
        assert_eq!(g.on_stop(7, true), StopDisposition::Stale);
        assert_eq!(g.on_stop(7, true), StopDisposition::Normal);
        g.lock().stale.insert(7, 3);
        g.forget(7);
        assert!(g.lock().stale.is_empty());
    }
}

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

/// The leftover poller and an `int3` trap (#618): only one at a session's software
/// breakpoint is rewound and dropped; the program's own `int3` (`CC`) and `int $3`
/// (`CD 03`) are delivered with RIP left where the kernel put it.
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
    /// it either (as when another, untraced thread takes a process-directed SIGCONT):
    /// it would run on and the attach wait out its whole limit. It gets another SIGSTOP
    /// and stops soon after its vfork child exits.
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
