# petard

**Agent-native IDE — session shell + live operations board (L0–L3, I0/H0/H2, I1/I2).**

An AI agent controls live process(es) inside a Docker sandbox via MCP. Humans start from a **session shell** (attach the petard host agent, create a project), then watch an airport-style **operations board** while tools run: each strip shows the op id, tool, target pid, route summary, live duration, pressed/released, stop_reason, and links into `project` / IR artifacts. Selecting a strip opens the **companion** pane: IR subgraph for that flight, ATC instructions, and a projection/diff peek. L3 adds **target filters** for concurrent debuggees and **replay** over the flight event log. Agent chat is a side pane (not the center).

Product name: **petard**. Private repo: `guzino/petard`.

---

## One command (dogfood)

```bash
docker compose up --build
```

Open the **session shell**:

**http://127.0.0.1:7410/**

1. Click **Set up / Attach AI host agent** — `petard-host` runs a stub MCP turn against control `:7400` (attach always uses the offline stub).
2. When the host chip shows ready, click **New project** and choose:
   - **Agent chat** — board + side chat pane; messages run a host turn (stub by default, or a real model tool loop when H2 env is set).
   - **Repo upload** — choose a zip (small) or place one under `workspace/uploads/` and paste `uploads/your.zip`; extracts into `/workspace/projects/<id>/`.
   - **GitHub link** — paste `https://github.com/org/repo.git`; shallow-clones into `/workspace/projects/<id>/`. Private repos: `https://USER:TOKEN@github.com/guzino/petard.git`.
3. Board chrome shows host status + project name + mount status (`ready` / `failed`). Session returns to the shell.

Dogfood this repo into the sandbox (private — needs a PAT with `contents:read`):

```bash
# In the shell chooser: GitHub link →
# https://USER:TOKEN@github.com/guzino/petard.git
```

Direct board URL: **http://127.0.0.1:7410/board**

MCP remains on **localhost:7400**. Host APIs are on loopback `:7420` and proxied as `/api/host/*`, `/api/project`, `/api/chat`, `/api/host/workspace/*`. Projection still lands in `review/`.

**Cursor → petard-host bridge (B0–B4):** stdio MCP `examples/petard_mcp.py` drives attach / project / chat / workspace FS through `:7410`. Docs: [docs/host-surface-api.md](docs/host-surface-api.md), [docs/cursor-mcp-petard-host.md](docs/cursor-mcp-petard-host.md), [docs/dogfood-mcp-drive.md](docs/dogfood-mcp-drive.md).

**Sandbox toolchains (T0–T5):** read-only root, builds under `/workspace`; profiles `c-gnu` / `python3` / `node22` / `rust-stable`; host tools `exec_build` / `run_binary`. Docs: [docs/sandbox-toolchains.md](docs/sandbox-toolchains.md).

Smoke:

```bash
python examples/smoke_host_shell.py
python examples/smoke_i1_project.py
python examples/smoke_i2_mount.py
python examples/smoke_h2_provider.py
python examples/smoke_petard_mcp_drive.py
python examples/smoke_workspace_fs.py
python examples/smoke_model_workspace_tools.py
python examples/smoke_toolchain_c.py
python examples/smoke_live_surface.py
python examples/smoke_l1_surface.py
python examples/smoke_l2_surface.py
python examples/smoke_l3_surface.py
python examples/smoke_replay_scrub.py
```

### Host process (H0/H2 + I1/I2)

`petard-host` mirrors the control tool surface over MCP, owns a session/project, mounts workspaces, and exposes:

| Method | Path | Role |
|--------|------|------|
| GET | `/status` (`/api/host/status`) | status, session, project, chat, provider, last_error |
| POST | `/start` | stub attach turn (launch / get_regs / project / reset) |
| POST | `/stop` | cancel in-flight turn |
| POST | `/project` (`/api/project`) | create + mount `{name, kind, source?, zip_base64?}` → `ready`/`failed` |
| GET | `/project` | current project |
| POST | `/chat` (`/api/chat`) | chat message → stub turn or model tool loop (kind=chat) |

Projects land under **`/workspace/projects/<id>/`** (Docker volume `./workspace`). Markers also update `.petard/project.json` and `PROJECT.md` at the workspace root. Model turns inject a host **system playbook** (`provider::system_prompt`): identity as a live debugger IDE host (not a general chatbot), mission to find/fix via live state + `project` evidence, tool capabilities, and a preferred inspect → live patch → verify → workspace_write → `project` loop.

#### Real model provider (H2 dogfood)

Default is **stub** (no network, CI-safe). For a live OpenAI-compatible chat completions loop:

1. Copy `.env.example` → `.env` (gitignored).
2. Set:

```text
PETARD_MODEL_PROVIDER=openai
PETARD_MODEL_API_KEY=sk-...
# optional: PETARD_MODEL_BASE_URL=https://api.openai.com/v1
# optional: PETARD_MODEL=gpt-4o-mini

# xAI (Grok) — same OpenAI-compatible HTTP path; default base https://api.x.ai/v1
# PETARD_MODEL_PROVIDER=xai
# PETARD_MODEL_API_KEY=...
# PETARD_MODEL=grok-4
# PETARD_MODEL_FAST=grok-4-fast-non-reasoning

# OpenRouter — same path; default base https://openrouter.ai/api/v1
# PETARD_MODEL_PROVIDER=openrouter
# PETARD_MODEL_API_KEY=...   # or OPENROUTER_API_KEY
# PETARD_MODEL=anthropic/claude-opus-4.5
```

`OPENAI_API_KEY` / `XAI_API_KEY` / `OPENROUTER_API_KEY` are also accepted if `PETARD_MODEL_API_KEY` is empty. `PETARD_MODEL_NAME` is an alias for `PETARD_MODEL`. Never commit `.env` or paste keys into the repo.

3. `docker compose up --build` (Compose substitutes vars from `.env` into the container).
4. Attach → New project → Agent chat → send a message. Board strips show real tool ops; `/api/host/status` reports `provider=openai` and `provider_ready=true`.

`python examples/smoke_h2_provider.py` always checks the stub path; the live path runs only when the running host is `provider_ready`.

Compose entrypoint starts control + host together. Manual host:

```bash
petard-host --control 127.0.0.1:7400 --bind 127.0.0.1:7420 --workspace /workspace
```

---

## Attach a Cursor agent (optional MCP path)

The board still lights up from any MCP client — including a Cursor agent — if you prefer that over petard-host.

1. Keep `docker compose up --build` running.
2. Open **http://127.0.0.1:7410/board** (or Attach from the shell).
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
| `7410` | Session shell + board HTTP + WebSocket (`/`, `/board`, `/api/host/*`) |
| `7420` | petard-host attach API (loopback inside the container; use surface proxy) |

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
