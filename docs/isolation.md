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
- Every human-only request is signed over its method, target, body hash, timestamp and nonce. The daemon that performs the action (petard-control for review, constraint and snapshot routes; petard-host for model settings, run control, step mode and turn policy, chat clear, project delete, Commit / Create PR, the GitHub session hand-off and MCP server start) verifies it, refuses a timestamp more than 60 s off and a nonce it already accepted, and answers `401` otherwise. The surface's host proxy passes the signature through; petard-host checks it.
- After an approve or reject, petard-control forwards the person's signed request with the review feedback it sends petard-host; petard-host acts on `POST /review/feedback` only when that signature verifies and the feedback's decision and revision are the ones signed (a force-approve of the working tree, revision 0, is bound to the revision 1 control freezes from it), so the sandbox cannot forge a review decision on that route. It can still write to the agent as if it were the person through `POST /chat` and `/chat/steer`, which are not signed (see below). A delivery the host refuses is shown in the app as not delivered. The person's answer to an `ask_user` question (`POST /chat/answer`) is signed too.
- With no `PETARD_HUMAN_PUBKEY`, or a malformed or small-order one (a key anyone can forge signatures for, such as the identity point), every human-only request is refused. There is no bypass switch; tests sign with a fixed test key compiled into test builds only.
- Rotation: delete the key file and restart the app, then give the stack the new public key and restart it.

The scheme, the headers and the full route list are in [host-surface-api.md](host-surface-api.md#human-only-routes-signed-by-the-desktop-app-778).

The agent's MCP tools cannot undo a person's constraints either: `apply_constraint` refuses a key that names a human-authored constraint, and `restore_snapshot` (IR only) leaves the person's constraints as they were before the restore: none dropped, none revived from the snapshot.

What it does not cover yet:

- The review store under `/review` is writable by the agent's uid, so a shell can edit `state.json`, swap a frozen revision's tree, or doctor a snapshot that a later restore reads back, without any route (#782).
- `terminal` `git push` gets a write token minted by the host, and the agent can write `/workspace/.petard/github_installation.json` (#783). Where VCS operations should run is #779.
- The agent runs as the same uid as both daemons, so it can kill one and listen on its port. That does not let it sign anything, but a stand-in would receive what the desktop app sends next (for example a model key typed in Settings), and a stand-in or a same-uid ptrace can capture a signed request and replay it to the real daemon within the 60 s window. Replayed review feedback keeps the signed decision; its note, hunk ids, constraint id and project id are not bound. Its revision is bound to the signed one, except for a force-approve of revision 0: one that control refused (for example `409 stale` because the agent had proposed revision 1 meanwhile) and so never forwarded can be replayed to petard-host as "approve revision 1", whatever revision 1 is by then. That releases the agent's run; the review store is not changed, so Commit and Create PR still refuse an unapproved revision. #775's non-dumpable daemons narrow the ptrace path.
- `POST /chat` and `/chat/steer` (the person's messages to the agent) are not signed yet; a steer also answers an open `ask_user` question.
- Routes that are not human-only stay open to the agent on purpose: project open/close, chat, `POST /api/snapshots`.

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
