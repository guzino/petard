# Host / surface HTTP routes (B0)

**Auth:** loopback only. Surface publishes `:7410` on the Docker host; `petard-host` binds `:7420` inside the container. Do not expose host on non-loopback without auth (out of scope).

**Base URLs**

| Listener | Default | Role |
|----------|---------|------|
| Surface | `http://127.0.0.1:7410` | Shell, board, proxies `/api/*` to host, `/events/recent` |
| Host | `http://127.0.0.1:7420` (in-container) | Session, project, chat, workspace FS |

Agents and browsers should prefer **surface** proxies (`/api/host/*`, `/api/project`, `/api/chat`).

---

## OpenAPI-style inventory

### Surface (`:7410`)

| Method | Path | Proxies to host | Notes |
|--------|------|-----------------|-------|
| GET | `/` | — | Session shell HTML |
| GET | `/board` | — | Ops board HTML |
| GET | `/health` | — | `{ "ok": true }` |
| GET | `/api/host/status` | `GET /status` | Session snapshot |
| GET | `/api/host/last_error` | `GET /last_error` | Same snapshot |
| POST | `/api/host/start` | `POST /start` | Attach / stub turn |
| POST | `/api/host/stop` | `POST /stop` | Cancel turn |
| GET/POST | `/api/host/workspace/list` | `GET /workspace/list` | B4 (GET) |
| GET | `/api/host/workspace/read` | `GET /workspace/read` | B4 |
| POST | `/api/host/workspace/write` | `POST /workspace/write` | B4 |
| GET/POST | `/api/project` | `/project` | Create / get project |
| GET/POST | `/api/chat` | `/chat` | Chat history / send |
| GET | `/events/recent` | — | Board event bus snapshot |
| POST | `/events/host_op` | — | Host-local tool strip (`workspace_*`); `{tool, args_summary, ok, error?, duration_ms?}` |
| GET | `/companion` | — | Companion IR peek |
| GET | `/api/ir` | — | Live IR graph UI view (`type=ir_graph`, node `class`, edge `flow`) |
| GET | `/api/ir/delta` | — | Incremental IR changes since `since_version` |
| GET | `/review/*` | — | Projected review files |
| WS | `/ws` | — | Live board events |

Any `/api/host/<rest>` is forwarded to host `/<rest>` (including query string).

### Host (`:7420`)

#### `GET /health`

```json
{ "ok": true, "service": "petard-host" }
```

#### `GET /status`

```json
{
  "status": "idle|starting|running|stopping|error",
  "session_id": "host-N",
  "last_error": null,
  "turns_completed": 0,
  "ops_started": 0,
  "control": "127.0.0.1:7400",
  "ok": true,
  "project": null,
  "chat": [],
  "provider": "stub|openai|xai|openrouter",
  "provider_ready": false,
  "model": "…"
}
```

#### `POST /start`

Starts an offline **stub** MCP turn (attach). Returns status snapshot (`starting`/`running`/`idle`).

#### `POST /stop`

Cancels an in-flight turn; returns snapshot.

#### `POST /project`

Body:

```json
{
  "name": "sandbox",
  "kind": "chat|upload|github",
  "source": "optional zip path or github URL",
  "zip_base64": "optional"
}
```

Response includes `project` with `id`, `workspace_path` (`/workspace/projects/<id>`), `mount_status`.

#### `GET /project`

```json
{ "ok": true, "project": { … } }
```

#### `POST /chat`

Body: `{ "message": "…" }`. Requires active `kind=chat` project. Starts stub or model tool loop.

Model turns prepend `provider::system_prompt` (identity as agent-native debugger host, mission, capabilities, preferred live-state fix loop ending in `project`). Workspace path / name / toolchain are appended when a project is active.

#### `GET /chat`

Returns `chat` + `project` + provider fields.

#### `GET /workspace/list?path=.`

Lists entries under the active project root (relative `path`). Max 500 entries.

#### `GET /workspace/read?path=FILE`

Reads a UTF-8 (lossy) file ≤256 KiB under the project root.

#### `POST /workspace/write`

```json
{ "path": "relative/file.txt", "content": "…" }
```

Creates parents as needed; max 256 KiB. Path must stay under `project.workspace_path`.

#### `GET /events/recent` (surface only)

```json
{
  "event_count": 0,
  "events": [ { "type": "op_started|op_ended|…", "tool": "…", "op_id": "…" } ],
  "active_pid": null
}
```

#### `GET /api/ir` (surface only)

Live in-memory IR for the native Semantic IR Graph panel. Query: optional `limit` (default 200, max 2000).

```json
{
  "type": "ir_graph",
  "version": 50,
  "phase": 4,
  "updated_at_unix_ms": 0,
  "active_process_id": "process:55",
  "sandbox_backend": "docker",
  "source": "live",
  "node_count": 18,
  "edge_count": 17,
  "derived_edge_count": 2,
  "truncated": false,
  "nodes": [
    {
      "id": "breakpoint:0x7a4a7390cb70",
      "kind": "breakpoint",
      "label": "bp@software@0x7a4a7390cb70",
      "class": "logic",
      "props": {},
      "display": {
        "title": "BREAKPOINT",
        "badge": "bp",
        "primary": "0x7a4a7390cb70",
        "rows": [["kind", "software"], ["hits", "0"], ["in", "ld-linux-x86-64.so.2 r-xp"]],
        "tag": "#1",
        "group": null,
        "dimmed": false
      }
    }
  ],
  "edges": [
    { "id": "…", "kind": "contains", "from": "…", "to": "…", "flow": "data|memory", "derived": false },
    { "id": "within:breakpoint:0x7a4a7390cb70->memory_region:0x7a4a738f3000-0x7a4a73919000",
      "kind": "within", "from": "breakpoint:0x7a4a7390cb70",
      "to": "memory_region:0x7a4a738f3000-0x7a4a73919000", "flow": "memory", "derived": true }
  ]
}
```

- `class=memory` for `memory_region`, `address_range` (reads) and `patch` (writes), painted cyan; every other kind is `logic` (purple).
- `flow=memory` when either endpoint is memory-class, else `data`. So `breakpoint -maps_to-> process` is `data`.
- `display` is a view-only card hint per node:

  | Field | Meaning |
  |-------|---------|
  | `title` | Uppercase card title (`PROCESS`, `STACK`, `READ`, ...) |
  | `badge` | Short kind: `proc`, `thr`, `mod`, `fn`, `bp`, `read`, `write`, `mem`, `test`, `note`, ... |
  | `primary` | One-line identity (binary basename, `tid N`, hex address, region group) |
  | `rows` | Up to 3 `[key, value]` pairs, pre-formatted (hex addresses, `KiB` sizes) |
  | `tag` | Short corner chip or `null` (`live`, `#1`, `32 B`, `r-xp`) |
  | `group` | Memory grouping key on `memory_region` (basename, `[stack]`, `[heap]`, `[vdso]`, `[vvar]`, `anon`, `jit`), else `null` |
  | `dimmed` | `true` for processes that are no longer live |

- `within` edges are derived, not stored. Each node with `props.addr` gets one to the smallest visible `memory_region` whose `[start, end)` contains that address. These edges have `flow: "memory"`, `derived: true`, and are counted in `derived_edge_count`. `edge_count` stays the canonical edge total.
- `display`, `derived` and `within` exist only in this view. Canonical `IrGraph`, `/review/ir.json` and snapshot diffs are unchanged.

Projected file `/review/ir.json` remains the human-review artifact and is not required for live paint.

#### `GET /api/ir/delta?since_version=N` (surface only)

```json
{
  "since_version": 0,
  "current_version": 50,
  "phase": 4,
  "needs_full": false,
  "change_count": 0,
  "changes": []
}
```

When `needs_full` is true, clients should refetch `GET /api/ir`.

---

## MCP bridge

Stdio MCP server: `examples/petard_mcp.py` (B1). Cursor snippet: [docs/cursor-mcp-petard-host.md](cursor-mcp-petard-host.md). Dogfood workflow: [docs/dogfood-mcp-drive.md](dogfood-mcp-drive.md).
