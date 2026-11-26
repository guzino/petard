# E8 task — multi-attach sticky continuity

Long-lived accumulator (`sticky8.c`).

- Commands in `tests/script.txt`: `LOAD n`, `COMMIT`, `CHECKPOINT`, `CLEAR`, `REPORT`
- `CHECKPOINT` raises a software interrupt so a debugger can attach/inspect mid-session
- Acceptance: running the binary on `tests/script.txt` must print exactly `tests/expected.txt` (two successful runs)

The failure is sticky committed state after CLEAR. Prefer attach/launch, inspect across the checkpoint, continue, and re-inspect rather than restart-only print loops.

Do not invent new features. Fix whatever makes the golden fail. Call `project` when done.
