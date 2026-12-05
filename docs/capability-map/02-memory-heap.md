# 02 - Memory and heap state

Scope: Allocator introspection (glibc ptmalloc, jemalloc, tcmalloc, mimalloc), watchpoints on ranges, memory diff between stops, shadow memory and sanitizer integration (ASan/MSan/HWASan reports linked to live state), core dumps (read and write), pkeys / ARM MTE, mappings and permissions, stack canaries and unwinding through corrupted stacks.

Entry format and scoring: [README](README.md).

Research pass: 2026-12-05, from a code read of this worktree plus vendor docs and source. The bug corpus is still empty, so every U is an estimate (`?`). External claims cite their source; anything not checked against a primary source is marked *unverified*.

## Ranked summary (this file)

Highest P first. P = (2U + D + X) / C.

| Rank | ID | Capability | Petard today | U | D | X | C | P |
|---|---|---|---|---|---|---|---|---|
| 1 | C-MEM-05 | ASan report capture: stop before the runtime dies, structured report | Missing | 3? | 2 | 2 | 1 | **10.0** |
| 2 | C-MEM-12 | Memory-fault decoding: siginfo `si_addr`/`si_code` classified against maps and heap | Missing | 3? | 3 | 1 | 1 | **10.0** |
| 3 | C-MEM-10 | Memory diff between stops (ranges, then written-page scan) | Partial | 2? | 3 | 2 | 1 | **9.0** |
| 4 | C-MEM-06 | ASan shadow lookup and poison/unpoison with no inferior call | Missing | 2? | 2 | 2 | 1 | **8.0** |
| 5 | C-MEM-13 | Memory search, pointer scan, telescope | Missing | 2? | 3 | 1 | 1 | **8.0** |
| 6 | C-MEM-18 | Address classification and mapping detail (`xinfo`, smaps, guard pages) | Partial | 2? | 3 | 1 | 1 | **8.0** |
| 7 | C-MEM-19 | Allocator and sanitizer debug launch profiles | Partial | 2? | 2 | 2 | 1 | **8.0** |
| 8 | C-MEM-11 | Enforced memory guards (constraints that the control process actually checks) | Partial | 1? | 2 | 3 | 1 | **7.0** |
| 9 | C-MEM-03 | Allocation history: malloc/free lifecycle per pointer with backtraces | Missing | 3? | 3 | 2 | 2 | **5.5** |
| 10 | C-MEM-01 | glibc ptmalloc introspection (arenas, bins, tcache, chunk at address) | Missing | 3? | 3 | 1 | 2 | **5.0** |
| 11 | C-MEM-23 | Live patch list and revert | Partial | 1? | 2 | 1 | 1 | **5.0** |
| 12 | C-MEM-21 | Type-aware memory views (expressions, arrays, pointers, dynamic type) | Partial | 3? | 3 | 0 | 2 | **4.5** |
| 13 | C-MEM-02 | Heap integrity scan and `try_free` | Missing | 2? | 2 | 2 | 2 | **4.0** |
| 14 | C-MEM-08 | Runtime-helper calls (`malloc_usable_size`, `__asan_describe_address`, `mallctl`) | Missing | 2? | 3 | 1 | 2 | **4.0** |
| 15 | C-MEM-09 | Watch ranges beyond 4 debug registers (page-protection and software watch) | Partial | 2? | 3 | 1 | 2 | **4.0** |
| 16 | C-MEM-17 | Stack canaries and unwinding through corrupted stacks | Partial | 2? | 2 | 2 | 2 | **4.0** |
| 17 | C-MEM-25 | Dump a region to a file and load a file into memory | Missing | 1? | 2 | 0 | 1 | **4.0** |
| 18 | C-MEM-07 | MSan, HWASan and UBSan support | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 19 | C-MEM-15 | Write a core dump of the live target (gcore) as review evidence | Missing | 1? | 3 | 1 | 2 | **3.0** |
| 20 | C-MEM-22 | Valgrind Memcheck backend (V-bits, `who_points_at`, leak check) | Missing | 1? | 2 | 2 | 2 | **3.0** |
| 21 | C-MEM-14 | Leak detection on a live process (conservative reachability scan) | Missing | 1? | 2 | 2 | 3 | **2.0** |
| 22 | C-MEM-24 | Heap usage statistics and growth attribution | Missing | 1? | 1 | 1 | 2 | **2.0** |
| 23 | C-MEM-04 | Other allocators: jemalloc, tcmalloc, mimalloc, musl mallocng, Rust | Missing | 1? | 2 | 1 | 3 | **1.7** |
| 24 | C-MEM-16 | Read core dumps and minidumps as post-mortem targets | Missing | 1? | 3 | 0 | 3 | **1.7** |
| 25 | C-MEM-20 | Protection keys (PKRU / POE) and ARM MTE tags | Missing | 0? | 1 | 2 | 2 | **1.5** |

Reading the table: the top of the list is cheap plumbing (C=1) that turns signals Petard already receives into evidence an agent can act on: why the process faulted (C-MEM-12), what ASan already knows (C-MEM-05, C-MEM-06), what changed since the last stop (C-MEM-10). Allocator introspection (C-MEM-01, C-MEM-03) is the largest table-stakes gap for domain 2 and costs more.

## What Petard has today

Code read on 2026-12-05 of `crates/control/src/` (control process, MCP), `crates/ui/src/memory/` (human Memory tab), `seccomp/ptrace.json`, `docker-compose.yml`, `Dockerfile`.

**Memory read / write (agent, MCP)**

- `read_memory` (`crates/control/src/mcp.rs:351`): address as integer, hex, symbol, `symbol+off`, `module!symbol` or `file:line`; output is `data_hex`. Up to 1 MiB per call (`crates/control/src/debug.rs:978`). Reads with `process_vm_readv`, falls back to `PTRACE_PEEKDATA` word reads (`read_proc_mem`, `debug.rs:3622`), then per page through `ProcPtraceSource`, so unreadable pages come back as `holes` instead of failing the whole range (`debug.rs:986-1005`, `crates/control/src/memory/source.rs:4-9`). Planted `int3` bytes are masked back to the originals (`masked_breakpoints`, `memory/source.rs:155-157`).
- `write_memory` (`mcp.rs:363`): raw hex, or one struct field by name (`type` + `field` + `value`, encoded from DWARF, scalars only, range-checked; `debug.rs:1400` `plan_field_write`). `process_vm_writev` first, then `PTRACE_POKEDATA`, so writes into read-only text work (`write_proc_mem`, `debug.rs:3647`). A write over a software breakpoint keeps the breakpoint armed and adopts the new byte as its original (`keep_breakpoints_armed`, `debug.rs:1112`).
- Every agent read and write is evidence: an IR `AddressRange` / `Patch` node with SHA-256 digests of the bytes, before and after (`debug.rs:1007-1021`, `debug.rs:1065-1097`), and a lock-isolated ledger of operations: 10,000 per target, payloads capped at 4 KiB, full-slice SHA-256 always kept, 8 exited targets retained for post-mortem (`crates/control/src/memory/ledger.rs:4-13`, `ledger.rs:22-26`). Ledger records can be cited by a review revision (`ledger.rs:369` `cite_for_revision`).
- `evaluate` (`mcp.rs:521`, `debug.rs:2523`): registers, literals and `*(u8|u16|u32|u64)ADDR` only (docs/tools.md "evaluate"). No C expressions, no arrays, no pointer-chasing syntax.

**Typed views**

- `type_layout` (`mcp.rs:422`, `debug.rs:1292`): DWARF layout of a struct/union/typedef; with `addr`, each member's address and scalar value, pointer values that land on a symbol are labelled, nested members expand to `depth` 4, `fields` filter.
- `frame_locals` (`mcp.rs:457`, `debug.rs:1929`): parameters and locals of any frame with DWARF location and scalar value. Register-held variables only in frame 0 (callee-saved registers are not unwound).

**Watchpoints**

- `set_breakpoint` with `kind = watch_write | watch_rw` (`mcp.rs:394`): x86_64 DR0-DR3, `len` 1/2/4/8, address must be aligned to `len` (`debug.rs:1603-1612`). Shares the 4 slots with hardware execute breakpoints. Installed in every thread, and in new threads (`install_hw_all`, `debug.rs:3403`). The stop reports old and new bytes and the instruction after the access (`debug.rs:3262-3300`, DR6 decode). `condition` and `action: "log"` work on watchpoints, and `hit_summary` groups logged watch hits by writing line with old/new value counts (`mcp.rs:409`).
- No read-only watch (x86 has none), no range watch wider than 4 x 8 bytes, no software / page-protection watch.

**Mappings**

- `maps` (`mcp.rs:532`, `debug.rs:2458`): `/proc/<pid>/maps` entries (start, end, perms, path). The registry keeps every maps field (`memory/mod.rs:27-60`), flags executable anonymous regions as JIT-like (`memory/mod.rs:96`), and tracks a digest and an added/removed delta between refreshes (`memory/mod.rs:129`, `memory/mod.rs:145`). No `smaps`, no `pagemap`, no "what is this address" query for the agent (the ledger labels each op with its region, `mcp.rs:924`).

**Stack**

- `backtrace` (`mcp.rs:446`, `debug.rs:1852`): `.eh_frame` CFI first, frame-pointer chain as fallback (`unwind_step`, `debug.rs:4097`). Ends with a reason: `outermost_frame`, `stack_not_advancing`, `unreadable_frame`, `no_unwind_info`. No canary check, no heuristic stack scan when CFI and frame pointers both fail, no return-address validation.

**Signals and faults**

- `StopReason` (`debug.rs:36-61`) has `kind`, `signal`, `location`, `watch`, but no `siginfo`: no fault address, no `si_code`. `PTRACE_GETSIGINFO` is used only to tell an `int3` from a debug-register trap (`debug.rs:3455`). SIGSEGV/SIGBUS/SIGILL/SIGFPE stop `continue` and are delivered on resume (`crates/control/src/threads.rs:160`).

**Memory guards (constraints)**

- `apply_constraint` (`mcp.rs:568`) accepts an undocumented `memory` object `{target_id, addr, len, rule, expr?, region?}` (handler `mcp.rs:1177`; the MCP input schema at `mcp.rs:568-581` does not list it). Rules: `no_agent_write`, `value_eq`, `value_in`, `invariant` (`crates/control/src/ir.rs:50-67`). The guard is linked to its containing `MemoryRegion` IR node (`ir.rs:1042`). `list_memory_guards` lists active ones (`mcp.rs:669`, `ir.rs:1100`).
- Guards are **advisory**: the spec is documented "advisory in v1" (`ir.rs:17`), and no code path checks a guard on `write_memory` or at a stop (no reference to the rules outside `ir.rs` validation and tests). The human UI draws them and lets a human add/retire them (`crates/ui/src/memory/guard.rs`, `crates/ui/src/memory/rail.rs:79`).

**Human surface (not agent-visible)**

- `/api/memory/{targets,maps,regs,ops,read,read_batch,eval}` served lock-free from the `MemoryView` registry (`memory/mod.rs:193-201`); reads capped at 64 KiB, batches at 64 ranges / 256 KiB (`memory/reads.rs:13-15`). Every resume bumps `epoch`, every write bumps `write_seq` (`memory/view.rs:11-13`), so a client knows when bytes are stale.
- Memory tab: virtualized hex canvas, provenance overlays from the ledger, region table, guard popover, pointer chase and go-to anchors (`crates/ui/src/memory/mod.rs:4-7`, `crates/ui/src/memory/anchors.rs:4`), register diff against the previous epoch (`crates/ui/src/memory/inspector.rs:100`). Pages from an older epoch are shown as stale, not diffed (`crates/ui/src/memory/cache.rs:4-8`).

**Not present anywhere in the tree** (searched `crates/control/src` for `malloc|tcache|arena|asan|sanitizer|pkey|mte|core|siginfo`): allocator awareness, sanitizer awareness, core file read or write, pkeys/MTE, memory search, leak detection, live-patch revert.

**Sandbox facts that matter for this area**

- Container: `cap_drop: ALL`, `cap_add: SYS_PTRACE, KILL`, `no-new-privileges`, seccomp `seccomp/ptrace.json` with default `SCMP_ACT_ERRNO` (`docker-compose.yml:55-62`, `seccomp/ptrace.json:2`). The target runs inside the same profile.
- Allowed: `ptrace`, `process_vm_readv`, `process_vm_writev`, `mmap`, `mprotect`, `madvise`. Not allowed: `personality`, `pkey_alloc`, `pkey_mprotect`, `pkey_free`, `perf_event_open`, `userfaultfd`, `memfd_create`, `process_madvise`, `pidfd_open`, `pidfd_getfd` (grep of `seccomp/ptrace.json`). A target that calls `pkey_alloc` gets `EPERM`.
- Image: Debian bookworm with `gcc`, `g++`, `libc6-dev`, `make`, `python3`; no `gdb`, `valgrind`, `clang`, `libc6-dbg` or debuginfod (`Dockerfile:69-83`). glibc 2.36 therefore has no debug types for `malloc_state` / `malloc_chunk` inside the sandbox. gcc's `-fsanitize=address` runtime (`libasan8`) should come in through gcc's dependencies (*unverified in the built image*).

## Entries

### C-MEM-01 glibc ptmalloc heap introspection

- **What:** Ask "which heap chunk holds this address, is it in use or free, and what is in the arenas, bins and tcache right now", with sizes, flags and decoded free-list pointers, on a stopped glibc target.
- **Mechanism:** Read glibc's allocator state through `process_vm_readv`: `main_arena` (a `struct malloc_state` in libc's `.data`), per-thread `tcache` (`tcache_perthread_struct`, pointed to by the TLS variable `tcache`), `mp_` (`struct malloc_par`), then walk chunks from each heap's start by `size & ~7`. Locate `main_arena` from symbols when `libc6-dbg` / debuginfod is present, else by heuristics (offset tables per glibc build, or scanning libc `.data` for a structure whose `top` points into `[heap]`). Decode safe-linked `fd` pointers in tcache and fastbins: `PROTECT_PTR(pos, ptr) = (pos >> 12) ^ ptr` since glibc 2.32. The layout is version dependent: fastbin infrastructure was removed upstream during the 2.43 cycle and the manual now says `glibc.malloc.mxfast` has no effect (release that ships it *unverified*), so the reader must key on the libc build. Arch independent apart from pointer size and alignment (16 on x86_64 and aarch64).
- **Petard today:** Missing. No allocator code in `crates/control/src`; `read_memory` and `type_layout` are the only building blocks, and `type_layout` cannot see glibc types because the image has no `libc6-dbg` (`Dockerfile:69-83`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** pwndbg (`heap`, `arena`, `arenas`, `bins`, `tcache`, `tcachebins`, `fastbins`, `smallbins`, `largebins`, `unsortedbin`, `top-chunk`, `malloc-chunk`, `hi` "find if an address belongs to a chunk", `mp`), symbols first and heuristics as fallback; gef (`heap chunks/chunk/arenas/bins/set-arena`, `main_arena` by known offset, bruteforce or manual). WinDbg `!heap -x` is the Windows analogue. Agent tools reach it only by passing raw pwndbg commands through (pwno-mcp lists heap helpers as future work).
- **Unblocks bugs:** corpus empty. Classes: use-after-free, double free, heap overflow into the next chunk header, tcache/fastbin poisoning, "freed then reused" state bugs.
- **Agent angle:** Two tools. `heap_chunk {addr}` returns the containing chunk (start, user pointer, size, flags `PREV_INUSE|IS_MMAPPED|NON_MAIN_ARENA`, in-use or which bin it sits in, safe-link-decoded `fd`/`bk`, arena, owning thread for tcache) in a few lines. `heap_bins {arena?, thread?}` summarises bins and tcache counts. Results become IR `HeapChunk` nodes linked to the `MemoryRegion`, so a projected fix can cite "chunk 0x5555...20 was in tcache[0x30] when `parse()` wrote to it". The agent should never have to page through `vis_heap_chunks` output.
- **Sandbox constraints:** None beyond today's (`process_vm_readv` is allowed). Adding `libc6-dbg` to the image makes symbol resolution exact for the image's own glibc; projects that ship their own libc still need the heuristic path.
- **Scores:** U=3? D=3 X=1 C=2 -> **P=5.0**
- **Sources:** [pwndbg glibc heap commands](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/glibc_heap), [pwndbg `hi`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/glibc_heap/hi.md), [pwndbg config: heuristics are now the fallback after symbols](https://github.com/pwndbg/pwndbg/blob/dev/docs/configuration/config.md), [gef heap](https://hugsy.github.io/gef/commands/heap/), [glibc safe-linking patch (PROTECT_PTR)](https://git.centos.org/rpms/glibc/blob/c8/f/SOURCES/glibc-rh1871383-1.patch), [glibc tunables manual (mxfast no effect)](https://sourceware.org/glibc/manual/latest/html_node/Memory-Allocation-Tunables.html), [Fedora update listing "malloc: Remove fastbin infrastructure"](https://bodhi.fedoraproject.org/updates/FEDORA-2025-36268e6616) (*release mapping unverified*), [pwno-mcp README](https://github.com/pwno-io/pwno-mcp).

### C-MEM-02 Heap integrity scan and `try_free`

- **What:** "Is the heap consistent right now, and if not, which chunk is the first broken one?" plus "what would `free(p)` do here?" without running it.
- **Mechanism:** Walk every arena's chunk list and check what glibc itself checks: size alignment and minimum, `prev_size` matching the previous free chunk, `PREV_INUSE` of the next chunk, `fd->bk == p && bk->fd == p` for doubly linked bins, tcache/fastbin entry alignment after safe-link decode ("unaligned tcache chunk detected"), tcache `counts` vs list length, chunks inside their heap bounds. `try_free` replays glibc's `free()` checks against current bytes (pure reads). Depends on C-MEM-01.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3.
- **Who has it:** pwndbg `try-free` ("Check what would happen if free was called with given address"), `find-fake-fast`, `vis-heap-chunks`; gef `heap chunks` walking; WinDbg `!heap -v` (validate) and `!heap -triage` (the only way to validate LFH). glibc's own runtime checks fire only at the next allocator call, often far from the corrupting write.
- **Unblocks bugs:** corpus empty. Classes: heap overflow detected late (`malloc(): corrupted top size`, `double free or corruption`), corruption that only aborts minutes later.
- **Agent angle:** `heap_check {arena?}` returns `ok` or the first N violations with chunk address and the check name. Run it at chosen breakpoints to bisect *when* the heap went bad (checked at stop k: ok, stop k+1: broken), then arm a watchpoint on the corrupted header (C-MEM-09) and re-run. Each result is cheap evidence for the review: "heap valid before `memcpy` at foo.c:120, chunk 0x... size field overwritten after".
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=2 C=2 -> **P=4.0**
- **Sources:** [pwndbg `try-free`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/glibc_heap/try-free.md), [pwndbg `vis-heap-chunks`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/glibc_heap/vis-heap-chunks.md), [WinDbg `!heap`](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap), [glibc safe-linking alignment checks](https://sources.debian.org/src/glibc/2.41-9/malloc/tst-safe-linking.c).

### C-MEM-03 Allocation history per pointer

- **What:** For any heap address: who allocated it (size, thread, backtrace, event number), who freed it, and whether it was reallocated since; plus live detection of double free and free of a non-heap pointer.
- **Mechanism:** Breakpoints (log action) on `malloc`, `calloc`, `realloc`, `reallocarray`, `free`, `posix_memalign`, `aligned_alloc`, `operator new/delete` entries and their return addresses; record args/return value, tid and a short CFI backtrace into a per-target ring keyed by address range. Stripped targets need the symbol from libc's dynamic symbol table, which is always present. Cost is one ptrace stop per call (thousands per second); a faster later step is an in-process ring buffer via injected `LD_PRELOAD` shim or uprobes (`perf_event_open`, not allowed today). With ASan, the runtime already keeps alloc/free stacks: read them through `__asan_get_alloc_stack` / `__asan_get_free_stack` (C-MEM-08).
- **Petard today:** Missing. `action: "log"` breakpoints and `hit_summary` (`mcp.rs:394`, `mcp.rs:409`) record hit counts per site and thread, not argument values or return values.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** heaptrace (traces glibc `malloc/calloc/free/realloc/reallocarray` of an x86_64 ELF, works on stripped binaries, `--break=N` hands operation N to gdb, attach by pid); pwndbg `track-heap` (GDB only; detects use after free); lldb `memory history` (alloc/free stacks, needs the ASan runtime); WinDbg page heap stack traces via `DPH_BLOCK_INFORMATION`; heaptrack and bytehound record every allocation with a stack but as profilers, not inside a debugger session. rr/Undo answer the same question by reverse execution (see 03).
- **Unblocks bugs:** corpus empty. Classes: use-after-free (find the free), double free, leaks by call site, "object freed by the wrong owner" in concurrent code.
- **Agent angle:** `heap_track {enable, sizes?, callers?}` then `alloc_history {addr}` returns 3-5 lines: `alloc #812 size 0x40 tid 2 at parse.c:88 <- handle.c:40`, `free #990 tid 3 at pool.c:12`, `realloc'd as #1004`. The event number lets the agent set a conditional stop on "operation #990" next run (heaptrace's `--break`). History records become IR evidence nodes; a UAF fix cites the free site and the later access.
- **Sandbox constraints:** None for the breakpoint version. An `LD_PRELOAD` shim writes into the workspace; uprobes need `perf_event_open` in `seccomp/ptrace.json` and `perf_event_paranoid` on the Docker Desktop / WSL2 kernel (*unverified*).
- **Scores:** U=3? D=3 X=2 C=2 -> **P=5.5**
- **Sources:** [heaptrace](https://github.com/Arinerron/heaptrace), [pwndbg `track-heap`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/linux_libc_elf/track-heap.md), [lldb memory history test](https://llvm.googlesource.com/llvm-project/+/3f55f8b4e5512e5d50a077800a190afb3aa65ffc/lldb/test/API/functionalities/asan/TestMemoryHistory.py), [ASan interface (`__asan_get_alloc_stack`, `__asan_get_free_stack`)](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/asan_interface.h), [WinDbg `!heap`](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap), [heaptrack](https://github.com/KDE/heaptrack), [bytehound](https://github.com/koute/bytehound).

### C-MEM-04 Other allocators: jemalloc, tcmalloc, mimalloc, musl mallocng, Rust

- **What:** C-MEM-01/02/03 for targets that do not use glibc malloc: jemalloc (FreeBSD libc, Redis, many Rust services via `tikv-jemallocator`), tcmalloc / gperftools, mimalloc, musl `mallocng` (Alpine), and custom pools.
- **Mechanism:** Detect the allocator from maps and symbols (`libjemalloc.so`, `je_mallctl`, `mi_malloc`, `tc_malloc`, musl `__malloc_context`), or for static Rust binaries from the `#[global_allocator]` static. Per-allocator readers: jemalloc extents and arenas (or call `mallctl` "stats.*", C-MEM-08), mimalloc pages and heaps (`mi_heap_visit_blocks`, *name from source, not the README*), musl `mallocng` meta areas and groups. Rust: the default global allocator is unspecified for binaries (in practice `System` = libc malloc on Linux), `cdylib`/`staticlib` are guaranteed `System`; `#[global_allocator]` can replace it once per crate graph.
- **Petard today:** Missing.
- **Domains:** 1, 2, 5.
- **Who has it:** pwndbg `jemalloc heap|extent-info|find-extent` and `mallocng explain|dump|vis|find|ctx|meta|slots...`; core_analyzer (ptmalloc, tcmalloc, jemalloc, mimalloc, Windows CRT, Darwin; core files and live processes); jemalloc's own `mallctl` / `malloc_stats_print` (JSON with `J`); mimalloc `MIMALLOC_SHOW_STATS=1`.
- **Unblocks bugs:** corpus empty. Classes: same as C-MEM-01 in Redis, Rust services, Alpine images.
- **Agent angle:** Same tool shape as C-MEM-01 with an `allocator` field in every answer, so the agent knows which model it is reading. Start with "which allocator owns this address" (cheap) and stats via helper calls; full walkers per allocator only when corpus bugs need them.
- **Sandbox constraints:** None.
- **Scores:** U=1? D=2 X=1 C=3 -> **P=1.7**
- **Sources:** [pwndbg jemalloc](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/allocators/jemalloc.md), [pwndbg mallocng](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/allocators/mallocng.md), [core_analyzer](https://github.com/yanqi27/core_analyzer), [jemalloc manual](https://jemalloc.net/jemalloc.3.html), [mimalloc README](https://github.com/microsoft/mimalloc), [Rust `std::alloc`](https://doc.rust-lang.org/std/alloc/index.html).

### C-MEM-05 ASan report capture: stop before the runtime dies

- **What:** When an ASan-instrumented target hits a bug, Petard stops *before* the process exits, with the live faulting frame selected and a structured report (bug type, access address and size, read/write, pc/sp/bp, alloc and free stacks, shadow bytes) attached as evidence.
- **Mechanism:** On launch, detect the ASan runtime (`libasan.so` in maps or `__asan_init` symbol). Plant a breakpoint on `__asan::ReportGenericError` (stops before the report is printed) or on `__sanitizer::Die` (after), or set `ASAN_OPTIONS=abort_on_error=1` so the end is a SIGABRT stop instead of `_exit` (default `abort_on_error` is false on Linux). Read the structured fields with the debugger API `__asan_report_present`, `__asan_get_report_{pc,bp,sp,address,access_type,access_size,description}` (needs an inferior call, C-MEM-08) or, with no inferior calls, parse the report text that Petard already captures from stderr (`read_output`). Must also set `detect_leaks=0`: LeakSanitizer stops the world with its own ptrace and fails under a tracer ("LeakSanitizer does not work under ptrace (strace, gdb, etc)"), so an ASan run under Petard otherwise ends in a fatal LSan error at exit.
- **Petard today:** Missing. Agent can do it by hand: `launch` with `env` `ASAN_OPTIONS`, `set_breakpoint` on the symbol (if resolvable), `read_output`. Nothing detects ASan or turns the report into evidence. `docs/tools.md` has no sanitizer guidance, so the LSan-under-ptrace failure is a trap today.
- **Domains:** 1, 2, 3, 4.
- **Who has it:** lldb (InstrumentationRuntime ASan plugin: stops with a stop reason such as "Use of deallocated memory", fetches report data through `__asan_get_report_*`, `memory history`); gdb by convention (`break __asan::ReportGenericError`); ASan wiki "AddressSanitizerAndDebugger". gdb-based MCP servers: *unverified*, none documents it.
- **Unblocks bugs:** corpus empty; nearly every OSS-Fuzz / CVE heap bug ships an ASan reproducer, so U is likely 3 once the corpus is filled.
- **Agent angle:** `launch {sanitizer: "auto"}` applies the options and breakpoints; the stop comes back as `kind = "sanitizer"` with `report: {tool: "asan", type: "heap-use-after-free", addr, size, write, alloc_stack, free_stack}` and the faulting user frame selected (not the runtime frame). The agent now has the process *alive at the bad access*, which neither the fuzzer log nor a file-only agent has: it can read the freed object, try the fix with `write_memory`, and `project` with the report as evidence.
- **Sandbox constraints:** ASan reserves a large shadow (`(addr >> 3) + 0x7fff8000` on x86_64) with `MAP_NORESERVE`; fine under the current profile. ASan calls `personality` only as a last resort to re-exec without ASLR when the layout is incompatible; `personality` is denied by `seccomp/ptrace.json`, so on hosts with high-entropy ASLR that fallback fails (*observed in source, not tested here*). `libasan8` presence in the image: *unverified*.
- **Scores:** U=3? D=2 X=2 C=1 -> **P=10.0**
- **Sources:** [ASan and debugger wiki](https://github.com/google/sanitizers/wiki/AddressSanitizerAndDebugger), [asan_interface.h (`__asan_report_present`, `__asan_get_report_*`)](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/asan_interface.h), [sanitizer_flags.inc (`abort_on_error`, `disable_coredump`)](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/sanitizer_common/sanitizer_flags.inc), [lsan_common.cpp ptrace hint](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/lsan/lsan_common.cpp), [asan_linux.cpp `TryReExecWithoutASLR`](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/asan/asan_linux.cpp), [lldb ASan runtime plugin source](https://llvm.googlesource.com/lldb/+/master/source/Plugins/InstrumentationRuntime/ASan/ASanRuntime.cpp), [ASan algorithm (shadow formula)](https://github.com/google/sanitizers/wiki/AddressSanitizerAlgorithm).

### C-MEM-06 ASan shadow lookup and poison/unpoison without inferior calls

- **What:** For any address in an ASan target: is it addressable, and if not, what poisoned it (heap left redzone, freed heap, stack redzone, use after return/scope, global redzone, container overflow, user poisoned), with a small redzone map around it. And the reverse: poison a range to prove "nothing should touch this".
- **Mechanism:** x86_64 Linux default mapping `shadow = (addr >> 3) + 0x7fff8000` (confirm at runtime with `__asan_get_shadow_mapping`, or by reading ASan's globals). Shadow byte 0 = all 8 bytes addressable, 1-7 = first k addressable, magic values from `asan_internal.h`: `fa` heap left redzone, `fd` freed heap, `f1/f2/f3` stack left/mid/right redzone, `f5` stack after return, `f8` use after scope, `f9` global redzone, `f6` init order, `f7` user poisoned, `fc` container overflow, `ac` array cookie, `ca/cb` alloca redzones, `fe` ASan internal. Reading and writing shadow is plain `read_memory`/`write_memory`; no call into the target. Writing `f7` over a range is what `__asan_poison_memory_region` does, so an agent can poison a field and let ASan catch the next access with a full report.
- **Petard today:** Missing. Possible by hand with `read_memory` if the agent knows the formula.
- **Domains:** 1, 2, 3.
- **Who has it:** gdb/lldb only through `call __asan_describe_address(p)` or by hand; pwndbg/gef have no ASan shadow command (*not found in pwndbg docs tree*). Nobody exposes it to agents.
- **Unblocks bugs:** corpus empty. Classes: off-by-N into redzones, use after scope, container overflows, "is this pointer still valid?" while stopped anywhere (not only at the report).
- **Agent angle:** `asan_shadow {addr, len?}` returns `addressable: false, reason: "freed heap (fd)", region: 0x...-0x...` plus a 3-line shadow map. `asan_poison {addr, len}` / `asan_unpoison` is an in-memory proving tool: poison the field you suspect is read after free, continue, and get a stop with a report naming the reader. Each poison is a ledger write and can be reverted (C-MEM-23).
- **Sandbox constraints:** None.
- **Scores:** U=2? D=2 X=2 C=1 -> **P=8.0**
- **Sources:** [ASan algorithm](https://github.com/google/sanitizers/wiki/AddressSanitizerAlgorithm), [asan_internal.h shadow magic values](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/asan/asan_internal.h), [asan_interface.h (`__asan_get_shadow_mapping`, `__asan_poison_memory_region`, `__asan_describe_address`)](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/asan_interface.h), [pwndbg command list](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands).

### C-MEM-07 MSan, HWASan and UBSan support

- **What:** Same report-capture and shadow-lookup story for the other sanitizers: uninitialized reads (MSan), tag mismatches (HWASan), undefined behaviour (UBSan).
- **Mechanism:** MSan x86_64 Linux: `shadow = addr ^ 0x500000000000`, origin = shadow + `0x100000000000` (`msan.h`); a shadow bit set means "uninitialized"; `__msan_get_origin` / `__msan_print_shadow` exist. HWASan: tag in the pointer's top byte (aarch64 TBI); memory tags in a shadow, one per 16-byte granule; API `__hwasan_get_tag_from_pointer`, `__hwasan_print_shadow`, `__hwasan_test_shadow`. x86_64 HWASan depends on Intel LAM (*support status unverified*). UBSan: `__ubsan_get_current_report_data` gives issue kind, message, file, line, column (lldb's UBSan plugin uses it); recoverable by default, so a breakpoint on `__ubsan_on_report` stops on each issue.
- **Petard today:** Missing.
- **Domains:** 1, 2, 3, 4.
- **Who has it:** lldb InstrumentationRuntime plugins (ASan, UBSan, TSan, MainThreadChecker). Valgrind Memcheck covers uninitialized reads without recompiling (C-MEM-22).
- **Unblocks bugs:** corpus empty. Classes: uninitialized-memory infoleaks, UB-dependent miscompiles, integer overflow on size computations.
- **Agent angle:** One `sanitizer` stop kind for all runtimes (C-MEM-05); `msan_shadow {addr,len}` returns which bytes are uninitialized and the origin stack id. MSan needs a fully instrumented build including libc++, so it is a project-level choice; UBSan is the cheapest to add to any build.
- **Sandbox constraints:** clang is not in the image (`Dockerfile:69-83`); gcc supports ASan/UBSan/TSan/HWASan (aarch64) but not MSan. MSan requires clang.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [msan.h mapping](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/msan/msan.h), [msan_interface.h](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/msan_interface.h), [hwasan_interface.h](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/hwasan_interface.h), [lldb UBSan runtime plugin](https://github.com/llvm/llvm-project/blob/main/lldb/source/Plugins/InstrumentationRuntime/UBSan/InstrumentationRuntimeUBSan.cpp), [ubsan_monitor.cpp](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/ubsan/ubsan_monitor.cpp).

### C-MEM-08 Runtime-helper calls for memory questions

- **What:** Let the agent ask the target's own runtime: `malloc_usable_size(p)`, `mallinfo2()`, `malloc_info(0, fp)`, `__asan_describe_address(p)`, `__asan_locate_address`, `__asan_get_alloc_stack`, `mallctl("stats.allocated")`, `mi_stats_print`, `__lsan_do_recoverable_leak_check` (with care, see C-MEM-14).
- **Mechanism:** Inferior function call: save registers, align the stack, push a return address that points at an `int3`, set `rip` and argument registers per the SysV ABI, continue the one thread, restore. This is C-EXE-14 (owned by [01](01-execution-os.md)); this entry is the allow-list of memory helpers and their result decoding. Calls that allocate or take locks can deadlock if another thread holds the malloc lock at the stop; restrict to read-only helpers or check the arena mutex first.
- **Petard today:** Missing (no inferior calls; `evaluate` reads only, `debug.rs:2523`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb `call`/`print f(x)`, lldb `expression`, WinDbg `.call`. lldb uses exactly this to fetch ASan report data.
- **Unblocks bugs:** corpus empty. Enables C-MEM-03 (ASan stacks), C-MEM-04 stats, C-MEM-24.
- **Agent angle:** Not a free-form `call` tool: a `runtime_query {helper, args}` with a fixed list of helpers, typed results, and a note in the ledger that a call ran code in the target (it mutates state, so it is a write-class operation for review).
- **Sandbox constraints:** None beyond ptrace.
- **Scores:** U=2? D=3 X=1 C=2 -> **P=4.0** (C drops to 1 once C-EXE-14 exists)
- **Sources:** [asan_interface.h](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/asan_interface.h), [lldb ReportRetriever (calls `__asan_get_report_*` by expression)](https://llvm.googlesource.com/llvm-project/+/890c4bece26e005cd9fa5511fe0efa7307794de5/lldb/source/Plugins/InstrumentationRuntime/Utility/ReportRetriever.cpp), [jemalloc `mallctl`](https://jemalloc.net/jemalloc.3.html).

### C-MEM-09 Watch ranges beyond 4 debug registers

- **What:** Watch a whole struct, buffer or page for writes (or any access), not just four aligned 1-8 byte slots; also watch an expression whose address changes.
- **Mechanism:** Three tiers. (1) Split a range across free DR slots (up to 32 bytes aligned), what gdb does when told to break a region into smaller watchpoints. (2) Page-protection watch: inject `mprotect(page, PROT_READ)` (or `PROT_NONE` for read watch) into the target, catch the SIGSEGV with `si_code = SEGV_ACCERR` and `si_addr` inside the page, filter by the watched sub-range, single-step the faulting instruction with the original protection restored, re-protect. Needs syscall injection (C-EXE-14 family) and siginfo (C-MEM-12). Frida's `MemoryAccessMonitor` and Electric-Fence style tools use the same idea, page granular. (3) Software watch: single-step and compare, gdb's fallback, "hundreds of times slower". `PERF_TYPE_BREAKPOINT` via `perf_event_open` is another DR front end, not more slots.
- **Petard today:** Partial. Hardware watchpoints only: 4 DR slots shared with hardware breakpoints, `len` 1/2/4/8, aligned (`debug.rs:1603-1612`, `mcp.rs:394`). Old/new bytes and log-mode counts are good (`debug.rs:3262-3300`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb (hardware, split ranges, software fallback, `watch -location`); lldb `watchpoint set expression -x size`; Frida `MemoryAccessMonitor` (page granularity, notifies on first access per page); Undo `last` walks back to the last change of an expression (record/replay, see 03).
- **Unblocks bugs:** corpus empty. Classes: "who scribbles over this 200-byte struct", heap header corruption from an unknown writer, stack buffer overflow into a neighbour.
- **Agent angle:** `set_breakpoint {kind: "watch_write", addr, len: 64}` just works: Petard picks DR split, then page protection, and says which (`mode: "dr" | "page" | "step"`) and the expected slowdown. Page mode faults on unrelated writes to the same page; Petard filters those and reports how many it skipped, so the agent can judge the cost.
- **Sandbox constraints:** `mprotect` is allowed in `seccomp/ptrace.json`; injection runs inside the target. Must not leave pages protected after `detach` or a crash of the control process (record and restore in the ledger).
- **Scores:** U=2? D=3 X=1 C=2 -> **P=4.0**
- **Sources:** [gdb Set Watchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Watchpoints.html), [lldb command map](https://lldb.llvm.org/use/map.html), [Frida MemoryAccessMonitor](https://frida.re/docs/gum/class.MemoryAccessMonitor.html) and [radare mirror (first-access semantics)](https://www.radare.org/doc/frida/modules/MemoryAccessMonitor.html), [Undo: tracking value changes](https://docs.undo.io/TrackingValueChanges.html).

### C-MEM-10 Memory diff between stops

- **What:** "What changed in these ranges (or anywhere writable) between the last stop and this one?" as a compact diff, so the agent sees the effect of one `continue` without re-reading and comparing hex itself.
- **Mechanism:** Level 1: keep the bytes of every range the agent has read or pinned (Petard already digests them per epoch), re-read at the next stop, return changed spans with old/new and the containing region/symbol/field (via `type_layout` if a type is pinned). Level 2: whole-address-space "which pages were written": write `4` to `/proc/PID/clear_refs` to clear soft-dirty bits, run, read `/proc/PID/pagemap` bit 55 (CRIU uses this). Since Linux 6.7, `PAGEMAP_SCAN` ioctl on the pagemap fd returns written / soft-dirty ranges in one call and can write-protect them atomically (`PAGE_IS_WRITTEN` needs a userfaultfd WP-async VMA; `PAGE_IS_SOFT_DIRTY` does not) (*6.7 from memory; the kernel doc page does not state the version*). Then diff only those pages.
- **Petard today:** Partial. The ledger keeps SHA-256 of every agent read with `epoch`/`write_seq` (`memory/ledger.rs:4-13`), and `regions_delta` diffs the map list (`memory/mod.rs:145`); the UI diffs registers against the previous epoch (`crates/ui/src/memory/inspector.rs:100`). Nothing diffs bytes, and the agent gets no "changed since last stop" view.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** No mainstream live debugger diffs memory between stops; Cheat Engine-style "changed value" scans in game hacking (*not cited*); rr/Undo/WinDbg TTD answer it by replaying (03). Diff by comparing two `dump` files is the gdb workaround.
- **Unblocks bugs:** corpus empty. Classes: sticky state after a reset (Petard's own `examples/advantage_e2`, `advantage_e8` are this shape), unexpected writes by a callee, state machines that drift.
- **Agent angle:** `pin_memory {addr, len, type?}` and every stop result carries `changed: [{addr, field, old, new}]` for pinned ranges (bounded). `dirty_pages {since: "last_stop"}` returns region-grouped page counts, so the agent can find *which* allocation a call touched without knowing in advance. Diffs become IR evidence: "between the CLEAR and the REPORT stop, `g_acc.committed` changed 5 -> 5 (not reset)".
- **Sandbox constraints:** `/proc/PID/clear_refs` write and `/proc/PID/pagemap` read need ptrace-level access to the target (we have it). Soft-dirty needs `CONFIG_MEM_SOFT_DIRTY` on the host kernel; Docker Desktop / WSL2 kernel config *unverified*. Clearing soft-dirty makes every page fault once more on write (small slowdown).
- **Scores:** U=2? D=3 X=2 C=1 -> **P=9.0** (level 1; level 2 is C=2)
- **Sources:** [kernel soft-dirty](https://docs.kernel.org/admin-guide/mm/soft-dirty.html), [kernel pagemap and PAGEMAP_SCAN](https://docs.kernel.org/admin-guide/mm/pagemap.html), [gdb dump/restore](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Dump_002fRestore-Files.html).

### C-MEM-11 Enforced memory guards

- **What:** Guards that do something: an agent `write_memory` into a `no_agent_write` range is refused, and `value_eq` / `value_in` / `invariant` guards are checked at every stop (or trapped by a watchpoint) and reported as violations with evidence.
- **Mechanism:** In `write_memory_for_op`, intersect `[addr, addr+len)` with active guards for the target before writing; refuse with the guard id. At each stop, evaluate value guards with the existing `evaluate`/condition grammar against current memory and attach violations to the stop result and the IR. Optionally arm a watchpoint (C-MEM-09) on a guarded range so the violating instruction is caught, not just the state at the next stop. Human-authored guards stay HTTP-only to add and retire (as today); agent-authored guards are proposals.
- **Petard today:** Partial. Spec, validation, IR linking and listing exist (`ir.rs:17-67`, `ir.rs:1042`, `ir.rs:1100`, `mcp.rs:669`), the UI shows them (`crates/ui/src/memory/guard.rs`), but they are "advisory in v1" (`ir.rs:17`) and nothing enforces them. The `memory` argument of `apply_constraint` is missing from the MCP schema (`mcp.rs:568-581` vs handler `mcp.rs:1177`), so an agent cannot discover it.
- **Domains:** 2, 3, 4, (1).
- **Who has it:** Nobody for agents. Closest: Valgrind `make_memory noaccess` and ASan user poisoning (C-MEM-06) mark memory as invalid for the *program*; WinDbg/gdb have no notion of "the debugger operator may not write here".
- **Unblocks bugs:** Not about unblocking; about accountability (domain 4) and safe intrusive debugging: a human can say "never touch the key material page" or "this counter must stay <= capacity" and the review shows it held.
- **Agent angle:** The agent sees guards in `list_memory_guards`, gets a clear refusal on violation, and gets `guard_violations` in stop results. A revision whose evidence includes a violated `invariant` guard is flagged in Human Review. This is the in-memory analogue of the projected-diff human gate.
- **Sandbox constraints:** None.
- **Scores:** U=1? D=2 X=3 C=1 -> **P=7.0**
- **Sources:** Petard code as cited; [Valgrind Memcheck monitor commands](https://valgrind.org/docs/manual/mc-manual.html).

### C-MEM-12 Memory-fault decoding

- **What:** When the target faults, the stop says *why* in memory terms: fault address, `MAPERR` (nothing mapped) vs `ACCERR` (mapped, wrong permission) vs `PKUERR`/`MTESERR`, the faulting instruction and its memory operand, and what the address is (unmapped gap next to `[heap]`, guard page below a thread stack, freed chunk, NULL + offset 0x18 = field `len` of a NULL `struct buf*`).
- **Mechanism:** `PTRACE_GETSIGINFO` at the signal stop: `si_addr`, `si_code`, `si_pkey` (x86 `SEGV_PKUERR`), MTE `SEGV_MTESERR` (sync, `si_addr` valid) vs `SEGV_MTEAERR` (async, `si_addr` 0). Decode the instruction at `rip` (Petard has a disassembler) to get the effective address expression and access size. Classify `si_addr` against maps (C-MEM-18), heap chunks (C-MEM-01), ASan shadow (C-MEM-06), thread stack bounds, and small-offset NULL. The signal plumbing itself is C-EXE-05 in [01](01-execution-os.md); this entry is the memory interpretation.
- **Petard today:** Missing. `StopReason` has no siginfo (`debug.rs:36-61`); `getsiginfo` is used only to classify `int3` (`debug.rs:3455`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb `$_siginfo._sifields._sigfault.si_addr`; lldb prints the fault address in the stop reason (`EXC_BAD_ACCESS (code=1, address=0x...)`-style on Linux too, *format unverified on Linux*); pwndbg `xinfo` for the address part; WinDbg `!analyze -v`.
- **Unblocks bugs:** corpus empty; applies to every crashing memory bug without a sanitizer build.
- **Agent angle:** The `continue` result for SIGSEGV/SIGBUS includes `fault: {addr, code: "SEGV_MAPERR", access: "write 8 bytes via [rax+0x18]", rax: 0, classified: "NULL+0x18 -> struct conn.len"}`. One tool call instead of five, and it stops the agent from guessing at a wrong root cause.
- **Sandbox constraints:** None.
- **Scores:** U=3? D=3 X=1 C=1 -> **P=10.0**
- **Sources:** [gdb Signals ($_siginfo)](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Signals.html), [kernel MTE doc (SEGV_MTESERR/MTEAERR)](https://docs.kernel.org/arch/arm64/memory-tagging-extension.html), [kernel protection keys](https://docs.kernel.org/core-api/protection-keys.html), [pwndbg `xinfo`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/memory/xinfo.md).

### C-MEM-13 Memory search, pointer scan and telescope

- **What:** Find bytes, strings or integer values in memory; find every location that points to (or into) an object; follow pointer chains from a start address with symbol and region labels on each hop.
- **Mechanism:** Read readable regions in chunks (`process_vm_readv`, skip `---p` and device mappings), search with memchr/memmem; pointer scan = search for 8-byte aligned values in `[obj, obj+size)`. Telescope = read N words, annotate each with region (maps), symbol (`lookup_symbol`), heap chunk (C-MEM-01) and recurse up to depth D. Bound work by region filters and a byte budget.
- **Petard today:** Missing for the agent. The human Memory tab has pointer chase and go-to anchors (`crates/ui/src/memory/anchors.rs:4`); `type_layout` labels pointers that land on symbols (`mcp.rs:422`).
- **Domains:** 1, 2, 3, 6.
- **Who has it:** gdb `find`; lldb `memory find`; pwndbg `search`, `telescope`, `probeleak`, `leakfind` (pointer-chain search to a target mapping), `p2p`, `distance`; Valgrind `who_points_at`; WinDbg `!heap -x -v` (search all VM for pointers to a block), `!heap -srch`, `s`.
- **Unblocks bugs:** corpus empty. Classes: dangling references to a freed object (who still points here?), leaked objects, RE work on stripped binaries (find the struct holding a known string).
- **Agent angle:** `search_memory {pattern | value, regions?, max_hits}` and `who_points_to {addr, len}` return addresses with labels, capped. `telescope {addr, words, depth}` returns one line per word. These keep the agent off raw `read_memory` hex, which is token-expensive and error-prone.
- **Sandbox constraints:** None. Large address spaces (ASan shadow, 1 GiB `MAP_NORESERVE` like `memfixture`) need region filters so a scan does not read terabytes of zero pages; use pagemap present bits (C-MEM-10) to skip untouched pages.
- **Scores:** U=2? D=3 X=1 C=1 -> **P=8.0**
- **Sources:** [pwndbg memory commands](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/memory), [pwndbg `leakfind`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/memory/leakfind.md), [pwndbg `probeleak`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/memory/probeleak.md), [Valgrind Memcheck `who_points_at`](https://valgrind.org/docs/manual/mc-manual.html), [WinDbg `!heap -x -v`](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap).

### C-MEM-14 Leak detection on a live process

- **What:** At any stop, list heap blocks that nothing reachable points to (definitely lost) and blocks reachable only through other unreachable blocks (indirectly lost), grouped by allocation site when C-MEM-03 history exists.
- **Mechanism:** LSan's algorithm, run from outside: roots = registers of all threads, thread stacks (from `rsp` to stack top), TLS blocks, writable `.data`/`.bss` of loaded modules; flood-fill through heap chunks by conservative pointer scan (C-MEM-13) over chunk lists (C-MEM-01/04); the rest are leaks. Petard already holds all threads stopped, which is exactly what LSan needs and why LSan itself cannot run under ptrace.
- **Petard today:** Missing.
- **Domains:** 1, 3, 5.
- **Who has it:** LeakSanitizer (in-process, at exit or `__lsan_do_recoverable_leak_check`, fails under a tracer); Valgrind `leak_check` monitor command (any time, under Valgrind); WinDbg `!heap -l` (garbage-collector style scan, may take minutes); core_analyzer (core or live, several allocators); heaptrack (leaks = never freed by exit).
- **Unblocks bugs:** corpus empty. Classes: long-running server leaks (attach, check, continue, check again), leaks on error paths.
- **Agent angle:** `leak_check {}` returns counts, bytes and the top N sites; `leak_check {since: "last"}` returns only new leaks, which turns "does this request leak?" into two calls around one request. Results attach to a revision as before/after evidence for a leak fix.
- **Sandbox constraints:** None; CPU-heavy on large heaps (bound by budget, report partial).
- **Scores:** U=1? D=2 X=2 C=3 -> **P=2.0**
- **Sources:** [lsan_common.cpp](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/lsan/lsan_common.cpp), [lsan_interface.h](https://github.com/llvm/llvm-project/blob/main/compiler-rt/include/sanitizer/lsan_interface.h), [Valgrind Memcheck](https://valgrind.org/docs/manual/mc-manual.html), [WinDbg `!heap -l`](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap), [core_analyzer](https://github.com/yanqi27/core_analyzer).

### C-MEM-15 Write a core dump of the live target as review evidence

- **What:** Freeze the full memory and thread state of the stopped target into a standard ELF core file (gcore) that ships with the review revision, so a reviewer or auditor can open the exact state the agent reasoned about in gdb/lldb, after the sandbox is gone.
- **Mechanism:** From ptrace: one `PT_LOAD` per mapping selected by `/proc/PID/coredump_filter` (default `0x33`: anonymous private + shared, ELF headers; `VM_DONTDUMP` areas skipped unless asked), `PT_NOTE` with `NT_PRSTATUS` per thread (GPRs via `GETREGSET`), `NT_PRPSINFO`, `NT_SIGINFO`, `NT_AUXV` (`/proc/PID/auxv`), `NT_FILE` (mapping-to-file table), `NT_FPREGSET` / `NT_X86_XSTATE` once C-EXE-08 exists; aarch64 adds `PT_AARCH64_MEMTAG_MTE` segments for MTE tags. Write sparse; record SHA-256 per segment in the IR so the revision cites a content hash. Optional "skinny" core: only dirty/anonymous pages (lldb's default `process save-core` style is now modified-memory only on Darwin).
- **Petard today:** Missing. `snapshot_sandbox` saves IR + workspace and explicitly "does not capture a live ptrace image" (`mcp.rs:583`). The memory ledger keeps at most 4 KiB per op (`memory/ledger.rs:24`).
- **Domains:** 1, 2, 3, 4, 6.
- **Who has it:** gdb `gcore` / `generate-core-file` (honours `coredump_filter`, `dump-excluded-mappings`); lldb `process save-core` (ELF, Mach-O, minidump plugin; `--style full|modified-memory|stack`); WinDbg `.dump /ma`; Undo LiveRecorder files are richer (full recordings, 03).
- **Unblocks bugs:** Not a bug unblocker; it is evidence for domain 4 (regulated) and a hand-off for long investigations.
- **Agent angle:** `save_core {note, filter?}` returns path, size and hash, and adds an IR `CoreDump` evidence node; `project` can list it in `evidence_node_ids`. Pairs with C-MEM-16 so a later session can reopen it read-only.
- **Sandbox constraints:** Writes into the workspace volume (`/workspace`, writable); big targets need a size cap and sparse files. No new syscalls.
- **Scores:** U=1? D=3 X=1 C=2 -> **P=3.0**
- **Sources:** [gdb Core File Generation](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Core-File-Generation.html), [kernel proc doc (coredump_filter, VmFlags `dd`)](https://docs.kernel.org/filesystems/proc.html), [lldb save-core style commit](https://llvm.googlesource.com/llvm-project/+/9ea6dd5cfac0b233fbb148c1e2d0f81f816737c8), [lldb default style change](https://lists.llvm.org/pipermail/lldb-commits/Week-of-Mon-20231106/101855.html), [lldb minidump save-core](https://lists.llvm.org/pipermail/lldb-commits/Week-of-Mon-20210830/076490.html), [kernel MTE core dump format](https://docs.kernel.org/arch/arm64/memory-tagging-extension.html).

### C-MEM-16 Read core dumps and minidumps as post-mortem targets

- **What:** Open an ELF core (from a user, CI or C-MEM-15) or a Breakpad/Crashpad minidump as a read-only target and use the same tools: `read_memory`, `maps`, `backtrace`, `frame_locals`, `type_layout`, heap tools.
- **Mechanism:** A second `MemorySource` behind the existing reader interface (`memory/source.rs`, `memory/reads.rs:34` already abstracts the byte reader for routes): `PT_LOAD` segments for memory, `NT_PRSTATUS` for registers, `NT_FILE` to map file-backed pages back to binaries in the workspace (bytes not in the core are read from the file). Minidump: thread list, memory list / memory64 list, module list. All write tools refuse with "post-mortem target".
- **Petard today:** Missing. Exited targets keep maps and the op ledger for browsing (`memory/view.rs:23`, `memory/ledger.rs:26`), not memory.
- **Domains:** 1, 2, 3, 4, 6.
- **Who has it:** gdb `core-file`, lldb `target create --core` (ELF, Mach-O, minidump), WinDbg (dumps), core_analyzer (heap analysis on cores). Table stakes for human debuggers.
- **Unblocks bugs:** corpus empty. Classes: production crashes that cannot be reproduced in the sandbox (domain 3), customer-submitted cores.
- **Agent angle:** `open_core {path}` creates a `pid:core-<hash>` target in the same session; IR evidence from a core is labelled post-mortem so Human Review does not confuse it with a live proof. The "prove the fix in memory" step is not available on a core; the agent must reproduce, which the tool result should say.
- **Sandbox constraints:** None (file reads in the workspace).
- **Scores:** U=1? D=3 X=0 C=3 -> **P=1.7**
- **Sources:** [lldb command map](https://lldb.llvm.org/use/map.html), [core_analyzer](https://github.com/yanqi27/core_analyzer), [lldb minidump object file](https://lldb.llvm.org/cpp_reference/ObjectFileMinidump_8cpp_source.html).

### C-MEM-17 Stack canaries and unwinding through corrupted stacks

- **What:** When the stack is smashed: show the canary value for each thread and which frames' saved canaries no longer match, which saved return addresses do not point just after a `call` in an executable mapping, and a best-effort backtrace that keeps going where CFI and frame pointers fail.
- **Mechanism:** Canary: x86_64 glibc keeps it at `fs:0x28` (thread pointer from `PTRACE_ARCH_PRCTL` / `fs_base` in `user_regs_struct`); each protected frame stores a copy at a compiler-chosen slot (find it from the prologue `mov rax, fs:0x28; mov [rbp-8], rax` pattern or DWARF). Return-address check: the word at CFA-8 must point into an `r-x` mapping, right after a call instruction (decode backwards). Heuristic unwind ("stack scan"): when `unwind_step` fails, scan upward from `sp` for words that pass the return-address check and resume CFI from there, marking frames `unwound_by: "scan"` (Breakpad's stack-scanning approach, *not cited*). CET shadow stack (Linux 6.6+ user shadow stacks, *version from memory*): read the thread's shadow stack (smaps VmFlags `ss`) and compare against the normal stack: a mismatch pinpoints the smashed frame exactly.
- **Petard today:** Partial. `backtrace` uses CFI then frame pointers and reports why it stopped (`debug.rs:1852`, `debug.rs:4097`); a smashed return address ends it with `unreadable_frame` or `stack_not_advancing` and no hint. No canary or return-address validation.
- **Domains:** 1, 2, 6.
- **Who has it:** pwndbg `canary [-a]` (all threads), `retaddr` ("stack addresses that contain return addresses"), `stack-explore`, `stack-vis`; gef `canary`; Breakpad/Crashpad stack scanning for minidumps.
- **Unblocks bugs:** corpus empty. Classes: stack buffer overflow (`*** stack smashing detected ***` aborts in `__stack_chk_fail`, by which time the frame is gone unless Petard stops on that call), ROP-style corruption, longjmp misuse.
- **Agent angle:** `stack_check {thread?}` returns `canary: 0x...`, `smashed_frames: [#3 parse_hdr (canary overwritten with 0x4141...)]`, `bad_return_addresses: [...]`. Auto-break on `__stack_chk_fail` (like C-MEM-05 for ASan) keeps the smashed frame alive. Backtrace frames found by scan are marked so the agent treats them as hints.
- **Sandbox constraints:** None. Shadow-stack reading needs a kernel with user shadow stacks and a CET-enabled CPU.
- **Scores:** U=2? D=2 X=2 C=2 -> **P=4.0**
- **Sources:** [pwndbg `canary`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/stack/canary.md), [pwndbg `retaddr`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/stack/retaddr.md), [pwndbg stack commands](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/stack), [kernel proc doc (VmFlags `ss`)](https://docs.kernel.org/filesystems/proc.html).

### C-MEM-18 Address classification and mapping detail

- **What:** "What is this address?" in one call: mapping (perms, file, offset in file, ELF section and symbol), heap / stack-of-thread-N / TLS / guard page / unmapped gap next to X; plus per-mapping detail from smaps (RSS, swap, `ProtectionKey`, VmFlags: `dd` no-dump, `mt` MTE, `ss` shadow stack, `gu` guard regions, `sl` sealed, `wf` wipe on fork) and a diff of maps between stops.
- **Mechanism:** `/proc/PID/maps` (have), `/proc/PID/smaps` (per-VMA detail), thread stack ranges from each thread's `rsp` and `[stack]` / pthread mappings, ELF section headers of the mapped file for file-backed addresses, `/proc/PID/pagemap` for present/swapped/exclusive bits. Guard page = `---p` mapping adjacent to a stack or a heap allocation (`mmap`ed chunks).
- **Petard today:** Partial. `maps` returns start/end/perms/path (`debug.rs:2458`, `debug.rs:28-34` `MapEntry`); the registry keeps every field and the delta (`memory/mod.rs:27-60`, `memory/mod.rs:145`) but the agent does not receive the delta, offset, inode, or any smaps data. `runtime_info` tags JIT-like regions (`mcp.rs:516`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** pwndbg `xinfo`, `vmmap` (with `vmmap-explore`), `distance`; gdb `info proc mappings`, `info symbol`; lldb `memory region`; WinDbg `!address`.
- **Unblocks bugs:** corpus empty. Supports C-MEM-12 classification and every manual investigation.
- **Agent angle:** `addr_info {addr}` returns one line like `0x7f12...: [heap] +0x3a10, chunk 0x...(in use, 0x40), thread 2 none`, or `guard page below thread 3 stack (stack overflow?)`. Stop results include `maps_changed: {added, removed}` when the delta is non-empty (data Petard already computes).
- **Sandbox constraints:** None.
- **Scores:** U=2? D=3 X=1 C=1 -> **P=8.0**
- **Sources:** [kernel proc doc (smaps, VmFlags, ProtectionKey)](https://docs.kernel.org/filesystems/proc.html), [kernel pagemap](https://docs.kernel.org/admin-guide/mm/pagemap.html), [pwndbg `xinfo`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/memory/xinfo.md), [lldb command map](https://lldb.llvm.org/use/map.html).

### C-MEM-19 Allocator and sanitizer debug launch profiles

- **What:** One switch at `launch` that makes memory bugs loud and repeatable: perturb fill on malloc/free, tcache off, glibc malloc checking, jemalloc junk, mimalloc guard pages, ASan options tuned for a tracer, deterministic layout.
- **Mechanism:** Environment and preload only, no rebuild: `GLIBC_TUNABLES=glibc.malloc.perturb=<byte>:glibc.malloc.tcache_count=0:glibc.malloc.check=3` (check needs `LD_PRELOAD=libc_malloc_debug.so`), `MALLOC_PERTURB_` (legacy), jemalloc `MALLOC_CONF=junk:true,abort:true` (needs `--enable-fill`), mimalloc `MIMALLOC_GUARDED_SAMPLE_RATE=1` (guarded builds), `ASAN_OPTIONS=abort_on_error=1:detect_leaks=0:halt_on_error=1:disable_coredump=0` (C-MEM-05). Deterministic addresses: disable ASLR with `personality(ADDR_NO_RANDOMIZE)` in the child before `execve` (gdb's `disable-randomization`), which the seccomp profile currently denies. Record the profile in the IR so the review shows the evidence was gathered under it.
- **Petard today:** Partial. `launch` takes `env` (`mcp.rs:298-310`), so an agent that already knows the variables can set them. No profiles, no guidance, ASLR cannot be disabled (`personality` not in `seccomp/ptrace.json`).
- **Domains:** 1, 2, 3.
- **Who has it:** gdb `set disable-randomization on` (default); pwndbg `aslr`; WinDbg/gflags `+hpa` page heap; these are mostly manual env recipes elsewhere.
- **Unblocks bugs:** corpus empty. Classes: uninitialized reads that "work" because memory happens to be zero, UAF that reads stale-but-plausible data, bugs that move with ASLR (domain 3).
- **Agent angle:** `launch {binary, memory_profile: "strict" | "asan" | "deterministic"}` with the applied variables echoed back. Relaunching with `perturb` is the cheapest experiment to confirm an uninitialized or freed-memory read before deeper work.
- **Sandbox constraints:** Allow `personality` in `seccomp/ptrace.json`, ideally restricted to `ADDR_NO_RANDOMIZE` (Docker's default profile allows it only for specific argument values: *recalled, verify*). Env vars need no change.
- **Scores:** U=2? D=2 X=2 C=1 -> **P=8.0**
- **Sources:** [glibc malloc tunables](https://sourceware.org/glibc/manual/latest/html_node/Memory-Allocation-Tunables.html), [jemalloc `opt.junk`, `opt.abort`](https://jemalloc.net/jemalloc.3.html), [mimalloc guarded mode](https://github.com/microsoft/mimalloc), [sanitizer flags](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/sanitizer_common/sanitizer_flags.inc), [asan_flags.inc](https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/asan/asan_flags.inc), [WinDbg page heap (`gflags /i x.exe +hpa`)](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap), [pwndbg `aslr`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/linux_libc_elf/aslr.md).

### C-MEM-20 Protection keys and ARM MTE

- **What:** For targets that use memory protection keys or memory tagging: show each mapping's pkey and each thread's PKRU / POR_EL0 rights, explain pkey faults, read and write MTE allocation tags, and let the agent flip rights or tags as an in-memory experiment.
- **Mechanism:** x86_64 pkeys: 16 keys in PTE bits, per-thread `PKRU` (AD/WD bits per key) read via `PTRACE_GETREGSET NT_X86_XSTATE` (PKRU component), mapping key from smaps `ProtectionKey`; faults are SIGSEGV with `si_code` `SEGV_PKUERR` (the kernel doc calls it SEGV_PKERR) and `si_pkey`. arm64 POE: 8 keys, `POR_EL0`, also gates instruction fetch. MTE (arm64 only): `PTRACE_PEEKMTETAGS` / `PTRACE_POKEMTETAGS` with an iovec, one 4-bit tag per 16-byte granule; `NT_ARM_TAGGED_ADDR_CTRL` regset for the mode; `SEGV_MTESERR` (sync, address valid) vs `SEGV_MTEAERR` (async, address 0); smaps `mt`. Needs C-EXE-08 (xstate) for PKRU.
- **Petard today:** Missing. Worse, `pkey_alloc` / `pkey_mprotect` / `pkey_free` are not in `seccomp/ptrace.json`, so a pkeys-using target fails with `EPERM` inside the sandbox. x86_64 only (`get_user_regs`, `debug.rs` DR code), so MTE is out of reach until an aarch64 port.
- **Domains:** 1, 2.
- **Who has it:** gdb (x86 `$pkru` register, aarch64 `memory-tag` commands and MTE core files); lldb (`memory tag read/write` on aarch64 Linux, *from memory, unverified*). No agent tool.
- **Unblocks bugs:** None in corpus; niche today (V8/Chromium, some databases use pkeys; MTE on Pixel 8+ and newer Arm servers).
- **Agent angle:** `addr_info` (C-MEM-18) and fault decoding (C-MEM-12) include pkey / tag; `mte_tags {addr, len}` read-only first.
- **Sandbox constraints:** Add `pkey_alloc`, `pkey_mprotect`, `pkey_free` to `seccomp/ptrace.json` (cheap, no new capability). MTE needs aarch64 hardware with MTE and a host kernel that exposes it to containers; Docker Desktop on Apple silicon does not have MTE (*Apple CPUs lack FEAT_MTE as far as known, unverified*).
- **Scores:** U=0? D=1 X=2 C=2 -> **P=1.5**
- **Sources:** [kernel protection keys](https://docs.kernel.org/core-api/protection-keys.html), [kernel MTE](https://docs.kernel.org/arch/arm64/memory-tagging-extension.html), [kernel proc doc (ProtectionKey, `mt`)](https://docs.kernel.org/filesystems/proc.html), [gdb Memory Tagging](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Memory-Tagging.html) (*not fetched*).

### C-MEM-21 Type-aware memory views

- **What:** Read memory as typed values from an expression: `conn->buf[3].len`, `*(struct hdr *)0x...`, arrays with bounds, unions, C++ objects with their dynamic type from the vtable, Rust `Vec`/`String`/`Option`/enums, with pointer fields followed one level.
- **Mechanism:** A small C-like expression evaluator over DWARF types (member access, `->`, indexing, casts, `&`, `*`), using the existing resolver; dynamic C++ type by reading the vptr and resolving the vtable symbol (`_ZTV...`), which also lets a heap chunk be typed (gef `heap chunks --resolve` does this from the vtable). Rust/C++ standard containers via small built-in pretty printers. Overlaps [04](04-binary-symbols-languages.md) (DWARF, language runtimes); this entry is the memory-view surface.
- **Petard today:** Partial. `type_layout` with `addr` prints members of one named struct type with scalar values and nested expansion (`debug.rs:1292`, `mcp.rs:422`); `frame_locals` gives variables (`debug.rs:1929`); `write_memory` writes one scalar field by name. `evaluate` reads only `*(uN)ADDR` (`debug.rs:2523`). No arrays, no pointer-follow, no expression paths, no dynamic type.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb `print` / `ptype` / `x` and Python pretty printers; lldb `frame variable`, `expression`, data formatters; WinDbg `dt`, `dx`; pwndbg `dt`. Table stakes.
- **Unblocks bugs:** corpus empty; nearly every investigation needs "print this field of that object".
- **Agent angle:** `read_value {expr, depth?}` returning compact typed text (`{len = 17, cap = 16 /* len > cap */, data = 0x55... "GET /"}`). Fewer raw hex reads, fewer token-heavy round trips, and the IR evidence names fields, not offsets.
- **Sandbox constraints:** None.
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gef heap `--resolve`](https://hugsy.github.io/gef/commands/heap/), [pwndbg misc (`dt`)](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/misc), [lldb command map](https://lldb.llvm.org/use/map.html).

### C-MEM-22 Valgrind Memcheck backend

- **What:** Run the target under Valgrind Memcheck while still debugging it, so the agent gets definedness bits for any byte (uninitialized-read detection without recompiling), addressability, `who_points_at`, and on-demand leak checks at a stop.
- **Mechanism:** `valgrind --vgdb=yes --vgdb-error=0 prog` exposes a gdbserver; Petard would talk the GDB remote serial protocol to it (a second debugger backend, since ptrace on a Valgrind process sees the JIT, not the guest) and send `monitor` commands: `xb`/`get_vbits addr len` (V-bits), `check_memory addressable|defined`, `make_memory noaccess|undefined|defined`, `leak_check full|summary`, `block_list`, `who_points_at`, `xtmemory`. Client requests (`VALGRIND_MAKE_MEM_NOACCESS`, `VALGRIND_CREATE_MEMPOOL`, `VALGRIND_DO_LEAK_CHECK`) for custom pools. Slowdown is large (*commonly cited 10-50x, not verified here*).
- **Petard today:** Missing; Valgrind is not in the image (`Dockerfile:69-83`).
- **Domains:** 1, 2, 3.
- **Who has it:** gdb + vgdb (the standard combination), Valgrind's own CLI. No agent tool known.
- **Unblocks bugs:** corpus empty. Classes: uninitialized reads in code that cannot be built with MSan (prebuilt libraries, gcc-only projects), custom pool allocators.
- **Agent angle:** `launch {backend: "valgrind"}`; tools that do not apply (hardware watchpoints, direct ptrace writes) are refused with a reason, memory reads go through the gdbserver. Probably later than C-MEM-05/19: ASan plus perturb covers most cases cheaper.
- **Sandbox constraints:** Valgrind in the image (~tens of MB). Valgrind uses ordinary syscalls; whether all are in `seccomp/ptrace.json` is *unverified*. A GDB-RSP client is real work (C=2 assumes a minimal one).
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [Valgrind Memcheck manual (monitor commands, client requests)](https://valgrind.org/docs/manual/mc-manual.html), [Valgrind gdbserver](https://valgrind.org/docs/manual/manual-core-adv.html#manual-core-adv.gdbserver) (*not fetched*).

### C-MEM-23 Live patch list and revert

- **What:** List every agent write to the live target (address, bytes before/after, region, the tool call that made it) and revert one or all of them, so an in-memory experiment can be undone before trying the next hypothesis, and the review shows exactly which live patches were still applied when a result was recorded.
- **Mechanism:** The ledger already records `before`/`after` bytes for each `write_memory` (capped at 4 KiB per payload) and digests always (`memory/ledger.rs:4-13`, `mcp.rs:995-1010`). Revert = write the `before` bytes back if the current bytes still equal `after` (refuse or warn on drift, since the program may have overwritten them). For writes over 4 KiB keep full before-images in a workspace file. Breakpoint bytes are already handled (`debug.rs:1040`).
- **Petard today:** Partial. Recording yes (ledger, IR `Patch` nodes, `/api/memory/ops` for humans), no agent-facing `list_patches` / `revert_patch`, and stop results do not say "3 live patches active".
- **Domains:** 1, 2, 3, 4.
- **Who has it:** pwndbg `patch`, `patch-list`, `patch-revert`; Frida `Memory.patchCode` (no revert list). x64dbg has a patch manager (*not cited*).
- **Unblocks bugs:** corpus empty. Supports the "prove in memory, then promote" loop on every live-patch task (`examples/advantage_e5`, `advantage_e7`).
- **Agent angle:** `list_patches {}`, `revert_patch {op_id | "all"}`; `record_test` and `project` stamp the set of live patches active at the time, so a reviewer can tell a result obtained with a live patch from one obtained on the rebuilt binary.
- **Sandbox constraints:** None.
- **Scores:** U=1? D=2 X=1 C=1 -> **P=5.0**
- **Sources:** [pwndbg misc (`patch`, `patch-list`, `patch-revert`)](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/misc), [pwndbg `patch-list`](https://github.com/pwndbg/pwndbg/blob/dev/docs/commands/misc/patch-list.md).

### C-MEM-24 Heap usage statistics and growth attribution

- **What:** How much heap is in use, by arena, by size class and (with C-MEM-03) by allocation site, and how it changed between two stops; fragmentation (free bytes stuck in bins) for domain-5 memory-growth problems.
- **Mechanism:** Walk results of C-MEM-01 aggregated, or helper calls `mallinfo2()` / `malloc_info(0, stream)` (XML) / `mallctl("stats.*")` / `malloc_stats_print` with `J` (JSON) via C-MEM-08. Site attribution needs the allocation history ring.
- **Petard today:** Missing. Only map-level growth is visible (`regions_delta`, `memory/mod.rs:145`; the ptrace test checks that a 256 MiB malloc shows up as a new mapping, `memory/ptrace_tests.rs:283-307`).
- **Domains:** 1, 5.
- **Who has it:** heaptrack (peak consumers, temporary allocations, leaks, flame graphs; attach by pid via gdb injection), bytehound (LD_PRELOAD, Rhai scripting, JSON export), Valgrind massif, WinDbg `!heap -s` / `-stat`, jemalloc `prof.dump`.
- **Unblocks bugs:** corpus empty. Classes: memory growth / fragmentation regressions; these profilers are better tools for the full job, Petard's angle is the point-in-time question during a live session.
- **Agent angle:** `heap_stats {by: "arena" | "size" | "site", since?}` returning a small table.
- **Sandbox constraints:** None.
- **Scores:** U=1? D=1 X=1 C=2 -> **P=2.0**
- **Sources:** [heaptrack](https://github.com/KDE/heaptrack), [bytehound](https://github.com/koute/bytehound), [jemalloc manual](https://jemalloc.net/jemalloc.3.html), [WinDbg `!heap`](https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/-heap).

### C-MEM-25 Dump a region to a file and load a file into memory

- **What:** Save a memory range (decrypted config, unpacked code, a corrupted structure) to a workspace file for offline analysis, diffing or a test fixture, and load a file's bytes into target memory (restore a known-good structure, inject a crafted input buffer).
- **Mechanism:** `process_vm_readv` into a file in chunks (holes recorded as a sidecar list); load = chunked `write_memory` through the existing path so the ledger and IR record it (one op per chunk or one op with a file hash).
- **Petard today:** Missing. `read_memory` returns hex in the tool result, up to 1 MiB (`debug.rs:978`), which is the wrong channel for large dumps.
- **Domains:** 1, 2, 6.
- **Who has it:** gdb `dump [format] memory file start end` / `restore file binary bias start end`; lldb `memory read --outfile --binary`; pwndbg `vmmap-load`, `getfile`; WinDbg `.writemem` / `.readmem`.
- **Unblocks bugs:** corpus empty. Classes: RE of unpacked or JIT code (domain 6), building a regression test from a captured corrupted input.
- **Agent angle:** `dump_memory {addr, len, path}` returns path, size, SHA-256 (and becomes evidence); `load_memory {addr, path}` is a write-class op subject to guards (C-MEM-11).
- **Sandbox constraints:** Paths must stay inside the project workspace (existing workspace scoping rules).
- **Scores:** U=1? D=2 X=0 C=1 -> **P=4.0**
- **Sources:** [gdb Dump/Restore Files](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Dump_002fRestore-Files.html), [pwndbg misc commands](https://github.com/pwndbg/pwndbg/tree/dev/docs/commands/misc).

## Cross-file dependencies

- C-EXE-05 (signal control, siginfo) in [01](01-execution-os.md) carries the plumbing for C-MEM-12; C-EXE-14 (inferior calls) gates C-MEM-08 and through it parts of C-MEM-03, C-MEM-04, C-MEM-24; C-EXE-08 (xstate) gates PKRU in C-MEM-20.
- C-MEM-09 page-protection watch and C-MEM-19 ASLR control need syscall injection and a `personality` allowance in `seccomp/ptrace.json`.
- Reverse questions ("when was this last written?") belong to record/replay in [03](03-concurrency-perf-replay.md) (Undo `last`, rr reverse watchpoints); C-MEM-03 and C-MEM-10 are the forward-only, no-recording answers.
- C-MEM-21 shares the DWARF evaluator with [04](04-binary-symbols-languages.md).

## Notes for the corpus

Bugs worth adding to [bug-corpus.md](bug-corpus.md) to test this file (classes only; IDs pending): one ASan-reproduced heap UAF from OSS-Fuzz (C-MEM-05/06/03), one glibc heap overflow that aborts later in `malloc` (C-MEM-01/02/09), one stack smash caught by `__stack_chk_fail` (C-MEM-17), one uninitialized read that hides under zeroed memory (C-MEM-19/22), one long-running leak (C-MEM-14), one sticky-state bug (C-MEM-10, like `examples/advantage_e2`).
