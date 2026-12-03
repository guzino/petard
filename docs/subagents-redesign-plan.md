# Subagents redesign plan

Status: proposal, not implemented. Scope: `crates/host` (multiagent.rs, turn.rs, worker_chat.rs) and the chat UI in `crates/ui/src/chat`.

## 1. What is broken today

These are observed in the Unbound #1292 sessions on 2026-12-02 and 2026-12-03:

| # | Problem | Where | Effect |
|---|---|---|---|
| 1 | A `wait_agents` timeout **cancels the worker** | `turn.rs` `wait_agents` → `reg.cancel_one` | researcher-1 was killed after 18 rounds and 1.7M tokens because the coordinator waited 60 s. |
| 2 | Workers stop on a **fixed round count** (first 8, now 20–32) | `AgentRole::default_max_rounds`, `MAX_WORKER_ROUNDS` | Deep investigations are cut off mid-task. The number is arbitrary and the model can't predict it. |
| 3 | Any cancel or error **throws away everything learned** | every `return WorkerReport { status: "cancelled" … }` | The report is only "Cancelled during model call." |
| 4 | Worker context **only grows** | `run_worker_turn` keeps every tool result (up to 6000 chars each) | Each round re-sends the whole history: 88 tool calls in 18 rounds ≈ 1.7M input tokens. |
| 5 | The coordinator **works in parallel with its own worker** | spawn is always in the background, and the coordinator keeps calling `terminal` / `workspace_read` | The same files get read twice, by two models, at the same time. |
| 6 | Workers **die when the coordinator's turn ends** | `turn.rs` turn end → `reg.cancel_all()` | A background worker can't outlive the turn, so its report never arrives. |
| 7 | Delegation brief is **one free-text string** | `spawn_agent.task` | Workers start blind and re-discover project facts the coordinator already had. |
| 8 | **No way to continue** a finished or stopped worker | none | A follow-up question means a new worker that starts from zero. |
| 9 | **The composer on a worker tab silently talks to the coordinator** | `chat/mod.rs` `submit` ignores `active_tab_id` | What you type on a researcher-1 tab goes somewhere else. The "+ Agent" tabs are empty placeholders. |

## 2. How the major tools do it

Sources: Claude Code sub-agents docs, VS Code Copilot subagents docs, OpenAI Codex subagents docs, Cursor subagents docs and changelog.

### 2.1 Runtime

| Concern | Claude Code | Codex | Cursor | VS Code Copilot |
|---|---|---|---|---|
| Stop condition | Runs until it **returns a final answer**. Optional per-definition `maxTurns`; when hit, the result is marked **partial** and can be resumed. | Runs to completion; global `max_threads` / `max_depth`. | Runs to completion. | Runs to completion; no turn limit documented. |
| Waiting | Foreground blocks the parent until done. Background result arrives as a **completion notification**. A wait never kills the agent. | Threads; the user can steer or stop them. | Parallel Task calls in one message; async subagents in 2.5+. | The result comes back as the tool result. |
| Context in | Fresh window, own system prompt; parent writes a **delegation brief**. Forks inherit the conversation. | Own thread. | Own context. | The task plus the context supplied by delegation; no main history. |
| Result out | **Final message only**; the transcript stays viewable. | Thread output. | Summary. | Result plus a read-only transcript view. |
| Types | Markdown files: `name`, `description` (used to decide delegation), `tools`, `model`, `maxTurns`… | TOML in `.codex/agents/` | `.cursor/agents/`; built-ins for research, shell, browser | `.agent.md`: `name`, `description`, `tools`, `model` |
| Continue | Resume a finished subagent with its full history kept. | Steer a running thread. | — | Stateless (new invocation). |
| When to use | Context-heavy or parallel side work; not for back-and-forth. | **Only when the user asks** for subagents or parallel work. | Parallel, independent work. | Not for quick lookups; "subagents make their own model requests". |

### 2.2 Composer

| | Starting one from the composer | Where it shows up | Talking to a subagent directly |
|---|---|---|---|
| VS Code Copilot | Mostly agent-initiated; `#runSubagent` forces one. | Inline collapsed tool call; expands to the prompt, tool calls and result. Read-only transcript view. | No. Follow-ups go to the main chat. |
| Cursor | `/verifier`, `/debugger`, or by name. | Inline progress card; its own Task call with separate context. | Through the main chat. |
| Claude Code | `@agent-<name>` picker or by name. | Inline; background subagents show status in the `@` picker; agent view for background sessions. | Resume a finished subagent; reply to background sessions. |
| Codex | Only on request. | Each subagent is a thread; `/agent` switches to it. | Yes, by switching threads. |

Queue vs steer of a running turn: Cursor and VS Code default to steer; Windsurf, Zed and Claude Code default to queue. Petard already has both (Enter = queue, Ctrl+Enter = steer).

What they all share, and Petard should copy:

1. **No small round cap.** A subagent ends when it answers. The real limits are its context window (with compaction), concurrency, nesting depth, and an optional large safety ceiling that yields a **partial, resumable** result.
2. **Waiting never kills.** The parent either blocks until the result arrives or gets a notification later.
3. **Only the final report returns** to the parent; the full transcript stays inspectable.
4. **Delegate only when it pays off:** parallel, independent, or context-heavy work. Otherwise the main agent does it itself.
5. **A worker's work is never lost:** a partial result is still a result, and the worker can be resumed.

## 3. The design

### 3.1 Lifecycle: foreground by default, background with notification
- **`spawn_agent`** gets `background: bool`, default `false`.
  - **Foreground:** the tool call blocks until the worker finishes and **its report is the tool result**. The coordinator can't duplicate the work in the meantime (fixes #5). Several `spawn_agent` calls in one round run in parallel and all block together, which is how Claude Code and Cursor do parallel workers.
  - **Background:** the call returns `{agent_id, status:"running"}` at once. When the worker finishes, the host **injects its report** into the coordinator's next round as a `[worker report]` message. Nobody polls.
- **`wait_agents`** stays for background workers. A timeout returns `{status:"running", rounds_used, last_activity}` and **never cancels** (fixes #1). The default wait becomes "until done".
- **Turn end:** the coordinator's turn can't close while a background worker is running. The host waits for it and injects the report, so the final answer includes it (fixes #6). An explicit user Stop still cancels everything, with one grace period shared by all workers to write partial reports. If a turn closes with workers still running anyway, they are stopped the same way, their partial reports stay in their worker cards, and the reply names them.
- **`cancel_agent`** stays the only way the coordinator kills a worker, and it still returns a partial report (§3.3).

### 3.2 Budgets: run to completion, with real safety nets instead of a round count
- **Remove per-role round budgets:** drop `default_max_rounds`, the `max_rounds` argument and the wrap-up warnings at N−3. The worker ends when it replies without tool calls (fixes #2).
- **Safety nets:**
  - **Context compaction:** at about 60% of the model window, older tool results are summarized in place (§3.4). This is the main limit, as in Claude Code.
  - **Stall detector:** the worker is stopped with a partial report when it makes 3 consecutive rounds of identical tool calls, or 6 rounds that add no new file, line range, command or evidence. A call counts as repeated only when its arguments **and its result** repeat (timings and timestamps ignored), so re-running a build, test or terminal command that prints something new is progress. Calls that change the target or the workspace reset it. On the coordinator, orchestration calls (`spawn_agent`, `wait_agents`, `cancel_agent`, `handoff_debugger_lease`) are not counted: waiting on workers is not looping. This catches "burning tokens for nothing" by measuring progress, not a count.
  - **High ceiling:** `PETARD_WORKER_MAX_ROUNDS`, default 200, purely as a runaway guard. When reached, the worker reports partial and can be resumed.
  - **Context ceiling per worker call:** `PETARD_WORKER_MAX_CONTEXT_TOKENS`, default 600k input tokens for one call, until compaction lands. Total input tokens are reported (`prompt_tokens`) but not capped: every round re-sends the context, so a total cap grows with the square of the rounds and would act as a round budget again. Reaching the ceiling yields a partial result.
- **Coordinator turn:** the same approach replaces the turn-level 128-round cap, using compaction, the stall detector and a high ceiling.

### 3.3 Never lose a worker's work
Every exit path builds a report through one function, `finalize_worker(reason)`, where reason is done, cancelled, stalled, ceiling, error or user stop. It works in this order:
1. **Text-only reply:** if the model is reachable and the user didn't stop the turn, one text-only call (`tool_choice:"none"`): "Report what you established, with file:line evidence, what is unverified, next steps."
2. **Local fallback:** otherwise a report built from the transcript: the last assistant text, files and line ranges read, commands run with exit codes, and evidence node ids.
- **Status:** the report carries `status: completed | partial | failed` and `stop_reason`. The UI shows the reason instead of "Cancelled during model call." (fixes #3)

### 3.4 Token discipline inside a worker (fixes #4)
- **Rolling tool-result window:** the last 6 tool results stay verbatim. Older ones are replaced with one-line stubs, for example `[read util/netevent.c:4170-4835, 665 lines — see transcript]`. The model can re-read anything it needs again.
- **Compaction:** at the threshold, reuse `auto_mid_turn` compaction (the code already exists for the coordinator) on the worker's history.
- **Cache-friendly prefix:** keep the system prompt, brief and tool list byte-stable across rounds, so provider prompt caching (Gemini implicit, xAI, Anthropic) applies.
- **Usage display:** per-worker token usage on the worker tab and in the report, so the cost is visible.

### 3.5 A real delegation brief (fixes #7)
`spawn_agent` takes structured arguments instead of one `task` string:
- **`goal`:** one sentence.
- **`context`:** facts the coordinator already knows: paths, line ranges, hypotheses, prior evidence ids.
- **`deliverable`:** what the report must contain, for example "candidate root causes ranked, each with file:line and a falsification test".
- **`scope`** (optional): directories or files to stay inside.

The worker's system prompt asks for the report in that shape. The existing claim guard (unbacked file or revision claims) runs on worker reports too.

### 3.6 Resume and steer (fixes #8)
- **Transcript kept:** finished or partial workers keep their transcript for the rest of the chat session.
- **`message_agent(agent_id, message)`:** resumes the worker with its full history and a new instruction; blocking by default, like `spawn_agent`. The coordinator uses it for follow-ups instead of spawning a new worker that starts from zero.
- **Human steering:** a running worker can be steered by the human: the message is delivered at the worker's next round, the same mechanism as steering the coordinator. Host API: `POST /api/host/agents/{id}/message` with `mode: steer | resume`.

### 3.7 When the coordinator should delegate
The coordinator prompt section and the `spawn_agent` description get Claude Code / VS Code style guidance:
- **Delegate when:** there are 2+ independent investigations that can run in parallel, or a large read-heavy exploration whose details the coordinator doesn't need in its own context.
- **Don't delegate:** a single lookup, a small edit, anything you will need back-and-forth on, or anything you are about to do yourself.
- **Never duplicate:** don't do the delegated work yourself while it runs.
- **Debugger work** stays with the lease rules (unchanged).
- **Role descriptions** become the delegation trigger, like Claude Code's `description` field. The four roles stay; no user-defined agent files in this change.

### 3.8 Invariants kept
These are unchanged: the Single-Debugger Lease, the single-writer editor lease, workers never call `project`, and the flat tree (depth 1, so workers can't spawn). The `MAX_CONCURRENT_WORKERS = 4` limit stays. Approval, rejection and commit stay human-only.

### 3.9 Composer and worker views (hybrid model, fixes #9)
This combines VS Code / Claude Code inline cards, Codex per-thread messaging, and Cursor / Claude Code `@`-invocation.

**Main chat (primary tab)**
- **Inline card per worker,** collapsed by default. It shows role, agent id, status, stop reason, rounds, tokens and elapsed time.
- **Expanded card:** the brief it got (goal, context, deliverable), its tool calls, and its report. "Open tab" jumps to the worker's tab.
- **Live updates:** a running card updates in place. A finished card shows the report and never "Cancelled during model call."

**Worker tabs**
- **Full transcript** of the worker: rounds, thinking, tool calls, report.
- **The composer targets the worker.** The placeholder reads "Message researcher-1…", and a target chip in the composer says "To researcher-1" so it is never ambiguous.
  - **Worker running:** Enter **steers** it. The message reaches the worker's next round, exactly like steering the coordinator.
  - **Worker finished, partial or stopped:** Enter **resumes** it with its full history (`message_agent`). The new report is also returned to the coordinator.
- **Same rules as the coordinator:** queue/steer semantics, attachments and the Stop button apply to the worker. Stop cancels only that worker, which still produces a partial report (§3.3).
- **Leases still apply:** a resumed debugger worker gets the Debugger Lease only if it is free or handed back. Otherwise the composer shows why it can't take debugger actions.
- **The coordinator sees it:** a human message sent to a worker is also noted in the coordinator's history as `[user → researcher-1] …`, so the coordinator isn't surprised by the new report.

**Starting workers from the composer**
- **`@role`** (`@researcher`, `@debugger`, `@editor`, `@verifier`) at the start of a message, picked from the existing `@` / chip menu, starts that worker directly with the rest of the message as its goal. It appears as a card in the main chat and its tab opens.
- **No `@`:** the message goes to the coordinator, which decides whether to delegate (§3.7).
- **The "+ Agent" placeholder tabs are removed;** `@role` replaces them.

**Tab bar**
- Worker tabs show status (running, waiting on gate, done, partial, failed) and a token count. A finished worker's tab stays until the chat is cleared, so it can be resumed.
- **Design system:** every new control comes from the shared kit (`crate::shell` / `crate::widgets`), with vector icons, per docs/design-guidelines.md.

## 4. Work breakdown
1. **Lifecycle:** foreground `spawn_agent`, background notifications, `wait_agents` that never cancels, turn end waits for workers. Tests: a timed-out wait leaves the worker running; a background report is injected; turn end includes the report.
2. **`finalize_worker`:** used on every exit path, with partial reports and stop reasons. Tests: cancel, error and ceiling each yield a non-empty report.
3. **Budgets:** remove role round budgets; add the stall detector, the round and token ceilings, and replace the coordinator's 128 cap the same way. Tests: identical-call loop → `stalled`; a long productive worker is not stopped.
4. **Token discipline:** rolling tool-result window, worker compaction, stable prefix, usage in reports. Test: worker request size stays bounded over 50 scripted rounds.
5. **Structured brief and report shape,** with the claim guard on worker reports.
6. **Resume and steer:** `message_agent` for the coordinator; `POST /api/host/agents/{id}/message` (steer | resume) for the human.
7. **Coordinator guidance and tool descriptions.**
8. **Composer (hybrid):** inline worker cards in the main chat; the worker-tab composer targets the worker (steer while running, resume when done) with a "To <agent>" chip; `@role` invocation; remove "+ Agent" tabs; tab status and tokens. UI tests at 686 and 375 widths, like the existing composer tests.

Each step is shippable alone. Steps 1–3 fix most of the waste. Step 4 is the token-cost fix. Step 8 depends on 2 and 6.

## 5. Open questions
- **Default worker model:** keep fast for researcher/verifier? Gemini fast is `gemini-4-neon`, the same as the primary model today.
- **Ceiling defaults:** 200 rounds and a 600k-token context per worker call are first guesses; tune after the first runs.
- **User-defined agent files:** should a project be able to define its own worker types (as in `.claude/agents/`, `.cursor/agents/`), or is that out of scope for now?
- **`@role` scope:** should a human-started worker report only to the human, or also to the coordinator (default in this plan: both, via the `[user → agent]` note)?
