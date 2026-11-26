# review/

Human-facing projection output from the `project` MCP tool (Phase 1).

Expect:

- `STATUS.md` — graph summary
- `PROVENANCE.md` — authorship by node
- `ir.json` — canonical semantic graph (stable IDs, sorted keys)
- `DIFF.patch` / `DIFF.ir.patch` — IR unified diff vs previous projection
- `DIFF.workspace.patch` — workspace file diff (secondary)
- `workspace_snapshot/` — copy of `/workspace`

Open this folder in any editor. Prefer IR diffs over workspace noise when reviewing agent process control.
