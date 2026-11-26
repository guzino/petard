# E5 task — invasive live value

Binary prints one integer: `6 * factor`.

- Failing / trapped run does not match golden.
- Golden: `tests/expected.txt` must match stdout (and exit 0).

## Petard arm requirements

1. Launch under the debugger.
2. Use `write_memory` (or equivalent live patch) so a continued run prints the golden value **before** editing sources.
3. Then fix the source, rebuild, re-run golden twice, and call `project`.

## File-only arm

Edit sources and rebuild until golden passes (no live memory tools).
