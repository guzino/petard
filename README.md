# petard

**Agent-native IDE — Phase 4 language and runtime depth.**

An AI agent controls live process(es) inside a Docker sandbox (optional strong-docker / Firecracker path). The control process keeps a typed IR with incremental deltas, Thread/Test/Trace evidence, hardware breakpoint limit awareness, JIT/runtime hints, and a higher-level `evaluate` tool. Humans review `review/dashboard.html`.

Phase 4 adds:

- Hardware breakpoints (DR0..DR3, max 4) + `breakpoint_limits`
- JIT / dynamic-language hints via `runtime_info` (executable anon maps)
- `evaluate` for `$rip` / regs / `*(u8|u16|u32|u64)ADDR`

Product name: **petard**. Private repo: `guzino/petard`.

---

## One command

```bash
docker compose up --build
```

Then:

```bash
python examples/smoke_phase4_runtime.py
```

MCP on **localhost:7400**. Open `review/dashboard.html` after `project`.

---

## Tool highlights (Phase 4)

| Tool | Purpose |
|------|---------|
| `set_breakpoint` | `kind=software` (int3) or `hardware` (DR slots) |
| `breakpoint_limits` | Soft unlimited vs HW max 4 usage |
| `runtime_info` | JIT/dynamic hints from maps + binary |
| `evaluate` | `$rip`, literals, typed memory deref |
| `list_targets` / `list_threads` | Multi-process / threads |
| `snapshot_ir_delta` | Incremental IR |
| `record_test` / `record_trace` | Evidence |
| `project` | Dashboard + diffs |

Schemas: [docs/tools.md](docs/tools.md). Isolation: [docs/isolation.md](docs/isolation.md).

---

## Windows notes

Still **Linux-in-container**, **x86_64-only**. Firecracker needs Linux+KVM; use `docker-compose.strong.yml` as the equivalent on Docker Desktop. MCP on `7400` is unauthenticated.

---

## Success check

1. `docker compose up --build` listens on 7400.
2. `python examples/smoke_phase4_runtime.py` (plus earlier phase smokes) is green.
3. Host stays outside the ptrace boundary.

---

## License

Apache-2.0. See [LICENSE](LICENSE).
