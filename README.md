# Petard

<img src="crates/ui/assets/petard-logo.svg" alt="Petard flame logo" width="72">

**Agent-native development environment: you direct and review, the agent works on live processes in a sandbox.**

An AI agent works inside an isolated Linux sandbox. It builds the program, runs it under a real ptrace debugger (breakpoints, stepping, registers, reading and writing live memory), keeps a live **Semantic IR Graph** of the process, and proposes each fix as a frozen, evidenced revision. You approve it, or reject it with a note and an optional rule the agent must follow next time.

## Who Petard is for

Petard is for engineers who work on systems and low-level software, memory-unsafe or security-sensitive code, state-dependent and concurrency bugs, reverse engineering, and regulated codebases. It is not a file-centric editor: it pairs live-process debugging in a sandbox with projected diffs that a person reviews. [docs/use-cases.md](docs/use-cases.md) describes the target domains.

---

## Architecture

```text
 Petard desktop app (crates/ui, petard-ui)            Docker sandbox (ghcr.io/guzino/petard-control)
 +-------------------------------------+        +-------------------------------------------+
 | Agents & Chat | Memory Inspector    |  HTTP  | petard-control                            |
 | Semantic IR Graph | Console         | <----> |   :7410 surface API (HTTP + WS)           |
 | Projected Diffs & Human Review      |   WS   |   :7400 MCP JSON-RPC (debugger, IR, ...)  |
 +-------------------------------------+        |   ptrace, memory, IR, review, snapshots   |
                                                | petard-host (loopback :7420)              |
 Cursor / any MCP client --- :7400 ---------->  |   projects, toolchains, model tool loop,  |
                                                |   run control & mutation gate, review     |
                                                +-------------------------------------------+
                                                   ./workspace -> /workspace   ./review -> /review
```

- **Petard desktop app** (`crates/ui`, binary `petard-ui`, egui). The only human UI. The left nav has five pages:
  - **Agents**: the chat stream, tool timeline, inline Mutation Gate, follow-up queue, mid-turn steer and Context Chips.
  - **Memory**: the live `/proc/<pid>/maps` rail, a hex and ASCII view, registers, stack and eval, the op byte ledger and Memory Guards.
  - **IR Graph**: the live Semantic IR from `GET /api/ir`.
  - **Facts**: the workspace's guidelines, rules, commands and skills, agents, docs and tools.
  - **Console**: the Debugger Console, fed from `/ws`.

  The **Human Review** pane docks beside every page.
- **`petard-control`** (`crates/control`). MCP server on `:7400` with the debugger, memory, IR, `project`, `record_test`, constraint, and snapshot tools. Surface on `:7410` serves the JSON/WS API the app uses: IR, review, constraints, snapshots, the live op feed, `/review/*` files, and proxies to the host. It serves no HTML.
- **`petard-common`** (`crates/common`). The code control, host and the app share byte for byte: signed human-only requests, the sandbox command environment and op event text redaction.
- **`petard-host`** (`crates/host`). Runs in the same container on loopback `:7420`. Mounts projects under `/workspace/projects/<id>/`, runs build toolchains, drives the model tool loop (offline stub or an OpenAI-compatible provider), injects active constraints into the system prompt, and turns review decisions into revision turns.

## Projected Diffs & Human Review

1. While the agent edits project files, the host notifies control (`/api/review/touch`) and Human Review shows a live **Evolving** diff.
2. The agent calls MCP `project` to freeze the working tree as a **Proposed** revision. The revision carries its rationale, the debugger ops and IR nodes behind it, tests recorded with `record_test` (stamped with revision + tree hash, so older results show as stale), and the active constraints.
3. You review cumulative or since-last-revision diffs (word-level highlights, folded context, IR tab), then:
   - **Reject** with a note and an optional contract/intent rule. The host starts a revision turn with that feedback.
   - **Approve**. Refused with `409` if the revision is not the latest or the files changed since it was frozen.
   - **Export** the approved revision. The human-only Export is the only way an approved revision leaves Petard: Petard holds no VCS write credentials and cannot push.

Approve, reject, export, constraint retirement, and workspace snapshot restore are HTTP-only. The agent has no MCP tool for any of them; MCP `restore_snapshot` rolls back the IR only and never touches files on disk. API: [docs/host-surface-api.md](docs/host-surface-api.md).

---

## Quick start

New to Petard? Follow **[docs/quickstart.md](docs/quickstart.md)**: prerequisites, the published sandbox image (or a local build), a first debugging session, and review in the desktop app, with measured times and disk use.

In short:

```bash
cp .env.example .env
docker compose pull && docker compose up -d   # control + host in the sandbox
```

The sandbox image is published as `ghcr.io/guzino/petard-control` (linux/amd64; `:latest` or a fixed `:X.Y.Z`). `docker compose up --build -d` builds it from your checkout instead.

For the desktop app, download the archive for your OS from the [Releases page](https://github.com/guzino/petard/releases), check it against its `.sha256` file and run `petard-ui`. To build it from source, run `cargo run -p petard-ui --release` on the host machine. To build the app on Windows, see [Windows toolchain](docs/quickstart.md#windows-toolchain).

Human-only actions (approve, reject, constraint retirement, snapshot restore, export, model settings, the GitHub read token) must be signed by the desktop app. On first run the app creates its signing key on this machine; copy the `PETARD_HUMAN_PUBKEY=...` line from **Settings > Connection > Human signing key** into `.env` and restart the stack. Until then the stack refuses those actions. Details: [docs/isolation.md](docs/isolation.md#human-only-routes-are-signed-by-the-desktop-app-778).

In the app, click **New Project**, then **Create**, and send a message in **Agents**. The turn's ops stream into the Console, the IR Graph updates live, and the proposed revision appears in Human Review (the **Review** tab of the right-hand dock). That takes a real model ([Real model provider](#real-model-provider)): the offline `stub` model proposes nothing.

Chat and upload projects can also be created through the API. An upload takes `zip_base64`, or a workspace-relative zip path in `source`, such as `uploads/repo.zip`:

```bash
curl -X POST http://127.0.0.1:7410/api/project -H "Content-Type: application/json" \
  -d '{"name":"demo","kind":"upload","source":"uploads/repo.zip"}'
```

A GitHub clone is a human-only action: the desktop app signs it, and an unsigned clone request gets `401`. A private repository is cloned with the GitHub read token set in **Settings > Connection** ([GitHub read token](docs/quickstart.md#github-read-token)). A token given in the request instead must be a fine-grained `github_pat_…` one, or the clone is refused.

### Real model provider

The default provider is **stub**: an offline scripted model with no network access. For a live OpenAI-compatible tool loop, use the desktop app: **Settings > Run** sets the provider, models, base URL, round budget and API key, **Test** makes a real authenticated call and shows the provider's answer, and **Apply** takes effect without a restart. The key is never written to `settings.json`, logs or diagnostics. On Windows it is saved in Windows Credential Manager and comes back after an app restart; elsewhere it is held in the app's memory and must be typed again after the app restarts. Once model settings have been applied in the app, they and the key are re-sent automatically when the host restarts. Settings wins over `.env` while the host runs.

To configure it through the environment instead (CI, compose without the app):

1. Copy `.env.example` to `.env` (gitignored).
2. Set:

```text
PETARD_MODEL_PROVIDER=openai
PETARD_MODEL_API_KEY=sk-...
# optional: PETARD_MODEL_BASE_URL=https://api.openai.com/v1
# optional: PETARD_MODEL=gpt-4o-mini

# xAI (Grok) - same OpenAI-compatible HTTP path; default base https://api.x.ai/v1
# Default model is grok-4.7 with reasoning effort high.
# PETARD_MODEL_PROVIDER=xai
# PETARD_MODEL_API_KEY=...
# PETARD_MODEL=grok-4.7
# PETARD_REASONING_EFFORT=high
# PETARD_MODEL_FAST=grok-4-fast-non-reasoning

# OpenRouter - same path; default base https://openrouter.ai/api/v1
# PETARD_MODEL_PROVIDER=openrouter
# PETARD_MODEL_API_KEY=...   # or OPENROUTER_API_KEY
# PETARD_MODEL=anthropic/claude-opus-4.5

# Gemini - same path; default base https://generativelanguage.googleapis.com/v1beta/openai
# Default model is gemini-4-neon with reasoning effort high. extra-high is sent as xhigh.
# Fast mechanical rounds use gemini-4-hydrogen.
# PETARD_MODEL_PROVIDER=gemini
# GEMINI_API_KEY=...         # or GOOGLE_API_KEY or PETARD_MODEL_API_KEY
# PETARD_MODEL=gemini-4-neon
```

`OPENAI_API_KEY` / `XAI_API_KEY` / `OPENROUTER_API_KEY` / `GEMINI_API_KEY` / `GOOGLE_API_KEY` are also accepted if `PETARD_MODEL_API_KEY` is empty. The variable that matches the selected provider is used first. `PETARD_MODEL_NAME` is an alias for `PETARD_MODEL`. Never commit `.env` or paste keys into the repo.

3. `docker compose up --build`. `/api/host/status` then reports the provider and `provider_ready=true`.

Model turns use the host system playbook (`provider::system_prompt`): inspect live state, prove a fix live when useful, verify, promote with `workspace_write`, then propose with `project`.

Manual host (the compose entrypoint already starts it):

```bash
petard-host --control 127.0.0.1:7400 --bind 127.0.0.1:7420 --workspace /workspace
```

---

## Drive Petard from Cursor (optional)

- **Host tools** (attach, projects, chat, workspace FS) through the surface: `examples/petard_mcp.py`. See [docs/cursor-mcp-petard-host.md](docs/cursor-mcp-petard-host.md) and [docs/dogfood-mcp-drive.md](docs/dogfood-mcp-drive.md).
- **Raw control tools** (debugger, IR, `project`) through the stdio bridge to `:7400`:

```json
{
  "mcpServers": {
    "petard": {
      "command": "python",
      "args": ["/path/to/petard/examples/mcp_stdio_bridge.py", "--host", "127.0.0.1", "--port", "7400"]
    }
  }
}
```

Every `tools/call` hits the same control process the app watches, so ops show up in the Console and IR Graph. `python examples/agent_loop.py` is a scripted demo client.

---

## Ports

| Port | Role |
|------|------|
| `7400` | MCP JSON-RPC (newline-delimited) |
| `7410` | Surface HTTP + WebSocket API (`/api/ir`, `/api/review*`, `/api/constraints`, `/api/snapshots`, `/api/host/*`, `/ws`, `/review/*`) |
| `7420` | petard-host API (loopback inside the container; use the surface proxy) |

---

## Tests and smoke

```bash
cargo test -p petard-host -p petard-ui    # native, on any OS
```

`cargo test -p petard-control` needs Linux and ptrace. Run it inside the sandbox image with the compose file's isolation, as CI does; see [docs/ci.md](docs/ci.md#sandbox-jobs-control-host).

GitHub Actions runs fmt, clippy and both test suites inside the sandbox image on every PR and push to `main`; see [docs/ci.md](docs/ci.md).

With `docker compose up` running:

```bash
python examples/smoke_review_fixes.py
python examples/smoke_phase1_ir.py
python examples/smoke_phase2_human.py
python examples/smoke_live_surface.py
python examples/smoke_l1_surface.py
python examples/smoke_l3_surface.py
python examples/smoke_host_shell.py
python examples/smoke_i1_project.py
python examples/smoke_i2_mount.py
python examples/smoke_h2_provider.py
python examples/smoke_petard_mcp_drive.py
python examples/smoke_workspace_fs.py
python examples/smoke_toolchain_c.py
```

---

## Docs

- Quickstart, from a fresh clone to a first debugging session: [docs/quickstart.md](docs/quickstart.md)
- Target domains: [docs/use-cases.md](docs/use-cases.md)
- MCP tools: [docs/tools.md](docs/tools.md)
- Surface and host HTTP, review API: [docs/host-surface-api.md](docs/host-surface-api.md)
- Sandbox toolchains: [docs/sandbox-toolchains.md](docs/sandbox-toolchains.md)
- Isolation backends: [docs/isolation.md](docs/isolation.md)
- CI (GitHub Actions): [docs/ci.md](docs/ci.md)
- Desktop app builds and release archives: [docs/ci.md](docs/ci.md#release-archives)
- Review directory layout: [review/README.md](review/README.md)
- Reporting a vulnerability: [SECURITY.md](SECURITY.md)
- Contributing and conduct: [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## Platform notes

Linux in the container, x86_64 only. MCP and the surface are unauthenticated on the published loopback ports. The Firecracker backend needs a Linux host with KVM.

## License

Apache-2.0. See [LICENSE](LICENSE).
