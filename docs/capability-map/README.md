# Petard Capability Map

What Petard's debugger and process-state tooling can do, what it is missing, and in what order to build the missing pieces.

This map is a snapshot. Its code references (`file:line`) were read at the commit that added it (#430), before `debug.rs` was split into `crates/control/src/debug/` (#647), so line numbers point into that commit, not into `main`.

**Rule:** real bug investigations decide the order. Competitor research only makes sure no capability is missing from the list. A capability rises when bugs from the [bug corpus](bug-corpus.md) get stuck without it.

## Files

| File | Owns | 
|---|---|
| [01-execution-os.md](01-execution-os.md) | Execution control and OS interfaces: ptrace, seccomp, signals, syscalls, fork/exec, threads, checkpoint, `/proc`, `perf_event_open` as a control surface |
| [02-memory-heap.md](02-memory-heap.md) | Memory and heap state: allocator introspection, watchpoints, memory diff, shadow memory / sanitizers, core dumps, pkeys/MTE, mappings |
| [03-concurrency-perf-replay.md](03-concurrency-perf-replay.md) | Concurrency, performance and record/replay: race and deadlock detection, scheduling control, perf counters, LBR / Intel PT, rr/Undo integration |
| [04-binary-symbols-languages.md](04-binary-symbols-languages.md) | Binaries, symbols and language runtimes: DWARF, stripped / PIE / JIT code, C++/Rust/Go runtimes, decompiler integration, Semantic IR correlation |
| [competitors.md](competitors.md) | Feature matrix of competitors and open-source tools, filled per capability ID |
| [bug-corpus.md](bug-corpus.md) | Real public bugs by class, used to test Petard and to find gaps |

## Capability entry format

Every capability gets an ID `C-<AREA>-<NN>` (`EXE`, `MEM`, `CON`, `BIN`) and this block:

```markdown
### C-EXE-01 Syscall catchpoints

- **What:** one or two sentences, from the user's point of view.
- **Mechanism:** Linux API, ptrace request, kernel version, arch limits (x86_64 first, note aarch64).
- **Petard today:** Has / Partial / Missing - evidence as `path:line` or MCP tool name.
- **Domains:** which of the six (1 systems, 2 security, 3 state-dependent, 4 regulated, 5 perf/concurrency, 6 binary/RE).
- **Who has it:** gdb, lldb, rr, Undo, WinDbg TTD, Lightrun, pwno-mcp, gdb-mcp, ... (detail in competitors.md).
- **Unblocks bugs:** bug-corpus IDs (B-xx), or the bug classes it would help with until corpus entries exist.
- **Agent angle:** how an agent (not a human at a gdb prompt) would use it; what MCP tool shape fits.
- **Sandbox constraints:** caps, seccomp profile changes (`seccomp/ptrace.json`), Docker Desktop / WSL2 kernel, Firecracker.
- **Scores:** U=_ D=_ X=_ C=_ -> **P=_** (see below)
- **Sources:** links.
```

## Scoring

| Field | Meaning | Values |
|---|---|---|
| **U** - unblock | How many corpus bugs it unblocked or would have unblocked | 0 none yet, 1 one bug, 2 two-three, 3 four or more |
| **D** - domains | How many of the six domains it serves | 1 = 1-2 domains, 2 = 3-4, 3 = 5-6 |
| **X** - differentiation | How far it puts Petard ahead of gdb-with-an-agent tools | 0 table stakes everyone has, 1 common, 2 rare, 3 nobody does it for agents |
| **C** - cost | Build effort including tests and sandbox changes | 1 days, 2 one-two weeks, 3 more |

**Priority P = (2U + D + X) / C**, rounded to one decimal.

Until the corpus has been run, U is an estimate: mark it `U=2?`. Replace estimates with real counts as bugs are investigated. Table stakes (X=0) that Petard lacks still rank high when U is high: an agent that cannot do what gdb does gets stuck.

## Workflow

1. Investigate a corpus bug with Petard (agent or human driving).
2. Every time the investigation stalls, falls back to printf or rebuild, or needs an outside tool: add or update a capability entry and link the bug ID under **Unblocks bugs**.
3. Re-score after each batch of investigations and update the ranked table below.
4. Top entries become GitHub issues labelled `capability` plus `domain:*`; link the issue from the entry.

## Defects found during research

These are bugs in what Petard already claims to do, not missing capabilities. Fix them before building new features. Verified 2026-12-05 by code read; probes noted.

| ID | Defect | Evidence | Status |
|---|---|---|---|
| C-EXE-15 | vfork children (`posix_spawn`, `system`, `popen`) get the original bytes written back before detach. A vfork child shares the parent's memory, so the parent's breakpoints are wiped while UI and IR still show them enabled. | `crates/control/src/debug/`; mechanism probed in the sandbox | fixed: lifted at `PTRACE_EVENT_VFORK`, re-planted at `VFORK_DONE`; test `breakpoints_survive_system_and_posix_spawn_vfork_children` |
| C-EXE-18 | `attach` fails with EPERM in the default sandbox: Yama `ptrace_scope=1` and `CapEff=0` (`cap_add: SYS_PTRACE` reaches only the bounding set for a non-root user). No test covers `attach`. | probed by two researchers independently | partly: EPERM now names Yama and points to `launch`, attach to descendants has a test; attaching to terminal processes stays unsupported by decision (2026-12-05): it would also expose `petard-host` and its MCP servers; use `launch` |
| C-EXE-17 | Exec events are ignored: breakpoints, symbols and maps keep describing the old image, and the next `continue` plants `0xCC` at old addresses. `attach` never sets `TRACEEXEC`. | code read, not reproduced | open |
| C-EXE-16 | `seccomp/ptrace.json` denies syscalls ordinary programs use (`timer_create`, `setitimer`, `rt_sigtimedwait`, `getrusage`, `msync`, `shmget`, `sched_setaffinity`, `memfd_create`, `personality`, `pidfd_open`, `signalfd4`, `inotify_init1`, ...) while not filtering `clone` namespace flags. | probed | fixed: ordinary-program syscalls added, `clone` namespace flags filtered, `clone3` ENOSYS, `personality` with `ADDR_NO_RANDOMIZE`; probe and profile test |
| C-MEM-05 | ASan targets die under Petard: LeakSanitizer refuses to run under a tracer unless `ASAN_OPTIONS=detect_leaks=0`. Undocumented. | LSan docs | open |
| C-MEM-11 | `apply_constraint` accepts a `memory` block but the MCP schema does not list it, so agents cannot discover memory guards; guards are advisory only. | `mcp.rs:568-581` vs `mcp.rs:1177`, `ir.rs:17` | open |
| - | `restore_snapshot` (IR only) is an agent MCP tool, while AGENTS.md says snapshot restore is never an MCP tool. History shows it was kept on purpose (PRs #66, #226). | `mcp.rs:599` | docs aligned in PR #429 (IR-only restore stays an MCP tool; workspace restore stays human-only HTTP) |
| - | Review approve / force-approve routes have no token check, and the agent's `terminal` runs in the same container as the same user. | `surface.rs:426-437`; tracked in issue #426 | tracked |

## Corpus batch 1 results (2026-12-05)

Four of eight planned bugs were investigated with Petard (write-ups in [investigations/](investigations/README.md)). B-04, B-16 (and with them B-30, B-28) were not: the agents were stopped by a model safety filter before starting. All four completed investigations found the root cause and proved it by changing live memory.

| Bug | Outcome | Cost |
|---|---|---|
| [B-13 Lua emergency-GC UAF](investigations/B-13-lua.md) | Root cause found, allocation failure forced from the debugger, upstream fix applied live | ~18 calls scripted |
| [B-36 LuaJIT unsigned division](investigations/B-36-luajit.md) | Root cause found and proven three ways; JIT code breakpoints/disassembly/patching work | ~45 calls only to locate the trace |
| [B-27 OpenSSL DRBG after fork](investigations/B-27-openssl.md) | Root cause found, proven in parent and child; child caught only via a manual `jmp .` patch | ~160 calls, 75 min |
| [B-24 grpc-go deadlock](investigations/B-24-grpc-go.md) | Cycle found and proven, only via hand-built goroutine walking on uncompressed DWARF | ~70 manual + ~300 scripted calls, 1.5 h |

### Measured U (stalls per capability across the four bugs)

| Capability | Bugs that stalled on it | Measured U |
|---|---|---|
| Agent-bounded `continue`: timeout, agent-side stop, repro loop (C-CON-12, C-CON-02) | B-27, B-24, B-36 | 2 |
| Signals and fault decoding (C-EXE-05, C-MEM-12) | B-13, B-24 | 2 |
| Typed expression evaluator: globals by name, `&&`, caller conditions (C-BIN-10, C-CON-04) | B-27, B-36, B-13 | 2 |
| Aggregate values / pretty-printers, cross-unit DWARF types (C-BIN-11) | B-36, B-24 | 2 |
| Follow-fork and fork events (C-EXE-07, C-EXE-21) | B-27 | 1 |
| Forced function return / fault injection (C-EXE-02) | B-13 | 1 |
| Freed-chunk attribution, allocation history (C-MEM-03, C-MEM-01, C-MEM-18) | B-13 | 1 |
| JIT symbolization, runtime IR views, unwinding through JIT frames (C-BIN-20, C-BIN-21, C-BIN-19, C-BIN-06) | B-36 | 1 |
| Go runtime: goroutines, compressed DWARF, location expressions (C-BIN-18, C-BIN-02, C-BIN-08) | B-24 | 1 |
| Thread census and per-thread hold (C-CON-01, C-CON-03, C-CON-05) | B-24 | 1 |
| Cross-process memory compare (C-MEM-10 variant) | B-27 | 1 |

**Biggest change to the ranking:** an agent cannot bound or interrupt its own `continue`. It was not in the top of any area file; it stalled three of four investigations and two of them needed `kill -STOP` from the shell. It now ranks first with signals/fault decoding.

**What worked better than expected:** breakpoints, hardware breakpoints, conditions, disassembly and patching inside anonymous JIT memory (B-36); one-call `type_layout` of a 360-byte nested struct (B-27); breakpoints by `file:line` in static libraries; two targets with separate breakpoint tables.

### Defects found in batch 1

| Defect | Bug | Evidence |
|---|---|---|
| `continue` on a parent blocked in `waitpid` on a stopped traced child never returns; MCP `stop` waits behind it (142 s), new connections cannot `initialize`; only shell `kill -STOP` recovers | B-27, B-24 | investigation logs |
| A software breakpoint inside an instruction is accepted silently; the target dies with SIGBUS/SIGSEGV with no hint | B-36 | `set_breakpoint fold_simplify_nummuldiv_negneg+0x8` |
| `type_layout` / `frame_locals` followed only same-unit type refs (`UnitRef`); Go's `DW_FORM_ref_addr` gave `?` types and `void *` | B-24 | fixed (#368, #632, #442): every type walker follows `DW_FORM_ref_addr` through `resolve_ref` in `crates/control/src/symbols.rs`; `type_layout runtime.g` reads `goid` 1 and a Go pointer parameter is `main.Point *`; tests `type_layout_follows_ref_addr_types_across_units`, `go_type_layout_and_frame_locals_follow_cross_unit_types` |
| Compressed DWARF fails with "unexpected end of input"; `lookup_symbol file:line` returns empty with no reason | B-24 | C-BIN-02 |
| `backtrace` and `frame_locals` disagree on a caller frame's line | B-13, B-24 | lvm.c:342 vs 343; main.go:25 vs 26 |
| `type_layout` shows a `volatile unsigned int` member as `?` | B-27 | `RAND_DRBG.reseed_prop_counter` |
| Minor: `disassemble` does not name PLT calls, refuses `$rip`; reverse `lookup_symbol` gives `location: null` for data; `frame_locals names` matches substrings; `runtime_info` does not recognise Go or LuaJIT | B-27, B-36, B-24 | investigation logs |

## Ranked summary

Merged from the four area files on 2026-12-05. Every U is still an estimate (no corpus bug has been run). Overlapping entries are merged; the row lists all IDs.

Ranks below are from the research estimates; batch 1 moves agent-bounded `continue` (C-CON-12, C-CON-02) to the top next to rank 1, and confirms ranks 1, 6 (for Go via goroutines), 16 and 23.

| Rank | IDs | Capability | Petard today | P | Why |
|---|---|---|---|---|---|
| 0 | C-CON-12, C-CON-02 | Agent-bounded `continue`: timeout, agent-side stop that does not wait behind `continue`, run-until-failure loop | Missing | measured U=2 | Stalled 3 of 4 batch-1 investigations |
| 1 | C-EXE-05, C-MEM-12 | Signal control and memory-fault decoding: full siginfo (`si_addr`, `si_code`) classified against maps/heap; suppress, change, inject signals | Partial | 10.0 | Every crash investigation starts here; enables patch-in-memory-then-continue |
| 2 | C-MEM-05, C-MEM-06, C-MEM-19 | Sanitizer integration: stop before ASan dies, structured report, shadow lookup by memory read, one-switch sanitizer/allocator launch profiles | Missing | 10.0 / 8.0 | Turns ASan from "process died" into live evidence |
| 3 | C-EXE-16, C-EXE-23, C-CON-13 | Sandbox profile fix plus determinism: allow ordinary syscalls and `personality` (ASLR off), CPU pinning, filter `clone` namespace flags | Partial (defect) | 9.0 | Targets currently fail for sandbox reasons, not bugs |
| 4 | C-EXE-19, C-BIN-12 | Step over / step out / run to / source-line stepping | Missing | 9.0 / 4.5 | `step_over` is one instruction; agents waste rounds |
| 5 | C-MEM-10 | Memory diff between stops (ranges, then written-page scan) | Partial | 9.0 | Ledger and `regions_delta` already exist; mostly plumbing |
| 6 | C-EXE-20, C-CON-01, C-CON-16 | Per-thread state census: blocking syscall, wchan, lock owner, wait-for graph, off-CPU | Partial | 8.0 | Deadlocks and hangs diagnosed in one call (probed on an ABBA deadlock) |
| 7 | C-CON-07 | Watchpoint race witness with per-thread attribution | Partial | 8.0 | Proves which thread wrote what |
| 8 | C-CON-12 | Repro loop: run until failure, keep the failing process live | Missing | 8.0 | Core of the hard-to-reproduce domain |
| 9 | C-MEM-13, C-MEM-18 | Memory search, pointer scan, telescope; "what is this address" with smaps detail | Partial | 8.0 | Table stakes from pwndbg/gef |
| 10 | C-BIN-01 | C++ demangling | Missing | 7.0 | C++ frames show `_ZN...`; days of work |
| 11 | C-BIN-14, C-BIN-13 | Breakpoints that survive relaunch and resolve when a library loads (`r_debug`, `dlopen`) | Missing | 7.0 / 4.5 | Breakpoints are bare addresses today |
| 12 | C-EXE-06 | Stop at exit (`PTRACE_O_TRACEEXIT`) | Missing | 7.0 | Inspect final heap/global state |
| 13 | C-EXE-12, C-EXE-10, C-EXE-03 | Per-target seccomp: denied-syscall audit as provenance, target confinement, fast selective syscall stops (`SECCOMP_RET_TRACE`) | Missing | 7.0 / 6.0 | Works today without a profile change (`no-new-privs` is set) |
| 14 | C-MEM-11 | Enforced memory guards | Partial | 7.0 | Nobody else does this for agents (X=3) |
| 15 | C-CON-03, C-CON-24, C-CON-05 | Per-thread freeze/thaw, cross-thread hit timeline, forced interleaving scripts | Partial | 7.0 / 4.5 | Prove a race order without an LLM round per step |
| 16 | C-BIN-02, C-BIN-03 | Compressed debug info, dwz, build-id / debuglink / debuginfod lookup | Missing | 6.0 | Go and distro binaries yield no types or lines |
| 17 | C-EXE-08 | FP / SSE / AVX registers | Missing | 6.0 | Crypto, codecs, SIMD |
| 18 | C-EXE-22 | Target stdin / pty control | Missing | 6.0 | stdin is `/dev/null` |
| 19 | C-CON-14, C-CON-18 | Hardware counters and LBR branch history | Missing | 6.0 | One seccomp change (`perf_event_open`); PMU and LBR probed available |
| 20 | C-BIN-20 | JIT symbolization from perf map / jitdump | Missing | 5.0 | About a day of work |
| 21 | C-BIN-26 | Binary identity (build-id, flags) in evidence | Missing | 5.0 | Regulated domain differentiator |
| 22 | C-MEM-03, C-MEM-01 | Allocation history per pointer; glibc heap introspection | Missing | 5.5 / 5.0 | Biggest security-domain gap vs pwndbg/gef |
| 23 | C-BIN-06, C-BIN-07, C-BIN-08, C-BIN-10 | Optimized-code support: full CFI unwinder, inline frames, DWARF location expressions, typed evaluator | Partial | 4.5 | `-O2` code mostly unreadable |
| 24 | C-EXE-02 | Syscall fault injection / return rewriting | Missing | see 01 | Open ground for agents (competitors.md) |
| 25 | C-EXE-04, C-CON-20 | Live checkpoint (fork-based) and rr/record-replay backend | Missing | see 01 / 2.7 | High value, highest cost |

### Cheap fixes (days, no design needed)

- Document `ASAN_OPTIONS=detect_leaks=0` and add the `memory` field to the `apply_constraint` schema (C-MEM-05, C-MEM-11).
- vfork: do not write bytes into a vfork child; keep it attached until `PTRACE_EVENT_VFORK_DONE` (C-EXE-15).
- Add `personality`, timers, `sched_setaffinity` and the other probed syscalls to `seccomp/ptrace.json` (C-EXE-16).
- Itanium demangling via an existing crate (C-BIN-01).
- Enable the `object` crate's `compression` feature (C-BIN-02).

### Not feasible on the current dev host

Intel PT (no PT PMU), PEBS, CPUID faulting; rr needs `perf_event_paranoid <= 1` at the VM level or rr 5.9+ on kernel 6.10+. Petard is x86_64-only (control crate does not build for aarch64).

### Open items

- Bug corpus: summary and first batch of 8 exist; detailed entries are missing (the researcher was stopped by a safety filter).
- Batch 1 ran 4 of 8 bugs. Not run: B-04, B-16 (memory-safety CVEs stopped by the safety filter), B-30, B-28 (in the same stopped agents; candidates for a re-run).
- Fold the measured U values into the area files' score fields.
