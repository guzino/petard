# Native Rust UI migration (R0+)

Petard is moving the human surface from the HTML board/shell toward a **native egui desktop app** (`crates/ui`, binary `petard-ui`) that matches the Petard IDE mockup (dark + purple/cyan).

**Daemons stay:** surface `:7410`, host `:7420`, MCP/control `:7400`. The UI is an HTTP/WS client only.

| Release | Ships |
|---------|--------|
| **R0** (this work) | Window chrome: brand, sidebar, IR/console/review stubs, footer; status ping to `/api/host/status`; material icons (no tofu) |
| R1 (partial) | Debugger Console mockup log lines from `ws://127.0.0.1:7410/ws` (+ HTTP `/events/recent` seed); timestamped `[Agent]`/`[IR]`/`[Mem]`/`[OK]` monospace lines + Live badge; board strips rejected (HTML `/board` keeps airport UI) |
| Agents chat | Left-nav **Agents** → host chat pane (Attach / New chat project / messages + Send) via `:7410` `/api/host/status|start`, `/api/project`, `/api/chat` |
| R1 (rest) | Ops timeline scrub + stop/step wiring |
| R2 | Human review drawer with project diff; Approve/Reject (needs API) |
| R3 | Semantic IR graph panel in `petard-ui` from live `GET /api/ir` (+ delta; `/review/ir.json` fallback). Rebuild surface after feed lands. |
| R4 | Memory / facts panes |

HTML `/board` remains until parity (dual-run).

**Windows toolchain:** rustup from `static.rust-lang.org` + VS 2022 Build Tools (Microsoft) only. No unsigned MinGW. MAS-1: Smart App Control Off - native `cargo build -p petard-ui` + smoke window OK. If SAC is On, expect os error 4551 on build scripts; use `scripts/docker-build-ui.sh` or turn SAC Off/Evaluation.

Full plan (Project store): `docs/rust-ui-migration-plan.md` in the Agent-Native IDE project context. Target mockup: `docs/petard-ide-target.jpg` / `media/design/petard-ide-target.jpg` there.

```bash
cargo run -p petard-ui
```
