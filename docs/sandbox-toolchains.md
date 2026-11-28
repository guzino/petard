# Sandbox toolchains (T0–T5)

**Root filesystem stays read-only.** Compilers/runtimes ship in the image. **Build artifacts and caches** land under the writable `/workspace` volume (`./workspace` on the host).

| Profile id | Tools | `exec_build` | `run_binary` |
|------------|-------|--------------|--------------|
| `none` | debugger only | error | project path or `/usr/local/bin/hello` |
| `c-gnu` | `gcc`, `g++`, `make` | `gcc -O0 -g` single or multi-TU via `sources[]`; P3 object cache | ELF under project |
| `python3` | `python3` | `python3 -m py_compile` | `.py` via python3 |
| `node22` | `node`, `npm` | `node --check` | `.js` via node |
| `rust-stable` | `rustc` 1.91.1, `cargo`, `rustfmt`, `clippy` (read-only `rustup` in `/usr/local/rustup`) | `rustc` or `cargo build` | ELF under project |

Native build dependencies (default-on `ARG PETARD_RUST_NATIVE_DEPS=1` in `Dockerfile`, ~85 MB): `pkg-config`, `libdbus-1-dev`, `protobuf-compiler`, `cmake`, and `perl`. Pass `--build-arg PETARD_RUST_NATIVE_DEPS=0` for a slim image without native crate build tools.

Caches and temporary files:

- Language: `CARGO_HOME=/workspace/.cargo`, `NPM_CONFIG_CACHE=/workspace/.npm`, `PIP_CACHE_DIR=/workspace/.pip`
- Build scratch: `TMPDIR=/workspace/.petard/tmp` (created on startup inside the writable `/workspace` volume so heavy proc-macro, linker, and vendored OpenSSL builds do not exhaust the 128 MB `/tmp` tmpfs under `read_only: true`)
- **P3 c-gnu:** content fingerprint in `.petard/build-cache.json`; per-TU objects in `.petard/obj/`. Unchanged sources return `cache=hit` without recompile; one edited TU returns `cache=partial` and rebuilds only that object before relink.
- Response fields: `cache` (`hit`|`partial`|`link`|`miss`), `build_ms`, `objects_rebuilt`, `fingerprint`
- Host status: `build_cache_hits`, `build_cache_misses`, `last_build_ms`, `last_build_cache`, `speculative_rebuilds`, `speculative_rebuild_joined`, `rebuilds_this_turn`
- Speculative rebuild: after live `write_memory` + `workspace_write`, host may start `exec_build(last_build_args)` in the background and join it for host-local verify

Timeouts and host sizing (configurable via `.env` / `docker-compose.yml`):

- `PETARD_BUILD_TIMEOUT_SECS` (default `600`, max clamp `3600`): build timeout for `exec_build`
- `PETARD_TEST_TIMEOUT_SECS` (default `900`, max clamp `3600`): verification timeout for `exec_test`
- `CARGO_BUILD_JOBS` (optional): cap parallel Cargo compile jobs on low-RAM hosts
- Host resources for large Cargo repos (for example vendored OpenSSL, BDK, Tokio, UniFFI): allocate at least **8 GB RAM** to Docker and **10 GB free disk** under `./workspace` (`target/` stays inside `/workspace/projects/<id>/target`, ignored by Human Review)

Seccomp (`seccomp/ptrace.json`) allows `vfork` so gcc/rustc can spawn their helper compilers.

## API

- `GET /api/host/toolchains` -- profile list
- `POST /api/host/exec_build` -- `{ source?, sources?, output?, force?, package?, lib?, locked?, release?, features?, timeout_secs? }` using active project toolchain
- `POST /api/host/exec_test` -- structured allowlisted verification (`kind: test|fmt|clippy|check`, `lib`, `package`, `filter`, `skip`, `locked`, `timeout_secs`) that records pass/fail evidence into Human Review
- `POST /api/host/run_binary` -- `{ path, args? }`
- `POST /api/project` -- optional `toolchain` field

Model tools: `exec_build`, `exec_test`, `run_binary` (plus `workspace_*`). Their ops reach the live event feed (Debugger Console) via `/events/host_op`.

## Smoke

```bash
python examples/smoke_toolchain_c.py
python examples/smoke_toolchain_cache.py
```
