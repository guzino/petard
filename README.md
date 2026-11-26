# petard

**Agent-native IDE — Phase 1 structured IR.**

An AI agent gets primary control of a live process (launch, ptrace stop/step, memory, registers, breakpoints) inside a Docker sandbox. The control process keeps a typed semantic graph (stable IDs + provenance). Humans review cleaner IR diffs in `review/`.

Phase 1 populates **runtime** nodes (Process, Module, Breakpoint, MemoryRegion, Patch/AddressRange) plus edges. Structural code nodes (Function, Type, Variable, BasicBlock) are declared for the schema but not ingested yet (ELF/DWARF follow-up).

Product name: **petard**. Private repo: `guzino/petard`.

---

## One command

```bash
docker compose up --build
```

This builds the Rust control process, ships a `hello` demo binary, and listens for MCP on **localhost:7400**.

Leave that running, then in another shell:

```bash
python examples/agent_loop.py
```

Open `review/STATUS.md` for the human projection.

---

## Connect an agent

The control process speaks **MCP over newline-delimited JSON-RPC** (TCP).

| | |
|---|---|
| Host (from Docker Desktop / compose) | `127.0.0.1` |
| Port | `7400` |
| Framing | one JSON object per line |
| Protocol | MCP `initialize`, `tools/list`, `tools/call` |

### Three example tool calls

After `initialize` + `tools/list`:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"launch","arguments":{"binary":"/usr/local/bin/hello","args":[]}}}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_regs","arguments":{}}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"project","arguments":{}}}
```

Handy one-liner with the example client:

```bash
python examples/agent_loop.py --host 127.0.0.1 --port 7400
```

Cursor / Claude Desktop can wrap the same TCP endpoint with a small stdio bridge later; Phase 0 ships the TCP server + Python loop.

---

## Tool surface

| Tool | Purpose |
|------|---------|
| `launch` | fork+ptrace+exec a binary |
| `attach` | ptrace attach to a pid |
| `stop` / `continue` / `step` / `step_over` | execution control (`step_over` is naive single-step in Phase 0; `continue` steps past soft-BP hits before re-arm) |
| `detach` / `reset` | clear session (detach or SIGKILL) so `launch` works again |
| `read_memory` / `write_memory` | memory via `process_vm_*` / ptrace |
| `get_regs` / `set_regs` | x86_64 GPRs (Phase 0 is **x86_64-only**) |
| `set_breakpoint` / `remove_breakpoint` | software `int3` breakpoints (x86_64) |
| `maps` | `/proc/pid/maps` |
| `snapshot_ir` | Phase 1 semantic graph JSON (stable node/edge IDs) |
| `project` | canonical `ir.json` + IR-focused `DIFF.patch` + provenance into `review/` |

Schemas are also returned by MCP `tools/list`.

---

## Layout

```text
petard/
  crates/control/     Rust control process (ptrace + MCP)
  targets/hello/      hello-world C target
  examples/           tiny agent loop
  seccomp/ptrace.json seccomp profile allowing ptrace
  workspace/          mounted at /workspace
  review/             human projection output
  docker-compose.yml
  Dockerfile
```

---

## Windows notes (Docker Desktop on MAS-1)

Phase 0 is **Linux-in-container** and **x86_64-only** (regs + `int3` soft-BPs). The control process uses `ptrace` and `/proc`; it does not run natively on Windows.

MCP listens on `0.0.0.0:7400` inside the sandbox and is **unauthenticated** — any local client that can reach the published port gets full process control inside the container.

| Works on Windows host | Needs Linux container (Docker Desktop) |
|-----------------------|----------------------------------------|
| `docker compose up --build` | Actual ptrace / `/proc` debugging |
| Edit repo, open `review/` | User namespaces (limited/absent on Docker Desktop) |
| `python examples/agent_loop.py` against published `7400` | Full seccomp + userns hardening as on Linux Engine |

**Docker Desktop specifics**

- Start Docker Desktop before `docker compose`.
- Compose publishes `7400` to the Windows host; the example agent talks to `127.0.0.1:7400`.
- Full **user namespaces** are a Linux Engine feature. Desktop still isolates via the Linux VM, but do not expect `userns-remap` parity.
- If the custom seccomp profile fails to load on Desktop, temporarily set `security_opt: ["seccomp=unconfined"]` for local bring-up, then restore `seccomp/ptrace.json`.
- `SYS_PTRACE` is added explicitly; without it, attach/launch under Yama-like restrictions can fail.

**Native Windows build of `petard-control` is out of scope for Phase 0.** Build and run inside the image.

---

## Success check

1. `docker compose up --build` stays healthy and logs `petard MCP listening`.
2. `python examples/agent_loop.py` launches hello, reads regs/memory, writes `review/`.
3. Host remains outside the ptrace boundary; only the published MCP port and bind mounts cross it.

---

## License

Apache-2.0. See [LICENSE](LICENSE).
