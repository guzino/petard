# Sandbox toolchains (T0–T5)

**Root filesystem stays read-only.** Compilers/runtimes ship in the image. **Build artifacts and caches** land under the writable `/workspace` volume (`./workspace` on the host).

| Profile id | Tools | `exec_build` | `run_binary` |
|------------|-------|--------------|--------------|
| `none` | debugger only | error | project path or `/usr/local/bin/hello` |
| `c-gnu` | `gcc`, `g++`, `make` | `gcc -O0 -g` single or multi-TU via `sources[]`; P3 object cache | ELF under project |
| `python3` | `python3` | `python3 -m py_compile` | `.py` via python3 |
| `node22` | `node`, `npm` | `node --check` | `.js` via node |
| `rust-stable` | `rustc`, `cargo` | `rustc` or `cargo build` | ELF under project |

Caches:

- Language: `CARGO_HOME=/workspace/.cargo`, `NPM_CONFIG_CACHE=/workspace/.npm`, `PIP_CACHE_DIR=/workspace/.pip`
- **P3 c-gnu:** content fingerprint in `.petard/build-cache.json`; per-TU objects in `.petard/obj/`. Unchanged sources return `cache=hit` without recompile; one edited TU returns `cache=partial` and rebuilds only that object before relink.
- Response fields: `cache` (`hit`|`partial`|`link`|`miss`), `build_ms`, `objects_rebuilt`, `fingerprint`
- Host status: `build_cache_hits`, `build_cache_misses`, `last_build_ms`, `last_build_cache`, `speculative_rebuilds`, `speculative_rebuild_joined`, `rebuilds_this_turn`
- Speculative rebuild: after live `write_memory` + `workspace_write`, host may start `exec_build(last_build_args)` in the background and join it for host-local verify

Seccomp (`seccomp/ptrace.json`) allows `vfork` so gcc/rustc can spawn their helper compilers.

## API

- `GET /api/host/toolchains` — profile list
- `POST /api/host/exec_build` — `{ source?, sources?, output?, force? }` using active project toolchain
- `POST /api/host/run_binary` — `{ path, args? }`
- `POST /api/project` — optional `toolchain` field

Model tools: `exec_build`, `run_binary` (plus workspace_*). Their ops reach the live event feed (Debugger Console) via `/events/host_op`.

## Smoke

```bash
python examples/smoke_toolchain_c.py
python examples/smoke_toolchain_cache.py
```
