# petard

**Agent-native IDE — Phase 3 isolation and scale.**

An AI agent gets primary control of live process(es) inside a Docker sandbox (optional Firecracker / strong-docker path). The control process keeps a typed semantic graph with incremental deltas, Thread nodes, and Test/Trace evidence. Humans review `review/dashboard.html` and feed constraints via `apply_constraint`.

Phase 3 adds:

- Multi-process session (`list_targets` / `select_target`) + Thread IR from `/proc`
- Incremental IR (`snapshot_ir_delta`)
- `record_test` / `record_trace` evidence nodes
- Isolation backends: `docker` (default), `strong-docker`, Firecracker sketch (`docs/isolation.md`)

Product name: **petard**. Private repo: `guzino/petard`.

---

## One command

```bash
docker compose up --build
```

Stronger container overlay (Firecracker equivalent without KVM):

```bash
docker compose -f docker-compose.yml -f docker-compose.strong.yml up --build
```

MCP on **localhost:7400**. Then:

```bash
python examples/smoke_phase3_scale.py
```

Open `review/dashboard.html` after `project`.

---

## Connect an agent

| | |
|---|---|
| Host | `127.0.0.1` |
| Port | `7400` |
| Framing | one JSON object per line |
| Protocol | MCP `initialize`, `tools/list`, `tools/call` |

Example:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"launch","arguments":{"binary":"/usr/local/bin/hello","args":[]}}}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_threads","arguments":{}}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"record_test","arguments":{"key":"hello","name":"hello","result":"pass"}}}
```

---

## Tool surface (Phase 3 highlights)

| Tool | Purpose |
|------|---------|
| `list_targets` / `select_target` | Multi-process session |
| `list_threads` | `/proc` threads -> Thread IR nodes |
| `snapshot_ir_delta` | Incremental change log since version |
| `record_test` / `record_trace` | First-class evidence |
| `apply_constraint` | Human Contract/Intent into IR |
| `snapshot_sandbox` / `restore_snapshot` | IR+workspace snapshots |
| `project` | `dashboard.html` + diffs + evidence |

Full schemas: [docs/tools.md](docs/tools.md). Isolation: [docs/isolation.md](docs/isolation.md).

---

## Windows notes (Docker Desktop)

Still **Linux-in-container**, **x86_64-only**. Firecracker needs Linux+KVM — use `strong-docker` overlay as the equivalent on Desktop. MCP on `7400` is unauthenticated.

---

## Success check

1. `docker compose up --build` logs `petard MCP listening` with a `sandbox_backend`.
2. `python examples/smoke_phase3_scale.py` (plus phase1/phase2/review smokes) is green.
3. Host stays outside the ptrace boundary.

---

## License

Apache-2.0. See [LICENSE](LICENSE).
