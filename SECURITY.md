# Security policy

Petard gives an AI agent a real debugger, memory writes and a shell inside a sandbox, and keeps a human gate in front of every change that leaves it. Reports that break those guarantees are very welcome.

## Reporting a vulnerability

Please report privately through GitHub's private vulnerability reporting: open the repository's **Security** tab and click **Report a vulnerability**. This opens a private advisory that only you and the maintainers can see.

Please do not open a public issue, pull request or discussion for a vulnerability.

A useful report includes:

- the Petard commit or release, the OS, and the sandbox backend (`docker`, `strong-docker` or `firecracker`, see [docs/isolation.md](docs/isolation.md));
- which guarantee below it breaks;
- steps or a script that reproduce it, and what you observed (logs, HTTP status codes, file contents).

## Supported versions

Petard is a small project in preview. Fixes land on `main` and go out in the next preview release. Only the latest `main` and the latest preview release are supported; please check that your finding still reproduces on one of them.

## What to expect

This is maintained on a best-effort basis. We aim to acknowledge a report within 7 days, and will keep you updated in the advisory while we work on it. We will credit you in the advisory unless you ask us not to.

## In scope

The guarantees Petard makes are described in [docs/isolation.md](docs/isolation.md) and [docs/host-surface-api.md](docs/host-surface-api.md). A report is in scope when it breaks one of them:

- **Sandbox isolation.** The agent, its `terminal` commands, `continue` triggers and debug targets run inside the container (or microVM) under the `seccomp/ptrace.json` profile, with namespaces closed (`unshare`, `setns` and `mount` denied, `clone` without namespace flags). MCP `:7400` and the surface `:7410` are published on the Docker host's loopback only. Escaping the sandbox to the host, or reaching those ports from another machine with the shipped compose files, is in scope.
- **Signed human-only routes (#778).** Approve, reject, constraint add and retirement, snapshot restore, Commit / Commit and Create PR, model settings, run control and the other human-only routes must be signed by the desktop app's Ed25519 key, which never enters the container. Getting any of these actions performed without the person's signature (other than the replay cases listed under known gaps) is in scope. The route list is in [docs/host-surface-api.md](docs/host-surface-api.md#human-only-routes-signed-by-the-desktop-app-778).
- **The agent cannot read secrets (#772, PR #775).** Once #775 is merged: `terminal` commands and `continue` triggers get an allowlisted environment with no secret, the daemons drop secrets from their own environment at startup and are non-dumpable, and the entrypoint keeps no secret after it starts them. An agent command that reads the host token, a model API key or GitHub credentials, other than through the known gaps below, is in scope.
- **The review gate.** Every change the agent proposes is a frozen revision; approval is refused for a stale revision or a changed tree, and an approved revision leaves Petard only through the human-only Commit and Commit and Create PR actions. The agent has no MCP tool to approve, reject, retire a human constraint or restore files from a snapshot. A way for the agent to get an unapproved change committed or pushed, or to undo a person's constraint, is in scope.

## Known gaps (not eligible as new reports)

These are documented and tracked. Reports that only restate them will be closed as duplicates; a new way around a fix, once one has landed, is welcome.

- **The review store is writable by the agent's uid (#782).** A shell can edit `/review/state.json`, swap a frozen revision's tree or doctor a snapshot, without any route.
- **`terminal` `git push` gets a host-minted write token, and the agent can write `/workspace/.petard/github_installation.json` (#783).** Where VCS operations should run is #779.
- **Git child environments.** During a git network command run through `terminal`, or a project clone, `PETARD_GIT_PASS` (and, for a clone, proxy credentials) are in the environment of git and its helpers, which are dumpable processes of the agent's uid, so another agent command can read them from `/proc/<pid>/environ` while git runs. See #775.
- **Same-uid stand-ins and replay.** The agent runs as the same uid as both daemons, so it can kill one and listen on its port, and can replay a captured signed request within the 60 s window, as described in [docs/isolation.md](docs/isolation.md#human-only-routes-are-signed-by-the-desktop-app-778).
- **Unsigned chat.** `POST /chat` and `/chat/steer` (the person's messages to the agent) are not signed yet.
- **MCP `:7400` is unauthenticated** and sits outside the host Mutation Gate; local processes on the Docker host can reach it. MCP auth is deferred.
- **Routes open by design.** Project open/close, chat, `POST /api/snapshots` and the read-only routes stay open to the agent on purpose.

## Out of scope

- Attacks that need the host machine to be compromised already: for example reading the desktop app's signing key from the user's config directory, or tampering with the Docker daemon.
- A misconfigured `.env`: a wrong or leaked `PETARD_HUMAN_PUBKEY`, secrets committed to a repository, a credential under a name the secret policy cannot recognise (see the residual rule in #775), or ports republished on `0.0.0.0`.
- Running the stack with `docker run --init` or compose `init: true`, which makes the container's environment readable at `/proc/1/environ`; the shipped compose files do not use an init.
- Bugs in the target programs you debug inside the sandbox; that is what the sandbox is for.
- Findings from automated scanners without a demonstrated impact on the guarantees above.
