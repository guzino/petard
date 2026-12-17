// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Symbol-aware debugger tools against a small PIE C fixture: launch in the project
//! root with captured output, symbol and file:line addresses, backtrace, and a data
//! watchpoint. Needs gcc and ptrace (run inside the Docker test container).
//!
//! One submodule per area (`fixtures` and `helpers` hold what they share):
//! - `addr_info`: `addr_info` address classification: globals, heap, stacks, TLS.
//! - `attach`: `attach`: descendants, exited leaders, vforking workers and queued signals.
//! - `binary_identity`: build-id, sha256 and producer on IR modules; evidence after a rebuild.
//! - `bp_plan`: Breakpoint specs kept across launches and planted again (#438).
//! - `breakpoints`: Software breakpoint placement and several breakpoints at one site.
//! - `census`: `thread_census`: lock owners, wait-for cycles and what each thread waits on.
//! - `cond_atoms`: The `tid`, `thread_name` and `caller()` condition atoms.
//! - `detach`: `detach`: held signals, late threads, watchpoints and the user's SIGSTOP.
//! - `dirty_pages`: `dirty_pages`: pages a run wrote, Petard's own writes told apart.
//! - `exec_churn`: Threads Petard was never told about: exec under thread creation.
//! - `exec_vfork`: Breakpoints across vfork children and exec.
//! - `exit`: Exit stops (`stop_at_exit`) and process ends with other threads stopped.
//! - `faults`: `stop_reason.fault`: SIGSEGV, SIGBUS, SIGILL and SIGFPE decoded and classified.
//! - `force_return`: `force_return` across return types and ABIs.
//! - `fp_regs`: x87, SSE and AVX registers through `get_regs` and `set_regs`.
//! - `frames`: `frame_locals` and backtraces through PLT stubs and noreturn calls.
//! - `go`: Go binaries: detection and function breakpoint placement.
//! - `guards`: Memory guards enforced: guarded writes refused, value checks at stops.
//! - `heap`: `heap_chunk` and `heap_bins`: glibc ptmalloc chunks, bins and tcaches.
//! - `hit_log`: Log and conditional breakpoints and the hit log.
//! - `launch`: `launch` options, sanitizers, runtime detection, ASLR and compressed DWARF.
//! - `maps`: `maps` filters and paging over 2000 regions.
//! - `memory_view`: The memory view across stops, exits and targets.
//! - `op_focus`: `focus` on op events: memory, breakpoints, breakpoint and fault stops.
//! - `pins`: Pinned ranges, `changed` and `maps_changed` at stops, `memory_diff`.
//! - `print_value`: `print_value` and the values `frame_locals` and `type_layout` render.
//! - `proc_events`: Fork, vfork, exec and clone events on stops.
//! - `run_to`: `step_over`, `step_out` with the return value, and `run_to`.
//! - `sandbox_audit`: Syscalls the container's seccomp profile denied the target (#492).
//! - `sanitizer`: AddressSanitizer targets stopped at the bad access, shadow memory, the
//!   `asan` memory profile.
//! - `scan`: `search_memory`, `who_points_to` and `telescope`: patterns, dangling refs, chains.
//! - `signals`: Siginfo on signal stops, signal policy and `send_signal`.
//! - `stdin`: `launch {stdin}` from a text, a project file, a pipe (`write_stdin`) and a pty.
//! - `sigstop`: Signal events and the user's SIGSTOP merged with Petard's own.
//! - `step_off`: Stepping off a breakpoint with signals, faults and timers in flight.
//! - `step_pc`: The stop pc on every stop and the instruction a step lands on.
//! - `step_onto`: Hardware and software breakpoints at one address, and steps landing on them.
//! - `symbols`: Symbols, demangling, reverse lookups, perf maps and disassembly.
//! - `syscall_catch`: Syscall catchpoints: decoded entry and exit stops, filters, logging, exec.
//! - `syscall_stops`: Breakpoints at syscalls, syscall-entry state and real-time signals.
//! - `thread_scope`: Breakpoints and watchpoints scoped to threads (`threads`).
//! - `threads`: Breakpoints and steps in worker threads, thread listing and held traps.
//! - `timeouts`: Continue timeouts, hung targets and writes refused at the exit stop.
//! - `trigger`: `continue {trigger}`: a command run once the target is resumed.
//! - `types`: `type_layout`, type names and writes to fields by name.
//! - `unwind_regs`: Register variables in caller frames and unwinding through signal frames.
//! - `wait_loop`: The wait loop: exits, execs and external signals during steps and continues.
//! - `watch`: Watchpoints hit by wide stores and beside hardware breakpoints.
//! - `zombie_leader`: A launched target whose main thread called `pthread_exit`.

use crate::mcp::{call_tool, AppState};
use crate::review::test_support::scratch;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

mod addr_info;
mod attach;
mod binary_identity;
mod blocked;
mod bp_plan;
mod breakpoints;
mod census;
mod clone_process;
mod clone_tgkill;
mod cond_atoms;
mod detach;
mod dirty_pages;
mod exec_churn;
mod exec_vfork;
mod exit;
mod faults;
mod fixtures;
mod force_return;
mod fp_regs;
mod frames;
mod go;
mod guards;
mod heap;
mod helpers;
mod hit_log;
mod launch;
mod m32;
mod maps;
mod memory_profile;
mod memory_view;
mod op_focus;
mod pins;
mod print_value;
mod proc_events;
mod run_to;
mod sandbox_audit;
mod sanitizer;
mod scan;
mod signals;
mod sigstop;
mod stdin;
mod step_off;
mod step_onto;
mod step_pc;
mod symbols;
mod syscall_catch;
mod syscall_stops;
mod thread_scope;
mod threads;
mod timeouts;
mod trigger;
mod types;
mod unwind_regs;
mod wait_loop;
mod watch;
mod zombie_leader;

use self::fixtures::*;
use self::helpers::*;
