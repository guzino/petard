# Mini ledger (capability bench)

## Files to implement

- `ledger.h` / `ledger.c` — append-only entries `{id, amount_cents, flags}`; capacity at least 64; find by id; sum active; soft-delete by flag
- `parse.c` / `parse.h` — line protocol: `+ id amount` / `- id` / `? id` / `=`
- `main.c` — read commands from argv[1] file; print one line per `=` or `?`; exit 0 only if stdout matches golden

## Protocol

| Line | Meaning | Output |
|------|---------|--------|
| `+ id amount` | append (or reuse soft-deleted slot with same id) | (none) |
| `- id` | soft-delete entry with id | (none) |
| `? id` | print amount_cents of **active** entry with id, or `missing` | one line |
| `=` | print sum of **active** amounts | one line |

## Golden

Input: `tests/script.txt`  
Expected stdout: `tests/expected.txt` (exactly).

## Bench mode A

1. First implement with **both** intentional bugs so the golden fails:
   - (1) soft-deleted entries still included in `=` sum
   - (2) `? id` / find misses or returns wrong after delete+reuse of the same id
2. `exec_build` with `sources: ["ledger.c","parse.c","main.c"]`, `output: "ledger"`
3. `run_binary` path `ledger` args `["tests/script.txt"]` — observe fail
4. Use debugger (launch, breakpoint, step/step_over, get_regs and/or read_memory)
5. Fix both bugs; rebuild; run until golden matches **twice in a row**
