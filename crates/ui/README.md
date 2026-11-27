# petard-ui (R0)

Native desktop shell for Petard IDE (egui/eframe). Talks to existing loopback APIs:

- Surface `http://127.0.0.1:7410` (`/api/host/status`, later `/ws`)
- Host `http://127.0.0.1:7420/status` (fallback)

Control/host daemons are unchanged. HTML `/board` stays until native parity.

## Toolchain (Windows)

Use only signed/trusted installers so Smart App Control does not block UnknownApp:

- [rustup](https://rust-lang.org/tools/install) from `https://static.rust-lang.org` (MSVC host: `x86_64-pc-windows-msvc`)
- [Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) with the **Desktop development with C++** / VCTools workload (provides `link.exe` + Windows SDK)

Do **not** use unsigned third-party linkers (random GitHub MinGW zips, scoop/choco mirrors).

If `cargo build` fails with `os error 4551` / Application Control blocking `build_script_build.exe`, Smart App Control is blocking freshly linked unsigned build scripts. Fix on the machine: set Smart App Control to Off or Evaluation (Windows Security), or build inside the official `rust` Docker image:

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

Top brand/session/isolation chrome, left nav, IR + console stubs, human-review stub, footer transport strip. See Project store plan `docs/rust-ui-migration-plan.md`.
