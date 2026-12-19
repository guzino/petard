# Architecture

Petard is a native desktop app and a Linux sandbox. The app is where you direct the work and review it. The sandbox is where the agent, the debugger and the target process run.

```text
 Petard desktop app (crates/ui, petard-ui)            Docker sandbox (ghcr.io/guzino/petard-control)
 +-------------------------------------+        +-------------------------------------------+
 | Agents & Chat | Memory Inspector    |  HTTP  | petard-control                            |
 | Semantic IR Graph | Console         | <----> |   :7410 surface API (HTTP + WS)           |
 | Projected Diffs & Human Review      |   WS   |   :7400 MCP JSON-RPC (debugger, IR, ...)  |
 +-------------------------------------+        |   ptrace, memory, IR, review, snapshots   |
                                                | petard-host (loopback :7420)              |
 Cursor / any MCP client --- :7400 ---------->  |   projects, toolchains, model tool loop,  |
                                                |   run control & mutation gate, review     |
                                                +-------------------------------------------+
                                                   ./workspace -> /workspace   ./review -> /review
```

- **Petard desktop app** (`crates/ui`, binary `petard-ui`, egui). The only human UI. The left nav has five pages:
  - **Agents**: the chat stream, tool timeline, inline Mutation Gate, follow-up queue, mid-turn steer and Context Chips.
  - **Memory**: the live `/proc/<pid>/maps` rail, a hex and ASCII view, registers, stack and eval, the op byte ledger and Memory Guards.
  - **IR Graph**: the live Semantic IR from `GET /api/ir`.
  - **Facts**: the workspace's guidelines, rules, commands and skills, agents, docs and tools.
  - **Console**: the Debugger Console, fed from `/ws`.

  The **Human Review** pane docks beside every page.
- **`petard-control`** (`crates/control`). MCP server on `:7400` with the debugger, memory, IR, `project`, `record_test`, constraint, and snapshot tools. Surface on `:7410` serves the JSON/WS API the app uses: IR, review, constraints, snapshots, the live op feed, `/review/*` files, and proxies to the host. It serves no HTML.
- **`petard-common`** (`crates/common`). The code control, host and the app share byte for byte: signed human-only requests, the sandbox command environment and op event text redaction.
- **`petard-host`** (`crates/host`). Runs in the same container on loopback `:7420`. Mounts projects under `/workspace/projects/<id>/`, runs build toolchains, drives the model tool loop (offline stub or an OpenAI-compatible provider), injects active constraints into the system prompt, and turns review decisions into revision turns.

## Projected Diffs and Human Review

1. While the agent edits project files, the host notifies control (`/api/review/touch`) and Human Review shows a live **Evolving** diff.
2. The agent calls MCP `project` to freeze the working tree as a **Proposed** revision. The revision carries its rationale, the debugger ops and IR nodes behind it, tests recorded with `record_test` (stamped with revision + tree hash, so older results show as stale), and the active constraints.
3. You review cumulative or since-last-revision diffs (word-level highlights, folded context, IR tab), then:
   - **Reject** with a note and an optional contract/intent rule. The host starts a revision turn with that feedback.
   - **Approve**. Refused with `409` if the revision is not the latest or the files changed since it was frozen.
   - **Export** the approved revision. The human-only Export is the only way an approved revision leaves Petard: Petard holds no VCS write credentials and cannot push.

Approve, reject, export, constraint retirement, and workspace snapshot restore are HTTP-only. The agent has no MCP tool for any of them; MCP `restore_snapshot` rolls back the IR only and never touches files on disk. API: [docs/host-surface-api.md](host-surface-api.md).

## Ports

| Port | Role |
|------|------|
| `7400` | MCP JSON-RPC (newline-delimited) |
| `7410` | Surface HTTP + WebSocket API (`/api/ir`, `/api/review*`, `/api/constraints`, `/api/snapshots`, `/api/host/*`, `/ws`, `/review/*`) |
| `7420` | petard-host API (loopback inside the container; use the surface proxy) |
