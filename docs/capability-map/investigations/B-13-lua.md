# B-13 Lua: emergency GC frees the `__newindex` table inside `luaV_finishset`

- **Upstream:** [lua.org bugs page](https://www.lua.org/bugs.html), Lua 5.4.7 bug 5, "An emergency GC can collect the `__newindex` of a metatable" (reported 2025-03-09, present since at least 5.4.1). Fix: [lua/lua@983bc43](https://github.com/lua/lua/commit/983bc433e6a60cbc4fe3a16f1d4713bacb8e3509) "Bug: Use after free in 'luaV_finishset'", shipped in 5.4.8.
- **Version built:** `lua-5.4.7.tar.gz` from lua.org (sha256 `9fbf5e28ef86c69858f6d3d34eccc32e911c1a28b4120ff3e84aaa70cfbf1e30`), `make linux MYCFLAGS='-O0 -g'`, no test library (`ltests`), so `T.allocfailnext()` is not available.
- **Outcome:** root cause found with Petard, and the upstream fix was reproduced in memory. The allocation failure was injected by the debugger instead of the test library. Only the bugs-page description (weak metatable, emergency GC, `T.allocfailnext` in the example) was read before the investigation. The fix diff was read after the in-memory proof.
- **Wall time and tool calls:** about 35 minutes; about 75 MCP calls (about 40 by hand while exploring, then 18 for one scripted reproduction run). Each later reproduction takes 18 calls and under 2 seconds.

## Reproduction

```lua
-- /workspace/b13.lua: the upstream example without T.allocfailnext()
local mt = setmetatable({__newindex={}}, {__mode='v'})
local t = setmetatable({}, mt)
for i=1, 10 do t[i] = 1 end
local ni = rawget(mt, "__newindex")
print("done", rawget(t, 1), ni, ni and ni[1])
```

Without a debugger it prints `done nil table: 0x… 1` and exits 0: no allocation fails. The bug needs a failed allocation at exactly one point: the first allocation of `t[1] = 1` inside the `__newindex` table's resize. Petard injected that failure:

1. `set_breakpoint luaV_finishset condition "*(u64)rdx == 1"` (rdx is `key`, so this stops at the `t[1]` assignment; 199 earlier `finishset` calls from the standard library are skipped).
2. `set_breakpoint l_alloc condition "rcx != 0"` (rcx is `nsize`, so frees are skipped), then `continue`. The first hit is `l_alloc` ← `luaM_realloc_` ← `luaH_resize` (ltable.c:573, the array part, 16 bytes) ← `rehash` ← `luaH_newkey` ← `luaH_finishset` ← `luaV_finishset` (lvm.c:342).
3. Force `l_alloc` to return NULL without running it: `evaluate "*(u64)rsp"` for the return address, then `set_regs {rip: ret, rsp: rsp+8, rax: 0}`.
4. Remove both breakpoints, `continue`: **SIGSEGV** in `luaH_getshortstr+0x18` (ltable.c:774) ← `reinsert` ← `luaH_resize` (ltable.c:585). The crash is the same on every run.

A Python driver (18 MCP calls) does steps 1-4. It lives in the scratchpad and is not part of the repo.

## Investigation log

1. `launch lua b13.lua`, conditional breakpoint on `luaV_finishset` (key == 1). Stopped in the prologue; `frame_locals` said so and named the post-prologue address (`luaV_finishset+0x1c`). The backtrace showed the call comes from `luaV_execute` (lvm.c:1330, `OP_SETI`). Conclusion: this is the script's `t[1] = 1`.
2. `l_alloc` breakpoint with `rcx != 0`. The first allocation after that point is the array part of the table being resized. **STALL (small):** conditions allow one comparison only. "`l_alloc` with `nsize != 0` *and* `luaV_finishset` on the stack" could not be written, so I armed the breakpoints in two stages: a second breakpoint is planted after the first one hits. That works by hand but takes one extra round trip per stage (C-CON-04).
3. `frame_locals frame=6` (`luaV_finishset`): `loop = 1`, `tm = 0x0`, `h = 0x…cd50`. So the loop already followed `__newindex` once: `h` is the `__newindex` table `{}`, not `t`. `frame_locals frame=2` (`luaH_resize`): `t` = the same `h`, `oldasize = 0`, `newasize = 1`. Hypothesis: `h` is referenced only by the weak-valued metatable and by a C local, so an emergency GC inside this allocation sees it as unreachable.
4. `type_layout Table addr=h`: 56-byte object, `array` at +0x10, `node` at +0x18, `lsizenode` at +0xb.
5. Forced `l_alloc` → NULL (step 3 above). **STALL:** Petard has no "return from this function with value X" or "finish" tool, and no allocator fault injection. I faked the return by hand: read `[rsp]`, set `rip`, `rsp` and `rax` with `set_regs`. That took 3 calls, and getting it wrong would corrupt the stack silently (C-EXE-19, C-EXE-02).
6. Before resuming, I set two `watch_write` watchpoints on the table header: `h+0x8` (8 bytes: `tt`, `marked`, `flags`, `lsizenode`, `alimit`) and `h+0x10` (`array`). Then `continue` ×4. This step is where Petard helped most:
   - hit 1: `whitelist` (lgc.c:1158) ← `enterinc` ← `fullgen` ← `luaC_fullgc` ← `tryagain` (lmem.c:166) ← `luaM_realloc_` ← `luaH_resize`. The emergency GC has started, in generational mode because `lua.c` switches to it.
   - hit 2: `libc.so.6+0x965c2` ← `cfree` ← `l_alloc` ← `luaM_free_` ← `luaH_free` ← `freeobj` ← `sweep2old` ← `atomic2gen`. **The table being resized is freed**; glibc's tcache key overwrote bytes +0x8..+0xf (`old 05103f00…`, `new e404d327…`).
   - hit 3: `exchangehashpart` (ltable.c:531) ← `luaH_resize:579`: **use-after-free write** into the freed table.
   - hit 4: `luaH_resize:580` writes `t->array = newarray` into the freed table (second UAF write).
   **STALL (medium):** nothing on these stops says "this address is inside a chunk freed at hit 2". `addr_location` is `null` for heap addresses, and the `free` frame inside libc has no symbol (`libc.so.6+0x965c2`, glibc without debug info). I worked out "freed, then written" by hand by lining up the watch stops (C-MEM-03, C-MEM-01, C-MEM-18, C-BIN-03).
7. Removed the watchpoints and ran `continue`: SIGSEGV at `luaH_getshortstr+0x18`, `mov edx, dword ptr [rax+0xc]` with `rax = 0xffffd8b1…`. **STALL (small):** the stop has no `si_addr` or `si_code`, so I took the faulting address from `disassemble` plus `get_regs` (C-EXE-05, C-MEM-12). Also `disassemble {addr: "$rip"}` is refused ("unknown symbol `$rip`"), so I had to copy the pc by hand.
8. Why it crashes: `frame_locals frame=3` (`reinsert`) gave `size = 128`. Then `type_layout Table addr=&newt` gave `lsizenode = 39`, `node = dummynode_`. The old hash part that `exchangehashpart` swapped out of the freed table carries glibc's tcache-key byte `0x27` as `lsizenode`. `sizenode()` is `1 << 39` on an `int`; at -O0 x86 masks the shift count, so the result is 128. `reinsert` then walks 128 "nodes" from the one-element static `dummynode_` into unrelated `.data` and dereferences a garbage key. The crash is a second-order effect of the free. The real bug is the free of a table that is still in use (step 6).

## In-memory proof

All three runs fail `l_alloc` at the same point (steps 1-3 of Reproduction):

| Run | Extra live change before the forced failure | Result |
|---|---|---|
| A | none | SIGSEGV in `reinsert` / `luaH_getshortstr`; watchpoints show `h` freed by `sweep2old` and then written by `luaH_resize` |
| B | `write_memory addr=mt type=Table field=metatable value=0`: the metatable loses its `{__mode='v'}` metatable, so `__newindex` becomes a strong reference | exits 0, `done nil table: 0x… 1` |
| C | the upstream fix applied by hand: at the `l_alloc` stop, write a `TValue {h, tt=0x45}` at `L->top.p` and add 16 to `L->top.p`. At a breakpoint on the return address `luaV_finishset+0xc1`, restore `L->top.p` | exits 0, `done nil table: 0x… 1`; after the resize `h` has `alimit=1` and a fresh `array` |

Run B proves the weak reference is necessary. Run C shows that anchoring `h` on the Lua stack while `luaH_finishset` runs is sufficient, before reading the fix. Run C needed raw byte writes: `write_memory` field mode cannot write a `TValue` (union `value_` plus `tt_`) in one call, and `L->top` is the union `StkIdRel`, so I wrote both with raw hex.

## Stalls and capability gaps

| # | What I needed | Petard could not | Workaround | Capability ID | Cost |
|---|---|---|---|---|---|
| 1 | Make `l_alloc` (or `malloc`) return NULL once, at the right call | No function-level fault injection, no "return now with value" / `finish` | Read `[rsp]`, `set_regs` rip/rsp/rax by hand | C-EXE-02 (extend from syscalls to function returns), C-EXE-19 | 3 calls per injection; risk of silent stack corruption |
| 2 | Stop at `l_alloc` only when `nsize != 0` **and** inside `luaV_finishset` | Conditions take a single comparison, with no `&&` and no "caller is" atom | Two-stage arming (second breakpoint planted after the first hit) | C-CON-04 | 2 extra round trips |
| 3 | Learn that the watched address had been freed, and by whom | No allocation history, no freed-chunk classification of watch addresses (`addr_location: null`), no libc symbols in the `free` frame | Lined up watchpoint stops by hand and read the `cfree` caller chain | C-MEM-03, C-MEM-01, C-MEM-18, C-BIN-03 | about 4 calls plus reasoning; would be lost on a larger heap |
| 4 | Faulting address of the SIGSEGV | No `si_addr` or `si_code` in the stop | `disassemble` + `get_regs` + arithmetic | C-EXE-05, C-MEM-12 | 2 calls |
| 5 | Re-run the exact failing schedule repeatedly | No repro or recipe primitive (a saved list of breakpoint arm, force return, continue) | Wrote an 18-call Python driver | C-CON-12, C-BIN-14 | about 10 minutes |

What worked well: conditional breakpoints with memory loads (`*(u64)rdx == 1`) skipped 199 library calls; `set_regs` gave full control over the return; `watch_write` with old/new bytes, `writer_location` and source lines on every frame made the free and the use-after-free visible live; `type_layout` with `addr` and `fields` decoded the freed header and `newt` straight away; `write_memory type/field` made Run B one call. The investigation never needed a rebuild or `printf`.

## Petard defects found

1. **Line number disagrees between `backtrace` and `frame_locals` for caller frames.** At the same stop, `backtrace` says `#6 0x…3af2 luaV_finishset+0xc1 (lvm.c:342)` (correct: the call site, pc-1). `frame_locals {"frame":6}` says `"label": "luaV_finishset+0xc1 (lua-5.4.7/src/lvm.c:343)"` (the line of the return address). `set_breakpoint luaV_finishset+0xc1` also reports `lvm.c:343`, which is correct for a breakpoint. Expected: `frame_locals` labels for frames ≥ 1 use the same pc-1 lookup as `backtrace`.
2. **`disassemble {"addr": "$rip"}`** returns `unknown symbol `$rip``, although `evaluate` accepts `$rip`. Expected: register atoms accepted, or a "current pc" default when `addr` is omitted. Minor.
3. (Usability, not a bug) `frame_locals {"names": ["L"]}` matches `val`, `slot` and `loop` because the filter is a case-insensitive substring. An exact-match option would help with one-letter C names.

## Comparison with ground truth

Upstream fix ([983bc43](https://github.com/lua/lua/commit/983bc433e6a60cbc4fe3a16f1d4713bacb8e3509)), read after Run C: in the `tm == NULL` branch of `luaV_finishset`, `sethvalue2s(L, L->top.p, h); L->top.p++;` before `luaH_finishset` and `L->top.p--` after it. This is the change Run C made in memory. The commit message says the same thing as step 3: when the metatable is weak, its `__newindex` table can be collected by an emergency GC while `luaV_finishset` uses it. The investigation also showed what the bugs page does not say: the free comes from `sweep2old` in generational mode (the `lua` binary's default), and the visible crash is `reinsert` running off `dummynode_` because the tcache key corrupts `lsizenode`.

## Score updates

- **C-EXE-02**: U up. Function-level fault injection ("fail the Nth call to `l_alloc` or `malloc` reached from X") is the capability this bug class needs. Today it replaces a custom test build (`ltests`). It would also cover syscall `ENOMEM`.
- **C-EXE-19**: U up (finish / force return).
- **C-MEM-03** and **C-MEM-18**: U up (freed-chunk attribution on watch stops).
- **C-CON-04**: U up (`&&` and caller conditions).
- **C-EXE-05** and **C-MEM-12**: U up (si_addr on SIGSEGV).
- **C-CON-12**: U up (deterministic failure recipe as one replayable unit).
