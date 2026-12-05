# MCP tool schemas (Phase 4)

Authoritative runtime schemas come from `tools/list` on the control process. This page mirrors them for humans.

Framing: newline-delimited JSON-RPC 2.0 over TCP `7400` (or `--transport stdio`).

## launch / attach / stop / continue / step / detach / reset

Same as prior phases. `launch` may keep prior targets (Phase 3). Soft-BP `continue` still steps past `int3` (write `0xCC` in prose) before re-arm.

`continue` resumes by itself past `action: "log"` hits and false conditions. It hands back after 100,000 such hits or 120 s with `stop_reason.kind = "log_limit"`. That stop is not a breakpoint hit: `breakpoint_id` is `null` and there is no `watch`, and `logged` carries `cap` (`"hits"` or `"time"`) and `last_resumed_breakpoint_id`. Call `continue` again to keep going.

`continue` takes an optional `timeout_ms` (10 to 600000). Agents should always pass it: without it `continue` waits as long as the target runs, and every other debugger call queues behind it. When the time is up the target gets one SIGSTOP, every thread is stopped (all-stop, breakpoints stay armed) and the call returns `stop_reason.kind = "timeout"` with `tid`, `location`, `timeout_ms`, `elapsed_ms`, `threads` and `thread_summary` (`[{tid, state, pc_location}]` for every thread). A breakpoint or signal that lands at the same moment is reported instead, and the extra SIGSTOP is swallowed on the next resume. If the target does not take the SIGSTOP within 2 s (a task in uninterruptible sleep, e.g. a `vfork` parent), the call returns `kind = "timeout"` with `stopped: false`: the target is still running. If the first stop lands but some threads do not stop within another 2 s, the result lists them in `unstopped_tids` (their `thread_summary` state is the `/proc` state, e.g. `D`). Until those stops are collected, register, step and ptrace tools on the running threads fail with ESRCH. Collect them with `continue {timeout_ms}`, which waits for the outstanding stops (up to `timeout_ms`) and reports `kind = "timeout"` again without resuming, or with `stop`, which waits up to 2 s. `detach` waits up to 2 s too; threads still running then are listed in `detach_pending_tids` and detached at their next stop, with the pending SIGSTOP dropped. When logged or false-condition hits were auto-resumed before the timeout, `logged.cap` is `"timeout"`; whichever of `timeout_ms` and the 120 s logging cap is smaller ends the call.

```json
{ "timeout_ms": 5000 }
```

### Sanitizers

LeakSanitizer stops the world with its own ptrace, which fails while Petard is the tracer: an ASan target would end in a fatal LSan error at exit instead of its normal exit. So `launch` defaults `detect_leaks=0` in `ASAN_OPTIONS` and `LSAN_OPTIONS` (the `env` value, else the inherited one). An unset variable becomes `detect_leaks=0`; a value without `detect_leaks` gets `:detect_leaks=0` appended (`abort_on_error=1` becomes `abort_on_error=1:detect_leaks=0`); an explicit `detect_leaks` is kept. The result lists what Petard set or changed in `env_defaults` (also recorded on the IR process node). An explicit `detect_leaks=1` is kept and returns a `warnings` entry, since LSan will fail at exit. The variables are inherited, so ASan children of a harness are covered too. Add `abort_on_error=1` to `ASAN_OPTIONS` to turn an ASan report into a SIGABRT stop (`kind = "signal"`) with the process still live, instead of an exit.

On some kernels (seen with GCC 12 libasan on WSL2 6.6) PIE ASan binaries can crash or hang at startup, with or without Petard; rebuild with `-no-pie` if that happens.

A signal sent to the target (`kill`, `tgkill`, SIGPIPE from a write) stops `continue` with `kind = "signal"`, also when it lands while a thread is being stepped off a breakpoint; the next `continue` delivers it. Child, timer and window signals (SIGCHLD, SIGWINCH, SIGURG, SIGALRM, SIGPROF, SIGVTALRM, SIGIO, SIGPWR) pass through without a stop, so they cannot be used to wake a running `continue`.

## set_breakpoint / remove_breakpoint / breakpoint_limits

```json
{ "addr": 4198400, "kind": "software" }
```

```json
{ "addr": 4198400, "kind": "hardware" }
```

- `software` (default): plant `int3`.
- `hardware`: use an x86_64 DR0..DR3 slot (max **4**). Fails with a clear limit error when full.
- Instruction boundaries: when a sized function symbol covers `addr` (functions up to 64 KiB), symbol starts and DWARF line-table rows count as instruction starts (so `symbol` and `file:line` addresses are never refused); other addresses are decoded from the nearest such start below them, with planted breakpoints masked. A raw address after data embedded in `.text`, with no symbol or line-table row between them, can still be reported as inside an instruction; check it with `disassemble` and pass `force: true`. A `software` breakpoint inside an instruction is refused, naming the containing instruction and the nearest boundaries, because its `int3` would corrupt that instruction; `force: true` plants it anyway (the result carries a `warning`). A `hardware` breakpoint there is planted with a `warning`, since a DR execute breakpoint inside an instruction never fires. Without a sized symbol (JIT code, stripped binaries) the check is skipped and the result says `boundary_check: "skipped: ..."`.
- A `SIGSEGV`, `SIGBUS` or `SIGILL` stop whose faulting instruction contains a planted software breakpoint (not at its first byte) carries `note` naming that breakpoint id.
- An instruction under a software breakpoint that faults (`SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`) when `continue` or `step` moves off the breakpoint is reported as a `signal` stop at that instruction, with the target alive. The breakpoint stays restored until the next `continue` or `step`, which runs the instruction with the signal delivered and then re-plants `int3`. If the signal ends the process (also from a worker thread), that resume reports `signaled`. A pass-through signal (`SIGCHLD`, ...) taken by the faulting step-off is delivered after the fault. The step-off belongs to the thread that hit the breakpoint: a `step` requested on another thread first moves that thread off the breakpoint, and if it faults, the `step` returns that thread's `signal` stop instead and makes it the current thread.
- `breakpoint_limits` reports soft used vs hardware limit/used/remaining/slots.
- Multi-threaded targets: other threads that hit the same `int3` while the first hit was being reported keep that hit and report it on the next `continue`. Removing a software breakpoint rewinds those threads onto the restored instruction and drops their pending hit, so they resume cleanly instead of one byte into it; the result lists them in `rewound_threads`. `detach` rewinds them the same way, and `step` on a thread holding a hit reports that hit first. Removing a hardware breakpoint or watchpoint drops other threads' pending hits from its debug-register slot (`dropped_held_stops`).
- `condition` is checked for grammar and register names when planted; loads are only performed at hits, so `*(u16)(rdi+16) != 128` is accepted on a function entry even while `rdi` is not a pointer. The check does not tell whether a condition can ever hold: `*(u64)rdi == *(u64)rdi + 1` is accepted and never stops.
- `capture` (with `action: "log"` only): up to 4 expressions in the `evaluate` grammar, checked like `condition` when planted and evaluated on the hitting thread at each logged hit. Each load costs one `process_vm_readv` per hit. `hit_log` shows the values per row as `captures: {"rdi": "0x..", ...}`; a load that fails reads `"unreadable"`.

```json
{ "addr": "set_state", "action": "log", "capture": ["rdi", "*(u64)(rdi+8)", "*(u32)(rsi+16)"] }
```

## hit_summary / hit_log

Both read the hits of `action: "log"` breakpoints and watchpoints for the current launch/attach. Each launch or attach starts a fresh log; the run before stays readable with `previous: true`.

`hit_summary` groups the hits by breakpoint, source line and thread, with watched-value changes (`recent: true` adds the last 10 rows). Its counts cover every hit of the run.

`hit_log` lists the hits one row each, in sequence order across threads:

```json
{ "since_n": 0, "limit": 50, "tid": 4242, "breakpoint_id": 2, "previous": false, "record": false }
```

All arguments are optional. Each row is `{n, t_ns, dt_us_since_prev, tid, at, breakpoint_id}`, plus `captures` when the breakpoint has them, `old_hex`/`new_hex` for watchpoints, and `held: true` for a held stop.

- `n` is the run's sequence number. `t_ns` is `CLOCK_MONOTONIC` when the tracer's `waitpid` returned the stop. `dt_us_since_prev` is the gap to the previous row that matches the same filters, in microseconds; it is `null` for the first.
- `held: true` marks a hit that another thread took before the tracer stopped it, collected while the threads were being stopped after the previous hit and reported on the next `continue`. Its `t_ns` is when it was collected, after the row before it, so `t_ns` still rises; the hit itself happened at or before that time, possibly before the previous row's hit.
- Order is the tracer's observation order, not the hardware order: the tracer polls the threads with naps of up to 5 ms, so two hits racing in one all-stop round may be reported swapped. `t_ns` narrows that but cannot fix it. True ordering needs record/replay.
- Paging: pass the result's `next_n` as `since_n` to get the next page; every row comes back exactly once. `more` says whether matching rows remain past this page. A `since_n` past the run's next row is not clamped: it returns no rows and a `note` naming the run's `launch_number`, since it comes from an earlier run (each launch/attach restarts `n` at 1) or a log cleared with `hit_summary {clear}`; `next_n` is then the run's next row.
- Arguments are checked: `since_n`, `breakpoint_id` and `ring` must be non-negative integers, `tid` a valid thread id, `limit` 1 to 1000.
- The rows live in a ring of 200 rows per launch/attach. `hit_summary {ring: N}` (1 to 100,000) resizes the current run's ring; set it before the `continue` that logs. A row takes at most about 256 bytes (4 captures and watch bytes included), so the largest ring stays near 25 MB. `dropped` counts the rows evicted this run. When `since_n` asks for evicted rows, the result also has `missed` (counted before any filter) and a `note`.
- `record: true` stores the returned rows as a Trace IR node (`trace_node_id`), linked to the active process.

## Address forms (read_memory / write_memory / set_breakpoint / disassemble / type_layout)

`addr` takes an integer, `"0x..."` hex, `symbol`, `symbol+off`, `module!symbol`, `file:line`, or a register expression in the `evaluate` grammar: `"$rip"`, `"$rsp+0x20"`, `"*(u64)$rsp"` (at a function entry, the return address). Registers are frame 0 of the current thread (`select_thread`). Symbols are tried first, so only an explicit `$` or a `*(` load is evaluated as an expression; an address that is neither fails with `unknown symbol or expression`.

`disassemble` without `addr` starts a few instructions before the current pc (decoded from the start of its symbol) and flags the pc row with `"pc": true`.

## runtime_info

Empty arguments. Returns language/runtime hints from the binary path, maps and loaded symbols, plus executable anonymous (JIT-like) regions. Tags the Process node and JIT-like MemoryRegion nodes in the IR.

`hints` holds any of:

- `python`: binary path contains `python`, or `libpython` is mapped.
- `javascript/node`: binary path contains `node`, or `libnode` / `v8` is mapped.
- `go`: symbols `runtime.main` and `runtime.goexit` are both defined. `go_version` is added when `runtime.buildVersion` resolves (at most 32 bytes of its string). Stripped Go binaries are not detected yet.
- `luajit`: symbol `luaJIT_setmode` or `lj_vm_exit_handler` in any module (static `luajit` or `libluajit-5.1.so`), or `libluajit` is mapped. Executable `r-xp` anonymous regions in `jit_regions` then carry `"tag": "luajit_mcode_candidate"`.
- `lua`: symbol `lua_newstate` (static interpreters included), or `liblua` is mapped, and not LuaJIT.
- `jit_or_anon_executable`: an executable anonymous mapping exists.
- `native_or_unknown`: only when nothing above matched.

`evidence` maps each hint to what matched, e.g. `{"go": "symbols runtime.main and runtime.goexit", "lua": "symbol lua_newstate"}`.

`perf_map` is `{path, entries, bytes, truncated}` when the target has a perf map (see [lookup_symbol](#lookup_symbol)), else `null`; each `jit_regions` row carries `perf_map_entries`, the entries starting in it. Without a perf map, executable anonymous regions add a note naming the switches that make each runtime write one.

## evaluate

```json
{ "expr": "$rip" }
```

```json
{ "expr": "*(u64)0x401000" }
```

Supports register atoms (`$rip`, `rax`, ...), integer/hex literals, and `*(u8|u16|u32|u64)ADDR`.

## frame_locals / type_layout

```json
{ "frame": 2, "names": ["L"] }
```

```json
{ "type": "holder", "addr": "g_holder", "depth": 1, "fields": ["a"] }
```

Each `frame_locals` `names` entry and `type_layout` `fields` entry selects by one rule. If some variable or member is named exactly that (case-sensitive), the entry keeps only those exact names, so `L` returns `L` and not `val`, `slot` or `loop`. For `type_layout`, an exact match on the full dotted path (`hdr.a`) or on its last component (`a`) counts. Otherwise the entry keeps every name that contains it, case ignored, so `len` still finds `buf_len` when there is no `len`. The result echoes the entries as `names` / `fields`, each `{ "name", "matched": "exact" | "substring" }`, with `vars_filtered_out` / `members_filtered_out`.

In `type_layout` with `depth` >= 1, an exact match on a parent path (`hdr`) also lists its members (`hdr.a`, `hdr.b`, ...); the last-component rule (`a` matches `hdr.a`) applies to `type_layout` only, and `frame_locals` compares whole names.

For a caller frame (`frame` >= 1) the `frame_locals` `label` and that frame's `backtrace` row describe the call itself: function and line come from the byte before the return address, so a call to a noreturn function at the end of its caller still names the caller, and the offset is the return address's (`calls_bye+0x1b`). The `frame_locals` result carries `call_line: true` when that label has a line; `pc_hex` stays the return address.

## lookup_symbol

```json
{ "query": "0x5a1330" }
```

An address returns `location` with its `symbol`, `offset` and file:line. Addresses in .data/.bss resolve to the data symbol, also past the file-backed page where `.bss` is mapped anonymously (`big_bss+0x80000`). Heap and stack addresses return `location: null`. A name, `symbol+off` or `file:line` returns its runtime address; other text searches symbol names.

C++ (Itanium) names are demangled everywhere: labels, `backtrace`, `disassemble` and `lookup_symbol` show `ns::Widget::poke(int)`, not `_ZN2ns6Widget4pokeEi`. Any address field accepts a C++ function by its full signature (`ns::Widget::poke(int)`), its mangled name, or its name without parameters (`ns::Widget::poke`). When that name is overloaded (`ns::f(int)` and `ns::f(char const*)`), `ns::f` fails and lists the signatures; pass one of them or the mangled name. A signature at two addresses (the deleting `D0` and complete `D1` destructor are both `ns::Widget::~Widget()`) fails the same way and lists the mangled names; constructor and destructor aliases at one address (`C1`/`C2`, `D1`/`D2`) resolve by either mangled name. Compiler clones (`ns::checked(int) [clone .cold]`) resolve by their full or mangled name only, so `ns::checked` still means the function. An offset is split off only when a number follows the last `+`/`-`, so `operator+`, `operator-=` and `operator->` stay names and `operator+(A const&, A const&)+0x8` is offset 8. Search matches demangled and mangled names; search rows and `location` carry `mangled` when the symbol was mangled.

PLT stubs (`.plt`, `.plt.sec`, `.plt.got`) carry `name@plt` symbols, so a call through the PLT reads `target: "0x... <fork@plt>"`, `lookup_symbol fork@plt` resolves the stub, and a pc inside it is labelled `fork@plt+0x4`. A bare `fork` still means the library function, never the stub.

JIT code outside every mapped file is named from the target's perf map, `/tmp/perf-<pid>.map` in the target's mount namespace (lines `START SIZE name`, hex, as written by `PYTHONPERFSUPPORT=1`, `node --perf-basic-prof`, LuaJIT with `LUAJIT_USE_PERFTOOLS` or HotSpot `jcmd <pid> Compiler.perfmap`). The file is written by the target, so its names are marked and never stand in for real symbols: labels in stop locations, `set_breakpoint`, `backtrace` and `lookup_symbol` read `jit_answer+0x1 [perf-map]`, and `location.module` is `"[perf-map]"`. Only the explicit `perf-map!jit_answer` resolves a perf map name (a bare `jit_answer` does not), the most recently added entry wins when a name repeats, and an entry that lies inside a mapped file is refused. Search rows list perf map entries as `perf-map!name`. Breakpoints in perf map code skip the instruction-boundary check (`boundary_check: "skipped: ..."`). The file is re-read when its size or mtime changes: from where the last read stopped when it only grew (appended entries are named at the next stop), from the start when it was replaced or rewritten in place. A later line replaces earlier ones it overlaps. Bounds: at most 64 MiB and 1 M entries are read (`runtime_info` then reports `perf_map.truncated: true`), malformed lines are skipped, names are cut to 256 characters with control characters shown as `?` and Unicode format characters (bidi overrides, zero-width marks) removed, and a symlink or non-regular file is ignored.

## maps / snapshot_ir / snapshot_ir_delta / project

`snapshot_ir` phase is `4`. `snapshot_ir_delta` returns incremental `change_log` entries. `project` freezes the working tree as a proposed Human Review revision (optional `summary`, `rationale`, `confidence`, `confidence_note`, `evidence_node_ids`) and writes `review/ir.json` + `review/DIFF.ir.patch`. Approve and reject are human-only HTTP routes, never MCP tools ([host-surface-api.md](host-surface-api.md)). Commit (`POST /projects/:id/github/commit`) publishes an approved revision through a branch ref and stops. Commit and Create PR (`POST /projects/:id/github/pr`) does that and also opens the pull request. Neither is an MCP tool.

## list_targets / select_target / list_threads

Multi-process session and `/proc` Thread IR nodes.

## apply_constraint / record_test / record_trace / snapshot_sandbox

Agent-authored constraints (`author = "agent"`) and evidence. `record_test` stamps the result with the current revision and tree hash, so Human Review can mark it stale on later revisions. Human constraints are added and retired over HTTP only.

`apply_constraint` also takes an optional `memory` block that guards an address range in a live target:

| Field | Type | Notes |
|---|---|---|
| `target_id` | string, required | `pid:<n>` of the target |
| `addr` | integer or string, required | Start address, decimal or `"0x..."` hex |
| `len` | integer, required | 1 to 67108864 (64 MiB) |
| `rule` | string, required | `no_agent_write`, `value_eq`, `value_in` or `invariant` |
| `expr` | string | Required for every rule except `no_agent_write` |
| `region` | string | Optional label, such as a symbol or struct field |

Memory guards are **advisory**: they are recorded in the IR, listed by `list_memory_guards` and shown to the human, but nothing enforces them yet (`write_memory` does not refuse writes into a `no_agent_write` range, and value rules are not checked at stops).
