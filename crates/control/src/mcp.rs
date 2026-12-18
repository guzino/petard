// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Minimal MCP (JSON-RPC 2.0) server over TCP or stdio.

use crate::debug::{
    AppliedSignal, DebugSession, InterruptGate, MemoryProfile, SanitizerMode, StopAtExit,
};
use crate::events::{
    now_ms, press_on_end, press_on_start, summarize_args, EventBus, OpEnded, OpStarted,
};
use crate::ir::{
    ConstraintSource, MemoryConstraintSpec, TestStamp, MAX_MEMORY_CONSTRAINT_LEN,
    MEMORY_GUARD_RULES,
};
use crate::memory::{MemOpKind, OpMeta, RecordOpInput};
use crate::project::Projector;
use crate::review::{self, ProposeArgs, ReviewError, ReviewStore};
use crate::siginfo::SignalAction;
use crate::snapshot::SnapshotStore;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "petard-control";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exclusive single-debugger lease owned by at most one logical agent at a time.
/// Managed only by host-only `POST /api/debug/lease` (never an MCP tool) and enforced
/// server-side on every debugger-class MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebuggerLease {
    pub holder_agent_id: String,
    pub lease_epoch: u64,
    pub acquired_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_by_turn: Option<String>,
}

#[derive(Debug, Default)]
pub struct DebuggerLeaseState {
    lease: Option<DebuggerLease>,
    next_epoch: u64,
    in_flight: usize,
}

impl DebuggerLeaseState {
    pub fn snapshot(&self) -> Value {
        json!({
            "ok": true,
            "lease": self.lease,
            "in_flight": self.in_flight,
        })
    }

    pub fn lease_value(&self) -> Option<Value> {
        self.lease.as_ref().map(|l| json!(l))
    }

    pub fn acquire(
        &mut self,
        holder_agent_id: &str,
        turn_id: Option<String>,
    ) -> std::result::Result<DebuggerLease, (u16, Value)> {
        let holder = holder_agent_id.trim();
        if holder.is_empty() {
            return Err((
                400,
                json!({ "ok": false, "error": "bad_request", "detail": "holder_agent_id required" }),
            ));
        }
        if let Some(cur) = &self.lease {
            if cur.holder_agent_id == holder {
                return Ok(cur.clone());
            }
            return Err((
                409,
                json!({
                    "ok": false,
                    "error": "debugger_lease_held",
                    "holder_agent_id": cur.holder_agent_id,
                    "lease_epoch": cur.lease_epoch,
                }),
            ));
        }
        self.next_epoch = self.next_epoch.saturating_add(1);
        let lease = DebuggerLease {
            holder_agent_id: holder.to_string(),
            lease_epoch: self.next_epoch,
            acquired_at_ms: now_ms(),
            acquired_by_turn: turn_id,
        };
        self.lease = Some(lease.clone());
        Ok(lease)
    }

    pub fn handoff(
        &mut self,
        from_agent_id: Option<&str>,
        to_agent_id: &str,
        turn_id: Option<String>,
    ) -> std::result::Result<DebuggerLease, (u16, Value)> {
        let to = to_agent_id.trim();
        if to.is_empty() {
            return Err((
                400,
                json!({ "ok": false, "error": "bad_request", "detail": "to_agent_id required" }),
            ));
        }
        if self.in_flight > 0 {
            return Err((
                409,
                json!({
                    "ok": false,
                    "error": "debugger_op_in_flight",
                    "in_flight": self.in_flight,
                    "holder_agent_id": self.lease.as_ref().map(|l| l.holder_agent_id.as_str()),
                }),
            ));
        }
        match &self.lease {
            Some(cur) => {
                if let Some(from) = from_agent_id.map(str::trim).filter(|s| !s.is_empty()) {
                    if cur.holder_agent_id != from {
                        return Err((
                            409,
                            json!({
                                "ok": false,
                                "error": "debugger_lease_held",
                                "holder_agent_id": cur.holder_agent_id,
                                "lease_epoch": cur.lease_epoch,
                            }),
                        ));
                    }
                }
            }
            None => {
                return Err((
                    409,
                    json!({
                        "ok": false,
                        "error": "no_active_lease",
                        "detail": "cannot hand off debugger lease when no lease is active",
                    }),
                ));
            }
        }
        self.next_epoch = self.next_epoch.saturating_add(1);
        let lease = DebuggerLease {
            holder_agent_id: to.to_string(),
            lease_epoch: self.next_epoch,
            acquired_at_ms: now_ms(),
            acquired_by_turn: turn_id,
        };
        self.lease = Some(lease.clone());
        Ok(lease)
    }

    pub fn release(
        &mut self,
        holder_agent_id: Option<&str>,
        force: bool,
    ) -> std::result::Result<Option<DebuggerLease>, (u16, Value)> {
        if !force && self.in_flight > 0 {
            return Err((
                409,
                json!({
                    "ok": false,
                    "error": "debugger_op_in_flight",
                    "in_flight": self.in_flight,
                    "holder_agent_id": self.lease.as_ref().map(|l| l.holder_agent_id.as_str()),
                }),
            ));
        }
        if !force {
            if let (Some(cur), Some(want)) = (
                self.lease.as_ref(),
                holder_agent_id.map(str::trim).filter(|s| !s.is_empty()),
            ) {
                if cur.holder_agent_id != want {
                    return Err((
                        409,
                        json!({
                            "ok": false,
                            "error": "debugger_lease_held",
                            "holder_agent_id": cur.holder_agent_id,
                            "lease_epoch": cur.lease_epoch,
                        }),
                    ));
                }
            }
        }
        Ok(self.lease.take())
    }
}

/// An optional non-negative integer argument; any other value present is an error, not
/// silently ignored.
fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("{key} must be a non-negative integer, got {v}")),
    }
}

/// An optional string argument: absent or null is `None`; any other non-string is refused,
/// not ignored (#837: a numeric pin `label` was dropped silently).
fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(v) => anyhow::bail!("{key} must be a string, got {v}"),
    }
}

/// A resume result with what `signal` did to the pending signal (`signal_action`).
/// A resume that failed undoes it, so the signal stays pending.
fn with_signal_action(
    session: &mut DebugSession,
    out: Result<Value>,
    applied: Option<AppliedSignal>,
) -> Result<Value> {
    match (out, applied) {
        (Ok(mut out), Some(applied)) => {
            out["signal_action"] = applied.event;
            Ok(out)
        }
        (Err(e), Some(applied)) => {
            session.undo_signal_action(applied);
            Err(e)
        }
        (out, None) => out,
    }
}

/// True for every MCP tool that touches live ptrace state or restores process/IR snapshots.
/// Only the single holder of `DebuggerLease` (when a lease is active) may invoke these.
pub fn is_debugger_tool(name: &str) -> bool {
    matches!(
        name,
        "launch"
            | "attach"
            | "stop"
            | "detach"
            | "reset"
            | "continue"
            | "step"
            | "step_over"
            | "step_out"
            | "run_to"
            | "select_target"
            | "list_threads"
            | "select_thread"
            | "hit_summary"
            | "hit_log"
            | "type_layout"
            | "print_value"
            | "frame_locals"
            | "disassemble"
            | "set_breakpoint"
            | "remove_breakpoint"
            | "catch_syscall"
            | "breakpoint_limits"
            | "list_breakpoints"
            | "read_memory"
            | "write_memory"
            | "asan_shadow"
            | "asan_poison"
            | "pin_memory"
            | "unpin_memory"
            | "list_pins"
            | "memory_diff"
            | "dirty_pages"
            | "get_regs"
            | "set_regs"
            | "force_return"
            | "signal_policy"
            | "send_signal"
            | "write_stdin"
            | "maps"
            | "evaluate"
            | "runtime_info"
            | "debug_info_status"
            | "restore_snapshot"
            | "backtrace"
            | "lookup_symbol"
            | "addr_info"
            | "heap_chunk"
            | "heap_bins"
            | "search_memory"
            | "who_points_to"
            | "telescope"
            | "read_output"
            | "thread_census"
            | "sandbox_audit"
            | "sandbox_denials"
    )
}

/// Whether another agent than `caller` holds the debugger lease: [`take_lease`] would
/// refuse a debugger tool.
fn lease_denied(
    lease_arc: &Arc<std::sync::Mutex<DebuggerLeaseState>>,
    caller: Option<&str>,
) -> bool {
    let lg = lease_arc.lock().unwrap_or_else(|e| e.into_inner());
    lg.lease
        .as_ref()
        .is_some_and(|cur| caller != Some(cur.holder_agent_id.as_str()))
}

/// Count one debugger op in flight, or refuse `name` when another agent holds the lease.
fn take_lease(
    lease_arc: &Arc<std::sync::Mutex<DebuggerLeaseState>>,
    name: &str,
    caller: Option<&str>,
) -> Result<DebuggerOpGuard> {
    let mut lg = lease_arc.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cur) = lg.lease.as_ref() {
        if caller != Some(cur.holder_agent_id.as_str()) {
            anyhow::bail!(
                "debugger_lease_denied: tool `{name}` requires the exclusive debugger lease (held by `{}` at epoch {}, caller={:?})",
                cur.holder_agent_id,
                cur.lease_epoch,
                caller,
            );
        }
    }
    lg.in_flight = lg.in_flight.saturating_add(1);
    Ok(DebuggerOpGuard {
        lease: Arc::clone(lease_arc),
    })
}

/// `write_stdin`'s `{data, hex?, eof?}`: the bytes and the end-of-input flag.
fn write_stdin_args(args: &Value) -> Result<(Vec<u8>, bool)> {
    let data = args
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("data required (a string)"))?;
    let bytes = match args.get("hex") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => data.as_bytes().to_vec(),
        Some(Value::Bool(true)) => {
            hex::decode(data.trim()).map_err(|e| anyhow::anyhow!("data is not hex: {e}"))?
        }
        Some(v) => anyhow::bail!("hex must be a boolean, got {v}"),
    };
    let eof = match args.get("eof") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => anyhow::bail!("eof must be a boolean, got {v}"),
    };
    Ok((bytes, eof))
}

/// `write_stdin` while a `continue` runs on `pid` (#495). The continue holds the tracer
/// and the session lock; this touches neither: only the input handle's own lock, through
/// the writer the continue published on the interrupt gate. Lease and op events as for
/// any call; the write is recorded on the handle like the others.
fn write_stdin_running(
    ctx: &McpCtx,
    pid: i32,
    writer: Option<crate::target_input::StdinWriter>,
    args: &Value,
    meta: &OpMeta,
) -> Result<Value> {
    let name = "write_stdin";
    let op_id = ctx.events.next_op_id();
    let t0 = now_ms();
    ctx.events.emit_started(OpStarted {
        op_id: op_id.clone(),
        tool: name.into(),
        args_summary: summarize_args(name, args),
        target_pid: Some(pid),
        press: press_on_start(name),
        agent_id: meta.agent_id.clone(),
        t0_unix_ms: t0,
    });
    let result = (|| {
        let _lease = take_lease(&ctx.debugger_lease, name, meta.agent_id.as_deref())?;
        let (bytes, eof) = write_stdin_args(args)?;
        let writer = writer.ok_or_else(|| {
            anyhow::anyhow!(
                "target {pid}'s stdin is not a pipe or pty: write_stdin needs a target \
                 launched with stdin \"pipe\" or \"pty\""
            )
        })?;
        let mut out = writer.write(&bytes, eof)?;
        out["mode"] = json!(writer.mode());
        // Written while the continue runs: the result of that continue comes on its own.
        out["while_running"] = json!(true);
        Ok(out)
    })();
    let t1 = now_ms();
    let (status, error) = match &result {
        Ok(v) => (crate::events::EventBus::status_from_result(name, v), None),
        Err(e) => ("failed".to_string(), Some(format!("{e:#}"))),
    };
    let ok = result.is_ok();
    ctx.events.emit_ended(OpEnded {
        op_id,
        tool: name.into(),
        status,
        duration_ms: t1.saturating_sub(t0),
        press: press_on_end(name, ok),
        stop_reason: None,
        error,
        target_pid: Some(pid),
        links: Vec::new(),
        agent_id: meta.agent_id.clone(),
        t1_unix_ms: t1,
    });
    result
}

struct DebuggerOpGuard {
    lease: Arc<std::sync::Mutex<DebuggerLeaseState>>,
}

impl Drop for DebuggerOpGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.lease.lock() {
            g.in_flight = g.in_flight.saturating_sub(1);
        }
    }
}

/// How long `continue` runs when the call passes no `timeout_ms` (#654). An idle target
/// (a server in `epoll_wait` that no client reaches) never stops by itself, so without a
/// bound the agent's call, and every debugger call queued behind it, would wait forever.
/// The default ends it as an explicit `timeout_ms` does: `kind: "timeout"`, all-stop.
pub const DEFAULT_CONTINUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub struct AppState {
    pub session: DebugSession,
    /// `continue` without `timeout_ms` stops after this long: `DEFAULT_CONTINUE_TIMEOUT`,
    /// shorter in tests.
    pub continue_default_timeout: std::time::Duration,
    pub projector: Projector,
    pub snapshots: SnapshotStore,
    pub review: ReviewStore,
    pub events: EventBus,
    pub debugger_lease: Arc<std::sync::Mutex<DebuggerLeaseState>>,
}

impl AppState {
    pub fn new(workspace: PathBuf, review: PathBuf) -> Self {
        let session = DebugSession::new();
        let events = EventBus::new();
        session.memory_view().attach_bus(events.clone());
        Self {
            session,
            continue_default_timeout: DEFAULT_CONTINUE_TIMEOUT,
            snapshots: SnapshotStore::new(review.clone(), workspace.clone()),
            review: ReviewStore::new(workspace, review.clone()),
            projector: Projector::new(review),
            events,
            debugger_lease: Arc::new(std::sync::Mutex::new(DebuggerLeaseState::default())),
        }
    }

    /// Broadcast `projection_updated` for the default review view (no-op without a session).
    pub fn emit_projection(&mut self) {
        let AppState {
            session,
            review,
            events,
            ..
        } = self;
        if let Some((rev, status, etag, stats)) = review.projection_summary(&session.ir) {
            events.emit_projection_updated(rev, status, &etag, json!(stats));
        }
    }

    pub fn emit_constraints(&self) {
        let items = review::constraint_items(&self.session.ir, self.review.active_project_id());
        self.events
            .emit_constraint_changed(items.len(), &review::constraints_hash(&items));
    }
}

/// A `force_return` value: an integer (negative ones as two's complement), `"0x.."`,
/// `"-1"`, `true`/`false`, or a symbol / register expression.
fn return_value_arg(session: &mut DebugSession, v: &Value) -> Result<u64> {
    match v {
        Value::Bool(b) => Ok(u64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(|i| i as u64)
            .or_else(|| n.as_u64())
            .ok_or_else(|| anyhow::anyhow!("value {n} is not an integer; pass float for xmm0")),
        Value::String(s) => {
            let t = s.trim();
            let (neg, digits) = match t.strip_prefix('-') {
                Some(rest) => (true, rest.trim()),
                None => (false, t),
            };
            let parsed = match digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                Some(h) => u64::from_str_radix(h, 16).ok(),
                None => digits.parse::<u64>().ok(),
            };
            match parsed {
                Some(m) if neg => Ok(m.wrapping_neg()),
                Some(m) => Ok(m),
                None => session.resolve_addr(v),
            }
        }
        _ => bail!("value must be an integer, a string or {{rax, rdx}}"),
    }
}

fn review_err(e: ReviewError) -> anyhow::Error {
    anyhow::anyhow!("{}", e.body)
}

pub fn tool_schemas() -> Value {
    json!([
        {
            "name": "launch",
            "description": "Launch a binary under ptrace. Runs in the project root (or cwd); relative binary and argument paths resolve there. stdout/stderr are captured: stop results carry new output, read_output returns the tail. Sets ASAN_OPTIONS/LSAN_OPTIONS detect_leaks=0 unless env sets it (LeakSanitizer cannot run under ptrace); env_defaults lists what was set. ASLR is off unless aslr is true (gdb's default), so addresses repeat across launches; aslr_disabled reports the effective state, aslr_error why it differs from the request. By default continue stops once more when the process ends (kind=exiting, exit_code or signal) with memory, registers and threads still readable (write_memory, set_regs and force_return are refused there: the exit cannot be cancelled); the next continue reports exited/signaled. Returns pid, stop_at_exit, initial memory maps (rows as the maps tool gives them, with start_hex and end_hex), auxv_random (AT_RANDOM bytes) and env_digest (sha256 of the sorted environment), which still vary the canary and stack position with ASLR off. AddressSanitizer builds (sanitizer=auto, the default; found by __asan_init in the binary's symbols or a DT_NEEDED ASan runtime): ASAN_OPTIONS also gets abort_on_error=1:halt_on_error=1 for the keys env (or the inherited environment) does not set, the target is run to its ELF entry point (libasan loaded) before launch returns (launch fails with the exit status and stderr when ASan refuses to start), and internal breakpoints are planted on __asan::ReportGenericError (else __asan_report_error), __asan::ReportDoubleFree and __asan::ReportFreeNotMalloced (__sanitizer::Die when none is defined): not in breakpoint_limits, the IR, remove_breakpoint, shares_site_with or also_hit; an agent breakpoint on a report function still counts and is the stop's breakpoint_id. With memory_profile strict, an ASan binary skips strict's glibc malloc settings (profile.skipped). The result's sanitizer {tool, detected_by, asan_options_added, armed, report_function, report_function_addr_hex, report_functions, note} says what was done. A report then stops continue with kind=sanitizer at the bad access, the process alive. Binaries that only dlopen ASan are not detected; an exec'd ASan image is not armed again. Binary identity (#453): every mapped ELF gets an IR Module node keyed by its GNU build-id (else module:sha256:<hex>) with path, build_id, sha256 (streamed; not computed above 1 GiB), size, mtime_unix_ms, producers (DW_AT_producer of the first compile units, at most 4), debug_source and identity_notes (why a field is missing: no build-id, stripped, compressed DWARF); libraries get theirs at the first stop after they are mapped. When another build of the same binary path was launched before, binary_changed {path, old, new, stale_evidence, note} and note say so (old and new are {path, build_id, sha256}; stale_evidence counts tests and traces recorded on other builds).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "binary": { "type": "string", "description": "Executable path inside the sandbox; relative to cwd when not absolute" },
                    "args": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "default": {} },
                    "cwd": { "type": "string", "description": "Working directory; relative to the project root. Default: the project root" },
                    "aslr": { "type": "boolean", "default": false, "description": "Randomize the stack, heap, mmap and PIE base. Default false: launched with ADDR_NO_RANDOMIZE, so addresses from an earlier run still apply" },
                    "memory_profile": { "description": "Allocator and environment profile, a name or an array of names to combine (#506). strict: glibc malloc fills freed memory with 0xa5, tcache off, heap checks (GLIBC_TUNABLES glibc.malloc.perturb=165, tcache_count=0, check=3; LD_PRELOAD libc_malloc_debug.so.0 when the image has it; MALLOC_PERTURB_=165). deterministic: LC_ALL=C and TZ=UTC, ASLR off (refused with aslr: true; the launch fails when ASLR cannot be turned off). Merged with env and the inherited environment: a value from either wins on conflicts, an empty one too (nothing is added to an empty GLIBC_TUNABLES or LD_PRELOAD), and a set MALLOC_PERTURB_ keeps the perturb tunable out. asan (AddressSanitizer builds only; refused for any other binary): ASAN_OPTIONS detect_leaks=0:abort_on_error=1:halt_on_error=1 and LSAN_OPTIONS detect_leaks=0, each key only when env or the inherited value does not set it (the options launch sets for a detected ASan build anyway, applied with sanitizer=off too), echoed in env_applied. With asan or a detected ASan build, strict leaves its glibc malloc settings out (skipped). The result echoes profile {name, env_applied, aslr, skipped?, note?}, also kept on the IR process node.", "oneOf": [ { "type": "string", "enum": ["default", "strict", "deterministic", "asan"] }, { "type": "array", "items": { "type": "string", "enum": ["default", "strict", "deterministic", "asan"] } } ], "default": "default" },
                    "stop_at_exit": { "type": "string", "enum": ["process", "threads", "never"], "default": "process", "description": "Stop at the process exit (kind=exiting, after atexit handlers ran; cannot be cancelled), also at each thread exit (threads: kind=thread_exiting), or never" },
                    "sanitizer": { "type": "string", "enum": ["auto", "off"], "default": "auto", "description": "auto: detect AddressSanitizer and stop at the bad access of its report (kind=sanitizer). off: no abort_on_error/halt_on_error defaults, no run to the entry point, no internal breakpoint (detect_leaks=0 is still set)" },
                    "breakpoints": { "type": "string", "enum": ["keep", "none"], "default": "keep", "description": "keep: plant the breakpoint specs kept for this binary (set by symbol, symbol+off, module!symbol or file:line, and syscall catchpoints) in earlier runs, with their kind, condition, action and capture, through set_breakpoint's own checks; the result lists each under breakpoints [{plan_id, spec, kind, status: planted|unresolved|refused|failed, id, addr_hex, location, runs, hits_total, error}], and breakpoints_note says how many were planted, naming the syscall catchpoints among them. unresolved: the spec does not resolve now (a shared library is not mapped yet at the exec stop); refused: a memory guard refused the int3. none: plant nothing and keep the specs for the next launch" },
                    "stdin": { "type": ["string", "object"], "description": "The target's stdin (#495). Absent or \"null\": /dev/null. {\"text\": string}: the text through a pipe, then end of file (a large text is flushed as the target reads; launch never waits). {\"file\": path}: a regular file of the project, relative to the project root, opened read-only (seekable): no absolute path, no .., no symlink on the way, no hard-linked file (nlink > 1 is refused); hashed as a stream up to 256 MiB, above that sha256 is null with a note. \"pipe\": a pipe that write_stdin feeds. \"pty\": a new pseudo-terminal of the sandbox (never a host terminal) as the target's controlling terminal and its stdin, stdout and stderr (isatty is true; its output, echo included, is read_output's stdout and stderr is merged into it; write_stdin \"\\u0003\" sends SIGINT through the line discipline). The result's stdin {mode, bytes, sha256 (text and file), file, tty, writes} is also on the IR process node; write_stdin appends {bytes, sha256, eof} to writes." },
                    "audit_sandbox": { "type": "boolean", "default": false, "description": "Turn the sandbox audit on at the launch stop (#492; see sandbox_audit): record every syscall the container's seccomp profile denies the target from then on (calls made before the launch stop, such as the dynamic loader's before a sanitizer run to the entry point, are not seen). The result has sandbox_audit {enabled, profile_hash, seccomp_filters, ...}" }
                },
                "required": ["binary"]
            }
        },
        {
            "name": "attach",
            "description": "Attach to an existing pid with ptrace. In the default sandbox this only works for processes petard-control started (Yama ptrace_scope=1); prefer launch. Returns pid, binary and stop_at_exit; aslr_disabled reports whether the process runs with ADDR_NO_RANDOMIZE. exec_during_attach: the process was attached mid-execve and is in the new image. signals_on_resume: signals it received around the attach, delivered when it next resumes (or detaches); signals_on_resume_by_thread [{tid, signals}] says which thread holds each. A SIGCONT that discards the attach SIGSTOP is handled (the stop at hand becomes the attach stop), but an outside SIGSTOP sent in the same window after it is taken for the attach stop and swallowed: the target then runs on when resumed. leader_exited: the main thread had exited (pthread_exit) while others run, so the live threads are traced and current_tid names the selected one. Binary identity (#453): every mapped ELF gets an IR Module node keyed by its GNU build-id (else module:sha256:<hex>) with path, build_id, sha256 (streamed; not computed above 1 GiB), size, mtime_unix_ms, producers (DW_AT_producer of the first compile units, at most 4), debug_source and identity_notes (why a field is missing: no build-id, stripped, compressed DWARF); libraries get theirs at the first stop after they are mapped. binary_changed and note: as for launch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pid": { "type": "integer" },
                    "stop_at_exit": { "type": "string", "enum": ["process", "threads", "never"], "default": "never", "description": "As for launch: stop at the process exit (kind=exiting), also at each thread exit (threads), or never" }
                },
                "required": ["pid"]
            }
        },
        {
            "name": "stop",
            "description": "SIGSTOP a target that is between tool calls. It cannot interrupt a running continue: while one runs, a stop (like most tool calls) sent on another connection fails at once with target_running, and one sent after the continue on its own connection waits for it; only a human can pause it, from the bottom bar. Clears the session if the target is already gone. Carries events, events_dropped, threads_created, breakpoints_reresolved and breakpoints_dropped like continue when any are pending.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "detach",
            "description": "Detach from the live target (restores soft-BP bytes) and clear the session so launch can run again. Every thread takes the signal held for its next resume with it, as continue would deliver it (signal_policy pass=false signals are dropped, a SIGTRAP the program sent is delivered): at a kind=signal stop (a SIGSEGV too) the target receives that signal unless signal says otherwise: a SIGSEGV kills it even with rip moved past the fault. signal acts on the current thread only; other threads keep their own held signals. A SIGSTOP someone else sent (a user's kill -STOP), reported at the stop or queued while the target was stopped, is kept: the target is left stopped until its SIGCONT. One sent to a single thread (tgkill) while a SIGSTOP of Petard's is still queued for that thread merges into it and is lost at detach, as the kernel queues one SIGSTOP per thread: common with multi-threaded targets. Kept breakpoint specs survive it (list_breakpoints; the next launch plants them).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": { "type": "string", "description": "As for continue, for the current thread's pending signal. Absent: signal_policy decides; \"deliver\" passes it to the target as it detaches, a pass=false one too; \"suppress\" drops it (move rip past a faulting instruction first, set_regs, or it faults again untraced and the process dies); a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements). At a SIGSTOP another process sent, which detach keeps, \"suppress\" drops that stop. The result then has signal_action. Fails when the current thread has no pending signal." }
                }
            }
        },
        {
            "name": "reset",
            "description": "SIGKILL the target if alive and clear the session. Use after a wedged/dead target. Kept breakpoint specs survive it (list_breakpoints; the next launch plants them).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "continue",
            "description": "Continue execution until next stop. Steps past a soft-BP hit before re-arming. Returns stop_reason with pc/pc_hex (the stopped thread's rip, where it resumes: a breakpoint hit's address), the stop location (symbol+off (file:line)), watchpoint old/new bytes, and target output printed since the last stop. A kind=signal stop carries siginfo {signo, name, code, code_name (SEGV_MAPERR, SEGV_ACCERR, BUS_ADRALN, SI_USER, SI_TKILL, ...), addr/addr_hex (faults other than SI_KERNEL, hardware traps), sender_pid/sender_uid (sent signals, PTRACE_NOTIFY traps), timer_id, value (sigqueue, timers), errno}. A SIGSEGV/SIGBUS/SIGILL/SIGFPE the instruction raised also carries fault {code_name, addr (si_addr; absent for SI_KERNEL, BUS_ADRALN and SEGV_CPERR, whose si_addr is not the data address: class and where then come from effective_addr), insn (planted breakpoints read as their original bytes), access (read, write, read_write, exec: si_addr within the instruction's own bytes on a non-executable or unmapped page; no operand fields then, insn when readable), size, operand, base_reg/base_value, index_reg/index_value/scale, effective_addr (computed from the registers; addr stays the kernel's si_addr, effective_addr_note when they differ, alignment_note when misalignment caused the fault: BUS_ADRALN, or an SI_KERNEL #GP of an aligned SSE/AVX move, fxsave or cmpxchg16b at a canonical misaligned address), class (null_page, unmapped, guard_page, stack_overflow, read_only, no_exec, no_access, non_canonical, heap, stack, image, file, anon), where (NULL+0x18, [heap] +0x3a10, module .rodata symbol+off, guard page, 0x18 below the stack of thread N), planted_breakpoint {id, addr, offset} and executed_insn when a software breakpoint's int3 sits inside the instruction}, also kept on the IR process node as faults; the next resume delivers that signal unless signal says otherwise (the result then has signal_action). When log or false-condition hits were resumed past, or the stopping hit also logged, stop_reason.logged has logged_hits (hit_log rows written by this continue, one per logging id whose condition held, the stopping hit's rows included) and condition_false_hits (hits resumed past because no id's condition held), plus scoped_skips when other threads hit software breakpoints scoped by threads and were resumed past. Hits resumed past do not end the call: it usually ends at timeout_ms as kind=timeout with logged.cap=\"timeout\" (call continue again to keep logging), and earlier as kind=log_limit (no breakpoint fired; breakpoint_id null, no watch) only once 100000 hits were resumed past or, with a timeout_ms above 120000, after 120 s. Every continue is bounded: timeout_ms, default 30000 (30 s), there is no unbounded wait. A target idle in a blocking call (a server in epoll_wait or accept that no client reaches) does not stop by itself: it comes back as kind=timeout, so drive it (send it input) before calling continue again. When timeout_ms elapses the target is stopped (all threads) and handed back with kind=timeout, tid, timeout_ms, elapsed_ms and thread_summary [{tid, state, pc_location, syscall (the call the thread was blocked in, when the stop interrupted one), wakes_by_itself (true when that call has a timeout: nanosleep, clock_nanosleep, a timed poll/ppoll/select/epoll_wait or futex wait)}]; idle=true means every thread was blocked in a system call with no timeout (waiting for input, a signal, a peer, or deadlocked): continuing again changes nothing until something drives it; wakes_by_itself=true instead means every thread was blocked but at least one call has a timeout: the target runs on by itself when it expires, so continue with a longer timeout_ms; stopped=false (whole target) or unstopped_tids (some threads) means they did not take the stop within 2 s (uninterruptible sleep) and still run; any other stop carries unstopped_tids (and thread_summary) the same way when a thread did not stop within 2 s; register and memory tools on them fail (ESRCH) until continue {timeout_ms} or stop collects the stop. events lists the fork/vfork/exec events absorbed since the last stop, oldest first: [{kind, tid, at (pc in libc), caller (first frame outside libc), child_pid (fork, vfork), clone (true when a raw clone() without CLONE_VM made the child: a fork with its own memory, whatever the call), shares_memory (true for clone(CLONE_VM|SIGCHLD): a fork that runs in the target's memory, over its breakpoints, untraced), path and former_tid (exec)}]; fork and vfork children were released untraced. At most 32 per stop; events_dropped counts the rest by kind ({fork: n, ...}). threads_created counts new threads (see list_threads). After an exec, breakpoints_reresolved [{id, kind, spec, old_addr_hex, addr, addr_hex, location}] lists the breakpoints set by symbol or file:line in the main executable that were planted in the new image under the same id, and breakpoints_dropped [{id, kind, addr_hex, spec, reason}] the ones removed (raw addresses, register expressions, watchpoints, shared-library symbols, names the new image lacks). trigger {command, timeout_secs} runs a shell command that drives the target (a client to connect and send, a stats-socket command) right after every thread is resumed, in the same call: no model round between the resume and the trigger, so a trigger with a short retry or receive timeout cannot give up while the target is still stopped. The result's trigger has started, pgid, running, exit_code, signal, timed_out, output (stdout and stderr together, at most 32000 bytes: head and tail around a truncation marker when longer; output_truncated, output_bytes), log_path (the output, at most 1048576 bytes: log_capped=true when cut there; output_bytes counts all of it) and duration_ms. continue never waits for the trigger: when the target stops (or exits, or times out) while it still runs, running=true and it keeps running in the background until it exits, timeout_secs runs out, or the target is detached or reset, when its process group is killed (status_path then holds its exit status; stopped_by=detach or reset); read log_path and status_path with terminal, and stop it early with kill -KILL -- -<pgid>. When the call reports a stop it already held without resuming anything, the trigger does not run (started=false, reason=target_not_resumed); a continue that fails before resuming (for example on a target that exited) fails with trigger {started: false, reason: continue_failed} in its error. kind=blocked_on_stopped_target (#468): every thread of the target sleeps in a wait (wait4/waitpid/waitid, x86_64 or i386) for a child that is another target of this session held stopped, so it is blocked on a held child; only a signal or a timer can end this wait; Petard SIGSTOPs it (found within about a second) and reports blocked_on {child_pid, syscall, children (every held child waited for)} and a note: select_target the child and continue or detach it, then continue this target. kind=sanitizer (launch sanitizer=auto, an ASan build): the target is stopped inside ASan's report function before the report prints, the process alive, with sanitizer {tool: \"asan\", type (from the shadow byte of addr: heap-use-after-free, heap-buffer-overflow, stack-buffer-overflow, stack-buffer-underflow, stack-use-after-return, stack-use-after-scope, global-buffer-overflow, initialization-order-fiasco, use-after-poison, container-overflow, dynamic-stack-buffer-overflow, intra-object-overflow, unknown-crash), addr/addr_hex, size, access (read, write), pc (the bad access's return address in user code), pc_location (its symbol+off (file:line)), frame (the backtrace frame of that pc, for frame_locals), report_function, report_text_pending: true}; read_memory on addr works. A double free or a free of a pointer malloc never returned stops the same way with type double-free or bad-free, addr the freed pointer, access free, and frame/pc/pc_location the first frame outside the ASan runtime. An agent breakpoint on a report function stays the stop's breakpoint_id. Continuing prints the report and ends in SIGABRT (abort_on_error=1): that kind=signal stop carries sanitizer {tool, type, addr_hex, access, size, pc, access_stack, alloc_stack, free_stack (each [{frame, pc, location}], heap reports), summary, report_text} parsed from the captured stderr.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 10,
                        "maximum": 600000,
                        "default": 30000,
                        "description": "Stop the target and return kind=timeout after this many milliseconds. Absent: 30000 (30 s); there is no unbounded wait, call continue again to keep running."
                    },
                    "trigger": {
                        "type": "object",
                        "description": "A shell command to start once every thread of the target is resumed (#655). It runs in the sandbox as terminal runs a command: /bin/sh -c in the project root, terminal's allowlisted environment (toolchain variables; no secrets or Petard configuration), stdin from /dev/null, its own process group. Absent: nothing runs.",
                        "properties": {
                            "command": { "type": "string", "description": "Shell command, for example a client that connects and sends a request to the server under test." },
                            "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "default": 120, "description": "Seconds from its start after which its process group is killed (timed_out=true), whether or not continue has returned. Default 120." }
                        },
                        "required": ["command"]
                    },
                    "signal": { "type": "string", "description": "What to do with the signal the current thread stopped on (stop_reason kind=signal; a SIGTRAP only when the program sent it (any si_code <= 0: SI_USER, SI_TKILL, SI_QUEUE, SI_TIMER, ...), never a breakpoint's or step's). Absent: signal_policy decides (delivered, or dropped for a pass=false signal). \"deliver\" passes it to the target, a pass=false one too; \"suppress\" drops it; a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements, at a SIGSTOP another process sent too). Suppressing a fault without moving rip past the faulting instruction (set_regs) faults again. A dropped or replaced SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT is recorded on the IR process node (signal_events). Fails when the current thread has no pending signal." }
                }
            }
        },
        {
            "name": "step",
            "description": "Single-step one instruction. stop_reason kind=step (signal SIGTRAP, siginfo of the step's trap) unless the step met a breakpoint, watchpoint, signal or exit. stop_reason.pc/pc_hex is where the thread landed, with or without a symbol (JIT, stripped code); instruction {addr_hex, bytes, text} is the instruction there, planted breakpoints read as their original bytes (absent when it cannot be read or decoded). signal and fault: as for continue. stop_reason carries events like continue. A step over a system call instruction whose call blocks (a read with no input, a long sleep) is bounded by timeout_ms: the stepped thread is then stopped and kind=timeout returned with thread_summary and idle or wakes_by_itself as for continue; its pc is past the instruction and the call restarts when it next runs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": { "type": "string", "description": "What to do with the signal the current thread stopped on (stop_reason kind=signal; a SIGTRAP only when the program sent it (any si_code <= 0: SI_USER, SI_TKILL, SI_QUEUE, SI_TIMER, ...), never a breakpoint's or step's). Absent: signal_policy decides (delivered, or dropped for a pass=false signal). \"deliver\" passes it to the target, a pass=false one too; \"suppress\" drops it; a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements, at a SIGSTOP another process sent too). Suppressing a fault without moving rip past the faulting instruction (set_regs) faults again. A dropped or replaced SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT is recorded on the IR process node (signal_events). Fails when the current thread has no pending signal." },
                    "timeout_ms": { "type": "integer", "minimum": 10, "maximum": 600000, "default": 30000, "description": "As for continue: a step still waiting in a blocking system call after this many milliseconds stops its thread and returns kind=timeout (default 30000)" }
                }
            }
        },
        {
            "name": "step_over",
            "description": "Step over the current thread's instruction: a call (any form) or a rep-prefixed string instruction runs until the next instruction is reached in this frame (same rsp, so recursion inside the call does not end it; on whichever thread the frame comes back on: a goroutine, fiber or coroutine moved to another OS thread meanwhile still ends it there, while the thread that started it lives; once that thread has exited, its stack may be a new thread's, so only its own return counts); anything else is one step, as step does (operation.over false), and so is a system call (syscall, sysenter, int n), which may not return to the next instruction (rt_sigreturn, execve, exit). Other threads run meanwhile (all-stop: every thread resumes, as with continue). The internal breakpoint is never listed (breakpoint_limits, IR) and is removed however the operation ends; a user breakpoint, watchpoint, signal, ASan report (kind sanitizer), exit or the timeout that comes first ends it with that stop (operation.completed false), as does longjmp, an exception or exit that skips the return. Another frame reaching the internal breakpoint (another thread's stack, or a deeper recursive call) is stepped past uncounted. The result is continue's, with operation {kind, target, target_hex, location, completed, passed (hits by other threads or deeper frames, stepped past)}; a stop at the internal breakpoint is stop_reason.kind step_over. signal: as for continue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": { "type": "string", "description": "What to do with the signal the current thread stopped on (stop_reason kind=signal; a SIGTRAP only when the program sent it (any si_code <= 0: SI_USER, SI_TKILL, SI_QUEUE, SI_TIMER, ...), never a breakpoint's or step's). Absent: signal_policy decides (delivered, or dropped for a pass=false signal). \"deliver\" passes it to the target, a pass=false one too; \"suppress\" drops it; a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements, at a SIGSTOP another process sent too). Suppressing a fault without moving rip past the faulting instruction (set_regs) faults again. A dropped or replaced SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT is recorded on the IR process node (signal_events). Fails when the current thread has no pending signal." },
                    "timeout_ms": { "type": "integer", "minimum": 10, "maximum": 600000, "default": 30000, "description": "As for continue: the target is stopped and the call returns kind=timeout after this many milliseconds (default 30000)" }
                }
            }
        },
        {
            "name": "step_out",
            "description": "Run until the current function (or frame levels up) returns to its caller, stopping in the caller's frame (the caller's rsp: a recursive inner return to the same address does not end it; on whichever thread the frame returns on: a goroutine, fiber or coroutine moved to another OS thread meanwhile still ends it there, stop_reason.tid and return_value are that thread's, while the thread that started it lives; once that thread has exited, its stack may be a new thread's, so only its own return counts). Fails before resuming anything when the stack does not unwind that far (no_unwind_info, outermost_frame). A caught C++ exception whose handler resumes exactly at the return address with the caller's rsp is indistinguishable from the return: it reports completed true with a meaningless return_value. Other threads run meanwhile (all-stop: every thread resumes, as with continue). The internal breakpoint is never listed (breakpoint_limits, IR) and is removed however the operation ends; a user breakpoint, watchpoint, signal, ASan report (kind sanitizer), exit or the timeout that comes first ends it with that stop (operation.completed false), as does longjmp, an exception or exit that skips the return. Another frame reaching the internal breakpoint (another thread's stack, or a deeper recursive call) is stepped past uncounted. The result is continue's, with operation {kind, target, target_hex, location, completed, passed (hits by other threads or deeper frames, stepped past)}; a stop at the internal breakpoint is stop_reason.kind step_out, and the result adds return_value {rax, rax_hex, rax_i64, eax_i32, rdx, xmm0_f64, xmm0_f32, xmm0_hex} (SysV: integers and pointers in rax, rdx:rax for 128-bit, double/float in xmm0) and returned_from (the function exited). signal: as for continue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "frame": { "type": "integer", "minimum": 0, "default": 0, "description": "Frame whose return to stop at, as backtrace numbers them: 0 returns from the current function, 1 from its caller" },
                    "signal": { "type": "string", "description": "What to do with the signal the current thread stopped on (stop_reason kind=signal; a SIGTRAP only when the program sent it (any si_code <= 0: SI_USER, SI_TKILL, SI_QUEUE, SI_TIMER, ...), never a breakpoint's or step's). Absent: signal_policy decides (delivered, or dropped for a pass=false signal). \"deliver\" passes it to the target, a pass=false one too; \"suppress\" drops it; a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements, at a SIGSTOP another process sent too). Suppressing a fault without moving rip past the faulting instruction (set_regs) faults again. A dropped or replaced SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT is recorded on the IR process node (signal_events). Fails when the current thread has no pending signal." },
                    "timeout_ms": { "type": "integer", "minimum": 10, "maximum": 600000, "default": 30000, "description": "As for continue: the target is stopped and the call returns kind=timeout after this many milliseconds (default 30000)" }
                }
            }
        },
        {
            "name": "run_to",
            "description": "Run until addr is reached (an instruction start in an executable mapping: an address inside an instruction, in data or unmapped is refused before anything runs; without a sized symbol to decode from, the boundary is not checked and operation.boundary_check says skipped), by any thread or only tid. Started at addr itself (the current thread, or tid, is at addr), that thread's instruction is stepped first, so it stops at the next arrival (a recursion's next entry). Other threads run meanwhile (all-stop: every thread resumes, as with continue). The internal breakpoint is never listed (breakpoint_limits, IR) and is removed however the operation ends; a user breakpoint, watchpoint, signal, ASan report (kind sanitizer), exit or the timeout that comes first ends it with that stop (operation.completed false), as does longjmp, an exception or exit that skips the return. Another frame reaching the internal breakpoint (another thread's stack, or a deeper recursive call) is stepped past uncounted. The result is continue's, with operation {kind, target, target_hex, location, completed, passed (hits by other threads or deeper frames, stepped past)}; a stop at the internal breakpoint is stop_reason.kind run_to. signal: as for continue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Where to stop: integer, \"0x..\" hex, symbol, symbol+off, module!symbol or file:line, as set_breakpoint" },
                    "tid": { "type": "integer", "description": "Only this thread ends the operation there (list_threads); others pass it" },
                    "signal": { "type": "string", "description": "What to do with the signal the current thread stopped on (stop_reason kind=signal; a SIGTRAP only when the program sent it (any si_code <= 0: SI_USER, SI_TKILL, SI_QUEUE, SI_TIMER, ...), never a breakpoint's or step's). Absent: signal_policy decides (delivered, or dropped for a pass=false signal). \"deliver\" passes it to the target, a pass=false one too; \"suppress\" drops it; a signal name (\"SIGTERM\") delivers that signal instead, as SI_USER from Petard's pid (SIGTRAP and SIGSTOP are refused as replacements, at a SIGSTOP another process sent too). Suppressing a fault without moving rip past the faulting instruction (set_regs) faults again. A dropped or replaced SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT is recorded on the IR process node (signal_events). Fails when the current thread has no pending signal." },
                    "timeout_ms": { "type": "integer", "minimum": 10, "maximum": 600000, "default": 30000, "description": "As for continue: the target is stopped and the call returns kind=timeout after this many milliseconds (default 30000)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "signal_policy",
            "description": "Read or change which signals stop continue and which reach the target, for the active target (gdb handle). No arguments: read only. Returns table [{signal, signo, stop, pass, default, fixed?, note?}] for every signal and changes {SIG: {stop, pass}} (the differences from the defaults, also kept on the IR process node as signal_policy; each change is appended to signal_events). Defaults: every signal stops and is delivered, except SIGCHLD, SIGWINCH, SIGURG, SIGALRM, SIGPROF, SIGVTALRM, SIGIO and SIGPWR, which pass through without a stop. stop=false: passed through (pass=true) or dropped (pass=false) without a stop. stop=true: reported as kind=signal; the next resume delivers it (pass=true) or drops it (pass=false); continue/detach {signal} overrides that for the reported stop (\"deliver\" delivers a pass=false one). SIGKILL and SIGSTOP cannot be changed. SIGTRAP's stop and pass apply only to a SIGTRAP the program sends itself (si_code <= 0: raise, kill, sigqueue, a POSIX timer's SI_TIMER) that no breakpoint claims; stop=false lets a timer-driven SIGTRAP storm through without a stop. Breakpoints, watchpoints and steps always stop and are never delivered. A fault (SIGSEGV, SIGBUS, SIGILL, SIGFPE) cannot be both stop=false and pass=false. A new launch or attach starts from the defaults.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signals": { "type": "array", "items": { "type": "string" }, "description": "Signal names (\"SIGALRM\", \"PIPE\"; real-time: \"SIGRTMIN+2\", \"SIGRTMAX-1\", \"SIG40\") to change; all are checked before any is changed." },
                    "stop": { "type": "boolean", "description": "Stop continue and report the signal (kind=signal)." },
                    "pass": { "type": "boolean", "description": "Deliver the signal to the target on resume; false drops it." }
                }
            }
        },
        {
            "name": "write_stdin",
            "description": "Write to the active target's stdin when it was launched with stdin \"pipe\" or \"pty\" (#495); any other target is refused. What the pipe (or the pty's input queue) has room for is written at once, the rest is kept and flushed by a writer thread as the target reads: the call never waits for the target, which may be stopped. Returns written (bytes in the pipe now), pending (bytes still waiting), closed, mode and record {bytes, sha256, eof}, also appended to the launch's stdin.writes and the IR process node (at most 256 records; writes_not_recorded counts the rest). eof: after data, close the pipe once it is flushed, so the target reads end of file (later writes fail); on a pty it sends the end-of-file character ^D instead. On a pty the line discipline applies: \"\\u0003\" (^C) sends SIGINT to the target, which stops continue as a signal under signal_policy, and input is echoed into the output. read_output's stdin {mode, accepted, delivered, pending, closed} shows the progress. reset and detach close the write end. A write after the target closed its end fails (EPIPE) and leaves nothing pending. While a continue runs, write_stdin is not refused as target_running: it goes straight to the pipe or pty (the tracer is not involved), with while_running true, so a target blocked in read(0) is fed and that continue returns at its next stop. Op events show only bytes=N [hex] [eof], never the data. One request is at most 4 MiB (the MCP request limit), so one call carries at most about 4 MB of data (about 2 MB as hex, less where JSON escapes it): split a larger input across calls, eof on the last.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "data": { "type": "string", "description": "Bytes to write: the string's UTF-8, or with hex true its hex digits" },
                    "hex": { "type": "boolean", "default": false, "description": "data is hex (\"0a00ff\"), for bytes that are not UTF-8" },
                    "eof": { "type": "boolean", "default": false, "description": "End the input after data (pipe: close it once flushed; pty: send ^D)" }
                },
                "required": ["data"]
            }
        },
        {
            "name": "send_signal",
            "description": "Queue a signal for the stopped target, sent from Petard's pid (SIGUSR1 to dump state, SIGTERM to exercise shutdown, SIGINT to a REPL). Nothing runs: the next continue sees it as signal_policy says; a stop signal is reported first as kind=signal with siginfo.sender_pid = Petard's pid, then continue delivers it (or continue {signal: \"suppress\"} drops it). Without tid it is process-directed (kill, SI_USER): any thread not blocking it takes it, and the stop names that thread. With tid it goes to that thread (tgkill, SI_TKILL). With value it is queued with SI_QUEUE and that si_value (rt_tgsigqueueinfo / rt_sigqueueinfo). SIGSTOP is refused (use stop) and SIGKILL too (it ends the target at once with nothing to report: use reset). Returns {queued, status (\"queued; delivered on next continue\", or why not), next, signal, tid, directed (thread|process), code_name, sender_pid, value, blocked (the target's signal mask holds it pending), policy {stop, pass}}. Recorded in signal_events on the IR process node.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": { "type": "string", "description": "Signal name (\"SIGUSR1\", \"TERM\"; real-time: \"SIGRTMIN+2\")." },
                    "tid": { "type": "integer", "description": "A thread of the target (list_threads). Absent: the process." },
                    "value": { "type": "integer", "description": "si_value (sigqueue): the signal is sent with SI_QUEUE. A negative value is sent as its 64-bit two's complement." }
                },
                "required": ["signal"]
            }
        },
        {
            "name": "read_memory",
            "description": "Read target memory. Returns data_hex.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "len": { "type": "integer", "description": "Byte length" }
                },
                "required": ["addr", "len"]
            }
        },
        {
            "name": "write_memory",
            "description": "Write target memory from hex-encoded bytes, or one struct field by name: addr = the instance, type + field (dotted for nested, e.g. hdr.len) + value, and the bytes are encoded from DWARF (scalars only; out-of-range values are refused). For wrong live values / traps: call this to prove the fix under the debugger BEFORE editing source. A live patch proves a fix only for this process; you must still promote it to source (workspace_patch or workspace_write), build and test, and call project before ending the turn. A write that reaches a byte of a no_agent_write memory guard (list_memory_guards) is refused before anything is written, with error guarded naming the guard and how it was reached (via): by address, through a target sharing the guarded address space, or through another mapping of the same file pages; what cannot be told is refused. Writes next to the range go through.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "data": { "type": "string", "description": "Hex-encoded bytes" },
                    "type": { "type": "string", "description": "With field: struct/union/typedef name of the instance at addr" },
                    "field": { "type": "string", "description": "Member to write instead of data, e.g. len or hdr.len" },
                    "value": { "type": ["integer", "number", "string", "boolean"], "description": "With field: the new value (integer, \"0x..\", \"-3\", or a float for float fields)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "asan_shadow",
            "description": "AddressSanitizer targets only (#500): read ASan's shadow memory for [addr, addr+len) of a stopped target and say whether every byte is addressable, and if not, why. Shadow address (addr >> 3) + offset; the offset is read from __asan_shadow_memory_dynamic_address, else the x86-64 default 0x7fff8000. Returns addressable (from the shadow only: it does not mean the address is mapped), first_bad (\"0x...\", the first unaddressable byte), reason (its granule's shadow byte named: addressable (00), partial: first N of 8 bytes addressable (0N), heap redzone (fa, ASan marks both sides of a chunk with it), heap right redzone (fb), freed heap (fd), stack left/mid/right redzone (f1/f2/f3), stack after return (f5), stack use after scope (f8), global redzone (f9), global init order (f6), user poisoned (f7), container overflow (fc), array cookie (ac), intra-object redzone (bb), left/right alloca redzone (ca/cb), ASan internal (fe), unknown poison), region {start, end, class, capped?} (the run of granules with that same shadow byte around first_bad, else around addr; a partially addressable granule is a run of one), map (up to 3 lines of 8 shadow bytes, 64 application bytes each, the granule of interest in brackets), shadow_addr_hex, shadow_offset_hex and shadow_offset_source. Refused on a target without the ASan runtime, and for addresses outside ASan's application memory (the shadow and the shadow gap).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "len": { "type": "integer", "minimum": 1, "maximum": 65536, "default": 8, "description": "Bytes from addr to check" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "asan_poison",
            "description": "AddressSanitizer targets only (#500): poison (or with unpoison: true, unpoison) [addr, addr+len) in ASan's shadow, as __asan_poison_memory_region / __asan_unpoison_memory_region would, so the target's next access to it stops continue with kind=sanitizer, type use-after-poison. addr must be 8-byte aligned (ASan poisons whole granules; an unaligned addr is refused with the aligned ranges to use instead). Whole granules become f7 (00 to unpoison); a last partial granule is poisoned only when none of its bytes past the range is addressable (else it is left, tail_note says why); unpoisoning widens a partially addressable or poisoned last granule to at least its first len % 8 bytes and leaves a fully addressable one (00) as it is. Unpoisoning over ASan's own markings (freed heap fd, heap redzones fa/fb, stack redzones f1/f2/f3, stack after return f5, use after scope f8, global redzone f9) returns a warning naming them: ASan no longer detects bad accesses there. The shadow write is a memory write like write_memory: recorded in the memory ledger (tool asan_poison, before and after bytes) and as an IR Patch node, refused at the exit stop. Returns ok, the shadow write's addr and len, addr_hex, len, unpoison, shadow_addr_hex, granules, shadow_before, shadow_after, tail_note and warning. Refused on a target without the ASan runtime and for addresses outside ASan's application memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "len": { "type": "integer", "minimum": 1, "maximum": 1048576, "description": "Bytes from addr" },
                    "unpoison": { "type": "boolean", "default": false, "description": "Make the range addressable again instead" }
                },
                "required": ["addr", "len"]
            }
        },
        {
            "name": "pin_memory",
            "description": "Pin a memory range of the active target (#501): its bytes are kept, and every stop continue or step hands back re-reads it and lists what changed since the target's previous stop in stop_reason.changed (absent when nothing did). With type (a struct, union or typedef in the main executable's DWARF) and no len, len is sizeof(type) and changes are named per field ({pin, label, field, addr_hex, old, new}; non-scalar fields as old_hex/new_hex), nested members dotted (hdr.len); without type, per span of changed bytes ({pin, addr_hex, span: \"+0x8..+0xf\", old_hex, new_hex}). Hex shows at most 32 bytes (bytes gives the full length); at most 20 rows per stop (changed_truncated, changed_total). A pin that cannot be read at a stop stays a pin: the stop reports {pin, unreadable, error} once, and the next readable stop is compared with the last bytes read. When only some of its pages read (part unmapped), those pages are still compared and the row adds unreadable_ranges ([\"+0x1000..+0x1fff\"]), reported again when they change. An exec drops the target's pins (stop_reason.pins_dropped). Pins of a target that exited keep their last snapshot, marked ended, until the next pin_memory or unpin_memory; detach and reset drop the target's pins, so they never come back on a later target with the same pid. At most 32 pins and 65536 pinned bytes per session. Cost: one process_vm_readv per pin per reported stop; auto-resumed hits (log breakpoints, false conditions) read nothing. Returns {pin_id, target, addr, addr_hex, len, type, fields, label, pins, pinned_bytes}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "len": { "type": "integer", "minimum": 1, "description": "Bytes to pin; default sizeof(type)" },
                    "type": { "type": "string", "description": "Struct/union/typedef of the object at addr: gives len and names changed fields" },
                    "label": { "type": "string", "maxLength": 128, "description": "Shown on every row of this pin; at most 128 characters, not empty or only whitespace or invisible characters, no control characters other than tab (C0, DEL, C1), line separators, bidi controls, Unicode tag characters or the unassigned rest of their block (U+E0080..U+E00FF, U+E01F0..U+E0FFF), a variation selector not right after a base it applies to, or more invisible characters than visible ones (the joiners and selectors of an emoji sequence do not count)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "unpin_memory",
            "description": "Remove a pin (#501), or every pin with pin_id \"all\". Returns {unpinned, pins, pinned_bytes}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin_id": { "type": ["integer", "string"], "description": "A pin id from pin_memory, or \"all\"" }
                },
                "required": ["pin_id"]
            }
        },
        {
            "name": "list_pins",
            "description": "The session's pins (#501): [{pin_id, target, live, addr, addr_hex, len, type, fields, label, unreadable, error, ended}] (ended: how its target left: exited, signaled, gone (a call found the process gone, ESRCH, with no exit status seen) or dead (a sweep found it no longer alive)), count, pinned_bytes, max_pins (32), max_pinned_bytes (65536).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "memory_diff",
            "description": "Compare pinned ranges now (#501), on demand, without moving their snapshots: since last_stop (default; what the next stop would report), since pin (the bytes when pinned), or against {target: \"pid:N\"}: the same addresses in another target of this session, e.g. a fork child after attach (the same addresses are valid after fork); rows then read old from that target and new from this one. Rows as in stop_reason.changed (per field with type, else per byte span), at most 200 (truncated, changed_total). pins: [{pin, live, changed, unreadable, unreadable_ranges, unreadable_in_other, error}]; pages in unreadable_ranges show no change. A pin of a target that exited compares its last snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin_id": { "type": "integer", "description": "One pin; default every pin of the active target" },
                    "since": { "type": "string", "enum": ["last_stop", "pin"], "description": "Compare with the bytes at the previous stop (default) or at pin time" },
                    "against": {
                        "type": "object",
                        "properties": { "target": { "type": "string", "description": "pid:N of another traced target" } },
                        "required": ["target"],
                        "description": "Compare with the same range in another target instead"
                    }
                }
            }
        },
        {
            "name": "dirty_pages",
            "description": "Which pages a run wrote (#502), from the kernel's soft-dirty bits. At a stop, arm: true clears the target's bits (writable regions over 256 MiB are skipped unless include_large; diff: true also copies writable memory, at most 32 MiB, to byte-diff against later). At a later stop, {} lists the writable pages written since: regions [{region, path, perms, start_hex, end_hex, pages, ranges: [{start_hex, end_hex, pages, label, class, sections, symbols, also_petard}]}] with coalesced ranges (at most 50; ranges_total, truncated), the addr_info label of each range and, in a module image, the data symbols it holds; total_pages, since_epoch, method (pagemap_scan on Linux 6.7+, else pagemap). Pages only Petard wrote (write_memory, breakpoints in writable memory) are left out and counted in petard_only_pages; a page the program wrote as well, other bytes or over Petard's own, has also_petard; a page whose other writer cannot be told is kept as also_petard and counted in petard_unknown_pages. With an arm-time copy, diff lists changed byte spans [{addr_hex, span, old_hex, new_hex, bytes}] (at most 100, only when at most 256 pages were written). Mappings created or grown since the arm (new mmaps, thread stacks, brk growth), which the kernel marks soft-dirty whole, never count missing pages; their present pages count as written only when the arm-time copy shows a change, else they are listed apart in new_or_grown_since_arm [{region, start_hex, end_hex, change: new|grown|flagged, present_pages, ranges}] with new_or_grown_pages. Without diff, a later adjacent mmap that merges into an old mapping demotes that mapping's written pages to grown; arm with diff: true to keep them as written. A region backed by huge pages says so (thp_kib or page_kib, granularity_note). rearm: true arms again after the report. method: auto (default), pagemap or pagemap_scan; the pagemap fallback scans at most 16 GiB of one region even with include_large. An exec, exit, detach or reset drops the arm and its copy, and the next call says which. Without soft-dirty support (kernel without CONFIG_MEM_SOFT_DIRTY) the result is {supported: false, status: unsupported, reason}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "arm": { "type": "boolean", "description": "Clear the soft-dirty bits now (start a new interval)" },
                    "diff": { "type": "boolean", "description": "With arm: copy writable memory to diff against; with a report: false skips the diff" },
                    "include_large": { "type": "boolean", "description": "With arm: also scan writable regions over 256 MiB" },
                    "rearm": { "type": "boolean", "description": "After the report, arm again" },
                    "method": { "type": "string", "enum": ["auto", "pagemap", "pagemap_scan"], "description": "How the bits are read (default auto: pagemap_scan when the kernel has it)" }
                }
            }
        },
        {
            "name": "get_regs",
            "description": "Get registers (x86_64) of the current thread and pc_location (symbol+off (file:line) of rip). set gp (default): regs holds the general-purpose values as integers (pass them back to set_regs); regs_hex has the same keys as lowercase \"0x...\" strings, for tag bits, alignment and pointer-compression cage bases. set fp: x87 (fcw/fsw/ftw/fop/fip/fdp, top, rounding, precision, raised/unmasked exceptions, st0-st7 as 80-bit hex plus an f64 approximation) and mxcsr (value, hex, rounding, flush_to_zero, denormals_are_zero, raised, unmasked, mask). set sse: mxcsr and xmm0-xmm15. set avx: mxcsr, ymm0-ymm15 and xstate (xstate_bv, xcr0, components, sizes); an error when the CPU has no AVX. set all: regs, regs_hex, x87, mxcsr, xmm, and ymm and xstate when AVX is there. Vector registers are {hex} plus, with view, lanes from lane 0 up. AVX-512 (k0-k7, zmm) is not read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "set": { "type": "string", "enum": ["gp", "fp", "sse", "avx", "all"], "description": "Register set (default gp: the general-purpose registers only)" },
                    "view": { "type": "string", "enum": ["hex", "f32", "f64", "u32", "u64", "u8"], "description": "With set sse, avx or all: also show xmm/ymm as lanes of this type (default hex only); non-finite floats are \"nan\", \"inf\", \"-inf\"" }
                }
            }
        },
        {
            "name": "set_regs",
            "description": "Set registers from a partial or full regs object, under the names get_regs returns. Each value is an integer (a negative one as its 64-bit two's complement: -1 is 0xffffffffffffffff) or a \"0x...\" string of at most 64 bits, so get_regs' regs and regs_hex both pass back as they are. Any other value or an unknown name is an error naming the register, and then no register is written. A write that moves rip clears EFLAGS.RF unless it changes RF itself, so a hardware breakpoint at the new rip fires. Float and vector registers: xmm0-xmm15 (128 bits) and ymm0-ymm15 (256 bits, needs AVX) take a \"0x...\" string of at most 32 or 64 hex digits or one lane view with exactly its lane count ({\"f64\": [42.0, 0]}, f32, u64, u32, u8); an xmm write keeps the ymm upper half. st0-st7 take a number or a \"0x...\" string of at most 20 hex digits (80 bits); mxcsr (within mxcsr_mask), fcw, fsw, fop and ftw (the abridged 8-bit tag word) take integers or \"0x...\" strings. Refused at an exit stop (kind=exiting, or the thread's own thread_exiting): the exit cannot be cancelled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "regs": { "type": "object" }
                },
                "required": ["regs"]
            }
        },
        {
            "name": "force_return",
            "description": "Make the current function return now with a chosen value, without running the rest of its body: the fastest in-memory proof of an error path (allocator returns NULL, parser returns -1). Pops frames 0..frame of the current thread using .eh_frame (no frame pointer assumed): sets rip to the return address, rsp to the CFA, restores the callee-saved registers the popped code saved, and sets rax (and rdx, xmm0). Only scalar, {rax, rdx} and xmm0 returns are filled in. Refused when the thread is not stopped, is at an exit stop (kind=exiting or its thread_exiting; the exit cannot be cancelled) or the frame cannot be unwound, and (unsafe_pop) when a callee-saved register cannot be restored (e.g. no CFI past the first instruction) or the function returns through a hidden sret pointer (a struct over 16 bytes, or a C++ class non-trivial for the purposes of calls: a non-trivial copy/move constructor or destructor, a virtual function or base, or only deleted copy/move constructors; also a class the DWARF cannot classify) or a long double; force: true pops anyway. A float/double return given only value, or an integer return given only float, gives exact: false and a warning (pass the register the caller reads). float is written at the DWARF return type's width; a float_size that disagrees is converted, with exact: false. Skipped code does not run: its frees, unlocks and cleanups do not happen. The result reports returned_from, to, old/new pc and sp, value, popped frames and the registers changed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "value": { "type": ["integer", "string", "object"], "description": "Return value for rax: integer (-1, 0), \"0x..\", a symbol or register expression, or {rax, rdx} for a 128-bit or two-register return. Omit to leave rax as it is (void functions)" },
                    "float": { "type": "number", "description": "Floating-point return value for xmm0 (float/double functions)" },
                    "float_size": { "type": "integer", "enum": [4, 8], "description": "4 for a float return, 8 for a double; only with float. Defaults to the DWARF return type's width (8 without DWARF); a float_size that disagrees with it is converted, with exact: false" },
                    "frame": { "type": "integer", "minimum": 0, "default": 0, "description": "Return from this backtrace frame (physical frames, numbered as backtrace does; inlined calls are not frames): frames 0..frame are popped and its caller resumes" },
                    "force": { "type": "boolean", "default": false, "description": "Pop despite an unsafe_pop (registers the unwinder cannot restore keep their current values; an sret or long double return is not filled in)" }
                }
            }
        },
        {
            "name": "set_breakpoint",
            "description": "Plant a breakpoint or data watchpoint at addr (a symbol, file:line, address or register expression; *(u64)$rsp at a function entry is the return address). The result has spec (what addr named; null for an address) and portable: a spec (symbol, symbol+off, module!symbol, file:line, not scoped to threads) is kept per project and binary with its kind, condition, action and capture, and every later launch of the binary plants it again (launch breakpoints, list_breakpoints, #438); an address or register expression is portable: false (portable_note) and is not kept. A bare Go function name (main.main) is placed right after its stack check (cmp [r14+0x10]; jbe to runtime.morestack), so a goroutine that grows its stack or is preempted at the check does not stop twice for one call; the frame there is still the entry's (*(u64)$rsp is the return address, arguments in registers) and the result adds function_entry_hex and placement. name+0 stops at the entry itself; a Go function without the check (optimized leaf, nosplit) stays at its entry. kind=software (int3, default), hardware (execute, DR slot), watch_write (stop after a write of len bytes) or watch_rw (after a read or write). Watchpoints share the 4 DR slots with hardware breakpoints; addr must be aligned to len. The stop reports old/new bytes and the instruction after the access. An address inside an instruction of its function is refused for software (pass force) and warned for hardware. Software breakpoints at one address share one int3 (the result lists shares_site_with): a hit raises hit_count of every id there (raw hits, also for an id whose condition is false), each id's condition and action is evaluated, and the stop reports the lowest stopping id as breakpoint_id with the others in also_hit. A hardware and a software breakpoint at one address work the same way: one stop per pass, counted for each id. One instruction that hits several watchpoints is one stop: the lowest stopping id as breakpoint_id, the others in also_hit, and watches with each one's old/new bytes. A hardware execute breakpoint on the instruction after a watched access is folded into that same stop (counted, its condition and action evaluated, its id in also_hit or breakpoint_id). When the target execs, a breakpoint set by symbol or file:line in the main executable is looked up in the new image and planted there; any other breakpoint or watchpoint is removed (the next stop lists both). A software breakpoint inside a no_agent_write memory guard is refused unless the address is in an executable mapping (error guarded); removing one restores the saved byte only while the site still holds 0xCC (original_not_restored otherwise).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp)" },
                    "kind": { "type": "string", "enum": ["software", "hardware", "watch_write", "watch_rw"], "default": "software" },
                    "len": { "type": "integer", "enum": [1, 2, 4, 8], "description": "Watchpoint length in bytes (default 8)" },
                    "condition": { "type": "string", "description": "Only stop (or log) when non-zero, evaluated on the hitting thread, in the evaluate grammar: registers, globals by symbol name (g_flag, &g_buf, libc.so.6!environ), numbers, + - *, *(u8|u16|u32|u64) loads, == != < <= > >= (unsigned 64-bit), && || ! (0 or 1, C precedence, short-circuit: a load right of && or || is not read when the left side decides) and parentheses, e.g. \"rdi == 3\" or \"rdi > 5 && *(u32)(rsi+16) != 0 && g_flag == 1\". Compiled when set: every symbol, short-circuited sides included, is resolved then to its current address (hits look nothing up) and an unknown or unusable name is refused; a library not loaded yet cannot be named (set the condition once it is). The result lists the bound symbols in condition_symbols; an exec resolves them again in the new image, and drops the breakpoint when they no longer resolve. Thread atoms: tid (or $tid), thread_name == \"worker\" / != (the thread's comm, at most 15 bytes; the only string literals besides caller's) and caller(\"function\"[, N]) (1 when the function, a symbol, module!name or a file:line in it, holds a return address in frames 1..N, N 1-32, default 8; resolved when set, unknown is refused; a function that left by a tail call (jmp) has no frame, so caller() is 0 for it). Bare tid and thread_name are these atoms: write `tid` in backticks for a target symbol of that name. caller() unwinds the stack once per hit that reaches it: put it last in an && chain, e.g. rdi != 0 && caller(\"luaV_finishset\"). Hits whose condition is false (other threads too) resume and count in condition_false_hits." },
                    "action": { "type": "string", "enum": ["stop", "log"], "default": "stop", "description": "log: record each hit (thread, source line, watch old/new) and keep running; continue returns at the next real stop with stop_reason.logged.logged_hits (hit_log rows written), hit_summary groups the hits, hit_log lists them in order with timestamps" },
                    "capture": { "type": "array", "items": { "type": "string" }, "maxItems": 4, "description": "action=log only: up to 4 evaluate expressions read on the hitting thread at each logged hit, e.g. [\"rdi\", \"*(u64)(rdi+8)\", \"*(u32)(rsi+16)\"]; symbols resolve when set, as for condition; hit_log shows them per row as captures {expr: \"0x..\"}" },
                    "threads": { "type": "array", "items": { "type": "integer" }, "minItems": 1, "description": "Only these threads (tids of the target, list_threads) hit it; omit for every thread. hardware, watch_write and watch_rw: the DR slot is programmed on these threads only, so other threads never trap and run at full speed (no probe effect), and threads created later never get it. software: the int3 is in shared memory, so every thread still traps; other threads are stepped past it without counting a hit, reading the condition or logging, counted in continue's stop_reason.logged.scoped_skips (each skip still stops and resumes the target: the probe effect stays). The result echoes threads, live_threads, orphaned (every listed thread has exited: it can never fire again) and traps_other_threads (true for software); breakpoint_limits lists them under thread_scoped. An exec drops scoped breakpoints" },
                    "force": { "type": "boolean", "default": false, "description": "Plant a software breakpoint even inside an instruction (refused by default: its int3 corrupts the instruction). Without a sized function symbol (JIT code, stripped binaries) the boundary is not checked and the result says boundary_check: skipped. A raw address after data embedded in .text, with no symbol or line-table row between them, can be misreported as inside an instruction: check with disassemble and pass force" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "hit_summary",
            "description": "Hits recorded by action=log breakpoints/watchpoints, grouped by breakpoint and source line (watchpoints: the writing instruction's line) with per-thread counts and watched-value changes. Counts cover the current launch/attach only (pid in the result); each launch, attach or exec of the target starts a fresh log and the run before it stays readable with previous=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "breakpoint_id": { "type": "integer", "description": "Only this breakpoint" },
                    "recent": { "type": "boolean", "default": false, "description": "Also list the last 10 individual hits" },
                    "clear": { "type": "boolean", "default": false, "description": "Reset the log after reading" },
                    "previous": { "type": "boolean", "default": false, "description": "Read the run before the current launch/attach" },
                    "ring": { "type": "integer", "minimum": 1, "maximum": 100000, "description": "Rows kept for hit_log in the current run (default 200 per launch/attach, about 256 bytes per row); older rows are evicted and counted as dropped" }
                }
            }
        },
        {
            "name": "hit_log",
            "description": "Logged hits one row each, in sequence order across threads: {n, t_ns, dt_us_since_prev, tid, at, breakpoint_id, captures, old_hex/new_hex (watchpoints), held}. t_ns is CLOCK_MONOTONIC when the tracer collected the stop; held=true marks a stop collected while the threads were being stopped after another hit (its t_ns is its collection time; the hit itself happened at or before it, possibly before the previous row's). Order is the tracer's observation order: two hits racing in one all-stop round may be swapped. Page with since_n=next_n; dropped/missed report rows the ring (hit_summary ring) evicted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_n": { "type": "integer", "minimum": 0, "description": "First sequence number to return (default: the oldest kept); pass the previous next_n to page" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 50 },
                    "tid": { "type": "integer", "description": "Only this thread" },
                    "breakpoint_id": { "type": "integer", "description": "Only this breakpoint" },
                    "previous": { "type": "boolean", "default": false, "description": "Read the run before the current launch/attach" },
                    "record": { "type": "boolean", "default": false, "description": "Store the returned rows as a Trace IR node (trace_node_id) linked to the active process" }
                }
            }
        },
        {
            "name": "type_layout",
            "description": "DWARF layout of a struct/union/typedef in the target binary, one line per member: `+offset name: type [size]`. offset is null when unknown (a DWARF location expression Petard does not evaluate, a bitfield it cannot place): `+?` in the line, and no address, value or write. A bitfield line reads `bits a..b of the struct (bytes c..d, type size n)` in place of `[size]` (bit_offset/bit_size per member), or `N bits at an unknown position (type size n)` when its bits cannot be placed (bit_offset null); on a big-endian target bits count from each byte's most significant bit. A C++ base class is a member named by its class, `+offset Base: base struct Base [size]` (base: true; scoped, e.g. `n1::B` or `::A`, when another member or base takes its name; a class named only by a typedef takes the typedef's name, e.g. `n1::T`; depth expands its members as `Base.b0`); a virtual base reads `+? V: virtual base struct V [size]` (virtual: true, offset null) unless addr is given, when its offset is read from the instance's vtable (offset_from_vtable: true). With addr (an address or symbol), also each member's address and current scalar value (`@0x… = v`), so a field can be read or watched by name; a pointer that lands on a symbol shows it (`= 0x… <g_pair>`); an enum member reads by name (`= BLUE`, flags `= (A | B)`), a char array or char * as its string (`= \"GET\"`, `= 0x… \"hi\"`; value_text with detail). depth=N expands nested struct/union members N levels (`hdr.len`, offsets from the outer struct). For large structs pass fields to list only matching members; member_count is the full count. detail=true returns per-member objects. To change a field, use write_memory with type + field + value.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "description": "Type name, e.g. WavpackContext" },
                    "addr": { "type": ["integer", "string"], "description": "Optional base address of an instance: integer, \"0x..\" hex, symbol, symbol+off, or a register expression ($rdi, *(u64)($rsp+8))" },
                    "fields": { "type": "array", "items": { "type": "string" }, "description": "Only these members: the exact name if one matches, else names containing it (case ignored)" },
                    "depth": { "type": "integer", "default": 0, "description": "Expand nested struct/union members this many levels (max 4)" },
                    "detail": { "type": "boolean", "default": false }
                },
                "required": ["type"]
            }
        },
        {
            "name": "print_value",
            "description": "A typed value at an address rendered gdb-like within a budget, read-only: `{len = 3, next = 0x55d0… -> {key = 7, next = 0x0}, name = \"GET\", '\\000' <repeats 12 times>, flags = (FLAG_A | FLAG_B), data = {1, 2, 3, 4... (+36)}}`. Structs and unions show every member (a union all of its members, each read from the same bytes), anonymous members inline, bitfields as their value; arrays up to max_elems with runs of more than 10 equal elements collapsed (`0 <repeats 12 times>`); char arrays and char * as C strings (escaped, up to max_string); enums by enumerator name, flag enums as `(A | B)` with `unknown: 0x..` for unnamed bits, other values as numbers; pointers as `0x… <symbol>`, `0x0` for NULL, followed one level per depth (`-> {...}`), `<cycle>` when they point back into the value being printed, `<unreadable>` when the target cannot be read; function pointers by symbol. A flexible array member reads `<flexible array at 0x…, length unknown>`. Every cut is marked in the text (`{...}` at depth, `... (+N)` elements, `...` after a string, `<max_bytes>`, `... <max_output>`) and named in truncated_by (depth, elements, string, max_bytes, max_output); truncated is true when any applied. max_bytes caps the target bytes read in all. Returns {type, addr_hex, size, text, truncated, truncated_by, bytes_read, module}. A C expression (`expr`, `frame`) is not taken yet: it waits for the evaluator (#443).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address of the value: integer, \"0x..\" hex, symbol or &symbol, symbol+off, or a register expression ($rdi, *(u64)($rsp+8))" },
                    "type": { "type": "string", "description": "C type of the value: struct obj, union u, enum e, a typedef or base type, with * and [N] (char *, int[40], struct node *[4]). Optional when addr names a global variable: its DWARF type is used" },
                    "depth": { "type": "integer", "default": 2, "minimum": 0, "maximum": 8, "description": "Levels of nested structs and followed pointers" },
                    "max_elems": { "type": "integer", "default": 16, "minimum": 1, "maximum": 1000, "description": "Array elements shown per array (a collapsed run counts once)" },
                    "max_bytes": { "type": "integer", "default": 4096, "minimum": 1, "maximum": 1048576, "description": "Target bytes read in all" },
                    "max_string": { "type": "integer", "default": 256, "minimum": 1, "maximum": 65536, "description": "Characters shown per string" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "select_thread",
            "description": "Make a thread current: get_regs, set_regs, backtrace and step act on it. Stops make the stopping thread current; list_threads shows every thread with its pc.",
            "inputSchema": {
                "type": "object",
                "properties": { "tid": { "type": "integer" } },
                "required": ["tid"]
            }
        },
        {
            "name": "backtrace",
            "description": "Call stack of the stopped target, one line per frame: `#n pc symbol+off (file:line)`. Unwinds with .eh_frame rules, falling back to frame pointers, and through kernel signal frames: a frame returning to an rt_sigreturn trampoline (glibc's __restore_rt, or a hand-written SA_RESTORER without CFI) continues into the interrupted code at its exact pc from the frame's ucontext (`[interrupted by SIGSEGV]`; with detail unwound_by signal_frame, signal_frame true, signal and signal_source). The trampoline is code an FDE marks as a signal frame, or, with no FDE, a symbol starting with the sigreturn code (the same bytes after a call are not one). signal is the one Petard delivered to the thread there (signal_source delivery); without that record (a frame from before an attach) the masks name it only when unambiguous and the frame's siginfo agrees (sigmask_and_siginfo), else null (`[interrupted by a signal]`). Pass detail=true for per-frame objects (pc, sp, symbol, file, line, unwind method).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "max_frames": { "type": "integer", "default": 32 },
                    "detail": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "frame_locals",
            "description": "Parameters and locals of a stack frame by name, from DWARF: one line per variable, `param p: int * @0x7ffe… = 0x7ffe…` (address and current scalar value) or `local n: long (in rbx) = 5`; a struct or array (a struct parameter by value included) shows compactly as print_value renders it (depth 1, 4 elements: `= {len = 3, next = 0x…, name = \"GET\", arr = {1, 2, 3, 4... (+36)}}`), an enum by name, a char * with its string. frame 0 is the innermost (as numbered by backtrace). Stack and static variables work in every frame. Register-held ones: every register in frame 0 and in a frame a signal interrupted (from its ucontext); in callers the callee-saved registers the unwinder recovered (rbx, rbp, r12-r15, from the CFI's saved slots, detail via `unwound rbx`), while caller-saved ones (rax, rcx, rdx, rsi, rdi, r8-r11) say `caller-saved register, not preserved across the call`. Pass names to keep only matching variables, detail=true for per-variable objects with the DWARF location.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "frame": { "type": "integer", "default": 0, "description": "Frame number from backtrace" },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Only these variables: the exact name if one matches, else names containing it (case ignored)" },
                    "detail": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "lookup_symbol",
            "description": "Resolve symbols in the live target. An address returns its symbol+off and file:line; a name, symbol+off or file:line returns its runtime address (PIE base applied); any other text searches symbol names, demangled and mangled. C++ names are demangled (ns::Widget::poke(int)) and resolve by full signature, mangled name, or the name without parameters unless it is overloaded; search rows and location carry mangled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 20 }
                },
                "required": ["query"]
            }
        },
        {
            "name": "addr_info",
            "description": "Classify any address in the live target: module image (ELF section and symbol+off), [heap], the stack of which thread (sp-relative), a thread's TCB or static TLS (fs_base-relative), the guard page below a stack, JIT code, anonymous memory, null page or unmapped. Returns class, a one-line summary, the containing region (perms, offset, inode, path), section, symbol, thread_stack_of, tcb_of and tls_of.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rsp, *(u64)$rdi)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "search_memory",
            "description": "Find bytes, a string or an integer anywhere in the stopped target's memory (#505), instead of reading hex word by word: \"where is this magic value / string / byte pattern\". Pass exactly one of pattern_hex, string (its bytes, no NUL) or value {int, size, endian}. Returns hits [{addr, addr_hex, where (addr_info summary, e.g. \"[heap] +0x3a10\", \"t .data g_table+0x18\", \"stack of thread N (sp+0x..)\"), class}], hit_count, scanned_bytes, scanned_regions, skipped_regions [{start_hex, end_hex, len, path, reason}] (left out by the region rules, unmapped parts of a range, pages that failed to read), max_hits, max_bytes, truncated and truncated_by. Reads in 1 MiB chunks through process_vm_readv (then /proc/pid/mem per page); planted software breakpoint bytes read as the original bytes. One memory ledger read op per call, with the regions and hit count, not the bytes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern_hex": { "type": "string", "description": "Bytes as hex (spaces allowed), up to 4096 bytes" },
                    "string": { "type": "string", "description": "Text to find, as its UTF-8 bytes (no terminating NUL)" },
                    "value": { "type": "object", "description": "An integer: int (number, \"0x..\" or \"-3\"), size 1, 2, 4 or 8 (default 8), endian little (default) or big", "properties": { "int": { "type": ["integer", "string"] }, "size": { "type": "integer", "enum": [1, 2, 4, 8], "default": 8 }, "endian": { "type": "string", "enum": ["little", "big"], "default": "little" } }, "required": ["int"] },
                    "align": { "type": "integer", "enum": [1, 2, 4, 8, 16], "default": 1, "description": "Only hits at addresses that are multiples of this" },
                    "regions": { "type": "array", "items": { "type": "string" }, "description": "Region classes heap, stack, anon (anonymous mappings, thread stacks included), data (file-backed, not executable: .data, .bss, .rodata), code (file-backed executable, [vdso]) or all; or explicit \"0xstart-0xend\" ranges (not mixed with classes). Default: heap, stack, anon and data. Never read: mappings without r (guards, ---p), [vvar], [vsyscall], devices. Anonymous mappings over 256 MiB (ASan shadow, MAP_NORESERVE arenas) are read only through a range." },
                    "max_hits": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 20, "description": "Hits returned at most; more sets truncated (truncated_by max_hits)" },
                    "max_bytes": { "type": "integer", "minimum": 1, "maximum": 2147483648_u64, "default": 268435456, "description": "Bytes read at most (256 MiB default, 2 GiB max); reaching it sets truncated (truncated_by max_bytes)" }
                }
            }
        },
        {
            "name": "who_points_to",
            "description": "Find every 8-byte aligned word whose value points into [addr, addr+len) (#505): \"who still points at this freed object\". Same regions and bounds as search_memory. Returns hits [{addr, addr_hex, where (addr_info summary, e.g. \"[heap] +0x3a10\", \"t .data g_table+0x18\", \"stack of thread N (sp+0x..)\"), class}], hit_count, scanned_bytes, scanned_regions, skipped_regions [{start_hex, end_hex, len, path, reason}] (left out by the region rules, unmapped parts of a range, pages that failed to read), max_hits, max_bytes, truncated and truncated_by. Reads in 1 MiB chunks through process_vm_readv (then /proc/pid/mem per page); planted software breakpoint bytes read as the original bytes. One memory ledger read op per call, with the regions and hit count, not the bytes. Each hit also has value_hex and target_offset (which byte of the range it points at); target {addr_hex, len, where} describes the range.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rsp, *(u64)$rdi)" },
                    "len": { "type": "integer", "minimum": 1, "default": 1, "description": "Bytes from addr a pointer may point at (an object's size)" },
                    "regions": { "type": "array", "items": { "type": "string" }, "description": "Region classes heap, stack, anon (anonymous mappings, thread stacks included), data (file-backed, not executable: .data, .bss, .rodata), code (file-backed executable, [vdso]) or all; or explicit \"0xstart-0xend\" ranges (not mixed with classes). Default: heap, stack, anon and data. Never read: mappings without r (guards, ---p), [vvar], [vsyscall], devices. Anonymous mappings over 256 MiB (ASan shadow, MAP_NORESERVE arenas) are read only through a range." },
                    "max_hits": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 20, "description": "Hits returned at most; more sets truncated (truncated_by max_hits)" },
                    "max_bytes": { "type": "integer", "minimum": 1, "maximum": 2147483648_u64, "default": 268435456, "description": "Bytes read at most (256 MiB default, 2 GiB max); reaching it sets truncated (truncated_by max_bytes)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "telescope",
            "description": "Show words of memory from addr as labelled pointer chains (#505), one line per word, e.g. \"+0x08: 0x4052a0 <[heap] +0x2a0> -> 0x4052c0 <[heap] +0x2c0> -> NULL\". Each word is dereferenced up to depth times; a chain ends at NULL (end null), a value that points at no mapping (value), memory that cannot be read (unreadable), printable bytes (string, with a preview in string), an address already visited (cycle) or the depth limit (depth). Labels are addr_info summaries. Returns addr_hex, where and words [{offset, addr_hex, chain [{value_hex, label}], end, string?, line}].",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rsp, *(u64)$rdi)" },
                    "words": { "type": "integer", "minimum": 1, "maximum": 64, "default": 8, "description": "8-byte words from addr" },
                    "depth": { "type": "integer", "minimum": 1, "maximum": 16, "default": 3, "description": "Dereferences per word" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "disassemble",
            "description": "Decode x86-64 instructions in the live target (Intel syntax). addr takes an address, symbol, symbol+off, file:line or register expression ($rip); without addr it starts a few instructions before the current pc. Each instruction has addr_hex, bytes, text, symbol+offset (at), the source line where it changes, branch targets with their symbol, and the breakpoint id where one is set; breakpoint bytes are masked back to the original instruction and the current pc is flagged. Give count (default 16) or a byte range (bytes).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Address: integer, \"0x..\" hex, symbol, symbol+off, module!symbol, file:line, or a register expression ($rip, $rsp+0x20, *(u64)$rsp). Default: a few instructions before the current pc" },
                    "count": { "type": "integer", "default": 16 },
                    "bytes": { "type": "integer", "description": "Decode every instruction in this many bytes instead of count (max 8192)." }
                }
            }
        },
        {
            "name": "read_output",
            "description": "Tail of the launched target's captured stdout and stderr (also after it exits). A UTF-8 character split across writes is held until its rest arrives, also after the target exits while a child keeps the pipe open; an incomplete tail left when the pipe closes shows as U+FFFD, here only, never in a stop's output.",
            "inputSchema": {
                "type": "object",
                "properties": { "max_bytes": { "type": "integer", "default": 4096 } }
            }
        },
        {
            "name": "remove_breakpoint",
            "description": "Remove a software or hardware breakpoint, a watchpoint or a syscall catchpoint (catch_syscall) by id. Its kept spec goes too (spec_dropped): later launches no longer plant it; another project's spec is kept (spec_kept). With plan_id instead of id (\"plan:N\", from launch or list_breakpoints; not both), drop a kept spec of this project, planted or not (an unresolved one has no id), with the active target's breakpoints from it: {plan_id, spec_dropped, removed: [ids]}.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "A breakpoint's, watchpoint's or catchpoint's runtime id" },
                    "plan_id": { "type": "string", "description": "A kept spec's id, \"plan:N\" (never a runtime id)" }
                }
            }
        },
        {
            "name": "catch_syscall",
            "description": "Stop (or log) when the target makes chosen system calls, at their entry, exit or both (default exit), whichever way they are made: libc wrappers, raw syscall instructions, static or Go binaries, int 0x80. Returns {id} in the breakpoint id space: remove_breakpoint removes it, hit_summary and hit_log show its logged hits, breakpoint_limits lists it under syscall_catches. Unless scoped to a tid it is kept per project and binary, and later launches of the binary set it again (portable, plan_id; launch breakpoints, #438). A stop has stop_reason.kind \"syscall\", breakpoint_id the catchpoint (also_hit others), tid the calling thread (the current thread), and syscall {nr, name, abi, when, args (raw, 6), decoded?, ret?, ret_hex?, errno?, errno_name?, restart_of?, entry_seen?, note?}. decoded names the arguments of common calls (read/write/open/openat/close/stat/mmap/mprotect/munmap/ioctl/pipe/dup/socket/connect/bind/accept/send*/recv*/clone/execve/exit/kill/futex/poll/epoll/unlink/mkdir/rename/...): fds with fd_path (from /proc/<pid>/fd: \"pipe:[123]\", a file path, \"socket:[..]\"), path strings (up to 256 bytes, <name>_truncated past that), execve argv (16 elements), socket addresses {family, addr}, and flags by name (O_*, PROT_*, MAP_*, CLONE_*, signals); buffers a call reads or writes show only their address and length, never their bytes. At exit, ret is the signed result; a failed call has errno and errno_name (\"EPIPE\"; the kernel's ERESTARTSYS etc. for a call a signal interrupted, which the kernel restarts), a new fd its ret_fd_path, pipe/pipe2/socketpair their fds. Unknown calls show raw args only; i386 (int 0x80) calls are named but not decoded. condition sees the registers plus nr, arg0..arg5 and, at the exit stop, ret (raw 64-bit) and errno (0 unless the call failed); comparisons are unsigned, so test failures with errno == 32 rather than ret < 0. action \"log\" resumes past each hit without a stop and records a hit_log row, and hit_summary.syscalls counts hits per call digest (the call, its path, fd path or address, and its outcome). A hit that does not stop resumes the thread at once, without stopping the other threads. Cost: every thread the catchpoint covers (tid limits it to one) runs with syscall stops (PTRACE_SYSCALL) while it exists, two stops per system call; with no catchpoint, threads resume with PTRACE_CONT. vDSO calls (clock_gettime, gettimeofday, time, getcpu) never enter the kernel and are never caught. A step (single-step) over a syscall instruction does not report the call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "names": { "type": "array", "items": { "type": "string" }, "description": "x86_64 system call names: write, openat, connect, ..." },
                    "numbers": { "type": "array", "items": { "type": "integer" }, "description": "x86_64 system call numbers (1 for write)." },
                    "when": { "type": "string", "enum": ["entry", "exit", "both"], "default": "exit" },
                    "tid": { "type": "integer", "description": "Only this thread's calls; the other threads run without syscall stops." },
                    "condition": { "type": "string", "description": "Stop or log only when it holds: registers, nr, arg0..arg5, ret, errno, symbols and the thread atoms, as in set_breakpoint. ret and errno need when exit or both (0 at an entry)." },
                    "action": { "type": "string", "enum": ["stop", "log"], "default": "stop" }
                }
            }
        },
        {
            "name": "list_breakpoints",
            "description": "The active target's breakpoints, watchpoints and syscall catchpoints with what they were set with, and the kept specs not planted in it (#438). breakpoints [{id, kind, addr_hex, location, spec (the symbol or file:line it was set with, null for an address), portable (its spec is kept: the next launch of the binary plants it again), plan_id, runs, hits_total, condition, action, capture, threads, enabled, hit_count, status}], syscall_catches [{id, syscalls, when, condition, action, hit_count, portable, plan_id}], plan_only [{plan_id, spec, binary, kind, condition, action, runs, hits_total, status: not_planted}] (without a target: every kept spec of the project), binary. Specs are kept per project and binary for the session (not across a petard-control restart): an exit, detach or reset keeps them, remove_breakpoint drops one.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "breakpoint_limits",
            "description": "Report software vs hardware breakpoint capacity and current usage for the active target. hardware.slots lists each DR slot's breakpoint_id and, when used, threads (the breakpoint's thread scope, null for every thread) and armed_tids (the threads whose DR7 enables the slot, read back from the registers; a scoped slot stays free on every other thread). thread_scoped lists every breakpoint set with threads: {id, kind, threads, live_threads, orphaned (all its threads exited), traps_other_threads}. syscall_catches lists the catch_syscall catchpoints: {id, kind, syscalls, when, tid, condition, action, hit_count}.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "runtime_info",
            "description": "Language/runtime hints (python, javascript/node, go, luajit, lua, jit_or_anon_executable, native_or_unknown) from the binary path, maps and loaded symbols, with evidence per hint and go_version for Go; lists executable anon (JIT-like) regions with how many /tmp/perf-<pid>.map entries name each, and perf_map {path, entries, bytes, truncated, reading} or null (reading: a large map is still being parsed in the background). sanitizers lists the sanitizer runtimes in the process ([\"asan\"] when __asan_init is loaded). modules lists every mapped ELF, main binary first: {node_id, path, main, build_id, sha256, producer} (producer: its first DW_AT_producer, null without DWARF).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "debug_info_status",
            "description": "Where each mapped ELF's debug info comes from (#433), main binary first: modules [{path, main, build_id (hex or null), debug_source (inline: its own .debug_* sections; build-id: <dir>/.build-id/xx/rest.debug with the same build-id; debuglink: the file its .gnu_debuglink names, in its directory, <dir>/.debug/ or <debug dir><dir>/, with a matching CRC32; none), debug_file, has_lines, has_types, dwz_alt (the dwz shared file its .gnu_debugaltlink names, not loaded, so types moved there are missed; or null), rejected [{path, via, reason}] (candidates skipped: wrong build-id, CRC32 mismatch, no .debug_info), note}] and debug_dirs (PETARD_DEBUG_DIRS, default /workspace/.debug:/usr/lib/debug). A separate debug file gives backtrace, lookup_symbol and file:line their lines and static function names (a stripped library's .symtab), and frame_locals, type_layout and print_value their types. note says why a module has none and where to put its debug file (e.g. /workspace/.debug/.build-id/ab/cdef.debug), so ask the human for it rather than guess. Read-only.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "evaluate",
            "description": "Evaluate an expression on the current thread: $rip / regs, literals, globals by ELF symbol name (name, module!name such as libc.so.6!environ, `quoted name` for names with other characters; :: and . may appear in names), + - *, *(u8|u16|u32|u64)ADDR loads, comparisons == != < <= > >= (unsigned 64-bit) and && || ! (results 0 or 1, C precedence, short-circuit), with parentheses. A data symbol of 1, 2, 4 or 8 bytes is loaded at that size, zero-extended (an int -1 reads 0xffffffff: compare with 0xffffffff; a pointer global is its pointer value: *(u32)(globalL+16) reads a field), a function is its address, &name is any symbol's address; another size is refused (use &name or type_layout). Registers win over symbols of the same name; $name is always a register. Addresses are the live ones (PIE and library load bases applied); a name several modules define (always for a function; data means the program's copy only when the program exports it, no other defining module is -Bsymbolic, and every other defining module relocates the name with slots that, read live, hold the program's copy), a thread-local variable or a module not loaded is refused. A lone symbol returns kind symbol (its value) or symbol_addr with symbol, addr_hex, size and module; symbols lists every symbol used. Bitwise operators, shifts, / and % are not supported. The thread atoms of breakpoint conditions work on the current thread: tid, thread_name == \"name\" and caller(\"function\"[, N]).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expr": { "type": "string" }
                },
                "required": ["expr"]
            }
        },
        {
            "name": "maps",
            "description": "Return /proc/pid/maps entries in address order: start and end as integers, start_hex and end_hex as \"0x...\" strings, perms and path, with total (rows matching the filters in the whole map). Filters combine: perms is a substring of the perms column (\"x\" executable, \"w\" writable, \"r-x\" read+execute not writable, \"s\" shared); path is a substring of the path (\"[heap]\", \"libc\"; \"[anon]\" or \"\" for anonymous regions, named [anon:name] ones included); addr returns only the region holding that address (a note names the unmapped gap when none does). Page with limit and from: next_addr_hex is the first row not returned; pass it as from, with the same filters, for the next page. A result trimmed for size also sets next_addr_hex (next_addr_note says so).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "perms": { "type": "string", "description": "Substring of the 4-character perms column (rwxp order, - for a missing permission, p private or s shared): \"x\", \"w\", \"r-x\", \"rw-p\"" },
                    "path": { "type": "string", "description": "Substring of the mapped path (\"[heap]\", \"[stack]\", \"libc\"); \"[anon]\" or \"\" selects anonymous regions, named ones ([anon:name], [anon_shmem:name]) included" },
                    "addr": { "type": ["integer", "string"], "description": "Only the region holding this address: integer, \"0x..\" hex, symbol, or a register expression ($rip, $rsp)" },
                    "from": { "type": ["integer", "string"], "description": "Only rows that end past this address (a region holding it is included); pass the previous next_addr_hex to page" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 65536, "description": "Most rows to return (default: all); next_addr_hex is set when more match" }
                }
            }
        },
        {
            "name": "snapshot_ir",
            "description": "Return the current IR graph JSON.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "project",
            "description": "Freeze the working tree as a proposed review revision (source diff + evidence for Human Review) and write review/ir.json + review/DIFF.ir.patch. Required before ending a fix turn so the human can review the projected change. Only the human can approve, reject, or export it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "summary": { "type": "string", "description": "One-line summary of the change" },
                    "rationale": { "type": "string", "description": "Why this change fixes the problem" },
                    "confidence": { "type": "string", "enum": ["low", "medium", "high"] },
                    "confidence_note": { "type": "string" },
                    "evidence_node_ids": { "type": "array", "items": { "type": "string" }, "description": "IR node ids that back the change" },
                    "resolution": {
                        "type": "object",
                        "description": "Conclusion shown first in Review, so a reviewer can check it without redoing the investigation.",
                        "properties": {
                            "cause": { "type": "string", "description": "Root cause, naming the variable that actually drives the symptom (and any stated cause that was only correlated)" },
                            "ground_truth": { "type": "string", "description": "The correct value or behaviour and how it was established independently of the code under test" },
                            "before_after": { "type": "array", "items": { "type": "string" }, "description": "Measurements before and after the fix, one row each (e.g. a sweep's results)" },
                            "ruled_out": { "type": "array", "items": { "type": "string" }, "description": "Hypotheses tested and rejected, with the evidence" },
                            "notes": { "type": "string", "description": "Caveats, expected values that differ from ground truth and why, open questions" }
                        },
                        "required": ["cause", "ground_truth"]
                    }
                }
            }
        },
        {
            "name": "apply_constraint",
            "description": "Record an agent-authored constraint in the IR as a Contract or IntentNote with a ConstrainedBy edge, optionally with a memory guard (enforced, see list_memory_guards). A key that names a human-authored constraint is refused, and so is re-applying a key that carries a memory guard with a different, no, or a revived guard: a guard binds the agent that set it too, and only a person retires one (HTTP).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "Stable constraint key (becomes node id suffix)" },
                    "kind": { "type": "string", "enum": ["contract", "intent"], "default": "contract" },
                    "text": { "type": "string", "description": "Human-readable constraint text" },
                    "target": { "type": "string", "description": "Optional node id to constrain; defaults to active process" },
                    "expression": { "type": "string", "description": "Optional machine-oriented expression" },
                    "memory": {
                        "type": "object",
                        "description": "Optional memory guard on a live target's address range, enforced: no_agent_write refuses write_memory (and every agent memory write) that shares a byte with the range, with error guarded; value_eq / value_in compare the range (at most 8 bytes, unsigned little-endian) to expr's value / to one of expr's comma-separated values, and invariant requires expr (an evaluate expression, e.g. *(u32)0x4010 <= *(u32)0x4014) to be non-zero, at every stop handed back to the agent; failures are stop_reason.guard_violations. Keyed by pid: an exec or exit makes the guard stale (guards_stale).",
                        "properties": {
                            "target_id": { "type": "string", "description": "pid:<n> of the target" },
                            "addr": { "type": ["integer", "string"], "description": "Start address, integer or \"0x..\" hex" },
                            "len": { "type": "integer", "minimum": 1, "maximum": MAX_MEMORY_CONSTRAINT_LEN },
                            "rule": { "type": "string", "enum": MEMORY_GUARD_RULES },
                            "expr": { "type": "string", "description": "Required for value_eq, value_in and invariant" },
                            "region": { "type": "string", "description": "Optional label, e.g. a symbol or struct field" }
                        },
                        "required": ["target_id", "addr", "len", "rule"]
                    }
                },
                "required": ["key", "text"]
            }
        },
        {
            "name": "snapshot_sandbox",
            "description": "Save IR + workspace under review/snapshots/{id}. Does not capture a live ptrace image.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Optional snapshot id (ascii, -/_)" },
                    "note": { "type": "string", "default": "" }
                }
            }
        },
        {
            "name": "list_snapshots",
            "description": "List sandbox snapshots under review/snapshots/.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "restore_snapshot",
            "description": "Restore IR from a sandbox snapshot. Requires no live target. Does not reattach a process. Human-authored constraints in the current IR are kept as they are.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "list_targets",
            "description": "List live debuggee processes in the multi-target session: pid, parent_pid (from /proc/<pid>/stat), binary, args, active, breakpoints.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "select_target",
            "description": "Select which live pid is active for subsequent control tools.",
            "inputSchema": {
                "type": "object",
                "properties": { "pid": { "type": "integer" } },
                "required": ["pid"]
            }
        },
        {
            "name": "list_threads",
            "description": "List threads for the active process (/proc/pid/task) and sync Thread IR nodes. Each thread has state, pc, name, cpu, utime_ms/stime_ms, context switches, sig_blocked, wchan_before_stop and syscall: the syscall it was blocked in (futex op and uaddr_location, fd target) or null. Values that cannot be read are null, with the reason in unavailable.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "thread_census",
            "description": "What every thread of the stopped target waits on and who holds it, with the wait-for cycles (deadlocks), in one call (#456). Read-only. Per thread: tid, state, blocked_in (the syscall it is blocked in, null when it was running), primitive for futex waits (mutex, condvar, rwlock, pthread_join, semaphore, lll_lock (a glibc-internal lock), futex), on (the object named: mutex g_a (0x...), condvar, thread 1234 for a join, fd 3 (pipe:[..]) for fd waits), object_addr, owner_tid (a mutex's __data.__owner, a PI futex word's TID bits, the joined thread), at (the first frame outside libc: where the program waits), frames (the innermost labels the primitive was matched on). The primitive comes from glibc entry points among the innermost frames, else from memory: a futex word inside a thread's TCB whose value is that tid is a join, a word whose owner field names a thread of the target a mutex when its lock word and __kind confirm it. owner_not_in_target: the mutex owner is not among the target's threads (it may have exited holding the lock; not proof of an exit), with a note; process_shared: a process-shared mutex (shared futex or __kind flag), whose owner may be another process's thread. A word that only looks like an owner (no glibc frame, and not a locked pthread_mutex_t by its lock word and __kind at the DWARF offsets) is owner_guess, with a note and no edge. running: true when the thread was stopped in user space (busy-spin candidate, at its location). cycles: [[tid, ...]] the wait-for cycles (Tarjan SCC over waiter -> owner edges, a thread waiting on itself included); deadlocked: cycles is non-empty; waits_on_running: waiters whose owner is running (a long critical section or a livelock, not a deadlock). mutex_owner_offset(_from): dwarf when the program's DWARF has pthread_mutex_t, else glibc_x86_64 (+8). Condvars and semaphores have no owner (waiters only); rwlock owners are not derived. runtime: native, or go with a note (OS-thread census is not meaningful for Go). Only futex waits (FUTEX_WAIT*, FUTEX_LOCK_PI*) name a primitive: a thread waking waiters in an unlock is a plain futex row with futex_op and no edge. Limits: a reused tid can still name a wrong owner; a PI-mutex ABBA deadlock is not found as a cycle (after EDEADLK glibc parks the second waiter on a futex on its own stack). Cost: about one list_threads (60 ms for 261 threads). Stop the target first (continue {timeout_ms} or stop).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tids": { "type": "array", "items": { "type": "integer" }, "description": "Only report these threads (cycles and owners are still computed over every thread)" },
                    "frames": { "type": "integer", "minimum": 0, "maximum": 16, "default": 4, "description": "Innermost frames searched for the glibc entry point that names a futex wait. A non-integer or negative value is an error; values above 16 are clamped to 16" }
                }
            }
        },
        {
            "name": "sandbox_audit",
            "description": "Audit the syscalls the container's seccomp profile (seccomp/ptrace.json, embedded at build time) denies the active target (#492). enabled: true resumes every thread with PTRACE_SYSCALL: at each syscall-entry stop the call is named in the ABI it was made in (x86_64, i386 via int 0x80 or sysenter, x32) and checked against the profile, and the thread resumes at once (no stop, no agent round). A call the profile denies is recorded, with its name, nr, abi, args, tid, pc and pc_location, only once its exit stop shows the kernel refused it so: it returned the profile's errno (EPERM) or ENOSYS (runc's stub for newer calls; clone3). One the profile denies but the kernel ran is counted in unconfirmed; one with no name in its ABI that failed with EPERM or ENOSYS in unresolved; neither is a denial. A single step over a syscall, sysenter or int 0x80 instruction (step, step_over, step_out, run_to) is audited from the call and rax after it. Allowed calls cost two stops each: slower for syscall-heavy targets. Fork children are not audited. Each stop reports sandbox_denied_since_last_stop when calls were denied. enabled: false stops auditing and keeps the records; absent reads the state. The records are evidence only: nothing in MCP clears or writes them, and they reach the IR as the Trace node sys:sandbox_denials:pid<pid>:<enabled_at_ms> with Petard's provenance (record_trace refuses the sys: prefix, reserved for Petard's traces), linked from the process, so revisions freeze them and restore_snapshot keeps them. Returns {pid, enabled, total, intervals: [{on_ms, off_ms}], source: container, profile, profile_hash (sha256 of the parsed profile, canonical JSON; the kernel's loaded filter cannot be read back to compare), seccomp_filters (the filters on the control process, inherited by the target; 0 or null: no container profile), note}. Only the container profile is checked; a per-target policy (#483) is not.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "description": "true: audit from now on; false: stop auditing (the records stay). Absent: read the state" }
                }
            }
        },
        {
            "name": "sandbox_denials",
            "description": "The syscalls the container's seccomp profile denied the active target while the sandbox audit was on (#492; sandbox_audit, launch {audit_sandbox}). Read-only. Returns {pid, enabled, enabled_at_ms, total, by_syscall: [{name, count, confirmed, errno, errno_name, first_at_ms, first_pc_location, last_args}] most denied first (at most 256 names; denials of other names are counted in other, and those names in by_syscall_dropped), records: [{at_ms, name, nr, abi, args, tid, pc, pc_location, errno, errno_name, profile_errno}] (the latest 1024; records_dropped counts older ones), unconfirmed, last_unconfirmed, unresolved, last_unresolved {abi, nr, errno, tid}, intervals: [{on_ms, off_ms}], source: container, profile_hash}. since_ms keeps only the records at or after that time (ms since the Unix epoch) and adds since {total, by_syscall}. With the audit never on: total 0 and a note.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_ms": { "type": "integer", "minimum": 0, "description": "Only records at or after this time, in ms since the Unix epoch" }
                }
            }
        },
        {
            "name": "heap_chunk",
            "description": "glibc ptmalloc's view of one heap address in the stopped target (#497). Read-only: reads the target's memory, runs nothing in it. Walks the heap holding addr chunk by chunk from its first chunk and returns chunk, user, size, flags (PREV_INUSE, IS_MMAPPED, NON_MAIN_ARENA), offset_in_user, prev_chunk, next_chunk {chunk, size, flags}, prev_size (when PREV_INUSE is clear) and state: in_use, freed (with bin: tcache[0x50] / fastbin[0x30] / unsorted / smallbin[0x90] / largebin[N], position in the list, thread for a tcache, arena, fd decoded from safe-linking plus fd_stored, bk for doubly linked bins), top, mmapped (a chunk mmapped on its own, found by its own header, memalign's prev_size honoured), heap_metadata (a non-main heap's heap_info or malloc_state), fencepost (glibc's 0x10 marker where a run of chunks ends: the program's own sbrk, a brk that could not grow, a thread arena's new heap), gap (past fenceposts, before the arena's next run, or in [heap] before the main arena's first chunk, which is top's end minus system_mem when the program sbrk'd before its first malloc and no tcache struct (a thread's, or one at [heap]'s start) or free-list head is below it (else first_chunk_note says why and the walk starts at [heap]): gap_start, gap_end; memory malloc never handed out), unknown (past fenceposts, where the search for the next run hit its work bound: gap_start, searched_to; or on or past fencepost shapes whose check hit that bound: fencepost_at, gap_start) or not_heap. Only glibc's fencepost shapes in glibc's places count (two headers ending at a page boundary in the main arena, at the heap's end in a thread arena); a fencepost-sized header anywhere else, such as an overflow writing 0x1, 0x10 or 0x11, is corrupt, and so is a free chunk whose size runs over fenceposts (unless the next chunk records its size, or 0x11 fills the words around them), ends where no chunk header is, or (on a normal bin) is not recorded in the next chunk's prev_size. Fenceposts are stepped over and the walk resumes at the next run. A bad header on the way (size below 0x20, not 16-aligned, past the heap end, IS_MMAPPED inside a heap) ends the walk as state corrupt with corrupt_at, size_field, why and previous_chunk (the likely overflow source); nothing past it is read. A chunk on a list with a cycle (a double free) notes it. Also glibc (version), main_arena and main_arena_from (symbol with libc debug symbols, else scan: the one malloc_state in libc's data whose top runs to the end of [heap] (or, when brk could not grow, to the end of the stretch malloc mmapped instead, which is then one more main-arena heap), whose next list closes and whose bins are consistent; two such are refused as ambiguous with main_arena_candidates). Cost: O(position of addr in its heap), about 0.5 s per million chunks before it in a debug build, holding the debugger; memory use is bounded (1 MiB page cache). Supports glibc 2.34..2.41 on x86_64 (the version is read from the mapped libc) and refuses others, a target with no libc.so.6 (static or musl) and a target with no [heap] yet, with the reason.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "type": ["integer", "string"], "description": "Any address inside a chunk (header or user memory): integer, \"0x..\" hex, symbol, symbol+off, or a register expression ($rdi, *(u64)$rsp)" }
                },
                "required": ["addr"]
            }
        },
        {
            "name": "heap_bins",
            "description": "Every non-empty glibc ptmalloc free list of the stopped target (#497). Read-only. tcache: per thread (tid, tcache struct, arena; ended: true for a leader that called pthread_exit while others run, whose struct glibc never frees: the first chunk of [heap]) its non-empty tcache bins with count (glibc's counts[]), length (walked), chunks (the first max_chunks chunk addresses) and count_mismatch when they differ. arenas: main_arena and every arena on its next list, each with top, fastbins, unsorted, smallbins and largebins. Walks are bounded (100000 nodes) and keep a visited set: a list that comes back to a chunk it passed has cycle: true and cycle_at (a double free into tcache or a fastbin shows here), a link outside every heap or misaligned ends the walk with corrupt, a doubly linked bin whose bk does not point back is corrupt too. Each thread's tcache is found from its static TLS (the tcache variable below fs_base: a 0x290-byte heap chunk whose entries are chunks of their bins' sizes, a heap's first chunk preferred). Same glibc support and refusals as heap_chunk; when main_arena cannot be found only the tcaches are listed, with a note.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": { "type": "integer", "description": "Only this thread's tcache (arenas are still listed)" },
                    "max_chunks": { "type": "integer", "minimum": 0, "maximum": 64, "default": 3, "description": "Chunk addresses listed per bin (the walk still counts all of them); values above 64 are clamped" }
                }
            }
        },
        {
            "name": "snapshot_ir_delta",
            "description": "Incremental IR change log since a prior version (needs_full if ring buffer missed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_version": { "type": "integer", "default": 0 }
                }
            }
        },
        {
            "name": "record_test",
            "description": "Record a Test evidence node (optional covers edge to a target node), stamped with the current review revision and working tree hash, and with the binary it ran against: binary_path, binary_build_id, binary_sha256 of the live process's main module (else the last one launched); the result's binary repeats them. After a rebuild of that binary is launched, the review shows the test binary_stale.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "name": { "type": "string" },
                    "result": { "type": "string", "description": "pass|fail|skip|error|..." },
                    "covers": { "type": "string", "description": "Optional node id covered by this test" },
                    "detail": { "type": "string" },
                    "source": { "type": "string", "description": "Optional command or harness that produced the result" }
                },
                "required": ["key", "name", "result"]
            }
        },
        {
            "name": "record_trace",
            "description": "Record a Trace evidence node linked to a target (default: active process), stamped with binary_path, binary_build_id and binary_sha256 as record_test. Keys starting with sys: are reserved for Petard's own traces and refused; every view labels your traces as agent traces.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "summary": { "type": "string" },
                    "events": {},
                    "target": { "type": "string" }
                },
                "required": ["key", "summary"]
            }
        },
        {
            "name": "list_memory_guards",
            "description": "List active constraints that carry a memory guard (target_id, addr, len, rule, kind, note, author). Guards are enforced: see apply_constraint. Per guard: stale (exec or exited) when its target exec'd or exited, and petard_int3_sites, the software breakpoints Petard keeps planted inside the range (Petard's own int3 bytes are allowed in a guarded range, and listed here).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Optional pid:<N> filter" }
                }
            }
        }
    ])
}

/// What every MCP connection serves from: the app state, and the session's interrupt
/// gate, taken before the state was wrapped so it is read without the `AppState` lock
/// that a running `continue` holds (#468).
#[derive(Clone)]
pub struct McpCtx {
    pub state: Arc<Mutex<AppState>>,
    pub gate: Arc<InterruptGate>,
    /// For `write_stdin` while a `continue` holds `state` (#495): its op events and its
    /// lease check, without the session lock.
    pub events: EventBus,
    pub debugger_lease: Arc<std::sync::Mutex<DebuggerLeaseState>>,
}

impl McpCtx {
    pub fn new(app: AppState) -> Self {
        let gate = app.session.interrupt_gate();
        let events = app.events.clone();
        let debugger_lease = Arc::clone(&app.debugger_lease);
        Self {
            state: Arc::new(Mutex::new(app)),
            gate,
            events,
            debugger_lease,
        }
    }
}

/// A JSON-RPC error with its own code and `data`, for an error the agent acts on by
/// kind; any other error is answered as -32000 with its message.
#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Value,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// JSON-RPC code of `target_running`, in the server-error range like the generic -32000.
pub(crate) const TARGET_RUNNING_CODE: i64 = -32001;

/// `target_running` (#468): a `continue` holds the tracer and the `AppState` lock until
/// the target stops, so a tool call made meanwhile would queue behind it without a word.
/// It fails at once instead. The agent cannot interrupt the `continue`; a human can.
fn target_running(pid: i32, running: std::time::Duration) -> RpcError {
    let ms = running.as_millis() as u64;
    RpcError {
        code: TARGET_RUNNING_CODE,
        message: format!(
            "target_running: continue is in progress on pid {pid} (since {ms} ms); the \
             agent cannot interrupt it. A human can pause it from the bottom bar \
             (POST /api/debug/interrupt). Retry after continue returns."
        ),
        data: json!({ "error": "target_running", "pid": pid, "running_ms": ms }),
    }
}

/// Tools that still queue behind a running `continue` instead of failing with
/// `target_running` (#468): evidence and bookkeeping that never touch the target, only
/// the IR, the review store and the snapshots. The host records test runs and traces
/// through them during an agent's `continue`; refused, that evidence would be lost.
/// Every other tool, `list_targets` included (it reads the debugger's state), fails fast.
pub(crate) fn queues_behind_continue(name: &str) -> bool {
    matches!(
        name,
        "record_test"
            | "record_trace"
            | "project"
            | "apply_constraint"
            | "list_memory_guards"
            | "snapshot_ir"
            | "snapshot_ir_delta"
            | "snapshot_sandbox"
            | "list_snapshots"
    )
}

pub async fn serve_tcp(bind: &str, ctx: McpCtx) -> Result<()> {
    let listener = TcpListener::bind(bind).await.context("bind MCP TCP")?;
    tracing::info!(%bind, "petard MCP listening (newline-delimited JSON-RPC)");
    loop {
        let (stream, peer) = listener.accept().await?;
        tracing::info!(%peer, "MCP client connected");
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_stream(stream, ctx).await {
                tracing::warn!("client session ended: {e:#}");
            }
        });
    }
}

pub async fn serve_stdio(ctx: McpCtx) -> Result<()> {
    use tokio::io::stdin;
    let stdin = BufReader::new(stdin());
    let stdout = tokio::io::stdout();
    handle_rw(stdin, stdout, ctx).await
}

async fn handle_stream(stream: TcpStream, ctx: McpCtx) -> Result<()> {
    let (reader, writer) = stream.into_split();
    handle_rw(BufReader::new(reader), writer, ctx).await
}

async fn handle_rw<R, W>(mut reader: BufReader<R>, mut writer: W, ctx: McpCtx) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    loop {
        let trimmed = match read_bounded_line(&mut reader, &mut line, MAX_MCP_LINE_BYTES).await? {
            McpLine::Eof => break,
            McpLine::TooLong(len) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": format!(
                            "request line is {len} bytes, over the {MAX_MCP_LINE_BYTES}-byte \
                             limit; it was discarded"
                        ),
                        "data": { "len": len, "max_len": MAX_MCP_LINE_BYTES }
                    }
                });
                write_msg(&mut writer, &err).await?;
                continue;
            }
            McpLine::Line => line.trim_ascii(),
        };
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_slice(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                write_msg(&mut writer, &err).await?;
                continue;
            }
        };
        // Notifications have no id response required for some methods; still reply for simplicity when id present.
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));

        if method == "notifications/initialized" || method == "initialized" {
            continue;
        }

        let result = dispatch(method, params, &ctx).await;
        if id.is_none() {
            continue;
        }
        let resp = match result {
            Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
            Err(err) => match err.downcast_ref::<RpcError>() {
                Some(e) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": e.code, "message": e.message, "data": e.data }
                }),
                // A write a memory guard refused (#503): `data` names the guard.
                None if err.downcast_ref::<crate::debug::GuardedWrite>().is_some() => {
                    let e = err.downcast_ref::<crate::debug::GuardedWrite>().unwrap();
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": crate::debug::GUARDED_CODE,
                            "message": e.message,
                            "data": e.data
                        }
                    })
                }
                None => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": format!("{err:#}") }
                }),
            },
        };
        write_msg(&mut writer, &resp).await?;
    }
    Ok(())
}

/// Cap on one newline-delimited JSON-RPC request (#755), as the HTTP surface caps a
/// body (`MAX_STANDARD_BODY_BYTES`, 4 MB): far above any real tool call, below what
/// would let a client make the server buffer without bound.
pub(crate) const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;

/// What [`read_bounded_line`] read.
enum McpLine {
    /// End of stream with nothing pending.
    Eof,
    /// One line (newline excluded, or the unterminated tail before EOF) is in the buffer.
    Line,
    /// The line was longer than the cap: it was read through and discarded, never held
    /// whole in memory. Carries its length in bytes.
    TooLong(usize),
}

/// Read one `\n`-terminated line into `buf` (cleared first), holding at most `max`
/// bytes of it: past that the rest of the line is consumed chunk by chunk and dropped,
/// so the next line starts a fresh request. One `\r` before the `\n` (or before EOF) is
/// line ending, not content: it is neither counted nor kept, so CRLF and LF framing
/// have the same limit.
async fn read_bounded_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<McpLine> {
    buf.clear();
    let mut len = 0usize;
    let mut last = None;
    let mut over = false;
    loop {
        let chunk = reader.fill_buf().await?;
        let (take, used, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i, i + 1, true),
            None => (chunk.len(), chunk.len(), chunk.is_empty()),
        };
        if done && len == 0 && take == 0 && used == 0 {
            return Ok(McpLine::Eof);
        }
        len += take;
        if take > 0 {
            last = Some(chunk[take - 1]);
        }
        // Up to `max + 1` bytes are held: the extra one may be the `\r` of a CRLF.
        if !over && len > max + 1 {
            over = true;
            *buf = Vec::new();
        }
        if !over {
            buf.extend_from_slice(&chunk[..take]);
        }
        reader.consume(used);
        if done {
            if last == Some(b'\r') {
                len -= 1;
                buf.pop();
            }
            return Ok(if over || len > max {
                *buf = Vec::new();
                McpLine::TooLong(len)
            } else {
                McpLine::Line
            });
        }
    }
}

async fn write_msg<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, msg: &Value) -> Result<()> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    writer.write_all(s.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn dispatch(method: &str, params: Value, ctx: &McpCtx) -> Result<Value> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_schemas() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("tools/call missing name"))?;
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let meta = OpMeta::from_meta_value(params.get("_meta").or_else(|| args.get("_meta")));
            // `write_stdin` during a `continue` (#495): straight to the target's pipe or
            // pty, which the tracer never touches; feeding a target blocked in `read(0)`
            // is what it is for. Not queued behind the continue, not refused.
            if name == "write_stdin" {
                if let Some((pid, writer)) = ctx.gate.running_stdin() {
                    let value = write_stdin_running(ctx, pid, writer, &args, &meta)?;
                    return Ok(json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value)? }],
                        "structuredContent": value,
                        "isError": false
                    }));
                }
            }
            // Checked before the call is queued on the tracer, which a `continue` in
            // flight holds until the target stops (#468). A call that slips in between
            // this check and the queue still waits: the window is microseconds.
            if let Some((pid, running)) =
                ctx.gate.running().filter(|_| !queues_behind_continue(name))
            {
                return Err(target_running(pid, running).into());
            }
            let value = call_tool_with_meta(name, args, meta, &ctx.state).await?;
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value)? }],
                "structuredContent": value,
                "isError": false
            }))
        }
        other => Err(anyhow::anyhow!("method not found: {other}")),
    }
}

#[cfg(test)]
pub(crate) async fn call_tool(
    name: &str,
    args: Value,
    state: &Arc<Mutex<AppState>>,
) -> Result<Value> {
    let meta = OpMeta::from_meta_value(args.get("_meta"));
    call_tool_with_meta(name, args, meta, state).await
}

/// Builds the type indexes a `print_value` or `type_layout` call is about to read, on a
/// worker thread with the session unlocked (#852): the first lookup in a large binary
/// takes seconds, and only this call waits for it, not every other tool call. Not for a
/// caller the debugger lease will refuse (#875): it would start that build for nothing.
async fn warm_type_indexes(
    name: &str,
    args: &Value,
    caller: Option<String>,
    state: &Arc<Mutex<AppState>>,
) {
    let addr = args.get("addr").cloned();
    let state = Arc::clone(state);
    let debugger_tool = is_debugger_tool(name);
    let paths = crate::tracer::run(move || {
        let mut app = state.blocking_lock();
        if debugger_tool && lease_denied(&app.debugger_lease, caller.as_deref()) {
            return Vec::new();
        }
        app.session.type_index_paths(addr.as_ref())
    })
    .await
    .unwrap_or_default();
    if !paths.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for path in paths {
                crate::symbols::dwarf_types::warm_type_index(&path);
            }
        })
        .await;
    }
}

/// Hashes the `stdin.file` a `launch` is about to read, on a worker thread with the
/// session unlocked (#842): a large file takes seconds, and only this call waits for it,
/// not every other tool call. The lock is held only to open the file under the project's
/// path rules; the launch checks the file is unchanged before it uses the digest. Any
/// error is left to the launch, which opens the file again and reports it.
async fn prehash_stdin_file(args: &Value, state: &Arc<Mutex<AppState>>) {
    let Some(rel) = args.pointer("/stdin/file").and_then(Value::as_str) else {
        return;
    };
    let Ok(file) = state.lock().await.review.open_project_file(rel) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || crate::target_input::prehash_file(file)).await;
}

pub(crate) async fn call_tool_with_meta(
    name: &str,
    args: Value,
    meta: OpMeta,
    state: &Arc<Mutex<AppState>>,
) -> Result<Value> {
    if matches!(name, "print_value" | "type_layout") {
        warm_type_indexes(name, &args, meta.agent_id.clone(), state).await;
    }
    if name == "launch" {
        prehash_stdin_file(&args, state).await;
    }
    let state = Arc::clone(state);
    let name = name.to_string();
    crate::tracer::run(move || {
        let mut app = state.blocking_lock();
        let op_id = app.events.next_op_id();
        let t0 = now_ms();
        let target_pid = app.session.active_pid();
        let caller_agent_id = meta.agent_id.clone();
        app.events.emit_started_with_focus(
            OpStarted {
                op_id: op_id.clone(),
                tool: name.clone(),
                args_summary: summarize_args(&name, &args),
                target_pid,
                press: press_on_start(&name),
                agent_id: caller_agent_id.clone(),
                t0_unix_ms: t0,
            },
            crate::op_focus::on_start(&name, &args),
        );

        let lease_guard: Result<Option<DebuggerOpGuard>> = if is_debugger_tool(&name) {
            take_lease(&app.debugger_lease, &name, caller_agent_id.as_deref()).map(Some)
        } else {
            Ok(None)
        };

        let mut pending_memory_op: Option<Value> = None;
        // Kept breakpoint specs are per project (#438).
        let project = app.review.active_project_id().map(str::to_string);
        app.session.set_plan_project(project);
        // Fault evidence recorded without its line gets it (#892); before evidence is
        // frozen, waiting for the line table.
        app.session
            .fill_pending_lines(matches!(name.as_str(), "project" | "snapshot_sandbox"));

        let result = match lease_guard {
            Err(e) => Err(e),
            Ok(_lease_guard) => (|| match name.as_str() {
            "launch" => {
                let binary = args
                    .get("binary")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("binary required"))?;
                let arg_list: Vec<String> = args
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let env_map: HashMap<String, String> = args
                    .get("env")
                    .and_then(|v| v.as_object())
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                let root = app.review.project_root().map(Path::to_path_buf);
                let cwd = match (args.get("cwd").and_then(|v| v.as_str()), root) {
                    (Some(dir), Some(root)) if Path::new(dir).is_relative() => Some(root.join(dir)),
                    (Some(dir), _) => Some(PathBuf::from(dir)),
                    (None, root) => root.filter(|r| r.is_dir()),
                };
                if let Some(dir) = cwd.as_deref().filter(|d| !d.is_dir()) {
                    anyhow::bail!("cwd is not a directory: {}", dir.display());
                }
                let aslr = match args.get("aslr") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(v) => anyhow::bail!("aslr must be a boolean, got {v}"),
                };
                let stop_at_exit = StopAtExit::parse(
                    args.get("stop_at_exit").and_then(|v| v.as_str()),
                    StopAtExit::Process,
                )?;
                let profile = MemoryProfile::parse(args.get("memory_profile"))?;
                let sanitizer = SanitizerMode::parse(args.get("sanitizer"))?;
                let review = &app.review;
                let stdin = crate::target_input::StdinSpec::parse(args.get("stdin"), |rel| {
                    review.open_project_file(rel)
                })?;
                let keep = crate::debug::launch_breakpoints_arg(args.get("breakpoints"))?;
                let audit_sandbox = match args.get("audit_sandbox") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(v) => anyhow::bail!("audit_sandbox must be a boolean, got {v}"),
                };
                let mut out = app.session.launch_profiled(
                    binary,
                    &arg_list,
                    &env_map,
                    cwd.as_deref(),
                    aslr,
                    stop_at_exit,
                    profile,
                    sanitizer,
                    stdin,
                )?;
                if audit_sandbox {
                    out["sandbox_audit"] = app.session.sandbox_audit(Some(true))?;
                }
                // The kept specs of this binary, planted again (#438).
                if keep {
                    let rows = app.session.replant_plan();
                    // Said up front, so a run meant to start clean sees it (#874).
                    if let Some(note) = crate::debug::launch_breakpoints_note(&rows) {
                        out["breakpoints_note"] = json!(note);
                    }
                    out["breakpoints"] = json!(rows);
                } else {
                    out["breakpoints"] = json!([]);
                    out["breakpoints_kept"] = json!(
                        "breakpoints: none: nothing was planted; the kept specs stay for the next launch"
                    );
                }
                Ok(out)
            }
            "attach" => {
                if args.get("memory_profile").is_some_and(|v| !v.is_null()) {
                    anyhow::bail!(
                        "memory_profile applies only to launch: attach cannot change the \
                         environment or the persona of a process that is already running"
                    );
                }
                let pid =
                    args.get("pid")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow::anyhow!("pid required"))? as i32;
                let stop_at_exit = StopAtExit::parse(
                    args.get("stop_at_exit").and_then(|v| v.as_str()),
                    StopAtExit::Never,
                )?;
                app.session.attach(pid, stop_at_exit)
            }
            "stop" => app.session.stop(),
            "detach" => {
                let action = SignalAction::parse(args.get("signal"))?;
                let applied = app.session.apply_signal_action(action)?;
                let out = app.session.detach();
                with_signal_action(&mut app.session, out, applied)
            }
            "reset" => app.session.reset(),
            "continue" => {
                // Absent: the default bound (#654). There is no unbounded wait.
                let timeout = match args.get("timeout_ms") {
                    None | Some(Value::Null) => app.continue_default_timeout,
                    Some(v) => match v.as_u64() {
                        Some(ms @ 10..=600_000) => std::time::Duration::from_millis(ms),
                        _ => anyhow::bail!("timeout_ms must be an integer from 10 to 600000, got {v}"),
                    },
                };
                // Run in the project root, as `terminal` runs a command (#655).
                let root = app.review.project_root().map(Path::to_path_buf);
                let trigger = crate::trigger::TriggerSpec::parse(args.get("trigger"), root)?;
                // A failed `continue` given a trigger says what became of it too: one that
                // started runs on; one that did not is `started: false` (#771).
                let not_run = |e: anyhow::Error| {
                    let report = crate::trigger::not_started(
                        "continue_failed",
                        "continue failed before any thread of the target was resumed, so \
                         the trigger did not run",
                    );
                    e.context(format!("continue failed; trigger: {report}"))
                };
                let had_trigger = trigger.is_some();
                let action = SignalAction::parse(args.get("signal"))?;
                let applied = match app.session.apply_signal_action(action) {
                    Ok(applied) => applied,
                    Err(e) if had_trigger => return Err(not_run(e)),
                    Err(e) => return Err(e),
                };
                if let Some(trigger) = trigger {
                    app.session.arm_trigger(trigger);
                }
                let out = app.session.cont(Some(timeout));
                // Never waits for the trigger: its state as it is at the stop.
                let out = match (out, app.session.take_trigger_report()) {
                    (Ok(mut out), Some(report)) => {
                        out["trigger"] = report;
                        Ok(out)
                    }
                    (Err(e), Some(report)) if report["started"] == true => {
                        Err(e.context(format!("continue failed; its trigger runs on: {report}")))
                    }
                    (Err(e), Some(report)) if report["reason"] == "spawn_failed" => {
                        Err(e.context(format!("continue failed; trigger: {report}")))
                    }
                    (Err(e), Some(_)) => Err(not_run(e)),
                    (out, _) => out,
                };
                with_signal_action(&mut app.session, out, applied)
            }
            "step" | "step_over" | "step_out" | "run_to" => {
                // Like `continue`, every operation that runs the target is bounded (#493).
                let timeout = match args.get("timeout_ms") {
                    None | Some(Value::Null) => app.continue_default_timeout,
                    Some(v) => match v.as_u64() {
                        Some(ms @ 10..=600_000) => std::time::Duration::from_millis(ms),
                        _ => anyhow::bail!("timeout_ms must be an integer from 10 to 600000, got {v}"),
                    },
                };
                // Checked before anything resumes.
                let run_to = if name == "run_to" {
                    let addr = app
                        .session
                        .resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                    let tid = match args.get("tid") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(
                            v.as_i64()
                                .and_then(|t| i32::try_from(t).ok())
                                .ok_or_else(|| anyhow::anyhow!("tid must be a thread id, got {v}"))?,
                        ),
                    };
                    Some((addr, tid))
                } else {
                    None
                };
                let frame = match args.get("frame") {
                    None | Some(Value::Null) => 0,
                    Some(v) => v
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("frame must be a frame number, got {v}"))?
                        as usize,
                };
                let action = SignalAction::parse(args.get("signal"))?;
                let applied = app.session.apply_signal_action(action)?;
                let out = match (name.as_str(), run_to) {
                    ("step", _) => app.session.step_with(Some(timeout)),
                    ("step_over", _) => app.session.step_over(Some(timeout)),
                    ("step_out", _) => app.session.step_out(frame, Some(timeout)),
                    (_, Some((addr, tid))) => app.session.run_to(addr, tid, Some(timeout)),
                    _ => unreachable!("run_to has its address"),
                };
                with_signal_action(&mut app.session, out, applied)
            }
            "signal_policy" => {
                let sigs = match args.get("signals") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(names)) => names
                        .iter()
                        .map(|n| match n.as_str() {
                            Some(s) => crate::siginfo::parse_signal_name(s),
                            None => Err(anyhow::anyhow!("signals must be signal names, got {n}")),
                        })
                        .collect::<Result<Vec<_>>>()?,
                    Some(Value::String(s)) => vec![crate::siginfo::parse_signal_name(s)?],
                    Some(v) => anyhow::bail!("signals must be an array of signal names, got {v}"),
                };
                let flag = |key: &str| match args.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::Bool(b)) => Ok(Some(*b)),
                    Some(v) => Err(anyhow::anyhow!("{key} must be true or false, got {v}")),
                };
                let (stop, pass) = (flag("stop")?, flag("pass")?);
                app.session.signal_policy(&sigs, stop, pass)
            }
            "write_stdin" => {
                let (bytes, eof) = write_stdin_args(&args)?;
                app.session.write_stdin(&bytes, eof)
            }
            "send_signal" => {
                let sig = match args.get("signal") {
                    Some(Value::String(s)) => crate::siginfo::parse_signal_name(s)?,
                    _ => anyhow::bail!("signal required: a signal name (\"SIGUSR1\")"),
                };
                let tid = match args.get("tid") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_i64()
                            .and_then(|t| i32::try_from(t).ok())
                            .filter(|t| *t > 0)
                            .ok_or_else(|| anyhow::anyhow!("tid must be a thread id, got {v}"))?,
                    ),
                };
                let value = match args.get("value") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_i64()
                            .map(|n| n as u64)
                            .or_else(|| v.as_u64())
                            .ok_or_else(|| anyhow::anyhow!("value must be an integer, got {v}"))?,
                    ),
                };
                app.session.send_signal(sig, tid, value)
            }
            "read_memory" => {
                let addr = app.session.resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                let len = args
                    .get("len")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| anyhow::anyhow!("len required"))?
                    as usize;
                let (val, bytes, ir_node_id) =
                    app.session.read_memory_for_op(addr, len, Some(&op_id))?;
                if let Some(pid) = app.session.active_pid() {
                    let mv = app.session.memory_view();
                    let (epoch, write_seq) = mv.epoch_and_write_seq(pid);
                    let region = mv.region_label_at(pid, addr);
                    let rec = mv.ledger().record(RecordOpInput {
                        op_id: &op_id,
                        kind: MemOpKind::Read,
                        tool: "read_memory",
                        meta: &meta,
                        pid,
                        epoch,
                        write_seq,
                        addr,
                        len,
                        region,
                        read_bytes: Some(&bytes),
                        before_bytes: None,
                        after_bytes: None,
                        ir_node_id: &ir_node_id,
                        t_ms: now_ms(),
                    });
                    pending_memory_op = Some(rec.ws_summary());
                }
                Ok(val)
            }
            "pin_memory" => {
                let len = match args.get("len") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("len must be a positive integer, got {v}")
                    })?),
                };
                let text = |key: &str| args.get(key).and_then(Value::as_str);
                app.session.pin_memory(
                    args.get("addr").unwrap_or(&Value::Null),
                    len,
                    text("type"),
                    opt_str(&args, "label")?,
                )
            }
            "unpin_memory" => {
                let which = args
                    .get("pin_id")
                    .filter(|v| !v.is_null())
                    .ok_or_else(|| anyhow::anyhow!("pin_id required (a pin id or \"all\")"))?;
                app.session.unpin_memory(which)
            }
            "list_pins" => Ok(app.session.list_pins()),
            "memory_diff" => {
                let pin_id = match args.get("pin_id") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_u64()
                            .ok_or_else(|| anyhow::anyhow!("pin_id must be a pin id, got {v}"))?,
                    ),
                };
                let since = args.get("since").and_then(Value::as_str);
                let against = match args.get("against") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.get("target").and_then(Value::as_str).ok_or_else(|| {
                        anyhow::anyhow!("against must be {{target: \"pid:N\"}}, got {v}")
                    })?),
                };
                app.session.memory_diff(pin_id, since, against)
            }
            "dirty_pages" => app.session.dirty_pages(&args),
            "write_memory" => {
                let addr = app.session.resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                // By field name (#309): addr is the struct instance, type + field + value
                // pick the bytes; the write itself takes the same path as raw data.
                let field = args.get("field").and_then(|v| v.as_str());
                let (addr, data, field_note) = match field {
                    Some(field) => {
                        if args.get("data").is_some() {
                            anyhow::bail!("pass either data or field + value, not both");
                        }
                        let ty = args
                            .get("type")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("type required with field"))?;
                        let value = args
                            .get("value")
                            .ok_or_else(|| anyhow::anyhow!("value required with field"))?;
                        let (at, hex, note) = app.session.plan_field_write(ty, addr, field, value)?;
                        (at, hex, Some(note))
                    }
                    None if args.get("type").is_some() || args.get("value").is_some() => {
                        anyhow::bail!("type and value write a field: pass field too (or only data)")
                    }
                    None => (
                        addr,
                        args.get("data")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("data required (or type + field + value)"))?
                            .to_string(),
                        None,
                    ),
                };
                let data = data.as_str();
                let planned_len = hex::decode(data).ok().map(|b| b.len()).unwrap_or(0);
                let before_bytes = if planned_len > 0 {
                    app.session.read_raw_bytes_for_ledger(addr, planned_len)
                } else {
                    None
                };
                let (val, after_bytes, ir_node_id) = app.session.write_memory_for_op(
                    addr,
                    data,
                    Some(&op_id),
                    before_bytes.as_deref(),
                )?;
                if let Some(pid) = app.session.active_pid() {
                    let mv = app.session.memory_view();
                    let (epoch, write_seq) = mv.epoch_and_write_seq(pid);
                    let region = mv.region_label_at(pid, addr);
                    let rec = mv.ledger().record(RecordOpInput {
                        op_id: &op_id,
                        kind: MemOpKind::Write,
                        tool: "write_memory",
                        meta: &meta,
                        pid,
                        epoch,
                        write_seq,
                        addr,
                        len: after_bytes.len(),
                        region,
                        read_bytes: None,
                        before_bytes: before_bytes.as_deref(),
                        after_bytes: Some(&after_bytes),
                        ir_node_id: &ir_node_id,
                        t_ms: now_ms(),
                    });
                    pending_memory_op = Some(rec.ws_summary());
                }
                let mut val = val;
                if let Some(note) = field_note {
                    val["field"] = note;
                }
                Ok(val)
            }
            "asan_shadow" => {
                let addr = app.session.resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                let len = match args.get("len") {
                    None | Some(Value::Null) => 8,
                    Some(v) => v
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("len must be a positive integer, got {v}"))?,
                };
                app.session.asan_shadow(addr, len)
            }
            "asan_poison" => {
                let addr = app.session.resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                let len = args
                    .get("len")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| anyhow::anyhow!("len required: a positive integer"))?;
                let unpoison = match args.get("unpoison") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(v) => anyhow::bail!("unpoison must be a boolean, got {v}"),
                };
                let (at, data, before, info) = app.session.plan_asan_poison(addr, len, unpoison)?;
                // The shadow bytes are target memory: written and recorded as write_memory
                // writes are (ledger op, IR Patch node).
                let (val, after_bytes, ir_node_id) = app.session.write_memory_as(
                    "asan_poison",
                    at,
                    &data,
                    Some(&op_id),
                    Some(&before),
                )?;
                if let Some(pid) = app.session.active_pid() {
                    let mv = app.session.memory_view();
                    let (epoch, write_seq) = mv.epoch_and_write_seq(pid);
                    let region = mv.region_label_at(pid, at);
                    let rec = mv.ledger().record(RecordOpInput {
                        op_id: &op_id,
                        kind: MemOpKind::Write,
                        tool: "asan_poison",
                        meta: &meta,
                        pid,
                        epoch,
                        write_seq,
                        addr: at,
                        len: after_bytes.len(),
                        region,
                        read_bytes: None,
                        before_bytes: Some(&before),
                        after_bytes: Some(&after_bytes),
                        ir_node_id: &ir_node_id,
                        t_ms: now_ms(),
                    });
                    pending_memory_op = Some(rec.ws_summary());
                }
                let mut val = val;
                if let (Some(out), Value::Object(extra)) = (val.as_object_mut(), info) {
                    out.extend(extra);
                }
                Ok(val)
            }
            "get_regs" => app.session.get_regs_in(args.get("set"), args.get("view")),
            "set_regs" => {
                let regs = args
                    .get("regs")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("regs required"))?;
                app.session.set_regs(&regs)
            }
            "force_return" => {
                let frame = match args.get("frame") {
                    None | Some(Value::Null) => 0,
                    Some(v) => v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("frame must be a non-negative integer, got {v}")
                    })?,
                };
                let float_size = match args.get("float_size") {
                    None | Some(Value::Null) => None,
                    Some(v) => match v.as_u64() {
                        Some(n @ (4 | 8)) => Some(n),
                        _ => anyhow::bail!("float_size must be 4 or 8, got {v}"),
                    },
                };
                let float = args.get("float").filter(|v| !v.is_null());
                if float_size.is_some() && float.is_none() {
                    anyhow::bail!("float_size needs float");
                }
                let mut req = crate::debug::ForceReturn {
                    frame: usize::try_from(frame).unwrap_or(usize::MAX),
                    force: args.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
                    ..Default::default()
                };
                match args.get("value") {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(o)) => {
                        if o.keys().any(|k| k != "rax" && k != "rdx") {
                            anyhow::bail!("value object takes only rax and rdx");
                        }
                        for (key, slot) in [("rax", &mut req.rax), ("rdx", &mut req.rdx)] {
                            if let Some(v) = o.get(key) {
                                *slot = Some(return_value_arg(&mut app.session, v)?);
                            }
                        }
                    }
                    Some(v) => req.rax = Some(return_value_arg(&mut app.session, v)?),
                }
                if let Some(f) = float {
                    let x = f
                        .as_f64()
                        .ok_or_else(|| anyhow::anyhow!("float must be a number"))?;
                    req.float = Some(crate::debug::ForceFloat {
                        value: x,
                        size: float_size,
                        given: f.clone(),
                    });
                }
                app.session.force_return(&req)
            }
            "set_breakpoint" => {
                let addr = app.session.resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("software");
                let len = match args.get("len").and_then(|v| v.as_u64()) {
                    Some(n) => Some(u8::try_from(n).context("len must be 1, 2, 4 or 8")?),
                    None => None,
                };
                let condition = args
                    .get("condition")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                let log = args.get("action").and_then(|v| v.as_str()) == Some("log");
                let capture: Vec<String> = match args.get("capture") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::String(c)) => vec![c.clone()],
                    Some(Value::Array(a)) => a
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .ok_or_else(|| anyhow::anyhow!("capture entries must be strings"))
                        })
                        .collect::<Result<_>>()?,
                    Some(_) => anyhow::bail!("capture must be an array of expressions"),
                };
                let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                let spec = args.get("addr").and_then(crate::debug::symbolic_spec);
                // Checked before anything is planted (#459).
                let threads = app.session.thread_scope_arg(args.get("threads"))?;
                let scoped = threads.is_some();
                // Set again after a relaunch that planted it already (#438).
                if let Some(out) = app.session.claim_replanted_breakpoint(
                    spec.as_deref(),
                    kind,
                    len,
                    condition,
                    log,
                    &capture,
                    force,
                    scoped,
                )? {
                    return Ok(out);
                }
                let mut out = app.session.set_breakpoint(
                    addr,
                    kind,
                    len,
                    condition,
                    log,
                    &capture,
                    force,
                    spec.as_deref(),
                )?;
                if let (Some(threads), Some(id)) = (threads, out["id"].as_u64()) {
                    let scope = app.session.scope_breakpoint(id, threads)?;
                    if let Some(fields) = scope.as_object() {
                        for (k, v) in fields {
                            out[k] = v.clone();
                        }
                    }
                    if out["kind"].as_str().is_some_and(|k| k.starts_with("watch")) {
                        out["note"] = json!("Stops after the access in the listed threads only (the stop names the tid); the stop's pc is the next instruction.");
                    }
                }
                // A spec is kept for the next launches of the binary (#438).
                app.session.plan_breakpoint(
                    &mut out,
                    spec.as_deref(),
                    kind,
                    len,
                    log,
                    &capture,
                    force,
                    scoped,
                );
                Ok(out)
            }
            "hit_summary" => {
                let bp = args.get("breakpoint_id").and_then(|v| v.as_u64());
                let clear = args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
                let recent = args.get("recent").and_then(|v| v.as_bool()).unwrap_or(false);
                let previous = args.get("previous").and_then(|v| v.as_bool()).unwrap_or(false);
                let ring =
                    opt_u64(&args, "ring")?.map(|n| usize::try_from(n).unwrap_or(usize::MAX));
                app.session.hit_summary(bp, clear, recent, previous, ring)
            }
            "hit_log" => {
                let limit = opt_u64(&args, "limit")?.unwrap_or(50);
                if !(1..=1000).contains(&limit) {
                    bail!("limit must be 1..=1000, got {limit}");
                }
                let tid = match opt_u64(&args, "tid")? {
                    Some(t) => Some(
                        i32::try_from(t)
                            .ok()
                            .filter(|t| *t > 0)
                            .ok_or_else(|| anyhow::anyhow!("tid {t} is not a thread id"))?,
                    ),
                    None => None,
                };
                let q = crate::debug::HitLogQuery {
                    since_n: opt_u64(&args, "since_n")?,
                    limit: limit as usize,
                    tid,
                    breakpoint_id: opt_u64(&args, "breakpoint_id")?,
                    previous: args.get("previous").and_then(|v| v.as_bool()).unwrap_or(false),
                    record: args.get("record").and_then(|v| v.as_bool()).unwrap_or(false),
                };
                app.session.hit_log(q)
            }
            "type_layout" => {
                let name = args
                    .get("type")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("type required"))?;
                let addr = match args.get("addr") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(app.session.resolve_addr(v)?),
                };
                let fields: Vec<String> = match args.get("fields") {
                    Some(Value::String(f)) => vec![f.clone()],
                    Some(Value::Array(a)) => a
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                };
                let detail = args.get("detail").and_then(|v| v.as_bool()).unwrap_or(false);
                let depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(0).min(4) as usize;
                app.session.type_layout(name, addr, &fields, detail, depth)
            }
            "print_value" => {
                let addr = args
                    .get("addr")
                    .filter(|v| !v.is_null())
                    .ok_or_else(|| anyhow::anyhow!("addr required"))?;
                let num = |k: &str| args.get(k).and_then(|v| v.as_u64());
                app.session.print_value(crate::debug::PrintValueArgs {
                    addr,
                    ty: args.get("type").and_then(|v| v.as_str()),
                    depth: num("depth"),
                    max_elems: num("max_elems"),
                    max_bytes: num("max_bytes"),
                    max_string: num("max_string"),
                })
            }
            "select_thread" => {
                let tid = args
                    .get("tid")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| anyhow::anyhow!("tid required"))? as i32;
                app.session.select_thread(tid)
            }
            "frame_locals" => {
                let frame = args.get("frame").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let names: Vec<String> = args
                    .get("names")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let detail = args.get("detail").and_then(|v| v.as_bool()).unwrap_or(false);
                app.session.frame_locals(frame, &names, detail)
            }
            "backtrace" => {
                let max = args
                    .get("max_frames")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(32) as usize;
                let detail = args.get("detail").and_then(|v| v.as_bool()).unwrap_or(false);
                app.session.backtrace(max, detail)
            }
            "lookup_symbol" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("query required"))?;
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                app.session.lookup_symbol(query, limit)
            }
            "search_memory" | "who_points_to" | "telescope" => {
                let (val, scanned) = match name.as_str() {
                    "search_memory" => app.session.search_memory(&args)?,
                    "who_points_to" => {
                        let addr = app
                            .session
                            .resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                        app.session.who_points_to(addr, &args)?
                    }
                    _ => {
                        let addr = app
                            .session
                            .resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                        let count = |key: &str, default: u64| match args.get(key) {
                            None | Some(Value::Null) => Ok(default),
                            Some(v) => v.as_u64().ok_or_else(|| {
                                anyhow::anyhow!("{key} must be a positive integer, got {v}")
                            }),
                        };
                        let words = count("words", 8)?;
                        let depth = count("depth", 3)?;
                        app.session.telescope(addr, words, depth)?
                    }
                };
                // A scan is a read: one ledger op with what was covered, not the bytes.
                if let Some(pid) = app.session.active_pid() {
                    let mv = app.session.memory_view();
                    let (epoch, write_seq) = mv.epoch_and_write_seq(pid);
                    let rec = mv.ledger().record(RecordOpInput {
                        op_id: &op_id,
                        kind: MemOpKind::Read,
                        tool: name.as_str(),
                        meta: &meta,
                        pid,
                        epoch,
                        write_seq,
                        addr: scanned.addr,
                        len: scanned.len,
                        region: Some(scanned.label),
                        read_bytes: None,
                        before_bytes: None,
                        after_bytes: None,
                        ir_node_id: "",
                        t_ms: now_ms(),
                    });
                    pending_memory_op = Some(rec.ws_summary());
                }
                Ok(val)
            }
            "addr_info" => {
                let addr = app
                    .session
                    .resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                app.session.addr_info(addr)
            }
            "disassemble" => {
                let addr = match args.get("addr") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(app.session.resolve_addr(v)?),
                };
                let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(16) as usize;
                let bytes = args.get("bytes").and_then(|v| v.as_u64()).map(|n| n as usize);
                app.session.disassemble(addr, count, bytes)
            }
            "read_output" => {
                let max = args
                    .get("max_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4096) as usize;
                app.session.read_output(max)
            }
            "remove_breakpoint" => {
                // One or the other: an `id` beside a `plan_id` was ignored (#874).
                let given = |k: &str| args.get(k).is_some_and(|v| !v.is_null());
                if given("plan_id") && given("id") {
                    anyhow::bail!(
                        "pass id (a breakpoint's runtime id) or plan_id (a kept spec, \"plan:N\"), not both"
                    );
                }
                // A kept spec by its own id, "plan:N" (#865): never a runtime id.
                let plan = args
                    .get("plan_id")
                    .filter(|v| !v.is_null())
                    .or_else(|| args.get("id").filter(|v| v.is_string()));
                if let Some(plan) = plan {
                    let plan = plan.as_str().ok_or_else(|| {
                        anyhow::anyhow!("plan_id is a kept spec's id like \"plan:3\", got {plan}")
                    })?;
                    return app.session.forget_breakpoint_spec(plan);
                }
                // A given id that is no runtime id (-1, 1.5, true) is invalid, not missing (#891).
                let id = match args.get("id").filter(|v| !v.is_null()) {
                    None => anyhow::bail!(
                        "id (a breakpoint's runtime id) or plan_id (a kept spec, \"plan:N\") required"
                    ),
                    Some(v) => v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!(
                            "invalid id {v}: a breakpoint's runtime id is a non-negative integer \
                             (list_breakpoints), a kept spec's is \"plan:N\""
                        )
                    })?,
                };
                app.session.remove_breakpoint(id)
            }
            "catch_syscall" => {
                let names = args
                    .get("names")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .map(|n| {
                                n.as_str()
                                    .map(str::to_string)
                                    .ok_or_else(|| anyhow::anyhow!("names must be strings"))
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                let numbers = args
                    .get("numbers")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .map(|n| {
                                n.as_u64()
                                    .ok_or_else(|| anyhow::anyhow!("numbers must be integers"))
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                let text = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::to_string);
                let catch = crate::debug::CatchSyscallArgs {
                    names,
                    numbers,
                    tid: args.get("tid").and_then(|v| v.as_i64()).map(|t| t as i32),
                    when: text("when"),
                    condition: text("condition"),
                    action: text("action"),
                };
                if let Some(out) = app.session.claim_replanted_catch(&catch)? {
                    return Ok(out);
                }
                let mut out = app.session.catch_syscall(catch.clone())?;
                // Kept for the next launches of the binary (#438).
                app.session.plan_catch(&mut out, &catch);
                Ok(out)
            }
            "breakpoint_limits" => app.session.breakpoint_limits(),
            "list_breakpoints" => app.session.list_breakpoints(),
            "runtime_info" => app.session.runtime_info(),
            "debug_info_status" => app.session.debug_info_status(),
            "evaluate" => {
                let expr = args
                    .get("expr")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("expr required"))?;
                app.session.evaluate(expr)
            }
            "maps" => app.session.maps_query(&args),
            "snapshot_ir" => Ok(app.session.snapshot_ir()),
            "project" => {
                let propose: ProposeArgs =
                    serde_json::from_value(args.clone()).context("project arguments")?;
                let mut out = app.projector.project(&app.session.ir)?;
                let recent = app.events.recent_events();
                let ledger = app.session.memory_view().ledger();
                let AppState {
                    session, review, ..
                } = &mut *app;
                let proposed = review
                    .propose_with_ledger(&session.ir, &recent, &propose, Some(&ledger))
                    .map_err(review_err)?;
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("review".into(), proposed);
                }
                app.emit_projection();
                Ok(out)
            }
            "apply_constraint" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("key required"))?;
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("text required"))?;
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("contract");
                let target = args.get("target").and_then(|v| v.as_str());
                let expression = args.get("expression").and_then(|v| v.as_str());
                let memory: Option<MemoryConstraintSpec> = match args.get("memory") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        serde_json::from_value(v.clone())
                            .map_err(|e| anyhow::anyhow!("invalid memory constraint: {e}"))?,
                    ),
                };
                let project_id = app.review.active_project_id().map(str::to_string);
                let (node_id, edge_id) = app
                    .session
                    .ir
                    .apply_constraint_with_memory(
                        key,
                        kind,
                        text,
                        target,
                        expression,
                        memory.as_ref(),
                        ConstraintSource::Agent,
                        project_id.as_deref(),
                    )
                    .map_err(|e| anyhow::anyhow!(e))?;
                // Applied again: it binds the target it names now (#845); it warns of
                // Petard int3s already in the data it guards (#850).
                let warned = memory
                    .is_some()
                    .then(|| app.session.guard_applied(&node_id))
                    .flatten();
                app.emit_constraints();
                let mut out = json!({
                    "ok": true,
                    "node_id": node_id,
                    "edge_id": edge_id,
                    "ir_version": app.session.ir.version,
                });
                if let Some(Value::Object(w)) = warned {
                    out.as_object_mut().unwrap().extend(w);
                }
                Ok(out)
            }
            "list_memory_guards" => {
                let target = args.get("target").and_then(|v| v.as_str());
                let mut guards = app.session.ir.active_memory_guards(target);
                app.session.annotate_memory_guards(&mut guards);
                Ok(json!({
                    "guards": guards,
                    "count": guards.len(),
                }))
            }
            "snapshot_sandbox" => {
                let id = args.get("id").and_then(|v| v.as_str());
                let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("");
                let revision = Some(app.review.latest_rev()).filter(|r| *r > 0);
                let AppState {
                    session, snapshots, ..
                } = &mut *app;
                snapshots.create(&mut session.ir, id, note, revision)
            }
            "list_snapshots" => app.snapshots.list(),
            "restore_snapshot" => {
                if app.session.has_live_target() {
                    bail!("live target attached; call detach or reset before restore_snapshot");
                }
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("id required"))?;
                let AppState {
                    session, snapshots, ..
                } = &mut *app;
                snapshots.restore_keeping_human_constraints(&mut session.ir, id)
            }
            "list_targets" => Ok(app.session.list_targets()),
            "select_target" => {
                let pid =
                    args.get("pid")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow::anyhow!("pid required"))? as i32;
                app.session.select_target(pid)
            }
            "list_threads" => app.session.list_threads(),
            "thread_census" => {
                let tids = match args.get("tids") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(list)) => Some(
                        list.iter()
                            .map(|v| {
                                v.as_i64()
                                    .and_then(|t| i32::try_from(t).ok())
                                    .ok_or_else(|| anyhow::anyhow!("tids: {v} is not a thread id"))
                            })
                            .collect::<Result<Vec<i32>>>()?,
                    ),
                    Some(_) => anyhow::bail!("tids must be an array of thread ids"),
                };
                // A non-integer or negative count is refused; a large one is clamped.
                let frames = match args.get("frames") {
                    None | Some(Value::Null) => 4,
                    Some(v) => v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("frames must be a non-negative integer, got {v}")
                    })? as usize,
                };
                app.session.thread_census(tids.as_deref(), frames)
            }
            "sandbox_audit" => {
                let enabled = match args.get("enabled") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(v) => anyhow::bail!("enabled must be a boolean, got {v}"),
                };
                app.session.sandbox_audit(enabled)
            }
            "sandbox_denials" => {
                let since_ms = match args.get("since_ms") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("since_ms must be a non-negative integer, got {v}")
                    })?),
                };
                app.session.sandbox_denials(since_ms)
            }
            "heap_chunk" => {
                let addr = app
                    .session
                    .resolve_addr(args.get("addr").unwrap_or(&Value::Null))?;
                app.session.heap_chunk(addr)
            }
            "heap_bins" => {
                let thread = match args.get("thread") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_i64()
                            .and_then(|t| i32::try_from(t).ok())
                            .ok_or_else(|| anyhow::anyhow!("thread: {v} is not a thread id"))?,
                    ),
                };
                let shown = match args.get("max_chunks") {
                    None | Some(Value::Null) => 3,
                    Some(v) => v.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("max_chunks must be a non-negative integer, got {v}")
                    })?
                    .min(64) as usize,
                };
                app.session.heap_bins(thread, shown)
            }
            "snapshot_ir_delta" => {
                let since = args
                    .get("since_version")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                Ok(app.session.snapshot_ir_delta(since))
            }
            "record_test" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("key required"))?;
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("name required"))?;
                let result = args
                    .get("result")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("result required"))?;
                let covers = args.get("covers").and_then(|v| v.as_str());
                let detail = args.get("detail").and_then(|v| v.as_str());
                let (rev, tree_hash) = app.review.test_stamp();
                let stamp = TestStamp {
                    source: args
                        .get("source")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    project_id: app.review.active_project_id().map(str::to_string),
                    rev,
                    tree_hash,
                };
                let (node_id, edge_id) = app
                    .session
                    .ir
                    .record_test(key, name, result, covers, detail, &stamp)
                    .map_err(|e| anyhow::anyhow!(e))?;
                app.emit_projection();
                let binary = app
                    .session
                    .ir
                    .nodes
                    .get(&node_id)
                    .and_then(|n| crate::ir::BinaryStamp::of_props(&n.props));
                Ok(json!({
                    "ok": true,
                    "node_id": node_id,
                    "edge_id": edge_id,
                    "ir_version": app.session.ir.version,
                    "rev": stamp.rev,
                    "tree_hash": stamp.tree_hash,
                    "binary": binary,
                }))
            }
            "record_trace" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("key required"))?;
                let summary = args
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("summary required"))?;
                let events = args.get("events").cloned();
                let target = args.get("target").and_then(|v| v.as_str());
                let (node_id, edge_id) = app
                    .session
                    .ir
                    .record_trace(key, summary, events, target)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok(json!({
                    "ok": true,
                    "node_id": node_id,
                    "edge_id": edge_id,
                    "ir_version": app.session.ir.version,
                }))
            }
            other => Err(anyhow::anyhow!("unknown tool: {other}")),
        })(),
        };

        let t1 = now_ms();
        let duration_ms = t1.saturating_sub(t0);
        match &result {
            Ok(value) => {
                let stop_reason = value.get("stop_reason").cloned();
                let links = crate::events::EventBus::links_for_tool(&name, value);
                let status = crate::events::EventBus::status_from_result(&name, value);
                let focus = crate::op_focus::on_end(&name, &args, value, &app.session.ir);
                app.events.emit_ended_with_focus(
                    OpEnded {
                        op_id,
                        tool: name.clone(),
                        status,
                        duration_ms,
                        press: press_on_end(&name, true),
                        stop_reason,
                        error: None,
                        target_pid: app.session.active_pid(),
                        links,
                        agent_id: caller_agent_id.clone(),
                        t1_unix_ms: t1,
                    },
                    focus,
                );
                let exited = value
                    .get("stop_reason")
                    .and_then(|s| s.get("kind"))
                    .and_then(|k| k.as_str())
                    .is_some_and(|k| matches!(k, "exited" | "signaled"));
                if matches!(
                    name.as_str(),
                    "launch" | "attach" | "detach" | "reset" | "select_target" | "list_targets"
                ) || exited
                {
                    sync_board_target(&app);
                }
            }
            Err(err) => {
                app.events.emit_ended(OpEnded {
                    op_id,
                    tool: name.clone(),
                    status: "failed".into(),
                    duration_ms,
                    press: press_on_end(&name, false),
                    stop_reason: None,
                    error: Some(format!("{err:#}")),
                    target_pid: app.session.active_pid(),
                    links: Vec::new(),
                    agent_id: caller_agent_id,
                    t1_unix_ms: t1,
                });
            }
        }
        app.session.fill_pending_lines(false);
        let events = app.events.clone();
        drop(app);
        if let Some(mem_op_event) = pending_memory_op {
            events.emit_memory_op(mem_op_event);
        }
        result
    })
    .await?
}

pub(crate) fn sync_board_target(app: &AppState) {
    match app.session.active_pid() {
        Some(pid) => {
            let program = app
                .session
                .active_program()
                .unwrap_or_else(|| format!("pid:{pid}"));
            app.events.set_target(Some(pid), Some(program));
        }
        None => app.events.set_target(None, None),
    }
    app.events.set_targets(app.session.list_targets());
}

/// An MCP client over TCP for tests that drive the server as an agent does (#468).
#[cfg(test)]
pub(crate) mod test_client {
    use super::*;
    use std::time::{Duration, Instant};

    /// Serve `ctx` on a fresh local port, one task per connection, as `serve_tcp` does.
    pub(crate) async fn serve(ctx: &McpCtx) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle_stream(stream, ctx.clone()));
            }
        });
        addr
    }

    /// One connection.
    pub(crate) struct Client {
        writer: tokio::net::tcp::OwnedWriteHalf,
        lines: tokio::io::Lines<BufReader<tokio::net::tcp::OwnedReadHalf>>,
        id: u64,
    }

    impl Client {
        pub(crate) async fn connect(addr: std::net::SocketAddr) -> Self {
            let (reader, writer) = TcpStream::connect(addr).await.unwrap().into_split();
            Client {
                writer,
                lines: BufReader::new(reader).lines(),
                id: 0,
            }
        }

        /// One request and its answer, which must come within `within`.
        pub(crate) async fn rpc(
            &mut self,
            method: &str,
            params: Value,
            within: Duration,
        ) -> (Value, Duration) {
            self.id += 1;
            let id = self.id;
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            let t = Instant::now();
            write_msg(&mut self.writer, &req).await.unwrap();
            let line = tokio::time::timeout(within, self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("{method} {params}: no answer within {within:?}"))
                .unwrap()
                .expect("a response");
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["id"], id, "{resp}");
            (resp, t.elapsed())
        }

        /// A `tools/call` that must succeed: its `structuredContent`.
        pub(crate) async fn tool(&mut self, name: &str, args: Value, within: Duration) -> Value {
            let call = json!({ "name": name, "arguments": args });
            let (resp, _) = self.rpc("tools/call", call, within).await;
            assert!(resp.get("error").is_none(), "{name}: {resp}");
            resp["result"]["structuredContent"].clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line past the cap is read through in chunks and dropped, never held whole;
    /// the lines around it come through intact (#755).
    #[tokio::test]
    async fn bounded_line_reader_discards_only_the_overlong_line() {
        let input = b"abc\n0123456789xyz\n\nlast".to_vec();
        let mut reader = BufReader::with_capacity(4, &input[..]);
        let mut buf = Vec::new();
        let mut got = Vec::new();
        loop {
            match read_bounded_line(&mut reader, &mut buf, 8).await.unwrap() {
                McpLine::Eof => break,
                McpLine::TooLong(n) => got.push(format!("too long: {n}")),
                McpLine::Line => {
                    assert!(buf.capacity() <= 16, "{}", buf.capacity());
                    got.push(String::from_utf8(buf.clone()).unwrap());
                }
            }
        }
        assert_eq!(got, ["abc", "too long: 13", "", "last"]);
        // Exactly at the cap is a line; one byte more is not.
        let mut r = BufReader::new(&b"12345678\n123456789"[..]);
        assert!(matches!(
            read_bounded_line(&mut r, &mut buf, 8).await.unwrap(),
            McpLine::Line
        ));
        assert!(matches!(
            read_bounded_line(&mut r, &mut buf, 8).await.unwrap(),
            McpLine::TooLong(9)
        ));
        // A `\r` before the `\n` is line ending, not length, also across a chunk edge.
        let input = b"1234567\r\n12345678\r\n123456789\r\n\r\nend\r".to_vec();
        let mut r = BufReader::with_capacity(4, &input[..]);
        let mut got = Vec::new();
        loop {
            match read_bounded_line(&mut r, &mut buf, 8).await.unwrap() {
                McpLine::Eof => break,
                McpLine::TooLong(n) => got.push(format!("too long: {n}")),
                McpLine::Line => got.push(String::from_utf8(buf.clone()).unwrap()),
            }
        }
        assert_eq!(got, ["1234567", "12345678", "too long: 9", "", "end"]);
    }

    /// An over-limit request line gets a JSON-RPC error (id null: the line was not
    /// parsed) and the same stream keeps serving; a request at the limit works.
    #[tokio::test]
    async fn overlong_request_line_is_refused_and_the_stream_keeps_serving() {
        let tmp = std::env::temp_dir().join(format!("petard-mcp-line-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let ctx = McpCtx::new(AppState::new(tmp.clone(), tmp.join("review")));
        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(handle_rw(BufReader::new(server_r), server_w, ctx));
        let ping = |id: u64, pad: usize, end: &str| {
            let head = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping","params":{{"pad":""#);
            let tail = r#""}}"#;
            let fill = pad - head.len() - tail.len();
            format!("{head}{}{tail}{end}", "x".repeat(fill))
        };
        let writer = tokio::spawn(async move {
            let lines = [
                ping(1, MAX_MCP_LINE_BYTES + 1, "\n"),
                ping(2, 64, "\n"),
                ping(3, MAX_MCP_LINE_BYTES, "\n"),
                // CRLF framing: the `\r` is part of the line ending, not the request.
                ping(4, MAX_MCP_LINE_BYTES, "\r\n"),
                ping(5, MAX_MCP_LINE_BYTES + 1, "\r\n"),
                ping(6, 64, "\r\n"),
            ];
            for l in lines {
                client_w.write_all(l.as_bytes()).await.unwrap();
            }
            client_w.shutdown().await.unwrap();
        });
        let mut lines = BufReader::new(client_r).lines();
        async fn next<R: tokio::io::AsyncBufRead + Unpin>(
            lines: &mut tokio::io::Lines<R>,
        ) -> Value {
            let l = lines.next_line().await.unwrap().expect("a response");
            serde_json::from_str(&l).unwrap()
        }
        let err = next(&mut lines).await;
        assert_eq!(err["id"], Value::Null, "{err}");
        assert_eq!(err["error"]["code"], -32600, "{err}");
        assert_eq!(err["error"]["data"]["len"], MAX_MCP_LINE_BYTES + 1, "{err}");
        let msg = err["error"]["message"].as_str().unwrap();
        assert!(msg.contains("over the 4194304-byte limit"), "{msg}");
        let ok = next(&mut lines).await;
        assert_eq!(ok["id"], 2, "{ok}");
        assert_eq!(ok["result"], json!({}), "{ok}");
        for id in [3, 4] {
            let ok = next(&mut lines).await;
            assert_eq!(ok["id"], id, "{ok}");
            assert_eq!(ok["result"], json!({}), "{ok}");
        }
        let err = next(&mut lines).await;
        assert_eq!(err["id"], Value::Null, "{err}");
        assert_eq!(err["error"]["data"]["len"], MAX_MCP_LINE_BYTES + 1, "{err}");
        let ok = next(&mut lines).await;
        assert_eq!(ok["id"], 6, "{ok}");
        writer.await.unwrap();
        server.await.unwrap().unwrap();
    }

    /// #468: while a `continue` runs, a new connection's `tools/call` fails at once with
    /// `target_running` instead of queueing behind the continue until the target stops;
    /// `record_test` (evidence, not the target) still queues and is recorded once it
    /// returns. `initialize` and `tools/list` answer meanwhile (B-27 reported a new
    /// connection that could not initialize). Once the continue returns, calls work again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_calls_fail_fast_while_continue_runs() {
        use std::time::{Duration, Instant};
        use test_client::{serve, Client};
        let _serial = crate::tracer::TEST_SERIAL.lock().await;
        let base = crate::review::test_support::scratch("mcp-468-fail-fast");
        let ctx = McpCtx::new(AppState::new(base.join("workspace"), base.join("review")));
        let addr = serve(&ctx).await;
        let second = Duration::from_secs(1);

        // The first client launches and continues: with nothing running, neither call
        // is refused.
        let mut first = Client::connect(addr).await;
        let args = json!({ "binary": "/bin/sh", "args": ["-c", "while :; do :; done"] });
        let pid = first.tool("launch", args, second).await["pid"]
            .as_i64()
            .expect("launch pid") as i32;
        let cont = tokio::spawn(async move {
            let args = json!({ "timeout_ms": 10000 });
            first.tool("continue", args, Duration::from_secs(15)).await
        });
        let t = Instant::now();
        while ctx.gate.running_pid() != Some(pid) {
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "continue never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // A second client, on a new connection.
        let mut client = Client::connect(addr).await;
        let (init, _) = client.rpc("initialize", json!({}), second).await;
        assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME, "{init}");
        let (listed, _) = client.rpc("tools/list", json!({}), second).await;
        assert!(
            listed["result"]["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["name"] == "stop")),
            "{listed}"
        );
        let mut running_ms = 0;
        for tool in ["get_regs", "stop", "list_targets"] {
            let call = json!({ "name": tool, "arguments": {} });
            let (resp, took) = client.rpc("tools/call", call, second).await;
            let err = &resp["error"];
            assert_eq!(err["code"], TARGET_RUNNING_CODE, "{tool}: {resp}");
            let msg = err["message"].as_str().unwrap_or_default();
            assert!(msg.starts_with("target_running: "), "{tool}: {msg}");
            assert!(msg.contains(&format!("on pid {pid} ")), "{tool}: {msg}");
            assert!(msg.contains("/api/debug/interrupt"), "{tool}: {msg}");
            assert_eq!(err["data"]["error"], "target_running", "{tool}: {resp}");
            assert_eq!(err["data"]["pid"], pid, "{tool}: {resp}");
            let ms = err["data"]["running_ms"].as_u64().expect("running_ms");
            assert!(ms >= running_ms, "{tool}: {ms} < {running_ms}");
            running_ms = ms;
            eprintln!("{tool}: target_running after {took:?} (running {ms} ms)");
        }

        // Evidence the host records meanwhile is not refused: it waits for the continue.
        let mut recorder = Client::connect(addr).await;
        let recorded = tokio::spawn(async move {
            let args = json!({ "key": "t468", "name": "t468", "result": "pass" });
            recorder
                .tool("record_test", args, Duration::from_secs(15))
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !recorded.is_finished(),
            "record_test ran beside the continue"
        );

        // The calls neither stopped nor queued anything else: the continue still runs.
        assert_eq!(ctx.gate.running_pid(), Some(pid));
        assert!(!cont.is_finished(), "the continue returned early");

        // A human pause ends it; then the test is recorded, and the second connection's
        // calls work again.
        assert!(ctx.gate.interrupt().unwrap().was_running);
        let stopped = tokio::time::timeout(Duration::from_secs(2), cont)
            .await
            .expect("continue returned")
            .unwrap();
        assert_eq!(stopped["stop_reason"]["kind"], "interrupted", "{stopped}");
        let recorded = tokio::time::timeout(Duration::from_secs(2), recorded)
            .await
            .expect("record_test answered")
            .unwrap();
        assert_eq!(recorded["ok"], true, "{recorded}");
        let regs = client.tool("get_regs", json!({}), second).await;
        assert!(regs["regs"]["rip"].is_u64(), "{regs}");
        client.tool("reset", json!({}), second).await;
    }

    #[test]
    fn a_pin_label_that_is_not_a_string_is_refused() {
        let args = serde_json::json!({ "label": 7, "other": "x", "none": null });
        let e = format!("{:#}", opt_str(&args, "label").unwrap_err());
        assert_eq!(e, "label must be a string, got 7");
        assert!(opt_str(&serde_json::json!({ "label": ["a"] }), "label").is_err());
        assert!(opt_str(&serde_json::json!({ "label": true }), "label").is_err());
        assert_eq!(opt_str(&args, "other").unwrap(), Some("x"));
        assert_eq!(opt_str(&args, "none").unwrap(), None);
        assert_eq!(opt_str(&args, "missing").unwrap(), None);
    }
    #[test]
    fn human_only_review_actions_are_not_mcp_tools() {
        let schemas = tool_schemas();
        let names: Vec<&str> = schemas
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for forbidden in [
            "approve",
            "reject",
            "export",
            "retire",
            "restore_workspace",
            "touch",
            // #986: discarding hunks writes the project tree for the person.
            "discard",
            // #1015: re-pinning the base archives the revisions.
            "repin",
            "base",
        ] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "{forbidden} must stay HTTP-only, found in {names:?}"
            );
        }
        let project = schemas
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "project")
            .unwrap();
        let props = project["inputSchema"]["properties"].as_object().unwrap();
        for key in [
            "summary",
            "rationale",
            "confidence",
            "confidence_note",
            "evidence_node_ids",
        ] {
            assert!(props.contains_key(key), "project schema missing {key}");
        }
        assert!(project["inputSchema"].get("required").is_none());
        assert!(
            !props.contains_key("status"),
            "the agent cannot set review status"
        );
    }

    #[test]
    fn run_control_is_not_an_mcp_tool() {
        let schemas = tool_schemas();
        let names: Vec<&str> = schemas
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for forbidden in [
            "pause",
            "resume",
            "gate",
            "interrupt",
            "run_control",
            "step_mode",
        ] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "{forbidden} must stay human-only HTTP, found in {names:?}"
            );
        }
    }

    /// `tools/list` must stay byte-identical: run control adds no agent-visible surface.
    /// Regenerate deliberately with `PETARD_BLESS=1 cargo test -p petard-control`.
    #[test]
    fn tools_list_matches_snapshot() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mcp-tools-list.json");
        let current =
            serde_json::to_string_pretty(&json!({ "tools": tool_schemas() })).unwrap() + "\n";
        if std::env::var_os("PETARD_BLESS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &current).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .expect("tools/list snapshot fixture")
            .replace("\r\n", "\n");
        assert!(
            current == expected,
            "tools/list changed; MCP tools are agent-visible, so update the snapshot only on purpose"
        );
    }

    /// #842: `write_stdin` says how much one call can carry, from the request limit.
    #[test]
    fn write_stdin_description_says_to_split_large_inputs() {
        let schemas = tool_schemas();
        let tool = schemas
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "write_stdin")
            .unwrap();
        let text = tool["description"].as_str().unwrap();
        let limit = format!("{} MiB", MAX_MCP_LINE_BYTES >> 20);
        assert!(text.contains(&limit), "{text}");
        assert!(text.contains("split a larger input across calls"), "{text}");
    }

    /// The schema's `memory.rule` enum is exactly the set `MemoryConstraintSpec::validate` accepts.
    #[test]
    fn apply_constraint_memory_rule_enum_matches_validate() {
        let schemas = tool_schemas();
        let tool = schemas
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "apply_constraint")
            .unwrap();
        let memory = &tool["inputSchema"]["properties"]["memory"];
        let rules: Vec<&str> = memory["properties"]["rule"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(rules, MEMORY_GUARD_RULES);
        let spec = |rule: &str| MemoryConstraintSpec {
            target_id: "pid:1".into(),
            addr: 0x1000,
            len: 8,
            rule: rule.into(),
            expr: Some("x == 0".into()),
            region: None,
        };
        for rule in &rules {
            assert!(spec(rule).validate().is_ok(), "validate rejects {rule}");
        }
        for rule in ["no_write", "value_ne", "", "NO_AGENT_WRITE"] {
            assert!(spec(rule).validate().is_err(), "validate accepts {rule}");
        }
        assert_eq!(
            memory["required"],
            json!(["target_id", "addr", "len", "rule"])
        );
        assert_eq!(
            memory["properties"]["len"]["maximum"],
            json!(MAX_MEMORY_CONSTRAINT_LEN)
        );
    }

    #[test]
    fn project_args_parse_with_and_without_fields() {
        let none: ProposeArgs = serde_json::from_value(json!({})).unwrap();
        assert!(none.summary.is_none() && none.evidence_node_ids.is_empty());
        let full: ProposeArgs = serde_json::from_value(json!({
            "summary": "fix", "confidence": "high", "evidence_node_ids": ["n1"]
        }))
        .unwrap();
        assert_eq!(full.summary.as_deref(), Some("fix"));
        assert_eq!(full.evidence_node_ids, vec!["n1".to_string()]);
    }

    #[tokio::test]
    async fn single_debugger_lease_blocks_non_holder_and_allows_non_debugger_tools() {
        let tmp = std::env::temp_dir().join(format!("petard-lease-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let state = Arc::new(Mutex::new(AppState::new(tmp.clone(), tmp.join("review"))));

        {
            let app = state.lock().await;
            let mut lg = app.debugger_lease.lock().unwrap();
            let lease = lg.acquire("debugger-1", Some("t-1".into())).unwrap();
            assert_eq!(lease.holder_agent_id, "debugger-1");
            assert_eq!(lease.lease_epoch, 1);
            let err = lg.acquire("researcher-1", Some("t-1".into())).unwrap_err();
            assert_eq!(err.0, 409);
            assert_eq!(err.1["error"], "debugger_lease_held");
        }

        // Non-holder is rejected on debugger tools without touching ptrace.
        let denied = call_tool_with_meta(
            "get_regs",
            json!({}),
            OpMeta {
                agent_id: Some("researcher-1".into()),
                ..OpMeta::default()
            },
            &state,
        )
        .await
        .unwrap_err();
        assert!(
            denied.to_string().contains("debugger_lease_denied"),
            "unexpected error: {denied:#}"
        );

        // Non-holder is still allowed on lock-free non-debugger IR tools.
        let ir = call_tool_with_meta(
            "list_memory_guards",
            json!({}),
            OpMeta {
                agent_id: Some("researcher-1".into()),
                ..OpMeta::default()
            },
            &state,
        )
        .await
        .unwrap();
        assert_eq!(ir["count"], 0);

        // Lease holder is permitted to enter debugger tools (fails only because no target attached).
        let holder_err = call_tool_with_meta(
            "get_regs",
            json!({}),
            OpMeta {
                agent_id: Some("debugger-1".into()),
                ..OpMeta::default()
            },
            &state,
        )
        .await
        .unwrap_err();
        assert!(
            !holder_err.to_string().contains("debugger_lease_denied"),
            "holder should pass lease check, got: {holder_err:#}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn apply_constraint_memory_guard_is_listed_by_list_memory_guards() {
        let tmp = std::env::temp_dir().join(format!("petard-memguard-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let state = Arc::new(Mutex::new(AppState::new(tmp.clone(), tmp.join("review"))));

        let applied = call_tool_with_meta(
            "apply_constraint",
            json!({
                "key": "ring-head",
                "text": "agent must not write the ring head",
                "memory": {
                    "target_id": "pid:4242",
                    "addr": "0x7f001000",
                    "len": 16,
                    "rule": "no_agent_write",
                    "region": "evmap.head"
                }
            }),
            OpMeta::default(),
            &state,
        )
        .await
        .unwrap();
        assert_eq!(applied["ok"], true);

        let listed = call_tool_with_meta(
            "list_memory_guards",
            json!({ "target": "pid:4242" }),
            OpMeta::default(),
            &state,
        )
        .await
        .unwrap();
        assert_eq!(listed["count"], 1);
        let guard = &listed["guards"][0];
        assert_eq!(guard["key"], "ring-head");
        assert_eq!(guard["target_id"], "pid:4242");
        assert_eq!(guard["addr"], 0x7f00_1000u64);
        assert_eq!(guard["len"], 16);
        assert_eq!(guard["rule"], "no_agent_write");

        let other = call_tool_with_meta(
            "list_memory_guards",
            json!({ "target": "pid:1" }),
            OpMeta::default(),
            &state,
        )
        .await
        .unwrap();
        assert_eq!(other["count"], 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn debugger_lease_handoff_blocks_while_in_flight_and_bumps_epoch() {
        let mut ls = DebuggerLeaseState::default();
        let l1 = ls.acquire("primary", Some("t-1".into())).unwrap();
        assert_eq!(l1.lease_epoch, 1);

        ls.in_flight = 1;
        let busy = ls
            .handoff(Some("primary"), "debugger-1", Some("t-1".into()))
            .unwrap_err();
        assert_eq!(busy.0, 409);
        assert_eq!(busy.1["error"], "debugger_op_in_flight");

        ls.in_flight = 0;
        let l2 = ls
            .handoff(Some("primary"), "debugger-1", Some("t-1".into()))
            .unwrap();
        assert_eq!(l2.holder_agent_id, "debugger-1");
        assert_eq!(l2.lease_epoch, 2);

        // Wrong holder release rejected unless forced.
        assert_eq!(ls.release(Some("primary"), false).unwrap_err().0, 409);
        assert!(ls.release(None, true).unwrap().is_some());
        assert!(ls.lease_value().is_none());
    }

    #[tokio::test]
    async fn debugger_lease_round_trip_and_post_force_release_handoff_rejected() {
        let tmp = std::env::temp_dir().join(format!(
            "petard-lease-rt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let app = Arc::new(Mutex::new(AppState::new(tmp.clone(), tmp.join("review"))));
        // Coordinator acquires as its session id (`host-1`), hands off to `debugger-1`,
        // then `debugger-1` returns the lease back to `host-1`.
        {
            let a = app.lock().await;
            let mut ls = a.debugger_lease.lock().unwrap();
            ls.acquire("host-1", Some("t-1".into())).unwrap();
            ls.handoff(Some("host-1"), "debugger-1", Some("t-1".into()))
                .unwrap();
            let returned = ls
                .handoff(Some("debugger-1"), "host-1", Some("t-1".into()))
                .unwrap();
            assert_eq!(returned.holder_agent_id, "host-1");
        }
        // Coordinator can now execute a debugger tool again under `host-1`.
        let coord_meta = OpMeta {
            agent_id: Some("host-1".into()),
            ..Default::default()
        };
        let res = call_tool_with_meta("get_regs", json!({}), coord_meta, &app).await;
        assert!(
            !res.unwrap_err()
                .to_string()
                .contains("debugger_lease_denied"),
            "coordinator must regain debugger access after worker returns lease"
        );

        // After Stop force-releases the lease, a late worker handoff must NOT resurrect it.
        {
            let a = app.lock().await;
            let mut ls = a.debugger_lease.lock().unwrap();
            ls.release(None, true).unwrap();
            let (status, body) = ls
                .handoff(Some("debugger-1"), "host-1", Some("t-1".into()))
                .unwrap_err();
            assert_eq!(status, 409);
            assert_eq!(body["error"], "no_active_lease");
            assert!(ls.lease_value().is_none());
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
