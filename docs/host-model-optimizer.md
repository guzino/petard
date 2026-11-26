# Host model environment optimizer

**Date:** 2026-11-26 (Europe/Bucharest)  
**Owner:** ANI-86 / advantage E6+ worker  
**Repo:** [guzino/petard](https://github.com/guzino/petard)  
**Thesis:** Advantage = agent-owned live process + debugger; human reviews projected diffs. Not “can edit files.”

Related: [advantage-eval-plan.md](advantage-eval-plan.md) · [advantage-e6-plus-cases.md](advantage-e6-plus-cases.md) · [advantage-eval-result.md](reviews/advantage-eval-result.md)

---

## Diagnosis (playbook suite `9e0ff0d` → close-loop → E6+)

| Gap | Evidence | Root cause |
|-----|----------|------------|
| E1/E2 file-only | debugger=0, `project`=No, golden PASS | Bug is source-visible; playbook allows file fallback; no host gate requiring inspect/`project` |
| E5 no promote | `write_memory` yes; no `workspace_write`/`project`; golden FAIL | Model stops after live patch; tool text thin |
| E7 promote-first | golden PASS; `write_memory` after `workspace_write` | Live-proof order not enforced |

Prefer **product** levers over coaching the eval prompt.

---

## Levers (ranked by expected impact)

| # | Lever | Why | Cost |
|---|-------|-----|------|
| **L1** | **Post-turn close-the-loop check** in host: if this turn used `write_memory` without later `workspace_write`+`project`, or debugger without `project`, inject **one** host user nudge and continue the tool loop | Directly attacks E5 fail and E1 missing `project`; product not eval | Small (`turn.rs`) |
| **L1c** | **Live proof before promote** — playbook hard rule; mid-turn nudge when `launch`+`workspace_write` without `write_memory`; close-loop gap for wrong order | Attacks E7 promote-first | Small (`provider.rs`, `turn.rs`, MCP text) |
| **L2** | **Playbook + tool-description harden** — promote after live patch is mandatory; `project` required before ending a fix; enrich MCP `write_memory` / `project` / `workspace_write` text | Cheap orientation; compounds L1 | Tiny (`provider.rs`, `mcp.rs`) |
| **L3** | **Context-pack MVP** — shallow workspace outline + close-the-loop reminder into system/preamble | Cuts rediscovery; orients on TASK/sources | Small |
| **L4** | **Advantage scoring harness** — wall, `time_to_golden`, interventions, debugger vs workspace, `write_memory`→promote, `project`, `advantage_ratio`, `e6_plus_met` | Control/measure; stop celebrating file-only golden | Scripts only |
| **L5** | Fixture redesign (hide root cause from pure source read) | Forces debugger for E1/E2 | Eval coaching — **defer** until L1–L3 measured |

---

## Measure

Harness: `examples/advantage_suite/` in petard (scores arms; runs E1–E8).

**Advantage met (Arm A)** when:

- golden ×2 PASS (where applicable)
- `project` called
- debugger tool count > 0 (E1/E2/E5/E6/E8)
- E5/E7: `live_then_promote` (`write_memory` before first edit **or** wm later followed by promote)
- E8: attach-like tools > 0

Arm B (P0): fair Cursor/file LLM agent on the same fixtures and model class when possible (`agent_kind` + `model` required). Scripted SE oracles are not valid for wall claims. No debugger/`project` required on B.

Wall work (P1): after live proof, host hot-path chains `write_memory` → promote → `project`; skip redundant inspect when context is fresh; prefer multi-tool turns. Keep `e6_plus_met` gates.

---

## Changelog

| When (Europe/Bucharest) | Change | Measure |
|-------------------------|--------|---------|
| 2026-11-26 ~22:20 | Plan + diagnosis from playbook suite | Baseline: thesis **not met** |
| 2026-11-26 ~22:45 | L4 harness `examples/advantage_suite/`; baseline score | thesis_met=false |
| 2026-11-26 ~22:55 | L1 post-turn close-loop nudge; L2 playbook + tool text; L3 workspace outline | E5: `project` yes, golden still fail (int3 left) |
| 2026-11-26 ~23:05 | L1b: nudge when `run_binary` fails after promote; playbook says remove temp traps | **E5 PASS** advantage; **E1/E2 PASS** advantage |
| 2026-11-26 ~22:50 | E6/E7/E8 fixtures + harness `time_to_golden` / `advantage_ratio` / `e6_plus_met` | E6/E8 met; E7 promote-first |
| 2026-11-26 ~23:10 | L1c live-proof-before-promote (playbook + mid-turn + MCP) | **E7 PASS** strict wm-before; **e6_plus_met** |
| 2026-11-26 ~23:20 | P0 fair file-agent Arm B; P1 hot-path + skip-inspect + multi-tool | `fair_arm_b_met`; wall claim gated |
| 2026-11-26 ~23:40 | P2 context pack budget + fast-model / host-local mechanical routing | Remeasure E6–E8; tokens/turn + tool-loop wall |

---

## Success

Thesis met on E1 and E5; E6+ met on heisenbug, hot-patch, multi-attach — fewer interventions than fair file Arm B **and** reviewable `project`, with debugger engaged. Wall claim only when Arm B is a real file agent (`fair_arm_b_met`) and `time_to_golden` A < B.
