# Petard agent guide

Petard is an agent-native development environment for the six domains in [docs/use-cases.md](docs/use-cases.md). It is not a file-centric AI text editor. Code, commits and PRs follow [docs/engineering-guidelines.md](docs/engineering-guidelines.md); UI work follows [docs/design-guidelines.md](docs/design-guidelines.md).

## Design rules

- **Runtime state first, files second.** Show live process state, memory, breakpoints, registers, Semantic IR causality and in-memory proof before file trees, tabs or editor chrome.
- **Prove in memory first.** Keep the target under debugger control and test a hypothesis in memory before the fix goes into source.
- **Frozen revisions and human gates.** Every proposed change stays reviewable as a frozen revision backed by runtime, IR and test evidence. These are signed human actions over HTTP only, never MCP agent tools:
  - approval and rejection;
  - hunk discard;
  - constraint retirement;
  - workspace snapshot restore;
  - re-pinning an unreadable review base to HEAD;
  - any clone or Fetch that uses the person's GitHub read token.

  The one agent-side restore is MCP `restore_snapshot`. It rolls back the IR only, never the workspace, and only the coordinator gets it. An approved revision leaves the review store only through the human-only Export. Petard holds no VCS write credentials, so changes leave the sandbox only through Export.
- **Sandbox isolation.** Intrusive debugging and memory writes stay inside the container or microVM sandbox, never on the host.
- **Domain fit.** When a generic editor habit and a domain-native workflow conflict, pick the one that works better for the six domains.

## Repo conventions

- **Product name:** always `Petard`, never `Petard IDE`. `crates/control/tests/agent_rules.rs` checks this.
- **UI architecture:** the native desktop app (`crates/ui`, `petard-ui`, egui) is the only human UI. It keeps the flat dark palette (`#0B0D11`) with no decorative card chrome, dark scrollbars and DPI-aware vector icons. Build every control from `crate::shell` and `crate::widgets`, never raw egui widgets or per-screen colors.
- **No HTML:** `petard-control` (`:7410`) serves JSON and WebSocket APIs only, never HTML pages. `crates/control/tests/agent_rules.rs` checks that no control source sets an HTML content type.
- **Project scoping:** review state, feedback, tests and constraints are scoped per project.

## Scope

Stay inside the assigned task. Do not add speculative features, and do not hold up routine bug fixes or build and CI work over product direction.
