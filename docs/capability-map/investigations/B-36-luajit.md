# B-36 LuaJIT: fold rule `(-a) / (-b) ==> a / b` miscompiles unsigned division

- **Upstream:** [LuaJIT issue #1499](https://github.com/LuaJIT/LuaJIT/issues/1499) "Incorrect result from JIT-compiled uint64_t cdata division loop; -O-fwd avoids it" (2026-08-01). Fix: [LuaJIT@5ed524c](https://github.com/LuaJIT/LuaJIT/commit/5ed524c09fec64bed46b4bf74fa03be9083b0963) "Don't fold -a / -b for unsigned operands."
- **Version built:** `4886b676` (the commit named in the report, parent of the fix), `make CCDEBUG=-g CCOPT='-O0 -fomit-frame-pointer'`, x86_64, GC64. The JIT code is the same as in an optimized build; only the compiler itself is `-O0`.
- **Outcome:** root cause found with Petard: the wrong machine instruction in the trace, the trace it belongs to, and the fold call that produced it. All three were proven in memory: a register fix, a code patch and a forced fold return each give the correct result. **Caveat on blindness:** the issue page I read to get the reproducer also shows a maintainer's comment naming `simplify_nummuldiv_negneg`. Steps 1-9 below did not use that name. Step 10 (the fold breakpoint) did. Without the name, the IR dump in step 9 would have pointed at the DIV/NEG fold rules.
- **Wall time and tool calls:** about 45 minutes; about 110 MCP calls (about 40 of them in the trace-table walk script).

## Reproduction

`/workspace/b36.lua` is the reproducer from the issue, unchanged. Under Petard (`launch luajit b36.lua`, `continue`) it exits 1 with `warm = 7736760332538321936LL`, expected `3125074314110934032LL`. With `-joff` it passes. The difference is exactly 2^62, so the quotient `q0` is 1 instead of 0.

## Investigation log

1. `launch`, `continue`: reproduced under ptrace (exit 1, wrong `warm`).
2. Hypothesis from the symptom: `q0 = a / b` is wrong. The script only divides magnitudes in [2^62, 2^63), so a divisor ≥ 2^63 means the operands were not negated. `lookup_symbol divu64` → `lj_carith_divu64`. **STALL (small):** a breakpoint with `rdi > 0x7fffffffffffffff` first stopped at the interpreter's `lcg / 4ULL` (the dividend is large there too). A condition with `&&` on both arguments was not possible, so I moved the condition to `rsi` (C-CON-04). Unsigned comparison of 64-bit values works correctly.
3. `set_breakpoint lj_carith_divu64 condition "rsi > 0x7fffffffffffffff"`, `continue` → stop after 448 false hits, during warmup. `rdi = 11844397718908199654`, `rsi = 13292338516355153006`: the raw `uint64_t` casts of the negative inputs, not their negations. `backtrace` → `#1 0x…d2a6` with no symbol, then `end: no_unwind_info`. **STALL:** the caller is JIT code, and Petard cannot name it, unwind through it, or show the Lua frames above it (C-BIN-21, C-BIN-20, C-BIN-19, C-BIN-06).
4. `runtime_info` lists one `r-xp` anonymous region (64 KiB, the LuaJIT mcode area) with hint `jit_or_anon_executable`. It does not say "LuaJIT" (the binary path is `luajit`), and it gives no trace boundaries. `lookup_symbol 0x…d2a6` → `location: null`.
5. Finding the trace by hand. `read_memory globalL` → `lua_State*`; `type_layout lua_State` → `glref` at +0x10; `GG_State` → `g` at +0x60 and `J` at +0x348; `type_layout jit_State` → `trace` (+0x180), `sizetrace`, `mcarea`/`mctop`; `type_layout GCtrace` → `mcode` (+0x58), `szmcode` (+0x54), `root`, `link`, `startpc`. A Python loop over `J->trace[1..15]` (about 40 `read_memory` calls) found that **trace 15** (a root trace, 826 bytes, linking to trace 1) contains the return address. **STALL:** `evaluate "*(u64)globalL"` fails with "unknown register `globalL`": the evaluator takes no symbols and no types. Walking runtime structures takes raw reads plus offset arithmetic in a client script (C-BIN-10, C-BIN-11).
6. `disassemble addr=<trace 15 mcode> bytes=826`: 159 instructions decode cleanly (including BMI2 `rorx`), and call targets into the binary are symbolized (`call … <lj_carith_divu64>`, `<lj_mem_newgco>`). The wrong code is clear:
   ```
   d215  mov rbx,rdi ; neg rbx ; mov [rsp+0x18],rbx   ; a = 0 - m1   (stored, correct)
   d269  mov rbp,r13 ; neg rbp ; mov [rsp+0x10],rbp   ; b = 0 - m2   (stored, correct)
   d299  mov rdi,[rsp+0x20]                           ; m1 raw  <-- should be a
   d29e  mov rsi,r13                                  ; m2 raw  <-- should be b
   d2a1  call lj_carith_divu64                        ; q0 = m1 / m2
   d2d5  mov rdi,[rsp+0x18] ; mov rsi,[rsp+0x10]
   d2df  call lj_carith_modu64                        ; rem = a % b  (uses the negations)
   ```
   `a % b` uses the negated values, but `a / b` divides the un-negated inputs: (2^64-|A|) / (2^64-|B|) = 1, while |A| / |B| = 0.
7. Breakpoints inside JIT code: software `set_breakpoint 0x…d299 condition "*(u64)(rsp+0x20) == 13710877619148044823"` (A as u64) and hardware `0x…d2a1 action=log`. `continue` stopped exactly at the final `div(A, B)` call. The hardware log breakpoint counted 22 earlier executions of the division through trace 15. Both kinds work in the anonymous mcode region. `backtrace` at that stop is only `#0 0x…d299 ??` (`no_unwind_info`).
8. Live values at the warm call: `[rsp+0x20] = 13710877619148044823` (A raw), `[rsp+0x18] = 4735866454561506793` (|A|), `[rsp+0x10] = 6988739120546013429` (|B|), `r13 = 11458004953163538187` (B raw). JIT result 1, correct result 0.
9. **STALL:** Petard cannot show the trace IR, so it cannot say which IR instruction or optimization produced `d299/d29e`. I used LuaJIT's own `luajit -jdump=+irs` in the shell. It shows `0042 rbx u64 DIV 0004 0009` (the raw loads), while `0035 u64 NEG 0004` and `0040 u64 NEG 0009` feed only the MOD (`0044 u64 MOD 0035 0040`). That is a DIV of two NEGs folded into a DIV of their operands, which is wrong for unsigned types (C-BIN-21; a LuaJIT runtime adapter in the spirit of C-BIN-19 / C-BIN-11).
10. The fold itself, live: `set_breakpoint simplify_nummuldiv_negneg` failed with "unknown symbol" because the `LJFOLDF` macro names it `fold_simplify_nummuldiv_negneg`; `lookup_symbol negneg` found it. A breakpoint at `+0x5` (after the red-zone store of `J`) hit **exactly once** in the whole run. `read_memory J+0xb8` (`J->fold.ins/left/right`): `fins op1=0x8023 op2=0x8028 t=22 o=44`, `left/right t=22 o=47`, that is `DIV.u64(NEG.u64 #35, NEG.u64 #40)`, the IR refs in the dump. **STALL (small):** `IROp1` and `IRType1` are `uint8_t` typedefs, not DWARF enums, so turning 44, 47 and 22 into DIV, NEG and U64 needed `jit/vmdef.lua` and `lj_ir.h` (C-BIN-11).

## In-memory proof

| Run | Live change | Result |
|---|---|---|
| A | none | exit 1, `warm = 7736760332538321936LL` |
| B | stop at `d299` on the final call (step 7), `step` ×2, `set_regs rdi=[rsp+0x18] rsi=[rsp+0x10]` | exit 0, `warm = 3125074314110934032LL` |
| C | fresh run; at the first wrong `lj_carith_divu64` call, patch trace 15's code relative to the return address: `ret-0x3d: 49 f7 dd 49 8b ed` (`neg r13; mov rbp,r13`, so r13 holds `b`) and `ret-0x9: 18` (`mov rdi,[rsp+0x18]`, so rdi holds `a`). `disassemble` confirmed the new code | exit 0, correct `warm` (10 MCP calls in total) |
| D | fresh run; at `fold_simplify_nummuldiv_negneg+0x5`, force the fold to return `NEXTFOLD` (0): `set_regs rip=[rsp], rsp+=8, rax=0` | exit 0, correct `warm`: the trace is compiled without the fold |

Run D is the upstream fix done in memory (skip the fold for this unsigned DIV). The mcode layout was the same in every run (the return address always ended in `…d2a6`), so the code patch in Run C could be scripted as an offset from the return address.

## Stalls and capability gaps

| # | What I needed | Petard could not | Workaround | Capability ID | Cost |
|---|---|---|---|---|---|
| 1 | Name the JIT caller (trace number, Lua function and line) and see its bounds | Anonymous mcode has no symbols; `runtime_info` gives only the 64 KiB area | Walked `globalL → G → GG_State.J → trace[]` with `type_layout` and `read_memory` in a client script | C-BIN-21 (LuaJIT registers traces through the GDB JIT interface when built with `LUAJIT_USE_GDBJIT`), C-BIN-20 (`LUAJIT_USE_PERFTOOLS` writes `/tmp/perf-<pid>.map`) | about 45 calls and 10 minutes |
| 2 | See which IR and which optimization produced the bad instruction | No trace IR view; IR opcode and type fields are bare integers | `luajit -jdump=+irs` in the shell; decoded `o=44/47`, `t=22` with `vmdef.lua` and `lj_ir.h` | C-BIN-11 (runtime pretty-printers / adapters), C-BIN-19 (extend interpreter-mixed stacks to Lua/LuaJIT) | outside tool; about 5 minutes |
| 3 | Backtrace from or through JIT code to the Lua frames | `end: no_unwind_info` at the first JIT frame; interpreter frames appear as `lj_BC_FUNCC+0x44` with no Lua function or line | Inferred the Lua caller from the trace `startpc` | C-BIN-06, C-BIN-19 | lost context on every JIT stop |
| 4 | Dereference a global in an expression (`*(u64)globalL`) | `evaluate` takes only registers and literals | `read_memory addr=globalL` and manual little-endian decode | C-BIN-10 | small, repeated |
| 5 | Force a C function to return a value (the NEXTFOLD proof) | No `finish` / force-return | `[rsp]` → `set_regs rip, rsp, rax` | C-EXE-19 (and C-EXE-02 if extended to function returns) | 3 calls |
| 6 | Stop only on the miscompiled call (both arguments ≥ 2^63) | One comparison per condition | Picked the operand that alone tells the cases apart | C-CON-04 | 1 extra stop |

What worked well, and this is the main result for domain 6: once the address was known, Petard handled JIT code like any other code. `disassemble` over 826 bytes of anonymous memory decoded every instruction and symbolized calls back into the binary. Software and hardware breakpoints (stop and log) in the mcode region hit reliably. Memory loads in conditions picked out the one interesting call. `write_memory` patched executable anonymous code, and `disassemble` confirmed the patch straight away. Every step of the root cause, from wrong result to wrong instruction to wrong IR fold, was proven live without rebuilding LuaJIT.

## Petard defects found

1. **A software breakpoint inside an instruction is accepted silently and crashes the target.** `set_breakpoint {"addr": "fold_simplify_nummuldiv_negneg+0x8"}` returns `ok` (`location: …lj_opt_fold.c:1094`). `+0x8` is the SIB byte of `mov rax,[rsp-0x8]` at `+0x5` (`48 8b 44 24 f8`). The `0xCC` turns it into `mov rax,[rsp+rcx*8-0x8]`, and `continue` returns `kind: signal, signal: SIGBUS, location: fold_simplify_nummuldiv_negneg+0x5`. Nothing in the stop mentions the breakpoint byte inside the faulting instruction (`read_memory` lists it under `masked_breakpoints` with `original: 36`). Expected: when the address falls in a known function (symbol with size), decode from the symbol start and refuse or warn on a non-boundary address (the decoder is already there for `disassemble`). At the least, the signal stop should flag "pc's instruction contains planted breakpoint 1".
2. (Hint gap, minor) `runtime_info` hints for `/workspace/luajit/src/luajit` are only `jit_or_anon_executable`; the Lua/LuaJIT runtime is not identified.

## Comparison with ground truth

Upstream fix (read after Run D): in `simplify_nummuldiv_negneg`, `if (fins->o == IR_DIV && (irt_isu32(fins->t) || irt_isu64(fins->t))) return NEXTFOLD;`. This matches the investigation exactly: the rule fired once, for `DIV` with `t = U64`, and forcing `NEXTFOLD` for that one call fixed the result (Run D). MUL of two NEGs stays foldable for unsigned types (wrapping multiplication is invariant under double negation), and the fix keeps it.

## Score updates

- **C-BIN-21** (GDB JIT interface): U up. LuaJIT ships the producer side (`LUAJIT_USE_GDBJIT`); with it, steps 3-5 collapse into one stop location such as `TRACE_15 b36.lua:4`.
- **C-BIN-20** (perf map): U up (`LUAJIT_USE_PERFTOOLS`).
- **C-BIN-19 / C-BIN-11**: U up. A LuaJIT runtime adapter (trace table, IR listing with opcode names, Lua frames) would remove the outside `-jdump`.
- **C-BIN-06**: U up (unwind through JIT frames, or at least stop cleanly with the trace name).
- **C-BIN-10**, **C-EXE-19**, **C-CON-04**: U up, same pattern as B-13.
- Not raised: disassembly, breakpoints and patching in anonymous executable memory. They work today.
