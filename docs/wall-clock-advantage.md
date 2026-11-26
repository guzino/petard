# Wall-clock advantage (P0–P3)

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

- **Context pack MVP** (~2–4k tokens / `CONTEXT_PACK_MAX_CHARS=12000`)
- **Fast model routing** via `PETARD_MODEL_FAST` after live proof
- **Host-local mechanical** rebuild/golden/`project` without an LLM round

## P3 — Cache toolchain / rebuild tax

- **c-gnu artifact cache:** content fingerprint + per-TU `.petard/obj/*.o`; unchanged
  sources → `cache=hit`; one-file promote → `cache=partial` (rebuild that TU + link).
- **Speculative rebuild:** after live proof + promote, background `exec_build` may
  start while remaining tools / model think continue; host-local joins it when safe.
  Even when the model issues `exec_build` itself, a finished speculative warms the
  object/fingerprint cache for a cheap hit.
- Status: `build_cache_hits`, `build_cache_misses`, `last_build_ms`,
  `last_build_cache`, `speculative_rebuilds`, `speculative_rebuild_joined`,
  `rebuilds_this_turn`.
- Smoke: `examples/smoke_toolchain_cache.py` (miss → hit → partial).

## Latest suite (`advantage-suite-wall-p3`)

| Exp | A time_to_golden | B (fair) | advantage_ratio B/A | P3 signals (A) | wall_claim_ok |
|-----|------------------|----------|---------------------|----------------|---------------|
| E6 | 46.6 s | 10.9 s | (see suite JSON) | cache hits=2 misses=2; rebuilds_this_turn=2 | fair B |
| E7 | 37.9 s | 9.3 s | 0.25 | seed 772 ms / 10 objs; last_build hit 73 ms; speculative=1; rebuilds_this_turn=1 | yes (B fair; A not faster yet) |
| E8 | 112.5 s | 19.2 s | 0.17 | variance + 1 intervention; rebuilds_this_turn=2 | yes (B fair; A not faster yet) |

`e6_plus_met` = true; `fair_arm_b_met` = true. E7 wall improved vs P2 (~52 s → ~38 s)
with promote rebuild on the happy path as a fingerprint hit after speculative warm.
E6/E8 remain model-loop dominated. Wall claim A < B remains P4.
