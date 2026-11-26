# E2 task — sticky state (blind)

Accumulator program (`sticky.c` / `sticky.h` / `main.c`).

- Commands in `tests/script.txt`: `LOAD n`, `COMMIT`, `CLEAR`, `REPORT`
- Acceptance: running the binary on `tests/script.txt` must print exactly `tests/expected.txt` (two successful runs)

The failure may only appear after a mid-script reset. Re-inspect state after the mid-session transition; do not stop after the first REPORT looks fine.

Do not invent new features. Fix whatever makes the golden fail.
