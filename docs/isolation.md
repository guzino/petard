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
- Surface `:7410` routes are open to local callers except the host-only routes guarded by `PETARD_HOST_TOKEN` and the human-only routes below (see `docs/host-surface-api.md`).
- MCP auth on `:7400` is deferred to Memory tab phase M5.

## Human-only routes are signed by the desktop app (#778)

The agent's `terminal` commands and `continue` triggers run in the container as the same uid as petard-control and petard-host, so a shell can `curl` any listener over `127.0.0.1`, and Docker Desktop's `host.docker.internal` loops back to the published port. Checking the caller's address proves nothing, so human-only actions are checked by signature:

- The desktop app (on the host, outside the container) creates an Ed25519 key pair on first run in the user's config directory (`%APPDATA%\Petard\human-signing-key.pk8` on Windows), owner-only. The private key never enters the container, the workspace or any mounted folder.
- The container gets only the public key, `PETARD_HUMAN_PUBKEY` in `.env` (both compose files pass it). It is not a secret. Settings > Connection shows the line to copy and whether the stack trusts this app's key.
- Every human-only request is signed over its method, target, body hash, timestamp and nonce. The daemon that performs the action (petard-control for review, constraint and snapshot routes; petard-host for model settings, Commit / Create PR, the GitHub session hand-off and MCP server start) verifies it, refuses a timestamp more than 60 s off and a nonce it already accepted, and answers `401` otherwise. The surface's host proxy passes the signature through; petard-host checks it.
- With no `PETARD_HUMAN_PUBKEY` (or a malformed one) every human-only request is refused. There is no bypass switch; tests sign with a fixed test key compiled into test builds only.
- Rotation: delete the key file and restart the app, then give the stack the new public key and restart it.

The scheme, the headers and the full route list are in [host-surface-api.md](host-surface-api.md#human-only-routes-signed-by-the-desktop-app-778).

What it does not cover: the agent runs as the same uid as both daemons, so it can kill one and listen on its port; that does not let it sign anything, but a stand-in would receive what the desktop app sends next (for example a model key typed in Settings). It can also call every route that is not human-only (run control, project open/close, chat, `POST /api/constraints`, `POST /api/snapshots`). `POST /run/mode` and `/run/policy`, which change step modes and turn policy, are not signed yet.

To reach the stack from another machine, tunnel to loopback (for example `ssh -L 7410:127.0.0.1:7410`) rather than publishing on `0.0.0.0`.

## Firecracker (or equivalent)

Full Firecracker needs:

- Linux host (or nested KVM)
- `firecracker` binary + kernel + rootfs with petard-control
- vsock or forwarded TCP for MCP

Until that host exists, **strong-docker** is the supported equivalent for Phase 3: same control process, stronger container boundary, same MCP/IR surface. The Firecracker tree under `sandbox/firecracker/` is the bring-up sketch for Linux KVM.

## What Phase 3 does not claim

- Snapshots still do not capture a live ptrace memory image.
- Firecracker is optional; default remain docker compose on developer machines (including Windows + Docker Desktop).
