# Wall-clock advantage (P0–P4)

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

## P4 — Beat fair Arm B wall (E6–E8)

Profile after P3: Arm A wall is mostly **model turns** (E6/E7/E8 ≈ 11–16 rounds),
not rebuild (E7 promote rebuild ~70 ms cache hit). P4 host cuts:

- **Early stop** when promote + golden + `project` are done (no extra LLM / summary round)
- **Host-local after promote** without inviting another model reply; hot-path asks for
  `workspace_write` only — host rebuilds, verifies, projects
- **Post-proof round cap** (`POST_PROOF_MODEL_ROUND_CAP=2`) then host-local / post-budget
- **E6-style host-local:** debugger + promote already golden → `project` without requiring
  `write_memory`
- Score: `wall_claim_ok` requires fair Arm B **and** Arm A `time_to_golden` < B

## Latest suite (`advantage-suite-wall-p4f`)

| Exp | A time_to_golden | B (fair) | advantage_ratio B/A | P4 signals (A) | wall_claim_ok |
|-----|------------------|----------|---------------------|----------------|---------------|
| E6 | 53.9 s | 14.8 s | ~0.27 | primary source in pack; early-stop + host-local | false (A slower) |
| E7 | 30.7 s | 11.1 s | ~0.36 | host_local after promote; post-proof cap | false (A slower) |
| E8 | 49.6 s | 11.6 s | ~0.23 | vs P3 ~112 s; project held | false (A slower) |

`e6_plus_met` = true; `fair_arm_b_met` = true; aggregate `wall_claim_ok` = false.
Remaining gap is diagnose LLM rounds under grok-4 (fair B finishes in ~4–6 turns).
