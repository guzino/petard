# review/

Review state owned by petard-control. It is mounted at `/review`, and the surface serves it read-only under `http://127.0.0.1:7410/review/*`. The desktop app reads it through the surface API. Do not edit it by hand.

- `projects/<project_id>/`: the Human Review state of one project: `state.json`, `baseline/` and `baseline.json`, and the frozen revisions `revs/rev-<N>/` (`rev.json`, `tree/`, `DIFF.patch`, and `approval.json` once the person approves).
- `ir.json`: the Semantic IR graph that MCP `project` writes, with stable IDs and sorted keys.
- `DIFF.ir.patch`: the unified diff of `ir.json` against the previous `project` call, shown in the IR tab of Human Review.
- `snapshots/<id>/`: IR and workspace snapshots from `snapshot_sandbox` or `POST /api/snapshots`.

The agent's uid can write this directory, so nothing in it is trusted on its own: approvals are checked by signature, and an approved revision leaves only through the person's Export. See [docs/isolation.md](../docs/isolation.md#approvals-are-signed-export-checks-the-signature-against-the-tree-it-exports-782).
