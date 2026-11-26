# MCP tool schemas (Phase 3)

Authoritative runtime schemas come from `tools/list` on the control process. This page mirrors them for humans.

Framing: newline-delimited JSON-RPC 2.0 over TCP `7400` (or `--transport stdio`).

## launch

```json
{ "binary": "/usr/local/bin/hello", "args": [], "env": {} }
```

Returns `{ "pid": number, "maps": [MapEntry], "active_pid", "target_count" }`. Phase 3 allows multiple live targets; the newest launch becomes active.

## attach

```json
{ "pid": 1234 }
```

## stop / continue / step / step_over

Empty arguments. `continue` / `step` / `step_over` return `{ "stop_reason": { ... } }`.

After a soft-BP hit, `continue` single-steps past the restored instruction before re-planting `int3` (write as hex `0xCC` in prose, never the raw byte).

## detach / reset

Empty arguments. `detach` restores soft-BP bytes and detaches the **active** target. `reset` SIGKILLs **all** targets and clears the session.

## list_targets / select_target / list_threads

```json
{ "pid": 42 }
```

`list_targets` lists live debuggees. `select_target` switches the active pid. `list_threads` reads `/proc/pid/task` and syncs `thread:{tid}` IR nodes.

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

## maps / snapshot_ir / project / snapshot_ir_delta

`snapshot_ir` returns the Phase 3 graph (`phase` is `3`) including `sandbox_backend` and optional `change_log`.

```json
{ "since_version": 12 }
```

`snapshot_ir_delta` returns `{ since_version, current_version, needs_full, changes[] }`. If the ring buffer no longer covers `since_version+1`, `needs_full` is true.

`project` writes `review/dashboard.html` (diffs + evidence), `ir.json`, `DIFF.patch`, `EVIDENCE.md`, `PROVENANCE.md`, and a workspace snapshot.

## apply_constraint

```json
{
  "key": "no-x-writes",
  "kind": "contract",
  "text": "do not write_memory into executable pages",
  "target": "process:123",
  "expression": "forbid write_memory where region.perms contains x"
}
```

## record_test / record_trace

```json
{ "key": "hello-smoke", "name": "hello launches", "result": "pass", "covers": "process:20" }
```

```json
{ "key": "launch-path", "summary": "two hellos", "events": [], "target": "process:20" }
```

Creates `test:` / `trace:` nodes with `covers` / `evidenced_by` edges.

## snapshot_sandbox / list_snapshots / restore_snapshot

```json
{ "id": "before-patch", "note": "optional note" }
```

IR+workspace under `review/snapshots/`. Restore requires no live target and does not revive ptrace.
