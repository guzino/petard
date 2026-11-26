# MCP tool schemas (Phase 0)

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

After a soft-BP hit, `continue` single-steps past the restored instruction before re-planting `int3`.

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

`get_regs` → `{ "regs": { "rip": ..., "rsp": ..., ... } }`

`set_regs` → `{ "regs": { "rip": 123 } }` (partial update allowed)

## set_breakpoint / remove_breakpoint

```json
{ "addr": 4198400 }
```

```json
{ "id": 1 }
```

## maps / snapshot_ir / project

Empty arguments.

`snapshot_ir` returns the Phase 1 graph: `nodes` / `edges` keyed by stable IDs (`breakpoint:0x...`, `process:{pid}`, ...), each with provenance.

`project` writes `review/ir.json`, `DIFF.patch` (IR unified diff), `PROVENANCE.md`, and a secondary workspace snapshot.
