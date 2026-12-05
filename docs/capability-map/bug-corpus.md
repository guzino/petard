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

- unbound #1292 (libevent evmap ring) - paused repro, see the investigation STATUS notes.
- `examples/advantage_suite` e1-e8 and `examples/capability_bench` - existing synthetic scenarios.

The corpus below has no synthetic bugs and does not repeat unbound #1292. Every entry is a real, already-fixed public bug. Its fix commit or advisory was checked on 2026-12-05 through the GitHub API, NVD, or the project's own advisory.

## Summary

Repro difficulty covers the work to get the bug to show inside the Petard sandbox, not the work to find the root cause:

- **E (easy):** under ~10 min build and a deterministic trigger.
- **M (medium):** under ~30 min build, or the trigger needs a helper (fake server, crafted file, extra `-dev` packages).
- **H (hard):** a race that needs forcing, a large build, or a sandbox change (capability, seccomp, toolchain).

| ID | Project | Class | Domains | Repro |
|---|---|---|---|---|
| [B-01](#b-01-curl-socks5-heap-overflow-cve-2023-38545) | curl | heap overflow, state machine | 1, 2, 3 | E |
| [B-02](#b-02-sudo-baron-samedit-heap-overflow-cve-2021-3156) | sudo | heap overflow | 2, 4 | M |
| [B-03](#b-03-zlib-inflate-gzip-extra-field-heap-overflow-cve-2022-37434) | zlib | heap overflow | 1, 2 | E |
| [B-04](#b-04-redis-xautoclaim-integer-overflow-to-heap-overflow-cve-2022-35951) | Redis | integer overflow -> heap overflow | 1, 2 | E |
| [B-05](#b-05-openssl-heartbleed-heap-over-read-cve-2014-0160) | OpenSSL | heap over-read | 2, 4 | E |
| [B-06](#b-06-nginx-resolver-off-by-one-heap-write-cve-2021-23017) | nginx | heap off-by-one write | 1, 2 | M |
| [B-07](#b-07-openssl-punycode-stack-overflow-cve-2022-3602) | OpenSSL | stack buffer overflow | 2, 4 | M |
| [B-08](#b-08-nginx-chunked-body-stack-overflow-cve-2013-2028) | nginx | signedness -> stack overflow | 2 | E |
| [B-09](#b-09-yaml-cpp-unbounded-recursion-stack-exhaustion-cve-2017-5950) | yaml-cpp | stack exhaustion (recursion), C++ | 2 | E |
| [B-10](#b-10-openssh-compat_kex_proposal-double-free-cve-2023-25136) | OpenSSH | double free | 2, 4 | M |
| [B-11](#b-11-openssl-bio_new_ndef-error-path-use-after-free-cve-2023-0215) | OpenSSL | error-path UAF | 2, 4 | M |
| [B-12](#b-12-sqlite-window-function-use-after-free-cve-2019-5018) | SQLite | use-after-free | 1, 2 | E |
| [B-13](#b-13-lua-54-emergency-gc-use-after-free-in-luav_finishset) | Lua 5.4 | UAF via GC state (ENOMEM path) | 1, 3 | E |
| [B-14](#b-14-lua-54-_env-const-miscompile-heap-over-read-cve-2022-28805) | Lua 5.4 | compiler codegen -> heap over-read | 1, 2, 6 | E |
| [B-15](#b-15-assimp-bvh-loader-dangling-vector-reference-6219) | Assimp | C++ object lifetime (UAF) | 1, 2 | M |
| [B-16](#b-16-curl-telnet-uninitialized-stack-disclosure-cve-2021-22925) | curl | uninitialized memory | 2 | E |
| [B-17](#b-17-polkit-pkexec-argc0-out-of-bounds-pwnkit-cve-2021-4034) | polkit | OOB read/write, env logic | 2, 4 | M |
| [B-18](#b-18-smallvec-insert_many-buffer-overflow-rustsec-2021-0003) | smallvec (Rust) | Rust unsafe heap overflow | 2 | E |
| [B-19](#b-19-libuv-uv_async_send-lost-wakeup-data-race-189) | libuv | data race (lost wakeup) | 3, 5 | M |
| [B-20](#b-20-musl-a_store-missing-storeload-barrier-soft-deadlock) | musl | atomics / memory ordering | 1, 5 | H |
| [B-21](#b-21-glibc-pthread_cond_signal-lost-wakeup-bz-25847) | glibc | lost wakeup in condvar algorithm | 1, 3, 5 | H |
| [B-22](#b-22-memcached-shutdown-lost-wakeup-deadlock-on-sigterm) | memcached | signal + lost wakeup deadlock | 3, 5 | M |
| [B-23](#b-23-memcached-slab-mover-vs-lru-lock-order-deadlock) | memcached | lock-order deadlock | 1, 5 | H |
| [B-24](#b-24-grpc-go-client-keepalive-deadlock-1460) | grpc-go | Go channel + mutex deadlock | 3, 5 | E (kernel) / M |
| [B-25](#b-25-moby-devicemapper-ab-ba-deadlock-4951) | moby (Go) | lock-order (AB-BA) | 5 | E (kernel) |
| [B-26](#b-26-openssh-regresshion-signal-handler-race-cve-2024-6387) | OpenSSH | async-signal-unsafe handler | 2, 3, 4 | M |
| [B-27](#b-27-openssl-drbg-not-reseeded-after-fork-cve-2019-1549) | OpenSSL | fork / multi-process | 2, 4 | E |
| [B-28](#b-28-curl-fflush-not-retried-on-eintr-17061) | curl | error path (EINTR) | 3 | E (with injection) |
| [B-29](#b-29-redis-replica-exits-on-aborted-diskless-load-short-read-14085) | Redis | error path (short read), state | 3 | M |
| [B-30](#b-30-redis-replica-leaks-rdb-temp-file-descriptor-12678) | Redis | fd leak | 1, 3 | E |
| [B-31](#b-31-runc-leaked-cgroup-fd-container-escape-cve-2024-21626) | runc (Go) | fd leak, fork/exec | 2, 4 | H |
| [B-32](#b-32-libuv-deferred-epoll_ctl_del-ghost-events-4323) | libuv | epoll / io_uring (kernel-adjacent) | 1, 3 | M |
| [B-33](#b-33-redis-bitop-double-key-lookup-perf-regression-15970) | Redis | perf regression | 5 | E |
| [B-34](#b-34-openssl-30-lock-contention-in-handshakes-23388--17064) | OpenSSL | lock contention | 4, 5 | M |
| [B-35](#b-35-pcre2-jit-out-of-bounds-read-cve-2022-1586) | PCRE2 | JIT code OOB read | 2, 6 | E |
| [B-36](#b-36-luajit-fold-rule-miscompiles-unsigned-division-1499) | LuaJIT | JIT miscompile | 1, 6 | E |
| [B-37](#b-37-openssl-ccs-injection-state-machine-cve-2014-0224) | OpenSSL | TLS state machine logic | 2, 4 | M |
| [B-38](#b-38-glibc-ldso-looney-tunables-buffer-overflow-cve-2023-4911) | glibc ld.so | heap overflow before `main` | 1, 2, 6 | H |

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

Read from `docker-compose.yml` and `seccomp/ptrace.json` on 2026-12-05. These decide which entries can run without changing the sandbox:

- **Capabilities:** `cap_drop: ALL`, `cap_add: SYS_PTRACE, KILL`, `no-new-privileges:true`. Setuid binaries (B-02 sudo, B-17 pkexec) do not gain privilege. The memory bug still reproduces as an ordinary user or as uid 0 inside the container. Anything that needs namespaces or mounts (B-31 runc) does not run.
- **seccomp:** default `SCMP_ACT_ERRNO`; `io_uring_setup`, `io_uring_enter`, `io_uring_register`, `perf_event_open`, `personality`, `unshare`, `mount` are not in the allow list. B-32 needs io_uring. B-33/B-34 would benefit from `perf_event_open`. Disabling ASLR via `personality(ADDR_NO_RANDOMIZE)` is blocked.
- **Toolchains:** `c-gnu` (gcc, g++, make, cmake, perl, pkg-config), `rust-stable`, `python3`, `node22`. There is no Go toolchain (B-24, B-25, B-31) and no meson or autoreconf; use release tarballs that ship `configure`. Several entries need extra `-dev` packages (OpenSSL for B-10/B-26, glib for B-17).
- **Network:** the bridge network allows local servers and clients inside the container (B-01, B-06, B-16, B-29, B-30); none of the entries needs outbound access after the source is fetched.

## Bugs
