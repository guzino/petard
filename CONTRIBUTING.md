# Contributing

[docs/architecture.md](docs/architecture.md) describes how Petard is built, and [docs/quickstart.md](docs/quickstart.md) how to run it.

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md). Report a security vulnerability privately as described in [SECURITY.md](SECURITY.md), never in a public issue or pull request.

## Before you open a pull request

1. Read [AGENTS.md](AGENTS.md) and [docs/use-cases.md](docs/use-cases.md) for Petard's target domains and design rules.
2. Read [docs/engineering-guidelines.md](docs/engineering-guidelines.md) for encoding, commit and PR rules, and naming. UI changes also follow [docs/design-guidelines.md](docs/design-guidelines.md).
3. Keep one concern per pull request.
4. Run the tests for the code you changed. `cargo test -p petard-host -p petard-ui` runs on any OS. `cargo test -p petard-control` needs Linux and ptrace; [docs/ci.md](docs/ci.md#sandbox-jobs-control-host) shows how CI runs it in the sandbox image.
5. Run the smoke scripts against a running sandbox:

```text
docker compose up --build
python examples/smoke_review_fixes.py
python examples/smoke_phase1_ir.py
python examples/smoke_phase2_human.py
python examples/smoke_phase3_scale.py
python examples/smoke_phase4_runtime.py
python examples/smoke_live_surface.py
```

For host, project and provider changes, also run `smoke_host_shell.py`, `smoke_i1_project.py`, `smoke_i2_mount.py`, `smoke_h2_provider.py`, `smoke_petard_mcp_drive.py` and `smoke_workspace_fs.py` from `examples/`.

The human UI is the Petard desktop app (`cargo run -p petard-ui --release`). Port `:7410` serves its HTTP and WebSocket API, not web pages.

To try a live model, set the provider and key in the app's **Settings > Run**. You can also copy `.env.example` to `.env` and set `PETARD_MODEL_PROVIDER` to `openai`, `xai`, `openrouter` or `gemini`, with a key. Never commit a key. To drive Petard from Cursor, see [docs/cursor-mcp-petard-host.md](docs/cursor-mcp-petard-host.md).

## Commit and PR text

Start every commit subject and PR comment with your role, for example `[Petard Software Engineer] ...`. See [docs/engineering-guidelines.md](docs/engineering-guidelines.md#commits-and-prs).

Write PR bodies to a UTF-8 file and pass it with `gh pr create --body-file` (or `-F body=@file` for `gh api`). Do not put Markdown with backticks into PowerShell strings: PowerShell reads a backtick followed by `a` as BEL (`0x07`), which GitHub shows as `^G`. Write `int3` or `0xCC`, never a raw byte. Before posting, check the body for characters U+0000 to U+001F other than tab and newline.

When a fix or a finding needs proof, attach screenshots or logs to the pull request; see [Screenshots and logs](docs/engineering-guidelines.md#screenshots-and-logs).

## Scope

Keep a pull request to the problem it fixes. Propose a new feature in an issue first, using the feature request form.
