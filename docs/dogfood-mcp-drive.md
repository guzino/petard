# Drive Petard from an MCP client

This procedure checks a Petard stack end to end through petard-host's MCP bridge, without typing in the desktop app.

## Prerequisites

1. Start the sandbox with `docker compose up --build` in your checkout.
2. Optional: for a live model, set `PETARD_MODEL_PROVIDER` (`xai`, `openai`, `openrouter` or `gemini`) and a key in `.env`. See `.env.example`.
3. Add the **petard-host** server to your MCP client ([cursor-mcp-petard-host.md](cursor-mcp-petard-host.md)).
4. Optional: run the desktop app (`cargo run -p petard-ui --release`) to watch the Debugger Console, the IR Graph and Human Review. The procedure does not need it.

## Procedure

1. Call `petard_host_status`. Check that `status` is idle or ok, and note `provider` and `provider_ready`.
2. Skip `petard_host_attach`. It calls `POST /api/host/start`, a human-only route that the desktop app must sign (#778), so this unsigned bridge gets `401`. The chat turn in step 4 connects to the debugger on its own.
3. Call `petard_project_create` with `kind=chat` and a name such as `dogfood-1`.
4. Call `petard_chat` with a fixed prompt, for example `Reset, launch /usr/local/bin/hello, get_regs, project.`
5. Call `petard_events_recent`, and check for new `op_started` and `op_ended` rows.
6. To check the workspace tools, call `petard_workspace_write`, then `petard_workspace_read` and `petard_workspace_list`.

`python examples/smoke_petard_mcp_drive.py` and `python examples/smoke_workspace_fs.py` run the same checks as scripts. They sign the attach with a test key when `PETARD_TEST_HUMAN_KEY` is set and the stack trusts its public key, and skip it otherwise (see `examples/_human_sign.py`).

## Expected result

- `/events/recent` has ops from the host's tool calls, without Cursor's control MCP bridge.
- If the desktop app is open, its Agents page shows the same turn.
- The workspace tools see only `/workspace/projects/<id>/` of the active project.
- A model turn can call `workspace_list`, `workspace_read` and `workspace_write`. Those ops also reach the event feed through `/events/host_op`.
