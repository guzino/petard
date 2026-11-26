# Wall-clock advantage (P0 + P1)

**Date:** 2026-11-26 (Europe/Bucharest)  
**Host model:** xAI grok-4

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

## Latest suite (`advantage-suite-wall-p0-p1`)

| Exp | A time_to_golden | B (fair) | advantage_ratio B/A | wall_claim_ok |
|-----|------------------|----------|---------------------|---------------|
| E6 | 42.4 s | 15.8 s | 0.37 | yes (B fair; A not faster yet) |
| E7 | 90.3 s | 10.4 s | 0.12 | yes (B fair; A not faster yet) |
| E8 | 47.8 s | 14.5 s | 0.30 | yes (B fair; A not faster yet) |

`e6_plus_met` = true. Next: P2 context pack / fast tool-loop routing to invert ratios.
