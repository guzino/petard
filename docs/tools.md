# MCP tool schemas (Phase 4)

Authoritative runtime schemas come from `tools/list` on the control process. This page mirrors them for humans.

Framing: newline-delimited JSON-RPC 2.0 over TCP `7400` (or `--transport stdio`).

## launch / attach / stop / continue / step / detach / reset

Same as prior phases. `launch` may keep prior targets (Phase 3). Soft-BP `continue` still steps past `int3` (write `0xCC` in prose) before re-arm.

## set_breakpoint / remove_breakpoint / breakpoint_limits

```json
{ "addr": 4198400, "kind": "software" }
```

```json
{ "addr": 4198400, "kind": "hardware" }
```

- `software` (default): plant `int3`.
- `hardware`: use an x86_64 DR0..DR3 slot (max **4**). Fails with a clear limit error when full.
- `breakpoint_limits` reports soft used vs hardware limit/used/remaining/slots.

## runtime_info

Empty arguments. Returns language/runtime hints from the binary path and maps, plus executable anonymous (JIT-like) regions. Tags the Process node and JIT-like MemoryRegion nodes in the IR.

## evaluate

```json
{ "expr": "$rip" }
```

```json
{ "expr": "*(u64)0x401000" }
```

Supports register atoms (`$rip`, `rax`, ...), integer/hex literals, and `*(u8|u16|u32|u64)ADDR`.

## maps / snapshot_ir / snapshot_ir_delta / project

`snapshot_ir` phase is `4`. `snapshot_ir_delta` returns incremental `change_log` entries. `project` freezes the working tree as a proposed Human Review revision (optional `summary`, `rationale`, `confidence`, `confidence_note`, `evidence_node_ids`) and writes `review/ir.json` + `review/DIFF.ir.patch`. Approve, reject, and export are human-only HTTP routes, never MCP tools ([host-surface-api.md](host-surface-api.md)). Commit (`POST /projects/:id/github/commit`) publishes an approved revision through a branch ref and stops. Commit and Create PR (`POST /projects/:id/github/pr`) does that and also opens the pull request. Neither is an MCP tool.

## list_targets / select_target / list_threads

Multi-process session and `/proc` Thread IR nodes.

## apply_constraint / record_test / record_trace / snapshot_sandbox

Agent-authored constraints (`author = "agent"`) and evidence. `record_test` stamps the result with the current revision and tree hash, so Human Review can mark it stale on later revisions. Human constraints are added and retired over HTTP only.
