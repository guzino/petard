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
- After an approve or reject, petard-control forwards the person's signed request with the review feedback it sends petard-host; petard-host acts on `POST /review/feedback` only when that signature verifies and the feedback's decision and revision are the ones signed (a force-approve of the working tree, revision 0, must arrive as revision 1, the number control gives the revision it freezes; petard-host checks that number, not which revision it names, see below), so the sandbox cannot forge a review decision on that route. It can still write to the agent as if it were the person through `POST /chat` and `/chat/steer`, which are not signed (see below). A delivery the host refuses is shown in the app as not delivered. The person's answer to an `ask_user` question (`POST /chat/answer`) is signed too.
- With no `PETARD_HUMAN_PUBKEY`, or a malformed or small-order one (a key anyone can forge signatures for, such as the identity point), every human-only request is refused. There is no bypass switch; tests sign with a fixed test key compiled into test builds only.
- Rotation: delete the key file and restart the app, then give the stack the new public key and restart it.

The scheme, the headers and the full route list are in [host-surface-api.md](host-surface-api.md#human-only-routes-signed-by-the-desktop-app-778).

The agent's MCP tools cannot undo a person's constraints either: `apply_constraint` refuses a key that names a human-authored constraint, and `restore_snapshot` (IR only) leaves the person's constraints as they were before the restore: none dropped, none revived from the snapshot.

What it does not cover yet:

- The review store under `/review` is writable by the agent's uid, so a shell can edit `state.json`, swap a frozen revision's tree, or doctor a snapshot that a later restore reads back, without any route (#782).
- `terminal` `git push` gets a write token minted by the host, and the agent can write `/workspace/.petard/github_installation.json` (#783). Where VCS operations should run is #779.
- The agent runs as the same uid as both daemons, so it can kill one and listen on its port. That does not let it sign anything, but a stand-in would receive what the desktop app sends next (for example a model key typed in Settings), and a stand-in can capture a signed request and replay it to the real daemon within the 60 s window. A same-uid `ptrace` of either daemon is refused: both are non-dumpable (#775, [below](#secrets-and-the-agents-shell-772)), so standing in on the port is the remaining path. Replayed review feedback keeps the signed decision; its note, hunk ids, constraint id and project id are not bound. Its revision is bound to the signed one, except for a force-approve of revision 0: one that control refused (for example `409 stale` because the agent had proposed revision 1 meanwhile) and so never forwarded can be replayed to petard-host as "approve revision 1", whatever revision 1 is by then. If the agent's turn is running, that ends it and resumes any held pause, whatever paused it; otherwise petard-host only records the approval. Either way it posts a system chat line saying revision 1 was approved. The review store is not changed, so Commit and Create PR still refuse an unapproved revision.
- `POST /chat` and `/chat/steer` (the person's messages to the agent) are not signed yet; a steer also answers an open `ask_user` question.
- Routes that are not human-only stay open to the agent on purpose: project open/close, chat, `POST /api/snapshots`.

To reach the stack from another machine, tunnel to loopback (for example `ssh -L 7410:127.0.0.1:7410`) rather than publishing on `0.0.0.0`.

## Secrets and the agent's shell (#772)

petard-control, petard-host, the agent's `terminal` commands, `continue` triggers and every target run in one container, as one uid (`petard`). The container is given the host token (`PETARD_HOST_TOKEN`), the model API keys (`PETARD_MODEL_API_KEY`, `OPENAI_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`) and possibly GitHub credentials. What keeps them from the agent:

- **Agent commands get an allowlisted environment.** `terminal` commands and `continue` triggers start from an empty environment plus one shared policy (`crates/control/src/sandbox_env.rs`, compiled into both daemons): `PATH`, `HOME`, `USER`, `SHELL`, `TERM`, `LANG`/`LC_*`, the temp dirs, the C/C++ toolchain and `pkg-config` variables, `CARGO_*`, `RUST*`, `RUSTUP_*`, the Go, Node, Python and Java variables, git identity (`GIT_AUTHOR_*` / `GIT_COMMITTER_*` name, email and date), `SSH_AUTH_SOCK`, `PIP_FIND_LINKS`, the local settings of sccache and ccache, the XDG base directories, proxies, CA bundles, sanitizer options and `*_SYMBOLIZER_PATH`. Three rules drop a variable even when it is allowlisted:
  - a secret name: `*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `*_PASS`, `*_PASSWD`, `*_CREDENTIALS`, `*_AUTHTOKEN`, and the variables above by name (`CARGO_REGISTRY_TOKEN` is dropped);
  - a known credential carrier, a harmless name whose value commonly holds a credential: `PIP_INDEX_URL`, `PIP_EXTRA_INDEX_URL`, `GIT_CONFIG_*` (an `http.extraHeader`), `GIT_SSH_COMMAND` (`sshpass -p`), `GIT_ASKPASS`, `SSH_ASKPASS`, the remote-cache settings `SCCACHE_REDIS*`, `SCCACHE_MEMCACHED*`, `SCCACHE_AZURE_CONNECTION_STRING`, `SCCACHE_WEBDAV_ENDPOINT`, `SCCACHE_GCS_CREDENTIALS_URL`, `CCACHE_REMOTE_STORAGE`, `CCACHE_SECONDARY_STORAGE`;
  - a value that carries userinfo: a `//` authority with an `@` in it (`scheme://user:password@host`, the scheme-relative `//user:password@host`; `ssh://git@host` counts too), such as an authenticated `HTTPS_PROXY`, `GOPROXY`, registry index or `DATABASE_URL`; and, for any `*_PROXY` variable (any case, `ALL_PROXY`, `NO_PROXY` and `npm_config_https_proxy` included) and Go's `GOPROXY`, `GONOPROXY`, `GOPRIVATE`, `GONOSUMDB` and `GOSUMDB`, an `@` in the authority of any entry separated by `,`, `|` or a separator space, even without a scheme (`ALL_PROXY=user:pw@proxy:3128`, which curl accepts; `GOPROXY=user:pw@host`, which Go sends as `https://user:pw@host`). A `//` counts only at the start of the value, after a `:` (a scheme), or after a separator: `,`, `;`, `|`, `=` or a separator space. The separator spaces are exactly ASCII space, tab, `\n`, `\r`, `\v` and `\f`, the same in petard-control, petard-host and the entrypoint whatever the locale; a Unicode space (no-break, ideographic, NEL) is not one. The authority runs to the next `/`, `?`, `#` or separator space. A `//` after any other character is not caught: a quoted or bracketed form (`"//user:pw@host"`, `[//user:pw@host]`, `(//user:pw@host)`) or one glued to a word (`a//user:pw@host`) keeps the variable, as does a `//` inside a path (`https://host//path@x`). An scp-like git address in another variable (`git@github.com:o/r.git`) is not userinfo.
  - npm's per-registry auth (`NPM_CONFIG_//registry/:_auth`, `:_password`, `:_authToken`) is a secret name.

  Petard's own configuration (`PETARD_*`) is not passed either. A variable a build needs that is not on the list has to be set in the command itself (`FOO=1 make`).
- **The daemons drop secrets from their own environment at startup.** Each reads what it needs (petard-control the host token; petard-host the host token, model keys and GitHub credentials) and removes every secret-named variable, every known credential carrier and every value that carries userinfo from its environment before it starts anything, so `run_binary`, the build and test tools, a debugger `launch`, git and MCP servers inherit none either. petard-host keeps the removed values in memory: its own HTTP clients (model provider, GitHub, `web_fetch`) get the proxy settings explicitly from there (`env_source::http_client_builder`), and a project clone's `git` gets them on its own command only. Nothing else does: a build or a target that needs an authenticated proxy or registry URL has to be given it in the command. That includes a git fetch or push run through `terminal` and the MCP servers petard-host starts: neither gets an authenticated proxy any more.
- **The entrypoint keeps no secret.** `scripts/entrypoint.sh` is PID 1 for the container's whole life, runs as the agent's uid, and its `/proc/1/environ` (the environment it was exec'd with; `unset` does not change it) is readable by every agent command. After starting the daemons, it re-execs itself with `--supervise` under `env -i` and a rebuilt environment without any secret-named variable, credential carrier or value carrying userinfo (the same rules as `is_secret` and `carries_userinfo`; `env -i` also drops names that are not shell identifiers, such as npm's per-registry auth), so `/proc/1/environ` holds no secret from then on. The supervisor polls petard-control (the daemons are no longer jobs of the re-exec'd shell), stops petard-host when control exits, and forwards `SIGTERM`/`SIGINT`. It exits 0 after a requested stop and 1 when petard-control exits on its own (that exit status is no longer available to it).
- **No init in front of the entrypoint.** With `docker run --init` or compose `init: true`, PID 1 is `docker-init`, whose environment is the container's environment and cannot be cleared from inside; every secret given with `-e` or `environment:` is then readable at `/proc/1/environ`. The compose files and the image do not use an init; keep it that way, or pass secrets through a file (a Docker secret mount) instead of the environment.
- **The daemons are non-dumpable.** Removing a variable does not change `/proc/<pid>/environ`, which shows the environment the process started with, and any process of the same uid can read that file and `/proc/<pid>/mem`. Both daemons call `prctl(PR_SET_DUMPABLE, 0)` first thing, so those files become root-owned and a same-uid `ptrace` is refused. Their children are dumpable again after `execve`, so the debugger still traces its targets.

**The residual rule.** The policy knows secrets by name, by the carrier list above and by userinfo in the value. A credential in a harmless-named variable it does not know (say `MY_SERVICE_URL=https://host/?apikey=...`, or a custom `FOO_CONN=...;Password=...`) still reaches the daemons' environment, and so `launch`ed targets, the build tools and, if allowlisted, agent commands. Give the container credentials only under a secret-suffixed name (`*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, ...) or in a file. A build that needs a carrier such as `PIP_INDEX_URL` has to set it in the command itself.

**Startup window.** Between starting the daemons and its re-exec (a few milliseconds), the entrypoint still holds the secrets, and each daemon holds them in a readable `/proc/<pid>/environ` until its first instruction makes it non-dumpable. No agent command exists yet at that point, but nothing holds the daemons' listeners closed until the supervisor runs; a startup gate for that is not implemented.

**Known gaps:**

- **`PETARD_GIT_PASS` in git's environment.** A single git network command run through `terminal` gets its token through `GIT_ASKPASS` and `PETARD_GIT_PASS` in the git child's environment (`crates/host/src/mount.rs`, `GitAskPass::apply`); a project clone does the same. git and its helpers are dumpable processes of the agent's uid, so another agent command can read that token from their `/proc/<pid>/environ` while the fetch or push runs. A credential helper reading from an inherited pipe would close this.
- **Proxy credentials in the clone's git.** A project clone's `git`, and the `git-remote-https` it starts, get the proxy variables on their command, credentials included. Both are dumpable processes of the agent's uid, so their `/proc/<pid>/environ` shows the proxy credentials while the clone runs: the same class as `PETARD_GIT_PASS` above.

**Human-only routes.** Hiding the host token and the model keys does not by itself keep the agent from acting as the person: the surface and petard-host listen where agent commands can connect. Approve, reject, constraint add and retirement, snapshot restore, Commit / Create PR, the model settings (`POST /model`, which could send the key to any `base_url`) and the other human-only routes are therefore signed by the desktop app with a key the container never holds (#778, [above](#human-only-routes-are-signed-by-the-desktop-app-778)). `PETARD_HUMAN_PUBKEY` is a public key, not a secret: the seal and the entrypoint's re-exec leave it in place, so both daemons' verifiers are configured. `terminal` commands and `continue` triggers do not get it, like every `PETARD_*` variable. Targets started with `run_binary` or `launch` inherit the sealed daemon environment, so they do see it and the other `PETARD_*` settings left there (`PETARD_HOST_BIND`, the `PETARD_*_TIMEOUT_SECS` timeouts); none of these is a secret.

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
