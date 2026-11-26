# Wall-clock advantage (P0–P2)

**Date:** 2026-11-26 (Europe/Bucharest)  
**Host model:** xAI grok-4 (strong) + grok-4-fast-non-reasoning (mechanical)

## P0 — Fair Arm B

E6–E8 Arm B runs `examples/advantage_suite/file_agent.py`: real OpenAI-compatible
tool loop (list/read/write/`build_and_run`), same provider/model env as the host.
Evidence records `agent_kind`, `model`, `provider`, `fair_arm_b`, `time_to_golden`,
`interventions`, `model_turns`. Harness gate: `fair_arm_b_met`. Wall ratios set
`wall_claim_ok` only when B is fair.

## P1 — Fewer LLM roundtrips

Host (`turn.rs` / `provider.rs`):

- Hot-path after live `write_memory`: mid-turn / idle nudge to promote + verify +
  `project` in one multi-tool continue
- Skip redundant `launch`/inspect when attach/pid/inspect payload is fresh
- Encourage multi-tool read-only batches in the system playbook
- Status fields: `last_model_rounds`, `last_tool_loop_iterations`,
  `hot_path_nudges`, `skipped_redundant_inspects`

`e6_plus_met` remains required (debugger / live path / `project` / golden ×2).

## P2 — Smaller context, faster routing

- **Context pack MVP** (~2–4k tokens / `CONTEXT_PACK_MAX_CHARS=12000`): shallow
  tree, TASK.md excerpt, debugger attach/pid/stop, recent board ops. Never drops
  project id, toolchain, or debugger. Status: `last_context_pack_chars`.
- **Fast model routing:** after first `write_memory` (live proof), remaining LLM
  rounds use `PETARD_MODEL_FAST` (default `grok-4-fast-non-reasoning` on xAI).
  Strong `PETARD_MODEL` (default `grok-4`) stays on diagnose + first live proof.
  Status: `fast_model_rounds`, `fast_model`.
- **Host-local mechanical policy:** after live proof + `workspace_write`, host may
  re-run last `exec_build` / `run_binary` and/or call `project` without an LLM
  round. Status: `host_local_mechanical_ops`.
- Tighter tool-result truncation in the mechanical phase.

## Latest suite (`advantage-suite-wall-p2`)

| Exp | A time_to_golden | B (fair) | advantage_ratio B/A | P2 signals (A) | wall_claim_ok |
|-----|------------------|----------|---------------------|----------------|---------------|
| E6 | 30.7 s | 12.7 s | 0.42 | pack=949 chars; no wm (fast/host-local idle) | yes (B fair; A not faster yet) |
| E7 | 52.4 s | 10.1 s | 0.19 | pack=1133; fast_rounds=3; host_local=1 | yes (B fair; A not faster yet) |
| E8 | 76.8 s | 13.5 s | 0.18 | pack=1140 chars; no wm | yes (B fair; A not faster yet) |

`e6_plus_met` = true; `fair_arm_b_met` = true. E6/E7 wall improved vs P0/P1 suite;
E8 variance still high. Next: P3 rebuild cache / speculative golden overlap.
