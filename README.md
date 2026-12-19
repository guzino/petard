<p align="center">
  <img src="crates/ui/assets/petard-logo.svg" alt="Petard flame logo" width="96">
</p>

<h1 align="center">Petard</h1>

<p align="center">
  <strong>The agent-native development environment for code that has to be right.</strong><br>
  An AI agent builds, runs and debugs live processes in a sandbox. You review the evidence and approve every change.
</p>

<p align="center">
  <a href="https://github.com/guzino/petard/releases"><img src="https://img.shields.io/github/v/release/guzino/petard?color=7c4dff&label=release" alt="Latest release"></a>
  <a href="https://github.com/guzino/petard/actions/workflows/ci.yml"><img src="https://github.com/guzino/petard/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-2dd4bf" alt="Apache-2.0 license"></a>
</p>

<p align="center">
  <a href="#get-started">Get started</a> ·
  <a href="https://github.com/guzino/petard/releases">Download</a> ·
  <a href="docs/quickstart.md">Quickstart</a> ·
  <a href="#documentation">Docs</a>
</p>

<p align="center">
  <img src="docs/images/review.png" alt="Petard with the agent's finished turn on the left and the proposed one-line fix, its cause, evidence and Approve button in Human Review on the right" width="100%">
</p>

## How it works

1. **Ask.** Describe the bug or the change. The agent builds your project and runs it under a real debugger, inside an isolated Linux sandbox.
2. **Prove.** It stops the live process, reads memory and registers, and can test a fix in memory before it edits a file.
3. **Review.** The fix arrives as a frozen revision with its cause, evidence and test results. You approve it, or reject it with a note.

## A look inside

### Answers from the running program

The agent sets breakpoints and reads real values instead of guessing from source. Every tool call stays in the chat, and the Context pane shows what fills the model's window.

<img src="docs/images/agents.png" alt="Agents page: the agent reports the live values of n, i and sum at a breakpoint, with the Context pane open beside the chat" width="100%">

### Live memory, down to the byte

Browse the paused process: address space, hex, registers and stack. The bytes the agent read or wrote are marked, so you can check its work.

<img src="docs/images/memory.png" alt="Memory page: the stack of the paused process in hex, with the 12 bytes the agent read underlined" width="100%">

### See how it fits together

The Semantic IR Graph links processes, modules, memory, breakpoints and reads as the session runs. A proposed change points back to this evidence.

<img src="docs/images/ir-graph.png" alt="IR Graph page: the bugsum process linked to its modules, thread, breakpoint, memory read and stack" width="100%">

<sub>The screenshots show the real app and debugger working on the bundled sample <a href="targets/bugsum/bugsum.c"><code>bugsum.c</code></a>. The agent's messages and tool calls were scripted for the demo.</sub>

## Built for

| Work | What Petard gives you |
|---|---|
| **Systems and low-level code** | Live state for drivers, runtimes, compilers and databases |
| **Memory-unsafe and security-sensitive code** | Check the real heap and stack, then propose a minimal patch |
| **State-dependent and concurrency bugs** | Stop at the moment that matters and inspect shared state |
| **Reverse engineering** | Control a live binary and relate its behavior to source |
| **Regulated codebases** | Every change carries its evidence and a human decision |

More in [use cases](docs/use-cases.md).

## Get started

You need Docker on an **x86_64** machine. Apple Silicon Macs cannot run the sandbox.

**1. Start the sandbox**

```bash
git clone https://github.com/guzino/petard.git
cd petard
cp .env.example .env
docker compose pull
docker compose up -d
```

**2. Open the app**

Download it for Windows or Linux from [Releases](https://github.com/guzino/petard/releases), unpack it and run `petard-ui`. The builds are not signed yet, so your system may show a warning; [check the download](docs/quickstart.md#4-review-in-the-desktop-app) against its `.sha256` file.

**3. Connect your key and a model**

- In **Settings > Connection > Human signing key**, copy the `PETARD_HUMAN_PUBKEY=...` line into `.env` and run `docker compose up -d` again. The sandbox then accepts approvals only from your app.
- In **Settings > Run**, choose OpenAI, xAI, OpenRouter, Gemini or another OpenAI-compatible provider and add your API key.

**4. Create a project**

Click **New Project**, then **Create**, and tell the agent what to do.

The [quickstart](docs/quickstart.md) covers each step in detail, including building from source.

## You stay in control

- **The agent cannot approve its own work.** Approve, reject and Export are signed by your desktop app and are not available to the agent as tools.
- **The debugging stays in the sandbox.** The agent, the debugger and your program run in a container with restricted privileges, not on your machine.
- **Nothing is pushed for you.** Petard holds no GitHub write access. An approved change leaves only when you export it.

Read more about [isolation](docs/isolation.md) and [security](SECURITY.md).

## Documentation

| Topic | Guides |
|---|---|
| **Start** | [Quickstart](docs/quickstart.md) · [Configuration and model providers](docs/configuration.md) · [Sandbox toolchains](docs/sandbox-toolchains.md) |
| **Understand** | [Architecture](docs/architecture.md) · [Use cases](docs/use-cases.md) · [Isolation](docs/isolation.md) |
| **Integrate** | [Use from Cursor or another MCP client](docs/cursor-mcp-petard-host.md) · [MCP tools](docs/tools.md) · [HTTP API](docs/host-surface-api.md) |
| **Contribute** | [Contributing](CONTRIBUTING.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [Tests and CI](docs/ci.md) |

## License

[Apache-2.0](LICENSE)
