# MCP tool schemas (Phase 2)

Authoritative runtime schemas come from `tools/list` on the control process. This page mirrors them for humans.

Framing: newline-delimited JSON-RPC 2.0 over TCP `7400` (or `--transport stdio`).

## launch

```json
{ "binary": "/usr/local/bin/hello", "args": [], "env": {} }
```

Returns `{ "pid": number, "maps": [MapEntry] }`.

## attach

```json
{ "pid": 1234 }
```

## stop / continue / step / step_over

Empty arguments. `continue` / `step` / `step_over` return `{ "stop_reason": { ... } }`.

After a soft-BP hit, `continue` single-steps past the restored instruction before re-planting `int3` (write as hex `0xCC` in prose, never the raw byte).

## detach / reset

Empty arguments. `detach` restores soft-BP bytes and detaches. `reset` SIGKILLs if needed and clears the session so `launch` can run again without restarting the container.

## read_memory

```json
{ "addr": 4198400, "len": 16 }
```

Returns `{ "addr", "len", "data_hex" }`.

## write_memory

```json
{ "addr": 4198400, "data": "9090" }
```

`data` is hex-encoded bytes.

## get_regs / set_regs

`get_regs` -> `{ "regs": { "rip": ..., "rsp": ..., ... } }`

`set_regs` -> `{ "regs": { "rip": 123 } }` (partial update allowed)

## set_breakpoint / remove_breakpoint

```json
{ "addr": 4198400 }
```

```json
{ "id": 1 }
```

## maps / snapshot_ir / project

Empty arguments.

`snapshot_ir` returns the Phase 2 graph: `nodes` / `edges` keyed by stable IDs, each with provenance. `phase` is `2`.

`project` writes `review/dashboard.html` (diffs + evidence), `ir.json`, `DIFF.patch`, `EVIDENCE.md`, `PROVENANCE.md`, and a workspace snapshot.

## apply_constraint

Human feedback into the IR.

```json
{
  "key": "no-x-writes",
  "kind": "contract",
  "text": "do not write_memory into executable pages",
  "target": "process:123",
  "expression": "forbid write_memory where region.perms contains x"
}
```

- `kind`: `contract` (hard rule) or `intent` (guidance). Default `contract`.
- Creates `contract:{key}` or `intent:{key}` with author `human`.
- Adds a `constrained_by` edge from `target` (or active process) to the constraint node.

## snapshot_sandbox / list_snapshots / restore_snapshot

```json
{ "id": "before-patch", "note": "optional note" }
```

`snapshot_sandbox` writes `review/snapshots/{id}/meta.json`, `ir.json`, and a `workspace/` copy. It also inserts a `Snapshot` evidence node. It does **not** capture a live ptrace memory image.

`list_snapshots` returns saved metas.

`restore_snapshot` replaces the in-memory IR from a snapshot. Requires no live target (`detach` / `reset` first). Restored Process nodes are marked non-live; call `launch` / `attach` for a new debuggee.
