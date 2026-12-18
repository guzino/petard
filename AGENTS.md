# Petard Agent Guide

Read this alongside [docs/use-cases.md](docs/use-cases.md), [docs/engineering-guidelines.md](docs/engineering-guidelines.md), and [docs/design-guidelines.md](docs/design-guidelines.md) whenever scoping features, designing UI layouts, choosing tools, or reviewing PRs.

## Product Destination

**Petard is not a generic file-centric AI text editor.** It is an agent-native development environment built specifically for engineers working in six high-leverage domains:

1. **Systems / low-level code** (kernels, drivers, runtimes, compilers, databases)
2. **Security-sensitive / memory-unsafe code** (heap/stack inspection, exploit verification, minimal provable patches)
3. **Hard-to-reproduce / state-dependent bugs** (persistent live debugger control instead of edit -> rebuild -> hope)
4. **Regulated / high-accountability environments** (finance, medical, aerospace tooling, defense)
5. **Performance / concurrency debugging** (stop at the exact state, inspect shared memory, prove hypotheses in memory before editing source)
6. **Binary / reverse-engineering assisted work** (correlate live runtime behavior, memory, and Semantic IR with projected source)

## Design Heuristics

Apply these on every feature, tool, and UI decision:

- **Runtime state first, files second.** Surface live process state, memory, breakpoints, registers, Semantic IR causality, and in-memory proof over traditional file trees, tabs, or text-editor chrome.
- **Live continuity and in-memory proving.** Prefer keeping the target process under debugger control and testing hypotheses in memory before promoting fixes to source.
- **Frozen, evidence-linked projected diffs with hard human gates.** Every proposed change must remain reviewable as a frozen revision backed by runtime/IR/test provenance. Approval, rejection, hunk discard, constraint retirement, workspace snapshot restore, re-pinning an unreadable review base to HEAD, and any clone or Fetch that uses the person's GitHub read token stay strictly HTTP-only, signed human actions (never MCP agent tools). The one agent-side restore is MCP `restore_snapshot`, which rolls back the IR only, never the workspace, and is offered to the coordinator only. An approved revision leaves the review store only through the human-only Export. Petard holds no VCS write credentials; changes leave the sandbox only through Export.
- **Strict sandbox isolation for intrusive debugging.** Aggressive debugging and memory writes stay inside the container or microVM sandbox so the agent can debug deeply without exposing the host.
- **Beat file-centric tools for our domains.** When choosing between generic editor familiarity and a domain-native workflow, ask: *"Does this workflow outperform traditional file-centric IDEs and coding agents for our six target domains?"*

## Repo Conventions

- **Product name:** always **`Petard`** (never `Petard IDE`).
- **UI architecture:** the native desktop app (`crates/ui`, `petard-ui`, egui) is the only human UI. Keep the flat dark neon palette (`#0B0D11`) without decorative card chrome, with consistent dark-neon scrollbars and crisp DPI-aware iconography.
- **Design system:** follow [docs/design-guidelines.md](docs/design-guidelines.md). The Agents chat palette is the reference; build every control from the shared kit (`crate::shell` / `crate::widgets`), never raw egui widgets or surface-specific colors, and draw icons as vectors, never text glyphs.
- **No HTML dashboard regressions:** `petard-control` (`:7410`) serves JSON and WebSocket APIs only, never HTML pages.
- **Boundaries & hygiene:** enforce per-project scoping on review state/feedback/tests/constraints, keep commits/PRs UTF-8 with `[Role]` prefixes, and follow [docs/engineering-guidelines.md](docs/engineering-guidelines.md).

## Scope Discipline

Use this guide to steer design trade-offs, defaults, and UI direction within the assigned task. Do not invent speculative features outside task scope, and do not stall routine bug fixes or build/CI plumbing with scope lectures.
