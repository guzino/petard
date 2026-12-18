# Multi-agent chat: coordinator and exclusive debugger lease

This is the design record for multi-agent chat. It is implemented. The code is the reference for names and details: `crates/host/src/multiagent.rs` (roles, orchestration tools, leases) and `crates/control/src/mcp.rs` (server-side lease check).

`POST /api/debug/lease` needs the host token (`X-Petard-Host-Token`). `GET /api/debug/lease` is read-only and open, like `GET /api/memory/targets`, so `petard-ui` can show the lease without holding `PETARD_HOST_TOKEN`.

## Goals and invariants

Multi-agent chat runs investigation, implementation and verification in parallel. It must not make live debugging nondeterministic or weaken Human Review.

### Invariants

1. **Exclusive Debugger Lease (Single Debugger Owner):** At most **one** agent in a session may hold debugger access at any time. No two agents can concurrently drive ptrace, mutate registers/memory, plant breakpoints, or race on stop states.
2. **Defense-in-Depth Enforcement:** The single-debugger invariant is enforced in three places:
   - LLM tool-schema exposure in `petard-host` (non-owners never see debugger tools),
   - `petard-host` dispatcher and lease manager, and
   - `petard-control` MCP execution (`call_tool_with_meta`) keyed on `_meta.agent_id` against a host-only lease table.
3. **Single Revision Authority (`project`):** Only the **Coordinator** calls `project` after aggregating worker results and evidence node IDs, so Human Review always sees one coherent frozen revision rather than competing diffs.
4. **Human Gates Stay HTTP-Only:** Approve, Reject, Export, Constraint retirement, and Snapshot restore remain strictly human HTTP actions (`:7410`), never MCP tools for any agent (Coordinator or worker).
5. **Backward Compatibility:** Existing single-agent chat turns (`agent_id = "primary"`), wire DTOs, and stub/live tests continue to work with zero breaking changes.

## Agent topology and role permissions

The topology is flat: one Coordinator and its specialist workers. Workers spawn no agents.

```text
                       Human (Chat + Bottom Bar + Human Review)
                                        |
                                        v
                        +-------------------------------+
                        |   Coordinator ("primary")     |
                        | - Plans & delegates tasks     |
                        | - Reads workspace / IR / docs |
                        | - Owns Debugger & Write leases|
                        | - Aggregates evidence         |
                        | - Sole caller of `project`    |
                        +---------------+---------------+
                                        |
          +-----------------------------+-----------------------------+
          |                             |                             |
          v                             v                             v
+-------------------+       +-----------------------+       +-------------------+
| Debugger Worker   |       | Researcher Worker(s)  |       | Editor / Verifier |
| (max 1 active)    |       | (parallel, read-only) |       | (1 writer at once)|
| HOLDS DEBUG LEASE |       | NO debugger tools     |       | NO debugger tools |
| - ptrace/mem/regs |       | - workspace_read/list |       | - workspace_patch |
| - breakpoints     |       | - facts_read          |       | - exec_build/test |
| - live proof      |       | - web/github_read     |       | - run_binary      |
| - record_trace    |       | - snapshot_ir (RO)    |       | - record_test     |
+-------------------+       +-----------------------+       +-------------------+
```

### Role capability matrix

| Role | Max Concurrent | Debugger Lease Eligible | Allowed Tool Classes | Cannot Call |
|------|----------------|-------------------------|----------------------|-------------|
| `coordinator` (`primary`) | 1 (always exists) | Yes (default holder when solo; can delegate to `debugger`) | Orchestration (`spawn_agent`, `wait_agents`, `cancel_agent`, `handoff_debugger_lease`), workspace RO, IR/constraints RO, `apply_constraint`, `project` (+ debugger/write tools if acting solo without workers) | Never spawns nested coordinators |
| `debugger` | **1** | **Yes (exclusive)** | All ptrace/debug tools (`launch`, `attach`, `stop`, `detach`, `reset`, `continue`, `step`, `step_over`, `select_target`, `set_breakpoint`, `remove_breakpoint`, `breakpoint_limits`, `read_memory`, `write_memory`, `get_regs`, `set_regs`, `maps`, `evaluate`, `runtime_info`), `workspace_read`/`list`, `exec_build`, `run_binary`, `record_trace`, `apply_constraint`, `snapshot_ir` | `project`, `spawn_agent`, `workspace_write`/`workspace_patch` (unless explicitly promoted by Coordinator after lease handoff/completion) |
| `researcher` | N (default cap: 3) | **No** | `workspace_list`, `workspace_read`, `facts_read`, `web_fetch`, `github_read`, `snapshot_ir`, `snapshot_ir_delta`, `list_memory_guards`, `list_targets`, `list_snapshots` | All ptrace/debugger tools, `workspace_write`/`patch`, `terminal`, `project`, `apply_constraint` |
| `editor` | **1** (workspace write lock) | **No** | `workspace_list`, `workspace_read`, `workspace_patch`, `workspace_write`, `facts_read`, `exec_build`, `exec_test`, `run_binary`, `terminal`, `record_test`, `snapshot_ir` | All ptrace/debugger tools, `project` |
| `verifier` | 1 (or serialized on build/test) | **No** | `workspace_list`, `workspace_read`, `exec_build`, `exec_test`, `run_binary`, `terminal` (test-scoped), `record_test`, `snapshot_ir`, `list_memory_guards` | All ptrace/debugger tools, `workspace_write`/`patch`, `project` |

### Why every live ptrace tool, reads included, needs the debugger lease

Even read-only ptrace calls (`read_memory`, `get_regs`, `maps`, `evaluate`) execute on `petard-control`'s single `tracer` thread and assume a consistent stopped target state (`epoch` / `write_seq`). If a Researcher called `read_memory` while the Debugger was stepping or running `continue`, it would either fail with `409`/ptrace errors or race on stop boundaries.

Instead:
- **Live ptrace tools** -> strictly gated by the **Debugger Lease**.
- **Lock-free cached views** (`snapshot_ir`, `snapshot_ir_delta`, `list_memory_guards`, `list_targets`, and memory ledger summaries) -> safely readable by non-debugger workers without touching ptrace.
- If a non-debugger worker needs fresh live memory/register evidence, it reports the question to the Coordinator, which asks the Debugger worker.

## Exclusive debugger lease

### Tools covered by the debugger lease

Defined as a single shared constant list (mirrored in `petard-host` and `petard-control`):

- **Process lifecycle:** `launch`, `attach`, `stop`, `detach`, `reset`, `select_target`
- **Execution control:** `continue`, `step`, `step_over`
- **Breakpoints:** `set_breakpoint`, `remove_breakpoint`, `breakpoint_limits`
- **Live state & memory:** `get_regs`, `set_regs`, `read_memory`, `write_memory`, `maps`, `evaluate`, `runtime_info`
- **Process-coupled state:** `list_threads` (under the lease, so a task list never races a stop and shows a stale PID)

### Lease state machine

```rust
pub struct DebuggerLease {
    pub holder_agent_id: String,
    pub lease_epoch: u64,
    pub acquired_at_ms: u64,
    pub in_flight_tool: Option<String>,
}
```

Rules:
1. **Default state:** When a turn begins, the Coordinator (`"primary"`) holds the lease implicitly if no `debugger` worker is active.
2. **Delegation (`spawn_agent` with `role: "debugger"` or `handoff_debugger_lease`):**
   - Succeeds **only** if `in_flight_tool.is_none()` (no debugger op is currently executing).
   - Increments `lease_epoch`, updates `holder_agent_id = worker_id`, and syncs the lease to `petard-control` via host-only `POST /api/debug/lease` (`X-Petard-Host-Token` guarded) **before** the worker's first round starts.
   - While delegated, the Coordinator itself is blocked from calling debugger tools until the Debugger worker completes, is cancelled, or explicitly yields the lease back.
3. **Automatic return on exit/cancel/error:**
   - When the `debugger` worker exits (success, error, budget exhaustion, or cancellation), a `Drop`/finally guard in `petard-host` returns the lease to `"primary"` (incrementing `lease_epoch` and notifying `petard-control`).
   - If the worker was cancelled mid-`continue`, `petard-host` invokes existing `POST /api/debug/interrupt` so the target is cleanly stopped before releasing the lease.
4. **Server-side enforcement in `petard-control` (`crates/control/src/mcp.rs`):**
   - `AppState` stores `debugger_lease: Option<DebuggerLease>`.
   - In `call_tool_with_meta`, if `is_debugger_tool(&name)`:
     - When a lease is active and `meta.agent_id.as_deref() != Some(lease.holder_agent_id.as_str())` (and `meta.actor != "human"`):
     - Immediately return structured error:
       ```json
       {
         "ok": false,
         "error": "debugger_lease_denied",
         "tool": "write_memory",
         "caller_agent_id": "editor-1",
         "lease_holder": "debugger-1",
         "lease_epoch": 3
       }
       ```
     - Emit `op_ended` with `status: "error"` and `agent_id` for full auditability in Console/IR.
   - Human-only routes (`/api/memory/*`, `/api/debug/interrupt`, `/api/debug/reset`) are unaffected so the human always retains override control.

### Workspace write lease

Alongside the Debugger Lease, `HostState` maintains a lightweight `WorkspaceWriteLease`:
- Only **one** agent may hold `workspace_write` / `workspace_patch` rights at a time (either the Coordinator or one `editor` worker).
- Read-only `researcher` workers run concurrently while `debugger` inspects live state or `editor` patches code.
- If `debugger` proves a live fix via `write_memory`, the Coordinator receives the proof + IR evidence IDs, hands the promotion task to `editor` (or promotes directly), runs `verifier` (`exec_build` / `run_binary` / `exec_test`), and then calls `project` with all collected `evidence_node_ids`.

## Edge cases and failure modes

| Failure Mode | Mitigation |
|--------------|------------|
| Debugger worker panics, times out, or hits round cap while holding lease | RAII lease guard in worker task calls `POST /api/debug/interrupt` (if mid-run) and returns lease to `"primary"` with incremented `lease_epoch`. |
| Coordinator tries to spawn two `debugger` workers in parallel | Host rejects second `spawn_agent` with `debugger_lease_held`, naming the holder. The Coordinator waits for the active debugger or cancels it. |
| Researcher tries to call a debugger tool via prompt injection or hallucination | Tool is absent from Researcher's schema, rejected in host dispatcher, AND rejected server-side by `petard-control` `call_tool_with_meta`. |
| Debugger leaves a live target stopped with modified memory before Editor promotes | Debugger's `AgentReport` includes `debugger_state` + IR evidence IDs; Coordinator triggers `editor` promotion (`workspace_patch`), then `verifier` (`exec_build` + `run_binary`), then `project`. |
| Human clicks **Stop** or **Reset** while 3 workers are running | Root `CancellationToken` aborts Coordinator + all workers; `POST /api/debug/reset` (if Reset) tears down target; all leases reset before `status` returns to `idle`. |
| Human adds a new memory guard constraint mid-turn | `constraints_hash` bump triggers prompt injection into Coordinator and every active worker at their next round boundary; Debugger's next `write_memory` evaluates the updated guard in `MemoryPreview`. |
| Two workers trigger `MutationGate` simultaneously | FIFO `gate_queue` serializes human approval one card at a time; each card explicitly identifies `agent_id` and `role`. |
| Worker runaway token spend | Coordinator enforces global turn round cap, per-worker round cap, max concurrent workers (`<= 4`), and defaults read-only researchers to `fast_model`. |
