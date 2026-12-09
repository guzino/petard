# Dogfood: drive petard from Project agents (B3)

How the Software Engineer (or any Cursor agent on MAS-1) validates in-IDE development **through petard-host**, without relying only on hand chat in the Petard desktop app.

## Prerequisites

1. `docker compose up --build` in `C:\Users\Public\repos\petard`
2. Optional live model: gitignored `.env` with `PETARD_MODEL_PROVIDER=xai|openai|openrouter|gemini` + key (see `.env.example`)
3. Cursor MCP config includes **petard-host** ([cursor-mcp-petard-host.md](cursor-mcp-petard-host.md))
4. Optional: run the Petard desktop app (`cargo run -p petard-ui --release`) if a human wants to watch the Debugger Console, IR Graph, or Human Review (not required for the drive path)

## Drive path (MCP)

1. `petard_host_status` - confirm `status` idle/ok; note `provider` / `provider_ready`
2. No attach step: `petard_host_attach` (`POST /api/host/start`, a stub turn) is a human-only route that must be signed by the desktop app (#778), so this unsigned bridge gets `401`. The chat turn in step 4 connects to the debugger on its own.
3. `petard_project_create` with `kind=chat`, `name=dogfood-…`
4. `petard_chat` with a fixed prompt, e.g. `Reset, launch /usr/local/bin/hello, get_regs, project.`
5. `petard_events_recent` - assert new `op_started` / `op_ended` rows
6. For file proof (B4): `petard_workspace_write` → `petard_workspace_read` → `petard_workspace_list`

Offline CI/script equivalent: `python examples/smoke_petard_mcp_drive.py` (B2) and `python examples/smoke_workspace_fs.py` (B4). They sign the attach with a test key when `PETARD_TEST_HUMAN_KEY` is set and the stack trusts its public key, and skip it otherwise (see `examples/_human_sign.py`).

## What success looks like

- `/events/recent` gains ops from host tool calls without opening Cursor's control MCP bridge
- The Agents chat pane in the desktop app (if open) shows the same turn the agent drove
- Workspace tools only see `/workspace/projects/<id>/` for the active project
- Model chat can call `workspace_list` / `workspace_read` / `workspace_write` (host tool list); those ops also reach the event feed via `/events/host_op`

## Out of scope

Replacing petard-host's model loop with Cursor's; Firecracker; non-loopback host exposure.
