# Dogfood: drive petard from Project agents (B3)

How the Software Engineer (or any Cursor agent on MAS-1) validates in-IDE development **through petard-host**, without relying only on hand chat in the browser.

## Prerequisites

1. `docker compose up --build` in `C:\Users\Public\repos\petard`
2. Optional live model: gitignored `.env` with `PETARD_MODEL_PROVIDER=xai|openai|openrouter` + key (see `.env.example`)
3. Cursor MCP config includes **petard-host** ([cursor-mcp-petard-host.md](cursor-mcp-petard-host.md))
4. Open **http://127.0.0.1:7410/board** only if a human wants to watch strips (not required for the drive path)

## Drive path (MCP)

1. `petard_host_status` — confirm `status` idle/ok; note `provider` / `provider_ready`
2. `petard_host_attach` — stub attach turn; wait until status idle; board gets first ops
3. `petard_project_create` with `kind=chat`, `name=dogfood-…`
4. `petard_chat` with a fixed prompt, e.g. `Reset, launch /usr/local/bin/hello, get_regs, project.`
5. `petard_events_recent` — assert new `op_started` / `op_ended` rows
6. For file proof (B4): `petard_workspace_write` → `petard_workspace_read` → `petard_workspace_list`

Offline CI/script equivalent: `python examples/smoke_petard_mcp_drive.py` (B2) and `python examples/smoke_workspace_fs.py` (B4).

## What success looks like

- Board strips move from host tool calls without opening Cursor’s control MCP bridge
- Chat pane (if open) shows the same turn the agent drove
- Workspace tools only see `/workspace/projects/<id>/` for the active project
- Model chat can call `workspace_list` / `workspace_read` / `workspace_write` (host tool list); those ops also appear on the board via `/events/host_op`

## Out of scope

Replacing petard-host’s model loop with Cursor’s; Firecracker; non-loopback host exposure.
