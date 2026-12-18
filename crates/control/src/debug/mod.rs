// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Linux ptrace + /proc session for the target process.
//!
//! Module map (`DebugSession` is defined here; each submodule adds an
//! `impl DebugSession` block for its own tools):
//!
//! - `mod.rs`: session and target slots, stop/interrupt types, target selection.
//! - `launch`: `launch`, `reset`, sanitizer defaults, reaping killed targets.
//! - `attach`: `attach`, `detach`, attach error diagnosis.
//! - `attach_stop`: waiting for each thread's attach stop.
//! - `leftover`: threads left behind by attach/detach and their leftover traps.
//! - `resume`: `stop`, `continue`, timeouts and held stops.
//! - `step`: `step`, `step_over`, step landings.
//! - `step_off`: stepping off a planted breakpoint with signals handled.
//! - `tasks`: all-stop resume/wait/stop of every task.
//! - `stop_report`: wait status to reported stop (`report_task_stop` and friends).
//! - `signal_ops`: signal policy, `send_signal`, signal re-queue and sigmask helpers.
//! - `breakpoints`: software breakpoints, kinds, limits, removal.
//! - `hwdebug`: debug registers, hardware breakpoints/watchpoints, SIGTRAP causes.
//! - `hit_log`: hit counts, the hit log and the auto-resume loop.
//! - `mem_regs`: memory and register reads/writes.
//! - `fp_regs`: x87, SSE and AVX registers (FXSAVE and XSAVE regsets).
//! - `maps_query`: `maps` filters and paging.
//! - `dirty`: `dirty_pages`, the pages a run wrote, from soft-dirty bits.
//! - `force_return`: popping a frame with a typed return value.
//! - `unwind`: backtraces and frame locals.
//! - `symbols_view`: symbol/address lookups, address classes, disassembly.
//! - `type_layout`: type layouts, typed values and field writes.
//! - `runtime_info`: runtime/language detection and `evaluate`.
//! - `threads_info`: thread listing and per-thread syscall state.
//! - `proc_events`: target output and fork/vfork/exec/clone events.
//! - `pins`: pinned memory ranges, `changed` and `maps_changed` at every stop.
//! - `guards`: memory guards enforced: guarded writes refused, value checks at stops.
//! - `ir_sync`: Semantic IR and memory-view sync.
//! - `modules`: build-id, sha256 and producer of every mapped ELF on IR Module nodes.
//! - `tests`: the session's unit tests; smaller test modules sit next to the
//!   code they test. Tool-level tests live in `crate::debug_tools_tests`.

use crate::ir::IrGraph;
use crate::launch_env;
use crate::memory::{self, MemoryView};
use crate::siginfo::{self, SigInfo, SignalAction};
use crate::signals::{self, waitpid, Signal, WaitStatus};
use crate::symbols::{CfaReg, Location, Resolver, ScalarKind, SymbolCache};
use crate::syscalls::{self, Abi, SysRegs, SyscallCall};
use crate::target_input::{Prepared, StdinSpec};
use crate::target_output::OutputCapture;
use crate::threads::{self, SignalPolicy, Tasks};
use anyhow::{anyhow, bail, Context, Result};
use nix::errno::Errno;
use nix::sys::ptrace;
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use guards::{GuardedWrite, GUARDED_CODE};
pub use memory_profile::MemoryProfile;
mod asan_shadow;
mod attach;
mod attach_stop;
mod blocked;
/// Breakpoint specs kept across launches (#438).
mod bp_plan;
mod breakpoints;
mod census;
mod dirty;
mod fault;
mod file_image;
mod force_return;
mod fp_regs;
mod guards;
mod heap_glibc;
mod hit_log;
mod hwdebug;
mod internal_ids;
mod ir_sync;
mod launch;
mod leftover;
mod maps_query;
mod mem_regs;
mod memory_profile;
mod modules;
mod pins;
mod print_value;
mod proc_events;
mod resume;
mod run_to;
mod runtime_info;
mod sandbox_audit;
mod sanitizer;
mod scan_tools;
mod signal_ops;
mod step;
mod step_off;
mod stop_report;
mod symbols_view;
mod syscall_catch;
mod tasks;
mod thread_scope;
mod threads_info;
mod type_layout;
mod unwind;
mod unwind_regs;
#[cfg(test)]
pub(crate) use self::attach::DETACH_FAILS_FOR_TEST;
#[cfg(test)]
use self::attach::*;
#[cfg(test)]
pub(crate) use self::attach_stop::ATTACH_STOP_LIMIT_FOR;
use self::attach_stop::*;
pub use self::bp_plan::{launch_breakpoints_arg, launch_breakpoints_note};
pub use self::breakpoints::symbolic_spec;
use self::breakpoints::*;
pub(crate) use self::file_image::is_mapped_file;
#[cfg(test)]
pub(crate) use self::file_image::{BEFORE_IMAGE_OPEN, FILE_IMAGE_PARSES};
use self::force_return::*;
pub use self::force_return::{ForceFloat, ForceReturn};
#[cfg(test)]
pub(crate) use self::guards::int3_soft_dirty_clears;
pub use self::hit_log::HitLogQuery;
use self::hit_log::*;
use self::hwdebug::*;
use self::launch::*;
#[cfg(test)]
pub(crate) use self::leftover::reaped_status;
use self::leftover::*;
pub use self::leftover::{detach_stopped_leftovers, reap_detached_children};
use self::mem_regs::*;
pub use self::print_value::PrintValueArgs;
use self::proc_events::*;
#[cfg(test)]
pub(crate) use self::proc_events::{BORN_AS_ADOPTED_FOR, CLONE_EVENTS_LOST_FOR};
use self::resume::*;
#[cfg(test)]
pub(crate) use self::resume::{
    InterruptAtTrap, InterruptAtTrapMode, InterruptAtTrapOutcome, INTERRUPT_AT_TRAP_FOR,
};
pub use self::sanitizer::SanitizerMode;
use self::sanitizer::*;
#[cfg(test)]
pub(crate) use self::step_off::REPLANT_ESRCH_ONCE_FOR;
pub use self::syscall_catch::CatchSyscallArgs;
/// Tests only: `resume::TIMEOUT_STOP_GRACE`, for the test helpers' deadlines (#707).
#[cfg(test)]
pub(crate) const TIMEOUT_STOP_GRACE_FOR_TEST: Duration = TIMEOUT_STOP_GRACE;
use self::internal_ids::*;
#[cfg(test)]
use self::runtime_info::*;
use self::signal_ops::*;
#[cfg(test)]
pub(crate) use self::step::SYSCALL_STEP_TRAP_TIMEOUT_FOR;
use self::step::*;
#[cfg(test)]
pub(crate) use self::step_off::{
    STEP_OFF_PASSES_FOR_TEST, STEP_OFF_RETRIES_AWAITING_SIGTRAP_FOR_TEST,
};
use self::stop_report::PastSite;
use self::syscall_catch::*;
#[cfg(test)]
pub(crate) use self::tasks::ABANDON_WAIT;
#[cfg(test)]
pub(crate) use self::tasks::OWED_SIGSTOPS_TAKEN;
use self::tasks::*;
#[cfg(test)]
pub(crate) use self::tasks::{SendInHoldingSwallow, SEND_IN_HOLDING_SWALLOW};
#[cfg(test)]
pub(crate) use self::tasks::{SWALLOW_LATE, SWALLOW_PRODS_SENT, SWALLOW_PROD_AT_ONCE};
use self::threads_info::*;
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
    /// The stopped thread's rip, where it resumes: for a software breakpoint hit, the
    /// breakpoint's address (rewound). Absent when its registers cannot be read (the
    /// process or thread is gone, or still running after a timeout) (#668).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_hex: Option<String>,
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
    /// `kind: "timeout"`: true when every thread was blocked in a system call with no
    /// timeout when the timeout stopped it (`thread_summary` names each one's `syscall`):
    /// the target waits for something outside it (input, a signal, a peer) or is
    /// deadlocked, and another `continue` alone changes nothing (#707).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
    /// `kind: "timeout"`: true, in place of `idle`, when every thread was blocked in a
    /// system call and at least one of those calls has a timeout (`nanosleep`, a timed
    /// `poll`, `epoll_wait` or futex wait; its `thread_summary` row says
    /// `wakes_by_itself`): the target runs on by itself when that timeout expires (#722).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wakes_by_itself: Option<bool>,
    /// Hint linking a crash to the debugger, e.g. a software breakpoint planted inside
    /// the faulting instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `kind: "blocked_on_stopped_target"` (#468): the child every thread of the target
    /// waits for, a target this session holds stopped, and the wait call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on: Option<blocked::BlockedOn>,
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
    /// `kind: "signal"` for a SIGSEGV, SIGBUS, SIGILL or SIGFPE the instruction raised
    /// (#504): `{code, code_name, addr?, addr_hex?, insn?, access?, size?, operand?,
    /// base_reg?, base_value?, index_reg?, index_value?, scale?, effective_addr?,
    /// effective_addr_note?, class?, where?, planted_breakpoint?, executed_insn?}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<Value>,
    /// `kind: "sanitizer"` (#499): the bad access an ASan report is about, stopped in the
    /// runtime before the report prints: `{tool, type, addr, addr_hex, size, access, pc,
    /// pc_location, frame?, report_function, report_text_pending, note}`. On the SIGABRT
    /// stop after it: the printed report parsed, `{tool, type, addr_hex, access, size, pc,
    /// access_stack, alloc_stack?, free_stack?, summary, report_text}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sanitizer: Option<Value>,
    /// The reported thread sits at the syscall-entry stop of a call it has not made yet
    /// (#636): `{abi, nr, name, args, at_entry, executed: false, state, note}`. Its rax
    /// reads -ENOSYS until the call runs on the next resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall_entry: Option<Value>,
    /// `kind: "syscall"` (#480): the call a syscall catchpoint stopped at, `{nr, name,
    /// abi, when, args, decoded?, ret?, ret_hex?, errno?, errno_name?, restart_of?,
    /// entry_seen?, note?}`. `breakpoint_id` is the catchpoint's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall: Option<Value>,
    /// Breakpoints an exec in the target looked up again and planted in the new image
    /// (same id): `[{id, kind, spec, old_addr_hex, addr, addr_hex, location}]` (#543).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoints_reresolved: Option<Vec<Value>>,
    /// Breakpoints and watchpoints an exec removed: `[{id, kind, addr_hex, spec?,
    /// reason}]`. Nothing was planted for them in the new image (#543).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoints_dropped: Option<Vec<Value>>,
    /// What changed in the target's pinned ranges since its previous stop (#501): per
    /// field `{pin, label?, field, addr_hex, old, new}` (scalars) or `{..., old_hex,
    /// new_hex}`, per byte span `{pin, label?, addr_hex, span, old_hex, new_hex,
    /// bytes?}`, or `{pin, addr_hex, unreadable, error}`. At most 20 rows. Absent when
    /// nothing changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Vec<Value>>,
    /// `changed` was cut at 20 rows; `changed_total` counts them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_total: Option<usize>,
    /// Mappings added and removed since the target's previous stop (#501): `{added,
    /// removed, added_regions, removed_regions}`, at most 5 regions each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maps_changed: Option<Value>,
    /// Syscalls the container's seccomp profile denied to the target since its previous
    /// stop, with the sandbox audit on (#492; `sandbox_denials` has them). Absent when
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_denied_since_last_stop: Option<u64>,
    /// Pins an exec dropped: `[{pin, label?, addr_hex, len, reason}]` (#501).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins_dropped: Option<Vec<Value>>,
    /// Value guards (`value_eq`, `value_in`, `invariant`) of the target that fail at this
    /// stop (#503): `[{guard_id, key, rule, expr, author, addr_hex, len, observed_hex,
    /// observed?, expected?, value?}]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_violations: Option<Vec<Value>>,
    /// Value guards that could not be evaluated: `[{guard_id, key, rule, expr, error}]`,
    /// once per guard until it evaluates again (#503).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_errors: Option<Vec<Value>>,
    /// The agent's value guards past the per-stop cap of 32, not checked at this stop
    /// (#503). A person's are always checked (#850).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_checks_skipped: Option<usize>,
    /// The keys of those guards, in key order, at most 64 (#850).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_checks_skipped_keys: Option<Vec<String>>,
    /// Software breakpoints a step-off did not put back since the previous stop: their
    /// site is in a `no_agent_write` range that is no longer code (the program made it
    /// writable): `[{id, addr_hex, why}]`. Each is disabled, its original byte in place
    /// (#850).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoint_disabled: Option<Vec<Value>>,
    /// Guards an exec or exit made stale since the previous stop: `[{guard_id, key, rule,
    /// addr_hex, len, reason, effect}]` (#503).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guards_stale: Option<Vec<Value>>,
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

struct TargetSlot {
    /// The audit of the syscalls the container's seccomp profile denies it (#492): `None`
    /// until first turned on. Evidence only; nothing in MCP clears it.
    sandbox_audit: Option<sandbox_audit::SandboxAudit>,
    /// Launched with `stdin` (#495): the evidence record (`mode`, the text's or file's
    /// `bytes` and `sha256`, `write_stdin`'s `writes`), on the IR process node too.
    stdin: Option<Value>,
    /// The write side of a text, pipe or pty stdin; dropping it closes it, so a target
    /// in `read(0)` sees end of file on `reset` and `detach`.
    input: Option<crate::target_input::InputHandle>,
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
    /// The armed ASan report stop (#499), its int3s under the internal ids (`is_sanitizer_bp`).
    sanitizer: Option<SanitizerHook>,
    stop_at_exit: StopAtExit,
    /// Exit status, tid and pc recorded at the `exiting` stop (#490), kept on the IR
    /// process node through `exited`.
    final_state: Option<Value>,
    /// The exit stop that ends the process has been picked (reported or held): any
    /// later exit stop is one thread's (#490).
    process_exit_claimed: bool,
    /// `ADDR_NO_RANDOMIZE` in the target's persona at launch/attach (#496).
    aslr_disabled: Option<bool>,
    /// The `memory_profile` the target was launched under, as echoed (#506).
    memory_profile: Option<Value>,
    /// `force_return` calls on this target (#481), kept on the IR process node as evidence
    /// (the last `MAX_PROCESS_EVENTS`).
    forced_returns: Vec<Value>,
    /// Fatal signals the agent suppressed or replaced (`continue {signal}`), changes of
    /// `signal_policy` and signals sent with `send_signal` (#489), kept as evidence on
    /// the IR process node (the last `MAX_PROCESS_EVENTS`).
    signal_events: Vec<Value>,
    /// The decoded fault of each SIGSEGV, SIGBUS, SIGILL or SIGFPE stop (#504), with
    /// its `tid` and `pc`, kept as evidence on the IR process node as `faults` (the last
    /// `MAX_PROCESS_EVENTS`).
    faults: Vec<Value>,
    /// Which signals stop `continue` and which are delivered (`signal_policy`, #489).
    /// Every launch or attach starts from the defaults.
    signal_policy: SignalPolicy,
    /// Syscall catchpoints (`catch_syscall`, #480) by id, in the breakpoint id space.
    /// While any is enabled for a thread, that thread is resumed with `PTRACE_SYSCALL`.
    syscall_catches: BTreeMap<u64, SyscallCatch>,
}

impl TargetSlot {
    /// The thread group to name task `tid` with in `tgkill` or `rt_tgsigqueueinfo`: its
    /// own (`other_tgid`, noted when it was adopted) when it is in another thread group
    /// (a raw `clone(CLONE_VM)` child kept as a task, #810), else the target's. A tid
    /// not in the table is looked up in `/proc` (`attach_stop::tgid_for`).
    pub(super) fn tgid_of_task(&self, tid: i32) -> i32 {
        let leader = self.pid.as_raw();
        match self.tasks.get(tid) {
            _ if tid == leader => leader,
            Some(t) => t.other_tgid.unwrap_or(leader),
            None => attach_stop::tgid_for(leader, tid),
        }
    }

    /// The `stdin` evidence record with `write_stdin`'s writes so far (#495), those made
    /// while a continue ran included: the input handle keeps them.
    pub(super) fn stdin_evidence(&self) -> Option<Value> {
        let mut ev = self.stdin.clone()?;
        if let (Some(input), true) = (&self.input, ev.get("writes").is_some()) {
            let (writes, not_recorded) = input.records();
            ev["writes"] = Value::Array(writes);
            if not_recorded > 0 {
                ev["writes_not_recorded"] = serde_json::json!(not_recorded);
            }
        }
        Some(ev)
    }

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

    /// A traced task other than `not` in a ptrace stop: one to write through when a
    /// write through `not` gave ESRCH, before the process is taken for gone (#525).
    fn stopped_task_besides(&self, not: Pid) -> Option<Pid> {
        self.tasks
            .tids()
            .into_iter()
            .filter(|&t| t != not.as_raw())
            .find(|&t| self.tasks.get(t).is_some_and(|x| x.stopped) && task_state(t) == Some('t'))
            .map(Pid::from_raw)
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

    /// Count a trip of the hardware execute breakpoint site `addr` for each enabled id
    /// there, as a software site counts each of its ids (#576, #646); returns the ids,
    /// lowest first.
    fn count_hw_exec_hit(&mut self, addr: u64) -> Vec<u64> {
        let ids = self.hw_exec_ids_at(addr);
        for id in &ids {
            if let Some(b) = self.breakpoints.get_mut(id) {
                b.hit_count += 1;
            }
        }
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
    /// A `continue` executing on the tracer right now, with its pid and start (#468):
    /// set and cleared by [`ContinueExecuting`]. Not `running`: a timeout whose SIGSTOP
    /// went unanswered returns with the gate still armed, and the next call collects it.
    executing: Option<(i32, Instant)>,
    /// The executing `continue`'s target stdin (pipe or pty), for `write_stdin` meanwhile
    /// (#495): a writer onto the slot's handle, reachable without the session lock.
    executing_stdin: Option<crate::target_input::StdinWriter>,
    pending: u32,
    stale: HashMap<i32, u32>,
}

/// A `continue` executing on the tracer (#468), from [`InterruptGate::continue_executing`]:
/// cleared when dropped, however `cont` returns (a stop, a timeout, an error, a panic).
pub(crate) struct ContinueExecuting {
    gate: Arc<InterruptGate>,
}

impl Drop for ContinueExecuting {
    fn drop(&mut self) {
        let mut g = self.gate.lock();
        g.executing = None;
        g.executing_stdin = None;
    }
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

    /// The pid inside `PTRACE_CONT` (a `continue` in flight), if any. The server reads
    /// [`Self::running`], which adds how long it has run.
    #[cfg(test)]
    pub fn running_pid(&self) -> Option<i32> {
        self.lock().running
    }

    /// The pid of the `continue` executing on the tracer right now and how long it has
    /// run (#468): an MCP tool call made meanwhile fails with `target_running` instead
    /// of queueing behind it.
    pub fn running(&self) -> Option<(i32, Duration)> {
        self.lock().executing.map(|(pid, t)| (pid, t.elapsed()))
    }

    /// The executing `continue`'s pid and its target's pipe or pty stdin writer (#495):
    /// `write_stdin` goes straight to it while the continue holds the session.
    pub fn running_stdin(&self) -> Option<(i32, Option<crate::target_input::StdinWriter>)> {
        let g = self.lock();
        g.executing.map(|(pid, _)| (pid, g.executing_stdin.clone()))
    }

    /// Mark a `continue` on `pid` as executing until the guard drops, on every path out.
    pub(crate) fn continue_executing(
        gate: &Arc<Self>,
        pid: i32,
        stdin: Option<crate::target_input::StdinWriter>,
    ) -> ContinueExecuting {
        let mut g = gate.lock();
        g.executing = Some((pid, Instant::now()));
        g.executing_stdin = stdin;
        drop(g);
        ContinueExecuting {
            gate: Arc::clone(gate),
        }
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

    /// An interrupt's SIGSTOP sent to `pid` may still be queued: one is awaited, or
    /// owed as stale.
    fn owes_sigstop(&self, pid: i32) -> bool {
        let g = self.lock();
        (g.running == Some(pid) && g.pending > 0) || g.stale.get(&pid).is_some_and(|n| *n > 0)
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
    /// `dirty_pages` arms by target pid (#502).
    dirty: dirty::DirtyStore,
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
    /// Build-id, sha256 and producers of mapped ELFs, by file stat (#453).
    binary_ids: crate::binary_id::IdentityCache,
    /// Per target: a hash of the mapped file set the IR modules were last synced from.
    module_sigs: HashMap<i32, u64>,
    /// When the wait loops next look for traced threads missing from the task table
    /// (`adopt_unannounced_if_due`).
    unannounced_scan_due: Instant,
    /// A thread was resumed to its next syscall stop since the last wait began
    /// (`watch_for_mask_restore`): the next `wait_any_task` spins for it first (#734).
    watch_resumed: bool,
    /// `continue {trigger}` (#655): the trigger to start once every thread is resumed,
    /// then the one started (or why it could not start), until the call reports it.
    trigger_armed: Option<crate::trigger::TriggerSpec>,
    trigger_started: Option<std::result::Result<crate::trigger::Trigger, String>>,
    /// Triggers started by `continue`, with the target they drive, so `detach` and
    /// `reset` stop the ones still running (#771). Ended ones are dropped as new ones start.
    triggers: Vec<(i32, crate::trigger::Trigger)>,
    /// The deadlock the running `continue` found and sent its SIGSTOP for (#468): the
    /// stop that SIGSTOP brings is reported as `blocked_on_stopped_target`.
    blocked_on: Option<blocked::BlockedOn>,
    /// The bound of the running `step`'s wait for its thread (#722): past it, the thread
    /// (blocked in a system call) is stopped and the step reported as a timeout.
    step_deadline: Option<Instant>,
    /// The thread the running `step` stopped at its bound (`step_deadline`).
    step_timed_out: Option<i32>,
    /// Pinned memory ranges and each target's mappings at its last stop (#501).
    pins: pins::PinStore,
    /// Syscall catchpoint hits the running `continue` logged and resumed past without a
    /// stop, and those whose condition was false (#480): added to its `logged`.
    syscall_auto: (u64, u64),
    /// Memory guards' session state: stale ones, pending notices (#503).
    guards: guards::GuardStore,
    /// Breakpoint specs kept across launches, per project and binary (#438).
    bp_plan: bp_plan::BreakpointPlan,
    /// Faults recorded while their pc's line table was still being read (#892): the
    /// IR record gets its line once the table is there (`fill_pending_lines`).
    pending_lines: Vec<PendingLine>,
}

/// A fault event whose `location` was recorded without its line (#892), with the
/// module of its pc to label it once that module's line table is read.
pub(super) struct PendingLine {
    pid: i32,
    tid: i32,
    pc: u64,
    location: Option<String>,
    module: Resolver,
}

/// A session dropped with live targets (a test that failed mid-run, a state let go)
/// kills and reaps them (#997): left traced by nobody, they stayed parked in their stop
/// for good, a zombie leader in `ps` when only its exit stop was left, where the next
/// tests counting their own children found it.
impl Drop for DebugSession {
    fn drop(&mut self) {
        let targets = std::mem::take(&mut self.targets);
        if targets.is_empty() {
            return;
        }
        crate::tracer::run_blocking(move || {
            for (pid, slot) in &targets {
                launch::kill_and_reap(*pid, slot);
            }
        });
    }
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
            dirty: dirty::DirtyStore::default(),
            last_output: None,
            hit_log: HitLog::default(),
            previous_hit_log: None,
            parked_hit_logs: HashMap::new(),
            last_stop_at: (0, false),
            proc_events: HashMap::new(),
            binary_ids: Default::default(),
            module_sigs: HashMap::new(),
            unannounced_scan_due: Instant::now(),
            watch_resumed: false,
            trigger_armed: None,
            trigger_started: None,
            triggers: Vec::new(),
            blocked_on: None,
            step_deadline: None,
            step_timed_out: None,
            pins: pins::PinStore::default(),
            syscall_auto: (0, 0),
            guards: guards::GuardStore::default(),
            bp_plan: bp_plan::BreakpointPlan::default(),
            pending_lines: Vec::new(),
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
        let tgid = self.active_slot().expect("a target").tgid_of_task(tid);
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
                    "breakpoints": t.breakpoints.keys().filter(|&&id| !is_internal_bp(id)).count(),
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
        // A launched target let go alive is reaped once it exits (#842).
        note_let_go(pid, state);
        // Its pins never bind to a later target with this pid (#837).
        self.pins.forget(pid, state);
        // Its dirty_pages arm and copy go with it (#841).
        self.dirty.forget(pid, state);
        self.guards_forget(pid);
        self.ir_set_process(pid, state, "session_clear");
        self.memory.gone(pid, state, None);
        self.gate.forget(pid);
        self.symbols.forget_process(pid);
        self.proc_events.remove(&pid);
        self.plan_forget_pid(pid);
        // Its faults' lines, before its slot goes: waiting is fine, it is gone (#892).
        self.fill_lines_where(true, |p| p.pid == pid);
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
}

fn is_esrch_anyhow(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    s.contains("ESRCH") || s.contains("No such process") || s.contains("os error 3")
}

#[cfg(test)]
pub(crate) mod tests;
