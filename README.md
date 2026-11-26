# petard

**Agent-native IDE — live operations board (L0–L3).**

An AI agent controls live process(es) inside a Docker sandbox via MCP. Humans watch an airport-style **operations board** while tools run: each strip shows the op id, tool, target pid, route summary, live duration, pressed/released, stop_reason, and links into `project` / IR artifacts. Selecting a strip opens the **companion** pane: IR subgraph for that flight, ATC instructions, and a projection/diff peek. L3 adds **target filters** for concurrent debuggees and **replay** over the flight event log.

Product name: **petard**. Private repo: `guzino/petard`.

---

## One command

```bash
docker compose up --build
```

Then open the live board:

**http://127.0.0.1:7410/**

MCP remains on **localhost:7400**. Projection still lands in `review/` (including `dashboard.html` after `project`).

Smoke the surface:

```bash
python examples/smoke_live_surface.py
python examples/smoke_l1_surface.py
python examples/smoke_l2_surface.py
python examples/smoke_l3_surface.py
python examples/smoke_replay_scrub.py
```

---

## Attach a Cursor agent (demo path)

The board lights up from any MCP client that calls petard tools — including a Cursor agent.

1. Keep `docker compose up --build` running.
2. Open **http://127.0.0.1:7410/** in a browser.
3. Point Cursor MCP at petard via the **stdio bridge** (not `agent_loop.py` — that is a scripted demo client):

```bash
python examples/mcp_stdio_bridge.py --host 127.0.0.1 --port 7400
```

Optional scripted demo (fills the board without Cursor):

```bash
python examples/agent_loop.py
```

### Cursor MCP config sketch

Cursor expects stdio MCP servers. Use `mcp_stdio_bridge.py` to speak Content-Length framing on stdio and NDJSON on TCP `:7400`:

```json
{
  "mcpServers": {
    "petard": {
      "command": "python",
      "args": [
        "C:/Users/Public/repos/petard/examples/mcp_stdio_bridge.py",
        "--host",
        "127.0.0.1",
        "--port",
        "7400"
      ]
    }
  }
}
```

Each Cursor `tools/call` hits the same control process the board watches. Strips show pid / stop_reason; BP and continue feed the press timeline; `project` adds links to `/review/dashboard.html` on the board host (`:7410`).

### Replay (flight scrubber)

1. Run some tools (or a smoke / `agent_loop`) so the board has strips.
2. Drag the **Replay** slider — each tick is an `op_started` / `op_ended` flight mark (not every WS noise event). The board rebuilds to that point in history.
3. Release the pointer to settle the companion pane (companion is deferred while dragging so the UI does not flicker).
4. Click **Live** to jump back to the live tail and resume following new ops.

While Replay is active, new live events are logged but not applied until you return to Live.

---

## Ports

| Port | Role |
|------|------|
| `7400` | MCP JSON-RPC (newline-delimited) |
| `7410` | Live board HTTP + WebSocket |

---

## Tool surface

Debugger/IR tools from Phases 0-4 still apply (`launch`, breakpoints, `evaluate`, `project`, ...). Schemas: [docs/tools.md](docs/tools.md). Isolation: [docs/isolation.md](docs/isolation.md).

---

## Windows notes

Linux-in-container, x86_64-only. MCP and the board are unauthenticated on the published ports.

---

## Success check

1. Compose is healthy; logs show MCP on `7400` and surface on `7410`.
2. Browser shows **petard** and an empty board, then strips while `smoke_live_surface.py` or a Cursor agent runs.
3. Host stays outside the ptrace boundary.

---

## License

Apache-2.0. See [LICENSE](LICENSE).
