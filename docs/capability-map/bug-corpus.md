# Bug corpus

Real public bugs used to test Petard and discover capability gaps. Each bug gets an ID `B-NN`.

## Entry format

```markdown
### B-01 <project> <short title>

- **Class:** use-after-free / heap overflow / data race / deadlock / fork-multiprocess / signal / error-path / perf regression / JIT-stripped / logic-state / ...
- **Domains:** 1-6
- **Link:** issue / CVE / fix commit
- **Ground truth:** what the root cause and fix are
- **Repro in Petard sandbox:** build steps, inputs, expected time, Linux x86_64 feasibility, size of the project
- **Why it is a good test:** what a file-only agent would miss
- **Capabilities it likely needs:** C-xxx IDs
- **Status:** not started / in progress / done - link to evidence
```

## Already in progress

- unbound #1292 (libevent evmap ring): a paused reproduction.
- `examples/advantage_suite` e1-e8 and `examples/capability_bench` - existing synthetic scenarios.

The corpus below has no synthetic bugs and does not repeat unbound #1292. Every entry is a real, already-fixed public bug. Its fix commit or advisory was checked on 2026-12-05 through the GitHub API, NVD, or the project's own advisory.

## Summary

Repro difficulty covers the work to get the bug to show inside the Petard sandbox, not the work to find the root cause:

- **E (easy):** under ~10 min build and a deterministic trigger.
- **M (medium):** under ~30 min build, or the trigger needs a helper (fake server, crafted file, extra `-dev` packages).
- **H (hard):** a race that needs forcing, a large build, or a sandbox change (capability, seccomp, toolchain).

| ID | Project | Class | Domains | Repro |
|---|---|---|---|---|
| B-01 | curl | heap overflow, state machine | 1, 2, 3 | E |
| B-02 | sudo | heap overflow | 2, 4 | M |
| B-03 | zlib | heap overflow | 1, 2 | E |
| B-04 | Redis | integer overflow -> heap overflow | 1, 2 | E |
| B-05 | OpenSSL | heap over-read | 2, 4 | E |
| B-06 | nginx | heap off-by-one write | 1, 2 | M |
| B-07 | OpenSSL | stack buffer overflow | 2, 4 | M |
| B-08 | nginx | signedness -> stack overflow | 2 | E |
| B-09 | yaml-cpp | stack exhaustion (recursion), C++ | 2 | E |
| B-10 | OpenSSH | double free | 2, 4 | M |
| B-11 | OpenSSL | error-path UAF | 2, 4 | M |
| B-12 | SQLite | use-after-free | 1, 2 | E |
| B-13 | Lua 5.4 | UAF via GC state (ENOMEM path) | 1, 3 | E |
| B-14 | Lua 5.4 | compiler codegen -> heap over-read | 1, 2, 6 | E |
| B-15 | Assimp | C++ object lifetime (UAF) | 1, 2 | M |
| B-16 | curl | uninitialized memory | 2 | E |
| B-17 | polkit | OOB read/write, env logic | 2, 4 | M |
| B-18 | smallvec (Rust) | Rust unsafe heap overflow | 2 | E |
| B-19 | libuv | data race (lost wakeup) | 3, 5 | M |
| B-20 | musl | atomics / memory ordering | 1, 5 | H |
| B-21 | glibc | lost wakeup in condvar algorithm | 1, 3, 5 | H |
| B-22 | memcached | signal + lost wakeup deadlock | 3, 5 | M |
| B-23 | memcached | lock-order deadlock | 1, 5 | H |
| B-24 | grpc-go | Go channel + mutex deadlock | 3, 5 | E (kernel) / M |
| B-25 | moby (Go) | lock-order (AB-BA) | 5 | E (kernel) |
| B-26 | OpenSSH | async-signal-unsafe handler | 2, 3, 4 | M |
| B-27 | OpenSSL | fork / multi-process | 2, 4 | E |
| B-28 | curl | error path (EINTR) | 3 | E (with injection) |
| B-29 | Redis | error path (short read), state | 3 | M |
| B-30 | Redis | fd leak | 1, 3 | E |
| B-31 | runc (Go) | fd leak, fork/exec | 2, 4 | H |
| B-32 | libuv | epoll / io_uring (kernel-adjacent) | 1, 3 | M |
| B-33 | Redis | perf regression | 5 | E |
| B-34 | OpenSSL | lock contention | 4, 5 | M |
| B-35 | PCRE2 | JIT code OOB read | 2, 6 | E |
| B-36 | LuaJIT | JIT miscompile | 1, 6 | E |
| B-37 | OpenSSL | TLS state machine logic | 2, 4 | M |
| B-38 | glibc ld.so | heap overflow before `main` | 1, 2, 6 | H |

Coverage by class: heap overflow (B-01..04, B-06, B-18, B-38), over-read (B-05, B-14, B-35), stack overflow (B-07, B-08, B-09), double free (B-10), UAF (B-11, B-12, B-13, B-15), uninitialized (B-16), integer overflow (B-04, B-08), data race (B-19), memory ordering (B-20), lost wakeup / deadlock (B-21, B-22, B-24), lock order (B-23, B-25), signal (B-22, B-26), fork (B-27, B-31), error path (B-11, B-13, B-28, B-29), fd leak (B-30, B-31), epoll / io_uring (B-32), perf regression (B-33), lock contention (B-34), JIT (B-35, B-36), stripped / pre-`main` / loader (B-38, plus the stripped variants noted in B-02 and B-31), C++ lifetime (B-09, B-15), Rust unsafe (B-18), Go runtime (B-24, B-25, B-31), state machine (B-01, B-29, B-37).

## Suggested first batch

Eight bugs covering the most classes with the cheapest repros. All build in a few minutes with the `c-gnu` or `rust-stable` toolchain, and every trigger is deterministic or can be forced through the debugger:

| Order | ID | Covers | Why first |
|---|---|---|---|
| 1 | B-04 Redis XAUTOCLAIM | integer overflow, heap overflow | One command triggers it; Redis builds in ~1 min with no dependencies. Tests heap inspection on a large real server. |
| 2 | B-13 Lua emergency-GC UAF | UAF, ENOMEM path, GC state | Lua builds in seconds. Only fails when the allocation fails at one exact point, so it tests fault injection and memory watch. |
| 3 | B-16 curl telnet uninitialized | uninitialized stack memory | Local telnet listener, one command. The leaked bytes are visible only in live memory. |
| 4 | B-30 Redis replica fd leak | fd leak, replication state | Two local Redis processes, `REPLICAOF`. Tests `/proc/<pid>/fd` and syscall tracing. |
| 5 | B-28 curl EINTR on fflush | error path (EINTR) | Practically impossible to hit naturally; trivial if the debugger can make one `write` return `EINTR`. A direct probe of C-EXE-02. |
| 6 | B-24 grpc-go keepalive deadlock (GoKer kernel) | Go goroutines, channel + mutex deadlock | 80-line standalone kernel. Tests whether Petard can say anything about goroutines. Needs Go in the image (see sandbox notes). |
| 7 | B-27 OpenSSL DRBG after fork | fork / multi-process | Parent and child DRBG states are identical; outputs only match with no additional input (`RAND_DRBG_generate(..., NULL, 0)`) or a pinned timer, since `RAND_bytes` mixes in a timer value (found in [investigation](investigations/B-27-openssl.md)). Tests follow-fork. |
| 8 | B-36 LuaJIT unsigned division miscompile | JIT code, no symbols | Lua script repro; tests disassembly and breakpoints in anonymous executable memory. |

Next batch candidates: B-19 (data race, forced interleaving), B-26 (signal injection at a chosen point), B-33 (perf regression by hit counting), B-01 (heap overflow behind a state machine).

## Sandbox notes found while curating

Read from `docker-compose.yml` and `seccomp/ptrace.json` on 2026-12-05. These decide which entries can run without changing the sandbox. Two have changed since: the image now has a Go toolchain, and `personality(ADDR_NO_RANDOMIZE)` is allowed, so a launch can turn ASLR off ([isolation.md](../isolation.md#seccomp-profile)).

- **Capabilities:** `cap_drop: ALL`, `cap_add: SYS_PTRACE, KILL`, `no-new-privileges:true`. Setuid binaries (B-02 sudo, B-17 pkexec) do not gain privilege. The memory bug still reproduces as an ordinary user or as uid 0 inside the container. Anything that needs namespaces or mounts (B-31 runc) does not run.
- **seccomp:** default `SCMP_ACT_ERRNO`; `io_uring_setup`, `io_uring_enter`, `io_uring_register`, `perf_event_open`, `personality`, `unshare`, `mount` are not in the allow list. B-32 needs io_uring. B-33/B-34 would benefit from `perf_event_open`. Disabling ASLR via `personality(ADDR_NO_RANDOMIZE)` is blocked.
- **Toolchains:** `c-gnu` (gcc, g++, make, cmake, perl, pkg-config), `rust-stable`, `python3`, `node22`. There is no Go toolchain (B-24, B-25, B-31) and no meson or autoreconf; use release tarballs that ship `configure`. Several entries need extra `-dev` packages (OpenSSL for B-10/B-26, glib for B-17).
- **Network:** the bridge network allows local servers and clients inside the container (B-01, B-06, B-16, B-29, B-30); none of the entries needs outbound access after the source is fetched.
