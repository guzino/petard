# petard

**Agent-native IDE — Phase 2 human review surface.**

An AI agent gets primary control of a live process (launch, ptrace stop/step, memory, registers, breakpoints) inside a Docker sandbox. The control process keeps a typed semantic graph (stable IDs + provenance). Humans review diffs and evidence in `review/dashboard.html`, feed constraints back via `apply_constraint`, and capture sandbox IR+workspace snapshots.

Phase 2 adds:

- Review dashboard (IR diff | evidence side-by-side)
- `apply_constraint` into Contract / IntentNote nodes
- Sandbox snapshots under `review/snapshots/` (IR restore; no live ptrace revive)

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

Open `review/dashboard.html` for the human projection (or `review/STATUS.md`).

Phase 2 smoke:

```bash
python examples/smoke_phase2_human.py
```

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
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"apply_constraint","arguments":{"key":"no-x-writes","kind":"contract","text":"do not write_memory into executable pages"}}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"project","arguments":{}}}
```

Handy one-liner with the example client:

```bash
python examples/agent_loop.py --host 127.0.0.1 --port 7400
```

---

## Tool surface

| Tool | Purpose |
|------|---------|
| `launch` | fork+ptrace+exec a binary |
| `attach` | ptrace attach to a pid |
| `stop` / `continue` / `step` / `step_over` | execution control (`continue` steps past soft-BP hits before re-arm) |
| `detach` / `reset` | clear session (detach or SIGKILL) so `launch` works again |
| `read_memory` / `write_memory` | memory via `process_vm_*` / ptrace |
| `get_regs` / `set_regs` | x86_64 GPRs (x86_64-only) |
| `set_breakpoint` / `remove_breakpoint` | software `int3` breakpoints (x86_64; write `0xCC` in prose) |
| `maps` | `/proc/pid/maps` |
| `snapshot_ir` | semantic graph JSON (stable node/edge IDs) |
| `project` | `dashboard.html` + IR diff + evidence into `review/` |
| `apply_constraint` | human Contract/Intent into IR |
| `snapshot_sandbox` / `list_snapshots` / `restore_snapshot` | IR+workspace snapshots (no live process restore) |

Schemas are also returned by MCP `tools/list`. See [docs/tools.md](docs/tools.md).

---

## Layout

```text
petard/
  crates/control/     Rust control process (ptrace + MCP + IR + snapshots)
  targets/hello/      hello-world C target
  examples/           agent loop + smoke scripts
  seccomp/ptrace.json seccomp profile allowing ptrace
  workspace/          mounted at /workspace
  review/             human projection + dashboard + snapshots
  docker-compose.yml
  Dockerfile
```

---

## Windows notes (Docker Desktop on MAS-1)

Phase 2 is still **Linux-in-container** and **x86_64-only**. The control process uses `ptrace` and `/proc`; it does not run natively on Windows.

MCP listens on `0.0.0.0:7400` inside the sandbox and is **unauthenticated** — any local client that can reach the published port gets full process control inside the container.

| Works on Windows host | Needs Linux container (Docker Desktop) |
|-----------------------|----------------------------------------|
| `docker compose up --build` | Actual ptrace / `/proc` debugging |
| Edit repo, open `review/dashboard.html` | User namespaces (limited/absent on Docker Desktop) |
| `python examples/*.py` against published `7400` | Full seccomp + userns hardening as on Linux Engine |

**Docker Desktop specifics**

- Start Docker Desktop before `docker compose`.
- Compose publishes `7400` to the Windows host; the example agent talks to `127.0.0.1:7400`.
- Full **user namespaces** are a Linux Engine feature. Desktop still isolates via the Linux VM, but do not expect `userns-remap` parity.
- If the custom seccomp profile fails to load on Desktop, temporarily set `security_opt: ["seccomp=unconfined"]` for local bring-up, then restore `seccomp/ptrace.json`.
- `SYS_PTRACE` is added explicitly; without it, attach/launch under Yama-like restrictions can fail.

**Native Windows build of `petard-control` is out of scope.** Build and run inside the image.

---

## Success check

1. `docker compose up --build` stays healthy and logs `petard MCP listening`.
2. `python examples/smoke_phase2_human.py` applies a constraint, snapshots, restores IR, writes `review/dashboard.html`.
3. Host remains outside the ptrace boundary; only the published MCP port and bind mounts cross it.

---

## License

Apache-2.0. See [LICENSE](LICENSE).
