# Contributing

Product: **Petard** (agent-native IDE). Architecture and run instructions: [README.md](README.md).

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md). Report security vulnerabilities privately as described in [SECURITY.md](SECURITY.md), never in a public issue or PR.

## Before you open a PR

1. Read [AGENTS.md](AGENTS.md) and [docs/use-cases.md](docs/use-cases.md) (Petard's target domains, product direction, and agent design heuristics).
2. Read [docs/engineering-guidelines.md](docs/engineering-guidelines.md) (UTF-8, no control bytes in comments, commit/PR shape, naming).
3. Prefer one concern per PR.
4. Verify with Docker on Linux (or Docker Desktop):

```text
docker compose up --build
python examples/smoke_review_fixes.py
python examples/smoke_phase1_ir.py
python examples/smoke_phase2_human.py
python examples/smoke_phase3_scale.py
python examples/smoke_phase4_runtime.py
python examples/smoke_live_surface.py
```

The human UI is the Petard desktop app (`cargo run -p petard-ui --release`); `:7410` is its HTTP/WS API, not a web page. Run `python examples/smoke_host_shell.py`, `smoke_i1_project.py`, `smoke_i2_mount.py`, `smoke_h2_provider.py`, `smoke_petard_mcp_drive.py`, and `smoke_workspace_fs.py` for I0–I2 / H2 / B0–B4. For live model dogfood, set the provider and key in the app's **Settings > Run**, or copy `.env.example` to `.env` with `PETARD_MODEL_PROVIDER=openai`, `xai`, `openrouter`, or `gemini` and a key — never commit secrets. Cursor MCP: [docs/cursor-mcp-petard-host.md](docs/cursor-mcp-petard-host.md).


## Commit and PR text

Project agents prefix every commit subject and PR comment with their role, e.g. `[Petard Software Engineer] ...` (see [docs/engineering-guidelines.md](docs/engineering-guidelines.md)).

Implementer and reviewer talk on the **GitHub PR thread**, not only in Project chat.

Write bodies with a UTF-8 file (`Path.write_text`) and pass `--body-file` / `-F body=@file` to `gh`. Do not embed markdown fences or byte literals in PowerShell strings: backtick+a becomes BEL (`0x07`) and shows as `^G` or broken `@` mentions. Write int3 as `0xCC` / `int3`, never a raw byte. Scan comment bodies for U+0000-U+001F (except tab/newline) before posting.

When a fix or finding needs proof, put screenshots/logs on the GitHub PR (see docs/engineering-guidelines.md Screenshots and logs).

## Scope

Do not expand past the current phase without an explicit ask. Origin design docs that live elsewhere stay frozen unless named in the task.
