# Security policy

Petard gives an AI agent a real debugger, memory writes and a shell inside a sandbox, and keeps a human gate in front of every change that leaves it. We want to hear about anything that breaks those guarantees.

## Reporting a vulnerability

Report privately through GitHub's private vulnerability reporting: open the repository's **Security** tab and click **Report a vulnerability**. This opens a private advisory that only you and the maintainers can see.

Until private vulnerability reporting is available, open an issue that says only that you have a security report to share, with no details, and the maintainer will arrange a private channel. The **Private contact request** issue form is for this.

Do not describe a vulnerability in a public issue, pull request or discussion.

A useful report includes:

- the Petard commit or release, the OS, and the sandbox backend (`docker`, `strong-docker` or `firecracker`, see [docs/isolation.md](docs/isolation.md));
- which guarantee below it breaks;
- steps or a script that reproduce it, and what you observed (logs, HTTP status codes, file contents).

## Supported versions

Petard is a small project in preview. Fixes land on `main` and go out in the next preview release. Only the latest `main` and the latest preview release are supported. Check that your finding still reproduces on one of them.

## What to expect

This is maintained on a best-effort basis. We aim to acknowledge a report within 7 days, and will keep you updated in the advisory while we work on it. We will credit you in the advisory unless you ask us not to.

## In scope

The guarantees Petard makes are the ones described in [docs/isolation.md](docs/isolation.md) and [docs/host-surface-api.md](docs/host-surface-api.md). A report is in scope when it breaks one of them in a way that is not listed under known gaps below:

- **Sandbox isolation** ([backends](docs/isolation.md), [seccomp profile](docs/isolation.md#seccomp-profile), [published ports](docs/isolation.md#published-ports)). The agent, its `terminal` commands, `continue` triggers and debug targets run inside the container under `seccomp/ptrace.json`: `clone` only without namespace flags, `clone3` returns ENOSYS, and `unshare`, `setns` and `mount` are denied. With the shipped compose files, MCP `:7400` and the surface `:7410` are published on the Docker host's loopback only, so other machines on the network cannot reach them. Escaping the container to the host, or reaching those ports from another machine with the shipped compose files, is in scope.
- **Signed human-only routes** ([#778](docs/isolation.md#human-only-routes-are-signed-by-the-desktop-app-778), [route list](docs/host-surface-api.md#human-only-routes-signed-by-the-desktop-app-778)). Approve, reject, constraint add and retirement, snapshot restore, the GitHub read token hand-off (`POST /github/session`), model settings, run control and the other listed human-only routes are refused (`401`) unless signed by the desktop app's Ed25519 key, which never enters the container. With no usable `PETARD_HUMAN_PUBKEY` every human-only request is refused. Forging such a request, or getting one of these actions performed without a signature the person made, is in scope.
- **The agent's commands cannot read secrets** ([#772](docs/isolation.md#secrets-and-the-agents-shell-772)). `terminal` commands and `continue` triggers get an allowlisted environment; the daemons drop secrets from their own environment at startup and are non-dumpable; the entrypoint keeps no secret once it has started them. An agent command that reads the host token, a model API key or another secret given to the container under a secret-suffixed name, from its environment or from the daemons' or PID 1's `/proc` files, is in scope.
- **The review gate** ([Projected Diffs and Human Review](docs/architecture.md#projected-diffs-and-human-review)). Approve, reject, constraint retirement, snapshot restore and Export are HTTP-only human actions with no MCP tool. Approve is refused (`409`) when the revision is not the latest or its files changed since it was frozen, and Export refuses any revision that is not approved with a matching tree hash. The agent's `apply_constraint` refuses a human-authored constraint's key, and `restore_snapshot` (IR only) neither drops nor revives a person's constraints. Getting a change out of the sandbox through Export without the person's approval, or undoing a person's constraint through an MCP tool, is in scope.
- **No VCS write credential** ([#979](docs/isolation.md#no-vcs-write-credential-979)). Petard holds no GitHub write credential; changes leave the sandbox only through Export. The one GitHub credential is a fine-grained read token (`github_pat_…`) the person pastes in Settings, kept in the OS keystore and in petard-host's memory only; classic, OAuth, user-to-server, App and refresh tokens are refused. A direct `terminal` `git push` is refused before it runs, and any other push gets no credential from Petard. Getting Petard to accept a token that is not `github_pat_…`, to write the read token to a file, or to hand a push any credential, is in scope.

## Known gaps (not eligible as new reports)

These are documented in [docs/isolation.md](docs/isolation.md) and tracked. Reports that only restate them will be closed as duplicates; a way around a fix, once one has landed, is welcome.

- **The review store is writable by the agent's uid.** Approvals are signed, and Export checks the signature against the tree it exports (#782), so an edited `state.json` or a swapped frozen tree is never exported. Two things still rest on the store: after a control restart the stored session (base commit, baseline manifest, `.git` identity, baseline links) is read back and trusted, and a doctored snapshot that the person restores brings in its IR and files. See [docs/isolation.md](docs/isolation.md#approvals-are-signed-export-checks-the-signature-against-the-tree-it-exports-782).
- **The GitHub read token during the person's clone or Fetch (#804 item 1).** No `terminal` command gets a git credential. While a clone or Fetch the person started runs, the token is in a temporary file read by a git process of the agent's uid, so an agent command already running could read it. This is accepted: the token is read-only. Whether a fine-grained token has a write permission cannot be read from the token, so Petard tells the person to give it none and cannot enforce it.
- **Same-uid stand-ins and replay.** The agent runs as the same uid as both daemons, so a stand-in can kill a daemon and listen on its port. It receives what the desktop app sends next (for example a model key typed in Settings), and can replay a captured signed request to the real daemon within the 60 s window, with the limits described in [docs/isolation.md](docs/isolation.md#human-only-routes-are-signed-by-the-desktop-app-778). A same-uid ptrace of a daemon is refused (#775).
- **A stand-in for petard-control can show one diff and report another's fingerprint.** The diff the app shows and the fingerprint it signs both come from petard-control. A process of the agent's uid that stands in for it could show one change set and report the fingerprint of another, and the person would approve, and Export carry out, the tree behind that fingerprint ([docs/isolation.md](docs/isolation.md#approvals-are-signed-export-checks-the-signature-against-the-tree-it-exports-782)).
- **Export's `.patch`, `.diff` and evidence fields are not bound to the approval signature.** Export checks only the files and `tree_sha256` against the signature. The summary, tests, base subject and `worktree_hash` are not covered, so a forged petard-host could ship a doctored patch beside correct files.
- **Unsigned chat.** `POST /chat` and `/chat/steer` (the person's messages to the agent) are not signed yet; a steer also answers an open `ask_user` question.
- **Remaining #772 gaps, tracked in #804** (see [Secrets and the agent's shell](docs/isolation.md#secrets-and-the-agents-shell-772)):
  - proxy credentials in a project clone's `git` and `git-remote-https`, visible the same way while the clone runs;
  - the residual rule: a credential in a harmless-named variable the policy does not know (say `MY_SERVICE_URL=https://host/?apikey=...`) still reaches the daemons' environment, and so launched targets, build tools and, if allowlisted, agent commands;
  - the startup window: for a few milliseconds before the entrypoint re-execs and the daemons become non-dumpable, their `/proc/<pid>/environ` still holds the secrets, and no startup gate holds the listeners closed.
- **MCP `:7400` is unauthenticated** and sits outside the host Mutation Gate; local processes on the Docker host can reach it. MCP auth is deferred.
- **Routes open by design.** Project open/close, chat, `POST /api/snapshots`, the read-only routes, and every surface route except the host-only and human-only ones are open to local callers, the agent included.

## Out of scope

- Attacks that need the host machine to be compromised already: for example reading the desktop app's signing key from the user's config directory, or tampering with the Docker daemon.
- A misconfigured `.env` or compose setup: a wrong or leaked `PETARD_HUMAN_PUBKEY`, secrets committed to a repository, ports republished on `0.0.0.0`, or running with `docker run --init` / compose `init: true`, which makes the container's environment readable at `/proc/1/environ` (the shipped compose files do not use an init).
- Bugs in the target programs you debug inside the sandbox; that is what the sandbox is for.
- Findings from automated scanners without a demonstrated impact on the guarantees above.
