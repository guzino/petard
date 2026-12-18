# petard-ui

The Petard desktop app (egui and eframe), the only human UI. It is an HTTP and WebSocket client of the sandbox:

- the surface API on `http://127.0.0.1:7410`: host status, projects, chat, the Semantic IR (`/api/ir`), review and the rest of [docs/host-surface-api.md](../../docs/host-surface-api.md);
- the Debugger Console feed on `ws://127.0.0.1:7410/ws`.

The human-only routes it calls, such as review decisions, run control and model settings, are signed with the app's key (`src/human_key.rs`).

After you pull changes to the surface API, rebuild the sandbox so it serves the new routes: `docker compose up --build`.

## Build and run

```bash
cargo run -p petard-ui --release
```

On Windows, build from a Visual Studio Developer Prompt, or run `vcvars64.bat` first. The toolchain is described in [Windows toolchain](../../docs/quickstart.md#windows-toolchain). If Smart App Control blocks a build script, you can build the Linux binary in a container instead:

```bash
docker run --rm -v "$PWD:/src" -w /src rust:1.91.1-bookworm bash scripts/docker-build-ui.sh
```

With the sandbox running, the app polls the host status every 2 s.

## Layout

- A custom title bar (`with_decorations(false)`) with the flame mark, drag-to-move and the window buttons.
- The left nav: **Agents**, **Memory**, **IR Graph**, **Facts** and **Console**. The Console's WebSocket feed keeps buffering while another page is shown.
- The **Human Review** pane, docked beside every page.

Follow [docs/design-guidelines.md](../../docs/design-guidelines.md) for every control, color and icon.

## Brand assets

`assets/petard-logo.svg` is the source for the title bar mark, the window icon and the multi-size `assets/petard.ico` (16 to 256 px) that `build.rs` embeds in `petard-ui.exe`. After you edit the SVG, regenerate the `.ico`:

```bash
cargo test -p petard-ui --release brand::tests::regenerate_ico_asset -- --ignored
```

`bundled_ico_matches_logo_svg_render` fails if the two drift apart. `assets/petard-icon.svg` is the same flame on a black square tile, for store artwork.
