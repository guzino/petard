# Sandbox toolchains

**Root filesystem stays read-only.** Compilers/runtimes ship in the image. **Build artifacts and caches** land under the writable `/workspace` volume (`./workspace` on the host).

| Profile id | Tools | `exec_build` | `run_binary` |
|------------|-------|--------------|--------------|
| `none` | debugger only | error | project path or `/usr/local/bin/hello` |
| `c-gnu` | `gcc`, `g++`, `make` | `gcc -O0 -g` single or multi-TU via `sources[]`, with an object cache | ELF under project |
| `python3` | `python3` | `python3 -m py_compile` | `.py` via python3 |
| `node22` | `node`, `npm` | `node --check` | `.js` via node |
| `rust-stable` | `rustc` 1.91.1, `cargo`, `rustfmt`, `clippy` (read-only `rustup` in `/usr/local/rustup`) | `rustc` or `cargo build` | ELF under project |
| `go-stable` (aliases `go`, `golang`) | `go` 1.27.4 in `/usr/local/go` | `go build -gcflags='all=-N -l' -o <output>` of `package` (`.` or `./path`, default `.`) when `go.mod` exists, else of the single file `source` (default `main.go`); `output` defaults to `main` | ELF under project |

`GET /api/host/toolchains` lists every profile with `installed`: whether its compiler or runtime is on `PATH`. `exec_build` on a profile that is not installed fails with the reason.

Go (default-on `ARG PETARD_GO=1`, adds about 296 MB to the image uncompressed, 71 MB compressed): the official `go1.27.4.linux-amd64.tar.gz`, checked against its pinned sha256 (`GO_VERSION` and `GO_SHA256` build args, values from https://go.dev/dl/) in a separate build stage and copied into the read-only root. `--build-arg PETARD_GO=0` leaves `/usr/local/go` empty and `go-stable` reports `installed: false`. Go builds keep the default compressed DWARF, which the debugger reads. `exec_test` is not offered for `go-stable` yet.

Go build inputs: `exec_build` refuses a `package` whose directory, its module's `go.mod` (the nearest one from the package directory up to the project root), or any file in the package directory (in every directory below it for `/...`) is a symlink that resolves outside the project. A symlinked directory that the build reaches through an import (for example `lib -> /outside/lib` imported as `example.com/t/lib`) is not restricted, like a `go.mod` `replace`. A single-file `source` is resolved the same way. The build ignores the host process's Go settings: `GOFLAGS` (for example `-toolexec`) is cleared and `GOENV=off` skips any `go env -w` file. `GOWORK=off`: a `go.work`, in the project, above it or named by the host's `GOWORK`, adds no module to the build (#573). A project with no `go.mod` of its own is refused when a directory above the project root (as given or physically) holds one: Go would build it as a package of that outer module and could compile its other packages. The error names the outer `go.mod`; give the project its own (`go mod init <name>`) or remove the outer one. The build of such a project then runs with `-overlay`, which puts a generated `go.mod` (no requirements, the installed Go version) at the project root, so Go's own module lookup stops there and an outer `go.mod` that appears after the check is never read. `GO111MODULE=on` is always set, whatever petard-host inherits: GOPATH mode would build relative imports (`import "../../x"`) and `$GOPATH/src` packages, both outside the project. A single file with no `go.mod` builds against the standard library only.

Known limits of the review boundary (#573, accepted policy): code a build pulls in by these means is not scoped to the project, and a reviewer sees only the project's files.
- A symlinked directory reached through an import (`lib -> /outside/lib`, imported as `example.com/t/lib`).
- A `go.mod` `replace` with a relative or absolute path.
- A project whose own `go.mod` is deleted while a build runs, with a `go.mod` above the project root: the build saw the project's `go.mod` when it started and does not use the overlay, so Go's lookup can reach the outer one. This needs a deletion inside the project and a writer above it at the same moment.
- A `vendor/` directory, or a package directory inside it, that is a symlink resolving outside the project: with `-mod=vendor` (the default when `vendor/modules.txt` is present) the vendored packages are compiled from wherever the link points.
- `CC`, `CXX`, `CGO_CFLAGS`, `CGO_CPPFLAGS`, `CGO_LDFLAGS` and the rest of the cgo environment petard-host inherits: they reach cgo builds as they are.
- A C `#include "../.."` (or an absolute one), in every toolchain.

Native build dependencies (default-on `ARG PETARD_RUST_NATIVE_DEPS=1` in `Dockerfile`, ~85 MB): `pkg-config`, `libdbus-1-dev`, `protobuf-compiler`, `cmake`, and `perl`. Pass `--build-arg PETARD_RUST_NATIVE_DEPS=0` for a slim image without native crate build tools.

Caches and temporary files:

- Language: `CARGO_HOME=/workspace/.cargo`, `NPM_CONFIG_CACHE=/workspace/.npm`, `PIP_CACHE_DIR=/workspace/.pip`, `GOCACHE=/workspace/.gocache`, `GOPATH=/workspace/.go` (module cache in `/workspace/.go/pkg/mod`), `GOTOOLCHAIN=local` (never download another Go). `docker-compose.strong.yml` adds `GOPROXY=off`, so Go builds there use only vendored or already-cached modules.
- Build scratch: `TMPDIR=/workspace/.petard/tmp` (created on startup inside the writable `/workspace` volume so heavy proc-macro, linker, and vendored OpenSSL builds do not exhaust the 128 MB `/tmp` tmpfs under `read_only: true`)
- **c-gnu object cache:** content fingerprint in `.petard/build-cache.json`; per-TU objects in `.petard/obj/`. Unchanged sources return `cache=hit` without recompile; one edited TU returns `cache=partial` and rebuilds only that object before relink.
- Response fields: `cache` (`hit`|`partial`|`link`|`miss`), `build_ms`, `objects_rebuilt`, `fingerprint`
- Host status: `build_cache_hits`, `build_cache_misses`, `last_build_ms`, `last_build_cache`, `speculative_rebuilds`, `speculative_rebuild_joined`, `rebuilds_this_turn`
- Speculative rebuild: after live `write_memory` + `workspace_write`, host may start `exec_build(last_build_args)` in the background and join it for host-local verify

Timeouts and host sizing (configurable via `.env` / `docker-compose.yml`):

- `PETARD_BUILD_TIMEOUT_SECS` (default `600`, max clamp `3600`): build timeout for `exec_build`
- `PETARD_TEST_TIMEOUT_SECS` (default `900`, max clamp `3600`): verification timeout for `exec_test`
- `CARGO_BUILD_JOBS` (optional): cap parallel Cargo compile jobs on low-RAM hosts
- Host resources for large Cargo repos (for example vendored OpenSSL, BDK, Tokio, UniFFI): allocate at least **8 GB RAM** to Docker and **10 GB free disk** under `./workspace` (`target/` stays inside `/workspace/projects/<id>/target`, ignored by Human Review)

Seccomp (`seccomp/ptrace.json`) allows `vfork` so gcc/rustc can spawn their helper compilers. A Go program with goroutines, timers and an `os/exec` child runs under `launch` with this profile unchanged (`go_binary_launches_and_is_detected`).

## API

- `GET /api/host/toolchains`: the profile list
- `POST /api/host/exec_build`: `{ source?, sources?, output?, force?, package?, lib?, locked?, release?, features?, timeout_secs? }` using active project toolchain
- `POST /api/host/exec_test`: structured allowlisted verification (`kind: test|fmt|clippy|check`, `lib`, `package`, `filter`, `skip`, `locked`, `timeout_secs`) that records pass/fail evidence into Human Review
- `POST /api/host/run_binary`: `{ path, args? }`
- `POST /api/project`: optional `toolchain` field

Model tools: `exec_build`, `exec_test`, `run_binary` (plus `workspace_*`). Their ops reach the live event feed (Debugger Console) via `/events/host_op`.

## Smoke

```bash
python examples/smoke_toolchain_c.py
python examples/smoke_toolchain_cache.py
```
