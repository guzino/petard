# Cursor mcpServers — petard-host bridge (B1)

Wraps surface HTTP (`:7410`) as stdio MCP tools so Project agents can attach, create projects, chat, inspect live op events, and (B4) list/read/write under the project workspace.

Requires `docker compose up` on MAS-1 first.

## Snippet

```json
{
  "mcpServers": {
    "petard-host": {
      "command": "python",
      "args": [
        "C:/Users/Public/repos/petard/examples/petard_mcp.py",
        "--base-url",
        "http://127.0.0.1:7410"
      ]
    }
  }
}
```

Optional: keep the existing control-tool bridge as a second server (`examples/mcp_stdio_bridge.py` → `:7400`) if you need raw debugger tools from Cursor. Prefer **petard-host** tools for session/project/chat dogfood.

## Tools

| Tool | HTTP |
|------|------|
| `petard_host_status` | `GET /api/host/status` |
| `petard_host_attach` | `POST /api/host/start` |
| `petard_host_detach` | `POST /api/host/stop` |
| `petard_project_create` | `POST /api/project` |
| `petard_project_get` | `GET /api/project` |
| `petard_chat` | `POST /api/chat` (+ wait idle; return chat + ops) |
| `petard_events_recent` | `GET /events/recent` |
| `petard_workspace_list` | `GET /api/host/workspace/list` |
| `petard_workspace_read` | `GET /api/host/workspace/read` |
| `petard_workspace_write` | `POST /api/host/workspace/write` |

`petard_host_attach` and `petard_host_detach` call human-only routes (#778), and this bridge does not sign: they get `401 human_signature_required`, or `401 human_key_not_configured` when the stack has no `PETARD_HUMAN_PUBKEY`. Stop a turn with the desktop app's run controls instead. The other tools work without attaching: once a project exists, `petard_chat` starts a turn on its own.

Auth remains loopback-only. Never point `--base-url` at a non-loopback host without a separate auth plan.
