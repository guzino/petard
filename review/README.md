# review/

Human-facing projection output from the `project` MCP tool (Phase 2).

Expect:

- `dashboard.html` — diffs + evidence side-by-side (open in a browser)
- `STATUS.md` — graph summary
- `PROVENANCE.md` — authorship by node
- `EVIDENCE.md` — constraints, snapshots, runtime evidence
- `ir.json` — canonical semantic graph (stable IDs, sorted keys)
- `DIFF.patch` / `DIFF.ir.patch` — IR unified diff vs previous projection
- `DIFF.workspace.patch` — workspace file diff (secondary)
- `workspace_snapshot/` — copy of `/workspace`
- `snapshots/` — sandbox IR+workspace snapshots from `snapshot_sandbox`

Open `dashboard.html` first. Prefer IR diffs over workspace noise when reviewing agent process control.
