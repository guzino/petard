# review/

Human-facing projection output written by the `project` MCP tool.

After an agent calls `project`, expect:

- `STATUS.md` — short summary
- `ir.json` — naive IR snapshot from the control process
- `DIFF.patch` — unified diff vs previous projection
- `workspace_snapshot/` — copy of `/workspace`

Open this folder in any editor. Phase 0 has no review UI beyond these files.
