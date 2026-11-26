# Sandbox toolchains (T0–T5)

**Root filesystem stays read-only.** Compilers/runtimes ship in the image. **Build artifacts and caches** land under the writable `/workspace` volume (`./workspace` on the host).

| Profile id | Tools | `exec_build` | `run_binary` |
|------------|-------|--------------|--------------|
| `none` | debugger only | error | project path or `/usr/local/bin/hello` |
| `c-gnu` | `gcc`, `g++`, `make` | `gcc -O0 -g -o <output> <source\|sources[]>` | ELF under project |
| `python3` | `python3` | `python3 -m py_compile` | `.py` via python3 |
| `node22` | `node`, `npm` | `node --check` | `.js` via node |
| `rust-stable` | `rustc`, `cargo` | `rustc` or `cargo build` | ELF under project |

Caches: `CARGO_HOME=/workspace/.cargo`, `NPM_CONFIG_CACHE=/workspace/.npm`, `PIP_CACHE_DIR=/workspace/.pip`.

Seccomp (`seccomp/ptrace.json`) allows `vfork` so gcc/rustc can spawn their helper compilers.

## API

- `GET /api/host/toolchains` — profile list
- `POST /api/host/exec_build` — `{ source?, output? }` using active project toolchain
- `POST /api/host/run_binary` — `{ path, args? }`
- `POST /api/project` — optional `toolchain` field

Model tools: `exec_build`, `run_binary` (plus workspace_*). Board strips via `/events/host_op`.

## Smoke

```bash
python examples/smoke_toolchain_c.py
```

Writes `bugsum.c`, builds with `c-gnu`, launches under ptrace, sets a breakpoint, continues.
