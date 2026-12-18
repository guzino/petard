# 03 - Concurrency, performance and record/replay

Scope: Race and deadlock detection (lock graphs, TSan integration, futex inspection), scheduling control (chaos mode, forced interleavings, thread freeze/thaw), perf counters and sampling via perf_event_open, LBR and Intel PT branch history, record/replay (rr, Undo, WinDbg TTD) as a backend, reverse execution, time-travel queries.

Entry format and scoring: [README](README.md).

Research date: 2026-12-05. Code read at commit `279dad6`. Sandbox facts marked **(probed)** were measured on the development host on 2026-12-05 (Windows 11, Docker Desktop 29.5.2, WSL2 kernel `6.6.114.1-microsoft-standard-WSL2`, Intel Core i7-10750H, Comet Lake / `pmu_name` skylake) with throwaway containers built from `petard-control:phase4` and the same caps and seccomp profile as `docker-compose.yml`. Probe sources: `perf_event_open` counters, LBR, PEBS, CPUID faulting; a futex ABBA deadlock read from `/proc` and from ptrace registers; `PTRACE_ATTACH` vs `PTRACE_TRACEME`. U values are estimates (`?`) until the [bug corpus](bug-corpus.md) is run.

## Ranked summary (this file)

| Rank | ID | Capability | Petard today | P |
|---|---|---|---|---|
| 1 | C-CON-01 | Thread wait-state and lock-owner census (deadlock wait-for graph) | Partial | 8.0 |
| 2 | C-CON-07 | Watchpoint race witness with per-thread attribution | Partial | 8.0 |
| 3 | C-CON-12 | Repro loop: run until failure, keep the failing process live | Missing | 8.0 |
| 4 | C-CON-03 | Per-thread run control (freeze/thaw, continue selected threads) | Partial | 7.0 |
| 5 | C-CON-24 | Ordered cross-thread event timeline for logged hits | Partial | 7.0 |
| 6 | C-CON-13 | Determinism controls (ASLR off, CPU pinning, fixed env) | Missing | 6.0 |
| 7 | C-CON-14 | Hardware performance counters between two stops, before/after proof | Missing | 6.0 |
| 8 | C-CON-16 | Off-CPU / wait analysis per thread | Partial | 6.0 |
| 9 | C-CON-10 | Helgrind / DRD run as an evidence backend (no rebuild) | Missing | 5.0 |
| 10 | C-CON-02 | Hang classifier: deadlock vs livelock vs spin vs blocked I/O | Missing | 4.5 |
| 11 | C-CON-05 | Forced interleaving scripts (prove a race deterministically) | Missing | 4.5 |
| 12 | C-CON-04 | Thread-scoped breakpoints and `tid` in conditions | Missing | 4.0 |
| 13 | C-CON-06 | Race-window widening (delay one thread at a site) | Missing | 4.0 |
| 14 | C-CON-09 | ThreadSanitizer build profile + break-on-report + IR evidence | Missing | 4.0 |
| 15 | C-CON-18 | LBR "how did I get here" branch history | Missing | 4.0 |
| 16 | C-CON-23 | Recording and schedule provenance attached to review revisions | Partial | 4.0 |
| 17 | C-CON-15 | On-CPU sampling profiler of the live target | Missing | 3.5 |
| 18 | C-CON-08 | Live lock-order graph (Helgrind-style, from logged lock/unlock) | Missing | 3.0 |
| 19 | C-CON-11 | Schedule perturbation / chaos mode on the live target (PCT-style) | Missing | 3.0 |
| 20 | C-CON-17 | Lock contention profile | Missing | 3.0 |
| 21 | C-CON-21 | Reverse execution primitives in Petard tools | Missing | 3.0 |
| 22 | C-CON-22 | Time-travel dataflow queries ("where was this value written") | Missing | 3.0 |
| 23 | C-CON-27 | Low-probe-effect logging (no all-stop per logged hit) | Missing | 3.0 |
| 24 | C-CON-20 | rr as a record/replay backend inside the sandbox | Missing | 2.7 |
| 25 | C-CON-19 | Intel PT / CoreSight control-flow trace snapshots | Missing | 2.3 |
| 26 | C-CON-26 | Non-stop mode | Missing | 1.7 |
| 27 | C-CON-25 | Systematic concurrency test runners (Loom, Shuttle, Coyote) as evidence | Missing | 1.0 |

Reading the table: the top of the list is cheap work on the ptrace machinery Petard already has (thread census, per-thread control, logging timeline, repro loop). Record/replay and hardware tracing are the big differentiators but cost the most and depend on sandbox changes (`perf_event_open` in the seccomp profile, `perf_event_paranoid` on the Docker Desktop VM). Ties at the same P are ordered by how many other entries they unblock.

## What Petard has today

### Threads and run control

- **All-stop model.** Every task of the target is its own tracee; between tool calls every task sits in a ptrace stop, `continue` resumes all of them and the first real stop stops the rest again (`crates/control/src/threads.rs:4-11`). Other threads are stopped with `tgkill(SIGSTOP)` and waited on (`crates/control/src/debug.rs:3049-3068`, `stop_other_tasks`).
- **Held stops.** A second thread that hits a breakpoint while the others are being stopped keeps that stop in `Task.held` (`threads.rs:25-26`) and the next `continue` reports it without resuming anything (`debug.rs:844-847`, `threads.rs:116-127` current thread first).
- **Thread discovery.** `PTRACE_O_TRACECLONE` on launch and attach (`debug.rs:561-566`, `622-626`); new tids join the task table on `PTRACE_EVENT_CLONE` (`debug.rs:3018-3029`) and get hardware breakpoint/watchpoint debug registers on their start-up stop (`debug.rs:2978-2984`, `install_hw_on` at `3151-3164`). Forked children are stripped of breakpoints and detached (`debug.rs:3031-3047`), so multi-process concurrency is not followed.
- **Single tracer thread.** All ptrace requests run on one named OS thread (`crates/control/src/tracer.rs:4-12`); `stop` uses `kill(SIGSTOP)` from any thread through `InterruptGate` (`debug.rs:198-260`).
- **Wait loop.** `wait_any_task` polls each running tid with `WNOHANG | __WALL`, sleeping 100 us doubling to 5 ms (`debug.rs:2915-2946`). Stop latency after a breakpoint is therefore up to about 5 ms plus the all-stop round, per hit.
- **Thread tools.** `list_threads` (`mcp.rs:624`, `debug.rs:426-459`) returns tid, a one-letter `/proc/<pid>/task/<tid>/stat` state (`debug.rs:3549-3571`), whether it is traced, its held stop and its pc with `symbol+off (file:line)`; it also syncs `Thread` IR nodes (`crates/control/src/ir.rs:697-745`). `select_thread` (`mcp.rs:437`, `debug.rs:467-482`) makes a thread current for `get_regs`, `set_regs`, `backtrace`, `frame_locals` and `step`.
- **Per-thread stepping exists implicitly.** `step` single-steps only the current thread "while the others stay stopped" (`debug.rs:3166`, `step_inner` at `902-957`). That is gdb's `scheduler-locking step` behaviour and is the only per-thread execution primitive. There is no `continue` for one thread or a subset, no freeze/thaw, and no non-stop mode.
- **Signals.** Timer and child signals (`SIGALRM`, `SIGPROF`, `SIGVTALRM`, `SIGCHLD`, ...) pass through without a stop (`threads.rs:130-144`).

### Logging breakpoints and hit summaries (the closest thing to tracing)

- `set_breakpoint` takes `kind` software / hardware / `watch_write` / `watch_rw`, a `condition` and `action: stop|log` (`mcp.rs:394-407`). Watchpoints use the four DR slots and report old/new bytes.
- Logged hits are recorded and the target is resumed automatically (`debug.rs:1210-1286`), capped at 100,000 hits or 120 s per `continue` (`debug.rs:83-84`). Every logged hit is a full all-stop round: the hitting thread stops, all others get SIGSTOP, then all resume (`cont_inner`, `debug.rs:836-892`). This serialises the target at each hit, which changes the schedule it is trying to observe (see C-CON-27).
- `hit_summary` (`mcp.rs:409`, `debug.rs:1486-1590`) groups hits by breakpoint and source line with **per-thread counts** (`by_tid`, `debug.rs:1529`) and watched-value changes; the ring keeps the last 200 hits with a global sequence number `n`, `tid`, `pc` and old/new bytes (`debug.rs:81`, `1273-1280`), but only the last 10 are returned (`recent=true`). No timestamps are recorded.
- Conditions are `lhs OP rhs` over registers, numbers and loads (`crates/control/src/eval.rs:13-22`); no `tid`, thread name, `&&`, or masks. A condition whose load faults counts as true (observed in the unbound investigation, STATUS notes).

### Evidence, snapshots, replay

- `record_trace` (`mcp.rs:655`, `ir.rs:883-927`) stores an agent-written `Trace` node with free-form `events`, linked `EvidencedBy` to the process. It does not capture anything itself.
- `snapshot_ir_delta` (`mcp.rs:629`) returns the IR change log since a version: a history of the IR graph, not of the process.
- `snapshot_sandbox` saves IR + workspace, "Does not capture a live ptrace image" (`mcp.rs:583-591`, `docs/isolation.md` "What Phase 3 does not claim").
- `project` accepts `resolution.before_after` measurement rows (`mcp.rs:558`), the natural place for perf before/after numbers, but nothing measures them.
- **No record/replay, no reverse execution, no perf counters, no sampling, no LBR/PT, no race or deadlock detector, no lock awareness.**

### Sandbox limits for this area (Docker Desktop / WSL2, probed)

| Item | Result on this host | Consequence |
|---|---|---|
| `perf_event_open` under `seccomp/ptrace.json` | **EPERM** for every event (profile default `SCMP_ACT_ERRNO`, `defaultErrnoRet: 1`, `seccomp/ptrace.json:2-3`; the syscall is not in the allow list) | Every perf, LBR, PT and rr entry first needs a profile change |
| Same, `seccomp=unconfined`, caps unchanged | cycles, instructions, branches, task-clock, context-switches all count; raw `0x5101c4` (`BR_INST_RETIRED.CONDITIONAL`, the counter rr uses) counts 2,000,002 for a loop with 2,000,000 conditional branches | The WSL2 VM exposes the core PMU to Docker Desktop containers on this Intel host |
| `kernel.perf_event_paranoid` | `2` | User-space-only per-process counting works; rr's wiki asks for <= 1 on kernels before 6.10 (this VM is 6.6). The sysctl is global, so changing it means the Docker Desktop VM, not the container |
| LBR (`PERF_SAMPLE_BRANCH_STACK`, user, any) | **works**: 120 samples, 32 branch entries each, correct from/to addresses | C-CON-18 is feasible on this host |
| PEBS (`precise_ip=2`) | EOPNOTSUPP; `caps/max_precise` = 0 | No precise sampling; plain sampling only |
| Intel PT | no `intel_pt` PMU in `/sys/bus/event_source/devices` (only `cpu`, `breakpoint`, `kprobe`, `uprobe`, `msr`, `power`, `software`, `tracepoint`); no `intel_pt` cpuinfo flag | C-CON-19 is not available on Docker Desktop here |
| CPUID faulting (`ARCH_SET_CPUID`) | ENODEV | rr records without CPUID faulting (rr wiki recommends kernel 4.12+ for it); traces less portable across CPUs |
| Other syscalls missing from the profile | `personality`, `sched_setaffinity`, `sched_setscheduler`, `setpriority`, `bpf`, `perf_event_open`, `get_robust_list`, `setitimer`, `timer_create`, `timerfd_create`, `getrusage`, `membarrier` | ASLR control, CPU pinning, chaos scheduling, eBPF, robust-list inspection, and targets that use interval timers or `getrusage` are affected |
| `/proc/<pid>/task/<tid>/syscall`, `wchan`, glibc mutex `__owner` | readable under the Petard profile; an ABBA deadlock shows both threads in `futex` (202) on each other's mutex, `wchan = futex_wait_queue`, and each mutex's `__owner` is the other tid | C-CON-01 needs no new privileges |
| Same deadlock seen through ptrace after attach | `orig_rax = 202`, `rax = -512` (`-ERESTARTSYS`), `rdi` = mutex address; `/proc/.../syscall` still shows the futex while ptrace-stopped | Petard can classify blocked threads from `get_regs` alone |
| `PTRACE_ATTACH` to a child, under `seccomp/ptrace.json` (fresh container and inside the running `petard-control`) | **EPERM**; `PTRACE_TRACEME` works; with `seccomp=unconfined` and the same caps `PTRACE_ATTACH` works | Out of this file's scope (C-EXE, `attach`) but blocks attaching to an already-running racy service; flagged for 01-execution-os. Cause not diagnosed |

Hyper-V can expose `pmu`, `lbr`, `pebs` and `ipt` to a guest VM with `Set-VMProcessor -Perfmon`, PT needing the PT2GPA processor feature and the VM stopped ([Microsoft Learn](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/manage/performance-monitoring-hardware)). No documented setting does this for the WSL2 utility VM; an rr issue thread reports hardware counters arriving in WSL 0.50.2 and rr working on Windows 11 WSL2 after `wsl --update`, with a 2024 counterexample ([rr#2506](https://github.com/rr-debugger/rr/issues/2506)); the probe above agrees for the core PMU and LBR. Firecracker guest PMU support is **unverified**: its CPU templates can rewrite CPUID and MSRs ([Firecracker CPU templates](https://github.com/firecracker-microvm/firecracker/blob/main/docs/cpu_templates/cpu-template-helper.md)) but no source found states the default.

## Entries

### C-CON-01 Thread wait-state and lock-owner census

- **What:** One call answers "what is every thread waiting on, and who holds it": per thread the blocking syscall and its object (futex address, fd, sleep), the glibc mutex / rwlock owner tid when the object is a known lock type, and a wait-for graph with any cycle flagged as a deadlock.
- **Mechanism:** Per tid read `/proc/<pid>/task/<tid>/syscall` (syscall number, six args, sp, pc) and `wchan`, or from ptrace `orig_rax` + `rax == -ERESTARTSYS` + `rdi..r9` when the thread is ptrace-stopped (both probed above). For `futex` (202) take `rdi` as the lock word; resolve it to a symbol / DWARF type (`pthread_mutex_t` has `__data.__owner` = owning tid on glibc x86_64; PI futexes carry the owner tid in the futex word itself, FUTEX_TID_MASK). Build edges thread -> owner, find cycles. aarch64: same `/proc` files; ptrace uses `NT_PRSTATUS` and `x8` for the syscall number. glibc-specific layout must come from DWARF (`type_layout` already reads it) with a hard-coded fallback.
- **Petard today:** Partial - `list_threads` returns only the one-letter state and pc (`crates/control/src/debug.rs:426-459`, `3549-3571`); the agent can rebuild the graph by hand with `select_thread` + `get_regs` + `type_layout` per thread.
- **Domains:** 1, 3, 5 (also 4: a deadlock proof as evidence).
- **Who has it:** gdb: manual (`thread apply all bt`, print `mutex.__data.__owner`); WinDbg `!locks` for critical sections on Windows; Helgrind / TSan detect potential deadlocks from lock order, not a live census; Java `jstack` prints deadlock cycles for JVM monitors. No known agent/MCP debugger builds a native wait-for graph.
- **Unblocks bugs:** deadlock, lost wakeup, hang-on-shutdown classes; unbound #1292 / #1567 triage (busy `epoll_wait` loop vs blocked thread, see the investigation STATUS notes).
- **Agent angle:** `thread_census` tool returning `[{tid, state, syscall, object, object_symbol, owner_tid, waiting_on_tid}]` plus `cycles: [[tid...]]`; record the cycle as a `Trace` evidence node so `project` can cite it (not implemented: `record` is deferred, #830). Saves 3N tool calls on an N-thread hang and removes guesswork about which mutex is which.
- **Sandbox constraints:** None beyond today's profile (probed: `/proc` reads and ptrace regs work). Works on Firecracker too.
- **Scores:** U=2? D=2 X=2 C=1 -> **P=8.0**
- **Sources:** [proc_pid_syscall(5)](https://man7.org/linux/man-pages/man5/proc_pid_syscall.5.html), [futex(2)](https://man7.org/linux/man-pages/man2/futex.2.html), [WinDbg !locks](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-locks---ntsdexts-locks-), probe on this host (above).

### C-CON-02 Hang classifier: deadlock vs livelock vs busy spin vs blocked I/O

- **What:** Given a target that "stopped making progress", report which kind of hang it is: lock cycle, all threads blocked on I/O or a condition, a thread spinning in user space (and the loop's pc range), or a thread spinning through syscalls (like a level-triggered `epoll_wait` that never blocks).
- **Mechanism:** Combine C-CON-01 (blocked-on graph) with two samples of `/proc/<tid>/schedstat` (run ns, wait ns, timeslices) and `/proc/<tid>/status` `voluntary_ctxt_switches` / `nonvoluntary_ctxt_switches`, plus a few pc / stack samples via all-stop (C-CON-15). Busy user spin: run time grows, pcs stay in one small address range, few voluntary switches. Syscall spin: voluntary switches climb with the same syscall. Deadlock: no run time growth, cycle present.
- **Petard today:** Missing - the agent can approximate with repeated `stop` / `backtrace` / `continue`, one LLM round per sample.
- **Domains:** 1, 3, 5.
- **Who has it:** Nothing integrated; humans use `top -H`, `perf top`, `pstack` loops, `offcputime`. Undo/rr do not classify live hangs.
- **Unblocks bugs:** unbound #1567 (100% CPU busy `epoll_wait` loop: the investigation measured ticks over 10 s and took 6 manual stack samples), infinite-loop and livelock classes.
- **Agent angle:** `diagnose_hang {seconds: 2}` returning a verdict, per-thread evidence and the next tool to call (e.g. "set a watchpoint on `ev->ev_io_next`"). The verdict and samples become a `Trace` node.
- **Sandbox constraints:** None for `/proc` and ptrace sampling. Using perf sampling instead needs `perf_event_open` in `seccomp/ptrace.json`.
- **Scores:** U=2? D=2 X=3 C=2 -> **P=4.5**
- **Sources:** [proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html), [kernel sched-stats](https://docs.kernel.org/scheduler/sched-stats.html), unbound STATUS notes (local workspace).

### C-CON-03 Per-thread run control (freeze/thaw, continue a subset)

- **What:** Keep chosen threads frozen while the rest run (`continue` with a thread set), resume one thread alone, or let one thread run to a location while all others stay put.
- **Mechanism:** Petard already tracks a per-task `stopped` flag; resume only tasks not in a `frozen` set (`PTRACE_CONT` per tid), and treat frozen tasks as stopped in `stop_other_tasks`. Beware: a frozen thread holding a lock can deadlock the running ones by design; report "all running threads blocked" as its own stop kind rather than waiting forever. gdb's equivalent is `set scheduler-locking on` ("Only the current thread may run") vs `step` ([gdb All-Stop Mode](https://sourceware.org/gdb/current/onlinedocs/gdb.html/All_002dStop-Mode.html)).
- **Petard today:** Partial - `step` already moves only the current thread (`debug.rs:3166`, `902-957`); `continue` always resumes all tasks (`resume_all_tasks`, `debug.rs:2874-2888`).
- **Domains:** 1, 3, 5.
- **Who has it:** gdb (scheduler-locking, non-stop), lldb (`thread continue <tid>`, `--run-mode this-thread`), WinDbg (`~f` freeze / `~u` unfreeze). Agent MCP wrappers of gdb inherit it.
- **Unblocks bugs:** data races and atomicity violations that need a specific order; lost-wakeup bugs.
- **Agent angle:** `continue {threads: [tid...]}` and `freeze_threads` / `thaw_threads`; `list_threads` shows `frozen`. This is the primitive under C-CON-05 and C-CON-06.
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=1 C=1 -> **P=7.0**
- **Sources:** [gdb All-Stop Mode](https://sourceware.org/gdb/current/onlinedocs/gdb.html/All_002dStop-Mode.html), [lldb thread continue](https://lldb.llvm.org/use/map.html), [WinDbg ~f](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-f--freeze-thread-).

### C-CON-04 Thread-scoped breakpoints and `tid` in conditions

- **What:** A breakpoint or watchpoint that fires only for one thread (or a thread whose name matches), and conditions that can say `tid == 1234 && *(u32)(rdi+8) > 2`.
- **Mechanism:** Add `tid` / `thread_name` atoms to `eval.rs` and an optional `threads` filter on `set_breakpoint`; evaluated in `auto_resume` (`debug.rs:1210-1245`) like today's condition. Hardware watchpoints can be scoped for real by installing DR slots only on chosen tids (today `install_hw_on` installs every slot on every thread, `debug.rs:3151-3164`), which also reduces stops.
- **Petard today:** Missing - conditions have no thread atom and no `&&` (`crates/control/src/eval.rs:13-22`).
- **Domains:** 1, 3, 5.
- **Who has it:** gdb `break X thread N`, lldb `-t/-T`, WinDbg `~Nbp`. Table stakes.
- **Unblocks bugs:** any multi-threaded investigation where the shared function is hot on all threads; the unbound driver filtered such hits itself.
- **Agent angle:** `set_breakpoint {threads:[tid]}`; conditions with `&&`/`||`. Reduces hit volume (and probe effect) for log breakpoints.
- **Sandbox constraints:** None.
- **Scores:** U=1? D=2 X=0 C=1 -> **P=4.0**
- **Sources:** [gdb Thread-Specific Breakpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Thread_002dSpecific-Breakpoints.html).

### C-CON-05 Forced interleaving scripts (prove a race deterministically)

- **What:** The agent states a race hypothesis as an order ("T1 reaches `load` at A, T2 runs to `store` at B, then T1 continues") and Petard drives exactly that order, then reports whether the bad state appeared. The same script, run against the patched build, proves the fix.
- **Mechanism:** Built on C-CON-03 and C-CON-04: thread-scoped breakpoints as rendezvous points, per-thread continue, and a small step list executed by the control process without an LLM round per step. Output: the reached states and a replayable script stored as evidence. Theory: CHESS controls scheduling to reproduce heisenbugs and prefers few preemptions ([Musuvathi et al., OSDI 2008](https://www.usenix.org/legacy/event/osdi08/tech/full_papers/musuvathi/musuvathi_html/index.html)); PCT shows many real bugs have small depth (ordering violation d=1, atomicity violation d=2) ([Burckhardt et al., ASPLOS 2010](https://www.microsoft.com/en-us/research/publication/a-randomized-scheduler-with-probabilistic-guarantees-of-finding-bugs/)), so short scripts cover most of them.
- **Petard today:** Missing - possible by hand only for the `step` granularity of one instruction.
- **Domains:** 1, 3, 4, 5.
- **Who has it:** CHESS and Coyote control the schedule inside a test harness (Coyote by binary rewriting .NET); gdb users do it by hand with scheduler-locking. No agent debugger offers scripted interleavings on a live native process.
- **Unblocks bugs:** data race, atomicity violation, order violation, TOCTOU on shared memory.
- **Agent angle:** `run_schedule {steps:[{thread, until:"file:line"|addr, max_insns}], check:"expr"}` returning per-step pcs and the check result; the script is saved as a `Test` node so Human Review can re-run it on the approved revision.
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=3 C=2 -> **P=4.5**
- **Sources:** [CHESS OSDI 2008](https://www.usenix.org/legacy/event/osdi08/tech/full_papers/musuvathi/musuvathi_html/index.html), [PCT ASPLOS 2010](https://www.microsoft.com/en-us/research/publication/a-randomized-scheduler-with-probabilistic-guarantees-of-finding-bugs/), [Coyote](https://microsoft.github.io/coyote/).

### C-CON-06 Race-window widening (delay one thread at a site)

- **What:** A breakpoint action `delay N ms` (or `yield`) that holds only the hitting thread for a while and lets the others run, so a one-in-a-million race window becomes wide enough to hit on most runs. Removing the delay from the fixed build shows the fix holds even under the widened window.
- **Mechanism:** On a hit with `action: delay`, keep that tid stopped, resume the others (C-CON-03), re-resume the tid after N ms; no LLM round. It is the controlled version of "insert a sleep" that MongoDB developers used to reproduce 13 of 18 intermittent failures by hand ([O'Callahan 2019](https://robert.ocallahan.org/2019/01/experimental-data-on-reproducing.html)).
- **Petard today:** Missing - `action` is `stop` or `log` (`mcp.rs:394-407`).
- **Domains:** 1, 3, 5.
- **Who has it:** No debugger found with a delay action; humans edit source to add sleeps; fault-injection frameworks (e.g. sleep injection in Go's race tests) are build-time.
- **Unblocks bugs:** order violations, use-after-free across threads, lost wakeups.
- **Agent angle:** `set_breakpoint {action:"delay", delay_ms: 50}`; pairs with C-CON-12 to compute a reproduction rate before and after.
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=2 C=2 -> **P=4.0**
- **Sources:** [O'Callahan, experimental data on reproducing intermittent MongoDB failures](https://robert.ocallahan.org/2019/01/experimental-data-on-reproducing.html).

### C-CON-07 Watchpoint race witness with per-thread attribution

- **What:** "Which threads write (or read) this shared field, from where, and did any two of them do it without a common lock?" answered from a running target.
- **Mechanism:** `watch_write` / `watch_rw` with `action: log` (DR0-3, x86_64) already records each access with tid and writing pc (`debug.rs:1246-1280`). Add: at each logged hit, the set of locks the thread holds (from C-CON-08 lock tracking, or cheaply: the glibc mutexes whose `__owner == tid` among a watched list), then flag pairs of accesses from different tids with an empty common lockset (Eraser-style lockset check). aarch64 has 2-16 watchpoints (`NT_ARM_HW_WATCH`).
- **Petard today:** Partial - per-thread counts and value changes for watchpoints via `hit_summary` (`by_tid`, `debug.rs:1529`; `watch_changes`); no lockset, and only 4 slots shared with hardware breakpoints.
- **Domains:** 1, 2, 3, 5.
- **Who has it:** gdb/lldb watchpoints (no per-thread aggregation); TSan and Helgrind do the lockset / happens-before analysis but need a rebuild or a 100x slowdown.
- **Unblocks bugs:** data races on a known field, torn writes, counters lost to unsynchronised increments.
- **Agent angle:** `hit_summary` gains `unprotected_pairs: [{tid_a, pc_a, tid_b, pc_b, field}]`; one logged run is a race witness the agent can cite in `project`.
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=2 C=1 -> **P=8.0**
- **Sources:** [Eraser: A Dynamic Data Race Detector (SOSP 1997)](https://dl.acm.org/doi/10.1145/268998.266641), [Helgrind manual](https://valgrind.org/docs/manual/hg-manual.html).

### C-CON-08 Live lock-order graph (Helgrind-style)

- **What:** While the target runs, Petard records which locks each thread holds when it takes another and reports lock-order inversions (potential deadlocks) even when no deadlock happened in this run.
- **Mechanism:** Logging breakpoints at `pthread_mutex_lock` / `trylock` / `unlock` (and `pthread_rwlock_*`, `__lll_lock_wait`) keyed by `rdi`; per tid keep a held-lock stack; add an edge held -> acquired; report cycles with both acquisition stacks. Helgrind does exactly this: it keeps a graph of acquisition orders and checks it for a cycle on each new acquisition ([Helgrind manual](https://valgrind.org/docs/manual/hg-manual.html)); TSan's detector reports "lock-order-inversion (potential deadlock)" and needs `second_deadlock_stack=1` for the second stack ([LLVM test](https://llvm.googlesource.com/llvm-project.git/+/refs/heads/main/compiler-rt/test/tsan/deadlock_detector_stress_test.cpp)).
- **Petard today:** Missing.
- **Domains:** 1, 3, 5.
- **Who has it:** Helgrind, DRD, TSan, Linux kernel lockdep (kernel only). None live in an agent debugger.
- **Unblocks bugs:** ABBA deadlocks that show up only under load.
- **Agent angle:** `lock_graph {start|report}`; cycles become `Trace` evidence nodes with both stacks.
- **Sandbox constraints:** None, but the probe effect is large: every lock/unlock is an all-stop round today (C-CON-27). Usable on modest workloads; for busy services wait for C-CON-27.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [Helgrind manual](https://valgrind.org/docs/manual/hg-manual.html), [sanitizer_deadlock_detector2.cpp](https://codebrowser.dev/llvm/compiler-rt/lib/sanitizer_common/sanitizer_deadlock_detector2.cpp.html), [lockdep design](https://docs.kernel.org/locking/lockdep-design.html).

### C-CON-09 ThreadSanitizer build profile, break-on-report and IR evidence

- **What:** Build the project with TSan in one step, run it under Petard, and stop the live process at the moment TSan reports a race so the agent can inspect both threads' state; the report becomes structured evidence.
- **Mechanism:** Toolchain profile adding `-fsanitize=thread -O1 -g` (TSan needs PIE and fails with static libc; slowdown about 5x-15x, memory 5x-10x per [Clang docs](https://clang.llvm.org/docs/ThreadSanitizer.html)). Break on `__tsan_on_report` (a weak no-op hook in the TSan runtime, added with the TSan debugger API; signature varies by version) and read the report through the `__tsan_get_report_*` API, or parse `TSAN_OPTIONS=log_path=...` output. Note: TSan maps a large shadow region and dislikes disabled ASLR, which conflicts with C-CON-13; keep ASLR on for TSan runs.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 5.
- **Who has it:** TSan itself; Xcode shows TSan reports with a stop; no agent debugger turns a TSan report into a live stop plus evidence.
- **Unblocks bugs:** data races in C/C++/Rust (`-Zsanitizer=thread`), signal-unsafe calls in handlers.
- **Agent angle:** `launch {sanitizer:"thread"}` then `continue` stops with `kind:"tsan_report"` carrying both accesses (tid, pc, file:line, mutexes held); `record_test` stores the clean re-run after the fix.
- **Sandbox constraints:** Needs clang or gcc with libtsan in the image (gcc is there; `libtsan` package to check); TSan's large VA reservations are fine under Docker; `personality` is not in the seccomp profile, which TSan may call to re-exec with ASLR adjustments on some kernels (unverified, test).
- **Scores:** U=2? D=2 X=2 C=2 -> **P=4.0**
- **Sources:** [Clang ThreadSanitizer](https://clang.llvm.org/docs/ThreadSanitizer.html), [TSan debugger APIs commit](https://lists.llvm.org/pipermail/llvm-commits/Week-of-Mon-20160307/338580.html), [LLVM tsan debugging.cpp test](https://llvm.googlesource.com/llvm-project.git/+/refs/heads/main/compiler-rt/test/tsan/debugging.cpp).

### C-CON-10 Helgrind / DRD as an evidence backend (no rebuild)

- **What:** Run a binary under Helgrind or DRD inside the sandbox when it cannot be rebuilt (vendor library, release binary), get race and lock-order findings as IR evidence, and stop at a finding through Valgrind's gdbserver.
- **Mechanism:** `valgrind --tool=helgrind --xml=yes` (or `drd`), parse XML into `Trace` nodes; `--vgdb=yes --vgdb-error=1` stops at the first error for live inspection through the gdb remote protocol. Helgrind detects POSIX API misuse, lock order inversions and races, and "slowdowns on the order of 100:1 are not unusual" ([Helgrind manual](https://valgrind.org/docs/manual/hg-manual.html)); Valgrind "serialises execution so that only one (kernel) thread is running at a time" ([core manual](https://valgrind.org/docs/manual/manual-core.html)), which itself hides some races.
- **Petard today:** Missing.
- **Domains:** 1, 3, 5, 6.
- **Who has it:** Valgrind; no agent integration known.
- **Unblocks bugs:** races and lock misuse in closed or hard-to-rebuild binaries.
- **Agent angle:** `analyze_races {tool:"helgrind"|"drd", args}` returning findings; the live vgdb stop needs a gdb-RSP client (shared with C-CON-20).
- **Sandbox constraints:** `valgrind` package in the image; Valgrind runs the guest itself, so Petard does not ptrace it (vgdb uses ptrace only to force invocations, optional).
- **Scores:** U=1? D=2 X=1 C=1 -> **P=5.0**
- **Sources:** [Helgrind manual](https://valgrind.org/docs/manual/hg-manual.html), [DRD manual](https://valgrind.org/docs/manual/drd-manual.html), [Valgrind core manual](https://valgrind.org/docs/manual/manual-core.html).

### C-CON-11 Schedule perturbation / chaos mode on the live target

- **What:** Run the target under Petard with a randomized but seeded schedule that makes intermittent concurrency bugs show up far more often, and replay the same seed to get the same perturbation again.
- **Mechanism:** Options, in cost order: (a) CPU pinning of all threads to one or two cores (`sched_setaffinity`) plus random `SIGSTOP` holds of a "victim" thread for 1-100 ms, the rr chaos idea; (b) PCT: random thread priorities with d-1 priority change points enforced by holding lower-priority threads at stops, guaranteeing at least 1/(n*k^(d-1)) chance per run for a depth-d bug ([PCT](https://www.microsoft.com/en-us/research/publication/a-randomized-scheduler-with-probabilistic-guarantees-of-finding-bugs/)); (c) Undo-style modes: `starve`, `random` slices, switches after any instruction, switches around sync instructions ([Undo Thread Fuzzing](https://docs.undo.io/ThreadFuzzing.html)). Under ptrace, (b) and (c) need a stop at each scheduling point, so they are practical only at lock / atomic sites. rr chaos mode starves randomly chosen low-priority threads for intervals capped at 20% of run time ([O'Callahan 2016](https://robert.ocallahan.org/2016/02/introducing-rr-chaos-mode.html)); on 18 MongoDB intermittent failures it reproduced 9 of the 13 that humans could reproduce, e.g. BF-10932 0/1000 without chaos vs 191/1000 with it ([O'Callahan 2019](https://robert.ocallahan.org/2019/01/experimental-data-on-reproducing.html)).
- **Petard today:** Missing.
- **Domains:** 1, 3, 5.
- **Who has it:** rr (`record --chaos`), Undo LiveRecorder thread fuzzing (incl. feedback-directed, Undo 8.0+), CHESS/Coyote (managed code), Loom/Shuttle (Rust tests). None drive it from an agent on a live native process.
- **Unblocks bugs:** flaky tests, intermittent CI failures, races needing starvation.
- **Agent angle:** `launch {chaos:{seed, mode:"starve"|"pct", depth}}`; the seed is stored with the revision so a reviewer can reproduce the failing run.
- **Sandbox constraints:** `sched_setaffinity` (and `sched_setscheduler` for real priorities) must be added to `seccomp/ptrace.json`; no new caps for affinity on own tasks.
- **Scores:** U=2? D=2 X=3 C=3 -> **P=3.0**
- **Sources:** [rr chaos mode](https://robert.ocallahan.org/2016/02/introducing-rr-chaos-mode.html), [MongoDB data](https://robert.ocallahan.org/2019/01/experimental-data-on-reproducing.html), [Undo Thread Fuzzing](https://docs.undo.io/ThreadFuzzing.html), [PCT](https://www.microsoft.com/en-us/research/publication/a-randomized-scheduler-with-probabilistic-guarantees-of-finding-bugs/).

### C-CON-12 Repro loop: run until failure, keep the failing process live

- **What:** "Run this test up to N times or T minutes; on the first failing run, keep that process stopped under the debugger at the failure point and hand it to me." Reports the reproduction rate too.
- **Mechanism:** Control-process loop over `launch` + `continue` with a stop predicate (signal, exit code, breakpoint, stdout regex, timeout = hang -> C-CON-02); kills passing runs, keeps the failing one. Optional per-run seed for C-CON-11/C-CON-13. Undo's equivalent: `live-record --retry-for 30min --save-on exit-signal --thread-fuzzing`, with the advice that a bug may reproduce only one time in ten under fuzzing so capture must be automated ([Undo Thread Fuzzing](https://docs.undo.io/ThreadFuzzing.html)); the rr community loops `rr record --chaos` until non-zero exit.
- **Petard today:** Missing - each attempt costs the agent several tool calls and an LLM round.
- **Domains:** 1, 3, 4, 5.
- **Who has it:** Undo (`--retry-for`, `--save-on`), shell loops around rr; no agent debugger keeps the failing run live.
- **Unblocks bugs:** every flaky / intermittent bug class; the rate before and after a fix is direct evidence for `resolution.before_after`.
- **Agent angle:** `repeat_until {binary, args, stop_on:{signal|exit_nonzero|breakpoint|output|hang_secs}, max_runs, max_secs, seed_base}` returning `{runs, failures, rate, live_pid}`.
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=2 C=1 -> **P=8.0**
- **Sources:** [Undo Thread Fuzzing](https://docs.undo.io/ThreadFuzzing.html), [O'Callahan 2016](https://robert.ocallahan.org/2016/02/introducing-rr-chaos-mode.html).

### C-CON-13 Determinism controls (ASLR off, CPU pinning, fixed environment)

- **What:** Launch with ASLR disabled, threads pinned to chosen CPUs, a fixed environment, and optionally fixed time / random seeds, so addresses and timing are comparable between runs and hit logs from two runs line up.
- **Mechanism:** `personality(ADDR_NO_RANDOMIZE)` in the child before `execve` (gdb's default `disable-randomization on`); `sched_setaffinity` on the leader before exec (inherited by threads); env scrubbing; time via `LD_PRELOAD` or seccomp user-notification (C-EXE-11) for `clock_gettime` is a later step (vDSO calls bypass syscalls). Petard already notes that previous-run addresses do not map under ASLR (`debug.rs:1494-1495`).
- **Petard today:** Missing - and `personality`, `sched_setaffinity` are not allowed by `seccomp/ptrace.json`.
- **Domains:** 1, 2, 3, 4, 5.
- **Who has it:** gdb (`set disable-randomization`), rr and Undo by construction in replay; `setarch -R`, `taskset`.
- **Unblocks bugs:** heap-layout-dependent bugs, comparing hit logs across runs, perf A/B noise.
- **Agent angle:** `launch {aslr:false, cpus:[0], env_clear:true}`; recorded in the Process node so evidence says how it was run.
- **Sandbox constraints:** add `personality` (Docker's default profile allows it only for specific argument values; mirror that) and `sched_setaffinity` to the profile.
- **Scores:** U=1? D=3 X=1 C=1 -> **P=6.0**
- **Sources:** [gdb Starting](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Starting.html), [personality(2)](https://man7.org/linux/man-pages/man2/personality.2.html), [sched_setaffinity(2)](https://man7.org/linux/man-pages/man2/sched_setaffinity.2.html), [Docker seccomp](https://docs.docker.com/engine/security/seccomp/).

### C-CON-14 Hardware performance counters between two stops, before/after proof

- **What:** "How many cycles, instructions, branch misses, cache misses did thread T spend between breakpoint A and breakpoint B?" and the same measurement after a live patch or a rebuilt fix, so a performance hypothesis is proven with numbers, not wall-clock guesses.
- **Mechanism:** `perf_event_open(attr, tid, -1, group_fd, 0)` counting groups per tid with `exclude_kernel=1` (works at `perf_event_paranoid=2`), enable at stop A, read at stop B (`read()` with `PERF_FORMAT_GROUP`). Counters keep running across ptrace stops only while the task runs, so debugger stop time is excluded. Probed: cycles, instructions, branches and rr's conditional-branch counter all work in a Docker Desktop container on this host once seccomp allows the syscall. aarch64: PMUv3 events via the same API.
- **Petard today:** Missing - `project` already has `resolution.before_after` rows (`mcp.rs:558`) with nothing to fill them.
- **Domains:** 1, 4, 5.
- **Who has it:** `perf stat`, VTune, `gdb` has no counter integration; no agent debugger measures counters between stops.
- **Unblocks bugs:** perf regressions, false sharing (cache-miss counts per thread), branch-misprediction-bound loops.
- **Agent angle:** `measure {from: bp_id|"now", to: bp_id, events:["cycles","instructions","branch-misses","cache-misses"], threads:[..]}`; results go into a `Test` node and `before_after` automatically.
- **Sandbox constraints:** add `perf_event_open` to `seccomp/ptrace.json` (Docker's own profile gates it behind CAP_SYS_ADMIN/CAP_PERFMON per its table; a custom allow is the narrow route discussed by rr users). Needs a PMU in the VM: present on this WSL2 host; Hyper-V VMs need `-Perfmon pmu`; Firecracker unverified.
- **Scores:** U=1? D=2 X=2 C=1 -> **P=6.0**
- **Sources:** [perf_event_open(2)](https://man7.org/linux/man-pages/man2/perf_event_open.2.html), [kernel perf-security](https://docs.kernel.org/admin-guide/perf-security.html), [Docker seccomp](https://docs.docker.com/engine/security/seccomp/), [Docker forum on rr and seccomp](https://forums.docker.com/t/security-implications-of-cap-add-sys-ptrace-security-opt-seccomp-unconfined-needed-for-rr/49816), probe (above).

### C-CON-15 On-CPU sampling profiler of the live target

- **What:** Profile the running target for a few seconds and get hot functions and hot stacks per thread, then jump straight to a breakpoint in the hottest frame.
- **Mechanism:** Preferred: `perf_event_open` sampling (`PERF_SAMPLE_IP | TID | CALLCHAIN`, or `PERF_SAMPLE_REGS_USER | STACK_USER` for DWARF unwinding with Petard's own unwinder) into an mmap ring, symbolised with Petard's resolver. Fallback without perf: ptrace "poor man's profiler" (all-stop, collect each thread's pc / backtrace, resume) at 10-50 Hz; heavy but zero privileges. No PEBS on this host (probed), so skid applies.
- **Petard today:** Missing - the unbound investigation sampled stacks by hand (6 samples) to prove a busy loop.
- **Domains:** 1, 5, 6.
- **Who has it:** perf, VTune, `gdb` scripts (`pstack` loops); Undo/rr none. Agent tools: none found that sample a live debuggee.
- **Unblocks bugs:** perf regressions, spins (unbound #1567), "slow request" investigations.
- **Agent angle:** `profile {seconds, hz, threads}` returning top N `symbol (file:line)` with percentages and folded stacks; feeds C-CON-02.
- **Sandbox constraints:** `perf_event_open` in the profile (C-CON-14); the ptrace fallback needs nothing.
- **Scores:** U=2? D=2 X=1 C=2 -> **P=3.5**
- **Sources:** [perf_event_open(2)](https://man7.org/linux/man-pages/man2/perf_event_open.2.html), [Brendan Gregg, CPU flame graphs](https://www.brendangregg.com/FlameGraphs/cpuflamegraphs.html).

### C-CON-16 Off-CPU / wait analysis per thread

- **What:** For each thread: how much time it ran vs waited, how often it blocked voluntarily vs was preempted, and where it is blocked now; over a window, which call sites it blocks at.
- **Mechanism:** No privileges: `/proc/<pid>/task/<tid>/schedstat` (run ns, run-queue wait ns, timeslices), `status` (`voluntary_ctxt_switches`, `nonvoluntary_ctxt_switches`), `wchan`, `syscall`, sampled twice for rates; blocked-site stacks from all-stop backtraces of threads in `S` state. With privileges: eBPF `offcputime` sums blocked time by stack ([bcc offcputime](https://manpages.ubuntu.com/manpages/noble/man8/offcputime-bpfcc.8.html)) but needs `bpf` syscall and CAP_BPF/CAP_PERFMON (Petard has neither). `perf sched` needs tracepoints, which the container cannot read at paranoid 2 (unverified in-container).
- **Petard today:** Partial - `list_threads` gives the instantaneous state letter only (`debug.rs:3549-3571`).
- **Domains:** 1, 3, 5.
- **Who has it:** bcc/bpftrace offcputime, perf sched, VTune "wait" analysis; debuggers: none.
- **Unblocks bugs:** lock convoys, thread-pool starvation, latency spikes, I/O stalls.
- **Agent angle:** extend `list_threads` with `run_ms`, `wait_ms`, `vol_cs`, `invol_cs`, `blocked_in`, and a `deltas` mode over N ms.
- **Sandbox constraints:** none for the `/proc` path; eBPF path would add CAP_BPF + CAP_PERFMON + `bpf` syscall, a large widening, not recommended for the default sandbox.
- **Scores:** U=1? D=2 X=2 C=1 -> **P=6.0**
- **Sources:** [kernel sched-stats](https://docs.kernel.org/scheduler/sched-stats.html), [proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html), [Brendan Gregg off-CPU analysis](https://www.brendangregg.com/offcpuanalysis.html).

### C-CON-17 Lock contention profile

- **What:** Which locks are contended, which threads wait on them, for how long, and from which call sites.
- **Mechanism:** Logging breakpoints on the glibc slow path (`__lll_lock_wait`, `__pthread_mutex_lock_full`, `futex` syscall entry via `PTRACE_SYSCALL` or seccomp `SECCOMP_RET_TRACE`, C-EXE-03) with timestamps at entry/return, aggregated by lock address and caller. Uncontended locks never enter the slow path, so overhead is proportional to contention. `perf lock contention` does this with BPF and needs privileges.
- **Petard today:** Missing.
- **Domains:** 1, 5.
- **Who has it:** `perf lock contention`, Intel VTune, mutrace (LD_PRELOAD); no debugger.
- **Unblocks bugs:** throughput collapse, convoying, priority inversion.
- **Agent angle:** `lock_contention {seconds}` returning `[{lock, symbol, waits, total_wait_ms, max_wait_ms, top_waiters, top_holders}]`.
- **Sandbox constraints:** none for the breakpoint path; timestamps need monotonic clock reads in the tracer only.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [perf-lock(1)](https://man7.org/linux/man-pages/man1/perf-lock.1.html), [mutrace](http://0pointer.de/blog/projects/mutrace.html).

### C-CON-18 LBR "how did I get here" branch history

- **What:** At a crash or breakpoint, show the last 16-32 taken branches of that thread (from -> to with symbols), so the agent sees the path into a bad state without reverse execution.
- **Mechanism:** Intel LBR through `perf_event_open` with `PERF_SAMPLE_BRANCH_STACK` and `branch_sample_type = USER | ANY` (or `CALL_STACK` for LBR call-stack mode). Branch records are captured on PMU overflow, not at a ptrace stop, so options are: sample branches at a high rate and keep the newest record per thread, or snapshot through `bpf_get_branch_snapshot()` from a uprobe at the stop site (kernel 5.16+, needs BPF privileges). AMD Zen 4 has LbrExtV2 (Linux patches 2022, entry count from CPUID) ([LKML](https://lore.kernel.org/lkml/cover.1660211399.git.sandipan.das@amd.com/T/)); Arm v9.2 has BRBE (arm64 support merged 2025, release unverified) ([LWN](https://lwn.net/Articles/1016791/)). Probed: on this WSL2 host LBR sampling works, 32 entries per sample, correct addresses.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** `perf record -b`, gdb `record btrace bts` (instructions only, no data) ([gdb Process Record](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Process-Record-and-Replay.html)), WinDbg none; no agent debugger.
- **Unblocks bugs:** wild jumps, corrupted function pointers / vtables (domain 2), "which path set this flag", stripped-binary control flow (domain 6).
- **Agent angle:** stop results gain `branch_history: [{from, from_sym, to, to_sym}]` when enabled; `branch_history {tid}` on demand.
- **Sandbox constraints:** `perf_event_open` in the profile; LBR must be exposed by the hypervisor (Hyper-V `-Perfmon lbr`; present on this WSL2 host); the BPF snapshot route adds CAP_BPF/CAP_PERFMON.
- **Scores:** U=1? D=3 X=3 C=2 -> **P=4.0**
- **Sources:** [perf_event_open(2)](https://man7.org/linux/man-pages/man2/perf_event_open.2.html), [AMD LbrExtV2 series](https://lore.kernel.org/lkml/cover.1660211399.git.sandipan.das@amd.com/T/), [Arm BRBE](https://lwn.net/Articles/1016791/), [Hyper-V perfmon](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/manage/performance-monitoring-hardware), probe (above).

### C-CON-19 Intel PT / CoreSight control-flow trace snapshots

- **What:** A complete, cheap control-flow history of the last few milliseconds per thread (every branch, call and return, with timing), snapshotted when a breakpoint or fault fires; decoded to a call timeline or instruction trace.
- **Mechanism:** Intel PT via `perf_event_open` on the `intel_pt` PMU with an AUX ring in snapshot mode (`perf record -e intel_pt// -S`, snapshot on signal), decoded with libipt or `perf script --itrace`. Broadwell or later ([perf-intel-pt(1)](https://man7.org/linux/man-pages/man1/perf-intel-pt.1.html)) and Linux 4.1+ for the kernel side ([libipt howto](https://github.com/intel/libipt/blob/master/doc/howto_capture.md)); data rates are "hundreds of megabytes per second per core" and decoding is two-three orders of magnitude slower than collection ([perf-intel-pt(1)](https://man7.org/linux/man-pages/man1/perf-intel-pt.1.html)). magic-trace uses exactly this with 2%-10% overhead, ~40 ns resolution and ~10 ms of history, Skylake+, and "VMs are mostly not supported" ([magic-trace](https://github.com/janestreet/magic-trace)). `PTWRITE` can log values too. Arm: CoreSight ETM/ETE through `perf -e cs_etm//`.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb `record btrace pt` (limited reverse stepping, no data), lldb `trace` plugin for Intel PT, perf, magic-trace, Intel VTune; Undo/rr do not use PT. No agent debugger.
- **Unblocks bugs:** rare paths before a crash, latency outliers (magic-trace's use case), control-flow hijack forensics.
- **Agent angle:** `trace_snapshot {threads, window_ms}` returning a compact call timeline (enter/exit with ns), plus `find_in_trace {symbol}`.
- **Sandbox constraints:** not available on this host's Docker Desktop (no `intel_pt` PMU, probed). Hyper-V guests need `-Perfmon ipt,pmu` and PT2GPA hardware; bare-metal Linux Docker or KVM with PT passthrough required. AMD has no PT equivalent.
- **Scores:** U=1? D=3 X=2 C=3 -> **P=2.3**
- **Sources:** [perf-intel-pt(1)](https://man7.org/linux/man-pages/man1/perf-intel-pt.1.html), [libipt capture howto](https://github.com/intel/libipt/blob/master/doc/howto_capture.md), [magic-trace](https://github.com/janestreet/magic-trace), [lldb Intel PT](https://lldb.llvm.org/use/intel_pt.html), [gdb Process Record](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Process-Record-and-Replay.html).

### C-CON-20 rr as a record/replay backend inside the sandbox

- **What:** Record a failing run with rr inside the sandbox (optionally with chaos mode), then replay it deterministically as many times as needed, with Petard's tools working on the replay.
- **Mechanism:** rr records with ptrace and an in-process seccomp-bpf syscall buffer, runs one thread at a time, times asynchronous events with the retired-conditional-branch counter, and checkpoints by `fork` (typically under 10 ms) for reverse execution; recording slowdown below 2x except `make` (7.85x) in the paper's benchmarks ([rr paper, arXiv 1705.05937](https://ar5iv.labs.arxiv.org/html/1705.05937)). Replay is exposed as a gdbserver (gdb remote serial protocol), so Petard needs an RSP client mode and must not ptrace the replay itself. rr cannot attach to an already-running untraced process: it records from launch (its "attach" is `rr replay -p` inside a trace) ([Firefox rr docs](https://firefox-source-docs.mozilla.org/contributing/debugging/debugging_firefox_with_rr.html)). Parallel programs run at single-core speed; processes sharing memory with unrecorded processes are a problem ([rr-project.org](https://rr-project.org/)).
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 4, 5.
- **Who has it:** rr (+ gdb), Pernosco (rr-based), Undo UDB (own engine, no perf counters), WinDbg TTD (Windows). rr already has MCP wrappers (`rr-mcp`, `karellen-rr-mcp` on PyPI), so plain "rr over MCP" is not unique; Petard's angle is rr inside its sandbox with evidence linking.
- **Unblocks bugs:** every hard-to-reproduce bug once captured; flaky tests (with chaos).
- **Agent angle:** `launch {record:"rr", chaos:true}` -> trace id; `replay {trace}` switches the session into replay mode where `continue`/`step`/breakpoints/`read_memory` go over RSP, plus C-CON-21 reverse tools. Trace ids are stored on the revision (C-CON-23).
- **Sandbox constraints:** needs `perf_event_open` (and the syscalls rr itself uses: `personality`, `sched_setaffinity`, `rt_sigtimedwait`, `memfd_create`, ...) in the profile; rr's wiki prescribes `--cap-add=SYS_PTRACE --security-opt seccomp=unconfined` and notes nobody has produced a narrower profile ([rr wiki Docker](https://github.com/rr-debugger/rr/wiki/Docker)) - a narrow profile is work Petard would own. `perf_event_paranoid` must be <= 1 on kernels before 6.10, <= 2 with rr 5.9.0+ on 6.10+ ([rr wiki Building and Installing](https://github.com/rr-debugger/rr/wiki/Building-And-Installing)); this Docker Desktop VM is 6.6 with paranoid 2, so it needs a VM-level sysctl change (or a Docker Desktop kernel >= 6.10). Counters present (probed); CPUID faulting absent (probed). rr is not in the image. `/tmp` is already exec (rr wiki requires that for some replays). Firecracker: needs PMU passthrough (unverified).
- **Scores:** U=2? D=3 X=1 C=3 -> **P=2.7**
- **Sources:** [rr paper](https://ar5iv.labs.arxiv.org/html/1705.05937), [rr-project.org](https://rr-project.org/), [rr wiki Docker](https://github.com/rr-debugger/rr/wiki/Docker), [rr wiki Building and Installing](https://github.com/rr-debugger/rr/wiki/Building-And-Installing), [rr#2506 WSL2](https://github.com/rr-debugger/rr/issues/2506), [rr-mcp](https://pypi.org/project/rr-mcp/), [karellen-rr-mcp](https://pypi.org/project/karellen-rr-mcp/).

### C-CON-21 Reverse execution primitives in Petard tools

- **What:** `reverse_continue` (back to the previous breakpoint / watchpoint hit), `reverse_step`, `reverse_finish`, and "run back to the last write of this address" as first-class MCP tools.
- **Mechanism:** Over rr (C-CON-20) via RSP `bc`/`bs` packets, or Undo's engine. A live-only approximation without recording: fork-based checkpoints (C-EXE-04) give "go back to checkpoint, re-run forward to the last hit" when the program is deterministic between checkpoint and stop (single thread or pinned, C-CON-13). gdb `record full` is software single-step recording, 200,000 instructions by default and no non-stop support ([gdb Process Record](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Process-Record-and-Replay.html)); too slow for real programs.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** rr + gdb, Undo UDB (its MCP server exposes reverse navigation and "last value change", deliberately no breakpoints and no forward `continue` ([Undo: How Undo AI works](https://docs.undo.io/HowUndoAIWorks.html))), WinDbg TTD (`g-`, `t-`, `p-`), gdb `record`.
- **Unblocks bugs:** memory corruption whose writer is long gone, state bugs where the symptom appears far after the cause.
- **Agent angle:** the same tool names in live and replay sessions with a `direction` flag; the agent cannot write memory in replay (TTD and rr both refuse), so the "prove in memory" step moves to a live re-run seeded from the replay's findings.
- **Sandbox constraints:** inherits C-CON-20.
- **Scores:** U=2? D=3 X=2 C=3 -> **P=3.0**
- **Sources:** [gdb Reverse Execution](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Reverse-Execution.html), [Undo AI](https://docs.undo.io/HowUndoAIWorks.html), [TTD overview](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-overview).

### C-CON-22 Time-travel dataflow queries ("where was this value written")

- **What:** Queries over a whole recorded execution: every write to this address with time and thread, every call to this function with arguments and return value, the chain of copies that produced this value.
- **Mechanism:** Index a recording (rr trace or own) into a database of memory writes and calls. WinDbg TTD offers `@$cursession.TTD.Memory(start, end, "rwec")` and `TTD.Calls("module!fn")` with LINQ `Where/OrderBy/GroupBy`, plus `PrevMemoryAccess` / `NextMemoryAccess` ([TTD objects](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-object-model)); TTD costs about 10x-20x at record time and index files are about twice the trace size ([TTD overview](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-overview)). Pernosco tracks "data values back to their sources, across multiple copy steps and shared memory" and precomputes states so "shifting time is instantaneous" ([Pernosco overview](https://pernos.co/about/overview/)). Undo's MCP "last value change" can be chained to walk a value back ([Undo AI](https://docs.undo.io/HowUndoAIWorks.html)).
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 4, 6.
- **Who has it:** Pernosco (rr-based, hosted or on-prem), WinDbg TTD (Windows), Undo (last value change, logging of every call). No open-source Linux equivalent of the TTD query model found.
- **Unblocks bugs:** use-after-free and corruption root cause, "who set this flag", multi-hop dataflow bugs (the unbound `ev_io_next == ev` self-loop is a "who wrote this pointer" question).
- **Agent angle:** `query_history {kind:"writes"|"reads"|"calls", addr|symbol, range, where}` returning rows with time positions the agent can `seek` to; a short dataflow chain is perfect review evidence.
- **Sandbox constraints:** inherits C-CON-20; index storage under `/workspace` (trace sizes in GB for minutes of recording, per TTD's guidance).
- **Scores:** U=2? D=3 X=2 C=3 -> **P=3.0**
- **Sources:** [TTD object model](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-object-model), [TTD overview](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-overview), [Pernosco overview](https://pernos.co/about/overview/), [Undo AI](https://docs.undo.io/HowUndoAIWorks.html).

### C-CON-23 Recording and schedule provenance attached to review revisions

- **What:** A revision's evidence says exactly how a concurrency claim was established: the recording or trace id, the seed / schedule script, the repro rate before and after, counters before and after, and the census or race witness, all re-runnable by a reviewer.
- **Mechanism:** Typed evidence instead of free-form `record_trace.events`: `Schedule` (C-CON-05 script, C-CON-11 seed), `ReproRate` (C-CON-12), `Counters` (C-CON-14), `Recording` (C-CON-20 trace id + time position), stamped with the tree hash the way `record_test` already is.
- **Petard today:** Partial - `record_trace` stores agent-written events (`ir.rs:883-927`) and `project` has `resolution.before_after` (`mcp.rs:558`); nothing is machine-produced or re-runnable.
- **Domains:** 3, 4, 5.
- **Who has it:** Pernosco and TTD share a recording and a time position with colleagues; no tool ties them to an approval gate.
- **Unblocks bugs:** none directly; makes concurrency fixes reviewable in regulated settings.
- **Agent angle:** tools in C-CON-05/11/12/14/20 emit their evidence node automatically and return its id for `project.evidence_node_ids`.
- **Sandbox constraints:** storage only.
- **Scores:** U=0? D=2 X=2 C=1 -> **P=4.0** (X=2, not 3: Pernosco and TTD already share recordings and time positions; the human approval gate is Petard-wide, not this entry's)
- **Sources:** [TTD overview, sharing traces](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-overview), [Pernosco overview](https://pernos.co/about/overview/).

### C-CON-24 Ordered cross-thread event timeline for logged hits

- **What:** The full ordered list of logged hits across threads with monotonic timestamps, exportable and filterable, so "T1 read at #41, T2 wrote at #42, T1 used the stale value at #43" is visible directly.
- **Mechanism:** The hit ring already stores a global sequence `n`, `tid`, `pc`, old/new bytes for the last 200 hits (`debug.rs:81`, `1273-1280`); add `CLOCK_MONOTONIC` ns at the stop, optional captured registers / loads per breakpoint (`capture: ["rdi", "*(u64)(rdi+8)"]`), a larger configurable ring, and paging in `hit_summary` (today only 10 recent are returned). Order is the order the tracer handled the stops; a hit held while other threads were being stopped (`threads.rs:25-26`) is logged when it is reported, so two hits that raced inside one all-stop round can appear swapped. Timestamps taken at `waitpid` return would expose that.
- **Petard today:** Partial - sequence and tid exist, timestamps and captures do not, output is capped at 10.
- **Domains:** 1, 3, 5.
- **Who has it:** gdb `dprintf`, Undo "logging" of every call with arguments ([Undo AI](https://docs.undo.io/HowUndoAIWorks.html)), TTD call queries; Lightrun-style log points.
- **Unblocks bugs:** order violations and races where the interleaving itself is the evidence.
- **Agent angle:** `hit_log {since_n, limit, tid, breakpoint_id}` returning rows `{n, t_ns, tid, at, captures}`; can be attached as a `Trace` node.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=2 X=1 C=1 -> **P=7.0**
- **Sources:** [gdb Dynamic Printf](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Dynamic-Printf.html), [Undo AI](https://docs.undo.io/HowUndoAIWorks.html).

### C-CON-25 Systematic concurrency test runners as evidence (Loom, Shuttle, Coyote)

- **What:** When the project has model-checked concurrency tests, run them in the sandbox and store the result (with the failing schedule) as evidence next to the live investigation.
- **Mechanism:** Loom runs a test many times "permuting the possible concurrent executions ... under the C11 memory model" and needs `--cfg loom` and loom's own sync types; it does not explore some C11 behaviours such as load buffering ([Loom](https://github.com/tokio-rs/loom)). Coyote rewrites .NET binaries to control scheduling and emits reproducible traces ([Coyote](https://microsoft.github.io/coyote/)). These are test-time tools, not live-process tools; Petard only runs them and records `Test` nodes.
- **Petard today:** Missing as a profile; the agent can run them through the workspace build tools and `record_test`.
- **Domains:** 1, 5.
- **Who has it:** the tools themselves; CI systems.
- **Unblocks bugs:** atomics / memory-ordering bugs in Rust and .NET code.
- **Agent angle:** a toolchain profile (`cargo test` with `RUSTFLAGS=--cfg loom`) whose failure output (the schedule) is parsed into the `Test` node.
- **Sandbox constraints:** none beyond build time.
- **Scores:** U=0? D=1 X=0 C=1 -> **P=1.0**
- **Sources:** [Loom](https://github.com/tokio-rs/loom), [Coyote](https://microsoft.github.io/coyote/).

### C-CON-26 Non-stop mode

- **What:** Inspect one stopped thread while the other threads keep running, for services with watchdogs, heartbeats or timeouts that break when the whole process freezes.
- **Mechanism:** gdb non-stop: only the reporting thread stops, `continue` affects the current thread, `continue -a` / `interrupt -a` act on all; the mode is chosen at start and some targets fall back to all-stop ([gdb Non-Stop Mode](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Non_002dStop-Mode.html)). In Petard it means breaking the invariant that every task is stopped between tool calls (`threads.rs:4-11`), memory reads racing with running threads, software-breakpoint re-arm while others execute (needs displaced stepping or hardware breakpoints), and an async event stream to the agent.
- **Petard today:** Missing - all-stop by design.
- **Domains:** 3, 5.
- **Who has it:** gdb (native Linux, gdbserver), lldb (partial), WinDbg no.
- **Unblocks bugs:** heartbeat-sensitive distributed services, real-time loops; most bugs in the target domains are fine with all-stop + C-CON-03.
- **Agent angle:** probably not worth it before C-CON-03 and C-CON-06, which give most of the value with the all-stop core intact.
- **Sandbox constraints:** none.
- **Scores:** U=1? D=2 X=1 C=3 -> **P=1.7**
- **Sources:** [gdb Non-Stop Mode](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Non_002dStop-Mode.html).

### C-CON-27 Low-probe-effect logging (no all-stop per logged hit)

- **What:** Logging breakpoints and watchpoints that record a hit without stopping every other thread, so observing a race does not serialise the program and make the race disappear.
- **Mechanism:** Three options: (a) stop only the hitting thread for log-only breakpoints (requires per-thread resume, C-CON-03, and per-thread step-off of the `int3`); (b) out-of-line probes: patch a jump to a trampoline that writes a record to a shared ring and continues, rr's syscallbuf and Undo's JIT are the precedent (big effort); (c) kernel uprobes via perf (`PERF_TYPE_TRACEPOINT` on a uprobe needs tracefs / privileges). Today each logged hit is a full all-stop round with polling waits of up to 5 ms (`debug.rs:836-892`, `2915-2946`); the unbound investigation measured breakpoints on every `epoll_ctl` stretching TCP probes to 4.3 s.
- **Petard today:** Missing.
- **Domains:** 1, 3, 5, 6.
- **Who has it:** dynamic instrumentation tools (Frida, DynamoRIO, uprobes/bpftrace); Undo logging (in-engine); gdb dprintf has the same all-stop cost.
- **Unblocks bugs:** races that vanish under the debugger; high-frequency logging on servers (unbound).
- **Agent angle:** invisible to the agent except that `action: log` gets cheap; report measured per-hit overhead in `hit_summary` so the agent knows its probe effect.
- **Sandbox constraints:** (a) none; (c) needs tracefs and perf privileges, not recommended.
- **Scores:** U=2? D=3 X=2 C=3 -> **P=3.0**
- **Sources:** [uprobe tracer](https://docs.kernel.org/trace/uprobetracer.html), [rr paper (syscall buffering)](https://ar5iv.labs.arxiv.org/html/1705.05937), unbound STATUS notes.

## Recommended order

1. **Cheap ptrace-only wins (no sandbox change):** C-CON-01 census, C-CON-24 timeline, C-CON-12 repro loop, C-CON-03 per-thread control, C-CON-04 thread-scoped breakpoints, C-CON-16 off-CPU `/proc` stats. Together they let an agent prove a deadlock or a race order with evidence today's tools cannot produce in one call.
2. **One profile change (`perf_event_open`, `sched_setaffinity`, `personality`):** C-CON-13 determinism, C-CON-14 counters with before/after, C-CON-15 sampling, C-CON-18 LBR. All probed to work on this Docker Desktop host once the syscall is allowed.
3. **Schedule control built on 1:** C-CON-05 interleaving scripts, C-CON-06 window widening, C-CON-11 chaos/PCT, C-CON-07 lockset witness, C-CON-08 lock-order graph.
4. **Record/replay (biggest gap, biggest cost):** C-CON-20 rr backend with an RSP client, then C-CON-21 reverse tools and C-CON-22 dataflow queries. Decide first whether the Docker Desktop VM's `perf_event_paranoid` can be lowered for users, or require a Docker Desktop kernel >= 6.10 (rr 5.9.0+ works at paranoid 2 there, per the rr wiki).
5. **Hardware tracing:** C-CON-19 Intel PT only where bare-metal or PT-enabled VMs exist; not on Docker Desktop.

## Open questions

- Why `PTRACE_ATTACH` returns EPERM under `seccomp/ptrace.json` while `PTRACE_TRACEME` works (probed in a fresh container and inside the running `petard-control`). Owned by 01-execution-os, but it blocks attaching rr-free analysis to running services.
- Whether `rr record` runs in a Docker Desktop container on this host with a narrowed profile and paranoid 2 (`rr record -n` is said to work without the paranoid change, slowly). Not tested: rr is not in the image and nothing was downloaded for this research.
- Firecracker guest PMU / LBR availability (no source found).
