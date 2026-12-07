# MCP tool schemas (Phase 4)

Authoritative runtime schemas come from `tools/list` on the control process. This page mirrors them for humans.

Framing: newline-delimited JSON-RPC 2.0 over TCP `7400` (or `--transport stdio`).

## launch / attach / stop / continue / step / detach / reset

Same as prior phases. `launch` may keep prior targets (Phase 3). Soft-BP `continue` still steps past `int3` (write `0xCC` in prose) before re-arm.

`continue` resumes by itself past `action: "log"` hits and false conditions. It hands back after 100,000 such hits or 120 s with `stop_reason.kind = "log_limit"`. That stop is not a breakpoint hit: `breakpoint_id` is `null` and there is no `watch`, and `logged` carries `cap` (`"hits"` or `"time"`) and `last_resumed_breakpoint_id`. Call `continue` again to keep going.

When it resumed past such hits, or the hit it stops on also logged, `stop_reason.logged` carries `logged_hits` and `condition_false_hits`. `logged_hits` counts the `hit_log` rows this `continue` wrote: one per `log` id whose condition held at each hit, so two `log` ids at one address add 2 per hit, and the rows written on the hit that stops are included. `condition_false_hits` counts the hits it resumed past because no id's condition held. The 100,000 cap counts resumed hits, not rows.

`attach` works only on processes that `petard-control` itself started: under Yama `ptrace_scope=1` (Docker Desktop's VM, Ubuntu hosts) a tracer without `CAP_SYS_PTRACE` may attach only to its descendants, and processes started from the agent's terminal are children of `petard-host`. The EPERM error says so; use `launch` instead.

The EPERM error names Yama only when Yama's rule is what refuses the attach (`ptrace_scope` 1 and not a descendant, 2, or 3, without `CAP_SYS_PTRACE`). Otherwise it names the cause `/proc` shows: the process has exited (a zombie not yet reaped), no such process, a kernel thread, `petard-control` itself, already traced by another pid, a different uid, or else not dumpable or blocked by a seccomp or LSM policy.

A process whose main thread has exited while other threads run on (`pthread_exit` in `main`, common in Go and other runtimes) can still be attached by its pid. The kernel refuses to trace the exited main thread (a zombie until the last thread ends), so `attach` traces every live thread of `/proc/<pid>/task` instead and reports `leader_exited: true` with `current_tid`, the live thread selected. The session keeps the pid as the target's identity; memory, maps and the binary are read through a live thread, and the main thread is never resumed or detached (`list_threads` shows it with `traced: false`). When the last traced thread ends, `continue` reports the process's `exited` / `signaled` with its status, after the `exiting` stop if `stop_at_exit` asks for one. `detach` leaves the threads running. A thread that calls `execve` takes the pid over (the kernel gives the exec'ing thread the leader's pid); the session takes it in as the traced main thread and handles the exec as any thread's exec: breakpoints by symbol are planted again in the new image (`breakpoints_reresolved` / `breakpoints_dropped`).

`attach` waits for each thread's attach SIGSTOP. Signals a thread takes before it (one queued earlier, a lower-numbered signal, a fault) are passed and held for its first resume or its `detach`, never lost: the result lists them in `signals_on_resume` (all threads together) and `signals_on_resume_by_thread` (`[{tid, signals}]`). `exec_during_attach: true` means a thread was attached in the middle of `execve` and the process is in the new image. A SIGCONT sent during the attach discards the queued SIGSTOP; the stop at hand is then taken as the attach stop, with the SIGCONT held for the first resume. A SIGSTOP another process sent that a thread takes as its attach stop (one already pending when the attach queued its own, which merges into it, or one sent after such a SIGCONT) is told from Petard's by its siginfo and held: the first `continue` reports it as a `kind = "signal"` stop without resuming anything, and `detach` keeps it. On a thread taken over from an earlier session (below) it is taken for Petard's and swallowed: there a SIGSTOP from pid 0 may be the start-up stop of a thread born traced. The main thread's attach stop is waited for up to 10 s, another thread's up to 60 s (one in uninterruptible sleep, such as a `vfork` parent, takes it only when the sleep ends). When one does not come in time, `attach` fails and lets go of every thread: those stopped are detached with their held signals, and one still running is detached at its next stop, which a signal it was holding, or a SIGSTOP of Petard's, makes sure comes, so it is never left traced with nobody acting on it. An `attach` of the same process before that stop takes such a thread over (it is still traced by Petard) and waits for its stop as for any other, with the old session's hardware breakpoints and watchpoints disarmed. A hit on one of the old session's software breakpoints that it took before the byte was restored is rewound onto the instruction and dropped; any other trap (the program's own `int3` or `int $3`, a SIGTRAP it sent, a single step of its own with `EFLAGS.TF`) is held for its first resume, as on a fresh attach. The old session's ptrace options are cleared at its first stop: a thread it cloned before then is taken over too, and a process it forked is let go. A thread detached at its next stop is disarmed the same way first, so an old watchpoint never traps it with no tracer left. A live thread that cannot be traced at all (another tracer holds it) fails the attach and every thread is let go: a session never has a live thread untraced, which would die of the first int3 it meets.

Forked children are released untraced with the parent's breakpoints removed from their copy. A vfork child (`vfork`, `posix_spawn`, and glibc's `system`/`popen`, which use it) shares the parent's memory until it execs, so software breakpoints are lifted from that shared memory and re-planted when the parent reports `PTRACE_EVENT_VFORK_DONE`. Other threads of the parent run without software breakpoints for that short window, and a software breakpoint set (or stepped off) while a vfork child is live is planted only when the last vfork child execs or exits. Hardware breakpoints and watchpoints are per thread and stay armed in the parent. An `execve` by any thread ends every in-flight vfork (the kernel kills a thread still waiting on its vfork child), so breakpoints set after the exec are planted at once. Launched and attached targets both trace exec (`PTRACE_O_TRACEEXEC`): the exec is absorbed by `continue`, not reported as a SIGTRAP stop. A `step` (or a breakpoint's step-off) that runs an `execve` absorbs it the same way and stops one instruction into the new image; when a worker thread exec'd, that stop is on the main thread's tid, which the kernel gives the exec'ing thread, and the other threads are gone.

These events are not silent: the next `continue` or `step` result lists fork, vfork and exec in `stop_reason.events`, oldest first, also when that stop is the exit (`stop` without a `stop_reason` puts `events`, `events_dropped` and `threads_created` at the top level of its result). Each row has `kind`, `tid` (the thread that reported it), `at` (`symbol+off` of that thread's pc, just after the syscall in libc; a hex pc when no symbol covers it) and `caller` (the return address of the first frame outside libc, i.e. e.g. the program's call of `fork`. It is given only when that frame's pc is in an executable mapping and a symbol covers it (so a stripped binary gets no `caller`), and is left out when it would equal `at` (a static binary has no separate libc). It is absent for the `vfork` of `system`/`posix_spawn`, which stops inside glibc's `clone`, whose unwind info marks it outermost, and for a plain `vfork()`, since glibc's `vfork` pops its return address before the syscall):

| `kind` | Extra fields |
|---|---|
| `fork` | `child_pid`, released untraced |
| `vfork` | `child_pid`, released untraced (so its own exec is not reported) |
| `exec` | `path` (`/proc/<pid>/exe` after the exec), `former_tid` when a non-leader thread exec'd; no `at` or `caller` |

New threads (clone events) get no row, so a thread pool cannot push fork and exec rows out: `threads_created` counts them and `list_threads` lists them. A stop carries at most 32 rows; later ones are counted by kind in `events_dropped` (`{"fork": 8}`).

An exec replaces the image, and every int3 planted in the old one goes with it, so nothing is restored; the kernel also clears the debug registers. At the exec stop each breakpoint is looked up again or removed (#543):

- A software or hardware breakpoint set by `symbol`, `symbol+off`, `module!symbol` or `file:line` that resolved in the main executable is resolved again in the new main executable (the same binary re-exec'd, or another binary defining that name or line) and planted there under the same id, keeping its condition, action, captures and hit count.
- Everything else is removed: a raw address or register expression (it names nothing in the new image, and the same number may be unrelated code or data there), a watchpoint (the watched data was the old image's), a symbol in a shared library (not mapped yet at the exec stop), a name the new image lacks, and a `symbol+off` that now falls inside an instruction. Set them again after the exec.

The next stop lists both in `stop_reason.breakpoints_reresolved` (`[{id, kind, spec, old_addr_hex, addr, addr_hex, location}]`) and `stop_reason.breakpoints_dropped` (`[{id, kind, addr_hex, spec, reason}]`; `spec` only for symbolic ones). These lists are not capped like `events`. Symbols are read from the new image's mappings, and the hit log starts over (`hit_summary` `started_by: "exec"`; the old image's hits stay readable with `previous: true`).

`continue` takes an optional `timeout_ms` (10 to 600000). Agents should always pass it: without it `continue` waits as long as the target runs, and every other debugger call queues behind it. When the time is up the target gets one SIGSTOP, every thread is stopped (all-stop, breakpoints stay armed) and the call returns `stop_reason.kind = "timeout"` with `tid`, `location`, `timeout_ms`, `elapsed_ms`, `threads` and `thread_summary` (`[{tid, state, pc_location}]` for every thread). A breakpoint or signal that lands at the same moment is reported instead, and the extra SIGSTOP is swallowed on the next resume. If the target does not take the SIGSTOP within 2 s (a task in uninterruptible sleep, e.g. a `vfork` parent), the call returns `kind = "timeout"` with `stopped: false`: the target is still running. If the first stop lands but some threads do not stop within another 2 s, the result lists them in `unstopped_tids` (their `thread_summary` state is the `/proc` state, e.g. `D`). Until those stops are collected, register, step and ptrace tools on the running threads fail with ESRCH. Collect them with `continue {timeout_ms}`, which waits for the outstanding stops (up to `timeout_ms`) and reports `kind = "timeout"` again without resuming, or with `stop`, which waits up to 2 s. `detach` waits up to 2 s too; threads still running then are listed in `detach_pending_tids` and detached at their next stop, with the pending SIGSTOP dropped. When logged or false-condition hits were auto-resumed before the timeout, `logged.cap` is `"timeout"`; whichever of `timeout_ms` and the 120 s logging cap is smaller ends the call.

```json
{ "timeout_ms": 5000 }
```

### ASLR

`launch` runs the target with address randomization off by default, like gdb and lldb: the child sets `ADDR_NO_RANDOMIZE` in its persona (`personality(2)`) before `execve`. The binary, heap, libc and stack bases then repeat from one launch to the next, so an address from an earlier run, a hit log or a review revision still applies (a numeric breakpoint address from run 1 hits in run 2). Pass `aslr: true` to keep randomization on (it clears an inherited `ADDR_NO_RANDOMIZE`).

```json
{ "binary": "build/app", "aslr": true }
```

The result reports the effective state, read from `/proc/<pid>/personality` at the exec stop:

- `aslr_disabled`: `true` or `false`. Also recorded on the IR process node. `attach` reports it too, from the attached process's persona.
- `personality`: the target's persona in hex (`0x40000` with ASLR off).
- `aslr_error`: present only when the effective state is not the requested one, with the refused persona and errno; the same text is added to `warnings`. The launch is not failed. The sandbox seccomp profile allows `personality` only for the exact values 0, 0x8, 0x20000, 0x20008, 0x40000 and the query 0xffffffff, so a tracer that inherited another persona (for example `PER_LINUX32`, 0x8, giving 0x40008) gets EPERM and the target runs with ASLR on.
- `auxv_random`: the 16 `AT_RANDOM` bytes (hex) from the auxiliary vector. They seed the stack canary and glibc's pointer guard and change on every run, with ASLR off too.
- `env_digest`: sha256 of the target's environment (`/proc/<pid>/environ`, entries sorted and NUL-joined). With ASLR off, the initial stack still moves when the environment or arguments change size; equal digests and arguments mean the stack is where it was.

### Sanitizers

LeakSanitizer stops the world with its own ptrace, which fails while Petard is the tracer: an ASan target would end in a fatal LSan error at exit instead of its normal exit. So `launch` defaults `detect_leaks=0` in `ASAN_OPTIONS` and `LSAN_OPTIONS` (the `env` value, else the inherited one). An unset variable becomes `detect_leaks=0`; a value without `detect_leaks` gets `:detect_leaks=0` appended (`abort_on_error=1` becomes `abort_on_error=1:detect_leaks=0`); an explicit `detect_leaks` is kept. The result lists what Petard set or changed in `env_defaults` (also recorded on the IR process node). An explicit `detect_leaks=1` is kept and returns a `warnings` entry, since LSan will fail at exit. The variables are inherited, so ASan children of a harness are covered too. Add `abort_on_error=1` to `ASAN_OPTIONS` to turn an ASan report into a SIGABRT stop (`kind = "signal"`) with the process still live, instead of an exit.

On some kernels (seen with GCC 12 libasan on WSL2 6.6) PIE ASan binaries can crash or hang at startup, with or without Petard; rebuild with `-no-pie` if that happens.

A signal sent to the target (`kill`, `tgkill`, SIGPIPE from a write) stops `continue` with `kind = "signal"`, also when it lands while a thread is being stepped off a breakpoint; the next `continue` delivers it. By default child, timer and window signals (SIGCHLD, SIGWINCH, SIGURG, SIGALRM, SIGPROF, SIGVTALRM, SIGIO, SIGPWR) pass through without a stop, so they cannot be used to wake a running `continue`; `signal_policy` (below) changes which signals stop and which are delivered.

A SIGTRAP the program sends itself (`raise(SIGTRAP)`, `kill`, `pthread_kill`, `sigqueue`: `si_code` `SI_USER`, `SI_TKILL` or `SI_QUEUE`), as JITs and sanitizer or debug hooks do, is the target's own signal: when no breakpoint or watchpoint claims the trap it stops `continue` as `kind = "signal"` with its `siginfo`, and the next resume delivers it to the program's handler (or its default action). Breakpoints (`int3`, `SI_KERNEL`), hardware breakpoints and watchpoints, single-steps and ptrace notifications stay the debugger's and are never delivered.

Every `kind = "signal"` stop carries `siginfo`, read with `PTRACE_GETSIGINFO` when the stop is seen (also for a stop held while another thread was reported): `signo`, `name`, `code` and `code_name` (`SI_USER`, `SI_KERNEL`, `SI_QUEUE`, `SI_TIMER`, `SI_MESGQ`, `SI_ASYNCIO`, `SI_SIGIO`, `SI_TKILL`; per signal `SEGV_MAPERR`, `SEGV_ACCERR`, `SEGV_BNDERR`, `SEGV_PKUERR`, `BUS_ADRALN`, `BUS_ADRERR`, `BUS_OBJERR`, `BUS_MCEERR_*`, `ILL_*`, `FPE_*`, `TRAP_BRKPT`, `TRAP_TRACE`, `TRAP_HWBKPT`, `CLD_*`, ...; absent for a code Linux does not define). `PTRACE_NOTIFY` is not a kernel constant: it names a SIGTRAP the kernel raised for the tracer (for example a `step` that enters a signal handler), whose `code` is the stop's exit code (`SIGTRAP`, `SIGTRAP | 0x80`, `SIGTRAP | event << 8`). SIGSEGV, SIGBUS, SIGILL and SIGFPE with a signal-specific code (`code > 0`, not `SI_KERNEL`) and SIGTRAP `TRAP_BRKPT` / `TRAP_TRACE` / `TRAP_BRANCH` / `TRAP_HWBKPT` add `addr` / `addr_hex` (`si_addr`: the faulting address, e.g. `0x10` for a field read through a NULL pointer). `SI_KERNEL` stops have no `addr`: a general-protection fault (a non-canonical pointer such as `0xdead000000000000`) or the program's own `int3` leave `si_addr` 0, which is not the address involved; use `get_regs` and `disassemble` there. Signals sent by a process (`SI_USER`, `SI_QUEUE`, `SI_TKILL`, `SI_MESGQ`) and `PTRACE_NOTIFY` traps (the tracee itself) add `sender_pid` and `sender_uid`; `SI_TIMER` adds `timer_id`; `SI_QUEUE` and `SI_TIMER` add `value` (`si_value`); a non-zero `si_errno` adds `errno`.

```json
{ "kind": "signal", "signal": "SIGSEGV", "siginfo": { "signo": 11, "name": "SIGSEGV", "code": 1, "code_name": "SEGV_MAPERR", "addr": 16, "addr_hex": "0x10" } }
```

`continue`, `step` and `step_over` take an optional `signal` that decides what happens to the current thread's pending signal (the one its last `signal` stop reported; a SIGTRAP only when the program sent it, see above) when it resumes:

- Absent: `signal_policy` decides: delivered, or dropped for a `pass: false` signal.
- `"deliver"`: the target receives it, a `pass: false` one too (the result then has `signal_action` `{kind: "signal_delivered", policy_pass: false, ...}`).
- `"suppress"`: it is dropped. A fault (SIGSEGV, SIGBUS, SIGILL, SIGFPE) is raised again by the same instruction unless `rip` was moved past it first (`set_regs`), so the usual crash repair is: fix the state or skip the instruction, then `continue {"signal": "suppress"}`.
- A signal name (`"SIGTERM"`, `"TERM"`): that signal is delivered instead, with `si_code = SI_USER` and `si_pid` = Petard's pid (`PTRACE_SETSIGINFO`). SIGTRAP and SIGSTOP are refused.

With `suppress` or a replacement the result carries `signal_action` (`{kind: "signal_suppressed" | "signal_replaced", tid, signo, signal, code, code_name, addr, fault_pc, pc, replacement?}`, where `fault_pc` is RIP at the signal stop, the faulting instruction of a fault, and `pc` is RIP the thread resumes at, after any `set_regs`). If the resume fails before the thread runs, the signal stays pending and nothing is recorded. A suppressed or replaced SIGSEGV, SIGBUS, SIGILL, SIGFPE or SIGABRT is also appended to `signal_events` on the IR process node, so a reviewer sees that a proof relied on dropping it. `suppress` and a replacement are refused when the current thread has nothing pending (for example after `select_thread` to another thread, or at a breakpoint stop).

```json
{ "timeout_ms": 5000, "signal": "suppress" }
```

`detach` takes the same `signal`. Without it, every thread is detached with the signal it holds for its next resume (`PTRACE_DETACH` delivers it), just as `continue` would deliver it, so nothing the target was sent is lost; a `pass: false` signal is dropped, as a resume drops it, unless `signal` is `"deliver"`. That includes a fault: at a `kind = "signal"` SIGSEGV stop a plain `detach` delivers the SIGSEGV and the process dies of it, even if `rip` was moved past the faulting instruction. `detach {"signal": "suppress"}` drops the current thread's signal (move `rip` past a fault first, or it faults again with no tracer and the process dies); a signal name delivers that signal instead, as for `continue`. `signal` acts on the current thread only; every other thread still takes its own held signal, including one whose signal stop was seen but not reported yet (it would have been reported by the next `continue`). The debugger's SIGTRAP stops and Petard's own SIGSTOPs deliver nothing (a SIGTRAP the program sent is delivered, reported or held); a SIGSTOP another process sent (`siginfo.sender_pid` not Petard's), reported or held, is delivered, so a user's job-control stop is kept; at such a reported stop `detach {"signal": "suppress"}` drops it and the process is let go running. A sender outside the target's pid namespace (a host-side `kill -STOP`, a sandbox supervisor) shows as `sender_pid` 0 and counts as another process when Petard shares the target's pid namespace; when Petard runs outside it, its own SIGSTOPs show as pid 0 too, and pid 0 is then taken for Petard's (the user's stop is dropped). A user's SIGSTOP already pending on a thread when Petard sends its own to stop the thread with the others merges with it into one stop; its siginfo is the user's, so it is reported (by that `continue` or the next) and kept as well. If Petard's SIGSTOP came first the user's merges into it and is lost: the kernel keeps one pending SIGSTOP per thread. The result carries `signal_action` as for `continue`.

### signal_policy / send_signal

`signal_policy` reads or changes the active target's stop/pass table (gdb `handle`). With no arguments it only reads. With `signals` (names, with or without `SIG`) and `stop` and/or `pass` it changes those signals, all or none:

```json
{ "signals": ["SIGALRM"], "stop": true }
```

- `stop: true`: `continue` stops with `kind = "signal"`; the next resume delivers the signal (`pass: true`) or drops it (`pass: false`); `continue` / `step` / `detach` `{signal}` decides instead for that stop (`"deliver"` delivers a `pass: false` one).
- `stop: false`: no stop; the signal is passed to the target (`pass: true`) or dropped (`pass: false`). This also holds while a thread is stepped off a breakpoint.

The result has `table` (`[{signal, signo, stop, pass, default, fixed?, note?}]`, every signal), `changes` (`{SIGALRM: {stop, pass}}`, the signals that differ from the defaults) and, after a change, `changed`. SIGKILL (never seen by a tracer), SIGSTOP (Petard's own stop signal) and SIGTRAP (the debugger's own; a program-sent SIGTRAP is always reported and delivered) cannot be changed, and a fault (SIGSEGV, SIGBUS, SIGILL, SIGFPE) cannot be `stop: false, pass: false`, which would make the same instruction fault forever. The table belongs to the target: a new `launch` or `attach` starts from the defaults. The differences from the defaults are kept as `signal_policy` on the IR process node, and each change is appended to its `signal_events` (`{kind: "signal_policy", signals, stop?, pass?}`), so Review sees which signals a proof hid or dropped.

`send_signal` queues a signal for the stopped target, sent from Petard's pid: SIGUSR1 to make it dump state, SIGTERM to exercise shutdown, SIGINT to a REPL. Nothing runs until the next `continue`, which sees it as the policy says: a `stop` signal is reported first (`kind = "signal"`, `siginfo.sender_pid` = Petard's pid), then the following `continue` delivers it (or `continue {"signal": "suppress"}` drops it).

```json
{ "signal": "SIGUSR1", "tid": 4242, "value": 7 }
```

- Without `tid` it is process-directed (`kill`, `SI_USER`): any thread that does not block it takes it, and the stop names that thread. With `tid` (one of the target's threads, see `list_threads`) it goes to that thread (`tgkill`, `SI_TKILL`).
- With `value` it is queued with `SI_QUEUE` and that `si_value` (`rt_tgsigqueueinfo`, or `rt_sigqueueinfo` without `tid`); the stop's `siginfo.value` and the handler's `si_value` show it.
- SIGSTOP is refused (use `stop`; a SIGSTOP of Petard's would confuse its own interrupt accounting), and so is SIGKILL: it ends the target at once with no stop to report and nothing for `continue` to deliver; use `reset`. The target must be stopped (after a timed-out `continue`, collect the stop first).
- The result: `{queued: true, status, next, signal, signo, tid, directed: "thread" | "process", code_name, sender_pid, value, blocked, policy: {stop, pass}}`. `status` is `"queued; delivered on next continue"`, or says the policy drops it or the target's signal mask (`blocked`) holds it pending.

Each sent signal is appended to `signal_events` on the IR process node (`{kind: "signal_sent", signal, signo, tid, code_name, sender_pid, value?}`). `signal_events` keeps the last 64 events (policy changes, sent signals, dropped or replaced faults), the oldest going first, as `forced_returns` does.

A resume hands a thread one signal. When a thread holds two to deliver (a pass-through signal it took while being stepped off a breakpoint, then another one, or the signal its stop reports), the earlier one is queued to that thread again (`tgkill`) rather than lost, and the thread takes it as soon as it resumes. A thread an `attach` gives up on gets the signals it had taken queued again the same way. Limitations of a signal queued again:

- Its siginfo is Petard's (`SI_TKILL`, `sender_pid` = Petard's pid), not the original: a SIGCHLD loses `si_pid`, `si_status` and its `CLD_*` code, and an `SI_QUEUE` signal its `si_value`. The kernel refuses a positive `si_code` (`CLD_*`) from another process, so `rt_tgsigqueueinfo` cannot rebuild them.
- It goes to that thread even when it was sent to the process. The thread is stopped when it is queued and takes it on resume unless it blocks it by then, so it is lost only if the thread exits while still blocking it, where another thread could have taken a process-directed signal.
- A signal a thread took more than once in its attach wait (several sends of one real-time signal) is held, and queued again, once.

### Stop at exit

`launch` and `attach` take `stop_at_exit` (`"process"`, `"threads"` or `"never"`; default `"process"` for `launch`, `"never"` for `attach`), echoed in the result. With `"process"`, when the target ends (`exit`, a raw `exit_group`, `return` from `main`, a fatal signal, or the last thread ending) `continue` stops once more with `kind = "exiting"`, the `tid` of the thread that ended it, and `exit_code` (masked to 8 bits, as the parent sees it) or `signal` (`"SIGABRT"`). A thread that ends alone (`pthread_exit`, the main thread's too), threads killed by another thread's `exit_group`, and threads an `execve` replaces never make this stop. A `step` that runs `exit_group` reports it too. The process is still there: `get_regs`, `backtrace`, `read_memory`, `frame_locals`, `list_threads` and `hit_summary` work, and the stop pc is inside the exit path (`_exit` <- `exit` <- caller). The exit cannot be cancelled, so `write_memory`, `set_regs` and `force_return` are refused there with an error saying so (breakpoints can still be set and removed), and `atexit` handlers and destructors have already run: set a breakpoint on `exit` to stop before them. The next `continue` (or `step`) lets the exit finish and reports `exited` / `signaled` as before. Other threads ending with the process do not add stops. `"threads"` also stops whenever a single thread ends by itself (`pthread_exit`) or by the fatal signal that ends the process, as `kind = "thread_exiting"` with that `tid` (one seen while the other threads are being stopped is held and reported next); threads killed by another thread's `exit_group` still make no stop, even the last one to go. `step` from there reports `thread_exited`, except on the main thread, where it continues. At a `thread_exiting` stop `set_regs` and `force_return` on that thread are refused; `write_memory` still works, since the other threads live on. `reset` and `detach` work at either stop; a detached process finishes its exit with its own status. `exit_group` and `exit` are recognised in the ABI the thread called them with: an ia32 (`-m32`) target, or a 64-bit one using `int 0x80`, ends the process with `exit_group` 252, not 231. The exiting stop records `final_state` (`tid`, `pc`, `exit_code`, `signal`) on the IR process node, kept after the exit. A fatal signal is first reported as `kind = "signal"`, then as `exiting`, then as `signaled`. A SIGKILL from outside (which no stop can show first) while the target is stopped is picked up by the next `continue` or `step`: `exiting` with `signal: "SIGKILL"` and then `signaled` under `"process"` and `"threads"` (plus a `thread_exiting` stop per other thread under `"threads"`), `signaled` at once under `"never"`.

## set_breakpoint / remove_breakpoint / breakpoint_limits

```json
{ "addr": 4198400, "kind": "software" }
```

```json
{ "addr": 4198400, "kind": "hardware" }
```

- `software` (default): plant `int3`.
- `hardware`: use an x86_64 DR0..DR3 slot (max **4**). Fails with a clear limit error when full.
- Go functions: a breakpoint on a bare Go function name (`main.main`, `pkg.(*T).Method`) is planted right after the function's stack check (`cmp rsp|r12,[r14+0x10]; jbe` to a call of `runtime.morestack*`), only when the entry is exactly that check. A goroutine whose stack must grow, or that is preempted at the check, runs the function again from its first instruction, so a breakpoint on the entry would stop twice for one call; past the `jbe` each call stops once. Nothing before that point writes `rsp` or memory: the frame is still the entry's (`*(u64)$rsp` is the return address, the arguments are in their registers, `frame_locals` withholds stack slots as in a prologue), and `force_return` pops it exactly, as at an entry, although Go binaries have no `.eh_frame`; also with a breakpoint on `name+0`, whose `int3` is read as the original byte when the check is matched (`backtrace` and `frame_locals` unwind the same way). The result then carries `function_entry_hex` (the entry) and `placement`. A Go function without the check (an optimized leaf, `//go:nosplit`) stays at its entry, as do `name+0`, `file:line`, numeric addresses, and C, C++ and Go assembly functions. Go before 1.17 (no `g` in r14) is not recognized and stays at the entry. An `exec` re-resolves such a breakpoint the same way.
- Instruction boundaries: when a sized function symbol covers `addr` (functions up to 64 KiB), symbol starts and DWARF line-table rows count as instruction starts (so `symbol` and `file:line` addresses are never refused); other addresses are decoded from the nearest such start below them, with planted breakpoints masked. A raw address after data embedded in `.text`, with no symbol or line-table row between them, can still be reported as inside an instruction; check it with `disassemble` and pass `force: true`. A `software` breakpoint inside an instruction is refused, naming the containing instruction and the nearest boundaries, because its `int3` would corrupt that instruction; `force: true` plants it anyway (the result carries a `warning`). A `hardware` breakpoint there is planted with a `warning`, since a DR execute breakpoint inside an instruction never fires. Without a sized symbol (JIT code, stripped binaries) the check is skipped and the result says `boundary_check: "skipped: ..."`.
- Several `software` breakpoints at one address (for example `tick` and its numeric address) share one planted `int3` and its original byte. The later ones' results carry `shares_site_with: [ids]` and a `note`. Each hit raises the `hit_count` of every id there, including ids whose condition is false at that hit: `hit_count` counts raw hits of the address, as for a single id. Every id's `condition` and `action` are evaluated: each `log` id whose condition holds logs the hit, and the process stops if any stopping id's condition holds. The stop reports the lowest such id as `breakpoint_id` and the others in `also_hit`. Removing one id keeps the `int3` (and any pending step-off or held trap) for the rest; removing the last restores the original byte.
- A `hardware` and a `software` breakpoint at one address both work. The DR execute breakpoint fires first, before the instruction runs; that stop also takes the `int3` hit, so each pass through the address is one stop and raises the `hit_count` of every id there by one. Every id's `condition` and `action` are evaluated as at a shared software site: the stop reports the lowest stopping id as `breakpoint_id` (with `kind` `hardware_breakpoint` or `breakpoint` to match it) and the others in `also_hit`. The step off the restored instruction runs with that DR slot masked on the stepping thread, so the trip is not reported again. A software breakpoint set at the address a thread is already stopped on by the hardware one fires when that thread resumes.
- A `SIGSEGV`, `SIGBUS` or `SIGILL` stop whose faulting instruction contains a planted software breakpoint (not at its first byte) carries `note` naming that breakpoint id.
- An instruction under a software breakpoint that faults (`SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`) when `continue` or `step` moves off the breakpoint is reported as a `signal` stop at that instruction, with the target alive. The breakpoint stays restored until the next `continue` or `step`, which runs the instruction with the signal delivered and then re-plants `int3`. If the signal ends the process (also from a worker thread), that resume reports `signaled`. A pass-through signal (`SIGCHLD`, ...) taken by the faulting step-off is delivered after the fault. The step-off belongs to the thread that hit the breakpoint: a `step` requested on another thread first moves that thread off the breakpoint, and if it faults, the `step` returns that thread's `signal` stop instead and makes it the current thread.
- Signals that arrive while `continue` or `step` moves a thread off a software breakpoint never make it report that hit again. The first one pending is taken as before (reported, passed or dropped by `signal_policy`); for the retry, every signal the instruction cannot raise itself (all but its fault, SIGTRAP, SIGSYS, and the unblockable SIGKILL and SIGSTOP) is blocked on that thread for that one instruction, so a timer firing faster than a ptrace round trip (`setitimer` at 35 µs) cannot keep the instruction from running. Signals that arrive meanwhile stay pending with their own siginfo and are taken on the next resume; the thread's own mask is restored right after the step. A `syscall`, `sysenter` or `int 0x80` under the breakpoint is stepped off only up to its syscall-entry stop (`PTRACE_SYSCALL`), so the step-off never waits inside the call: a blocking `read` no longer holds `continue` (and the other, stopped threads) until it returns. Its retry blocks the same signals, and SIGTRAP and SIGSYS too, up to that stop; the thread's own mask is back before the call runs, so the call runs under it (an `rt_sigprocmask` it makes stands) and whatever is pending interrupts it at once (`EINTR`, or a restart) or is taken when it returns, as a signal arriving just after the call entered would be. The signal the first attempt took is not held or delivered later: it is handed back to the kernel with its own siginfo (sender, `si_code`, value; injected while blocked, it is queued again as it was) and is taken, and reported if `signal_policy` stops on it, from its own stop after the call entered, once. So a one-shot `SIGALRM` pending at the stop on a blocking `read`'s `syscall` interrupts that `read` and `continue` returns, and a 50 µs `ITIMER_REAL` no longer makes a `syscall` breakpoint report one call many times. A `step` from that stop goes on through the call and ends past the instruction, as a step over a `syscall` does (a signal pending there interrupts the call and is reported on the next resume). A call the kernel restarts (`SA_RESTART`, or no handler: a `continue` timeout or another thread's stop interrupting a blocking call) runs its instruction again from the breakpoint and reports that hit again, as each execution of the instruction does. Signals the unblocked retries took beyond the one delivered first are queued to the thread again with their sender and value, as `SI_QUEUE` when they were `SI_USER` or `SI_TKILL` (a kernel code such as `CLD_*` or `SI_KERNEL` falls back to Petard's `SI_TKILL`). A `SIGSTOP` another process sends meanwhile is reported as that process's stop (and kept by `detach`), the step still completed. When the instruction faults while a signal to report is held, the fault is reported with its own siginfo; on the next resume the held signal is queued to the thread again with its sender and value (as `SI_QUEUE` when it was `SI_USER` or `SI_TKILL`), so it is reported and its handler runs once, nested in the fault's handler.
- The instruction under a software breakpoint can itself meet a data watchpoint's condition (for example `push rbp` at a function entry with `watch_write` on `[rsp-8]`). The `continue` or `step` that moves off the breakpoint then reports that `watchpoint` stop (with `pc_after` the address after that instruction and its `old_hex`/`new_hex`) instead of running on. The step-off is complete at that stop and `int3` is planted again, so the next `continue` runs on normally and the breakpoint fires on the next pass. With a `hardware` breakpoint at the same address, the step-off's watchpoint hit is reported the same way.
- One instruction can hit several data watchpoints at once (a 16-byte `movaps` store over two watched fields, or overlapping watches). That is one stop, plain or from a breakpoint's step-off, and it raises the `hit_count` of every watchpoint it hit, each one's `old_hex`/`new_hex` tracked on its own. Every id's `condition` and `action` are evaluated as at a shared breakpoint site: each `log` id whose condition holds writes its own `hit_log` row (with its own bytes), and when no id would stop, `continue` resumes. Otherwise the stop reports the lowest stopping id as `breakpoint_id` with its detail in `watch`, the other stopping ids in `also_hit`, and, when more than one watchpoint stops, `watches`: the `watch` detail of each of them, lowest id first. A `step` reports every watchpoint the step hit this way, without evaluating conditions, as for a single watchpoint; when the same step also lands on an armed software breakpoint, that site's stopping ids join `also_hit` too (sorted).
- A `hardware` execute breakpoint on the instruction right after a watched access (the `ret` after the store) trips in the same trap as the watchpoint: DR6 names both slots and the kernel sets RF, so it never fires there by itself. That trap takes its hit too: it raises the breakpoint's `hit_count`, and a `software` breakpoint at that address is merged as at a hardware breakpoint's own stop (counted once, its step-off pending). Under `continue` every id's `condition` and `action` are evaluated together with the watchpoints': the stop reports the lowest stopping id as `breakpoint_id` (with `kind` `watchpoint`, `hardware_breakpoint` or `breakpoint` to match it), the others in `also_hit`, and `watch`/`watches` for the stopping watchpoints. When only the breakpoint stops, `watch` is left out; when none stops, `continue` resumes. A `step` over the store is different: its single-step trap names the watchpoint alone and leaves RF clear, so the step reports the watchpoint and the hardware breakpoint fires on the next resume, counted once. The same goes for `continue` from a `software` breakpoint on the store itself: its step-off is a single-step, so each pass is three stops (the software breakpoint, the watchpoint, then the hardware breakpoint), each counted once.
- A `step` that lands on an armed software breakpoint (RIP on the site, before its instruction runs) is a hit of that breakpoint, as in gdb and lldb. This covers a plain step (the `call` into a function with a breakpoint on its entry), the step off a breakpoint onto the next armed site (breakpoints on `tick` and `tick+1`), a step from a signal stop into a handler with a breakpoint on its entry, and the step over a `syscall`, whatever the trap's `si_code`. The hit raises the `hit_count` of every id there once and is reported as `kind: "breakpoint"` at the site, with no rewind (RIP is already on it). Every id's `condition` and `action` are evaluated as for a hit under `continue`: when no id would stop (false conditions, `log` actions, whose rows are written), the step is reported as a plain step (`kind: "signal"`, `SIGTRAP`) with `logged`, the hit still counted. With a `hardware` breakpoint there too, that is its hit as well (one per id, reported as a hardware stop on that site is), and the thread's RF flag is set, as the CPU leaves it after that breakpoint's own trap, so the instruction runs without tripping it again even if the software ids are removed first. When the same step also met a data watchpoint's condition (a `call` writing a watched return-address slot), the `watchpoint` stop is reported with the site's stopping ids in `also_hit`, the hit counted. Either way the site's original byte is restored and its step-off is pending, as after an `int3` hit: the next `step` or `continue` runs the instruction exactly once and plants `int3` again, without counting the hit a second time. Only an `int3` trap (`si_code` `SI_KERNEL`) is rewound one byte: a single-step (`TRAP_TRACE`, DR6.BS) that ends one byte past a site, after running the original instruction restored under RIP, and a `SIGTRAP` the program sent itself are never taken for an `int3` hit. A `step` onto a hardware execute breakpoint alone is unchanged: it reports a step, and the breakpoint fires when the thread resumes.
- `breakpoint_limits` reports soft used vs hardware limit/used/remaining/slots.
- Multi-threaded targets: other threads that hit the same `int3` while the first hit was being reported keep that hit and report it on the next `continue`. Removing a software breakpoint rewinds those threads onto the restored instruction and drops their pending hit, so they resume cleanly instead of one byte into it; the result lists them in `rewound_threads`. `detach` rewinds them the same way, and `step` on a thread holding a hit reports that hit first. Removing a hardware breakpoint or watchpoint drops other threads' pending hits from its debug-register slot (`dropped_held_stops`).
- `condition` is checked for grammar and register names when planted; loads are only performed at hits, so `*(u16)(rdi+16) != 128` is accepted on a function entry even while `rdi` is not a pointer. The check does not tell whether a condition can ever hold: `*(u64)rdi == *(u64)rdi + 1` is accepted and never stops.
- `capture` (with `action: "log"` only): up to 4 expressions in the `evaluate` grammar, checked like `condition` when planted and evaluated on the hitting thread at each logged hit. Each load costs one `process_vm_readv` per hit. `hit_log` shows the values per row as `captures: {"rdi": "0x..", ...}`; a load that fails reads `"unreadable"`.

```json
{ "addr": "set_state", "action": "log", "capture": ["rdi", "*(u64)(rdi+8)", "*(u32)(rsi+16)"] }
```

## hit_summary / hit_log

Both read the hits of `action: "log"` breakpoints and watchpoints for the current launch/attach. Each launch or attach, and each exec of the target, starts a fresh log; the run before stays readable with `previous: true`.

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

## force_return

```json
{ "value": -1 }
```

```json
{ "value": { "rax": 1, "rdx": 0 }, "frame": 1 }
```

```json
{ "float": 2.5, "float_size": 8 }
```

Makes the current thread return from frame `frame` (default 0, the current function) right now, without running the rest of the popped code. This is the in-memory proof of an error path: an allocator returns NULL, a parser returns -1. Frames `0..frame` are popped with the same unwinder as `backtrace`, never assuming a frame pointer. `frame` counts physical frames, numbered as `backtrace` numbers them: a call inlined into its caller is not a frame of its own, so `frame: 1` returns from the out-of-line caller. `frame` must be a non-negative integer.

- With `.eh_frame` CFI: `rip` becomes the return address, `rsp` the CFA, and every callee-saved register (`rbx`, `rbp`, `r12`-`r15`) the popped code saved is restored from its CFI rule. This is exact anywhere in the function, also past the prologue at `-O2`.
- Without CFI, at the function's first instruction: `rip = [rsp]`, `rsp += 8`, which is exact.
- Elsewhere without usable CFI: refused with `unsafe_pop: ...`, naming the frame and the reason. That covers no CFI past the first instruction; a CFA this unwinder cannot evaluate (`CFA is a DWARF expression`, as in sigreturn trampolines, or a CFA based on a register other than `rsp`/`rbp`; a CFA expression that comes down to `rsp` or `rbp` plus a constant at the pc, such as ld's `.plt` stub rule, is evaluated); and a callee-saved register with no evaluable rule (undefined, a DWARF expression). `force: true` pops anyway through the frame-pointer chain (`rbp`); the result then has `exact: false` and `warnings`, and registers that could not be restored keep their current values. When `rbp` is not a frame pointer above `sp` (zero or below the stack pointer), there is nothing to pop through: that refusal stands even with `force: true`.

Only scalar returns (integers, pointers, `float`, `double`), `{rax, rdx}` pairs and `xmm0` are filled in. The function's DWARF return type is checked:

- A struct or union over 16 bytes is returned through a hidden `sret` pointer: the caller's buffer would not be filled. So is a C++ class of any size that is non-trivial for the purposes of calls (Itanium C++ ABI): its copy constructor, move constructor or destructor is non-trivial, or its copy and move constructors are all deleted. A class is passed in registers only when at least one copy/move constructor is not deleted and every copy/move constructor and the destructor is trivial. A copy/move constructor or destructor is trivial when it is not user-provided (implicit, or `= default` in the class), the class is not dynamic (no virtual function, no virtual base, no vtable pointer, also none inherited) and every base and member has trivial ones too. So a class with a deleted copy constructor and a defaulted move constructor comes back in registers, and one with only a deleted copy constructor (no move constructor is declared then) through `sret`. The compiler's `DW_AT_calling_convention` decides when present (`DW_CC_pass_by_reference` or `DW_CC_pass_by_value`; clang writes it, gcc does not). A `long double` (x87 `st(0)`) or other float over 8 bytes would not be set either. All of these are refused as `unsafe_pop` unless `force: true`.
- Without `DW_AT_calling_convention`, the class's own DWARF is read: `DW_AT_virtuality`, `_vptr` members, `DW_AT_deleted` and `DW_AT_defaulted` on each user-declared copy/move constructor and destructor, recursively through bases and members. Limits of that reading:
  - Strict DWARF 4 (`-gdwarf-4 -gstrict-dwarf`) has neither `DW_AT_defaulted` nor `DW_AT_deleted`, so a declared `= default` or `= delete` copy/move constructor or destructor looks like a user-provided one. It counts as user-provided only when the unit holds a compiled body for it (a trivial one never gets one) or, with DWARF 5 or a unit that writes `DW_AT_defaulted` elsewhere, when the attribute is missing. Otherwise the class may or may not be `sret`: `force_return` refuses it as `unsafe_pop` saying it `may return` the class through a hidden pointer, and with `force: true` the result has `exact: false`. It never guesses silently.
  - Standard library types are affected too: under strict DWARF 4 even register-returned types such as `std::pair<long, long>`, `std::string_view` or a class with `~C() = default` are refused as `may return`. This is by design; `force: true` pops them with `exact: false`.
  - References are followed across units (`DW_FORM_ref_addr`, gcc LTO) and into type units (`DW_FORM_ref_sig8`, `-fdebug-types-section`, also through a `DW_AT_signature` stub). A class only declared in the returning unit (clang's default limited debug info, whose definition sits in the unit with the key function or out-of-line constructors) is classified from its definitions elsewhere in the binary with the same scoped name, when they all agree. Those definitions are looked up in an index of the binary's class definitions, built on the first such `force_return` (a walk of every unit, about as long as one call took before) and reused while the file keeps its path, inode, size, mtime, ctime and build-id; a rebuilt or replaced binary gets a new index. At most 4 binaries keep one (the least recently used is dropped first), each of at most 2^20 definitions; a binary with more is walked on every call. Typedefs, qualifiers and arrays are followed freely; bases and members up to 32 levels deep.
  - Anything the reader cannot resolve (a reference it cannot follow, an unreadable DIE, a declaration with no matching definition, nesting past the limit, a return type that does not resolve) makes the class `may return`, never trivial. So does a constructor whose first parameter is a reference to the class and whose other parameters have no recorded default (`DW_AT_default_value` is rarely written): it may be a copy constructor (`C(const C &, int = 0)`). gcc never writes `DW_AT_default_value`, and its DWARF for `C(const C &, long)` is the same with or without a default, so g++ builds refuse such a class even when it is trivial (clang's `DW_AT_calling_convention` decides it). Neither a second, one-parameter copy constructor (a class may have several) nor an implicit one tells them apart: g++ and clang++ emit no DIE for an implicit copy or move constructor that is trivial. Template constructors are never copy constructors. A deleted destructor is treated as trivial.
- A `float` return gets the value as a 4-byte float and a `double` return as an 8-byte double, from the DWARF return type. A `float_size` that disagrees with it is converted to the return type's width, with a warning and `exact: false` (the conversion may round); a finite value out of `float` range for a `float` return becomes infinity, and a non-zero one below the normal `float` range becomes 0 or a denormal, both also with `exact: false`. Other float widths (`_Float16`, 2 bytes) are refused as `unsafe_pop`: `force_return` writes only a 4-byte float or an 8-byte double. Without DWARF, `float_size` (default 8) decides.
- A smaller aggregate is placed by the ABI's per-field classification, which `force_return` does not apply: the pop goes ahead with a warning and `exact: false`.
- A `float` or `double` return given only `value` (no `float`) leaves the caller reading a stale `xmm0`; an integer or pointer return given only `float` leaves it reading a stale `rax`. Both go ahead with a warning and `exact: false`: pass the register the caller reads.
- Without DWARF for the function the return type is unknown: the pop goes ahead with a warning and `exact: false`.

`value` sets `rax`: an integer (negative values as two's complement), `"0x..."`, `"-1"`, a symbol or a register expression, or `{rax, rdx}` for a two-register return. Without `value`, `rax` is left as it is (void functions). `float` sets the low half of `xmm0` after the general registers are written (`float_size` 8 for a double, 4 for a float, only together with `float`; by default the return type's width; the rest of `xmm0` is cleared). The result's `value.float_size` is the width written. `orig_rax` is set to -1, so a thread stopped inside an interrupted syscall does not restart it at the new pc.

Refused, with nothing written, when: the current thread is not stopped or holds a stop not yet reported (`continue` or `step` reports it first), a `continue` timed out before the target stopped, the thread runs with a user shadow stack (`shstk` in `x86_Thread_features`, where a pop without `ret` would fault), the frame is the outermost one, or its return address or saved registers are unreadable. These refusals cannot be overridden with `force`.

A thread stopped on a software breakpoint has that breakpoint's original byte restored for its step-off; `force_return` moves the thread off it and plants the `int3` again (`breakpoint_rearmed`), so the next call of the function still stops. A fault signal pending for the thread (it stopped on a `SIGSEGV` in the popped code) is dropped and reported as `dropped_signal`. A software breakpoint on the return address fires on the next `continue`.

Result:

| Field | Notes |
|---|---|
| `returned_from` | Function of the outermost popped frame, e.g. `l_alloc` |
| `to` | Where the caller resumes, labelled like a `backtrace` caller frame: `luaM_realloc_+0x3a (lmem.c:181)` |
| `value` | `rax`, `rax_hex`, `rax_i64`, and `rdx`, `xmm0` when set; `null` without a value |
| `old`, `new` | `pc`, `pc_hex`, `sp_hex` before and after |
| `popped_frames`, `popped` | Count, and per frame `frame`, `pc_hex`, `sp_hex`, `label`, `unwound_by` (`cfi`, `entry` or `frame_pointer`) |
| `restored` | Callee-saved registers recovered from the popped frames |
| `registers` | Every general register whose value changed (`rip`, `rsp`, `rax`, `rdx`, `orig_rax` and the callee-saved ones): `{ "rbx": { "old": "0x..", "new": "0x.." } }` |
| `exact` | `false` for a `force: true` pop past an `unsafe_pop`, and for a return type that is unknown or a small aggregate |
| `warnings` | Why the result is not `exact` |

The popped code does not run: its stores, `free`s, unlocks, destructors and cleanups do not happen, so a forced return can leak or leave a lock held. Each call is recorded on the IR Process node as a `forced_returns` entry (`function`, `to`, `value`, `pc`, `tid`, `popped_frames`, `exact`), so the proof shows which function was forced, and Review lists the call as evidence like `set_regs`.

## Address forms (read_memory / write_memory / set_breakpoint / disassemble / type_layout)

`addr` takes an integer, `"0x..."` hex, `symbol`, `symbol+off`, `module!symbol`, `file:symbol` (the symbol defined in that source file), `file:line`, or a register expression in the `evaluate` grammar: `"$rip"`, `"$rsp+0x20"`, `"*(u64)$rsp"` (at a function entry, the return address). Registers are frame 0 of the current thread (`select_thread`). Symbols are tried first, so only an explicit `$` or a `*(` load is evaluated as an expression; an address that is neither fails with `unknown symbol or expression`.

`disassemble` without `addr` starts a few instructions before the current pc (decoded from the start of its symbol) and flags the pc row with `"pc": true`.

## runtime_info

Empty arguments. Returns language/runtime hints from the binary path, maps and loaded symbols, plus executable anonymous (JIT-like) regions. Tags the Process node and JIT-like MemoryRegion nodes in the IR.

`hints` holds any of:

- `python`: binary path contains `python`, or `libpython` is mapped.
- `javascript/node`: binary path contains `node`, or `libnode` / `v8` is mapped.
- `go`: symbols `runtime.main` and `runtime.goexit` (or `runtime.goexit.abi0`, as the Go linker names it) are both defined, else the main executable has a `.go.buildinfo` or `.note.go.buildid` section, so stripped Go binaries are detected too (evidence `section .go.buildinfo`). `go_version` comes from `runtime.buildVersion` when that resolves to a Go string header (at most 32 bytes of its string), else from the version string in `.go.buildinfo` (Go 1.18+), e.g. `go1.27.4` for a binary built by the `go-stable` toolchain profile.
- `luajit`: symbol `luaJIT_setmode` or `lj_vm_exit_handler` in any module (static `luajit` or `libluajit-5.1.so`), or `libluajit` is mapped. Executable `r-xp` anonymous regions in `jit_regions` then carry `"tag": "luajit_mcode_candidate"`.
- `lua`: symbol `lua_newstate` (static interpreters included), or `liblua` is mapped, and not LuaJIT.
- `jit_or_anon_executable`: an executable anonymous mapping exists.
- `native_or_unknown`: only when nothing above matched.

`evidence` maps each hint to what matched, e.g. `{"go": "symbols runtime.main and runtime.goexit", "lua": "symbol lua_newstate"}`.

`perf_map` is `{path, entries, bytes, truncated, reading}` (`reading`: a large map is still being parsed in the background) when the target has a perf map (see [lookup_symbol](#lookup_symbol)), else `null`; each `jit_regions` row carries `perf_map_entries`, the entries starting in it. Without a perf map, executable anonymous regions add a note naming the switches that make each runtime write one.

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

Type names are C-style. Qualifiers on a non-pointer type come first in `const volatile restrict _Atomic` order, whichever way the compiler nested them (`const volatile int`); qualifiers on a pointer follow its `*` (`int * const`). Arrays show every bound, outermost first, and their size is the product of all of them (`int * const[2][3]`, 48 bytes). C++ references read `const int &` and `int &&`, pointers to members `int A::* const` (8 bytes) and `function A::*` for member functions (16 bytes). A type in a type unit (`-fdebug-types-section`) is named, sized and read from its type unit, whether the variable refers to it directly (`DW_FORM_ref_sig8`) or through a stub (`DW_AT_signature`, which clang writes without a name and gcc without a size).

Each `frame_locals` `names` entry and `type_layout` `fields` entry selects by one rule. If some variable or member is named exactly that (case-sensitive), the entry keeps only those exact names, so `L` returns `L` and not `val`, `slot` or `loop`. For `type_layout`, an exact match on the full dotted path (`hdr.a`) or on its last component (`a`) counts. Otherwise the entry keeps every name that contains it, case ignored, so `len` still finds `buf_len` when there is no `len`. The result echoes the entries as `names` / `fields`, each `{ "name", "matched": "exact" | "substring" }`, with `vars_filtered_out` / `members_filtered_out`.

In `type_layout` with `depth` >= 1, an exact match on a parent path (`hdr`) also lists its members (`hdr.a`, `hdr.b`, ...); the last-component rule (`a` matches `hdr.a`) applies to `type_layout` only, and `frame_locals` compares whole names.

For a caller frame (`frame` >= 1) the `frame_locals` `label` and that frame's `backtrace` row describe the call itself: function and line come from the byte before the return address, so a call to a noreturn function at the end of its caller still names the caller, and the offset is the return address's (`calls_bye+0x1b`). The `frame_locals` result carries `call_line: true` when that label has a line; `pc_hex` stays the return address. A pc has a line only inside one of its module's DWARF line-table sequences, so code without DWARF next to the program's own (crt's `_start`, placed right after an -O2 `main`) has no file:line and no `call_line`.

## lookup_symbol

```json
{ "query": "0x5a1330" }
```

An address returns `location` with its `symbol`, `offset` and file:line. Addresses in .data/.bss resolve to the data symbol, also past the file-backed page where `.bss` is mapped anonymously (`big_bss+0x80000`). Heap and stack addresses return `location: null`; use `addr_info` for those. A name, `symbol+off` or `file:line` returns its runtime address; other text searches symbol names. A `file:line` that resolves nowhere returns `matches: []` with a `note` saying why: no code for that line, plus why line tables are missing (`/app/server: no .debug_line section (stripped or built without -g)`, a section that failed to decompress, or an unreadable main binary; see [Debug info formats](#debug-info-formats)).

C++ (Itanium) names are demangled everywhere: labels, `backtrace`, `disassemble` and `lookup_symbol` show `ns::Widget::poke(int)`, not `_ZN2ns6Widget4pokeEi`. Any address field accepts a C++ function by its full signature (`ns::Widget::poke(int)`), its mangled name, or its name without parameters (`ns::Widget::poke`). When that name is overloaded (`ns::f(int)` and `ns::f(char const*)`), `ns::f` fails and lists the signatures; pass one of them or the mangled name. A signature at two addresses (the deleting `D0` and complete `D1` destructor are both `ns::Widget::~Widget()`) fails the same way and lists the mangled names; constructor and destructor aliases at one address (`C1`/`C2`, `D1`/`D2`) resolve by either mangled name. File-local functions and data (`static`, or in an anonymous namespace) of different translation units can share a name and even a mangled name (`(anonymous namespace)::helper(int)` is `_ZN12_GLOBAL__N_16helperEi` in every file); such a name, mangled or not, fails and lists each copy with its runtime address and file:line (`0x55555555513a _ZN12_GLOBAL__N_16helperEi (src/a.cpp:1), 0x5555555551b2 _ZN12_GLOBAL__N_16helperEi (src/b.cpp:1)`). Pick one with a file-qualified name, `a.cpp:(anonymous namespace)::helper(int)` or `b.cpp:helper2` (the file matched by path suffix against the line table of the symbol's first instruction, offsets allowed: `b.cpp:helper2+0x4`), a `file:line`, or the address. One `static` copy is enough: a C name that is global in one translation unit and `static` in another fails the same way (earlier versions silently picked the first sized copy). A file name may itself hold `:` (`./we:ird.cpp:weird`): the longest prefix that names a source file in a loaded module's line table is the file, and when no prefix does, the name fails with `unknown symbol` and lists the files it tried. Code folded by the linker (`-Wl,--icf=all`) is one function at one address, defined in every file whose copy was folded into it, so `a.cpp:same` and `b.cpp:same` both resolve there; `backtrace` and `location` show the file of one of them. Names are looked up in the main program first, then in the libraries in load order, and the first module that defines the name wins, as the dynamic linker binds a global name: a name the program defines once resolves there even when a library has its own copy, and `libtw.so!helper` (or `libtw.so!tw.c:helper`) selects the library's. When the first module has several copies, the error also lists the copies other modules define, each as the `module!name` that selects it. Both lists show the first 8 entries and count the rest (`..., and 3 more`), the copies within one module as well as the modules. With a `module!` prefix the errors name that module (`no source file main.cpp in the DWARF line tables of libwe.so (other modules have it: app)`), a module that is not mapped fails as `module nolib.so is not loaded`, and one that is mapped but whose ELF could not be read fails as `module libbad.so is mapped (...) but its symbols could not be loaded: ...`. Compiler clones (`ns::checked(int) [clone .cold]`) resolve by their full or mangled name only, so `ns::checked` still means the function. An offset is split off only when a number follows the last `+`/`-`, so `operator+`, `operator-=` and `operator->` stay names and `operator+(A const&, A const&)+0x8` is offset 8. Search matches demangled and mangled names; search rows and `location` carry `mangled` when the symbol was mangled.

PLT stubs (`.plt`, `.plt.sec`, `.plt.got`) carry `name@plt` symbols, so a call through the PLT reads `target: "0x... <fork@plt>"`, `lookup_symbol fork@plt` resolves the stub, and a pc inside it is labelled `fork@plt+0x4`. A bare `fork` still means the library function, never the stub.

JIT code outside every mapped file is named from the target's perf map, `/tmp/perf-<pid>.map` in the target's mount namespace (lines `START SIZE name`, hex, as written by `PYTHONPERFSUPPORT=1`, `node --perf-basic-prof`, LuaJIT with `LUAJIT_USE_PERFTOOLS` or HotSpot `jcmd <pid> Compiler.perfmap`). The file is written by the target, so its names are marked and never stand in for real symbols: labels in stop locations, `set_breakpoint`, `backtrace` and `lookup_symbol` read `jit_answer+0x1 [perf-map]`, `disassemble` rows read `at: "jit_answer+0x5 [perf-map]"` and `target` / `rip_target: "0x7f0000001000 <jit_answer> [perf-map]"`, and `location.module` is `"[perf-map]"`. Only the explicit `perf-map!jit_answer` resolves a perf map name (a bare `jit_answer` does not), the most recently added entry wins when a name repeats, and an entry that lies inside a mapped file is refused. Search rows list perf map entries as `perf-map!name`. Breakpoints in perf map code skip the instruction-boundary check (`boundary_check: "skipped: ..."`). The file is re-read when its size or mtime changes: from where the last read stopped when it only grew (same inode, and the same first 256 bytes and last 4 KiB before where the read stopped; appended entries are named at the next stop), from the start when it was replaced or rewritten in place. A new mtime at the same or a smaller size counts as a rewrite, so a rewrite in place that changed only the middle of the file is read again too; a rewrite that also grew the file and kept both ends byte for byte reads as an append. A rewrite that keeps both the size and the mtime is not noticed and the old names stay until the file changes again: mtimes are often coarse (an immediate rewrite in place in a container showed no mtime change at all), and a deleted and recreated file can get the same inode back, so a JIT that rewrites its map at a fixed size within one timestamp tick keeps stale names; `detach` and `attach` again (or a new launch) reads it from the start. One read takes at most 8 MiB and stops after the last complete line; 8 MiB without a newline are consumed as they are and not read again. Up to 256 KiB of new bytes are parsed at the stop; a larger backlog (a big map read for the first time or after a rewrite) is parsed by a background thread, so the stop is not held up. Until it is done, lookups use the entries it has parsed so far, `runtime_info` reports `perf_map.reading: true` (with `bytes` parsed so far), a `perf-map!name` not parsed yet fails with `... is still being read: N of M bytes parsed, so names may be missing; retry shortly`, and `lookup_symbol` adds the same `note` to a search or to an address without a location. Each stop during the read checks the file's inode, size, mtime and first 256 bytes, and the reader checks the last 4 KiB it parsed and the first bytes of each read against the file, so a file replaced or rewritten while it is read is read again from the start. A later line replaces earlier ones it overlaps. Bounds: at most 64 MiB and 1 M entries are read (`runtime_info` then reports `perf_map.truncated: true`), malformed lines are skipped, names are cut to 256 characters with control characters shown as `?` and Unicode format characters (bidi overrides, zero-width marks) removed, and a symlink or non-regular file is ignored.

### Debug info formats

`lookup_symbol`, `set_breakpoint` by `file:line`, `backtrace`, `frame_locals` and `type_layout` read DWARF from plain `.debug_*` sections and from compressed ones: `SHF_COMPRESSED` with zlib or zstd (`gcc -gz=zlib`, `-gz=zstd`, `objcopy --compress-debug-sections`, the Go default) and legacy GNU `.zdebug_*` sections. A compressed section must decode to exactly the size its header claims, with the zlib stream ended and its adler32 valid, or the zstd content checksum matching when the frame has one. The claimed size is limited to 256 MiB per section and 1 GiB for all DWARF sections of a file, and buffers grow only as real output arrives. A file whose DWARF failed to load is not decompressed again until it changes.

When DWARF is missing or unusable the tools say why:
- `frame_locals` gives a `note`, for example `no variables: /app/server has no DWARF: no .debug_info section (stripped or built without -g)`. `type_layout` returns the same text as an error.
- A binary with `.gnu_debuglink` names the file that holds its debug info: ``no .debug_info section; its debug info is in `server.debug` (.gnu_debuglink), which Petard does not load``.
- A binary built with `-gsplit-dwarf` keeps its line table, so `file:line` works, but `frame_locals` and `type_layout` report `/app/server uses split DWARF (server.dwo), which is not supported`.
- A read failure names the section that failed and how the DWARF sections are stored, for example `DWARF of /app/server unreadable (.debug_info, .debug_line compressed with zstd): .debug_line program: ...`.
- A `file:line` that resolves nowhere lists, in its `lookup_symbol` note, an unreadable main binary first, then the main binary if it has no DWARF, then up to 4 modules whose DWARF is unreadable, then a count of the libraries without DWARF.

Not yet supported: split DWARF (`.dwo` / `.dwp` files), debug info in a separate file named by `.gnu_debuglink` or a build ID, dwz supplementary files (`.gnu_debugaltlink`, `DW_FORM_GNU_ref_alt`) and `.debug_sup`.

## addr_info

```json
{ "addr": "$rdi" }
```

Classifies any address (same address forms as `disassemble`). The result has `class`, a one-line `summary`, the containing `region` (full `/proc/<pid>/maps` row: perms, offset, dev, inode, path), and, where they apply, `section`, `symbol` (as in `lookup_symbol`) and `thread_stack_of` (tid). Five optional fields appear only when they apply:

- `ambiguous: true`: `thread_stack_of` is a guess (see below).
- `tcb_of` (tid): the address is in that thread's TCB (glibc `struct pthread`), which runs from its `fs_base` up for `sizeof(struct pthread)` bytes (read from the target's glibc, `_thread_db_sizeof_pthread`; 0x940 when it does not export it).
- `tls_of` (tid): the address is in that thread's static TLS, from the lowest static TLS block its DTV lists (blocks of the program and the libraries loaded with it) up to, not including, its `fs_base`. A glibc target only; the surplus below the lowest block is not included.
- `near_thread_stack` (tid): anonymous memory in a mapping holding that thread's sp, but outside its stack.
- `stale_perf_map`: the perf map names this address although its mapping is not executable (or there is none); the class comes from the memory map.

Every thread's TCB and static TLS are named first, wherever its sp is (the main thread's sp is in `[stack]`, its TCB and static TLS in another anonymous mapping or, in a static program, in `[heap]`), in anonymous, `[heap]` and `[stack]` mappings. Both assume glibc's x86-64 layout: the TCB is `fs_base` up for glibc's `struct pthread` size, and static TLS is found only when `fs_base` holds a glibc `tcbhead_t` (its `tcb` and `self` fields point at itself). While the sp of a thread with such a TCB is off its stack (a handler on its sigaltstack), the anonymous mapping holding its TCB still holds its interrupted frames: below its TCB the address is its stack with `ambiguous: true`, down to the end of another thread's TCB or sp below, one slice below the end of its TCB (see slices below), or the start of the mapping when a guard sits below it and nothing else does. A thread whose `fs_base` is no glibc TCB (musl, a coroutine runtime) gets no such attribution. The main thread's TCB tops no stack, so memory below its static TLS is `anon`. A thread's stack runs from its sp (less the 128-byte red zone) up to, not including, its static TLS and TCB (`fs_base`), which glibc puts at the top of default and user-supplied stacks alike, so custom stacks the kernel merged into one mapping stay apart and unrelated memory merged above them is `anon`. When the TCB is not in the same mapping above sp (a non-glibc target), the thread with the greatest sp at or below the address is named with `ambiguous: true`. Otherwise, below an sp, the nearest sp above is named (the unused part of its stack), with `ambiguous: true` when several stacks share the mapping, down to that stack's bottom and never into the TCB of the thread below. When the mapping holds another TCB above the stack's own (slices of one buffer, `pthread_attr_setstack`), the bottom is one slice below the end of its TCB, the slice being the distance between the two TCBs, so unrelated memory the kernel merged below or between equal slices is `anon`. Slices are assumed equal: a smaller slice under a larger one, or a glibc-allocated stack with custom stacks merged on top of it, gets a bottom that is too high or too low for unused memory below its sp. Otherwise the bottom is the start of the mapping for the lowest stack when a no-access guard mapping sits right below it (glibc-allocated stacks), else unknown, and only the distance limit below applies. Farther than the target's `RLIMIT_STACK` (8 MiB if unlimited) from that sp, the address is `anon` instead. The main thread's kernel-named `[stack]` needs no bounds.

| class | summary example |
|---|---|
| `module` | `libcrypto.so.3 .data rand_fork_count`, `fixture .rodata +0x2004` (offset from the module start when no symbol covers it), `fixture .bss big_bss+0x80000` |
| `heap` | `[heap] +0x3a10`; `[heap] +0x10020 (stack of thread 1236, sp+0x20)` for a stack in a malloc'd buffer |
| `stack` | `stack of thread 1234 (sp+0x18)`; `stack of thread 1235 (0x1c0 below fs_base, sp off this stack)` for a thread running on its sigaltstack; `[stack] +0x..` when no traced thread's sp is in it |
| `tcb` | `TCB of thread 1235 (fs_base+0x10)` from a thread's `fs_base` up, in an anonymous or `[stack]` mapping; in `[heap]` the class stays `heap`: `[heap] +0x11100 (TCB of thread 1236, fs_base+0x100)` |
| `tls` | `static TLS of thread 1234 (fs_base-0x4)` below a thread's `fs_base`; in `[heap]` the class stays `heap`: `[heap] +0x10ffc (static TLS of thread 1236, fs_base-0x4)` |
| `guard` | `guard page below thread 1235 stack` (a `---p` anonymous mapping directly below a stack) |
| `no_access` | other `---p` anonymous mappings |
| `shared_anon` | `shared anon rw-s +0x10` (MAP_SHARED anonymous, `/dev/zero (deleted)` in maps) |
| `sysv_shm` / `memfd` | `SysV shm key 0x0000162e +0x10`, `memfd:ring +0x10` |
| `jit` | anonymous executable mappings; `jit code py::f+0x10 [perf-map]` when the perf map names code in an executable mapping |
| `anon`, `special`, `file` | other anonymous, `[vdso]`-style and non-ELF file mappings (no file offset for `(deleted)` files) |
| `null_page` / `unmapped` | `null page (NULL+0x8)` below 0x10000; any other address outside every mapping |

A data watchpoint stop's `watch.addr_location` falls back to this summary when the address has no symbol (heap, stack).

## maps / snapshot_ir / snapshot_ir_delta / project

`snapshot_ir` phase is `4`. `snapshot_ir_delta` returns incremental `change_log` entries. `project` freezes the working tree as a proposed Human Review revision (optional `summary`, `rationale`, `confidence`, `confidence_note`, `evidence_node_ids`) and writes `review/ir.json` + `review/DIFF.ir.patch`. Approve and reject are human-only HTTP routes, never MCP tools ([host-surface-api.md](host-surface-api.md)). Commit (`POST /projects/:id/github/commit`) publishes an approved revision through a branch ref and stops. Commit and Create PR (`POST /projects/:id/github/pr`) does that and also opens the pull request. Neither is an MCP tool.

## list_targets / select_target / list_threads

Multi-process session and `/proc` Thread IR nodes.

`list_targets` rows are `{pid, parent_pid, binary, args, active, breakpoints}`. `parent_pid` is field 4 of `/proc/<pid>/stat` (`null` once it cannot be read): `petard-control` for a launched target, the real parent for an attached one.

Each `list_threads` entry shows where the thread is and why it is not making progress:

| Field | Notes |
|---|---|
| `tid`, `state`, `current`, `traced`, `held_stop`, `pc`, `pc_location` | `state` is the `/proc` state letter; `held_stop` is a stop not yet reported |
| `name` | `/proc/<tid>/comm` (`pthread_setname_np`) |
| `cpu` | CPU it last ran on (`stat` field 39) |
| `utime_ms`, `stime_ms` | User and system CPU time |
| `voluntary_ctxt_switches`, `nonvoluntary_ctxt_switches` | From `/proc/<tid>/status` |
| `sig_blocked` | `SigBlk` mask, `"0x..."` |
| `wchan_before_stop` | Kernel wait channel sampled just before Petard stopped the thread (`futex_wait_queue`, `pipe_read`, ...). `null` when it was running, was already stopped (the thread that reported the stop) or the kernel hides it |
| `syscall` | The syscall the thread was blocked in, or `null` (running in user space, or stopped at a syscall boundary) |
| `unavailable` | Only when something could not be read: file (`comm`, `stat`, `status`, `regs`) to error. Its fields are `null` |

`syscall` comes from the registers, because every thread is in a ptrace stop between tool calls. A thread whose sleep was interrupted by Petard's SIGSTOP has `orig_rax` = syscall number and `rax` = the call's return value, which the program has not seen yet:

- a kernel restart code (`-ERESTARTSYS`, ...): the kernel restarts the call when the thread resumes (`read`, `futex`, `nanosleep`, ...);
- `-EINTR`: the call returns EINTR to the program on resume (`epoll_wait`, `epoll_pwait`, `semop`, `sigtimedwait`, `inotify` `read`, ...), and `restart` is `null`.

A thread stopped in user space (spinning, on a breakpoint) has `orig_rax` = -1, because it entered the kernel through an interrupt or exception, so a `-4` that user code left in `rax` is not reported. A syscall entry/exit stop is a boundary and is `null` too.

| Field | Notes |
|---|---|
| `abi` | `x86_64` (`syscall`) or `i386` (`int 0x80`, also from a 64-bit process), from `PTRACE_GET_SYSCALL_INFO` or the `cd 80` bytes before the pc |
| `nr`, `name` | Syscall number and name in that ABI. `name` is `null` if unknown: i386 names cover only the common blocking calls below 424 |
| `args` | Six raw arguments: `rdi rsi rdx r10 r8 r9` (x86_64), `ebx ecx edx esi edi ebp` (i386) |
| `interrupted` | `true`: the stop interrupted the call |
| `restart` | `ERESTARTSYS`, `ERESTARTNOINTR`, `ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`, or `null`: the call returns EINTR to the program on resume |
| `restarted` | `true`: the thread is in `restart_syscall`, the kernel's continuation of a call that an earlier stop interrupted with `ERESTART_RESTARTBLOCK` (`nanosleep`, `clock_nanosleep`, `poll` or `futex` with a timeout). `nr`, `name` and `args` are those of the original call, remembered when the thread was resumed; they are `restart_syscall`'s own when Petard did not see the first stop |
| `futex` | `futex` only: `uaddr`, `op_name` (`FUTEX_WAIT_PRIVATE`, ...), `val`, `uaddr_location` (symbol of the futex word, such as a mutex global) |
| `fd` | Calls whose first argument is a file descriptor (`read`, `write`, `recvfrom`, `accept4`, `epoll_wait`, ...): `{fd, target}`, target from `/proc/<pid>/fd` |

`list_threads` also sets `syscall` (name) and, for a futex, `futex_uaddr` on each Thread IR node.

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
