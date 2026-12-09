# petard-ui (R0)

Native desktop shell for Petard (egui/eframe). Talks to existing loopback APIs:

- Surface `http://127.0.0.1:7410` (`/api/host/status`, `/api/project`, `/api/chat`, `/api/ir`; the human-only routes it calls, such as review decisions, run control and model settings, are signed with the app's key, see `src/human_key.rs`) and `ws://127.0.0.1:7410/ws` (Debugger Console log lines)
- Host `http://127.0.0.1:7420` equivalents (fallback when surface is down)
- Agents nav: host chat pane (messages + input) over those APIs
- IR Graph nav: paints live `GET /api/ir` (falls back to `/review/ir.json` if the feed route is missing)

Control/host daemons serve the native surface directly. After pulling surface API changes, rebuild the surface container so the latest routes are present (`docker compose up --build`).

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

Custom title bar (`decorations = false`): flame mark from `assets/petard-logo.svg` (vector, transparent, tight crop) as window icon + header logo, drag-to-move, min/max/close. Left nav (**IR Graph** = live semantic graph from `/api/ir`; Memory / Facts stubs; **Agents** = host chat; **Console** = Debugger Console timestamped log). Console is a nav page only (no permanent bottom console card); the WS bus keeps buffering while other pages are selected. Human-review stub (shows IR selection details) and footer transport strip stay global. Icons use `egui_material_icons` (plus drawn status dots) so mockup chrome never shows tofu. See Project store plan `docs/rust-ui-migration-plan.md` / `docs/console-nav-plan.md`.

Brand assets: `assets/petard-logo.svg` is the source for the titlebar mark, the runtime window icon, and the multi-size `assets/petard.ico` (16..256 px) that `build.rs` embeds in `petard-ui.exe`. After editing the SVG, regenerate the `.ico` with `cargo test -p petard-ui --release brand::tests::regenerate_ico_asset -- --ignored`; `bundled_ico_matches_logo_svg_render` fails if they drift. `assets/petard-icon.svg` is the same flame on a black square tile, for app-store style artwork.
