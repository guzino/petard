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

### Approvals are signed; Commit checks the signature against the tree it exports (#782)

The review store under `/review` (`state.json`, `revs/rev-N/{rev.json, tree/}`) is a bind mount the agent's uid can write, so its "approved" status proves nothing: a shell can mark a revision approved in `state.json`, or rewrite a frozen revision's files after the person approved it. The person's approval is therefore kept as a signature, and the git actions check it:

- **Fingerprint.** `tree_sha256` is the SHA-256 of the change set Commit would export (the base commit, then every changed path in byte order with its git mode and the SHA-256 of its bytes, or a deletion; safe symlinks included; length-prefixed, domain `petard-approved-tree-v1`). Control records it in `rev.json` when a revision is frozen, but that file is agent-writable, so the recorded value is only a cross-check: `GET /api/review` computes the fingerprint on every response from the same bytes its diff shows, reading each shown file once, and lists only that value (for the revision on screen, or the working tree at revision 0; `history` carries it for the shown revision only). When the computed value differs from the recorded one, the response says `tree_tampered` and lists no fingerprint, and the app offers no signing. The etag includes the computed fingerprint, so a changed byte is a fresh response, never a `304` over the old diff. Everything the fingerprint covers is on screen as a path: a symlink shows as a file whose content is its target (mode `120000`, as git stores it), and an executable bit as mode `100755`.
- **The diff is exactly "base commit -> signed tree".** Commit and Create PR commit the change set onto the base commit, so the old side of the whole-change-set diff is that commit's tree, read with `git cat-file` and checked object by object against its id (commit, then each tree down the path, then the blob: the SHA-1 or SHA-256 of type, size and bytes; replace refs ignored). The review store's baseline copy is agent-writable and is not used for it, nor are `git archive` attributes or filters. If the base commit's objects cannot be read and verified (no repository, a missing or rewritten object, a submodule entry), the view says `base_unverified` and offers nothing to sign. A session without a base commit diffs against the baseline copy, but then nothing can be committed: petard-host requires a base commit.
- **Every byte difference is visible.** Lines show tabs (⇥), a CR line end (␍), other control characters, a BOM, and invisible, non-ASCII space or bidi format characters as markers (`⟦U+200B⟧`, `⟦BOM⟧`; a literal marker character is itself escaped), and a last line without a newline says so. A file is shown line by line whenever its changed lines fit the line budget, whatever its size. A file that is not (binary, or more changed lines than the budget) shows its size and SHA-256, and Approve and Force approve then take an explicit second click naming the files not shown in full.
- **The app signs what the person saw.** Approve and force-approve bodies name `project_id`, `revision` and that `tree_sha256`, and are signed as every human-only request is. Control refuses (`409 tree_changed`) when the fingerprint is not the one of the revision as it is now (or as it was frozen), and (`409 wrong_project`) another project. A force-approve of the working tree (revision 0) signs the working tree's fingerprint on screen; control checks it before freezing and again on the frozen revision 1, which stays proposed if they differ. The app signs only the whole change set it rendered: the click carries the view the pane drew (not a newer poll result), and Approve and Force approve sign only when that view is the whole change set (cumulative scope) and, for revision N, N's frozen tree. On a delta screen, or a stale revision N's live diff, the first click switches to the whole frozen change set and only a click on that screen signs. A revision frozen before #782 (no recorded value) gets its fingerprint computed the same way.
- **Kept verbatim.** Control stores the signed request (method, target, exact body, signature, timestamp, nonce) as `revs/rev-N/approval.json` and passes it out with the export.
- **Commit and Create PR verify it, in petard-host, before a token is resolved.** petard-host hashes the files it is about to commit from their own bytes (content must be canonical base64), then checks the stored request: a valid signature by `PETARD_HUMAN_PUBKEY` over a `POST` to `/api/review/approve` or `/api/review/force-approve`, whose body names this project, this revision and exactly this fingerprint. A force-approve of revision 0 covers revision 1 only. Anything else is refused with `409 approval_missing`, `approval_invalid`, `approval_mismatch` or `approval_unverifiable`, and nothing reaches GitHub.
- **No clock, but bound.** A stored approval is evidence of a past decision, so the 60 s window and the nonce cache do not apply to it. What stops a replay is what it names: a signature for another project, another revision or another tree does not match, and the agent cannot make a new one.
- **Derived, not stored.** The view's `history[].signed` is recomputed from the stored signature on every request (never read from `state.json`). An approved revision without a valid stored approval (approved before this change, forged in `state.json`, or the record removed) shows as "NO VALID SIGNATURE"; the app offers Approve of the diff on screen instead of the git actions, in neutral words ("This approval has no valid signature. Review the diff and approve if you agree"), since the agent can forge such a state to prompt an approval. Commit refuses it until the person approves it.

What this does not cover: the diff the app shows and the fingerprint it signs both come from petard-control, so a process of the agent's uid that stands in for petard-control could show one diff and report the fingerprint of another; the person would then approve, and Commit export, the tree behind the fingerprint. The signature still binds the export to the fingerprint the app was shown, and the store alone can no longer forge an approval. Binary files and files over the line budget are on screen as a path, size and SHA-256, not their content; approving them takes an explicit acknowledgement. The scope check is the app's: control cannot tell from a fingerprint whether it was read on a delta screen (the fingerprint is the same), so a modified app could sign from one. Nothing makes the person read the diff before clicking: the app only ensures the change set on screen is the one signed.

Constraints and snapshots are not signed. Human-authored constraints live in the IR, and snapshots (`review/snapshots/<id>/ir.json` and the project copy) are agent-writable files: a doctored snapshot that the person then restores (`POST /api/snapshots/:id/restore`) brings in whatever IR it holds, including constraints marked `author: human` the person never wrote, and writes its copy of the project back onto the working tree. The agent's own `restore_snapshot` cannot add or drop a human constraint, and files a restore writes still reach Git only through a revision the person signs.

What it does not cover yet:

- `terminal` `git push` gets a write token minted by the host, and the agent can write `/workspace/.petard/github_installation.json` (#783). Where VCS operations should run is #779.
- The agent runs as the same uid as both daemons, so it can kill one and listen on its port. That does not let it sign anything, but a stand-in would receive what the desktop app sends next (for example a model key typed in Settings), and a stand-in can capture a signed request and replay it to the real daemon within the 60 s window. A same-uid `ptrace` of either daemon is refused: both are non-dumpable (#775, [below](#secrets-and-the-agents-shell-772)), so standing in on the port is the remaining path. Replayed review feedback keeps the signed decision; its note, hunk ids, constraint id and project id are not bound. Its revision is bound to the signed one, except for a force-approve of revision 0: one that control refused (for example `409 stale` because the agent had proposed revision 1 meanwhile) and so never forwarded can be replayed to petard-host as "approve revision 1", whatever revision 1 is by then. If the agent's turn is running, that ends it and resumes any held pause, whatever paused it; otherwise petard-host only records the approval. Either way it posts a system chat line saying revision 1 was approved. The review store is not changed, so Commit and Create PR still refuse a revision without a signed approval of its tree.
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
