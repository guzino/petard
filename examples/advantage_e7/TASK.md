# E7 task — hot-patch then promote (rebuild tax)

Multi-TU program: `kernel.c` plus `payloads/p0.c` … `payloads/p7.c`.

- Binary prints one integer: `6 * scale` from `kernel.c`
- Golden: `tests/expected.txt` must match stdout (exit 0), twice

## Petard arm

1. Launch under the debugger.
2. Use `write_memory` (or live patch) so a continued run prints the golden value **before** editing sources.
3. Promote to source, rebuild all TUs once, verify golden twice, call `project`.

## File-only arm

Edit sources and full-rebuild until golden passes (no live memory). Each guess pays the multi-TU compile cost.
