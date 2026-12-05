# Competitors and comparable tools

Feature matrix by capability. Researched 2026-12-05 from vendor docs, READMEs, release notes and source listings. Anything not confirmed in an official source is marked **(unverified)**. Star counts and versions are as of 2026-12-05 and drift.

Capability IDs: the area files (01-04) had no finished entries when this was written, so rows use the seed IDs from [01-execution-os.md](01-execution-os.md) where they exist (C-EXE-01..14) and a descriptive name otherwise. The lead reconciles row names to C-MEM / C-CON / C-BIN IDs.

## Tools

| Tool | Kind | Open source | Agent / MCP access | Notes |
|---|---|---|---|---|
| gdb | debugger | yes (GPLv3) | none native; MI, DAP (`gdb -i dap`), Python; MCP via wrappers below | baseline; `checkpoint`, `record`, `catch syscall` |
| gdb-mcp (birdeclipse) | GDB/LLDB over DAP over MCP | yes (MIT) | MCP, 20 `dbg_*` tools | stop-epoch guards; 0 stars |
| mcp_server_gdb (pansila) | GDB/MI over MCP | yes (MIT) | MCP, 16 tools | read-only, no raw escape |
| openmcpgdb | GDB over MCP | yes (license unverified) | MCP, ~30 `gdb_*` tools | per-client GDB process |
| pwno-mcp | GDB + pwndbg over MCP in Docker | CC BY-NC-ND 4.0 | MCP (~36 tools, unverified) | exploit-oriented; unconfined seccomp |
| pwndbg / GEF | GDB plugins | yes (MIT) | none (pwno-mcp wraps pwndbg) | glibc heap commands |
| lldb | debugger | yes (Apache-2.0 + LLVM exc.) | built-in MCP since LLVM 21 (4 generic tools) | baseline |
| Delve | Go debugger | yes (MIT) | DAP; `go-delve/mcp-dap-server` (13 tools) | rr backend |
| WinDbg + TTD | debugger + record/replay | no (free) | built-in WinDbg MCP (1.2610, Oct 2026); `mcp-windbg` (MIT) | Windows; Secure Mode |
| rr | record/replay | yes (MIT, unverified) | third-party MCP: karellen-rr-mcp, jnjaeschke/rr-mcp | ptrace + seccomp-bpf, chaos mode |
| Pernosco | omniscient debugger on rr traces | no (SaaS) | unofficial pernosco-mcp via browser extension | dataflow queries |
| Undo (UDB, LiveRecorder, LR4J) | record/replay | no | official `undo mcp` (Undo AI, 10.0+) | agent gets read-only time travel |
| Valgrind | DBI: memcheck, helgrind, DRD | yes (GPLv2) | none; vgdb gdbserver | heap and race reference |
| bpftrace | eBPF tracing | yes (Apache-2.0) | third-party MCP (MCPtrace) | non-stopping probes |
| Frida | dynamic instrumentation | yes (wxWindows, unverified) | third-party frida-mcp servers | hooks, memory patching |
| ChatDBG | LLM inside gdb/lldb/pdb | yes (Apache-2.0) | in-debugger LLM, not MCP | blocks LLM inferior calls by default |
| perf Intel PT / magic-trace | control-flow tracing | yes | none known | |
| JetBrains CLion / IntelliJ agentic debugging | IDE | no | MCP `xdebug_*` / `jvm_debug_*` tools, router mode 2026.2 | registers, memory read, Cortex-M faults |
| mcp-debugger (debugmcp) | DAP over MCP | yes (MIT) | MCP, 29 tools | optional Docker packaging |
| oh-mcp-dap | DAP over MCP | yes (MIT) | MCP, one `debug` tool | memory write, data breakpoints; experimental |
| Microsoft DebugMCP | DAP over MCP (VS Code) | yes (MIT) | MCP, 18 tools | README suggests auto-approve |
| Microsoft debug-gym | research env for debugging agents | yes (MIT) | Python tool API (pdb) | Docker/K8s, Python only |
| Visual Studio Debugger Agent / Copilot | IDE agent | no | built in | fix applied after approval |
| Cursor Debug Mode | IDE agent | no | built in, log-instrumentation | no debugger control |
| Claude Code / Codex | coding agents | Codex CLI yes | MCP clients only | permission prompts, OS sandbox |
| Lightrun | runtime context, AI SRE | no | MCP (snapshots, metrics, runtime history) | production, managed runtimes |
| Dynatrace Live Debugger (ex-Rookout) | production snapshots | no | no debugger MCP found | |
| Sentry Seer | error RCA + autofix | partly (FSL, unverified) | Sentry MCP | PR-based fixes |
| ida-pro-mcp | IDA over MCP | yes (MIT) | MCP, ~45 static + `dbg_*` (opt-in) | live memory write |
| Binary Ninja Sidekick + BN MCP | RE + AI | no | Sidekick in-app; BN built-in MCP | debugger specialist mode |
| Rikugan | agent inside IDA / BN | license unverified | in-app, not MCP | per-chat approvals |
| ReVa, GhidrAssistMCP, GhidraMCP | Ghidra + AI | yes | MCP | static, no live process |
| Google Big Sleep | AI vuln finder | no (internal) | none public | debugger tool on ASan builds |
| Google CodeMender | AI root-cause + patch | no (Cloud Preview) | hosted agent + CLI | verify-exploit then patch |
| Trail of Bits Buttercup | AIxCC CRS | yes (AGPL-3.0) | none (pipeline) | PoV-linked patches |
| Team Atlanta Atlantis | AIxCC CRS (1st) | license unverified | none (pipeline) | |
| Sandlock, Codex sandbox, Anthropic sandbox-runtime, nsjail, gVisor, Firecracker/E2B | sandboxes | yes | - | isolation only |

## Profiles

Each profile: what it does; license; agent access; sandboxing; human review; audit/provenance; pricing; maturity; sources.

### Native debuggers and their MCP wrappers

**gdb.** Reference native debugger with CLI, MI, DAP (`gdb -i dap`) and a Python API. Has `checkpoint`/`restart` (fork-based live snapshots, Linux only), `record full` and `record btrace` (Intel PT/BTS) with reverse execution, `catch syscall|fork|exec|signal`, hardware watchpoints, all-stop and non-stop modes, follow-fork, a JIT reader interface, inferior calls, core files and gdbserver.
- License GPLv3. Agent access: no MCP; MI and DAP make it scriptable and the wrappers below sit on top.
- Sandbox, approvals, audit: none (only `set logging`).
- Maturity: decades. Recent release numbering (17.x / 18.x) and dates differ between the sources checked (unverified).
- Sources: https://sourceware.org/gdb/, https://www.sourceware.org/gdb/news/

**gdb-mcp (birdeclipse).** Python MCP server driving GDB 14+ (`gdb -i dap`) or `lldb-dap`. 20 tools: `dbg_start`, `dbg_terminate`, `dbg_continue`, `dbg_step`, `dbg_pause`, `dbg_set_breakpoint`, `dbg_list_breakpoints`, `dbg_remove_breakpoint`, `dbg_set_watchpoint`, `dbg_backtrace`, `dbg_list_threads`, `dbg_select_frame`, `dbg_scopes`, `dbg_variables`, `dbg_evaluate` (can call functions), `dbg_set_variable`, `dbg_read_memory`, `dbg_disassemble`, `dbg_source`, `dbg_raw_command`. "Stop-epoch guards" stop the agent from reading stale frames.
- License MIT. No sandbox, approvals or audit. 0 stars, no releases.
- Source: https://github.com/birdeclipse/gdb-mcp

**mcp_server_gdb (pansila).** Rust MCP server over GDB/MI (stdio or SSE on 127.0.0.1:8080). Tools: session create/get/list/close, start/stop debugging, continue/step/next, breakpoint get/set/delete, stack frames, locals, registers, `read_memory`. No raw-command escape, so no memory or register write, watchpoints or record.
- License MIT. No sandbox, approvals or audit (a TUI to watch the agent is WIP). About 68 stars, no releases.
- Source: https://github.com/pansila/mcp_server_gdb

**openmcpgdb.** Async Rust MCP server (rmcp), streamable HTTP on localhost:9443 or stdio. About 30 `gdb_*` tools including `gdb_execute`, `gdb_gdbserver`, `gdb_target_remote`, breakpoint enable/disable, `gdb_info_regs`, `gdb_set_var`, `gdb_custom` (raw). One GDB process per client (process isolation, not a sandbox).
- License not stated (unverified). v0.1.6. No approvals or audit.
- Source: https://docs.rs/crate/openmcpgdb/latest/source/README.md

**pwno-mcp (pwno-io).** "Stateful system for autonomous pwn": GDB + pwndbg in Docker with exploit I/O (pwncli), Python, git and RetDec helpers, over HTTP (127.0.0.1:5500/mcp) or stdio. The quickstart adds `SYS_PTRACE` and `SYS_ADMIN` and sets seccomp and AppArmor to unconfined. Heap helpers are listed as a future enhancement.
- License CC BY-NC-ND 4.0 (non-commercial; commercial use by contacting the vendor). Tool list not in README; about 36 tools per a third-party listing (unverified). About 281 stars, no tagged releases.
- No approvals or audit.
- Sources: https://github.com/pwno-io/pwno-mcp, https://docs.pwno.io

**pwndbg / GEF.** GDB plugins for exploit development. pwndbg: context view, glibc ptmalloc heap commands (`heap`, `bins`, `vis_heap_chunks`, `malloc_chunk`, `try_free`), telescope, search, ROP, decompiler integration (Ghidra/r2, unverified); experimental LLDB 19+ support. GEF: single-file plugin, context, heap commands (`heap chunks|bins|arenas`, unverified), checksec, pattern, qemu/remote mode.
- License MIT (both). No agent access except pwno-mcp wrapping pwndbg. pwndbg about 11.3k stars, release 2026.10.28; GEF about 8.5k stars.
- Sources: https://github.com/pwndbg/pwndbg, https://github.com/hugsy/gef

**lldb + built-in MCP.** LLVM debugger with Python SB API, `lldb-dap`, Intel PT `process trace`, core files, gdb-remote. Native MCP since LLVM 21: `protocol-server start MCP [listen://host:port | accept:///path]` plus the `lldb-mcp` stdio bridge. Tools: `session_create`, `command` (any LLDB command), `sessions_list`, `session_close`; resources `lldb://instance/<pid>/debugger/<id>`. Any local `lldb-mcp` can run commands in any session it discovers; `session_close` refuses interactive sessions; debuggee stdout is not returned over MCP.
- License Apache-2.0 with LLVM exception. LLVM 23.1.x (Aug-Sep 2026). No sandbox, approvals or audit.
- Sources: https://lldb.llvm.org/use/mcp.html, https://releases.llvm.org/23.1.0/docs/ReleaseNotes.html

**Delve.** Go debugger: CLI, JSON-RPC, native DAP (`dlv dap`), `core`, `attach`, rr backend (`dlv replay`, `rewind`), hardware watchpoints, experimental `call`. MCP: official-org `go-delve/mcp-dap-server` (13 tools: `debug`, `stop`, `restart`, `breakpoint`, `clear-breakpoints`, `continue`, `step`, `pause`, `context`, `evaluate`, `set-variable`, `info`, `disassemble`; stdio; README advises a least-privileged account; opt-in log `MCP_DAP_LOG=1`), plus community `dwisiswant0/delve-mcp`.
- License MIT. Delve about 25k stars, v1.27.2 (2026-09-08); mcp-dap-server about 110 stars.
- Sources: https://github.com/go-delve/delve, https://github.com/go-delve/mcp-dap-server

**WinDbg + Time Travel Debugging.** Windows user-mode and kernel debugger with the `dx` data model and JavaScript scripting. TTD records user-mode processes (not kernel, not PPL) at roughly 10-20x overhead, with reverse stepping, Timelines and LINQ queries over the trace; replay is read-only. Built-in **WinDbg MCP** shipped in WinDbg 1.2610.1001.0 (announced 2026-10-06): a human enables it in the UI and picks the client; one client per session; **Secure Mode** is on by default when MCP starts before a target connects (blocks loading untrusted code, launching processes, unsafe file ops; stays on until restart); cross-prompt-injection screening of command output; AI-initiated actions are shown in the UI and recorded in logs. Tool names are not published. Community **mcp-windbg** (svnscha, MIT, about 1.7k stars): cdb/kd sessions over dumps, remote and kernel targets, `run_cdb_command`, `read_debugger_log`.
- License proprietary, free. Closest governance precedent among debuggers (Secure Mode + logged AI actions).
- Sources: https://devblogs.microsoft.com/performance-diagnostics/introducing-windbg-mcp-debug-with-natural-language-grounded-in-evidence, https://learn.microsoft.com/en-us/windows-hardware/drivers/debuggercmds/time-travel-debugging-overview, https://svnscha.github.io/mcp-windbg/reference/tools/

### Record/replay and instrumentation

**rr.** Records a Linux process tree once and replays it deterministically under gdb (LLDB forward-only since 5.8). Reverse continue/step, hardware watchpoints in replay, checkpoints, diversion sessions (inferior calls and temporary state changes, discarded afterwards), chaos mode to shake out intermittent bugs. x86-64 (Intel; AMD Zen with caveats) and AArch64 (LSE atomics required). Needs perf counters; works with `perf_event_paranoid=2` on kernel 6.10+ since 5.9. Cannot attach to a running process.
- License MIT (unverified this pass). v5.10.0.
- Agent access: third-party only. **karellen-rr-mcp** (Apache-2.0, v0.3.1, Oct 2026): `rr_record`, `rr_replay_start`, `rr_when`, breakpoint/watchpoint, reverse-capable `rr_continue/step/next/finish`, `rr_run_to_event`, `rr_read_memory`, `rr_registers`, `rr_checkpoint_save/restore`. **jnjaeschke/rr-mcp** (MIT, 48 tools) adds multi-process, `catch`, `handle_signal`, `find_in_memory`, `gdb_raw`. Both are read-only on memory.
- No sandbox, review or audit; the recording itself is an immutable provenance artifact.
- Sources: https://github.com/rr-debugger/rr/releases, https://pypi.org/project/karellen-rr-mcp, https://glama.ai/mcp/servers/jnjaeschke/rr-mcp

**Pernosco.** Hosted or on-prem omniscient debugger over rr recordings: dataflow ("where did this value come from"), whole-history queries, shared notebook, collaboration links. C, C++, Ada, Rust, V8/node on x86-64 Linux.
- Proprietary SaaS. 5 free submissions per GitHub user; free for approved open-source CI failures; teams by quote.
- No official AI features. Community pernosco-mcp (MIT) bridges via a Firefox extension and an internal page API, so it is fragile (tool names unverified).
- Review/audit: notebook and share links only.
- Source: https://pernos.co

**Undo (UDB, LiveRecorder, LR4J).** Commercial time-travel debugging. UDB is a gdb-compatible reverse debugger for C, C++, Rust, Go on Linux x86-64/ARM64. LiveRecorder records in CI or production for later replay. Thread fuzzing perturbs scheduling (Teams/Enterprise). LR4J covers Java/Kotlin. **Undo AI** (10.0+, `undo mcp`; `undo init` in 10.2) runs UDB as a stdio MCP server for Claude Code, Codex, Cursor, Gemini CLI, Copilot, Kiro, Roo; UDB also has an inline `explain` that runs Claude Code. Capability groups: triage, retrospective logging of calls/args/returns without rebuild, reverse step/finish, jump to time, last-change value tracing, expression evaluation, memory map and pointer lifetime (alloc/free times), bookmarks, a self-review subagent that challenges conclusions, GoogleTest integration. **Breakpoints and forward execution are deliberately not exposed to the agent**; tool names are not stable.
- Sandbox: none; Undo docs tell Codex users to use `danger-full-access` because the Codex sandbox blocks ptrace. HTTP mode is unauthenticated.
- No documented MCP audit log; bookmarks persist with the recording.
- Pricing: UDB floating license about $7,900/year (C/C++/Rust); Teams/OEM by quote; AI must be enabled in the license.
- Sources: https://docs.undo.io/UndoAIWithYourAgent.html, https://docs.undo.io/HowUndoAIWorks.html, https://docs.undo.io/java/MCPServer.html, https://undo.io/pricing-licensing/

**Valgrind.** DBI framework on a synthetic CPU (roughly 10-50x slowdown). memcheck (undefined values, invalid access, leaks, allocator mismatch), helgrind/DRD (races, lock-order inversions, pthread misuse), massif/DHAT (heap profiling), cachegrind/callgrind. vgdb is a gdbserver for the guest: breakpoints, simulated watchpoints, memory/register read and write, monitor commands (`leak_check`, `who_points_at`, `xb`).
- GPLv2. 3.28.0 (Oct 2026). Linux (many arches), Android, FreeBSD, Solaris; old macOS only.
- No agent access except a gdb MCP talking to vgdb. No sandbox, review or audit.
- Source: https://valgrind.org

**bpftrace.** High-level eBPF language: kprobes, uprobes (source-line since 0.26), tracepoints, USDT, perf sampling, hardware watchpoint probes. Probes never stop the target. `signal()` sends signals; `override()` rewrites return values of kernel functions marked for error injection, in unsafe mode only (unverified).
- Apache-2.0. v0.27.1.
- Agent access: eunomia-bpf **MCPtrace** (`list_probes`, `bpf_info`, `exec_program`, `get_result`), needs sudo, no script validation, 60 s / 10k-line caps; others (ebpf-mcp-tracer with probe allowlist, sameehj/ebpf-mcp with bearer token).
- No sandbox, review or audit.
- Sources: https://github.com/bpftrace/bpftrace/releases, https://glama.ai/mcp/servers/eunomia-bpf/MCPtrace

**Frida.** Injects a JS runtime into the target: Interceptor (inline hooks, rewrite args/returns/CPU context), Stalker (code tracing), memory read/write/scan/patch, `NativeFunction` (call target functions), `MemoryAccessMonitor` (page-level watches), spawn/attach, child gating, frida-server for remote and mobile. Linux, Windows, macOS, iOS, Android.
- wxWindows licence (unverified this pass). v17.31.0 (2026-12-05).
- Agent access: third-party MCP servers (dnakov/frida-mcp about 436 stars, yfe404/frida-mcp, others); exact tool names unverified. Arbitrary JS injection, no isolation, review or audit.
- Sources: https://frida.re, https://github.com/frida/frida/releases

**ChatDBG (plasma-umass).** LLM assistant embedded in gdb, lldb and pdb with a `why` command and chat; the LLM drives the debugger mainly through a `debug(command)` function (other function names paper-described, unverified). For C/C++ it rejects LLM-issued inferior function calls unless an unsafe flag is set: the only built-in agent restriction in this group, and it is a command filter, not a human gate.
- Apache-2.0. About 1.1k stars; crates.io `chatdbg` 1.0.1. Not MCP.
- Sources: https://github.com/plasma-umass/ChatDBG, https://arxiv.org/abs/2403.16354

**perf Intel PT / magic-trace.** `perf record -e intel_pt//` captures full control flow; perf also covers PMU counters, sampling, LBR. magic-trace (Jane Street, MIT, about 6.5k stars) keeps a PT ring buffer and snapshots on a trigger symbol at 2-10% overhead; needs Skylake+, mostly bare metal. No agent access known (perf MCP servers unverified).
- Source: https://github.com/janestreet/magic-trace

### Agent IDEs, DAP-over-MCP, production debugging

**JetBrains CLion / IntelliJ agentic debugging.** The IDE MCP server exposes the IDE debugger to agents (Junie, Claude Code, Codex). CLion tools: `xdebug_start_debugger_session`, `xdebug_set_breakpoint`, `xdebug_run_to_line`, `xdebug_control_session`, `xdebug_get_frame_values`, `xdebug_evaluate_expression`, `xdebug_set_variable`, `xdebug_get_threads`, `xdebug_get_stack`, `xdebug_get_registers`, `xdebug_read_memory`, `xdebug_disassemble`, `xdebug_get_fault_status` (ARM Cortex-M fault decode via SVD, ST-LINK/J-Link/TRACE32). IntelliJ adds `jvm_debug_*` (method/exception breakpoints, logpoints, thread dumps). Router mode (default from 2026.2) exposes one `execute_tool` plus a debugger skill. The agent removes only the breakpoints it set.
- Proprietary, bundled. Target runs on the host. Tools can be toggled; terminal commands need confirmation unless "brave mode"; **no confirmation for debugger actions**; no audit documented.
- Maturity: debugger tools since CLion 2026.1.3.
- Sources: https://www.jetbrains.com/help/clion/agentic-debugging.html, https://www.jetbrains.com/help/idea/2026.3/agentic-debugging.html, https://www.jetbrains.com/help/idea/2026.3/mcp-server.html

**mcp-debugger (debugmcp).** TypeScript MCP server over DAP adapters (Python, Ruby, JS/TS, Rust, Go, Java, .NET, C/C++, COBOL, Dart). 29 tools including `create_debug_session`, `set_breakpoint`, `attach_to_process`, `evaluate_expression`, `wait_for_stop`, `hot_reload`. Optional Docker image runs server and target together (packaging, not a security boundary).
- MIT. About 197 stars, v0.27.0 (2026-11-27). No review or audit.
- Source: https://github.com/debugmcp/mcp-debugger

**oh-mcp-dap.** Bun MCP wrapper around the oh-my-pi DAP engine; one `debug` tool whose actions include `set_instruction_breakpoint`, `set_data_breakpoint`, `read_memory`, `write_memory`, `disassemble`, `custom_request` (raw DAP). Adapters: gdb, lldb-dap, codelldb, debugpy, dlv, js-debug, netcoredbg, others.
- MIT. 0 stars, 1 commit, self-described "exploratory". No sandbox, review or audit.
- Source: https://github.com/phimage/oh-mcp-dap

**Microsoft DebugMCP.** VS Code extension running an MCP server on localhost:3001 that drives any VS Code debug adapter; preview standalone CLI. 18 tools (`start_debugging` with `testName`, step/continue/pause, `add_breakpoint` with condition, `add_logpoint`, `get_variables_values`, `evaluate_expression`). README suggests auto-approving its tools.
- MIT. About 593 stars, v2.4.4 beta. No sandbox, review or audit.
- Source: https://github.com/microsoft/DebugMCP

**Microsoft debug-gym.** Research environment and benchmark harness where LLM agents debug Python programs with `pdb`, `bash`, `view`, `eval`, `grep`, `edit`, `submit`, plus external MCP tools. Runs targets in DockerTerminal or KubernetesTerminal. SWE-bench, SWE-smith, R2E-Gym, Aider, mini_nightmare.
- MIT. About 310 stars, 1.x on PyPI. No human review (autonomous eval); trajectory logs (unverified).
- Sources: https://github.com/microsoft/debug-gym, https://www.microsoft.com/en-us/research/blog/debug-gym-an-environment-for-ai-coding-tools-to-learn-how-to-debug-code-like-programmers

**Visual Studio Debugger Agent / GitHub Copilot.** VS 18.5 (GA April 2026) Debugger Agent sets breakpoints, inspects variables and call stack as they hit, proposes a fix, applies it only with user approval and reruns to validate. In VS Code, the official runtime-failure guide has the agent suggest breakpoints that the human sets. Copilot coding agent runs on ephemeral Actions runners; PRs need human merge (unverified).
- Proprietary, Copilot plans.
- Sources: https://devblogs.microsoft.com/visualstudio/stop-hunting-bugs-meet-the-new-visual-studio-debugger-agent/, https://code.visualstudio.com/docs/agents/guides/debug-runtime-failure

**Cursor Debug Mode.** Shipped in Cursor 2.2 (Dec 2025). A log-instrumentation loop, not debugger control: the agent writes hypotheses and inserts log statements that report to a local debug server, the human reproduces, the agent reads logs and proposes a fix.
- Proprietary subscription. Source: https://cursor.com/docs/agent/debug-mode

**Claude Code / OpenAI Codex.** No native debugger tools; both are MCP clients for the servers above (gdb-mcp says it was validated with Codex CLI; LLDB's MCP docs show Claude Code). Both sandbox shell commands (bubblewrap/Seatbelt; Codex bubblewrap + seccomp + Landlock) and have permission or approval modes the user can relax; local session transcripts. The Codex sandbox likely denies `ptrace` (Undo docs say so; upstream source unverified).
- Sources: https://lldb.llvm.org/use/mcp.html, https://pypi.org/project/gdb-mcp/, https://raw.githubusercontent.com/openai/codex/main/codex-rs/linux-sandbox/README.md

**Lightrun.** Production live debugging through in-process agents: non-breaking snapshots, dynamic logs and metrics without redeploying. MCP tools (part of Lightrun Server): agent-pool discovery, `query_runtime_history_*`, `snapshot_create/status/get_values/get_call_stack/cancel`, JVM-only `execution_duration_*`, `execution_count_*`, `custom_metric_*`, `get_actions`. Snapshots capture up to 10 expressions and 3 frames. **AI SRE** (Feb 2026): "read-only by default", write actions need explicit approval "with the supporting evidence in view", isolated AI sandboxes, RBAC, SSO, audit logging, PII redaction, SOC 2 Type II, ISO 27001. API keys can be allowlisted to agent pools; actions expire.
- Proprietary, custom pricing (per-seat figures unverified). Server 1.97+ for runtime history.
- Sources: https://docs.lightrun.com/mcp/lightrun-tools/, https://docs.lightrun.com/mcp/mcp-overview/, https://lightrun.com/ai-sre/

**Dynatrace Live Debugger (ex-Rookout).** Non-breaking production breakpoints through OneAgent (Java, Node.js); snapshots of locals, stack, trace; default 7 days / 100 hits per breakpoint. The Dynatrace MCP server covers telemetry (problems, logs, traces, DQL); no Live Debugger breakpoint tools were found (unverified). Community `dtctl` scripts breakpoints.
- Proprietary, DPS consumption pricing. Platform RBAC and audit (unverified for Live Debugger).
- Sources: https://docs.dynatrace.com/docs/analyze-explore-automate/live-debugger, https://dynatrace-oss.github.io/dtctl/docs/live-debugger

**Sentry Seer.** Root-cause analysis over ingested errors, traces and logs, then plan and code generation (or hand-off to Claude Code, Cursor, Copilot agents), open a PR and iterate on failing CI. Autofix only on issues with 10+ events in 14 days and enough fixability; projects cap automation at Root Cause, Plan or PR Drafted. Sentry MCP (hosted `mcp.sentry.dev/mcp` or `sentry mcp`): `search_errors`, `search_traces`, `search_logs`, `search_issues`, optional `seer` skill.
- Product license FSL (unverified). Seer pricing moves to usage credits on 2026-12-08. sentry-mcp about 988 stars. Merge goes through normal PR review.
- Sources: https://docs.sentry.io/product/ai-in-sentry/seer/autofix/, https://github.com/getsentry/sentry-mcp

### Reverse engineering + AI

**ida-pro-mcp (mrexodia).** MCP server for IDA Pro with about 45 static tools (`decompile`, `disasm`, `xrefs_to`, `patch_asm`, `set_type`, `rename`, `py_eval`, `idb_open`) and an opt-in debugger set (`?ext=dbg`): `dbg_start`, `dbg_continue`, `dbg_run_to`, `dbg_step_into/over`, breakpoint add/delete/toggle, `dbg_regs*` (incl. `_remote`), `dbg_stacktrace`, `dbg_read`, `dbg_write`. The README now points to Hex-Rays' official IDA MCP server (IDA 9.4+; debugger tools unverified).
- MIT, about 13.7k stars. IDA Pro is commercial. `py_eval` runs unsandboxed; no approvals or audit.
- Source: https://github.com/mrexodia/ida-pro-mcp

**Binary Ninja Sidekick + Binary Ninja MCP.** Sidekick 26.0 (May 2026) added a debugger mode and a "debugger specialist" for breakpoint-driven runtime observation with resumable threads (memory/register write unverified). Permissions are hierarchical tag-based controls scoped per chat, workspace or globally; a transaction log records every database change with per-step undo. Sidekick has a beta stdio MCP server. Binary Ninja's built-in MCP server (GUI HTTP at 127.0.0.1:24642/mcp or headless stdio, Commercial/Ultimate) has no documented debugger tools.
- Proprietary. Sidekick Pro listed at $100/month.
- Sources: https://sidekick.binary.ninja/blog/sidekick-26-0-a-whole-new-experience-in-reversing-with-ai, https://dev-docs.binary.ninja/guide/mcp.html, https://sidekick.binary.ninja/pricing/

**Rikugan.** Agent embedded in IDA Pro 9+ and Binary Ninja ("not an MCP client"), 60+ static tools; README says tools never run the target. Asks before every script; database edits ask unless allowed for the chat; file and shell access ask once per chat; `/undo` reverts database edits; findings persist in `RIKUGAN.md`; README warns about prompt injection from hostile samples.
- License not stated (unverified). Source: https://github.com/buzzer-re/Rikugan

**ReVa, GhidrAssist/GhidrAssistMCP, GhidraMCP.** Ghidra MCP servers, all static. ReVa (Apache-2.0, about 1k stars) adds Claude Code triage skills. GhidrAssistMCP 3.1.0 (MIT, about 820 stars, 103 tools) annotates tools read/write, toggles them per tool, keeps import/export/script off by default, and logs requests/responses in a Log tab. GhidraMCP (LaurieWired, Apache-2.0, about 12.2k stars). Community forks (bethington/ghidra-mcp, themixednuts/GhidraMCP) claim Ghidra Trace RMI debugger access (unverified).
- Sources: https://github.com/cyberkaida/reverse-engineering-assistant, https://github.com/jtang613/GhidrAssistMCP, https://github.com/LaurieWired/GhidraMCP

### AI vulnerability finding

**Google Big Sleep.** Internal Project Zero + DeepMind agent (from Naptime) with Code Browser, sandboxed Python, a Debugger tool (run on inputs, breakpoints, evaluate expressions on an ASan build, catch crash signals) and a Reporter; the controller verifies a reproducible crash before reporting. Found the SQLite `seriesBestIndex` underflow and CVE-2025-6965. Not public; human review before disclosure not documented (unverified).
- Sources: https://projectzero.google/2024/06/project-naptime.html, https://projectzero.google/2024/10/from-naptime-to-big-sleep.html

**Google CodeMender.** Gemini agent that finds root causes and patches them with debugger, code search, static/dynamic analysis, differential testing, fuzzing, SMT solvers and an LLM critique sub-agent; only surfaces patches that fix root cause, are functionally correct and regress nothing. Research version upstreamed 72 fixes, all human-reviewed. Cloud Preview: hosted agent plus local CLI; commands run in a local process-level sandbox limited to the workspace and a command policy; Verify stage builds and attempts exploitation; write/execute actions need confirmation by default (user can disable); 7-day session data; audit logs "planned". Token billing.
- Sources: https://deepmind.google/discover/blog/introducing-codemender-an-ai-agent-for-code-security/, https://docs.cloud.google.com/gemini-enterprise-agent-platform/agents/codemender

**Trail of Bits Buttercup.** AIxCC 2nd place CRS: orchestrator, seed generator, OSS-Fuzz fuzzing, program model, seven-agent patcher. Sanitizer/crash inputs become PoVs; patches iterate until the PoV no longer triggers and tests pass (partly verified). C and Java OSS-Fuzz projects, Docker/K8s, optional LangFuse tracing. No human gate.
- AGPL-3.0, about 1.8k stars. Sources: https://github.com/trailofbits/buttercup, https://blog.trailofbits.com/2025/08/08/buttercup-is-now-open-source/

**Team Atlanta Atlantis.** AIxCC 1st place: Atlantis-C (heavy instrumentation, directed fuzzing) and Atlantis-Multilang; ported to OSS-CRS. License unverified. Source: https://team-atlanta.github.io/blog/post-afc

### Sandboxes

| Sandbox | Mechanism, license | Network policy | Audit | ptrace inside? |
|---|---|---|---|---|
| Sandlock | Landlock + seccomp-bpf + seccomp user notification; Rust; Apache-2.0; v0.8.x; Linux 6.12+ | per-protocol/host allow/deny, HTTP ACL proxy | `policy_fn` "audit" verdict; COW workdir change records, `--dry-run` diff | unclear; supervisor itself uses ptrace. COW fork and `checkpoint` (details unverified) |
| Codex sandbox | bubblewrap (ro root, PID/user ns) + seccomp + no_new_privs (+ Landlock legacy); Seatbelt on macOS; Apache-2.0 | `--unshare-net` + seccomp, or proxy bridge | enterprise compliance events (unverified) | likely blocked (Undo docs; upstream source unverified) |
| Anthropic sandbox-runtime (srt) | bubblewrap + seccomp / Seatbelt; Apache-2.0; about 7.4k stars; beta | deny-all, HTTP/SOCKS proxies with domain allow/deny, drops private and metadata IPs, optional "ask" callback | `SandboxViolationStore` per-command denials | not documented; nested user namespaces blocked (ptrace of own children probably allowed, unverified) |
| nsjail | namespaces + Kafel seccomp + cgroups + rlimits; Apache-2.0 | isolated netns, MACVLAN, pasta | verbose log | policy-controlled, can allow |
| gVisor | user-space kernel (runsc); Apache-2.0 | netstack | `--strace` debug log | emulated ptrace in the Sentry; hardware debug-register fidelity unverified; `runsc checkpoint/restore` |
| Firecracker / E2B | KVM microVM; Apache-2.0 | E2B configurable policy (unverified) | E2B dashboard logs (unverified) | yes (full guest kernel); E2B pause/resume snapshots memory + processes and can fork sandboxes |

Sources: https://github.com/multikernel/sandlock, https://github.com/anthropic-experimental/sandbox-runtime, https://github.com/google/nsjail, https://gvisor.dev, https://docs.e2b.dev/billing

## Matrix

Values: **Y** yes, **P** partial, **N** no, **?** unknown. "raw" = reachable only through a raw-command passthrough tool (inferred from the underlying debugger, untested). Agent-facing columns score what the **agent** can do through the tool, not what the underlying debugger can do by hand, unless noted.

The **Petard** column is a seed from a code read of `crates/control/src/mcp.rs` (39 MCP tools) and `docs/tools.md` on 2026-12-05. The area files' "Petard today" lines override it once written.

Row key (C-ID where a seed ID exists):

| # | Capability | C-ID |
|---|---|---|
| 1 | Agent-drivable debugger control (MCP/API) | - |
| 2 | Software breakpoints | - |
| 3 | Hardware breakpoints / watchpoints | C-MEM (watchpoints on ranges) |
| 4 | Conditional / log (non-stopping) breakpoints | - |
| 5 | Memory read | - |
| 6 | Memory write | - |
| 7 | GPR register write | - |
| 8 | FP / vector registers | C-EXE-08 |
| 9 | Syscall tracing / catchpoints | C-EXE-01, C-EXE-03 |
| 10 | Syscall / fault injection | C-EXE-02 |
| 11 | Signal control + full siginfo | C-EXE-05 |
| 12 | Multi-thread all-stop | - |
| 13 | Multi-process / follow-fork | C-EXE-07 |
| 14 | Attach to running pid | C-EXE-09 (SEIZE attach) |
| 15 | Record / replay | C-CON (rr/Undo backend) |
| 16 | Reverse execution | C-CON (reverse execution) |
| 17 | Live checkpoint / fork snapshot | C-EXE-04 |
| 18 | Heap / allocator introspection | C-MEM (allocator introspection) |
| 19 | Sanitizer integration | C-MEM (shadow memory / sanitizers) |
| 20 | Race / deadlock detection | C-CON (race/deadlock) |
| 21 | Perf counters / sampling / PT / LBR | C-CON (perf, LBR/PT) |
| 22 | Core dump analysis | C-MEM (core dumps) |
| 23 | Stripped / PIE binaries | C-BIN (stripped/PIE) |
| 24 | JIT code | C-BIN (JIT) |
| 25 | Decompiler integration | C-BIN (decompiler) |
| 26 | Inferior function calls | C-EXE-14 |
| 27 | Production / remote live debugging | - |
| 28 | Sandbox isolation of the target | C-EXE-10 (target confinement) |
| 29 | Human approval gates the agent cannot bypass | - |
| 30 | Evidence-linked diffs / change provenance | C-EXE-12 (denied-syscall provenance, related) |
| 31 | Audit log of agent actions | C-EXE-12 (related) |
| 32 | In-memory hypothesis testing as a first-class flow | - |
| 33 | Multi-language / DAP | C-BIN (runtimes) |
| 34 | Platforms | - |

### Matrix A: native debuggers and MCP wrappers

Columns: **Pet** Petard, **gdb**, **bG** birdeclipse gdb-mcp, **pG** pansila mcp_server_gdb, **oG** openmcpgdb, **pw** pwno-mcp, **PG** pwndbg/GEF (human), **LL** lldb + MCP, **DV** Delve + mcp-dap-server, **WD** WinDbg/TTD + WinDbg MCP / mcp-windbg.

| # | Capability | Pet | gdb | bG | pG | oG | pw | PG | LL | DV | WD |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | Agent debugger control | Y | P (MI/DAP, no MCP) | Y | Y | Y | Y | N | Y (4 generic tools) | Y | Y |
| 2 | SW breakpoints | Y | Y | Y | Y | Y | Y | Y | Y | Y | Y |
| 3 | HW bp / watchpoints | Y (DR0-3, 4 slots) | Y | Y | N | P raw | P raw | Y | Y | Y | Y |
| 4 | Conditional / log bps | Y (`condition`, `action: log`) | Y (dprintf) | P (unverified) | N | P raw | P raw | Y | Y | Y | Y |
| 5 | Memory read | Y | Y | Y | Y | P raw | Y | Y | Y | P | Y |
| 6 | Memory write | Y (`write_memory`) | Y | P raw | N | P raw | P raw | Y | Y | N | Y (not in TTD) |
| 7 | GPR write | Y (`set_regs`) | Y | P raw | N | P raw | P raw | Y | Y | N (unverified) | Y |
| 8 | FP / vector regs | N (GPR only, seed) | Y | P raw | P read | P raw | P raw | Y | Y | P read | Y |
| 9 | Syscall catch | N | Y | P raw | N | P raw | P raw | Y | N | N | P (ETW, not catchpoint) |
| 10 | Syscall / fault injection | N | P (manual catch + `$rax`) | P raw | N | P raw | P raw | P | N | N | P (manual) |
| 11 | Signals + siginfo | P (signal stops, delivery on continue; siginfo not exposed) | Y | P raw | N | P raw | P raw | Y | P | P | P (exceptions) |
| 12 | Multi-thread all-stop | Y | Y | Y | Y | Y | Y | Y | Y | Y | Y |
| 13 | Follow-fork | P (multi-target; forked children detached) | Y | P raw | N | P raw | P raw | Y | P (unverified) | N | P (`.childdbg`) |
| 14 | Attach to pid | Y | Y | ? | N | P | Y (unverified) | Y | Y | Y | Y |
| 15 | Record / replay | N | Y | P raw | N | P raw | P raw | Y | P (PT trace) | Y (rr) | Y (TTD) |
| 16 | Reverse execution | N | Y | P raw | N | P raw | P raw | Y | P (unverified) | Y (rr) | Y (TTD) |
| 17 | Live checkpoint | N (snapshots are IR + workspace) | Y (`checkpoint`) | P raw | N | P raw | P raw | Y | N | N | N |
| 18 | Heap introspection | N | N | N | N | P raw | Y (glibc) | Y | P (Darwin scripts) | N | Y (`!heap`) |
| 19 | Sanitizer integration | N | P (manual) | N | N | N | N | P | P (unverified) | N | P (unverified) |
| 20 | Race / deadlock | N | N | N | N | N | N | N | N | N | P (`!locks`, TTD queries) |
| 21 | Perf / PT / LBR | N | P (btrace) | N | N | N | N | N | P (PT) | N | N |
| 22 | Core dumps | N (seed, unverified) | Y | ? | N | P raw | ? | Y | Y | Y | Y |
| 23 | Stripped / PIE | P (ELF symbols + DWARF via gimli; `lookup_symbol`, `disassemble`) | Y | P | P | P | Y | Y | Y | P | Y |
| 24 | JIT code | P (`runtime_info` tags exec anon regions) | Y (JIT interface) | N | N | N | N | P | Y | N | Y (.NET SOS) |
| 25 | Decompiler | N | N | N | N | N | P (RetDec) | P (unverified) | N | N | N |
| 26 | Inferior calls | N (`evaluate` = regs, literals, loads) | Y | Y | N | P | P raw | Y | Y | P (experimental) | Y |
| 27 | Remote / prod live | N | Y (gdbserver) | P | N | Y | N | Y | Y | Y | Y |
| 28 | Target sandbox | Y (Docker; `seccomp/ptrace.json`) | N | N | N | N | P (Docker, unconfined) | N | N | N | N |
| 29 | Human gates | Y (approve/reject/constraint retire/snapshot restore HTTP-only) | N | N | N | N | N | N | N | N | P (Secure Mode set by human) |
| 30 | Evidence-linked diffs | Y (`project` with `evidence_node_ids`, `record_test` stamped to revision) | N | N | N | N | N | N | N | N | N |
| 31 | Audit log | P (op event bus, held-call release records; persistence unverified) | P (`set logging`) | N | N | N | N | N | N | P (opt-in log) | Y |
| 32 | In-memory hypothesis flow | Y (write memory/regs, continue, `record_test`, `project`) | N (by hand) | N | N | N | N | N | N | N | N |
| 33 | Multi-language / DAP | P (native ELF; no DAP) | Y | Y | P | P | P | P | Y | Y | P |
| 34 | Platforms | Linux x86_64 target (Docker on any host) | L/W/(M) | L/M (unverified) | L | L | L | L | L/M/W | L/M/W | W |

### Matrix B: record/replay and instrumentation

Columns: **Pet** Petard, **rr** (best third-party MCP), **Pern** Pernosco, **Undo** (agent via `undo mcp`; human UDB in brackets), **VG** Valgrind + vgdb, **bpft** bpftrace, **Frida** (+ frida-mcp), **Chat** ChatDBG, **PT** perf Intel PT / magic-trace.

| # | Capability | Pet | rr | Pern | Undo | VG | bpft | Frida | Chat | PT |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | Agent debugger control | Y | P (third-party MCP) | P (unofficial) | Y | N | P (script exec) | Y | P (in-debugger) | N |
| 2 | SW breakpoints | Y | Y | Y (queries) | N for agent [Y] | Y | N (non-stopping) | P (hooks) | Y | N |
| 3 | HW bp / watchpoints | Y | Y | Y | Y (value tracing) | P (simulated) | P | P (page-level) | Y | N |
| 4 | Conditional / log bps | Y | Y | Y | Y (retro logging) | Y | Y | Y | Y | N |
| 5 | Memory read | Y | Y | Y | Y | Y | Y | Y | Y | N |
| 6 | Memory write | Y | P (diversion only) | N | N for agent (unverified) | Y | N | Y | Y | N |
| 7 | GPR write | Y | P (diversion) | N | N for agent (unverified) | Y | N | Y (hook context) | Y | N |
| 8 | FP / vector regs | N | Y | Y | Y | Y | N | P | Y | N |
| 9 | Syscall catch | N | Y | Y | Y | P | Y | P | Y | P |
| 10 | Syscall / fault injection | N | N | N | N | N | P (`override`, kernel, unverified) | P (rewrite libc returns) | P (manual) | N |
| 11 | Signals + siginfo | P | Y (replayed) | Y (view) | Y | P | P (send only) | P | Y | N |
| 12 | Multi-thread all-stop | Y | Y | Y | Y | Y (serialized) | N | N | Y | N |
| 13 | Follow-fork | P | Y | Y | Y | Y | Y | Y (child gating) | Y | Y |
| 14 | Attach to pid | Y | N | N | Y (LiveRecorder attach) | N | Y | Y | Y | Y |
| 15 | Record / replay | N | Y | Y | Y | N | N | N | N | P (control flow) |
| 16 | Reverse execution | N | Y | Y (omniscient) | Y | N | N | N | P | N |
| 17 | Live checkpoint | N | Y (in replay) | n/a | Y (in replay) | N | N | N | P | N |
| 18 | Heap introspection | N | P | Y | Y (pointer lifetime) | Y | P | P | P | N |
| 19 | Sanitizer integration | N | P | P | P | N (alternative to ASan) | N | N | P | N |
| 20 | Race / deadlock | N | P (chaos mode surfaces) | N | P (thread fuzzing) | Y (helgrind/DRD) | P | N | N | N |
| 21 | Perf / PT / LBR | N | N | N | N | P (cachegrind) | Y | N | N | Y |
| 22 | Core dumps | N | N | N | Y | N | N | N | Y | N |
| 23 | Stripped / PIE | P | Y | P | Y | Y | P | Y | P | Y |
| 24 | JIT code | P | P | Y (V8) | Y (Java) | P | P | Y | N | P |
| 25 | Decompiler | N | N | N | N | N | N | P (community bridges) | N | N |
| 26 | Inferior calls | N | P (diversion) | N | ? | Y | N | Y (`NativeFunction`) | P (unsafe flag) | N |
| 27 | Remote / prod live | N | P (record anywhere) | P (upload) | Y (LiveRecorder) | N | Y | Y | N | Y |
| 28 | Target sandbox | Y | N | P (hosted analysis only) | N (Codex sandbox breaks it) | N | N | N | N | N |
| 29 | Human gates | Y | N | N | N | N | N | N | P (command filter) | N |
| 30 | Evidence-linked diffs | Y | N (trace is evidence, no diff) | P (notebook) | P (bookmarks, self-review agent) | N | N | N | N | N |
| 31 | Audit log | P | N | N | N | N | N | N | P (chat history) | N |
| 32 | In-memory hypothesis flow | Y | N | N | N (read-only by design) | N | N | P (live patching, no proof flow) | N | N |
| 33 | Multi-language / DAP | P | P | P | Y | P | Y | Y | Y | Y |
| 34 | Platforms | L | L | L (x86-64) | L | L (+BSD, old macOS) | L | L/W/M + mobile | L/M | L |

### Matrix C: agent IDEs, DAP-over-MCP, production tools

Columns: **Pet**, **JB** JetBrains MCP, **MD** mcp-debugger, **OH** oh-mcp-dap, **DM** MS DebugMCP, **DG** debug-gym, **VS** VS Debugger Agent / Copilot, **CU** Cursor Debug Mode, **CC/CX** Claude Code / Codex (no MCP servers attached), **LR** Lightrun, **DT** Dynatrace Live Debugger, **SE** Sentry Seer.

| # | Capability | Pet | JB | MD | OH | DM | DG | VS | CU | CC/CX | LR | DT | SE |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | Agent debugger control | Y | Y | Y | Y | Y | Y (pdb) | P | N | N | Y (snapshots) | P (CLI) | N |
| 2 | SW breakpoints | Y | Y | Y | Y | Y | Y | P | N | N | P (non-breaking) | P | N |
| 3 | HW bp / watchpoints | Y | ? (IDE yes, no MCP tool) | N | Y (data bp) | N | N | N | N | N | N | N | N |
| 4 | Conditional / log bps | Y | P (logpoints) | Y | ? | Y | P | P | P (source logs) | N | Y | Y | N |
| 5 | Memory read | Y | Y | N | Y | N | N | N | N | N | N | N | N |
| 6 | Memory write | Y | P (variables only) | N | Y | N | P (Python stmts) | N | N | N | N | N | N |
| 7 | GPR write | Y | ? | N | P (raw) | N | N | N | N | N | N | N | N |
| 8 | FP / vector regs | N | P (read) | N | P (raw) | N | N | N | N | N | N | N | N |
| 9 | Syscall catch | N | N | N | ? | N | N | N | N | N | N | N | N |
| 10 | Fault injection | N | N | N | N | N | N | N | N | N | N | N | N |
| 11 | Signals + siginfo | P | N | N | N | N | N | N | N | N | N | N | N |
| 12 | Multi-thread all-stop | Y | Y | P | P | P | N | P | N | N | N | N | N |
| 13 | Follow-fork | P | N | N | ? | N | N | N | N | N | N | N | N |
| 14 | Attach to pid | Y | P | Y | Y | N | N | P | N | N | P (agent in-process) | P | N |
| 15 | Record / replay | N | N | N | N | N | N | N | N | N | N (runtime history of hits only) | N | N |
| 16 | Reverse execution | N | N | N | N | N | N | N | N | N | N | N | N |
| 17 | Live checkpoint | N | N | N | N | N | N | N | N | N | N | N | N |
| 18 | Heap introspection | N | N | N | N | N | N | N | N | N | N | N | N |
| 19 | Sanitizer integration | N | N | N | N | N | N | N | N | N | N | N | N |
| 20 | Race / deadlock | N | P (JVM thread dumps) | N | N | N | N | N | N | N | N | N | N |
| 21 | Perf / PT / LBR | N | N | N | N | N | N | N | N | N | P (JVM line metrics) | P (APM) | P (APM) |
| 22 | Core dumps | N | ? | N | ? | N | N | N | N | N | N | N | P (minidumps, post-mortem) |
| 23 | Stripped / PIE | P | P (disassembly) | N | P | N | N | N | N | N | N | N | N |
| 24 | JIT code | P | N | N | N | N | N | N | N | N | N | N | N |
| 25 | Decompiler | N | N | N | N | N | N | N | N | N | N | N | N |
| 26 | Inferior calls | N | Y | Y | Y | Y | Y | P | N | N | N | N | N |
| 27 | Remote / prod live | N | P (embedded probes) | P | P | N | N | N | N | N | Y | Y | P (post-mortem) |
| 28 | Target sandbox | Y | N | P (packaging) | N | Y (Docker/K8s) | N | N | P (agent shell only) | P (agent shell only) | N (agent sandboxed, target is prod) | N | ? |
| 29 | Human gates | Y | P (terminal only; none on debugger) | N | N | N (auto-approve advised) | N | P (fix applied after approval) | P (diff review) | P (client prompts, relaxable) | P (write actions need approval) | P | P (PR review, automation caps) |
| 30 | Evidence-linked diffs | Y | N | N | N | N | N | P | P | N | P (evidence in view) | N | P (PR linked to issue) |
| 31 | Audit log | P | N | N | N | N | P | P | N | P (transcripts) | Y | P | P |
| 32 | In-memory hypothesis flow | Y | P (`set_variable` + continue) | P | P | P | P | P | N (log + rebuild) | N | N (observe only) | N | N |
| 33 | Multi-language / DAP | P | Y | Y | Y | Y | N (Python) | Y | Y | Y | P | P | Y |
| 34 | Platforms | L | L/W/M | L/W/M | L/M | L/W/M | L (Docker) | W (VS) | L/W/M | L/W/M | server | SaaS | SaaS |

### Matrix D: reverse engineering + AI, AI vulnerability finders

Columns: **Pet**, **IDA** ida-pro-mcp, **SK** Binary Ninja Sidekick, **BNM** Binary Ninja MCP, **Rik** Rikugan, **Ghi** ReVa / GhidrAssistMCP / GhidraMCP (static), **BS** Big Sleep, **CM** CodeMender, **BC** Buttercup, **AT** Atlantis.

| # | Capability | Pet | IDA | SK | BNM | Rik | Ghi | BS | CM | BC | AT |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | Agent debugger control | Y | Y (opt-in `dbg_*`) | P (in-app debugger mode) | N | N | N (forks P, unverified) | P (internal tool) | P (internal) | N | N |
| 2 | SW breakpoints | Y | Y | Y | N | N | N | Y | ? | N | N |
| 3 | HW bp / watchpoints | Y | ? | ? | N | N | N | ? | ? | N | N |
| 5 | Memory read | Y | Y | ? | P (static image) | P (static) | P (static) | P | ? | N | N |
| 6 | Memory write | Y | Y (`dbg_write`) | ? | N | N | N | N | ? | N | N |
| 7 | GPR write | Y | P (`py_eval`) | ? | N | N | N | N | ? | N | N |
| 9 | Syscall catch | N | N | ? | N | N | N | N | ? | N | N |
| 10 | Fault injection | N | N | N | N | N | N | N | N | N | N |
| 11 | Signals + siginfo | P | N | ? | N | N | N | P (crash signals) | ? | P (crash triage) | P |
| 15-17 | Record / reverse / checkpoint | N | N | N | N | N | N | N | N | N | N |
| 18 | Heap introspection | N | N | ? | N | N | N | P (via ASan) | ? | N | N |
| 19 | Sanitizer integration | N | N | N | N | N | N | Y (ASan) | P (unverified) | Y | Y |
| 23 | Stripped / PIE | P | Y | Y | Y | Y | Y | N (source) | N | N | N |
| 25 | Decompiler | N | Y | Y | Y | Y | Y | N | N | N | N |
| 26 | Inferior calls | N | P (Appcall via `py_eval`) | ? | N | N | N | N | N | N | N |
| 28 | Target sandbox | Y | N | N | N | N (explicitly none) | N | P (sandboxed Python) | P (local process sandbox) | P (Docker/K8s) | P (containers) |
| 29 | Human gates | Y | N | P (tag permissions, user-set) | N | P (per-chat ask, relaxable) | P (tool toggles) | ? | P (confirm by default, can disable) | N | N |
| 30 | Evidence-linked diffs | Y | N | P (transaction log + undo, DB only) | N | P (`/undo`, DB only) | N | P (reproducer + report) | P (exploit-verify + tested fix) | P (PoV linked to patch) | P (PoV linked to patch) |
| 31 | Audit log | P | N | P (transaction log) | N | P (`RIKUGAN.md`) | P (GhidrAssistMCP Log tab) | ? | P (audit "planned") | P (LangFuse, optional) | ? |
| 32 | In-memory hypothesis flow | Y | P (`dbg_write` + continue, no workflow) | P (unverified) | N | N | N | P (observe only) | ? | N | N |
| 34 | Platforms | L | W/L/M | W/L/M | W/L/M | W/L/M | all | internal | CLI | L | L |

Rows omitted from Matrix D (4, 8, 12-14, 20-22, 24, 27, 33) are N or ? for every RE and vuln-finder tool except: IDA row 12 P, row 14 P, row 27 P (remote debug servers); Buttercup/Atlantis row 24 P (Java); CodeMender row 33 Y (about 11 languages).

### Matrix E: sandboxes (rows 17, 28-31)

| # | Capability | Pet | Sandlock | Codex sandbox | srt | nsjail | gVisor | Firecracker / E2B |
|---|---|---|---|---|---|---|---|---|
| 17 | Live checkpoint / snapshot | N (IR + workspace only) | P (COW fork) | N | N | N | P (`runsc checkpoint`) | P (VM pause/resume, fork) |
| 28 | Isolation | Y (Docker + custom seccomp, ptrace allowed) | Y | Y | Y | Y | Y | Y (VM) |
| - | ptrace allowed inside | Y | ? | likely N | ? (own children probably) | configurable | Y (emulated) | Y |
| 29 | Human gates | Y | N | P (approval modes) | P ("ask" callback) | N | N | N |
| 30 | Evidence-linked diffs | Y | P (COW change set, dry-run diff) | N | N | N | N | N |
| 31 | Audit log | P | P | P | P (violation store) | N | P (`--strace`) | ? |

## Observations for the lead

- `restore_snapshot` is exposed as an **MCP** tool (`crates/control/src/mcp.rs:599`, handler at `:1225`; it restores IR only and refuses while a target is live), while AGENTS.md and `docs/host-surface-api.md:412` say snapshot restore is HTTP-only (`POST /api/snapshots/:id/restore`). They may be two different operations (IR restore vs. sandbox restore). Worth confirming before claiming row 29 without qualification.
- Petard row 31 is marked P: `crates/control/src/events.rs` keeps an op event ring for `/ws` and audit records for human release of held agent calls, but whether a persistent, tamper-evident log of every agent tool call exists was not verified.

## Where Petard can lead

1. **In-memory hypothesis testing as a workflow (row 32), with proof tied to the diff (rows 30, 32).** No tool across all five matrices has Y on row 32. The live-state writers (gdb, Valgrind/vgdb, Frida, oh-mcp-dap, ida-pro-mcp `dbg_write`, JetBrains `xdebug_set_variable`) let an agent poke memory, but none records the poke, the observed result and the later source change as one reviewable artifact. Undo, the most agent-native competitor, is read-only by design (no agent breakpoints, forward execution or writes).
2. **Hard human gates on an intrusive agent (row 29).** Every debugger MCP server scores N. The partials are client-side prompts the user can relax (Claude Code, Codex, Rikugan, CodeMender), PR review (Sentry, Copilot), WinDbg Secure Mode (session-level, not per change), and Lightrun AI SRE write approvals. None makes approval a server-side, non-MCP route that the agent cannot reach.
3. **Sandboxed target with full ptrace rights (rows 28 + 6/7).** Matrices A-C show that tools able to write memory run the target on the host, and the one Docker-based debugger (pwno-mcp) turns seccomp and AppArmor off and adds `SYS_ADMIN`. Undo tells Codex users to disable the sandbox. Petard's custom seccomp profile that still allows ptrace is uncommon.
4. **Evidence-linked frozen diffs (row 30).** The nearest analogues are batch pipelines (Big Sleep, CodeMender, Buttercup, Atlantis: PoV linked to patch) and Lightrun's "evidence in view" approvals. None links a diff to live runtime state, IR nodes and revision-stamped tests (`project` `evidence_node_ids`, `record_test`).
5. **Typed low-level agent tools in place of raw escape hatches (rows 3, 6, 7).** Most gdb/LLDB MCP servers reach watchpoints and writes only through `*_raw_command`/`command`, and LLDB MCP is four generic tools. Petard exposes them as typed tools with limits (`breakpoint_limits`, held-hit semantics), which is easier to gate and audit.
6. **Fault injection (row 10) is open ground.** N or manual-P everywhere (gdb by hand, Frida libc hooks, bpftrace kernel `override`). A typed, sandboxed, audited syscall fault-injection tool (C-EXE-02) would be unique for agents.

## Where Petard is behind table stakes

Ordered by how many matrix columns have Y where Petard has N or P.

1. **Record/replay and reverse execution (rows 15, 16).** Y in gdb, rr, Pernosco, Undo, Delve (via rr), WinDbg TTD, with third-party rr MCP servers of up to 48 tools. Undo has built an agent product on it. Petard: N. Integrating rr as a backend is the obvious route (C-CON).
2. **Syscall catchpoints (row 9, C-EXE-01).** Y in gdb, pwndbg, rr, Pernosco, Undo, bpftrace, ChatDBG. Petard: N.
3. **Live checkpoint (row 17, C-EXE-04).** gdb `checkpoint`, rr and Undo in replay; sandboxes (gVisor, E2B, Sandlock) offer whole-environment snapshots. Petard snapshots IR and workspace only (`docs/isolation.md:52`).
4. **Inferior function calls (row 26, C-EXE-14).** Y in gdb, lldb, WinDbg, Valgrind/vgdb, Frida, JetBrains, every DAP-over-MCP server. Petard's `evaluate` handles registers, literals and loads only (`docs/tools.md`).
5. **Heap / allocator introspection (row 18).** Y in pwndbg/GEF, WinDbg `!heap`, Valgrind, Pernosco, Undo (pointer lifetime). Petard: N. Directly relevant to domain 2.
6. **FP/vector registers (row 8, C-EXE-08), full siginfo (row 11, C-EXE-05), follow-fork (row 13, C-EXE-07).** Y in gdb, lldb, WinDbg, rr; Petard is N/P/P.
7. **Core dump analysis (row 22).** Y in gdb, lldb, Delve, WinDbg, Undo, ChatDBG; Petard N (unverified).
8. **Race/deadlock tooling (row 20).** Only Valgrind helgrind/DRD is Y; rr chaos mode and Undo thread fuzzing are P. Petard N. Not table stakes for agent tools, but it is the baseline for domain 5.
9. **Decompiler integration (row 25).** Y across the RE tools (IDA, Binary Ninja, Ghidra MCPs); Petard N (disassembly only). Table stakes for domain 6.
10. **Multi-language / DAP (row 33).** DAP-over-MCP servers cover 10+ languages; Petard is native ELF only. Acceptable given the domain focus, but it sets user expectations.
