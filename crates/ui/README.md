# petard-ui (R0)

Native desktop shell for Petard IDE (egui/eframe). Talks to existing loopback APIs:

- Surface `http://127.0.0.1:7410` (`/api/host/status`, `/api/host/start`, `/api/project`, `/api/chat`, `/api/ir`) and `ws://127.0.0.1:7410/ws` (Debugger Console log lines)
- Host `http://127.0.0.1:7420` equivalents (fallback when surface is down)
- Agents nav: host chat pane (messages + input) over those APIs
- IR Graph nav: paints live `GET /api/ir` (falls back to `/review/ir.json` if the feed route is missing)

Control/host daemons are unchanged. HTML `/board` stays until native parity. After pulling IR feed changes, rebuild the surface container so `/api/ir` is present (`docker compose up --build`).

## Toolchain (Windows)

Use only signed/trusted installers so Smart App Control does not block UnknownApp:

- [rustup](https://rust-lang.org/tools/install) from `https://static.rust-lang.org` (MSVC host: `x86_64-pc-windows-msvc`)
- [Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) with the **Desktop development with C++** / VCTools workload (provides `link.exe` + Windows SDK)

Do **not** use unsigned third-party linkers (random GitHub MinGW zips, scoop/choco mirrors).

Smart App Control must be **Off** or **Evaluation** on the dogfood machine (MAS-1 confirmed Off). If you still see `os error 4551` blocking `build_script_build.exe`, check Windows Security. Fallback verify:

```bash
docker run --rm -v "%CD%:/src" -w /src rust:1.88-bookworm bash scripts/docker-build-ui.sh
```

## Run

```bash
# After vcvars64.bat (or from a VS Developer Prompt)
cargo run -p petard-ui --release
```

With daemons up (`docker compose up`), the top bar polls host status every 2s.

## Layout (R0)

Custom title bar (`decorations = false`): flame mark from `assets/petard-logo-flame.svg` (transparent, tight crop) as window icon + header logo, drag-to-move, min/max/close. Left nav (**IR Graph** = live semantic graph from `/api/ir`; Memory / Facts stubs; **Agents** = host chat; **Console** = Debugger Console timestamped log). Console is a nav page only (no permanent bottom console card); the WS bus keeps buffering while other pages are selected. Human-review stub (shows IR selection details) and footer transport strip stay global. Icons use `egui_material_icons` (plus drawn status dots) so mockup chrome never shows tofu. See Project store plan `docs/rust-ui-migration-plan.md` / `docs/console-nav-plan.md`.
