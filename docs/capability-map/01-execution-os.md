# 01 - Execution control and OS interfaces

Scope: ptrace, seccomp, signals, syscalls, fork/exec, threads, checkpoint, `/proc`, pidfd, `perf_event_open` / userfaultfd as control surfaces, aarch64 differences. Entry format and scoring: [README](README.md).

Research pass: 2026-12-05. Sources: a code read of this worktree, the running `petard-control` container on this machine (Docker Desktop 29.5.2, WSL2 kernel `6.6.114.1-microsoft-standard-WSL2`, x86_64, 12 vCPUs), man7.org man pages, kernel docs, gdb/rr/strace/CRIU/gVisor docs. The bug corpus is still empty, so every U is an estimate (`?`). External claims cite a source; anything not checked against a primary source is marked *unverified*. "Probed" means a read-only test run inside the live sandbox container (`docker exec ... python3 -` with ctypes), not a code change.

## Ranked summary (this file)

P = (2U + D + X) / C. Rows marked **defect** are bugs in what Petard already claims to do, not new features.

| Rank | ID | Capability | Petard today | U | D | X | C | P |
|---|---|---|---|---|---|---|---|---|
| 1 | C-EXE-05 | Signal control: siginfo, suppress / change / inject, pass table, send signal | Partial | 3? | 3 | 1 | 1 | **10.0** |
| 2 | C-EXE-16 | Sandbox seccomp profile: target syscall compatibility and namespace hardening | Partial (**defect**) | 3? | 3 | 0 | 1 | **9.0** |
| 3 | C-EXE-19 | Step over / step out / run to address | Missing (`step_over` = single-step) | 3? | 3 | 0 | 1 | **9.0** |
| 4 | C-EXE-20 | `/proc` thread-state inspection: blocking syscall, wchan, status, fds, limits | Partial | 2? | 3 | 1 | 1 | **8.0** |
| 5 | C-EXE-06 | Stop at exit (`PTRACE_O_TRACEEXIT`) | Missing | 2? | 2 | 1 | 1 | **7.0** |
| 6 | C-EXE-12 | Denied-syscall audit as revision provenance | Missing | 1? | 3 | 2 | 1 | **7.0** |
| 7 | C-EXE-15 | vfork-safe fork handling (`posix_spawn` / `system` strip parent breakpoints) | Partial (**defect**, reproduced mechanism) | 2? | 3 | 0 | 1 | **7.0** |
| 8 | C-EXE-17 | Follow exec: reset breakpoints, symbols, maps; catch exec | Missing (**defect**) | 2? | 3 | 0 | 1 | **7.0** |
| 9 | C-EXE-23 | ASLR off and reproducible launch environment | Partial (`launch {aslr}`, #496; no rlimits/umask record) | 2? | 3 | 0 | 1 | **7.0** |
| 10 | C-EXE-08 | FP / SSE / AVX registers (`NT_PRFPREG`, `NT_X86_XSTATE`) | Missing | 2? | 2 | 0 | 1 | **6.0** |
| 11 | C-EXE-10 | Target confinement via seccomp at launch | Missing | 1? | 2 | 2 | 1 | **6.0** |
| 12 | C-EXE-22 | Target stdin / pty control | Missing (stdin is `/dev/null`) | 2? | 2 | 0 | 1 | **6.0** |
| 13 | C-EXE-01 | Syscall catchpoints | Missing | 3? | 3 | 1 | 2 | **5.0** |
| 14 | C-EXE-14 | Inferior function calls | Missing | 3? | 3 | 1 | 2 | **5.0** |
| 15 | C-EXE-24 | Resource limits and fault environment at launch | Missing | 1? | 2 | 1 | 1 | **5.0** |
| 16 | C-EXE-02 | Syscall fault injection / return rewriting | Missing | 2? | 3 | 2 | 2 | **4.5** |
| 17 | C-EXE-21 | Process and thread lifecycle catchpoints (fork, clone, thread exit) | Missing | 1? | 2 | 0 | 1 | **4.0** |
| 18 | C-EXE-04 | Live checkpoint / rewind by injected `fork()` | Missing | 3? | 3 | 2 | 3 | **3.7** |
| 19 | C-EXE-18 | Attach to processes Petard did not launch (Yama, capabilities) | Partial (**defect**: EPERM in default sandbox) | 2? | 3 | 0 | 2 | **3.5** |
| 20 | C-EXE-28 | Shared-library load stops and pending breakpoints | Missing | 2? | 3 | 0 | 2 | **3.5** |
| 21 | C-EXE-07 | Follow-fork / multi-process tracing | Partial | 3? | 3 | 1 | 3 | **3.3** |
| 22 | C-EXE-03 | Seccomp-accelerated selective syscall stops (rr technique) | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 23 | C-EXE-25 | Low-latency stop delivery (no polling in the wait loop) | Partial | 1? | 1 | 0 | 1 | **3.0** |
| 24 | C-EXE-26 | Time and nondeterminism control (vDSO, time namespace, getrandom) | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 25 | C-EXE-27 | pidfd process handles and fd capture (`pidfd_getfd`) | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 26 | C-EXE-29 | `perf_event_open` as a control surface (stop after N branches/instructions, sigtrap) | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 27 | C-EXE-09 | `PTRACE_SEIZE` + `INTERRUPT` + `LISTEN` | Missing | 1? | 2 | 1 | 2 | **2.5** |
| 28 | C-EXE-11 | seccomp user notification (`SECCOMP_RET_USER_NOTIF`) | Missing | 1? | 2 | 3 | 3 | **2.3** |
| 29 | C-EXE-32 | CRIU image checkpoint / restore of the live target | Missing | 1? | 2 | 3 | 3 | **2.3** |
| 30 | C-EXE-30 | In-process agent / fast tracepoints / uprobes-eBPF | Missing | 1? | 2 | 2 | 3 | **2.0** |
| 31 | C-EXE-33 | userfaultfd page-fault interception as a control surface | Missing | 1? | 2 | 2 | 3 | **2.0** |
| 32 | C-EXE-34 | aarch64 port | Missing (x86_64-only code) | 1? | 3 | 1 | 3 | **2.0** |
| 33 | C-EXE-35 | gdb remote-protocol (RSP) bridge to the live session | Missing | 0? | 2 | 2 | 2 | **2.0** |
| 34 | C-EXE-31 | Non-stop mode (per-thread resume) | Partial | 1? | 2 | 1 | 3 | **1.7** |
| 35 | C-EXE-13 | Control-process self-confinement and agent-shell separation | Partial | 0? | 2 | 1 | 2 | **1.5** |

Reading the table: the cheap top half is mostly plumbing that makes Petard's existing ptrace loop honest (signals, step-over, exit and exec events, vfork) plus a seccomp profile that currently breaks ordinary targets. The differentiating items (syscall catch/inject, fork checkpoints, seccomp-driven confinement and audit) sit in the middle because they cost more; C-EXE-01 is the foundation for C-EXE-02, -03, -12.

## What Petard has today

Verified by code read on 2026-12-05 (line numbers in this worktree) and by probes in the running container.

**Process start and attach**

- `launch` (`crates/control/src/mcp.rs:298`, `crates/control/src/debug.rs:501`): `Command::spawn` with `pre_exec(ptrace::traceme)` (`debug.rs:535-539`); first stop is the post-`execve` SIGTRAP, before the dynamic loader runs. Options `TRACEEXEC | EXITKILL | TRACESYSGOOD | TRACECLONE | TRACEFORK | TRACEVFORK` (`debug.rs:559-566`). stdin is `/dev/null`, stdout/stderr piped and captured (`debug.rs:528-530`, tool `read_output`). Arguments, env and cwd are passed through; no rlimits, no personality, no seccomp, no namespaces.
- `attach` (`mcp.rs:312`, `debug.rs:603`): `PTRACE_ATTACH` on the leader, then on every thread in `/proc/<pid>/task` (`debug.rs:632-650`). Options set without `TRACEEXEC` (`debug.rs:620-627`, result ignored with `.ok()`). `EXITKILL` is set, so killing or crashing Petard kills an attached process (gdb leaves it running). Untested: no test calls `attach` (`grep "\.attach(" crates/control/src`). **Probed: fails with EPERM for any non-descendant** in the default sandbox (Yama `ptrace_scope=1`, `CapEff=0`; see C-EXE-18).
- `detach` (`debug.rs:680`) restores soft-breakpoint bytes and DR slots (`restore_slot_originals`, `debug.rs:3389`), sends SIGCONT if one of its SIGSTOPs is still queued, detaches every thread. `reset` (`debug.rs:723`) SIGKILLs and reaps. Multiple live targets: `list_targets`, `select_target` (`mcp.rs:610-615`).

**Run control and threads**

- One dedicated OS thread issues every ptrace request (`crates/control/src/tracer.rs:1-36`), because ptrace requests are only valid from the attaching thread.
- All-stop model (`crates/control/src/threads.rs:1-11`): `continue` resumes every task with `PTRACE_CONT` (`debug.rs:2890-2909`), waits by polling each task with `waitpid(__WALL | WNOHANG)` and sleeping 100 µs doubling to 5 ms (`debug.rs:2915-2946`), then stops the others with `tgkill(SIGSTOP)` (`debug.rs:3052-3068`). A second thread's hit is held and reported on the next `continue` (`threads.rs:117-130`).
- New threads via `PTRACE_EVENT_CLONE` are added and get the DR slots on their start-up SIGSTOP (`debug.rs:2978-2985`, `debug.rs:3018-3023`).
- `stop` sends `kill(SIGSTOP)`; the human interrupt goes through `InterruptGate` from any thread (`debug.rs:194-256`).
- `step` = `PTRACE_SINGLESTEP` of the current thread only, the others stay stopped (`debug.rs:894-957`, `debug.rs:3168-3210`). `step_over` is the same single-step (`debug.rs:959-961`; the tool description says "Phase 0 naive"). No step-out, no run-to, no reverse.
- `select_thread`, `list_threads` (`mcp.rs:437`, `mcp.rs:624`): thread list from `/proc/<pid>/task/*/stat` with the one-letter state and the pc (`debug.rs:426-458`, `debug.rs:3549-3571`).

**Breakpoints and registers**

- Software `int3` and x86_64 DR0-DR3 hardware breakpoints and write / read-write watchpoints, conditions and `action: log` (`mcp.rs:394`). DRs through `PTRACE_PEEKUSER`/`POKEUSER` at `offsetof(struct user, u_debugreg)` (`debug.rs:3445-3492`); DR6 decoded and cleared per stop (`debug.rs:3264-3275`). `int3` vs DR trap vs program-sent SIGTRAP told apart by `si_code` (`debug.rs:3451-3456`).
- `get_regs` / `set_regs` (`mcp.rs:378-392`): `PTRACE_GETREGSET`/`SETREGSET` `NT_PRSTATUS` with `GETREGS`/`SETREGS` fallback (`debug.rs:3690-3830`), including `orig_rax`, `fs_base`, `gs_base`. No FP/vector state.
- Memory: `process_vm_readv`/`writev`, then `PTRACE_PEEKDATA`/`POKEDATA` (`debug.rs:3622-3688`), then `/proc/<pid>/mem` per page for the hole-aware reader (`crates/control/src/memory/source.rs:76`). Detail in [02-memory-heap.md](02-memory-heap.md).
- `evaluate` (`mcp.rs:521`, `debug.rs:2523`, `crates/control/src/eval.rs:13-21`): registers, integer literals, `+ - *`, unary minus, parentheses and up to 16 sized loads. No symbols, no function calls.

**Signals** (`threads.rs:132-163`, `debug.rs:3256-3260`)

- Any signal other than SIGTRAP/SIGSTOP stops `continue` with `kind = "signal"` and the signal name only; it is queued in `Task.deliver` and delivered on the next resume. SIGCHLD, SIGWINCH, SIGURG, SIGALRM, SIGPROF, SIGVTALRM, SIGIO, SIGPWR pass through silently (fixed list).
- No siginfo in the stop (no `si_addr`, `si_code`, `si_pid`), no way to suppress or replace the pending signal, no tool to send one. A SIGTRAP the program raises itself is never delivered (`threads.rs:148-150`).

**Fork, vfork, exec, exit**

- `PTRACE_EVENT_FORK`/`VFORK`: the child's `int3` bytes are written back to the originals and the child is detached (`debug.rs:3024-3047`). **Defect, mechanism reproduced:** for a vfork child (glibc `posix_spawn`, which `system()` and `popen()` use since glibc 2.29) the child shares the parent's memory, so this strips the parent's breakpoints until the next `continue` re-plants them (C-EXE-15).
- `PTRACE_EVENT_EXEC` is enabled at launch but ignored (`debug.rs:3018-3029` handles only CLONE/FORK/VFORK): breakpoint table, symbols and maps keep describing the old image (C-EXE-17).
- `PTRACE_SYSCALL` is never issued; the `PtraceSyscall` arm only resumes (`debug.rs:2967-2970`). No syscall stops.
- Exit: reported after the fact as `kind = exited | signaled` with exit code or signal (`debug.rs:3210-3231`); no `PTRACE_O_TRACEEXIT` stop.

**Checkpoint**

- `snapshot_sandbox` / `restore_snapshot` (`mcp.rs:583-608`) save and restore IR + workspace only; the tool text says it "Does not capture a live ptrace image" (also `docs/isolation.md`, "What Phase 3 does not claim").

**Sandbox (container that holds control, host agent, terminal and target)**

- `cap_drop: ALL`, `cap_add: SYS_PTRACE, KILL`, `seccomp=./seccomp/ptrace.json`, `no-new-privileges:true`, read-only rootfs, `/tmp` tmpfs `exec` (`docker-compose.yml:55-74`). The image runs as uid 1000 `petard` (`Dockerfile:93`, `Dockerfile:110`).
- **Probed:** `petard-control` has `CapPrm = CapEff = 0`, `CapBnd = 0x80020` (KILL, SYS_PTRACE only in the bounding set), `NoNewPrivs: 1`, `Seccomp: 2`, `Seccomp_filters: 2`. Docker does not give a non-root container user effective capabilities, so `cap_add: SYS_PTRACE` has no effect on Petard's own process. `kernel.yama.ptrace_scope = 1`, `kernel.perf_event_paranoid = 2`, `vm.unprivileged_userfaultfd = 0`, `kernel.unprivileged_bpf_disabled = 2`, `kernel.randomize_va_space = 2`.
- `seccomp/ptrace.json`: `defaultAction SCMP_ACT_ERRNO`, `defaultErrnoRet 1` (EPERM), one allow list of 170 names with no argument filters, archMap x86_64 (+x86, x32) and aarch64 (`seccomp/ptrace.json:2-13`). The target, the control process, the host agent and the agent's `terminal` shell (`crates/host/src/terminal.rs:666`, `sh -c` in the same container) all run under it.
- Kernel features present in this WSL2 kernel (`/proc/config.gz`): `SECCOMP_FILTER`, `CHECKPOINT_RESTORE`, `USERFAULTFD`, `PERF_EVENTS`, `UPROBES`, `BPF_SYSCALL`, `TIME_NS`, `USER_NS`, `PID_NS`, `MEM_SOFT_DIRTY`, `KCMP`, `RSEQ`, `SECURITY_YAMA`, `SECURITY_LANDLOCK`, `X86_INTEL_MEMORY_PROTECTION_KEYS`; not set: `X86_USER_SHADOW_STACK`. `/proc/sys/kernel/seccomp/actions_avail` lists `kill_process kill_thread trap errno user_notif trace log allow`. A vPMU is exposed here (`/sys/bus/event_source/devices/cpu`, `arch_perfmon` flag); this depends on the host CPU and Hyper-V config (*unverified on other machines*).

**MCP tools that exist** (control, `mcp.rs:294-680`): `launch`, `attach`, `stop`, `detach`, `reset`, `continue`, `step`, `step_over`, `read_memory`, `write_memory`, `get_regs`, `set_regs`, `set_breakpoint`, `hit_summary`, `type_layout`, `select_thread`, `backtrace`, `frame_locals`, `lookup_symbol`, `disassemble`, `read_output`, `remove_breakpoint`, `breakpoint_limits`, `runtime_info`, `evaluate`, `maps`, `snapshot_ir`, `project`, `apply_constraint`, `snapshot_sandbox`, `list_snapshots`, `restore_snapshot`, `list_targets`, `select_target`, `list_threads`, `snapshot_ir_delta`, `record_test`, `record_trace`, `list_memory_guards`. Host-side tools relevant here (`crates/host/src/provider.rs:1805-1880`): `exec_build`, `exec_test`, `run_binary` (no debugger), `terminal` / `terminal_input` (unrestricted shell in the sandbox), `sweep` (differential runs of a shell command).

## Entries

### C-EXE-01 Syscall catchpoints

- **What:** stop when the target (or one thread) enters or leaves a chosen system call, e.g. "stop on the `write` to fd 7 that returns -EPIPE", and show number, decoded arguments, return value and errno, with a backtrace.
- **Mechanism:** restart with `PTRACE_SYSCALL` instead of `PTRACE_CONT`; with `PTRACE_O_TRACESYSGOOD` (already set, `debug.rs:563`) the stop is `SIGTRAP|0x80`. `PTRACE_GET_SYSCALL_INFO` (Linux 5.3) returns `op` (ENTRY/EXIT/SECCOMP), `arch`, `instruction_pointer`, `stack_pointer` and `nr`+`args[6]` or `rval`+`is_error`, so the debugger does not need to track entry/exit parity per thread. x86_64: number in `orig_rax`, args `rdi rsi rdx r10 r8 r9`, return in `rax`. aarch64: number in `x8`, args `x0-x5`, return in `x0` (overwrites arg0). Every syscall of every thread stops when using plain `PTRACE_SYSCALL`, which is slow; C-EXE-03 makes it selective. The vDSO calls (`clock_gettime`, `gettimeofday`, `getcpu`, `time`) never enter the kernel and are invisible to this mechanism (vdso(7)).
- **Petard today:** Missing. `TRACESYSGOOD` is set but `PTRACE_SYSCALL` is never issued and `WaitStatus::PtraceSyscall` is only resumed (`debug.rs:2967-2970`, `debug.rs:3190`). Workaround today: breakpoint on the libc wrapper (`lookup_symbol write`), which misses raw `syscall` instructions, static binaries without symbols, Go, and io_uring.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** gdb `catch syscall [name|number|group:]` (gdb docs, Set Catchpoints); strace (whole-run tracing, `-k` stack traces, `-e trace=`); rr records every syscall; lldb has no syscall catchpoint on Linux (*unverified*); pwno-mcp / gdb-mcp expose it only through raw gdb commands.
- **Unblocks bugs:** error-path bugs (EINTR, short read/write, EAGAIN, ENOSPC handling), fd leaks and double-close, wrong `mmap`/`mprotect` flags, bugs whose only symptom is a syscall pattern (busy `epoll_wait` loops, `futex` storms). Likely useful for the paused unbound #1292 (libevent event loop).
- **Agent angle:** `catch_syscall {names[], tid?, when: entry|exit|both, condition?, action: stop|log}` reusing the breakpoint id, condition and `hit_summary` machinery; stop result carries `{nr, name, args (decoded: fd->path via /proc/<pid>/fd, strings read from memory), ret, errno}`. `action: log` gives an strace-like digest inside the same session, without losing the live process.
- **Sandbox constraints:** none for the mechanism (ptrace only). Cost per syscall stop is two context switches to the tracer; see C-EXE-03 and C-EXE-25. 32-bit (`int 0x80`) syscalls from an x86_64 process report `arch = AUDIT_ARCH_I386` and a different table; the profile's archMap allows x86/x32 sub-arches.
- **Scores:** U=3? D=3 X=1 C=2 -> **P=5.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_GET_SYSCALL_INFO`, Linux 5.3; syscall-stops); [vdso(7)](https://man7.org/linux/man-pages/man7/vdso.7.html); [gdb Set Catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html); [syscall(2)](https://man7.org/linux/man-pages/man2/syscall.2.html) (register conventions).

### C-EXE-02 Syscall fault injection and return rewriting

- **What:** make a specific syscall fail or return something else in the live process ("the 3rd `write` to the socket returns -EAGAIN", "`malloc`'s `mmap` returns -ENOMEM"), to prove an error-path hypothesis without editing source.
- **Mechanism:** at syscall-entry-stop set the syscall number to an invalid value (x86_64: `orig_rax = -1`; aarch64: `NT_ARM_SYSTEM_CALL` regset or `PTRACE_SET_SYSCALL`), so the kernel skips it with `-ENOSYS`; at the exit-stop write the chosen `-errno` or value into `rax` / `x0`. Linux 6.16 adds `PTRACE_SET_SYSCALL_INFO`, which sets `nr`, `args` and `rval` portably (ptrace(2)); this WSL2 kernel (6.6) does not have it. Alternative without ptrace stops: `SECCOMP_RET_ERRNO` from a target-side filter (fixed errno for all matches, no counting) or `SECCOMP_RET_USER_NOTIF` (C-EXE-11). vDSO calls cannot be faulted this way.
- **Petard today:** Missing as a tool. Partial workaround: breakpoint on the libc wrapper's return and `set_regs {rax}`, which needs the agent to find the return site and misses inlined / raw syscalls. `launch.env` could carry an `LD_PRELOAD` shim the agent builds with `exec_build` (user-space only, not recorded as an injection).
- **Domains:** 1, 2, 3, 4, 5.
- **Who has it:** strace `--inject=SET:error=E|retval=V|signal=S|delay_enter=|delay_exit=:when=N+S` (whole-run, from the start); gdb only by hand (`catch syscall` + `set $rax`); libfiu / LD_PRELOAD fault libraries; rr no. No MCP debugger exposes it (*unverified for closed tools*).
- **Unblocks bugs:** error-handling bugs that need a rare kernel failure (ENOMEM, ENOSPC, EINTR mid-transfer, ECONNRESET), partial writes, cleanup-path use-after-free and double free (domain 2 CVEs often sit on error paths).
- **Agent angle:** `inject_syscall {name, when: {nth|every|after}, tid?, result: {errno}|{retval}|{delay_ms}}` riding on C-EXE-01; the injection is recorded as an IR evidence node so the review shows "fix verified under injected EAGAIN on write #3" next to the diff. That is the regulated-domain win: the failure condition is reproducible and in the provenance.
- **Sandbox constraints:** none beyond C-EXE-01.
- **Scores:** U=2? D=3 X=2 C=2 -> **P=4.5**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_SET_SYSCALL` arm/arm64 only, `PTRACE_SET_SYSCALL_INFO` 6.16); [strace(1)](https://man7.org/linux/man-pages/man1/strace.1.html) (`--inject`); [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html).

### C-EXE-03 Seccomp-accelerated selective syscall stops

- **What:** syscall catchpoints that cost nothing for syscalls nobody asked about, so a catch on `connect` does not slow a busy server by stopping on every `read`.
- **Mechanism:** install a cBPF filter in the target that returns `SECCOMP_RET_TRACE` for the watched syscalls and `SECCOMP_RET_ALLOW` for the rest; with `PTRACE_O_TRACESECCOMP` (Linux 3.5) the tracer gets `PTRACE_EVENT_SECCOMP` and `PTRACE_GETEVENTMSG` returns `SECCOMP_RET_DATA`. Since 4.8 the seccomp stop happens before syscall-entry-stop and the filter re-runs after the tracer changes registers. Filters cannot be removed, so the filter must be installed at launch (or by an injected `prctl` call, C-EXE-14) and its decisions changed by a lookup the tracer controls (e.g. return TRACE for a superset and resume immediately when not wanted). rr uses this design: a filter that traps every syscall except those from one "untraced" syscall instruction in an injected page, which cut `cp` recording overhead from 24.5x to 1.5x in the rr paper. `SECCOMP_RET_TRACE` with no tracer attached returns ENOSYS (seccomp(2)), so a detached target with such a filter breaks: detach must be impossible or the filter must use a supervisor-independent fallback.
- **Petard today:** Missing. **Probed:** `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, prog)` works inside the sandbox (NNP is already set container-wide, so no CAP_SYS_ADMIN needed); the `seccomp()` syscall is denied by the profile (EPERM), so flags such as `SECCOMP_FILTER_FLAG_LOG`, `TSYNC`, `NEW_LISTENER` are out of reach until C-EXE-16 adds it.
- **Domains:** 1, 3, 5.
- **Who has it:** rr (record), gVisor systrap (`SECCOMP_RET_TRAP`, default platform since mid-2023), strace `--seccomp-bpf` (strace 5.3+, only for `-f` from launch), Sandlock. gdb no.
- **Unblocks bugs:** perf-sensitive targets where full `PTRACE_SYSCALL` changes timing enough to hide the bug (domain 5), long runs to a rare syscall.
- **Agent angle:** invisible: `catch_syscall` picks the seccomp path when the target was launched by Petard, the plain path for attached targets. Report `mechanism: seccomp|ptrace_syscall` in the result so the evidence states how the stop was obtained.
- **Sandbox constraints:** `prctl` path works today; the filter stacks with the container filter and the strictest action wins (`ERRNO` from the container beats `TRACE`). The target's filter count grows by one, visible in `/proc/<pid>/status`.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_O_TRACESECCOMP`, behavior change in 4.8); [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html); [rr paper, sec. 3.2 "Selectively Trapping System Calls" and Table 1](https://arxiv.org/html/1705.05937); [gVisor platform guide](https://gvisor.dev/docs/architecture_guide/platforms); [strace(1)](https://man7.org/linux/man-pages/man1/strace.1.html) (`--seccomp-bpf`).

### C-EXE-04 Live checkpoint and rewind by injected `fork()`

- **What:** save the stopped process as a frozen copy and later jump back to it ("checkpoint before the parser runs, try three in-memory patches, rewind after each"), so hypothesis testing in memory does not need a relaunch.
- **Mechanism:** gdb's `checkpoint` calls `fork()` inside the inferior (inferior function call, C-EXE-14; implemented in gdb's `gdb/linux-fork.c`. *Unverified in this pass: the docs do not state the mechanism and the source could not be fetched (sourceware bot block)*); the child is a copy-on-write image of memory and registers, kept stopped; `restart N` switches the debugger to that child. Limits from gdb docs: the pid changes, file contents and output already written are not undone, file offsets are restored (shared open file descriptions are not: parent and checkpoint share offsets, *unverified detail*). `fork()` copies only the calling thread, so checkpoints of multi-threaded processes lose the other threads (gdb's checkpoint is effectively single-threaded); locks held by other threads stay held in the copy. Undo's snapshots are also copy-on-write processes with a default maximum of 35 (Undo docs). CRIU is the heavyweight alternative (C-EXE-32).
- **Petard today:** Missing. `snapshot_sandbox` stores IR + workspace only (`mcp.rs:583`, `docs/isolation.md`).
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** gdb `checkpoint`/`restart` (GNU/Linux only), Undo snapshots (inside its recording engine), rr (replay makes it unnecessary). No MCP tool exposes rewind to an agent outside Undo's MCP server (*unverified*, see competitors.md).
- **Unblocks bugs:** state-dependent bugs that take minutes to reach (domain 3), exploit-condition checks that consume the state (heap grooming, domain 2), comparing two candidate fixes from the same state.
- **Agent angle:** `checkpoint {note}` -> id, `rewind {id}`; the IR records which patches were tried from which checkpoint, so Review shows "3 hypotheses, same state, 2 rejected". Refuse or warn for multi-threaded targets (report the thread count that would be lost).
- **Sandbox constraints:** needs C-EXE-14 (inferior call). Each checkpoint is a process: memory cost is pages written afterwards; counts against the container pid limit. `fork` is allowed by the profile. A forked checkpoint inherits the target's seccomp filters (none today).
- **Scores:** U=3? D=3 X=2 C=3 -> **P=3.7**
- **Sources:** [gdb Checkpoint/Restart](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Checkpoint_002fRestart.html); [gdb source linux-fork.c](https://sourceware.org/git/?p=binutils-gdb.git;a=blob;f=gdb/linux-fork.c); [Undo snapshots](https://docs.undo.io/Snapshots.html); [fork(2)](https://man7.org/linux/man-pages/man2/fork.2.html) (only the calling thread is copied).

### C-EXE-05 Signal control: siginfo, suppress / change / inject, pass table, send

- **What:** when the target gets a signal, the agent sees why (`si_code`, `si_addr`, sender pid, timer id) and decides: deliver, drop, or replace it; it can also send a signal to a thread on purpose (SIGUSR1 to dump state, SIGTERM to exercise shutdown) and choose which signals stop.
- **Mechanism:** `PTRACE_GETSIGINFO` at the signal-delivery-stop; suppress by restarting with `sig = 0`; replace with `PTRACE_SETSIGINFO` plus restarting with the new number (si_signo and the restart signal must match). `PTRACE_PEEKSIGINFO` (3.10) reads queued, not yet delivered signals (per-thread or `PTRACE_PEEKSIGINFO_SHARED`); `PTRACE_GETSIGMASK`/`SETSIGMASK` (3.11) read and change the blocked mask; `/proc/<pid>/status` `SigQ/SigPnd/ShdPnd/SigBlk/SigIgn/SigCgt` shows dispositions. Sending: `tgkill` (allowed) or `rt_tgsigqueueinfo` (denied by the profile) to attach a value.
- **Petard today:** Partial. Signals stop `continue` with the name only and are queued for the next resume (`debug.rs:3256-3260`, `threads.rs:148-163`); a fixed pass-through list (`threads.rs:132-145`). Missing: siginfo in the stop, suppress / replace (a crash cannot be "fixed and continued": after `set_regs` past a faulting instruction the SIGSEGV is still delivered and kills the process), configurable stop/pass table, a send-signal tool, and delivery of program-raised SIGTRAP (dropped by `deliverable`, `threads.rs:148-150`, which breaks programs that use SIGTRAP themselves, e.g. some JITs and `raise(SIGTRAP)`-based debug hooks). Fault decoding of `si_addr` against maps/heap is C-MEM-12; this entry is the control half.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** gdb `handle SIG stop|nostop|print|pass|nopass`, `$_siginfo` (writable), `signal SIG`, `queue-signal`; lldb `process handle`; rr records and replays signals. gdb-mcp tools reach it through raw commands.
- **Unblocks bugs:** signal-handler races and async-signal-safety bugs, SIGPIPE/EPIPE handling, crash-then-repair-in-memory proofs (domain 2/3), timer-driven bugs (SIGALRM is currently pass-through and cannot be stopped on).
- **Agent angle:** stop result `signal: {name, code, code_name (SEGV_MAPERR|SEGV_ACCERR|SEGV_PKUERR|SI_TKILL|...), addr?, sender_pid?}`; `continue {signal: "deliver"|"suppress"|"SIGxxx"}`; `signal_policy {sig, stop, pass}`; `send_signal {sig, tid?}`. Each suppression is logged in the IR (a suppressed SIGSEGV is a strong claim a reviewer must see).
- **Sandbox constraints:** none for ptrace; `rt_sigqueueinfo` / `rt_tgsigqueueinfo` would need adding to the profile only for value-carrying injection.
- **Scores:** U=3? D=3 X=1 C=1 -> **P=10.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (GETSIGINFO/SETSIGINFO, PEEKSIGINFO 3.10, GETSIGMASK 3.11, signal-delivery-stop); [sigaction(2)](https://man7.org/linux/man-pages/man2/sigaction.2.html) (`si_code` values); [proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html); [gdb Signals](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Signals.html).

### C-EXE-06 Stop at exit

- **What:** when the process (or a thread) is about to die, stop it with memory, registers and threads still readable, so the agent can inspect the final state of an `exit(3)` path, a `_exit` from a library, or the last thread.
- **Mechanism:** `PTRACE_O_TRACEEXIT` (2.5.60): `PTRACE_EVENT_EXIT` stop early in exit, registers readable, `PTRACE_GETEVENTMSG` gives the exit status; the exit cannot be cancelled. Delivered for each thread. For a fatal signal the stop comes after the signal is decided (the agent also gets the signal-delivery-stop first, C-EXE-05). atexit handlers and destructors have already run by then; for "stop before atexit" a breakpoint on `exit` is needed (libc symbol).
- **Petard today:** Missing. Exit is reported after the process is gone (`debug.rs:3210-3231`); nothing is readable.
- **Domains:** 1, 3, 4.
- **Who has it:** gdb does not expose a direct "catch exit" (*unverified*; it stops at `exit` by breakpoint), rr reaches it by replay; strace shows `+++ exited with N +++`.
- **Unblocks bugs:** "process exits with code 1 and nobody knows where", silent `_exit` in a library, unflushed-buffer bugs, thread exit with locks held.
- **Agent angle:** opt-in `launch {stop_at_exit: true}` (default on for Petard-launched targets is reasonable): `continue` returns `kind = "exiting"` with exit status, backtrace still valid, then a final `continue` reaps. Evidence: final state snapshot in the IR before the process disappears.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=2 X=1 C=1 -> **P=7.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_O_TRACEEXIT`).

### C-EXE-07 Follow-fork and multi-process tracing

- **What:** debug both sides of a `fork()`: keep the child under control with its own breakpoints, or follow the child and let the parent go; see the process tree of a pre-forking server.
- **Mechanism:** `PTRACE_O_TRACEFORK/VFORK/CLONE` auto-attach the child (it starts in a SIGSTOP, or `PTRACE_EVENT_STOP` with SEIZE); `PTRACE_GETEVENTMSG` gives its pid. A forked child has a copy of the parent's `int3` bytes, so each process needs its own breakpoint table; DR registers are not inherited (*kernel `copy_thread` clears `ptrace_bps`, unverified*). The event loop must wait on several processes at once (`waitpid(-1, __WALL)` or per-pid pidfds, C-EXE-27). gdb models this as inferiors with `follow-fork-mode`, `detach-on-fork`, `follow-exec-mode`.
- **Petard today:** Partial. Separately launched processes are a multi-target session (`list_targets`, `select_target`), but forked children are always released (`debug.rs:3024-3047`); there is no way to keep one. vfork handling is defective (C-EXE-15).
- **Domains:** 1, 2, 3, 4, 5.
- **Who has it:** gdb (follow-fork-mode, detach-on-fork off, inferiors), lldb (follow-fork-mode since 14, *unverified*), rr (records the whole tree), strace `-f`.
- **Unblocks bugs:** pre-fork servers (nginx, postgres, apache, unbound with `num-threads` / daemonize), double-fork daemons, bugs in the child after `fork` (atfork handlers, inherited locks).
- **Agent angle:** `launch {follow_fork: "parent"|"child"|"both"}`; children appear as targets in `list_targets` with `parent_pid`; IR Process nodes get a `forked_from` edge. Copy the parent's breakpoints into the child by default (matches gdb's "breakpoints apply to all inferiors" behavior).
- **Sandbox constraints:** pid limit of the container; `EXITKILL` semantics per child.
- **Scores:** U=3? D=3 X=1 C=3 -> **P=3.3**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (TRACEFORK/TRACEVFORK/TRACECLONE notes); [gdb Forks](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Forks.html); [gdb Inferiors](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Inferiors-Connections-and-Programs.html).

### C-EXE-08 FP, SSE and AVX registers

- **What:** read and write `xmm/ymm/zmm`, `st0-7`, `mxcsr`, x87 control/status, and the AVX-512 mask registers, so float, SIMD and crypto bugs are inspectable and `frame_locals` can show float locals held in registers.
- **Mechanism:** `PTRACE_GETREGSET` with `NT_PRFPREG` (FXSAVE layout: x87, `mxcsr`, `xmm0-15`) and `NT_X86_XSTATE` (XSAVE area; `xstate_bv` says which components are live; offsets of AVX/AVX-512/PKRU components come from CPUID leaf 0xD, and the kernel also exposes the layout through `ptrace` user-visible XSAVE "software reserved" bytes *(detail unverified)*). Writes go back through `SETREGSET`. aarch64: `NT_PRFPREG` holds `v0-v31`, `fpsr`, `fpcr`; SVE through `NT_ARM_SVE`.
- **Petard today:** Missing. Only `NT_PRSTATUS` (`debug.rs:3698`, `debug.rs:3794`).
- **Domains:** 1, 2, 5, 6.
- **Who has it:** gdb, lldb (table stakes), rr.
- **Unblocks bugs:** numeric drift, NaN propagation, `mxcsr` rounding / denormal flags changed by a library, vectorized `memcpy`/`strlen` overreads (domain 2), SIMD codec bugs.
- **Agent angle:** `get_regs {set: "fp"|"sse"|"avx"|"all"}` with typed views (as f32x4 / f64x2 / u8x16); `set_regs` accepts `xmm0` etc. `frame_locals` uses it for DWARF locations in `xmm` registers.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=2 X=0 C=1 -> **P=6.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_GETREGSET`); Linux `include/uapi/linux/elf.h` (`NT_PRFPREG`, `NT_X86_XSTATE`, `NT_ARM_SVE`); Intel SDM vol. 1 ch. 13 (XSAVE layout).

### C-EXE-09 `PTRACE_SEIZE`, `PTRACE_INTERRUPT`, `PTRACE_LISTEN`

- **What:** attach and stop without injecting SIGSTOP, keep job control correct (a target stopped by Ctrl-Z / SIGSTOP stays stopped and still sees SIGCONT), and tell a group-stop from a signal.
- **Mechanism:** `PTRACE_SEIZE` (3.4) attaches without stopping and with options in one call; `PTRACE_INTERRUPT` stops a seized tracee with a `PTRACE_EVENT_STOP` that is not a signal; group-stops are reported as `PTRACE_EVENT_STOP`; `PTRACE_LISTEN` leaves a group-stopped tracee stopped but lets the tracer see the later SIGCONT. Auto-attached children start with `PTRACE_EVENT_STOP` instead of SIGSTOP.
- **Petard today:** Missing. `PTRACE_ATTACH` (`debug.rs:609`, `debug.rs:637`), `traceme` at launch, and stops by `kill`/`tgkill(SIGSTOP)` (`debug.rs:756`, `debug.rs:3068`) with bookkeeping to tell our SIGSTOPs from real ones (`sigstop_pending`, `awaiting_initial_stop`, `InterruptGate`, `threads.rs:20-29`). A SIGSTOP sent by the program or a user is treated as an interrupt, and job-control state is not preserved.
- **Domains:** 1, 3, 5.
- **Who has it:** gdb uses SEIZE when available (*unverified, gdb/nat/linux-ptrace.c*), strace uses SEIZE+INTERRUPT by default, rr uses SEIZE.
- **Unblocks bugs:** targets that use SIGSTOP/SIGCONT themselves (shells, job-control, process supervisors), races between Petard's SIGSTOP and a breakpoint (the `stale SIGSTOP` logic exists because of this, `debug.rs:194-205`).
- **Agent angle:** invisible to the agent; removes a class of stray-stop bugs and simplifies `stop`. Prerequisite for clean C-EXE-31 (non-stop).
- **Sandbox constraints:** none.
- **Scores:** U=1? D=2 X=1 C=2 -> **P=2.5**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (SEIZE/INTERRUPT/LISTEN, Linux 3.4; group-stop section); [strace(1)](https://man7.org/linux/man-pages/man1/strace.1.html).

### C-EXE-10 Target confinement via seccomp at launch

- **What:** launch the target with its own policy ("no `connect`, no `execve`, no writes outside /workspace/out"), so an agent can run untrusted or exploit-triggering inputs with a smaller blast radius than the shared container, and Review can state what the target was allowed to do.
- **Mechanism:** in `pre_exec` (after `traceme`, before `execve`) install a cBPF filter with `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)` (needs `no_new_privs`, already set container-wide). Actions: `SECCOMP_RET_ERRNO` (deny), `SECCOMP_RET_TRACE` (deny-and-report via the tracer, C-EXE-12), `SECCOMP_RET_KILL_PROCESS`. Check `arch` first and handle the x32 bit or the filter can be bypassed (seccomp(2)). File-path rules are not expressible in seccomp (pointers are not dereferenced); Landlock (5.13 fs, 6.7 TCP ports, 6.12 IPC scoping) does that unprivileged. Filters survive `execve` and are inherited by children.
- **Petard today:** Missing. Only the container profile applies, identical for target, control, host agent and terminal shell.
- **Domains:** 2, 4, 6.
- **Who has it:** Sandlock, nsjail, minijail, systemd `SystemCallFilter=`, Codex / Anthropic sandbox runtimes (process-level policy); no debugger applies policy per debuggee (*unverified*).
- **Unblocks bugs:** running PoC inputs for domain 2 bugs, malware-ish binaries in domain 6, any target that should not reach the network.
- **Agent angle:** `launch {policy: "default"|"no_network"|"no_exec"|custom}`; the human can pin a stricter policy as a constraint (human-only, HTTP). Policy text and hash go into the revision provenance.
- **Sandbox constraints:** works with the current profile via `prctl`. Landlock needs `landlock_create_ruleset`, `landlock_add_rule`, `landlock_restrict_self` added to the profile; the WSL2 6.6 kernel has Landlock ABI v3 only (no TCP rules, which need 6.7). Probed: `prctl(PR_SET_SECCOMP, filter)` returns 0 inside the container.
- **Scores:** U=1? D=2 X=2 C=1 -> **P=6.0**
- **Sources:** [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html); [kernel seccomp_filter doc](https://docs.kernel.org/userspace-api/seccomp_filter.html); [no_new_privs](https://docs.kernel.org/userspace-api/no_new_privs.html); [landlock(7)](https://man7.org/linux/man-pages/man7/landlock.7.html); [Sandlock on PyPI](https://pypi.org/project/sandlock/0.4.4/) (self-reported kernel requirements).

### C-EXE-11 seccomp user notification

- **What:** a supervisor (Petard) decides, per call, what a target syscall does: let it run, fail it, or emulate it with a chosen result, with no ptrace stop. Uses: human-gated syscalls ("the target wants to `connect` to 10.0.0.5:443 - allow?"), deterministic emulation (fixed `getrandom`, fake file contents via an injected fd), syscall virtualization during exploit verification.
- **Mechanism:** filter returns `SECCOMP_RET_USER_NOTIF` (5.0), installed with `seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER)`, which returns a notify fd. The supervisor loops on `SECCOMP_IOCTL_NOTIF_RECV` (5.0), reads pointer arguments through `/proc/<tid>/mem` with `SECCOMP_IOCTL_NOTIF_ID_VALID` before and after the read, answers with `SECCOMP_IOCTL_NOTIF_SEND` (`val` or `error`), `SECCOMP_USER_NOTIF_FLAG_CONTINUE` (5.5) or `SECCOMP_IOCTL_NOTIF_ADDFD` (5.9, `ADDFD_FLAG_SEND` 5.14). `CONTINUE` is TOCTOU-racy and the man page says it "must not be used to make security policy". `WAIT_KILLABLE_RECV` (5.19) avoids non-fatal-signal interruption. The notify fd is created in the target and must reach the supervisor (fork-before-exec and send over a socketpair, or `pidfd_getfd`).
- **Petard today:** Missing. **Probed:** `seccomp()` returns EPERM in the sandbox (not in `seccomp/ptrace.json`), so neither the listener nor `SECCOMP_GET_ACTION_AVAIL` can be used; the kernel itself supports `user_notif` (`actions_avail`).
- **Domains:** 2, 3, 4.
- **Who has it:** Sandlock (supervisor via user notification + `pidfd_getfd`), LXD/Incus (mount and `mknod` emulation), crun/runc support for notify sockets, gVisor no (systrap). No debugger uses it (*unverified*).
- **Unblocks bugs:** reproducing bugs that depend on external I/O by emulating it, safe exploit verification of network-reaching code.
- **Agent angle:** the human-gate part maps onto Petard's existing human-only HTTP actions: a pending syscall approval is a human action, never an MCP tool. The agent can only set an emulation rule (`emulate_syscall {name, match, result}`), recorded as evidence.
- **Sandbox constraints:** add `seccomp` to the profile (and `ioctl` is already allowed). Docker's default profile allows `seccomp`. Needs a supervisor thread separate from the ptrace tracer thread.
- **Scores:** U=1? D=2 X=3 C=3 -> **P=2.3**
- **Sources:** [seccomp_unotify(2)](https://man7.org/linux/man-pages/man2/seccomp_unotify.2.html); [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html) (`NEW_LISTENER` 5.0, `WAIT_KILLABLE_RECV` 5.19, flags only via `seccomp()`); [Sandlock on PyPI](https://pypi.org/project/sandlock/0.4.4/).

### C-EXE-12 Denied-syscall audit as revision provenance

- **What:** every syscall the sandbox denied to the target is visible to the agent and in Review ("during the test run `memfd_create` was denied 4 times"), so a sandbox artifact is never mistaken for a product bug and a regulated reviewer sees what the target tried.
- **Mechanism:** today denials are silent EPERM returns from the container filter. Options: (a) a target-side filter that mirrors the denied set with `SECCOMP_RET_TRACE` and lets Petard report and then fail the call (ptrace stop, works with `prctl` now); (b) `SECCOMP_RET_LOG` / `SECCOMP_FILTER_FLAG_LOG` (4.14) which logs to the audit subsystem or kernel log (needs `seccomp()`, and reading kernel logs from a non-root container is generally not possible; Docker Desktop's VM log is not visible to the container, *unverified*); (c) `SECCOMP_RET_USER_NOTIF` (C-EXE-11). Option (a) is the practical one.
- **Petard today:** Missing. Nothing records sandbox denials; the agent sees only the target's own error handling.
- **Domains:** 1, 2, 3, 4, 6.
- **Who has it:** auditd + `SCMP_ACT_LOG` in container tooling, `strace -e trace=%all` shows `EPERM`; no debugger links denials to a change (*unverified*).
- **Unblocks bugs:** false bug reports caused by the sandbox (see C-EXE-16: `timer_create`, `rt_sigtimedwait`, `getrusage`, ... all fail today); compliance evidence that a fix was tested under a stated policy.
- **Agent angle:** stop or log event `kind = "sandbox_denied" {syscall, args, errno}`; a per-launch denial summary in `read_output`-like form; IR `Trace` node attached to the revision.
- **Sandbox constraints:** none for option (a).
- **Scores:** U=1? D=3 X=2 C=1 -> **P=7.0**
- **Sources:** [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html) (`SECCOMP_RET_LOG`, `actions_logged`, precedence); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_EVENT_SECCOMP`).

### C-EXE-13 Control-process self-confinement and agent-shell separation

- **What:** the control process (which holds ptrace rights and serves the human-only HTTP gates) runs with less than the debuggee can reach, and the agent's own shell cannot act as the human.
- **Mechanism:** `no_new_privs` (set), a narrower seccomp filter installed by `petard-control` on itself after start-up (e.g. no `execve` once targets are spawned through a helper), Landlock on its own filesystem view, separate uids for control vs agent shell vs target, or separate containers with the control API on a Unix socket.
- **Petard today:** Partial. Container-wide `no-new-privileges` and zero effective capabilities (probed). But control, host agent, `terminal` shell (`crates/host/src/terminal.rs:666`, "There is no command allowlist") and target share one uid, one network namespace and one seccomp profile. Consequences seen in code (not exercised, to avoid mutating review state): the surface routes `POST /api/review/approve` and `/api/review/force-approve` are dispatched without a token check (`crates/control/src/surface.rs:426-437`, `surface.rs:729-730`), so a shell command in the agent's `terminal` could reach them on `127.0.0.1:7410`; `docs/isolation.md` lists the human-session token as deferred to "Memory tab phase M5". The shell can also `kill` the control process (same uid). Also probed: a target can `clone(CLONE_NEWUSER)` (see C-EXE-16).
- **Domains:** 2, 4.
- **Who has it:** nsjail/minijail-style supervisors; Docker's own split of dockerd vs container. Debuggers do not (*n/a*).
- **Unblocks bugs:** none directly; it protects the human-gate heuristic in AGENTS.md ("Approval ... strictly HTTP-only human actions").
- **Agent angle:** none (this limits the agent).
- **Sandbox constraints:** a token on human-mutating routes is the cheap part (outside this file's scope, flag to the owner of `surface.rs`); uid separation needs `setuid`-capable launch (CAP_SETUID in a bounding set) or separate containers.
- **Scores:** U=0? D=2 X=1 C=2 -> **P=1.5** (scored as a capability; the unguarded approve route is a security issue to fix regardless of P)
- **Sources:** [no_new_privs](https://docs.kernel.org/userspace-api/no_new_privs.html); [landlock(7)](https://man7.org/linux/man-pages/man7/landlock.7.html); `docs/isolation.md` ("Published ports").

### C-EXE-14 Inferior function calls

- **What:** call a function inside the stopped target and get its result: `malloc_usable_size(p)`, `strlen(s)`, a project's own `dump_state(ctx)`, `fork()` (C-EXE-04), `dlopen()` (C-EXE-30), `prctl()`.
- **Mechanism:** save all registers (incl. FP, C-EXE-08); build a call frame per the SysV x86_64 ABI: integer args in `rdi rsi rdx rcx r8 r9`, floats in `xmm0-7`, `al` = number of vector args for varargs, `rsp` 16-byte aligned at the call, skip the 128-byte red zone; push a return address that points at an `int3` (gdb uses a dummy frame at the entry point or on the stack); set `rip` to the function; resume only the calling thread (others stay stopped, which can deadlock if the callee takes a lock another stopped thread holds: needs a timeout and abort); restore registers. If the callee faults, report and restore (gdb's `unwind-on-signal`). If the thread was stopped inside a syscall, set `orig_rax = -1` first or the kernel restarts the interrupted syscall on resume. With CET user shadow stacks (6.6+, not enabled in this WSL2 kernel) the return address must also be pushed on the shadow stack (`NT_X86_SHSTK`). aarch64: args `x0-x7`, return address in `x30` (no push), `sp` 16-byte aligned, PAC may need handling.
- **Petard today:** Missing. `evaluate` covers registers, literals, `+ - *`, parentheses and sized loads only (`eval.rs:13-21`); no symbols and no calls. Runtime-helper calls (C-MEM-08 in [02-memory-heap.md](02-memory-heap.md)) depend on this entry.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** gdb `call`/`print f(x)`, lldb `expr` (JIT-compiled), WinDbg `.call`; gdb-mcp / pwno-mcp via gdb.
- **Unblocks bugs:** anything where the project already has a debug printer or invariant checker; allocator queries; injecting `fork` / `dlopen` / `prctl` for other entries.
- **Agent angle:** `call {function, args[], timeout_ms, thread?}` returning `{ret, ret_fp?, faulted?, signal?}`; mark the call as a state mutation in the ledger (a call can change memory), and refuse while a human constraint forbids writes to the regions it may touch (advisory).
- **Sandbox constraints:** none for the mechanism.
- **Scores:** U=3? D=3 X=1 C=2 -> **P=5.0**
- **Sources:** [gdb Calling](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Calling.html); [System V AMD64 ABI](https://gitlab.com/x86-psABIs/x86-64-ABI) (sec. 3.2, red zone); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html); [kernel shadow stack doc](https://docs.kernel.org/arch/x86/shstk.html).

### C-EXE-15 vfork-safe fork handling (defect)

- **What:** breakpoints in the parent keep working across `posix_spawn()`, `system()`, `popen()` and `vfork()`, and the child still runs free of them.
- **Mechanism:** a `CLONE_VM|CLONE_VFORK` child shares the parent's address space until it execs or exits. Writing the original bytes "into the child" writes them into the parent. The correct sequence (gdb's approach, *from gdb source, unverified in detail*): at `PTRACE_EVENT_VFORK` detach the child without touching memory if breakpoints should stay out of it, or remove the breakpoints from the shared space, detach the child, wait for `PTRACE_EVENT_VFORK_DONE` in the parent (`PTRACE_O_TRACEVFORKDONE`, 2.5.60) and re-insert them. The parent is suspended by the kernel until vfork-done, so the window where breakpoints are absent is only the child's pre-exec code. glibc's `posix_spawn` uses `clone(CLONE_VM|CLONE_VFORK)`, and since glibc 2.29 `system()` and `popen()` use `posix_spawn`.
- **Petard today:** Partial (defect). `release_fork_child` writes each breakpoint's original byte into the child and detaches it, for FORK and VFORK alike (`debug.rs:3024-3047`); `PTRACE_O_TRACEVFORKDONE` is not set. **Mechanism reproduced in the sandbox** (a ptrace parent with `TRACEVFORK`, Python `os.posix_spawn("/bin/true")` in the tracee): the event is `PTRACE_EVENT_VFORK` (2), and an 8-byte `process_vm_writev` to the vfork child changed the traced parent's memory (`PARENT__` -> `CHILDWR!`). So after any `system()`/`popen()`/`posix_spawn()` in the target, every software breakpoint is silently gone for the rest of that `continue` (re-planted only by the next `continue`, `debug.rs:2717-2724`), while `breakpoint_limits` and the IR still show them enabled. Not reproduced end-to-end through Petard's MCP (would have disturbed the user's live session).
- **Domains:** 1, 2, 3, 4, 5 (any target that spawns helpers).
- **Who has it:** gdb and lldb handle vfork correctly (table stakes).
- **Unblocks bugs:** any investigation where the bug is reached after the target runs a helper (`system("mkdir ...")`, compiler drivers, test harnesses, CGI, `make`).
- **Agent angle:** none (silent correctness). Add a test: target calls `system("true")` between two breakpoint sites; the second must hit.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=0 C=1 -> **P=7.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_O_TRACEVFORKDONE`; "CLONE_VFORK ... PTRACE_EVENT_VFORK"); [vfork(2)](https://man7.org/linux/man-pages/man2/vfork.2.html); [glibc bug 17490](https://sourceware.org/bugzilla/show_bug.cgi?id=17490) and [libc-alpha: posix_spawn on popen](https://inbox.sourceware.org/libc-alpha/87sh23dmkt.fsf@oldenburg.str.redhat.com/T) (system/popen on posix_spawn in 2.29).

### C-EXE-16 Sandbox seccomp profile: target syscall compatibility and namespace hardening (defect)

- **What:** ordinary Linux programs run normally inside the sandbox, so an agent never debugs an EPERM that the sandbox caused; and the profile does not allow more kernel surface than Docker's own default.
- **Mechanism:** `seccomp/ptrace.json` is an allow list of 170 syscall names with `defaultErrnoRet: 1` (EPERM) and no argument filters. EPERM (not ENOSYS) also defeats libraries that fall back on ENOSYS (glibc `clone3` -> `clone`, `close_range` users).
  - Denied, probed one by one in the live container (all EPERM): `timer_create`, `setitimer`, `timerfd_create`, `rt_sigtimedwait`, `rt_sigsuspend`, `rt_sigpending`, `getrusage`, `times`, `clock_getres`, `getpriority`, `getsid`, `msync`, `mlock`, `shmget`, `sched_setaffinity`, `memfd_create`, `membarrier`, `personality`, `seccomp`, `pidfd_open`, `perf_event_open`, `userfaultfd`, `inotify_init1`, `signalfd4`, `pkey_alloc`, `close_range`, `io_uring_setup`, `kcmp`. By list inspection also: SysV `semget/semop/shmat`, POSIX `mq_*`, `alarm`, `pause`, `get_robust_list`, `futex_waitv`, `epoll_pwait2`, `sync`/`syncfs`, `mincore`, `mbind`, `landlock_*`, `rt_sigqueueinfo`, `rt_tgsigqueueinfo`, `process_madvise`, `unshare`, `setns`, `mount`.
  - Docker's default profile allows most of these (`seccomp`, `memfd_create`, `timer_create`, `membarrier`, `sched_setaffinity`, `rt_sigtimedwait`, `getrusage`, `pidfd_open`), so the custom profile is narrower than Docker's for targets. Examples of real targets hit: PostgreSQL (SysV/POSIX shm, semaphores), anything using POSIX timers or `sigwait` (glibc `sigwait` uses `rt_sigtimedwait`), thread pinning in perf work (domain 5), liburcu / JVM / .NET (`membarrier`), systemd-style services (`memfd_create`, `signalfd`, `inotify`), OpenSSH / Chromium sandboxes (`seccomp`).
  - In the other direction, Docker's default filters `clone` namespace flags and returns ENOSYS for `clone3` without CAP_SYS_ADMIN; Petard's profile allows both unfiltered. **Probed:** a process in the sandbox can `clone(CLONE_NEWUSER)` successfully. With `unshare`, `setns` and `mount` denied the reach is limited, but user namespaces expose extra kernel code paths that Docker deliberately closes.
- **Petard today:** Partial (defect). The profile grew by bug reports (`git log seccomp/ptrace.json`: flock, splice, setsid, make's `POSIX_SPAWN_RESETIDS`), which tracks toolchain needs, not target needs.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** Docker default profile; rr's wiki recommends `seccomp=unconfined` for lack of a custom profile.
- **Unblocks bugs:** every corpus bug whose target uses one of the calls above (expected to be common for databases and servers).
- **Agent angle:** a `sandbox_info` field in `launch` output listing denied-but-commonly-used syscalls; C-EXE-12 reports actual denials. Start from Docker's default profile, add `ptrace`, `process_vm_*`, `perf_event_open` as needed, keep the clone-flag filters.
- **Sandbox constraints:** this is the sandbox constraint. Keep the profile under test: a CI job that runs a syscall smoke binary (the probe list above) inside the image.
- **Scores:** U=3? D=3 X=0 C=1 -> **P=9.0**
- **Sources:** `seccomp/ptrace.json`; [moby default seccomp profile](https://github.com/moby/profiles/blob/main/seccomp/default.json) (clone/clone3/unshare rules, allowed calls); [rr Docker wiki](https://github.com/rr-debugger/rr/wiki/Docker); [seccomp(2)](https://man7.org/linux/man-pages/man2/seccomp.2.html).

### C-EXE-17 Follow exec (defect)

- **What:** when the target calls `execve` (a wrapper script, `env`, a test runner, a daemon re-exec), Petard notices, drops the old image's breakpoints and symbols, reloads maps and symbols for the new image, and can stop there ("catch exec").
- **Mechanism:** `PTRACE_EVENT_EXEC` (with `TRACEEXEC`, already set at launch): after it the old address space is gone, so every breakpoint byte is gone with it. In a multi-threaded process the other threads vanish and the exec'ing thread takes the leader's tid; `PTRACE_GETEVENTMSG` gives the former tid (3.0). gdb's `follow-exec-mode same|new` decides whether the inferior is reused.
- **Petard today:** Missing (defect, by code reading, not reproduced). The event is absorbed and resumed (`debug.rs:2963-2966`, `debug.rs:3018-3029` handles only CLONE/FORK/VFORK). The breakpoint table, resolver and maps keep describing the old image; the next `continue` re-plants `0xCC` at the old addresses through `apply_all_breakpoints` (`debug.rs:2717-2724`). With a PIE + ASLR image those addresses are usually unmapped and the write fails (continue errors until breakpoints are removed); with a non-PIE image at the same base (e.g. a `-no-pie` binary re-exec'ing itself or `memfixture`) the bytes land in the new image's code or data. `attach` does not set `TRACEEXEC` at all (`debug.rs:620-627`), so an attached target that execs falls back to the legacy post-exec SIGTRAP, reported as a plain signal stop.
- **Domains:** 1, 3, 4, 5, 6.
- **Who has it:** gdb (`catch exec`, follow-exec-mode), lldb, strace (`-f` shows execve), rr.
- **Unblocks bugs:** targets started through shell wrappers (`./run.sh`, libtool wrappers in autotools builds), `make check`-style harnesses, daemons that re-exec for privilege drop or upgrade.
- **Agent angle:** `stop_reason.kind = "exec" {new_binary, old_tid?}` when a catch is set, else reload silently and report the reload; breakpoints set by symbol can be re-resolved in the new image (pending breakpoints, C-EXE-28).
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=0 C=1 -> **P=7.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) ("execve(2) under ptrace", `PTRACE_O_TRACEEXEC`); [gdb Forks](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Forks.html) (follow-exec-mode, catch exec).

### C-EXE-18 Attach to processes Petard did not launch (defect)

- **What:** `attach {pid}` works for a server the agent started from its terminal, a process launched by a test harness, or a hung process found with `ps`.
- **Mechanism:** with Yama `ptrace_scope=1` (default on Ubuntu, Docker Desktop's WSL2 kernel) `PTRACE_ATTACH`/`SEIZE` to a non-descendant needs `CAP_SYS_PTRACE` in the tracer's effective set, or the target must call `prctl(PR_SET_PTRACER, tracer_pid | PR_SET_PTRACER_ANY)`. Docker adds `cap_add` capabilities to the bounding set but a non-root container user gets no effective or ambient capabilities, and `no_new_privs` blocks file capabilities (`setcap`) from taking effect on exec. Fix options: start the target through Petard (it becomes a descendant); run `petard-control` as root with only SYS_PTRACE+KILL and drop privileges for targets; a small launcher that the agent's terminal uses (`petard-run cmd`) which calls `PR_SET_PTRACER(control_pid)` before exec; or a host-level `ptrace_scope=0` (global, not recommended). Yama's protection also covers `process_vm_readv`, `/proc/<pid>/mem`, `/proc/<pid>/syscall` of non-descendants.
- **Petard today:** Partial (defect). The tool exists (`mcp.rs:312`, `debug.rs:603`) and works only on Petard's own descendants, which are already traced. **Probed:** `PTRACE_ATTACH` and `PTRACE_SEIZE` from a sibling process in the container both return EPERM; `petard-control` has `CapEff=0`; `ptrace_scope=1`. Processes started by the agent's `terminal` tool are children of `petard-host`, not of `petard-control`, so they cannot be attached. No test covers `attach`.
- **Domains:** 1, 3, 4, 5, 6.
- **Who has it:** gdb/lldb attach (subject to the same Yama rules; gdb prints the `ptrace_scope` hint), rr cannot attach (records from launch), Undo LiveRecorder attach.
- **Unblocks bugs:** hung-process and deadlock investigations (domain 3/5) where the state exists only in the already-running process.
- **Agent angle:** `attach` error should name the cause (`yama ptrace_scope=1, no CAP_SYS_PTRACE`) and the remedy (`launch` instead, or `petard-run`).
- **Sandbox constraints:** decision between running control as root with minimal caps vs. a cooperative launcher. Docker Desktop's WSL2 VM `ptrace_scope` is shared by all containers.
- **Scores:** U=2? D=3 X=0 C=2 -> **P=3.5**
- **Sources:** [Yama LSM](https://docs.kernel.org/admin-guide/LSM/Yama.html) (scope values, `PR_SET_PTRACER`); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) ("Ptrace access mode checking"); [no_new_privs](https://docs.kernel.org/userspace-api/no_new_privs.html); [capabilities(7)](https://man7.org/linux/man-pages/man7/capabilities.7.html) (ambient set, file caps on exec).

### C-EXE-19 Step over, step out, run to address

- **What:** `next` over a call, `finish` out of the current function (with the return value), `until`/run-to an address or line, and source-line stepping, without the agent issuing hundreds of `step` calls.
- **Mechanism:** step-over: if the instruction at `rip` is a `call`, plant a temporary breakpoint at the next instruction (or use the return address after one single-step), continue, and check the stop is in the same frame (compare `rsp`/CFA, recursion). Step-out: read the return address from the unwinder Petard already has (`backtrace`, `.eh_frame`), temporary breakpoint there, continue until the CFA is above the current one; return value in `rax`/`xmm0`. Line stepping uses the DWARF line table (Petard resolves `file:line` already). Other threads keep running during a step-over continue (gdb's `scheduler-locking` decides); a temporary breakpoint must not be reported to other threads that hit it.
- **Petard today:** Missing. `step_over` is a single-step (`debug.rs:959-961`); `step` steps one instruction of the current thread with the others stopped (`debug.rs:894-957`). Petard has the pieces: disassembler (`disassemble`), unwinder (`backtrace`), line table (`lookup_symbol file:line`), breakpoint plumbing.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** every debugger (table stakes); gdb-mcp/pwno-mcp expose `next`/`finish`.
- **Unblocks bugs:** all of them indirectly: the agent's step budget and context are wasted today (each `step` is a tool round-trip).
- **Agent angle:** `step {mode: "insn"|"over"|"out"|"line", count?}` and `run_to {addr}`; result includes the return value for `out`. Keep `step_over` as an alias.
- **Sandbox constraints:** none.
- **Scores:** U=3? D=3 X=0 C=1 -> **P=9.0**
- **Sources:** [gdb Continuing and Stepping](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Continuing-and-Stepping.html); [gdb Thread Stops / scheduler-locking](https://sourceware.org/gdb/current/onlinedocs/gdb.html/All_002dStop-Mode.html).

### C-EXE-20 `/proc` thread-state inspection

- **What:** for each thread, where it is blocked in the kernel and on what: the syscall and its arguments (`futex` address, fd), the kernel wait channel, scheduler and CPU state, signal masks, open fds with positions and flags, rlimits, cgroup and namespaces. This answers "why is it hung" without stopping it first.
- **Mechanism:** `/proc/<pid>/task/<tid>/syscall` (number, six args, sp, pc; needs ptrace-attach access), `wchan`, `stat` (state, `processor`, utime/stime, `nonvoluntary_ctxt_switches` in `status`), `status` (`SigBlk/SigPnd/SigCgt`, `Cpus_allowed`), `sched`, `fd/` + `fdinfo/` (pos, flags, eventfd counts, epoll target lists, inotify watches), `limits`, `cgroup`, `ns/`, `environ`, `cmdline`, `personality`. `/proc/<pid>/stack` (kernel stack) needs CAP_SYS_ADMIN. The `futex` address from `syscall` plus the lock-owner field gives a wait-for graph (C-CON area).
- **Petard today:** Partial: `maps` and the one-letter thread state (`debug.rs:3549-3571`), `/proc/<pid>/exe` at attach (`debug.rs:650`). **Probed** (from the parent of a `sleep`): `syscall` returns `230 0x0 0x0 0x7ffd...` (`clock_nanosleep`), `wchan` returns `hrtimer_nanosleep`, `sched` and `personality` readable, `stack` is EACCES, and the same files of a non-descendant are EPERM.
- **Domains:** 1, 3, 4, 5, 6 (and 2 for fd state).
- **Who has it:** gdb `info proc all` (partial), `strace -p` shows the current syscall, `pstack`/`eu-stack`, `ps -o wchan`, sysdig; no MCP debugger presents it per thread (*unverified*).
- **Unblocks bugs:** deadlocks and hangs (domain 3/5), fd leaks, event-loop stalls (the unbound #1292 libevent ring is a candidate), wrong CPU affinity, unexpected rlimits.
- **Agent angle:** extend `list_threads` with `{blocked_syscall: {name, args}, wchan, cpu, ctxt_switches, sig_blocked}` and add `proc_info {sections: ["fds","limits","status",...]}`; record as a Trace evidence node.
- **Sandbox constraints:** fine for Petard's descendants; non-descendants hit C-EXE-18.
- **Scores:** U=2? D=3 X=1 C=1 -> **P=8.0**
- **Sources:** [proc_pid_syscall(5)](https://man7.org/linux/man-pages/man5/proc_pid_syscall.5.html); [proc_pid_wchan(5)](https://man7.org/linux/man-pages/man5/proc_pid_wchan.5.html); [proc_pid_fdinfo(5)](https://man7.org/linux/man-pages/man5/proc_pid_fdinfo.5.html); [proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html); [proc_pid_stack(5)](https://man7.org/linux/man-pages/man5/proc_pid_stack.5.html).

### C-EXE-21 Process and thread lifecycle catchpoints

- **What:** stop when a thread is created or exits, when the process forks or execs, so the agent can catch the thread that is about to run the racy code, or see which thread exited holding a lock.
- **Mechanism:** the events already arrive (`PTRACE_EVENT_CLONE/FORK/VFORK/EXEC`, thread `Exited` statuses); turning them into reportable stops is bookkeeping. Thread exit before death needs `PTRACE_O_TRACEEXIT` (C-EXE-06). The new thread's start routine is in the parent's registers at the clone event (`rsi`/stack for `clone`, `clone_args` for `clone3`) or is reached by stopping the new thread at its first instruction.
- **Petard today:** Missing. All lifecycle events are absorbed (`debug.rs:2952-3014`); `step` reports `thread_exited` only if the stepped thread ends (`debug.rs:937-946`).
- **Domains:** 1, 3, 5.
- **Who has it:** gdb `catch fork|vfork|exec`, thread-created messages; lldb thread events; rr.
- **Unblocks bugs:** thread start races, thread-pool lifecycle bugs, leaks of threads.
- **Agent angle:** `catch {event: "thread_start"|"thread_exit"|"fork"|"exec", action: stop|log}`; `hit_summary` counts thread churn.
- **Sandbox constraints:** none.
- **Scores:** U=1? D=2 X=0 C=1 -> **P=4.0**
- **Sources:** [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html); [gdb Set Catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html).

### C-EXE-22 Target stdin and pty control

- **What:** feed the target's stdin (a file, a string, an interactive line at a time) or run it on a pseudo-terminal, so input-driven bugs (parsers reading stdin, REPLs, `isatty`-dependent behavior) reproduce under the debugger.
- **Mechanism:** spawn with stdin from a pipe or file, or allocate a pty pair (`posix_openpt`, `grantpt`, `unlockpt`, `TIOCSCTTY` after `setsid` in `pre_exec`); keep the master in the control process; signals like SIGINT/SIGTSTP from the terminal then follow job-control rules (relates to C-EXE-09).
- **Petard today:** Missing. `launch` sets `Stdio::null()` (`debug.rs:528`). Output capture exists (`read_output`). The host `terminal` tool has its own pty and `terminal_input` (`crates/host/src/terminal.rs`), but it runs without the debugger.
- **Domains:** 1, 3, 6.
- **Who has it:** gdb `run < file`, `tty`, `set inferior-tty`; lldb `process launch -i`; rr records stdin.
- **Unblocks bugs:** any CLI tool bug whose trigger is stdin content (common in fuzz-found parser bugs, domain 2).
- **Agent angle:** `launch {stdin: {file}|{text}|"pipe"|"pty"}` plus `write_stdin {data}`; stdin bytes hashed into the evidence so the reproduction is exact.
- **Sandbox constraints:** `ioctl` and `setsid` are allowed; `/dev/pts` is present in Docker containers.
- **Scores:** U=2? D=2 X=0 C=1 -> **P=6.0**
- **Sources:** [gdb Input/Output](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Input_002fOutput.html); [pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html).

### C-EXE-23 ASLR off and a reproducible launch environment

- **What:** the same launch gives the same addresses every time (gdb's default), and the environment that matters (env vars, cwd, auxv, rlimits, umask) is recorded, so an address from a previous run, a crash report or a review revision still means something.
- **Mechanism:** `personality(ADDR_NO_RANDOMIZE)` in the child before `execve` (gdb `set disable-randomization on`, the default). Docker's default profile allows `personality` only with arguments 0, 8, 0x20000, 0x20008, 0xffffffff, so ADDR_NO_RANDOMIZE (0x0040000) fails there too (gdb then warns that it could not disable randomization). Other sources of drift: stack position depends on env size and argv (gdb's own `LINES`/`COLUMNS` handling is a known source of gdb-vs-shell stack differences, *unverified*), `AT_RANDOM` (stack canary, glibc pointer guard), vDSO base. A per-process alternative that needs no syscall: none; system-wide `randomize_va_space` affects the whole VM.
- **Petard today:** Partial (#496). `launch` sets `ADDR_NO_RANDOMIZE` by default (`aslr: true` keeps randomization) and reports `aslr_disabled`, `personality`, `auxv_random` and `env_digest`; `attach` reports `aslr_disabled`. The sandbox profile allows `personality(0x40000)` and the query since #430; a refused call (an inherited persona other than 0) is reported as `aslr_error`, not a failed launch. Not recorded yet: rlimits, umask. `randomize_va_space = 2`.
- **Domains:** 1, 2, 3, 4, 6.
- **Who has it:** gdb (default on), lldb (`disable-aslr` default true), rr (records addresses, randomization irrelevant on replay), Undo.
- **Unblocks bugs:** heap layout-dependent bugs (domain 2), bugs that reproduce only with certain addresses (hash ordering by pointer), comparing runs.
- **Agent angle:** `launch {aslr: false}` default false (deterministic) with `aslr_disabled: true|false` echoed and stored on the Process IR node; `launch` result includes `env_digest`, `auxv` (`/proc/<pid>/auxv`).
- **Sandbox constraints:** `seccomp/ptrace.json` allows `personality` for Docker's values plus `ADDR_NO_RANDOMIZE` (0x40000) and the query `0xffffffff`; any other persona combination is EPERM.
- **Scores:** U=2? D=3 X=0 C=1 -> **P=7.0**
- **Sources:** [personality(2)](https://man7.org/linux/man-pages/man2/personality.2.html); [gdb Starting](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Starting.html) (`disable-randomization`); [moby default seccomp profile](https://github.com/moby/profiles/blob/main/seccomp/default.json) (personality argument values); [getauxval(3)](https://man7.org/linux/man-pages/man3/getauxval.3.html) (`AT_RANDOM`).

### C-EXE-24 Resource limits and fault environment at launch

- **What:** launch with chosen rlimits (`RLIMIT_AS` to force ENOMEM, `RLIMIT_NOFILE` to force EMFILE, `RLIMIT_STACK`, `RLIMIT_CORE`, `RLIMIT_CPU`), umask and environment, to reproduce resource-exhaustion bugs deterministically.
- **Mechanism:** `setrlimit`/`prlimit64` in `pre_exec` (or `prlimit64` on the stopped target later; Linux 2.6.36); `RLIMIT_AS` makes `mmap`/`brk` fail, `RLIMIT_NOFILE` makes `open`/`socket`/`accept` fail with EMFILE. Coarser than syscall injection (C-EXE-02) but needs no stops.
- **Petard today:** Missing from `launch` (`mcp.rs:298-309`). `prlimit64` is in the profile.
- **Domains:** 2, 3, 4.
- **Who has it:** shell `ulimit` before gdb `run`, systemd-run, strace no.
- **Unblocks bugs:** ENOMEM / EMFILE handling bugs, stack overflow in recursion, fd-exhaustion in servers.
- **Agent angle:** `launch {rlimits: {nofile: 64, as: "256M"}}`; also `set_rlimit` on a live target. Recorded in the Process IR node.
- **Sandbox constraints:** none (raising above the container's hard limits fails).
- **Scores:** U=1? D=2 X=1 C=1 -> **P=5.0**
- **Sources:** [getrlimit(2) / prlimit](https://man7.org/linux/man-pages/man2/getrlimit.2.html).

### C-EXE-25 Low-latency stop delivery

- **What:** logging and conditional breakpoints run fast enough to leave on in hot code; `continue` notices a stop immediately.
- **Mechanism:** the tracer thread is the only waiter for its tracees, so it can block in `waitpid(-1, __WALL)` (or `waitid(P_ALL)`), or wait on pidfds with `poll` (`waitid(P_PIDFD)`, 5.4), instead of polling. The interrupt path already uses `kill` from another thread, which wakes the blocking wait. Each log-breakpoint hit costs a stop, a register read, a step-off and a re-arm; an in-process tracepoint (C-EXE-30) is the next order of magnitude.
- **Petard today:** Partial. `wait_any_task` polls every running task with `WNOHANG` and sleeps 100 µs doubling to 5 ms between rounds (`debug.rs:2915-2946`); `stop_other_tasks` the same (`debug.rs:3144`). Every auto-resumed log/condition hit therefore pays at least one sleep, and a stop that happens during a 5 ms nap waits for it. The cap is 100,000 hits or 120 s per `continue` (docs/tools.md). Not measured here.
- **Domains:** 3, 5.
- **Who has it:** gdb (blocking `waitpid` + SIGCHLD handler with an event pipe), rr, strace (blocking wait).
- **Unblocks bugs:** rare-event hunts that need millions of logged hits, timing-sensitive races perturbed by slow stops.
- **Agent angle:** invisible; report `hits_per_second` in `continue`'s `logged` block so the agent knows the cost.
- **Sandbox constraints:** none (`wait4`, `waitid` allowed; `pidfd_open` is not, see C-EXE-27).
- **Scores:** U=1? D=1 X=0 C=1 -> **P=3.0**
- **Sources:** [wait(2)](https://man7.org/linux/man-pages/man2/wait.2.html) (`__WALL`, `P_PIDFD` 5.4); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html).

### C-EXE-26 Time and nondeterminism control

- **What:** pin or shift what the target sees as time and randomness (frozen clock, clock jump forward by a day, fixed `getrandom` output), so time-dependent and random-seeded bugs reproduce on demand.
- **Mechanism:** most time reads do not enter the kernel: `clock_gettime`, `gettimeofday`, `time` go through the vDSO, so syscall catch/inject (C-EXE-01/02) does not see them; `getrandom` also has a vDSO path since Linux 6.11 (*from the 6.11 release notes, unverified here*). Options: (a) breakpoint the vDSO entry points (they are in the `[vdso]` mapping with ELF symbols) and set the result; (b) at launch hide the vDSO with `LD_PRELOAD` shims or by clearing `AT_SYSINFO_EHDR` (rr patches the vDSO to force syscalls, *unverified detail*); (c) time namespaces (5.6) offset `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME` per process but not `CLOCK_REALTIME`, and need `unshare(CLONE_NEWTIME)` (CAP_SYS_ADMIN in a user namespace); (d) libfaketime-style `LD_PRELOAD` for realtime. `getrandom` syscall results can be injected with C-EXE-02; `AT_RANDOM` and `/dev/urandom` reads need separate handling.
- **Petard today:** Missing. `launch.env` could carry an `LD_PRELOAD` the agent builds, unrecorded.
- **Domains:** 3, 4, 5.
- **Who has it:** rr (records all nondeterminism), Undo, libfaketime, `faketime`; gdb no.
- **Unblocks bugs:** timeouts and retry logic, certificate / token expiry, date rollover, time-based cache eviction, randomized hash seeds.
- **Agent angle:** `launch {time: {freeze_at|offset}}`, `set_time {offset}` on a live target; recorded in evidence as an explicit environmental override.
- **Sandbox constraints:** `unshare` is denied (time namespaces unavailable without a profile change); vDSO breakpoints and `LD_PRELOAD` need nothing.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [vdso(7)](https://man7.org/linux/man-pages/man7/vdso.7.html); [time_namespaces(7)](https://man7.org/linux/man-pages/man7/time_namespaces.7.html); [getauxval(3)](https://man7.org/linux/man-pages/man3/getauxval.3.html); [libfaketime](https://github.com/wolfcw/libfaketime); [rr paper](https://arxiv.org/html/1705.05937).

### C-EXE-27 pidfd process handles and fd capture

- **What:** race-free handles to target processes (no pid reuse confusion across relaunches), and the ability to take a duplicate of a target's fd to inspect it from the control side: read a pipe's pending bytes, `getsockopt`/`ss`-style state of a socket, `epoll` interest list, an `eventfd` counter, the file behind a deleted fd.
- **Mechanism:** `pidfd_open` (5.3), `pidfd_send_signal` (5.1), `waitid(P_PIDFD)` (5.4), `pidfd_getfd` (5.6; needs `PTRACE_MODE_ATTACH_REALCREDS` over the target, which a tracer has). The duplicated fd shares the open file description (offset, flags) with the target: reading from it moves the target's offset, so inspection must use `pread`/`MSG_PEEK`/`ioctl(FIONREAD)` and `fdinfo` instead of `read`. `/proc/<pid>/fdinfo/<fd>` covers much of the read-only need without stealing.
- **Petard today:** Missing. Pids are plain integers (`TargetSlot.pid`); `/proc/<pid>/fd` is not read. **Probed:** `pidfd_open` EPERM; `pidfd_getfd` and `pidfd_send_signal` are not in the profile either.
- **Domains:** 1, 3, 6.
- **Who has it:** Sandlock (uses `pidfd_getfd` in its supervisor), systemd, CRIU (pidfd for restore); debuggers do not steal fds (*unverified*).
- **Unblocks bugs:** stuck sockets, half-closed pipes, lost wakeups on `eventfd`/`epoll` (event-loop bugs like unbound #1292), fd leaks.
- **Agent angle:** `fd_info {fd}` returning type, path, flags, pos and type-specific state (socket peer/queue sizes, epoll targets, eventfd count) without side effects; never expose raw `read` on a stolen fd.
- **Sandbox constraints:** add `pidfd_open`, `pidfd_getfd`, `pidfd_send_signal` to the profile (Docker's default gates `pidfd_getfd` on CAP_SYS_PTRACE).
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [pidfd_open(2)](https://man7.org/linux/man-pages/man2/pidfd_open.2.html); [pidfd_getfd(2)](https://man7.org/linux/man-pages/man2/pidfd_getfd.2.html); [pidfd_send_signal(2)](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html); [proc_pid_fdinfo(5)](https://man7.org/linux/man-pages/man5/proc_pid_fdinfo.5.html).

### C-EXE-28 Shared-library load stops and pending breakpoints

- **What:** set `libfoo.so!parse` before `libfoo.so` is loaded (at launch, or before a `dlopen`), and stop when a library loads or unloads.
- **Mechanism:** the dynamic linker calls `_dl_debug_state()` (glibc; `r_brk` in `struct r_debug` from `DT_DEBUG` / `_r_debug`) after every link-map change; a breakpoint there, then walking `r_debug.r_map`, gives the loaded objects. glibc 2.35 added `_r_debug_extended` with per-namespace lists (`dlmopen`) (*unverified version*). The SystemTap probes in `ld.so` (`init_start`, `map_complete`, `reloc_complete`) are gdb's preferred hook. `LD_AUDIT` is an in-process alternative. Pending breakpoints re-resolve on each load event, and after exec (C-EXE-17).
- **Petard today:** Missing. Launch stops at the post-exec SIGTRAP, before `ld.so` maps any library; a `module!symbol` address can only be resolved once the module is in `/proc/<pid>/maps` (`crates/control/src/symbols.rs:8`). No load events.
- **Domains:** 1, 2, 3, 6 (plugins, `dlopen`-based JITs, LD_PRELOAD shims).
- **Who has it:** gdb (pending breakpoints, `catch load|unload`, `stop-on-solib-events`), lldb, rr.
- **Unblocks bugs:** bugs in constructors of shared libraries (run before `main`), plugin-loading bugs, symbol interposition issues.
- **Agent angle:** `set_breakpoint` on an unloaded module returns `pending: true` instead of an error; `catch {event: "load", module?}`. Overlap: symbol handling belongs to [04-binary-symbols-languages.md](04-binary-symbols-languages.md); the stop mechanism lives here.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=0 C=2 -> **P=3.5**
- **Sources:** [rtld-audit(7)](https://man7.org/linux/man-pages/man7/rtld-audit.7.html); [gdb Files / shared libraries](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Files.html) (`stop-on-solib-events`); [gdb Set Breaks](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Breaks.html) (pending breakpoints); glibc `elf/link.h` (`struct r_debug`).

### C-EXE-29 `perf_event_open` as a control surface

- **What:** stop the target after exactly N user-mode branches or roughly N instructions ("run 1,000,000 instructions and stop"), stop when a hot spot is entered, or get a signal from a hardware event, without single-stepping.
- **Mechanism:** open a counter on the target thread (`perf_event_open` with `pid = tid`, needs ptrace-read access over the target; `exclude_kernel=1` is allowed at `perf_event_paranoid = 2`) with `sample_period = N`; on overflow the kernel can send a signal to an owner (`fcntl(F_SETOWN_EX)` + `O_ASYNC`) or, since 5.13, a synchronous SIGTRAP to the counting thread (`attr.sigtrap`, needs `remove_on_exec`). Counters overshoot (skid), so rr programs the interrupt early and single-steps the rest using retired conditional branches, the counter it found deterministic on Intel. `PERF_TYPE_BREAKPOINT` (2.6.33) gives hardware breakpoints too, but competes for the same 4 DR slots. Sampling profiles (to find where to stop) belong to [03-concurrency-perf-replay.md](03-concurrency-perf-replay.md).
- **Petard today:** Missing. **Probed:** `perf_event_open` EPERM from the profile; `perf_event_paranoid = 2`; this WSL2 VM exposes a PMU (`/sys/bus/event_source/devices/cpu`, `arch_perfmon`), which depends on the host (Hyper-V vPMU, *unverified on other machines and on AMD hosts*).
- **Domains:** 3, 5, 6.
- **Who has it:** rr (RCB counter), Undo (*mechanism unverified*), gdb no (`record btrace` uses Intel PT/BTS, a different feature), perf.
- **Unblocks bugs:** "stop just before the Nth iteration" in long loops, divergence hunts between two runs (same instruction count, different state), reaching a state without a breakpoint address.
- **Agent angle:** `run_for {branches|instructions: N}` returning the stop with the counted value; pairs with C-EXE-04 checkpoints for bisection over execution.
- **Sandbox constraints:** add `perf_event_open` to the profile (Docker's default gates it on CAP_PERFMON / CAP_SYS_ADMIN); counting the traced child at paranoid 2 needs no capability (*unverified on this kernel*). PMU availability under Docker Desktop and in Firecracker guests varies.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [perf_event_open(2)](https://man7.org/linux/man-pages/man2/perf_event_open.2.html) (`sigtrap` 5.13, `PERF_TYPE_BREAKPOINT`, `perf_event_paranoid`); [rr paper sec. 2.4.1](https://arxiv.org/html/1705.05937).

### C-EXE-30 In-process agent, fast tracepoints, uprobes and eBPF

- **What:** log or check a condition at a hot address millions of times per second, without a ptrace round trip per hit; optionally hook a function to change its behavior in memory (proof of a fix without a rebuild).
- **Mechanism:** three families. (1) In-process: inject a small library (inferior call to `dlopen`, C-EXE-14, or `LD_PRELOAD` at launch) and patch the target instruction with a jump to a trampoline (gdb fast tracepoints with `libinproctrace.so`; Frida's Interceptor inline hooks and Stalker; Dyninst). Per-hit cost is a few ns-us; needs instruction relocation (x86 variable-length decoding) and thread-safe patching. (2) Kernel-side uprobes, driven by eBPF (bpftrace, `perf probe`): no target modification visible in user space, but needs CAP_BPF + CAP_PERFMON (5.8) or CAP_SYS_ADMIN and `bpf`/`perf_event_open` in the profile; `unprivileged_bpf_disabled = 2` here. (3) Syscall User Dispatch (5.11, `PR_SET_SYSCALL_USER_DISPATCH`): SIGSYS for syscalls outside an allowed code range, used by Wine; an in-process syscall interception without seccomp.
- **Petard today:** Missing. Log breakpoints exist but each hit is a full ptrace stop + step-off (`debug.rs:790-860`, cap 100,000 hits / 120 s).
- **Domains:** 3, 5, 6 (and 2 for hooking allocator calls).
- **Who has it:** Frida (MCP servers exist around Frida, *unverified quality*), gdb + gdbserver fast tracepoints, bpftrace, Dyninst, DynamoRIO; Lightrun (managed runtimes).
- **Unblocks bugs:** rare races where a ptrace stop changes timing, high-frequency counters ("how often does this branch take the slow path"), allocator histories (C-MEM-03).
- **Agent angle:** `set_breakpoint {action: "log", engine: "inprocess"}` falls back to ptrace when the instruction cannot be relocated; injected code is listed as a live patch in the ledger and must be removed before `project`.
- **Sandbox constraints:** option (1) needs no profile change (`mmap`/`mprotect` allowed; `memfd_create` denied, so the library must come from a file in `/workspace` or `/tmp`). Option (2) is not possible in the current non-root container.
- **Scores:** U=1? D=2 X=2 C=3 -> **P=2.0**
- **Sources:** [gdb Tracepoints / fast tracepoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Create-and-Delete-Tracepoints.html); [Frida JavaScript API (Interceptor, Stalker)](https://frida.re/docs/javascript-api/); [bpf(2)](https://man7.org/linux/man-pages/man2/bpf.2.html); [Syscall User Dispatch](https://docs.kernel.org/admin-guide/syscall-user-dispatch.html); [capabilities(7)](https://man7.org/linux/man-pages/man7/capabilities.7.html) (CAP_BPF, CAP_PERFMON).

### C-EXE-31 Non-stop mode

- **What:** stop one thread at a breakpoint while the others keep running (a watchdog thread, a heartbeat, the event loop), and resume threads individually.
- **Mechanism:** ptrace is per-thread already; non-stop means not sending SIGSTOP to the others on a hit, resuming only the selected thread, and handling stops of other threads asynchronously while the agent inspects one. Breakpoint step-off must not let other running threads pass through a temporarily removed `int3` (gdb uses displaced stepping: execute a copy of the instruction elsewhere). `PTRACE_INTERRUPT` (C-EXE-09) stops a single thread cleanly.
- **Petard today:** Partial: `step` moves only the current thread (`debug.rs:894-957`); `continue` is all-stop (`threads.rs:1-11`). Scheduling control (freeze/thaw) is C-CON area.
- **Domains:** 3, 5.
- **Who has it:** gdb non-stop mode, lldb (limited), Undo (*unverified*).
- **Unblocks bugs:** systems with watchdogs that kill a stopped process, network peers that time out, lock-holder analysis while waiters keep spinning.
- **Agent angle:** `continue {threads: [tid...]}` and `stop_mode: "all"|"non_stop"`; the IR shows per-thread run state.
- **Sandbox constraints:** none.
- **Scores:** U=1? D=2 X=1 C=3 -> **P=1.7**
- **Sources:** [gdb Non-Stop Mode](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Non_002dStop-Mode.html); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html).

### C-EXE-32 CRIU image checkpoint and restore of the live target

- **What:** save the whole live target (all threads, memory, fds, sockets where possible) to disk, attach the image to a review revision as evidence, and restore it later or on another machine for re-investigation.
- **Mechanism:** CRIU seizes the process tree with ptrace (compel), dumps memory and kernel state, and restores with `clone3(set_tid)` / `ns_last_pid`, `/proc/self/map_files`, and `prctl(PR_SET_MM)`. Running as non-root needs `--unprivileged` plus CAP_CHECKPOINT_RESTORE (5.9) or CAP_SYS_ADMIN. A task can have only one tracer, so Petard must detach (and keep the target stopped) before CRIU seizes it, then re-attach after restore. `criu dump --leave-running` keeps the original alive; lazy restore uses userfaultfd. TCP connections need `--tcp-established` (repair mode, CAP_NET_ADMIN).
- **Petard today:** Missing. CRIU is not in the image (`Dockerfile:69-83`). With `no_new_privs` set and a non-root user, file capabilities on a `criu` binary would not take effect, and the bounding set lacks CAP_CHECKPOINT_RESTORE. `CONFIG_CHECKPOINT_RESTORE=y` in this kernel.
- **Domains:** 1, 3, 4.
- **Who has it:** CRIU, Podman/Docker `checkpoint` (experimental in Docker), Undo (LiveRecorder recordings fill a similar evidence role); no debugger integrates it for agents (*unverified*).
- **Unblocks bugs:** long-to-reach states that must survive a session restart; handing an exact live state from an agent to a human reviewer.
- **Agent angle:** `snapshot_sandbox {live: true}`; restore is a human action (it re-creates a running process) or at least gated like other destructive actions.
- **Sandbox constraints:** largest of all entries: capability (CAP_CHECKPOINT_RESTORE in the bounding set and effective for a root-owned helper), profile additions (`clone3` and `prctl` are already allowed by name; `kcmp`, `memfd_create`, `userfaultfd`, `seccomp` for restoring the target's filters and others would need adding, full list *unverified*), and Docker Desktop testing. Firecracker snapshotting is the microVM-level alternative.
- **Scores:** U=1? D=2 X=3 C=3 -> **P=2.3**
- **Sources:** [CRIU man page](https://man.archlinux.org/man/extra/criu/criu.8.en) (`--unprivileged`, NON-ROOT); [Linux 5.9 checkpoint/restore pull (CAP_CHECKPOINT_RESTORE)](https://lkml.iu.edu/hypermail/linux/kernel/2008.0/02646.html); [no_new_privs](https://docs.kernel.org/userspace-api/no_new_privs.html); [criu.org](https://criu.org/Main_Page).

### C-EXE-33 userfaultfd page-fault interception as a control surface

- **What:** be told when the target first touches or writes a page range, at page granularity and for as many ranges as needed, as a complement to the 4 debug registers; also lazy or substituted page contents.
- **Mechanism:** `userfaultfd` (4.3) registered on a range of the target's address space; missing-page faults (4.3), write-protect faults (5.7), minor faults (5.13). The uffd must be created inside the target's mm (an inferior call to `userfaultfd`, then `pidfd_getfd` to bring it to Petard). `vm.unprivileged_userfaultfd = 0` (probed) requires CAP_SYS_PTRACE unless `UFFD_USER_MODE_ONLY` (5.11) is used; `/dev/userfaultfd` (6.1) is an alternative gate. The faulting thread blocks until Petard resolves the fault, so it behaves like a ptrace stop. The page-protection approach (`mprotect` + SIGSEGV) is the other mechanism and is covered by C-MEM-09.
- **Petard today:** Missing. **Probed:** `userfaultfd` EPERM from the profile.
- **Domains:** 2, 3, 5.
- **Who has it:** CRIU lazy pages, QEMU post-copy migration; no debugger (*unverified*).
- **Unblocks bugs:** "who writes this 64 KiB buffer", first-touch ordering bugs, memory-pressure behavior.
- **Agent angle:** `watch_pages {addr, len, on: "write"|"touch"}` with stops reported like watchpoints. Cross-reference [02-memory-heap.md](02-memory-heap.md) C-MEM-09, which should own the user-facing tool; this entry owns the OS plumbing.
- **Sandbox constraints:** add `userfaultfd` and `pidfd_getfd` to the profile; user-mode-only flag avoids the sysctl.
- **Scores:** U=1? D=2 X=2 C=3 -> **P=2.0**
- **Sources:** [userfaultfd(2)](https://man7.org/linux/man-pages/man2/userfaultfd.2.html); [kernel userfaultfd doc](https://docs.kernel.org/admin-guide/mm/userfaultfd.html).

### C-EXE-34 aarch64 port

- **What:** Petard builds and debugs natively on arm64 Linux: Docker Desktop on Apple silicon (its Linux VM is arm64), Graviton/Ampere servers, Raspberry Pi-class boards.
- **Mechanism (differences from x86_64):** no `PTRACE_GETREGS`; `NT_PRSTATUS` is `user_pt_regs {regs[31], sp, pc, pstate}`. Software breakpoint is `brk #0` (4 bytes, `0xd4200000`), and after the trap the pc points at the `brk` (no rewind). Hardware breakpoints/watchpoints through `NT_ARM_HW_BREAK` / `NT_ARM_HW_WATCH` regsets (no `PTRACE_POKEUSER`); the slot count is implementation-defined and reported by the regset's `dbg_info` (commonly 6 breakpoints / 4 watchpoints, *unverified*). Syscall number via `NT_ARM_SYSTEM_CALL` or `PTRACE_SET_SYSCALL`; `x0` is both arg0 and the return value. FP/SIMD via `NT_PRFPREG`, SVE via `NT_ARM_SVE`. Pointer authentication masks (`NT_ARM_PAC_MASK`) are needed to unwind; MTE tags via `PTRACE_PEEKMTETAGS` (5.10, see C-MEM-20). Fixed 4-byte instructions make step-over and instruction relocation easier than on x86.
- **Petard today:** Missing. Register access is written against x86_64 `user_regs_struct` field names (`debug.rs:3690-3830`) and the debug registers against `struct user.u_debugreg` (`debug.rs:3445-3448`), with no `cfg(target_arch)` anywhere in `crates/control/src` (grep). By reading, the control crate will not compile for aarch64 (*not built*). The disassembler is x86-64 only (`disassemble` tool text). The seccomp profile already lists `SCMP_ARCH_AARCH64` (`seccomp/ptrace.json:13`).
- **Domains:** 1, 2, 3, 4, 5, 6 (on arm hosts).
- **Who has it:** gdb, lldb, rr (aarch64 support exists with restrictions, *unverified current status*), Undo (arm64 supported, *unverified*).
- **Unblocks bugs:** any corpus bug a Mac-based user wants to run locally; arm-specific memory-ordering bugs (weaker model than x86) for domain 5.
- **Agent angle:** tool schemas need architecture-neutral register names or an `arch` field in `get_regs`.
- **Sandbox constraints:** Docker Desktop on Apple silicon can run amd64 images under emulation, but ptrace of emulated processes is not expected to work (*unverified*), so a native arm64 build is required.
- **Scores:** U=1? D=3 X=1 C=3 -> **P=2.0**
- **Sources:** Linux `arch/arm64/include/uapi/asm/ptrace.h` and `include/uapi/linux/elf.h` (`NT_ARM_HW_BREAK`, `NT_ARM_HW_WATCH`, `NT_ARM_SYSTEM_CALL`, `NT_ARM_SVE`, `NT_ARM_PAC_MASK`); [ptrace(2)](https://man7.org/linux/man-pages/man2/ptrace.2.html) (`PTRACE_SET_SYSCALL`, `PTRACE_PEEKMTETAGS`); [kernel arm64 MTE doc](https://docs.kernel.org/arch/arm64/memory-tagging-extension.html).

### C-EXE-35 gdb remote-protocol (RSP) bridge to the live session

- **What:** a human (or a reverse-engineering tool: IDA, Ghidra, Binary Ninja, radare2, pwndbg) connects to the same live process the agent is debugging, read-only or with explicit hand-off, using tools they already know.
- **Mechanism:** implement a gdbserver-compatible endpoint (`qSupported`, `g/G`, `m/M`, `Z0-Z4`, `vCont`, `qXfer:features:read` target description, `qXfer:libraries-svr4`, `T` stop replies) on top of Petard's tracer; or run `gdbserver --attach` after detaching (loses Petard's control). Must go through the same single tracer thread and mutation gate, and every mutating packet must be ledgered like an MCP write.
- **Petard today:** Missing.
- **Domains:** 1, 4, 6.
- **Who has it:** gdbserver, lldb-server, rr (`rr replay` serves RSP), QEMU gdbstub, Undo; agent MCP tools for gdb sit on the other side of this protocol.
- **Unblocks bugs:** domain-6 sessions where the analyst's decompiler should follow the agent's stops; reviewer spot-checks of live state.
- **Agent angle:** none for the agent; the human gets parity without Petard rebuilding every RE view. Read-only by default to keep the agent's evidence chain intact.
- **Sandbox constraints:** a new listening port (publish on 127.0.0.1 only, like 7400/7410) and authentication (the existing ports have none, `docs/isolation.md`).
- **Scores:** U=0? D=2 X=2 C=2 -> **P=2.0**
- **Sources:** [gdb Remote Protocol](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Remote-Protocol.html); [rr usage (replay via gdb)](https://github.com/rr-debugger/rr/wiki/Usage).

## Notes for the other area files

- C-MEM-12 (fault decoding) needs C-EXE-05's siginfo plumbing; C-MEM-08 (runtime-helper calls) needs C-EXE-14; C-MEM-09 page-protection watch and C-EXE-33 share plumbing.
- 03-concurrency should take scheduling control (affinity, freeze/thaw) on top of C-EXE-31 and note that `sched_setaffinity` is denied by the sandbox profile (C-EXE-16), which also breaks targets that pin threads.
- The vfork (C-EXE-15), exec (C-EXE-17) and attach (C-EXE-18) defects are worth GitHub issues independent of the capability ranking.
