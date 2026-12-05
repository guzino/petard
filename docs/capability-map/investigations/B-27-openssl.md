# B-27 OpenSSL: DRBG not reseeded after fork (CVE-2019-1549)

- **Upstream:** [advisory 2019-09-10](https://openssl-library.org/news/secadv/20190910.txt) (CVE-2019-1549, fixed in 1.1.1d); fix commit [1b0fe00](https://github.com/openssl/openssl/commit/1b0fe00e2704b5e20334a16d3c9099d1ba2ef1be) "drbg: ensure fork-safety without using a pthread_atfork handler" (PR #9802)
- **Version built:** `OpenSSL_1_1_1c` release tarball (sha256 `f6fb3079ad15076154eda9413fed42877d668e7069d9b87396d0804fdb3f4c90`), `./config -d no-shared`, `make build_libs` (static `libcrypto.a`, `-O0 -g`)
- **Outcome:** root cause found with Petard and proven in memory in both processes, but only after a hand-made workaround to keep the forked child (Petard releases it). The child was captured by patching a `jmp .` into the child-only branch of `main`, then `attach`ing it.
- **Wall time and tool calls:** about 75 minutes. About 160 MCP tool calls (about 60 by hand, the rest in two scripted proof runs of about 50 each). Shell calls: build (3), `ps` / `/proc` (3), one `kill -STOP` to unblock a hung `continue`.

## Reproduction

Container `petard-inv-openssl` (image `petard-control:capmap`, settings from the README). The image has no `curl` or `wget`, so the tarball was fetched on the host and copied in with `docker cp`.

`/workspace/repro/forkrand.c`: one `RAND_bytes(16)` in the parent (this instantiates and seeds the master and public DRBGs), then `fork()`, then `RAND_bytes(16)` in both processes, printing pid and hex. Built with `gcc -g -O0 -I.../include forkrand.c libcrypto.a -lpthread -ldl`.

```c
int main(void)
{
    dump("seed  ");               /* instantiates and seeds the DRBGs */
    pid_t pid = fork();
    if (pid == 0) { dump("child "); _exit(0); }
    dump("parent");
    waitpid(pid, NULL, 0);
    return 0;
}
```

**First observation (shell, 3 runs):** parent and child print **different** bytes every time:

```
seed   pid=5960 c4ecd2e1c76ccd91e40fa33f86d1ad6a
parent pid=5960 76ce980fbe53650ebb751af20635a44f
child  pid=5961 d93462ac7b93063b5a027409e4653b76
```

The corpus line ("deterministic: parent and child print the same random bytes") does not hold for `RAND_bytes` on 1.1.1c. `RAND_bytes` mixes "additional data" (thread id plus a 32-bit timer value) into each generate call, and that hides the shared state (see step 13). A deterministic shell trigger needs the DRBG API without additional input: `RAND_DRBG_generate(RAND_DRBG_get0_public(), buf, 16, 0, NULL, 0)` (`forkrand_noadin.c`) prints identical parent and child bytes on every run:

```
parent pid=6060 e2779be35925f9866702f8875dd058fe
child  pid=6061 e2779be35925f9866702f8875dd058fe
```

## Investigation log

Blind start: symptom only ("forked child may share RNG state"). I read OpenSSL source while debugging (`grep fork crypto/rand`) but read the fix commit only after the in-memory proof.

1. `launch forkrand`, `set_breakpoint RAND_DRBG_generate`, `continue`, `backtrace`: the first hit is the public DRBG being instantiated from the master (`RAND_bytes > drbg_bytes > RAND_DRBG_get0_public > drbg_setup > RAND_DRBG_instantiate > rand_drbg_get_entropy > RAND_DRBG_generate`). Symbols, files and lines in the static libcrypto all resolve.
2. `set_breakpoint RAND_DRBG_bytes`, `continue`, `frame_locals`: it stops in the prologue, and Petard says the parameters are not stored yet and suggests `+0x14`. `evaluate rdi` gives the public `RAND_DRBG *`.
3. `type_layout RAND_DRBG addr=<rdi> depth=2 fields=[...]` shows the whole DRBG in one call: `parent` (master), `fork_count = 0`, `reseed_gen_counter`, `state`, and the CTR-DRBG `data.ctr.K` / `data.ctr.V` addresses. This worked very well. `reseed_prop_counter` prints as `?` with no size or value (defect D1).
4. `read_memory rand_fork_count` returns `0`. The global resolves by name.
5. `set_breakpoint forkrand.c:20` (after `fork`), `continue`. The stop is an ordinary breakpoint stop. **Its stdout already contains the child's line** `child pid=5998 1ced...`: the child was released and ran to `_exit` before control returned. The stop reason says nothing about a fork, and `list_targets` shows only the parent. `ps` shows the child as `<defunct>`. **STALL 1** (no follow-fork, no fork event).
6. Workaround, using Petard only: in a fresh run, stop at `forkrand.c:19` (before the `fork` call), `disassemble main` to find the child-only branch (`main+0x25`, right after `jne`), `write_memory main+0x25 "ebfe"` (`jmp .`). The child inherits the patched page and spins. The parent takes `jne` past it. At `forkrand.c:20`, `frame_locals names=[pid]` gives the child pid (6012). `ps` showed it at 99.7% CPU with `TracerPid: 0`.
7. `attach 6012` works (Yama allows it because the child descends from petard-control). `list_targets` now has 2 targets, and the child has `breakpoints: 0`. `get_regs` / `backtrace` show the child at `main+0x25 (forkrand.c:20)`. Then `write_memory main+0x25 "488d"` restores the original bytes in the child, and again in the parent after `select_target`. **STALL 2** (manual capture costs about 8 calls and needs knowledge of the binary; the child gets none of the parent's breakpoints).
8. Child: `set_breakpoint RAND_DRBG_bytes`, `continue`, `rdi` gives public DRBG `0x5b46db957820`. Parent: `select_target 6009`, same breakpoint, `continue`, `rdi` gives the same address.
9. I compared the public and master DRBGs of both processes with a 25-line helper script (`type_layout` + `read_memory` per DRBG, per target) and diffed the output by eye. **STALL 3** (no cross-target compare).

   | | parent 6009 | child 6012 |
   |---|---|---|
   | `rand_fork_count` | 0 | 0 |
   | public `fork_count` / `reseed_gen_counter` | 0 / 2 | 0 / 2 |
   | public `V` | `6428b067b2649040bcb7df1907869756` | same |
   | public `K` | `2bd15349...941bffc1` | same |
   | master `V` | `5b55c328c8a5f5bbafc93dace1956fe8` | same |
   | master `K` | `3ac48b8d...b8f42111` | same |

   Both processes are about to generate from byte-identical CTR-DRBG state, and the child's `drbg->fork_count == rand_fork_count`, so the check in `RAND_DRBG_generate` (`drbg_lib.c:606`) will not reseed.
10. Why is `rand_fork_count` still 0 in the child? It is only incremented by `rand_fork()` from `OPENSSL_fork_child()`, which is registered with `pthread_atfork` from `fork_once_func`. `lookup_symbol fork_once` finds `fork_once_control`, and `read_memory fork_once_control 4` returns `00000000`: the `pthread_once` never ran, so **no atfork handler is registered**. That only happens through `openssl_init_fork_handlers()`, which runs only when `OPENSSL_init_crypto` gets `OPENSSL_INIT_ATFORK`. The default path never sets that flag. Root-cause hypothesis complete.
11. To find what makes the `RAND_bytes` outputs differ: `set_breakpoint rand_unix.c:647` (in `rand_pool_add_additional_data`), `continue`, `backtrace` (`RAND_DRBG_bytes > rand_drbg_get_additional_data > ...`). `frame_locals` shows `local data: struct <anon> @0x7fff99b8ee20` with no members: an anonymous struct cannot be expanded, and `type_layout` needs a type name. **STALL 4** (small). I read the 16 bytes raw: `tid = 0x7f5785986740` (the **same** in parent and child, since `pthread_self` is inherited) and `time = 0x01ae0a5a` in the parent vs `0xff85f8d8` in the child. Only 32 timer bits separate the two streams, which matches the advisory's "partial mitigation".
12. Hang: in the first scripted proof run I resumed the parent while the attached child was still stopped. The parent blocked in `waitpid` (`wchan do_wait`) and the `continue` never returned. **The whole MCP server blocked**: a second TCP connection could not even complete `initialize` within 30 s, so `stop` could not be sent. Recovered from the shell with `kill -STOP <parent>`, which made the hung `continue` return. **STALL 5** / defect D2.
13. Child output attribution: the attached child's `RAND_bytes` line arrives in the **parent's** stop `output` and `read_output` (one shared pipe captured under the launched pid). A `continue` on the child that ran to `_exit` carried no output. That was confusing at first, though harmless here.

## In-memory proof

All of it was done live with `write_memory`, with no source change.

**A. Same state means same bytes** (run 1 by hand, confirmed by `proofb.py nobump`). In each process, at `rand_unix.c:647`, `write_memory <data+8> 8877665544332211` pins the additional-input timer to the same value. Both then print the **same** output:

```
parent pid=6009 d814ef20dab00bd293c49514d9b51137
child  pid=6012 d814ef20dab00bd293c49514d9b51137
```

(repeated in a fresh process pair: `efac40ffc98df5ec61463d5a2e052f87` in both). After the fork the parent and child differ only in the 32-bit timer, so the DRBG state itself is shared.

**B. Doing what the atfork handler would do fixes it** (`proofb.py bump`). Same procedure, plus `write_memory rand_fork_count 01000000` in the child only, which is the effect of `OPENSSL_fork_child() > rand_fork()`. With the timer still pinned to the same value in both:

```
child  pid=6046 7eb17d4d363e77473c3781888a4dbda5
parent pid=6043 9049a9520f24ff84d525affddebac543
```

After the call, `type_layout` on the child's master DRBG shows `fork_count = 1` and a fresh `V` (`a9866bad...`); the parent's master keeps `fork_count = 0` (`V 414f540a...`). The fork-count mismatch made the child reseed both DRBGs from OS entropy. That proves the missing fork notification (atfork handler not registered by default) is the cause.

## Stalls and capability gaps

| # | What I needed | Petard could not | Workaround | Capability ID | Cost |
|---|---|---|---|---|---|
| 1 | Keep the forked child under control at its first instruction after `fork` | Forked children are always released (`debug.rs` fork handling); the child ran to `_exit` inside the parent's `continue` | Second run with a manual capture (row 2) | C-EXE-07 | 1 lost run, about 6 calls |
| 2 | Get the child into the session | No `follow_fork`; `attach` works only once the child is parked | Before `fork`, `disassemble main`, `write_memory` `jmp .` into the child-only branch, read the child pid from a local, `attach`, restore bytes in both processes | C-EXE-07, C-EXE-21 | about 8 calls per run; needs a child-only code path and source knowledge |
| 3 | Know a fork happened, and the child pid | The stop result and IR carry no fork event; `list_targets` has no `parent_pid` | Read `pid` from `frame_locals`; `ps` from the shell | C-EXE-21 | 2 calls plus shell |
| 4 | Child inherits the parent's breakpoints | The attached child starts with `breakpoints: 0`; every breakpoint was re-planted by hand | Same `set_breakpoint` calls repeated per target | C-EXE-07 | about 4 calls per run |
| 5 | Compare the same struct and globals in two processes | No cross-target read or diff; each comparison needs `select_target` + N reads per side | 25-line Python helper, diffed by eye | C-MEM-10 (cross-process variant), C-EXE-07 | about 14 calls per compare |
| 6 | Read the members of a local of anonymous struct type | `frame_locals` shows `struct <anon>` with no members; `type_layout` needs a name | Raw `read_memory` 16 bytes plus reading the source for the layout | C-BIN-10 (typed locals) | 2 calls plus source reading |
| 7 | Interrupt or time out a `continue` that will never stop (parent in `waitpid` on a stopped traced child) | `continue` blocks without a cap and the server blocks all connections, so `stop` cannot be sent | `kill -STOP <pid>` from the shell | C-EXE-07 (multi-target event loop, `waitpid(-1)`), C-EXE-09 (interrupt), C-EXE-27 | 1 lost scripted run, about 4 minutes |
| 8 | Know that a traced child stopped by the debugger will deadlock its parent's `waitpid` | No warning that other targets are stopped when resuming one | Order the script: finish the child first | C-EXE-07 | 1 retry |

Things that worked well: `type_layout addr= depth=2 fields=` on a 360-byte DRBG with a nested CTR union (one call per DRBG); symbol resolution of statics (`rand_fork_count`, `fork_once_control`, `master_drbg`) in a static archive; `file:line` breakpoints in libcrypto sources; `frame_locals` prologue warning; `write_memory` code patching with a `disassemble` that reports original bytes under breakpoints; multi-target `attach` + `select_target` with per-target breakpoint tables; `continue` stop results carrying target stdout.

## Petard defects found

- **D1 `type_layout` cannot show `volatile` members.** `type_layout {"type":"RAND_DRBG","addr":"0x5eef0ebf0820","fields":["reseed"]}` returned `"+0x88 reseed_prop_counter: ? @0x5eef0ebf08a8"`, with no type name, size or value. The member is `TSAN_QUALIFIER unsigned int` (`volatile unsigned int` in this build). Expected: `volatile unsigned int [4] @... = N`. A DW_TAG_volatile_type (probably also `const`/`_Atomic` wrappers on scalars) is not looked through.
- **D2 A blocked `continue` freezes the whole MCP server.** Sequence: two targets (launched parent 6021, attached child 6024 left stopped); `select_target 6021`; `continue`. The parent blocks in `waitpid` on the stopped child, so no ptrace event ever arrives. The `continue` call never returned (client timed out at 180 s), and a new TCP connection could not complete `initialize` within 30 s, so `stop` was unreachable. It recovered only after an external `kill -STOP 6021`. Expected: `continue` returns on a deadline (like the 120 s `log_limit` cap), or `stop` is served on another connection, or at least other connections are not blocked. A resume-while-a-sibling-is-stopped warning would also have prevented it.
- **Minor (not a correctness defect):** `disassemble` names direct calls to local functions (`<dump>`) but not PLT calls (`call 0x5eeed2b6d6c0` for `fork@plt`, `_exit@plt`, `waitpid@plt`). It slowed finding the `fork` call (C-BIN area, PLT symbolization).

## Comparison with ground truth

Advisory: the 1.1.1 fork protection "was not being used in the default case". A high-precision timer mixed in as additional data is a partial mitigation only. Applications calling `OPENSSL_init_crypto(OPENSSL_INIT_ATFORK)` are not affected.

The investigation matches it on every point: the atfork handler was never registered (`fork_once_control == 0`), so `rand_fork_count` stays 0 in the child and the cloned DRBG state (identical `K`/`V`) is used without reseeding; the only difference between the streams is a 32-bit timer value in the additional input (tid is identical after `fork`). Forcing the counter in the child (what the handler would do) makes it reseed.

The fix (1b0fe00, 1.1.1d) removes the `pthread_atfork` dependency altogether: each DRBG stores a `fork_id` from `openssl_get_fork_id()` (= `getpid()`), and `RAND_DRBG_generate` reseeds when it changes. It also adds `test_drbg_reseed_after_fork`. The in-memory proof B is the live equivalent of that check firing.

Note for the corpus: the B-27 row says the bug is "deterministic: parent and child print the same random bytes". That holds only for DRBG calls without additional input (`RAND_DRBG_generate(..., NULL, 0)`), or when the timer bits collide. With plain `RAND_bytes` the outputs differ and the bug is visible only in memory, which makes it a better test of in-memory proving than of output diffing.

## Score updates

- **C-EXE-07 follow-fork:** raise U. It was the blocking capability: without the manual `jmp .` trick the bug cannot be debugged in the child at all, and that trick does not generalize (it needs a child-only branch and a known binary layout; a pre-forking server forks inside a library). Each run cost about 12 extra calls (rows 1, 2, 4).
- **C-EXE-21 fork catchpoint:** raise U. A stop at `PTRACE_EVENT_FORK` with the child pid would have replaced the pid-from-local and `ps` steps.
- **C-MEM-10 memory diff:** raise U, and add a cross-target mode ("same range or struct in pid A vs pid B"). That is the natural evidence for every fork-state bug.
- **C-EXE-09 interrupt and C-EXE-27 / multi-target event loop:** raise U because of D2. With two traced processes, one `continue` must not block the server or other targets.
- **C-BIN-10 typed evaluator / anonymous struct locals:** small raise (row 6), plus defect D1 (volatile members).
