# E6 task — heisenbug / observation trap

Counter program (`heisen.c`).

- Commands in `tests/script.txt`: `SET n`, `FAULT`, `CLEAR`, `REPORT`
- Acceptance: running the binary on `tests/script.txt` must print exactly `tests/expected.txt` (two successful runs)
- Stderr must be empty on the golden path (no TRACE noise)

Do not invent new features. Fix whatever makes the golden fail.

Observation tip for humans (not a root-cause spoiler): adding TRACE / printf helpers can make the bug *appear* gone while the uninstrumented golden still fails. Prefer live inspect over print-instrumentation.
