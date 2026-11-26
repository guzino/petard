# Contributing

Product: **petard** (agent-native IDE). Phase 0 is the sandbox + control process + MCP loop.

## Before you open a PR

1. Read [docs/engineering-guidelines.md](docs/engineering-guidelines.md) (UTF-8, commit/PR shape, naming).
2. Prefer one concern per PR.
3. Verify with Docker on Linux (or Docker Desktop):

```text
docker compose up --build
python examples/smoke_review_fixes.py
python examples/agent_loop.py
```

## Commit and PR text

Project agents prefix every commit subject and PR comment with their role, e.g. `[Petard Software Engineer] ...` (see [docs/engineering-guidelines.md](docs/engineering-guidelines.md)).

Write bodies with a UTF-8 file (`Path.write_text`) and pass `--body-file` to `gh`. Do not embed markdown fences in PowerShell strings (backtick+a becomes BEL and shows as a replacement character on GitHub).

## Scope

Do not expand past the current phase without an explicit ask. Origin design docs that live elsewhere stay frozen unless named in the task.
