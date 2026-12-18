# 04 - Binaries, symbols and language runtimes

Scope: DWARF and type info (incl. split DWARF, debuginfod), stripped / PIE / static binaries, JIT code (perf map, GDB JIT interface), C++ (vtables, exceptions, STL pretty-printing), Rust (enums, panics, async), Go (goroutines, its own scheduler), dynamic loader events (shared library load breakpoints), decompiler integration (Ghidra, IDA, Binary Ninja), correlating runtime state with Petard's Semantic IR.

Entry format and scoring: [README](README.md).

Research pass: 2026-12-05, code read against `crates/control/src` at commit `279dad6`. No corpus bug has been run against these entries yet, so every U is an estimate (`?`). Claims marked *(unverified)* were not checked against a primary source.

## Ranked summary (this area)

| Rank | ID | Capability | Petard today | P | Notes |
|---|---|---|---|---|---|
| 1 | C-BIN-01 | C++ (Itanium) demangling | Missing | 7.0 | Only `rustc_demangle` runs; C++ names stay `_ZN...`. Days of work. |
| 2 | C-BIN-14 | Breakpoint specs survive relaunch / re-resolve | Missing | 7.0 | Breakpoints are bare addresses and every `launch` starts with none. |
| 3 | C-BIN-02 | Compressed debug sections + dwz supplementary files | Missing | 6.0 | `object` built without `compression`; Go DWARF is compressed by default. |
| 4 | C-BIN-11 | Aggregate values + language pretty-printers | Partial | 5.0 | `frame_locals` / `type_layout` show scalars only. |
| 5 | C-BIN-20 | JIT symbolization from perf map / jitdump | Missing | 5.0 | `runtime_info` finds anon exec regions but cannot name them. |
| 6 | C-BIN-26 | Binary identity and debug-info provenance in evidence | Missing | 5.0 | Regulated domain: tie every review to the exact build-id. |
| 7 | C-BIN-06 | Complete CFI unwinder | Partial | 4.5 | Only CFA=rsp/rbp + offset, `.eh_frame` only, no callee-saved regs. |
| 8 | C-BIN-07 | Inline frames (backtrace, locals, breakpoints) | Missing | 4.5 | Explicitly left out at `symbols.rs:1224`. |
| 9 | C-BIN-08 | Full DWARF location expressions, entry values | Partial | 4.5 | Single-op expressions only; `-O2` code shows "unsupported". |
| 10 | C-BIN-10 | Typed source-level expression evaluator | Missing | 4.5 | `evaluate` takes registers and integers only. |
| 11 | C-BIN-12 | Source-line stepping: step / next / finish | Missing | 4.5 | `step_over` is a single-step (`mcp.rs:347`). Overlaps 01. |
| 12 | C-BIN-13 | Shared-library load events, deferred breakpoints | Missing | 4.5 | `launch` stops before `ld.so` maps libc. |
| 13 | C-BIN-24 | Live code patching with assembler + provenance | Partial | 4.5 | Raw-hex `write_memory` only. |
| 14 | C-BIN-16 | Rust runtime support | Partial | 4.0 | Demangling, but no enums, `dyn`, panics or std layouts. |
| 15 | C-BIN-27 | Semantic IR symbol population | Missing | 4.0 | `Function`/`Type`/`Variable` node kinds exist but are never created. |
| 16 | C-BIN-03 | Separate debug files: build-id, debuglink, MiniDebugInfo, debuginfod | Missing | 3.5 | Distro libraries are symbol-only today. |
| 17 | C-BIN-15 | C++ runtime: exceptions, RTTI, vtables, classes | Missing | 3.5 | `type_layout` ignores `DW_TAG_class_type`. |
| 18 | C-BIN-22 | Stripped binary symbolization | Partial | 3.5 | Falls back to `.dynsym`; no FDE-boundary or signature naming. |
| 19 | C-BIN-19 | CPython native-mixed stacks | Missing | 3.0 | Only a "python" hint string. |
| 20 | C-BIN-05 | Scalable DWARF index and cache | Partial | 2.5 | Every `frame_locals` / `type_layout` re-reads and rescans the ELF. |
| 21 | C-BIN-17 | Async task introspection (Tokio) | Missing | 2.3 | No agent tool does this out of process. |
| 22 | C-BIN-09 | Thread-local variables | Missing | 2.0 | `DW_OP_form_tls_address` reported as unsupported. |
| 23 | C-BIN-18 | Go runtime support | Missing | 2.0 | No `.debug_frame`, no compressed DWARF, no goroutines. |
| 24 | C-BIN-23 | Decompiler bridge (Ghidra / IDA / Binja) | Missing | 2.0 | Static RE MCPs exist; none links to a live process with evidence. |
| 25 | C-BIN-04 | Split DWARF (`.dwo` / `.dwp`) | Missing | 1.5 | Large C++ builds only. |
| 26 | C-BIN-21 | GDB JIT interface | Missing | 1.5 | LLVM ORC/MCJIT clients. |
| 27 | C-BIN-25 | Multi-arch disassembly and unwinding (aarch64) | Missing | 1.0 | x86-64 only (`iced-x86`). |

## What Petard has today

Read from `crates/control/src` on 2026-12-05. Symbol work lives in `symbols.rs` (gimli 0.34 + object 0.40 + rustc-demangle, `crates/control/Cargo.toml:21-29`), the tools in `debug.rs`, the schemas in `mcp.rs`.

**ELF symbols and modules**

- Every ELF mapped into the target is parsed once and cached by path, size and mtime (`symbols.rs:280-309`). Files over 512 MiB are skipped silently (`symbols.rs:25`, `:289`).
- The load bias comes from matching a `/proc/pid/maps` file offset to a `PT_LOAD` segment (`symbols.rs:181-185`, `:312-342`), so PIE executables and shared libraries resolve. Mappings without an absolute path (anonymous, JIT, `memfd:`) are skipped (`symbols.rs:316`).
- Symbols come from `.symtab` plus `.dynsym`, functions and data only (`symbols.rs:71-79`). A stripped binary falls back to `.dynsym` exports.
- Names run through `rustc_demangle` only (`symbols.rs:84`). C++ Itanium names (`_ZN3foo3barEv`) stay mangled, and so does every other language.
- Address grammar: integer, hex, `symbol`, `symbol+off`, `module!symbol`, `file:line` (`symbols.rs:468-509`). `file:line` takes the lowest `is_stmt` address only (`symbols.rs:152-179`), so a line with several copies (inlining, templates, loop splitting) resolves to one address.
- `lookup_symbol` resolves in both directions and substring-searches names (`debug.rs:1681-1703`, `symbols.rs:512-533`).

**DWARF**

- Line tables from all units, with `comp_dir` joining (`symbols.rs:188-257`).
- Sections load by name from the same file only (`symbols.rs:198-205`, again at `:782-789` and `:1234-1241`). There is no `.gnu_debuglink`, build-id, `.gnu_debugaltlink` (dwz), `.dwo`/`.dwp` or debuginfod lookup anywhere in the crate (grep for `debuglink|build_id|debuginfod|dwo` finds nothing).
- `object` is built with `default-features = false` and `read_core, elf, std` (`Cargo.toml:28`), which leaves out the `compression` feature, and the code reads `section.data()`, which "does not do any decompression" ([object docs](https://docs.rs/object/0.40.0/object/read/trait.ObjectSection.html)). `SHF_COMPRESSED` and `.zdebug_*` sections therefore parse as garbage or empty.
- `type_layout` (`symbols.rs:769-839`, tool at `debug.rs:1292`) matches `DW_TAG_structure_type`, `union_type` and `typedef` by bare name (`symbols.rs:796-799`). It does not match `DW_TAG_class_type`, namespaces, `DW_TAG_inheritance` or `DW_TAG_variant_part` (Rust enums), and it reports bitfields, nested members (`depth`, max 4), and scalar kinds (`symbols.rs:705-761`). Type names are C-style (`symbols.rs:1078-1164`).
- `frame_variables` (`symbols.rs:1225-1292`) lists parameters and locals of the `DW_TAG_subprogram` covering the pc, following `DW_AT_abstract_origin` / `DW_AT_specification` across units for gcc LTO and `.constprop` clones (`symbols.rs:1012-1075`). Inlined callees are left out ("inlined callees are left out", `symbols.rs:1224`). The prologue is detected so stale stack slots are hidden (`symbols.rs:1294-1340`, `debug.rs:1990-2003`).
- Location expressions: only single-operation `fbreg`, `addr`, `addrx`, `regN`, `bregN`, plus `DW_AT_const_value` (`symbols.rs:1438-1465`). Anything longer (`DW_OP_piece`, `DW_OP_stack_value`, `DW_OP_entry_value`, `DW_OP_form_tls_address`) comes back `Unsupported` (`symbols.rs:1452`). Registers map to GPRs 0-16 only (`symbols.rs:1483-1503`).

**Unwinding and frames**

- `backtrace` (`debug.rs:1852-1927`) uses `.eh_frame` CFI where present, else the rbp chain (`debug.rs:4097-4131`). The CFI rule supports only CFA = rsp or rbp + offset (`symbols.rs:559-571`) and recovers only the return address and rbp (`symbols.rs:572-581`). `.debug_frame` is not read (Go binaries ship CFI there). CFA expressions (PLT stubs, the glibc signal trampoline) end the walk. Caller lines use `pc-1` (`debug.rs:1876-1883`). There is one frame per pc: no inline frames.
- `frame_locals` (`debug.rs:1929-2160`) reads scalars up to 8 bytes. Register-held variables are only readable in frame 0, because callee-saved registers are not unwound (`debug.rs:2004-2013`). Vector/FP registers are not read (`debug.rs:2016-2022`).

**Code**

- `disassemble` decodes x86-64 only with `iced-x86` (decoder, Intel formatter, instr_info, no encoder: `Cargo.toml:24`, `disasm.rs:7-9`), masks software-breakpoint bytes, labels branch targets with symbols, and flags the pc (`debug.rs:1705-1845`). Its note tells the agent to patch by writing new encodings with `write_memory` (`debug.rs:1842`). There is no assembler.
- `write_memory` can write a struct field by name, encoded from DWARF (`mcp.rs:364`, `debug.rs:1400`).
- `evaluate` (`eval.rs:13-22`, `:228-255`) takes registers, integers, `+ - *`, and `*(u8..u64|ptr)` loads. It has no symbols, variables, types or members. Breakpoint conditions use the same grammar (`eval.rs:278`).

**Runtimes and JIT**

- `runtime_info` (`debug.rs:2475-2521`) lists executable anonymous mappings as "JIT-like" and adds hint strings from the binary path and maps (`debug.rs:3417-3443`: `python`, `javascript/node`, `lua`, `jit_or_anon_executable`). It does not read perf maps, the GDB JIT descriptor, Go, JVM or .NET structures.

**Loader and breakpoints**

- `launch` stops at the post-`execve` trap (`debug.rs:548-568`), before `ld.so` has mapped any `DT_NEEDED` library, so `set_breakpoint { addr: "epoll_ctl" }` fails with "unknown symbol" until the agent first runs to `main`. There is no `r_debug` / `_dl_debug_state` / rtld-probe handling (grep finds none).
- A breakpoint stores only `addr` (`debug.rs:160-176`), and each `launch` creates a fresh `TargetSlot` with no breakpoints (`debug.rs:571-584`). Symbolic specs are not kept, so nothing re-resolves across relaunch (new ASLR base) or `dlopen`.
- The container seccomp profile (`seccomp/ptrace.json`) has no `personality`, so ASLR cannot be turned off inside the sandbox. It also has no `memfd_create` or `perf_event_open`.

**Semantic IR**

- `NodeKind` declares `Function`, `Type`, `Variable` and `BasicBlock` (`ir.rs:108-127`), and `EdgeKind` declares `Calls`, `DataFlowsTo`, `ControlFlowsTo` and `DerivedFrom` (`ir.rs:130-142`). The control crate never creates any of them. Only `Module` (main binary only, `ir.rs:504-520`), `Process`, `Thread`, `MemoryRegion`, `Breakpoint`, `Patch`, `AddressRange`, evidence and constraint nodes are written. Breakpoint nodes carry the address but not the symbol or `file:line` (`ir.rs:529-579`). JIT-like regions are tagged on `MemoryRegion` nodes (`ir.rs:764`).

**Sandbox image**

- Debian bookworm with gcc/g++, Rust 1.91.1, Python 3, Node (`Dockerfile:65-93`). No gdb, no JDK, no `-dbgsym` packages, no debuginfod client. The root filesystem is read-only (`docker-compose.yml:68`). Since then the image has gained Go 1.27.4 ([ci.md](../ci.md#sandbox-jobs-control-host)). The strong overlay keeps the base network and only turns Go module downloads off ([isolation.md](../isolation.md)).

## Entries

### C-BIN-01 C++ (Itanium) and multi-language demangling

- **What:** Backtraces, stop locations, `lookup_symbol` and disassembly labels show `std::vector<int>::push_back(int const&)`, not `_ZNSt6vectorIiSaIiEE9push_backERKi`. Lookup accepts the demangled form too.
- **Mechanism:** Itanium C++ ABI mangling (gcc/clang on Linux). Pure userspace: the `cpp_demangle` crate, or `symbolic-demangle`, which wraps C++, Rust v0/legacy and Swift *(unverified crate scope)*. Keep the raw name as a secondary key so `module!_Z...` still resolves. DWARF `DW_AT_linkage_name` gives the same name.
- **Petard today:** **Missing.** Only `rustc_demangle::demangle` runs (`symbols.rs:84`). It leaves C++ names untouched, so every C++ frame and every libstdc++ frame shows mangled.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, pwndbg, gef, Ghidra, IDA, Binary Ninja, Frida `DebugSymbol`, perf, py-spy `--native`. Table stakes.
- **Unblocks bugs:** every C++ target (databases, browsers, game engines, LLVM). No corpus ID yet.
- **Agent angle:** Mangled names waste model tokens and the model often misreads them. Return `name` (demangled, optionally without parameter lists to save tokens) and `mangled` in `detail` mode. Let `lookup_symbol` accept `ns::Class::method` and pick overloads by listing them.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=0 C=1 -> **P=7.0**
- **Sources:** [Itanium C++ ABI mangling](https://itanium-cxx-abi.github.io/cxx-abi/abi.html#mangling) *(not re-fetched)*; [cpp_demangle](https://docs.rs/cpp_demangle) *(unverified)*; [symbolic-demangle](https://docs.rs/symbolic-demangle) *(unverified)*.

### C-BIN-02 Compressed debug sections and dwz supplementary files

- **What:** Line tables, types and locals work for binaries whose DWARF is zlib/zstd-compressed or deduplicated by `dwz` into a shared supplementary file. This is common in Go binaries and distro debug packages.
- **Mechanism:** ELF gABI `SHF_COMPRESSED` (`ELFCOMPRESS_ZLIB`, `ELFCOMPRESS_ZSTD`) and legacy GNU `.zdebug_*` (`"ZLIB"` + big-endian size). In `object` 0.40 the `compression` feature (flate2 + ruzstd) is on by default but off in Petard's build ([features](https://docs.rs/crate/object/0.40.0/features)), and the reader must call `uncompressed_data()` instead of `data()`. For dwz: `.gnu_debugaltlink` holds a filename plus build-id, and DIEs use `DW_FORM_GNU_ref_alt` / `DW_FORM_GNU_strp_alt`. The DWARF 5 equivalent is `.debug_sup` with `DW_FORM_ref_sup4/8` ([dwz PR27440](https://sourceware.org/pipermail/dwz/2021q1/000930.html)). gimli supports this through `Dwarf::load_sup`. Rust's own std symbolizer is a complete reference: gABI zlib/zstd, `.zdebug`, debugaltlink with a build-id check ([std elf.rs](https://doc.rust-lang.org/src/std/backtrace/src/symbolize/gimli/elf.rs.html)). Go has compressed DWARF by default since 1.11 ([go.dev/doc/gdb](https://go.dev/doc/gdb)).
- **Petard today:** **Missing.** `Cargo.toml:28` drops `compression`. `symbols.rs:198-205` reads `s.data()`. `resolve_ref` handles only `UnitRef` / `DebugInfoRef` (`symbols.rs:989-1000`). Uncompressed size must be capped, since the object docs warn the header size is unbounded.
- **Domains:** 1, 3, 6 (Go and distro libraries reach every domain).
- **Who has it:** gdb, lldb, delve, elfutils, Rust std backtrace, perf.
- **Unblocks bugs:** any Go target; any target using Fedora/RHEL debuginfo (dwz-processed) *(unverified that current Fedora still runs dwz by default)*.
- **Agent angle:** No new tool; existing tools stop returning "no DWARF ... (built with -g?)" for binaries that do have DWARF. Add a `debug_info: {compressed, sup_file}` field to `lookup_symbol` / `runtime_info` so the agent knows why info is present or missing.
- **Sandbox constraints:** decompression memory grows with the uncompressed size; keep the existing 512 MiB guard and add a decompressed-size cap.
- **Scores:** U=2? D=2 X=0 C=1 -> **P=6.0**
- **Sources:** [object features](https://docs.rs/crate/object/0.40.0/features); [object ObjectSection](https://docs.rs/object/0.40.0/object/read/trait.ObjectSection.html); [Rust std gimli/elf.rs](https://doc.rust-lang.org/src/std/backtrace/src/symbolize/gimli/elf.rs.html); [go.dev/doc/gdb](https://go.dev/doc/gdb); [dwz DWARF 5 sup](https://sourceware.org/pipermail/dwz/2021q1/000930.html).

### C-BIN-03 Separate debug files: build-id, debuglink, MiniDebugInfo, debuginfod

- **What:** When a library or binary is stripped but its debug info exists elsewhere (a `-dbgsym` package, a build output directory, a debuginfod server), Petard finds and uses it automatically: libc, libevent, openssl and the target itself get file:line, types and locals.
- **Mechanism:** `NT_GNU_BUILD_ID` note -> `<debug-dir>/.build-id/ab/cdef....debug`. `.gnu_debuglink` (name + CRC32) searched in the exe directory, `.debug/`, and `<debug-dir>/<abs path>` ([gdb Separate Debug Files](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Separate-Debug-Files.html)). Fedora-style MiniDebugInfo is an xz-compressed ELF in `.gnu_debugdata` holding a `.symtab` of static functions ([gdb MiniDebugInfo](https://sourceware.org/gdb/current/onlinedocs/gdb.html/MiniDebugInfo.html), *(not re-fetched)*). debuginfod is HTTP by build-id for debuginfo, executables and sources ([gdb Debuginfod](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Debuginfod.html)).
- **Petard today:** **Missing.** `ElfInfo::parse` reads only the mapped file (`symbols.rs:61-127`). Neither the build-id nor the CRC is read.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, delve (build-id path), elfutils `eu-stack`, perf, Rust std backtrace (build-id + debuglink, CRC not checked).
- **Unblocks bugs:** bugs that cross into distro libraries: libc allocator state, libevent internals (unbound #1292 sits inside libevent `evmap_io_active_`; whether its libevent was a distro build is unverified), openssl.
- **Agent angle:** Add a `debug_info_status` tool listing each module with `{build_id, debug_source: inline|build-id|debuglink|debuginfod|minidebuginfo|none}` so the agent asks the human for the missing package instead of guessing. Add an optional host-side `fetch_debuginfo(build_id)` that the host (not the sandbox) performs.
- **Sandbox constraints:** the rootfs is read-only, so debug files must be baked into the image (`apt install libc6-dbg` etc.) or mounted read-only under `/workspace/.debug`. debuginfod would be proxied by `petard-host` from an allowlisted server, with the downloaded file checked against the build-id. Record the fetch as evidence (see C-BIN-26).
- **Scores:** U=2? D=3 X=0 C=2 -> **P=3.5**
- **Sources:** [gdb Separate Debug Files](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Separate-Debug-Files.html); [gdb Debuginfod](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Debuginfod.html); [Rust std elf.rs](https://doc.rust-lang.org/src/std/backtrace/src/symbolize/gimli/elf.rs.html).

### C-BIN-04 Split DWARF (`.dwo` / `.dwp`)

- **What:** Binaries built with `-gsplit-dwarf` (common in Chromium, LLVM and large Bazel/CMake C++ builds) still give types, locals and inline info.
- **Mechanism:** DWARF 5 skeleton units (`DW_UT_skeleton`) carry `DW_AT_dwo_name` + `DW_AT_comp_dir` + a dwo id. The full unit lives in a `.dwo` file or in a `.dwp` package. gimli exposes `DwarfPackage` and split-unit loading. `addr2line::Loader` "will load ... split DWARF files as needed" ([addr2line](https://docs.rs/addr2line/latest/addr2line/)). The Rust std symbolizer loads `<exe>.dwp`, then individual `.dwo` files ([std elf.rs](https://doc.rust-lang.org/src/std/backtrace/src/symbolize/gimli/elf.rs.html)).
- **Petard today:** **Missing.** Skeleton units have line tables in the main file, so `file:line` works, but `frame_variables` / `type_layout` find no DIEs.
- **Domains:** 1, 5.
- **Who has it:** gdb, lldb, addr2line crate, Rust std.
- **Unblocks bugs:** large C++ projects only. Likely low until such a project enters the corpus.
- **Agent angle:** transparent; report `split_dwarf: missing_dwo` per module so the agent knows to ask for the `.dwo` directory.
- **Sandbox constraints:** `.dwo` paths are absolute build paths; map them into `/workspace` with a path-substitution rule (gdb's `set substitute-path` equivalent).
- **Scores:** U=1? D=1 X=0 C=2 -> **P=1.5**
- **Sources:** [addr2line](https://docs.rs/addr2line/latest/addr2line/); [Rust std elf.rs](https://doc.rust-lang.org/src/std/backtrace/src/symbolize/gimli/elf.rs.html); [DWARF 5 spec](https://dwarfstd.org/dwarf5std.html) *(not re-fetched)*.

### C-BIN-05 Scalable DWARF index and cache

- **What:** `frame_locals`, `type_layout` and `write_memory type+field` answer in milliseconds on 100 MB-1 GB binaries (Rust release-with-debug, Chromium, PostgreSQL with LTO), not seconds per call.
- **Mechanism:** Parse once, index units by address range (`.debug_aranges` / `.debug_rnglists`), functions by pc, and types by name. Use `.debug_names` (DWARF 5) or `.gdb_index` when present. mmap instead of `fs::read`. gimli is lazy, so the cost is Petard's own linear `next_dfs` scans.
- **Petard today:** **Partial.** Symbols and line tables are cached (`symbols.rs:280-309`). But `type_layout` and `frame_variables` re-read the whole file and re-parse on every call (`symbols.rs:775-776`, `:1227-1228`), `type_layout` scans every DIE of every unit until a name matches (`symbols.rs:790-835`), and `unit_containing` rescans the unit headers for each cross-unit ref (`symbols.rs:968-980`). Files over 512 MiB are skipped silently (`symbols.rs:25`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb (index cache, `.gdb_index`), lldb (manual DWARF index + `.debug_names`), delve.
- **Unblocks bugs:** large targets where an agent calls `frame_locals` on each of 20 frames. Promote U once a big target is in the corpus.
- **Agent angle:** agents call these tools in loops (per frame, per hit), so latency compounds. Also report "module skipped: 1.3 GiB over limit" so a missing symbol is explained.
- **Sandbox constraints:** memory limits in the container; mmap keeps the RSS shared with the page cache.
- **Scores:** U=1? D=3 X=0 C=2 -> **P=2.5**
- **Sources:** [gdb Index Files](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Index-Files.html) *(not re-fetched)*; [DWARF 5 `.debug_names`](https://dwarfstd.org/dwarf5std.html) *(not re-fetched)*.

### C-BIN-06 Complete CFI unwinder

- **What:** `backtrace` reaches `main` through optimized code without frame pointers, PLT stubs, signal handlers (`__restore_rt`), Go code and hand-written assembly. `frame_locals` reads register-held variables in outer frames.
- **Mechanism:** Evaluate the full CFI row: CFA as register+offset for any register, CFA expressions (`DW_CFA_def_cfa_expression`, used by glibc's signal trampoline and PLT entries), per-register `Offset`/`ValOffset`/`Register`/`Expression` rules for all callee-saved registers (rbx, rbp, r12-r15). Read `.debug_frame` when `.eh_frame` lacks the pc; the Go linker writes `.debug_frame`, not `.eh_frame` ([golang #23733](https://github.com/golang/go/issues/23733), [LLVM forum](https://discourse.llvm.org/t/eh-frame-or-debug-frame/34058)). Use `.eh_frame_hdr` for binary search. The kernel signal frame is `struct rt_sigframe` (ucontext at a fixed offset) when no CFI covers the trampoline. On aarch64 the RA is in x30 and pointer authentication must be stripped.
- **Petard today:** **Partial.** `frame_rule` returns `None` for any CFA register other than rsp/rbp or for expression rules (`symbols.rs:559-571`), and recovers only RA and rbp (`symbols.rs:572-581`). The fallback trusts rbp (`debug.rs:4123-4130`). Register variables are refused outside frame 0 (`debug.rs:2004-2022`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, delve, libunwind, perf (DWARF mode). Table stakes.
- **Unblocks bugs:** crash in a signal handler (SIGSEGV handlers, async-signal-unsafe deadlocks), `-O2 -fomit-frame-pointer` distro libraries, Go targets.
- **Agent angle:** return `unwound_by: cfi|cfi_expr|signal_frame|frame_pointer|heuristic` per frame and a confidence flag, so the agent knows when a frame might be wrong. Keep the one-line format.
- **Sandbox constraints:** none (memory reads only).
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gimli UnwindTableRow](https://docs.rs/gimli/latest/gimli/read/struct.UnwindTableRow.html) *(not re-fetched)*; [golang #23733](https://github.com/golang/go/issues/23733); [LLVM forum: eh_frame or debug_frame](https://discourse.llvm.org/t/eh-frame-or-debug-frame/34058).

### C-BIN-07 Inline frames in backtraces, locals and breakpoints

- **What:** With `-O2`, a crash "in `parse_header`" shows as `#0 memcpy_inline <- #1 read_u32 [inlined] <- #2 parse_header`, each with its own file:line and parameters. `set_breakpoint "read_u32"` plants on every inlined copy.
- **Mechanism:** `DW_TAG_inlined_subroutine` DIEs with `DW_AT_call_file`/`DW_AT_call_line` and ranges nested inside the subprogram. Line-table rows inside the range belong to the callee. `addr2line::Context::find_frames` returns "a frame for each inline function" ([addr2line](https://docs.rs/addr2line/latest/addr2line/)). gdb shows inlined functions as frames with arguments and locals and lets `step`/`next`/`finish` treat them as calls ([gdb Inline Functions](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Inline-Functions.html)). Multi-location breakpoints: collect every `low_pc` of inlined instances plus out-of-line copies (`.isra`, `.constprop`).
- **Petard today:** **Missing.** `frame_variables` says "inlined callees are left out" (`symbols.rs:1224`) and `collect_vars` descends only `lexical_block` (`symbols.rs:1383-1390`). `backtrace` emits one frame per pc (`debug.rs:1867-1898`). `addr_for_line` returns only the minimum address (`symbols.rs:166-178`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, delve, perf, addr2line/llvm-symbolizer.
- **Unblocks bugs:** any optimized build: release-only bugs, sanitizer-less production repros, LTO builds. This is where "the bug only happens at -O2" lives (domain 3).
- **Agent angle:** frames numbered `#2.1` for inline levels (or `inlined: true`) so `frame_locals frame=2.1` works. Breakpoint results list `locations: [...]`.
- **Sandbox constraints:** none.
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gdb Inline Functions](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Inline-Functions.html); [addr2line](https://docs.rs/addr2line/latest/addr2line/).

### C-BIN-08 Full DWARF location expressions and entry values (fewer "optimized out")

- **What:** Optimized-code variables that live in pieces (a struct split across two registers), as computed values (`DW_OP_stack_value`), or are recoverable from the caller (`DW_OP_entry_value`, call-site parameters) show real values instead of "unsupported" or "optimized out".
- **Mechanism:** A DWARF expression stack machine (gimli's `Evaluation` provides one, requiring register/memory callbacks), `DW_OP_piece`/`bit_piece`, `DW_OP_implicit_value`, `DW_OP_implicit_pointer`, `DW_OP_entry_value` resolved via the caller's `DW_TAG_call_site_parameter` (`DW_AT_call_value`), and FP/vector registers (DWARF 17-32 xmm, via `PTRACE_GETREGSET NT_PRFPREG`). gdb exposes entry values as `param@entry` ([gdb Variables](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Variables.html)).
- **Petard today:** **Partial.** Single-op expressions only, the rest come back `Unsupported("... + more")` (`symbols.rs:1438-1465`). GPRs only (`symbols.rs:1483-1503`). Values capped at 8 bytes (`debug.rs:2082-2093`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb (partial entry values), delve (Go subset).
- **Unblocks bugs:** every `-O2` investigation where the decisive parameter is in a register that was reused.
- **Agent angle:** for each variable, return `value`, or a precise `why_unavailable` (`not live at pc`, `clobbered; entry value 0x..`, `piece 2/2 unavailable`), so the agent picks a better breakpoint location rather than abandoning the variable.
- **Sandbox constraints:** none.
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gdb Variables (@entry)](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Variables.html); [gimli Evaluation](https://docs.rs/gimli/latest/gimli/read/struct.Evaluation.html) *(not re-fetched)*; [DWARF 5 §2.5, §3.4](https://dwarfstd.org/dwarf5std.html) *(not re-fetched)*.

### C-BIN-09 Thread-local variables

- **What:** Read `errno`, `thread_local` C++ objects, Rust `thread_local!`, and per-thread allocator caches (glibc tcache pointer) for any thread by name.
- **Mechanism:** `DW_OP_form_tls_address` / `DW_OP_GNU_push_tls_address` gives an offset in the module's TLS block. The thread pointer comes from `fs_base` (x86-64, in `user_regs_struct`) and the module's TLS offset from the dynamic thread vector (`dtv`) or static TLS layout. gdb uses `libthread_db` (`td_thr_tls_get_addr`), or newer gdb internal glibc/musl support *(unverified for current gdb)*.
- **Petard today:** **Missing.** The expression falls into `Unsupported` (`symbols.rs:1463`).
- **Domains:** 1, 3, 5.
- **Who has it:** gdb, lldb, delve (Go has no TLS variables, but uses `fs` for `g`).
- **Unblocks bugs:** errno-driven error paths, tcache corruption (shared with 02-memory), per-thread state races.
- **Agent angle:** `frame_locals` / typed `evaluate` simply work for TLS names; `select_thread` changes which block is read.
- **Sandbox constraints:** none.
- **Scores:** U=1? D=2 X=0 C=2 -> **P=2.0**
- **Sources:** [ELF Handling for TLS (Drepper)](https://www.akkadia.org/drepper/tls.pdf) *(not re-fetched)*; [gdb Threads](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Threads.html) *(not re-fetched)*.

### C-BIN-10 Typed source-level expression evaluator

- **What:** `evaluate "ctx->hdr.len"`, `"buf[i]"`, `"((struct node*)p)->next->key"`, `"sizeof(struct evmap_io)"`, and the same grammar in breakpoint conditions (`condition: "req->state == 3"`).
- **Mechanism:** Parse a C-like expression and resolve identifiers via the frame scope (locals, params), then statics/globals, then symbols. Apply DWARF types for member offsets, pointer arithmetic scaled by element size, array indexing, casts by type name, and enum constants. Reuse `type_layout`'s DIE walking and C-BIN-08's location evaluator. For conditions, pre-compile to offsets at plant time so each hit is a few `process_vm_readv` calls.
- **Petard today:** **Missing.** `eval.rs` atoms are registers or integers (`eval.rs:228-255`); conditions use the same grammar (`eval.rs:278`). The agent must hand-compute `*(u32)(rdi+16)` from `type_layout` output. That works but costs turns, and the agent can get offsets wrong.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb `print`, lldb `expression`/`frame variable`, delve `print`, WinDbg `dx`. Table stakes.
- **Unblocks bugs:** every investigation that conditions on a struct field. unbound #1292's condition `*(u16)(rdi+16) != 128` (`docs/tools.md:29`) is exactly the hand-computed form.
- **Agent angle:** fewer turns, and the condition text in the IR/review reads as source (`ev->ev_fd == 7`), which a human reviewer can check against the diff.
- **Sandbox constraints:** none. Read-only evaluation. Function calls in expressions are C-EXE-14 (01).
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gdb Expressions](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Expressions.html) *(not re-fetched)*; [lldb variable formatting](https://lldb.llvm.org/use/variable.html) *(not re-fetched)*.

### C-BIN-11 Aggregate value rendering and language pretty-printers

- **What:** One call shows a struct by value (recursively, depth-limited), an array slice, a C string, a pointer target, and language containers as content: `std::vector<int> size=3 {1,2,3}`, `std::string "GET"`, `std::unordered_map`, Rust `Vec`/`String`/`Option`/`HashMap`, Go slices and maps.
- **Mechanism:** A DWARF value printer with a token budget, plus per-library "printers" that read known layouts. gdb's libstdc++ printers are Python and version-specific ([gdb Pretty-Printing](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Pretty-Printing.html), *(not re-fetched)*). rustc ships `gdb_load_rust_pretty_printers.py` / lldb formatters and the `#[debugger_visualizer]` attribute *(unverified detail)*. Go's `runtime-gdb.py` adds printers for strings, slices, maps, channels and interfaces ([go.dev/doc/gdb](https://go.dev/doc/gdb)). Petard cannot run gdb's Python printers. Options: (a) native Rust printers for the top 10 types per language, (b) a small declarative layout language (like natvis) the agent itself can extend, recorded in the IR as a constraint-like artifact.
- **Petard today:** **Partial.** `frame_locals` reads scalars up to 8 bytes (`debug.rs:2082-2093`). `type_layout addr=` shows members with scalar values and labels pointers to symbols (`mcp.rs:423`). Arrays, strings, nested values by pointer and containers need manual `read_memory`.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, delve, CLion/VS Code (natvis), WinDbg `dx`. X=1 for budgeted, agent-shaped output.
- **Unblocks bugs:** C++ / Rust targets, where most state is in containers.
- **Agent angle:** `print_value {expr, depth, max_elems, max_bytes}` returns compact text. Printers are evidence: the review can show `vector size=4097 (capacity 4096!)` with the bytes that back it.
- **Sandbox constraints:** none.
- **Scores:** U=3? D=3 X=1 C=2 -> **P=5.0**
- **Sources:** [gdb Pretty-Printing](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Pretty-Printing.html) *(not re-fetched)*; [go.dev/doc/gdb](https://go.dev/doc/gdb); [libstdc++ debug mode / printers](https://gcc.gnu.org/onlinedocs/libstdc++/manual/debug.html) *(not re-fetched)*.

### C-BIN-12 Source-line stepping: step, next, finish, until

- **What:** `step_line` (into calls, including inline frames), `next_line` (over calls), `finish` (run to return, report return value from rax/xmm0), `until file:line`.
- **Mechanism:** Line table ranges for the current statement; single-step or temporary breakpoint at the return address / next row; a call-depth check by CFA so recursion does not stop early; skip functions without line info (PLT, libc) unless asked. For inline frames, step through virtual frames (C-BIN-07). Return value location from the psABI (rax/rdx, xmm0/1, memory for large structs via `DW_AT_type` of the subprogram).
- **Petard today:** **Missing.** `step_over` is "Phase 0 naive step-over (currently single-step)" (`mcp.rs:347`, `debug.rs:959`). The agent sets temporary breakpoints by hand.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** every debugger. Table stakes. Execution control belongs to [01](01-execution-os.md); listed here because it needs the line table and inline info from this file.
- **Unblocks bugs:** any bug that needs to follow a code path a few lines at a time.
- **Agent angle:** each step returns the new `file:line`, the changed locals (diff of `frame_locals`), and the source line text. That is one tool call per line instead of three.
- **Sandbox constraints:** none.
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [gdb Continuing and Stepping](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Continuing-and-Stepping.html) *(not re-fetched)*.

### C-BIN-13 Shared-library load events and deferred breakpoints

- **What:** Right after `launch`, the agent can set `set_breakpoint "epoll_ctl"` or `"libevent.so!evmap_io_active_"`. Petard plants it the moment the library maps, including libraries `dlopen`ed later (plugins, Python extension modules, JNI). A `stop_on_load: "libfoo"` catchpoint stops when a matching library loads.
- **Mechanism:** glibc's `r_debug` (`_r_debug`, reached via `DT_DEBUG` in the executable's dynamic section or the `_r_debug` symbol in `ld.so`). The debugger breaks on `r_brk` (`_dl_debug_state`) and walks `link_map` when `r_state == RT_CONSISTENT`. glibc also has SystemTap probes `init_start`, `init_complete`, `map_start`, `map_complete`, `reloc_complete`, `unmap_start`, `unmap_complete`, which gdb ≥ 7.5 uses when present. Neither interface handles `dlmopen` namespaces fully ([glibc rtld-debugger-interface.txt](https://sources.debian.org/src/glibc/2.42-9/elf/rtld-debugger-interface.txt), [gdb LinkerInterface](https://sourceware.org/gdb/wiki/LinkerInterface)). A cheaper first cut: an internal breakpoint on `_dl_debug_state` in `ld.so` (found from `PT_INTERP` + its `.symtab`/`.dynsym`) plus re-reading `/proc/pid/maps` on each hit. Static binaries have no `PT_INTERP` and need none of this. Static-pie needs the bias from `AT_ENTRY` in `/proc/pid/auxv`.
- **Petard today:** **Missing.** `launch` returns at the exec trap (`debug.rs:548-600`). Symbols resolve only for already-mapped modules (`symbols.rs:312-342`, `:508`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb (`catch load`, pending breakpoints, `set stop-on-solib-events`) ([gdb catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html)), lldb, delve (plugins), Frida `Process.attachModuleObserver` ([Frida API](https://frida.re/docs/javascript-api/)).
- **Unblocks bugs:** any bug inside a shared library from process start (init-order bugs, constructor crashes, `LD_PRELOAD` interposition). unbound #1292 sits inside libevent `evmap_io_active_`; probably needed, unconfirmed.
- **Agent angle:** `set_breakpoint` answers `{status: "pending", spec: "epoll_ctl"}` instead of an error. `continue` reports `kind: "library_loaded"` only when asked (`stop_on_load`), otherwise loads are silent and pending specs plant. Each load updates `Module` nodes in the IR (today only the main binary gets one, `ir.rs:504-520`).
- **Sandbox constraints:** none beyond ptrace. The internal `ld.so` breakpoint must be hidden from `breakpoint_limits` and `hit_summary`.
- **Scores:** U=3? D=3 X=0 C=2 -> **P=4.5**
- **Sources:** [glibc rtld-debugger-interface.txt](https://sources.debian.org/src/glibc/2.42-9/elf/rtld-debugger-interface.txt); [gdb LinkerInterface](https://sourceware.org/gdb/wiki/LinkerInterface); [gdb Set Catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html); [Frida JavaScript API](https://frida.re/docs/javascript-api/).

### C-BIN-14 Breakpoint specs that survive relaunch and re-resolve

- **What:** Breakpoints keep what the agent typed (`parse_header`, `evmap.c:412`, `libevent.so!evmap_io_active_+0x30`) and are re-planted at the new addresses after `launch` (new ASLR base), `reset` + `launch`, `exec`, or library reload. Address-only breakpoints are flagged as not portable.
- **Mechanism:** Store `{spec, condition, action}` per project/session; re-resolve via `Resolver` on each launch and on each library-load event (C-BIN-13). Docker's default seccomp profile does not allow `personality(ADDR_NO_RANDOMIZE)` ([moby #43011](https://github.com/moby/moby/issues/43011)), and Petard's own profile has no `personality` at all, so symbolic re-resolution is the robust route rather than disabling ASLR.
- **Petard today:** **Missing.** `Breakpoint` holds only `addr` (`debug.rs:160-176`). A new `TargetSlot` starts with `breakpoints: HashMap::new()` (`debug.rs:577`). IR breakpoint nodes are keyed by address (`ir.rs:538`), so the same logical breakpoint is a new node after relaunch.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, delve, every IDE. Table stakes.
- **Unblocks bugs:** hard-to-reproduce bugs that need many runs (domain 3). Each rerun currently costs one `lookup_symbol` + `set_breakpoint` per breakpoint.
- **Agent angle:** `relaunch` keeps the breakpoint set. The IR keys breakpoints by spec, so evidence from run 1 and run 7 links to the same node, and the review can say "hit 0 times in 6 runs, 41 times in run 7".
- **Sandbox constraints:** if address-identical reruns are wanted, add `personality` with only `ADDR_NO_RANDOMIZE` to `seccomp/ptrace.json` as a deliberate, documented weakening, scoped to targets.
- **Scores:** U=2? D=3 X=0 C=1 -> **P=7.0**
- **Sources:** [moby #43011](https://github.com/moby/moby/issues/43011); [Docker seccomp docs](https://docs.docker.com/engine/security/seccomp/).

### C-BIN-15 C++ runtime: exceptions, RTTI dynamic type, vtables, classes

- **What:** Stop when an exception is thrown (optionally by type regex), show its dynamic type and the throw site. Show an object's dynamic type from its vptr (`Base*` is really `Derived`), list a vtable's entries with symbols, and give `type_layout` for `class` types, including base-class subobjects, static members and templates.
- **Mechanism:** Exceptions: break on `__cxa_throw` (args: object, `std::type_info*`, destructor) and `__cxa_begin_catch`. libstdc++ also has SDT probes for `catch throw/rethrow/catch` with regex filtering ([gdb catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html)). Dynamic type: read the vptr at offset 0, find the symbol `vtable for X` (`_ZTV...`) covering it, or read `offset-to-top` and the `type_info` pointer at vptr-16/-8 (Itanium ABI). DWARF: `DW_TAG_class_type`, `DW_TAG_inheritance` (`DW_AT_data_member_location`), `DW_AT_containing_type`, `DW_TAG_template_type_param`, namespaces for qualified names.
- **Petard today:** **Missing.** `type_layout` matches only `structure_type|union_type|typedef` (`symbols.rs:796-799`) and only `DW_TAG_member` children (`symbols.rs:859`), so a `class Foo : Bar` loses `Bar`'s fields. There are no catchpoints, and names stay mangled (C-BIN-01).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb (`catch throw`, `set print object on`, `info vtbl`), lldb (`breakpoint set -E c++`), pwndbg/gef via gdb, IDA/Ghidra (static RTTI/vtable recovery).
- **Unblocks bugs:** type-confusion and use-after-free through stale vptrs (domain 2: vtable hijack verification), unexpected exception paths, `std::terminate` crashes.
- **Agent angle:** `catch {kind: "cxx_throw", type_regex}` as a breakpoint variant. `dynamic_type {addr}` returns `{static, dynamic, vtable_symbol, offset_to_top}`, which is powerful evidence for a type-confusion patch.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=0 C=2 -> **P=3.5**
- **Sources:** [gdb Set Catchpoints](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Set-Catchpoints.html); [Itanium C++ ABI §2.5 vtable layout](https://itanium-cxx-abi.github.io/cxx-abi/abi.html#vtable) *(not re-fetched)*.

### C-BIN-16 Rust runtime: enums, panics, trait objects, std layouts

- **What:** `Option<Box<Node>>` shows as `Some(0x...)`, `Result` as `Err(io::Error{..})`. `&dyn Trait` shows its concrete type from the vtable. A `catch panic` stops at the panic with the message and location. `Vec`, `String`, `HashMap`, `Arc`/`Rc` (strong/weak counts), `RefCell` borrow flags and `Mutex` poison state print as content.
- **Mechanism:** Rust enums are a structure with `DW_TAG_variant_part`, the discriminant named by `DW_AT_discr`, one `DW_TAG_variant` per variant ([rustc dev guide](https://rustc-dev-guide.rust-lang.org/debuginfo/rust-codegen.html), [rustc enums/native.rs](https://doc.rust-lang.org/stable/nightly-rustc/src/rustc_codegen_llvm/debuginfo/metadata/enums/native.rs.html)). Niche-optimized layouts encode the variant in a range of a field, and rustc has a reported bug with negative discriminants ([rust #125147](https://github.com/rust-lang/rust/issues/125147)). Panics: break on `rust_panic` or the `panic_impl` lang item `rust_begin_unwind` ([rustc dev guide: panic](https://rustc-dev-guide.rust-lang.org/panic-implementation.html)). The symbol names change between toolchains, so look them up by pattern. Trait objects are a fat pointer `(data, vtable)`; the vtable symbol names the concrete type *(unverified that rustc always emits a named vtable symbol)*. std layouts are unstable across versions, so printers must key off DWARF member names, not offsets.
- **Petard today:** **Partial.** Rust legacy/v0 demangling (`symbols.rs:84`); `file:line` rejects `::` correctly (`symbols.rs:611-619`). `type_layout` on an enum lists the struct without variants (`collect_members` skips `DW_TAG_variant_part`, `symbols.rs:859`). The sandbox has `rust-stable` toolchain builds (`docs/sandbox-toolchains.md:11`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb ≥ 8.2 (variant parts), rust-gdb/rust-lldb printers, lldb ≥ 18.1 enum formatter ([rust #124745](https://github.com/rust-lang/rust/pull/124745)), CodeLLDB, RustRover. X=1: no agent tool covers Rust well.
- **Unblocks bugs:** `unsafe` memory bugs in Rust crates, panics in production with `panic=abort`, Rust FFI boundaries. Petard itself is Rust: dogfooding.
- **Agent angle:** `catch {kind: "rust_panic"}` returning `message`, `location` and the backtrace in one stop. Enum values as `Variant(fields)` in `frame_locals`.
- **Sandbox constraints:** none.
- **Scores:** U=2? D=3 X=1 C=2 -> **P=4.0**
- **Sources:** [rustc dev guide: debuginfo codegen](https://rustc-dev-guide.rust-lang.org/debuginfo/rust-codegen.html); [rustc enums native.rs](https://doc.rust-lang.org/stable/nightly-rustc/src/rustc_codegen_llvm/debuginfo/metadata/enums/native.rs.html); [rust #125147](https://github.com/rust-lang/rust/issues/125147); [rust #124745](https://github.com/rust-lang/rust/pull/124745); [rustc dev guide: panic implementation](https://rustc-dev-guide.rust-lang.org/panic-implementation.html).

### C-BIN-17 Async task introspection (Tokio first)

- **What:** "Which tasks exist, what is each one awaiting, and which is stuck?" The answer comes from the stopped process without recompiling. Each task gets a logical async stack (`handle_conn -> read_frame -> TcpStream::read`) and its state-machine variant (which `.await` it is parked at).
- **Mechanism:** Out of process, with no cooperation: walk the runtime's task list (Tokio `OwnedTasks` / scheduler queues, layout from DWARF), read each task's `Future` (a generator enum whose variant is the suspend point, encoded with `variant_part`, so it needs C-BIN-16), then recurse into the awaited sub-future fields. In-process alternatives that need recompiling: Tokio task dumps (`Handle::dump()`, requires `--cfg tokio_unstable --cfg tokio_taskdump`, Linux x86/x86_64/aarch64) ([tokio dump test](https://docs.rs/crate/tokio/latest/source/tests/dump.rs)), `async-backtrace` (`#[framed]` + `taskdump_tree`) ([async-backtrace](https://github.com/tokio-rs/async-backtrace)), tokio-console (instrumented runtime) *(not re-fetched)*.
- **Petard today:** **Missing.**
- **Domains:** 3, 5, 1.
- **Who has it:** none out-of-process for agents that we found. Debuggers show only the OS threads parked in `epoll_wait`. X=3.
- **Unblocks bugs:** async deadlocks and lost wakeups in Rust services: a task waits on a channel whose sender was dropped, or a `Mutex` is held across `.await`.
- **Agent angle:** `async_tasks {runtime: "tokio"}` returns one line per task: `id state await_point (file:line) waker_registered`. Add the tasks to the IR as nodes with `Calls`-like edges to the futures they await.
- **Sandbox constraints:** none. Tokio internals change between versions, so key printers off DWARF names and pin tested versions.
- **Scores:** U=1? D=2 X=3 C=3 -> **P=2.3**
- **Sources:** [tokio tests/dump.rs](https://docs.rs/crate/tokio/latest/source/tests/dump.rs); [async-backtrace](https://github.com/tokio-rs/async-backtrace).

### C-BIN-18 Go runtime support: goroutines, scheduler, pclntab

- **What:** List goroutines with status and wait reason, backtrace any goroutine (not only those on an OS thread), print Go strings, slices, maps and interfaces, and step without jumping across goroutines when the scheduler moves them.
- **Mechanism:** Goroutines live in `runtime.allgs`; each `g` holds `sched` (saved pc/sp/bp), `atomicstatus` and `waitreason`. The current `g` sits in TLS (`fs`-relative on amd64) or in r14 in ABIInternal code. Go writes `.debug_frame`, not `.eh_frame` (see C-BIN-06), compresses DWARF by default since 1.11 (C-BIN-02), and keeps `runtime.pclntab` even in stripped binaries ([GoReSym](https://github.com/mandiant/GoReSym)). Go 1.14+ preempts goroutines with SIGURG, chosen partly because debuggers pass it through by default ([Go 1.14 notes](https://go.dev/doc/go1.14), [signal_unix.go](https://go.dev/src/runtime/signal_unix.go)). Petard already passes SIGURG through (`docs/tools.md:13`). Go's own guidance: gdb "is not a reliable debugger for Go programs, particularly heavily concurrent ones", use Delve ([go.dev/doc/gdb](https://go.dev/doc/gdb)). Delve: `goroutines [-t [depth]] [-l] [-with/-without] [-group]` ([delve CLI](https://github.com/go-delve/delve/blob/master/Documentation/cli/README.md)).
- **Petard today:** **Missing.** No Go toolchain in the image (`Dockerfile:65-93`). Unwinding works only through frame pointers (Go amd64 keeps them). Line tables are unreadable when compressed.
- **Domains:** 1, 3, 5, 6 (Go malware RE), 2.
- **Who has it:** Delve (reference), gdb + `runtime-gdb.py` (`info goroutines`, `goroutine N bt`), GoLand, GoReSym/redress (static).
- **Unblocks bugs:** goroutine leaks, deadlocks on channels, and data races in Go services. A corpus entry is needed before investing.
- **Agent angle:** `goroutines {filter, group_by: wait_reason}` with dedup ("812 goroutines in chan receive at worker.go:88"), which is far more useful to a model than 812 stacks.
- **Sandbox constraints:** add a Go toolchain profile; check the seccomp profile against Go runtime syscalls (`sched_getaffinity` and `sigaltstack` are allowed; `timer_create`, used for per-thread profiling timers since Go 1.18, is absent *(unverified that the runtime needs it without profiling)*).
- **Scores:** U=1? D=3 X=1 C=3 -> **P=2.0**
- **Sources:** [go.dev/doc/gdb](https://go.dev/doc/gdb); [Go 1.14 release notes](https://go.dev/doc/go1.14); [runtime/signal_unix.go](https://go.dev/src/runtime/signal_unix.go); [delve CLI README](https://github.com/go-delve/delve/blob/master/Documentation/cli/README.md); [GoReSym](https://github.com/mandiant/GoReSym); [golang #23733](https://github.com/golang/go/issues/23733).

### C-BIN-19 Interpreter-mixed stacks: CPython (JVM via C-BIN-20)

- **What:** A backtrace of a stopped Python process interleaves Python frames (`app.py:42 handle()`) with the native frames of C extensions (`_ssl.c`, numpy). `frame_locals` on a Python frame lists Python locals.
- **Mechanism:** Read interpreter state out of process. CPython 3.12+ (3.13 extended) exports `_Py_DebugOffsets` in the `.PyRuntime` section, giving the struct offsets of thread state, frames and code objects without per-version headers. PEP 768 (3.14) adds a safe attach: write a script path into `debugger_script_path` and set the eval-breaker bit, controlled by `PYTHON_DISABLE_REMOTE_DEBUG` / `-X disable-remote-debug` ([PEP 768](https://peps.python.org/pep-0768/)). py-spy reads memory with `process_vm_readv`, merges native stacks with `--native`, and needs `SYS_PTRACE` in Docker ([py-spy](https://github.com/benfred/py-spy)). Splice the two stacks where native frames are `_PyEval_EvalFrameDefault`.
- **Petard today:** **Missing.** `runtime_info` adds the hint string `python` (`debug.rs:3420-3422`), nothing more. Python 3 is in the image (`Dockerfile:82`).
- **Domains:** 3, 5, 6 (and 2 for C extensions).
- **Who has it:** py-spy, austin, gdb + `python-gdb.py` (`py-bt`), pdb remote attach (3.14), Pernosco *(unverified)*.
- **Unblocks bugs:** C-extension crashes and hangs (GIL deadlock, refcount bugs), and slow Python services where the time goes to native code.
- **Agent angle:** `backtrace {mixed: true}` with `lang: py|c` per frame. PEP 768's injection gives Petard an in-process hook, but running code in the target is intrusive, so treat it as a human-gated action and record it in the IR as a `Patch`-class event.
- **Sandbox constraints:** `process_vm_readv` is already allowed in `seccomp/ptrace.json`; ptrace caps already present.
- **Scores:** U=1? D=2 X=2 C=2 -> **P=3.0**
- **Sources:** [PEP 768](https://peps.python.org/pep-0768/); [py-spy](https://github.com/benfred/py-spy); [Python perf howto](https://docs.python.org/3/howto/perf_profiling.html).

### C-BIN-20 JIT symbolization from perf map and jitdump files

- **What:** Executable anonymous regions found by `runtime_info` get names: a pc in JIT code shows `LazyCompile:*handleRequest app.js:42` or `java.util.HashMap::get` in backtraces, stop locations and disassembly.
- **Mechanism:** `/tmp/perf-<pid>.map`, one text line per symbol: `START SIZE name`, hex without `0x`, file owned by the process owner ([perf jit-interface.txt](https://raw.githubusercontent.com/torvalds/linux/master/tools/perf/Documentation/jit-interface.txt)). Writers: Node `--perf-basic-prof` (+ `--interpreted-frames-native-stack`; the file grows without bound) ([Node.js perf guide](https://nodejs.org/learn/diagnostics/poor-performance/using-linux-perf), [V8 linux-perf](https://v8.dev/docs/linux-perf)); CPython 3.12+ `-X perf` / `PYTHONPERFSUPPORT=1`, and `-X perf_jit` writes `/tmp/jit-<pid>.dump` ([Python perf howto](https://docs.python.org/3/howto/perf_profiling.html)); HotSpot `jcmd <pid> Compiler.perfmap` and `-XX:+DumpPerfMapAtExit` (JDK 16/17) ([JDK-8254723](https://bugs.openjdk.org/browse/JDK-8254723)). The jitdump binary format adds code bytes and debug line info. Map files are append-only, so re-read the tail on each stop and let later entries win for reused addresses.
- **Petard today:** **Missing.** `runtime_info` lists JIT-like regions and tags them in the IR (`debug.rs:2475-2521`, `ir.rs:764`). `Resolver` skips mappings without an absolute path (`symbols.rs:316`).
- **Domains:** 3, 5, 6.
- **Who has it:** perf, py-spy (Python), async-profiler (JVM) *(not re-fetched)*, Pernosco *(unverified)*. Debuggers mostly do not: gdb/lldb use the GDB JIT interface instead (C-BIN-21). X=1.
- **Unblocks bugs:** Node/JVM native-addon crashes, perf debugging of JIT services.
- **Agent angle:** `launch` with `env` already lets the agent add `--perf-basic-prof`; then labels appear everywhere for free. `runtime_info` should say "set PYTHONPERFSUPPORT=1 to name these regions".
- **Sandbox constraints:** `/tmp` is a size-limited tmpfs (`docker-compose.yml:69-75`), and perf maps grow without bound, so point writers to `/workspace` where possible or cap. Do not run `perf` itself: `perf_event_open` is not in the seccomp profile.
- **Scores:** U=1? D=2 X=1 C=1 -> **P=5.0**
- **Sources:** [perf jit-interface.txt](https://raw.githubusercontent.com/torvalds/linux/master/tools/perf/Documentation/jit-interface.txt); [Python perf howto](https://docs.python.org/3/howto/perf_profiling.html); [Node.js using Linux perf](https://nodejs.org/learn/diagnostics/poor-performance/using-linux-perf); [V8 linux-perf](https://v8.dev/docs/linux-perf); [JDK-8254723](https://bugs.openjdk.org/browse/JDK-8254723).

### C-BIN-21 GDB JIT interface (in-memory object registration)

- **What:** Code JIT-compiled by LLVM ORC/MCJIT, some database query compilers, and emulators registers full ELF+DWARF objects in memory. Petard picks them up, so breakpoints by name, line tables and locals work in generated code.
- **Mechanism:** Globals `__jit_debug_descriptor` (`struct jit_descriptor {version, action_flag, relevant_entry, first_entry}`) and a no-op `__jit_debug_register_code()` where the debugger plants a breakpoint. Actions: `JIT_REGISTER_FN` / `JIT_UNREGISTER_FN`. Each `jit_code_entry` points at an in-memory symfile ([gdb JIT Interface](https://sourceware.org/gdb/current/onlinedocs/gdb.html/JIT-Interface.html), [Declarations](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Declarations.html)). lldb implements it in `JITLoaderGDB`, enabled by default except on macOS ([LLVM Debugging JIT-ed Code](https://llvm.org/docs/DebuggingJITedCode.html)). Petard reads the object bytes with `process_vm_readv` and feeds them to the same `ElfInfo::parse` (keyed by address, not path).
- **Petard today:** **Missing.**
- **Domains:** 1, 5, 6.
- **Who has it:** gdb, lldb.
- **Unblocks bugs:** JIT-compiler bugs (PostgreSQL LLVM JIT *(unverified that it registers with the interface by default)*, Julia, Numba).
- **Agent angle:** internal breakpoint like C-BIN-13. New modules appear as `Module` nodes tagged `jit`.
- **Sandbox constraints:** none.
- **Scores:** U=0? D=2 X=1 C=2 -> **P=1.5**
- **Sources:** [gdb JIT Interface](https://sourceware.org/gdb/current/onlinedocs/gdb.html/JIT-Interface.html); [gdb JIT Declarations](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Declarations.html); [LLVM Debugging JIT-ed Code](https://llvm.org/docs/DebuggingJITedCode.html).

### C-BIN-22 Symbolization of stripped binaries

- **What:** In a stripped binary with no debug file, the agent still gets useful names: `sub_401a30` with function boundaries instead of `prog+0x1a30`, names recovered from known library code, Go function names from pclntab, and names imported from an RE tool.
- **Mechanism:** (1) Function starts from `.eh_frame` FDEs (`initial_location` + `address_range`), present in most stripped x86-64 binaries since unwinding needs them. Synthesize `sub_<addr>` with exact sizes. (2) Fedora MiniDebugInfo `.gnu_debugdata` (C-BIN-03). (3) Go `pclntab` ([GoReSym](https://github.com/mandiant/GoReSym)). (4) Signature matching of statically linked library code (IDA FLIRT, Ghidra Function ID) *(not re-fetched)*. (5) Import a symbol map from Ghidra/IDA/Binja (C-BIN-23), or as a plain `addr name` file in perf-map format reusing C-BIN-20's parser.
- **Petard today:** **Partial.** `.dynsym` exports are used (`symbols.rs:71`). Otherwise labels fall back to `module+0xoff` (`symbols.rs:376`), and `disassemble` shows unlabeled branch targets.
- **Domains:** 6, 2, 1, 4 (third-party binaries in regulated environments).
- **Who has it:** IDA, Ghidra, Binary Ninja, radare2 (static); pwndbg/gef through decomp2dbg; Frida `DebugSymbol` (exports only). Debuggers themselves mostly show `??`. X=1.
- **Unblocks bugs:** closed-source or vendor libraries, malware/RE tasks, production binaries without symbols.
- **Agent angle:** `import_symbols {format: "perfmap"|"ghidra_json", path}`. The agent can also name functions itself as it learns ("this is the TLS record parser"). Record such names as agent-authored `IntentNote`s, so the review distinguishes recovered names from DWARF truth.
- **Sandbox constraints:** imported files live in `/workspace`.
- **Scores:** U=2? D=2 X=1 C=2 -> **P=3.5**
- **Sources:** [GoReSym](https://github.com/mandiant/GoReSym); [Go symbol recovery (Google Cloud)](https://cloud.google.com/blog/topics/threat-intelligence/golang-internals-symbol-recovery/); [gdb MiniDebugInfo](https://sourceware.org/gdb/current/onlinedocs/gdb.html/MiniDebugInfo.html) *(not re-fetched)*.

### C-BIN-23 Decompiler and disassembler bridge (Ghidra, IDA, Binary Ninja, angr)

- **What:** At a stop inside stripped code, the agent sees the decompiled function with the current line highlighted, uses names and types from the RE database in `frame_locals` and `type_layout`, and pushes runtime facts back into the database (hit counts, observed values, the resolved target of an indirect call).
- **Mechanism:** Prior art: ret-sync syncs gdb/lldb/WinDbg/x64dbg with IDA/Ghidra/Binja over a socket ([ret-sync](https://github.com/bootleg/ret-sync)). decomp2dbg (IDA 9+, Binja, Ghidra 12+, angr-management) serves names, stack vars, structs and decompilation to gdb/GEF/pwndbg over XML-RPC, and can generate DWARF on the fly; shared libraries need manual base addresses ([decomp2dbg](https://github.com/mahaloz/decomp2dbg)). pwndbg `ctx-ghidra` decompiles through radare2 + r2ghidra ([pwndbg FEATURES](https://github.com/pwndbg/pwndbg/blob/dev/FEATURES.md)). Static RE MCP servers include GhidraMCP ([LaurieWired/GhidraMCP](https://github.com/LaurieWired/GhidraMCP)) and ida-pro-mcp, which now points users to idalib-mcp / the official Hex-Rays MCP ([mrexodia/ida-pro-mcp](https://github.com/mrexodia/ida-pro-mcp)). None of these join static analysis to a live process with an evidence trail. For Petard: run Ghidra headless (pyghidra) as a host-side service on a copy of the binary, keyed by build-id, and exchange `{addr -> name, type, decompiled line}` with the bias applied.
- **Petard today:** **Missing.** Only `disassemble` exists (`debug.rs:1705`).
- **Domains:** 6, 2, 4.
- **Who has it:** ret-sync, decomp2dbg, pwndbg `ctx-ghidra`, IDA's own debugger, Binary Ninja debugger; for agents, only static MCPs. X=2.
- **Unblocks bugs:** binary-only targets (domain 6), patch verification for vendor code.
- **Agent angle:** `decompile {addr}` returns pseudo-C with the pc's line marked, plus `rename/retype` written back as agent-authored IR notes. Runtime facts flow to the RE database only through the human-gated review, so the RE database is not silently changed.
- **Sandbox constraints:** Ghidra needs a JVM and several GB of RAM. Run it in a separate container or on the host, never in the target sandbox. The binary copy is read-only.
- **Scores:** U=1? D=2 X=2 C=3 -> **P=2.0**
- **Sources:** [ret-sync](https://github.com/bootleg/ret-sync); [decomp2dbg](https://github.com/mahaloz/decomp2dbg); [pwndbg FEATURES.md](https://github.com/pwndbg/pwndbg/blob/dev/FEATURES.md); [GhidraMCP](https://github.com/LaurieWired/GhidraMCP); [ida-pro-mcp](https://github.com/mrexodia/ida-pro-mcp).

### C-BIN-24 Live code patching with an assembler and patch provenance

- **What:** The agent writes `patch_code {addr: "parse_header+0x42", asm: "cmp rcx, 0x1000; ja fail"}`. Petard assembles it, checks that it fits (pads with NOPs, or builds a trampoline into a code cave), keeps breakpoints consistent, and records a `Patch` with before/after disassembly linked to the source line. Undo reverts it. The result proves "this bounds check fixes it" in memory before the source edit.
- **Mechanism:** `iced-x86` has `encoder`, `block_encoder` and `code_asm` features (code_asm is not default) ([iced-x86 features](https://docs.rs/crate/iced-x86/1.21.0/features)); Petard builds without them (`Cargo.toml:24`). A trampoline needs a nearby executable page: inject `mmap` (C-EXE-14) or reuse alignment padding. Writes go via `process_vm_writev` / `PTRACE_POKEDATA` (works on read-only text via ptrace). Threads currently inside the patched range must be checked (rewind or refuse).
- **Petard today:** **Partial.** `write_memory` hex keeps breakpoints armed over the write (`debug.rs:1112-1140`). `disassemble` explains how to patch by hand (`debug.rs:1842`). IR records `Patch` nodes for memory writes (`ir.rs:625`). There is no assembler and no thread-in-range check.
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** pwndbg `patch` *(unverified current command name)*, gef `patch`, x64dbg, IDA/Binja patching (static), Frida `Memory.patchCode` + `Interceptor.replace` ([Frida API](https://frida.re/docs/javascript-api/)). X=2 for patch-as-evidence linked to a projected source diff.
- **Unblocks bugs:** verifying a security fix in a binary without a rebuild (domain 2), long-rebuild projects, where a live patch saves a rebuild.
- **Agent angle:** `patch_code` returns `{before_asm, after_asm, source_line, patch_node_id}`. `project` can cite the node as "proved in memory", and the reviewer sees the machine-level change next to the source diff.
- **Sandbox constraints:** none beyond today's write path.
- **Scores:** U=2? D=3 X=2 C=2 -> **P=4.5**
- **Sources:** [iced-x86 1.21.0 features](https://docs.rs/crate/iced-x86/1.21.0/features); [Frida JavaScript API](https://frida.re/docs/javascript-api/).

### C-BIN-25 Multi-architecture disassembly and unwinding (aarch64)

- **What:** `disassemble`, `backtrace`, `frame_locals` and register names work for aarch64 targets (Graviton and Ampere servers, Apple Silicon Linux VMs, embedded Linux).
- **Mechanism:** An aarch64 decoder (capstone via bindings, or a pure-Rust decoder such as `yaxpeax-arm` *(unverified maturity)*), aarch64 DWARF register numbering (x0-x30, sp=31), PAC stripping of return addresses, `NT_PRSTATUS` regset layout, and `NT_ARM_HW_BREAK`/`NT_ARM_HW_WATCH` for hardware breakpoints (01/02).
- **Petard today:** **Missing.** `iced-x86` only (`disasm.rs:7`). x86-64 register map (`symbols.rs:1483`). CFA rules hard-code `X86_64::RSP/RBP` (`symbols.rs:561-563`). The seccomp profile already lists aarch64 (`seccomp/ptrace.json` `archMap`).
- **Domains:** 1, 2, 3, 5, 6.
- **Who has it:** gdb, lldb, capstone-based tools (pwndbg, gef), Ghidra/IDA/Binja. Table stakes for debuggers.
- **Unblocks bugs:** only aarch64-only bugs (memory-ordering races that do not reproduce on x86 TSO, a domain 5 case). None in the corpus yet.
- **Agent angle:** same tools; an `arch` field in results.
- **Sandbox constraints:** Docker Desktop on Apple Silicon runs arm64 Linux natively. ptrace semantics differ (no `PTRACE_GETREGS`).
- **Scores:** U=0? D=3 X=0 C=3 -> **P=1.0**
- **Sources:** [Capstone engine](https://www.capstone-engine.org/) *(not re-fetched)*; [DWARF for the Arm 64-bit Architecture](https://github.com/ARM-software/abi-aa/blob/main/aadwarf64/aadwarf64.rst) *(not re-fetched)*.

### C-BIN-26 Binary identity and debug-info provenance in evidence

- **What:** Every stop, breakpoint, memory read and `project` revision is tied to the exact binaries involved. Each carries a build-id or sha256, path, mtime, DWARF producer (`DW_AT_producer`: compiler version and flags such as `-O2 -g`), and where its debug info came from (inline, build-id dir, debuginfod URL + hash). Human Review can show "evidence collected on build `3f2a...`, which matches / does not match the build produced from the projected diff's parent".
- **Mechanism:** `NT_GNU_BUILD_ID` note, sha256 of the file, `DW_AT_producer` from the CU DIEs. Store as properties on `Module` nodes and as an edge from each evidence node to the module it came from. Mismatch rule: a `record_test` or trace whose module build-id differs from the current build is marked stale, as tree-hash staleness works today.
- **Petard today:** **Missing.** `Module` nodes carry only `path` (`ir.rs:506-512`), and only for the main binary. Evidence staleness uses revision + tree hash (`docs/tools.md:57`), not binary identity.
- **Domains:** 4, 6, 2.
- **Who has it:** nobody links debugger evidence to binary identity for review. Build systems record build-ids, debuginfod indexes them. X=3.
- **Unblocks bugs:** no single corpus bug; this is an audit requirement (regulated reviews: "was this evidence gathered on the shipped binary?") and stops a quiet failure where the agent debugs a stale build after `exec_build`.
- **Agent angle:** automatic; `lookup_symbol` / `runtime_info` return `build_id`. The agent can cite "verified on build X" in `project.resolution`.
- **Sandbox constraints:** none; hashing large files costs time, so compute once per cache stamp (`symbols.rs:277-309`).
- **Scores:** U=0? D=2 X=3 C=1 -> **P=5.0**
- **Sources:** [gdb Separate Debug Files (build-id)](https://sourceware.org/gdb/current/onlinedocs/gdb.html/Separate-Debug-Files.html); [DWARF 5 `DW_AT_producer`](https://dwarfstd.org/dwarf5std.html) *(not re-fetched)*.

### C-BIN-27 Semantic IR symbol population: functions, types, variables, source links

- **What:** The Semantic IR graph shows *which function* a breakpoint, watchpoint hit, memory patch or crash belongs to, and which source file:line, type and variable it touched. Evidence chips in Human Review read "write to `evmap_io.nentries` in `evmap_io_add_` (evmap.c:301)", not "write@0x55d0...".
- **Mechanism:** Lazily create `Function` nodes (from symbols + DWARF subprograms, keyed by module + name, stable across ASLR), `Type` nodes (from `type_layout`), `Variable` nodes (from `frame_locals` / typed `evaluate`), and `BasicBlock` nodes (from `disassemble` flow info) only when touched. Edges: `Breakpoint -MapsTo-> Function`, `Patch -Patches-> Variable/Function`, `Function -Contains-> BasicBlock`, `Calls` from observed backtraces (dynamic call graph), `DataFlowsTo` from watchpoint writer -> reader pairs. Store `file`, `line` and `decl_line` so the diff projector can link a review hunk to runtime nodes on the same lines.
- **Petard today:** **Missing.** Node kinds exist (`ir.rs:108-127`) but are never created. Breakpoint nodes lack symbol/line (`ir.rs:544-551`). Review already treats `Variable` as memory-flow evidence (`review.rs:2629`), so the UI is ready for these nodes.
- **Domains:** 1, 2, 3, 4, 5, 6.
- **Who has it:** nobody in debugger-agent tools. RE tools have static graphs, and Pernosco has dataflow queries over recordings *(unverified detail)*. X=3.
- **Unblocks bugs:** improves review quality for every bug rather than unblocking one.
- **Agent angle:** `evidence_node_ids` in `project` can point at `function:evmap_io_add_` instead of opaque addresses. `snapshot_ir_delta` becomes a readable investigation log.
- **Sandbox constraints:** none; cap node counts (lazy creation) to keep `snapshot_ir` small.
- **Scores:** U=1? D=3 X=3 C=2 -> **P=4.0**
- **Sources:** internal (`crates/control/src/ir.rs`, `review.rs`); compare [Pernosco](https://pernos.co/) *(not re-fetched)*.

## Competitor notes for this area (feed into competitors.md)

- **gdb** has nearly everything in this file except C-BIN-17, C-BIN-26 and C-BIN-27, but through Python printers and CLI text. The gdb-based MCP servers (pwno-mcp, gdb-mcp, mcp_server_gdb) inherit that coverage, so for C-BIN-01..15 Petard is behind every gdb-wrapping agent tool.
- **lldb** ships a built-in MCP server (`protocol-server start MCP listen://...`, bridged by `lldb-mcp`) ([lldb MCP](https://lldb.llvm.org/use/mcp.html)), with the GDB JIT loader and Rust enum formatters (lldb ≥ 18.1).
- **Delve** is the only serious Go debugger ([go.dev/doc/gdb](https://go.dev/doc/gdb)).
- **pwndbg/gef** add RE views (telescope, `ctx-ghidra`, decomp2dbg). Their symbol support is gdb's.
- **Frida** wins on live hooking and module observers in-process, with no DWARF types.
- **Static RE MCPs** (GhidraMCP, ida-pro-mcp / idalib-mcp, Binary Ninja MCP) have no live process. That gap is Petard's opening for C-BIN-22/23/24, but only after the gdb-parity items above.
