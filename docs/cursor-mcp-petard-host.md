# Drive petard-host from Cursor

`examples/petard_mcp.py` is a stdio MCP server that wraps the surface HTTP API (`:7410`). With it, a Cursor agent can create projects, chat, read the live op events, and list, read and write files in the project workspace.

Start the sandbox first with `docker compose up`.

## Configuration

Add this to Cursor's `mcpServers`, with `<path-to-petard>` replaced by your checkout:

```json
{
  "mcpServers": {
    "petard-host": {
      "command": "python",
      "args": [
        "<path-to-petard>/examples/petard_mcp.py",
        "--base-url",
        "http://127.0.0.1:7410"
      ]
    }
  }
}
```

For projects and chat, use the petard-host tools. For the raw debugger, IR and `project` tools, add the control bridge as a second server. It connects to `:7400`:

```json
{
  "mcpServers": {
    "petard": {
      "command": "python",
      "args": ["/path/to/petard/examples/mcp_stdio_bridge.py", "--host", "127.0.0.1", "--port", "7400"]
    }
  }
}
```

Every `tools/call` hits the same control process the app watches, so ops show up in the Console and IR Graph. `python examples/agent_loop.py` is a scripted demo client.

## Tools

| Tool | HTTP |
|------|------|
| `petard_host_status` | `GET /api/host/status` |
| `petard_host_attach` | `POST /api/host/start` |
| `petard_host_detach` | `POST /api/host/stop` |
| `petard_project_create` | `POST /api/project` |
| `petard_project_get` | `GET /api/project` |
| `petard_chat` | `POST /api/chat`, then waits until the host is idle and returns the chat and the ops |
| `petard_events_recent` | `GET /events/recent` |
| `petard_workspace_list` | `GET /api/host/workspace/list` |
| `petard_workspace_read` | `GET /api/host/workspace/read` |
| `petard_workspace_write` | `POST /api/host/workspace/write` |

`petard_host_attach` and `petard_host_detach` call human-only routes (#778), and this bridge does not sign requests. They get `401 human_signature_required`, or `401 human_key_not_configured` when the stack has no `PETARD_HUMAN_PUBKEY`. To stop a turn, use the desktop app's run controls. The other tools work without an attach: once a project exists, `petard_chat` starts a turn on its own.

The surface has no authentication beyond loopback. Never point `--base-url` at a host that is not loopback.
