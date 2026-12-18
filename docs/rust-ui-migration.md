# Native Rust UI (R0+)

The human surface is the **Petard** native desktop app (`crates/ui`, binary `petard-ui`, egui/eframe; dark + purple/cyan). The earlier HTML session shell, operations board, and `review/dashboard.html` have been removed; the app is the only UI.

**Daemons stay:** surface `:7410`, host `:7420`, MCP/control `:7400`. The app is an HTTP/WS client only.

| Release | Ships |
|---------|--------|
| **R0** | Window chrome: brand, sidebar, footer; status ping to `/api/host/status`; material icons (no tofu) |
| R1 (partial) | Debugger Console log lines from `ws://127.0.0.1:7410/ws` (+ HTTP `/events/recent` seed); timestamped `[Agent]`/`[IR]`/`[Mem]`/`[OK]` monospace lines + Live badge |
| Agents chat | Left-nav **Agents** → host chat pane (Attach / New chat project / messages + Send) via `:7410` `/api/host/status|start`, `/api/project`, `/api/chat` |
| R1 (rest) | Ops timeline scrub + stop/step wiring |
| **R2** | Projected Diffs & Human Review: cumulative/delta source diffs, IR tab (`DIFF.ir.patch`), evidence, tests, constraints, snapshots; Approve / Reject over `/api/review*`, Commit / Create PR as the only way out (replaced by the human-only Export in #979) |
| **R3** | Semantic IR Graph panel from live `GET /api/ir` (+ delta; `/review/ir.json` fallback) |
| R4 | Memory / facts panes |

**Windows toolchain:** rustup from `static.rust-lang.org` + VS 2022 Build Tools (Microsoft) only. No unsigned MinGW. MAS-1: Smart App Control Off - native `cargo build -p petard-ui` + smoke window OK. If SAC is On, expect os error 4551 on build scripts; use `scripts/docker-build-ui.sh` or turn SAC Off/Evaluation.

Full plan (Project store): `docs/rust-ui-migration-plan.md` in the Agent-Native IDE project context.

```bash
cargo run -p petard-ui --release
```
