# Host model environment optimizer

**Date:** 2026-11-26 (Europe/Bucharest)

Product levers so the in-container host demonstrates live process ownership, inspect/patch, and `project` for human review — not file-only golden wins.

## Levers shipped

1. **Post-turn close-loop checks** (`turn.rs`): up to two host nudges when the turn used `write_memory` without promote/`project`, debugger without `project`, or `run_binary` still fails after `workspace_write`.
2. **Playbook + tool descriptions** (`provider.rs`, `mcp.rs`): promote after live patch is mandatory; remove temporary traps (e.g. int3) so golden/`run_binary` can pass; `project` required before ending a fix.
3. **Context-pack MVP**: shallow workspace outline injected into the system preamble.
4. **Advantage suite harness**: `examples/advantage_suite/` scores wall, interventions, debugger vs workspace, `write_memory`, `project`, golden, and `advantage_met`.

## Measure

```bash
python examples/advantage_suite/run_suite.py --score-only
python examples/advantage_suite/run_suite.py --only E5
```

Thesis met when Arm A has golden + debugger + `project` (and E5: `write_memory` before source promote).
