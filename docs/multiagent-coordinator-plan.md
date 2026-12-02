# Multi-Agent Chat with Coordinator and Exclusive Debugger Lease

Status: **Implemented (v1 core) + follow-ups (`message_agent`, gate queue prioritization, Run settings toggles)**

> Note on `/api/debug/lease`: `POST /api/debug/lease` is host-token gated (`X-Petard-Host-Token`); `GET /api/debug/lease` is intentionally read-only (like `GET /api/memory/targets`) so `petard-ui` can inspect lease state without holding `PETARD_HOST_TOKEN`.

## 1. Goals & Core Invariants

Petard is an agent-native live debugging environment where runtime state, ptrace control, memory guards, Semantic IR causality, and frozen Human Review revisions are first-class primitives. Adding multi-agent orchestration to chat must **amplify** parallel investigation, implementation, and verification without ever compromising live debugging determinism or Human Review accountability.

### Non-negotiable invariants

1. **Exclusive Debugger Lease (Single Debugger Owner):** At most **one** agent in a session may hold debugger access at any time. No two agents can concurrently drive ptrace, mutate registers/memory, plant breakpoints, or race on stop states.
2. **Defense-in-Depth Enforcement:** The single-debugger invariant is enforced in three places:
   - LLM tool-schema exposure in `petard-host` (non-owners never see debugger tools),
   - `petard-host` dispatcher and lease manager, and
   - `petard-control` MCP execution (`call_tool_with_meta`) keyed on `_meta.agent_id` against a host-only lease table.
3. **Single Revision Authority (`project`):** Only the **Coordinator** calls `project` after aggregating worker results and evidence node IDs, so Human Review always sees one coherent frozen revision rather than competing diffs.
4. **Human Gates Stay HTTP-Only:** Approve, Reject, Commit / Create PR, Constraint retirement, and Snapshot restore remain strictly human HTTP actions (`:7410`), never MCP tools for any agent (Coordinator or worker).
5. **Backward Compatibility:** Existing single-agent chat turns (`agent_id = "primary"`), wire DTOs, and stub/live tests continue to work with zero breaking changes.

---

## 2. Current Codebase Baseline (What Already Exists)

Petard already has several multi-agent building blocks wired in:

- **`crates/host/src/main.rs`:**
  - `ChatMessage` already carries `session_id: String` and `agent_id: String` (default `"primary"`).
  - `validate_agent_id()` already parses `agent_id` on `POST /chat` and `POST /chat/steer` (currently rejecting anything other than `"primary"` with `400 unsupported_agent_id`).
  - `publish_chat_state()` already emits `{ rev, turn_id, session_id, agent_id }`.
- **`crates/control/src/memory/ledger.rs` & `crates/control/src/mcp.rs`:**
  - `OpMeta::from_meta_value()` already extracts `_meta.agent_id`, `_meta.turn_id`, and `_meta.call_id` on every MCP `tools/call` and stamps `MemoryOp` ledger entries and IR memory-op nodes with `agent_id`.
  - *Gap to fix in Phase 0:* `mcp_call_meta()` in `crates/host/src/turn.rs` currently passes `st.session_id` into `_meta.agent_id` instead of the logical `agent_id`. It should send both `agent_id` (e.g. `"debugger-1"`) and `session_id`.
- **`crates/ui/src/chat/client.rs`:**
  - `ChatMessage` already deserializes `session_id` and `agent_id` leniently (`PRIMARY_ID = "primary"`).
- **`crates/host/src/run_control.rs`:**
  - Tool classification (`classify(tool)`) already cleanly categorizes tools into `observe`, `execute`, `lifecycle`, `breakpoints`, `mutate-live`, `mutate-source`, `verify`, `knowledge`, and `propose`.

---

## 3. Agent Topology & Role Permissions

Use a **flat, 1-level Coordinator + Specialist Worker** topology (no recursive sub-sub-agent spawning in v1).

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
| `coordinator` (`primary`) | 1 (always exists) | Yes (default holder when solo; can delegate to `debugger`) | Orchestration (`spawn_agent`, `wait_agents`, `message_agent`, `cancel_agent`, `handoff_debugger_lease`), workspace RO, IR/constraints RO, `apply_constraint`, `project` (+ debugger/write tools if acting solo without workers) | Never spawns nested coordinators |
| `debugger` | **1** | **Yes (exclusive)** | All ptrace/debug tools (`launch`, `attach`, `stop`, `detach`, `reset`, `continue`, `step`, `step_over`, `select_target`, `set_breakpoint`, `remove_breakpoint`, `breakpoint_limits`, `read_memory`, `write_memory`, `get_regs`, `set_regs`, `maps`, `evaluate`, `runtime_info`), `workspace_read`/`list`, `exec_build`, `run_binary`, `record_trace`, `apply_constraint`, `snapshot_ir` | `project`, `spawn_agent`, `workspace_write`/`workspace_patch` (unless explicitly promoted by Coordinator after lease handoff/completion) |
| `researcher` | N (default cap: 3) | **No** | `workspace_list`, `workspace_read`, `facts_read`, `web_fetch`, `github_read`, `snapshot_ir`, `snapshot_ir_delta`, `list_memory_guards`, `list_targets`, `list_snapshots` | All ptrace/debugger tools, `workspace_write`/`patch`, `terminal`, `project`, `apply_constraint` |
| `editor` | **1** (workspace write lock) | **No** | `workspace_list`, `workspace_read`, `workspace_patch`, `workspace_write`, `facts_read`, `exec_build`, `exec_test`, `run_binary`, `terminal`, `record_test`, `snapshot_ir` | All ptrace/debugger tools, `project` |
| `verifier` | 1 (or serialized on build/test) | **No** | `workspace_list`, `workspace_read`, `exec_build`, `exec_test`, `run_binary`, `terminal` (test-scoped), `record_test`, `snapshot_ir`, `list_memory_guards` | All ptrace/debugger tools, `workspace_write`/`patch`, `project` |

### Why ALL live ptrace tools (including reads) require the Debugger Lease

Even read-only ptrace calls (`read_memory`, `get_regs`, `maps`, `evaluate`) execute on `petard-control`'s single `tracer` thread and assume a consistent stopped target state (`epoch` / `write_seq`). If a Researcher called `read_memory` while the Debugger was stepping or running `continue`, it would either fail with `409`/ptrace errors or race on stop boundaries.

Instead:
- **Live ptrace tools** -> strictly gated by the **Debugger Lease**.
- **Lock-free cached views** (`snapshot_ir`, `snapshot_ir_delta`, `list_memory_guards`, `list_targets`, and memory ledger summaries) -> safely readable by non-debugger workers without touching ptrace.
- If a non-debugger worker needs fresh live memory/register evidence, it reports the question to the Coordinator, which asks the Debugger worker.

---

## 4. Exclusive Debugger Lease Design

### 4.1 Tool set covered by the Debugger Lease

Defined as a single shared constant list (mirrored in `petard-host` and `petard-control`):

- **Process lifecycle:** `launch`, `attach`, `stop`, `detach`, `reset`, `select_target`
- **Execution control:** `continue`, `step`, `step_over`
- **Breakpoints:** `set_breakpoint`, `remove_breakpoint`, `breakpoint_limits`
- **Live state & memory:** `get_regs`, `set_regs`, `read_memory`, `write_memory`, `maps`, `evaluate`, `runtime_info`
- **Process-coupled state:** `list_threads` (safe to classify under debugger lease or read-only; keeping ptrace/task inspection under the lease avoids stale-PID races)

### 4.2 Lease state machine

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

### 4.3 Workspace Write Lease (preventing edit conflicts)

Alongside the Debugger Lease, `HostState` maintains a lightweight `WorkspaceWriteLease`:
- Only **one** agent may hold `workspace_write` / `workspace_patch` rights at a time (either the Coordinator or one `editor` worker).
- Read-only `researcher` workers run concurrently while `debugger` inspects live state or `editor` patches code.
- If `debugger` proves a live fix via `write_memory`, the Coordinator receives the proof + IR evidence IDs, hands the promotion task to `editor` (or promotes directly), runs `verifier` (`exec_build` / `run_binary` / `exec_test`), and then calls `project` with all collected `evidence_node_ids`.

---

## 5. Constraints, Run Control & Human Review Integration

### 5.1 Constraints & Memory Guards

- **Injection into every worker:** When spawning any worker, `petard-host` injects the current active `ConstraintSet` (human `Contract` / `IntentNote` items + memory guards) into the worker's system prompt, identical to single-agent turns.
- **Guard refreshes mid-turn:** When a human adds/retires a constraint (`POST/DELETE /api/constraints`), the existing `constraints_hash` check invalidates and injects updated constraints into the **Coordinator AND all running workers** before their next model round.
- **Provenance:** `apply_constraint`, `record_trace`, `record_test`, and `MemoryOp` ledger entries record `agent_id` so the human can trace which worker created each artifact.

### 5.2 Run Control (`crates/host/src/run_control.rs`)

Keep the bottom bar and gate UX simple and non-chaotic:

- **Unified Gate Queue:** Replace the single `active_pause` slot with a FIFO `gate_queue: VecDeque<PendingGate>` where each `PendingGate` includes `agent_id`, `agent_role`, `pause_id`, `tool`, `args_detail`, and optional `MemoryPreview`.
  - At most one gate is presented to the human at a time (`active_pause = gate_queue.front()`).
  - Non-gated workers (e.g. a read-only `researcher`) can either continue read-only work under `MutationGate` mode, or pause cleanly under `ToolStep` / manual `Pause`.
  - Under `SemanticStep` / `MutationGate`, `debugger` `write_memory` and `editor` `workspace_patch` both surface cleanly in the inline Gate Card with an explicit agent pill (e.g. `debugger · write_memory 0x7fff...`).
- **Cascading Stop (`Shift+F5`):** Cancels a root `CancellationToken` shared by the Coordinator and all child workers, aborts in-flight HTTP/model/tool futures, drains `gate_queue`, applies the configured live-target stop policy (`Ask` / `Keep frozen` / `Kill`), and resets leases cleanly.
- **Steer (`Ctrl+Enter`):** Routes to `agent_id` (default `"primary"` Coordinator). The Coordinator receives the steer at its next round boundary and can call `message_agent` or `cancel_agent` to redirect workers.
- **Round & Token Budgets:**
  - Coordinator enforces a session/turn budget (`max_total_rounds`, `max_concurrent_workers`, per-worker `max_rounds` default e.g. `8`).
  - Read-only `researcher` workers can default to `fast_model` (`model_tier: "fast"`) when configured, keeping latency and token cost low.

### 5.3 Human Review (`project`)

- Workers **never** call `project`.
- Instead, each worker returns a structured `AgentReport`:
  ```json
  {
    "agent_id": "debugger-1",
    "role": "debugger",
    "status": "completed | failed | cancelled",
    "summary": "Confirmed off-by-one loop bound at 0x4011a8; patched 0x05->0x04 in memory and verified golden output.",
    "evidence_node_ids": ["memop:...", "trace:..."],
    "touched_files": [],
    "debugger_state": { "attached": true, "pid": 412, "stop": "sigtrap" },
    "usage": { "prompt_tokens": 4200, "completion_tokens": 610, "total_tokens": 4810 }
  }
  ```
- When the human rejects a revision mid-turn (`ReviewAction::InjectNextRound`), the feedback goes to the **Coordinator's** `turn_inbox` so the Coordinator decides whether to re-engage `debugger`, `editor`, or `verifier`.

---

## 6. Coordinator Orchestration Tools (Host-Local)

Exposed **only** to the Coordinator when multi-agent mode is enabled:

| Tool | Parameters | Behavior |
|------|-----------|----------|
| `spawn_agent` | `{ role: "debugger"\|"researcher"\|"editor"\|"verifier", task: string, files?: string[], max_rounds?: int, model_tier?: "primary"\|"fast" }` | Spawns a bounded tokio worker task. Fails with `debugger_lease_held` if `role == "debugger"` and another debugger is active; fails with `workspace_write_busy` if `role == "editor"` and another writer is active. Returns `{ agent_id, role, status: "running", holds_debugger_lease }`. |
| `wait_agents` | `{ agent_ids: string[], mode?: "all"\|"any", timeout_secs?: int }` | Suspends Coordinator until requested workers complete/fail (still responsive to human Stop/Steer!). Returns structured `AgentReport`s. |
| `message_agent` | `{ agent_id: string, text: string }` | Pushes a follow-up instruction into a running worker's inbox (drained before its next model round). |
| `cancel_agent` | `{ agent_id: string, reason?: string }` | Cancels a worker, interrupts debuggee if it held the debugger lease mid-run, and releases its leases. |

Note: For simple single-step questions or single-file fixes, the Coordinator system prompt explicitly instructs it to **work directly without spawning workers** (avoiding unnecessary overhead).

---

## 7. Wire Protocol & State Extensions

All additions are **additive and optional** so older UI/host/control builds stay compatible:

### 7.1 `petard-control` (`:7410`)

- **New host-only route (token-guarded via `X-Petard-Host-Token`):**
  - `POST /api/debug/lease` — `{ action: "acquire"|"release"|"transfer", agent_id: string, lease_epoch: u64 }` -> `200 { ok: true, lease: ... }` or `409 { ok: false, error: "debugger_lease_held", ... }`.
  - `GET /api/debug/lease` — read-only current lease state (included in `/ws` snapshot and `GET /api/memory/targets`).
- **Event bus (`crates/control/src/events.rs`):**
  - Add `#[serde(skip_serializing_if = "Option::is_none")] pub agent_id: Option<String>` to `OpStarted` and `OpEnded`.
  - Add `debugger_lease_changed` event on `/ws` (kept out of the `recent` op ring, like `agent_state`, so it never evicts projection evidence).

### 7.2 `petard-host` (`:7420`)

- **Extend `HostState`:**
  - `agents: BTreeMap<String, AgentRuntime>` (each holding per-agent `status`, `role`, `substate`, `cancel`, `inbox`, `handle`, `rounds`, `usage`, `active_tool`).
  - `debugger_lease: DebuggerLease` (authoritative host-side lease mirror synced to control).
  - `workspace_write_lease: Option<String>`.
- **Extend `ChatMessage` (backward-compatible optional fields):**
  - `agent_id` (already exists; `"primary"` for Coordinator, `"debugger-1"`, `"researcher-1"`, etc. for workers).
  - `agent_role: Option<String>` (`"coordinator" | "debugger" | "researcher" | "editor" | "verifier"`).
  - `parent_turn_id: Option<String>` (links worker sub-messages to the Coordinator's turn).
  - `delegation_id: Option<String>` (groups one spawned worker invocation into a single collapsible card).
- **Extend `GET /status` and `POST /events/agent_state`:**
  - Add `agents: [...]` summary array and `debugger_lease: { holder_agent_id, lease_epoch }`.
- **Update `validate_agent_id()`:**
  - Accept `"primary"` or any active agent ID in `st.agents` for `POST /chat/steer`; keep `POST /chat` anchored to `"primary"` (Coordinator).

---

## 8. Petard Desktop UI Plan (`crates/ui/src/chat/`, Islands-Compliant)

Follow `docs/design-guidelines.md` (recessed `#09090C` islands, chat control kit with 1 pt control borders, `#272045` selected pills, violet focus border, zero structural dividers):

1. **Thread Header (`crates/ui/src/chat/header.rs`):**
   - Next to the existing live-target pill (`pid:1234`), display a subtle debugger-lease indicator when delegated (e.g. `pid:1234 · debugger-1`) and an active-workers count pill (`2 workers`) while workers are running.
2. **Collapsible Worker Cards in Stream (`crates/ui/src/chat/stream.rs`):**
   - Coordinator messages render directly in the main thread as today.
   - Messages with `agent_id != "primary"` group by `delegation_id` into compact, borderless `#11151E` **Worker Run Cards** inline beneath the Coordinator's delegation step:
     - Header row: Role badge (`Debugger` with purple/cyan accent when holding the debugger lease, `Researcher`, `Editor`, `Verifier`), concise task summary, live status spinner / elapsed time / tool count, expand chevron.
     - Collapsed by default once finished (or showing live current tool while running) so multi-agent runs remain scannable.
     - Expanded view shows the worker's thinking, tool steps (with clickable links to Memory/IR/Console), and final `AgentReport`.
3. **Gate Card (`crates/ui/src/chat/gate_card.rs`):**
   - Show the requesting `agent_id` / role pill (e.g. `debugger-1 · write_memory`) and queue indicator (`1 of 2 pending`) when another worker is queued behind the active gate.
4. **Run Settings (`crates/ui/src/settings_modal.rs`):**
   - Under **Run**, add islands-styled controls using `shell::themed_toggle`, `shell::themed_stepper_i32`, and `shell::themed_segmented_control`:
     - `Multi-agent coordinator` (`Enabled` toggle; default off until Phase 2/3 stabilize, then opt-in or default on)
     - `Max concurrent workers` (`1..=4` stepper, default `2`)
     - `Researcher model tier` (`Fast` / `Primary` segmented control)

---

## 9. Phased Delivery Roadmap

### Phase 0 — Agent Attribution Plumbing (Small, Low-Risk)
- Fix `mcp_call_meta()` in `crates/host/src/turn.rs` to send logical `agent_id` (`"primary"` initially) + `session_id` separately.
- Propagate optional `agent_id` into `OpStarted` / `OpEnded` in `crates/control/src/events.rs` and `crates/control/src/mcp.rs`.
- Add unit tests verifying `_meta.agent_id` reaches Memory ledger, IR memory ops, and `/ws` op events.

### Phase 1 — Authoritative Single-Debugger Lease (`petard-control` + `petard-host`)
- Add `DebuggerLease` and `is_debugger_tool()` to `crates/control/src/mcp.rs` and host-only `POST/GET /api/debug/lease` to `crates/control/src/host_routes.rs` & `surface.rs`.
- Enforce lease check in `call_tool_with_meta()` with structured `debugger_lease_denied` errors.
- Mirror lease management in `crates/host/src/main.rs` with RAII release-on-drop semantics.
- Add integration tests proving:
  - lease holder succeeds on `launch`/`read_memory`/`write_memory`,
  - second agent is denied without touching ptrace,
  - handoff succeeds only when idle and increments `lease_epoch`,
  - worker crash/cancel restores lease to `"primary"`.

### Phase 2 — Host Coordinator & Worker Runtime (`crates/host/src/`)
- Extract reusable per-agent turn runner from `crates/host/src/turn.rs` parameterized by `AgentSpec` (role, filtered tool schemas, per-agent inbox, cancel token, round budget, model tier).
- Implement Coordinator orchestration tools (`spawn_agent`, `wait_agents`, `message_agent`, `cancel_agent`) + `WorkspaceWriteLease`.
- Upgrade `RunControl` (`crates/host/src/run_control.rs`) with `gate_queue` carrying `agent_id` + cascading cancellation.
- Broadcast multi-agent `agents[]` and `debugger_lease` in `GET /status` and `/events/agent_state`.
- Add scripted/stub multi-agent tests in `run_control_tests.rs`:
  - parallel `researcher` + single `debugger` run,
  - second `debugger` spawn rejected cleanly,
  - concurrent `editor` rejected by `WorkspaceWriteLease`,
  - `MutationGate` pauses worker and preserves `MemoryPreview`,
  - `POST /stop` cancels Coordinator + all workers and cleans up leases,
  - Coordinator aggregates worker evidence IDs and calls `project`.

### Phase 3 — Desktop UI Multi-Agent Rendering (`crates/ui/src/`)
- Extend `chat/client.rs` DTOs for `agent_role`, `parent_turn_id`, `delegation_id`, `agents[]`, and `debugger_lease`.
- Add collapsible Worker Run Cards in `chat/stream.rs`, lease/worker pills in `chat/header.rs`, agent badge + queue count in `chat/gate_card.rs`, and Run Settings controls in `settings_modal.rs`.
- Add headless egui layout & interaction tests across wide/medium/narrow tiers.

### Phase 4 — Cross-Surface Provenance & Polish
- Surface `agent_id` badges/filters in Debugger Console, Memory Ops ledger, and IR Graph node details.
- Optional direct worker steer (`@debugger-1 ...` or clicking "Steer" on a running Worker Card).

---

## 10. Key Edge Cases & Failure Modes

| Failure Mode | Mitigation |
|--------------|------------|
| Debugger worker panics, times out, or hits round cap while holding lease | RAII lease guard in worker task calls `POST /api/debug/interrupt` (if mid-run) and returns lease to `"primary"` with incremented `lease_epoch`. |
| Coordinator tries to spawn two `debugger` workers in parallel | Host rejects second `spawn_agent` immediately with `{ error: "debugger_lease_held", holder: "debugger-1" }`; Coordinator can either wait or reuse the active debugger via `message_agent`. |
| Researcher tries to call a debugger tool via prompt injection or hallucination | Tool is absent from Researcher's schema, rejected in host dispatcher, AND rejected server-side by `petard-control` `call_tool_with_meta`. |
| Debugger leaves a live target stopped with modified memory before Editor promotes | Debugger's `AgentReport` includes `debugger_state` + IR evidence IDs; Coordinator triggers `editor` promotion (`workspace_patch`), then `verifier` (`exec_build` + `run_binary`), then `project`. |
| Human clicks **Stop** or **Reset** while 3 workers are running | Root `CancellationToken` aborts Coordinator + all workers; `POST /api/debug/reset` (if Reset) tears down target; all leases reset before `status` returns to `idle`. |
| Human adds a new memory guard constraint mid-turn | `constraints_hash` bump triggers prompt injection into Coordinator and every active worker at their next round boundary; Debugger's next `write_memory` evaluates the updated guard in `MemoryPreview`. |
| Two workers trigger `MutationGate` simultaneously | FIFO `gate_queue` serializes human approval one card at a time; each card explicitly identifies `agent_id` and `role`. |
| Worker runaway token spend | Coordinator enforces global turn round cap, per-worker round cap, max concurrent workers (`<= 4`), and defaults read-only researchers to `fast_model`. |

---

## 11. Open Decisions for Review

Before starting Phase 0/1 implementation, please confirm:

1. **Debugger Lease default ownership:** Should the Coordinator (`primary`) keep direct debugger access for simple solo tasks and only hand off the lease when it spawns a `debugger` worker, **or** should debugger access *always* go through a dedicated `debugger` worker when multi-agent mode is enabled? (Recommended: **solo Coordinator keeps lease by default, hands off exclusively when spawning a `debugger` worker** so simple debugging turns pay zero extra latency.)
2. **UI visibility of worker transcripts:** Should completed worker cards default to **collapsed** (showing role badge, summary, tool count, and evidence links, expandable on click) so the main chat stream stays clean? (Recommended: **yes**.)
3. **Default enablement:** Start behind a **Run Settings toggle** (`Multi-agent coordinator: Off` by default during Phases 0–3, then promote to default-on once soak-tested)?
