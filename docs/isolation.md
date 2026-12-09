# Isolation backends (Phase 3)

Petard records the isolation backend on the IR as `sandbox_backend`. The control process itself still runs Linux+ptrace; the backend names the sandbox that wraps it.

| Backend | How to run | Notes |
|---------|------------|-------|
| `docker` (default) | `docker compose up --build` | Phase 0-2 path. MCP `7400` and surface `7410` published on `127.0.0.1`, bind mounts for workspace/review. |
| `strong-docker` | `docker compose -f docker-compose.yml -f docker-compose.strong.yml up --build` | Equivalent hardening without Firecracker: `network_mode: none` (MCP only via published port from the base file - use the strong overlay on Linux Engine), tighter tmpfs, no outbound. On Docker Desktop, prefer documented limits in README. |
| `firecracker` | Linux host with KVM; see `sandbox/firecracker/` | MicroVM option. Not available on Docker Desktop / Windows MAS-1 without nested virt. |

Set the label the control process records:

```bash
# compose
environment:
  PETARD_SANDBOX: strong-docker

# or CLI inside the image
petard-control --sandbox-backend firecracker ...
```

## seccomp profile

`seccomp/ptrace.json` applies to everything in the container: `petard-control`, the agent's terminal and every target. It allows what ordinary programs use (POSIX timers, `sigwait`, SysV and POSIX IPC, `sched_setaffinity`, `memfd_create`, `inotify`, `signalfd`, a target's own seccomp filters, socket `shutdown`, xattrs, NUMA memory policy, memory protection keys). It is modelled on Docker's default profile, plus `ptrace`, `process_vm_*`, `kcmp`, `pidfd_getfd` and `process_madvise`. Namespaces stay closed: `clone` is allowed only without namespace flags, `clone3` returns ENOSYS so glibc falls back to `clone`, and `unshare`, `setns` and `mount` are denied. `personality` accepts Docker's values plus `ADDR_NO_RANDOMIZE`, so a launch can turn ASLR off. Not allowed: `perf_event_open`, `userfaultfd`, `io_uring_*`.

## Published ports

Both compose files (`docker-compose.yml` and the `docker-compose.strong.yml` overlay) publish MCP `:7400` and the surface API `:7410` on the Docker host's loopback only:

```yaml
ports:
  - "127.0.0.1:7400:7400"
  - "127.0.0.1:7410:7410"
```

Inside the container both still listen on `0.0.0.0`, which Docker port forwarding needs. Other machines on the LAN cannot reach either port. Local processes on the Docker host can:

- MCP `:7400` is unauthenticated and sits outside the host Mutation Gate. A client that connects directly skips host run control, so only `petard-host` should use it.
- Surface `:7410` routes are open to local callers except the host-only routes guarded by `PETARD_HOST_TOKEN` (see `docs/host-surface-api.md`).
- A human-session token for human-mutating routes and MCP auth on `:7400` are deferred to Memory tab phase M5.

To reach the stack from another machine, tunnel to loopback (for example `ssh -L 7410:127.0.0.1:7410`) rather than publishing on `0.0.0.0`.

## Secrets and the agent's shell (#772)

petard-control, petard-host, the agent's `terminal` commands, `continue` triggers and every target run in one container, as one uid (`petard`). The container is given the host token (`PETARD_HOST_TOKEN`), the model API keys (`PETARD_MODEL_API_KEY`, `OPENAI_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`) and possibly GitHub credentials. What keeps them from the agent:

- **Agent commands get an allowlisted environment.** `terminal` commands and `continue` triggers start from an empty environment plus one shared policy (`crates/control/src/sandbox_env.rs`, compiled into both daemons): `PATH`, `HOME`, `USER`, `SHELL`, `TERM`, `LANG`/`LC_*`, the temp dirs, the C/C++ toolchain and `pkg-config` variables, `CARGO_*`, `RUST*`, `RUSTUP_*`, the Go, Node, Python and Java variables, proxies, CA bundles and sanitizer options. A secret-named variable is dropped even when allowlisted (`CARGO_REGISTRY_TOKEN`): `*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `*_PASS`, `*_PASSWD`, `*_CREDENTIALS`, `*_AUTHTOKEN`, and the variables above by name. Petard's own configuration (`PETARD_*`) is not passed either. A variable a build needs that is not on the list has to be set in the command itself (`FOO=1 make`).
- **The daemons drop secrets from their own environment at startup.** Each reads what it needs (petard-control the host token; petard-host the host token, model keys and GitHub credentials) and removes every secret-named variable from its environment before it starts anything, so `run_binary`, the build and test tools, a debugger `launch`, git and MCP servers inherit none either.
- **The daemons are non-dumpable.** Removing a variable does not change `/proc/<pid>/environ`, which shows the environment the process started with, and any process of the same uid can read that file and `/proc/<pid>/mem`. Both daemons call `prctl(PR_SET_DUMPABLE, 0)` first thing, so those files become root-owned and a same-uid `ptrace` is refused. Their children are dumpable again after `execve`, so the debugger still traces its targets.

**Remaining gap: the human-only routes are reachable from the sandbox.** Approve and reject (`POST /api/review/approve`, `/api/review/reject`), constraint retirement (`DELETE /api/constraints/:id`), snapshot restore (`POST /api/snapshots/:id/restore`) and Commit / Commit and Create PR (`POST /api/projects/:id/github/commit|pr`, and the same routes on petard-host's `:7420`) carry no credential at all: `PETARD_HOST_TOKEN` guards only the host-only run-control and event routes, and the desktop app holds no token. The surface listens inside the same network namespace as the agent's shell, so `curl -X POST http://127.0.0.1:7410/api/review/approve` from a `terminal` command reaches it. Hiding the host token does not close this. Options, each needing an owner decision:

1. **A human-session credential the sandbox never sees**: minted outside the container (by the desktop app or the compose launcher), given to petard-control at startup and then sealed as above, presented by the desktop app on every human-only route. Needs the desktop app to obtain and store it.
2. **A separate uid for agent commands**: run `terminal`, triggers and targets as a second user, so that user cannot read the daemons' memory even without `PR_SET_DUMPABLE`, and bind the human-only listener where that user cannot connect (for example a Unix socket owned by the daemon's uid, forwarded by the published port). Needs `CAP_SETUID`/`CAP_SETGID` for the daemon, or a setuid helper, which the current `cap_drop: ALL` and `no-new-privileges` rule out.
3. **Peer-address checks** (refuse human-only routes from the container's own addresses) are not sound: Docker Desktop's `host.docker.internal` forwards to the host's loopback, so a sandbox connection can come back through the published port.

`hidepid` on `/proc` is not available: the container cannot mount, and `/proc` is the runtime's.

## Firecracker (or equivalent)

Full Firecracker needs:

- Linux host (or nested KVM)
- `firecracker` binary + kernel + rootfs with petard-control
- vsock or forwarded TCP for MCP

Until that host exists, **strong-docker** is the supported equivalent for Phase 3: same control process, stronger container boundary, same MCP/IR surface. The Firecracker tree under `sandbox/firecracker/` is the bring-up sketch for Linux KVM.

## What Phase 3 does not claim

- Snapshots still do not capture a live ptrace memory image.
- Firecracker is optional; default remain docker compose on developer machines (including Windows + Docker Desktop).
