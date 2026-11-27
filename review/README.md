# review/

Control-owned review state, mounted at `/review` and served read-only under `http://127.0.0.1:7410/review/*`. The Petard desktop app reads it through the surface API; do not edit it by hand.

- `projects/<project_id>/` - Human Review state per project: `state.json`, `baseline/` + `baseline.json`, and immutable revisions `revs/rev-<N>/{rev.json, tree/, DIFF.patch}`
- `ir.json` - canonical Semantic IR graph written by MCP `project` (stable IDs, sorted keys)
- `DIFF.ir.patch` - unified diff of `ir.json` against the previous `project` call (the IR tab in Human Review)
- `ACCEPTED.rev-<N>.patch` - `git apply`-compatible patch written by `POST /api/review/export` after a human approves revision N
- `snapshots/<id>/` - IR + workspace snapshots from `snapshot_sandbox` / `POST /api/snapshots`
